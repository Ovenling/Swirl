//! Native foreground context and application discovery on Windows.
use crate::hyprland::ActiveWindow;
use std::collections::HashSet;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use swirl_core::menu::validate_desktop_entry_id;
use swirl_windows::actions::{Foreground, program_folders, system_folder};

/// Capture once before showing the overlay to keep conditions and input on
/// the same application, even when the overlay temporarily receives focus.
#[must_use]
pub fn active_window(window: Foreground) -> ActiveWindow {
    ActiveWindow {
        class: window.application(),
        title: window.title(),
        pid: i64::from(window.pid()),
        ..Default::default()
    }
}

#[must_use]
pub fn foreground() -> Option<ActiveWindow> {
    Foreground::capture().map(active_window)
}

const MAX_ENTRIES: usize = 4096;
const MAX_DEPTH: usize = 16;
const BUILT_INS: &[&str] = &[
    "notepad.exe",
    "calc.exe",
    "mspaint.exe",
    "charmap.exe",
    "taskmgr.exe",
    "control.exe",
];

/// Store IDs without path separators. Escape ! and % so subfolder shortcuts
/// never alias a literal shortcut name. IDs are only matched against a scan.
fn shortcut_id(path: &Path) -> Option<String> {
    let parts = path
        .components()
        .map(|part| {
            if let std::path::Component::Normal(value) = part {
                Some(value.to_str()?.replace('%', "%25").replace('!', "%21"))
            } else {
                None
            }
        })
        .collect::<Option<Vec<_>>>()?;
    let id = parts.join("!");
    validate_desktop_entry_id(&id).ok().map(|()| id)
}

fn shortcuts(roots: impl Iterator<Item = PathBuf>) -> Vec<(String, PathBuf)> {
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    let mut remaining = MAX_ENTRIES;
    for root in roots {
        let mut pending = vec![(root.clone(), 0usize)];
        while let Some((folder, depth)) = pending.pop() {
            if depth >= MAX_DEPTH {
                continue;
            }
            let Ok(entries) = fs::read_dir(folder) else {
                continue;
            };
            for entry in entries {
                if remaining == 0 {
                    return results;
                }
                remaining -= 1;
                let Ok(entry) = entry else { continue };
                let Ok(meta) = entry.metadata() else { continue };
                // Never follow a junction or symlink while scanning the Start menu.
                if meta.file_attributes() & 0x400 != 0 {
                    continue;
                }
                let path = entry.path();
                if meta.is_dir() {
                    pending.push((path, depth + 1));
                } else if meta.is_file()
                    && path
                        .extension()
                        .is_some_and(|s| s.eq_ignore_ascii_case("lnk"))
                    && let Ok(relative) = path.strip_prefix(&root)
                    && let Some(id) = shortcut_id(relative)
                    && seen.insert(id.to_lowercase())
                {
                    results.push((id, path));
                }
            }
        }
    }
    results
}

fn installed() -> Vec<(String, PathBuf)> {
    let mut apps = shortcuts(program_folders());
    if let Some(folder) = system_folder() {
        for &id in BUILT_INS {
            let path = folder.join(id);
            if path.is_file() {
                apps.push((id.to_owned(), path));
            }
        }
    }
    apps
}

pub(crate) fn application_path(id: &str) -> Option<PathBuf> {
    validate_desktop_entry_id(id).ok()?;
    if Path::new(id)
        .extension()
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case("exe"))
    {
        let path = system_folder()?.join(id);
        return path.is_file().then_some(path);
    }
    shortcuts(program_folders())
        .into_iter()
        .find_map(|(key, path)| (key == id).then_some(path))
}

/// Return display names and the exact IDs used by application actions.
#[must_use]
pub fn applications() -> Vec<(String, String)> {
    let mut apps: Vec<_> = installed()
        .into_iter()
        .filter_map(|(id, path)| Some((path.file_stem()?.to_str()?.to_owned(), id)))
        .collect();
    apps.sort_by_cached_key(|(name, id)| (name.to_lowercase(), id.clone()));
    apps
}

/// The icon resolver obtains the graphic from the shell without launching it.
#[must_use]
pub fn system_icons() -> Vec<PathBuf> {
    let mut paths: Vec<_> = installed().into_iter().map(|(_, path)| path).collect();
    paths.sort_by_cached_key(|p| {
        p.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase()
    });
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_ids_are_unambiguous_and_stay_inside_menu_roots() {
        assert_eq!(
            shortcut_id(Path::new(r"Tools\My App.lnk")).as_deref(),
            Some("Tools!My App.lnk")
        );
        assert_eq!(
            shortcut_id(Path::new("Tools!My App.lnk")).as_deref(),
            Some("Tools%21My App.lnk")
        );
        assert!(shortcut_id(Path::new(r"..\unsafe.lnk")).is_none());
        assert!(application_path(r"..\notepad.exe").is_none());
    }
}
