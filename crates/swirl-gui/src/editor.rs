#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(unix)]
mod loader;

#[cfg(windows)]
#[link(name = "swirl_gui", kind = "raw-dylib")]
unsafe extern "C" {
    fn swirl_editor_main() -> i32;
}

fn main() {
    #[cfg(windows)]
    // SAFETY: startup loads the matching no-argument entry point from the adjacent DLL.
    let status = unsafe { swirl_editor_main() };
    #[cfg(unix)]
    let status = loader::run(b"swirl_editor_main");
    std::process::exit(status);
}
