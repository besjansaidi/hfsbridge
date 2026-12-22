//! Reads an HFS+ volume: its files and folders, and where their contents are.
//! The format is described in Apple's Technical Note TN1150.
use crate::names::key;
use crate::storage::{check, Disk};
use std::{
    collections::{HashMap, HashSet},
    ffi::CString,
    io::{Error, Result},
};
fn word(b: &[u8], i: usize) -> u16 {
    u16::from_be_bytes(b[i..i + 2].try_into().unwrap())
}
fn num(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}
type Runs = Vec<(u32, u32)>;
type Overflow = HashMap<(u32, u32), Runs>;
fn runs(b: &[u8]) -> Runs {
    (0..64)
        .step_by(8)
        .map(|i| (num(b, i), num(b, i + 4)))
        .take_while(|r| r.1 != 0)
        .collect()
}
#[derive(Default, Clone)]
pub struct Fork {
    pub size: u64,
    pub blocks: u32,
    pub(crate) ext: Runs,
}
impl Fork {
    fn parse(b: &[u8], id: u32, overflow: &Overflow, bs: u64, limit: u64) -> Result<Self> {
        let size = u64::from_be_bytes(b[..8].try_into().unwrap());
        let blocks = num(b, 12);
        check(size <= blocks as u64 * bs && blocks as u64 <= limit / bs)?;
        let mut ext = runs(&b[16..]);
        let mut count = 0u64;
        let mut i = 0;
        loop {
            for &(start, len) in &ext[i..] {
                check(start as u64 + len as u64 <= limit / bs)?;
                count += len as u64;
            }
            if count == blocks as u64 {
                break;
            }
            check(count < blocks as u64)?;
            i = ext.len();
            let next = overflow.get(&(id, count as u32)).ok_or_else(|| {
                Error::other(format!("Missing overflow extent for CNID {id} at {count}"))
            })?;
            check(!next.is_empty())?;
            ext.extend_from_slice(next);
        }
        Ok(Self { size, blocks, ext })
    }
    pub fn read(&self, d: &Disk, bs: u64, mut pos: u64, b: &mut [u8]) -> Result<usize> {
        let len = self.size.saturating_sub(pos).min(b.len() as u64) as usize;
        let mut done = 0;
        for &(start, n) in &self.ext {
            if done == len {
                break;
            }
            let bytes = n as u64 * bs;
            if pos >= bytes {
                pos -= bytes;
                continue;
            }
            let take = (len - done).min((bytes - pos) as usize);
            d.read(start as u64 * bs + pos, &mut b[done..done + take])?;
            done += take;
            pos = 0;
        }
        check(done == len)?;
        Ok(len)
    }
    fn leaves(&self, d: &Disk, bs: u64, mut visit: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        check((512..=1024 * 1024 * 1024).contains(&self.size))?;
        // A mostly empty volume can reserve hundreds of MiB for each tree.
        // Follow the live leaf chain and reuse one node-sized buffer.
        let mut buf = [0; 512];
        check(self.read(d, bs, 0, &mut buf)? == buf.len())?;
        let ns = word(&buf, 32) as usize;
        check(buf[8] == 1 && ns >= 512 && ns.is_power_of_two())?;
        let mut node = vec![0; ns];
        let mut leaf = num(&buf, 24);
        let mut prev = 0;
        let mut seen = HashSet::new();
        let mut records = 0u64;
        while leaf != 0 {
            let off = leaf as u64 * ns as u64;
            check(seen.insert(leaf) && off + ns as u64 <= self.size)?;
            check(self.read(d, bs, off, &mut node)? == ns)?;
            let b = node.as_slice();
            check(b[8] == 255 && num(b, 4) == prev)?;
            let n = word(b, 10) as usize;
            check(2 * (n + 1) + 14 <= ns)?;
            for j in 1..=n {
                let a = word(b, ns - 2 * j) as usize;
                let end = word(b, ns - 2 * j - 2) as usize;
                check(a >= 14 && a + 2 <= end && end <= ns - 2 * (n + 1))?;
                visit(&b[a..end])?;
                records += 1;
            }
            prev = leaf;
            leaf = num(b, 0);
        }
        check(prev == num(&buf, 28) && records == num(&buf, 20) as u64)
    }
}
pub struct Entry {
    pub name: CString,
    pub id: u32,
    pub parent: u32,
    /// The name on disk where it cannot be derived from the shown one.
    pub raw: Option<String>,
    pub dir: bool,
    pub created: i64,
    pub modified: i64,
    pub fork: Fork,
}
pub struct Volume {
    pub disk: Disk,
    pub stats: [u64; 3],
    pub items: HashMap<u32, Entry>,
    pub children: HashMap<u32, Vec<u32>>,
    /// Entries per folder that are left out of the view.
    pub hidden: HashMap<u32, u32>,
    index: HashMap<(u32, Vec<u16>), Option<u32>>,
}
fn date(v: u32) -> i64 {
    if v == 0 {
        0
    } else {
        v as i64 - 2082844800
    }
}
impl Volume {
    pub fn load(d: Disk) -> Result<Self> {
        let mut h = [0; 512];
        d.read(1024, &mut h)?;
        let bs = num(&h, 40) as u64;
        check(
            &h[..4] == b"H+\0\x04"
                && (512..=1048576).contains(&bs)
                && bs.is_power_of_two()
                && num(&h, 44) as u64 == d.size / bs
                && num(&h, 4) & 0x900 == 0x100
                && num(&h, 48) <= num(&h, 44),
        )?;
        let mut alt = [0; 512];
        d.read(d.size - 1024, &mut alt)?;
        check(h[..4] == alt[..4] && h[40..48] == alt[40..48])?;
        if num(&h, 4) & 0x2000 != 0 {
            crate::journal::inspect(&d, num(&h, 12), bs)?;
        }
        let mut overflow = Overflow::new();
        Fork::parse(&h[192..], 3, &overflow, bs, d.size)?.leaves(&d, bs, |r| {
            check(r.len() >= 76 && word(r, 0) == 10)?;
            if r[2] == 0 {
                check(
                    overflow
                        .insert((num(r, 4), num(r, 8)), runs(&r[12..]))
                        .is_none(),
                )?;
            }
            Ok(())
        })?;
        let mut items = HashMap::new();
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut index = HashMap::new();
        let mut skipped = 0;
        let mut hidden: HashMap<u32, u32> = HashMap::new();
        Fork::parse(&h[272..], 4, &overflow, bs, d.size)?.leaves(&d, bs, |r| {
            let k = word(r, 0) as usize + 2;
            check(k >= 8 && k + 2 <= r.len() && k == 8 + word(r, 6) as usize * 2)?;
            let parent = num(r, 2);
            let v = &r[k..];
            let kind = word(v, 0);
            if matches!(kind, 3 | 4) {
                return Ok(());
            }
            check((kind == 1 && v.len() >= 88) || (kind == 2 && v.len() >= 248))?;
            let id = num(v, 8);
            let raw: Vec<_> = (8..k).step_by(2).map(|i| word(r, i)).collect();
            let Ok(s) = String::from_utf16(&raw) else {
                *hidden.entry(parent).or_default() += 1;
                skipped += 1;
                return Ok(());
            };
            if parent == 2 && s.eq_ignore_ascii_case("Backups.backupdb") {
                return Err(Error::other("Time Machine drives are not supported"));
            }
            let dir = kind == 1;
            let mode = word(v, 42) & 0xf000;
            if s.contains('\0')
                || s == "."
                || s == ".."
                || s == ".HFS+ Private Directory Data\r"
                || (!dir
                    && (v[41] & 32 != 0
                        || !matches!(mode, 0 | 0x8000)
                        || &v[48..56] == b"hlnkhfs+"
                        || &v[48..56] == b"fdrpMACS"))
            {
                *hidden.entry(parent).or_default() += 1;
                skipped += 1;
                return Ok(());
            }
            let name = crate::names::to_windows(&s);
            let raw = (crate::names::from_windows(&name) != s).then_some(s);
            let fork = if dir {
                Fork::default()
            } else {
                Fork::parse(&v[88..], id, &overflow, bs, d.size)?
            };
            let e = Entry {
                raw,
                name: CString::new(name.as_str()).unwrap(),
                id,
                parent,
                dir,
                created: date(num(v, 12)),
                modified: date(num(v, 16)),
                fork,
            };
            check(items.insert(id, e).is_none())?;
            children.entry(parent).or_default().push(id);
            index
                .entry((parent, key(&name)))
                .and_modify(|x| *x = None)
                .or_insert(Some(id));
            Ok(())
        })?;
        check(items.get(&2).is_some_and(|e| e.dir && e.parent == 1))?;
        eprintln!(
            "Indexed {} records, skipped {skipped} private or unsupported entries",
            items.len()
        );
        Ok(Self {
            disk: d,
            stats: [bs, num(&h, 44) as u64, num(&h, 48) as u64],
            items,
            children,
            hidden,
            index,
        })
    }
    pub fn find(&self, p: &str) -> Option<&Entry> {
        let mut id = 2;
        for part in p.split('/').filter(|s| !s.is_empty()) {
            if !self.items.get(&id)?.dir {
                return None;
            }
            id = (*self.index.get(&(id, key(part)))?)?;
        }
        self.items.get(&id)
    }
}
#[test]
fn bounds_and_overflow() {
    let mut b = [0; 80];
    b[7] = 7;
    b[15] = 2;
    b[19] = 3;
    b[23] = 1;
    let mut more = Overflow::new();
    assert!(Fork::parse(&b, 16, &more, 4096, 65536).is_err());
    more.insert((16, 1), vec![(5, 1)]);
    assert_eq!(
        Fork::parse(&b, 16, &more, 4096, 65536).unwrap().ext,
        [(3, 1), (5, 1)]
    );
    assert_eq!(key("Ä"), key("a\u{308}"));
}

impl Volume {
    pub fn find_child(&self, parent: u32, s: &str) -> Option<u32> {
        self.index.get(&(parent, key(s))).copied().flatten()
    }
}
