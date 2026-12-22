//! The extents overflow tree: the pieces of a file beyond the first eight, which are
//! in the catalog.
use crate::{
    nodes::{n, put, short, w},
    storage::{check, Disk},
};
use std::{collections::BTreeMap, io::Result};
type Key = (u32, u8, u32);
#[derive(Clone, Default)]
pub struct Extents {
    header: Vec<u8>,
    rows: BTreeMap<Key, Vec<u8>>,
    changed: bool,
    previous: usize,
}
impl Extents {
    pub fn load_tree(d: &Disk, spans: &[(u64, u64)]) -> Result<Self> {
        use crate::storage::read_spans;
        let capacity = (spans.iter().map(|s| s.1 - s.0).sum::<u64>() / 4096) as usize;
        let mut header = vec![0; 4096];
        read_spans(d, spans, 0, &mut header)?;
        check(
            header[8] == 1
                && n(&header, 0) == 0
                && w(&header, 32) == 4096
                && w(&header, 34) == 10
                && w(&header, 4090) == 248
                && n(&header, 36) as usize == capacity
                && capacity <= (4096 - 256) * 8
                && (n(&header, 40) as usize) < capacity
                && header[248] & 128 != 0,
        )?;
        let mut rows = BTreeMap::new();
        let mut seen = std::collections::BTreeSet::from([0usize]);
        let mut todo = vec![];
        let mut leaf = n(&header, 24);
        let mut last = 0;
        if n(&header, 16) != 0 {
            todo.push((n(&header, 16) as usize, w(&header, 14), None));
        } else {
            check(w(&header, 14) == 0)?;
        }
        while let Some((id, height, expected)) = todo.pop() {
            check(
                id < capacity
                    && seen.insert(id)
                    && (1..=16).contains(&height)
                    && header[248 + id / 8] & (128 >> (id % 8)) != 0,
            )?;
            let mut b = [0; 4096];
            read_spans(d, spans, id as u64 * 4096, &mut b)?;
            let count = w(&b, 10);
            let width = if height == 1 { 76 } else { 16 };
            check(
                count > 0
                    && 16 + count * (width + 2) <= 4096
                    && b[9] as usize == height
                    && b[8] == if height == 1 { 255 } else { 0 },
            )?;
            let mut children = Vec::new();
            for i in 0..count {
                let pos = 14 + i * width;
                check(w(&b, 4094 - i * 2) == pos && w(&b, 4092 - i * 2) == pos + width)?;
                let row = &b[pos..pos + width];
                let key = (n(row, 4), row[2], n(row, 8));
                check(
                    w(row, 0) == 10
                        && row[3] == 0
                        && matches!(row[2], 0 | 255)
                        && (i != 0 || expected.is_none_or(|k| k == key)),
                )?;
                if height == 1 {
                    check(rows.last_key_value().is_none_or(|(prev, _)| *prev < key))?;
                    rows.insert(key, row.to_vec());
                } else {
                    children.push((n(row, 12) as usize, height - 1, Some(key)));
                }
            }
            if height == 1 {
                check(id == leaf as usize && n(&b, 4) == last)?;
                last = id as u32;
                leaf = n(&b, 0);
            }
            todo.extend(children.into_iter().rev());
        }
        check(
            leaf == 0
                && last == n(&header, 28)
                && rows.len() == n(&header, 20) as usize
                && seen.len() == capacity - n(&header, 40) as usize
                && header[248..4088]
                    .iter()
                    .map(|b| b.count_ones() as usize)
                    .sum::<usize>()
                    == seen.len(),
        )?;
        let previous = seen.last().copied().unwrap() + 1;
        Ok(Self {
            header,
            rows,
            changed: false,
            previous,
        })
    }
    pub fn follow(&self, id: u32, kind: u8, logical: u32) -> Option<&[u8]> {
        self.rows.get(&(id, kind, logical)).map(|row| &row[12..])
    }
    pub fn render_tree(self) -> Result<Option<Vec<u8>>> {
        if !self.changed {
            return Ok(None);
        }
        let mut bytes = self.header;
        let capacity = n(&bytes, 36) as usize;
        bytes[248..4088].fill(0);
        let mut rows: Vec<_> = self.rows.into_values().collect();
        put(&mut bytes, 20, rows.len() as u32);
        for off in [16, 24, 28] {
            put(&mut bytes, off, 0);
        }
        let mut height = 0;
        while !rows.is_empty() {
            height += 1;
            let width = if height == 1 { 76 } else { 16 };
            let per = 4080 / (width + 2);
            let first = bytes.len() / 4096;
            let end = first + rows.len().div_ceil(per);
            check(end <= capacity)?;
            let mut index = Vec::new();
            for (i, chunk) in rows.chunks(per).enumerate() {
                let id = i + first;
                let mut node = [0; 4096];
                node[8] = if height == 1 { 255 } else { 0 };
                node[9] = height as u8;
                if i > 0 {
                    put(&mut node, 4, (id - 1) as u32);
                }
                if id + 1 < end {
                    put(&mut node, 0, (id + 1) as u32);
                }
                short(&mut node, 10, chunk.len());
                for (j, row) in chunk.iter().enumerate() {
                    let pos = 14 + j * width;
                    short(&mut node, 4094 - j * 2, pos);
                    node[pos..pos + width].copy_from_slice(row);
                }
                short(&mut node, 4094 - chunk.len() * 2, 14 + chunk.len() * width);
                bytes.extend_from_slice(&node);
                let mut key = chunk[0][..12].to_vec();
                key.extend_from_slice(&(id as u32).to_be_bytes());
                index.push(key);
            }
            if height == 1 {
                put(&mut bytes, 24, first as u32);
                put(&mut bytes, 28, (end - 1) as u32);
            }
            if index.len() == 1 {
                put(&mut bytes, 16, first as u32);
                break;
            }
            rows = index;
        }
        let count = bytes.len() / 4096;
        short(&mut bytes, 14, height);
        put(&mut bytes, 40, (capacity - count) as u32);
        for i in 0..count {
            bytes[248 + i / 8] |= 128 >> (i % 8);
        }
        bytes.resize(count.max(self.previous) * 4096, 0);
        Ok(Some(bytes))
    }
    /// Kind is 0 for the data fork and 255 for the resource fork.
    pub fn remove(
        &mut self,
        id: u32,
        kind: u8,
        inline: u32,
        blocks: u32,
    ) -> Result<Vec<(u32, u32)>> {
        let mut extra = Vec::new();
        let mut logical = inline;
        while logical < blocks {
            let row = self
                .rows
                .remove(&(id, kind, logical))
                .ok_or_else(|| std::io::Error::other("Missing extent"))?;
            self.changed = true;
            let prior = logical;
            let mut end = false;
            for p in (12..76).step_by(8) {
                let len = n(&row, p + 4);
                if len == 0 {
                    end = true;
                    continue;
                }
                check(!end && len <= blocks - logical)?;
                extra.push((n(&row, p), len));
                logical += len;
            }
            check(logical > prior)?;
        }
        check(logical == blocks)?;
        Ok(extra)
    }
    pub fn add(&mut self, id: u32, runs: &[(u32, u32)]) -> Result<()> {
        if runs.len() <= 8 {
            return Ok(());
        }
        check(!self.header.is_empty())?;
        let mut logical = runs[..8].iter().map(|r| r.1).sum::<u32>();
        for chunk in runs[8..].chunks(8) {
            let mut row = vec![0; 76];
            short(&mut row, 0, 10);
            put(&mut row, 4, id);
            put(&mut row, 8, logical);
            let key = (id, 0, logical);
            for (i, &(block, len)) in chunk.iter().enumerate() {
                put(&mut row, 12 + i * 8, block);
                put(&mut row, 16 + i * 8, len);
                logical += len;
            }
            check(self.rows.insert(key, row).is_none())?;
        }
        self.changed = true;
        Ok(())
    }
}
