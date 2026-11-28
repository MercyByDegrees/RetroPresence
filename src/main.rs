#![windows_subsystem = "windows"]

mod config;
mod emulator;
mod ra;
mod rpc;
mod ui;
mod worker;

fn main() {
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
