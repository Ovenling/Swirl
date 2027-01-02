use super::Selection;
use super::{EditorApp, Icon, ItemTab};
use crate::storage::SaveError;
use egui::{Color32, RichText};
use swirl_core::menu::ValidationError as V;
use swirl_daemon::config::{ConfigError, RawConfig, RawItem};

pub(super) fn breadcrumb(selection: &Selection, raw: &RawConfig) -> String {
    let menu = &raw.menus[selection.menu];
    let mut parts = vec![format!("{} [{}]", menu.label, menu.id)];
    let mut items = &menu.items;
    for index in &selection.items {
        let item = &items[*index];
        parts.push(format!("{} [{}]", item.label, item.id));
        if let Some(children) = &item.children {
            items = children;
        }
    }
    if selection.center {
        parts.push("Center".into());
    }
    parts.join(" › ")
}
fn matches_center(
    center: Option<&RawItem>,
    id: Option<&str>,
    location: Option<&String>,
    menu_id: &str,
) -> bool {
    center.is_some_and(|item| {
        id == Some(&item.id)
            || location.is_some_and(|loc| *loc == format!("item {:?} in menu {menu_id:?}", item.id))
    })
}
fn find(
    items: &[RawItem],
    selection: &mut Selection,
    id: Option<&str>,
    location: Option<&String>,
    menu_id: &str,
) -> Option<Selection> {
    for (index, item) in items.iter().enumerate() {
        selection.items.push(index);
        if matches_center(item.center.as_deref(), id, location, menu_id) {
            selection.center = true;
            return Some(selection.clone());
        }
        if id == Some(item.id.as_str())
            || location.is_some_and(|loc| *loc == format!("item {:?} in menu {menu_id:?}", item.id))
        {
            return Some(selection.clone());
        }
        if let Some(children) = &item.children
            && let Some(found) = find(children, selection, id, location, menu_id)
        {
            return Some(found);
        }
        selection.items.pop();
    }
    None
}

fn menu_target(raw: &RawConfig, menu: usize, error: &V) -> Option<Selection> {
    let owner = &raw.menus[menu];
    let mut selection = Selection {
        menu,
        ..Selection::default()
    };
    let id = match error {
        V::InvalidIcon { id, path, .. }
        | V::InvalidExec { id, path, .. }
        | V::InvalidDesktopEntry { id, path, .. }
        | V::InvalidOpen { id, path, .. }
            if path.indices().is_empty() =>
        {
            id
        }
        V::DuplicateAngle { duplicate_id, .. } => duplicate_id,
        V::BlankId { path }
        | V::TooManyChildren { path, .. }
        | V::InvalidIcon { path, .. }
        | V::InvalidExec { path, .. }
        | V::InvalidDesktopEntry { path, .. }
        | V::InvalidOpen { path, .. }
        | V::MaximumDepthExceeded { path, .. }
        | V::DuplicateId {
            duplicate_path: path,
            ..
        } => {
            selection.items = path.indices().to_vec();
            return Some(selection);
        }
        _ => return Some(selection),
    };
    if matches_center(owner.center.as_deref(), Some(id), None, &owner.id) {
        selection.center = true;
        return Some(selection);
    }
    find(&owner.items, &mut selection, Some(id), None, &owner.id)
}

pub(super) fn target(error: &ConfigError, raw: &RawConfig) -> Option<Selection> {
    let id = match error {
        ConfigError::ItemAction {
            menu_id,
            item_path,
            item_id,
            ..
        } => {
            let mut selection = Selection {
                center: true,
                menu: raw.menus.iter().position(|menu| &menu.id == menu_id)?,
                items: item_path.clone(),
            };
            selection.center = selection
                .item(raw)
                .is_some_and(|center| &center.id == item_id);
            return Some(selection);
        }
        ConfigError::InvalidShortcut { item_id, .. }
        | ConfigError::DuplicateShortcut { item_id, .. }
        | ConfigError::InvalidAngle { item_id }
        | ConfigError::ActionChildrenConflict { item_id }
        | ConfigError::InvalidCenter { item_id }
        | ConfigError::InvalidFileMenuAction { item_id, .. }
        | ConfigError::MissingActionOrChildren { item_id } => Some(item_id.as_str()),
        ConfigError::InvalidFileSelection { menu_id } => {
            return Some(Selection {
                center: false,
                menu: raw.menus.iter().position(|menu| &menu.id == menu_id)?,
                items: vec![],
            });
        }
        ConfigError::InvalidMenu { menu_id, source } => {
            let menu = raw.menus.iter().position(|m| &m.id == menu_id)?;
            return menu_target(raw, menu, source);
        }
        _ => None,
    };
    let location = match error {
        ConfigError::InvalidStableId { location, .. }
        | ConfigError::DuplicateStableId {
            duplicate_location: location,
            ..
        }
        | ConfigError::BlankLabel { location }
        | ConfigError::LabelHasSurroundingWhitespace { location }
        | ConfigError::LabelContainsControl { location }
        | ConfigError::LabelTooLong { location, .. } => Some(location),
        _ => None,
    };
    for (menu, raw_menu) in raw.menus.iter().enumerate() {
        if matches_center(raw_menu.center.as_deref(), id, location, &raw_menu.id) {
            return Some(Selection {
                center: true,
                menu,
                items: vec![],
            });
        }
        if location.is_some_and(|location| *location == format!("menu {:?}", raw_menu.id)) {
            return Some(Selection {
                center: false,
                menu,
                items: vec![],
            });
        }
        if let Some(found) = find(
            &raw_menu.items,
            &mut Selection {
                center: false,
                menu,
                items: vec![],
            },
            id,
            location,
            &raw_menu.id,
        ) {
            return Some(found);
        }
    }
    None
}

pub(super) fn tab(error: Option<&ConfigError>) -> ItemTab {
    match error {
        Some(
            ConfigError::InvalidAngle { .. }
            | ConfigError::InvalidMenu {
                source: V::DuplicateAngle { .. },
                ..
            },
        ) => ItemTab::Placement,
        Some(
            ConfigError::InvalidStableId { .. }
            | ConfigError::DuplicateStableId { .. }
            | ConfigError::InvalidMenu {
                source: V::BlankId { .. } | V::DuplicateId { .. },
                ..
            },
        ) => ItemTab::Advanced,
        _ => ItemTab::Action,
    }
}

pub(super) fn color(ui: &egui::Ui) -> Color32 {
    if ui.visuals().dark_mode {
        Color32::from_rgb(255, 133, 122)
    } else {
        Color32::from_rgb(171, 40, 34)
    }
}

pub(super) struct SaveFailure {
    title: &'static str,
    summary: String,
    details: String,
}
impl SaveFailure {
    pub(super) fn new(title: &'static str, error: SaveError) -> Self {
        use std::io::ErrorKind;
        let hint = match &error {
            SaveError::Io(e) if e.kind() == ErrorKind::StorageFull => {
                Some("Disk is full. Free up space and try again.")
            }
            SaveError::Io(e) if e.kind() == ErrorKind::PermissionDenied => {
                Some("Check write permissions and try again.")
            }
            _ => None,
        };
        let details = error.message();
        Self {
            title,
            summary: hint.unwrap_or(&details).into(),
            details,
        }
    }
}

impl EditorApp {
    pub(super) fn error_footer(&mut self, ctx: &egui::Context) {
        let invalid = self.validation.is_some();
        let retry = !invalid && self.save_failure.is_some();
        let Some(details) = self
            .validation
            .as_ref()
            .or_else(|| self.save_failure.as_ref().map(|e| &e.details))
            .or(self.error.as_ref())
            .cloned()
        else {
            self.error_details = false;
            return;
        };
        let mut frame = ovenling_ui::footer_surface(ctx.style().visuals.dark_mode);
        if retry {
            frame.fill = if ctx.style().visuals.dark_mode {
                Color32::from_rgb(49, 32, 34)
            } else {
                Color32::from_rgb(255, 237, 235)
            };
        }
        egui::TopBottomPanel::bottom("editor-error")
            .frame(frame)
            .show(ctx, |ui| {
                if self.error_details {
                    egui::ScrollArea::vertical()
                        .max_height(100.)
                        .show(ui, |ui| {
                            ui.label(&details);
                            ovenling_ui::error_actions(ui, &details, false);
                        });
                }
                ui.horizontal(|ui| {
                    ui.label(Icon::Alert.text().color(color(ui)));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if invalid {
                            if let Some(target) = &self.validation_target
                                && ui.button("Show item").clicked()
                            {
                                self.settings_page = None;
                                self.tree_filter.clear();
                                self.choose(target.clone());
                                self.item_tab = self.validation_tab;
                                self.reveal_selection = true;
                            }
                        } else if retry {
                            let clicked = ui
                                .scope(|ui| {
                                    ui.visuals_mut().override_text_color = Some(Color32::BLACK);
                                    ui.add(
                                        Icon::Reset.button("Retry save").fill(ovenling_ui::ACCENT),
                                    )
                                    .clicked()
                                })
                                .inner;
                            if clicked {
                                self.save();
                            }
                        } else if ui.add(Icon::Close.button("Dismiss").frame(false)).clicked() {
                            self.error = None;
                        }
                        if ui.selectable_label(self.error_details, "Details").clicked() {
                            self.error_details = !self.error_details;
                        }
                        let layout = if retry {
                            egui::Layout::top_down(egui::Align::Min)
                        } else {
                            egui::Layout::left_to_right(egui::Align::Center)
                        };
                        ui.with_layout(layout, |ui| {
                            if invalid {
                                let label = self.validation_target.as_ref().map_or_else(
                                    || "Invalid settings".to_owned(),
                                    |t| {
                                        format!(
                                            "Error in {}",
                                            self.document.config.raw.menus[t.menu].label
                                        )
                                    },
                                );
                                ui.add(
                                    egui::Label::new(RichText::new(label).color(color(ui)))
                                        .truncate(),
                                );
                            } else if let Some(failure) = &self.save_failure {
                                ui.strong(failure.title);
                                ui.add(egui::Label::new(&failure.summary).truncate());
                            } else {
                                ui.add(egui::Label::new(&details).truncate());
                            }
                        });
                    });
                });
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swirl_daemon::config::{RawAction, RawInputStep, ValidatedConfig};
    #[test]
    fn nested_invalid_macro_has_breadcrumb_and_exact_target() {
        let mut raw: RawConfig = toml::from_str(crate::document::NEW_CONFIG).unwrap();
        let mut child = raw.menus[0].items.remove(0);
        child.id = "broken-macro".into();
        child.label = "Broken macro".into();
        child.action = Some(RawAction::Macro {
            steps: vec![RawInputStep::KeyUp { key: "a".into() }],
        });
        raw.menus[0].items[0].action = None;
        raw.menus[0].items[0].children = Some(vec![child]);
        let error = ValidatedConfig::parse(&toml::to_string(&raw).unwrap()).unwrap_err();
        assert!(error.to_string().contains("broken-macro"));
        let selection = target(&error, &raw).unwrap();
        assert_eq!(selection.items, [0, 0]);
        assert!(breadcrumb(&selection, &raw).contains("Broken macro [broken-macro]"));
    }
    #[test]
    fn duplicate_id_selects_second_item_by_path() {
        let mut raw: RawConfig = toml::from_str(crate::document::NEW_CONFIG).unwrap();
        raw.menus[0].items[1].id = raw.menus[0].items[0].id.clone();
        // Domain validation carries the exact path even for ambiguous IDs.
        let menu = swirl_core::menu::Menu::new(
            "main",
            vec![
                swirl_core::menu::MenuItem::leaf(
                    "same",
                    "One",
                    swirl_core::menu::Action::exec(["true"]),
                ),
                swirl_core::menu::MenuItem::leaf(
                    "same",
                    "Two",
                    swirl_core::menu::Action::exec(["true"]),
                ),
            ],
        );
        let error = ConfigError::InvalidMenu {
            menu_id: raw.menus[0].id.clone(),
            source: menu.validate().unwrap_err(),
        };
        assert_eq!(target(&error, &raw).unwrap().items, [1]);
    }
}
