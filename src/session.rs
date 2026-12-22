//! One volume opened for writing: its files and folders as Windows sees them, the
//! changes since the last save, and the save itself.
use crate::{
    catalog::Catalog,
    content::Content,
    direct::SIGNATURE,
    hfs::Volume,
    names::key as folded,
    nodes::{allocate, key, n, put, short},
    storage::{check, Disk},
};
use std::{
    collections::BTreeMap,
    ffi::CString,
    io::{Error, Result},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, LockResult, Mutex, MutexGuard, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
pub static SESSION: OnceLock<Shared> = OnceLock::new();
/// The session behind a lock. Such a lock goes to whoever asks at the right moment, so
/// a busy copy could keep a save waiting for long. Therefore saves go first.
pub struct Shared {
    session: Mutex<Session>,
    saves: AtomicUsize,
}
impl Shared {
    pub fn lock(&self) -> LockResult<MutexGuard<'_, Session>> {
        while self.saves.load(Ordering::SeqCst) > 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.session.lock()
    }
    fn lock_to_save(&self) -> LockResult<MutexGuard<'_, Session>> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        let session = self.session.lock();
        self.saves.fetch_sub(1, Ordering::SeqCst);
        session
    }
}
/// How long the last two saves took, and when something last changed, in milliseconds.
static TOOK: Mutex<(u64, u64)> = Mutex::new((0, 0));
static CHANGED: AtomicU64 = AtomicU64::new(0);
fn clock() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}
fn took(begun: Instant) {
    let mut last = TOOK.lock().unwrap_or_else(|e| e.into_inner());
    *last = (last.1, begun.elapsed().as_millis() as u64);
}
/// Whether to save now. A save stops other work on the volume, so leave time between
/// two of them, but not much once the changes have come to an end.
fn due(since: u64, took: u64, quiet: u64) -> bool {
    since >= (took * 10).clamp(2000, 60_000)
        || (quiet >= 1000 && since >= (took * 3).clamp(2000, 60_000))
}
#[no_mangle]
extern "C" fn save_due(since: u64) -> i32 {
    let quiet = clock().saturating_sub(CHANGED.load(Ordering::SeqCst));
    // A USB drive can stall for many seconds. One save that was slow for such a reason
    // must not put off the next one, so the shorter of the last two counts.
    let last = *TOOK.lock().unwrap_or_else(|e| e.into_inner());
    due(since, last.0.min(last.1), quiet).into()
}
#[test]
fn saves_come_soon() {
    assert!(!due(1999, 0, 5000) && due(2000, 0, 0));
    // A save of 3 seconds: every 30 seconds during work, after 9 when it has ended.
    assert!(!due(29_999, 3000, 999) && due(30_000, 3000, 0) && due(9000, 3000, 1000));
    assert!(due(60_000, u64::MAX / 10, 0));
    // One save during a stall of 15 seconds changes nothing, two in a row do.
    let slow = Instant::now() - Duration::from_secs(15);
    took(Instant::now());
    took(slow);
    assert!(save_due(2500) == 1);
    took(slow);
    assert!(save_due(2500) == 0);
}
/// A volume that is served read-only, and its header at that time.
static SEEN: OnceLock<(Disk, [u8; 512])> = OnceLock::new();
const BS: usize = 4096;
// Every entry is held in memory.
const MAX_ENTRIES: usize = 2_000_000;
fn now() -> u32 {
    (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 2082844800) as u32
}
fn valid(s: &str) -> bool {
    let disk = crate::names::from_windows(s);
    !s.is_empty()
        && !s.ends_with(['.', ' '])
        && disk.encode_utf16().count() <= 255
        && !matches!(disk.as_str(), "." | ".." | ".HFS+ Private Directory Data\r")
        && !folded(s).is_empty()
        && s.chars()
            .all(|c| !c.is_control() && !r#"<>:"/\|?*"#.contains(c))
        && !matches!(
            disk.to_ascii_lowercase().as_str(),
            ".journal"
                | ".journal_info_block"
                | "backups.backupdb"
                | "system volume information"
                | "$recycle.bin"
        )
}
#[derive(Default)]
struct Item {
    parent: u32,
    name: String,
    dir: bool,
    created: u32,
    modified: u32,
    data: Content,
    changed: bool,
    /// The name on disk where it cannot be derived from the shown one.
    raw: Option<String>,
    /// Locked on the Mac. Contents, name and, for a folder, its entries stay.
    locked: bool,
    /// Cannot be moved or removed, but its contents can change.
    pinned: bool,
    /// Entries of this folder that exist on disk but are not shown.
    hidden: u32,
    /// Blocks reserved beyond the size. The next change of the contents frees them.
    slack: usize,
}
impl Item {
    fn disk_name(&self) -> String {
        self.raw
            .clone()
            .unwrap_or_else(|| crate::names::from_windows(&self.name))
    }
    fn blocks(&self) -> usize {
        self.data.len().div_ceil(BS)
    }
}
/// The volume as of the last save.
struct Base {
    disk: Arc<Disk>,
    header: [u8; 512],
    bitmap: Vec<u8>,
    layout: crate::direct::Layout,
    /// The catalog without the entries that the session holds.
    tree: Catalog,
    overflow: crate::extents::Extents,
    /// None if the volume has no such tree or one of a form not handled here.
    attributes: Option<crate::attributes::Attributes>,
}
pub struct Session {
    base: Base,
    label: String,
    objects: BTreeMap<u32, Item>,
    names: BTreeMap<(u32, Vec<u16>), u32>,
    /// Catalog records of the entries as they are on the volume.
    original: BTreeMap<u32, Vec<u8>>,
    next: u32,
    free: usize,
    dirty: bool,
    /// A save failed halfway or the device is gone. Only recovery may continue.
    halted: bool,
    // Blocks to replace and names added since the last save.
    replacing: usize,
    grown: usize,
    // Free blocks (first, count) that the next save adds to the catalog.
    extension: Option<(u32, u32)>,
    // Open files per entry, and the size a program has announced for one before
    // writing it. The rest of such a file is not on the volume until it is closed.
    opens: BTreeMap<u32, u32>,
    announced: BTreeMap<u32, usize>,
    // Metadata and file data changed since the last save, and how much triggers one.
    accumulated: usize,
    pace: usize,
    written: usize,
    batch: usize,
    // The journal header last seen, and the folder for the recovery file.
    journal: (u64, Vec<u8>),
    vault: PathBuf,
    /// When the volume was last seen to be the same as here.
    checked: SystemTime,
    // File data that goes to free blocks before the save, and after how many blocks.
    early: Option<Arc<crate::early::Early>>,
    search: crate::early::Search,
    step: usize,
}
impl Session {
    fn child(&self, parent: u32, s: &str) -> Option<u32> {
        self.names.get(&(parent, folded(s))).copied()
    }
    pub fn find(&self, path: &str) -> Option<u32> {
        let mut parent = 2;
        for s in path.split('/').filter(|x| !x.is_empty()) {
            parent = self.child(parent, s)?
        }
        Some(parent)
    }
    fn target(&self, path: &str) -> Option<(u32, String)> {
        let (p, s) = path.rsplit_once('/')?;
        let parent = self.find(p)?;
        let disk = crate::names::from_windows(s);
        if self.objects[&parent].locked
            || (parent == 2 && crate::names::system(&disk))
            || self.base.tree.reserved(parent, &disk)
        {
            return None;
        }
        (self.objects.get(&parent)?.dir && valid(s))
            .then(|| (parent, crate::names::to_windows(&disk)))
    }
    /// Whether the catalog can take another new or changed name. Each brings two rows
    /// and splits at most two leaves and one index node. Commit early if that helps.
    fn catalog_admits(&mut self) -> bool {
        if 3 * (self.grown + 1) + 8 <= self.base.tree.free_nodes() {
            return true;
        }
        if self.dirty && self.checkpoint().is_err() {
            return false;
        }
        // Not much is left even now. A volume without room may go on with what it has.
        if self.base.tree.free_nodes() < 256 {
            if let Err(e) = self.enlarge_catalog() {
                eprintln!("The catalog cannot grow: {e}");
            }
        }
        !self.halted && 11 <= self.base.tree.free_nodes()
    }
    /// Add free blocks to the catalog file, as macOS does when it is full.
    fn enlarge_catalog(&mut self) -> Result<()> {
        check(!self.dirty)?;
        let base = &self.base;
        let tree = &base.tree;
        let unit = tree.node_size() / BS;
        let room = (tree.most_nodes() - tree.total_nodes()) * unit;
        let mut want = (tree.total_nodes() * unit / 4)
            .clamp(256, 16384)
            .min(self.free / 8)
            .min(room);
        // The end of the last piece, so that growth can continue it.
        let extents = &base.header[288..352];
        let used = (0..64)
            .step_by(8)
            .take_while(|p| n(extents, p + 4) > 0)
            .last();
        let used = used.ok_or_else(|| Error::other("Empty catalog"))?;
        let next = n(extents, used) + n(extents, used + 4);
        let blocks = n(&base.header, 44);
        let free = |b: u32| base.bitmap[b as usize / 8] & (128 >> (b % 8)) == 0;
        let mut place = None;
        while place.is_none() && want >= 8 * unit {
            let want_now = (want / unit * unit) as u32;
            if next + want_now < blocks && (next..next + want_now).all(free) {
                place = Some((next, want_now));
            } else if used < 56 {
                let mut run = 0;
                for b in 1..blocks - 1 {
                    run = if free(b) { run + 1 } else { 0 };
                    if run == want_now {
                        place = Some((b + 1 - run, run));
                        break;
                    }
                }
            }
            want /= 2;
        }
        let (start, len) = place.ok_or_else(|| Error::other("No free space in one piece"))?;
        self.extension = Some((start, len));
        self.free -= len as usize;
        self.dirty = true;
        self.checkpoint().inspect_err(|_| {
            self.extension = None;
            self.free += len as usize;
            self.dirty = false;
        })
    }
    /// The size to show, which includes an announced one.
    fn size(&self, id: u32) -> usize {
        let real = self.objects.get(&id).map_or(0, |e| e.data.len());
        self.announced.get(&id).map_or(real, |s| real.max(*s))
    }
    /// Blocks that files being written still need, except for the given one.
    fn reserved(&self, except: u32) -> usize {
        self.announced
            .iter()
            .filter(|(id, _)| **id != except)
            .filter_map(|(id, size)| {
                let e = self.objects.get(id)?;
                Some(size.div_ceil(BS).saturating_sub(e.blocks()))
            })
            .sum()
    }
    /// Keep a larger size in mind for a file that is open.
    fn announce(&mut self, id: u32, size: usize) -> Option<()> {
        let e = self.objects.get(&id)?;
        if e.dir || e.locked {
            return None;
        }
        if size.div_ceil(BS) - e.blocks() > self.free.saturating_sub(self.reserved(id)) {
            return None;
        }
        self.announced.insert(id, size);
        self.objects.get_mut(&id)?.modified = now();
        self.dirty = true;
        Some(())
    }
    fn opened(&mut self, id: u32) {
        *self.opens.entry(id).or_insert(0) += 1;
    }
    fn closed(&mut self, id: u32) {
        let Some(count) = self.opens.get_mut(&id) else {
            return;
        };
        *count -= 1;
        if *count > 0 {
            return;
        }
        self.opens.remove(&id);
        if let Some(size) = self.announced.remove(&id) {
            let real = self.objects.get(&id).map_or(usize::MAX, |e| e.data.len());
            if size > real && self.resize(id, size, false).is_none() {
                eprintln!("No room for the announced size of a file");
            }
        }
    }
    /// Replacements go to free blocks while the old ones stay allocated until the
    /// save. Save early if that frees enough, otherwise report a full disk.
    fn admit(&mut self, extra: usize, id: u32) -> Option<()> {
        if extra == 0 {
            return Some(());
        }
        for retry in [false, true] {
            if retry && (!self.dirty || self.checkpoint().is_err()) {
                return None;
            }
            let free = n(&self.base.header, 48) as usize;
            if self.replacing + extra + self.reserved(id) <= free {
                return Some(());
            }
        }
        None
    }
    fn create(&mut self, path: &str, dir: bool) -> Option<u32> {
        let (parent, name) = self.target(path)?;
        if !self.catalog_admits() {
            return None;
        }
        self.grown += 1;
        if self.child(parent, &name).is_some() || self.objects.len() >= MAX_ENTRIES {
            return None;
        }
        let id = self.next;
        self.next = self.next.checked_add(1)?;
        let t = now();
        self.names.insert((parent, folded(&name)), id);
        self.objects.insert(
            id,
            Item {
                parent,
                name,
                dir,
                created: t,
                modified: t,
                data: Content::default(),
                changed: true,
                ..Default::default()
            },
        );
        self.objects.get_mut(&parent)?.modified = t;
        self.dirty = true;
        Some(id)
    }
    fn resize(&mut self, id: u32, size: usize, allocation: bool) -> Option<()> {
        let e = self.objects.get(&id)?;
        if e.dir || e.locked {
            return None;
        }
        let blocks = size.div_ceil(BS);
        let spare = self.free.saturating_sub(self.reserved(id));
        if blocks > spare + e.blocks() {
            return None;
        }
        if allocation && size >= e.data.len() {
            return Some(());
        }
        let changed = size != e.data.len();
        if size > e.data.len() {
            // A partly used last block is replaced along with the growth.
            let extra = blocks - e.blocks() + usize::from(e.data.len() % BS != 0);
            self.admit(extra, id)?;
        }
        let e = self.objects.get_mut(&id)?;
        let prior = e.blocks();
        let pending = e.data.pending();
        if changed {
            e.data.resize(size).ok()?;
        }
        self.free = self.free + prior - blocks;
        self.replacing = self.replacing + e.data.pending() - pending;
        if changed {
            e.changed = true;
            self.free += std::mem::take(&mut e.slack);
        }
        e.modified = now();
        self.dirty = true;
        Some(())
    }
    fn write(
        &mut self,
        id: u32,
        offset: usize,
        bytes: &[u8],
        append: bool,
        constrained: bool,
    ) -> Option<usize> {
        let e = self.objects.get(&id)?;
        if e.dir || e.locked {
            return None;
        }
        let old = e.data.len();
        let whole = self.size(id);
        let start = if append { whole } else { offset };
        let count = if constrained {
            bytes.len().min(whole.saturating_sub(start))
        } else {
            bytes.len()
        };
        if count == 0 {
            return Some(0);
        }
        let end = start.checked_add(count)?;
        if end > old {
            self.resize(id, end, false)?;
        }
        let data = &self.objects[&id].data;
        let extra = (start / BS..end.div_ceil(BS))
            .filter(|&i| data.retained(i).is_some())
            .count();
        if self.admit(extra, id).is_none() {
            if end > old {
                self.resize(id, old, false);
            }
            return None;
        }
        let e = self.objects.get_mut(&id)?;
        let pending = e.data.pending();
        e.changed = true;
        self.free += std::mem::take(&mut e.slack);
        e.data.write(start, &bytes[..count]).ok()?;
        self.replacing = self.replacing + e.data.pending() - pending;
        e.modified = now();
        self.dirty = true;
        self.written += count;
        if let Err(e) = self.place(id) {
            eprintln!("Writing ahead is not possible: {e}");
        }
        Some(count)
    }
    /// Send longer stretches of new data to free blocks ahead of the save.
    fn place(&mut self, id: u32) -> Result<()> {
        let data = &mut self.objects.get_mut(&id).unwrap().data;
        let map = &self.base.bitmap;
        for (mut at, mut len) in data.stretches(self.step) {
            while len > 0 {
                let least = len.min(self.step / 4).max(1) as u32;
                let most = len.min(self.step) as u32;
                let Some((block, found)) = self.search.take(map, least, most) else {
                    return Ok(());
                };
                if self.early.is_none() {
                    let disk = (*self.base.disk).clone();
                    self.early = Some(Arc::new(crate::early::Early::new(disk)?));
                }
                let found = found as usize;
                data.place(self.early.as_ref().unwrap(), at, found, block);
                self.written = self.written.saturating_sub(found * BS);
                (at, len) = (at + found, len - found);
            }
        }
        Ok(())
    }
    pub fn read(&self, id: u32, off: usize, dst: &mut [u8]) -> Option<usize> {
        let e = self.objects.get(&id)?;
        if e.dir {
            return None;
        }
        let count = dst.len().min(self.size(id).saturating_sub(off));
        let real = count.min(e.data.len().saturating_sub(off));
        if real > 0 {
            e.data.read(off, &mut dst[..real]).ok()?;
        }
        dst[real..count].fill(0);
        Some(count)
    }
    fn may_remove(&self, id: u32) -> bool {
        // Never leave the attributes of a deleted file behind. They go along with it if
        // the tree they are in can be read.
        let marked = |r: &Vec<u8>| crate::nodes::w(r, 2) & 0x000c != 0;
        if self.original.get(&id).is_some_and(marked) && self.attributes().is_none() {
            return false;
        }
        id >= 16
            && self.movable(id)
            && self.objects[&id].hidden == 0
            && self
                .names
                .range((id, Vec::new())..)
                .next()
                .is_none_or(|((p, _), _)| *p != id)
    }
    fn attributes(&self) -> Option<&crate::attributes::Attributes> {
        self.base.attributes.as_ref()
    }
    /// Blocks of the resource fork and of large attributes.
    fn baggage(&self, id: u32) -> usize {
        let Some(row) = self.original.get(&id) else {
            return 0;
        };
        let fork = if row.len() == 248 { n(row, 180) } else { 0 };
        fork as usize + self.attributes().map_or(0, |a| a.blocks(id))
    }
    /// Neither the entry nor the folder it is in is locked.
    fn movable(&self, id: u32) -> bool {
        self.objects.get(&id).is_some_and(|e| {
            !e.locked && !e.pinned && !self.objects.get(&e.parent).is_some_and(|p| p.locked)
        })
    }
    fn remove(&mut self, id: u32) -> Option<()> {
        if !self.may_remove(id) {
            return None;
        }
        let baggage = self.baggage(id);
        let e = self.objects.remove(&id)?;
        self.names.remove(&(e.parent, folded(&e.name)));
        self.free += e.blocks() + e.slack + baggage;
        if e.changed {
            self.replacing -= e.data.pending();
        }
        self.objects.get_mut(&e.parent)?.modified = now();
        self.dirty = true;
        Some(())
    }
    fn rename(&mut self, id: u32, path: &str, replace: bool) -> Option<()> {
        if id < 16 || !self.movable(id) || !self.catalog_admits() {
            return None;
        }
        let (parent, name) = self.target(path)?;
        let old = self.objects.get(&id)?.parent;
        let mut p = parent;
        while p != 2 {
            if p == id {
                return None;
            }
            p = self.objects.get(&p)?.parent;
        }
        if let Some(other) = self.child(parent, &name) {
            if other != id {
                if !replace || self.objects[&other].dir || self.objects[&id].dir {
                    return None;
                }
                self.remove(other)?;
            }
        }
        let e = self.objects.get_mut(&id)?;
        self.names.remove(&(old, folded(&e.name)));
        self.names.insert((parent, folded(&name)), id);
        e.name = name;
        e.raw = None;
        self.grown += 1;
        e.parent = parent;
        let t = now();
        self.objects.get_mut(&old)?.modified = t;
        self.objects.get_mut(&parent)?.modified = t;
        self.dirty = true;
        Some(())
    }
    pub fn info(&self, id: u32) -> Option<[u64; 6]> {
        let e = self.objects.get(&id)?;
        Some([
            e.dir as u64 | (e.locked as u64) << 1,
            self.size(id) as u64,
            id as u64,
            if e.created == 0 {
                0
            } else {
                (i64::from(e.created) - 2082844800) as u64
            },
            if e.modified == 0 {
                0
            } else {
                (i64::from(e.modified) - 2082844800) as u64
            },
            (self.size(id).div_ceil(BS) * 8) as u64,
        ])
    }
    pub fn list(&self, id: u32) -> Option<Vec<(u32, CString)>> {
        let e = self.objects.get(&id)?;
        if !e.dir {
            return None;
        }
        let mut out = vec![];
        if id != 2 {
            out.push((id, CString::new(".").ok()?));
            out.push((e.parent, CString::new("..").ok()?));
        }
        for ((parent, _), &i) in self.names.range((id, Vec::new())..) {
            if *parent != id {
                break;
            }
            out.push((i, CString::new(self.objects[&i].name.as_str()).ok()?));
        }
        Some(out)
    }
    pub fn stats(&self) -> [u64; 3] {
        [
            4096,
            n(&self.base.header, 44) as u64,
            self.free.saturating_sub(self.reserved(0)) as u64,
        ]
    }
    /// Take the entries that can be changed here out of the catalog.
    fn import(
        volume: Volume,
        mut base: Base,
        journal: (u64, Vec<u8>),
        vault: &Path,
    ) -> Result<Self> {
        let tree = &mut base.tree;
        let root = &volume.items[&2];
        let label = root.name.to_string_lossy().into_owned();
        let mac = |v: i64| if v == 0 { 0 } else { (v + 2082844800) as u32 };
        let top = Item {
            dir: true,
            created: mac(root.created),
            modified: mac(root.modified),
            ..Default::default()
        };
        let mut objects = BTreeMap::from([(2, top)]);
        let mut names = BTreeMap::new();
        let mut original = BTreeMap::new();
        let mut todo = vec![2u32];
        let mut roots = 0;
        let mut omitted = 0;
        while let Some(parent) = todo.pop() {
            for &id in volume.children.get(&parent).into_iter().flatten() {
                let e = &volume.items[&id];
                let name = e.name.to_str().map_err(Error::other)?.to_string();
                if parent == 2 && crate::names::system(&name) {
                    continue;
                }
                let disk_name = e
                    .raw
                    .clone()
                    .unwrap_or_else(|| crate::names::from_windows(&name));
                if volume.find_child(parent, &name) != Some(id)
                    || !tree.complete(parent, &disk_name, id, e.dir)
                {
                    // Two names that Windows cannot tell apart, or a record without
                    // its counterpart. The rows stay in the tree as they are.
                    omitted += 1;
                    objects.get_mut(&parent).unwrap().hidden += 1;
                    continue;
                }
                check(id >= 16 && !objects.contains_key(&id) && objects.len() < MAX_ENTRIES)?;
                let row = tree.detach(parent, &disk_name, id, e.dir)?;
                // Locked in the Finder, or immutable, append-only or restricted by
                // chflags. Archived, nodump, opaque and tracked do not limit changes.
                let flags = crate::nodes::w(&row, 2);
                let locked = row[40] & !1 != 0
                    || row[41] & !(1 | 8 | 0x40) != 0
                    || (!e.dir && flags & 0x21 != 0);
                // Folders that are hard linked or contain such a link.
                let pinned = e.dir && flags & 0x60 != 0;
                let hidden = volume.hidden.get(&id).copied().unwrap_or(0);
                if parent == 2 {
                    roots += 1;
                }
                if e.dir {
                    let shown = volume.children.get(&id).map_or(0, Vec::len);
                    check(n(&row, 4) as usize == shown + hidden as usize)?;
                    todo.push(id);
                }
                let len = usize::try_from(e.fork.size).map_err(Error::other)?;
                let slack = e.fork.blocks as usize - len.div_ceil(BS);
                if !e.dir {
                    let extents: u64 = (104..168).step_by(8).map(|p| n(&row, p + 4) as u64).sum();
                    check(extents <= e.fork.blocks as u64)?;
                }
                let data = Content::stored(base.disk.clone(), e.fork.clone());
                check(names.insert((parent, folded(&name)), id).is_none())?;
                let (created, modified) = (n(&row, 12), n(&row, 16));
                original.insert(id, row);
                objects.insert(
                    id,
                    Item {
                        parent,
                        name,
                        dir: e.dir,
                        created,
                        modified,
                        data,
                        changed: false,
                        raw: e.raw.clone(),
                        locked,
                        pinned,
                        hidden,
                        slack,
                    },
                );
            }
        }
        if omitted > 0 {
            eprintln!("Left out {omitted} entries that cannot be edited here");
        }
        tree.subtract_root(roots)?;
        Ok(Self {
            label,
            objects,
            names,
            original,
            next: n(&base.header, 64),
            free: n(&base.header, 48) as usize,
            dirty: false,
            halted: false,
            replacing: 0,
            grown: 0,
            extension: None,
            opens: BTreeMap::new(),
            announced: BTreeMap::new(),
            accumulated: 0,
            pace: base.layout.room().min(16 << 20),
            written: 0,
            batch: 16 << 20,
            journal,
            vault: vault.to_path_buf(),
            checked: SystemTime::now(),
            early: None,
            search: crate::early::Search::new(n(&base.header, 52)),
            step: 1024,
            base,
        })
    }
    /// Work out everything a save has to write and hand it over piece by piece.
    fn render(&self, mut write: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<()> {
        let base = &self.base;
        let mut h = base.header;
        let mut bitmap = base.bitmap.clone();
        let mut tree = base.tree.clone();
        let mut catalog_spans = base.layout.metadata[2].clone();
        if let Some((start, len)) = self.extension {
            for b in start..start + len {
                let (byte, mask) = (&mut bitmap[b as usize / 8], 128 >> (b % 8));
                check(*byte & mask == 0)?;
                *byte |= mask;
            }
            let last = (288..352)
                .step_by(8)
                .take_while(|p| n(&h, p + 4) > 0)
                .last()
                .ok_or_else(|| Error::other("Empty catalog"))?;
            if n(&h, last) + n(&h, last + 4) == start {
                let count = n(&h, last + 4);
                put(&mut h, last + 4, count + len);
            } else {
                check(last < 344)?;
                put(&mut h, last + 8, start);
                put(&mut h, last + 12, len);
            }
            let total = n(&h, 284) + len;
            put(&mut h, 284, total);
            h[272..280].copy_from_slice(&(total as u64 * BS as u64).to_be_bytes());
            let at = start as u64 * BS as u64;
            catalog_spans.push((at, at + len as u64 * BS as u64));
            tree.enlarge(len / (tree.node_size() / BS) as u32)?;
        }
        let mut overflow = base.overflow.clone();
        let mut release = Vec::new();
        // Clear all replaced data extents only after planning their successors.
        // Unchanged blocks of a changed file stay where they are.
        let mut retained = BTreeMap::<u32, u32>::new();
        let mut gone = std::collections::BTreeSet::new();
        for (&id, old) in &self.original {
            let entry = self.objects.get(&id);
            if entry.is_none() {
                gone.insert(id);
            }
            if old.len() != 248 || entry.is_some_and(|e| !e.changed) {
                continue;
            }
            for (at, kind) in [(88, 0), (168, 255)] {
                // A changed file keeps its resource fork.
                if kind == 255 && !gone.contains(&id) {
                    continue;
                }
                let blocks = n(old, at + 12);
                let mut inline = 0u32;
                for p in (at + 16..at + 80).step_by(8) {
                    let len = n(old, p + 4);
                    if len > 0 {
                        check(len <= blocks - inline)?;
                        inline += len;
                        release.push((n(old, p), len));
                    }
                }
                release.extend(overflow.remove(id, kind, inline, blocks)?);
            }
        }
        if let Some(attributes) = base.attributes.as_ref().filter(|_| !gone.is_empty()) {
            for &id in &gone {
                release.extend(attributes.extents(id));
            }
            for (pos, page) in attributes.remove(&gone)? {
                write(pos, &page)?;
            }
        }
        let mut hint = n(&h, 52);
        for e in self.objects.values() {
            for (block, len) in e.data.placed_blocks() {
                for b in block..block + len {
                    let (byte, mask) = (&mut bitmap[b as usize / 8], 128 >> (b % 8));
                    check(*byte & mask == 0)?;
                    *byte |= mask;
                }
                hint = self.search.hint();
            }
        }
        let mut files = n(&h, 32);
        let mut folders = n(&h, 36);
        for row in self.original.values() {
            if row.len() == 88 {
                folders = folders
                    .checked_sub(1)
                    .ok_or_else(|| Error::other("Folder count"))?;
            } else {
                files = files
                    .checked_sub(1)
                    .ok_or_else(|| Error::other("File count"))?;
            }
        }
        let mut counts = BTreeMap::new();
        for (&id, e) in &self.objects {
            if id != 2 {
                *counts.entry(e.parent).or_insert(0u32) += 1;
            }
        }
        tree.update_root(*counts.get(&2).unwrap_or(&0), self.objects[&2].modified)?;
        for (&id, e) in self.objects.range(16..) {
            let s = e.disk_name();
            let k = key(e.parent, &s);
            let mut row = k.clone();
            let mut data = vec![0; if e.dir { 88 } else { 248 }];
            short(&mut data, 0, if e.dir { 1 } else { 2 });
            put(&mut data, 8, id);
            for (pos, value) in [
                (12, e.created),
                (16, e.modified),
                (20, e.modified),
                (24, e.modified),
                (32, 501),
                (36, 20),
            ] {
                put(&mut data, pos, value)
            }
            short(&mut data, 42, if e.dir { 0o40755 } else { 0o100644 });
            if let Some(old) = self.original.get(&id) {
                data.copy_from_slice(old);
                put(&mut data, 12, e.created);
                if n(old, 16) != e.modified {
                    put(&mut data, 16, e.modified);
                    put(&mut data, 20, e.modified);
                }
            }
            if e.dir {
                folders += 1;
                put(&mut data, 4, *counts.get(&id).unwrap_or(&0) + e.hidden);
            } else {
                files += 1;
                if e.changed {
                    if !self.original.contains_key(&id) {
                        short(&mut data, 2, 2);
                    }
                    data[88..168].fill(0);
                    data[88..96].copy_from_slice(&(e.data.len() as u64).to_be_bytes());
                    put(&mut data, 100, e.blocks() as u32);
                    let mut runs = Vec::<(u32, u32)>::new();
                    for index in 0..e.blocks() {
                        let block = if let Some(physical) = e.data.retained(index) {
                            if let Some((_, end)) = retained
                                .range_mut(..physical)
                                .next_back()
                                .filter(|(_, end)| **end == physical)
                            {
                                *end += 1;
                            } else {
                                check(retained.insert(physical, physical + 1).is_none())?;
                            }
                            physical
                        } else if let Some(block) = e.data.placed(index) {
                            block
                        } else {
                            let block = allocate(&mut bitmap, n(&h, 44), hint)?;
                            hint = block + 1;
                            block
                        };
                        if let Some((a, len)) =
                            runs.last_mut().filter(|(a, len)| *a + *len == block)
                        {
                            let _ = a;
                            *len += 1;
                        } else {
                            runs.push((block, 1));
                        }
                    }
                    overflow.add(id, &runs)?;
                    let mut logical = 0;
                    let mut page = vec![0u8; (e.blocks() * BS).min(1 << 20)];
                    for (j, (start, len)) in runs.into_iter().enumerate() {
                        let bytes = len as usize * BS;
                        let mut off = 0;
                        while off < bytes {
                            let block = start as usize + off / BS;
                            // On the volume already, from before or sent ahead.
                            let there = |k: usize| {
                                let b = block + k;
                                base.bitmap[b / 8] & (128 >> (b % 8)) != 0
                                    || e.data.placed(logical / BS + k).is_some()
                            };
                            let old = there(0);
                            let mut take = BS;
                            while off + take < bytes && take < page.len() && there(take / BS) == old
                            {
                                take += BS;
                            }
                            let actual = take.min(e.data.len() - logical);
                            if !old {
                                e.data.read(logical, &mut page[..actual])?;
                                page[actual..take].fill(0);
                                write(start as u64 * BS as u64 + off as u64, &page[..take])?;
                            }
                            logical += actual;
                            off += take;
                        }
                        if j < 8 {
                            put(&mut data, 104 + 8 * j, start);
                            put(&mut data, 108 + 8 * j, len);
                        }
                    }
                }
            }
            row.extend(data);
            let mut thread = key(id, "");
            thread.extend([0, if e.dir { 3 } else { 4 }, 0, 0]);
            thread.extend(&k[2..]);
            tree.add_pair(row, thread)?;
        }
        // Allocate replacements before freeing old data. Never reuse a live block.
        let extra = overflow.render_tree()?;
        // Write a part of a metadata file, which may lie in several pieces.
        let spread = |write: &mut dyn FnMut(u64, &[u8]) -> Result<()>,
                      which: usize,
                      at: u64,
                      bytes: &[u8]|
         -> Result<()> {
            let spans = if which == 2 {
                &catalog_spans
            } else {
                &base.layout.metadata[which]
            };
            for (i, page) in bytes.chunks(BS).enumerate() {
                write(crate::storage::place(spans, at + (i * BS) as u64)?.0, page)?;
            }
            Ok(())
        };
        if let Some(bytes) = extra {
            spread(&mut write, 1, 0, &bytes)?;
        }
        for (start, len) in release {
            check(start > 0 && start as u64 + (len as u64) < n(&h, 44) as u64)?;
            for block in start..start + len {
                let byte = &mut bitmap[block as usize / 8];
                let mask = 128 >> (block % 8);
                check(*byte & mask != 0)?;
                if retained
                    .range(..=block)
                    .next_back()
                    .is_none_or(|(_, end)| *end <= block)
                {
                    *byte &= !mask;
                }
            }
        }
        check(
            bitmap
                .iter()
                .map(|b| b.count_zeros() as usize)
                .sum::<usize>()
                == self.free,
        )?;
        // New blocks are written as a whole, before the commit, like file data.
        let mut fresh = vec![0; self.extension.map_or(0, |e| e.1 as usize * BS)];
        let known = tree.total_nodes() * tree.node_size() - fresh.len();
        for (id, node) in tree.edit()? {
            let at = id as usize * node.len();
            if at >= known {
                fresh[at - known..][..node.len()].copy_from_slice(&node);
                continue;
            }
            spread(&mut write, 2, id as u64 * node.len() as u64, &node)?;
        }
        for (i, part) in fresh.chunks(1 << 20).enumerate() {
            let start = self.extension.unwrap().0 as u64 * BS as u64;
            write(start + ((i as u64) << 20), part)?;
        }
        for (i, chunk) in bitmap.chunks(BS).enumerate() {
            let at = i * BS;
            if chunk == &base.bitmap[at..at + chunk.len()] {
                continue;
            }
            let mut full = [0; BS];
            if chunk.len() != BS {
                let pos = crate::storage::place(&base.layout.metadata[0], at as u64)?.0;
                base.disk.read(pos, &mut full)?;
            }
            full[..chunk.len()].copy_from_slice(chunk);
            spread(&mut write, 0, at as u64, &full)?;
        }
        // The journal stays valid under this name only. macOS drops it, and with it the
        // repair of an interrupted commit, under any other.
        h[8..12].copy_from_slice(SIGNATURE);
        let writes = n(&h, 68) + 1;
        for (pos, val) in [
            (16, now()),
            (32, files),
            (36, folders),
            (48, self.free as u32),
            (52, hint),
            (64, self.next),
            (68, writes),
        ] {
            put(&mut h, pos, val)
        }
        write(n(&h, 44) as u64 * 4096 - 1024, &h)?;
        write(1024, &h)
    }
    pub fn open(disk: Disk, vault: &Path) -> Result<Self> {
        Self::assemble(disk, vault, None)
    }
    /// A known allocation map saves reading it again at every save. On a large volume
    /// it has many megabytes. The proposed pages are laid over it.
    fn assemble(disk: Disk, vault: &Path, known: Option<&[u8]>) -> Result<Self> {
        let mut h = [0; 512];
        disk.read(1024, &mut h)?;
        if n(&h, 4) & 0x2900 == 0x2000 {
            return Err(Error::other(crate::journal::NOT_EJECTED));
        }
        if n(&h, 4) & 0x2000 == 0 {
            return Err(Error::other(
                "Writing needs a journal. Turn it on in Disk Utility on a Mac",
            ));
        }
        if &h[8..12] != SIGNATURE {
            return Err(Error::other(
                "Another program has written to this drive. Connect it to a Mac once and eject it there",
            ));
        }
        let layout = crate::direct::Layout::parse(&disk, &h)?;
        // Two independent readers of the catalog, side by side.
        let quick = disk.buffered();
        let other = disk.buffered();
        let (volume, tree) = std::thread::scope(|scope| {
            let volume = scope.spawn(|| Volume::load(other));
            let tree = Catalog::from_disk(
                &quick,
                &layout.metadata[2],
                layout.catalog_size,
                layout.catalog_nodes,
            );
            (volume.join(), tree)
        });
        let volume = volume.map_err(|_| Error::other("Volume check failed"))??;
        let tree = tree?;
        // Hidden records count as well. A reused ID would join two objects.
        check(
            tree.ids()
                .all(|id| id == 2 || (16..n(&h, 64)).contains(&id)),
        )?;
        if tree.counts() != (n(&h, 32), n(&h, 36)) {
            return Err(Error::other(
                "The file counts on this drive are wrong. Repair the drive on a Mac first",
            ));
        }
        let mut journal = vec![0; 512];
        disk.read(layout.journal.0, &mut journal)?;
        let mut bitmap = vec![0; n(&h, 44) as usize / 8];
        if let Some(known) = known {
            check(known.len() == bitmap.len())?;
            bitmap.copy_from_slice(known);
            let mut at = 0;
            for &(from, to) in &layout.metadata[0] {
                let len = ((to - from) as usize).min(bitmap.len() - at);
                disk.patch(from, &mut bitmap[at..at + len]);
                at += len;
            }
            check(at == bitmap.len())?;
        } else {
            crate::storage::read_spans(&disk, &layout.metadata[0], 0, &mut bitmap)?;
        }
        check(bitmap.iter().map(|b| b.count_zeros()).sum::<u32>() == n(&h, 48))?;
        let overflow = crate::extents::Extents::load_tree(&quick, &layout.metadata[1])?;
        let attributes = if layout.metadata[3].is_empty() {
            None
        } else {
            crate::attributes::Attributes::load(&quick, &layout.metadata[3])
                .inspect_err(|e| {
                    eprintln!("Files with attributes cannot be deleted on this volume: {e}")
                })
                .ok()
        };
        layout.validate_owners(&h, &bitmap, &tree, &overflow, attributes.as_ref())?;
        let journal = (layout.journal.0, journal);
        let base = Base {
            disk: Arc::new(disk),
            header: h,
            bitmap,
            layout,
            tree,
            overflow,
            attributes,
        };
        Self::import(volume, base, journal, vault)
    }
    /// The device still holds what this session last read or wrote there.
    fn probe(&self) -> Result<()> {
        let base = &self.base;
        let disk = &base.disk;
        for (pos, expected) in [
            (1024, &base.header[..]),
            (disk.size - 1024, &base.header[..]),
            (self.journal.0, &self.journal.1[..]),
        ] {
            let mut found = [0; 512];
            disk.read(pos, &mut found)?;
            // The alternate header may lag behind. Only its geometry is fixed.
            let same = if pos == disk.size - 1024 {
                found[..4] == expected[..4] && found[40..48] == expected[40..48]
            } else {
                found == expected
            };
            if !same {
                return Err(Error::other("The volume changed outside this session"));
            }
        }
        Ok(())
    }
    /// The PC may have slept, and the drive may have been at a Mac in the meantime.
    /// Nothing may go to blocks that were free before. By the clock, because that is
    /// the only thing that moves on during sleep.
    fn current(&mut self) -> bool {
        let now = SystemTime::now();
        if now
            .duration_since(self.checked)
            .is_ok_and(|d| d.as_secs() < 5)
        {
            return !self.halted;
        }
        match self.probe() {
            Ok(()) => self.checked = now,
            Err(e) => {
                eprintln!("{e}");
                self.halted = true;
            }
        }
        !self.halted
    }
    fn agrees(&self, next: &Self) -> Result<()> {
        // Exactly the attributes of removed objects are gone.
        check(self.attributes().is_some() == next.attributes().is_some())?;
        if let Some((old, new)) = self.attributes().zip(next.attributes()) {
            let gone = || {
                self.original
                    .keys()
                    .filter(|id| !self.objects.contains_key(id))
            };
            check(
                gone().all(|id| !new.holds(*id))
                    && old.records() - new.records()
                        == gone().map(|id| old.count(*id)).sum::<u32>(),
            )?;
        }
        check(
            next.next == self.next
                && next.names == self.names
                && next.free == self.free
                && next.objects.len() == self.objects.len()
                && self.objects.iter().all(|(id, a)| {
                    *id == 2
                        || next.objects.get(id).is_some_and(|b| {
                            a.parent == b.parent
                                && a.dir == b.dir
                                && a.created == b.created
                                && a.modified == b.modified
                                && a.data.len() == b.data.len()
                                && a.disk_name() == b.disk_name()
                                && (a.locked, a.pinned, a.hidden, a.slack)
                                    == (b.locked, b.pinned, b.hidden, b.slack)
                        })
                }),
        )
    }
    fn prepare(&self) -> Result<(crate::direct::Prepared, Self)> {
        self.probe()?;
        let base = &self.base;
        let mut txn =
            crate::direct::Transaction::begin(&base.disk, &base.header, &base.bitmap, &self.vault)?;
        for e in self.objects.values() {
            for (block, len) in e.data.placed_blocks() {
                txn.claim(block as u64 * BS as u64, len as u64 * BS as u64)?;
            }
        }
        self.render(|off, data| txn.append(off, data))?;
        let mut next = None;
        let prepared = txn.prepare(|proposed| {
            let session = Self::assemble(proposed, &self.vault, Some(&base.bitmap))?;
            self.agrees(&session)?;
            next = Some(session);
            Ok(())
        })?;
        Ok((prepared, next.unwrap()))
    }
    fn publish(&mut self) -> Result<()> {
        if let Some(early) = &self.early {
            // What was sent ahead is no longer in memory, so there is no second try.
            early.drain().inspect_err(|_| self.halted = true)?;
        }
        let begun = std::time::Instant::now();
        let (prepared, mut next) = match self.prepare() {
            Ok(both) => both,
            Err(e) => {
                took(begun);
                // The volume is unchanged. Keep the session unless the device is gone
                // or a descriptor could not be cleared.
                self.halted = self.probe().is_err() || self.vault.join("pending.bin").exists();
                return Err(e);
            }
        };
        self.halted = true;
        prepared.publish()?;
        // The checked session reads from the disk now. Only the journal has moved on.
        next.base.disk.read(next.journal.0, &mut next.journal.1)?;
        check(next.journal.1[8..16] == next.journal.1[16..24])?;
        next.probe()?;
        next.opens = std::mem::take(&mut self.opens);
        next.announced = std::mem::take(&mut self.announced);
        next.early = self.early.take();
        next.step = self.step;
        // Large volumes take longer to check. Save them in larger steps.
        let millis = begun.elapsed().as_millis() as usize;
        took(begun);
        next.batch = (millis * 100_000).clamp(16 << 20, 256 << 20);
        let old = std::mem::replace(self, next);
        std::thread::spawn(move || drop(old));
        Ok(())
    }
    fn resolve(disk: Disk, vault: &Path) -> Result<()> {
        let outcome = crate::direct::recover(&disk, vault)?;
        Self::open(disk, vault)?;
        crate::direct::retire(vault, outcome)?;
        eprintln!("Recovery finished: {outcome:?}");
        Ok(())
    }
    fn checkpoint(&mut self) -> Result<()> {
        if self.halted {
            return Err(Error::other("Saving stopped after an error"));
        }
        if !self.dirty {
            return self.probe().inspect_err(|_| self.halted = true);
        }
        self.publish()
    }
    /// Save when enough has changed since the last time.
    fn pace(&mut self, amount: usize) -> u32 {
        self.accumulated = self.accumulated.saturating_add(amount);
        if self.accumulated >= self.pace || self.written >= self.batch {
            if let Err(e) = self.checkpoint() {
                eprintln!("Saving failed: {e}");
                return self.failure();
            }
        }
        0
    }
    /// The session survives a save that changed nothing. Report a full disk then, and a
    /// device error once it has stopped.
    fn failure(&self) -> u32 {
        if self.halted {
            0xc0000185
        } else {
            0xc000007f
        }
    }
}
/// Child process of the service, one per volume. The drive arrives as standard input.
/// The service has opened it and checked that writing is allowed.
pub fn serve(args: &[String]) -> Result<()> {
    use crate::service::Mode;
    let [mode, _, base, size, letter, events, parent, scope, vault] = args else {
        return Err(Error::other("Not for direct use"));
    };
    let mode = Mode::parse(mode).ok_or_else(|| Error::other("Unknown mode"))?;
    let number = |s: &str| s.parse::<u64>().map_err(Error::other);
    check(letter.len() == 1 && (b'H'..=b'Z').contains(&letter.as_bytes()[0]))?;
    let letter = letter.as_bytes()[0];
    let disk = Disk::handed(
        number(&args[1])? as u32,
        number(base)?,
        number(size)?,
        mode != Mode::Read,
    )?;
    let vault = Path::new(vault);
    if mode != Mode::Read {
        let mut h = [0; 512];
        disk.read(1024, &mut h)?;
        let name = crate::service::vault_name(&h, disk.size);
        check(name.is_some() && vault.file_name().and_then(|n| n.to_str()) == name.as_deref())?;
    }
    let mount = |label: &str| {
        let status = unsafe {
            if crate::load_winfsp() < 0 {
                return Err(Error::other("WinFsp is not installed"));
            }
            crate::serve_volume(
                (mode == Mode::Write).into(),
                letter,
                (scope == "global").into(),
                crate::service::wide(label).as_ptr(),
                crate::service::wide(events).as_ptr(),
                parent.parse().map_err(Error::other)?,
                crate::tell,
            )
        };
        if status != 0 {
            return Err(Error::other(format!("Windows status {status:x}")));
        }
        Ok(())
    };
    match mode {
        Mode::Read => {
            let mut header = [0; 512];
            disk.read(1024, &mut header)?;
            let _ = SEEN.set((disk.clone(), header));
            let volume = Volume::load(crate::journal::replayed(disk)?)?;
            let label = volume.items[&2].name.to_string_lossy().into_owned();
            crate::show(volume);
            mount(&label)
        }
        Mode::Enroll => {
            check(!vault.join("pending.bin").exists())?;
            Session::open(disk.clone(), vault)?;
            crate::direct::copy_metadata(&disk, vault)
        }
        Mode::Recover => Session::resolve(disk, vault),
        Mode::Write => {
            check(!vault.join("pending.bin").exists())?;
            let session = Session::open(disk, vault)?;
            crate::direct::discard_unfinished(vault)?;
            let label = session.label.clone();
            let shared = Shared {
                session: Mutex::new(session),
                saves: AtomicUsize::new(0),
            };
            SESSION.set(shared).ok().unwrap();
            mount(&label).inspect_err(|_| {
                // The drive is gone. The service wants to know whether that lost anything.
                if SESSION.get().unwrap().lock().is_ok_and(|s| !s.dirty) {
                    use std::io::Write;
                    let _ = writeln!(std::io::stdout(), "complete");
                }
            })?;
            SESSION.get().unwrap().lock().unwrap().checkpoint()
        }
    }
}
#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;

/// Whether a volume that is served read-only is still as it was.
#[no_mangle]
extern "C" fn unchanged() -> i32 {
    let mut now = [0; 512];
    SEEN.get()
        .is_some_and(|(disk, then)| disk.read(1024, &mut now).is_ok() && now == *then)
        .into()
}

// Single mutation entry point. Returns an NTSTATUS and optionally an object ID or count.
#[no_mangle]
unsafe extern "C" fn change(
    op: u32,
    id: u32,
    p: *const u16,
    len: usize,
    flags: u32,
    off: u64,
    src: *const u8,
    count: u32,
    out: *mut u32,
) -> u32 {
    std::panic::catch_unwind(|| {
        let Some(lock) = SESSION.get() else {
            return 0xc00000a2;
        };
        if matches!(op, 1..=6) {
            CHANGED.store(clock(), Ordering::SeqCst);
        }
        let session = if op == 7 {
            lock.lock_to_save()
        } else {
            lock.lock()
        };
        let Ok(mut s) = session else {
            return 0xc0000185;
        };
        if s.halted || !s.current() {
            return 0xc0000185;
        }
        let path = if p.is_null() {
            String::new()
        } else {
            let Ok(text) = String::from_utf16(std::slice::from_raw_parts(p, len)) else {
                return 0xc0000033;
            };
            text.replace('\\', "/")
        };
        if matches!(op, 2 | 3) && s.objects.get(&id).is_some_and(|e| e.locked) {
            return 0xc0000022;
        }
        match op {
            1 => {
                if s.find(&path).is_some() {
                    return 0xc0000035;
                }
                if off.div_ceil(4096) > s.stats()[2] {
                    return 0xc000007f;
                }
                if !s.catalog_admits() {
                    return 0xc000007f;
                }
                let Some(new_id) = s.create(&path, flags != 0) else {
                    return 0xc0000033;
                };
                *out = new_id;
                return s.pace(65536);
            }
            2 => {
                let bytes = if count == 0 {
                    &[][..]
                } else {
                    if src.is_null() {
                        return 0xc000000d;
                    }
                    std::slice::from_raw_parts(src, count as usize)
                };
                let Some(written) =
                    s.write(id, off as usize, bytes, flags & 1 != 0, flags & 2 != 0)
                else {
                    return 0xc000007f;
                };
                *out = written as u32;
                return s.pace(0);
            }
            3 => {
                let size = off as usize;
                // Explorer gives a copy its full size before the first byte.
                if flags == 0 && s.opens.contains_key(&id) {
                    let real = s.objects.get(&id).map_or(0, |e| e.data.len());
                    if size > real + (1 << 20) {
                        return if s.announce(id, size).is_some() {
                            0
                        } else {
                            0xc000007f
                        };
                    }
                    s.announced.remove(&id);
                }
                if s.resize(id, off as usize, flags != 0).is_none() {
                    return 0xc000007f;
                }
            }
            4 => {
                if !s.movable(id) {
                    return 0xc0000121;
                }
                if !s.may_remove(id) {
                    return 0xc0000101;
                }
            }
            5 => {
                if s.remove(id).is_none() {
                    return 0xc0000022;
                }
                // Deletions change metadata in many places. Commit every 256 of them
                // so that a large folder does not outgrow the journal.
                return s.pace(65536);
            }
            6 => {
                if !s.catalog_admits() {
                    return 0xc000007f;
                }
                if s.rename(id, &path, flags != 0).is_none() {
                    return 0xc0000022;
                }
            }
            7 => {
                if let Err(err) = s.checkpoint() {
                    eprintln!("Checkpoint failed {err}");
                    return s.failure();
                }
            }
            8 => s.closed(id),
            9 => s.opened(id),
            _ => return 0xc000000d,
        }
        0
    })
    .unwrap_or(0xc0000185)
}
fn mac_time(ticks: u64) -> Option<u32> {
    if ticks == 0 {
        return Some(0);
    }
    // FILETIME starts in 1601. HFS+ starts in 1904 and reserves zero here.
    let seconds = (ticks / 10_000_000).checked_sub(11644473600 - 2082844800)?;
    u32::try_from(seconds).ok().filter(|&t| t != 0)
}
#[no_mangle]
extern "C" fn set_times(id: u32, created: u64, modified: u64) -> u32 {
    let (Some(c), Some(m)) = (mac_time(created), mac_time(modified)) else {
        return 0xc000000d;
    };
    let Some(lock) = SESSION.get() else {
        return 0xc00000a2;
    };
    let Ok(mut s) = lock.lock() else {
        return 0xc0000185;
    };
    if s.halted || !s.current() {
        return 0xc0000185;
    }
    let Some(e) = s.objects.get_mut(&id) else {
        return 0xc0000034;
    };
    if e.locked {
        return 0xc0000022;
    }
    if id == 2 && c != 0 {
        return 0xc00000bb;
    }
    if c != 0 {
        e.created = c;
    }
    if m != 0 {
        e.modified = m;
    }
    s.dirty |= c != 0 || m != 0;
    CHANGED.store(clock(), Ordering::SeqCst);
    0
}
#[test]
fn timestamps() {
    assert_eq!(mac_time(0), Some(0));
    assert_eq!(mac_time(116444736000000000), Some(2082844800));
    let epoch = (11644473600u64 - 2082844800) * 10_000_000;
    assert_eq!(mac_time(epoch), None);
    assert_eq!(mac_time(epoch + 10_000_000), Some(1));
    assert_eq!(mac_time(1), None);
    assert_eq!(mac_time(u64::MAX), None);
}
