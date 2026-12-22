//! The contents of one file: blocks on the volume, changed blocks in memory, and
//! changed blocks that have already gone to free blocks of the volume.
use crate::{
    hfs::Fork,
    storage::{check, Disk},
};
use std::{
    collections::BTreeMap,
    io::{Error, Result},
    sync::Arc,
};

#[derive(Default)]
pub struct Content {
    size: usize,
    source: Option<(Arc<Disk>, Fork)>,
    // How much of the source still counts. Shortening a file and growing it again
    // must never show its former end.
    visible: usize,
    pages: BTreeMap<usize, Box<[u8; 4096]>>,
    // None of these blocks is in pages.
    placed: crate::early::Placed,
    // Blocks changed since the last look for stretches.
    fresh: usize,
}
impl Content {
    /// A file as it is on the volume.
    pub fn stored(disk: Arc<Disk>, fork: Fork) -> Self {
        Self {
            size: fork.size as usize,
            visible: fork.size as usize,
            source: Some((disk, fork)),
            ..Self::default()
        }
    }
    /// The block on the volume that still holds this part unchanged.
    pub fn retained(&self, index: usize) -> Option<u32> {
        if self.pages.contains_key(&index)
            || self.placed.find(index).is_some()
            || index * 4096 >= self.visible
            || (self.visible < self.size && (index + 1) * 4096 > self.visible)
        {
            return None;
        }
        let mut at = index;
        for &(start, len) in &self.source.as_ref()?.1.ext {
            if at < len as usize {
                return Some(start + at as u32);
            }
            at -= len as usize;
        }
        None
    }
    /// Blocks the next commit has to write to free space.
    pub fn pending(&self) -> usize {
        let kept = if self.visible < self.size {
            self.visible / 4096
        } else {
            self.visible.div_ceil(4096)
        };
        let replaced = self.pages.range(..kept).count() + self.placed.count(kept);
        self.size.div_ceil(4096) - (kept - replaced)
    }
    /// The block that already holds this part of the file for the next commit.
    pub fn placed(&self, index: usize) -> Option<u32> {
        self.placed.find(index).map(|p| p.0)
    }
    pub fn placed_blocks(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.placed.blocks()
    }
    /// Longer stretches in memory once enough has come in, as first block and count.
    /// The last block of each may still be growing.
    pub fn stretches(&mut self, step: usize) -> Vec<(usize, usize)> {
        if self.fresh < step {
            return Vec::new();
        }
        self.fresh = 0;
        let mut out: Vec<(usize, usize)> = Vec::new();
        for &at in self.pages.keys() {
            match out.last_mut() {
                Some((start, len)) if *start + *len == at => *len += 1,
                _ => out.push((at, 1)),
            }
        }
        out.iter_mut().for_each(|r| r.1 -= 1);
        out.retain(|r| r.1 >= (step / 4).max(1));
        out
    }
    /// Move blocks from memory to free blocks of the volume.
    pub fn place(&mut self, early: &Arc<crate::early::Early>, at: usize, len: usize, block: u32) {
        let mut data = Vec::with_capacity(len * 4096);
        for i in at..at + len {
            data.extend_from_slice(&self.pages.remove(&i).unwrap()[..]);
        }
        self.placed.add(early, at, block, data);
    }
    pub fn len(&self) -> usize {
        self.size
    }
    pub fn read(&self, off: usize, dst: &mut [u8]) -> Result<()> {
        check(off <= self.size && dst.len() <= self.size - off)?;
        dst.fill(0);
        let mut cursor = 0;
        while cursor < dst.len() {
            let pos = off + cursor;
            let within = pos % 4096;
            let mut take = (4096 - within).min(dst.len() - cursor);
            // The next page that is held in memory ends a run on the disk.
            let next = self.pages.range(pos / 4096..).next();
            if let Some((_, page)) = next.filter(|(&at, _)| at == pos / 4096) {
                dst[cursor..cursor + take].copy_from_slice(&page[within..within + take]);
            } else if let Some((block, len)) = self.placed.find(pos / 4096) {
                let ahead = next.map_or(len, |(&at, _)| len.min(at - pos / 4096));
                take = (ahead * 4096 - within).min(dst.len() - cursor);
                self.placed
                    .read(block, within, &mut dst[cursor..cursor + take])?;
            } else if pos < self.visible {
                let page = next.map_or(usize::MAX, |(&at, _)| at);
                let end = page.min(self.placed.next(pos / 4096).unwrap_or(usize::MAX));
                let run = end.saturating_mul(4096) - pos;
                take = run.min(dst.len() - cursor);
                let end = take.min(self.visible - pos);
                let (disk, fork) = self
                    .source
                    .as_ref()
                    .ok_or_else(|| Error::other("Missing source fork"))?;
                check(fork.read(disk, 4096, pos as u64, &mut dst[cursor..cursor + end])? == end)?;
            }
            cursor += take;
        }
        Ok(())
    }
    pub fn resize(&mut self, len: usize) -> Result<()> {
        if len < self.size {
            if len % 4096 != 0 && self.placed.find(len / 4096).is_some() {
                let mut page = Box::new([0u8; 4096]);
                self.read(len / 4096 * 4096, &mut page[..len % 4096])?;
                self.placed.forget(len / 4096);
                self.pages.insert(len / 4096, page);
            }
            self.placed.truncate(len.div_ceil(4096));
            self.visible = self.visible.min(len);
            self.pages.split_off(&len.div_ceil(4096));
            if let Some(page) = self.pages.get_mut(&(len / 4096)) {
                page[len % 4096..].fill(0);
            }
        }
        self.size = len;
        Ok(())
    }
    pub fn write(&mut self, off: usize, src: &[u8]) -> Result<()> {
        check(off <= self.size && src.len() <= self.size - off)?;
        let mut cursor = 0;
        while cursor < src.len() {
            let pos = off + cursor;
            let index = pos / 4096;
            let within = pos % 4096;
            let take = (4096 - within).min(src.len() - cursor);
            if !self.pages.contains_key(&index) {
                let mut page = Box::new([0u8; 4096]);
                if take < 4096 {
                    let n = (self.size - index * 4096).min(4096);
                    self.read(index * 4096, &mut page[..n])?;
                }
                self.placed.forget(index);
                self.pages.insert(index, page);
                self.fresh += 1;
            }
            self.pages.get_mut(&index).unwrap()[within..within + take]
                .copy_from_slice(&src[cursor..cursor + take]);
            cursor += take;
        }
        Ok(())
    }
}
