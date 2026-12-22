//! Reads and writes within one volume on an opened disk or image file.
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Error, Read, Result, Seek, SeekFrom, Write},
    sync::{Arc, Mutex, RwLock},
};
/// What a volume lives on. Tests substitute a device that loses power.
pub(crate) trait Device: Read + Write + Seek + Send {
    fn persist(&mut self) -> Result<()>;
}
impl Device for File {
    fn persist(&mut self) -> Result<()> {
        self.sync_all()
    }
}
#[derive(Clone)]
pub struct Disk {
    file: Arc<Mutex<dyn Device>>,
    // Proposed sectors that hide the stored ones. Such a view cannot be written.
    overlay: Arc<RwLock<BTreeMap<u64, Vec<u8>>>>,
    // Last chunk read, only for parsing metadata in one go.
    ahead: Option<Arc<Mutex<(u64, Vec<u8>)>>>,
    pub size: u64,
    base: u64,
    sector: usize,
}
pub fn check(ok: bool) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(Error::other(
            "This drive has a structure that is not supported yet, or it is damaged",
        ))
    }
}
#[link(name = "kernel32")]
extern "system" {
    fn DeviceIoControl(
        handle: *mut std::ffi::c_void,
        code: u32,
        input: *const u8,
        input_len: u32,
        output: *mut u8,
        output_len: u32,
        returned: *mut u32,
        overlapped: *mut std::ffi::c_void,
    ) -> i32;
}
fn query<const N: usize>(file: &File, code: u32) -> Result<[u8; N]> {
    use std::os::windows::io::AsRawHandle;
    let mut out = [0; N];
    let mut count = 0;
    // The buffers outlive this synchronous call and their lengths are exact.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle().cast(),
            code,
            std::ptr::null(),
            0,
            out.as_mut_ptr(),
            N as u32,
            &mut count,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(Error::last_os_error());
    }
    check(count as usize == N)?;
    Ok(out)
}
impl Disk {
    /// Take the drive that the service passed as standard input. The device itself
    /// tells its number and sizes. Number 0 stands for an image file.
    pub(crate) fn handed(number: u32, base: u64, size: u64, writer: bool) -> Result<Self> {
        use std::os::windows::io::AsHandle;
        let file = File::from(std::io::stdin().as_handle().try_clone_to_owned()?);
        let word = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let (total, sector) = if number == 0 {
            check(file.metadata()?.is_file())?;
            (file.metadata()?.len(), 512)
        } else {
            // IOCTL_STORAGE_GET_DEVICE_NUMBER: type, number, partition. Whole disks only.
            let id = query::<12>(&file, 0x2d1080)?;
            check(
                word(&id, 0) == 7 && word(&id, 4) == number && matches!(word(&id, 8), 0 | u32::MAX),
            )?;
            // IOCTL_DISK_GET_DRIVE_GEOMETRY: bytes per sector is the last field.
            let geometry = query::<24>(&file, 0x70000)?;
            // IOCTL_DISK_GET_LENGTH_INFO
            let total = u64::from_le_bytes(query::<8>(&file, 0x7405c)?);
            (total, word(&geometry, 20))
        };
        if writer && sector != 512 {
            return Err(Error::other("Writing needs a drive with 512-byte sectors"));
        }
        let unit = sector as u64;
        check(
            matches!(sector, 512 | 4096)
                && base.is_multiple_of(unit)
                && size >= 4096
                && size.is_multiple_of(unit)
                && base
                    .checked_add(size)
                    .is_some_and(|end| end <= total && end <= i64::MAX as u64),
        )?;
        Ok(Self {
            file: Arc::new(Mutex::new(file)),
            overlay: Default::default(),
            ahead: None,
            base,
            size,
            sector: sector as usize,
        })
    }
    pub(crate) fn write_sectors(&self, pos: u64, data: &[u8]) -> Result<()> {
        check(
            self.plain()
                && pos % 512 == 0
                && !data.is_empty()
                && data.len() % 512 == 0
                && pos <= self.size
                && data.len() as u64 <= self.size - pos,
        )?;
        let mut f = self
            .file
            .lock()
            .map_err(|_| Error::other("Device lock failed"))?;
        f.seek(SeekFrom::Start(self.base + pos))?;
        f.write_all(data)
    }
    pub(crate) fn barrier(&self) -> Result<()> {
        self.file
            .lock()
            .map_err(|_| Error::other("Device lock failed"))?
            .persist()
    }
    fn plain(&self) -> bool {
        self.overlay.read().is_ok_and(|o| o.is_empty())
    }
    /// The proposed pages are on the disk now. Every copy of this view reads them there.
    pub(crate) fn settle(&self) -> Result<()> {
        self.overlay
            .write()
            .map_err(|_| Error::other("Device lock failed"))?
            .clear();
        Ok(())
    }
    /// For reading trees from start to end. Never use it to verify a write.
    pub(crate) fn buffered(&self) -> Self {
        Self {
            ahead: Some(Default::default()),
            ..self.clone()
        }
    }
    /// A read-only view of this disk with the given pages replaced.
    pub(crate) fn preview(&self, pages: BTreeMap<u64, Vec<u8>>) -> Result<Self> {
        let mut last = 0;
        for (&pos, page) in &pages {
            check(pos >= last && !page.is_empty() && page.len() <= 4096)?;
            last = pos + page.len() as u64;
        }
        check(self.plain() && last <= self.size)?;
        Ok(Self {
            overlay: Arc::new(RwLock::new(pages)),
            ..self.clone()
        })
    }
    #[cfg(test)]
    pub(crate) fn simulated(device: impl Device + 'static, size: u64) -> Self {
        Self::simulated_at(device, 0, size)
    }
    #[cfg(test)]
    pub(crate) fn simulated_at(device: impl Device + 'static, base: u64, size: u64) -> Self {
        Self {
            file: Arc::new(Mutex::new(device)),
            overlay: Default::default(),
            ahead: None,
            size,
            base,
            sector: 512,
        }
    }
    pub fn read(&self, pos: u64, out: &mut [u8]) -> Result<()> {
        check(pos <= self.size && out.len() as u64 <= self.size - pos)?;
        if out.is_empty() {
            return Ok(());
        }
        if let Some(ahead) = &self.ahead {
            const CHUNK: u64 = 1 << 19;
            let start = pos / CHUNK * CHUNK;
            if out.len() <= 32768 && pos + out.len() as u64 <= start + CHUNK {
                let mut held = ahead.lock().unwrap();
                if held.0 != start || held.1.is_empty() {
                    let mut chunk = vec![0; CHUNK.min(self.size - start) as usize];
                    held.1.clear();
                    let plain = Self {
                        ahead: None,
                        ..self.clone()
                    };
                    plain.read(start, &mut chunk)?;
                    *held = (start, chunk);
                }
                let at = (pos - start) as usize;
                out.copy_from_slice(&held.1[at..at + out.len()]);
                return Ok(());
            }
        }
        let skip = pos as usize % self.sector;
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(self.base + pos - skip as u64))?;
        if skip == 0 && out.len() % self.sector == 0 {
            f.read_exact(out)?;
            self.patch(pos, out);
            return Ok(());
        }
        let mut buf = vec![0; (skip + out.len()).next_multiple_of(self.sector)];
        f.read_exact(&mut buf)?;
        out.copy_from_slice(&buf[skip..skip + out.len()]);
        self.patch(pos, out);
        Ok(())
    }
    /// Lay the proposed pages over bytes from the given position.
    pub(crate) fn patch(&self, pos: u64, out: &mut [u8]) {
        let end = pos + out.len() as u64;
        // No page exceeds 4096 bytes, so nothing earlier can reach this range.
        let overlay = self.overlay.read().unwrap();
        for (&at, page) in overlay.range(pos.saturating_sub(4096)..end) {
            let from = at.max(pos);
            let to = (at + page.len() as u64).min(end);
            if from < to {
                out[(from - pos) as usize..(to - pos) as usize]
                    .copy_from_slice(&page[(from - at) as usize..(to - at) as usize]);
            }
        }
    }
}

/// Byte ranges on the disk that together form one file, in order.
pub(crate) type Spans = Vec<(u64, u64)>;
/// Where a position in the file lies, and how much follows it without a gap.
pub(crate) fn place(spans: &[(u64, u64)], mut at: u64) -> Result<(u64, u64)> {
    for &(from, to) in spans {
        if at < to - from {
            return Ok((from + at, to - from - at));
        }
        at -= to - from;
    }
    Err(Error::other("Position outside the file"))
}
pub(crate) fn read_spans(d: &Disk, spans: &[(u64, u64)], at: u64, out: &mut [u8]) -> Result<()> {
    let mut done = 0;
    while done < out.len() {
        let (pos, room) = place(spans, at + done as u64)?;
        let take = room.min((out.len() - done) as u64) as usize;
        d.read(pos, &mut out[done..done + take])?;
        done += take;
    }
    Ok(())
}
