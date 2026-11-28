#![windows_subsystem = "windows"]

mod config;
mod emulator;
mod http;
mod ra;
mod rpc;
mod ui;
mod update;
mod worker;

fn main() {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--apply-update")
    {
        std::process::exit(if update::apply_from_args().is_ok() {
            0
        } else {
            1
        });
    }
    if let Err(err) = ui::run() {
        use config::wide;
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};
        let text = wide(&format!("RetroPresence could not start. {err}"));
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                wide(config::NAME).as_ptr(),
                MB_ICONERROR,
            );
        }
    }
}
