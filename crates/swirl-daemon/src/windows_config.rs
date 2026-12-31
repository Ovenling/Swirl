//! The Windows daemon and editor read only the TOML menu library.
use crate::{config, menu_store};
pub use config::EditorConfig;
use std::path::Path;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct LoadError(String);

impl LoadError {
    #[must_use]
    pub fn log_reason(&self) -> &str {
        &self.0
    }
}

fn is_library(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n == "config.toml" || n == "config.nix.toml")
}

pub(crate) fn load(path: &Path) -> Result<config::ValidatedConfig, LoadError> {
    let raw = if is_library(path) {
        menu_store::load(
            path.parent()
                .ok_or_else(|| LoadError("Missing menu directory".into()))?,
        )
        .map_err(LoadError)?
        .raw
    } else if path.extension().is_some_and(|e| e == "toml") {
        toml::from_str(&menu_store::read(path).map_err(LoadError)?)
            .map_err(|_| LoadError("Invalid TOML".into()))?
    } else {
        return Err(LoadError("Expected a TOML configuration".into()));
    };
    config::validate_raw_config(raw).map_err(|e| LoadError(e.to_string()))
}

/// Validate a menu library or an explicit TOML configuration.
///
/// # Errors
/// Returns an error when the configuration cannot be read or fails validation.
pub fn check(path: &Path) -> Result<(), LoadError> {
    if is_library(path) {
        crate::runtime::check_library(path).map_err(LoadError)
    } else {
        load(path).map(drop)
    }
}
