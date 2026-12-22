//! The program in the notification area. All of it is in tray.c.
#![windows_subsystem = "windows"]
extern "C" {
    fn tray_main() -> i32;
}
fn main() {
    std::process::exit(unsafe { tray_main() });
}
