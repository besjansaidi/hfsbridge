mod attributes;
mod catalog;
mod content;
mod direct;
mod early;
mod extents;
mod hfs;
mod journal;
mod names;
mod nodes;
mod service;
mod session;
mod setup;
mod storage;
use hfs::Volume;
use std::{
    ffi::{c_char, c_void},
    io::Result,
    panic::catch_unwind,
    sync::OnceLock,
};
/// The volume while it is served read-only. A writable one is in session::SESSION.
static V: OnceLock<Volume> = OnceLock::new();
extern "C" {
    fn load_winfsp() -> i32;
    fn serve_volume(
        write: i32,
        letter: u8,
        global: i32,
        label: *const u16,
        events: *const u16,
        parent: u32,
        tell: extern "C" fn(i32),
    ) -> i32;
}
/// News for the service, one line each.
extern "C" fn tell(what: i32) {
    use std::io::Write;
    let word = ["", "busy", "unsaved", "ready", "saved"][what as usize];
    // The service may be gone already.
    let _ = writeln!(std::io::stdout(), "{word}");
}
fn show(v: Volume) {
    V.set(v).ok().unwrap();
}
// All pointers belong to WinFsp for the duration of a callback. CNIDs are immutable handles.
#[no_mangle]
unsafe extern "C" fn resolve(p: *const u16, n: usize) -> u32 {
    catch_unwind(|| {
        let Ok(path) = String::from_utf16(std::slice::from_raw_parts(p, n)) else {
            return 0;
        };
        if let Some(lock) = session::SESSION.get() {
            return lock
                .lock()
                .unwrap()
                .find(&path.replace('\\', "/"))
                .unwrap_or(0);
        }
        V.get()
            .unwrap()
            .find(&path.replace('\\', "/"))
            .map_or(0, |e| e.id)
    })
    .unwrap_or(0)
}
#[no_mangle]
unsafe extern "C" fn describe(id: u32, out: *mut u64) -> i32 {
    if let Some(lock) = session::SESSION.get() {
        let Ok(s) = lock.lock() else { return 0 };
        let Some(info) = s.info(id) else { return 0 };
        out.copy_from_nonoverlapping(info.as_ptr(), 6);
        return 1;
    }
    let v = V.get().unwrap();
    let Some(e) = v.items.get(&id) else { return 0 };
    let values = [
        e.dir as u64,
        e.fork.size,
        e.id as u64,
        e.created as u64,
        e.modified as u64,
        e.fork.blocks as u64 * (v.stats[0] / 512),
    ];
    out.copy_from_nonoverlapping(values.as_ptr(), 6);
    1
}
#[no_mangle]
unsafe extern "C" fn space(out: *mut u64) {
    if let Some(lock) = session::SESSION.get() {
        let stats = lock.lock().map(|s| s.stats()).unwrap_or([4096, 131072, 0]);
        out.copy_from_nonoverlapping(stats.as_ptr(), 3);
        return;
    }
    out.copy_from_nonoverlapping(V.get().unwrap().stats.as_ptr(), 3)
}
type Fill = unsafe extern "C" fn(*mut c_void, u32, *const c_char) -> i32;
#[no_mangle]
unsafe extern "C" fn entries(id: u32, b: *mut c_void, fill: Fill) -> i32 {
    catch_unwind(|| {
        if let Some(lock) = session::SESSION.get() {
            let Some(items) = lock.lock().unwrap().list(id) else {
                return -1;
            };
            for (child, name) in items {
                let rc = fill(b, child, name.as_ptr());
                if rc != 0 {
                    return rc;
                }
            }
            return 0;
        }
        let v = V.get().unwrap();
        let e = &v.items[&id];
        if !e.dir {
            return -1;
        }
        if id != 2 {
            for (which, s) in [(id, c".".as_ptr()), (e.parent, c"..".as_ptr())] {
                let rc = fill(b, which, s);
                if rc != 0 {
                    return rc;
                }
            }
        }
        for child in v.children.get(&id).into_iter().flatten() {
            let item = &v.items[child];
            let name = item.name.to_str().unwrap();
            if v.find_child(id, name) != Some(*child) || (id == 2 && names::system(name)) {
                continue;
            }
            let rc = fill(b, *child, item.name.as_ptr());
            if rc != 0 {
                return rc;
            }
        }
        0
    })
    .unwrap_or(-1)
}
#[no_mangle]
unsafe extern "C" fn fetch(id: u32, b: *mut u8, len: usize, off: u64) -> i32 {
    if len == 0 {
        return 0;
    }
    if b.is_null() || len > i32::MAX as usize {
        return -1;
    }
    catch_unwind(|| {
        if let Some(lock) = session::SESSION.get() {
            let dst = std::slice::from_raw_parts_mut(b, len);
            return lock
                .lock()
                .unwrap()
                .read(id, off as usize, dst)
                .map_or(-1, |size| size as i32);
        }
        let v = V.get().unwrap();
        let e = &v.items[&id];
        if e.dir {
            return -1;
        }
        let slice = std::slice::from_raw_parts_mut(b, len);
        match e.fork.read(&v.disk, v.stats[0], off, slice) {
            Ok(n) => n as i32,
            Err(_) => -1,
        }
    })
    .unwrap_or(-1)
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("service") => return service::main(),
        Some("serve") => {
            return session::serve(&args[1..]).inspect_err(|e| {
                use std::io::Write;
                let _ = writeln!(std::io::stdout(), "error\t{e}");
            });
        }
        Some("foreground") if args.len() > 2 => return service::foreground(&args[1], &args[2..]),
        Some("ask") if args.len() > 2 => {
            print!("{}", service::ask(&args[1], &args[2..].join(" "))?);
            return Ok(());
        }
        Some("install") => return setup::install(),
        Some("uninstall") => return setup::uninstall(),
        _ => {}
    }
    Err(std::io::Error::other(
        "Commands: install, uninstall, ask HFSBridge list, foreground <name> <image>",
    ))
}
