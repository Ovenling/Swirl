//! Desktop reservations are independent of the shortcuts inside menu items.
//! Keep the existing Windows shortcuts.toml format for both desktop hosts.
use crate::{config::ValidatedConfig, menu_store};
use ovenling_hotkeys::{KeyChord, Shortcut, settings::Action};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const SHOW: Action = Action {
    name: "show",
    label: "Default menu",
    default: &["Ctrl+Alt+Space"],
};
pub const DRAG: Action = Action {
    name: "drag",
    label: "File drag menu",
    default: &[],
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    Show,
    Drag,
    Named,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    shortcut: KeyChord,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hold: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    drag: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    menu: Option<String>,
}

impl Entry {
    fn group(&self) -> Group {
        if self.drag {
            Group::Drag
        } else if self.menu.is_some() {
            Group::Named
        } else {
            Group::Show
        }
    }

    fn as_shortcut(&self) -> Shortcut<Target> {
        Shortcut {
            action: Target {
                menu: self.menu.clone(),
                hold: self.hold,
                drag: self.drag,
            },
            chord: self.shortcut.clone(),
            description: if self.drag {
                DRAG.label.to_owned()
            } else if let Some(menu) = &self.menu {
                format!("Show {menu}")
            } else {
                SHOW.label.to_owned()
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub menu: Option<String>,
    pub hold: bool,
    pub drag: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    inherit: Vec<Group>,
    bindings: Vec<Entry>,
}

fn parse(text: &str) -> Result<File, String> {
    let file: File = toml::from_str(text).map_err(|_| "Invalid shortcuts.toml")?;
    if file.bindings.iter().any(|key| {
        key.drag && (key.hold || key.menu.is_some()) || file.inherit.contains(&key.group())
    }) {
        return Err("File drag shortcuts cannot hold or name a menu. Inherited groups cannot have overrides.".into());
    }
    validate(&file.bindings, None)?;
    Ok(file)
}

fn validate(
    keys: &[Entry],
    config: Option<&ValidatedConfig>,
) -> Result<Vec<Shortcut<Target>>, String> {
    if let Some(config) = config
        && keys.iter().any(|key| {
            key.menu
                .as_ref()
                .is_some_and(|id| config.menu(id).is_none())
        })
    {
        return Err("Unknown shortcut menu".into());
    }
    let bindings = keys.iter().map(Entry::as_shortcut).collect::<Vec<_>>();
    ovenling_hotkeys::validate_shortcuts(&bindings)?;
    Ok(bindings)
}

fn optional(path: &Path) -> Result<Option<String>, String> {
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Ok(None);
    }
    menu_store::read(path).map(Some)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
    original: File,
    user: File,
    base: Vec<Entry>,
    pub expected: Option<String>,
}

impl Draft {
    /// # Errors
    /// Rejects invalid files, duplicate and unsafe keys.
    pub fn load(root: &Path) -> Result<Self, String> {
        let base = optional(&menu_store::managed_root(root).join("shortcuts.nix.toml"))?;
        let user = optional(&root.join("shortcuts.toml"))?;
        Self::from_layers(base.as_deref(), user)
    }

    fn from_layers(base: Option<&str>, expected: Option<String>) -> Result<Self, String> {
        let base = if let Some(text) = base {
            parse(text)?.bindings
        } else {
            SHOW.keys(&ovenling_hotkeys::settings::Overrides::default())
                .into_iter()
                .map(|shortcut| Entry {
                    shortcut,
                    hold: false,
                    drag: false,
                    menu: None,
                })
                .collect()
        };
        let user = if let Some(text) = &expected {
            parse(text)?
        } else {
            File {
                inherit: vec![Group::Show, Group::Drag, Group::Named],
                bindings: vec![],
            }
        };
        let result = Self {
            original: user.clone(),
            user,
            base,
            expected,
        };
        validate(&result.effective(), None)?;
        Ok(result)
    }

    fn effective(&self) -> Vec<Entry> {
        self.resolve(&self.user)
    }

    fn resolve(&self, layer: &File) -> Vec<Entry> {
        layer
            .bindings
            .iter()
            .chain(
                self.base
                    .iter()
                    .filter(|key| layer.inherit.contains(&key.group())),
            )
            .cloned()
            .collect()
    }

    /// # Errors
    /// Names conflicting default, drag or individual menu bindings in the draft.
    pub fn check_recording(
        &self,
        key: &KeyChord,
    ) -> Result<ovenling_hotkeys::ShortcutCheck, String> {
        if let Some(owner) = self.effective().iter().find(|entry| &entry.shortcut == key) {
            return Err(format!(
                "{key} is already assigned to {}.",
                owner.as_shortcut().description
            ));
        }
        if self
            .resolve(&self.original)
            .iter()
            .any(|entry| &entry.shortcut == key)
        {
            return Ok(ovenling_hotkeys::ShortcutCheck::owned());
        }
        ovenling_hotkeys::ShortcutCheck::start("ing.ovenl.swirl", "Swirl", key)
    }

    #[must_use]
    pub fn dirty(&self) -> bool {
        self.user != self.original
    }

    #[must_use]
    pub fn inherited(&self, group: Group) -> (bool, Vec<KeyChord>) {
        (
            self.user.inherit.contains(&group),
            self.base
                .iter()
                .filter(|k| k.group() == group)
                .map(|k| k.shortcut.clone())
                .collect(),
        )
    }
    #[must_use]
    pub fn keys(&self, group: Group) -> Vec<KeyChord> {
        self.effective()
            .into_iter()
            .filter(|key| key.group() == group)
            .map(|key| key.shortcut)
            .collect()
    }

    #[must_use]
    pub fn hold(&self) -> bool {
        self.effective()
            .iter()
            .any(|key| key.group() == Group::Show && key.hold)
    }

    /// Replace only one group. Preserve modes of unchanged combinations.
    pub fn edit(&mut self, group: Group, keys: Option<Vec<KeyChord>>, hold: Option<bool>) {
        let current = self.effective();
        let default_hold = self.hold();
        self.user.bindings.retain(|key| key.group() != group);
        self.user.inherit.retain(|g| *g != group);
        if let Some(keys) = keys {
            for shortcut in keys {
                let original = current
                    .iter()
                    .find(|key| key.shortcut == shortcut && key.group() == group);
                let hold = group == Group::Show
                    && hold.unwrap_or_else(|| original.map_or(default_hold, |key| key.hold));
                self.user.bindings.push(Entry {
                    shortcut,
                    hold,
                    drag: group == Group::Drag,
                    menu: None,
                });
            }
        } else {
            self.user.inherit.push(group);
        }
        self.user.inherit.sort_by_key(|g| *g as u8);
    }

    /// # Errors
    /// Reports conflicting assignments across the entire draft.
    pub fn validate_keys(&self) -> Result<(), String> {
        validate(&self.effective(), None).map(drop)
    }

    /// # Errors
    /// Refuses to save duplicate assignments or a target that no longer exists.
    pub fn source(&self, config: &ValidatedConfig) -> Result<String, String> {
        validate(&self.effective(), Some(config))?;
        toml::to_string_pretty(&self.user).map_err(|e| e.to_string())
    }

    pub fn discard(&mut self) {
        self.user.clone_from(&self.original);
    }

    pub fn mark_saved(&mut self, source: String) {
        self.original.clone_from(&self.user);
        self.expected = Some(source);
    }
}

/// # Errors
/// Reports invalid shortcut files and unknown menu IDs.
pub fn load(root: &Path, config: &ValidatedConfig) -> Result<Vec<Shortcut<Target>>, String> {
    validate(&Draft::load(root)?.effective(), Some(config))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn global_shortcuts_check_conflicts_and_drag_combinations() {
        let text = "[[bindings]]\nshortcut='Ctrl+Alt+Space'\nhold=true\n[[bindings]]\nshortcut='Ctrl+Alt+D'\ndrag=true";
        assert!(parse(text).is_ok());
        assert!(parse(&text.replace("Ctrl+Alt+D", "Ctrl+Alt+Space")).is_err());
        assert!(parse(&text.replace("Ctrl+Alt+D", "D")).is_err());
        assert!(parse(&text.replace("drag=true", "drag=true\nhold=true")).is_err());
    }

    #[test]
    fn editor_preserves_named_bindings_and_mixed_hold_modes() {
        let text = "[[bindings]]\nshortcut='F6'\nmenu='custom'\nhold=true\n\
                    [[bindings]]\nshortcut='F7'\nhold=true\n\
                    [[bindings]]\nshortcut='F8'";
        let mut draft = Draft::from_layers(None, Some(text.into())).unwrap();
        let mut show = draft.keys(Group::Show);
        show.push("F9".parse().unwrap());
        draft.edit(Group::Show, Some(show), None);
        draft.edit(Group::Drag, Some(vec!["F5".parse().unwrap()]), None);
        let saved = parse(&toml::to_string(&draft.user).unwrap()).unwrap();
        assert_eq!(saved.bindings[0].menu.as_deref(), Some("custom"));
        assert!(saved.bindings[0].hold && saved.bindings[1].hold);
        assert!(!saved.bindings[2].hold);
        assert!(saved.bindings[4].drag && !saved.bindings[4].hold);
    }

    #[test]
    fn default_menu_and_drag_are_independently_inherited() {
        let mut draft = Draft::from_layers(None, None).unwrap();
        assert_eq!(draft.keys(Group::Show)[0].to_string(), "Ctrl+Alt+Space");
        assert!(draft.keys(Group::Drag).is_empty());
        draft.edit(Group::Show, Some(vec![]), None);
        draft.edit(Group::Drag, Some(vec!["F8".parse().unwrap()]), None);
        let source = toml::to_string(&draft.user).unwrap();
        let mut draft =
            Draft::from_layers(Some("[[bindings]]\nshortcut='F7'\nhold=true"), Some(source))
                .unwrap();
        assert!(draft.keys(Group::Show).is_empty());
        draft.edit(Group::Show, None, None);
        assert!(draft.hold());
        assert_eq!(draft.keys(Group::Show)[0].to_string(), "F7");
        assert_eq!(draft.keys(Group::Drag)[0].to_string(), "F8");
    }
}
