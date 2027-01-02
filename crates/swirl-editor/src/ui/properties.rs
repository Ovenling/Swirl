use super::{
    EditorApp,
    recording::{ShortcutKind, ShortcutRecording},
};
use crate::document::DataPath;
use swirl_daemon::{
    conditions::Conditions,
    config::{FileKind, MenuBehavior, RawAction, RawFileSelection, RawInputStep, RawItem, RawMenu},
    theme::Preset,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Command,
    Application,
    Open,
    Hotkey,
    Paste,
    Macro,
    Folder,
    Callback,
}
impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Command => "Command",
            Self::Application => "Application",
            Self::Open => "File or URL",
            Self::Hotkey => "Keyboard shortcut",
            Self::Paste => "Paste text",
            Self::Macro => "Keyboard macro",
            Self::Folder => "Folder",
            Self::Callback => "Lua callback",
        }
    }
    fn action(self) -> Option<RawAction> {
        match self {
            Self::Command => Some(RawAction::Exec {
                argv: vec![crate::document::default_program().into()],
            }),
            Self::Application => Some(RawAction::DesktopEntry {
                id: if cfg!(windows) {
                    "notepad.exe"
                } else {
                    "firefox.desktop"
                }
                .into(),
            }),
            Self::Open => Some(RawAction::Open {
                #[cfg(windows)]
                target: std::env::var("USERPROFILE").unwrap_or_else(|_| r"C:\".into()),
                #[cfg(unix)]
                target: "/".into(),
            }),
            Self::Hotkey => Some(RawAction::Hotkey {
                keys: "Ctrl+c".into(),
            }),
            Self::Paste => Some(RawAction::Paste {
                text: "Text to paste".into(),
                keys: "Ctrl+v".into(),
            }),
            Self::Macro => Some(RawAction::Macro {
                steps: vec![
                    RawInputStep::KeyDown { key: "Ctrl".into() },
                    RawInputStep::Delay { ms: 16 },
                    RawInputStep::KeyDown { key: "c".into() },
                    RawInputStep::Delay { ms: 16 },
                    RawInputStep::KeyUp { key: "c".into() },
                    RawInputStep::Delay { ms: 16 },
                    RawInputStep::KeyUp { key: "Ctrl".into() },
                    RawInputStep::Delay { ms: 16 },
                ],
            }),
            Self::Folder | Self::Callback => None,
        }
    }
}

impl EditorApp {
    #[allow(clippy::too_many_lines)] // One inspector form, in display order.
    pub(super) fn item_properties(&mut self, ui: &mut egui::Ui) {
        let Some(mut item) = self.selection.item(&self.document.config.raw).cloned() else {
            if self.selection.center {
                ovenling_ui::heading(ui, "Center action");
                ui.label(
                    "Click or release on the center to run this action. Hovering never runs it.",
                );
                if ui.button("Assign center action").clicked() {
                    self.document.finish_group();
                    let item = crate::document::new_item(self.document.unique_id("center"), false);
                    self.queue_set(self.selection.path(), &item);
                }
                return;
            }
            ui.add_space(20.0);
            ovenling_ui::empty(
                ui,
                "Choose an item",
                "Select an action or folder in the tree or preview to edit it.",
                None,
            );
            return;
        };
        ui.spacing_mut().item_spacing.y = ovenling_ui::GAP_SM;
        let path = self.selection.path();
        ui.horizontal(|ui| {
            self.preview.thumbnail(ui, &item.id, 52.0);
            ui.vertical(|ui| {
                ovenling_ui::page_title(ui, &item.label);
                ui.label(
                    egui::RichText::new(format!(
                        "{} · {}",
                        if item.children.is_some() {
                            "Folder"
                        } else {
                            "Action"
                        },
                        self.document.config.raw.menus[self.selection.menu].label
                    ))
                    .color(ovenling_ui::muted(ui)),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.selection.center {
                    if ui.button("Clear center").clicked() {
                        self.delete_selected();
                    }
                    return;
                }
                let button = ui.add(super::Icon::More.control("Organize item").frame(false));
                super::tree::show_structure_menu(egui::Popup::menu(&button), |ui| {
                    self.structure_buttons(ui, &item);
                });
            });
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            for (value, icon, label) in [
                (super::ItemTab::Action, super::Icon::Settings, "Action"),
                (super::ItemTab::Placement, super::Icon::Pointer, "Placement"),
                (super::ItemTab::Advanced, super::Icon::Filter, "Advanced"),
            ] {
                if self.selection.center && value == super::ItemTab::Placement {
                    continue;
                }
                if super::tab(ui, icon, label, self.item_tab == value).clicked() {
                    self.item_tab = value;
                    self.recording_shortcut = None;
                }
            }
        });
        ui.separator();
        ui.add_space(if self.item_tab == super::ItemTab::Action {
            4.0
        } else {
            16.0
        });
        if self.validation_target.as_ref() == Some(&self.selection)
            && self.item_tab == self.validation_tab
            && !item.label.trim().is_empty()
            && !matches!(&item.action, Some(RawAction::Exec { argv }) if missing_program(argv))
            && let Some(message) = &self.validation
        {
            inline_error(ui, message);
        }
        if self.item_tab == super::ItemTab::Advanced {
            if text(ui, "Item ID", &mut item.id) {
                self.queue_set(path.field("id"), &item.id);
            }
            ui.label(
                egui::RichText::new("A unique, stable ID for this item.")
                    .color(ovenling_ui::muted(ui)),
            );
            return;
        }
        if self.item_tab == super::ItemTab::Placement {
            ovenling_ui::heading(ui, "Placement");
            ui.label(
                egui::RichText::new("Arrange this item on the menu.").color(ovenling_ui::muted(ui)),
            );
            ui.add_space(12.0);
            let mut automatic = item.angle.is_none();
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 10.0) / 2.0;
                if ui
                    .add_sized(
                        [width, ovenling_ui::CONTROL_HEIGHT],
                        egui::Button::new("Automatic").selected(automatic),
                    )
                    .clicked()
                {
                    automatic = true;
                }
                if ui
                    .add_sized(
                        [width, ovenling_ui::CONTROL_HEIGHT],
                        egui::Button::new("Custom").selected(!automatic),
                    )
                    .clicked()
                {
                    automatic = false;
                }
            });
            if automatic != item.angle.is_none() {
                item.angle = if automatic { None } else { Some(0.0) };
                self.queue_angle(&self.selection.clone(), item.angle);
            }
            if let Some(angle) = &mut item.angle {
                let before = *angle;
                ui.horizontal(|ui| {
                    angle_dial(ui, angle);
                    ovenling_ui::number(
                        ui,
                        ui.available_width().min(108.),
                        "Angle",
                        angle,
                        0.0..=359.99,
                        1.,
                        "°",
                    );
                });
                if (*angle - before).abs() > f64::EPSILON {
                    self.queue_angle(&self.selection.clone(), item.angle);
                }
            }
            if self.document.config.raw.menus[self.selection.menu]
                .theme
                .preset
                .unwrap_or_else(|| self.document.config.raw.theme.preset())
                == Preset::Pie
            {
                ui.label(
                    egui::RichText::new(
                        "Pie uses this angle as a guide and keeps all sectors equal.",
                    )
                    .size(11.0)
                    .color(ovenling_ui::muted(ui)),
                );
            }
            return;
        }
        let (name_label, icon_button) = ui
            .horizontal(|ui| {
                let label = ui.label("Name");
                let button = ui
                    .with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add(
                            super::Icon::Image
                                .button("Choose icon…")
                                .frame(false)
                                .small(),
                        )
                    })
                    .inner;
                (label, button)
            })
            .inner;
        let name = ui
            .add(single_line(&mut item.label).id_salt("item-name"))
            .labelled_by(name_label.id);
        if name.changed() {
            self.queue_set(path.field("label"), &item.label);
        }
        if item.label.trim().is_empty() {
            ovenling_ui::invalid(ui, &name, name.rect, "Enter an item name.");
            inline_error(ui, "Enter an item name.");
        }
        self.item_icon_popup(&icon_button, &path, item.icon.as_deref());
        ui.separator();
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 7.0);
            self.action_properties(ui, &path, &mut item);
        });
    }

    fn item_icon_popup(&mut self, button: &egui::Response, path: &DataPath, icon: Option<&str>) {
        let frame = egui::Frame::popup(&button.ctx.style()).inner_margin(12);
        egui::Popup::menu(button)
            .width(328.0)
            .frame(frame)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.set_width(302.0);
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 7.0);
                let button_size = [ui.available_width(), ovenling_ui::CONTROL_HEIGHT];
                for (glyph, label, source) in [
                    (
                        super::Icon::Palette,
                        "Browse Lucide icons…",
                        super::icons::Source::Lucide,
                    ),
                    (
                        super::Icon::Images,
                        "Browse system icons…",
                        super::icons::Source::System,
                    ),
                ] {
                    if ui.add_sized(button_size, glyph.button(label)).clicked() {
                        self.recording_shortcut = None;
                        self.icon_picker
                            .open(self.selection.clone(), ui.ctx(), source);
                        ui.close();
                    }
                }

                ui.separator();
                let choices = self.document.config.raw.menus[self.selection.menu]
                    .items
                    .clone();
                if choices.iter().any(|choice| choice.icon.is_some()) {
                    ui.label("Icons in this menu");
                    ui.horizontal_wrapped(|ui| {
                        for choice in choices {
                            if let (Some(icon), Some(texture)) =
                                (choice.icon, self.preview.icon_texture(ui.ctx(), &choice.id))
                                && ui
                                    .add(egui::Button::image(egui::Image::new((
                                        texture.id(),
                                        egui::vec2(30.0, 30.0),
                                    ))))
                                    .on_hover_text(&choice.label)
                                    .clicked()
                            {
                                self.queue_set(path.field("icon"), &icon);
                                ui.close();
                            }
                        }
                    });
                }

                ui.label("Quick choices");
                ui.horizontal_wrapped(|ui| {
                    for (label, value) in [
                        ("Folder", "folder"),
                        ("Web", "web-browser"),
                        ("Terminal", "utilities-terminal"),
                        ("Star", "emoji:⭐"),
                        ("Leaf", "emoji:🌿"),
                        ("Settings", "preferences-system"),
                    ] {
                        #[cfg(windows)]
                        let value = match value {
                            "folder" => "lucide:folder",
                            "web-browser" => "lucide:globe",
                            "utilities-terminal" => "lucide:terminal",
                            "preferences-system" => "lucide:settings",
                            other => other,
                        };
                        if self.icon_picker.button(ui, value, label) {
                            self.queue_set(path.field("icon"), &value);
                            ui.close();
                        }
                    }
                });
                ui.separator();
                let mut reference = icon.unwrap_or_default().to_owned();
                if text(ui, "Icon reference", &mut reference) {
                    self.queue_set(path.field("icon"), &nonempty(reference));
                }
                ui.label(
                    egui::RichText::new("Name, path, URL, or data URI")
                        .size(13.0)
                        .color(ovenling_ui::muted(ui)),
                );
                if ui
                    .add_sized(
                        button_size,
                        super::Icon::Automatic.button("Use automatic icon"),
                    )
                    .clicked()
                {
                    self.queue_set(path.field("icon"), &Option::<String>::None);
                    ui.close();
                }
            });
    }

    fn folder_controls(&mut self, ui: &mut egui::Ui) {
        ui.label("Folders contain another ring of items.");
        if ui.button("Edit center action…").clicked() {
            let mut center = self.selection.clone();
            center.center = true;
            self.choose(center);
            return;
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add(super::Icon::FilePlus.button("Child action"))
                .clicked()
            {
                self.add_item(false);
            }
            if ui
                .add(super::Icon::FolderPlus.button("Child folder"))
                .clicked()
            {
                self.add_item(true);
            }
        });
    }

    fn action_properties(&mut self, ui: &mut egui::Ui, path: &DataPath, item: &mut RawItem) {
        let before = match &item.action {
            Some(RawAction::Exec { .. }) => Kind::Command,
            Some(RawAction::DesktopEntry { .. }) => Kind::Application,
            Some(RawAction::Open { .. }) => Kind::Open,
            Some(RawAction::Hotkey { .. }) => Kind::Hotkey,
            Some(RawAction::Paste { .. }) => Kind::Paste,
            Some(RawAction::Macro { .. }) => Kind::Macro,
            Some(RawAction::Callback { .. }) => Kind::Callback,
            None => Kind::Folder,
        };
        let file_menu = self.document.config.raw.menus[self.selection.menu]
            .file_selection
            .is_some();
        let kind = select_action_kind(ui, before, file_menu, self.selection.center);
        if kind != before {
            self.recording_shortcut = None;
            if item.center.is_some() {
                self.queue_set(path.field("center"), &Option::<RawItem>::None);
            }
            item.action = kind.action();
            self.queue_set(path.field("action"), &item.action);
            self.queue_set(
                path.field("children"),
                &if kind == Kind::Folder {
                    Some(Vec::<u8>::new())
                } else {
                    None
                },
            );
        }
        ui.add_space(4.0);
        if let Some(action) = &mut item.action {
            let original = action.clone();
            match action {
                RawAction::DesktopEntry { id } => self.application_field(ui, id),
                RawAction::Macro { steps } => {
                    if let Some(index) = macro_fields(ui, steps) {
                        self.action_recording = Some(super::recording::ActionRecording::single(
                            self.selection.clone(),
                            steps.clone(),
                            index,
                        ));
                    }
                }
                RawAction::Paste {
                    text: content,
                    keys,
                } => {
                    let label = ui.label("Text to paste");
                    ui.add(
                        egui::TextEdit::multiline(content)
                            .margin(egui::Margin::symmetric(12, 8))
                            .desired_rows(3)
                            .desired_width(f32::INFINITY),
                    )
                    .labelled_by(label.id);
                    self.shortcut_field(ui, "Paste shortcut", Some(keys), ShortcutKind::Paste);
                }
                _ => action_fields(ui, action, file_menu),
            }
            if matches!(action, RawAction::Hotkey { .. } | RawAction::Macro { .. })
                && ui
                    .add(super::Icon::Keyboard.button("Record keys…"))
                    .clicked()
            {
                self.recording_shortcut = None;
                self.action_recording = Some(super::recording::ActionRecording::new(
                    self.selection.clone(),
                    matches!(action, RawAction::Macro { .. }),
                ));
            }
            if *action != original {
                self.queue_set(path.field("action"), action);
            }
        } else {
            self.folder_controls(ui);
        }
        ui.add_space(4.0);
        ui.separator();
        if !self.selection.center
            && self.shortcut_field(
                ui,
                "Menu shortcut",
                item.shortcut.as_deref(),
                ShortcutKind::Menu,
            )
        {
            self.queue_set(path.field("shortcut"), &Option::<String>::None);
        }
    }

    fn application_field(&self, ui: &mut egui::Ui, id: &mut String) {
        let label = ui.label("Application");
        let applications = self.applications.as_deref().unwrap_or_default();
        egui::ComboBox::from_id_salt("application-picker")
            .icon(ovenling_ui::chevron)
            .truncate()
            .width(ui.available_width())
            .selected_text(
                applications
                    .iter()
                    .find(|(_, value)| value == id)
                    .map_or(id.as_str(), |(name, _)| name.as_str()),
            )
            .show_ui(ui, |ui| {
                if self.applications.is_none() {
                    ovenling_ui::loading(ui, "Finding applications…");
                } else if applications.is_empty() {
                    ovenling_ui::empty(
                        ui,
                        "No applications found",
                        "Enter a path in Technical details.",
                        None,
                    );
                }
                for (name, value) in applications {
                    ui.selectable_value(id, value.clone(), name);
                }
            })
            .response
            .labelled_by(label.id);
        ui.collapsing("Technical details", |ui| {
            text(
                ui,
                if cfg!(windows) {
                    "Start menu shortcut or executable"
                } else {
                    "Desktop entry ID"
                },
                id,
            );
        });
    }

    fn shortcut_field(
        &mut self,
        ui: &mut egui::Ui,
        label: &str,
        keys: Option<&str>,
        kind: ShortcutKind,
    ) -> bool {
        ui.label(label);
        let recording = self
            .recording_shortcut
            .as_ref()
            .is_some_and(|recording| recording.matches(&self.selection, kind));
        let mut clear = false;
        ovenling_ui::shortcut_controls(ui, |ui| {
            if kind == ShortcutKind::Menu && keys.is_some() && !recording {
                clear = ui
                    .add_sized(
                        [32., ovenling_ui::CONTROL_HEIGHT],
                        super::Icon::Close.control("Clear menu shortcut"),
                    )
                    .clicked();
            }
            let button = if recording {
                super::Icon::Close.button("Cancel")
            } else {
                super::Icon::Record.button("Record")
            };
            let record = ui.add_sized([100., ovenling_ui::CONTROL_HEIGHT], button);
            let key = ovenling_ui::keycap(ui, keys.unwrap_or("Unbound"), recording);
            if record.clicked() || key.clicked() {
                self.recording_shortcut =
                    (!recording).then(|| ShortcutRecording::new(self.selection.clone(), kind));
            }
        });
        if recording {
            let hint = match kind {
                ShortcutKind::Menu => {
                    "Press a letter, symbol, function key or Super. Escape cancels."
                }
                ShortcutKind::Paste => "Press the shortcut to paste with. Escape cancels.",
            };
            ui.label(
                egui::RichText::new(hint)
                    .size(13.0)
                    .color(ovenling_ui::muted(ui)),
            );
        }
        clear
    }

    #[allow(clippy::too_many_lines)] // One inspector form, in display order.
    pub(super) fn menu_properties(&mut self, ui: &mut egui::Ui) {
        let Some(mut menu) = self
            .document
            .config
            .raw
            .menus
            .get(self.selection.menu)
            .cloned()
        else {
            return;
        };
        let path = DataPath::menu(self.selection.menu);
        if self.validation_target.as_ref() == Some(&self.selection)
            && let Some(message) = &self.validation
        {
            inline_error(ui, message);
        }
        if text(ui, "Name", &mut menu.label) {
            self.queue_set(path.field("label"), &menu.label);
        }
        ui.collapsing("Advanced", |ui| {
            let old_id = menu.id.clone();
            if text(ui, "Menu ID", &mut menu.id) {
                self.queue_set(path.field("id"), &menu.id);
                if self.document.config.raw.default_menu == old_id {
                    self.queue_set(DataPath::default().field("default_menu"), &menu.id);
                }
            }
        });
        if self.settings_page.is_none() {
            ui.add_space(12.0);
            ui.separator();
            if ui
                .add(super::Icon::Settings.button("Open this menu's settings"))
                .clicked()
            {
                self.open_settings(super::SettingsPage::Menu);
            }
        }
        ui.add_space(12.0);
        ui.separator();
        ovenling_ui::heading(ui, "Show when");
        self.menu_context(ui, &path, &menu);
    }

    fn menu_context(&mut self, ui: &mut egui::Ui, path: &DataPath, menu: &RawMenu) {
        let mut file_rule = menu.file_selection.clone();
        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(file_rule.is_none(), "Desktop")
                .clicked()
            {
                file_rule = None;
            }
            if ui
                .selectable_label(file_rule.is_some(), "File selection")
                .clicked()
            {
                file_rule.get_or_insert_with(RawFileSelection::default);
            }
        });
        if let Some(rule) = &mut file_rule {
            file_selection_fields(ui, rule);
            if menu.id == self.document.config.raw.default_menu {
                ui.label(
                    egui::RichText::new("To open Swirl without files, choose a desktop menu as the default in Global settings.")
                        .color(ovenling_ui::muted(ui)),
                );
            }
        } else {
            self.desktop_conditions(ui, path, menu.when.as_ref());
        }
        if file_rule != menu.file_selection {
            self.queue_set(path.field("fileSelection"), &file_rule);
        }
    }

    fn desktop_conditions(
        &mut self,
        ui: &mut egui::Ui,
        path: &DataPath,
        configured: Option<&Conditions>,
    ) {
        let has_conditions = configured.is_some_and(|when| *when != Conditions::default());
        if !has_conditions && self.editing_conditions != Some(self.selection.menu) {
            ui.label("Always");
            if ui
                .add(super::Icon::Filter.button("Add condition"))
                .clicked()
            {
                self.editing_conditions = Some(self.selection.menu);
            }
            let mut monitor = None;
            self.screen_area.monitor_selector(ui, &mut monitor);
            if monitor.is_some() {
                self.queue_set(
                    path.field("when"),
                    &Conditions {
                        screen_region: monitor,
                        ..Conditions::default()
                    },
                );
            }
            return;
        }
        if ui.add(super::Icon::Eye.button("Show always")).clicked() {
            self.queue_set(path.field("when"), &Option::<Conditions>::None);
            self.editing_conditions = None;
            return;
        }
        ui.label(egui::RichText::new("Match all of these").size(12.0).color(ovenling_ui::muted(ui)))
            .on_hover_text("Matching is case-sensitive. * matches any text; ? matches one character. Leave a field empty to match anything.");
        let mut conditions = configured.cloned().unwrap_or_default();
        let mut app = conditions.application.clone().unwrap_or_default();
        text(ui, "Application", &mut app);
        conditions.application = nonempty(app);
        let mut title = conditions.window_title.clone().unwrap_or_default();
        text(ui, "Window title", &mut title);
        conditions.window_title = nonempty(title);
        self.screen_area
            .fields(ui, self.selection.menu, &mut conditions.screen_region);
        let next = if conditions == Conditions::default() {
            None
        } else {
            Some(conditions)
        };
        if configured != next.as_ref() {
            self.queue_set(path.field("when"), &next);
        }
    }

    #[allow(clippy::cast_possible_truncation)] // Bounded logical-pixel distances become egui coordinates.
    pub(super) fn interaction_properties(&mut self, ui: &mut egui::Ui) {
        ui.spacing_mut().interact_size.y = ovenling_ui::CONTROL_HEIGHT;
        let mut interaction = self.document.config.raw.interaction;
        let previous = interaction;
        egui::Grid::new("gesture-details")
            .num_columns(3)
            .spacing([8.0, 8.0])
            .show(ui, |ui| {
                let defaults = swirl_daemon::config::RawInteraction::default();
                for (name, value, default, min, max, unit, help) in [
                    (
                        "Dead zone",
                        &mut interaction.dead_zone_px,
                        defaults.dead_zone_px,
                        0.0,
                        37.0,
                        " px",
                        "Movement near the center does not select an item.",
                    ),
                    (
                        "Selection radius",
                        &mut interaction.selection_radius_px,
                        defaults.selection_radius_px,
                        1.0,
                        300.0,
                        " px",
                        "Reserved item-center radius; does not change visual layout.",
                    ),
                    (
                        "Selection stability",
                        &mut interaction.hysteresis_degrees,
                        defaults.hysteresis_degrees,
                        0.0,
                        45.0,
                        "°",
                        "Extra angle before selection switches to a neighboring item.",
                    ),
                ] {
                    super::navigation::mark(ui, name);
                    ui.label(name).on_hover_text(help);
                    let response =
                        ovenling_ui::number(ui, 100., name, value, min..=max, 0.5, unit).response();
                    if unit == " px"
                        && (response.hovered() || response.has_focus() || response.dragged())
                    {
                        self.distance_guide = Some((*value as f32, format!("{name}: {value:.0}")));
                    }
                    response.on_hover_text(help);
                    if ovenling_ui::reset(
                        ui,
                        (*value - default).abs() > f64::EPSILON,
                        &format!("{default}{unit}"),
                    )
                    .clicked()
                    {
                        *value = default;
                    }
                    ui.end_row();
                }
                super::navigation::mark(ui, "Tap-to-open window");
                ui.label("Tap-to-open window").on_hover_text(
                    "0 disables tap-to-open. Hold-and-release modes ignore this setting.",
                );
                ovenling_ui::number(
                    ui,
                    100.,
                    "Tap-to-open window",
                    &mut interaction.sticky_tap_ms,
                    0..=2000,
                    1.,
                    " ms",
                );
                if ovenling_ui::reset(
                    ui,
                    interaction.sticky_tap_ms != defaults.sticky_tap_ms,
                    &format!("{} ms", defaults.sticky_tap_ms),
                )
                .clicked()
                {
                    interaction.sticky_tap_ms = defaults.sticky_tap_ms;
                }
                ui.end_row();
            });
        ui.add_space(6.0);
        if ui
            .add(
                super::Icon::Reset
                    .button("Reset interaction defaults")
                    .frame(false),
            )
            .clicked()
        {
            interaction = swirl_daemon::config::RawInteraction::default();
            self.folder_slider_max = 500.0;
        }
        if interaction != previous {
            self.queue_set(DataPath::default().field("interaction"), &interaction);
        }
    }
}

#[allow(clippy::cast_possible_truncation)] // Angles are bounded before becoming painter coordinates.
fn angle_dial(ui: &mut egui::Ui, angle: &mut f64) {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(138.0, 138.0), egui::Sense::click_and_drag());
    let center = rect.center();
    if (response.clicked() || response.dragged())
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let delta = pointer - center;
        if delta.length() > 5.0 {
            *angle = f64::from(delta.angle().to_degrees()).rem_euclid(360.0);
        }
    }
    let p = ui.painter();
    let stroke = egui::Stroke::new(1.5, ovenling_ui::muted(ui));
    let r = 57.0;
    p.circle_stroke(center, r, stroke);
    p.line_segment(
        [center - egui::vec2(r, 0.0), center + egui::vec2(r, 0.0)],
        stroke,
    );
    p.line_segment(
        [center - egui::vec2(0.0, r), center + egui::vec2(0.0, r)],
        stroke,
    );
    let a = angle.to_radians() as f32;
    p.circle_filled(
        center + egui::vec2(a.cos(), a.sin()) * r,
        8.0,
        ovenling_ui::surface(ui, ovenling_ui::ACCENT),
    );
    response.on_hover_text("Drag to set the angle: 0° right, 90° down, 180° left, 270° up.");
}

fn single_line(value: &mut String) -> egui::TextEdit<'_> {
    ovenling_ui::text(value, "").desired_width(f32::INFINITY)
}

fn text(ui: &mut egui::Ui, label: &str, value: &mut String) -> bool {
    let heading = ui.label(label);
    ui.add(single_line(value).id_salt(label))
        .labelled_by(heading.id)
        .changed()
}
fn nonempty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn file_selection_fields(ui: &mut egui::Ui, rule: &mut RawFileSelection) {
    ui.horizontal_wrapped(|ui| {
        if ui.radio(!rule.all, "Specific types").clicked() && rule.all {
            *rule = RawFileSelection::default();
        }
        if ui.radio(rule.all, "All files").clicked() {
            *rule = RawFileSelection {
                all: true,
                kinds: Vec::new(),
            };
        }
    });
    if rule.all {
        return;
    }
    ui.vertical(|ui| {
        for (kind, label) in [
            (FileKind::Image, "Images"),
            (FileKind::Video, "Videos"),
            (FileKind::Audio, "Audio"),
            (FileKind::Other, "Other files"),
        ] {
            let mut selected = rule.kinds.contains(&kind);
            if super::settings_switch(ui, &mut selected, label).changed() {
                if selected {
                    rule.kinds.push(kind);
                    rule.kinds.sort_unstable();
                } else {
                    rule.kinds.retain(|&existing| existing != kind);
                }
            }
        }
    });
    ui.label(
        egui::RichText::new(if rule.kinds.is_empty() {
            "Choose at least one file type."
        } else {
            "Every checked type is required for a match."
        })
        .color(ovenling_ui::muted(ui)),
    );
}

fn select_action_kind(ui: &mut egui::Ui, before: Kind, file_menu: bool, center: bool) -> Kind {
    let kind_label = ui.label(ovenling_ui::section_title(ui, "What it does"));
    let mut kind = before;
    egui::ComboBox::from_id_salt("action-type")
        .icon(ovenling_ui::chevron)
        .width(ui.available_width())
        .selected_text(kind.label())
        .show_ui(ui, |ui| {
            for value in [
                Kind::Command,
                Kind::Application,
                Kind::Open,
                Kind::Hotkey,
                Kind::Paste,
                Kind::Macro,
                Kind::Folder,
            ] {
                if center && value == Kind::Folder {
                    continue;
                }
                if !file_menu || matches!(value, Kind::Command | Kind::Folder) {
                    ui.selectable_value(&mut kind, value, value.label());
                }
            }
            if before == Kind::Callback && !file_menu {
                ui.selectable_value(&mut kind, Kind::Callback, "Lua callback");
            }
        })
        .response
        .labelled_by(kind_label.id);
    kind
}

fn missing_program(argv: &[String]) -> bool {
    argv.first().is_none_or(|program| program.trim().is_empty())
}

fn inline_error(ui: &mut egui::Ui, message: &str) {
    ovenling_ui::banner(ui, ovenling_ui::Severity::Error, message);
}

fn action_fields(ui: &mut egui::Ui, action: &mut RawAction, file_menu: bool) {
    match action {
        RawAction::Exec { argv } => {
            let program_label = ui.label("Program");
            let mut remove = None;
            if argv.is_empty() {
                let mut program = String::new();
                let response = ui
                    .add(single_line(&mut program).id_salt("program"))
                    .labelled_by(program_label.id);
                if response.changed() {
                    argv.push(program);
                }
                if missing_program(argv) {
                    ovenling_ui::invalid(ui, &response, response.rect, "Enter a program to run.");
                }
            } else if command_input(ui, &mut argv[0], program_label.id, "Remove program", true) {
                remove = Some(0);
            }
            if missing_program(argv) {
                inline_error(ui, "Enter a program to run.");
            }
            if argv.len() > 1 {
                ui.add_space(3.0);
                let label = ui.label("Arguments");
                for (index, argument) in argv.iter_mut().enumerate().skip(1) {
                    if ui
                        .push_id(index, |ui| {
                            command_input(
                                ui,
                                argument,
                                label.id,
                                format!("Remove argument {index}"),
                                false,
                            )
                        })
                        .inner
                    {
                        remove = Some(index);
                    }
                }
            }
            if let Some(index) = remove {
                argv.remove(index);
            }
            if ui.add(super::Icon::Plus.button("Add argument")).clicked() {
                if argv.is_empty() {
                    argv.push(String::new());
                }
                argv.push(String::new());
            }
            if file_menu {
                ui.label(
                    egui::RichText::new(
                        "Swirl appends the selected file paths to the command arguments.",
                    )
                    .color(ovenling_ui::muted(ui)),
                );
            }
        }
        RawAction::Open { target } => {
            text(ui, "File, directory, or URL", target);
        }
        RawAction::Hotkey { keys } => {
            ui.label(egui::RichText::new(keys.as_str()).strong());
        }
        RawAction::DesktopEntry { .. } | RawAction::Paste { .. } | RawAction::Macro { .. } => {}
        RawAction::Callback { .. } => {
            ui.colored_label(
                ovenling_ui::surface(ui, ovenling_ui::ACCENT),
                "Custom Lua callback preserved",
            );
            ui.label("Edit the original Lua to change its behavior. Name, icon, angle, shortcut, and tree position remain editable here.");
        }
    }
}

fn command_input(
    ui: &mut egui::Ui,
    value: &mut String,
    label: egui::Id,
    remove: impl Into<String>,
    program: bool,
) -> bool {
    ui.horizontal(|ui| {
        let width = ui.available_width() - 40.0 - ui.spacing().item_spacing.x;
        let response = ui
            .add_sized(
                [width.max(32.0), ovenling_ui::CONTROL_HEIGHT],
                single_line(value),
            )
            .labelled_by(label);
        if program && value.trim().is_empty() {
            ovenling_ui::invalid(ui, &response, response.rect, "Enter a program to run.");
        }
        ui.add_sized(
            [40.0, ovenling_ui::CONTROL_HEIGHT],
            super::Icon::Close.control(remove),
        )
        .clicked()
    })
    .inner
}
pub(super) fn modes() -> [(&'static str, MenuBehavior); 5] {
    [
        ("Hold and steer", MenuBehavior::default()),
        (
            "Click to navigate and activate",
            MenuBehavior {
                click_required: true,
                ..Default::default()
            },
        ),
        (
            "Hover to navigate and activate",
            MenuBehavior {
                hover: true,
                ..Default::default()
            },
        ),
        (
            "Hold + click folders",
            MenuBehavior {
                click_required: true,
                release_to_activate: true,
                ..Default::default()
            },
        ),
        (
            "Hold + hover folders",
            MenuBehavior {
                hover: true,
                click_required: true,
                release_to_activate: true,
                ..Default::default()
            },
        ),
    ]
}
pub(super) fn is_standard_mode(behavior: MenuBehavior) -> bool {
    let normalized = MenuBehavior {
        centered: false,
        anchored: false,
        ..behavior
    };
    modes().iter().any(|(_, preset)| *preset == normalized)
}
pub(super) fn mode_description(b: MenuBehavior) -> &'static str {
    if b.release_to_activate {
        if b.hover {
            "Hold the shortcut. Hover to open folders; click or release to run an action."
        } else {
            "Hold the shortcut. Click to open folders; click or release to run an action."
        }
    } else if b.click_required {
        "The menu stays open until an explicit click or keyboard confirmation."
    } else if b.hover {
        "Folders and actions activate on hover beyond the activation threshold."
    } else {
        "Hold the opening shortcut, steer through folders, and release to activate."
    }
}
/// Returns the step whose key should be recorded.
#[allow(clippy::too_many_lines)] // Keep row layout and deferred list edits together.
fn macro_fields(ui: &mut egui::Ui, steps: &mut Vec<RawInputStep>) -> Option<usize> {
    let mut record = None;
    let mut remove = None;
    let mut reorder = None;
    egui::ScrollArea::vertical()
        .id_salt("macro-steps")
        .max_height(300.0)
        .show(ui, |ui| {
            for (index, step) in steps.iter_mut().enumerate() {
                ui.push_id(index, |ui| {
                    let row = ui
                        .horizontal(|ui| {
                            let drag = ui.add_sized(
                                [22.0, ovenling_ui::CONTROL_HEIGHT],
                                super::Icon::Grip
                                    .control("Drag to reorder step")
                                    .sense(egui::Sense::drag()),
                            );
                            drag.dnd_set_drag_payload(index);
                            if let RawInputStep::Delay { .. } = step {
                                ui.label("Wait");
                            } else {
                                match &*step {
                                    RawInputStep::KeyDown { key } | RawInputStep::KeyUp { key } => {
                                        egui::Frame::new()
                                            .fill(ui.visuals().widgets.inactive.bg_fill)
                                            .stroke(ui.visuals().widgets.inactive.bg_stroke)
                                            .corner_radius(4)
                                            .inner_margin(egui::Margin::symmetric(9, 4))
                                            .show(ui, |ui| {
                                                ui.label(egui::RichText::new(key).strong());
                                            });
                                        ui.label(if matches!(step, RawInputStep::KeyDown { .. }) {
                                            "down"
                                        } else {
                                            "up"
                                        });
                                    }
                                    _ => {
                                        ui.label(super::recording::step_label(step));
                                    }
                                }
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.add(super::Icon::Close.control("Remove step")).clicked() {
                                        remove = Some(index);
                                    }
                                    if let RawInputStep::Delay { ms } = step {
                                        ovenling_ui::number(
                                            ui,
                                            106.,
                                            "Wait",
                                            ms,
                                            0..=10000,
                                            1.,
                                            " ms",
                                        );
                                    } else if matches!(
                                        step,
                                        RawInputStep::KeyDown { .. }
                                            | RawInputStep::KeyUp { .. }
                                            | RawInputStep::Hotkey { .. }
                                    ) && ui
                                        .add(super::Icon::Record.button("Record"))
                                        .clicked()
                                    {
                                        record = Some(index);
                                    }
                                },
                            );
                        })
                        .response;
                    if row.dnd_hover_payload::<usize>().is_some() {
                        ui.painter().hline(
                            row.rect.x_range(),
                            row.rect.top(),
                            egui::Stroke::new(2.0, ovenling_ui::surface(ui, ovenling_ui::ACCENT)),
                        );
                    }
                    if let Some(from) = row.dnd_release_payload::<usize>() {
                        reorder = Some((*from, index));
                    }
                });
            }
        });
    if let Some(index) = remove {
        steps.remove(index);
        record = None;
    } else if let Some((from, to)) = reorder {
        let step = steps.remove(from);
        steps.insert(to, step);
        record = None;
    }
    ui.horizontal_wrapped(|ui| {
        if ui.add(super::Icon::Plus.button("Key down")).clicked() {
            steps.push(RawInputStep::KeyDown { key: "a".into() });
            record = Some(steps.len() - 1);
        }
        if ui.add(super::Icon::Plus.button("Key up")).clicked() {
            steps.push(RawInputStep::KeyUp { key: "a".into() });
            record = Some(steps.len() - 1);
        }
        if ui.add(super::Icon::Clock.button("Wait")).clicked() {
            steps.push(RawInputStep::Delay { ms: 16 });
        }
    });
    record
}
