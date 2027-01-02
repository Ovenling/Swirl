use super::{EditorApp, Icon, Selection};
use crate::document::{DataPath, Edit, literal, new_item, new_menu};
use swirl_daemon::config::{RawItem, RawMenu};

// At the breakpoint the inspector and both lists leave about 380 points for the preview.
const SPLIT_WIDTH: f32 = 1120.;
const MIN_MENUS: f32 = 140.;
const MIN_ITEMS: f32 = 190.;
const SIDEBAR_INSET: i8 = 12;
const STRUCTURE_MENU_WIDTH: f32 = 216.0;

pub(super) fn show_structure_menu(popup: egui::Popup<'_>, contents: impl FnOnce(&mut egui::Ui)) {
    let frame = egui::Frame::popup(&popup.ctx().style());
    // Seed the area with the same width the framed contents will occupy.
    popup
        .width(STRUCTURE_MENU_WIDTH + frame.total_margin().sum().x)
        .frame(frame)
        .style(|style: &mut egui::Style| {
            egui::containers::menu::menu_style(style);
            ovenling_ui::menu_style(style);
        })
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_width(STRUCTURE_MENU_WIDTH);
            contents(ui);
        });
}

fn sidebar_inset() -> egui::Frame {
    egui::Frame::new().inner_margin(egui::Margin::symmetric(SIDEBAR_INSET, 0))
}

impl EditorApp {
    pub(super) fn tree_panel(&mut self, ctx: &egui::Context) {
        let width = ctx.content_rect().width();
        let split = width >= SPLIT_WIDTH;
        // Separate panel IDs keep a narrow window from overwriting the wide layout's width.
        let panel = if split {
            let total = (width * 0.35).min(540.);
            egui::SidePanel::left("split-tree")
                .default_width(total)
                .width_range((MIN_MENUS + MIN_ITEMS)..=total)
        } else {
            let total = (width * 0.20).clamp(180., 290.);
            egui::SidePanel::left("menu-tree")
                .default_width(total)
                .width_range(180.0..=total)
        };
        let sidebar = ovenling_ui::tone(ctx.style().visuals.dark_mode, ovenling_ui::SIDEBAR);
        let inset = egui::Frame::new().inner_margin(egui::Margin::symmetric(0, SIDEBAR_INSET));
        panel
            .frame(egui::Frame::new().fill(sidebar))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = ovenling_ui::GAP_SM;
                if split {
                    let available = ui.available_width();
                    egui::SidePanel::left("menus-column")
                        .frame(inset)
                        .resizable(true)
                        .default_width(available * 0.42)
                        .width_range(MIN_MENUS..=(available - MIN_ITEMS))
                        .show_inside(ui, |ui| self.menu_list(ui, ui.available_height()));
                }
                inset.show(ui, |ui| {
                    if !split {
                        let height = (ui.available_height() * 0.35).max(42.);
                        self.menu_list(ui, height);
                    }
                    let selected = self
                        .document
                        .config
                        .raw
                        .menus
                        .get(self.selection.menu)
                        .cloned();
                    self.item_list(ui, selected.as_ref());
                });
            });
    }

    fn menu_list(&mut self, ui: &mut egui::Ui, menu_height: f32) {
        sidebar_inset().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(ovenling_ui::section_title(ui, "Menus"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(Icon::Plus.control("New menu").frame(false))
                        .clicked()
                    {
                        self.create_menu();
                    }
                });
            })
        });

        egui::ScrollArea::vertical()
            .id_salt("menus-scroll")
            .max_height(menu_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.;
                let count = self.document.config.raw.menus.len();
                if count == 0
                    && ovenling_ui::empty(
                        ui,
                        "No menus",
                        "Create your first menu.",
                        Some("New menu"),
                    )
                {
                    self.create_menu();
                }
                for index in 0..count {
                    let menu = &self.document.config.raw.menus[index];
                    let dynamic = self.document.config.dynamic_menus.contains(&menu.id);
                    let item_count = menu.items.len();
                    let response = menu_row(
                        ui,
                        &menu.label,
                        self.selection.menu == index,
                        menu.id == self.document.config.raw.default_menu,
                    );
                    let selection = Selection {
                        center: false,
                        menu: index,
                        items: vec![],
                    };
                    if response.clicked() || response.secondary_clicked() {
                        self.choose(selection.clone());
                    }
                    show_structure_menu(egui::Popup::context_menu(&response), |ui| {
                        self.menu_structure_buttons(ui, index, count);
                    });
                    if let Some(source) = response.dnd_hover_payload::<Selection>() {
                        let valid = !source.items.is_empty() && !dynamic;
                        ovenling_ui::drop_target(ui, response.rect, 1, valid);
                    }
                    if let Some(source) = response.dnd_release_payload::<Selection>()
                        && !source.items.is_empty()
                        && !dynamic
                    {
                        self.edits.push(Edit::Move {
                            path: source.path(),
                            parent: DataPath::menu(index).field("items"),
                            index: item_count,
                        });
                        self.choose(selection);
                    }
                }
            });
    }

    fn item_list(&mut self, ui: &mut egui::Ui, menu: Option<&RawMenu>) {
        sidebar_inset().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(ovenling_ui::section_title(ui, "Items"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(Icon::FolderPlus.control("Add folder").frame(false))
                        .clicked()
                    {
                        self.add_item(true);
                    }
                    if ui
                        .add(Icon::Plus.control("Add action").frame(false))
                        .clicked()
                    {
                        self.add_item(false);
                    }
                });
            });
            ui.add(
                ovenling_ui::text(&mut self.tree_filter, "Find an item…")
                    .desired_width(f32::INFINITY),
            );
        });
        let dynamic = menu.is_some_and(|m| self.document.config.dynamic_menus.contains(&m.id));
        if dynamic {
            sidebar_inset().show(ui, |ui| {
                ui.colored_label(ovenling_ui::surface(ui, ovenling_ui::ACCENT), "Generated by Lua");
                ui.label("The item factory is preserved. Edit its Lua source to change the generated content.");
            });
        } else {
            egui::ScrollArea::vertical()
                .id_salt("tree-scroll")
                .show(ui, |ui| {
                    if let Some(menu) = menu {
                        let mut center = self.preview.ring.clone();
                        center.center = true;
                        let caption = center.item(&self.document.config.raw).map_or_else(
                            || "Assign center action…".to_owned(),
                            |item| format!("Center · {}", item.label),
                        );
                        if ui
                            .selectable_label(self.selection == center, caption)
                            .clicked()
                        {
                            self.choose(center);
                        }
                        ui.separator();
                        if menu.items.is_empty() {
                            if ovenling_ui::empty(
                                ui,
                                "No items",
                                "Add an action to this menu.",
                                Some("Add action"),
                            ) {
                                self.add_item(false);
                            }
                        } else if !menu
                            .items
                            .iter()
                            .any(|item| matches_filter(item, &self.tree_filter))
                        {
                            if ovenling_ui::empty(
                                ui,
                                "No matching items",
                                "Try a different name.",
                                Some("Clear search"),
                            ) {
                                self.tree_filter.clear();
                            }
                        } else {
                            ui.spacing_mut().item_spacing.y = 0.;
                            self.item_rows(
                                ui,
                                &menu.items,
                                &Selection {
                                    center: false,
                                    menu: self.selection.menu,
                                    items: vec![],
                                },
                            );
                        }
                    }
                });
        }
    }
    #[allow(clippy::too_many_lines)] // Row painting, selection and drop handling share one response.
    fn item_rows(&mut self, ui: &mut egui::Ui, items: &[RawItem], parent: &Selection) {
        let has_folders = items.iter().any(|item| item.children.is_some());
        let has_icons = items.iter().any(|item| item.icon.is_some());
        for (index, item) in items.iter().enumerate() {
            if !matches_filter(item, &self.tree_filter) {
                continue;
            }
            let mut selection = parent.clone();
            selection.items.push(index);
            let id = egui::Id::new(("tree-open", parent.menu, &item.id));
            let selected = self.selection == selection;
            let open = ui.data_mut(|d| d.get_temp::<bool>(id).unwrap_or(false))
                || (self.reveal_selection
                    && selection.menu == self.selection.menu
                    && self.selection.items.starts_with(&selection.items));
            let mut expanded = open;
            let texture = self.preview.icon_texture(ui.ctx(), &item.id);
            let (rect, response) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), ovenling_ui::ROW_HEIGHT),
                egui::Sense::click_and_drag(),
            );
            let painter = ui.painter().with_clip_rect(rect);
            let foreground = ovenling_ui::navigation_background(ui, &response, selected);
            if item.children.is_some() {
                let toggle = if open {
                    Icon::Collapse.control("Collapse folder")
                } else {
                    Icon::Expand.control("Expand folder")
                };
                let area = egui::Rect::from_center_size(
                    rect.left_center() + egui::vec2(18., 0.),
                    egui::vec2(24., 24.),
                );
                if ui.place(area, toggle.small().frame(false)).clicked() {
                    expanded = !expanded;
                }
            }
            let x = rect.left()
                + if has_folders {
                    32.
                } else {
                    f32::from(SIDEBAR_INSET)
                };
            let invalid = self.validation_target.as_ref() == Some(&selection);
            let leading_alert = invalid && rect.right() - x < 132.;
            let reserve_icon = has_icons || texture.is_some() || leading_alert;
            if let Some(texture) = texture.filter(|_| !leading_alert) {
                painter.image(
                    texture.id(),
                    egui::Rect::from_center_size(
                        egui::pos2(x + 13.0, rect.center().y),
                        egui::vec2(26.0, 26.0),
                    ),
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
            let mut label_rect = rect;
            if item.children.is_some() || (invalid && !leading_alert) {
                label_rect.max.x -= 30.;
            }
            painter.with_clip_rect(label_rect).text(
                egui::pos2(if reserve_icon { x + 36. } else { x }, rect.center().y),
                egui::Align2::LEFT_CENTER,
                &item.label,
                egui::FontId::proportional(ovenling_ui::BODY_SIZE),
                foreground,
            );
            if invalid {
                painter.text(
                    if leading_alert {
                        egui::pos2(x + 21., rect.center().y)
                    } else {
                        rect.right_center() - egui::vec2(10., 0.)
                    },
                    egui::Align2::RIGHT_CENTER,
                    Icon::Alert.glyph(),
                    super::lucide::glyph_font(16.),
                    super::errors::color(ui),
                );
            } else if let Some(children) = &item.children {
                painter.text(
                    rect.right_center() - egui::vec2(10.0, 0.0),
                    egui::Align2::RIGHT_CENTER,
                    children.len(),
                    egui::FontId::proportional(13.0),
                    ovenling_ui::muted(ui),
                );
            }
            response.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::WidgetType::SelectableLabel,
                    ui.is_enabled(),
                    selected,
                    &item.label,
                )
            });
            if selected {
                ovenling_ui::marker(ui, ui.make_persistent_id("item-marker"), response.rect);
            }
            ui.data_mut(|d| d.insert_temp(id, expanded));
            if selected && self.reveal_selection {
                response.scroll_to_me(Some(egui::Align::Center));
                self.reveal_selection = false;
            }
            if response.clicked() {
                self.choose(selection.clone());
            }
            if response.secondary_clicked() {
                self.choose(selection.clone());
            }
            show_structure_menu(egui::Popup::context_menu(&response), |ui| {
                self.structure_buttons(ui, item);
            });
            response.dnd_set_drag_payload(selection.clone());
            let hover = response.dnd_hover_payload::<Selection>();
            let drop_pos = ui.input(|i| i.pointer.interact_pos());
            let into_folder = item.children.is_some()
                && drop_pos.is_some_and(|p| {
                    p.y > response.rect.top() + 10.0 && p.y < response.rect.bottom() - 10.0
                });
            let after = drop_pos.is_some_and(|p| p.y > response.rect.center().y);
            if let Some(source) = hover {
                let valid =
                    source.menu != selection.menu || !selection.items.starts_with(&source.items);
                let rect = if into_folder || !valid {
                    response.rect
                } else {
                    let y = if after {
                        response.rect.bottom()
                    } else {
                        response.rect.top()
                    };
                    egui::Rect::from_center_size(
                        egui::pos2(response.rect.center().x, y),
                        egui::vec2(response.rect.width(), 2.),
                    )
                };
                ovenling_ui::drop_target(ui, rect, 1, valid);
            }
            if let Some(source) = response.dnd_release_payload::<Selection>()
                && *source != selection
                && !(source.menu == selection.menu && selection.items.starts_with(&source.items))
            {
                let (destination, mut target) = if into_folder {
                    (
                        selection.path().field("children"),
                        item.children.as_ref().map_or(0, Vec::len),
                    )
                } else {
                    (selection.path().parent(), index + usize::from(after))
                };
                if source.path().parent() == destination
                    && source.items.last().is_some_and(|i| *i < target)
                {
                    target = target.saturating_sub(1);
                }
                self.edits.push(Edit::Move {
                    path: source.path(),
                    parent: destination,
                    index: target,
                });
                self.choose(Selection {
                    center: false,
                    menu: selection.menu,
                    items: vec![],
                });
            }
            if let Some(children) = &item.children
                && (expanded || !self.tree_filter.is_empty())
            {
                ui.indent(id, |ui| self.item_rows(ui, children, &selection));
            }
        }
    }
    pub(super) fn create_menu(&mut self) {
        let id = self.document.unique_id("menu");
        let item_id = self.document.unique_id("action");
        let index = self.document.config.raw.menus.len();
        if let Ok(value) = literal(&new_menu(id, item_id)) {
            self.edits.push(Edit::Insert {
                parent: DataPath::default().field("menus"),
                index,
                value,
            });
            self.choose(Selection {
                center: false,
                menu: index,
                items: vec![],
            });
        }
    }
    pub(super) fn add_item(&mut self, folder: bool) {
        let Some(menu) = self.document.config.raw.menus.get(self.selection.menu) else {
            return;
        };
        if self.document.config.dynamic_menus.contains(&menu.id) {
            return;
        }
        let mut selected = self.selection.clone();
        selected.center = false;
        let (parent, index) = if let Some(item) = selected.item(&self.document.config.raw) {
            if let Some(children) = &item.children {
                (selected.path().field("children"), children.len())
            } else {
                let index = selected.items.pop().unwrap_or(0) + 1;
                (self.selection.path().parent(), index)
            }
        } else {
            (
                DataPath::menu(self.selection.menu).field("items"),
                menu.items.len(),
            )
        };
        let item = new_item(
            self.document
                .unique_id(if folder { "folder" } else { "action" }),
            folder,
        );
        match literal(&item) {
            Ok(value) => {
                self.edits.push(Edit::Insert {
                    parent,
                    index,
                    value,
                });
                selected.items.push(index);
                self.choose(selected);
            }
            Err(error) => self.report_error(error),
        }
    }
    pub(super) fn delete_selected(&mut self) {
        if self.selection.center {
            self.document.finish_group();
            self.queue_set(self.selection.path(), &Option::<RawItem>::None);
            return;
        }
        if self.selection.items.is_empty() {
            return;
        }
        self.deleting = Some(self.selection.clone());
    }

    pub(super) fn confirm_delete(&mut self, ctx: &egui::Context) {
        let Some(target) = self.deleting.clone() else {
            return;
        };
        let config = &self.document.config.raw;
        let item = target.item(config);
        let label = if target.items.is_empty() {
            config.menus.get(target.menu).map(|m| &m.label)
        } else {
            item.map(|i| &i.label)
        };
        let Some(label) = label else {
            self.deleting = None;
            return;
        };
        let modal = egui::Modal::new(egui::Id::new("swirl-delete")).show(ctx, |ui| {
            ui.set_width(360.);
            let kind = if target.items.is_empty() {
                "menu"
            } else if item.is_some_and(|i| i.children.is_some()) {
                "folder"
            } else {
                "item"
            };
            ovenling_ui::dialog_heading(
                ui,
                &format!("Delete {kind}?"),
                &format!(
                    "Remove “{label}” and its contents from this draft? You can undo this change."
                ),
            );
            ui.horizontal(|ui| {
                let cancel = ui.button("Cancel").clicked();
                let delete = ui
                    .button(egui::RichText::new("Delete").color(ui.visuals().error_fg_color))
                    .clicked();
                (cancel, delete)
            })
            .inner
        });
        if modal.should_close() || modal.inner.0 {
            self.deleting = None;
        } else if modal.inner.1 {
            self.deleting = None;
            self.choose(target);
            if self.selection.items.is_empty() {
                self.delete_menu();
            } else {
                self.remove_item();
            }
            self.feedback = Some("Removed from draft · Ctrl+Z to undo");
            ctx.request_repaint();
        }
    }

    fn remove_item(&mut self) {
        self.edits.push(Edit::Remove {
            path: self.selection.path(),
        });
        self.selection.items.pop();
    }
    fn delete_menu(&mut self) {
        let menus = &self.document.config.raw.menus;
        if menus.len() < 2 {
            return;
        }
        let selected = self.selection.menu;
        let replacement = usize::from(selected == 0);
        if menus[selected].id == self.document.config.raw.default_menu {
            let id = menus[replacement].id.clone();
            self.queue_set(DataPath::default().field("default_menu"), &id);
        }
        self.edits.push(Edit::Remove {
            path: DataPath::menu(selected),
        });
        self.choose(Selection::default());
    }
    fn menu_structure_buttons(&mut self, ui: &mut egui::Ui, index: usize, count: usize) {
        for (icon, label, enabled, target) in [
            (Icon::Up, "Move menu up", index > 0, index.saturating_sub(1)),
            (Icon::Down, "Move menu down", index + 1 < count, index + 1),
        ] {
            if ui.add_enabled(enabled, icon.button(label)).clicked() {
                self.edits.push(Edit::Move {
                    path: DataPath::menu(index),
                    parent: DataPath::default().field("menus"),
                    index: target,
                });
                self.choose(Selection {
                    center: false,
                    menu: target,
                    items: vec![],
                });
                ui.close();
            }
        }
        if ui.add(Icon::Copy.button("Duplicate menu")).clicked() {
            let menu = &self.document.config.raw.menus[index];
            let mut copy = menu.clone();
            copy.id = self.document.unique_id(&format!("{}-copy", menu.id));
            copy.label = format!("{} copy", menu.label);
            if let Some(center) = copy.center.as_deref_mut() {
                fresh(std::slice::from_mut(center));
            }
            fresh(&mut copy.items);
            if let Ok(value) = literal(&copy) {
                self.edits.push(Edit::Insert {
                    parent: DataPath::default().field("menus"),
                    index: index + 1,
                    value,
                });
                self.choose(Selection {
                    center: false,
                    menu: index + 1,
                    items: vec![],
                });
            }
            ui.close();
        }
        if ui
            .add_enabled(count > 1, Icon::Delete.button("Delete menu"))
            .clicked()
        {
            self.deleting = Some(Selection {
                center: false,
                menu: index,
                items: vec![],
            });
            ui.close();
        }
    }

    pub(super) fn structure_buttons(&mut self, ui: &mut egui::Ui, item: &RawItem) {
        let Some(index) = self.selection.items.last().copied() else {
            return;
        };
        if ui.add(Icon::Copy.button("Duplicate")).clicked() {
            self.edits.push(Edit::Duplicate {
                path: self.selection.path(),
                ids: self.document.duplicate_ids(item),
            });
            if let Some(index) = self.selection.items.last_mut() {
                *index += 1;
            }
            ui.close();
            return;
        }
        if ui.add(Icon::Delete.button("Delete")).clicked() {
            self.delete_selected();
            ui.close();
            return;
        }
        let mut parent_selection = self.selection.clone();
        parent_selection.items.pop();
        let count = parent_selection
            .item(&self.document.config.raw)
            .and_then(|i| i.children.as_ref())
            .map_or_else(
                || {
                    self.document.config.raw.menus[self.selection.menu]
                        .items
                        .len()
                },
                Vec::len,
            );
        for (icon, label, enabled, target) in [
            (Icon::Up, "Move up", index > 0, index.saturating_sub(1)),
            (Icon::Down, "Move down", index + 1 < count, index + 1),
        ] {
            if ui.add_enabled(enabled, icon.button(label)).clicked() {
                let path = self.selection.path();
                self.edits.push(Edit::Move {
                    parent: path.parent(),
                    path,
                    index: target,
                });
                if let Some(index) = self.selection.items.last_mut() {
                    *index = target;
                }
                ui.close();
                return;
            }
        }
        let mut destinations = vec![];
        for (menu_index, menu) in self.document.config.raw.menus.iter().enumerate() {
            if self.document.config.dynamic_menus.contains(&menu.id) {
                continue;
            }
            let path = DataPath::menu(menu_index).field("items");
            destinations.push((menu.label.clone(), path.clone(), menu.items.len()));
            folders(&menu.items, &path, &menu.label, &mut destinations);
        }
        let from = self.selection.path();
        destinations.retain(|(_, p, _)| !p.0.starts_with(&from.0) && p != &from.parent());
        let destination = ui
            .add_enabled_ui(!destinations.is_empty(), |ui| {
                let submenu = ui.menu_button((Icon::Folder.text(), "Move to folder"), |ui| {
                    ui.set_width(STRUCTURE_MENU_WIDTH);
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, true])
                        .max_height(ui.ctx().content_rect().height() * 0.5)
                        .show(ui, |ui| {
                            destinations.iter().find_map(|(label, path, index)| {
                                ui.add(egui::Button::new(label).truncate())
                                    .on_hover_text(label)
                                    .clicked()
                                    .then(|| (path.clone(), *index))
                            })
                        })
                        .inner
                });
                submenu.response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        ui.is_enabled(),
                        "Move to folder",
                    )
                });
                submenu.inner.flatten()
            })
            .inner;
        if let Some((target, index)) = destination {
            self.edits.push(Edit::Move {
                path: from,
                parent: target,
                index,
            });
            self.selection.items.clear();
            ui.close();
        }
    }
}

fn matches_filter(item: &RawItem, filter: &str) -> bool {
    filter.is_empty()
        || item.label.to_lowercase().contains(&filter.to_lowercase())
        || item.id.contains(filter)
        || item
            .children
            .as_ref()
            .is_some_and(|children| children.iter().any(|i| matches_filter(i, filter)))
}
fn folders(
    items: &[RawItem],
    parent: &DataPath,
    prefix: &str,
    out: &mut Vec<(String, DataPath, usize)>,
) {
    for (index, item) in items.iter().enumerate() {
        if let Some(children) = &item.children {
            let path = parent.index(index).field("children");
            let label = format!("{prefix} / {}", item.label);
            out.push((label.clone(), path.clone(), children.len()));
            folders(children, &path, &label, out);
        }
    }
}

fn fresh(items: &mut [RawItem]) {
    for item in items {
        item.id = format!("item-{}", uuid::Uuid::new_v4());
        if let Some(center) = item.center.as_deref_mut() {
            fresh(std::slice::from_mut(center));
        }
        if let Some(children) = &mut item.children {
            fresh(children);
        }
    }
}

fn menu_row(ui: &mut egui::Ui, label: &str, selected: bool, default: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), ovenling_ui::ROW_HEIGHT),
        egui::Sense::click_and_drag(),
    );
    let foreground = ovenling_ui::navigation_background(ui, &response, selected);
    ui.painter()
        .with_clip_rect(egui::Rect::from_min_max(
            rect.min,
            rect.max - egui::vec2(if default { 34.0 } else { 4.0 }, 0.0),
        ))
        .text(
            rect.left_center() + egui::vec2(f32::from(SIDEBAR_INSET), 0.0),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(ovenling_ui::BODY_SIZE),
            foreground,
        );
    if selected {
        ovenling_ui::marker(ui, ui.make_persistent_id("menu-marker"), rect);
    }
    if default {
        let icon = ui.painter().layout_no_wrap(
            Icon::Star.text().text().to_owned(),
            egui::FontId::new(16.0, egui::FontFamily::Name("lucide".into())),
            ovenling_ui::surface(ui, ovenling_ui::ACCENT),
        );
        ui.painter().galley(
            rect.right_center() - egui::vec2(26.0, 8.0),
            icon,
            ovenling_ui::surface(ui, ovenling_ui::ACCENT),
        );
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            label,
        )
    });
    response
}
