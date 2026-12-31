//! Bounded dispatch for workers with their own Wayland connection.

mod file_drag;

pub(crate) use file_drag::{FileDragEvent, FileDragTarget};

pub(crate) use ovenling_wayland::dispatch_once;
