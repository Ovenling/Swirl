//! Narrow Win32 boundary for Swirl's native desktop integration.
#![cfg(windows)]

pub mod actions;
pub mod drop_target;
pub mod editor;
pub mod gpu;
pub mod window;

pub use ovenling_windows::session_id;
use std::io;

/// Prevent the resident from keeping a caller's redirected pipes alive after
/// the CLI has returned. The daemon is launched with its own explicit handles.
pub fn isolate_cli_streams() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{
        HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    for raw in [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ] {
        if !raw.is_null() && raw != INVALID_HANDLE_VALUE {
            // SAFETY: the CLI owns the process handle table; this does not close a stream.
            unsafe {
                SetHandleInformation(raw, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}
