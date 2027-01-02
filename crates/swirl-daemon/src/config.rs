//! Versioned user configuration and immutable runtime menu snapshots.
//!
//! Configuration is parsed strictly: schema-v1 typos are rejected rather than
//! silently ignored. Successful parsing produces a fully validated value that
//! can be wrapped in an [`Arc`] and swapped atomically by the daemon. Each menu
//! lookup returns an immutable snapshot containing both the menu and the exact
//! interaction tuning that must remain in effect for the whole gesture.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::ffi::OsStr;
#[cfg(test)]
use std::fs;
#[cfg(test)]
use std::io::{self, Read};
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use swirl_control::is_valid_menu_id;
use swirl_core::geometry::GeometryConfig;
use swirl_core::menu::{Action, Menu, MenuItem, ValidationError};
use thiserror::Error;
use unicode_segmentation::UnicodeSegmentation;

use crate::file_menus::{FileMenu, FileMenus, FileRule};

pub use crate::file_menus::{FileKind, RawFileSelection};

/// A configuration inspected without running activation callbacks or menu factories.
#[derive(Clone, Debug)]
pub struct EditorConfig {
    pub raw: RawConfig,
    pub dynamic_menus: std::collections::HashSet<String>,
}

impl EditorConfig {
    /// Validates an editor draft using the daemon's configuration rules.
    ///
    /// # Errors
    /// Returns the first invalid configuration field or menu structure.
    pub fn validate(&self) -> Result<ValidatedConfig, ConfigError> {
        validate_raw_config_with_dynamic_menus(self.raw.clone(), &self.dynamic_menus)
    }
}

/// The only configuration schema understood by this build.
pub const CURRENT_SCHEMA_VERSION: u32 = 1;

/// Path below `XDG_CONFIG_HOME` containing the user configuration.
pub const CONFIG_RELATIVE_PATH: &str = "ing.ovenl.swirl/config.toml";

/// Maximum configuration file size accepted by [`load`].
pub const MAX_CONFIG_BYTES: usize = 1024 * 1024;

pub(crate) const MAX_LABEL_BYTES: usize = 256;
pub(crate) const MAX_LABEL_GRAPHEMES: usize = 64;

const DEFAULT_DEAD_ZONE_PX: f64 = 26.0;
const DEFAULT_SELECTION_RADIUS_PX: f64 = 58.0;
const DEFAULT_SUBMENU_RADIUS_PX: f64 = 86.0;
const DEFAULT_HYSTERESIS_DEGREES: f64 = 5.0;
const DEFAULT_STICKY_TAP_MS: u32 = 0;
pub(crate) const MAX_STICKY_TAP_MS: u32 = 2_000;
pub(crate) const RING_INNER_RADIUS_PX: f64 = 38.0;

/// Validated interaction values shared by all menus in one configuration.
///
/// Marking interaction uses `submenu_radius_px` as the minimum stroke length
/// before a pause or turn can open a branch. `selection_radius_px` remains reserved for configurable visual
/// placement; sector tracking uses [`Self::geometry`] at every ring depth.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InteractionConfig {
    /// Values currently consumed by the pure sector hit test.
    pub geometry: GeometryConfig,
    /// Reserved item-center radius, in logical pixels.
    pub selection_radius_px: f64,
    /// Minimum marking-stroke length, in logical pixels.
    pub submenu_radius_px: f64,
    /// Maximum portal press duration that latches the menu open; zero disables sticky taps.
    pub sticky_tap_ms: u32,
}

impl Default for InteractionConfig {
    fn default() -> Self {
        Self {
            geometry: GeometryConfig {
                dead_zone_px: DEFAULT_DEAD_ZONE_PX,
                rotation_radians: 0.0,
                hysteresis_degrees: DEFAULT_HYSTERESIS_DEGREES,
            },
            selection_radius_px: DEFAULT_SELECTION_RADIUS_PX,
            submenu_radius_px: DEFAULT_SUBMENU_RADIUS_PX,
            sticky_tap_ms: DEFAULT_STICKY_TAP_MS,
        }
    }
}

pub(crate) use crate::theme::RawTheme;

/// One menu together with the interaction values captured for its gesture.
#[derive(Clone, Debug, PartialEq)]
pub struct MenuSnapshot {
    /// Fully validated platform-independent menu tree.
    pub menu: Menu,
    /// Human-readable label for the menu root.
    pub label: String,
    /// Immutable interaction values used for the lifetime of the gesture.
    pub interaction: InteractionConfig,
    /// Per-menu input and positioning modes.
    pub behavior: MenuBehavior,
    /// Immutable appearance retained for this invocation.
    pub theme: Arc<crate::theme::Theme>,
}

impl MenuSnapshot {
    /// Radius of the center button in logical pixels.
    #[must_use]
    pub fn center_radius(&self) -> f32 {
        self.theme.center_radius
    }

    pub(crate) fn center_hit(
        &self,
        nav: &swirl_core::navigation::Navigation,
        point: swirl_core::geometry::Point,
    ) -> Option<&MenuItem> {
        let origin = nav.origin();
        let distance = (point.x - origin.x).hypot(point.y - origin.y);
        let center = self.menu.center_at(nav.path())?;
        // All theme center radii fit inside the navigation dead zone (at least 66px).
        (distance < f64::from(self.center_radius())).then_some(center)
    }
}

/// Opt-in behavior of one menu, retained for the entire invocation.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
pub struct MenuBehavior {
    /// Open at the focused output's center instead of the pointer.
    pub centered: bool,
    /// Keep all rings at their initial center.
    pub anchored: bool,
    /// Navigate and activate leaves by dwelling without a held button.
    pub hover: bool,
    /// Require explicit confirmation instead of shortcut release or hover dwell.
    pub click_required: bool,
    /// Confirm the selected leaf when the opening shortcut is released.
    pub release_to_activate: bool,
}

/// A complete, immutable schema-v1 configuration ready for runtime use.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedConfig {
    default_menu_id: String,
    default_menu: Arc<MenuSnapshot>,
    interaction: InteractionConfig,
    pub(crate) global_theme: Arc<crate::theme::Theme>,
    menus: BTreeMap<String, Arc<MenuSnapshot>>,
    pub(crate) conditions: Vec<(String, crate::conditions::Conditions)>,
    file_rules: BTreeMap<String, FileRule>,
}

impl ValidatedConfig {
    /// Parses and fully validates schema-v1 TOML.
    ///
    /// # Errors
    ///
    /// Returns a syntax/deserialization error, a schema error, or the first
    /// deterministic semantic error. The caller should replace its current
    /// `Arc<ValidatedConfig>` only after this function succeeds.
    pub fn parse(source: &str) -> Result<Self, ConfigError> {
        let raw: RawConfig = toml::from_str(source).map_err(|_| {
            // Deserialization messages can embed invalid scalar values even
            // after their source buffer is removed. Discard the decoder error
            // before startup stderr or reload logs can expose action or icon data.
            ConfigError::Toml
        })?;
        validate_raw_config(raw)
    }

    /// Returns the stable ID selected by portal activation and callers that do
    /// not name a menu explicitly.
    #[must_use]
    pub fn default_menu_id(&self) -> &str {
        &self.default_menu_id
    }

    /// Returns the validated interaction values for this configuration.
    #[must_use]
    pub const fn interaction(&self) -> InteractionConfig {
        self.interaction
    }

    /// Looks up a menu snapshot by stable ID.
    ///
    /// Cloning the returned [`Arc`] is intentional: an active gesture can keep
    /// using this exact snapshot after a hot reload replaces the configuration.
    #[must_use]
    pub fn menu(&self, id: &str) -> Option<Arc<MenuSnapshot>> {
        self.menus.get(id).cloned()
    }

    /// Routes an ordered list of local files to the configured file menus.
    #[must_use]
    pub(crate) fn file_menus(&self, paths: &[PathBuf]) -> Option<FileMenus> {
        crate::file_menus::resolve(&self.file_rules, &self.menus, paths)
    }

    /// Matches the full selection against a named file menu.
    pub(crate) fn file_menu(&self, id: &str, paths: &[PathBuf]) -> Option<FileMenu> {
        let rule = self.file_rules.get(id)?;
        crate::file_menus::resolve_named(rule, &self.menus[id], paths)
    }

    pub(crate) fn has_file_menu(&self, id: &str) -> bool {
        self.file_rules.contains_key(id)
    }

    pub(crate) fn has_file_menus(&self) -> bool {
        !self.file_rules.is_empty()
    }

    /// For the editor's global appearance preview, show the menu with global settings.
    #[must_use]
    pub fn preview_global_appearance(&self, id: &str) -> Option<Arc<MenuSnapshot>> {
        use swirl_core::layout::ItemLayout;

        fn repair_angles(items: &mut [MenuItem]) {
            let mut positions = Vec::new();
            for item in items {
                let angle = match item {
                    MenuItem::Branch {
                        children, angle, ..
                    } => {
                        repair_angles(children);
                        angle
                    }
                    MenuItem::Leaf { angle, .. } => angle,
                };
                if let Some(position) = *angle {
                    if positions.contains(&position) {
                        *angle = None;
                    } else {
                        positions.push(position);
                    }
                }
            }
        }

        let mut snapshot = self.menu(id)?;
        if !Arc::ptr_eq(&snapshot.theme, &self.global_theme) {
            let snapshot = Arc::make_mut(&mut snapshot);
            snapshot.theme = Arc::clone(&self.global_theme);
            let layout = self.global_theme.item_layout();
            if snapshot.menu.layout == ItemLayout::Equal && layout == ItemLayout::Directional {
                // Equal layouts accept coincident angle preferences. Use
                // automatic placement for repeats in this directional preview.
                repair_angles(&mut snapshot.menu.items);
            }
            snapshot.menu.layout = layout;
        }
        Some(snapshot)
    }

    pub(crate) fn condition_needs_window(&self, requested: &str) -> bool {
        self.conditions.iter().any(|(id, c)| {
            (requested == self.default_menu_id || requested == id) && c.needs_window()
        })
    }

    pub(crate) fn resolve_menu<'a>(
        &'a self,
        requested: &'a str,
        window: Option<&crate::hyprland::ActiveWindow>,
        pointer: &crate::hyprland::PointerSnapshot,
    ) -> Option<&'a str> {
        if requested == self.default_menu_id
            && let Some((id, _)) = self
                .conditions
                .iter()
                .find(|(_, c)| c.matches(window, pointer))
        {
            return Some(id);
        }
        if self
            .conditions
            .iter()
            .any(|(id, c)| id == requested && !c.matches(window, pointer))
        {
            return None;
        }
        (self.menus.contains_key(requested) && !self.has_file_menu(requested)).then_some(requested)
    }

    /// Returns the configured default menu snapshot.
    ///
    /// This is infallible because construction rejects a missing default menu.
    #[must_use]
    pub fn default_menu(&self) -> Arc<MenuSnapshot> {
        Arc::clone(&self.default_menu)
    }

    /// Returns stable menu IDs in deterministic lexical order.
    #[must_use]
    pub fn menu_ids(&self) -> impl ExactSizeIterator<Item = &str> {
        self.menus.keys().map(String::as_str)
    }
}

pub(crate) fn validate_raw_config(raw: RawConfig) -> Result<ValidatedConfig, ConfigError> {
    validate_raw_config_with_dynamic_menus(raw, &std::collections::HashSet::new())
}

pub(crate) fn validate_raw_config_with_dynamic_menus(
    raw: RawConfig,
    dynamic_menus: &std::collections::HashSet<String>,
) -> Result<ValidatedConfig, ConfigError> {
    if raw.schema_version != CURRENT_SCHEMA_VERSION {
        return Err(ConfigError::UnsupportedSchemaVersion {
            found: raw.schema_version,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }

    validate_stable_id(&raw.default_menu, "defaultMenu".to_owned())?;
    let global_theme = Arc::new(
        raw.theme
            .resolve()
            .map_err(|field| ConfigError::InvalidTheme { field })?,
    );
    let interaction = convert_interaction(raw.interaction)?;
    if raw.menus.is_empty() {
        return Err(ConfigError::NoMenus);
    }

    let mut stable_ids = HashMap::<String, String>::new();
    let mut menus = BTreeMap::new();
    let mut conditions = Vec::new();
    let mut file_rules = BTreeMap::new();
    for raw_menu in raw.menus {
        let menu_id = raw_menu.id.clone();
        if let Some(rule) = &raw_menu.file_selection {
            let rule =
                FileRule::try_from(rule).map_err(|()| ConfigError::InvalidFileSelection {
                    menu_id: menu_id.clone(),
                })?;
            validate_file_menu_items(&raw_menu.items, &menu_id)?;
            file_rules.insert(menu_id.clone(), rule);
        }
        if let Some(condition) = &raw_menu.when {
            if !condition.valid() {
                return Err(ConfigError::InvalidConditions);
            }
            if raw_menu.file_selection.is_none() {
                conditions.push((menu_id.clone(), condition.clone()));
            }
        }
        validate_label(&raw_menu.label, format!("menu {menu_id:?}"))?;
        validate_raw_item_labels(&raw_menu.items, &menu_id)?;
        let menu_label = raw_menu.label.clone();
        let behavior = raw_menu.behavior;
        let theme = if raw_menu.theme.is_empty() {
            Arc::clone(&global_theme)
        } else {
            Arc::new(
                raw_menu
                    .theme
                    .with_fallback(&raw.theme)
                    .resolve()
                    .map_err(|field| ConfigError::InvalidMenuTheme {
                        menu_id: menu_id.clone(),
                        field,
                    })?,
            )
        };
        let mut menu = convert_menu(raw_menu)?;
        menu.layout = theme.item_layout();
        validate_menu_stable_ids(&menu)?;
        if dynamic_menus.contains(&menu_id) && menu.items.is_empty() {
            // Open-time Lua factories intentionally have no item tree until
            // the worker evaluates them for one invocation. All menu-level
            // metadata and IDs are still validated at publication time.
        } else {
            menu.validate().map_err(|source| ConfigError::InvalidMenu {
                menu_id: menu_id.clone(),
                source,
            })?;
        }

        if !menu.items.is_empty() {
            validate_hysteresis_for_menu(interaction.geometry.hysteresis_degrees, &menu)?;
        }
        collect_stable_ids(&menu, &mut stable_ids)?;

        let snapshot = Arc::new(MenuSnapshot {
            menu,
            label: menu_label,
            interaction,
            behavior,
            theme,
        });
        let previous = menus.insert(menu_id.clone(), snapshot);
        debug_assert!(previous.is_none(), "duplicate IDs are rejected above");
    }

    let default_menu =
        menus
            .get(&raw.default_menu)
            .cloned()
            .ok_or_else(|| ConfigError::MissingDefaultMenu {
                id: raw.default_menu.clone(),
            })?;

    Ok(ValidatedConfig {
        conditions,
        default_menu_id: raw.default_menu,
        default_menu,
        interaction,
        global_theme,
        menus,
        file_rules,
    })
}

/// Reads and validates a configuration file.
///
/// # Errors
///
/// Returns [`ConfigLoadError::Read`] when the file cannot be read,
/// [`ConfigLoadError::TooLarge`] when it exceeds [`MAX_CONFIG_BYTES`], or
/// [`ConfigLoadError::Invalid`] when its contents are not a valid schema-v1
/// configuration.
#[cfg(test)]
pub fn load(path: &Path) -> Result<Arc<ValidatedConfig>, ConfigLoadError> {
    let file = fs::File::open(path).map_err(|source| ConfigLoadError::Read {
        path: path.to_owned(),
        source,
    })?;
    let mut bytes = Vec::new();
    let bounded_read_bytes = u64::try_from(MAX_CONFIG_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    file.take(bounded_read_bytes)
        .read_to_end(&mut bytes)
        .map_err(|source| ConfigLoadError::Read {
            path: path.to_owned(),
            source,
        })?;
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(ConfigLoadError::TooLarge {
            path: path.to_owned(),
            limit: MAX_CONFIG_BYTES,
        });
    }
    let source = String::from_utf8(bytes).map_err(|source| ConfigLoadError::Read {
        path: path.to_owned(),
        source: io::Error::new(io::ErrorKind::InvalidData, source),
    })?;
    let config = ValidatedConfig::parse(&source).map_err(ConfigLoadError::Invalid)?;
    Ok(Arc::new(config))
}

/// Resolves the standard user configuration path from the process environment.
///
/// # Errors
///
/// Returns [`ConfigPathError`] when the selected base directory is absent,
/// empty, or relative.
pub fn config_path() -> Result<PathBuf, ConfigPathError> {
    #[cfg(windows)]
    {
        let value = env::var_os("APPDATA").ok_or(ConfigPathError::MissingAppData)?;
        Ok(
            validate_absolute_directory(&value, ConfigDirectory::AppData)?
                .join(CONFIG_RELATIVE_PATH),
        )
    }
    #[cfg(unix)]
    config_path_from(
        env::var_os("XDG_CONFIG_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

/// Create a usable starter menu on first launch without replacing existing files.
///
/// # Errors
/// Returns a diagnostic when the per-user directory or starter file is unavailable.
#[cfg(windows)]
pub fn seed_windows_library() -> Result<(), String> {
    let path = config_path().map_err(|e| e.to_string())?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    seed_at(
        path.parent().ok_or("Missing configuration directory")?,
        &exe,
    )
}

#[cfg(windows)]
fn seed_at(root: &std::path::Path, exe: &std::path::Path) -> Result<(), String> {
    use std::fmt::Write as _;
    use std::io::Write;
    let path = root.join("config.toml");
    let menus = root.join("menus");
    std::fs::create_dir_all(&menus).map_err(|e| e.to_string())?;
    if path.exists()
        || root.join("config.nix.toml").exists()
        || std::fs::read_dir(&menus)
            .map_err(|e| e.to_string())?
            .any(|e| {
                e.map_or(true, |entry| {
                    entry
                        .path()
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
                })
            })
    {
        return Ok(());
    }
    let system = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or("Missing Windows directory")?;
    let editor = exe.with_file_name("swirl-editor.exe");
    let mut text = String::from("id = \"main\"\nlabel = \"Main\"\n");
    for (name, label, key, icon, exe) in [
        (
            "explorer",
            "Files",
            "f",
            "folder-open",
            system.join("explorer.exe"),
        ),
        (
            "notepad",
            "Notepad",
            "n",
            "notebook",
            system.join(r"System32\notepad.exe"),
        ),
        (
            "calculator",
            "Calculator",
            "c",
            "calculator",
            system.join(r"System32\calc.exe"),
        ),
        ("editor", "Edit menus", "e", "settings", editor),
    ] {
        let executable = toml::Value::String(exe.to_string_lossy().into_owned());
        writeln!(&mut text,"\n[[items]]\nid = \"{name}\"\nlabel = \"{label}\"\nshortcut = \"{key}\"\nicon = \"lucide:{icon}\"\n[items.action]\ntype = \"exec\"\nargv = [{executable}]").expect("write to string");
    }
    let temp = menus.join(format!(".starter-{}", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create_new(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        match std::fs::hard_link(&temp, menus.join("main.toml")) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            result => result,
        }
    })();
    let _ = std::fs::remove_file(temp);
    result.map_err(|e| e.to_string())
}

/// Pure form of [`config_path`] used by tests and callers with an explicit
/// environment.
///
/// # Errors
///
/// Returns [`ConfigPathError`] when `XDG_CONFIG_HOME`, when supplied, is empty
/// or relative, or when the fallback `HOME` directory is absent, empty, or
/// relative.
pub fn config_path_from(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, ConfigPathError> {
    if let Some(value) = xdg_config_home {
        let base = validate_absolute_directory(value, ConfigDirectory::XdgConfigHome)?;
        return Ok(base.join(CONFIG_RELATIVE_PATH));
    }

    let value = home.ok_or(ConfigPathError::MissingHome)?;
    let base = validate_absolute_directory(value, ConfigDirectory::Home)?;
    Ok(base.join(".config").join(CONFIG_RELATIVE_PATH))
}

fn validate_absolute_directory(
    value: &OsStr,
    directory: ConfigDirectory,
) -> Result<PathBuf, ConfigPathError> {
    if value.is_empty() {
        return Err(ConfigPathError::EmptyDirectory { directory });
    }
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err(ConfigPathError::RelativeDirectory { directory });
    }
    Ok(path)
}

fn convert_menu(mut raw: RawMenu) -> Result<Menu, ConfigError> {
    let mut menu = Menu::new(raw.id.clone(), Vec::new());
    let file = raw.file_selection.is_some();
    collect_centers(
        &mut menu,
        &raw.id,
        raw.center.take(),
        &mut raw.items,
        file,
        &mut Vec::new(),
    )?;
    let items = raw
        .items
        .into_iter()
        .enumerate()
        .map(|(index, item)| convert_item(item, &raw.id, &[index]))
        .collect::<Result<Vec<_>, _>>()?;
    menu.items = items;
    Ok(menu)
}

fn collect_centers(
    menu: &mut Menu,
    owner: &str,
    center: Option<Box<RawItem>>,
    items: &mut [RawItem],
    file: bool,
    path: &mut Vec<usize>,
) -> Result<(), ConfigError> {
    if let Some(center) = center {
        if center.action.is_none()
            || center.children.is_some()
            || center.center.is_some()
            || center.angle.is_some()
            || center.shortcut.is_some()
        {
            return Err(ConfigError::InvalidCenter {
                item_id: owner.to_owned(),
            });
        }
        validate_label(
            &center.label,
            format!("item {:?} in menu {:?}", center.id, menu.id),
        )?;
        if file {
            validate_file_menu_items(std::slice::from_ref(center.as_ref()), &menu.id)?;
        }
        let leaf = convert_item(*center, &menu.id, path)?;
        menu.centers.insert(owner.to_owned(), leaf);
    }
    for (index, item) in items.iter_mut().enumerate() {
        if let Some(children) = &mut item.children {
            path.push(index);
            collect_centers(menu, &item.id, item.center.take(), children, file, path)?;
            path.pop();
        } else if item.center.is_some() {
            return Err(ConfigError::InvalidCenter {
                item_id: item.id.clone(),
            });
        }
    }
    Ok(())
}

fn convert_item(raw: RawItem, menu_id: &str, item_path: &[usize]) -> Result<MenuItem, ConfigError> {
    let RawItem {
        center: _,
        id,
        label,
        icon,
        angle,
        shortcut,
        action,
        children,
    } = raw;

    let shortcut = shortcut
        .as_deref()
        .and_then(swirl_core::menu::ItemShortcut::parse);
    let angle = angle
        .map(|value| {
            swirl_core::menu::ItemAngle::new(value).ok_or_else(|| ConfigError::InvalidAngle {
                item_id: id.clone(),
            })
        })
        .transpose()?;
    let item = match (action, children) {
        (Some(_), Some(_)) => Err(ConfigError::ActionChildrenConflict { item_id: id }),
        (None, None) => Err(ConfigError::MissingActionOrChildren { item_id: id }),
        (Some(raw_action), None) => {
            let action = raw_action
                .into_action()
                .map_err(|source| ConfigError::ItemAction {
                    item_id: id.clone(),
                    menu_id: menu_id.to_owned(),
                    item_path: item_path.to_vec(),
                    source: Box::new(source),
                })?;
            Ok(match icon {
                Some(icon) => MenuItem::leaf_with_icon(id, label, icon, action),
                None => MenuItem::leaf(id, label, action),
            })
        }
        (None, Some(children)) => {
            let children = children
                .into_iter()
                .enumerate()
                .map(|(index, item)| {
                    let mut path = item_path.to_vec();
                    path.push(index);
                    convert_item(item, menu_id, &path)
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(match icon {
                Some(icon) => MenuItem::branch_with_icon(id, label, icon, children),
                None => MenuItem::branch(id, label, children),
            })
        }
    }?;
    Ok(item.with_angle(angle).with_shortcut(shortcut))
}

fn validate_raw_item_labels(items: &[RawItem], menu_id: &str) -> Result<(), ConfigError> {
    let mut shortcuts = std::collections::HashSet::new();
    for item in items {
        if let Some(key) = &item.shortcut {
            let parsed = swirl_core::menu::ItemShortcut::parse(key).ok_or_else(|| {
                ConfigError::InvalidShortcut {
                    item_id: item.id.clone(),
                    key: key.clone(),
                }
            })?;
            if !shortcuts.insert(parsed) {
                return Err(ConfigError::DuplicateShortcut {
                    item_id: item.id.clone(),
                    key: key.clone(),
                });
            }
        }
    }

    for item in items {
        validate_label(
            &item.label,
            format!("item {:?} in menu {menu_id:?}", item.id),
        )?;
        if let Some(children) = &item.children {
            validate_raw_item_labels(children, menu_id)?;
        }
    }
    Ok(())
}

fn validate_file_menu_items(items: &[RawItem], menu_id: &str) -> Result<(), ConfigError> {
    for item in items {
        if item
            .action
            .as_ref()
            .is_some_and(|action| !matches!(action, RawAction::Exec { .. }))
        {
            return Err(ConfigError::InvalidFileMenuAction {
                menu_id: menu_id.to_owned(),
                item_id: item.id.clone(),
            });
        }
        if let Some(children) = &item.children {
            validate_file_menu_items(children, menu_id)?;
        }
    }
    Ok(())
}

fn validate_label(label: &str, location: String) -> Result<(), ConfigError> {
    if label.trim().is_empty() {
        return Err(ConfigError::BlankLabel { location });
    }
    if label.trim() != label {
        return Err(ConfigError::LabelHasSurroundingWhitespace { location });
    }
    if label.chars().any(char::is_control) {
        return Err(ConfigError::LabelContainsControl { location });
    }
    let byte_count = label.len();
    let grapheme_count = label.graphemes(true).count();
    if byte_count > MAX_LABEL_BYTES || grapheme_count > MAX_LABEL_GRAPHEMES {
        return Err(ConfigError::LabelTooLong {
            location,
            byte_count,
            grapheme_count,
            maximum_bytes: MAX_LABEL_BYTES,
            maximum_graphemes: MAX_LABEL_GRAPHEMES,
        });
    }
    Ok(())
}

fn validate_menu_stable_ids(menu: &Menu) -> Result<(), ConfigError> {
    validate_stable_id(&menu.id, format!("menu {:?}", menu.id))?;
    for item in menu.items.iter().chain(menu.centers.values()) {
        validate_item_stable_ids(&menu.id, item)?;
    }
    Ok(())
}

fn validate_item_stable_ids(menu_id: &str, item: &MenuItem) -> Result<(), ConfigError> {
    validate_stable_id(
        item.id(),
        format!("item {:?} in menu {menu_id:?}", item.id()),
    )?;
    if let Some(children) = item.children() {
        for child in children {
            validate_item_stable_ids(menu_id, child)?;
        }
    }
    Ok(())
}

fn validate_stable_id(id: &str, location: String) -> Result<(), ConfigError> {
    if !is_valid_menu_id(id) {
        return Err(ConfigError::InvalidStableId {
            id: id.to_owned(),
            location,
        });
    }
    Ok(())
}

fn validate_hysteresis_for_ring(
    hysteresis_degrees: f64,
    child_count: usize,
    ring_id: &str,
) -> Result<(), ConfigError> {
    if child_count == 0 {
        return Ok(());
    }
    let child_count_u32 = u32::try_from(child_count).expect("validated ring size fits in u32");
    let maximum_exclusive_degrees = 180.0 / f64::from(child_count_u32);
    if hysteresis_degrees >= maximum_exclusive_degrees {
        return Err(ConfigError::HysteresisTooLarge {
            ring_id: ring_id.to_owned(),
            hysteresis_degrees,
            maximum_exclusive_degrees,
        });
    }
    Ok(())
}

fn validate_hysteresis_for_menu(hysteresis_degrees: f64, menu: &Menu) -> Result<(), ConfigError> {
    validate_hysteresis_for_ring(hysteresis_degrees, menu.items.len(), &menu.id)?;
    for item in &menu.items {
        validate_hysteresis_for_item(hysteresis_degrees, item)?;
    }
    Ok(())
}

fn validate_hysteresis_for_item(
    hysteresis_degrees: f64,
    item: &MenuItem,
) -> Result<(), ConfigError> {
    if let MenuItem::Branch { id, children, .. } = item {
        validate_hysteresis_for_ring(hysteresis_degrees, children.len(), id)?;
        for child in children {
            validate_hysteresis_for_item(hysteresis_degrees, child)?;
        }
    }
    Ok(())
}

fn collect_stable_ids(
    menu: &Menu,
    stable_ids: &mut HashMap<String, String>,
) -> Result<(), ConfigError> {
    record_stable_id(stable_ids, &menu.id, format!("menu {:?}", menu.id))?;
    for item in menu.items.iter().chain(menu.centers.values()) {
        record_item_stable_ids(stable_ids, &menu.id, item)?;
    }
    Ok(())
}

fn record_item_stable_ids(
    stable_ids: &mut HashMap<String, String>,
    menu_id: &str,
    item: &MenuItem,
) -> Result<(), ConfigError> {
    record_stable_id(
        stable_ids,
        item.id(),
        format!("item {:?} in menu {menu_id:?}", item.id()),
    )?;
    if let Some(children) = item.children() {
        for child in children {
            record_item_stable_ids(stable_ids, menu_id, child)?;
        }
    }
    Ok(())
}

fn record_stable_id(
    stable_ids: &mut HashMap<String, String>,
    id: &str,
    location: String,
) -> Result<(), ConfigError> {
    if let Some(first_location) = stable_ids.insert(id.to_owned(), location.clone()) {
        return Err(ConfigError::DuplicateStableId {
            id: id.to_owned(),
            first_location,
            duplicate_location: location,
        });
    }
    Ok(())
}

fn convert_interaction(raw: RawInteraction) -> Result<InteractionConfig, ConfigError> {
    validate_non_negative_finite("deadZonePx", raw.dead_zone_px)?;
    validate_non_negative_finite("selectionRadiusPx", raw.selection_radius_px)?;
    validate_non_negative_finite("submenuRadiusPx", raw.submenu_radius_px)?;
    validate_non_negative_finite("hysteresisDegrees", raw.hysteresis_degrees)?;

    if raw.dead_zone_px >= RING_INNER_RADIUS_PX {
        return Err(ConfigError::DeadZoneObscuresRing {
            value: raw.dead_zone_px,
            maximum_exclusive: RING_INNER_RADIUS_PX,
        });
    }

    if raw.selection_radius_px <= raw.dead_zone_px {
        return Err(ConfigError::InvalidInteractionOrder {
            inner_field: "deadZonePx",
            inner_value: raw.dead_zone_px,
            outer_field: "selectionRadiusPx",
            outer_value: raw.selection_radius_px,
        });
    }
    if raw.submenu_radius_px <= raw.selection_radius_px {
        return Err(ConfigError::InvalidInteractionOrder {
            inner_field: "selectionRadiusPx",
            inner_value: raw.selection_radius_px,
            outer_field: "submenuRadiusPx",
            outer_value: raw.submenu_radius_px,
        });
    }
    if raw.sticky_tap_ms > MAX_STICKY_TAP_MS {
        return Err(ConfigError::StickyTapTooLong {
            value: raw.sticky_tap_ms,
            maximum: MAX_STICKY_TAP_MS,
        });
    }

    Ok(InteractionConfig {
        geometry: GeometryConfig {
            dead_zone_px: raw.dead_zone_px,
            rotation_radians: 0.0,
            hysteresis_degrees: raw.hysteresis_degrees,
        },
        selection_radius_px: raw.selection_radius_px,
        submenu_radius_px: raw.submenu_radius_px,
        sticky_tap_ms: raw.sticky_tap_ms,
    })
}

fn validate_non_negative_finite(field: &'static str, value: f64) -> Result<(), ConfigError> {
    if !value.is_finite() {
        return Err(ConfigError::NonFiniteInteraction { field });
    }
    if value < 0.0 {
        return Err(ConfigError::NegativeInteraction { field, value });
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RawConfig {
    pub schema_version: u32,
    pub default_menu: String,
    #[serde(default)]
    pub theme: RawTheme,
    #[serde(default)]
    pub interaction: RawInteraction,
    pub menus: Vec<RawMenu>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RawMenu {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub center: Option<Box<RawItem>>,
    #[serde(default)]
    pub when: Option<crate::conditions::Conditions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_selection: Option<RawFileSelection>,
    #[serde(default)]
    pub behavior: MenuBehavior,
    #[serde(default, skip_serializing_if = "RawTheme::is_empty")]
    pub theme: RawTheme,
    pub id: String,
    pub label: String,
    pub items: Vec<RawItem>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RawItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub center: Option<Box<RawItem>>,
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub angle: Option<f64>,
    #[serde(default)]
    pub shortcut: Option<String>,
    #[serde(default)]
    pub action: Option<RawAction>,
    #[serde(default)]
    pub children: Option<Vec<RawItem>>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum RawAction {
    Hotkey {
        keys: String,
    },
    Macro {
        steps: Vec<RawInputStep>,
    },
    Paste {
        text: String,
        #[serde(default = "default_paste_keys")]
        keys: String,
    },
    Exec {
        argv: Vec<String>,
    },
    DesktopEntry {
        id: String,
    },
    Open {
        target: String,
    },
    #[serde(skip)]
    Callback {
        handler_id: swirl_core::menu::HandlerId,
    },
}

fn default_paste_keys() -> String {
    "Ctrl+v".into()
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum RawInputStep {
    Hotkey {
        keys: String,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    Delay {
        ms: u32,
    },
    Paste {
        text: String,
        #[serde(default = "default_paste_keys")]
        keys: String,
    },
}

impl RawInputStep {
    pub(crate) fn into_step(self) -> swirl_core::input::InputStep {
        use swirl_core::input::InputStep;
        match self {
            Self::Hotkey { keys } => InputStep::Hotkey(keys),
            Self::KeyDown { key } => InputStep::KeyDown(key),
            Self::KeyUp { key } => InputStep::KeyUp(key),
            Self::Delay { ms } => InputStep::Delay(ms),
            Self::Paste { text, keys } => InputStep::Paste { text, keys },
        }
    }
}

impl RawAction {
    pub(crate) fn into_action(self) -> Result<Action, ConfigError> {
        use swirl_core::input::{InputSequence, InputStep};
        let steps = match self {
            Self::Exec { argv } => return Ok(Action::exec(argv)),
            Self::DesktopEntry { id } => return Ok(Action::desktop_entry(id)),
            Self::Open { target } => return Ok(Action::open(target)),
            Self::Callback { handler_id } => return Ok(Action::callback(handler_id)),
            Self::Hotkey { keys } => vec![InputStep::Hotkey(keys)],
            Self::Paste { text, keys } => vec![InputStep::Paste { text, keys }],
            Self::Macro { steps } => steps.into_iter().map(RawInputStep::into_step).collect(),
        };
        let sequence =
            InputSequence::new(steps).map_err(|reason| ConfigError::InvalidInput { reason })?;
        crate::input_actions::validate(&sequence).map_err(|_| ConfigError::InvalidInput {
            reason: "unknown_input_key",
        })?;
        Ok(Action::Input { sequence })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct RawInteraction {
    pub dead_zone_px: f64,
    pub selection_radius_px: f64,
    pub submenu_radius_px: f64,
    pub hysteresis_degrees: f64,
    pub sticky_tap_ms: u32,
}

impl Default for RawInteraction {
    fn default() -> Self {
        Self {
            dead_zone_px: DEFAULT_DEAD_ZONE_PX,
            selection_radius_px: DEFAULT_SELECTION_RADIUS_PX,
            submenu_radius_px: DEFAULT_SUBMENU_RADIUS_PX,
            hysteresis_degrees: DEFAULT_HYSTERESIS_DEGREES,
            sticky_tap_ms: DEFAULT_STICKY_TAP_MS,
        }
    }
}

/// A syntax, schema, or semantic configuration error.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// An action failed validation at this item.
    #[error("item {item_id:?}: {source}")]
    ItemAction {
        item_id: String,
        menu_id: String,
        item_path: Vec<usize>,
        source: Box<ConfigError>,
    },
    /// Invalid or unbalanced input action.
    #[error("invalid input action: {reason}")]
    InvalidInput { reason: &'static str },
    /// An open-time condition is empty or has invalid bounds.
    #[error("invalid menu conditions")]
    InvalidConditions,
    /// A file rule must choose either all files or an exact set of kinds.
    #[error(
        "menu {menu_id:?}: fileSelection requires all = true or a nonempty list of distinct kinds"
    )]
    InvalidFileSelection { menu_id: String },
    /// Center actions must be leaves owned by a menu or folder.
    #[error(
        "invalid center on {item_id:?}: use a leaf without angle or shortcut on a menu or folder"
    )]
    InvalidCenter { item_id: String },
    /// File context can be passed to command actions.
    #[error("item {item_id:?} in file menu {menu_id:?} must use an exec action")]
    InvalidFileMenuAction { menu_id: String, item_id: String },
    /// The key is unsupported or reserved for built-in navigation.
    #[error(
        "item {item_id:?}: invalid or reserved shortcut {key:?}; use a printable non-digit key or F1-F35"
    )]
    InvalidShortcut { item_id: String, key: String },
    /// Two items in one ring use the same activation key.
    #[error("item {item_id:?}: duplicate shortcut {key:?} in the same menu ring")]
    DuplicateShortcut { item_id: String, key: String },
    #[error("item {item_id:?}: angle must be a finite number in [0, 360)")]
    InvalidAngle { item_id: String },
    /// TOML syntax or typed deserialization failed.
    #[error("TOML configuration is invalid")]
    Toml,
    /// The file declares a schema this build cannot interpret.
    #[error("unsupported schema version {found}; this build supports version {supported}")]
    UnsupportedSchemaVersion { found: u32, supported: u32 },
    /// A visual theme value is outside its supported range.
    #[error("invalid theme field: {field}")]
    InvalidTheme { field: &'static str },
    /// A menu's visual overrides produce an invalid appearance.
    #[error("invalid theme field for menu {menu_id:?}: {field}")]
    InvalidMenuTheme {
        menu_id: String,
        field: &'static str,
    },
    /// No menu can be shown.
    #[error("configuration must contain at least one menu")]
    NoMenus,
    /// The default menu does not resolve to a configured menu.
    #[error("default menu {id:?} does not exist")]
    MissingDefaultMenu { id: String },
    /// A domain menu failed its structural, icon, or action validation.
    #[error("menu {menu_id:?} is invalid: {source}")]
    InvalidMenu {
        menu_id: String,
        #[source]
        source: ValidationError,
    },
    /// A stable ID appears in more than one menu tree.
    #[error("duplicate stable ID {id:?} at {duplicate_location}; first used at {first_location}")]
    DuplicateStableId {
        id: String,
        first_location: String,
        duplicate_location: String,
    },
    /// A stable ID cannot safely enter the control protocol or status text.
    #[error("invalid stable ID {id:?} at {location}")]
    InvalidStableId { id: String, location: String },
    /// A menu or item label has no visible content.
    #[error("label at {location} must not be blank")]
    BlankLabel { location: String },
    /// Leading or trailing whitespace makes radial placement ambiguous.
    #[error("label at {location} must not have leading or trailing whitespace")]
    LabelHasSurroundingWhitespace { location: String },
    /// A single-line label contains a control character.
    #[error("label at {location} must not contain control characters")]
    LabelContainsControl { location: String },
    /// A label exceeds the shaping and cache allocation bounds.
    #[error(
        "label at {location} has {byte_count} bytes and {grapheme_count} graphemes; limits are {maximum_bytes} bytes and {maximum_graphemes} graphemes"
    )]
    LabelTooLong {
        location: String,
        byte_count: usize,
        grapheme_count: usize,
        maximum_bytes: usize,
        maximum_graphemes: usize,
    },
    /// A raw item tries to be both a branch and a leaf.
    #[error("item {item_id:?} cannot contain both an action and children")]
    ActionChildrenConflict { item_id: String },
    /// A raw item is neither a branch nor a leaf.
    #[error("item {item_id:?} must contain exactly one action or a children array")]
    MissingActionOrChildren { item_id: String },
    /// An interaction number is NaN or infinite.
    #[error("interaction.{field} must be finite")]
    NonFiniteInteraction { field: &'static str },
    /// An interaction number is negative.
    #[error("interaction.{field} must be non-negative, got {value}")]
    NegativeInteraction { field: &'static str, value: f64 },
    /// The neutral center would cover the renderer's selectable ring.
    #[error(
        "interaction.deadZonePx ({value}) must be less than the rendered ring's inner radius ({maximum_exclusive})"
    )]
    DeadZoneObscuresRing { value: f64, maximum_exclusive: f64 },
    /// The configured radii do not move strictly outward.
    #[error(
        "interaction.{outer_field} ({outer_value}) must be greater than interaction.{inner_field} ({inner_value})"
    )]
    InvalidInteractionOrder {
        inner_field: &'static str,
        inner_value: f64,
        outer_field: &'static str,
        outer_value: f64,
    },
    /// Sticky tap recognition is bounded to avoid surprising delayed releases.
    #[error("interaction.stickyTapMs ({value}) must not exceed {maximum} milliseconds")]
    StickyTapTooLong { value: u32, maximum: u32 },
    /// Angular hysteresis consumes an entire sector interior.
    #[error(
        "interaction.hysteresisDegrees ({hysteresis_degrees}) must be less than half a sector ({maximum_exclusive_degrees} degrees) for ring {ring_id:?}"
    )]
    HysteresisTooLarge {
        ring_id: String,
        hysteresis_degrees: f64,
        maximum_exclusive_degrees: f64,
    },
}

/// Failure to read or validate a configuration file.
#[derive(Debug, Error)]
#[cfg(test)]
pub enum ConfigLoadError {
    /// Reading the selected file failed.
    #[error("failed to read configuration at {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The file exceeded the bounded parser input size.
    #[error("configuration at {} exceeds the {limit}-byte limit", path.display())]
    TooLarge { path: PathBuf, limit: usize },
    /// The file was read but failed complete validation.
    #[error(transparent)]
    Invalid(#[from] ConfigError),
}

#[cfg(all(test, unix))]
impl ConfigLoadError {
    /// Returns a stable, content-free reason suitable for structured logs.
    ///
    /// TOML decoder diagnostics retain the complete input and must never be
    /// formatted into the daemon journal because action and icon values can
    /// contain secrets.
    pub(crate) const fn log_reason(&self) -> &'static str {
        match self {
            Self::Read { .. } => "read_error",
            Self::TooLarge { .. } => "too_large",
            Self::Invalid(error) => error.log_reason(),
        }
    }
}

#[cfg(test)]
impl ConfigError {
    const fn log_reason(&self) -> &'static str {
        match self {
            Self::ItemAction { source, .. } => source.log_reason(),
            Self::InvalidInput { .. } => "invalid_input",
            Self::InvalidConditions => "invalid_conditions",
            Self::InvalidFileSelection { .. } => "invalid_file_selection",
            Self::InvalidCenter { .. } => "invalid_center",
            Self::InvalidFileMenuAction { .. } => "invalid_file_menu_action",
            Self::Toml => "invalid_toml",
            Self::UnsupportedSchemaVersion { .. } => "unsupported_schema",
            Self::InvalidShortcut { .. } => "invalid_shortcut",
            Self::DuplicateShortcut { .. } => "duplicate_shortcut",
            Self::InvalidAngle { .. } => "invalid_angle",
            Self::InvalidTheme { .. } | Self::InvalidMenuTheme { .. } => "invalid_theme",
            Self::NoMenus => "no_menus",
            Self::MissingDefaultMenu { .. } => "missing_default_menu",
            Self::InvalidMenu { .. } => "invalid_menu",
            Self::DuplicateStableId { .. } => "duplicate_stable_id",
            Self::InvalidStableId { .. } => "invalid_stable_id",
            Self::BlankLabel { .. } => "blank_label",
            Self::LabelHasSurroundingWhitespace { .. } => "label_whitespace",
            Self::LabelContainsControl { .. } => "label_control_character",
            Self::LabelTooLong { .. } => "label_too_long",
            Self::ActionChildrenConflict { .. } => "action_children_conflict",
            Self::MissingActionOrChildren { .. } => "missing_action_or_children",
            Self::NonFiniteInteraction { .. } => "non_finite_interaction",
            Self::NegativeInteraction { .. } => "negative_interaction",
            Self::DeadZoneObscuresRing { .. } => "dead_zone_obscures_ring",
            Self::InvalidInteractionOrder { .. } => "invalid_interaction_order",
            Self::StickyTapTooLong { .. } => "sticky_tap_too_long",
            Self::HysteresisTooLarge { .. } => "hysteresis_too_large",
        }
    }
}

/// Which environment directory failed configuration-path validation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigDirectory {
    #[cfg(windows)]
    AppData,
    XdgConfigHome,
    Home,
}

impl std::fmt::Display for ConfigDirectory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(windows)]
            Self::AppData => formatter.write_str("APPDATA"),
            Self::XdgConfigHome => formatter.write_str("XDG_CONFIG_HOME"),
            Self::Home => formatter.write_str("HOME"),
        }
    }
}

/// Invalid environment state while resolving the configuration path.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum ConfigPathError {
    #[cfg(windows)]
    #[error("APPDATA is unset")]
    MissingAppData,
    /// Neither `XDG_CONFIG_HOME` nor a fallback `HOME` was available.
    #[error("XDG_CONFIG_HOME is unset and HOME is unavailable")]
    MissingHome,
    /// The selected environment value was empty.
    #[error("{directory} must not be empty")]
    EmptyDirectory { directory: ConfigDirectory },
    /// The selected environment value was not an absolute path.
    #[error("{directory} must be an absolute path")]
    RelativeDirectory { directory: ConfigDirectory },
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::ffi::OsStr;
    use std::sync::atomic::{AtomicU64, Ordering};

    use swirl_core::menu::{
        DesktopEntryValidationError, ExecValidationError, IconValidationError,
        MAX_ICON_REFERENCE_BYTES, OpenValidationError, ValidationError,
    };

    use super::*;

    const MINIMAL: &str = r#"
schemaVersion = 1
defaultMenu = "main"

[[menus]]
id = "main"
label = "Main"

[[menus.items]]
id = "terminal"
label = "Terminal"
action = { type = "exec", argv = ["foot"] }
"#;

    const CENTERS: &str = r#"
schemaVersion = 1
defaultMenu = "main"
[[menus]]
id = "main"
label = "Main"
[menus.center]
id = "quick"
label = "Quick"
action = { type = "exec", argv = ["one"] }
[[menus.items]]
id = "folder"
label = "Folder"
[menus.items.center]
id = "nested"
label = "Nested"
action = { type = "exec", argv = ["two"] }
[[menus.items.children]]
id = "outer"
label = "Outer"
action = { type = "exec", argv = ["three"] }
"#;

    #[test]
    fn centers_follow_the_current_ring_without_taking_a_sector() {
        use swirl_core::{geometry::Point, navigation::Navigation};
        let config = ValidatedConfig::parse(CENTERS).unwrap();
        let snapshot = config.default_menu();
        let menu = &snapshot.menu;
        let mut nav = Navigation::new(Point::new(300.0, 300.0));
        assert_eq!(menu.items.len(), 1);
        assert!(nav.selected_index().is_none());
        assert_eq!(
            snapshot.center_hit(&nav, nav.origin()).unwrap().id(),
            "quick"
        );
        assert!(
            snapshot
                .center_hit(&nav, Point::new(360.0, 300.0))
                .is_none()
        );
        nav.select_index(menu, 0).unwrap();
        nav.activate_selected(menu).unwrap();
        assert_eq!(nav.current_ring(menu).unwrap().len(), 1);
        assert_eq!(
            snapshot.center_hit(&nav, nav.origin()).unwrap().id(),
            "nested"
        );
        assert!(snapshot.center_hit(&nav, nav.parents()[0]).is_none());
        assert_eq!(
            menu.item_by_id("nested").unwrap().action(),
            Some(&Action::exec(["two"]))
        );
        nav.ascend(menu).unwrap();
        assert_eq!(menu.center_at(nav.path()).unwrap().id(), "quick");
        assert!(
            ValidatedConfig::parse(MINIMAL)
                .unwrap()
                .default_menu()
                .menu
                .center_at(&[])
                .is_none()
        );
    }

    #[test]
    fn center_validation_includes_ids_placement_and_file_action_rules() {
        for bad in [
            CENTERS.replace("nested", "quick"),
            CENTERS.replace("nested", "outer"),
            CENTERS.replace("id = \"nested\"", "id = 'nested'\nangle = 60"),
            CENTERS.replace("[\"one\"]", "[]"),
        ] {
            assert!(ValidatedConfig::parse(&bad).is_err(), "{bad}");
        }
        let file = CENTERS.replace(
            "[menus.center]",
            "fileSelection = { all = true }\n[menus.center]",
        );
        let config = ValidatedConfig::parse(&file).unwrap();
        let paths = [PathBuf::from("/tmp/example.png")];
        let matched = config.file_menu("main", &paths).unwrap();
        assert_eq!(matched.paths, paths);
        assert_eq!(
            matched
                .snapshot
                .menu
                .center_at(&["folder".into()])
                .unwrap()
                .id(),
            "nested"
        );
        let invalid = file.replace(
            "type = \"exec\", argv = [\"two\"]",
            "type = 'hotkey', keys = 'Ctrl+C'",
        );
        assert!(matches!(
            ValidatedConfig::parse(&invalid),
            Err(ConfigError::InvalidFileMenuAction { .. })
        ));
    }

    static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(1);

    struct TempConfigFile(PathBuf);

    impl TempConfigFile {
        fn new(contents: &[u8]) -> Self {
            let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "swirl-config-test-{}-{sequence}.toml",
                std::process::id()
            ));
            fs::write(&path, contents).expect("write temporary config");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempConfigFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn with_default_interaction() -> String {
        MINIMAL.replace(
            "[[menus]]",
            "[interaction]\ndeadZonePx = 26\nselectionRadiusPx = 58\nsubmenuRadiusPx = 86\nhysteresisDegrees = 5\n\n[[menus]]",
        )
    }

    fn assert_float_eq(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() <= f64::EPSILON,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn parses_multiple_flat_menus_and_preserves_argv_as_data() {
        let source = r#"
schemaVersion = 1
defaultMenu = "tools"

[interaction]
deadZonePx = 30
selectionRadiusPx = 60
submenuRadiusPx = 90
hysteresisDegrees = 4
stickyTapMs = 240

[[menus]]
id = "main"
label = "Main"

[[menus.items]]
id = "browser"
label = "Browser"
action = { type = "exec", argv = ["firefox", "https://example.com/?a=$(touch nope)"] }

[[menus]]
id = "tools"
label = "Tools"

[[menus.items]]
id = "terminal"
label = "Terminal"
action = { type = "exec", argv = ["foot", "--title", "a; echo never"] }
"#;

        let config = ValidatedConfig::parse(source).expect("valid config");

        assert_eq!(config.default_menu_id(), "tools");
        assert_eq!(config.menu_ids().collect::<Vec<_>>(), vec!["main", "tools"]);
        assert_float_eq(config.interaction().geometry.dead_zone_px, 30.0);
        assert_float_eq(config.interaction().selection_radius_px, 60.0);
        assert_float_eq(config.interaction().submenu_radius_px, 90.0);
        assert_float_eq(config.interaction().geometry.hysteresis_degrees, 4.0);
        assert_eq!(config.interaction().sticky_tap_ms, 240);

        let default_menu = config.default_menu();
        let action = default_menu
            .menu
            .item_by_id("terminal")
            .and_then(MenuItem::action)
            .expect("terminal action");
        assert_eq!(
            action.exec_argv().expect("exec action"),
            ["foot", "--title", "a; echo never"]
        );

        let main = config.menu("main").expect("main menu");
        assert_eq!(
            main.menu
                .item_by_id("browser")
                .and_then(MenuItem::action)
                .expect("browser action")
                .exec_argv()
                .expect("exec action"),
            ["firefox", "https://example.com/?a=$(touch nope)"]
        );
    }

    #[test]
    fn parses_desktop_entry_and_open_actions_as_exact_data() {
        let source = MINIMAL.replace(
            "action = { type = \"exec\", argv = [\"foot\"] }",
            r#"children = [
  { id = "browser", label = "Browser", action = { type = "desktopEntry", id = "firefox.desktop" } },
  { id = "website", label = "Website", action = { type = "open", target = "https://example.com/?q=$(never)" } },
  { id = "document", label = "Document", action = { type = "open", target = "/home/user/file with spaces.txt" } }
]"#,
        );

        let document = if cfg!(windows) {
            "C:/Users/demo/file with spaces.txt"
        } else {
            "/home/user/file with spaces.txt"
        };
        let source = source.replace("/home/user/file with spaces.txt", document);
        let config = ValidatedConfig::parse(&source).expect("valid typed actions");
        let menu = &config.default_menu().menu;
        assert_eq!(
            menu.item_by_id("browser")
                .and_then(MenuItem::action)
                .and_then(Action::desktop_entry_id),
            Some("firefox.desktop")
        );
        assert_eq!(
            menu.item_by_id("website")
                .and_then(MenuItem::action)
                .and_then(Action::open_target),
            Some("https://example.com/?q=$(never)")
        );
        assert_eq!(
            menu.item_by_id("document")
                .and_then(MenuItem::action)
                .and_then(Action::open_target),
            Some(document)
        );
    }

    #[test]
    fn rejects_removed_icon_theme_setting() {
        let source = MINIMAL.replace(
            "defaultMenu = \"main\"",
            "defaultMenu = \"main\"\n\n[theme]\niconTheme = \"Papirus\"",
        );
        assert!(ValidatedConfig::parse(&source).is_err());
    }

    #[test]
    fn menu_theme_overrides_follow_global_values_at_each_field() {
        use crate::theme::{Labels, Preset};
        let source = MINIMAL
            .replace(
                "[[menus]]",
                r##"[theme]
preset = "round"
labels = "side"
iconSize = 18
connections = true
shadows = true
[theme.colors]
item = "#224466"
icon = "#eeeeee"
[theme.gradients.item]
type = "radial"
from = "#113355"
to = "#335577"
[theme.gradients.center]
type = "linear"
from = "#112233"
to = "#223344"

[[menus]]"##,
            )
            .replace(
                "[[menus.items]]",
                r##"[menus.theme]
preset = "pie"
itemRadius = 30
connections = false
[menus.theme.colors]
item = "#886644"
[menus.theme.gradients.item]
type = "solid"

[[menus.items]]"##,
            );
        let source = source.replace("label = \"Terminal\"", "label = \"Terminal\"\nangle = 90");
        let source = format!(
            "{source}\n[[menus.items]]\nid = 'help'\nlabel = 'Help'\nangle = 90\n\
             action = {{type = 'exec', argv = ['help']}}\n\
             [[menus]]\nid = 'other'\nlabel = 'Other'\n\
             [[menus.items]]\nid = 'browser'\nlabel = 'Browser'\n\
             action = {{type = 'exec', argv = ['browser']}}\n"
        );
        let config = ValidatedConfig::parse(&source).unwrap();
        let menu = config.default_menu();
        let other = config.menu("other").unwrap();
        let global = config.preview_global_appearance("main").unwrap();

        assert_eq!(other.theme, global.theme);
        assert_eq!(global.theme.preset, Preset::Round);
        assert_eq!(menu.theme.preset, Preset::Pie);
        assert_eq!(menu.menu.layout, swirl_core::layout::ItemLayout::Equal);
        assert_eq!(
            global.menu.layout,
            swirl_core::layout::ItemLayout::Directional
        );
        assert_eq!(menu.theme.labels, Labels::Side);
        assert_eq!(menu.theme.item_radius.to_bits(), 30.0_f32.to_bits());
        assert_eq!(menu.theme.icon_size.to_bits(), 18.0_f32.to_bits());
        assert!(!menu.theme.connections);
        assert!(menu.theme.shadows);
        assert_eq!(menu.theme.colors.icon, global.theme.colors.icon);
        assert_ne!(menu.theme.colors.item, global.theme.colors.item);
        assert_eq!(menu.theme.gradients.center, global.theme.gradients.center);
        assert!(global.theme.gradients.item.is_some());
        assert!(menu.theme.gradients.item.is_none());
        assert!(global.menu.items[0].angle().is_some());
        assert!(global.menu.items[1].angle().is_none());
        assert!(menu.menu.items[1].angle().is_some());

        let updated = ValidatedConfig::parse(&source.replace("iconSize = 18", "iconSize = 21"))
            .unwrap()
            .default_menu();
        assert_eq!(updated.theme.icon_size.to_bits(), 21.0_f32.to_bits());
        assert_eq!(menu.theme.icon_size.to_bits(), 18.0_f32.to_bits());
        assert_eq!(
            updated.theme.item_radius.to_bits(),
            menu.theme.item_radius.to_bits()
        );
    }

    #[test]
    fn parses_theme_and_optional_icons_recursively() {
        let source = MINIMAL
            .replace(
                "defaultMenu = \"main\"",
                "defaultMenu = \"main\"\n\n[theme]\npreset = \"round\"",
            )
            .replace(
                "id = \"terminal\"\nlabel = \"Terminal\"\naction = { type = \"exec\", argv = [\"foot\"] }",
                r#"id = "tools"
label = "Tools"
icon = "applications-utilities"
children = [
  { id = "editor", label = "Editor", icon = "/home/user/icon with spaces.svg", action = { type = "exec", argv = ["editor"] } },
  { id = "terminal", label = "Terminal", action = { type = "exec", argv = ["foot"] } }
]"#,
            );

        let config = ValidatedConfig::parse(&source).expect("valid icon metadata");
        let menu = config.default_menu();
        assert_eq!(
            menu.menu.item_by_id("tools").and_then(MenuItem::icon),
            Some("applications-utilities")
        );
        assert_eq!(
            menu.menu.item_by_id("editor").and_then(MenuItem::icon),
            Some("/home/user/icon with spaces.svg")
        );
        assert_eq!(
            menu.menu.item_by_id("terminal").and_then(MenuItem::icon),
            None
        );
    }

    #[test]
    fn accepts_bounded_single_line_unicode_labels() {
        let source = MINIMAL
            .replace("label = \"Main\"", "label = \"Главное\"")
            .replace("label = \"Terminal\"", "label = \"مُشغِّل\"");

        let config = ValidatedConfig::parse(&source).expect("valid Unicode labels");
        assert_eq!(config.default_menu().label, "Главное");
        assert_eq!(config.default_menu().menu.items[0].label(), "مُشغِّل");
    }

    #[test]
    fn rejects_blank_padded_control_and_oversized_labels_without_echoing_them() {
        for (source, expected_reason) in [
            (
                MINIMAL.replace("label = \"Terminal\"", "label = \"\""),
                "blank_label",
            ),
            (
                MINIMAL.replace("label = \"Terminal\"", "label = \" Terminal \""),
                "label_whitespace",
            ),
            (
                MINIMAL.replace("label = \"Terminal\"", "label = \"Terminal\\tShell\""),
                "label_control_character",
            ),
            (
                MINIMAL.replace(
                    "label = \"Terminal\"",
                    &format!("label = {:?}", "x".repeat(MAX_LABEL_GRAPHEMES + 1)),
                ),
                "label_too_long",
            ),
            (
                MINIMAL.replace(
                    "label = \"Terminal\"",
                    &format!("label = {:?}", "é".repeat(MAX_LABEL_BYTES / 2 + 1)),
                ),
                "label_too_long",
            ),
        ] {
            let error = ValidatedConfig::parse(&source).expect_err("label must be rejected");
            assert_eq!(error.log_reason(), expected_reason);
            assert!(!format!("{error}").contains("Terminal\\tShell"));
        }
    }

    #[test]
    fn rejects_invalid_item_icons_without_echoing_them() {
        let cases = [
            (" \t".to_owned(), IconValidationError::Blank),
            (
                " private-surrounding-icon".to_owned(),
                IconValidationError::SurroundingWhitespace,
            ),
            (
                "private\ncontrol-icon".to_owned(),
                IconValidationError::ContainsControl,
            ),
            (
                "x".repeat(MAX_ICON_REFERENCE_BYTES + 1),
                IconValidationError::TooLong,
            ),
        ];

        for (secret, expected_reason) in cases {
            let source = MINIMAL.replace(
                "label = \"Terminal\"",
                &format!("label = \"Terminal\"\nicon = {secret:?}"),
            );
            let error = ValidatedConfig::parse(&source).expect_err("icon must be rejected");
            assert!(matches!(
                &error,
                ConfigError::InvalidMenu {
                    source: ValidationError::InvalidIcon { reason, .. },
                    ..
                } if *reason == expected_reason
            ));
            assert!(!format!("{error}").contains(&secret));
            assert!(!format!("{error:?}").contains(&secret));
        }
    }

    #[test]
    fn interaction_defaults_are_captured_in_each_menu_snapshot() {
        let config = ValidatedConfig::parse(MINIMAL).expect("valid config");
        let menu = config.default_menu();

        assert_eq!(config.interaction(), InteractionConfig::default());
        assert_eq!(menu.interaction, InteractionConfig::default());
        assert_eq!(menu.menu.id, "main");
    }

    #[test]
    fn sticky_tap_duration_is_bounded_and_zero_disables_it() {
        assert_eq!(
            ValidatedConfig::parse(MINIMAL)
                .expect("defaults")
                .interaction()
                .sticky_tap_ms,
            0
        );
        let source = MINIMAL.replace(
            "[[menus]]",
            "[interaction]\nstickyTapMs = 2001\n\n[[menus]]",
        );
        assert!(matches!(
            ValidatedConfig::parse(&source),
            Err(ConfigError::StickyTapTooLong {
                value: 2001,
                maximum: MAX_STICKY_TAP_MS,
            })
        ));
    }

    #[test]
    fn old_and_new_snapshots_retain_their_own_icon_references() {
        let with_icon = |icon: &str| {
            MINIMAL.replace(
                "label = \"Terminal\"",
                &format!("label = \"Terminal\"\nicon = {icon:?}"),
            )
        };
        let old_config = Arc::new(
            ValidatedConfig::parse(&with_icon("old-private-icon")).expect("valid old config"),
        );
        let old_snapshot = old_config.default_menu();
        let new_config = Arc::new(
            ValidatedConfig::parse(&with_icon("new-private-icon")).expect("valid new config"),
        );
        let new_snapshot = new_config.default_menu();

        assert_eq!(old_snapshot.menu.items[0].icon(), Some("old-private-icon"));
        assert_eq!(new_snapshot.menu.items[0].icon(), Some("new-private-icon"));
    }

    #[test]
    fn fixed_angles_are_accepted_only_within_range() {
        let source = MINIMAL.replace("[[menus.items]]", "[[menus.items]]\nangle = 42.5");
        let config = ValidatedConfig::parse(&source).unwrap();
        assert_eq!(
            config.default_menu().menu.items[0].angle(),
            swirl_core::menu::ItemAngle::new(42.5)
        );
        for value in ["-1", "360", "nan", "inf"] {
            let source = MINIMAL.replace(
                "[[menus.items]]",
                &format!("[[menus.items]]\nangle = {value}"),
            );
            assert!(matches!(
                ValidatedConfig::parse(&source),
                Err(ConfigError::InvalidAngle { .. })
            ));
        }
    }

    #[test]
    fn rejects_unknown_fields_at_each_supported_level() {
        let cases = [
            MINIMAL.replace("schemaVersion = 1", "schemaVersion = 1\ntypo = true"),
            MINIMAL.replace(
                "defaultMenu = \"main\"",
                "defaultMenu = \"main\"\niconTheme = \"Papirus\"",
            ),
            MINIMAL.replace(
                "[[menus]]",
                "[theme]\niconThemeTypo = \"Papirus\"\n\n[[menus]]",
            ),
            MINIMAL.replace("[[menus]]", "[interaction]\ndeadZoneTypo = 9\n\n[[menus]]"),
            MINIMAL.replace("label = \"Main\"", "label = \"Main\"\nicon = \"menu\""),
            MINIMAL.replace(
                "label = \"Terminal\"",
                "label = \"Terminal\"\nunknownItemField = 90",
            ),
            MINIMAL.replace("argv = [\"foot\"]", "argv = [\"foot\"], command = \"foot\""),
        ];

        for source in cases {
            assert!(
                matches!(ValidatedConfig::parse(&source), Err(ConfigError::Toml)),
                "unknown field should be rejected: {source}"
            );
        }
    }

    #[test]
    fn rejects_unsupported_schema_before_semantic_validation() {
        let source = MINIMAL.replace("schemaVersion = 1", "schemaVersion = 2");

        assert!(matches!(
            ValidatedConfig::parse(&source),
            Err(ConfigError::UnsupportedSchemaVersion {
                found: 2,
                supported: CURRENT_SCHEMA_VERSION
            })
        ));
    }

    #[test]
    fn rejects_a_missing_default_menu() {
        let source = MINIMAL.replace("defaultMenu = \"main\"", "defaultMenu = \"missing\"");

        assert!(matches!(
            ValidatedConfig::parse(&source),
            Err(ConfigError::MissingDefaultMenu { id }) if id == "missing"
        ));
    }

    #[test]
    fn rejects_menu_and_item_ids_outside_the_control_protocol_grammar() {
        let bad_menu = MINIMAL.replace("id = \"main\"", "id = \"main menu\"");
        assert!(matches!(
            ValidatedConfig::parse(&bad_menu),
            Err(ConfigError::InvalidStableId { id, .. }) if id == "main menu"
        ));

        let bad_item = MINIMAL.replace("id = \"terminal\"", "id = \"terminal/path\"");
        assert!(matches!(
            ValidatedConfig::parse(&bad_item),
            Err(ConfigError::InvalidStableId { id, .. }) if id == "terminal/path"
        ));
    }

    #[test]
    fn rejects_duplicate_ids_across_menu_trees() {
        let source = format!(
            "{MINIMAL}\n\n[[menus]]\nid = \"tools\"\nlabel = \"Tools\"\n\n[[menus.items]]\nid = \"terminal\"\nlabel = \"Also terminal\"\naction = {{ type = \"exec\", argv = [\"xterm\"] }}\n"
        );

        assert!(matches!(
            ValidatedConfig::parse(&source),
            Err(ConfigError::DuplicateStableId { id, .. }) if id == "terminal"
        ));
    }

    #[test]
    fn reports_domain_validation_for_duplicate_ids_inside_one_menu() {
        let source = format!(
            "{MINIMAL}\n\n[[menus.items]]\nid = \"terminal\"\nlabel = \"Duplicate\"\naction = {{ type = \"exec\", argv = [\"xterm\"] }}\n"
        );

        assert!(matches!(
            ValidatedConfig::parse(&source),
            Err(ConfigError::InvalidMenu {
                source: ValidationError::DuplicateId { id, .. },
                ..
            }) if id == "terminal"
        ));
    }

    #[test]
    fn reports_domain_validation_for_invalid_exec_argv() {
        for replacement in ["argv = []", "argv = [\"   \"]"] {
            let source = MINIMAL.replace("argv = [\"foot\"]", replacement);
            assert!(matches!(
                ValidatedConfig::parse(&source),
                Err(ConfigError::InvalidMenu {
                    source: ValidationError::InvalidExec {
                        reason: ExecValidationError::EmptyArgv
                            | ExecValidationError::BlankExecutable,
                        ..
                    },
                    ..
                })
            ));
        }
    }

    #[test]
    fn reports_content_free_validation_for_desktop_and_open_actions() {
        let desktop_secret = "private/path.desktop";
        let desktop_source = MINIMAL.replace(
            "action = { type = \"exec\", argv = [\"foot\"] }",
            &format!("action = {{ type = \"desktopEntry\", id = \"{desktop_secret}\" }}"),
        );
        let desktop_error =
            ValidatedConfig::parse(&desktop_source).expect_err("path-like desktop ID is invalid");
        assert!(matches!(
            &desktop_error,
            ConfigError::InvalidMenu {
                source: ValidationError::InvalidDesktopEntry {
                    reason: DesktopEntryValidationError::ContainsPathSeparator,
                    ..
                },
                ..
            }
        ));
        assert!(!format!("{desktop_error}").contains(desktop_secret));
        assert!(!format!("{desktop_error:?}").contains(desktop_secret));

        let open_secret = "private/relative-target";
        let open_source = MINIMAL.replace(
            "action = { type = \"exec\", argv = [\"foot\"] }",
            &format!("action = {{ type = \"open\", target = \"{open_secret}\" }}"),
        );
        let open_error =
            ValidatedConfig::parse(&open_source).expect_err("relative open target is invalid");
        assert!(matches!(
            &open_error,
            ConfigError::InvalidMenu {
                source: ValidationError::InvalidOpen {
                    reason: OpenValidationError::RelativePathWithoutUriScheme,
                    ..
                },
                ..
            }
        ));
        assert!(!format!("{open_error}").contains(open_secret));
        assert!(!format!("{open_error:?}").contains(open_secret));
    }

    #[test]
    fn action_variants_reject_missing_cross_kind_and_unknown_fields() {
        for replacement in [
            "action = { type = \"desktopEntry\" }",
            "action = { type = \"desktopEntry\", id = \"firefox.desktop\", argv = [\"firefox\"] }",
            "action = { type = \"open\" }",
            "action = { type = \"open\", target = \"https://example.com\", id = \"firefox.desktop\" }",
            "action = { type = \"exec\", argv = [\"foot\"], target = \"https://example.com\" }",
        ] {
            let source = MINIMAL.replace(
                "action = { type = \"exec\", argv = [\"foot\"] }",
                replacement,
            );
            assert!(matches!(
                ValidatedConfig::parse(&source),
                Err(ConfigError::Toml)
            ));
        }
    }

    #[test]
    fn rejects_action_children_conflicts_and_incomplete_items() {
        let conflicting = MINIMAL.replace(
            "action = { type = \"exec\", argv = [\"foot\"] }",
            "action = { type = \"exec\", argv = [\"foot\"] }\nchildren = [{ id = \"child\", label = \"Child\", action = { type = \"exec\", argv = [\"child\"] } }]",
        );
        assert!(matches!(
            ValidatedConfig::parse(&conflicting),
            Err(ConfigError::ActionChildrenConflict { item_id }) if item_id == "terminal"
        ));

        let incomplete = MINIMAL.replace("action = { type = \"exec\", argv = [\"foot\"] }", "");
        assert!(matches!(
            ValidatedConfig::parse(&incomplete),
            Err(ConfigError::MissingActionOrChildren { item_id }) if item_id == "terminal"
        ));
    }

    #[test]
    fn parses_nested_menus_and_preserves_each_ring_order() {
        let source = MINIMAL
            .replace(
            "id = \"terminal\"\nlabel = \"Terminal\"\naction = { type = \"exec\", argv = [\"foot\"] }",
                "id = \"tools\"\nlabel = \"Tools\"",
            )
            + r#"
[[menus.items.children]]
id = "editor"
label = "Editor"
action = { type = "exec", argv = ["editor"] }

[[menus.items.children]]
id = "system"
label = "System"

[[menus.items.children.children]]
id = "lock"
label = "Lock"
action = { type = "exec", argv = ["loginctl", "lock-session"] }

[[menus.items.children.children]]
id = "logout"
label = "Log out"
action = { type = "exec", argv = ["loginctl", "terminate-user"] }
"#;

        let config = ValidatedConfig::parse(&source).expect("valid nested config");
        let menu = config.default_menu();
        let tools = menu.menu.items[0].children().expect("tools branch");
        assert_eq!(
            tools.iter().map(MenuItem::id).collect::<Vec<_>>(),
            ["editor", "system"]
        );
        let system = tools[1].children().expect("system branch");
        assert_eq!(
            system.iter().map(MenuItem::id).collect::<Vec<_>>(),
            ["lock", "logout"]
        );
        assert_eq!(
            system[0]
                .action()
                .expect("lock action")
                .exec_argv()
                .expect("exec action"),
            ["loginctl", "lock-session"]
        );
    }

    #[test]
    fn rejects_hysteresis_that_eliminates_a_nested_ring_interior() {
        let source = MINIMAL
            .replace(
                "[[menus]]",
                "[interaction]\nhysteresisDegrees = 30\n\n[[menus]]",
            )
            .replace("action = { type = \"exec\", argv = [\"foot\"] }", "")
            + r#"
[[menus.items.children]]
id = "crowded"
label = "Crowded"

[[menus.items.children.children]]
id = "one"
label = "One"
action = { type = "exec", argv = ["one"] }

[[menus.items.children.children]]
id = "two"
label = "Two"
action = { type = "exec", argv = ["two"] }

[[menus.items.children.children]]
id = "three"
label = "Three"
action = { type = "exec", argv = ["three"] }

[[menus.items.children.children]]
id = "four"
label = "Four"
action = { type = "exec", argv = ["four"] }

[[menus.items.children.children]]
id = "five"
label = "Five"
action = { type = "exec", argv = ["five"] }

[[menus.items.children.children]]
id = "six"
label = "Six"
action = { type = "exec", argv = ["six"] }
"#;

        assert!(matches!(
            ValidatedConfig::parse(&source),
            Err(ConfigError::HysteresisTooLarge {
                ring_id,
                hysteresis_degrees: 30.0,
                maximum_exclusive_degrees: 30.0,
            }) if ring_id == "crowded"
        ));
    }

    #[test]
    fn accepts_empty_nested_branches() {
        let source = MINIMAL.replace(
            "action = { type = \"exec\", argv = [\"foot\"] }",
            "children = []",
        );

        ValidatedConfig::parse(&source).unwrap();
    }

    #[test]
    fn rejects_nested_action_children_conflicts() {
        let source = MINIMAL.replace("action = { type = \"exec\", argv = [\"foot\"] }", "")
            + r#"
[[menus.items.children]]
id = "conflict"
label = "Conflict"
action = { type = "exec", argv = ["child"] }

[[menus.items.children.children]]
id = "grandchild"
label = "Grandchild"
action = { type = "exec", argv = ["grandchild"] }
"#;

        assert!(matches!(
            ValidatedConfig::parse(&source),
            Err(ConfigError::ActionChildrenConflict { item_id }) if item_id == "conflict"
        ));
    }

    #[test]
    fn rejects_duplicate_ids_inside_nested_rings() {
        let source = MINIMAL.replace("action = { type = \"exec\", argv = [\"foot\"] }", "")
            + r#"
[[menus.items.children]]
id = "shared"
label = "First"
action = { type = "exec", argv = ["first"] }

[[menus.items.children]]
id = "branch"
label = "Branch"

[[menus.items.children.children]]
id = "shared"
label = "Second"
action = { type = "exec", argv = ["second"] }
"#;

        assert!(matches!(
            ValidatedConfig::parse(&source),
            Err(ConfigError::InvalidMenu {
                source: ValidationError::DuplicateId { id, .. },
                ..
            }) if id == "shared"
        ));
    }

    #[test]
    fn enforces_sixteen_item_levels_in_nested_config() {
        fn nested_source(depth: usize) -> String {
            use std::fmt::Write;

            let mut source = MINIMAL.replace("action = { type = \"exec\", argv = [\"foot\"] }", "");
            for level in 2..=depth {
                write!(
                    source,
                    "\n[[menus.items{}]]\nid = \"item-{level}\"\nlabel = \"Item {level}\"\n",
                    ".children".repeat(level - 1)
                )
                .unwrap();
            }
            source.push_str("action = { type = \"exec\", argv = [\"true\"] }\n");
            source
        }

        assert!(ValidatedConfig::parse(&nested_source(4)).is_ok());
        assert!(ValidatedConfig::parse(&nested_source(16)).is_ok());
        assert!(matches!(
            ValidatedConfig::parse(&nested_source(17)),
            Err(ConfigError::InvalidMenu {
                source: ValidationError::MaximumDepthExceeded {
                    depth: 17,
                    maximum: 16,
                    ..
                },
                ..
            })
        ));
    }

    #[test]
    fn rejects_non_finite_negative_and_out_of_order_interaction_values() {
        let defaults = with_default_interaction();

        let non_finite = defaults.replace("deadZonePx = 26", "deadZonePx = nan");
        assert!(matches!(
            ValidatedConfig::parse(&non_finite),
            Err(ConfigError::NonFiniteInteraction {
                field: "deadZonePx"
            })
        ));

        let negative = defaults.replace("deadZonePx = 26", "deadZonePx = -1");
        assert!(matches!(
            ValidatedConfig::parse(&negative),
            Err(ConfigError::NegativeInteraction {
                field: "deadZonePx",
                ..
            })
        ));

        let obscured = defaults.replace("deadZonePx = 26", "deadZonePx = 38");
        assert!(matches!(
            ValidatedConfig::parse(&obscured),
            Err(ConfigError::DeadZoneObscuresRing {
                value: 38.0,
                maximum_exclusive: 38.0,
            })
        ));

        let visible = defaults.replace("deadZonePx = 26", "deadZonePx = 37.999");
        assert!(ValidatedConfig::parse(&visible).is_ok());

        for (field, replacement) in [
            ("selectionRadiusPx", "selectionRadiusPx = 26"),
            ("submenuRadiusPx", "submenuRadiusPx = 58"),
        ] {
            let original = format!(
                "{field} = {}",
                if field == "selectionRadiusPx" { 58 } else { 86 }
            );
            let out_of_order = defaults.replace(&original, replacement);
            assert!(matches!(
                ValidatedConfig::parse(&out_of_order),
                Err(ConfigError::InvalidInteractionOrder { .. })
            ));
        }
    }

    #[test]
    fn toml_errors_are_content_free_in_display_and_debug() {
        let secret = "super-secret-action-argument";
        for source in [
            format!("action = [\"{secret}\"\n"),
            MINIMAL.replace(
                "action = { type = \"exec\", argv = [\"foot\"] }",
                &format!("action = {{ type = \"exec\", argv = \"{secret}\" }}"),
            ),
        ] {
            let error = ValidatedConfig::parse(&source).expect_err("fixture is invalid TOML");
            assert_eq!(format!("{error}"), "TOML configuration is invalid");
            assert_eq!(format!("{error:?}"), "Toml");
            assert!(!format!("{error}").contains(secret));
            assert!(!format!("{error:?}").contains(secret));
        }
    }

    #[test]
    fn rejects_hysteresis_that_eliminates_a_sector_interior() {
        let source = MINIMAL.replace(
            "[[menus]]",
            "[interaction]\nhysteresisDegrees = 180\n\n[[menus]]",
        );

        assert!(matches!(
            ValidatedConfig::parse(&source),
            Err(ConfigError::HysteresisTooLarge { ring_id, .. }) if ring_id == "main"
        ));
    }

    #[cfg(windows)]
    #[test]
    fn uses_the_roaming_user_directory_for_the_windows_library() {
        let base = PathBuf::from(env::var_os("APPDATA").unwrap());
        assert_eq!(config_path().unwrap(), base.join(CONFIG_RELATIVE_PATH));
    }

    #[cfg(unix)]
    #[test]
    fn resolves_xdg_and_home_configuration_paths_without_mutating_environment() {
        assert_eq!(
            config_path_from(Some(OsStr::new("/xdg")), Some(OsStr::new("/home/me")))
                .expect("absolute xdg path"),
            PathBuf::from("/xdg/ing.ovenl.swirl/config.toml")
        );
        assert_eq!(
            config_path_from(None, Some(OsStr::new("/home/me"))).expect("absolute home path"),
            PathBuf::from("/home/me/.config/ing.ovenl.swirl/config.toml")
        );
        assert_eq!(
            config_path_from(None, None),
            Err(ConfigPathError::MissingHome)
        );
        assert!(matches!(
            config_path_from(Some(OsStr::new("relative")), None),
            Err(ConfigPathError::RelativeDirectory {
                directory: ConfigDirectory::XdgConfigHome
            })
        ));
    }

    #[test]
    fn load_rejects_configuration_larger_than_one_mebibyte() {
        let file = TempConfigFile::new(&vec![b' '; MAX_CONFIG_BYTES + 1]);

        assert!(matches!(
            load(file.path()),
            Err(ConfigLoadError::TooLarge { path, limit })
                if path == file.path() && limit == MAX_CONFIG_BYTES
        ));
    }

    #[cfg(windows)]
    #[test]
    fn windows_starter_is_valid_and_does_not_overwrite_a_menu() {
        let root = std::env::temp_dir().join(format!("swirl-{}", uuid::Uuid::new_v4()));
        let exe = std::env::current_exe().unwrap();
        seed_at(&root, &exe).unwrap();
        let menu = root.join("menus/main.toml");
        let config = crate::script::load(&root.join("config.toml")).unwrap();
        assert_eq!(config.default_menu().menu.items.len(), 4);
        let shortcuts = root.join("shortcuts.toml");
        let library = root.join("config.toml");
        let valid = "[[bindings]]\nshortcut = 'Ctrl+Alt+Space'\nmenu = 'main'\n";
        fs::write(&shortcuts, valid).unwrap();
        crate::script::check(&library).unwrap();
        for invalid in [
            valid.repeat(2),
            valid.replace("main", "unknown"),
            "x =".into(),
        ] {
            fs::write(&shortcuts, invalid).unwrap();
            assert!(crate::script::check(&library).is_err());
        }
        fs::write(&menu, "existing").unwrap();
        seed_at(&root, &exe).unwrap();
        assert_eq!(fs::read_to_string(menu).unwrap(), "existing");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn shipped_example_is_a_valid_clockwise_menu() {
        let config = crate::script::load_config_for_test(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/config.example.lua"
        )))
        .expect("shipped example must stay valid");
        let menu = config.default_menu();
        let ids = menu.menu.items.iter().map(MenuItem::id).collect::<Vec<_>>();

        assert_eq!(ids, ["web", "files", "project", "terminal"]);
        let web = menu.menu.items[0].children().expect("web branch");
        assert_eq!(
            web.iter().map(MenuItem::id).collect::<Vec<_>>(),
            ["browser", "private-browser"]
        );
    }
}
