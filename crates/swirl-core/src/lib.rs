//! Deterministic, platform-independent interaction semantics for the radial menu.
//!
//! This crate intentionally has no Wayland, D-Bus, filesystem, or process-spawning
//! dependencies. Platform adapters translate external events into these types.

pub mod geometry;
pub mod layout;
pub mod limits;
pub mod menu;
pub mod navigation;
pub mod session;

pub mod input;
