//! The attributes tree. It holds extended attributes and access lists by object ID.
//! Values are never interpreted. The only change is to remove whole objects, and it
//! touches just the leaves concerned, their neighbors and the index above them.
use crate::{
    nodes::{n, put, short, w},
    storage::{check, Disk},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Result,
};
const BS: u64 = 4096;
type Key = (u32, Vec<u16>, u32);
type Nodes = BTreeMap<u32, Vec<u8>>;

/// What an object has in this tree.
#[derive(Default, Debug)]
struct Owned {
    records: u32,
    extents: Vec<(u32, u32)>,
}
struct Leaf {
    node: Vec<u8>,
    id: u32,
    first: u32,
    last: u32,
}
pub struct Attributes {
    header: Vec<u8>,
    leaves: Vec<Leaf>,
    /// Index nodes in a stable order, so that a rebuild leaves most of them alone.
    index: Vec<u32>,
    owned: BTreeMap<u32, Owned>,
    spans: Vec<(u64, u64)>,
}

fn key(row: &[u8]) -> Result<Key> {
    check(
        row.len() >= 18
            && w(row, 0) == 12 + 2 * w(row, 12)
            && w(row, 12) <= 127
            && row.len() >= 2 + w(row, 0),
    )?;
    let name = row[14..2 + w(row, 0)]
        .chunks_exact(2)
        .map(|p| u16::from_be_bytes([p[0], p[1]]))
        .collect();
    Ok((n(row, 4), name, n(row, 8)))
}
fn rows(node: &[u8]) -> Result<Vec<&[u8]>> {
    let count = w(node, 10);
    check(count > 0 && 14 + 2 * (count + 1) <= node.len())?;
    let limit = node.len() - 2 * (count + 1);
    let mut at = 14;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let end = w(node, node.len() - 2 * i - 4);
        check(w(node, node.len() - 2 * i - 2) == at && end > at && end <= limit && end % 2 == 0)?;
        out.push(&node[at..end]);
        at = end;
    }
    Ok(out)
}
fn pack(size: usize, height: u8, rows: &[&[u8]]) -> Vec<u8> {
    let mut node = vec![0; size];
    node[8] = if height == 1 { 255 } else { 0 };
    node[9] = height;
    short(&mut node, 10, rows.len());
    let mut at = 14;
    short(&mut node, size - 2, at);
    for (i, row) in rows.iter().enumerate() {
        node[at..at + row.len()].copy_from_slice(row);
        at += row.len();
        short(&mut node, size - 4 - 2 * i, at);
    }
    node
}
fn runs(b: &[u8]) -> Result<Vec<(u32, u32)>> {
    let all: Vec<_> = b.chunks_exact(8).map(|e| (n(e, 0), n(e, 4))).collect();
    let used = all.iter().take_while(|r| r.1 != 0).count();
    check(all[used..].iter().all(|r| r.1 == 0))?;
    Ok(all[..used].to_vec())
}
/// Index levels above the given (first row, node) pairs. Returns the root and height.
fn index(
    size: usize,
    mut level: Vec<(Vec<u8>, u32)>,
    mut free: impl Iterator<Item = u32>,
    nodes: &mut Nodes,
) -> Result<(u32, u8, Vec<u32>)> {
    let mut used = Vec::new();
    let mut height = 1;
    while level.len() > 1 {
        height += 1;
        let items: Vec<Vec<u8>> = level
            .iter()
            .map(|(row, id)| {
                let mut item = row[..2 + w(row, 0)].to_vec();
                item.extend(id.to_be_bytes());
                item
            })
            .collect();
        let mut above = Vec::new();
        let mut from = 0;
        while from < items.len() {
            let mut to = from;
            let mut room = size - 16;
            while to < items.len() && items[to].len() + 2 <= room {
                room -= items[to].len() + 2;
                to += 1;
            }
            let id = free
                .next()
                .ok_or_else(|| std::io::Error::other("The attributes tree is full"))?;
            let refs: Vec<_> = items[from..to].iter().map(Vec::as_slice).collect();
            nodes.insert(id, pack(size, height, &refs));
            above.push((items[from].clone(), id));
            from = to;
        }
        for (i, (_, id)) in above.iter().enumerate() {
            let node = nodes.get_mut(id).unwrap();
            put(node, 0, above.get(i + 1).map_or(0, |a| a.1));
            put(node, 4, if i > 0 { above[i - 1].1 } else { 0 });
        }
        used.extend(above.iter().map(|a| a.1));
        check(above.len() < level.len() && height <= 16)?;
        level = above;
    }
    Ok((level.first().map_or(0, |l| l.1), height, used))
}
fn finish(header: &mut [u8], ids: &BTreeSet<u32>, records: u32, ends: (u32, u32), root: (u32, u8)) {
    let size = header.len();
    let total = n(header, 36);
    header[248..size - 8].fill(0);
    header[248] = 128;
    for &id in ids {
        header[248 + id as usize / 8] |= 128 >> (id % 8);
    }
    short(header, 14, if ids.is_empty() { 0 } else { root.1 as usize });
    for (at, value) in [
        (16, root.0),
        (20, records),
        (24, ends.0),
        (28, ends.1),
        (40, total - 1 - ids.len() as u32),
    ] {
        put(header, at, value);
    }
}

impl Attributes {
    /// An error means that this tree has a form not handled here. Leave it alone then.
    pub fn load(d: &Disk, spans: &[(u64, u64)]) -> Result<Self> {
        let length: u64 = spans.iter().map(|s| s.1 - s.0).sum();
        let mut tree = Self {
            header: vec![0; 4096],
            leaves: Vec::new(),
            index: Vec::new(),
            owned: BTreeMap::new(),
            spans: spans.to_vec(),
        };
        check(length >= BS)?;
        let first = tree.read(d, 0)?;
        let size = w(&first, 32);
        check(matches!(size, 4096 | 8192 | 16384 | 32768) && length % size as u64 == 0)?;
        tree.header = vec![0; size];
        tree.header = tree.read(d, 0)?;
        let h = tree.header.clone();
        let total = n(&h, 36);
        check(
            h[8] == 1
                && w(&h, 10) == 3
                && n(&h, 0) == 0
                && total as u64 == length / size as u64
                && total as usize <= (size - 256) * 8
                && n(&h, 40) < total
                && matches!(h[51], 0 | 0xcf)
                && n(&h, 52) & 6 == 6
                && w(&h, size - 6) == 248
                && w(&h, size - 8) == size - 8
                && h[248] & 128 != 0,
        )?;
        let mut seen = BTreeSet::from([0]);
        let mut todo = Vec::new();
        if n(&h, 16) != 0 {
            todo.push((n(&h, 16), w(&h, 14), None::<Vec<u8>>));
        } else {
            check(w(&h, 14) == 0)?;
        }
        let mut next = n(&h, 24);
        let mut records = 0;
        let mut last: Option<Key> = None;
        // Name of the value whose further extents may follow, and its missing blocks.
        let mut open: Option<(u32, Vec<u16>, u32, u32)> = None;
        while let Some((id, height, expected)) = todo.pop() {
            check(
                id < total
                    && seen.insert(id)
                    && (1..=16).contains(&height)
                    && h[248 + id as usize / 8] & (128 >> (id % 8)) != 0,
            )?;
            let node = tree.read(d, id)?;
            check(node[9] as usize == height && node[8] == if height == 1 { 255 } else { 0 })?;
            let items = rows(&node)?;
            let own = key(items[0])?;
            check(expected.is_none_or(|e| items[0].starts_with(&e)))?;
            if height > 1 {
                tree.index.push(id);
                for item in items.into_iter().rev() {
                    let k = 2 + w(item, 0);
                    check(item.len() == k + 4)?;
                    todo.push((n(item, k), height - 1, Some(item[..k].to_vec())));
                }
                continue;
            }
            check(id == next && n(&node, 4) == tree.leaves.last().map_or(0, |l| l.id))?;
            next = n(&node, 0);
            let first = own.0;
            let mut end = first;
            for item in items {
                let at = key(item)?;
                check(last.as_ref().is_none_or(|l| *l < at))?;
                let data = &item[2 + w(item, 0)..];
                let entry = tree.owned.entry(at.0).or_default();
                entry.records += 1;
                records += 1;
                check(data.len() >= 16)?;
                let extents = match n(data, 0) {
                    0x10 => {
                        check(at.2 == 0 && data.len() >= 16 + n(data, 12) as usize)?;
                        Vec::new()
                    }
                    0x20 => {
                        check(at.2 == 0 && data.len() == 88 && open.is_none())?;
                        let extents = runs(&data[24..])?;
                        open = Some((at.0, at.1.clone(), 0, n(data, 20)));
                        extents
                    }
                    0x30 => {
                        check(
                            data.len() == 72
                                && open.as_ref().is_some_and(|o| {
                                    (o.0, &o.1, o.2) == (at.0, &at.1, at.2) && at.2 > 0
                                }),
                        )?;
                        runs(&data[8..])?
                    }
                    _ => return Err(std::io::Error::other("Unknown attribute record")),
                };
                for run in extents {
                    let o = open.as_mut().unwrap();
                    check(run.1 <= o.3)?;
                    o.2 += run.1;
                    o.3 -= run.1;
                    entry.extents.push(run);
                }
                if open.as_ref().is_some_and(|o| o.3 == 0) {
                    open = None;
                }
                end = at.0;
                last = Some(at);
            }
            tree.leaves.push(Leaf {
                node,
                id,
                first,
                last: end,
            });
        }
        check(
            next == 0
                && open.is_none()
                && tree.leaves.last().map_or(0, |l| l.id) == n(&h, 28)
                && records == n(&h, 20)
                && seen.len() as u32 == total - n(&h, 40)
                && h[248..size - 8].iter().map(|b| b.count_ones()).sum::<u32>()
                    == seen.len() as u32,
        )?;
        // Fill the lowest index level first when rebuilding.
        tree.index.reverse();
        Ok(tree)
    }
    fn read(&self, d: &Disk, id: u32) -> Result<Vec<u8>> {
        let mut node = vec![0; self.header.len()];
        let start = id as u64 * node.len() as u64;
        crate::storage::read_spans(d, &self.spans, start, &mut node)?;
        Ok(node)
    }
    pub fn holds(&self, id: u32) -> bool {
        self.owned.contains_key(&id)
    }
    pub fn count(&self, id: u32) -> u32 {
        self.owned.get(&id).map_or(0, |o| o.records)
    }
    pub fn records(&self) -> u32 {
        n(&self.header, 20)
    }
    /// Blocks with values too large for the tree itself.
    pub fn blocks(&self, id: u32) -> usize {
        self.extents(id).iter().map(|r| r.1 as usize).sum()
    }
    pub fn extents(&self, id: u32) -> &[(u32, u32)] {
        self.owned.get(&id).map_or(&[], |o| &o.extents)
    }
    pub fn all_extents(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.owned.values().flat_map(|o| o.extents.iter().copied())
    }
    /// Remove everything the objects own. Returns the pages to write.
    pub fn remove(&self, gone: &BTreeSet<u32>) -> Result<Vec<(u64, Vec<u8>)>> {
        let size = self.header.len();
        let mut nodes = Nodes::new();
        let mut kept: Vec<&Leaf> = Vec::new();
        let mut removed = 0;
        for leaf in &self.leaves {
            if gone.range(leaf.first..=leaf.last).next().is_none() {
                kept.push(leaf);
                continue;
            }
            let all = rows(&leaf.node)?;
            let rest: Vec<_> = all
                .iter()
                .copied()
                .filter(|row| !gone.contains(&n(row, 4)))
                .collect();
            removed += (all.len() - rest.len()) as u32;
            if rest.is_empty() {
                nodes.insert(leaf.id, vec![0; size]);
                continue;
            }
            if rest.len() < all.len() {
                let mut node = pack(size, 1, &rest);
                node[..8].copy_from_slice(&leaf.node[..8]);
                nodes.insert(leaf.id, node);
            }
            kept.push(leaf);
        }
        check(
            removed
                == gone
                    .iter()
                    .filter_map(|id| self.owned.get(id))
                    .map(|o| o.records)
                    .sum::<u32>(),
        )?;
        if removed == 0 {
            return Ok(Vec::new());
        }
        let mut level = Vec::with_capacity(kept.len());
        for (i, leaf) in kept.iter().enumerate() {
            let next = kept.get(i + 1).map_or(0, |l| l.id);
            let prev = if i > 0 { kept[i - 1].id } else { 0 };
            if n(&leaf.node, 0) != next || n(&leaf.node, 4) != prev {
                let node = nodes.entry(leaf.id).or_insert_with(|| leaf.node.clone());
                put(node, 0, next);
                put(node, 4, prev);
            }
            let node = nodes.get(&leaf.id).unwrap_or(&leaf.node);
            level.push((rows(node)?[0].to_vec(), leaf.id));
        }
        let mut used: BTreeSet<u32> = kept.iter().map(|l| l.id).collect();
        for &id in &self.index {
            nodes.insert(id, vec![0; size]);
        }
        let map = &self.header[248..];
        let spare = (1..n(&self.header, 36))
            .filter(|id| map[*id as usize / 8] & (128 >> (id % 8)) == 0)
            .collect::<Vec<_>>();
        let (root, height, above) = index(
            size,
            level,
            self.index.iter().copied().chain(spare),
            &mut nodes,
        )?;
        used.extend(above);
        let mut header = self.header.clone();
        finish(
            &mut header,
            &used,
            self.records() - removed,
            (
                kept.first().map_or(0, |l| l.id),
                kept.last().map_or(0, |l| l.id),
            ),
            (root, height),
        );
        nodes.insert(0, header);
        let mut pages = Vec::new();
        for (id, node) in nodes {
            for (i, page) in node.chunks(BS as usize).enumerate() {
                let at = id as u64 * size as u64 + i as u64 * BS;
                pages.push((crate::storage::place(&self.spans, at)?.0, page.to_vec()));
            }
        }
        Ok(pages)
    }
}

/// A complete fork for tests, with small leaves so that an index is needed.
#[cfg(test)]
pub fn sample(size: usize, total: u32, records: &[(u32, String, u32, Vec<u8>)]) -> Vec<u8> {
    let mut all: Vec<Vec<u8>> = records
        .iter()
        .map(|(id, name, start, data)| {
            let units: Vec<u16> = name.encode_utf16().collect();
            let mut row = vec![0; 14];
            short(&mut row, 0, 12 + 2 * units.len());
            put(&mut row, 4, *id);
            put(&mut row, 8, *start);
            short(&mut row, 12, units.len());
            row.extend(units.iter().flat_map(|u| u.to_be_bytes()));
            row.extend(data);
            row.resize(row.len().next_multiple_of(2), 0);
            row
        })
        .collect();
    all.sort_by_key(|row| key(row).unwrap());
    let mut nodes = Nodes::new();
    let groups: Vec<_> = all.chunks(5).collect();
    let mut level = Vec::new();
    for (i, group) in groups.iter().enumerate() {
        let id = i as u32 + 1;
        let refs: Vec<_> = group.iter().map(Vec::as_slice).collect();
        let mut node = pack(size, 1, &refs);
        put(&mut node, 0, if i + 1 < groups.len() { id + 1 } else { 0 });
        put(&mut node, 4, id - 1);
        nodes.insert(id, node);
        level.push((group[0].clone(), id));
    }
    let leaves = groups.len() as u32;
    let (root, height, _) = index(size, level, leaves + 1..total, &mut nodes).unwrap();
    let mut header = vec![0; size];
    header[8] = 1;
    short(&mut header, 10, 3);
    short(&mut header, 32, size);
    short(&mut header, 34, 266);
    put(&mut header, 36, total);
    put(&mut header, 52, 6);
    for (i, at) in [14, 120, 248, size - 8].into_iter().enumerate() {
        short(&mut header, size - 2 - 2 * i, at);
    }
    let ids = nodes.keys().copied().collect();
    finish(
        &mut header,
        &ids,
        all.len() as u32,
        (1, leaves),
        (root, height),
    );
    nodes.insert(0, header);
    let mut out = vec![0; size * total as usize];
    for (id, node) in nodes {
        out[id as usize * size..][..size].copy_from_slice(&node);
    }
    out
}
