//! Tests on a small volume in memory, most of them with power losses.
//! The device caches writes. At a cut any subset of the unflushed sectors survives.
use super::*;
use crate::direct::Outcome;
use std::io::Result;
use std::path::PathBuf;

const BLOCKS: usize = 2048;
const SIZE: usize = BLOCKS * BS;
const CATALOG: usize = 1400;
const NODES: usize = 500;
/// The odd volume keeps its catalog in two pieces, split after its fifth node.
fn catalog(odd: bool) -> [(usize, usize); 2] {
    if odd {
        [(CATALOG, 5), (CATALOG + 10, NODES - 5)]
    } else {
        [(CATALOG, 5), (CATALOG + 5, NODES - 5)]
    }
}
const INFO: usize = 80;
const LOG: usize = 100;
const LOG_LEN: usize = 1 << 20;
const LIST: usize = 1024;

struct Ram {
    stable: Vec<u8>,
    live: Vec<u8>,
    cache: Vec<(usize, Vec<u8>)>,
    pos: usize,
    left: usize,
}
#[derive(Clone)]
struct Drive(Arc<Mutex<Ram>>);
impl Drive {
    fn new(image: &[u8], left: usize) -> Self {
        Self(Arc::new(Mutex::new(Ram {
            stable: image.to_vec(),
            live: image.to_vec(),
            cache: Vec::new(),
            pos: 0,
            left,
        })))
    }
    fn whole(image: &[u8]) -> Self {
        Self::new(image, usize::MAX)
    }
    fn disk(&self) -> Disk {
        Disk::simulated(self.clone(), self.live().len() as u64)
    }
    fn live(&self) -> Vec<u8> {
        self.0.lock().unwrap().live.clone()
    }
    /// What the medium holds after power returns.
    fn after_cut(&self, random: &mut Random) -> Vec<u8> {
        let ram = self.0.lock().unwrap();
        let mut image = ram.stable.clone();
        let all = random.below(4);
        for (pos, data) in &ram.cache {
            for (i, sector) in data.chunks(512).enumerate() {
                if all == 0 || (all > 1 && random.below(2) == 0) {
                    let at = pos + i * 512;
                    image[at..at + sector.len()].copy_from_slice(sector);
                }
            }
        }
        image
    }
}
impl Ram {
    fn event(&mut self) -> Result<()> {
        if self.left == 0 {
            return Err(Error::other("Power lost"));
        }
        self.left -= 1;
        Ok(())
    }
}
impl std::io::Read for Drive {
    fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        let mut r = self.0.lock().unwrap();
        if r.left == 0 {
            return Err(Error::other("Power lost"));
        }
        let pos = r.pos;
        out.copy_from_slice(&r.live[pos..pos + out.len()]);
        r.pos += out.len();
        Ok(out.len())
    }
}
impl std::io::Write for Drive {
    fn write(&mut self, data: &[u8]) -> Result<usize> {
        let mut r = self.0.lock().unwrap();
        let pos = r.pos;
        assert!(pos % 512 == 0 && data.len() % 512 == 0);
        // The write during which power fails may still land in part.
        r.cache.push((pos, data.to_vec()));
        r.event()?;
        r.live[pos..pos + data.len()].copy_from_slice(data);
        r.pos += data.len();
        Ok(data.len())
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}
impl std::io::Seek for Drive {
    fn seek(&mut self, to: std::io::SeekFrom) -> Result<u64> {
        let std::io::SeekFrom::Start(pos) = to else {
            panic!()
        };
        self.0.lock().unwrap().pos = pos as usize;
        Ok(pos)
    }
}
impl crate::storage::Device for Drive {
    fn persist(&mut self) -> Result<()> {
        let mut r = self.0.lock().unwrap();
        r.event()?;
        for (pos, data) in std::mem::take(&mut r.cache) {
            r.stable[pos..pos + data.len()].copy_from_slice(&data);
        }
        Ok(())
    }
}
struct Random(u64);
impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % limit
    }
}

fn sum(data: &[u8]) -> u32 {
    !data.iter().fold(0u32, |v, b| {
        v.wrapping_shl(8) ^ v.wrapping_add(u32::from(*b))
    })
}
fn le32(b: &[u8], i: usize) -> usize {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize
}
fn le64(b: &[u8], i: usize) -> usize {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap()) as usize
}
fn seal(head: &mut [u8]) {
    head[36..40].fill(0);
    let value = sum(&head[..44]);
    head[36..40].copy_from_slice(&value.to_le_bytes());
}

fn record(
    parent: u32,
    name: &str,
    id: u32,
    count: u32,
    runs: Option<(&[(u32, u32)], usize)>,
) -> (Vec<u8>, Vec<u8>) {
    let k = key(parent, name);
    let mut data = vec![0; if runs.is_some() { 248 } else { 88 }];
    short(&mut data, 0, if runs.is_some() { 2 } else { 1 });
    put(&mut data, 4, count);
    put(&mut data, 8, id);
    put(&mut data, 12, 3_900_000_000);
    put(&mut data, 16, 3_900_000_000);
    if let Some((runs, len)) = runs {
        put(&mut data, 92, len as u32);
        put(&mut data, 100, runs.iter().map(|r| r.1).sum());
        for (i, run) in runs.iter().enumerate() {
            put(&mut data, 104 + 8 * i, run.0);
            put(&mut data, 108 + 8 * i, run.1);
        }
    }
    let mut thread = key(id, "");
    thread.extend([0, if runs.is_some() { 4 } else { 3 }, 0, 0]);
    thread.extend(&k[2..]);
    ([k, data].concat(), thread)
}
/// A volume with user files on the lowest IDs, a fragmented file and a journal
/// whose next record crosses the end of the ring.
fn volume() -> Vec<u8> {
    build(false)
}
const ATTRIBUTES: (usize, usize) = (900, 1000);
/// Small values for many objects, enough for two index levels, and two large ones.
fn attributes() -> Vec<u8> {
    let small = |len: usize| {
        let mut data = vec![0; 16];
        put(&mut data, 0, 0x10);
        put(&mut data, 12, len as u32);
        data.resize(16 + len, 0xab);
        data
    };
    let large = |blocks: u32, runs: &[(u32, u32)]| {
        let mut data = vec![0; 88];
        put(&mut data, 0, 0x20);
        put(&mut data, 12, blocks * BS as u32 - 9);
        put(&mut data, 20, blocks);
        for (i, run) in runs.iter().enumerate() {
            put(&mut data, 24 + 8 * i, run.0);
            put(&mut data, 28 + 8 * i, run.1);
        }
        data
    };
    let mut more = vec![0; 72];
    put(&mut more, 0, 0x30);
    put(&mut more, 8, 727);
    put(&mut more, 12, 1);
    let mut all = vec![
        (30, "com.apple.quarantine".into(), 0, small(57)),
        (32, "big".into(), 0, large(3, &[(720, 3)])),
        (32, "split".into(), 0, large(2, &[(725, 1)])),
        (32, "split".into(), 1, more),
    ];
    for i in 0..60 {
        // The hidden link, a visible file and an ID in between.
        for id in [33, 37, 41] {
            all.push((
                id,
                format!("{i:03} {}", "long name ".repeat(11)),
                0,
                small(20 + i),
            ));
        }
    }
    crate::attributes::sample(8192, 48, &all)
}
/// With odd entries, the volume also holds what ordinary Mac drives contain and
/// Windows or this writer cannot fully handle.
fn build(odd: bool) -> Vec<u8> {
    let mut image = vec![0u8; SIZE];
    let files: [(u32, &str, u32, &[(u32, u32)], usize); 4] = [
        (
            2,
            ".journal",
            18,
            &[(LOG as u32, (LOG_LEN / BS) as u32)],
            LOG_LEN,
        ),
        (2, ".journal_info_block", 19, &[(INFO as u32, 1)], BS),
        (2, "a.txt", 16, &[(500, 1), (510, 2)], 9000),
        (17, "b.bin", 20, &[(600, 5)], 5 * BS),
    ];
    let mut head = vec![0; BS];
    head[8] = 1;
    short(&mut head, 10, 3);
    short(&mut head, 32, BS);
    short(&mut head, 34, 516);
    put(&mut head, 36, NODES as u32);
    head[51] = 0xcf;
    put(&mut head, 52, 6);
    for (i, at) in [14, 120, 248, BS - 8].into_iter().enumerate() {
        short(&mut head, BS - 2 - 2 * i, at);
    }
    let mut tree = Catalog::blank(head);
    let mut add = |pair: (Vec<u8>, Vec<u8>)| tree.add_pair(pair.0, pair.1).unwrap();
    add(record(1, "Test", 2, 4 + 9 * u32::from(odd), None));
    add(record(2, "Dir", 17, 1 + u32::from(odd), None));
    let mut used = vec![(0, 7), (BLOCKS - 1, 1)];
    used.extend(catalog(odd));
    let mut threadless = None;
    if odd {
        let pages = attributes().len() / BS;
        used.extend([(ATTRIBUTES.0, 3), (ATTRIBUTES.1, pages - 3)]);
        // Large values and the resource fork of "reserved space".
        used.extend([(720, 3), (725, 1), (727, 1), (730, 2)]);
        // (parent, name, id, block, blocks, length)
        for (parent, name, id, block, count, len) in [
            (2, "what?/now. ", 30, 700, 1, 100),
            (2, "locked", 31, 701, 1, 100),
            (2, "reserved space", 32, 702, 6, 5000),
            (2, "comp\u{e9}sed", 33, 708, 1, 100),
            (2, "no thread", 34, 709, 1, 100),
            (2, "\u{f025}", 35, 710, 1, 100),
            (2, "?", 36, 711, 1, 100),
            (17, "link", 37, 712, 1, 5),
            (39, "inside", 38, 713, 1, 100),
        ] {
            let (mut row, thread) = record(parent, name, id, 0, Some((&[(block, count)], len)));
            let k = crate::nodes::w(&row, 0) + 2;
            match id {
                31 => row[k + 3] |= 1,
                32 => {
                    row[k + 3] |= 4;
                    put(&mut row, k + 172, 6000);
                    put(&mut row, k + 180, 2);
                    put(&mut row, k + 184, 730);
                    put(&mut row, k + 188, 2);
                }
                30 | 33 => row[k + 3] |= 4,
                37 => {
                    short(&mut row, k + 42, 0o120755);
                    row[k + 48..k + 56].copy_from_slice(b"slnkrhap");
                }
                _ => {}
            }
            image[block as usize * BS..][..count as usize * BS].fill(id as u8);
            used.push((block as usize, count as usize));
            if id == 34 {
                threadless = Some((row, thread));
            } else {
                add((row, thread));
            }
        }
        for (id, name, count, own, flags) in [(39, "sealed", 1, 2, 0), (40, "pinned", 0, 0, 0x40)] {
            let (mut row, thread) = record(2, name, id, count, None);
            let k = crate::nodes::w(&row, 0) + 2;
            row[k + 41] = own;
            row[k + 3] = flags;
            add((row, thread));
        }
    }
    for (parent, name, id, runs, len) in files {
        add(record(parent, name, id, 0, Some((runs, len))));
        used.extend(runs.iter().map(|r| (r.0 as usize, r.1 as usize)));
        for &(start, count) in runs.iter().filter(|_| id == 16 || id == 20) {
            for b in start..start + count {
                image[b as usize * BS..][..BS].fill(b as u8);
            }
        }
    }
    if let Some((row, thread)) = threadless {
        tree.add_pair(row, thread.clone()).unwrap();
        tree.drop_row(&thread);
    }
    let nodes = tree.build().unwrap().concat();
    for (i, node) in nodes.chunks(BS).enumerate() {
        let [(a, len), (b, _)] = catalog(odd);
        let block = if i < len { a + i } else { b + i - len };
        image[block * BS..][..BS].copy_from_slice(node);
    }
    let mut free = BLOCKS as u32;
    for (start, count) in used {
        for b in start..start + count {
            image[BS + b / 8] |= 128 >> (b % 8);
            free -= 1;
        }
    }
    if odd {
        // The attributes fork lies in two pieces. A node of 8 KB crosses the gap.
        let fork = attributes();
        image[ATTRIBUTES.0 * BS..][..3 * BS].copy_from_slice(&fork[..3 * BS]);
        image[ATTRIBUTES.1 * BS..][..fork.len() - 3 * BS].copy_from_slice(&fork[3 * BS..]);
        for block in [720, 721, 722, 725, 727, 730, 731] {
            image[block * BS..][..BS].fill(0xee);
        }
    }
    let ext = &mut image[2 * BS..3 * BS];
    ext[8] = 1;
    short(ext, 32, BS);
    short(ext, 34, 10);
    put(ext, 36, 5);
    put(ext, 40, 4);
    ext[248] = 128;
    short(ext, BS - 6, 248);
    let info = &mut image[INFO * BS..][..BS];
    put(info, 0, 1);
    info[36..44].copy_from_slice(&((LOG * BS) as u64).to_be_bytes());
    info[44..52].copy_from_slice(&(LOG_LEN as u64).to_be_bytes());
    let log = &mut image[LOG * BS..][..512];
    log[..8].copy_from_slice(b"xLNJ\x78\x56\x34\x12");
    for (at, value) in [(8, LOG_LEN - 8192), (16, LOG_LEN - 8192), (24, LOG_LEN)] {
        log[at..at + 8].copy_from_slice(&(value as u64).to_le_bytes());
    }
    for (at, value) in [(32, LIST), (40, 512), (44, 77)] {
        log[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes());
    }
    seal(log);
    let mut h = [0; 512];
    h[..4].copy_from_slice(b"H+\0\x04");
    h[8..12].copy_from_slice(b"HFSJ");
    for (at, value) in [
        (4, 0x8000_2100),
        (12, INFO as u32),
        (32, 4 + 9 * u32::from(odd)),
        (36, 1 + 2 * u32::from(odd)),
        (40, BS as u32),
        (44, BLOCKS as u32),
        (48, free),
        (52, 700),
        (64, 50),
        (68, 5),
        (104, 1234),
    ] {
        put(&mut h, at, value);
    }
    for (at, len, start, count) in [
        (112, BLOCKS / 8, 1, 1),
        (192, 5 * BS, 2, 5),
        (272, NODES * BS, CATALOG, NODES),
    ] {
        h[at..at + 8].copy_from_slice(&(len as u64).to_be_bytes());
        put(&mut h, at + 12, count as u32);
        put(&mut h, at + 16, start as u32);
        put(&mut h, at + 20, count as u32);
    }
    if odd {
        let [(a, first), (b, rest)] = catalog(true);
        for (at, value) in [(288, a), (292, first), (296, b), (300, rest)] {
            put(&mut h, at, value as u32);
        }
        let len = attributes().len();
        h[352..360].copy_from_slice(&(len as u64).to_be_bytes());
        for (at, value) in [
            (364, len / BS),
            (368, ATTRIBUTES.0),
            (372, 3),
            (376, ATTRIBUTES.1),
            (380, len / BS - 3),
        ] {
            put(&mut h, at, value as u32);
        }
    }
    // The bitmap fork covers its whole block.
    h[112..120].copy_from_slice(&(BS as u64).to_be_bytes());
    image[1024..1536].copy_from_slice(&h);
    image[SIZE - 1024..SIZE - 512].copy_from_slice(&h);
    image
}

type Contents = BTreeMap<String, Option<Vec<u8>>>;
fn contents(s: &Session) -> Contents {
    let path = |mut id: u32| {
        let mut out = String::new();
        while id != 2 {
            out = format!("/{}{out}", s.objects[&id].name);
            id = s.objects[&id].parent;
        }
        out
    };
    s.objects
        .iter()
        .filter(|(id, _)| **id != 2)
        .map(|(&id, e)| {
            let mut data = vec![0; e.data.len()];
            if !e.dir {
                assert_eq!(s.read(id, 0, &mut data).unwrap(), data.len());
            }
            (path(id), (!e.dir).then_some(data))
        })
        .collect()
}
fn load(image: &[u8], vault: &Path) -> Result<Session> {
    Session::open(Drive::new(image, usize::MAX).disk(), vault)
}
struct Folder(PathBuf);
impl Folder {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("hfsbridge-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn names(&self) -> Vec<String> {
        std::fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }
    fn clear(&self) {
        for name in self.names() {
            std::fs::remove_file(self.0.join(name)).unwrap();
        }
    }
}
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// How macOS opens a journaled volume, after hfs_vfsutils.c and hfs_journal.c:
/// any signature but HFSJ discards the journal, otherwise records are replayed.
fn mac_opens(image: &mut [u8]) {
    let base = LOG * BS;
    let (mut at, end, size) = (
        le64(image, base + 8),
        le64(image, base + 16),
        le64(image, base + 24),
    );
    let stop = end;
    if at != stop && image[1032..1036] == *b"HFSJ" {
        let ring = |image: &[u8], from: usize, len: usize| -> Vec<u8> {
            (0..len)
                .map(|i| image[base + 512 + (from - 512 + i) % (size - 512)])
                .collect()
        };
        let next = |from: usize, len: usize| 512 + (from - 512 + len) % (size - 512);
        let mut writes = Vec::new();
        let mut last = 0;
        let mut beyond = false;
        loop {
            beyond |= at == stop;
            let mut list = ring(image, at, LIST);
            let expected = le32(&list, 8);
            list[8..12].fill(0);
            let seq = le32(&list, 28);
            if sum(&list[..32]) as usize != expected
                || (last != 0 && seq != last && seq != last + 1)
            {
                assert!(beyond, "Replay failed inside the published journal");
                break;
            }
            assert!(!beyond, "Replay ran past the published end");
            last = seq;
            let count = list[2] as usize + 256 * list[3] as usize;
            let mut data = next(at, LIST);
            for i in 1..count {
                let p = 16 + 16 * i;
                let page = ring(image, data, le32(&list, p + 8));
                assert_eq!(sum(&page) as usize, le32(&list, p + 12));
                data = next(data, page.len());
                writes.push((le64(&list, p) * 512, page));
            }
            assert_eq!(data, next(at, le32(&list, 4)));
            at = data;
        }
        for (pos, page) in writes {
            image[pos..pos + page.len()].copy_from_slice(&page);
        }
    }
    let end = image[base + 16..base + 24].to_vec();
    image[base + 8..base + 16].copy_from_slice(&end);
    seal(&mut image[base..base + 512]);
    // Mounting for writing updates the header.
    image[1032..1036].copy_from_slice(b"HFSJ");
    let writes = n(image, 1024 + 68) + 3;
    put(image, 1024 + 68, writes);
}

fn edit(s: &mut Session) {
    for name in ["/reserved space", "/comp\u{e9}sed"] {
        if let Some(id) = s.find(name) {
            s.remove(id).unwrap();
        }
    }
    let a = s.find("/a.txt").unwrap();
    s.write(a, 5000, b"changed", false, false).unwrap();
    let c = s.create("/Dir/new.bin", false).unwrap();
    s.write(c, 0, &[7; 20000], false, false).unwrap();
    s.remove(s.find("/Dir/b.bin").unwrap()).unwrap();
    // Enough entries to split the catalog and to need several block lists.
    for i in 0..150 {
        s.create(&format!("/Dir/entry with a longer name {i:03}"), i % 2 == 0)
            .unwrap();
    }
    s.rename(a, "/Dir/\u{e4}.txt", false).unwrap();
}

#[test]
fn power_loss_on_a_plain_volume() -> Result<()> {
    power_loss(false)
}
#[test]
fn power_loss_on_an_odd_volume() -> Result<()> {
    power_loss(true)
}
#[test]
fn deleting_removes_mac_extras() -> Result<()> {
    let vault = Folder::new("extras");
    let image = build(true);
    let drive = Drive::new(&image, usize::MAX);
    let mut s = Session::open(drive.disk(), &vault.0)?;
    let count = |s: &Session, id| s.attributes().unwrap().count(id);
    assert_eq!(s.attributes().unwrap().records(), 184);
    assert_eq!((count(&s, 32), s.baggage(32)), (3, 2 + 5));
    let spare = s.find("/a.txt").unwrap();

    // Resource fork, a large value in two records and the reserved blocks.
    let free = s.free;
    s.remove(32).unwrap();
    assert_eq!(s.free, free + 6 + 2 + 5);
    s.checkpoint()?;
    assert_eq!(
        (
            count(&s, 32),
            count(&s, 37),
            s.attributes().unwrap().records()
        ),
        (0, 60, 181)
    );
    // Replacing a file takes its attributes along. Whole leaves empty out.
    s.rename(spare, "/comp\u{e9}sed", true).unwrap();
    s.checkpoint()?;
    assert_eq!((count(&s, 33), s.attributes().unwrap().records()), (0, 121));
    // Changing or renaming a file keeps them.
    s.write(30, 0, b"new", false, false).unwrap();
    s.rename(30, "/other name", false).unwrap();
    s.checkpoint()?;
    assert_eq!(count(&s, 30), 1);
    s.remove(30).unwrap();
    s.checkpoint()?;
    // What belongs to entries that are not shown stays as it was.
    let tree = s.attributes().unwrap();
    assert_eq!(
        (tree.count(37), tree.count(41), tree.records()),
        (60, 60, 120)
    );
    let again = load(&drive.live(), &vault.0)?;
    assert_eq!((again.free, contents(&again)), (s.free, contents(&s)));

    // The last record empties the tree.
    let tree = again.attributes().unwrap();
    let mut empty = drive.live();
    for (pos, page) in tree.remove(&[37, 41].into())? {
        empty[pos as usize..][..page.len()].copy_from_slice(&page);
    }
    let tree = load(&empty, &vault.0)?;
    assert_eq!(tree.attributes().unwrap().records(), 0);

    // An unknown record leaves the tree alone and protects marked files only.
    let mut strange = image.clone();
    let at = (0..strange.len() - 4)
        .find(|&i| strange[i..].starts_with(&[0, 0, 0, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 57]))
        .unwrap();
    strange[at + 3] = 0x40;
    let mut s = load(&strange, &vault.0)?;
    assert!(s.attributes().is_none());
    assert!(s.remove(30).is_none() && s.remove(spare).is_some());
    s.checkpoint()?;
    Ok(())
}
/// Cut the power at every write and flush of a commit.
fn power_loss(odd: bool) -> Result<()> {
    let vault = Folder::new(if odd { "odd-cut" } else { "cut" });
    let mut random = Random(0x1234_5678_9abc_def1);
    {
        let base = build(odd);
        let old = contents(&load(&base, &vault.0)?);
        assert_eq!(old.len(), if odd { 3 + 7 } else { 3 });
        let mut seen = [0; 2];
        let mut done = false;
        for cut in 1.. {
            for _ in 0..4 {
                vault.clear();
                let drive = Drive::new(&base, usize::MAX);
                let mut s = Session::open(drive.disk(), &vault.0)?;
                edit(&mut s);
                let new = contents(&s);
                assert!(
                    s.grown > 150,
                    "The edits must reach the drive in one commit"
                );
                drive.0.lock().unwrap().left = cut;
                done = s.checkpoint().is_ok();
                drive.0.lock().unwrap().left = usize::MAX;
                if done {
                    assert_eq!(contents(&s), new);
                    assert!(vault.names().is_empty());
                    break;
                }
                // A device that stops answering ends the session.
                assert!(s.halted && s.checkpoint().is_err());
                let image = drive.after_cut(&mut random);
                let intent = std::fs::read(vault.0.join("pending.bin")).ok();
                let judge = |image: &[u8]| -> usize {
                    let found = contents(&load(image, &vault.0).unwrap());
                    assert!(found == old || found == new, "Mixed state after cut {cut}");
                    usize::from(found == new)
                };

                // First case: a Mac sees the drive before Windows does.
                let mut mac = image.clone();
                mac_opens(&mut mac);
                let state = judge(&mac);
                if intent.is_some() {
                    Session::resolve(Drive::new(&mac, usize::MAX).disk(), &vault.0)?;
                    assert!(!vault.0.join("pending.bin").exists());
                    assert_eq!(judge(&mac), state);
                }

                // Second case: Windows recovers, and loses power again while doing so.
                vault.clear();
                let Some(intent) = intent else {
                    assert_eq!(judge(&image), 0);
                    continue;
                };
                std::fs::write(vault.0.join("pending.bin"), intent)?;
                let again = Drive::new(&image, random.below(40));
                let first = Session::resolve(again.disk(), &vault.0);
                let image = if first.is_ok() {
                    again.live()
                } else {
                    let image = again.after_cut(&mut random);
                    let drive = Drive::new(&image, usize::MAX);
                    Session::resolve(drive.disk(), &vault.0)?;
                    drive.live()
                };
                assert!(vault.names().is_empty());
                seen[judge(&image)] += 1;
            }
            if done {
                break;
            }
        }
        assert!(seen[0] > 0 && seen[1] > 0, "{seen:?}");
        eprintln!("Recovered as old/new: {seen:?}");
    }
    Ok(())
}

#[test]
fn odd_entries_stay_intact() -> Result<()> {
    let vault = Folder::new("odd");
    let image = build(true);
    let raw = |image: &[u8]| {
        Catalog::from_disk(
            &Drive::new(image, usize::MAX).disk(),
            &catalog(true).map(|(a, n)| ((a * BS) as u64, ((a + n) * BS) as u64)),
            BS,
            NODES as u32,
        )
        .unwrap()
        .all_rows()
    };
    let before = raw(&image);
    let drive = Drive::new(&image, usize::MAX);
    let mut s = Session::open(drive.disk(), &vault.0)?;
    let free = s.free;

    // Forbidden characters appear as the stand-ins macOS uses on Windows shares.
    let odd = s.find("/what\u{f025}\u{f022}now.\u{f028}").unwrap();
    assert_eq!(odd, 30);
    // Two names with one Windows form, and a file without its thread, are not shown.
    for id in [34, 35, 36, 37] {
        assert!(!s.objects.contains_key(&id));
    }
    // Locked items refuse every change. Their folder protects its entries.
    let locked = s.find("/locked").unwrap();
    let sealed = s.find("/sealed").unwrap();
    let inside = s.find("/sealed/inside").unwrap();
    assert_eq!(s.info(locked).unwrap()[0], 2);
    assert!(s.write(locked, 0, b"x", false, false).is_none());
    assert!(s.resize(locked, 0, false).is_none());
    for id in [locked, sealed, inside, s.find("/pinned").unwrap()] {
        assert!(s.remove(id).is_none() && s.rename(id, "/Dir/moved", false).is_none());
    }
    assert!(s.create("/sealed/new", false).is_none());
    assert!(s.rename(odd, "/sealed/new", false).is_none());
    assert!(s.rename(odd, "/locked", true).is_none());
    assert!(!s.dirty);
    // Contents of an unlocked file in a locked folder can change, as on a Mac.
    s.write(inside, 0, b"x", false, false).unwrap();
    // A folder that holds something unseen cannot be deleted.
    s.remove(s.find("/Dir/b.bin").unwrap()).unwrap();
    let dir = s.find("/Dir").unwrap();
    assert!(s.list(dir).unwrap().len() == 2 && s.remove(dir).is_none());
    // A name reserved by something unseen, and names with a special meaning.
    for name in [
        "/no thread",
        "/Dir/LINK",
        "/\u{f029}journal",
        "/\u{f029}",
        "/Dir/\u{f029}\u{f029}",
    ] {
        assert!(s.create(name, false).is_none(), "{name}");
    }
    s.create("/Dir/new\u{f022}name\u{f029}", false).unwrap();
    assert!(s.create("/Dir/NEW\u{f022}name.", false).is_none());
    s.checkpoint()?;

    // Only the touched rows differ, everything else is byte for byte the same.
    let after = raw(&drive.live());
    let ids = |rows: &std::collections::BTreeSet<Vec<u8>>,
               other: &std::collections::BTreeSet<Vec<u8>>| {
        rows.difference(other)
            .filter(|row| crate::nodes::w(row, crate::nodes::w(row, 0) + 2) < 3)
            .map(|row| n(row, crate::nodes::w(row, 0) + 10))
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(ids(&before, &after), [17, 20, 38].into());
    assert_eq!(ids(&after, &before), [17, 38, 50].into());
    assert!(after
        .iter()
        .any(|row| row[8..].starts_with(&[0, b'n', 0, b'e', 0, b'w', 0, b'/'])));

    // Reserved space is freed with the first change and the bitmap agrees.
    assert_eq!(s.free, free + 5);
    let file = s.find("/reserved space").unwrap();
    assert_eq!(s.objects[&file].slack, 4);
    s.write(file, 4999, b"end", false, false).unwrap();
    s.rename(s.find("/comp\u{e9}sed").unwrap(), "/renamed", false)
        .unwrap();
    s.checkpoint()?;
    assert_eq!(s.free, free + 5 + 4);
    assert_eq!(s.objects[&file].slack, 0);
    let again = load(&drive.live(), &vault.0)?;
    assert_eq!(contents(&again), contents(&s));
    assert_eq!(
        contents(&again)["/reserved space"].as_ref().unwrap()[4998..],
        *b"\x20end"
    );
    Ok(())
}

#[test]
fn many_commits_around_the_journal() -> Result<()> {
    let vault = Folder::new("many");
    let drive = Drive::new(&volume(), usize::MAX);
    let mut s = Session::open(drive.disk(), &vault.0)?;
    let mut random = Random(0xfeed_beef_1234_5677);
    let mut model = contents(&s);
    for round in 0..150 {
        for _ in 0..1 + random.below(4) {
            let files: Vec<_> = model
                .iter()
                .filter(|(_, v)| v.is_some())
                .map(|(k, _)| k.clone())
                .collect();
            let pick = files.get(random.below(files.len().max(1))).cloned();
            match (random.below(5), pick) {
                (1 | 2, Some(path)) => {
                    let id = s.find(&path).unwrap();
                    let data = model.get_mut(&path).unwrap().as_mut().unwrap();
                    let at = random.below(data.len() + 6000);
                    let bytes = vec![round as u8 + 1; 1 + random.below(9000)];
                    s.write(id, at, &bytes, false, false).unwrap();
                    data.resize(data.len().max(at + bytes.len()), 0);
                    data[at..at + bytes.len()].copy_from_slice(&bytes);
                }
                (3, Some(path)) => {
                    let len = random.below(20000);
                    s.resize(s.find(&path).unwrap(), len, false).unwrap();
                    model
                        .get_mut(&path)
                        .unwrap()
                        .as_mut()
                        .unwrap()
                        .resize(len, 0);
                }
                (4, Some(path)) if files.len() > 3 => {
                    s.remove(s.find(&path).unwrap()).unwrap();
                    model.remove(&path);
                }
                _ => {
                    let path = format!("/Dir/file {round} {}", random.below(1000));
                    if s.create(&path, false).is_some() {
                        model.insert(path, Some(Vec::new()));
                    }
                }
            }
        }
        s.checkpoint()?;
        assert_eq!(contents(&s), model);
        assert_eq!(s.replacing, 0);
    }
    assert_eq!(contents(&load(&drive.live(), &vault.0)?), model);
    assert!(vault.names().is_empty());
    Ok(())
}

#[test]
fn full_volume_is_not_fatal() -> Result<()> {
    let vault = Folder::new("full");
    let drive = Drive::new(&volume(), usize::MAX);
    let mut s = Session::open(drive.disk(), &vault.0)?;
    let id = s.create("/Dir/large", false).unwrap();
    let mut at = 0;
    while s.write(id, at, &[9; 65536], false, false).is_some() {
        at += 65536;
        assert!(at < SIZE);
    }
    assert!(!s.halted && s.objects[&id].data.len() == at);
    // Fill the rest, commit, and rewrite blocks although almost nothing is free.
    while s.write(id, at, &[8; BS], false, false).is_some() {
        at += BS;
    }
    s.checkpoint()?;
    assert!(s.free < 2, "{}", s.free);
    let a = s.find("/a.txt").unwrap();
    assert!(s.write(a, 0, &[1; 3 * BS], false, true).is_none());
    s.remove(id).unwrap();
    s.write(a, 0, &[1; 9000], false, true).unwrap();
    s.checkpoint()?;
    assert_eq!(contents(&s)["/a.txt"], Some(vec![1; 9000]));
    // The catalog refuses further names before a commit could fail.
    let mut count = 0;
    let nodes = |s: &Session| s.base.tree.total_nodes();
    while s.catalog_admits() {
        s.create(&format!("/Dir/{} {count:04}", "n".repeat(240)), true)
            .unwrap();
        count += 1;
    }
    // It has grown until nearly nothing was free.
    assert!(
        count > 1000 && nodes(&s) > NODES + 512 && s.free < 200,
        "{count} {}",
        s.free
    );
    s.checkpoint()?;
    assert_eq!(s.objects.len(), 4 + count);
    Ok(())
}

#[test]
fn local_failures_and_foreign_changes() -> Result<()> {
    let vault = Folder::new("local");
    let image = volume();
    let drive = Drive::new(&image, usize::MAX);
    let mut s = Session::open(drive.disk(), &vault.0)?;
    // The descriptor cannot be stored. Nothing reaches the metadata, a retry works.
    let blocker = vault.0.join("preparing.bin");
    std::fs::create_dir(&blocker)?;
    s.create("/Dir/x", true).unwrap();
    assert!(s.checkpoint().is_err() && !s.halted);
    assert!(drive.live()[..INFO * BS] == image[..INFO * BS]);
    std::fs::remove_dir(&blocker)?;
    s.checkpoint()?;
    // A leftover from a crash while it was being written is only set aside.
    std::fs::write(&blocker, b"torn")?;
    crate::direct::discard_unfinished(&vault.0)?;
    assert!(vault
        .names()
        .iter()
        .all(|name| name.starts_with("aborted-")));
    vault.clear();

    // Wrong counts in the header are found before the volume opens for writing.
    let mut wrong = image.clone();
    wrong[1024 + 35] += 1;
    assert!(load(&wrong, &vault.0).is_err());

    // An idle session notices that somebody else changed the volume.
    s.checkpoint()?;
    drive.0.lock().unwrap().live[1024 + 71] ^= 1;
    assert!(s.checkpoint().is_err() && s.halted);

    // A damaged descriptor is refused and kept.
    let drive = Drive::new(&image, usize::MAX);
    let mut s = Session::open(drive.disk(), &vault.0)?;
    s.create("/Dir/x", true).unwrap();
    s.prepare()?;
    let pending = vault.0.join("pending.bin");
    let good = std::fs::read(&pending)?;
    let mut bad = good.clone();
    bad[2000] ^= 1;
    std::fs::write(&pending, bad)?;
    assert!(crate::direct::recover(&drive.disk(), &vault.0).is_err() && pending.exists());
    std::fs::write(&pending, good)?;
    assert_eq!(
        crate::direct::recover(&drive.disk(), &vault.0)?,
        Outcome::Settled
    );
    // A proposed view cannot be written.
    let view = drive.disk().preview([(1024, vec![1; 512])].into())?;
    let mut b = [0; 1536];
    view.read(512, &mut b)?;
    assert!(b[512..1024] == [1; 512] && b[1024..] == image[1536..2048]);
    assert!(view.write_sectors(4096, &[0; 512]).is_err());
    Ok(())
}

/// Random insertions, changes and deletions, each round applied to the nodes on disk.
#[test]
fn catalog_edits_stay_local() -> Result<()> {
    const COUNT: usize = 900;
    let mut random = Random(77);
    let mut head = vec![0; BS];
    head[8] = 1;
    short(&mut head, 10, 3);
    short(&mut head, 32, BS);
    short(&mut head, 34, 516);
    put(&mut head, 36, COUNT as u32);
    head[51] = 0xcf;
    put(&mut head, 52, 6);
    for (i, at) in [14, 120, 248, BS - 8].into_iter().enumerate() {
        short(&mut head, BS - 2 - 2 * i, at);
    }
    let mut tree = Catalog::blank(head);
    let (row, thread) = record(1, "Test", 2, 0, None);
    tree.add_pair(row, thread)?;
    let mut image = tree.build()?.concat();
    image.resize(COUNT * BS, 0);
    let spans = [(0, (COUNT * BS) as u64)];
    let mut names: BTreeMap<u32, String> = BTreeMap::new();
    let mut next = 100;
    let mut tallest = 0;
    for round in 0..120 {
        let disk = Disk::simulated(Drive::whole(&image), image.len() as u64);
        let mut tree = Catalog::from_disk(&disk, &spans, BS, COUNT as u32)?;
        // Without a change only the header is written, and it is the same.
        let same = tree.edit()?;
        assert!(same.len() == 1 && same[&0] == image[..BS]);
        // Grow first, shrink later, and end with nearly nothing.
        let grow = round < 60;
        let mut touched = 0;
        for _ in 0..random.below(if round % 10 == 0 { 400 } else { 12 }) {
            touched += 1;
            if names.is_empty() || random.below(4) < if grow { 3 } else { 1 } {
                let long = "x".repeat(random.below(200));
                let name = format!("{:05} {long}", random.below(100000));
                if names.values().any(|n| *n == name) {
                    continue;
                }
                let (row, thread) = record(2, &name, next, 0, Some((&[], 0)));
                tree.add_pair(row, thread)?;
                names.insert(next, name);
                next += 1;
            } else {
                let at = random.below(names.len());
                let (id, name) = names.iter().nth(at).map(|(a, b)| (*a, b.clone())).unwrap();
                tree.detach(2, &name, id, false)?;
                names.remove(&id);
            }
        }
        if round == 119 {
            for (id, name) in std::mem::take(&mut names) {
                tree.detach(2, &name, id, false)?;
            }
        }
        let pages = tree.edit()?;
        if touched < 12 && round < 119 {
            assert!(pages.len() <= 1 + 12 * touched, "{} {touched}", pages.len());
        }
        for (id, node) in pages {
            image[id as usize * BS..][..BS].copy_from_slice(&node);
        }
        let disk = Disk::simulated(Drive::whole(&image), image.len() as u64);
        let after = Catalog::from_disk(&disk, &spans, BS, COUNT as u32)?;
        assert!(after.all_rows() == tree.all_rows());
        tallest = tallest.max(crate::nodes::w(&image, 14));
    }
    assert!(tallest >= 3 && crate::nodes::w(&image, 14) == 1);
    Ok(())
}

/// Cuts the power during saves on a volume made by a Mac and stores the results for
/// macOS to judge. HFS_CUTS names the image; the cases go into a folder beside it.
#[test]
#[ignore = "needs an image from the Mac tests"]
fn cuts_for_a_mac() -> Result<()> {
    let Ok(source) = std::env::var("HFS_CUTS") else {
        return Ok(());
    };
    let base = std::fs::read(&source)?;
    let out = PathBuf::from(source).with_extension("cuts");
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out)?;
    let vault = Folder::new("cuts");
    let mut random = Random(4711);
    let open = |image: &[u8], left| {
        let drive = Drive::new(image, left);
        let disk = Disk::simulated(drive.clone(), image.len() as u64);
        (drive, disk)
    };
    let manifest = |s: &Session, name: &str| -> Result<()> {
        let mut text = String::new();
        for (path, data) in contents(s) {
            if let Some(data) = data {
                let path = crate::names::from_windows(&path).replace(':', "\u{1}");
                text += &format!("{path}\0{}\0{}\n", data.len(), {
                    let mut sum = 0u32;
                    for b in &data {
                        sum = sum.wrapping_mul(31).wrapping_add(*b as u32);
                    }
                    sum
                });
            }
        }
        std::fs::write(out.join(name), text)
    };
    let work = |s: &mut Session| {
        for i in 1..=120 {
            s.remove(s.find(&format!("/Many files/note {i}.txt")).unwrap())
                .unwrap();
        }
        s.remove(s.find("/tagged.bin").unwrap()).unwrap();
        s.create("/Neu", true).unwrap();
        for i in 0..60 {
            let id = s.create(&format!("/Neu/from windows {i:03}.txt"), false);
            s.write(id.unwrap(), 0, &vec![i as u8; 50 * i], false, false)
                .unwrap();
        }
        let id = s.find("/Many files/note 200.txt").unwrap();
        s.rename(id, "/Neu/moved.txt", false).unwrap();
        s.write(id, 3, &[b'x'; 9000], false, false).unwrap();
        // Large enough to go ahead of the save.
        s.step = 16;
        let id = s.create("/Neu/ahead.bin", false).unwrap();
        for i in 0..40 {
            s.write(id, i * 15000, &vec![i as u8; 15000], false, false)
                .unwrap();
        }
        assert!(s.objects[&id].data.placed(0).is_some());
        assert_eq!(s.grown, 63, "Everything must go into one commit");
    };
    let old = Session::open(open(&base, usize::MAX).1, &vault.0)?;
    manifest(&old, "old")?;
    let mut cases = 0;
    let mut replays = 0;
    for cut in 1.. {
        vault.clear();
        let (drive, disk) = open(&base, usize::MAX);
        let mut s = Session::open(disk, &vault.0)?;
        work(&mut s);
        if cut == 1 {
            manifest(&s, "new")?;
        }
        drive.0.lock().unwrap().left = cut;
        let done = s.checkpoint().is_ok();
        let image = drive.after_cut(&mut random);
        let log = n(&image, 1024 + 12) as usize * BS;
        let at = u64::from_be_bytes(image[log + 36..log + 44].try_into().unwrap()) as usize;
        let open_journal = image[at + 8..at + 16] != image[at + 16..at + 24];
        replays += usize::from(open_journal);
        // All cases with an open journal, few of the others.
        if open_journal && replays % 2 == 0 || cut % 8 == 1 && cases < 40 || done {
            let mut patch = Vec::new();
            for (i, (a, b)) in base.chunks(BS).zip(image.chunks(BS)).enumerate() {
                if a != b {
                    patch.extend((i as u32).to_be_bytes());
                    patch.extend(b);
                }
            }
            let kind = if open_journal { "replay" } else { "plain" };
            std::fs::write(out.join(format!("{cut:04}-{kind}.patch")), patch)?;
            cases += 1;
        }
        if done {
            break;
        }
    }
    eprintln!("{cases} cases, {replays} with an open journal");
    assert!(replays > 3);
    Ok(())
}

/// The power goes while the catalog gets more blocks.
#[test]
fn power_loss_while_the_catalog_grows() -> Result<()> {
    let vault = Folder::new("grow");
    let mut random = Random(99);
    let drive = Drive::new(&volume(), usize::MAX);
    let mut s = Session::open(drive.disk(), &vault.0)?;
    for i in 0..200 {
        s.create(&format!("/Dir/{} {i:04}", "n".repeat(200)), true)
            .unwrap();
    }
    s.checkpoint()?;
    let mut base = drive.live();
    for round in 0..2 {
        let old = contents(&load(&base, &vault.0)?);
        let total = |image: &[u8]| n(image, 1024 + 284);
        let mut seen = [0; 2];
        for cut in 1.. {
            vault.clear();
            let drive = Drive::new(&base, usize::MAX);
            let mut s = Session::open(drive.disk(), &vault.0)?;
            drive.0.lock().unwrap().left = cut;
            let done = s.enlarge_catalog().is_ok();
            drive.0.lock().unwrap().left = usize::MAX;
            if done {
                assert!(total(&drive.live()) >= total(&base) + 64);
                let id = s
                    .create(&format!("/Dir/after growth {round}"), false)
                    .unwrap();
                s.write(id, 0, b"still works", false, false).unwrap();
                s.checkpoint()?;
                base = drive.live();
                break;
            }
            let mut image = drive.after_cut(&mut random);
            if vault.0.join("pending.bin").exists() {
                let drive = Drive::new(&image, usize::MAX);
                Session::resolve(drive.disk(), &vault.0)?;
                let mut mac = image.clone();
                mac_opens(&mut mac);
                assert_eq!(contents(&load(&mac, &vault.0)?), old);
                image = drive.live();
            }
            assert_eq!(contents(&load(&image, &vault.0)?), old);
            seen[usize::from(total(&image) > total(&base))] += 1;
        }
        assert!(seen[0] > 0 && seen[1] > 0, "{seen:?}");
    }
    Ok(())
}

/// Where the time of a commit goes. HFS_BIG names an image with many files.
#[test]
#[ignore = "needs an image from the Mac tests"]
fn commit_time() -> Result<()> {
    let Ok(source) = std::env::var("HFS_BIG") else {
        return Ok(());
    };
    let vault = Folder::new("time");
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .open(source)?;
    let size = file.metadata()?.len();
    let disk = Disk::simulated(file, size);
    let lap = |name: &str, t: &mut std::time::Instant| {
        eprintln!("TIME {name} {:.2}", t.elapsed().as_secs_f32());
        *t = std::time::Instant::now();
    };
    let mut t = std::time::Instant::now();
    let quick = disk.buffered();
    let volume = Volume::load(quick.clone())?;
    lap("volume", &mut t);
    let layout = {
        let mut h = [0; 512];
        disk.read(1024, &mut h)?;
        crate::direct::Layout::parse(&disk, &h)?
    };
    let tree = Catalog::from_disk(
        &quick,
        &layout.metadata[2],
        layout.catalog_size,
        layout.catalog_nodes,
    )?;
    lap("tree", &mut t);
    let copy = tree.clone();
    lap("clone", &mut t);
    drop((copy, tree, volume));
    lap("drop", &mut t);
    let mut s = Session::open(disk, &vault.0)?;
    lap("open", &mut t);
    s.create(&format!("/Time {}", now()), true).unwrap();
    s.render(|_, _| Ok(()))?;
    lap("render", &mut t);
    let next = s.prepare()?;
    lap("prepare", &mut t);
    s.agrees(&next.1)?;
    lap("agrees", &mut t);
    next.0.publish()?;
    lap("publish", &mut t);
    Ok(())
}

#[test]
fn announced_sizes_wait_for_the_data() -> Result<()> {
    let vault = Folder::new("announced");
    let drive = Drive::new(&volume(), usize::MAX);
    let mut s = Session::open(drive.disk(), &vault.0)?;
    let id = s.create("/copy", false).unwrap();
    s.opened(id);
    let free = s.stats()[2];
    let full = 600 * BS;
    s.announce(id, full).unwrap();
    assert_eq!(
        (s.info(id).unwrap()[1], s.stats()[2]),
        (full as u64, free - 600)
    );
    assert!(s.announce(id, SIZE).is_none());
    s.write(id, 0, &[5; 3 * BS], false, true).unwrap();
    // The volume holds what has arrived. The session still knows the full size.
    s.checkpoint()?;
    let there = load(&drive.live(), &vault.0)?;
    assert_eq!(there.objects[&id].data.len(), 3 * BS);
    assert_eq!((s.size(id), s.stats()[2]), (full, free - 600));
    let mut end = [9; 10];
    assert_eq!(s.read(id, full - 5, &mut end), Some(5));
    assert_eq!(end[..5], [0; 5]);
    // Another file cannot take the room.
    let other = s.create("/other", false).unwrap();
    assert!(s.resize(other, (free as usize - 599) * BS, false).is_none());
    s.write(id, 3 * BS, &[6; 10], false, true).unwrap();
    s.closed(id);
    s.checkpoint()?;
    let there = load(&drive.live(), &vault.0)?;
    let data = &contents(&there)["/copy"];
    let data = data.as_ref().unwrap();
    assert!(data.len() == full && data[3 * BS] == 6 && data[3 * BS + 10..].iter().all(|b| *b == 0));
    Ok(())
}

/// A volume left open by a Mac reads the same as after the replay by a Mac.
/// Reads across changed pages, pieces of the file and a shortened end.
#[test]
fn reads_join_disk_and_memory() -> Result<()> {
    let mut random = Random(0x1234_5678_9abc);
    let image: Vec<u8> = (0..1 << 20).map(|_| random.below(256) as u8).collect();
    let disk = Arc::new(Drive::whole(&image).disk());
    let runs = [(7u32, 5u32), (40, 1), (20, 9), (100, 30)];
    for round in 0..200 {
        let size = 44 * 4096 + random.below(4096) + 1;
        let fork = crate::hfs::Fork {
            size: size as u64,
            blocks: 45,
            ext: runs.to_vec(),
        };
        let mut want: Vec<u8> = Vec::new();
        for (at, n) in runs {
            want.extend(&image[at as usize * 4096..(at + n) as usize * 4096]);
        }
        want.truncate(size);
        let mut c = crate::content::Content::stored(disk.clone(), fork);
        for _ in 0..round % 8 {
            if random.below(4) == 0 {
                let len = random.below(50 * 4096);
                c.resize(len)?;
                want.resize(len, 0);
            }
            let from = random.below(want.len() + 1);
            let len = random.below(want.len() - from + 1).min(random.below(20000));
            c.write(from, &vec![round as u8; len])?;
            want[from..from + len].fill(round as u8);
        }
        for _ in 0..20 {
            let from = random.below(want.len() + 1);
            let mut got = vec![1; random.below(want.len() - from + 1)];
            c.read(from, &mut got)?;
            assert!(got == want[from..from + got.len()], "round {round}");
        }
        let mut got = vec![1; want.len()];
        c.read(0, &mut got)?;
        assert!(got == want, "round {round}");
    }
    Ok(())
}
#[test]
fn unfinished_journal_is_read_in_memory() -> Result<()> {
    let vault = Folder::new("replay");
    let mut random = Random(31);
    let base = volume();
    let mut found = 0;
    for cut in 1.. {
        vault.clear();
        let drive = Drive::new(&base, usize::MAX);
        let mut s = Session::open(drive.disk(), &vault.0)?;
        edit(&mut s);
        drive.0.lock().unwrap().left = cut;
        if s.checkpoint().is_ok() {
            break;
        }
        let mut image = drive.after_cut(&mut random);
        let log = LOG * BS;
        if image[log + 8..log + 16] == image[log + 16..log + 24] {
            continue;
        }
        // macOS clears this mark while a volume is in use.
        image[1030] &= !1;
        let before = image.clone();
        let there = Drive::new(&image, usize::MAX);
        let seen = Volume::load(crate::journal::replayed(there.disk())?)?;
        assert!(there.live() == before);
        assert!(load(&image, &vault.0).is_err());
        let mut mac = image.clone();
        mac_opens(&mut mac);
        mac[1030] |= 1;
        let whole = Volume::load(Drive::new(&mac, usize::MAX).disk())?;
        let list = |v: &Volume| -> BTreeMap<u32, (String, u64)> {
            let mut out = BTreeMap::new();
            for e in v.items.values() {
                let mut data = vec![0; e.fork.size as usize];
                e.fork.read(&v.disk, BS as u64, 0, &mut data).unwrap();
                let sum = data
                    .iter()
                    .fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(*b as u64));
                out.insert(e.id, (e.name.to_string_lossy().into_owned(), sum));
            }
            out
        };
        assert_eq!(list(&seen), list(&whole));
        found += 1;
    }
    assert!(found > 20);
    Ok(())
}

#[test]
fn names_of_macos_are_taken() -> Result<()> {
    let vault = Folder::new("names");
    let drive = Drive::new(&volume(), usize::MAX);
    let mut s = Session::open(drive.disk(), &vault.0)?;
    // Only the names of macOS are taken in the top folder.
    assert!(s.create("/.Trashes", true).is_none() && s.create("/.journal", false).is_none());
    s.create("/.config", true).unwrap();
    s.checkpoint()?;
    assert!(s.find("/.config").is_some());
    s.remove(s.find("/.config").unwrap()).unwrap();
    s.checkpoint()?;
    Ok(())
}

/// Cut the power at every write while file data goes ahead of the save, and in the save.
#[test]
fn power_loss_while_writing_ahead() -> Result<()> {
    let vault = Folder::new("ahead");
    let base = volume();
    let old = contents(&load(&base, &vault.0)?);
    let work = |s: &mut Session| -> Option<()> {
        s.step = 4;
        let a = s.find("/a.txt")?;
        for i in 0..12 {
            s.write(a, i * 5000, &[i as u8 + 1; 5000], false, false)?;
        }
        let gone = s.create("/gone", false)?;
        s.write(gone, 0, &[9; 50000], false, false)?;
        let c = s.create("/Dir/new.bin", false)?;
        s.write(c, 0, &[7; 90000], false, false)?;
        s.remove(gone)?;
        // Into the middle of what has gone ahead, and a new end in it.
        s.write(c, 30000, &[8; 5000], false, false)?;
        s.resize(c, 70000, false)?;
        s.write(c, 75000, &[6; 40000], false, false).map(|_| ())
    };
    let new = {
        let drive = Drive::whole(&base);
        let mut s = Session::open(drive.disk(), &vault.0)?;
        work(&mut s).unwrap();
        assert!(s
            .objects
            .values()
            .any(|e| e.data.placed_blocks().count() > 1));
        let new = contents(&s);
        s.checkpoint()?;
        assert!(contents(&s) == new && s.early.is_some());
        new
    };
    let (mut random, mut seen, mut ahead) = (Random(0x7654_3210_1234), [0; 2], 0);
    for cut in 0.. {
        for _ in 0..3 {
            vault.clear();
            let drive = Drive::whole(&base);
            let mut s = Session::open(drive.disk(), &vault.0)?;
            drive.0.lock().unwrap().left = cut;
            let worked = work(&mut s).is_some();
            let done = s.checkpoint().is_ok();
            drive.0.lock().unwrap().left = usize::MAX;
            if done {
                assert!(worked && contents(&s) == new && seen[0] > 0 && seen[1] > 0);
                eprintln!("Recovered as old/new: {seen:?}, {ahead} cuts before the save");
                return Ok(());
            }
            assert!(s.halted && s.checkpoint().is_err());
            let mut image = drive.after_cut(&mut random);
            if vault.0.join("pending.bin").exists() {
                let again = Drive::whole(&image);
                Session::resolve(again.disk(), &vault.0)?;
                image = again.live();
            } else {
                ahead += 1;
            }
            let found = contents(&load(&image, &vault.0)?);
            assert!(found == old || found == new, "Mixed state after cut {cut}");
            seen[usize::from(found == new)] += 1;
        }
    }
    unreachable!()
}
/// Random work on files whose data is in memory, ahead on the volume, and committed.
#[test]
fn many_changes_ahead_of_the_save() -> Result<()> {
    let vault = Folder::new("ahead-many");
    let drive = Drive::whole(&volume());
    let mut s = Session::open(drive.disk(), &vault.0)?;
    let mut random = Random(0xabcd_ef01_2345);
    let mut files: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    let (mut ahead, mut full) = (0, 0);
    for round in 0..4000u32 {
        s.step = 1 + random.below(12);
        let keys: Vec<u32> = files.keys().copied().collect();
        let pick = keys.get(random.below(keys.len().max(1))).copied();
        match (random.below(24), pick) {
            (0, _) => {
                if let Some(id) = s.create(&format!("/file {round}"), false) {
                    files.insert(id, Vec::new());
                }
            }
            (1, Some(id)) if keys.len() > 4 => {
                s.remove(id).unwrap();
                files.remove(&id);
            }
            (2, Some(id)) => {
                let len = random.below(files[&id].len() + 9000);
                if s.resize(id, len, false).is_some() {
                    files.get_mut(&id).unwrap().resize(len, 0);
                }
            }
            (3 | 4, Some(id)) => {
                let data = &files[&id];
                let from = random.below(data.len() + 1);
                let mut got = vec![1; random.below(data.len() - from + 1)];
                s.read(id, from, &mut got).unwrap();
                assert!(got == data[from..from + got.len()], "round {round}");
            }
            (6, _) => {
                s.checkpoint()?;
                assert_eq!(s.replacing, 0);
            }
            (_, Some(id)) => {
                let data = files.get_mut(&id).unwrap();
                // Mostly appending, as programs do.
                let at = if random.below(3) > 0 {
                    data.len()
                } else {
                    random.below(data.len() + 5000)
                };
                let bytes = vec![round as u8 | 1; 1 + random.below(90000)];
                if s.write(id, at, &bytes, false, false).is_some() {
                    data.resize(data.len().max(at + bytes.len()), 0);
                    data[at..at + bytes.len()].copy_from_slice(&bytes);
                } else {
                    full += 1;
                    if keys.len() > 1 {
                        s.remove(id).unwrap();
                        files.remove(&id);
                    }
                }
            }
            _ => {}
        }
        ahead += usize::from(
            s.objects
                .values()
                .any(|e| e.data.placed_blocks().count() > 0),
        );
    }
    s.checkpoint()?;
    for (id, data) in &files {
        let mut got = vec![1; data.len()];
        s.read(*id, 0, &mut got).unwrap();
        assert!(got == *data);
    }
    let again = load(&drive.live(), &vault.0)?;
    assert_eq!(again.free, s.free);
    assert!(contents(&again) == contents(&s));
    eprintln!("{ahead} rounds with data ahead, {full} refused for lack of space");
    assert!(ahead > 1000 && full > 0);
    Ok(())
}

#[test]
fn files_and_folders() -> Result<()> {
    let vault = Folder::new("files");
    let mut s = load(&volume(), &vault.0)?;
    let free = s.free;
    let a = s.create("/a", true).unwrap();
    let b = s.create("/a/b", true).unwrap();
    let f = s.create("/a/b/Gr\u{fc}n.txt", false).unwrap();
    assert_eq!(s.find("/A/B/GRU\u{308}N.TXT"), Some(f));
    assert!(s.create("/A/b/GR\u{dc}N.txt", false).is_none());
    assert!(s.rename(a, "/a/b/loop", false).is_none());
    assert!(s.remove(b).is_none());
    assert_eq!(s.write(f, 4095, b"ab", false, false), Some(2));
    assert_eq!(s.free, free - 2);
    assert!(s.resize(f, (free + 1) * BS, false).is_none());
    s.resize(f, 4096, false).unwrap();
    s.resize(f, 4098, false).unwrap();
    let mut x = [1; 3];
    assert_eq!(s.read(f, 4095, &mut x), Some(3));
    assert_eq!(&x, b"a\0\0");
    assert_eq!(s.write(f, 4097, b"12", false, true), Some(1));
    s.rename(f, "/moved", false).unwrap();
    assert_eq!(s.find("/moved"), Some(f));
    s.remove(b).unwrap();
    s.remove(a).unwrap();
    s.remove(f).unwrap();
    assert_eq!(s.free, free);
    // A date before 1970.
    let id = s.create("/archive", false).unwrap();
    s.objects.get_mut(&id).unwrap().modified = 1;
    assert_eq!(s.info(id).unwrap()[4] as i64, -2082844799);
    Ok(())
}

/// Only macOS replays a journal under its own mark, so writing needs that mark.
#[test]
fn drives_of_other_programs_stay_read_only() -> Result<()> {
    let vault = Folder::new("foreign");
    let mut image = volume();
    for at in [1024, SIZE - 1024] {
        image[at + 8..at + 12].copy_from_slice(b"10.0");
    }
    let refused = load(&image, &vault.0).err().unwrap();
    assert!(refused.to_string().contains("Another program"));
    assert!(Volume::load(Drive::whole(&image).disk()).is_ok());
    Ok(())
}

/// A PC slept with the volume open, and a Mac has used the drive in the meantime.
#[test]
fn a_drive_changed_during_sleep_is_left_alone() -> Result<()> {
    let vault = Folder::new("slept");
    let drive = Drive::whole(&volume());
    let mut s = Session::open(drive.disk(), &vault.0)?;
    s.checked = UNIX_EPOCH;
    assert!(s.current(), "Nothing has changed yet");
    let a = s.find("/a.txt").unwrap();
    s.write(a, 0, b"not saved", false, false).unwrap();
    let mut image = drive.live();
    let writes = n(&image, 1024 + 68) + 1;
    put(&mut image, 1024 + 68, writes);
    drive.0.lock().unwrap().live = image.clone();
    s.checked = UNIX_EPOCH;
    assert!(!s.current() && s.halted && s.checkpoint().is_err());
    assert!(drive.live() == image);
    Ok(())
}
