//! Private ABI. The launcher supplies no Rust objects and receives an exit code.

// SAFETY: the application owns both distinct symbols and their matching launchers.
#[unsafe(no_mangle)]
pub extern "C" fn swirl_daemon_main() -> i32 {
    swirl_daemon::entry::run();
    0
}

// SAFETY: the application owns both distinct symbols and their matching launchers.
#[unsafe(no_mangle)]
pub extern "C" fn swirl_editor_main() -> i32 {
    match swirl_editor::entry::run() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("swirl-editor: {error}");
            1
        }
    }
}
