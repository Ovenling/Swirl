//! Declarative TOML menu library shared by the editor and daemon.
use crate::config::{MAX_CONFIG_BYTES, RawConfig, RawInteraction, RawMenu};
use crate::theme::RawTheme;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
};
use toml::Value;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Settings {
    #[serde(default = "version")]
    pub schema_version: u32,
    #[serde(default)]
    pub default_menu: String,
    #[serde(default)]
    pub menu_order: Vec<String>,
    #[serde(default)]
    pub theme: RawTheme,
    #[serde(default)]
    pub interaction: RawInteraction,
}
fn version() -> u32 {
    1
}
impl Settings {
    #[must_use]
    pub fn from_config(raw: &RawConfig) -> Self {
        Self {
            schema_version: raw.schema_version,
            default_menu: raw.default_menu.clone(),
            menu_order: raw.menus.iter().map(|m| m.id.clone()).collect(),
            theme: raw.theme.clone(),
            interaction: raw.interaction,
        }
    }
}
#[derive(Clone)]
pub struct Library {
    pub raw: RawConfig,
    /// Writable overlay files used for editor conflict detection.
    pub files: BTreeMap<PathBuf, String>,
    /// Read-only bases indexed by their logical paths under the user directory.
    pub managed_files: BTreeMap<PathBuf, String>,
    pub menu_paths: BTreeMap<String, PathBuf>,
    /// Writable counterparts for menus supplied by managed base files.
    pub managed_menu_paths: BTreeSet<PathBuf>,
}
/// # Errors
/// Returns I/O, size and UTF-8 errors.
pub fn read(path: &Path) -> Result<String, String> {
    let file = fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(format!("{} exceeds 1 MiB", path.display()));
    }
    String::from_utf8(bytes).map_err(|_| format!("{} must be UTF-8", path.display()))
}
// Pick a single managed library. Keep explicit --check paths self-contained
// and let a Home Manager configuration replace the system defaults as a unit.
pub(crate) fn managed_root(root: &Path) -> PathBuf {
    if root.join("config.nix.toml").exists()
        || !crate::config::config_path().is_ok_and(|path| path.parent() == Some(root))
    {
        return root.to_owned();
    }
    let dirs = std::env::var_os("XDG_CONFIG_DIRS")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/etc/xdg".into());
    std::env::split_paths(&dirs)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("ing.ovenl.swirl"))
        .find(|dir| dir.join("config.nix.toml").is_file())
        .unwrap_or_else(|| root.to_owned())
}

type MenuPair = (Option<PathBuf>, Option<PathBuf>);

fn collect_menus(
    pairs: &mut BTreeMap<PathBuf, MenuPair>,
    user_dir: &Path,
    dir: &Path,
) -> Result<(), String> {
    match fs::read_dir(dir) {
        Ok(entries) => {
            for entry in entries {
                let path = entry.map_err(|e| e.to_string())?.path();
                let Some((writable, managed)) = paired_path(&path) else {
                    continue;
                };
                if !managed && dir != user_dir {
                    continue;
                }
                let Some(name) = writable.file_name() else {
                    continue;
                };
                let pair = pairs.entry(user_dir.join(name)).or_default();
                if managed {
                    pair.0 = Some(path);
                } else {
                    pair.1 = Some(path);
                }
                if pairs.len() > 256 {
                    return Err("At most 256 menu files are supported".into());
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    }
    Ok(())
}

/// # Errors
/// Rejects malformed, oversized or duplicate menu files.
#[allow(
    clippy::too_many_lines,
    reason = "Load settings and managed menu overrides with one filesystem conflict snapshot"
)]
pub fn load(root: &Path) -> Result<Library, String> {
    let mut files = BTreeMap::new();
    let mut managed_files = BTreeMap::new();
    let settings_path = root.join("config.toml");
    let base = managed_root(root);
    let managed_settings_path = base.join("config.nix.toml");
    let mut settings_value = Value::try_from(Settings {
        schema_version: 1,
        ..Settings::default()
    })
    .map_err(|e| e.to_string())?;
    for (path, managed) in [(&managed_settings_path, true), (&settings_path, false)] {
        if !path.exists() {
            continue;
        }
        let source = read(path)?;
        let value =
            toml::from_str(&source).map_err(|_| format!("Invalid TOML in {}", path.display()))?;
        if managed {
            merge(&mut settings_value, value);
        } else {
            merge_with_theme(&mut settings_value, value);
        }
        if managed {
            // The editor matches each base to its logical user-side overlay.
            managed_files.insert(root.join("config.nix.toml"), source);
        } else {
            files.insert(path.clone(), source);
        }
    }
    let settings: Settings = settings_value
        .try_into()
        .map_err(|_| "Invalid merged TOML in Swirl settings".to_owned())?;
    let user_dir = root.join("menus");
    let mut pairs = BTreeMap::new();
    if base != root {
        collect_menus(&mut pairs, &user_dir, &base.join("menus"))?;
    }
    collect_menus(&mut pairs, &user_dir, &user_dir)?;
    let mut menus = Vec::new();
    let mut menu_paths = BTreeMap::new();
    let mut managed_menu_paths = BTreeSet::new();
    let mut ids = HashSet::new();
    let mut total = 0;
    for (writable, (managed, overlay)) in pairs {
        let mut value = None;
        if let Some(path) = managed {
            let source = read(&path)?;
            total += source.len();
            let parsed = toml::from_str(&source)
                .map_err(|_| format!("Invalid menu TOML in {}", path.display()))?;
            value = Some(parsed);
            managed_files.insert(writable.with_extension("nix.toml"), source);
            managed_menu_paths.insert(writable.clone());
        }
        let mut disabled = false;
        if let Some(path) = overlay {
            let source = read(&path)?;
            total += source.len();
            let mut parsed: Value = toml::from_str(&source)
                .map_err(|_| format!("Invalid menu TOML in {}", path.display()))?;
            disabled = take_disabled(&mut parsed, &path)?;
            if !disabled {
                if let Some(base) = &mut value {
                    merge_menu_overlay(base, parsed);
                } else {
                    value = Some(parsed);
                }
            }
            files.insert(path, source);
        }
        if total > 16 * MAX_CONFIG_BYTES {
            return Err("Menu library exceeds 16 MiB".into());
        }
        if disabled {
            continue;
        }
        let Some(value) = value else {
            continue;
        };
        let menu: RawMenu = value
            .try_into()
            .map_err(|_| format!("Invalid merged menu TOML for {}", writable.display()))?;
        if !ids.insert(menu.id.clone()) {
            return Err(format!("Duplicate menu ID: {}", menu.id));
        }
        menu_paths.insert(menu.id.clone(), writable);
        menus.push(menu);
    }
    menus.sort_by_key(|m| {
        settings
            .menu_order
            .iter()
            .position(|id| id == &m.id)
            .unwrap_or(usize::MAX)
    });
    Ok(Library {
        raw: RawConfig {
            schema_version: settings.schema_version,
            default_menu: default_menu_id(settings.default_menu, &menus),
            theme: settings.theme,
            interaction: settings.interaction,
            menus,
        },
        files,
        managed_files,
        menu_paths,
        managed_menu_paths,
    })
}

fn default_menu_id(configured: String, menus: &[RawMenu]) -> String {
    if !configured.is_empty() {
        return configured;
    }
    menus
        .iter()
        .find(|menu| menu.file_selection.is_none())
        .or_else(|| menus.first())
        .map_or_else(String::new, |menu| menu.id.clone())
}

#[allow(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "The writable and managed menu suffixes are both case-sensitive"
)]
fn paired_path(path: &Path) -> Option<(PathBuf, bool)> {
    let name = path.file_name()?.to_str()?;
    if let Some(stem) = name.strip_suffix(".nix.toml") {
        if stem.is_empty() {
            return None;
        }
        return Some((path.with_file_name(format!("{stem}.toml")), true));
    }
    name.ends_with(".toml").then(|| (path.to_owned(), false))
}

fn take_disabled(value: &mut Value, path: &Path) -> Result<bool, String> {
    let Some(table) = value.as_table_mut() else {
        return Err(format!("{} must contain a TOML table", path.display()));
    };
    let Some(disabled) = table.remove("disabled") else {
        return Ok(false);
    };
    let disabled = disabled
        .as_bool()
        .ok_or_else(|| format!("disabled must be a Boolean in {}", path.display()))?;
    if disabled && !table.is_empty() {
        return Err(format!(
            "a disabled menu override must not contain other keys in {}",
            path.display()
        ));
    }
    Ok(disabled)
}

fn merge(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Table(base), Value::Table(overlay)) => {
            for (key, value) in overlay {
                match base.get_mut(&key) {
                    Some(base_value) => merge(base_value, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

fn merge_menu_overlay(base: &mut Value, mut overlay: Value) {
    // Replace the entire leaf so a changed action type cannot inherit stale fields.
    if let (Some(base), Some(overlay)) = (base.as_table_mut(), overlay.as_table_mut())
        && overlay.contains_key("center")
    {
        base.remove("center");
        if overlay.get("center").and_then(Value::as_bool) == Some(false) {
            overlay.remove("center");
        }
    }
    if let (Some(base), Some(overlay)) = (base.as_table_mut(), overlay.as_table_mut())
        && overlay.get("fileSelection").and_then(Value::as_bool) == Some(false)
    {
        base.remove("fileSelection");
        overlay.remove("fileSelection");
    }
    merge_with_theme(base, overlay);
}

fn merge_with_theme(base: &mut Value, mut overlay: Value) {
    if let (Some(base), Some(overlay)) = (base.as_table_mut(), overlay.as_table_mut())
        && let Some(Value::Table(theme)) = overlay.get("theme")
    {
        let base_theme = base
            .entry("theme")
            .or_insert_with(|| Value::Table(toml::Table::new()));
        if let Some(base_theme) = base_theme.as_table_mut() {
            for (field, value) in theme {
                if matches!(field.as_str(), "colors" | "gradients")
                    && let Some(values) = value.as_table()
                {
                    let section = base_theme
                        .entry(field)
                        .or_insert_with(|| Value::Table(toml::Table::new()));
                    if let Some(section) = section.as_table_mut() {
                        for (key, value) in values {
                            merge_theme_field(section, key, value, field == "gradients");
                        }
                        continue;
                    }
                }
                merge_theme_field(base_theme, field, value, false);
            }
            overlay.remove("theme");
        }
    }
    merge(base, overlay);
}

fn merge_theme_field(base: &mut toml::Table, field: &str, overlay: &Value, gradient: bool) {
    // Clear a setting from its managed file, letting the next scope supply it.
    if overlay.as_str() == Some("inherit") {
        base.remove(field);
        return;
    }
    if gradient && let Some(table) = overlay.as_table() {
        if table.get("replace").and_then(Value::as_bool) == Some(true) {
            let mut table = table.clone();
            table.remove("replace");
            base.insert(field.to_owned(), Value::Table(table));
            return;
        }
        // Existing overlays may tune individual fields of a managed gradient.
        // A solid fill replaces the gradient regardless of its previous shape.
        if table.get("type").and_then(Value::as_str) != Some("solid")
            && let Some(value) = base.get_mut(field)
        {
            merge(value, overlay.clone());
            return;
        }
    }
    base.insert(field.to_owned(), overlay.clone());
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("swirl-menu-store-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(path.join("menus")).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn an_implicit_default_prefers_a_menu_that_can_open_without_files() {
        let root = Temp::new();
        let ordinary = "id = 'main'\nlabel = 'Main'\nitems = []\n";
        let contextual = "id = 'files'\nlabel = 'Files'\nitems = []\n[fileSelection]\nall = true\n";
        fs::write(root.0.join("menus/main.toml"), ordinary).unwrap();
        fs::write(root.0.join("menus/files.toml"), contextual).unwrap();

        assert_eq!(load(&root.0).unwrap().raw.default_menu, "main");
        fs::remove_file(root.0.join("menus/main.toml")).unwrap();
        assert_eq!(load(&root.0).unwrap().raw.default_menu, "files");
    }

    #[test]
    fn writable_files_sparsely_override_managed_settings_and_menus() {
        let root = Temp::new();
        fs::write(
            root.0.join("config.nix.toml"),
            "schemaVersion = 1\ndefaultMenu = 'main'\nmenuOrder = ['main']\n[interaction]\nstickyTapMs = 25\n",
        )
        .unwrap();
        fs::write(
            root.0.join("config.toml"),
            "[interaction]\ndeadZonePx = 20.0\n",
        )
        .unwrap();
        fs::write(
            root.0.join("menus/main.nix.toml"),
            "id = 'main'\nlabel = 'Managed'\n[[items]]\nid = 'terminal'\nlabel = 'Terminal'\n[items.action]\ntype = 'exec'\nargv = ['kitty']\n",
        )
        .unwrap();
        fs::write(root.0.join("menus/main.toml"), "label = 'Editable'\n").unwrap();

        let library = load(&root.0).unwrap();
        assert_eq!(
            library.raw.interaction.dead_zone_px.to_bits(),
            20.0_f64.to_bits()
        );
        assert_eq!(library.raw.interaction.sticky_tap_ms, 25);
        assert_eq!(library.raw.menus[0].label, "Editable");
        assert_eq!(library.raw.menus[0].items[0].label, "Terminal");
        assert_eq!(library.files.len(), 2);
        assert_eq!(library.managed_files.len(), 2);
    }

    #[test]
    fn partial_gradient_overlays_keep_omitted_managed_fields() {
        let root = Temp::new();
        fs::write(
            root.0.join("config.nix.toml"),
            r##"
[theme.gradients.item]
type = "linear"
from = "#112233"
to = "#223344"
angle = 90
space = "item"
origin = { inline = 0.25, block = 0.75 }
"##,
        )
        .unwrap();
        fs::write(
            root.0.join("config.toml"),
            r##"
[theme.gradients.item]
type = "linear"
from = "#334455"
to = "#445566"
"##,
        )
        .unwrap();
        assert_eq!(
            load(&root.0).unwrap().raw.theme.gradients.item,
            Some(crate::theme::RawGradient::Linear {
                from: "#334455".into(),
                to: "#445566".into(),
                angle: 90.0,
                space: crate::theme::GradientSpace::Item,
                origin: Some(crate::theme::GradientOrigin {
                    inline: 0.25,
                    block: 0.75,
                }),
            }),
        );
    }

    #[test]
    fn writable_tombstone_disables_a_managed_menu() {
        let root = Temp::new();
        fs::write(
            root.0.join("menus/main.nix.toml"),
            "id = 'main'\nlabel = 'Managed'\nitems = []\n",
        )
        .unwrap();
        fs::write(root.0.join("menus/main.toml"), "disabled = true\n").unwrap();
        let library = load(&root.0).unwrap();
        assert!(library.raw.menus.is_empty());
        assert!(
            library
                .managed_menu_paths
                .contains(&root.0.join("menus/main.toml"))
        );
    }
}
