#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(unix)]
mod loader;

#[cfg(windows)]
#[link(name = "swirl_gui", kind = "raw-dylib")]
unsafe extern "C" {
    fn swirl_daemon_main() -> i32;
}

fn main() {
    #[cfg(windows)]
    // SAFETY: startup loads the matching no-argument entry point from the adjacent DLL.
    let status = unsafe { swirl_daemon_main() };
    #[cfg(unix)]
    let status = loader::run(b"swirl_daemon_main");
    std::process::exit(status);
}
