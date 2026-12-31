//! Composition root and platform adapters for the Swirl daemon.

/// Shared by the overlay and editor when no font override is configured.
pub static INTER_REGULAR: &[u8] = include_bytes!("../../../assets/fonts/inter/Inter-Regular.ttf");

pub mod action_runner;
pub mod conditions;
pub mod config;
#[cfg(unix)]
mod config_watcher;
#[cfg(unix)]
mod context_providers;
#[cfg(not(windows))]
mod desktop;
#[cfg(windows)]
#[path = "desktop/windows.rs"]
pub mod desktop;
mod dmenu;
#[cfg(all(unix, feature = "experimental-gpu"))]
mod egui_gpu;
pub use ovenling_crossplatform::painter as egui_shm;
pub mod entry;
mod file_menus;
mod gamepad;
pub mod global_shortcuts;
#[cfg(all(unix, feature = "gnome"))]
mod gnome;
pub mod hyprland;
pub mod icon_catalog;
pub mod input_actions;
mod label_renderer;
pub mod lucide;
pub mod menu_store;
#[cfg(unix)]
pub mod metric_clock;
#[cfg_attr(windows, path = "overlay/windows.rs")]
pub mod overlay;
#[cfg(unix)]
mod overlay_shell;
#[cfg(unix)]
pub mod portal_shortcuts;
#[cfg(unix)]
mod provider_cache;
mod rich_icons;
#[cfg_attr(windows, path = "windows/mod.rs")]
pub mod runtime;
#[cfg_attr(windows, path = "windows_config.rs")]
pub mod script;

#[cfg(unix)]
mod system_icon_theme;
pub mod theme;
mod twemoji;
#[cfg(unix)]
mod wayland_io;
