//! Bounded reads, conflict detection, and atomic saves for ordinary TOML files.
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use swirl_daemon::config::MAX_CONFIG_BYTES;
use toml::{Table, Value};

/// # Errors
/// Returns filesystem, size, and UTF-8 errors without changing the file.
pub fn read(path: &Path) -> Result<String, String> {
    let file = fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err("Configuration exceeds the 1 MiB limit".into());
    }
    String::from_utf8(bytes).map_err(|_| "Configuration must be UTF-8 text".into())
}

fn ordinary_file(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT includes junctions and other redirected objects.
        if metadata.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    metadata.is_file()
}

#[must_use]
pub fn requires_save_as(path: &Path) -> bool {
    path.starts_with("/nix/store")
        || fs::symlink_metadata(path)
            .is_ok_and(|m| !ordinary_file(&m) || m.permissions().readonly())
}

fn existing(path: &Path) -> Result<Option<String>, String> {
    match fs::symlink_metadata(path) {
        Ok(_) if requires_save_as(path) => Err(
            "This file is managed or read-only. Edit its declarative source or copy it into the menu directory.".into(),
        ),
        Ok(_) => read(path).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

#[derive(Debug)]
pub(crate) enum SaveError {
    Conflict,
    Io(std::io::Error),
    Failure(String),
}
impl From<std::io::Error> for SaveError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}
impl From<String> for SaveError {
    fn from(message: String) -> Self {
        Self::Failure(message)
    }
}
impl From<&str> for SaveError {
    fn from(message: &str) -> Self {
        Self::Failure(message.into())
    }
}
impl SaveError {
    pub(crate) fn message(self) -> String {
        match self {
            Self::Conflict => "Files changed on disk. Reload before saving.".into(),
            Self::Failure(message) => message,
            Self::Io(error) => error.to_string(),
        }
    }
}

/// Validates and saves, retaining the previous version as `filename.toml.bak`.
/// An existing file must exactly match `expected`; `None` means create a new file.
/// # Errors
/// Invalid TOML, read-only/symlink paths, changed files, and I/O failures never
/// replace the destination. A backup may remain if a later rename fails.
pub fn save(path: &Path, source: &str, expected: Option<&str>) -> Result<(), String> {
    try_save(path, source, expected).map_err(SaveError::message)
}

pub(crate) fn check_expected(path: &Path, expected: Option<&str>) -> Result<(), SaveError> {
    if existing(path)?.as_deref() == expected {
        Ok(())
    } else {
        Err(SaveError::Conflict)
    }
}

pub(crate) fn try_save(path: &Path, source: &str, expected: Option<&str>) -> Result<(), SaveError> {
    let _: toml::Value = toml::from_str(source).map_err(|_| "Invalid TOML".to_owned())?;
    if source.len() > MAX_CONFIG_BYTES {
        return Err("Configuration exceeds 1 MiB".into());
    }

    let old = existing(path)?;
    if old.as_deref() != expected {
        return Err(SaveError::Conflict);
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    if parent
        .canonicalize()
        .map_err(|e| e.to_string())?
        .starts_with("/nix/store")
    {
        return Err("Cannot save inside /nix/store.".into());
    }
    let pending = PendingFile::write(parent, source.as_bytes(), Some(path))?;
    if let Some(previous) = &old {
        let mut name = path.as_os_str().to_owned();
        name.push(".bak");
        let backup = PathBuf::from(name);
        if fs::symlink_metadata(&backup).is_ok_and(|m| !ordinary_file(&m)) {
            return Err("The backup path is not an ordinary file.".into());
        }
        PendingFile::write(parent, previous.as_bytes(), None)?.commit(&backup)?;
    }
    check_expected(path, expected)?;
    pending.commit(path)?;
    // Windows doesn't support fsync on directory handles. The new file's
    // contents were flushed before the same-directory atomic rename.
    #[cfg(unix)]
    fs::File::open(parent)
        .and_then(|f| f.sync_all())
        .map_err(|e| format!("Saved, but directory sync failed: {e}"))?;
    Ok(())
}

struct PendingFile(PathBuf);
impl PendingFile {
    fn write(parent: &Path, bytes: &[u8], original: Option<&Path>) -> std::io::Result<Self> {
        let path = parent.join(format!(".swirl-{}.tmp", uuid::Uuid::new_v4()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(
            original
                .and_then(|p| fs::metadata(p).ok())
                .map_or(0o600, |m| m.permissions().mode() & 0o777),
        );
        #[cfg(windows)]
        let _ = original; // The new file inherits the user's directory ACL.
        let mut file = options.open(&path)?;
        let pending = Self(path);
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(pending)
    }
    fn commit(self, target: &Path) -> std::io::Result<()> {
        fs::rename(&self.0, target)
    }
}
impl Drop for PendingFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn library_source<T: serde::Serialize>(
    draft: &T,
    previously_loaded: Option<&T>,
    saved_overlay: Option<&str>,
    managed_source: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(previous) = previously_loaded else {
        return toml::to_string_pretty(draft)
            .map(Some)
            .map_err(|e| e.to_string());
    };
    // Start with the user's existing overrides, and write only edits relative
    // to what the editor loaded. The merged draft also contains managed values.
    let mut previous = Table::try_from(previous).map_err(|e| e.to_string())?;
    let mut draft = Table::try_from(draft).map_err(|e| e.to_string())?;
    if previous == draft {
        return Ok(saved_overlay.map(str::to_owned));
    }
    let mut overlay = match saved_overlay {
        Some(source) => toml::from_str(source).map_err(|e| e.to_string())?,
        None => Table::new(),
    };
    let before_theme = previous.remove("theme");
    let after_theme = draft.remove("theme");
    let before_file_rule = previous.remove("fileSelection");
    let after_file_rule = draft.remove("fileSelection");
    let before_center = previous.remove("center");
    let after_center = draft.remove("center");
    let managed = if before_theme != after_theme
        || (before_center != after_center && after_center.is_none())
        || (before_file_rule != after_file_rule && after_file_rule.is_none())
    {
        managed_source
            .map(toml::from_str::<Table>)
            .transpose()
            .map_err(|e| e.to_string())?
            .unwrap_or_default()
    } else {
        Table::new()
    };
    if before_theme != after_theme {
        let mut theme = theme_table(overlay.remove("theme"));
        apply_theme_edits(
            &mut theme,
            managed.get("theme").and_then(Value::as_table),
            theme_table(before_theme),
            theme_table(after_theme),
        );
        if !theme.is_empty() {
            overlay.insert("theme".into(), Value::Table(theme));
        }
    }
    if before_file_rule != after_file_rule {
        apply_file_rule(&mut overlay, &managed, after_file_rule)?;
    }
    if before_center != after_center {
        if let Some(center) = after_center {
            overlay.insert("center".into(), center);
        } else if managed.contains_key("center") {
            overlay.insert("center".into(), Value::Boolean(false));
        } else {
            overlay.remove("center");
        }
    }
    apply_edits(&mut overlay, &previous, &draft);
    if overlay.is_empty() && saved_overlay.is_none() {
        return Ok(None);
    }
    toml::to_string_pretty(&overlay)
        .map(Some)
        .map_err(|e| e.to_string())
}

fn apply_file_rule(
    overlay: &mut Table,
    managed: &Table,
    rule: Option<Value>,
) -> Result<(), String> {
    if let Some(mut rule) = rule {
        let fields = rule
            .as_table_mut()
            .ok_or("Expected a file-selection table")?;
        // The selector edits the whole rule. Explicit defaults prevent the
        // managed rule's mode or kinds from being merged back into the draft.
        fields.entry("all").or_insert(Value::Boolean(false));
        fields
            .entry("kinds")
            .or_insert_with(|| Value::Array(Vec::new()));
        overlay.insert("fileSelection".into(), rule);
    } else if managed.contains_key("fileSelection") {
        overlay.insert("fileSelection".into(), Value::Boolean(false));
    } else {
        overlay.remove("fileSelection");
    }
    Ok(())
}

fn theme_table(value: Option<Value>) -> Table {
    match value {
        Some(Value::Table(table)) => table,
        _ => Table::new(),
    }
}

fn apply_theme_edits(
    overlay: &mut Table,
    managed: Option<&Table>,
    mut previous: Table,
    mut draft: Table,
) {
    for section in ["colors", "gradients"] {
        let previous = theme_table(previous.remove(section));
        let draft = theme_table(draft.remove(section));
        if previous == draft {
            continue;
        }
        let managed = managed
            .and_then(|managed| managed.get(section))
            .and_then(Value::as_table);
        let mut values = theme_table(overlay.remove(section));
        apply_theme_fields(
            &mut values,
            managed,
            &previous,
            &draft,
            section == "gradients",
        );
        if !values.is_empty() {
            overlay.insert(section.into(), Value::Table(values));
        }
    }
    apply_theme_fields(overlay, managed, &previous, &draft, false);
}

fn apply_theme_fields(
    overlay: &mut Table,
    managed: Option<&Table>,
    previous: &Table,
    draft: &Table,
    gradients: bool,
) {
    for field in previous.keys().filter(|field| !draft.contains_key(*field)) {
        if managed.is_some_and(|managed| managed.contains_key(field)) {
            overlay.insert(field.clone(), Value::String("inherit".into()));
        } else {
            overlay.remove(field);
        }
    }
    for (field, value) in draft
        .iter()
        .filter(|(field, value)| previous.get(*field) != Some(*value))
    {
        let mut value = value.clone();
        if gradients && let Some(table) = value.as_table_mut() {
            // Gradient controls edit the entire fill, including optional fields.
            // Mark the snapshot so managed fields cannot reappear on reload.
            table.insert("replace".into(), Value::Boolean(true));
        }
        overlay.insert(field.clone(), value);
    }
}

fn apply_edits(overlay: &mut Table, previous: &Table, draft: &Table) {
    for key in previous.keys().filter(|key| !draft.contains_key(*key)) {
        overlay.remove(key);
    }
    for (key, value) in draft {
        let old = previous.get(key);
        if old == Some(value) {
            continue;
        }
        if let (Some(Value::Table(old)), Value::Table(new)) = (old, value)
            && let Value::Table(table) = overlay
                .entry(key.clone())
                .or_insert_with(|| Value::Table(Table::new()))
        {
            apply_edits(table, old, new);
            if table.is_empty() {
                overlay.remove(key);
            }
        } else {
            // Arrays replace the whole value in the loader. Only write one
            // when the draft actually changes it.
            overlay.insert(key.clone(), value.clone());
        }
    }
}

fn save_if_changed(
    path: &Path,
    source: Option<&str>,
    expected: Option<&str>,
) -> Result<(), SaveError> {
    if let Some(source) = source.filter(|source| Some(*source) != expected) {
        try_save(path, source, expected)?;
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn check_windows_paths<'a>(
    directory: &Path,
    paths: impl Iterator<Item = &'a PathBuf>,
) -> Result<(), String> {
    let mut filenames = std::collections::HashSet::new();
    for path in paths {
        // A drive-relative name such as "x:stream.toml" replaces the
        // directory in Path::join on Windows. file_name() would then discard
        // the drive prefix. Require the complete path to be a direct child.
        let name = path
            .strip_prefix(directory)
            .ok()
            .and_then(Path::to_str)
            .ok_or("Menu file is outside the menus directory")?;
        let device = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        if !Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
            || name.contains(['<', '>', ':', '"', '|', '?', '*', '/', '\\'])
            || name.chars().any(char::is_control)
            || matches!(
                device.as_str(),
                "NUL" | "PRN" | "AUX" | "CON" | "CONIN$" | "CONOUT$"
            )
            || matches!(
                device.as_bytes(),
                [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9']
            )
            || !filenames.insert(name.to_lowercase())
        {
            return Err(format!(
                "Invalid or conflicting Windows menu filename: {name}"
            ));
        }
    }
    Ok(())
}

/// Saves only files owned by this library snapshot, preserving unrelated files.
/// # Errors
/// Rejects invalid drafts, conflicts, managed files and filesystem errors.
pub fn save_library(
    root: &Path,
    raw: &swirl_daemon::config::RawConfig,
    expected: &swirl_daemon::menu_store::Library,
) -> Result<swirl_daemon::menu_store::Library, String> {
    try_save_library(root, raw, expected).map_err(SaveError::message)
}

pub(crate) fn try_save_library(
    root: &Path,
    raw: &swirl_daemon::config::RawConfig,
    expected: &swirl_daemon::menu_store::Library,
) -> Result<swirl_daemon::menu_store::Library, SaveError> {
    use swirl_daemon::menu_store::{self, Settings};
    let current = menu_store::load(root)?;
    if current.files != expected.files || current.managed_files != expected.managed_files {
        return Err(SaveError::Conflict);
    }
    swirl_daemon::script::EditorConfig {
        raw: raw.clone(),
        dynamic_menus: std::collections::HashSet::new(),
    }
    .validate()
    .map_err(|e| e.to_string())?;
    let mut desired = std::collections::BTreeMap::new();
    for menu in &raw.menus {
        let path = expected
            .menu_paths
            .get(&menu.id)
            .cloned()
            .unwrap_or_else(|| root.join("menus").join(format!("{}.toml", menu.id)));
        let previous = if expected.managed_menu_paths.contains(&path) {
            expected.raw.menus.iter().find(|old| old.id == menu.id)
        } else {
            None
        };
        let source = library_source(
            menu,
            previous,
            expected.files.get(&path).map(String::as_str),
            expected
                .managed_files
                .get(&path.with_extension("nix.toml"))
                .map(String::as_str),
        )?;
        if desired.insert(path, source).is_some() {
            return Err("Conflicting menu file paths".into());
        }
    }
    #[cfg(windows)]
    check_windows_paths(&root.join("menus"), desired.keys())?;
    if raw.menus.len() > 256
        || desired.values().flatten().map(String::len).sum::<usize>() > 16 * MAX_CONFIG_BYTES
    {
        return Err("Menu library exceeds its file or size limit".into());
    }
    let settings = root.join("config.toml");
    let managed_settings = expected
        .managed_files
        .get(&root.join("config.nix.toml"))
        .map(String::as_str);
    let previous = Settings::from_config(&expected.raw);
    let settings_source = library_source(
        &Settings::from_config(raw),
        managed_settings.map(|_| &previous),
        expected.files.get(&settings).map(String::as_str),
        managed_settings,
    )?;
    desired.insert(settings.clone(), settings_source);
    for path in desired.keys().chain(expected.files.keys()) {
        if requires_save_as(path) {
            return Err(format!("{} is managed or read-only", path.display()).into());
        }
        if path.exists() && !expected.files.contains_key(path) {
            return Err(SaveError::Conflict);
        }
    }
    // Save menu contents first and publish ordering/default settings last.
    for (path, source) in desired.iter().filter(|(p, _)| **p != settings) {
        save_if_changed(
            path,
            source.as_deref(),
            expected.files.get(path).map(String::as_str),
        )?;
    }
    for (path, source) in &expected.files {
        if !desired.contains_key(path) && !expected.managed_menu_paths.contains(path) {
            if read(path)? != *source {
                return Err(SaveError::Conflict);
            }
            let backup = path.with_extension("toml.bak");
            if backup.exists() && requires_save_as(&backup) {
                return Err("Cannot replace menu backup".into());
            }
            fs::rename(path, backup).map_err(|e| e.to_string())?;
        }
    }
    for path in &expected.managed_menu_paths {
        if !desired.contains_key(path) {
            save_if_changed(
                path,
                Some("disabled = true\n"),
                expected.files.get(path).map(String::as_str),
            )?;
        }
    }
    save_if_changed(
        &settings,
        desired[&settings].as_deref(),
        expected.files.get(&settings).map(String::as_str),
    )?;
    menu_store::load(root).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("swirl-save-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn library_saves_separate_menus_preserves_ignored_files_and_detects_conflicts() {
        let dir = Temp::new();
        fs::create_dir(dir.0.join("menus")).unwrap();
        fs::write(dir.0.join("config.lua"), "do not execute me").unwrap();
        let mut library = swirl_daemon::menu_store::load(&dir.0).unwrap();
        let mut raw = crate::document::Document::new_menu().config.raw;
        library = save_library(&dir.0, &raw, &library).unwrap();
        assert!(dir.0.join("menus/main.toml").exists());
        assert_eq!(library.raw, raw);
        let mut second = crate::document::new_menu("second".into(), "second-action".into());
        second.label = "Second".into();
        raw.menus.push(second);
        library = save_library(&dir.0, &raw, &library).unwrap();
        raw.menus.remove(1);
        library = save_library(&dir.0, &raw, &library).unwrap();
        assert!(!dir.0.join("menus/second.toml").exists());
        assert!(dir.0.join("menus/second.toml.bak").exists());
        assert_eq!(
            fs::read_to_string(dir.0.join("config.lua")).unwrap(),
            "do not execute me"
        );
        fs::write(dir.0.join("menus/main.toml"), "broken").unwrap();
        assert!(save_library(&dir.0, &raw, &library).is_err());
        assert_eq!(
            fs::read_to_string(dir.0.join("menus/main.toml")).unwrap(),
            "broken"
        );
    }

    #[test]
    fn saving_file_menu_edits_preserves_the_file_selection_rule() {
        use swirl_daemon::config::{FileKind, RawFileSelection};

        let dir = Temp::new();
        fs::create_dir(dir.0.join("menus")).unwrap();
        let library = swirl_daemon::menu_store::load(&dir.0).unwrap();
        let mut raw = crate::document::Document::new_menu().config.raw;
        let mut file_menu = crate::document::new_menu("mixed-files".into(), "mixed-action".into());
        let rule = RawFileSelection {
            all: false,
            kinds: vec![FileKind::Image, FileKind::Video],
        };
        file_menu.file_selection = Some(rule.clone());
        raw.menus.push(file_menu);
        let library = save_library(&dir.0, &raw, &library).unwrap();

        let mut edited = crate::document::Document::from_raw(library.raw.clone()).unwrap();
        edited.config.raw.menus[1].items[0].label = "Prepare slideshow…".into();
        let saved = save_library(&dir.0, &edited.config.raw, &library).unwrap();
        assert_eq!(saved.raw.menus[1].file_selection, Some(rule));
        assert_eq!(saved.raw.menus[1].items[0].label, "Prepare slideshow…");
    }

    #[test]
    fn managed_file_menu_rules_can_change_mode_and_be_cleared() {
        use swirl_daemon::{
            config::{FileKind, RawFileSelection},
            menu_store,
        };

        let dir = Temp::new();
        fs::create_dir(dir.0.join("menus")).unwrap();
        let managed_path = dir.0.join("menus/main.nix.toml");
        let overlay_path = dir.0.join("menus/main.toml");
        let managed = r#"
id = "main"
label = "Managed"
[when]
application = "org.gnome.Nautilus"
[fileSelection]
all = true
[[items]]
id = "terminal"
label = "Terminal"
action = { type = "exec", argv = ["/nix/store/example/bin/terminal"] }
"#;
        fs::write(&managed_path, managed).unwrap();
        fs::write(&overlay_path, "label = 'Custom'\n").unwrap();
        let mut library = menu_store::load(&dir.0).unwrap();
        for (rule, expected) in [
            (
                Some(RawFileSelection {
                    all: false,
                    kinds: vec![FileKind::Image, FileKind::Video],
                }),
                "fileSelection = { all = false, kinds = ['image', 'video'] }",
            ),
            (
                Some(RawFileSelection {
                    all: true,
                    kinds: vec![],
                }),
                "fileSelection = { all = true, kinds = [] }",
            ),
            (None, "fileSelection = false"),
        ] {
            let mut draft = library.raw.clone();
            draft.menus[0].file_selection = rule;
            library = save_library(&dir.0, &draft, &library).unwrap();
            assert_eq!(library.raw, draft);
            let overlay: Table =
                toml::from_str(&fs::read_to_string(&overlay_path).unwrap()).unwrap();
            let expected: Table = toml::from_str(expected).unwrap();
            assert_eq!(overlay["fileSelection"], expected["fileSelection"]);
            assert_eq!(overlay["label"].as_str(), Some("Custom"));
            assert_eq!(overlay.len(), 2);
        }
        assert_eq!(fs::read_to_string(&managed_path).unwrap(), managed);
    }

    #[test]
    fn managed_center_can_change_type_and_be_cleared() {
        let dir = Temp::new();
        fs::create_dir(dir.0.join("menus")).unwrap();
        fs::write(
            dir.0.join("config.nix.toml"),
            "schemaVersion=1\ndefaultMenu='main'",
        )
        .unwrap();
        fs::write(
            dir.0.join("menus/main.nix.toml"),
            r#"
id="main"
label="Main"
center={id="quick",label="Quick",action={type="exec",argv=["true"]}}
[[items]]
id="east"
label="East"
action={type="exec",argv=["true"]}
"#,
        )
        .unwrap();
        let library = swirl_daemon::menu_store::load(&dir.0).unwrap();
        let mut raw = library.raw.clone();
        raw.menus[0].center.as_mut().unwrap().action =
            Some(swirl_daemon::config::RawAction::Open {
                target: "https://example.com".into(),
            });
        let saved = save_library(&dir.0, &raw, &library).unwrap();
        assert_eq!(saved.raw, raw);
        raw.menus[0].center = None;
        assert_eq!(save_library(&dir.0, &raw, &saved).unwrap().raw, raw);
    }

    #[test]
    fn library_overrides_managed_menus_without_replacing_them() {
        let dir = Temp::new();
        fs::create_dir(dir.0.join("menus")).unwrap();
        fs::write(
            dir.0.join("config.nix.toml"),
            "schemaVersion = 1\ndefaultMenu = 'main'\nmenuOrder = ['main', 'second']\n",
        )
        .unwrap();
        let main = "id = 'main'\nlabel = 'Managed main'\n[[items]]\nid = 'terminal'\nlabel = 'Terminal'\n[items.action]\ntype = 'exec'\nargv = ['kitty']\n";
        let second = "id = 'second'\nlabel = 'Managed second'\n[[items]]\nid = 'browser'\nlabel = 'Browser'\n[items.action]\ntype = 'exec'\nargv = ['firefox']\n";
        fs::write(dir.0.join("menus/main.nix.toml"), main).unwrap();
        fs::write(dir.0.join("menus/second.nix.toml"), second).unwrap();

        let library = swirl_daemon::menu_store::load(&dir.0).unwrap();
        let mut raw = library.raw.clone();
        raw.menus[0].label = "Editable main".into();
        raw.menus[0].items[0].label = "Editable terminal".into();
        raw.menus.retain(|menu| menu.id != "second");

        let saved = save_library(&dir.0, &raw, &library).unwrap();
        assert_eq!(saved.raw, raw);
        assert_eq!(
            fs::read_to_string(dir.0.join("menus/main.nix.toml")).unwrap(),
            main
        );
        assert_eq!(
            fs::read_to_string(dir.0.join("menus/second.nix.toml")).unwrap(),
            second
        );
        assert!(dir.0.join("menus/main.toml").is_file());
        assert_eq!(
            fs::read_to_string(dir.0.join("menus/second.toml")).unwrap(),
            "disabled = true\n"
        );
    }
    #[test]
    fn saving_opening_behavior_keeps_managed_items_inherited() {
        use swirl_daemon::{config::RawAction, menu_store};

        let dir = Temp::new();
        fs::create_dir(dir.0.join("menus")).unwrap();
        let settings = dir.0.join("config.nix.toml");
        fs::write(&settings, "[interaction]\nstickyTapMs = 0\n").unwrap();
        let path = dir.0.join("menus/main.nix.toml");
        let managed = "id = 'main'\nlabel = 'Managed'\n\
            [behavior]\nclickRequired = true\n\
            [[items]]\nid = 'terminal'\nlabel = 'Terminal'\n\
            [items.action]\ntype = 'exec'\nargv = ['/nix/store/old-terminal/bin/terminal']\n";
        fs::write(&path, managed).unwrap();
        fs::write(dir.0.join("menus/main.toml"), "label = 'Custom'\n").unwrap();

        let library = menu_store::load(&dir.0).unwrap();
        let mut draft = library.raw.clone();
        draft.menus[0].behavior.release_to_activate = true;
        assert_eq!(save_library(&dir.0, &draft, &library).unwrap().raw, draft);

        let upgraded = managed
            .replace("old-terminal", "new-terminal")
            .replace("clickRequired = true", "clickRequired = false");
        fs::write(&path, upgraded).unwrap();
        fs::write(&settings, "[interaction]\nstickyTapMs = 250\n").unwrap();
        let loaded = menu_store::load(&dir.0).unwrap();
        let menu = &loaded.raw.menus[0];
        assert_eq!(
            menu.items[0].action,
            Some(RawAction::Exec {
                argv: vec!["/nix/store/new-terminal/bin/terminal".into()],
            })
        );
        assert!(!menu.behavior.click_required);
        assert!(menu.behavior.release_to_activate);
        assert_eq!(menu.label, "Custom");
        assert_eq!(loaded.raw.interaction.sticky_tap_ms, 250);
    }

    #[test]
    fn saving_menu_appearance_keeps_a_sparse_override_and_can_restore_global_values() {
        use swirl_daemon::{menu_store, theme::RawGradient};

        let dir = Temp::new();
        fs::create_dir(dir.0.join("menus")).unwrap();
        let path = dir.0.join("menus/main.nix.toml");
        let managed = r##"
id = "main"
label = "Managed"
[theme]
itemRadius = 30
[theme.colors]
item = "#aabbcc"
icon = "#ffffff"
[theme.gradients.item]
type = "linear"
angle = 90
from = "#112233"
to = "#445566"
[[items]]
id = "terminal"
label = "Terminal"
action = { type = "exec", argv = ["kitty"] }
"##;
        fs::write(&path, managed).unwrap();
        fs::write(dir.0.join("config.nix.toml"), "[theme]\nitemRadius = 24\n").unwrap();
        let library = menu_store::load(&dir.0).unwrap();
        let mut draft = library.raw.clone();
        let theme = &mut draft.menus[0].theme;
        theme.item_radius = None;
        theme.colors.item = Some("#ffeecc".into());
        theme.gradients.item = Some(RawGradient::Solid {});
        let saved = save_library(&dir.0, &draft, &library).unwrap();
        assert_eq!(saved.raw, draft);
        let overlay: Table =
            toml::from_str(&fs::read_to_string(dir.0.join("menus/main.toml")).unwrap()).unwrap();
        let theme = overlay["theme"].as_table().unwrap();
        assert_eq!(theme["itemRadius"].as_str(), Some("inherit"));
        assert!(theme["colors"].get("icon").is_none());
        assert_eq!(theme["gradients"]["item"]["type"].as_str(), Some("solid"));
        assert!(theme["gradients"]["item"].get("angle").is_none());
        assert!(!dir.0.join("config.toml").exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), managed);

        fs::write(&path, managed.replace("#ffffff", "#aaaaaa")).unwrap();
        let reloaded = menu_store::load(&dir.0).unwrap();
        assert_eq!(
            reloaded.raw.menus[0].theme.colors.icon.as_deref(),
            Some("#aaaaaa")
        );
        assert_eq!(
            reloaded.raw.menus[0]
                .theme
                .with_fallback(&reloaded.raw.theme)
                .item_radius
                .map(f32::to_bits),
            Some(24.0_f32.to_bits())
        );
    }

    #[test]
    fn saving_global_appearance_can_clear_and_replace_managed_theme_fields() {
        use swirl_daemon::{
            menu_store,
            theme::{GradientSpace, RawGradient},
        };

        let dir = Temp::new();
        let managed = dir.0.join("config.nix.toml");
        fs::write(
            &managed,
            r##"
[theme]
preset = "round"
itemRadius = 30
[theme.gradients.item]
type = "linear"
angle = 90
from = "#112233"
to = "#445566"
"##,
        )
        .unwrap();
        let empty = menu_store::load(&dir.0).unwrap();
        let mut draft = crate::document::Document::new_menu().config.raw;
        draft.theme = empty.raw.theme.clone();
        let initial = save_library(&dir.0, &draft, &empty).unwrap();
        draft.theme.item_radius = None;
        draft.theme.gradients.item = Some(RawGradient::Radial {
            from: "#554433".into(),
            to: "#221100".into(),
            origin: None,
            space: GradientSpace::Screen,
        });
        let saved = save_library(&dir.0, &draft, &initial).unwrap();
        assert_eq!(saved.raw, draft);
        let source = fs::read_to_string(dir.0.join("config.toml")).unwrap();
        assert!(source.contains("itemRadius = \"inherit\""));
        assert!(source.contains("type = \"radial\""));
        assert!(!source.contains("preset ="));
        assert!(!source.contains("angle ="));
    }

    #[test]
    fn atomic_save_backup_and_conflict() {
        let dir = Temp::new();
        let path = dir.0.join("config.toml");
        let source = crate::document::NEW_CONFIG;
        save(&path, source, None).unwrap();
        let updated = source.replace("Main", "Updated");
        save(&path, &updated, Some(source)).unwrap();
        assert_eq!(read(&path).unwrap(), updated);
        assert_eq!(read(&dir.0.join("config.toml.bak")).unwrap(), source);
        assert!(save(&path, source, Some(source)).is_err());
        assert!(save(&path, "invalid", Some(&updated)).is_err());
        assert_eq!(read(&path).unwrap(), updated);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
    }
    #[test]
    fn windows_rejects_device_names_and_case_collisions_before_saving() {
        let directory = Path::new(r"C:\Swirl\menus");
        for name in [
            "CON.toml",
            "aux.test.toml",
            "Lpt9.toml",
            "MENU.toml",
            "x:stream.toml",
            "C:stream.toml",
            "menu.toml:stream.toml",
            r"D:\external.toml",
            r"C:\external.toml",
            r"\external.toml",
            r"\\server\share\other.toml",
            r"\\?\C:\external.toml",
            r"..\other.toml",
            "nested/menu.toml",
        ] {
            let paths = [directory.join("menu.toml"), directory.join(name)];
            assert!(
                check_windows_paths(directory, paths.iter()).is_err(),
                "{name}"
            );
        }
        let paths = [directory.join("main.toml"), directory.join("menu.toml")];
        assert!(check_windows_paths(directory, paths.iter()).is_ok());
    }
    #[cfg(unix)]
    #[test]
    fn symlink_and_backup_symlink_are_never_replaced() {
        let dir = Temp::new();
        let source = crate::document::NEW_CONFIG;
        let target = dir.0.join("original.lua");
        fs::write(&target, source).unwrap();
        let link = dir.0.join("link.lua");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(save(&link, source, Some(source)).is_err());
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let backup = dir.0.join("original.lua.bak");
        std::os::unix::fs::symlink(&target, &backup).unwrap();
        assert!(save(&target, &source.replace("Main", "Next"), Some(source)).is_err());
        assert_eq!(read(&target).unwrap(), source);
    }
}
