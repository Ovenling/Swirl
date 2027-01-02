//! Native editor window; no actions are executed by the preview.
use crate::{
    document::{DataPath, Document, Edit},
    storage,
};
use egui::{Color32, Key, KeyboardShortcut, Modifiers, RichText, ViewportCommand};
use std::path::PathBuf;

mod appearance;
mod errors;
mod files;
mod fonts;
mod icons;
mod lucide;
mod navigation;
mod preview;
mod properties;
mod recording;
mod region;
mod settings;
mod tree;

use lucide::Icon;

pub(crate) fn window_icon() -> egui::IconData {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(include_bytes!(
        "../../../assets/icons/hicolor/64x64/apps/ing.ovenl.swirl.png"
    )));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder
        .read_info()
        .expect("Bundled Swirl icon must be a valid PNG");
    let mut bytes = vec![
        0;
        reader
            .output_buffer_size()
            .expect("Bundled icon has a bounded size")
    ];
    let info = reader
        .next_frame(&mut bytes)
        .expect("Bundled Swirl icon must decode");
    bytes.truncate(info.buffer_size());
    egui::IconData {
        rgba: bytes,
        width: info.width,
        height: info.height,
    }
}

fn app_icon(ctx: &egui::Context) -> egui::TextureHandle {
    let icon = window_icon();
    ctx.load_texture(
        "swirl-app-icon",
        egui::ColorImage::from_rgba_unmultiplied(
            [icon.width as usize, icon.height as usize],
            &icon.rgba,
        ),
        egui::TextureOptions::LINEAR,
    )
}

fn settings_switch(ui: &mut egui::Ui, value: &mut bool, label: &str) -> egui::Response {
    let response = ovenling_ui::switch_row(ui, value, label).0;
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), *value, label)
    });
    response
}

fn tab(ui: &mut egui::Ui, icon: Icon, label: &str, selected: bool) -> egui::Response {
    let accent = ovenling_ui::surface(ui, ovenling_ui::ACCENT);
    let muted = ovenling_ui::muted(ui);
    let compact = ui.max_rect().width() < 360.0;
    let width = ((ui.max_rect().width() - 2.0 * ui.spacing().item_spacing.x) / 3.0)
        .min(if label.len() > 7 { 122.0 } else { 98.0 });
    let response = ui
        .scope(|ui| {
            ui.visuals_mut().override_text_color = Some(if selected { accent } else { muted });
            if compact {
                ui.add_sized(
                    [width, ovenling_ui::SUMMARY_HEIGHT],
                    egui::Button::new(RichText::new(label).size(ovenling_ui::SMALL_SIZE))
                        .selected(selected)
                        .frame(false),
                )
            } else {
                ui.add_sized(
                    [width, ovenling_ui::SUMMARY_HEIGHT],
                    icon.button(label).selected(selected).frame(false),
                )
            }
        })
        .inner;
    ovenling_ui::focus_ring(ui, &response);
    if selected {
        ui.painter().hline(
            response.rect.x_range(),
            response.rect.bottom() + 3.0,
            egui::Stroke::new(2.0_f32, accent),
        );
    }
    response
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Selection {
    center: bool,
    menu: usize,
    items: Vec<usize>,
}
impl Selection {
    fn path(&self) -> DataPath {
        let mut path = DataPath::menu(self.menu);
        for (depth, index) in self.items.iter().enumerate() {
            path = path
                .field(if depth == 0 { "items" } else { "children" })
                .index(*index);
        }
        if self.center {
            path.field("center")
        } else {
            path
        }
    }
    fn item<'a>(
        &self,
        raw: &'a swirl_daemon::config::RawConfig,
    ) -> Option<&'a swirl_daemon::config::RawItem> {
        if self.center && self.items.is_empty() {
            return raw.menus.get(self.menu)?.center.as_deref();
        }
        let mut items = &raw.menus.get(self.menu)?.items;
        for (depth, index) in self.items.iter().enumerate() {
            let item = items.get(*index)?;
            if depth + 1 == self.items.len() {
                return if self.center {
                    item.center.as_deref()
                } else {
                    Some(item)
                };
            }
            items = item.children.as_ref()?;
        }
        None
    }

    fn siblings<'a>(
        &self,
        raw: &'a swirl_daemon::config::RawConfig,
    ) -> Option<&'a [swirl_daemon::config::RawItem]> {
        let mut items = raw.menus.get(self.menu)?.items.as_slice();
        for index in self.items.iter().take(self.items.len().saturating_sub(1)) {
            items = items.get(*index)?.children.as_deref()?;
        }
        Some(items)
    }

    fn sibling(&self, index: usize) -> Option<Self> {
        let mut sibling = self.clone();
        *sibling.items.last_mut()? = index;
        Some(sibling)
    }
}

fn angle_edits(
    raw: &swirl_daemon::config::RawConfig,
    selection: &Selection,
    angle: Option<f64>,
) -> Result<Vec<Edit>, String> {
    let previous = selection.item(raw).ok_or("Invalid item selection")?.angle;
    let mut edits = vec![Edit::set(selection.path().field("angle"), &angle)?];
    let Some(angle) = angle else {
        return Ok(edits);
    };
    let selected = selection.items.last().copied().ok_or("Select an item")?;
    if let Some((index, _)) = selection
        .siblings(raw)
        .ok_or("Invalid item selection")?
        .iter()
        .enumerate()
        .find(|(index, item)| *index != selected && item.angle == Some(angle))
    {
        let sibling = selection.sibling(index).ok_or("Select an item")?;
        edits.push(Edit::set(sibling.path().field("angle"), &previous)?);
    }
    Ok(edits)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Inspector {
    Item,
    Menu,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemTab {
    Action,
    Placement,
    Advanced,
}
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum SettingsTab {
    Appearance,
    Interaction,
    Advanced,
}
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum SettingsPage {
    Menu,
    MenuAppearance,
    MenuAdvanced,
    Global(SettingsTab),
}
#[derive(Clone, Copy)]
enum Pending {
    Close,
    Conflict,
}

struct SettingsSnapshot {
    config: swirl_daemon::config::RawConfig,
    keys: Option<swirl_daemon::global_shortcuts::Draft>,
}

pub struct EditorApp {
    navigation: navigation::Navigation,
    deleting: Option<Selection>,
    feedback: Option<&'static str>,
    settings_snapshot: Option<SettingsSnapshot>,
    settings_history: ovenling_ui::History<Option<swirl_daemon::global_shortcuts::Draft>>,
    desktop: ovenling_ui::Appearance,
    document: Document,
    path: Option<PathBuf>,
    expected: Option<String>,
    selection: Selection,
    inspector: Inspector,
    item_tab: ItemTab,
    settings_page: Option<SettingsPage>,
    folder_slider_max: f64,
    edits: Vec<Edit>,
    status: String,
    error: Option<String>,
    save_failure: Option<errors::SaveFailure>,
    error_details: bool,
    validation_tab: ItemTab,
    app_icon: egui::TextureHandle,
    icon_picker: icons::IconPicker,
    validation: Option<String>,
    validation_target: Option<Selection>,
    reveal_selection: bool,
    library: Option<swirl_daemon::menu_store::Library>,
    pending: Option<Pending>,
    allow_close: bool,
    preview: preview::Preview,
    tree_filter: String,
    last_title: &'static str,
    distance_guide: Option<(f32, String)>,
    editing_conditions: Option<usize>,
    screen_area: region::ScreenArea,
    global_keys: Option<swirl_daemon::global_shortcuts::Draft>,
    #[cfg(unix)]
    display: Option<winit::event_loop::OwnedDisplayHandle>,
    global_recorder: ovenling_shortcut_editor::Recorder,
    recording_shortcut: Option<recording::ShortcutRecording>,
    action_recording: Option<recording::ActionRecording>,
    applications: Option<Vec<(String, String)>>,
    applications_rx: std::sync::mpsc::Receiver<Vec<(String, String)>>,
}

#[cfg(windows)]
use swirl_daemon::desktop::applications as installed_applications;
#[cfg(unix)]
fn installed_applications() -> Vec<(String, String)> {
    let mut seen = std::collections::HashSet::new();
    let mut applications = vec![];
    for path in
        freedesktop_desktop_entry::Iter::new(freedesktop_desktop_entry::default_paths()).take(4096)
    {
        if let Ok(entry) =
            freedesktop_desktop_entry::DesktopEntry::from_path(path, Some(&[] as &[&str]))
        {
            if !seen.insert(entry.appid.clone()) || entry.hidden() || entry.no_display() {
                continue;
            }
            if let Some(name) = entry.name(&[] as &[&str]) {
                let id = if entry.appid.ends_with(".desktop") {
                    entry.appid.clone()
                } else {
                    format!("{}.desktop", entry.appid)
                };
                applications.push((name.into_owned(), id));
            }
        }
    }
    applications
}

impl EditorApp {
    /// Only native startup should create a menu in the user's profile.
    #[cfg(windows)]
    pub(crate) fn open_windows(context: &egui::Context) -> Self {
        let starter = swirl_daemon::config::seed_windows_library();
        let mut app = Self::create(context, None);
        if let Err(message) = starter {
            app.report_error(message);
        }
        app
    }

    #[cfg(unix)]
    #[must_use]
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        requested: Option<PathBuf>,
        display: winit::event_loop::OwnedDisplayHandle,
    ) -> Self {
        let mut app = Self::create(&cc.egui_ctx, requested);
        app.display = Some(display);
        app
    }
    pub(crate) fn create(context: &egui::Context, requested: Option<PathBuf>) -> Self {
        fonts::install(context);
        let candidate = requested;
        let (applications_tx, applications_rx) = std::sync::mpsc::channel();
        let repaint = context.clone();
        std::thread::spawn(move || {
            let mut applications = installed_applications();
            applications.sort_by_key(|a| a.0.to_lowercase());
            let _ = applications_tx.send(applications);
            repaint.request_repaint();
        });
        let mut app = Self {
            document: Document::new_menu(),
            path: None,
            expected: None,
            selection: Selection::default(),
            inspector: Inspector::Menu,
            item_tab: ItemTab::Action,
            navigation: navigation::Navigation::new(),
            deleting: None,
            feedback: None,
            settings_snapshot: None,
            settings_history: ovenling_ui::History::default(),
            desktop: ovenling_ui::Appearance::default(),
            settings_page: None,
            folder_slider_max: 500.0,
            edits: vec![],
            status: "New menu · choose an item to begin".into(),
            error: None,
            save_failure: None,
            error_details: false,
            validation_tab: ItemTab::Action,
            app_icon: app_icon(context),
            validation: None,
            validation_target: None,
            reveal_selection: false,
            icon_picker: icons::IconPicker::default(),
            library: None,
            pending: None,
            allow_close: false,
            preview: preview::Preview::new(context.clone()),
            tree_filter: String::new(),
            last_title: "",
            distance_guide: None,
            editing_conditions: None,
            screen_area: region::ScreenArea::default(),
            global_keys: None,
            #[cfg(unix)]
            display: None,
            global_recorder: ovenling_shortcut_editor::Recorder::default(),
            recording_shortcut: None,
            action_recording: None,
            applications: None,
            applications_rx,
        };
        if let Some(path) = candidate {
            app.open(path);
        } else {
            app.load_library();
        }
        if std::env::var_os("OVENLING_SHOW_SETTINGS").is_some_and(|v| v == "1") {
            app.open_settings(SettingsPage::Global(SettingsTab::Interaction));
        }
        app.revalidate();
        let _ = app
            .preview
            .prepare(app.document.revision, &app.document.config);
        app
    }
    fn revalidate(&mut self) {
        let error = match self.document.config.validate() {
            Ok(config) => {
                self.preview.set_config(self.document.revision, config);
                None
            }
            Err(error) => Some(error),
        };
        self.validation_tab = errors::tab(error.as_ref());
        self.validation_target = error
            .as_ref()
            .and_then(|error| errors::target(error, &self.document.config.raw));
        self.validation = error.map(|error| {
            if let Some(selection) = &self.validation_target {
                format!(
                    "{}: {error}",
                    errors::breadcrumb(selection, &self.document.config.raw)
                )
            } else {
                error.to_string()
            }
        });
    }
    fn open(&mut self, path: PathBuf) {
        match storage::read(&path)
            .and_then(|source| Document::from_source(&source).map(|doc| (source, doc)))
        {
            Ok((source, doc)) => {
                self.document = doc;
                self.expected = Some(source);
                self.path = Some(path);
                self.selection = Selection::default();
                self.inspector = Inspector::Menu;
                self.editing_conditions = None;
                self.preview.reset();
                self.tree_filter.clear();
                self.error = None;
                self.status = if self
                    .path
                    .as_ref()
                    .is_some_and(|p| storage::requires_save_as(p))
                {
                    "Opened a managed or read-only configuration"
                } else {
                    "Opened TOML configuration"
                }
                .into();
                self.revalidate();
            }
            Err(error) => self.report_error(error),
        }
    }
    fn queue_set(&mut self, path: DataPath, value: &impl serde::Serialize) {
        match Edit::set(path, value) {
            Ok(edit) => self.edits.push(edit),
            Err(error) => self.report_error(error),
        }
    }
    fn queue_angle(&mut self, selection: &Selection, angle: Option<f64>) {
        match angle_edits(&self.document.config.raw, selection, angle) {
            Ok(edits) => self.edits.extend(edits),
            Err(error) => self.report_error(error),
        }
    }
    fn choose(&mut self, selection: Selection) {
        if self.selection != selection {
            self.item_tab = ItemTab::Action;
        }
        self.preview.ring = selection.clone();
        self.preview.ring.center = false;
        if !selection.center {
            self.preview.ring.items.pop();
        }
        self.recording_shortcut = None;
        self.action_recording = None;
        self.selection = selection;
        self.inspector = if !self.selection.center && self.selection.items.is_empty() {
            Inspector::Menu
        } else {
            Inspector::Item
        };
    }
    fn confirm_close(&mut self, context: &egui::Context) {
        self.pending = None;
        self.allow_close = true;
        context.send_viewport_cmd(ViewportCommand::Close);
    }
    fn undo(&mut self, forward: bool) {
        let result = if forward {
            self.document.redo()
        } else {
            self.document.undo()
        };
        match result {
            Ok(()) => {
                self.revalidate();
                self.error = None;
                self.status = if forward { "Redone" } else { "Undone" }.into();
            }
            Err(error) => self.report_error(error),
        }
    }
    fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.deleting.is_some()
            || self.screen_area.picking()
            || self.navigation.about_open
            || self.pending.is_some()
            || self.global_recorder.is_open()
            || self.recording_shortcut.is_some()
            || self.action_recording.is_some()
            || self.icon_picker.is_open()
        {
            return;
        }
        if let Some(page) = self.settings_page {
            use ovenling_ui::Command;
            let step = ovenling_ui::category_step(ctx, false);
            if step != 0 {
                let tabs = Self::settings_tabs(page);
                if let Some(index) = tabs.iter().position(|entry| entry.0 == page) {
                    let index = if step < 0 {
                        index + tabs.len() - 1
                    } else {
                        index + 1
                    };
                    self.open_settings(tabs[index % tabs.len()].0);
                    ctx.request_repaint();
                }
                return;
            }
            match ovenling_ui::command(ctx, false) {
                Some(Command::Apply) => {
                    self.save();
                }
                Some(Command::Undo) => self.travel_settings(false),
                Some(Command::Redo) => self.travel_settings(true),
                Some(Command::Close) => {
                    self.settings_page = None;
                    self.settings_snapshot = None;
                }
                None => {}
            }
            return;
        }
        let consume = |modifiers, key| {
            ctx.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(modifiers, key)))
        };
        if consume(Modifiers::CTRL, Key::S) {
            self.save();
        }
        if self.settings_page.is_none() && consume(Modifiers::CTRL, Key::N) {
            self.create_menu();
        }
        if consume(Modifiers::CTRL | Modifiers::SHIFT, Key::Z) || consume(Modifiers::CTRL, Key::Y) {
            self.undo(true);
        } else if consume(Modifiers::CTRL, Key::Z) {
            self.undo(false);
        }
        if self.settings_page.is_none() && !ctx.wants_keyboard_input() {
            if ctx.input(|i| i.key_pressed(Key::Delete)) {
                self.delete_selected();
            }
            if ctx.input(|i| i.key_pressed(Key::Backspace)) {
                let mut parent = self.preview.ring.clone();
                parent.items.pop();
                self.choose(parent.clone());
                self.preview.ring = parent;
            }
        }
    }
    fn open_settings(&mut self, page: SettingsPage) {
        if self.settings_page.is_none() {
            self.checkpoint_settings();
            self.navigation.menu =
                (!matches!(page, SettingsPage::Global(_))).then_some(self.selection.menu);
            self.navigation.reveal_scope = true;
        }
        self.settings_page = Some(page);
        self.recording_shortcut = None;
        self.action_recording = None;
    }

    fn report_error(&mut self, error: String) {
        self.error = Some(error);
    }

    // Unchanged keys mark an edit group already tracked by the document.
    // This keeps shortcuts in order without duplicating the whole menu library.
    fn travel_settings(&mut self, forward: bool) {
        let previous = self.global_keys.clone();
        if self.settings_history.step(&mut self.global_keys, forward) {
            self.global_recorder.close();
            self.document.finish_group();
            if self.global_keys == previous {
                self.undo(forward);
            } else {
                self.error = None;
            }
        }
    }

    fn checkpoint_settings(&mut self) {
        self.settings_history = ovenling_ui::History::default();
        self.document.finish_group();
        self.settings_snapshot = Some(SettingsSnapshot {
            config: self.document.config.raw.clone(),
            keys: self.global_keys.clone(),
        });
    }

    fn discard_settings(&mut self) {
        if let Some(original) = &self.settings_snapshot {
            self.document.replace(original.config.clone(), None);
            self.global_keys.clone_from(&original.keys);
            self.settings_history = ovenling_ui::History::default();
            self.global_recorder.close();
            self.revalidate();
            self.error = None;
        }
    }

    fn settings_chrome(&mut self, ctx: &egui::Context) {
        let dark = ctx.style().visuals.dark_mode;
        egui::TopBottomPanel::top("settings-title")
            .frame(ovenling_ui::title_frame(dark))
            .exact_height(ovenling_ui::TITLE_HEIGHT)
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    if ovenling_ui::show_identity(ctx, true) {
                        ovenling_ui::identity(ui, self.app_icon.id(), "Swirl");
                        ui.separator();
                    }
                    if ui
                        .add(Icon::Back.button("Back to editor").frame(false))
                        .clicked()
                    {
                        self.settings_page = None;
                        self.settings_snapshot = None;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        self.navigation.about_open |= ovenling_ui::about_button(ui).clicked();
                    });
                });
            });
        let changed = self
            .settings_snapshot
            .as_ref()
            .is_some_and(|s| s.config != self.document.config.raw || self.global_keys != s.keys);
        let dirty = self.dirty();
        egui::TopBottomPanel::bottom("settings-footer")
            .frame(ovenling_ui::footer_surface(dark))
            .exact_height(ovenling_ui::FOOTER_HEIGHT)
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    if let Some(redo) = ovenling_ui::history_buttons(
                        ui,
                        self.settings_history.can_undo(),
                        self.settings_history.can_redo(),
                    ) {
                        self.travel_settings(redo);
                    }
                    if self.navigation.count() > 0 || !dirty {
                        ovenling_ui::change_count(ui, self.navigation.count());
                    } else {
                        ui.label("Unsaved menu edits");
                    }
                    let buttons = ovenling_ui::actions(
                        ui,
                        dirty && self.validation.is_none(),
                        changed,
                        false,
                    );
                    if buttons
                        .discard
                        .on_hover_text("Revert changes made since opening settings or applying")
                        .clicked()
                    {
                        self.discard_settings();
                    }
                    if buttons
                        .apply
                        .on_hover_text("Save settings and menu edits (Ctrl+S)")
                        .clicked()
                    {
                        self.save();
                    }
                });
            });
    }

    fn editor_footer(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status")
            .frame(ovenling_ui::footer_surface(ctx.style().visuals.dark_mode))
            .exact_height(ovenling_ui::FOOTER_HEIGHT)
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    if let Some(redo) = ovenling_ui::history_buttons(
                        ui,
                        self.document.can_undo(),
                        self.document.can_redo(),
                    ) {
                        self.undo(redo);
                    }
                    let modified = self.can_discard();
                    let status = if modified {
                        "Unsaved changes"
                    } else {
                        &self.status
                    };
                    ui.label(
                        RichText::new(status)
                            .size(ovenling_ui::SMALL_SIZE)
                            .color(ovenling_ui::muted(ui)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ovenling_ui::button_visuals(ui, false);
                        let save = ui.add_enabled(
                            self.validation.is_none() && self.dirty(),
                            egui::Button::new(RichText::new("Save").color(Color32::BLACK))
                                .fill(ovenling_ui::ACCENT)
                                .min_size(egui::vec2(98., ovenling_ui::CONTROL_HEIGHT)),
                        );
                        ovenling_ui::focus_ring(ui, &save);
                        if save
                            .on_hover_text("Save menus and settings (Ctrl+S)")
                            .clicked()
                        {
                            self.save();
                        }
                        let discard = ui.add_enabled(
                            modified,
                            egui::Button::new("Discard")
                                .min_size(egui::vec2(94., ovenling_ui::CONTROL_HEIGHT)),
                        );
                        ovenling_ui::focus_ring(ui, &discard);
                        if discard
                            .on_hover_text("Restore menus and settings to the last save")
                            .clicked()
                        {
                            self.discard_editor();
                        }
                    });
                });
            });
    }

    fn toolbar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("toolbar")
            .frame(ovenling_ui::title_frame(ctx.style().visuals.dark_mode))
            .exact_height(ovenling_ui::TITLE_HEIGHT)
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    if ovenling_ui::show_identity(ctx, true) {
                        ui.image((self.app_icon.id(), egui::Vec2::splat(22.)));
                        ui.label(RichText::new("Swirl").strong());
                        ui.separator();
                        ui.label(RichText::new("Menu editor").color(ovenling_ui::muted(ui)));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ovenling_ui::tool_button(ui, "Settings", true, |p, r, c| {
                            Icon::Settings.paint(p, r, c);
                        })
                        .clicked()
                        {
                            self.open_settings(SettingsPage::Global(SettingsTab::Interaction));
                        }
                        self.navigation.about_open |= ovenling_ui::about_button(ui).clicked();
                    });
                });
            });
    }
    fn properties_panel(&mut self, ctx: &egui::Context) {
        let width = (ctx.content_rect().width() * 0.31).clamp(280.0, 440.0);
        egui::SidePanel::right("properties")
            .resizable(true)
            .default_width(width)
            .min_width(280.0)
            .max_width(width)
            .frame(
                egui::Frame::new()
                    .fill(ctx.style().visuals.panel_fill)
                    .inner_margin(ovenling_ui::INSET),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt((
                        "inspector-scroll",
                        self.inspector as u8,
                        self.item_tab as u8,
                        self.selection.clone(),
                    ))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        match self.inspector {
                            Inspector::Item => self.item_properties(ui),
                            Inspector::Menu => self.menu_properties(ui),
                        }
                    });
            });
    }
}

impl EditorApp {
    fn dirty(&self) -> bool {
        self.document.dirty()
            || self
                .global_keys
                .as_ref()
                .is_some_and(swirl_daemon::global_shortcuts::Draft::dirty)
    }

    fn window_chrome(&mut self, ctx: &egui::Context) {
        if self.settings_page.is_some() {
            self.settings_chrome(ctx);
        } else {
            if self.settings_snapshot.take().is_some() {
                self.global_recorder.close();
            }
            self.toolbar(ctx);
            self.editor_footer(ctx);
        }
        self.error_footer(ctx);
    }

    fn repair_selection(&mut self) {
        self.selection.menu = self
            .selection
            .menu
            .min(self.document.config.raw.menus.len().saturating_sub(1));
        let mut owner = self.selection.clone();
        owner.center = false;
        while !owner.items.is_empty() && owner.item(&self.document.config.raw).is_none() {
            owner.items.pop();
        }
        if owner.items != self.selection.items
            || (self.selection.center
                && owner
                    .item(&self.document.config.raw)
                    .is_some_and(|i| i.children.is_none()))
        {
            self.choose(owner);
        }
    }

    fn apply_queued_edits(&mut self, ctx: &egui::Context) {
        if !self.edits.is_empty() {
            let edits = std::mem::take(&mut self.edits);
            let group = edits
                .iter()
                .map(|e| {
                    if let Edit::Set { path, .. } = e {
                        Some(format!("{path:?}"))
                    } else {
                        None
                    }
                })
                .collect::<Option<Vec<_>>>()
                .map(|p| p.join("/"));
            let previous = self.document.edit_group;
            match self.document.apply(edits, group) {
                Ok(()) => {
                    if self.settings_page.is_some() && previous != self.document.edit_group {
                        self.settings_history.record(self.global_keys.clone(), None);
                    }
                    self.revalidate();
                    self.error = None;
                    self.status = "Unsaved changes".into();
                }
                Err(error) => self.report_error(error),
            }
            ctx.request_repaint();
        }
    }

    pub(crate) fn frame_ui(&mut self, ctx: &egui::Context) {
        let dark = self.desktop.dark(ctx);
        if ctx.style().visuals.panel_fill != ovenling_ui::tone(dark, ovenling_ui::BODY) {
            ctx.style_mut(|style| {
                style.spacing.text_edit_width = 210.;
                ovenling_ui::settings_style(style, dark);
            });
        }
        if let Ok(applications) = self.applications_rx.try_recv() {
            self.applications = Some(applications);
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close && self.dirty() {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.deleting = None;
            if self.pending.is_none() {
                self.pending = Some(Pending::Close);
            }
        }
        if self.settings_page != Some(SettingsPage::Global(SettingsTab::Interaction))
            || self.pending.is_some()
        {
            self.global_recorder.close();
        }
        self.global_recorder.input(ctx);
        for (key, modifiers) in egui_winit::take_global_keys() {
            self.global_recorder.record_name(&key, modifiers);
        }
        self.record_action(ctx);
        self.system_icon_picker(ctx);
        self.shortcuts(ctx);
        self.record_inline_shortcut(ctx);
        self.repair_selection();
        let prepared = self
            .preview
            .prepare(self.document.revision, &self.document.config);
        self.settings_state(ctx);
        self.window_chrome(ctx);
        self.distance_guide = None;
        if self.settings_page.is_some() {
            let keys = self.global_keys.clone();
            self.settings_panel(ctx);
            if keys != self.global_keys {
                self.document.finish_group();
                self.settings_history.record(keys, None);
            }
        } else {
            self.tree_panel(ctx);
            self.properties_panel(ctx);
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(ovenling_ui::tone(dark, ovenling_ui::PREVIEW))
                    .inner_margin(24),
            )
            .show(ctx, |ui| {
                self.preview_panel(ui, prepared);
            });
        self.confirm_delete(ctx);
        self.area_picker(ctx);
        self.apply_queued_edits(ctx);
        self.file_windows(ctx);
        if let Some(message) = self.feedback.take() {
            if message.starts_with("Removed") {
                ovenling_ui::undo_toast(ctx, "Removed from draft", self.document.revision);
            } else {
                ovenling_ui::toast(ctx, message, ovenling_ui::Severity::Success);
            }
        }
        if ovenling_ui::take_undo(ctx, self.document.revision)
            && self.settings_page.is_none()
            && self.pending.is_none()
        {
            self.undo(false);
        }
        self.overlay(ctx);
        egui_winit::set_global_key_capture(self.global_recorder.recording());
        egui_winit::set_key_capture(
            self.action_recording.is_some() || self.recording_shortcut.is_some(),
        );
        let title = if self.settings_page.is_some() {
            "Swirl Settings"
        } else if self.dirty() {
            "* Swirl Menu Editor"
        } else {
            "Swirl Menu Editor"
        };
        if title != self.last_title {
            self.last_title = title;
            ctx.send_viewport_cmd(ViewportCommand::Title(title.into()));
        }
    }
}

#[cfg(unix)]
impl eframe::App for EditorApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.frame_ui(ctx);
        #[cfg(target_os = "linux")]
        if let Some(display) = &self.display {
            self.global_recorder
                .recording_window(display.clone(), frame);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered_text(output: &egui::FullOutput, label: &str) -> Option<egui::Pos2> {
        fn find(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    Some(text.pos + text.galley.size() / 2.0)
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| find(shape, label)),
                _ => None,
            }
        }
        output
            .shapes
            .iter()
            .find_map(|shape| find(&shape.shape, label))
    }

    #[cfg(all(feature = "visual-tests", target_os = "linux"))]
    #[test]
    fn error_visual_matrix() {
        for page in ["validation", "save-error", "conflict"] {
            visual_matrix(page, |app| {
                app.choose(Selection {
                    center: false,
                    menu: 0,
                    items: vec![0],
                });
                app.queue_set(DataPath::menu(0).field("label"), &"Edited menu");
                app.apply_queued_edits(&egui::Context::default());
                match page {
                    "validation" => {
                        app.document.config.raw.menus[0].items[0].action =
                            Some(swirl_daemon::config::RawAction::Exec {
                                argv: vec![String::new()],
                            });
                        app.revalidate();
                    }
                    "save-error" => {
                        app.save_failure = Some(errors::SaveFailure::new(
                            "Couldn’t save menus",
                            std::io::Error::from(std::io::ErrorKind::StorageFull).into(),
                        ));
                    }
                    _ => app.pending = Some(Pending::Conflict),
                }
            });
        }
    }

    #[cfg(all(feature = "visual-tests", target_os = "linux"))]
    #[test]
    fn settings_visual_matrix() {
        visual_matrix("appearance", |app| {
            app.open_settings(SettingsPage::Global(SettingsTab::Appearance));
        });
    }

    #[cfg(all(feature = "visual-tests", target_os = "linux"))]
    #[test]
    fn editor_visual_matrix() {
        visual_matrix("editor", |app| {
            app.status = "Opened TOML configuration".into();
            app.choose(Selection {
                center: false,
                menu: 0,
                items: vec![0],
            });
        });
    }

    #[cfg(all(feature = "visual-tests", target_os = "linux"))]
    fn visual_matrix(page: &str, prepare: impl Fn(&mut EditorApp)) {
        for (size, scale, layout) in [
            ([860., 600.], 1.5, "compact-150"),
            ([1220., 800.], 1., "wide-100"),
        ] {
            for (dark, mode) in [(false, "light"), (true, "dark")] {
                let ctx = egui::Context::default();
                let mut app = EditorApp::create(
                    &ctx,
                    Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/visual/menu.toml")),
                );
                assert!(app.error.is_none(), "{:?}", app.error);
                app.desktop = ovenling_ui::Appearance::fixed(dark);
                ctx.style_mut(|style| style.animation_time = 0.);
                ctx.set_fonts(super::fonts::definitions(
                    egui::FontData::from_static(swirl_daemon::INTER_REGULAR),
                    None,
                ));
                prepare(&mut app);
                let mut renderer = ovenling_ui::visual::Renderer::default();
                let frame = |app: &mut EditorApp| {
                    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size.into());
                    let mut input = egui::RawInput {
                        time: Some(1.),
                        screen_rect: Some(screen),
                        ..Default::default()
                    };
                    let viewport = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
                    viewport.native_pixels_per_point = Some(scale);
                    viewport.inner_rect = Some(screen);
                    viewport.outer_rect = Some(screen);
                    ctx.run(input, |ctx| app.frame_ui(ctx))
                };
                for _ in 0..4 {
                    renderer.update(&mut frame(&mut app));
                }
                let output = frame(&mut app);
                assert!((output.pixels_per_point - scale).abs() < 0.01);
                let image = renderer.render(&ctx, output, size);
                image.assert_golden(
                    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .join(format!("tests/visual/{page}-{layout}-{mode}.png")),
                );
            }
        }
    }

    #[test]
    fn settings_keyboard_cycles_only_the_visible_tabs() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        app.open_settings(SettingsPage::Menu);
        let cycle = |app: &mut EditorApp, key| {
            draw(
                app,
                &ctx,
                vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::CTRL,
                }],
            );
        };
        draw(&mut app, &ctx, vec![]);
        cycle(&mut app, Key::PageUp);
        assert!(app.settings_page == Some(SettingsPage::MenuAdvanced));
        cycle(&mut app, Key::PageDown);
        assert!(app.settings_page == Some(SettingsPage::Menu));
        app.navigation.about_open = true;
        cycle(&mut app, Key::PageDown);
        assert!(app.settings_page == Some(SettingsPage::Menu));
    }

    fn draw(
        app: &mut EditorApp,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        draw_sized(app, ctx, egui::vec2(1440.0, 1024.0), events)
    }

    fn draw_sized(
        app: &mut EditorApp,
        ctx: &egui::Context,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..Default::default()
            },
            |ctx| app.frame_ui(ctx),
        )
    }

    fn click_text(app: &mut EditorApp, ctx: &egui::Context, label: &str) {
        let output = draw(app, ctx, vec![]);
        let pos =
            rendered_text(&output, label).unwrap_or_else(|| panic!("Missing control: {label}"));
        click_at(app, ctx, pos);
    }

    fn click_at(app: &mut EditorApp, ctx: &egui::Context, pos: egui::Pos2) {
        for pressed in [true, false] {
            draw(
                app,
                ctx,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ],
            );
        }
    }

    #[test]
    fn icon_search_centers_the_magnifier_and_text_in_the_field() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        app.icon_picker.open(
            Selection {
                center: false,
                menu: 0,
                items: vec![0],
            },
            &ctx,
            icons::Source::Lucide,
        );
        draw(&mut app, &ctx, vec![]);

        for (events, label) in [
            (vec![], "Search icons…"),
            (vec![egui::Event::Text("zo".into())], "zo"),
        ] {
            let output = draw(&mut app, &ctx, events);
            let text = rendered_text(&output, label).unwrap();
            let icon = rendered_text(&output, Icon::Search.text().text()).unwrap();
            let background = ctx.style().visuals.extreme_bg_color;
            let field = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Rect(r) if r.fill == background && r.rect.contains(text) => {
                        Some(r.rect)
                    }
                    _ => None,
                })
                .expect("search field");
            for center in [icon, text] {
                assert!(
                    (center.y - field.center().y).abs() <= 1.0,
                    "{center:?} in {field:?}"
                );
            }
        }
    }

    #[test]
    fn editor_saves_mixed_and_all_file_rules_and_restores_desktop_conditions() {
        use swirl_daemon::{
            conditions::Conditions,
            config::{FileKind, RawFileSelection},
            menu_store,
        };

        let ctx = egui::Context::default();
        let root = std::env::temp_dir().join(format!("swirl-file-rules-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let mut document = Document::new_menu();
        let when = Some(Conditions {
            application: Some("org.gnome.Nautilus".into()),
            ..Conditions::default()
        });
        let mut menu = crate::document::new_menu("file-demo".into(), "file-demo-command".into());
        menu.when.clone_from(&when);
        document.config.raw.menus.push(menu);
        let library = storage::save_library(
            &root,
            &document.config.raw,
            &menu_store::load(&root).unwrap(),
        )
        .unwrap();
        let path = root.join("draft.toml");
        std::fs::write(&path, document.source().unwrap()).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path));
        app.library = Some(library);
        app.choose(Selection {
            center: false,
            menu: 1,
            items: Vec::new(),
        });

        assert!(rendered_text(&draw(&mut app, &ctx, vec![]), "Application").is_some());
        click_text(&mut app, &ctx, "File selection");
        assert_eq!(
            app.document.config.raw.menus[1].file_selection,
            Some(RawFileSelection::default())
        );
        assert!(app.validation.is_some());
        assert!(rendered_text(&draw(&mut app, &ctx, vec![]), "Application").is_none());
        click_text(&mut app, &ctx, "Images");
        click_text(&mut app, &ctx, "Videos");
        let mixed = Some(RawFileSelection {
            all: false,
            kinds: vec![FileKind::Image, FileKind::Video],
        });
        assert_eq!(app.document.config.raw.menus[1].file_selection, mixed);
        assert!(app.validation.is_none());
        click_text(&mut app, &ctx, "Save");
        let reopened = menu_store::load(&root).unwrap();
        assert_eq!(reopened.raw.menus[1].file_selection, mixed);
        assert_eq!(reopened.raw.menus[1].when, when);

        click_text(&mut app, &ctx, "All files");
        let all = Some(RawFileSelection {
            all: true,
            kinds: Vec::new(),
        });
        assert_eq!(app.document.config.raw.menus[1].file_selection, all);
        assert!(rendered_text(&draw(&mut app, &ctx, vec![]), "Images").is_none());
        click_text(&mut app, &ctx, "Save");
        assert_eq!(
            menu_store::load(&root).unwrap().raw.menus[1].file_selection,
            all
        );
        app.undo(false);
        assert_eq!(app.document.config.raw.menus[1].file_selection, mixed);

        click_text(&mut app, &ctx, "Desktop");
        assert!(app.document.config.raw.menus[1].file_selection.is_none());
        assert_eq!(app.document.config.raw.menus[1].when, when);
        assert!(rendered_text(&draw(&mut app, &ctx, vec![]), "Application").is_some());
        click_text(&mut app, &ctx, "Save");
        let reopened = menu_store::load(&root).unwrap();
        assert!(reopened.raw.menus[1].file_selection.is_none());
        assert_eq!(reopened.raw.menus[1].when, when);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[allow(clippy::too_many_lines)] // One navigation sequence verifies both scopes and resets.
    fn menu_and_global_settings_have_separate_controls_and_resets() {
        let ctx = egui::Context::default();
        let path = std::env::temp_dir().join(format!("swirl-scope-{}.toml", uuid::Uuid::new_v4()));
        let mut document = Document::new_menu();
        document.config.raw.menus[0].behavior.click_required = true;
        let mut other = document.config.raw.menus[0].clone();
        other.id = "other-menu".into();
        other.label = "Other".into();
        for item in &mut other.items {
            item.id = format!("other-{}", item.id);
        }
        document.config.raw.menus.push(other.clone());
        document.config.raw.interaction.submenu_radius_px = 250.0;
        std::fs::write(&path, document.source().unwrap()).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        let label = app.document.config.raw.menus[0].label.clone();
        click_text(&mut app, &ctx, "Open this menu's settings");
        let output = draw_sized(&mut app, &ctx, egui::vec2(860.0, 600.0), vec![]);
        assert!(rendered_text(&output, &format!("Settings for menu {label}")).is_some());
        assert!(rendered_text(&output, "Appearance").is_some());
        for name in [
            "Hold and steer",
            "Click to activate",
            "Hover to activate",
            "Hold + click folders",
            "Hold + hover folders",
        ] {
            assert!(
                rendered_text(&output, name).is_some(),
                "Missing mode: {name}"
            );
        }
        for name in [
            "All menus",
            "Fine-tune gestures",
            "This menu",
            "Default menu",
        ] {
            assert!(
                rendered_text(&output, name).is_none(),
                "Wrong scope: {name}"
            );
        }
        let large = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&large, "Name").is_none());
        assert!(rendered_text(&large, "Show when").is_none());
        assert!(rendered_text(&large, "Menu ID").is_none());
        click_text(&mut app, &ctx, "Back to editor");
        let inspector = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&inspector, "Name").is_some());
        assert!(rendered_text(&inspector, "Show when").is_some());
        click_text(&mut app, &ctx, "Open this menu's settings");
        click_text(&mut app, &ctx, "Hold + hover folders");
        assert!(
            app.document.config.raw.menus[0]
                .behavior
                .release_to_activate
        );
        assert!(app.document.config.raw.menus[0].behavior.hover);
        assert_eq!(app.document.config.raw.menus[1], other);
        click_text(&mut app, &ctx, "Restore defaults");
        assert_eq!(
            app.document.config.raw.menus[0].behavior,
            swirl_daemon::config::MenuBehavior::default()
        );
        assert!(
            (app.document.config.raw.interaction.submenu_radius_px - 250.0).abs() < f64::EPSILON
        );
        app.undo(false);
        app.undo(false);
        click_text(&mut app, &ctx, "Global settings");
        let output = draw_sized(&mut app, &ctx, egui::vec2(860.0, 600.0), vec![]);
        for name in [
            "Fine-tune gestures",
            "Dead zone",
            "Selection radius",
            "Selection stability",
            "Tap-to-open window",
            "Reset interaction defaults",
        ] {
            assert!(
                rendered_text(&output, name).is_some(),
                "Hidden gesture: {name}"
            );
            assert!(
                rendered_text(&output, name).unwrap().y < 520.0,
                "Gesture is below the compact viewport: {name}"
            );
        }
        assert!(rendered_text(&output, "Opening mode").is_none());
        let large = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&large, "Default menu").is_some());
        click_text(&mut app, &ctx, "Reset interaction defaults");
        assert!(app.document.config.raw.menus[0].behavior.click_required);
        assert_eq!(
            app.document.config.raw.interaction,
            swirl_daemon::config::RawInteraction::default()
        );
        let menus = app.document.config.raw.menus.clone();
        // The same labels also appear in the new scope sidebar.
        for label in ["Main", "Other"] {
            let output = draw(&mut app, &ctx, vec![]);
            let pos = output
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == label && t.pos.x > 300. => {
                        Some(t.pos + t.galley.size() / 2.)
                    }
                    _ => None,
                })
                .unwrap();
            click_at(&mut app, &ctx, pos);
        }
        assert_eq!(app.document.config.raw.default_menu, "other-menu");
        assert_eq!(app.document.config.raw.menus, menus);
        let reopened = Document::from_source(&app.document.source().unwrap()).unwrap();
        assert_eq!(reopened.config.raw.default_menu, "other-menu");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn menu_appearance_inherits_and_can_override_global_settings() {
        use swirl_daemon::theme::{GradientSpace, Preset, RawGradient};

        let ctx = egui::Context::default();
        let path = std::env::temp_dir().join(format!(
            "swirl-local-appearance-{}.toml",
            uuid::Uuid::new_v4()
        ));
        let mut document = Document::new_menu();
        document.config.raw.theme.preset = Some(Preset::Round);
        document.config.raw.theme.gradients.background = Some(RawGradient::Radial {
            from: "#334455".into(),
            to: "#778899".into(),
            space: GradientSpace::Screen,
            origin: None,
        });
        let source = document.source().unwrap();
        std::fs::write(&path, &source).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        click_text(&mut app, &ctx, "Open this menu's settings");
        click_text(&mut app, &ctx, "Appearance");
        let output = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&output, "Use global style · Round").is_some());
        assert!(app.document.config.raw.menus[0].theme.is_empty());
        assert!(!app.document.dirty());

        click_text(&mut app, &ctx, "Pie");
        assert_eq!(
            app.document.config.raw.menus[0].theme.preset,
            Some(Preset::Pie)
        );
        assert_eq!(app.document.config.raw.theme.preset, Some(Preset::Round));
        let reopened = Document::from_source(&app.document.source().unwrap()).unwrap();
        assert_eq!(reopened.config.raw, app.document.config.raw);

        click_text(&mut app, &ctx, "Advanced");
        let output = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&output, "Global · Radial gradient").is_some());
        click_text(&mut app, &ctx, "Global · Radial gradient");
        click_text(&mut app, &ctx, "Solid");
        assert_eq!(
            app.document.config.raw.menus[0].theme.gradients.background,
            Some(RawGradient::Solid {})
        );
        assert_eq!(app.document.config.raw.theme, document.config.raw.theme);
        assert!(app.document.config.validate().is_ok());

        click_text(&mut app, &ctx, "Appearance");
        click_text(&mut app, &ctx, "Use global appearance");
        assert_eq!(app.document.source().unwrap(), source);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn validation_footer_opens_the_affected_item_and_tab() {
        let ctx = egui::Context::default();
        let path = std::env::temp_dir().join(format!("swirl-banner-{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(&path, crate::document::NEW_CONFIG).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        app.document.config.raw.menus[0].items[0].angle = Some(10.0);
        let mut duplicate = app.document.config.raw.menus[0].items[0].clone();
        duplicate.id = "duplicate".into();
        app.document.config.raw.menus[0].items.push(duplicate);
        app.revalidate();
        let output = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&output, "Show item").unwrap().y > 900.);
        click_text(&mut app, &ctx, "Show item");
        assert_eq!(app.selection, app.validation_target.clone().unwrap());
        assert!(app.item_tab == ItemTab::Placement);
        std::fs::remove_file(path).unwrap();
    }

    fn test_library(ctx: &egui::Context) -> (EditorApp, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("swirl-recovery-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let mut app = EditorApp::create(
            ctx,
            Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/visual/menu.toml")),
        );
        app.path = Some(root.join("config.toml"));
        app.library = Some(swirl_daemon::menu_store::load(&root).unwrap());
        assert!(app.save());
        let path = app.library.as_ref().unwrap().menu_paths["main"].clone();
        app.add_item(true);
        app.apply_queued_edits(ctx);
        assert!(app.validation.is_none());
        assert!(app.dirty());
        (app, root, path)
    }

    #[test]
    fn retry_saves_the_empty_folder_after_a_backup_failure() {
        let ctx = egui::Context::default();
        let (mut app, root, path) = test_library(&ctx);
        let backup = path.with_extension("toml.bak");
        std::fs::create_dir(&backup).unwrap();
        assert!(!app.save());
        assert!(app.save_failure.is_some());
        assert!(app.pending.is_none());
        draw(&mut app, &ctx, vec![]);
        click_text(&mut app, &ctx, "Details");
        assert!(rendered_text(&draw(&mut app, &ctx, vec![]), "Copy error").is_some());
        std::fs::remove_dir(backup).unwrap();
        click_text(&mut app, &ctx, "Retry save");
        assert!(!app.dirty());
        assert!(app.save_failure.is_none());
        let library = swirl_daemon::menu_store::load(&root).unwrap();
        assert_eq!(library.raw.menus[0].items[2].children, Some(vec![]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shortcut_conflict_does_not_publish_pending_menu_edits() {
        use swirl_daemon::global_shortcuts::{Draft, Group};
        let ctx = egui::Context::default();
        let (mut app, root, path) = test_library(&ctx);
        let original = std::fs::read(&path).unwrap();
        let mut draft = Draft::load(&root).unwrap();
        draft.edit(Group::Show, Some(vec![]), None);
        assert!(draft.dirty());
        app.global_keys = Some(draft);
        std::fs::write(root.join("shortcuts.toml"), "bindings = []").unwrap();
        assert!(!app.save());
        assert!(matches!(app.pending, Some(Pending::Conflict)));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conflict_keeps_edits_until_a_successful_explicit_reload() {
        let ctx = egui::Context::default();
        let (mut app, root, path) = test_library(&ctx);
        let changed = std::fs::read_to_string(&path)
            .unwrap()
            .replace("Browser", "External");
        std::fs::write(&path, &changed).unwrap();
        let draft = app.document.source().unwrap();
        for (action, broken) in [
            ("Keep editing", false),
            ("Reload from disk", true),
            ("Reload from disk", false),
        ] {
            assert!(!app.save());
            assert!(matches!(app.pending, Some(Pending::Conflict)));
            draw(&mut app, &ctx, vec![]);
            draw(&mut app, &ctx, vec![]);
            if broken {
                std::fs::write(&path, "[").unwrap();
            }
            click_text(&mut app, &ctx, action);
            assert!(app.pending.is_none());
            if broken {
                assert!(app.error.is_some());
                std::fs::write(&path, &changed).unwrap();
            }
            if broken || action == "Keep editing" {
                assert_eq!(app.document.source().unwrap(), draft);
                assert!(app.dirty());
            }
        }
        assert_eq!(app.document.config.raw.menus[0].items[0].label, "External");
        assert!(!app.dirty());
        assert!(!app.document.can_undo());
        assert!(app.error.is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_library_is_reported_and_can_be_dismissed() {
        let ctx = egui::Context::default();
        let path =
            std::env::temp_dir().join(format!("swirl-save-error-{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(&path, crate::document::NEW_CONFIG).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        let source = app.document.source().unwrap();
        assert!(!app.save());
        let message = app.error.clone().unwrap();
        let output = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&output, &message).unwrap().y > 900.);
        click_text(&mut app, &ctx, "Dismiss");
        assert!(app.error.is_none());
        assert_eq!(app.document.source().unwrap(), source);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn advanced_controls_are_open_and_preserve_loaded_overrides() {
        use swirl_daemon::theme::{GradientOrigin, GradientSpace, RawGradient};
        let ctx = egui::Context::default();
        let path =
            std::env::temp_dir().join(format!("swirl-advanced-{}.toml", uuid::Uuid::new_v4()));
        let mut document = Document::new_menu();
        document.config.raw.theme.colors.item = Some("#12345678".into());
        document.config.raw.theme.gradients.item = Some(RawGradient::Linear {
            from: "#11223344".into(),
            to: "#55667788".into(),
            angle: 135.0,
            space: GradientSpace::Item,
            origin: Some(GradientOrigin {
                inline: 0.2,
                block: 0.8,
            }),
        });
        document.config.raw.theme.center_radius = Some(25.0);
        let source = document.source().unwrap();
        std::fs::write(&path, &source).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        app.settings_page = Some(SettingsPage::Global(SettingsTab::Advanced));
        let output = draw_sized(&mut app, &ctx, egui::vec2(2300.0, 3000.0), vec![]);
        for label in [
            "Shadow",
            "Normal items",
            "Selected items",
            "Center border",
            "Gradients",
            "Item radius",
            "Icon size",
            "Label width",
            "Connections",
            "Shadows",
        ] {
            assert!(
                rendered_text(&output, label).is_some(),
                "Hidden Advanced control: {label}"
            );
        }
        assert_eq!(app.document.source().unwrap(), source);
        assert!(!app.document.dirty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn system_icon_theme_has_no_editor_setting_or_saved_override() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        app.settings_page = Some(SettingsPage::Global(SettingsTab::Appearance));
        let output = draw(&mut app, &ctx, vec![]);
        for label in ["Icon theme", "System icon theme"] {
            assert!(
                rendered_text(&output, label).is_none(),
                "Unexpected setting: {label}"
            );
        }
        assert!(!app.document.source().unwrap().contains("iconTheme"));
    }

    #[test]
    fn advanced_gradient_kind_edits_persist_and_undo() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        app.settings_page = Some(SettingsPage::Global(SettingsTab::Advanced));
        let before = app.document.source().unwrap();
        click_text(&mut app, &ctx, "Solid");
        click_text(&mut app, &ctx, "Radial gradient");
        assert!(matches!(
            app.document.config.raw.theme.gradients.background,
            Some(swirl_daemon::theme::RawGradient::Radial { .. })
        ));
        assert!(app.document.source().unwrap().contains("radial"));
        app.undo(false);
        assert_eq!(app.document.source().unwrap(), before);
        click_text(&mut app, &ctx, "Solid");
        click_text(&mut app, &ctx, "Linear gradient");
        assert!(matches!(app.document.config.raw.theme.gradients.background,
            Some(swirl_daemon::theme::RawGradient::Linear { angle, .. }) if (angle - 90.0).abs() < f32::EPSILON));
    }

    #[test]
    fn preset_gallery_uses_available_row_width_before_wrapping() {
        let ctx = egui::Context::default();
        let path = std::env::temp_dir().join(format!("swirl-wrap-{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(&path, crate::document::NEW_CONFIG).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        app.settings_page = Some(SettingsPage::Global(SettingsTab::Appearance));
        let source = app.document.source().unwrap();
        let output = draw_sized(&mut app, &ctx, egui::vec2(2300.0, 1500.0), vec![]);
        for label in ["Round", "Hex", "Donut", "Pie"] {
            assert!(rendered_text(&output, label).is_some(), "missing {label}");
        }
        assert!(rendered_text(&output, "Rays").is_none());
        let first = rendered_text(&output, "Classic").unwrap();
        let last = rendered_text(&output, "Clean").unwrap();
        assert!(
            (first.y - last.y).abs() < 1.0,
            "Cards must share a row when they fit"
        );
        let output = draw_sized(&mut app, &ctx, egui::vec2(860.0, 900.0), vec![]);
        assert!(
            rendered_text(&output, "Clean").unwrap().y
                > rendered_text(&output, "Classic").unwrap().y
        );
        assert_eq!(app.document.source().unwrap(), source);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn center_inspector_creates_and_clears_root_and_folder_assignments() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        app.document = Document::new_menu();
        let mut folder = crate::document::new_item("folder".into(), true);
        folder.children = Some(vec![crate::document::new_item("child".into(), false)]);
        app.document.config.raw.menus[0].items = vec![folder];
        draw(&mut app, &ctx, vec![]);
        click_text(&mut app, &ctx, "Assign center action…");
        click_text(&mut app, &ctx, "Assign center action");
        assert!(app.document.config.raw.menus[0].center.is_some());
        app.choose(Selection {
            menu: 0,
            items: vec![0],
            center: false,
        });
        click_text(&mut app, &ctx, "Edit center action…");
        click_text(&mut app, &ctx, "Assign center action");
        assert_eq!(app.preview.ring.items, [0]);
        let loaded = Document::from_source(&app.document.source().unwrap()).unwrap();
        assert!(loaded.config.raw.menus[0].items[0].center.is_some());
        loaded.config.validate().unwrap();
        click_text(&mut app, &ctx, "Clear center");
        assert!(app.document.config.raw.menus[0].items[0].center.is_none());
        assert!(app.document.config.raw.menus[0].center.is_some());
        app.document.undo().unwrap();
        assert!(app.document.config.raw.menus[0].items[0].center.is_some());
    }

    #[test]
    fn sidebar_rows_reach_the_edge_and_folder_toggle_stays_independent() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        app.document = Document::new_menu();
        let menu = &mut app.document.config.raw.menus[0];
        menu.label = "Sidebar menu".into();
        let mut folder = crate::document::new_item("folder".into(), true);
        folder.children = Some(vec![crate::document::new_item("child".into(), false)]);
        menu.items = vec![folder];
        draw(&mut app, &ctx, vec![]);
        let frame = draw(&mut app, &ctx, vec![]);
        let folder_y = rendered_text(&frame, "New folder").unwrap().y;
        let menu_y = rendered_text(&frame, "Sidebar menu").unwrap().y;
        let divider =
            egui::containers::panel::PanelState::load(&ctx, egui::Id::new("menus-column"))
                .unwrap()
                .rect
                .right();
        click_at(&mut app, &ctx, egui::pos2(divider + 18., folder_y));
        let frame = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&frame, "New action").is_some());
        assert!(app.selection.items.is_empty());
        click_at(&mut app, &ctx, egui::pos2(divider + 5., folder_y));
        assert_eq!(app.selection.items, [0]);
        click_at(&mut app, &ctx, egui::pos2(2., menu_y));
        assert!(app.selection.items.is_empty());
    }

    #[test]
    fn menu_divider_resizes_both_columns_and_survives_stacking() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        app.document = Document::new_menu();
        app.choose(Selection {
            center: false,
            menu: 0,
            items: vec![0],
        });
        let selection = app.selection.clone();
        let panel = |id: &str| {
            egui::containers::panel::PanelState::load(&ctx, egui::Id::new(id))
                .unwrap()
                .rect
        };
        let frame = draw(&mut app, &ctx, vec![]);
        let y = |frame: &egui::FullOutput, label| rendered_text(frame, label).unwrap().y;
        assert!((y(&frame, "Menus") - y(&frame, "Items")).abs() < 1.);
        let edge = panel("split-tree").right();
        let start = panel("menus-column").right_center();
        let end = start + egui::vec2(40., 0.);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        draw(&mut app, &ctx, vec![egui::Event::PointerMoved(start)]);
        draw(&mut app, &ctx, vec![button(start, true)]);
        draw(&mut app, &ctx, vec![egui::Event::PointerMoved(end)]);
        draw(&mut app, &ctx, vec![button(end, false)]);
        assert!((panel("menus-column").right() - end.x).abs() < 1.);
        assert!((panel("split-tree").right() - edge).abs() < 1.);
        let narrow = draw_sized(&mut app, &ctx, egui::vec2(860., 600.), vec![]);
        assert!(y(&narrow, "Items") > y(&narrow, "Menus"));
        draw(&mut app, &ctx, vec![]);
        assert!((panel("menus-column").right() - end.x).abs() < 1.);
        assert_eq!(app.selection, selection);
    }

    #[test]
    fn main_toolbar_opens_shared_about_without_settings_search() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        let frame = draw(
            &mut app,
            &ctx,
            vec![egui::Event::Key {
                key: Key::F,
                modifiers: Modifiers::CTRL,
                pressed: true,
                physical_key: None,
                repeat: false,
            }],
        );
        assert!(rendered_text(&frame, "Search settings").is_none());
        assert!(rendered_text(&frame, "Global settings").is_none());
        let settings = rendered_text(&frame, Icon::Settings.text().text()).unwrap();
        let pos = settings - egui::vec2(ovenling_ui::CONTROL_HEIGHT + ovenling_ui::GAP_SM, 0.);
        click_at(&mut app, &ctx, pos);
        for _ in 0..3 {
            draw(&mut app, &ctx, vec![]);
        }
        let frame = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&frame, "ovenl.ing/swirl").is_some());
        click_text(&mut app, &ctx, "Close");
        assert!(!app.navigation.about_open);
    }

    #[test]
    fn settings_ignore_ctrl_f_and_about_preserves_drafts() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        app.document = Document::new_menu();
        app.open_settings(SettingsPage::Menu);
        app.document.config.raw.menus[0].theme.icon_size = Some(17.);
        app.document.config.raw.interaction.dead_zone_px += 1.;
        let key = |key, modifiers| egui::Event::Key {
            key,
            modifiers,
            pressed: true,
            physical_key: None,
            repeat: false,
        };
        draw(&mut app, &ctx, vec![key(Key::F, Modifiers::CTRL)]);
        let output = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&output, "Search settings").is_none());
        assert!(app.settings_page == Some(SettingsPage::Menu));
        assert_eq!(app.navigation.count(), 2);
        assert!(app.navigation.marked(SettingsPage::MenuAdvanced));
        assert!(
            app.navigation
                .marked(SettingsPage::Global(SettingsTab::Interaction))
        );
        app.navigation.about_open = true;
        for _ in 0..3 {
            draw(&mut app, &ctx, vec![]);
        }
        let output = draw(&mut app, &ctx, vec![]);
        assert!(app.navigation.about_open);
        assert!(rendered_text(&output, "ovenl.ing/swirl").is_some());
        assert!(rendered_text(&output, "Copy system information").is_some());
        click_text(&mut app, &ctx, "Close");
        assert!(!app.navigation.about_open);
        assert_eq!(app.navigation.count(), 2);
    }
    #[test]
    fn delete_confirmation_can_be_cancelled_and_undone() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        app.document = Document::new_menu();
        app.add_item(false);
        app.apply_queued_edits(&ctx);
        let before = app.document.config.raw.clone();
        app.delete_selected();
        draw(&mut app, &ctx, vec![]);
        click_text(&mut app, &ctx, "Cancel");
        assert!(app.deleting.is_none());
        assert_eq!(app.document.config.raw, before);
        app.delete_selected();
        draw(&mut app, &ctx, vec![]);
        click_text(&mut app, &ctx, "Delete");
        assert_ne!(app.document.config.raw, before);
        app.undo(false);
        assert_eq!(app.document.config.raw, before);
    }
    #[test]
    fn history_buttons_update_counter_and_draft_at_both_layout_widths() {
        for size in [egui::vec2(860., 600.), egui::vec2(1440., 1024.)] {
            let ctx = egui::Context::default();
            let mut app = EditorApp::create(&ctx, None);
            app.document = Document::new_menu();
            app.open_settings(SettingsPage::Global(SettingsTab::Interaction));
            let original = app.document.config.raw.interaction;
            let mut changed = original;
            changed.dead_zone_px += 1.;
            app.queue_set(DataPath::default().field("interaction"), &changed);
            app.apply_queued_edits(&ctx);
            draw_sized(&mut app, &ctx, size, vec![]);
            let frame = draw_sized(&mut app, &ctx, size, vec![]);
            assert!(rendered_text(&frame, "1 unsaved change").is_some());
            for (x, expected, count) in [(32., original, 0), (72., changed, 1)] {
                let pos = egui::pos2(x, size.y - ovenling_ui::FOOTER_HEIGHT / 2.);
                for pressed in [true, false] {
                    draw_sized(
                        &mut app,
                        &ctx,
                        size,
                        vec![
                            egui::Event::PointerMoved(pos),
                            egui::Event::PointerButton {
                                pos,
                                pressed,
                                button: egui::PointerButton::Primary,
                                modifiers: Modifiers::NONE,
                            },
                        ],
                    );
                }
                draw_sized(&mut app, &ctx, size, vec![]);
                assert_eq!(app.document.config.raw.interaction, expected);
                assert_eq!(app.navigation.count(), count);
            }
        }
    }
    #[test]
    fn settings_history_leaves_older_menu_edits_alone() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        app.document = Document::new_menu();
        app.queue_set(DataPath::menu(0).field("label"), &"Earlier");
        app.apply_queued_edits(&ctx);
        let before = app.document.config.raw.clone();
        app.open_settings(SettingsPage::Global(SettingsTab::Interaction));
        let mut changed = before.interaction;
        changed.dead_zone_px += 1.;
        app.queue_set(DataPath::default().field("interaction"), &changed);
        app.apply_queued_edits(&ctx);
        assert_eq!(app.document.config.raw.interaction, changed);
        app.travel_settings(false);
        app.travel_settings(false);
        assert_eq!(app.document.config.raw, before);
        app.travel_settings(true);
        assert_eq!(app.document.config.raw.interaction, changed);
    }

    #[test]
    fn discarding_settings_preserves_prior_menu_edits() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        app.document = Document::new_menu();
        app.document.config.raw.menus[0].label = "Earlier edit".into();
        let before = app.document.config.raw.clone();
        app.open_settings(SettingsPage::Global(SettingsTab::Interaction));
        app.document.config.raw.interaction.dead_zone_px += 1.;
        draw(&mut app, &ctx, vec![]);
        click_text(&mut app, &ctx, "Discard");
        assert_eq!(app.document.config.raw, before);
        assert!(app.dirty());
    }

    #[test]
    fn scope_tabs_edit_each_menu_without_moving_the_editor_selection() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        app.document = Document::new_menu();
        app.document
            .config
            .raw
            .menus
            .push(crate::document::new_menu(
                "other".into(),
                "other-command".into(),
            ));
        app.document.config.raw.menus[1].label = "Second".into();
        app.global_keys = None;
        app.choose(Selection {
            center: false,
            menu: 0,
            items: vec![1],
        });
        app.item_tab = ItemTab::Placement;
        let selection = app.selection.clone();
        let initial = app.document.config.raw.clone();
        click_text(&mut app, &ctx, Icon::Settings.text().text());
        for size in [egui::vec2(860., 600.), egui::vec2(1440., 1024.)] {
            let frame = draw_sized(&mut app, &ctx, size, vec![]);
            for label in ["Global settings", "Main", "Second"] {
                assert!(rendered_text(&frame, label).unwrap().x < 172.);
            }
        }
        click_text(&mut app, &ctx, "Second");
        let frame = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&frame, "Settings for menu Second").is_some());
        assert!(rendered_text(&frame, "Second · preview never runs actions").is_some());
        click_text(&mut app, &ctx, "Screen center");
        assert!(app.document.config.raw.menus[1].behavior.centered);
        assert_eq!(app.document.config.raw.menus[0], initial.menus[0]);
        click_text(&mut app, &ctx, "Main");
        assert!(!app.navigation.marked(SettingsPage::Menu));
        click_text(&mut app, &ctx, "Anchor rings");
        click_text(&mut app, &ctx, "Global settings");
        assert!(app.navigation.scope_marked(Some(0)));
        assert!(app.navigation.scope_marked(Some(1)));
        assert!(!app.navigation.scope_marked(None));
        assert_eq!(app.navigation.count(), 2);
        app.travel_settings(false);
        assert_eq!(app.document.config.raw.menus[0], initial.menus[0]);
        assert!(app.document.config.raw.menus[1].behavior.centered);
        app.travel_settings(true);
        click_text(&mut app, &ctx, "Discard");
        assert_eq!(app.document.config.raw, initial);
        click_text(&mut app, &ctx, "Back to editor");
        assert_eq!(app.selection, selection);
        assert!(app.item_tab == ItemTab::Placement);
    }

    #[test]
    fn editor_footer_discards_to_last_save_without_overwriting_external_edits() {
        use swirl_daemon::global_shortcuts::{Draft, Group};
        let ctx = egui::Context::default();
        let (mut app, root, path) = test_library(&ctx);
        let keys = Draft::load(&root).unwrap();
        app.global_keys = Some(keys.clone());
        app.global_keys
            .as_mut()
            .unwrap()
            .edit(Group::Show, Some(vec![]), None);
        let before = app.library.as_ref().unwrap().raw.clone();
        let external = format!(
            "{}\n# external change\n",
            std::fs::read_to_string(&path).unwrap()
        );
        std::fs::write(&path, &external).unwrap();
        let frame = draw(&mut app, &ctx, vec![]);
        let save = rendered_text(&frame, "Save").unwrap();
        let discard = rendered_text(&frame, "Discard").unwrap();
        assert!(save.y > 976. && discard.y > 976. && discard.x < save.x);
        click_at(&mut app, &ctx, discard);
        assert!(!app.dirty());
        assert_eq!(app.document.config.raw, before);
        assert_eq!(app.global_keys, Some(keys));
        assert!(app.inspector == Inspector::Menu);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), external);
        click_at(&mut app, &ctx, egui::pos2(32., 1000.));
        assert!(app.document.modified());
        draw(&mut app, &ctx, vec![]);
        click_at(&mut app, &ctx, egui::pos2(72., 1000.));
        assert!(!app.document.modified());
        app.add_item(true);
        app.apply_queued_edits(&ctx);
        click_text(&mut app, &ctx, "Save");
        assert!(matches!(app.pending, Some(Pending::Conflict)));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn monitor_is_always_available_and_custom_mode_preserves_exact_presets() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        app.document = Document::new_menu();
        app.choose(Selection::default());
        app.screen_area.monitors = vec!["DP-1".into(), "DP-2".into()];
        click_text(&mut app, &ctx, "Any monitor");
        let frame = draw(&mut app, &ctx, vec![]);
        assert!(
            rendered_text(&frame, "DP-1").unwrap().y < rendered_text(&frame, "DP-2").unwrap().y
        );
        click_text(&mut app, &ctx, "DP-2");
        let region = |app: &EditorApp| {
            app.document.config.raw.menus[0]
                .when
                .as_ref()
                .unwrap()
                .screen_region
                .clone()
                .unwrap()
        };
        assert_eq!(region(&app).output.as_deref(), Some("DP-2"));
        click_text(&mut app, &ctx, "Whole screen");
        click_text(&mut app, &ctx, "Left half");
        let left = region(&app);
        assert_eq!(left.output.as_deref(), Some("DP-2"));
        assert!((left.width - 0.5).abs() < f64::EPSILON);
        click_text(&mut app, &ctx, "Left half");
        click_text(&mut app, &ctx, "Custom area");
        let frame = draw(&mut app, &ctx, vec![]);
        for label in ["Select on screen", "Left", "Top", "Width", "Height", "DP-2"] {
            assert!(rendered_text(&frame, label).is_some(), "Missing {label}");
        }
        assert_eq!(region(&app), left);
        app.screen_area.monitors.clear();
        draw(&mut app, &ctx, vec![]);
        assert_eq!(region(&app), left);
        click_text(&mut app, &ctx, "DP-2");
        click_text(&mut app, &ctx, "Any monitor");
        assert_eq!(region(&app).output, None);
        click_text(&mut app, &ctx, "Custom area");
        click_text(&mut app, &ctx, "Bottom half");
        let frame = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&frame, "Select on screen").is_none());
        assert!(rendered_text(&frame, "Any monitor").is_some());
        assert!(app.document.config.validate().is_ok());
    }

    #[test]
    fn settings_navigation_keeps_the_selected_item_and_draft() {
        let ctx = egui::Context::default();
        let path =
            std::env::temp_dir().join(format!("swirl-settings-{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(&path, crate::document::NEW_CONFIG).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        let selection = Selection {
            center: false,
            menu: 0,
            items: vec![0],
        };
        app.choose(selection.clone());
        let source = app.document.source().unwrap();
        click_text(&mut app, &ctx, Icon::Settings.text().text());
        for label in ["Interaction", "Appearance", "Advanced"] {
            click_text(&mut app, &ctx, label);
            assert_eq!(app.selection, selection);
            assert_eq!(app.document.source().unwrap(), source);
            assert!(!app.document.dirty());
        }
        click_text(&mut app, &ctx, "Back to editor");
        let output = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&output, "What it does").is_some());
        assert_eq!(app.selection, selection);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn item_tabs_reveal_placement_without_changing_the_action_or_angle() {
        let ctx = egui::Context::default();
        let path = std::env::temp_dir().join(format!("swirl-tabs-{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(&path, crate::document::NEW_CONFIG).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        app.choose(Selection {
            center: false,
            menu: 0,
            items: vec![0],
        });
        let source = app.document.source().unwrap();
        let output = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&output, "Automatic").is_none());
        click_text(&mut app, &ctx, "Placement");
        let output = draw(&mut app, &ctx, vec![]);
        assert!(rendered_text(&output, "Automatic").is_some());
        assert!(rendered_text(&output, "Action type").is_none());
        click_text(&mut app, &ctx, "Advanced");
        assert!(rendered_text(&draw(&mut app, &ctx, vec![]), "Item ID").is_some());
        click_text(&mut app, &ctx, "Action");
        assert_eq!(app.document.source().unwrap(), source);
        assert!(!app.document.dirty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn visiting_settings_preserves_valid_distances_beyond_the_slider_range() {
        let ctx = egui::Context::default();
        let path =
            std::env::temp_dir().join(format!("swirl-distance-{}.toml", uuid::Uuid::new_v4()));
        let mut document = Document::new_menu();
        document.config.raw.interaction.submenu_radius_px = 900.0;
        let source = document.source().unwrap();
        std::fs::write(&path, &source).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        for settings in [
            SettingsTab::Interaction,
            SettingsTab::Advanced,
            SettingsTab::Appearance,
        ] {
            app.settings_page = Some(SettingsPage::Global(settings));
            draw(&mut app, &ctx, vec![]);
            assert_eq!(app.document.source().unwrap(), source);
            assert!(!app.document.dirty());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn settings_do_not_apply_editor_shortcuts_to_the_hidden_selection() {
        let ctx = egui::Context::default();
        let path =
            std::env::temp_dir().join(format!("swirl-settings-keys-{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(&path, crate::document::NEW_CONFIG).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        let selection = Selection {
            center: false,
            menu: 0,
            items: vec![0],
        };
        app.choose(selection.clone());
        app.settings_page = Some(SettingsPage::Global(SettingsTab::Interaction));
        let source = app.document.source().unwrap();
        for (key, modifiers) in [
            (Key::Delete, Modifiers::NONE),
            (Key::Backspace, Modifiers::NONE),
            (Key::N, Modifiers::CTRL),
        ] {
            draw(
                &mut app,
                &ctx,
                vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
            );
            assert_eq!(app.document.source().unwrap(), source);
            assert_eq!(app.selection, selection);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn settings_can_inspect_an_empty_invalid_draft() {
        let ctx = egui::Context::default();
        let path = std::env::temp_dir().join(format!(
            "swirl-empty-settings-{}.toml",
            uuid::Uuid::new_v4()
        ));
        let mut document = Document::new_menu();
        document.config.raw.menus.clear();
        std::fs::write(&path, document.source().unwrap()).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        assert!(app.document.config.raw.menus.is_empty());
        let source = app.document.source().unwrap();
        app.settings_page = Some(SettingsPage::Global(SettingsTab::Interaction));
        draw(&mut app, &ctx, vec![]);
        assert_eq!(app.document.source().unwrap(), source);
        assert!(!app.document.dirty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn folder_slider_edits_large_loaded_distances_without_invalidating_order() {
        let ctx = egui::Context::default();
        let path =
            std::env::temp_dir().join(format!("swirl-large-slider-{}.toml", uuid::Uuid::new_v4()));
        let mut document = Document::new_menu();
        document.config.raw.interaction.selection_radius_px = 600.0;
        document.config.raw.interaction.submenu_radius_px = 900.0;
        std::fs::write(&path, document.source().unwrap()).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        app.settings_page = Some(SettingsPage::Global(SettingsTab::Interaction));
        let output = draw(&mut app, &ctx, vec![]);
        let pos = rendered_text(&output, "900 px").unwrap() - egui::vec2(180.0, 0.0);
        draw(
            &mut app,
            &ctx,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        let held = app.document.source().unwrap();
        for _ in 0..8 {
            draw(&mut app, &ctx, vec![]);
            assert_eq!(
                app.document.source().unwrap(),
                held,
                "Holding the pointer still must not keep changing the range"
            );
        }
        draw(
            &mut app,
            &ctx,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
        );

        assert!(
            app.document.dirty(),
            "The slider must actually edit the draft"
        );
        assert!(app.document.config.validate().is_ok());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn fine_tune_distance_guides_take_priority_over_the_folder_guide() {
        let ctx = egui::Context::default();
        let path = std::env::temp_dir().join(format!("swirl-guide-{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(&path, crate::document::NEW_CONFIG).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        app.settings_page = Some(SettingsPage::Global(SettingsTab::Interaction));
        let size = egui::vec2(1440.0, 1800.0);
        let output = draw_sized(&mut app, &ctx, size, vec![]);
        let pos = rendered_text(&output, "26.0 px")
            .or_else(|| rendered_text(&output, "26 px"))
            .expect("Dead-zone control must be visible");
        draw_sized(&mut app, &ctx, size, vec![egui::Event::PointerMoved(pos)]);
        assert!(
            app.distance_guide
                .as_ref()
                .unwrap()
                .1
                .starts_with("Dead zone")
        );
        assert!(!app.document.dirty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn appearance_item_size_updates_the_serialized_theme_and_undoes() {
        let ctx = egui::Context::default();
        let path =
            std::env::temp_dir().join(format!("swirl-item-size-{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(&path, crate::document::NEW_CONFIG).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        app.settings_page = Some(SettingsPage::Global(SettingsTab::Appearance));
        let source = app.document.source().unwrap();
        let output = draw(&mut app, &ctx, vec![]);
        let pos = rendered_text(&output, "64 px").unwrap() - egui::vec2(100.0, 0.0);
        for pressed in [true, false] {
            draw(
                &mut app,
                &ctx,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ],
            );
        }
        assert!(
            app.document.config.raw.theme.item_radius.is_some(),
            "The visual slider must update the actual theme"
        );
        assert!(app.document.config.validate().is_ok());
        let reopened = Document::from_source(&app.document.source().unwrap()).unwrap();
        assert_eq!(
            reopened.config.raw.theme.item_radius,
            app.document.config.raw.theme.item_radius
        );
        app.undo(false);
        assert_eq!(app.document.source().unwrap(), source);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn interactive_angle_collision_swaps_siblings_but_loaded_collision_stays_invalid() {
        let mut document = Document::new_menu();
        document.config.raw.menus[0].items[0].angle = Some(160.0);
        document.config.raw.menus[0].items[1].angle = Some(159.0);
        let selection = Selection {
            center: false,
            menu: 0,
            items: vec![1],
        };
        let edits = angle_edits(&document.config.raw, &selection, Some(160.0)).unwrap();
        assert_eq!(edits.len(), 2);
        document.apply(edits, Some("drag angle".into())).unwrap();
        assert_eq!(document.config.raw.menus[0].items[0].angle, Some(159.0));
        assert_eq!(document.config.raw.menus[0].items[1].angle, Some(160.0));
        document.config.validate().unwrap();

        document.undo().unwrap();
        assert_eq!(document.config.raw.menus[0].items[0].angle, Some(160.0));
        assert_eq!(document.config.raw.menus[0].items[1].angle, Some(159.0));

        document.config.raw.menus[0].items[1].angle = Some(160.0);
        let loaded = Document::from_source(&document.source().unwrap()).unwrap();
        assert!(loaded.config.validate().is_err());
    }

    #[test]
    fn recording_accepts_function_keys_and_rejects_modified_keys() {
        let ctx = egui::Context::default();
        let path = std::env::temp_dir().join(format!("swirl-record-{}.lua", uuid::Uuid::new_v4()));
        std::fs::write(&path, crate::document::NEW_CONFIG).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        app.choose(Selection {
            center: false,
            menu: 0,
            items: vec![0],
        });
        for (key, modifiers) in [(Key::F6, Modifiers::NONE), (Key::S, Modifiers::CTRL)] {
            app.recording_shortcut = Some(recording::ShortcutRecording::new(
                app.selection.clone(),
                recording::ShortcutKind::Menu,
            ));
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1515.0, 1038.0),
                    )),
                    events: vec![egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers,
                    }],
                    ..Default::default()
                },
                |ctx| app.frame_ui(ctx),
            );
            assert_eq!(
                app.selection
                    .item(&app.document.config.raw)
                    .unwrap()
                    .shortcut
                    .as_deref(),
                Some("F6")
            );
            assert!(app.recording_shortcut.is_none());
        }
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            crate::document::NEW_CONFIG
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn paste_shortcut_records_in_place_and_keeps_the_text_and_menu_shortcut() {
        let ctx = egui::Context::default();
        let path = std::env::temp_dir().join(format!("swirl-paste-{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(&path, crate::document::NEW_CONFIG).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        app.choose(Selection {
            center: false,
            menu: 0,
            items: vec![0],
        });
        let action = app.selection.path().field("action");
        app.queue_set(
            action,
            &swirl_daemon::config::RawAction::Paste {
                text: "Text to keep".into(),
                keys: "Ctrl+v".into(),
            },
        );
        app.queue_set(app.selection.path().field("shortcut"), &"F6");
        draw(&mut app, &ctx, vec![]);

        for (key, expected) in [(Key::S, "Ctrl+Shift+s"), (Key::Escape, "Ctrl+Shift+s")] {
            click_text(&mut app, &ctx, "Record");
            assert!(app.recording_shortcut.as_ref().is_some_and(|recording| {
                recording.matches(&app.selection, recording::ShortcutKind::Paste)
            }));
            draw(
                &mut app,
                &ctx,
                vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: if key == Key::Escape {
                        Modifiers::NONE
                    } else {
                        Modifiers::CTRL | Modifiers::SHIFT
                    },
                }],
            );
            let item = app.selection.item(&app.document.config.raw).unwrap();
            assert_eq!(item.shortcut.as_deref(), Some("F6"));
            assert_eq!(
                item.action,
                Some(swirl_daemon::config::RawAction::Paste {
                    text: "Text to keep".into(),
                    keys: expected.into(),
                })
            );
            assert!(app.recording_shortcut.is_none());
        }
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            crate::document::NEW_CONFIG
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn item_context_menu_opens_at_its_final_width_and_rows_are_full_width() {
        let ctx = egui::Context::default();
        let path =
            std::env::temp_dir().join(format!("swirl-context-{}.toml", uuid::Uuid::new_v4()));
        let mut document = Document::new_menu();
        let mut folder = crate::document::new_item("destination".into(), true);
        folder.label = "Destination".into();
        document.config.raw.menus[0].items.push(folder);
        std::fs::write(&path, document.source().unwrap()).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        std::fs::remove_file(path).unwrap();

        let click = |app: &mut EditorApp, pos, button| {
            let events = |pressed| {
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ]
            };
            draw(app, &ctx, events(true));
            draw(app, &ctx, events(false))
        };
        let output = draw(&mut app, &ctx, vec![]);
        let browser = rendered_text(&output, "Browser").unwrap();
        click(&mut app, browser, egui::PointerButton::Secondary);
        let layers = ctx.memory(|memory| memory.areas().visible_layer_ids());
        let popup_id = layers
            .into_iter()
            .find_map(|layer| egui::Popup::is_id_open(&ctx, layer.id).then_some(layer.id))
            .expect("item context menu opened");
        let popup_rect = || egui::AreaState::load(&ctx, popup_id).unwrap().rect();
        let opened_width = popup_rect().width();
        let output = draw(&mut app, &ctx, vec![]);
        let settled = popup_rect();
        assert!(
            (180.0..=260.0).contains(&opened_width),
            "opened at {opened_width} points"
        );
        assert!((opened_width - settled.width()).abs() < 0.5);

        let duplicate = rendered_text(&output, "Duplicate").unwrap();
        let delete = rendered_text(&output, "Delete").unwrap();
        assert!(duplicate.y < delete.y);
        click(
            &mut app,
            egui::pos2(settled.right() - 12.0, duplicate.y),
            egui::PointerButton::Primary,
        );
        assert_eq!(app.document.config.raw.menus[0].items.len(), 5);

        click(&mut app, browser, egui::PointerButton::Secondary);
        let output = draw(&mut app, &ctx, vec![]);
        let move_to_folder = rendered_text(&output, "Move to folder").unwrap();
        draw(
            &mut app,
            &ctx,
            vec![egui::Event::PointerMoved(move_to_folder)],
        );
        click_text(&mut app, &ctx, "Main / Destination");
        let items = &app.document.config.raw.menus[0].items;
        assert_eq!(items.len(), 4);
        assert_eq!(
            items.last().unwrap().children.as_ref().unwrap()[0].id,
            "browser"
        );
    }

    #[test]
    fn inspecting_scopes_does_not_modify_the_document() {
        let ctx = egui::Context::default();
        let path =
            std::env::temp_dir().join(format!("swirl-inspector-{}.lua", uuid::Uuid::new_v4()));
        std::fs::write(&path, crate::document::NEW_CONFIG).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        let source = app.document.source().unwrap();
        app.choose(Selection {
            center: false,
            menu: 0,
            items: vec![0],
        });
        assert!(app.inspector == Inspector::Item);
        for inspector in [Inspector::Item, Inspector::Menu] {
            app.inspector = inspector;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1400.0, 960.0),
                    )),
                    ..Default::default()
                },
                |ctx| app.frame_ui(ctx),
            );
            assert_eq!(app.document.source().unwrap(), source);
            assert!(!app.document.dirty());
        }
        app.choose(Selection::default());
        assert!(app.inspector == Inspector::Menu);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn toolbar_only_labels_the_editor_without_a_native_caption() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200., 800.));
        for caption in [true, false] {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let viewport = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
            viewport.inner_rect = Some(screen);
            viewport.outer_rect = Some(screen.with_min_y(if caption { -32. } else { 0. }));
            let frame = ctx.run(input, |ctx| app.toolbar(ctx));
            let show = !caption && !cfg!(windows);
            assert_eq!(rendered_text(&frame, "Swirl").is_some(), show);
            assert_eq!(rendered_text(&frame, "Menu editor").is_some(), show);
        }
    }

    #[test]
    fn an_unchanged_window_title_does_not_schedule_another_frame() {
        let ctx = egui::Context::default();
        let path = std::env::temp_dir().join(format!("swirl-ui-{}.lua", uuid::Uuid::new_v4()));
        std::fs::write(&path, crate::document::NEW_CONFIG).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        let frame = |app: &mut EditorApp| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 800.0),
                    )),
                    ..Default::default()
                },
                |ctx| app.frame_ui(ctx),
            )
        };
        let first = frame(&mut app);
        assert!(
            first
                .viewport_output
                .values()
                .flat_map(|v| &v.commands)
                .any(
                    |c| matches!(c, ViewportCommand::Title(title) if title == "Swirl Menu Editor")
                )
        );
        let next = frame(&mut app);
        assert!(
            !next
                .viewport_output
                .values()
                .flat_map(|v| &v.commands)
                .any(|c| matches!(c, ViewportCommand::Title(_)))
        );
        app.queue_set(app.selection.path().field("label"), &"Edited");
        app.open_settings(SettingsPage::Global(SettingsTab::Appearance));
        let settings = frame(&mut app);
        assert!(
            settings
                .viewport_output
                .values()
                .flat_map(|v| &v.commands)
                .any(|c| matches!(c, ViewportCommand::Title(title) if title == "Swirl Settings"))
        );
        app.settings_page = None;
        let dirty = frame(&mut app);
        assert!(
            dirty
                .viewport_output
                .values()
                .flat_map(|v| &v.commands)
                .any(
                    |c| matches!(c, ViewportCommand::Title(title) if title == "* Swirl Menu Editor")
                )
        );
        std::fs::remove_file(path).unwrap();
    }
}
