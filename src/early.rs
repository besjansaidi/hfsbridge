//! File data on its way to blocks that are free on the volume. It goes there while a
//! program is still writing, so that a save has little left to do. Until the save
//! nothing on the volume refers to these blocks, so an interruption changes nothing.
use crate::storage::Disk;
use std::{
    collections::{BTreeMap, VecDeque},
    io::{Error, Result},
    sync::{Arc, Condvar, Mutex, MutexGuard},
};

const WAITING: usize = 64 << 20;

#[derive(Default)]
struct State {
    queue: VecDeque<(u64, Vec<u8>)>,
    bytes: usize,
    busy: bool,
    closed: bool,
    failed: Option<String>,
}
struct Inner {
    disk: Disk,
    state: Mutex<State>,
    turn: Condvar,
}
impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.turn.wait(state).unwrap_or_else(|e| e.into_inner())
    }
    fn work(&self) {
        let mut state = self.lock();
        loop {
            if let Some((pos, data)) = state.queue.pop_front() {
                state.busy = true;
                drop(state);
                let done = crate::direct::deliver(&self.disk, pos, &data);
                state = self.lock();
                state.busy = false;
                state.bytes -= data.len();
                if let Err(e) = done {
                    state.failed = Some(e.to_string());
                    state.queue.clear();
                    state.bytes = 0;
                }
                self.turn.notify_all();
            } else if state.closed {
                return;
            } else {
                state = self.wait(state);
            }
        }
    }
}
pub struct Early(Arc<Inner>);
impl Early {
    pub fn new(disk: Disk) -> Result<Self> {
        let inner = Arc::new(Inner {
            disk,
            state: Default::default(),
            turn: Condvar::new(),
        });
        let worker = inner.clone();
        std::thread::Builder::new().spawn(move || worker.work())?;
        Ok(Self(inner))
    }
    /// Hand over data for free blocks. Waits if the drive cannot keep up. A failure
    /// shows at the next drain.
    fn submit(&self, pos: u64, data: Vec<u8>) {
        let mut state = self.0.lock();
        while state.bytes > WAITING && state.failed.is_none() {
            state = self.0.wait(state);
        }
        if state.failed.is_none() {
            state.bytes += data.len();
            state.queue.push_back((pos, data));
            self.0.turn.notify_all();
        }
    }
    /// Wait until everything handed over is on the drive and has been read back.
    pub fn drain(&self) -> Result<()> {
        let mut state = self.0.lock();
        while state.failed.is_none() && (state.busy || !state.queue.is_empty()) {
            state = self.0.wait(state);
        }
        match &state.failed {
            Some(why) => Err(Error::other(why.clone())),
            None => Ok(()),
        }
    }
}
impl Drop for Early {
    fn drop(&mut self) {
        self.0.lock().closed = true;
        self.0.turn.notify_all();
    }
}

/// Blocks of one file that are placed already: first block in the file to the number
/// of blocks and the first block on the volume.
#[derive(Default)]
pub struct Placed {
    runs: BTreeMap<usize, (usize, u32)>,
    early: Option<Arc<Early>>,
}
impl Placed {
    /// Where a block lies, and how many follow it in one piece, itself included.
    pub fn find(&self, index: usize) -> Option<(u32, usize)> {
        let (&at, &(len, block)) = self.runs.range(..=index).next_back()?;
        (index < at + len).then(|| (block + (index - at) as u32, at + len - index))
    }
    /// The first placed block at or behind a position that is not placed itself.
    pub fn next(&self, index: usize) -> Option<usize> {
        self.runs.range(index..).next().map(|(at, _)| *at)
    }
    pub fn count(&self, below: usize) -> usize {
        self.runs
            .range(..below)
            .map(|(at, (len, _))| (*len).min(below - at))
            .sum()
    }
    /// Block numbers on the volume, as first and count.
    pub fn blocks(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.runs.values().map(|&(len, block)| (block, len as u32))
    }
    pub fn forget(&mut self, index: usize) {
        let Some((&at, &(len, block))) = self.runs.range(..=index).next_back() else {
            return;
        };
        if index >= at + len {
            return;
        }
        self.runs.remove(&at);
        let before = index - at;
        if before > 0 {
            self.runs.insert(at, (before, block));
        }
        if before + 1 < len {
            let rest = (len - before - 1, block + before as u32 + 1);
            self.runs.insert(index + 1, rest);
        }
    }
    pub fn truncate(&mut self, end: usize) {
        self.runs.split_off(&end);
        if let Some((at, run)) = self.runs.iter_mut().next_back() {
            run.0 = run.0.min(end - at);
        }
    }
    pub fn read(&self, block: u32, within: usize, out: &mut [u8]) -> Result<()> {
        let early = self.early.as_ref();
        let early = early.ok_or_else(|| Error::other("Missing writer"))?;
        early.drain()?;
        early.0.disk.read(block as u64 * 4096 + within as u64, out)
    }
    pub fn add(&mut self, early: &Arc<Early>, index: usize, block: u32, data: Vec<u8>) {
        let len = data.len() / 4096;
        early.submit(block as u64 * 4096, data);
        self.early = Some(early.clone());
        if let Some((at, run)) = self.runs.range_mut(..index).next_back() {
            if at + run.0 == index && run.1 + run.0 as u32 == block {
                run.0 += len;
                return;
            }
        }
        self.runs.insert(index, (len, block));
    }
}

/// Free blocks in the order in which they are handed out. None comes twice, so blocks
/// that a file gave up again stay unused until the next save.
#[derive(Default)]
pub struct Search {
    begin: u32,
    at: u32,
    around: bool,
}
impl Search {
    pub fn new(hint: u32) -> Self {
        Self {
            begin: hint,
            at: hint,
            around: false,
        }
    }
    /// Up to `most` free blocks in one piece, at least `least`.
    pub fn take(&mut self, map: &[u8], least: u32, most: u32) -> Option<(u32, u32)> {
        let free = |b: u32| map[b as usize / 8] & (128 >> (b % 8)) == 0;
        loop {
            let end = if self.around {
                self.begin
            } else {
                map.len() as u32 * 8
            };
            while self.at < end {
                if self.at % 8 == 0 && map[self.at as usize / 8] == 255 {
                    self.at += 8;
                    continue;
                }
                let start = self.at;
                while self.at < end && self.at - start < most && free(self.at) {
                    self.at += 1;
                }
                let found = self.at - start;
                if found >= least {
                    return Some((start, found));
                }
                if found == 0 {
                    self.at += 1;
                }
            }
            if self.around {
                self.at = end;
                return None;
            }
            self.around = true;
            self.at = 1;
        }
    }
    /// Where the next search should begin.
    pub fn hint(&self) -> u32 {
        self.at
    }
}

#[test]
fn search_gives_each_block_once() -> Result<()> {
    let mut map = vec![0u8; 64];
    map[0] = 128;
    map[10] = 0xff;
    map[11] = 0b0011_0000;
    map[63] = 1;
    let mut seen = std::collections::BTreeSet::new();
    let mut search = Search::new(200);
    while let Some((start, len)) = search.take(&map, 3, 16) {
        assert!((3..=16).contains(&len));
        for b in start..start + len {
            assert!(map[b as usize / 8] & (128 >> (b % 8)) == 0 && seen.insert(b));
        }
    }
    // All but the used ones and the two free blocks in front of the pair in byte 11.
    assert_eq!(seen.len(), 512 - 12 - 2);
    assert!(search.take(&map, 3, 16).is_none());
    Ok(())
}
#[test]
fn placed_runs_split_and_shrink() {
    let mut p = Placed::default();
    p.runs.insert(4, (10, 100));
    p.forget(7);
    assert_eq!(p.find(6), Some((102, 1)));
    assert_eq!((p.find(7), p.find(8)), (None, Some((104, 6))));
    assert_eq!((p.next(7), p.count(9), p.count(99)), (Some(8), 4, 9));
    p.truncate(9);
    assert_eq!((p.find(8), p.find(9)), (Some((104, 1)), None));
    p.forget(8);
    p.forget(4);
    assert_eq!(p.blocks().collect::<Vec<_>>(), [(101, 2)]);
}
