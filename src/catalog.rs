//! The catalog, the tree with all files and folders. Changes are worked out in memory.
use crate::nodes::{n, pack, put, records, short, w};
use crate::storage::check;
use std::collections::BTreeMap;
use std::io::{Error, Result};

type Order = (u32, Vec<u16>);
/// One node as it is on the disk: number, first key, and a digest of its rows.
type Shelf = (u32, Order, u64);
fn digest<'a>(rows: impl Iterator<Item = &'a [u8]>) -> u64 {
    use std::hash::Hasher;
    let mut hash = std::hash::DefaultHasher::new();
    for row in rows {
        hash.write_usize(row.len());
        hash.write(row);
    }
    hash.finish()
}
fn order(row: &[u8]) -> Result<Order> {
    check(
        row.len() >= 10
            && w(row, 0) == 6 + 2 * w(row, 6)
            && w(row, 0) <= 516
            && row.len() >= 4 + w(row, 0),
    )?;
    let name = crate::names::fold_units(
        row[8..2 + w(row, 0)]
            .chunks_exact(2)
            .map(|p| u16::from_be_bytes([p[0], p[1]])),
    );
    Ok((n(row, 2), name))
}

#[derive(Clone)]
pub struct Catalog {
    header: Vec<u8>,
    rows: BTreeMap<Order, Vec<u8>>,
    /// Node 0 and the levels as loaded, leaves first. Edits stay close to them.
    loaded: std::sync::Arc<(Vec<u8>, Vec<Vec<Shelf>>)>,
}
impl Catalog {
    /// Read every row, including records and names that Windows cannot show.
    pub fn from_disk(
        d: &crate::storage::Disk,
        spans: &[(u64, u64)],
        size: usize,
        total: u32,
    ) -> Result<Self> {
        use crate::storage::read_spans;
        check(matches!(size, 4096 | 8192 | 16384 | 32768))?;
        let mut header = vec![0; size];
        read_spans(d, spans, 0, &mut header)?;
        let root = n(&header, 16);
        let capacity = n(&header, 36);
        check(
            header[8] == 1
                && n(&header, 0) == 0
                && w(&header, 32) == size
                && capacity == total
                && capacity as usize <= (size - 256) * 8
                && n(&header, 40) < capacity
                && w(&header, size - 6) == 248
                && w(&header, size - 8) == size - 8
                && n(&header, 52) & 6 == 6
                && header[248] & 128 != 0,
        )?;
        let mut pending = vec![(root, w(&header, 14), Vec::new())];
        let mut seen = std::collections::BTreeSet::from([0u32]);
        let mut rows = BTreeMap::new();
        let mut levels: Vec<Vec<Shelf>> = Vec::new();
        let mut last = 0;
        let mut next = n(&header, 24);
        while let Some((id, height, first)) = pending.pop() {
            check(
                (1..=16).contains(&height)
                    && id < capacity
                    && seen.insert(id)
                    && header[248 + id as usize / 8] & (128 >> (id % 8)) != 0,
            )?;
            let mut node = vec![0; size];
            read_spans(d, spans, id as u64 * size as u64, &mut node)?;
            check(node[9] as usize == height && node[8] == if height == 1 { 255 } else { 0 })?;
            let items = records(&node)?;
            check(items.first().is_some_and(|row| row.starts_with(&first)))?;
            if levels.len() < height {
                levels.resize(height, Vec::new());
            }
            levels[height - 1].push((
                id,
                order(&items[0])?,
                digest(items.iter().map(Vec::as_slice)),
            ));
            if height > 1 {
                for pointer in items.into_iter().rev() {
                    let k = w(&pointer, 0) + 2;
                    check(pointer.len() == k + 4)?;
                    pending.push((n(&pointer, k), height - 1, pointer[..k].to_vec()));
                }
            } else {
                check(id == next && n(&node, 4) == last)?;
                for row in items {
                    let key = order(&row)?;
                    check(rows.last_key_value().is_none_or(|(last, _)| last < &key))?;
                    rows.insert(key, row);
                }
                last = id;
                next = n(&node, 0);
            }
        }
        check(
            next == 0
                && last == n(&header, 28)
                && rows.len() == n(&header, 20) as usize
                && seen.len() == (capacity - n(&header, 40)) as usize
                && header[248..size - 8]
                    .iter()
                    .map(|b| b.count_ones() as usize)
                    .sum::<usize>()
                    == seen.len(),
        )?;
        let loaded = std::sync::Arc::new((header.clone(), levels));
        header[248..size - 8].fill(0);
        Ok(Self {
            header,
            rows,
            loaded,
        })
    }
    /// Nodes this tree can have at most. Further map nodes are not supported.
    pub fn most_nodes(&self) -> usize {
        ((self.header.len() - 256) * 8).min((512 << 20) / self.header.len())
    }
    pub fn total_nodes(&self) -> usize {
        n(&self.header, 36) as usize
    }
    /// Take new empty nodes at the end of the file into account.
    pub fn enlarge(&mut self, more: u32) -> Result<()> {
        check(self.total_nodes() + more as usize <= self.most_nodes())?;
        for header in [
            &mut std::sync::Arc::make_mut(&mut self.loaded).0,
            &mut self.header,
        ] {
            let (total, free) = (n(header, 36), n(header, 40));
            put(header, 36, total + more);
            put(header, 40, free + more);
        }
        Ok(())
    }
    pub fn free_nodes(&self) -> usize {
        n(&self.header, 40) as usize
    }
    /// The nodes that differ from the disk after rows were changed. Each row stays
    /// in the node whose range covers it. A full node splits, an empty one is freed.
    pub fn edit(&self) -> Result<BTreeMap<u32, Vec<u8>>> {
        let size = self.header.len();
        let (old, levels) = &*self.loaded;
        check(old.len() == size && !levels.is_empty() && !self.rows.is_empty())?;
        let mut header = old.clone();
        let mut out = BTreeMap::new();
        let mut spare =
            (1..n(old, 36)).filter(|id| old[248 + *id as usize / 8] & (128 >> (id % 8)) == 0);
        let mut items: Vec<(Order, std::borrow::Cow<[u8]>)> = self
            .rows
            .iter()
            .map(|(k, row)| (k.clone(), row.as_slice().into()))
            .collect();
        let mut height = 0;
        let mut taken = 0i64;
        loop {
            height += 1;
            check(height <= 16)?;
            let empty = Vec::new();
            let shelves = levels.get(height - 1).unwrap_or(&empty);
            // Node number, whether it was there before with the same rows, and the rows.
            let mut made: Vec<(u32, Option<usize>, std::ops::Range<usize>)> = Vec::new();
            let mut at = 0;
            for j in 0..shelves.len().max(1) {
                let end = match shelves.get(j + 1) {
                    Some(next) => at + items[at..].partition_point(|i| i.0 < next.1),
                    None => items.len(),
                };
                let mut own = shelves.get(j).map(|s| s.0);
                if at == end {
                    if let Some(id) = own {
                        out.insert(id, vec![0; size]);
                        header[248 + id as usize / 8] &= !(128 >> (id % 8));
                        taken -= 1;
                    }
                }
                while at < end {
                    let from = at;
                    let mut used = 16;
                    while at < end && used + items[at].1.len() + 2 <= size {
                        used += items[at].1.len() + 2;
                        at += 1;
                    }
                    check(at > from)?;
                    let prior = own.is_some().then_some(j);
                    let id = match own.take() {
                        Some(id) => id,
                        None => {
                            let id = spare
                                .next()
                                .ok_or_else(|| Error::other("Catalog fork full"))?;
                            header[248 + id as usize / 8] |= 128 >> (id % 8);
                            taken += 1;
                            id
                        }
                    };
                    made.push((id, prior, from..at));
                }
            }
            for (i, (id, prior, range)) in made.iter().enumerate() {
                let next = made.get(i + 1).map_or(0, |m| m.0);
                let back = if i > 0 { made[i - 1].0 } else { 0 };
                let same = prior.is_some_and(|j| {
                    shelves.get(j + 1).map_or(0, |s| s.0) == next
                        && (if j > 0 { shelves[j - 1].0 } else { 0 }) == back
                        && shelves[j].2 == digest(items[range.clone()].iter().map(|i| &*i.1))
                });
                if same {
                    continue;
                }
                let mut node = vec![0; size];
                node[8] = if height == 1 { 255 } else { 0 };
                node[9] = height as u8;
                put(&mut node, 0, next);
                put(&mut node, 4, back);
                let rows: Vec<_> = items[range.clone()].iter().map(|i| i.1.to_vec()).collect();
                pack(&mut node, &rows)?;
                out.insert(*id, node);
            }
            if height == 1 {
                put(&mut header, 20, items.len() as u32);
                put(&mut header, 24, made[0].0);
                put(&mut header, 28, made.last().unwrap().0);
            }
            if made.len() == 1 {
                put(&mut header, 16, made[0].0);
                break;
            }
            let above = made
                .iter()
                .map(|(id, _, range)| {
                    let (key, row) = &items[range.start];
                    let mut item = row[..2 + w(row, 0)].to_vec();
                    item.extend(id.to_be_bytes());
                    (key.clone(), item.into())
                })
                .collect();
            items = above;
        }
        for shelf in levels.iter().skip(height).flatten() {
            out.insert(shelf.0, vec![0; size]);
            header[248 + shelf.0 as usize / 8] &= !(128 >> (shelf.0 % 8));
            taken -= 1;
        }
        short(&mut header, 14, height);
        let free = n(old, 40) as i64 - taken;
        put(&mut header, 40, u32::try_from(free).map_err(Error::other)?);
        out.insert(0, header);
        Ok(out)
    }
    /// IDs of every folder and file, hidden records included.
    pub fn ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.rows.values().filter_map(|row| {
            let record = &row[w(row, 0) + 2..];
            matches!(w(record, 0), 1 | 2).then(|| n(record, 8))
        })
    }
    /// Files and folders, without the root folder.
    pub fn counts(&self) -> (u32, u32) {
        let mut found = (0, 0);
        for row in self.rows.values() {
            match w(row, w(row, 0) + 2) {
                1 => found.1 += 1,
                2 => found.0 += 1,
                _ => {}
            }
        }
        (found.0, found.1 - 1)
    }
    #[cfg(test)]
    pub fn blank(header: Vec<u8>) -> Self {
        Self {
            header,
            rows: BTreeMap::new(),
            loaded: Default::default(),
        }
    }
    pub fn node_size(&self) -> usize {
        self.header.len()
    }
    pub fn files(&self) -> impl Iterator<Item = (String, &[u8])> {
        self.rows.values().filter_map(|row| {
            let record = &row[w(row, 0) + 2..];
            if w(record, 0) != 2 {
                return None;
            }
            let key_end = w(row, 0) + 2;
            let name = if n(row, 2) == 2 {
                String::from_utf16_lossy(
                    &row[8..key_end]
                        .chunks_exact(2)
                        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                        .collect::<Vec<_>>(),
                )
            } else {
                String::new()
            };
            Some((name, record))
        })
    }
    /// Whether this writer can put the pair back unchanged. Old systems left
    /// files without a thread record.
    pub fn complete(&self, parent: u32, name: &str, id: u32, dir: bool) -> bool {
        let row = self
            .rows
            .get(&(parent, crate::names::fold_units(name.encode_utf16())));
        let thread = self.rows.get(&(id, vec![]));
        row.zip(thread).is_some_and(|(row, thread)| {
            let k = w(row, 0) + 2;
            row.len() == k + if dir { 88 } else { 248 }
                && w(thread, 8) == if dir { 3 } else { 4 }
                && thread.get(12..) == Some(&row[2..k])
        })
    }
    #[cfg(test)]
    pub fn drop_row(&mut self, row: &[u8]) {
        self.rows.retain(|_, r| r != row);
    }
    #[cfg(test)]
    pub fn all_rows(&self) -> std::collections::BTreeSet<Vec<u8>> {
        self.rows.values().cloned().collect()
    }
    /// The name is the one on disk.
    pub fn detach(&mut self, parent: u32, name: &str, id: u32, dir: bool) -> Result<Vec<u8>> {
        let key = (parent, crate::names::fold_units(name.encode_utf16()));
        let row = self
            .rows
            .remove(&key)
            .ok_or_else(|| Error::other("Missing catalog key"))?;
        let thread = self
            .rows
            .remove(&(id, vec![]))
            .ok_or_else(|| Error::other("Missing catalog thread"))?;
        let k = w(&row, 0) + 2;
        let data = &row[k..];
        check(
            data.len() == if dir { 88 } else { 248 }
                && n(data, 8) == id
                && w(data, 0) == if dir { 1 } else { 2 }
                && w(&thread, 8) == if dir { 3 } else { 4 }
                && thread.get(12..) == Some(&row[2..k]),
        )?;
        Ok(data.to_vec())
    }
    pub fn reserved(&self, parent: u32, name: &str) -> bool {
        self.rows.contains_key(&(parent, crate::names::key(name)))
    }
    pub fn subtract_root(&mut self, removed: u32) -> Result<()> {
        let root = self
            .rows
            .first_entry()
            .ok_or_else(|| Error::other("Missing root"))?
            .into_mut();
        let k = w(root, 0) + 2;
        check(root.len() == k + 88 && n(root, k + 8) == 2 && n(root, k + 4) >= removed)?;
        let count = n(root, k + 4) - removed;
        put(root, k + 4, count);
        Ok(())
    }

    pub fn add_pair(&mut self, file: Vec<u8>, thread: Vec<u8>) -> Result<()> {
        let fk = order(&file)?;
        let tk = order(&thread)?;
        check(!self.rows.contains_key(&fk) && !self.rows.contains_key(&tk) && fk != tk)?;
        self.rows.insert(fk, file);
        self.rows.insert(tk, thread);
        Ok(())
    }
    pub fn update_root(&mut self, added: u32, now: u32) -> Result<()> {
        let root = self
            .rows
            .first_entry()
            .ok_or_else(|| Error::other("Missing root"))?
            .into_mut();
        let k = w(root, 0) + 2;
        check(root.len() == k + 88 && w(root, k) == 1 && n(root, k + 8) == 2)?;
        let count = n(root, k + 4);
        put(
            root,
            k + 4,
            count
                .checked_add(added)
                .ok_or_else(|| Error::other("Valence overflow"))?,
        );
        if n(root, k + 16) != now {
            put(root, k + 16, now);
            put(root, k + 20, now);
        }
        Ok(())
    }
    #[cfg(test)]
    pub fn build(&self) -> Result<Vec<Vec<u8>>> {
        let size = self.header.len();
        let limit = n(&self.header, 36) as usize;
        let mut nodes = vec![self.header.clone()];
        let mut rows: Vec<_> = self.rows.values().cloned().collect();
        let mut height = 1u8;
        loop {
            let first = nodes.len();
            let mut next = Vec::new();
            let mut j = 0;
            while j < rows.len() {
                if nodes.len() >= limit {
                    return Err(Error::other("Catalog fork full"));
                }
                let start = j;
                let mut used = 16;
                while j < rows.len() && used + rows[j].len() + 2 <= size {
                    used += rows[j].len() + 2;
                    j += 1;
                }
                check(j > start)?;
                let id = nodes.len() as u32;
                let mut node = vec![0; size];
                node[8] = if height == 1 { 255 } else { 0 };
                node[9] = height;
                if j < rows.len() {
                    put(&mut node, 0, id + 1)
                }
                if nodes.len() > first {
                    put(&mut node, 4, id - 1)
                }
                pack(&mut node, &rows[start..j])?;
                let mut index = rows[start][..w(&rows[start], 0) + 2].to_vec();
                index.extend(id.to_be_bytes());
                next.push(index);
                nodes.push(node);
            }
            if height == 1 {
                let last = nodes.len() - 1;
                put(&mut nodes[0], 20, rows.len() as u32);
                put(&mut nodes[0], 24, first as u32);
                put(&mut nodes[0], 28, last as u32);
            }
            if next.len() == 1 {
                let used = nodes.len();
                let h = &mut nodes[0];
                short(h, 14, height as usize);
                put(h, 16, first as u32);
                put(h, 40, (limit - used) as u32);
                for i in 0..used {
                    h[248 + i / 8] |= 128 >> (i % 8)
                }
                return Ok(nodes);
            }
            check(next.len() < rows.len())?;
            rows = next;
            height += 1;
        }
    }
}
