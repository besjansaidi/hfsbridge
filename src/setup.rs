//! Installs and removes the program. Needs administrator rights.
use std::{
    fs,
    io::{Error, Result},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
extern "C" {
    fn service_control(action: i32, command: *const u16) -> u32;
    fn is_elevated() -> i32;
}
const RUN: &str = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
const ENTRY: &str = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\HFSBridge";
const SHELL: &str = r"HKLM\SOFTWARE\Classes\Drive\shell";
const FILES: [&str; 5] = [
    "hfsbridge.exe",
    "hfsbridge-tray.exe",
    "LICENSE",
    "NOTICES.txt",
    "README.md",
];
fn root() -> Result<PathBuf> {
    let base = std::env::var_os("ProgramFiles").ok_or_else(|| Error::other("No Program Files"))?;
    Ok(Path::new(&base).join("HFSBridge"))
}
fn system(program: &str) -> PathBuf {
    let base = std::env::var_os("SystemRoot").unwrap_or(r"C:\Windows".into());
    Path::new(&base).join("System32").join(program)
}
fn reg(args: &[&str]) -> Result<()> {
    let done = Command::new(system("reg.exe"))
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !done.success() {
        return Err(Error::other(format!("Registry change failed: {}", args[1])));
    }
    Ok(())
}
fn control(action: i32, command: &str) -> Result<()> {
    match unsafe { service_control(action, crate::service::wide(command).as_ptr()) } {
        0 => Ok(()),
        code => Err(Error::from_raw_os_error(code as i32)),
    }
}
fn stop_tray() {
    let _ = Command::new(system("taskkill.exe"))
        .args(["/F", "/IM", "hfsbridge-tray.exe"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}
fn elevated() -> Result<()> {
    if unsafe { is_elevated() } == 0 {
        return Err(Error::other("Start this as administrator"));
    }
    Ok(())
}
pub fn install() -> Result<()> {
    elevated()?;
    if unsafe { crate::load_winfsp() } < 0 {
        return Err(Error::other(
            "WinFsp is missing. Install it first: https://winfsp.dev/rel/",
        ));
    }
    let from = std::env::current_exe()?;
    let from = from.parent().unwrap();
    let to = root()?;
    for name in FILES {
        if !from.join(name).is_file() {
            return Err(Error::other(format!(
                "{name} is missing beside this program"
            )));
        }
    }
    if from == to {
        return Err(Error::other("This copy is already the installed one"));
    }
    // Saves and closes all drives of a version that is running.
    control(1, "")?;
    stop_tray();
    if fs::symlink_metadata(&to).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(Error::other("Unexpected install folder"));
    }
    fs::create_dir_all(&to)?;
    // Put the new files beside the old ones first, then swap them in one by one.
    for name in FILES {
        fs::copy(from.join(name), to.join(format!("{name}.new")))?;
    }
    for name in FILES {
        let old = to.join(format!("{name}.old"));
        let _ = fs::remove_file(&old);
        if to.join(name).exists() {
            fs::rename(to.join(name), &old)?;
        }
        fs::rename(to.join(format!("{name}.new")), to.join(name))?;
        let _ = fs::remove_file(&old);
    }
    let exe = to.join("hfsbridge.exe").display().to_string();
    let tray = to.join("hfsbridge-tray.exe").display().to_string();
    control(2, "")?;
    // Before the service starts, because the service sets the filter.
    let key = format!("{SHELL}\\HFSBridge.eject");
    let text = if german_windows() {
        "Auswerfen"
    } else {
        "Eject"
    };
    reg(&["add", &key, "/ve", "/d", text, "/f"])?;
    offer_eject(0)?;
    let command = format!("\"{tray}\" eject %1");
    reg(&[
        "add",
        &format!("{key}\\command"),
        "/ve",
        "/d",
        &command,
        "/f",
    ])?;
    control(3, &format!("\"{exe}\" service"))?;
    reg(&[
        "add",
        RUN,
        "/v",
        "HFSBridge",
        "/d",
        &format!("\"{tray}\""),
        "/f",
    ])?;
    for (name, value) in [
        ("DisplayName", "HFSBridge"),
        ("DisplayVersion", env!("CARGO_PKG_VERSION")),
        ("Publisher", "HFSBridge contributors"),
        ("DisplayIcon", &tray),
        ("UninstallString", &format!("\"{tray}\" uninstall")),
    ] {
        reg(&["add", ENTRY, "/v", name, "/d", value, "/f"])?;
    }
    println!("Installed in {}", to.display());
    Ok(())
}
/// Show "Eject" in the right-click menu of these drives only, one bit per letter.
/// Windows does not know the file system when it applies the filter, only the path.
pub fn offer_eject(letters: u32) -> Result<()> {
    let filter = match letters {
        0 => "System.ParsingPath:=\"none\"".to_string(),
        _ => (b'A'..=b'Z')
            .filter(|l| letters & (1 << (l - b'A')) != 0)
            .map(|l| format!("System.ParsingPath:=\"{}:\\\"", l as char))
            .collect::<Vec<_>>()
            .join(" OR "),
    };
    let key = format!("{SHELL}\\HFSBridge.eject");
    reg(&["add", &key, "/v", "AppliesTo", "/d", &filter, "/f"])
}
fn german_windows() -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    unsafe { GetUserDefaultUILanguage() & 0x3ff == 7 }
}
pub fn uninstall() -> Result<()> {
    elevated()?;
    let to = root()?;
    control(2, "")?;
    stop_tray();
    let _ = reg(&["delete", RUN, "/v", "HFSBridge", "/f"]);
    let _ = reg(&["delete", &format!("{SHELL}\\HFSBridge.eject"), "/f"]);
    let _ = reg(&["delete", ENTRY, "/f"]);
    // The data folder stays. It can hold what is needed to complete a save.
    for name in FILES {
        let path = to.join(name);
        if fs::remove_file(&path).is_err() && path.exists() {
            // The running program itself. Windows removes it at the next start, under
            // another name, because a new installation may be in place by then.
            let old = to.join(format!("{name}.old"));
            let _ = fs::remove_file(&old);
            if fs::rename(&path, &old).is_ok() {
                remove_later(&old);
            }
        }
    }
    println!("Removed. Kept: {}", to.join("data").display());
    Ok(())
}
fn remove_later(path: &Path) {
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }
    let name = crate::service::wide(&path.display().to_string());
    unsafe { MoveFileExW(name.as_ptr(), std::ptr::null(), 4) };
}
