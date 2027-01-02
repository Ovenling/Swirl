//! Typed TOML document and reversible structural edits. No user code is evaluated.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use swirl_daemon::{
    config::{RawAction, RawConfig, RawItem, RawMenu},
    script::EditorConfig,
};
#[cfg(windows)]
pub const NEW_CONFIG: &str = r#"schemaVersion = 1
defaultMenu = "main"
[[menus]]
id = "main"
label = "Main"
[[menus.items]]
id = "browser"
label = "Browser"
icon = "lucide:globe"
[menus.items.action]
type = "open"
target = "https://ovenl.ing"
[[menus.items]]
id = "files"
label = "Files"
[menus.items.action]
type = "exec"
argv = ["explorer.exe"]
[[menus.items]]
id = "terminal"
label = "Terminal"
[menus.items.action]
type = "exec"
argv = ["cmd.exe"]
"#;
#[cfg(unix)]
pub const NEW_CONFIG: &str = r#"schemaVersion = 1
defaultMenu = "main"
[[menus]]
id = "main"
label = "Main"
[[menus.items]]
id = "browser"
label = "Browser"
icon = "web-browser"
[menus.items.action]
type = "exec"
argv = ["firefox"]
[[menus.items]]
id = "files"
label = "Files"
[menus.items.action]
type = "open"
target = "/"
[[menus.items]]
id = "terminal"
label = "Terminal"
[menus.items.action]
type = "exec"
argv = ["kitty"]
"#;
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
pub enum Segment {
    Field(String),
    Index(usize),
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
pub struct DataPath(pub Vec<Segment>);

impl DataPath {
    #[must_use]
    pub fn field(&self, name: &str) -> Self {
        let mut path = self.clone();
        path.0.push(Segment::Field(if name == "default_menu" {
            "defaultMenu".into()
        } else {
            name.into()
        }));
        path
    }
    /// Indexes are zero based throughout the typed document.
    #[must_use]
    pub fn index(&self, index: usize) -> Self {
        let mut path = self.clone();
        path.0.push(Segment::Index(index));
        path
    }
    #[must_use]
    pub fn menu(index: usize) -> Self {
        Self::default().field("menus").index(index)
    }
    #[must_use]
    pub fn parent(&self) -> Self {
        Self(self.0[..self.0.len().saturating_sub(1)].to_vec())
    }
    #[must_use]
    pub fn position(&self) -> Option<usize> {
        if let Some(Segment::Index(i)) = self.0.last() {
            Some(*i)
        } else {
            None
        }
    }
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub enum Edit {
    Set {
        path: DataPath,
        value: String,
    },
    Insert {
        parent: DataPath,
        index: usize,
        value: String,
    },
    Remove {
        path: DataPath,
    },
    /// Destination index is measured after removal when moving within one table.
    Move {
        path: DataPath,
        parent: DataPath,
        index: usize,
    },
    Duplicate {
        path: DataPath,
        ids: BTreeMap<String, String>,
    },
}

impl Edit {
    /// Serializes a typed field value for an undoable edit.
    /// # Errors
    /// Returns a serialization error for unsupported values.
    pub fn set(path: DataPath, value: &impl Serialize) -> Result<Self, String> {
        Ok(Self::Set {
            path,
            value: literal(value)?,
        })
    }
}

/// # Errors
/// Returns serialization errors.
pub fn literal(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| e.to_string())
}
pub struct Document {
    pub config: EditorConfig,
    undo: Vec<RawConfig>,
    redo: Vec<RawConfig>,
    group: Option<(String, Instant)>,
    saved: RawConfig,
    starter: bool,
    pub revision: u64,
    pub(crate) edit_group: u64,
}
impl Document {
    /// # Errors
    /// Rejects invalid TOML or schema data.
    pub fn from_source(source: &str) -> Result<Self, String> {
        let raw = toml::from_str(source).map_err(|e| format!("Invalid TOML: {e}"))?;
        Self::from_raw(raw)
    }
    /// # Errors
    /// Returns TOML serialization errors.
    pub fn from_raw(raw: RawConfig) -> Result<Self, String> {
        toml::to_string_pretty(&raw).map_err(|e| e.to_string())?;
        Ok(Self {
            saved: raw.clone(),
            starter: false,
            config: EditorConfig {
                raw,
                dynamic_menus: std::collections::HashSet::new(),
            },
            undo: vec![],
            redo: vec![],
            group: None,
            edit_group: 0,
            revision: 0,
        })
    }
    /// # Panics
    /// Only if the built-in TOML template is invalid.
    #[must_use]
    pub fn new_menu() -> Self {
        let mut d = Self::from_source(NEW_CONFIG).expect("valid TOML template");
        d.starter = true;
        d
    }
    /// # Errors
    /// Returns TOML serialization errors.
    pub fn source(&self) -> Result<String, String> {
        toml::to_string_pretty(&self.config.raw).map_err(|e| e.to_string())
    }
    #[must_use]
    pub fn dirty(&self) -> bool {
        self.starter || self.modified()
    }
    pub(crate) fn modified(&self) -> bool {
        self.config.raw != self.saved
    }
    pub(crate) fn checkpoint(&mut self, starter: bool) {
        self.saved.clone_from(&self.config.raw);
        self.starter = starter;
        self.finish_group();
    }
    pub(crate) fn discard(&mut self) {
        self.replace(self.saved.clone(), None);
    }
    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    /// # Errors
    /// Rejects invalid paths, cyclic moves and undecodable edits without changing the document.
    pub fn apply(&mut self, edits: Vec<Edit>, group: Option<String>) -> Result<(), String> {
        // Typing and dragging usually change one field. Decode only the
        // affected menu and keep the whole-document path for atomic batches.
        if let [Edit::Set { path, value }] = edits.as_slice()
            && let [Segment::Field(name), Segment::Index(index), field @ ..] = path.0.as_slice()
            && name == "menus"
        {
            let menu = self
                .config
                .raw
                .menus
                .get(*index)
                .ok_or("Invalid edit path")?;
            let mut data = serde_json::to_value(menu).map_err(|e| e.to_string())?;
            set(&mut data, field, value)?;
            let next: RawMenu = serde_json::from_value(data).map_err(|e| e.to_string())?;
            if *menu != next {
                self.record_change(group);
                self.config.raw.menus[*index] = next;
            }
            return Ok(());
        }
        let mut value = serde_json::to_value(&self.config.raw).map_err(|e| e.to_string())?;
        for edit in edits {
            apply_edit(&mut value, edit)?;
        }
        let raw: RawConfig = serde_json::from_value(value).map_err(|e| e.to_string())?;
        self.replace(raw, group);
        Ok(())
    }

    pub(crate) fn finish_group(&mut self) {
        self.group = None;
    }
    pub(crate) fn replace(&mut self, raw: RawConfig, group: Option<String>) {
        if raw == self.config.raw {
            return;
        }
        self.record_change(group);
        self.config.raw = raw;
    }
    fn record_change(&mut self, group: Option<String>) {
        let continues = group
            .as_ref()
            .zip(self.group.as_ref())
            .is_some_and(|(a, (b, t))| a == b && t.elapsed() < Duration::from_secs(1));
        if !continues {
            self.edit_group += 1;
            self.undo.push(self.config.raw.clone());
            if self.undo.len() > 100 {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
        self.group = group.map(|g| (g, Instant::now()));
        self.revision += 1;
    }
    /// # Errors
    /// Reserved for restoration errors; typed snapshots currently restore infallibly.
    pub fn undo(&mut self) -> Result<(), String> {
        self.travel(false);
        Ok(())
    }
    /// # Errors
    /// Reserved for restoration errors; typed snapshots currently restore infallibly.
    pub fn redo(&mut self) -> Result<(), String> {
        self.travel(true);
        Ok(())
    }
    fn travel(&mut self, forward: bool) {
        let history = if forward {
            &mut self.redo
        } else {
            &mut self.undo
        };
        if let Some(raw) = history.pop() {
            let old = std::mem::replace(&mut self.config.raw, raw);
            if forward {
                self.undo.push(old);
            } else {
                self.redo.push(old);
            }
            self.group = None;
            self.revision += 1;
        }
    }
    #[must_use]
    pub fn unique_id(&self, stem: &str) -> String {
        let mut ids = vec![];
        for menu in &self.config.raw.menus {
            ids.push(menu.id.as_str());
            if let Some(c) = &menu.center {
                ids.push(&c.id);
            }
            collect_ids(&menu.items, &mut ids);
        }
        (1..=ids.len() + 1)
            .map(|i| format!("{stem}-{i}"))
            .find(|id| !ids.contains(&id.as_str()))
            .unwrap_or_default()
    }
    #[must_use]
    pub fn duplicate_ids(&self, item: &RawItem) -> BTreeMap<String, String> {
        let mut ids = vec![item.id.as_str()];
        if let Some(c) = &item.center {
            ids.push(&c.id);
        }
        if let Some(children) = &item.children {
            collect_ids(children, &mut ids);
        }
        ids.into_iter()
            .map(|id| (id.into(), self.unique_id(&format!("{id}-copy"))))
            .collect()
    }
}

fn collect_ids<'a>(items: &'a [RawItem], ids: &mut Vec<&'a str>) {
    for item in items {
        ids.push(&item.id);
        if let Some(c) = &item.center {
            ids.push(&c.id);
        }
        if let Some(children) = &item.children {
            collect_ids(children, ids);
        }
    }
}

#[must_use]
pub(crate) fn default_program() -> &'static str {
    if cfg!(windows) { "notepad.exe" } else { "true" }
}
#[must_use]
pub fn new_item(id: String, folder: bool) -> RawItem {
    RawItem {
        center: None,
        id,
        label: if folder { "New folder" } else { "New action" }.into(),
        icon: Some(
            match (cfg!(windows), folder) {
                (true, true) => "lucide:folder",
                (true, false) => "lucide:play",
                (false, true) => "folder",
                (false, false) => "system-run",
            }
            .into(),
        ),
        angle: None,
        shortcut: None,
        action: if folder {
            None
        } else {
            Some(RawAction::Exec {
                argv: vec![default_program().into()],
            })
        },
        children: folder.then(Vec::new),
    }
}
#[must_use]
pub fn new_menu(id: String, item_id: String) -> RawMenu {
    RawMenu {
        center: None,
        id,
        label: "New menu".into(),
        behavior: swirl_daemon::config::MenuBehavior::default(),
        theme: swirl_daemon::theme::RawTheme::default(),
        when: None,
        file_selection: None,
        items: vec![new_item(item_id, false)],
    }
}

fn at<'a>(root: &'a mut Value, path: &[Segment]) -> Result<&'a mut Value, String> {
    let mut value = root;
    for segment in path {
        value = match segment {
            Segment::Field(k) => value.get_mut(k),
            Segment::Index(i) => value.get_mut(*i),
        }
        .ok_or("Invalid edit path")?;
    }
    Ok(value)
}
fn set(root: &mut Value, path: &[Segment], value: &str) -> Result<(), String> {
    let value = serde_json::from_str(value).map_err(|e| e.to_string())?;
    match path {
        [parent @ .., Segment::Field(key)] => {
            at(root, parent)?
                .as_object_mut()
                .ok_or("Expected object")?
                .insert(key.clone(), value);
        }
        _ => *at(root, path)? = value,
    }
    Ok(())
}
fn array<'a>(root: &'a mut Value, path: &DataPath) -> Result<&'a mut Vec<Value>, String> {
    at(root, &path.0)?
        .as_array_mut()
        .ok_or("Expected array".into())
}
fn insert(root: &mut Value, path: &DataPath, index: usize, value: Value) -> Result<(), String> {
    let list = array(root, path)?;
    if index > list.len() {
        return Err("Invalid insertion index".into());
    }
    list.insert(index, value);
    Ok(())
}
fn remove(root: &mut Value, path: &DataPath) -> Result<Value, String> {
    let list = array(root, &path.parent())?;
    let i = path.position().ok_or("Expected index")?;
    if i >= list.len() {
        return Err("Invalid removal index".into());
    }
    Ok(list.remove(i))
}
fn apply_edit(root: &mut Value, edit: Edit) -> Result<(), String> {
    match edit {
        Edit::Set { path, value } => set(root, &path.0, &value),
        Edit::Insert {
            parent,
            index,
            value,
        } => insert(
            root,
            &parent,
            index,
            serde_json::from_str(&value).map_err(|e| e.to_string())?,
        ),
        Edit::Remove { path } => remove(root, &path).map(|_| ()),
        Edit::Move {
            path,
            mut parent,
            index,
        } => {
            if parent.0.starts_with(&path.0) {
                return Err("Cannot move a folder into itself".into());
            }
            let value = remove(root, &path)?;
            let base = path.parent();
            if parent.0.starts_with(&base.0)
                && let Some(Segment::Index(i)) = parent.0.get_mut(base.0.len())
                && *i > path.position().ok_or("Expected index")?
            {
                *i -= 1;
            }
            insert(root, &parent, index, value)
        }
        Edit::Duplicate { path, ids } => {
            fn rename(value: &mut Value, ids: &BTreeMap<String, String>) {
                match value {
                    Value::Object(map) => {
                        if let Some(id) = map
                            .get("id")
                            .and_then(Value::as_str)
                            .and_then(|id| ids.get(id))
                            .cloned()
                        {
                            map.insert("id".into(), Value::String(id));
                        }
                        for v in map.values_mut() {
                            rename(v, ids);
                        }
                    }
                    Value::Array(list) => {
                        for v in list {
                            rename(v, ids);
                        }
                    }
                    _ => {}
                }
            }
            let mut value = at(root, &path.0)?.clone();
            rename(&mut value, &ids);
            if let Some(map) = value.as_object_mut() {
                map.remove("angle");
            }
            insert(
                root,
                &path.parent(),
                path.position().ok_or("Expected index")? + 1,
                value,
            )
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn toml_edits_roundtrip_and_undo() {
        let mut d = Document::new_menu();
        let before = d.source().unwrap();
        d.apply(
            vec![Edit::set(DataPath::menu(0).field("label"), &"Changed").unwrap()],
            None,
        )
        .unwrap();
        let after = d.source().unwrap();
        assert!(after.contains("Changed"));
        assert_eq!(
            Document::from_source(&after).unwrap().source().unwrap(),
            after
        );
        d.undo().unwrap();
        assert_eq!(d.source().unwrap(), before);
        d.redo().unwrap();
        assert_eq!(d.source().unwrap(), after);
    }
    #[test]
    fn grouped_menu_field_changes_keep_history_and_other_menus_intact() {
        let mut d = Document::new_menu();
        d.config
            .raw
            .menus
            .push(new_menu("other".into(), "other-item".into()));
        let before = d.config.raw.clone();
        let label = DataPath::menu(1).field("items").index(0).field("label");
        for text in ["X", "XY", "XY"] {
            d.apply(
                vec![Edit::set(label.clone(), &text).unwrap()],
                Some("label".into()),
            )
            .unwrap();
        }
        let after = d.config.raw.clone();
        assert_eq!(after.menus[0], before.menus[0]);
        assert_eq!(after.menus[1].items[0].label, "XY");
        assert_eq!(d.revision, 2);
        assert_eq!(d.edit_group, 1);
        d.undo().unwrap();
        assert_eq!(d.config.raw, before);
        assert!(!d.can_undo());

        // Neither a bad field type nor a failed batch may spoil the redo.
        let invalid = Edit::set(label, &42).unwrap();
        assert!(d.apply(vec![invalid.clone()], None).is_err());
        let valid = Edit::set(DataPath::menu(0).field("label"), &"Changed").unwrap();
        assert!(d.apply(vec![valid, invalid], None).is_err());
        assert_eq!(d.config.raw, before);
        assert_eq!(d.revision, 3);
        d.redo().unwrap();
        assert_eq!(d.config.raw, after);
    }

    #[test]
    fn moving_into_a_later_folder_retains_destination_identity() {
        let mut d = Document::new_menu();
        let mut folder = new_item("folder".into(), true);
        folder.children = Some(vec![new_item("child".into(), false)]);
        d.config.raw.menus[0].items.push(folder);
        let items = DataPath::menu(0).field("items");
        d.apply(
            vec![Edit::Move {
                path: items.index(0),
                parent: items.index(3).field("children"),
                index: 1,
            }],
            None,
        )
        .unwrap();
        assert_eq!(d.config.raw.menus[0].items[2].id, "folder");
        assert_eq!(
            d.config.raw.menus[0].items[2].children.as_ref().unwrap()[1].id,
            "browser"
        );
        let source = d.source().unwrap();
        assert_eq!(
            Document::from_source(&source).unwrap().config.raw,
            d.config.raw
        );
    }
    #[test]
    fn recorded_macro_and_transparent_theme_roundtrip_in_toml() {
        let mut d = Document::new_menu();
        let action = RawAction::Macro {
            steps: vec![
                swirl_daemon::config::RawInputStep::Hotkey {
                    keys: "Ctrl+c".into(),
                },
                swirl_daemon::config::RawInputStep::Delay { ms: 16 },
                swirl_daemon::config::RawInputStep::Hotkey {
                    keys: "Ctrl+v".into(),
                },
            ],
        };
        d.apply(
            vec![
                Edit::set(
                    DataPath::menu(0).field("items").index(0).field("action"),
                    &action,
                )
                .unwrap(),
            ],
            None,
        )
        .unwrap();
        d.config.raw.theme.gradients.item = Some(swirl_daemon::theme::RawGradient::Linear {
            from: "#112233ff".into(),
            to: "#11223300".into(),
            angle: 30.0,
            space: swirl_daemon::theme::GradientSpace::default(),
            origin: None,
        });
        let restored = Document::from_source(&d.source().unwrap()).unwrap();
        assert_eq!(restored.config.raw, d.config.raw);
        restored.config.validate().unwrap();
    }
    #[test]
    fn rejects_lua_and_cycles() {
        assert!(Document::from_source("return {}").is_err());
        let mut d = Document::new_menu();
        let before = d.source().unwrap();
        let path = DataPath::menu(0).field("items").index(0);
        assert!(
            d.apply(
                vec![Edit::Move {
                    parent: path.field("children"),
                    path,
                    index: 0
                }],
                None
            )
            .is_err()
        );
        assert_eq!(d.source().unwrap(), before);
    }
}
