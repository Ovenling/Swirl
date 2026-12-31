//! One settings draft, with a scope sidebar and categories for the selected scope.
use super::{EditorApp, Icon, SettingsPage, SettingsTab, tab};
use crate::document::DataPath;
use swirl_daemon::config::MenuBehavior;
use swirl_daemon::theme::RawTheme;

impl EditorApp {
    pub(super) fn settings_panel(&mut self, ctx: &egui::Context) {
        self.scope_sidebar(ctx);
        let Some(page) = self.settings_page else {
            return;
        };
        let total = ctx.content_rect().width();
        // Keep the scope list visible while the categories collapse into tabs.
        let wide = total >= 1060.;

        if wide {
            self.settings_sidebar(ctx, page, ctx.available_rect().width());
        }
        let page = self.settings_page.unwrap_or(page);
        self.mark_settings_fields(ctx, page);
        let width = (ctx.available_rect().width() * 0.55).max(430.);
        egui::SidePanel::left("settings-form")
            .resizable(false)
            .exact_width(width)
            .frame(egui::Frame::new().fill(ctx.style().visuals.panel_fill))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = ovenling_ui::GAP_SM;
                egui::Frame::new()
                    .inner_margin(egui::Margin {
                        bottom: 0,
                        ..egui::Margin::same(ovenling_ui::INSET)
                    })
                    .show(ui, |ui| {
                        self.settings_title(ui, page);
                        if !wide {
                            self.compact_tabs(ui, page);
                        }
                        ui.separator();
                    });
                let menu = page == SettingsPage::Menu;
                let scroll = egui::ScrollArea::vertical()
                    .id_salt(("settings-scroll", self.navigation.menu, page))
                    .auto_shrink([false, false]);
                let scroll = if let Some(y) = self.navigation.restore.take() {
                    scroll.vertical_scroll_offset(y)
                } else {
                    scroll
                };
                self.navigation.scroll = scroll
                    .show(ui, |ui| {
                        egui::Frame::new()
                            .inner_margin(egui::Margin {
                                top: 4,
                                ..egui::Margin::same(ovenling_ui::INSET)
                            })
                            .show(ui, |ui| {
                                match page {
                                    SettingsPage::Menu => {
                                        self.menu_interaction(ui);
                                    }
                                    SettingsPage::Global(SettingsTab::Interaction) => {
                                        self.global_shortcuts(ui);
                                        self.folder_travel(ui);
                                        ui.add_space(ovenling_ui::GAP_SM);
                                        ui.separator();
                                        ovenling_ui::heading(ui, "Fine-tune gestures");
                                        self.interaction_properties(ui);
                                        ui.add_space(ovenling_ui::GAP_SM);
                                        ui.separator();
                                        self.default_menu_control(ui);
                                    }
                                    _ => self.theme_properties(ui, page),
                                }
                                if menu {
                                    self.menu_defaults(ui);
                                }
                            });
                    })
                    .state
                    .offset
                    .y;
            });
        if self.distance_guide.is_none()
            && self.settings_page == Some(SettingsPage::Global(SettingsTab::Interaction))
        {
            let radius = self.document.config.raw.interaction.submenu_radius_px;
            #[allow(clippy::cast_possible_truncation)]
            {
                self.distance_guide = Some((radius as f32, format!("{radius:.0} px")));
            }
        }
    }

    fn settings_menu(&self) -> usize {
        self.navigation.menu.unwrap_or(self.selection.menu)
    }

    fn scope_sidebar(&mut self, ctx: &egui::Context) {
        let width = ovenling_ui::sidebar_width(ctx.content_rect().width()).max(172.);
        egui::SidePanel::left("settings-scopes")
            .exact_width(width)
            .resizable(false)
            .frame(egui::Frame::new().fill(ovenling_ui::tone(
                ctx.style().visuals.dark_mode,
                ovenling_ui::SIDEBAR,
            )))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                ui.add_space(ovenling_ui::NAV_TOP);
                let menus = &self.document.config.raw.menus;
                let mut target = self.navigation.menu;
                egui::ScrollArea::vertical()
                    .id_salt("scopes")
                    .show(ui, |ui| {
                        let scopes = std::iter::once((None, "Global settings", Icon::Settings))
                            .chain(menus.iter().enumerate().map(|(i, menu)| {
                                (
                                    Some(i),
                                    if menu.label.is_empty() {
                                        "Untitled menu"
                                    } else {
                                        &menu.label
                                    },
                                    Icon::Menu,
                                )
                            }));
                        for (scope, label, icon) in scopes {
                            let selected = scope == self.navigation.menu;
                            let response = scope_row(
                                ui,
                                icon,
                                label,
                                selected,
                                self.navigation.scope_marked(scope),
                            );
                            if response.clicked() {
                                target = scope;
                            }
                            if selected {
                                ovenling_ui::marker(
                                    ui,
                                    ui.make_persistent_id("scope-marker"),
                                    response.rect,
                                );
                                if self.navigation.reveal_scope {
                                    response.scroll_to_me(None);
                                }
                            }
                        }
                    });
                self.navigation.reveal_scope = false;
                if target != self.navigation.menu {
                    self.document.finish_group();
                    self.global_recorder.close();
                    self.navigation.restore = None;
                    self.navigation.menu = target;
                    self.settings_page = Some(match (target, self.settings_page) {
                        (None, _) => SettingsPage::Global(SettingsTab::Interaction),
                        (Some(_), Some(SettingsPage::MenuAppearance)) => {
                            SettingsPage::MenuAppearance
                        }
                        (Some(_), Some(SettingsPage::MenuAdvanced)) => SettingsPage::MenuAdvanced,
                        _ => SettingsPage::Menu,
                    });
                }
            });
    }

    fn compact_tabs(&mut self, ui: &mut egui::Ui, page: SettingsPage) {
        ui.horizontal(|ui| {
            for (value, icon, label) in Self::settings_tabs(page) {
                let response = tab(ui, icon, label, page == value);
                if self.navigation.marked(value) {
                    ovenling_ui::dirty_dot(ui, response.rect.right_center() - egui::vec2(7., 0.));
                }
                if response.clicked() {
                    self.settings_page = Some(value);
                }
            }
        });
    }

    fn menu_defaults(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        let button = Icon::Reset.button("Restore defaults").frame(false);
        if ui
            .add(button)
            .on_hover_text("Restore only this menu's opening behavior and position")
            .clicked()
            && self
                .document
                .config
                .raw
                .menus
                .get(self.settings_menu())
                .is_some()
        {
            self.queue_set(
                DataPath::menu(self.settings_menu()).field("behavior"),
                &MenuBehavior::default(),
            );
        }
    }

    fn global_shortcuts(&mut self, ui: &mut egui::Ui) {
        use ovenling_shortcut_editor::Edit;
        use swirl_daemon::global_shortcuts::{DRAG, Group, SHOW};
        let Some(draft) = &mut self.global_keys else {
            return;
        };
        ovenling_ui::heading(ui, "Global shortcuts");
        for (group, action) in [(Group::Show, SHOW), (Group::Drag, DRAG)] {
            super::navigation::mark(
                ui,
                if group == Group::Show {
                    "Default menu shortcut"
                } else {
                    DRAG.label
                },
            );
            let (inherited, keys) = draft.inherited(group);
            let default = if keys.is_empty() {
                "Unbound".to_owned()
            } else {
                keys.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let (edit, reset) = ovenling_ui::reset_row(ui, !inherited, &default, |ui| {
                self.global_recorder
                    .row(ui, action, &draft.keys(group), |key| {
                        draft.check_recording(key)
                    })
            });
            if reset.clicked() {
                draft.edit(group, None, None);
            } else if let Some(edit) = edit {
                let keys = match edit {
                    Edit::Set(keys) => Some(keys),
                    Edit::Restore => None,
                };
                draft.edit(group, keys, None);
            }
        }
        if !draft.keys(Group::Show).is_empty() {
            super::navigation::mark(ui, "Hold and steer");
        }
        let mut hold = draft.hold();
        if !draft.keys(Group::Show).is_empty()
            && super::settings_switch(ui, &mut hold, "Hold and steer the default menu").changed()
        {
            draft.edit(Group::Show, Some(draft.keys(Group::Show)), Some(hold));
        }
        if let Err(error) = draft.validate_keys() {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        ui.add_space(6.);
        ui.separator();
    }

    fn default_menu_control(&mut self, ui: &mut egui::Ui) {
        super::navigation::mark(ui, "Default menu");
        let mut selected = self.document.config.raw.default_menu.clone();
        ui.horizontal(|ui| {
            let default_label = egui::Ui::add_sized(
                ui,
                egui::vec2(
                    ovenling_ui::label_width(ui.available_width()),
                    ovenling_ui::CONTROL_HEIGHT,
                ),
                egui::Label::new("Default menu").halign(egui::Align::Min),
            );
            let menus = &self.document.config.raw.menus;
            let label = menus
                .iter()
                .find(|menu| menu.id == selected)
                .map_or("No menu selected", |menu| menu.label.as_str());
            egui::ComboBox::from_id_salt("global-default-menu")
                .icon(ovenling_ui::chevron)
                .selected_text(label)
                .show_ui(ui, |ui| {
                    for menu in menus {
                        ui.selectable_value(&mut selected, menu.id.clone(), &menu.label);
                    }
                })
                .response
                .labelled_by(default_label.id);
        });
        if selected != self.document.config.raw.default_menu {
            self.queue_set(DataPath::default().field("default_menu"), &selected);
        }
    }

    fn settings_sidebar(&mut self, ctx: &egui::Context, page: SettingsPage, total: f32) {
        egui::SidePanel::left("settings-categories")
            .exact_width(ovenling_ui::sidebar_width(total))
            .resizable(false)
            .frame(egui::Frame::new().fill(ovenling_ui::tone(
                ctx.style().visuals.dark_mode,
                ovenling_ui::SIDEBAR,
            )))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                ui.add_space(ovenling_ui::NAV_TOP);

                let mut active = None;
                for (value, icon, label) in Self::settings_tabs(page) {
                    let (_, rect) = ui
                        .allocate_space(egui::vec2(ui.available_width(), ovenling_ui::ROW_HEIGHT));
                    let response =
                        ui.interact(rect, ui.make_persistent_id(label), egui::Sense::click());
                    if response.clicked() {
                        self.settings_page = Some(value);
                    }
                    let selected = self.settings_page == Some(value);
                    ovenling_ui::category(
                        ui,
                        &response,
                        selected,
                        label,
                        |painter, rect, color| {
                            icon.paint(painter, rect, color);
                        },
                    );
                    if self.navigation.marked(value) {
                        ovenling_ui::dirty_dot(ui, rect.right_center() - egui::vec2(14., 0.));
                    }
                    response.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::SelectableLabel,
                            ui.is_enabled(),
                            selected,
                            label,
                        )
                    });
                    if selected {
                        active = Some(rect);
                    }
                }
                if let Some(rect) = active {
                    ovenling_ui::marker(ui, ui.make_persistent_id("category-marker"), rect);
                }
            });
    }

    fn settings_title(&self, ui: &mut egui::Ui, page: SettingsPage) {
        let title = match page {
            SettingsPage::Menu | SettingsPage::MenuAppearance | SettingsPage::MenuAdvanced => self
                .document
                .config
                .raw
                .menus
                .get(self.settings_menu())
                .map_or_else(
                    || "No menu selected".into(),
                    |menu| format!("Settings for menu {}", menu.label),
                ),
            SettingsPage::Global(_) => "Global settings".into(),
        };
        ovenling_ui::page_title(ui, title);
    }

    pub(super) fn settings_tabs(page: SettingsPage) -> [(SettingsPage, Icon, &'static str); 3] {
        if matches!(page, SettingsPage::Global(_)) {
            [
                (
                    SettingsPage::Global(SettingsTab::Appearance),
                    Icon::Palette,
                    "Appearance",
                ),
                (
                    SettingsPage::Global(SettingsTab::Interaction),
                    Icon::Pointer,
                    "Interaction",
                ),
                (
                    SettingsPage::Global(SettingsTab::Advanced),
                    Icon::Settings,
                    "Advanced",
                ),
            ]
        } else {
            [
                (SettingsPage::Menu, Icon::Pointer, "Opening"),
                (SettingsPage::MenuAppearance, Icon::Palette, "Appearance"),
                (SettingsPage::MenuAdvanced, Icon::Settings, "Advanced"),
            ]
        }
    }

    #[allow(clippy::too_many_lines)] // One compact form groups modes, behavior and position.
    fn menu_interaction(&mut self, ui: &mut egui::Ui) {
        let Some(menu) = self.document.config.raw.menus.get(self.settings_menu()) else {
            return;
        };
        let mut behavior = menu.behavior;
        let previous = behavior;
        egui::Frame::new()
            .fill(ui.visuals().faint_bg_color)
            .stroke(egui::Stroke::new(
                1.0,
                ui.visuals().widgets.noninteractive.bg_stroke.color,
            ))
            .corner_radius(8)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.spacing_mut().interact_size.y = ovenling_ui::CONTROL_HEIGHT;
                ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                ui.style_mut()
                    .text_styles
                    .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
                let width = (ui.available_width() - 6.0) / 2.0;
                let mode_columns = if ui.available_width() >= 600.0 {
                    3.0
                } else {
                    2.0
                };
                let mode_width = (ui.available_width() - (mode_columns - 1.0) * 6.0) / mode_columns;
                super::navigation::mark(ui, "Opening mode");
                ovenling_ui::heading(ui, "Opening mode");
                ui.horizontal_wrapped(|ui| {
                    for (index, (name, preset)) in
                        super::properties::modes().into_iter().enumerate()
                    {
                        let name = match index {
                            1 => "Click to activate",
                            2 => "Hover to activate",
                            _ => name,
                        };
                        let next = MenuBehavior {
                            centered: behavior.centered,
                            anchored: behavior.anchored,
                            ..preset
                        };
                        if choice(ui, name, behavior == next, mode_width, Icon::Record)
                            .on_hover_text(super::properties::mode_description(preset))
                            .clicked()
                        {
                            behavior = next;
                        }
                    }
                });
                ui.add_space(ovenling_ui::GAP_XS);
                ui.separator();
                ovenling_ui::heading(ui, "Behavior");
                ui.horizontal_wrapped(|ui| {
                    for (value, label, help) in [
                        (
                            &mut behavior.anchored,
                            "Anchor rings",
                            "Keep rings at the opening position",
                        ),
                        (
                            &mut behavior.hover,
                            "Hover folders",
                            "Open folders when the pointer rests on them",
                        ),
                        (
                            &mut behavior.click_required,
                            "Require confirmation",
                            "Require an explicit confirmation to activate an action",
                        ),
                        (
                            &mut behavior.release_to_activate,
                            "Confirm on release",
                            "Confirm an action when the opening shortcut is released",
                        ),
                    ] {
                        super::navigation::mark(ui, label);
                        if choice(ui, label, *value, width, Icon::Stop)
                            .on_hover_text(help)
                            .clicked()
                        {
                            *value = !*value;
                        }
                    }
                });
                if !super::properties::is_standard_mode(behavior) {
                    ui.label(
                        egui::RichText::new("Custom opening behavior")
                            .size(ovenling_ui::SMALL_SIZE)
                            .color(ovenling_ui::muted(ui)),
                    );
                }
                ui.add_space(ovenling_ui::GAP_XS);
                ui.separator();
                super::navigation::mark(ui, "Position");
                ovenling_ui::heading(ui, "Position");
                ui.horizontal(|ui| {
                    for (value, label) in [(false, "At pointer"), (true, "Screen center")] {
                        if choice(ui, label, behavior.centered == value, width, Icon::Record)
                            .clicked()
                        {
                            behavior.centered = value;
                        }
                    }
                });
            });
        if behavior != previous {
            self.queue_set(
                DataPath::menu(self.settings_menu()).field("behavior"),
                &behavior,
            );
        }
    }

    fn theme_properties(&mut self, ui: &mut egui::Ui, page: SettingsPage) {
        let global = &self.document.config.raw.theme;
        let local = matches!(
            page,
            SettingsPage::MenuAppearance | SettingsPage::MenuAdvanced
        );
        let (path, original, defaults) = if local {
            let Some(menu) = self.document.config.raw.menus.get(self.settings_menu()) else {
                return;
            };
            (
                DataPath::menu(self.settings_menu()).field("theme"),
                &menu.theme,
                Some(global),
            )
        } else {
            (DataPath::default().field("theme"), global, None)
        };
        let mut draft = original.clone();
        if local {
            ui.label("Changes here apply to this menu. Other values follow global settings.");
        }
        if matches!(
            page,
            SettingsPage::MenuAdvanced | SettingsPage::Global(SettingsTab::Advanced)
        ) {
            super::appearance::advanced(ui, &mut draft, defaults);
        } else {
            super::appearance::basic(ui, &mut draft, defaults);
        }
        if local
            && ui
                .add_enabled(
                    !draft.is_empty(),
                    Icon::Reset.button("Use global appearance"),
                )
                .clicked()
        {
            draft = RawTheme::default();
        }
        if draft != *original {
            self.queue_set(path, &draft);
        }
    }

    fn folder_travel(&mut self, ui: &mut egui::Ui) {
        let mut interaction = self.document.config.raw.interaction;
        let previous = interaction;
        let minimum = interaction.selection_radius_px + 1.0;
        self.folder_slider_max = self
            .folder_slider_max
            .max(minimum + 1.0)
            .max(interaction.submenu_radius_px);
        let maximum = self.folder_slider_max;
        let default = swirl_daemon::config::RawInteraction::default()
            .submenu_radius_px
            .max(minimum);
        if ovenling_ui::reset_row(
            ui,
            (interaction.submenu_radius_px - default).abs() > f64::EPSILON,
            &format!("{default} px"),
            |ui| {
                field(
                    ui,
                    "Folder travel",
                    "Travel before navigating into a folder.",
                    |ui| {
                        ui.style_mut().spacing.slider_width =
                            (ui.available_width() - 90.0).max(100.0);
                        ui.add(
                            egui::Slider::new(
                                &mut interaction.submenu_radius_px,
                                minimum..=maximum,
                            )
                            .suffix(" px")
                            .clamping(egui::SliderClamping::Edits)
                            .fixed_decimals(0),
                        );
                    },
                );
            },
        )
        .1
        .clicked()
        {
            interaction.submenu_radius_px = default;
        }
        if interaction != previous {
            self.queue_set(DataPath::default().field("interaction"), &interaction);
        }
    }
}

fn choice(
    ui: &mut egui::Ui,
    label: &str,
    selected: bool,
    width: f32,
    marker: Icon,
) -> egui::Response {
    let response = ui.add_sized(
        [width, ovenling_ui::CONTROL_HEIGHT],
        (if selected { Icon::Check } else { marker })
            .button(label)
            .selected(selected)
            .stroke(egui::Stroke::new(
                1.0,
                if selected {
                    ovenling_ui::surface(ui, ovenling_ui::ACCENT).gamma_multiply(0.65)
                } else {
                    ui.visuals().widgets.inactive.bg_stroke.color
                },
            )),
    );
    ovenling_ui::focus_ring(ui, &response);
    response
}

/// Keep label/control columns on large windows, stack them on compact windows.
pub(super) fn field(
    ui: &mut egui::Ui,
    label: &str,
    description: &str,
    contents: impl FnOnce(&mut egui::Ui),
) {
    super::navigation::mark(ui, label);
    if ui.available_width() < 530.0 {
        ui.label(label);
        ui.label(
            egui::RichText::new(description)
                .size(ovenling_ui::SMALL_SIZE)
                .color(ovenling_ui::muted(ui)),
        );
        contents(ui);
    } else {
        let width = ovenling_ui::label_width(ui.available_width());
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(width, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.label(label);
                    ui.label(
                        egui::RichText::new(description)
                            .size(ovenling_ui::SMALL_SIZE)
                            .color(ovenling_ui::muted(ui)),
                    );
                },
            );
            ui.vertical(|ui| contents(ui));
        });
    }
}

fn scope_row(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    selected: bool,
    marked: bool,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), ovenling_ui::ROW_HEIGHT),
        egui::Sense::click(),
    );
    let color = ovenling_ui::navigation_background(ui, &response, selected);
    icon.paint(
        ui.painter(),
        egui::Rect::from_center_size(
            rect.left_center() + egui::vec2(24., 0.),
            egui::Vec2::splat(ovenling_ui::TOOL_ICON_SIZE),
        ),
        color,
    );
    let mut job = egui::text::LayoutJob::simple_singleline(
        label.to_owned(),
        egui::FontId::proportional(ovenling_ui::BODY_SIZE),
        color,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(
        rect.width() - 40. - if marked { 24. } else { 10. },
    );
    let galley = ui.painter().layout_job(job);
    let truncated = galley.elided;
    ui.painter().galley(
        rect.left_center() + egui::vec2(40., -galley.size().y / 2.),
        galley,
        color,
    );
    if marked {
        ovenling_ui::dirty_dot(ui, rect.right_center() - egui::vec2(14., 0.));
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            label,
        )
    });
    if truncated {
        response.on_hover_text(label)
    } else {
        response
    }
}
