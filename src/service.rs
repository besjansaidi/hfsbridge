//! The service: finds Mac volumes, runs one child process for each, and answers the
//! tray program. A child that crashes takes nothing else down.
use std::{
    collections::HashSet,
    ffi::c_void,
    fs::File,
    io::{BufRead, BufReader, Error, Read, Result, Seek, SeekFrom, Write},
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, OnceLock,
    },
    time::{Duration, Instant},
};
type Handle = *mut c_void;
#[repr(C)]
#[derive(Clone)]
struct DiskId {
    arrived: u64,
    number: u32,
    path: [u16; 300],
    instance: [u16; 300],
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Part {
    start: u64,
    size: u64,
    kind: u32,
    pad: u32,
}
#[repr(C)]
struct Shape {
    size: u64,
    sector: u32,
    count: u32,
    part: [Part; 64],
}
extern "C" {
    fn find_disks(out: *mut DiskId, max: i32) -> i32;
    fn system_disks(out: *mut u32, max: i32) -> i32;
    fn open_disk(path: *const u16, number: u32, write: i32) -> Handle;
    fn disk_shape(h: Handle, out: *mut Shape) -> i32;
    fn eject_disk(instance: *const u16) -> u32;
    fn pipe_start(
        name: *const u16,
        answer: unsafe extern "C" fn(*const u8, i32, i32, *mut u8, i32) -> i32,
        trusted: i32,
    ) -> i32;
    fn new_event(name: *const u16) -> Handle;
    fn mapped_letters() -> u32;
    fn service_waiting();
    fn service_run(body: extern "C" fn(), end: extern "C" fn(), power: extern "C" fn(i32)) -> i32;
}
#[link(name = "kernel32")]
extern "system" {
    fn SetEvent(h: Handle) -> i32;
    fn GetLogicalDrives() -> u32;
}
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

#[derive(Clone)]
enum Source {
    Disk(Box<DiskId>),
    /// A volume in a file, for tests in the foreground.
    Image(PathBuf),
}
impl Source {
    fn key(&self) -> String {
        match self {
            Self::Disk(d) => {
                let end = d.instance.iter().position(|c| *c == 0).unwrap_or(300);
                let name = String::from_utf16_lossy(&d.instance[..end]);
                format!("{}/{}/{name}", d.number, d.arrived)
            }
            Self::Image(p) => p.display().to_string(),
        }
    }
    fn number(&self) -> u32 {
        match self {
            Self::Disk(d) => d.number,
            Self::Image(_) => 0,
        }
    }
    fn open(&self, write: bool) -> Result<File> {
        match self {
            // Lets a test play a drive that is listed but does not answer yet.
            Self::Image(p) if p.with_extension("gone").exists() => {
                Err(Error::from_raw_os_error(433))
            }
            Self::Image(p) => File::options().read(true).write(write).open(p),
            Self::Disk(d) => {
                let h = unsafe { open_disk(d.path.as_ptr(), d.number, write.into()) };
                if h.is_null() {
                    return Err(Error::last_os_error());
                }
                Ok(unsafe { File::from_raw_handle(h.cast()) })
            }
        }
    }
}
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    Read,
    Write,
    /// Check that writing is supported and store a copy of the metadata.
    Enroll,
    Recover,
}
impl Mode {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "read" => Self::Read,
            "write" => Self::Write,
            "enroll" => Self::Enroll,
            "recover" => Self::Recover,
            _ => return None,
        })
    }
    fn text(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Enroll => "enroll",
            Self::Recover => "recover",
        }
    }
}
/// What a child reported on its output.
#[derive(Default, Clone)]
struct Report {
    ready: bool,
    busy: u32,
    unsaved: bool,
    saved: bool,
    /// Ended although nothing was left to save.
    complete: bool,
    error: String,
}
struct Running {
    child: Child,
    started: Instant,
    mode: Mode,
    report: Arc<Mutex<Report>>,
    stop: OwnedHandle,
    eject: OwnedHandle,
    save: OwnedHandle,
}
impl Running {
    fn signal(&self, stop: bool) {
        let h = if stop { &self.stop } else { &self.eject };
        unsafe { SetEvent(h.as_raw_handle().cast()) };
    }
    /// Whether files may have changed here.
    fn writes(&self) -> bool {
        self.mode == Mode::Write && self.report.lock().unwrap().ready
    }
    fn save(&self) {
        let mut report = self.report.lock().unwrap();
        (report.saved, report.unsaved) = (false, false);
        unsafe { SetEvent(self.save.as_raw_handle().cast()) };
    }
}
/// Whether Windows says that the drive is not there: not ready, no longer on the
/// network of devices, no such device, or not connected.
fn absent(error: &str) -> bool {
    [21, 55, 433, 1167]
        .iter()
        .any(|code| error.contains(&format!("(os error {code})")))
}
struct Mount {
    source: Source,
    key: String,
    start: u64,
    size: u64,
    letter: u8,
    vault: Option<PathBuf>,
    running: Option<Running>,
    /// Next process to start. None: leave it as it is.
    next: Option<Mode>,
    /// Held while a command decides what happens.
    held: bool,
    attempts: u32,
    /// Since when the letter has been in use by something else.
    blocked: Option<Instant>,
    /// Do not start the next process before this time.
    pause: Option<Instant>,
    note: String,
    /// The last process that wrote here ended well, so nothing is missing.
    intact: bool,
    /// The drive is gone after sleep, and its process was asked what it still has.
    asked: bool,
}
impl Mount {
    fn has(&self, mark: &str) -> bool {
        self.vault.as_ref().is_some_and(|v| v.join(mark).exists())
    }
    /// Volumes are writable unless someone has made them read-only.
    fn enabled(&self) -> bool {
        self.vault.is_some() && !self.has("read.only")
    }
    fn unfinished(&self) -> bool {
        self.has("pending.bin")
    }
    /// How to open this volume now.
    fn wanted(&self) -> Mode {
        if self.unfinished() {
            Mode::Recover
        } else if !self.enabled() {
            Mode::Read
        } else if self.has("write.on") {
            Mode::Write
        } else {
            // Not seen before. Checked first, and read-only if that fails.
            Mode::Enroll
        }
    }
    fn state(&self) -> &'static str {
        match &self.running {
            Some(r) if !r.report.lock().unwrap().ready => "opening",
            Some(r) if r.mode == Mode::Write => "write",
            Some(_) => "read",
            None if self.next.is_some() => "opening",
            None => "off",
        }
    }
}
#[derive(Default)]
struct State {
    mounts: Vec<Mount>,
    seen: HashSet<String>,
    failed: HashSet<String>,
    /// Letters of drives unplugged while open for writing, with the time in ms.
    lost: Vec<(u8, u128, Instant)>,
    asleep: bool,
    woken: Option<Instant>,
}
impl State {
    /// Many PCs cut the power of USB drives during sleep. For a while after it, a drive
    /// that was gone is no reason to warn, unless something was not saved.
    fn waking(&self) -> bool {
        self.asleep
            || self
                .woken
                .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
    }
}
struct Service {
    state: Mutex<State>,
    data: PathBuf,
    global: bool,
    images: Vec<PathBuf>,
}
const GONE: &str = "The drive is not connected any more";
static SERVICE: OnceLock<Service> = OnceLock::new();
static STOPPING: AtomicBool = AtomicBool::new(false);

/// The folder for a volume, from its own identifier and size.
pub fn vault_name(header: &[u8], size: u64) -> Option<String> {
    let id = &header[104..112];
    id.iter().any(|b| *b != 0).then(|| {
        let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
        format!("{hex}-{size:x}")
    })
}
impl Service {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn log(&self, text: &str) {
        let path = self.data.join("service.log");
        let long = std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 18);
        if let Ok(mut f) = File::options()
            .create(true)
            .write(true)
            .append(!long)
            .truncate(long)
            .open(path)
        {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let _ = writeln!(f, "{now} {text}");
        }
    }
    fn letter(state: &State) -> Option<u8> {
        let mut used = unsafe { GetLogicalDrives() | mapped_letters() };
        for m in state.mounts.iter().filter(|m| m.letter != 0) {
            used |= 1 << (m.letter - b'A');
        }
        (b'H'..=b'Z').find(|&l| used & (1 << (l - b'A')) == 0)
    }
    fn scan(&self) {
        let mut found = Vec::new();
        if self.images.is_empty() {
            let mut disks = vec![
                DiskId {
                    arrived: 0,
                    number: 0,
                    path: [0; 300],
                    instance: [0; 300],
                };
                64
            ];
            let mut own = [0; 16];
            let (n, sys) = unsafe {
                (
                    find_disks(disks.as_mut_ptr(), 64),
                    system_disks(own.as_mut_ptr(), 16),
                )
            };
            // Without a certain answer do nothing, in particular do not drop a mount.
            if n < 0 || sys < 0 {
                return;
            }
            disks.truncate(n as usize);
            let own = &own[..sys as usize];
            found.extend(
                disks
                    .into_iter()
                    .filter(|d| !own.contains(&d.number))
                    .map(|d| Source::Disk(Box::new(d))),
            );
        } else {
            found.extend(
                self.images
                    .iter()
                    .filter(|p| p.exists())
                    .cloned()
                    .map(Source::Image),
            );
        }
        let present: HashSet<String> = found.iter().map(Source::key).collect();
        let mut state = self.lock();
        state.seen.retain(|k| present.contains(k));
        state.failed.retain(|k| present.contains(k));
        let waking = state.waking();
        let mut deferred = false;
        let mut i = 0;
        while i < state.mounts.len() {
            let m = &mut state.mounts[i];
            if present.contains(&m.key) {
                m.asked = false;
                i += 1;
                continue;
            }
            // After sleep find out first whether anything is missing.
            if let Some(r) = m.running.as_ref().filter(|r| waking && r.writes()) {
                if !m.asked {
                    m.asked = true;
                    r.save();
                }
                if !r.report.lock().unwrap().saved {
                    deferred = true;
                    i += 1;
                    continue;
                }
            }
            // Unplugged. An interrupted save is completed when the drive returns.
            let mut m = state.mounts.remove(i);
            let mut lost = !m.intact;
            if let Some(mut r) = m.running.take() {
                // After an eject the process has ended, even if nobody noticed yet.
                let ended = matches!(r.child.try_wait(), Ok(Some(code)) if code.success());
                let saved = m.asked && r.report.lock().unwrap().saved;
                lost |= (r.mode == Mode::Recover || r.writes()) && !ended && !saved;
                let _ = r.child.kill();
                let _ = r.child.wait();
            }
            if lost {
                let number = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(1, |d| d.as_millis());
                state.lost.push((m.letter, number, Instant::now()));
            }
            let how = if lost { "without ejecting" } else { "safely" };
            self.log(&format!("{}: drive removed {how}", m.letter as char));
        }
        // The same drive may be back already. Settle the old one first.
        if deferred {
            return;
        }
        for source in found {
            let key = source.key();
            if state.seen.contains(&key) {
                continue;
            }
            match self.examine(&source) {
                Ok(parts) => {
                    for (start, size, vault, note) in parts {
                        let letter = if note.is_empty() {
                            Self::letter(&state).unwrap_or(0)
                        } else {
                            0
                        };
                        let mut m = Mount {
                            source: source.clone(),
                            key: key.clone(),
                            start,
                            size,
                            letter,
                            vault,
                            running: None,
                            next: None,
                            held: false,
                            attempts: 0,
                            blocked: None,
                            pause: None,
                            note,
                            intact: true,
                            asked: false,
                        };
                        if letter != 0 {
                            m.next = Some(m.wanted());
                        } else if m.note.is_empty() {
                            m.note = "No free drive letter".into();
                        }
                        state.mounts.push(m);
                    }
                    state.seen.insert(key);
                }
                // The drive may still be starting up. Try again at the next scan.
                Err(e) => {
                    if state.failed.insert(key) {
                        self.log(&format!("Disk {}: {e}", source.number()));
                    }
                }
            }
        }
    }
    /// Mac partitions on a drive, with the reason if one cannot be shown.
    #[allow(clippy::type_complexity)]
    fn examine(&self, source: &Source) -> Result<Vec<(u64, u64, Option<PathBuf>, String)>> {
        let mut file = source.open(false)?;
        let mut parts = Vec::new();
        match source {
            Source::Image(_) => parts.push((0, file.metadata()?.len(), 1)),
            Source::Disk(_) => {
                let mut shape: Shape = unsafe { std::mem::zeroed() };
                if unsafe { disk_shape(file.as_raw_handle().cast(), &mut shape) } == 0 {
                    return Err(Error::last_os_error());
                }
                parts.extend(
                    shape.part[..shape.count as usize]
                        .iter()
                        .map(|p| (p.start, p.size, p.kind)),
                );
                // A drive without a partition table, only for reading.
                if parts.is_empty() && shape.size >= 1 << 20 {
                    let mut head = vec![0; 4096];
                    file.seek(SeekFrom::Start(0))?;
                    file.read_exact(&mut head)?;
                    if head[1024..1026] == *b"H+" {
                        parts.push((0, shape.size, 4));
                    }
                }
            }
        }
        let mut out = Vec::new();
        for (start, size, kind) in parts {
            if kind == 2 {
                out.push((start, size, None, "APFS is not supported".to_string()));
                continue;
            }
            if kind == 3 {
                let why = "Encrypted and Fusion drives are not supported";
                out.push((start, size, None, why.to_string()));
                continue;
            }
            if size < 1 << 20 {
                continue;
            }
            let mut sector = vec![0; 4096];
            file.seek(SeekFrom::Start(start))?;
            file.read_exact(&mut sector)?;
            let header = &sector[1024..1536];
            let note = match &header[..2] {
                b"H+" => "",
                b"HX" => "Case-sensitive HFS+ is not supported",
                _ => "No readable HFS+ volume found",
            };
            let vault = vault_name(header, size)
                .filter(|_| kind == 1)
                .map(|n| self.data.join("volumes").join(n));
            out.push((start, size, vault, note.to_string()));
        }
        Ok(out)
    }
    fn spawn(&self, m: &Mount, mode: Mode) -> Result<Running> {
        let write = matches!(mode, Mode::Write | Mode::Recover);
        let file = m.source.open(write)?;
        let vault = match &m.vault {
            Some(v) => {
                if mode != Mode::Read {
                    std::fs::create_dir_all(v)?;
                }
                v.display().to_string()
            }
            None if mode == Mode::Read => "-".into(),
            None => return Err(Error::other("Writing is not possible on this volume")),
        };
        let (scope, mut noise) = (if self.global { "Global" } else { "Local" }, 0u64);
        for i in 0..2 {
            use std::hash::{BuildHasher, Hasher};
            let mut h = std::hash::RandomState::new().build_hasher();
            h.write_u32(std::process::id() + i);
            noise ^= h.finish().rotate_left(i * 7);
        }
        let events = format!("{scope}\\HFSBridge-{noise:016x}");
        let event = |kind: &str| -> Result<OwnedHandle> {
            let h = unsafe { new_event(wide(&format!("{events}-{kind}")).as_ptr()) };
            if h.is_null() {
                return Err(Error::last_os_error());
            }
            Ok(unsafe { OwnedHandle::from_raw_handle(h.cast()) })
        };
        let (stop, eject, save) = (event("stop")?, event("eject")?, event("save")?);
        let logs = self.data.join("logs");
        std::fs::create_dir_all(&logs)?;
        // The child gets the opened drive as its standard input, nothing else.
        let mut child = Command::new(std::env::current_exe()?)
            .args([
                "serve",
                mode.text(),
                &m.source.number().to_string(),
                &m.start.to_string(),
                &m.size.to_string(),
                &(m.letter as char).to_string(),
                &events,
                &std::process::id().to_string(),
                if self.global { "global" } else { "local" },
                &vault,
            ])
            .stdin(Stdio::from(file))
            .stdout(Stdio::piped())
            .stderr(File::create(
                logs.join(format!("drive-{}.log", m.letter as char)),
            )?)
            .creation_flags(0x0800_0000)
            .spawn()?;
        let report = Arc::new(Mutex::new(Report::default()));
        let shared = report.clone();
        let output = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(|l| l.ok()) {
                let mut r = shared.lock().unwrap();
                match line.split_once('\t').unwrap_or((&line, "")) {
                    ("ready", _) => r.ready = true,
                    ("busy", _) => r.busy += 1,
                    ("unsaved", _) => r.unsaved = true,
                    ("saved", _) => r.saved = true,
                    ("complete", _) => r.complete = true,
                    ("error", why) => r.error = why.to_string(),
                    _ => {}
                }
            }
        });
        Ok(Running {
            child,
            started: Instant::now(),
            mode,
            report,
            stop,
            eject,
            save,
        })
    }
    /// Start what is due and look after children that have ended.
    fn tick(&self) {
        let mut state = self.lock();
        let waking = state.waking();
        let due = state.mounts.iter().any(|m| m.next.is_some());
        let mut spare = due.then(|| Self::letter(&state)).flatten();
        for m in &mut state.mounts {
            let ended = match &mut m.running {
                Some(r) => match r.child.try_wait() {
                    Ok(Some(code)) => Some(code.success()),
                    _ => None,
                },
                None => None,
            };
            if let Some(ok) = ended {
                let r = m.running.take().unwrap();
                let report = r.report.lock().unwrap().clone();
                let mode = r.mode;
                // A process that never got ready has changed nothing.
                if mode == Mode::Recover || (mode == Mode::Write && report.ready) {
                    m.intact = ok || (waking && report.complete);
                }
                // Only breakdowns shortly after one another speak for a lasting fault.
                if r.started.elapsed() > Duration::from_secs(600) {
                    m.attempts = 0;
                }
                self.log(&format!(
                    "{}: {} ended, ok {ok} {}",
                    m.letter as char,
                    mode.text(),
                    report.error
                ));
                // Something took the letter at the same moment. Opening again finds that
                // it is in use and takes another one.
                let taken = !ok && report.error.contains("c0000035") && m.attempts < 5;
                // Windows needs some seconds to bring back a drive after sleep. Until
                // then it is no fault that the drive does not answer.
                let gone = !ok && absent(&report.error);
                let again = waking && (gone || (report.ready && m.attempts < 2));
                if taken {
                    m.attempts += 1;
                } else if gone && !waking {
                    m.note = GONE.into();
                } else if !ok && !again && !report.error.is_empty() {
                    m.note = report.error;
                }
                if !m.held {
                    m.next = match (mode, ok) {
                        (Mode::Read | Mode::Write, false) if taken => Some(m.wanted()),
                        (_, false) if waking && gone => {
                            m.pause = Some(Instant::now() + Duration::from_secs(2));
                            Some(m.wanted())
                        }
                        (Mode::Enroll, true) => {
                            let marked = m.vault.as_ref().map(|v| {
                                File::create(v.join("write.on")).and_then(|f| f.sync_all())
                            });
                            if !matches!(marked, Some(Ok(()))) {
                                m.note = "Could not store the setting".into();
                                Some(Mode::Read)
                            } else {
                                m.note.clear();
                                Some(m.wanted())
                            }
                        }
                        (Mode::Recover, true) => {
                            m.note.clear();
                            Some(m.wanted())
                        }
                        (Mode::Enroll | Mode::Recover, false) => Some(Mode::Read),
                        // Writing broke off, for example at a bad cable. Settle what
                        // was begun and try again, but not for ever.
                        (Mode::Write, false) if m.attempts < 2 && report.ready => {
                            m.attempts += 1;
                            Some(m.wanted())
                        }
                        (Mode::Read, false) if waking && m.attempts < 2 => {
                            m.attempts += 1;
                            Some(m.wanted())
                        }
                        (Mode::Write, false) if !m.unfinished() => Some(Mode::Read),
                        // It took a request to end that had been given up already.
                        (Mode::Read | Mode::Write, true) => Some(m.wanted()),
                        _ => None,
                    };
                }
            }
            if m.pause.is_some_and(|t| Instant::now() < t) {
                continue;
            }
            m.pause = None;
            if m.running.is_none() && !m.held {
                if let Some(mode) = m.next.take() {
                    // After a crash Windows needs a moment to release the letter. If it
                    // stays in use, something else has taken it.
                    let used = unsafe { GetLogicalDrives() } & (1 << (m.letter - b'A')) != 0;
                    if used && matches!(mode, Mode::Read | Mode::Write) {
                        let since = *m.blocked.get_or_insert_with(Instant::now);
                        if since.elapsed() < Duration::from_secs(3) || spare.is_none() {
                            m.next = Some(mode);
                            continue;
                        }
                        m.letter = spare.take().unwrap();
                    }
                    m.blocked = None;
                    match self.spawn(m, mode) {
                        Ok(r) => m.running = Some(r),
                        Err(e) => {
                            self.log(&format!(
                                "{}: {} failed: {e}",
                                m.letter as char,
                                mode.text()
                            ));
                            let gone = absent(&e.to_string());
                            if gone && waking {
                                m.pause = Some(Instant::now() + Duration::from_secs(2));
                                m.next = Some(m.wanted());
                                continue;
                            }
                            m.note = if gone { GONE.into() } else { e.to_string() };
                            if mode != Mode::Read {
                                m.next = Some(Mode::Read);
                            }
                        }
                    }
                }
            }
        }
    }
    /// Reserve these mounts for one command, all or none.
    fn claim(&self, which: impl Fn(&Mount) -> bool) -> Result<()> {
        let mut state = self.lock();
        for m in state.mounts.iter().filter(|m| which(m)) {
            if m.held && m.running.is_some() {
                return Err(Error::other("Another command is still running"));
            }
            if m.state() == "opening" {
                return Err(Error::other("The drive is still being opened"));
            }
        }
        for m in state.mounts.iter_mut().filter(|m| which(m)) {
            m.held = true;
        }
        Ok(())
    }
    /// Ask the children of claimed mounts to save and end. Fails if files are open.
    fn release(&self, mine: impl Fn(&Mount) -> bool) -> Result<()> {
        for m in self.lock().mounts.iter().filter(|m| mine(m)) {
            if let Some(r) = &m.running {
                let mut report = r.report.lock().unwrap();
                (report.busy, report.unsaved) = (0, false);
                r.signal(false);
            }
        }
        let begun = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(50));
            let state = self.lock();
            let mut left = 0;
            for r in state
                .mounts
                .iter()
                .filter(|m| mine(m))
                .filter_map(|m| m.running.as_ref())
            {
                left += 1;
                let report = r.report.lock().unwrap();
                if report.unsaved {
                    return Err(Error::other("Saving failed, the drive may be full"));
                }
                // Explorer closes preview files late. Give it a moment.
                if report.busy > 0 {
                    if begun.elapsed() > Duration::from_secs(4) {
                        return Err(Error::other("Files on this drive are still open"));
                    }
                    drop(report);
                    r.report.lock().unwrap().busy = 0;
                    r.signal(false);
                }
            }
            if left == 0 {
                return Ok(());
            }
            drop(state);
            if begun.elapsed() > Duration::from_secs(120) {
                return Err(Error::other("The drive does not answer"));
            }
        }
    }
    /// Let go of the mounts. Whoever has ended starts again in the given way.
    fn resume(&self, which: impl Fn(&Mount) -> bool, again: impl Fn(&Mount) -> Option<Mode>) {
        for m in self.lock().mounts.iter_mut().filter(|m| which(m)) {
            m.held = false;
            if m.running.is_none() {
                m.next = again(m);
                m.attempts = 0;
            }
        }
    }
    /// Save everything before the PC goes to sleep, and look at the drives after it.
    fn power(&self, awake: bool) {
        let mut state = self.lock();
        state.asleep = !awake;
        state.woken = awake.then(Instant::now);
        for r in state.mounts.iter().filter_map(|m| m.running.as_ref()) {
            // After sleep every process checks that the drive is still the same.
            if r.writes() || (awake && r.report.lock().unwrap().ready) {
                r.save();
            }
        }
        drop(state);
        if awake {
            self.log("Awake");
            return;
        }
        let begun = Instant::now();
        let left = loop {
            std::thread::sleep(Duration::from_millis(20));
            let left = self
                .lock()
                .mounts
                .iter_mut()
                .filter_map(|m| m.running.as_mut())
                .map(|r| {
                    let waits = {
                        let report = r.report.lock().unwrap();
                        !report.saved && !report.unsaved
                    };
                    r.writes() && waits && matches!(r.child.try_wait(), Ok(None))
                })
                .filter(|left| *left)
                .count();
            if left == 0 || begun.elapsed() > Duration::from_secs(8) {
                break left;
            }
        };
        self.log(&format!(
            "Going to sleep, saved in {} ms, {left} not finished",
            begun.elapsed().as_millis()
        ));
    }
    fn command(&self, line: &str, admin: bool) -> Result<String> {
        let mut words = line.split_whitespace();
        let verb = words.next().unwrap_or("");
        if verb == "list" {
            let mut out = String::new();
            let mut state = self.lock();
            state
                .lost
                .retain(|l| l.2.elapsed() < Duration::from_secs(10));
            for (letter, number, _) in &state.lost {
                out += &format!("{}\tlost\t0\t{number}\t\n", *letter as char);
            }
            for m in &state.mounts {
                let letter = if m.letter == 0 { '-' } else { m.letter as char };
                out += &format!(
                    "{letter}\t{}\t{}\t{}\t{}\n",
                    m.state(),
                    u8::from(m.enabled()),
                    m.size,
                    m.note
                );
            }
            return Ok(out);
        }
        // Lets the tests go through sleep without putting the PC to sleep.
        if !self.global && matches!(verb, "sleep" | "wake") {
            self.power(verb == "wake");
            return Ok(String::new());
        }
        let letter = words
            .next()
            .and_then(|w| w.bytes().next())
            .map_or(0, |b| b.to_ascii_uppercase());
        let Some((key, vault)) = self
            .lock()
            .mounts
            .iter()
            .find(|m| m.letter == letter && letter != 0)
            .map(|m| (m.key.clone(), m.vault.clone()))
        else {
            return Err(Error::other("This is not a Mac drive shown by HFSBridge"));
        };
        let one = |m: &Mount| m.letter == letter && m.key == key;
        match verb {
            "eject" => {
                let disk = |m: &Mount| m.key == key;
                self.claim(disk)?;
                let done = self.release(disk).and_then(|()| {
                    let source = self
                        .lock()
                        .mounts
                        .iter()
                        .find(|m| one(m))
                        .map(|m| m.source.clone());
                    match source {
                        Some(Source::Disk(d)) => match unsafe { eject_disk(d.instance.as_ptr()) } {
                            0 => Ok(()),
                            1001 => Err(Error::other("kept")),
                            code => {
                                self.log(&format!("Eject refused, code {code}"));
                                Err(Error::other("Another program is using this drive"))
                            }
                        },
                        _ => Err(Error::other("kept")),
                    }
                });
                match done {
                    Ok(()) => Ok("removed\n".into()),
                    // A drive that Windows cannot eject is saved and unmounted.
                    Err(e) if e.to_string() == "kept" => {
                        self.resume(disk, |_| None);
                        Ok("closed\n".into())
                    }
                    Err(e) => {
                        self.resume(disk, |m| Some(m.wanted()));
                        Err(e)
                    }
                }
            }
            "write" | "readonly" => {
                if !admin {
                    return Err(Error::other("Administrator approval is needed"));
                }
                let vault =
                    vault.ok_or_else(|| Error::other("Writing is not possible on this volume"))?;
                let write = verb == "write";
                self.claim(one)?;
                let done = self.release(one);
                if done.is_ok() {
                    let mark = vault.join("read.only");
                    let set = if write {
                        std::fs::remove_file(mark)
                    } else {
                        std::fs::create_dir_all(&vault)
                            .and_then(|()| File::create(mark))
                            .and_then(|f| f.sync_all())
                    };
                    match set {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                            self.resume(one, |m| Some(m.wanted()));
                            return Err(e);
                        }
                        _ => {}
                    }
                }
                let ok = done.is_ok();
                self.resume(one, |m| Some(m.wanted()));
                if ok {
                    for m in self.lock().mounts.iter_mut().filter(|m| one(m)) {
                        m.note.clear();
                    }
                }
                done.map(|()| String::new())
            }
            "open" => {
                self.resume(one, |m| Some(m.wanted()));
                Ok(String::new())
            }
            _ => Err(Error::other("Unknown command")),
        }
    }
    fn run(&self) {
        self.log("Started");
        let mut next = Instant::now();
        let mut offered = None;
        while !STOPPING.load(Ordering::SeqCst) {
            if Instant::now() >= next {
                self.scan();
                next = Instant::now() + Duration::from_secs(2);
            }
            self.tick();
            let open = self
                .lock()
                .mounts
                .iter()
                .filter(|m| m.letter != 0 && matches!(m.state(), "read" | "write"))
                .fold(0, |all, m| all | 1 << (m.letter - b'A'));
            if self.global && offered != Some(open) {
                if let Err(e) = crate::setup::offer_eject(open) {
                    self.log(&format!("Right-click menu: {e}"));
                }
                offered = Some(open);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        // Save and end everything, also with files open. Windows is going down or
        // the program is being replaced.
        let mut state = self.lock();
        for m in &state.mounts {
            if let Some(r) = &m.running {
                r.signal(true);
            }
        }
        let begun = Instant::now();
        while begun.elapsed() < Duration::from_secs(55)
            && state.mounts.iter_mut().any(|m| {
                m.running
                    .as_mut()
                    .is_some_and(|r| matches!(r.child.try_wait(), Ok(None)))
            })
        {
            unsafe { service_waiting() };
            std::thread::sleep(Duration::from_millis(200));
        }
        if self.global {
            let _ = crate::setup::offer_eject(0);
        }
        self.log("Stopped");
    }
}
unsafe extern "C" fn answer(line: *const u8, len: i32, admin: i32, out: *mut u8, max: i32) -> i32 {
    std::panic::catch_unwind(|| {
        let line = String::from_utf8_lossy(std::slice::from_raw_parts(line, len as usize));
        let service = SERVICE.get().unwrap();
        let reply = match service.command(line.trim(), admin != 0) {
            Ok(text) => format!("ok\n{text}"),
            Err(e) => format!("error\t{e}\n"),
        };
        let bytes = &reply.as_bytes()[..reply.len().min(max as usize)];
        out.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        bytes.len() as i32
    })
    .unwrap_or(0)
}
fn begin(data: PathBuf, pipe: &str, global: bool, images: Vec<PathBuf>) -> Result<()> {
    std::fs::create_dir_all(&data)?;
    SERVICE
        .set(Service {
            state: Default::default(),
            data,
            global,
            images,
        })
        .ok()
        .unwrap();
    let name = wide(&format!(r"\\.\pipe\{pipe}"));
    if unsafe { pipe_start(name.as_ptr(), answer, (!global).into()) } == 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}
/// Beside the program. Only administrators can write there.
pub fn data_dir() -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .unwrap_or(Path::new("."))
        .join("data"))
}
extern "C" fn body() {
    let result = data_dir().and_then(|data| begin(data, "HFSBridge", true, Vec::new()));
    if result.is_ok() {
        SERVICE.get().unwrap().run();
    }
}
extern "C" fn end() {
    STOPPING.store(true, Ordering::SeqCst);
}
extern "C" fn power(awake: i32) {
    if let Some(service) = SERVICE.get() {
        service.power(awake != 0);
    }
}
pub fn main() -> Result<()> {
    if unsafe { service_run(body, end, power) } == 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}
/// Serve image files from the command line, without administrator rights.
/// Ends when standard input is closed.
pub fn foreground(pipe: &str, images: &[String]) -> Result<()> {
    let images: Vec<PathBuf> = images.iter().map(PathBuf::from).collect();
    if images.is_empty() || pipe == "HFSBridge" {
        return Err(Error::other("Expected a pipe name and image files"));
    }
    let data = images[0].with_extension("data");
    begin(data, pipe, false, images)?;
    std::thread::spawn(|| {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        end();
    });
    SERVICE.get().unwrap().run();
    Ok(())
}
/// Send one command to the running service.
pub fn ask(pipe: &str, line: &str) -> Result<String> {
    use std::os::windows::fs::OpenOptionsExt;
    let path = format!(r"\\.\pipe\{pipe}");
    let mut tries = 0;
    let mut f = loop {
        // Identification only: whoever owns the pipe cannot act in our name.
        match File::options()
            .read(true)
            .write(true)
            .security_qos_flags(0x0001_0000)
            .open(&path)
        {
            Ok(f) => break f,
            Err(e) if e.raw_os_error() == Some(231) && tries < 50 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(e),
        }
    };
    f.write_all(format!("{line}\n").as_bytes())?;
    let mut reply = Vec::new();
    // The service hangs up after its answer, which reads as error 233.
    match f.read_to_end(&mut reply) {
        Err(e) if e.raw_os_error() != Some(233) => return Err(e),
        _ => {}
    }
    let reply = String::from_utf8_lossy(&reply);
    match reply.split_once('\n') {
        Some(("ok", rest)) => Ok(rest.to_string()),
        Some((first, _)) if first.starts_with("error\t") => {
            Err(Error::other(first[6..].to_string()))
        }
        _ => Err(Error::other("The service gave no answer")),
    }
}
