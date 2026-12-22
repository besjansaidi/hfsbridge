//! Saving to the volume through its own journal, and finishing an interrupted save.
//! docs/design.md explains the order of the steps.
use crate::{
    catalog::Catalog,
    extents::Extents,
    nodes::{n, w},
    storage::{check, Disk},
};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{Error, Result, Write},
    path::{Path, PathBuf},
};
const BS: u64 = 4096;
/// How macOS marks a volume with a journal as last used by itself.
pub const SIGNATURE: &[u8] = b"HFSJ";
const MAX_RECORD: usize = 64 * 1024 * 1024;
type Span = (u64, u64);
type Change = (u64, Vec<u8>, Vec<u8>);

fn be(b: &[u8], i: usize) -> u64 {
    u64::from_be_bytes(b[i..i + 8].try_into().unwrap())
}
fn le(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}
fn small(b: &[u8], i: usize) -> usize {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize
}
fn checksum(data: &[u8]) -> u32 {
    !data
        .iter()
        .fold(0u32, |v, b| v.wrapping_shl(8) ^ v.wrapping_add(*b as u32))
}
fn seal(bytes: &mut [u8], pos: usize, len: usize) {
    bytes[pos..pos + 4].fill(0);
    let sum = checksum(&bytes[..len]);
    bytes[pos..pos + 4].copy_from_slice(&sum.to_le_bytes());
}
fn read(d: &Disk, pos: u64, len: usize) -> Result<Vec<u8>> {
    let mut b = vec![0; len];
    d.read(pos, &mut b)?;
    Ok(b)
}
fn verify(d: &Disk, pos: u64, b: &[u8]) -> Result<()> {
    check(read(d, pos, b.len())? == b)
}
/// Write file data and read it back. The caller sets the barrier.
pub fn deliver(d: &Disk, pos: u64, b: &[u8]) -> Result<()> {
    d.write_sectors(pos, b)?;
    verify(d, pos, b)
}
fn store(d: &Disk, pos: u64, b: &[u8]) -> Result<()> {
    d.write_sectors(pos, b)?;
    d.barrier()?;
    verify(d, pos, b)
}

#[derive(Clone)]
pub struct Layout {
    /// Bitmap, extents tree, catalog and attributes tree, each possibly in pieces.
    pub metadata: [crate::storage::Spans; 4],
    pub journal: Span,
    pub block_list: usize,
    pub catalog_size: usize,
    pub catalog_nodes: u32,
    pub descriptor: u64,
    pub length: u64,
}
impl Layout {
    /// Metadata bytes that one commit can publish through the journal.
    pub fn room(&self) -> usize {
        let ring = ((self.journal.1 - self.journal.0) as usize - 1536).min(MAX_RECORD);
        let pages = (self.block_list / 16 - 2) * BS as usize;
        let group = self.block_list + pages;
        ring / group * pages + (ring % group).saturating_sub(self.block_list) / 4096 * 4096
    }
    pub fn parse(d: &Disk, h: &[u8]) -> Result<Self> {
        let layout = Self::locate(d, h)?;
        let nodes = layout.catalog_nodes as u64 * layout.catalog_size as u64;
        check(nodes == be(h, 272))?;
        Ok(layout)
    }
    /// During recovery the header may be older than the catalog, which can have grown.
    fn locate(d: &Disk, h: &[u8]) -> Result<Self> {
        check(
            h.len() == 512
                && h[..4] == *b"H+\0\x04"
                && n(h, 4) == 0x80002100
                && &h[8..12] == SIGNATURE
                && n(h, 40) == 4096
                && n(h, 44) as u64 * BS == d.size
                && n(h, 44) % 8 == 0
                && n(h, 48) < n(h, 44)
                && n(h, 64) >= 16
                && n(h, 68) < u32::MAX
                && h[104..112].iter().any(|b| *b != 0),
        )?;
        let mut special = Vec::new();
        let mut metadata: [crate::storage::Spans; 4] = Default::default();
        for (i, p) in [112usize, 192, 272, 352, 432].into_iter().enumerate() {
            let count = n(h, p + 12);
            if count == 0 {
                check(i >= 3 && be(h, p) == 0)?;
                continue;
            }
            let mut used = 0u64;
            for k in (p + 16..p + 80).step_by(8) {
                let a = n(h, k) as u64;
                let len = n(h, k + 4) as u64;
                if len == 0 {
                    continue;
                }
                check(a > 0 && a + len < n(h, 44) as u64)?;
                special.push((a * BS, (a + len) * BS));
                if i < 4 {
                    metadata[i].push((a * BS, (a + len) * BS));
                }
                used += len;
            }
            check(used == count as u64 && be(h, p) <= used * BS)?;
        }
        check(
            be(h, 112) >= n(h, 44) as u64 / 8
                && be(h, 192) == n(h, 204) as u64 * BS
                && be(h, 272) == n(h, 284) as u64 * BS
                && be(h, 272) <= 512 << 20,
        )?;
        let descriptor = n(h, 12) as u64 * BS;
        let jib = read(d, descriptor, 512)?;
        let start = be(&jib, 36);
        let len = be(&jib, 44);
        check(
            n(&jib, 0) == 1
                && descriptor >= BS
                && descriptor + BS < d.size
                && start >= BS
                && start % BS == 0
                && (1 << 19..=512 << 20).contains(&len)
                && len % BS == 0
                && start + len < d.size,
        )?;
        special.extend([(descriptor, descriptor + BS), (start, start + len)]);
        special.sort_unstable();
        check(special.windows(2).all(|pair| pair[0].1 <= pair[1].0))?;
        let head = read(d, start, 512)?;
        let block_list = small(&head, 32);
        let mut sealed = head.clone();
        seal(&mut sealed, 36, 44);
        check(
            head == sealed
                && &head[..8] == b"xLNJ\x78\x56\x34\x12"
                && le(&head, 24) == len
                && small(&head, 40) == 512
                && block_list >= 512
                && block_list % 512 == 0
                && block_list <= (u16::MAX as usize) * 16,
        )?;
        for p in [8, 16] {
            check((512..=len).contains(&le(&head, p)) && le(&head, p) % 512 == 0)?;
        }
        let cat = read(d, metadata[2][0].0, 512)?;
        let catalog_size = w(&cat, 32);
        let catalog_nodes = n(&cat, 36);
        check(matches!(catalog_size, 4096 | 8192 | 16384 | 32768) && matches!(cat[51], 0 | 0xcf))?;
        Ok(Self {
            metadata,
            journal: (start, start + len),
            block_list,
            catalog_size,
            catalog_nodes,
            descriptor,
            length: d.size,
        })
    }
    fn permits(&self, pos: u64, len: usize) -> bool {
        pos % 512 == 0
            && len % 512 == 0
            && len > 0
            && (((pos == 1024 || pos == self.length - 1024) && len == 512)
                || self
                    .metadata
                    .iter()
                    .flatten()
                    .any(|&(a, b)| pos >= a && pos < b && len as u64 <= b - pos))
    }
    pub fn validate_owners(
        &self,
        h: &[u8],
        map: &[u8],
        tree: &Catalog,
        overflow: &Extents,
        attributes: Option<&crate::attributes::Attributes>,
    ) -> Result<()> {
        // A catalog entry must never be able to free another fork's live blocks.
        let mut occupied = BTreeMap::<u64, u64>::new();
        let mut claim = |first: u64, end: u64| -> Result<()> {
            check(
                first < end
                    && end <= map.len() as u64 * 8
                    && occupied
                        .range(..end)
                        .next_back()
                        .is_none_or(|(_, last)| *last <= first),
            )?;
            check((first..end).all(|p| map[p as usize / 8] & (128 >> (p % 8)) != 0))?;
            occupied.insert(first, end);
            Ok(())
        };
        claim(0, 1)?;
        claim(self.length / BS - 1, self.length / BS)?;
        for p in [112, 192, 272, 352, 432] {
            for k in (p + 16..p + 80).step_by(8) {
                let a = n(h, k) as u64;
                let len = n(h, k + 4) as u64;
                if len > 0 {
                    claim(a, a + len)?;
                }
            }
        }
        for (start, count) in attributes.into_iter().flat_map(|a| a.all_extents()) {
            claim(start as u64, start as u64 + count as u64)?;
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut journal_file = false;
        let mut info_file = false;
        for (name, row) in tree.files() {
            check(row.len() == 248 && ids.insert(n(row, 8)))?;
            for (p, kind) in [(88, 0), (168, 255)] {
                let blocks = n(row, p + 12);
                check(be(row, p) <= blocks as u64 * BS)?;
                let mut logical = 0;
                let mut ext = &row[p + 16..p + 80];
                loop {
                    let previous = logical;
                    let mut ended = false;
                    for k in (0..64).step_by(8) {
                        let a = n(ext, k) as u64;
                        let count = n(ext, k + 4);
                        if count == 0 {
                            ended = true;
                            continue;
                        }
                        check(!ended && count <= blocks - logical)?;
                        let end = a + count as u64;
                        claim(a, end)?;
                        if kind == 0 && previous == 0 && k == 0 && count == blocks {
                            if (a * BS, end * BS) == self.journal && name == ".journal" {
                                journal_file = true;
                            }
                            if a * BS == self.descriptor
                                && count == 1
                                && name == ".journal_info_block"
                            {
                                info_file = true;
                            }
                        }
                        logical += count;
                    }
                    if logical == blocks {
                        break;
                    }
                    check(!ended && logical > previous)?;
                    ext = overflow
                        .follow(n(row, 8), kind, logical)
                        .ok_or_else(|| Error::other("Incomplete data fork"))?;
                }
            }
        }
        check(journal_file && info_file)
    }
}

fn advance(pos: u64, n: u64, size: u64) -> u64 {
    512 + (pos - 512 + n) % (size - 512)
}
fn journal_io(d: &Disk, l: &Layout, start: u64, log: &[u8], writing: bool) -> Result<()> {
    let size = l.journal.1 - l.journal.0;
    let pos = advance(start, 0, size);
    let first = log.len().min((size - pos) as usize);
    for (offset, block) in [(pos, &log[..first]), (512, &log[first..])] {
        if block.is_empty() {
            continue;
        }
        if writing {
            d.write_sectors(l.journal.0 + offset, block)?;
        } else {
            verify(d, l.journal.0 + offset, block)?;
        }
    }
    if writing {
        d.barrier()?;
    }
    Ok(())
}

fn record(changes: &[Change], l: &Layout, seq: u32) -> Result<Vec<u8>> {
    let max = l.block_list / 16 - 1;
    let mut out = Vec::new();
    for (part, rows) in changes.chunks(max - 1).enumerate() {
        let mut list = vec![0; l.block_list];
        let size = l.block_list + rows.iter().map(|r| r.2.len()).sum::<usize>();
        check(
            out.len() + size <= MAX_RECORD
                && ((out.len() + size + 1024) as u64) < l.journal.1 - l.journal.0,
        )?;
        list[..2].copy_from_slice(&(max as u16).to_le_bytes());
        list[2..4].copy_from_slice(&((rows.len() + 1) as u16).to_le_bytes());
        list[4..8].copy_from_slice(&(size as u32).to_le_bytes());
        list[12..16].copy_from_slice(&(if part == 0 { 3u32 } else { 1u32 }).to_le_bytes());
        list[28..32].copy_from_slice(&seq.to_le_bytes());
        for (i, (off, _, data)) in rows.iter().enumerate() {
            let p = 32 + 16 * i;
            list[p..p + 8].copy_from_slice(&(off / 512).to_le_bytes());
            list[p + 8..p + 12].copy_from_slice(&(data.len() as u32).to_le_bytes());
            list[p + 12..p + 16].copy_from_slice(&checksum(data).to_le_bytes());
            list.extend_from_slice(data);
        }
        seal(&mut list, 8, 32);
        out.extend_from_slice(&list);
    }
    Ok(out)
}

// The recovery descriptor is private to the elevated broker. It contains only
// old and new metadata. Replacement payload blocks are durable before publish.
fn intent(dir: &Path) -> PathBuf {
    dir.join("pending.bin")
}
#[link(name = "kernel32")]
extern "system" {
    fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
}
/// Rename and wait until the new name is on the local disk. Never replaces a file.
fn settle(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    // Both strings end with a zero and outlive the call. 8 is MOVEFILE_WRITE_THROUGH.
    if unsafe { MoveFileExW(wide(from).as_ptr(), wide(to).as_ptr(), 8) } == 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}
/// Keep a file that no longer matters under a name nobody acts on.
fn set_aside(path: &Path, reason: &str) -> Result<()> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(Error::other)?
        .as_nanos();
    settle(path, &path.with_file_name(format!("{reason}-{stamp}.bin")))
}
/// The journal is written only after preparing.bin became pending.bin. A leftover
/// preparing.bin therefore never belongs to a change on the disk.
/// Whether a file's record is the same as before, or got more blocks at its end.
fn continues(old: &[u8], new: &[u8]) -> bool {
    if old == new {
        return true;
    }
    let pieces = |f: &[u8]| -> Vec<(u32, u32)> {
        (16..80)
            .step_by(8)
            .map(|p| (n(f, p), n(f, p + 4)))
            .take_while(|p| p.1 > 0)
            .collect()
    };
    let (a, b) = (pieces(old), pieces(new));
    let last = a.len() - 1;
    old[8..12] == new[8..12]
        && n(new, 12) > n(old, 12)
        && be(new, 0) == n(new, 12) as u64 * BS
        && b.len() >= a.len()
        && b[..last] == a[..last]
        && b[last].0 == a[last].0
        && b[last].1 >= a[last].1
}
/// Keep a copy of headers and trees from before the first write. The journal is
/// left out, it is empty. Format: "HFSMETA1", then position, length, bytes.
pub fn copy_metadata(d: &Disk, dir: &Path) -> Result<()> {
    let l = Layout::parse(d, &read(d, 1024, 512)?)?;
    let mut spans = vec![(1024, 1536), (d.size - 1024, d.size - 512)];
    spans.push((l.descriptor, l.descriptor + 512));
    spans.push((l.journal.0, l.journal.0 + 512));
    spans.extend(l.metadata.iter().flatten().copied());
    let size: u64 = spans.iter().map(|s| s.1 - s.0).sum();
    // This runs without a question, so it must not fill up the PC.
    if free_space(dir)? < size + (1 << 30) {
        return Err(Error::other(NO_SPACE));
    }
    let partial = dir.join("metadata.partial");
    store_metadata(d, &partial, &spans).inspect_err(|_| {
        let _ = fs::remove_file(&partial);
    })?;
    fs::rename(&partial, dir.join("metadata.bin"))
}
const NO_SPACE: &str = "Writing needs more free space on this PC";
fn free_space(dir: &Path) -> Result<u64> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(d: *const u16, own: *mut u64, all: *mut u64, free: *mut u64) -> i32;
    }
    let (mut free, none) = (0, std::ptr::null_mut());
    let name = crate::service::wide(&dir.display().to_string());
    if unsafe { GetDiskFreeSpaceExW(name.as_ptr(), &mut free, none, none) } == 0 {
        return Err(Error::last_os_error());
    }
    Ok(free)
}
fn store_metadata(d: &Disk, partial: &Path, spans: &[(u64, u64)]) -> Result<()> {
    let mut out = std::io::BufWriter::with_capacity(1 << 20, fs::File::create(partial)?);
    out.write_all(b"HFSMETA1")?;
    let mut sums = Vec::new();
    for pass in 0..2 {
        for (i, &(from, to)) in spans.iter().enumerate() {
            use std::hash::Hasher;
            let mut hash = std::hash::DefaultHasher::new();
            if pass == 0 {
                out.write_all(&from.to_le_bytes())?;
                out.write_all(&(to - from).to_le_bytes())?;
            }
            let mut at = from;
            while at < to {
                let part = read(d, at, (to - at).min(1 << 20) as usize)?;
                hash.write(&part);
                if pass == 0 {
                    out.write_all(&part)?;
                }
                at += part.len() as u64;
            }
            if pass == 0 {
                sums.push(hash.finish());
            } else {
                check(sums[i] == hash.finish())?;
            }
        }
    }
    out.into_inner().map_err(|e| e.into_error())?.sync_all()
}
pub fn discard_unfinished(dir: &Path) -> Result<()> {
    let partial = dir.join("preparing.bin");
    if partial.exists() {
        set_aside(&partial, "aborted")?;
    }
    Ok(())
}
/// Remove the descriptor after the volume behind it has been validated.
pub fn retire(dir: &Path, outcome: Outcome) -> Result<()> {
    match outcome {
        Outcome::Settled => fs::remove_file(intent(dir)),
        Outcome::Superseded => set_aside(&intent(dir), "superseded"),
    }
}
fn persist(dir: &Path, header: &[u8], journal: &[u8], changes: &[Change]) -> Result<()> {
    check(!intent(dir).exists())?;
    let partial = dir.join("preparing.bin");
    check(!partial.exists())?;
    write_intent(&partial, dir, header, journal, changes).inspect_err(|_| {
        // Nothing has reached the journal yet, so neither file describes a change.
        let _ = fs::remove_file(&partial);
        let _ = fs::remove_file(intent(dir));
    })
}
fn write_intent(
    partial: &Path,
    dir: &Path,
    header: &[u8],
    journal: &[u8],
    changes: &[Change],
) -> Result<()> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"HFSBRG01");
    bytes.extend_from_slice(header);
    bytes.extend_from_slice(journal);
    for (pos, old, new) in changes {
        bytes.extend_from_slice(&pos.to_le_bytes());
        bytes.extend_from_slice(&(old.len() as u32).to_le_bytes());
        bytes.extend_from_slice(old);
        bytes.extend_from_slice(new);
    }
    bytes.extend_from_slice(&checksum(&bytes).to_le_bytes());
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(partial)?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    drop(f);
    settle(partial, &intent(dir))?;
    check(fs::read(intent(dir))? == bytes)
}
fn states(jh: &[u8], len: usize) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut pending = jh.to_vec();
    let seq = (small(jh, 44) as u32)
        .checked_add(1)
        .ok_or_else(|| Error::other("Journal sequence full"))?;
    let end = advance(le(jh, 8), len as u64, le(jh, 24));
    pending[16..24].copy_from_slice(&end.to_le_bytes());
    pending[44..48].copy_from_slice(&seq.to_le_bytes());
    seal(&mut pending, 36, 44);
    let mut clean = pending.clone();
    clean[8..16].copy_from_slice(&end.to_le_bytes());
    seal(&mut clean, 36, 44);
    Ok((pending, clean))
}
fn apply(d: &Disk, l: &Layout, rows: &[Change], clean: &[u8]) -> Result<()> {
    // The primary header goes first and alone. macOS replays the journal only if the
    // header says HFSJ and otherwise drops it. Before this write nothing has changed,
    // after it the replay completes the rest.
    check(rows[0].0 == 1024 && rows[0].2[8..12] == *b"HFSJ")?;
    store(d, 1024, &rows[0].2)?;
    for (pos, _, new) in &rows[1..] {
        d.write_sectors(*pos, new)?;
    }
    d.barrier()?;
    for (pos, _, new) in rows {
        verify(d, *pos, new)?;
    }
    store(d, l.journal.0, clean)
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    /// The volume holds exactly the old or the new state.
    Settled,
    /// Another system, normally a Mac, has mounted and changed the volume since.
    Superseded,
}
/// Finish or drop an interrupted commit. The caller validates the volume and then
/// calls retire. Until then the descriptor stays and this can run again.
pub fn recover(d: &Disk, dir: &Path) -> Result<Outcome> {
    let p = intent(dir);
    let size = fs::metadata(&p)?.len();
    check((1036..=(3 * MAX_RECORD) as u64).contains(&size))?;
    let bytes = fs::read(&p)?;
    let end = bytes.len() - 4;
    check(&bytes[..8] == b"HFSBRG01" && checksum(&bytes[..end]) as usize == small(&bytes, end))?;
    let old_header = &bytes[8..520];
    let jh = &bytes[520..1032];
    let h = read(d, 1024, 512)?;
    check(
        h[40..48] == old_header[40..48]
            && h[104..112] == old_header[104..112]
            && h[12..16] == old_header[12..16],
    )?;
    let l = Layout::locate(d, old_header)?;
    let actual = read(d, l.journal.0, 512)?;
    check(
        jh[..8] == actual[..8]
            && jh[24..36] == actual[24..36]
            && le(jh, 8) == le(jh, 16)
            && le(jh, 8) >= 512
            && le(jh, 8) <= le(jh, 24)
            && le(jh, 8) % 512 == 0,
    )?;
    let mut rows = Vec::new();
    let mut i = 1032;
    let mut last = 0;
    while i < end {
        check(i + 12 <= end)?;
        let off = le(&bytes, i);
        let len = small(&bytes, i + 8);
        i += 12;
        check(off >= last && len <= 8192 && l.permits(off, len) && i + 2 * len <= end)?;
        let original = bytes[i..i + len].to_vec();
        let data = bytes[i + len..i + 2 * len].to_vec();
        rows.push((off, original, data));
        last = off + len as u64;
        i += 2 * len;
    }
    check(
        !rows.is_empty()
            && rows[0].0 == 1024
            && rows[0].1 == old_header
            && rows.last().unwrap().0 == d.size - 1024
            && rows.last().unwrap().2 == rows[0].2,
    )?;
    let seq = (small(jh, 44) as u32)
        .checked_add(1)
        .ok_or_else(|| Error::other("Sequence overflow"))?;
    let log = record(&rows, &l, seq)?;
    let (pending, clean) = states(jh, log.len())?;
    if actual == pending {
        for (off, old, new) in &rows {
            let current = read(d, *off, old.len())?;
            for k in (0..old.len()).step_by(512) {
                let sector = k..k + 512;
                check(
                    current[sector.clone()] == old[sector.clone()]
                        || current[sector.clone()] == new[sector],
                )?;
            }
        }
        journal_io(d, &l, le(jh, 8), &log, false)?;
        apply(d, &l, &rows, &clean)?;
        return Ok(Outcome::Settled);
    }
    for (state, new) in [(jh, false), (&clean[..], true)] {
        if actual == state {
            let mut same = true;
            for row in &rows {
                let expected = if new { &row.2 } else { &row.1 };
                same &= read(d, row.0, expected.len())? == *expected;
            }
            if same {
                return Ok(Outcome::Settled);
            }
        }
    }
    // Not a state of ours. Accept it only with an empty journal and a header
    // written since. The caller's full validation decides whether it is sound.
    check(le(&actual, 8) == le(&actual, 16) && n(&h, 68) > n(old_header, 68))?;
    Ok(Outcome::Superseded)
}

pub struct Transaction<'a> {
    disk: &'a Disk,
    layout: Layout,
    header: &'a [u8],
    bitmap: &'a [u8],
    dir: &'a Path,
    journal: Vec<u8>,
    rows: Vec<Change>,
    payload: BTreeMap<u64, u64>,
    /// Payload not written yet, in one piece.
    run: (u64, Vec<u8>),
    bytes: usize,
}
impl<'a> Transaction<'a> {
    pub fn begin(d: &'a Disk, h: &'a [u8], bitmap: &'a [u8], dir: &'a Path) -> Result<Self> {
        check(!intent(dir).exists())?;
        verify(d, 1024, h)?;
        let layout = Layout::parse(d, h)?;
        let journal = read(d, layout.journal.0, 512)?;
        check(le(&journal, 8) == le(&journal, 16))?;
        Ok(Self {
            disk: d,
            layout,
            header: h,
            bitmap,
            dir,
            journal,
            rows: Vec::new(),
            payload: BTreeMap::new(),
            run: (0, Vec::new()),
            bytes: 0,
        })
    }
    pub fn append(&mut self, off: u64, data: &[u8]) -> Result<()> {
        if self.layout.permits(off, data.len()) {
            for (i, page) in data.chunks(4096).enumerate() {
                let pos = off + i as u64 * BS;
                let old = read(self.disk, pos, page.len())?;
                if old != page {
                    self.bytes += page.len();
                    check(self.bytes <= MAX_RECORD)?;
                    self.rows.push((pos, old, page.to_vec()));
                }
            }
        } else {
            self.claim(off, data.len() as u64)?;
            if self.run.0 + self.run.1.len() as u64 != off || self.run.1.len() >= 4 << 20 {
                self.flush()?;
                self.run.0 = off;
            }
            self.run.1.extend_from_slice(data);
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        if !self.run.1.is_empty() {
            deliver(self.disk, self.run.0, &self.run.1)?;
            self.run.1.clear();
        }
        Ok(())
    }
    /// Blocks that the next state of the volume will use. They have to be free now.
    pub fn claim(&mut self, off: u64, len: u64) -> Result<()> {
        let end = off + len;
        check(
            off >= BS
                && off % BS == 0
                && end % BS == 0
                && end < self.disk.size
                && self
                    .payload
                    .range(..end)
                    .next_back()
                    .is_none_or(|(_, last)| *last <= off),
        )?;
        for b in off / BS..end / BS {
            check(self.bitmap[b as usize / 8] & (128 >> (b % 8)) == 0)?;
        }
        self.payload.insert(off, end);
        Ok(())
    }
    /// Check the whole change and record it locally. After an error here the
    /// volume is unchanged and the caller may try again.
    pub fn prepare(mut self, inspect: impl FnOnce(Disk) -> Result<()>) -> Result<Prepared> {
        self.flush()?;
        self.rows.sort_by_key(|r| r.0);
        let rows = &self.rows;
        check(
            rows.len() >= 2
                && rows[0].0 == 1024
                && rows[0].1 == self.header
                && rows.last().unwrap().0 == self.disk.size - 1024
                && rows.last().unwrap().2 == rows[0].2
                && rows
                    .windows(2)
                    .all(|p| p[0].0 + p[0].1.len() as u64 <= p[1].0),
        )?;
        let next = &rows[0].2;
        check(
            n(next, 68) == n(self.header, 68) + 1
                && next[72..272] == self.header[72..272]
                && continues(&self.header[272..352], &next[272..352])
                && next[352..] == self.header[352..]
                && next[40..48] == self.header[40..48]
                && next[..8] == self.header[..8],
        )?;
        // New allocations must be exactly the pages transmitted. No metadata
        // change can smuggle an unrelated uninitialized block into the volume.
        let mut added = 0;
        for (pos, old, new) in rows {
            let mut before = 0;
            let piece = self.layout.metadata[0].iter().find_map(|&(a, b)| {
                let found = (*pos >= a && *pos < b).then(|| before + pos - a);
                before += b - a;
                found
            });
            if let Some(start) = piece {
                // The part of the map that changes has to be the one we know.
                let known = &self.bitmap[start as usize..];
                let len = known.len().min(old.len());
                check(old[..len] == known[..len])?;
                for (i, (&a, &b)) in old.iter().zip(new).enumerate() {
                    if a == b {
                        continue;
                    }
                    for bit in 0..8 {
                        if (b & !a) & (128 >> bit) == 0 {
                            continue;
                        }
                        let place = ((start + i as u64) * 8 + bit) * BS;
                        check(
                            self.payload
                                .range(..=place)
                                .next_back()
                                .is_some_and(|(_, end)| *end > place),
                        )?;
                        added += BS;
                    }
                }
            }
        }
        check(added == self.payload.iter().map(|(a, b)| b - a).sum::<u64>())?;
        let seq = (small(&self.journal, 44) as u32)
            .checked_add(1)
            .ok_or_else(|| Error::other("Sequence full"))?;
        let log = record(rows, &self.layout, seq)?;
        let (pending, clean) = states(&self.journal, log.len())?;
        let d = self.disk;
        // Read the proposed volume as if it had been written.
        let view = d.preview(rows.iter().map(|r| (r.0, r.2.clone())).collect())?;
        inspect(view.clone())?;
        d.barrier()?;
        for (off, old, _) in rows {
            verify(d, *off, old)?;
        }
        verify(d, self.layout.journal.0, &self.journal)?;
        persist(self.dir, self.header, &self.journal, rows)?;
        Ok(Prepared {
            disk: d.clone(),
            view,
            start: le(&self.journal, 8),
            layout: self.layout,
            dir: self.dir.to_path_buf(),
            rows: self.rows,
            log,
            pending,
            clean,
        })
    }
}
pub struct Prepared {
    disk: Disk,
    view: Disk,
    layout: Layout,
    dir: PathBuf,
    start: u64,
    rows: Vec<Change>,
    log: Vec<u8>,
    pending: Vec<u8>,
    clean: Vec<u8>,
}
impl Prepared {
    /// After an error here only recovery may continue.
    pub fn publish(mut self) -> Result<()> {
        let (d, l) = (&self.disk, &self.layout);
        // Replay looks past the end for further records. End ours with an invalid
        // one, or the tail of an earlier unpublished record could follow it.
        self.log.extend([0; 512]);
        journal_io(d, l, self.start, &self.log, true)?;
        journal_io(d, l, self.start, &self.log, false)?;
        store(d, l.journal.0, &self.pending)?;
        apply(d, l, &self.rows, &self.clean)?;
        // Each page was read back from the device, so the inspected view is real now.
        self.view.settle()?;
        fs::remove_file(intent(&self.dir))
    }
}
