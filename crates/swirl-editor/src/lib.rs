//! Visual editing of Swirl's TOML menu library.
pub mod document;
pub mod entry;
pub mod storage;
mod ui;

pub use ui::EditorApp;

#[cfg(windows)]
pub mod windows;
