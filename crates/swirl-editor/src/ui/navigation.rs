//! Settings navigation and draft markers.
use super::{EditorApp, SettingsPage, SettingsTab};
use ovenling_ui as o;
use std::sync::Arc;
use swirl_daemon::{
    global_shortcuts::{DRAG, Group, SHOW},
    theme::RawTheme,
};

const PAGES: [(SettingsPage, &str); 6] = [
    (
        SettingsPage::Global(SettingsTab::Appearance),
        "Global · Appearance",
    ),
    (
        SettingsPage::Global(SettingsTab::Interaction),
        "Global · Interaction",
    ),
    (
        SettingsPage::Global(SettingsTab::Advanced),
        "Global · Advanced",
    ),
    (SettingsPage::Menu, "Menu · Opening"),
    (SettingsPage::MenuAppearance, "Menu · Appearance"),
    (SettingsPage::MenuAdvanced, "Menu · Advanced"),
];

impl SettingsPage {
    pub(super) fn group(self) -> &'static str {
        PAGES.iter().find(|(page, _)| *page == self).unwrap().1
    }
}
struct Field {
    page: SettingsPage,
    menu: Option<usize>,
    name: &'static str,
}

fn theme(fields: &mut Vec<Field>, now: &RawTheme, old: &RawTheme, menu: Option<usize>) {
    let page = if menu.is_some() {
        SettingsPage::MenuAppearance
    } else {
        SettingsPage::Global(SettingsTab::Appearance)
    };
    let mut add = |name, changed| {
        if changed {
            fields.push(Field { page, menu, name });
        }
    };
    add("Menu style", now.preset != old.preset);
    add("Item labels", now.labels != old.labels);
    add("Item size", now.item_radius != old.item_radius);
    let page = if menu.is_some() {
        SettingsPage::MenuAdvanced
    } else {
        SettingsPage::Global(SettingsTab::Advanced)
    };
    let mut add = |name, changed| {
        if changed {
            fields.push(Field { page, menu, name });
        }
    };
    macro_rules! rows {
        ($($label:literal => $($key:ident).+),+) => {
            $(add($label, now.$($key).+ != old.$($key).+);)+
        };
    }
    rows!(
        "Background" => colors.background,
        "Shadow" => colors.shadow,
        "Center" => colors.center,
        "Center border" => colors.center_border,
        "Connections color" => colors.connector,
        "Normal fill" => colors.item,
        "Normal border" => colors.border,
        "Normal text" => colors.text,
        "Normal icon" => colors.icon,
        "Selected fill" => colors.selected_item,
        "Selected border color" => colors.selected_border,
        "Selected text" => colors.selected_text,
        "Selected icon" => colors.selected_icon
    );
    rows!(
        "Background fill" => gradients.background,
        "Normal item fill" => gradients.item,
        "Selected item fill" => gradients.selected_item,
        "Center fill" => gradients.center
    );
    rows!(
        "Item radius" => item_radius,
        "Center radius" => center_radius,
        "Icon size" => icon_size,
        "Text size" => label_size,
        "Label width" => label_width,
        "Label gap" => label_gap,
        "Border width" => border_width,
        "Selected border" => selected_border_width
    );
    rows!(
        "Connections" => connections,
        "Shadows" => shadows
    );
}

#[derive(Default)]
pub(super) struct Navigation {
    pub(super) about_open: bool,
    fields: Vec<Field>,
    pub(super) menu: Option<usize>,
    pub(super) reveal_scope: bool,
    pub(super) scroll: f32,
    pub(super) restore: Option<f32>,
}
impl Navigation {
    pub(super) fn new() -> Self {
        Self {
            about_open: std::env::var_os("OVENLING_SHOW_ABOUT").as_deref()
                == Some(std::ffi::OsStr::new("1")),
            ..Self::default()
        }
    }

    pub(super) fn count(&self) -> usize {
        self.fields.len()
    }
    pub(super) fn marked(&self, page: SettingsPage) -> bool {
        self.fields
            .iter()
            .any(|f| f.page == page && (f.menu.is_none() || f.menu == self.menu))
    }

    pub(super) fn scope_marked(&self, menu: Option<usize>) -> bool {
        self.fields.iter().any(|f| f.menu == menu)
    }
}
impl EditorApp {
    fn fields(&self) -> Vec<Field> {
        let now = &self.document.config.raw;
        let old = self.settings_snapshot.as_ref().map_or(now, |s| &s.config);
        let mut fields = Vec::new();
        theme(&mut fields, &now.theme, &old.theme, None);
        let page = SettingsPage::Global(SettingsTab::Interaction);
        let mut add = |name, changed| {
            if changed {
                fields.push(Field {
                    page,
                    menu: None,
                    name,
                });
            }
        };
        if let Some(keys) = &self.global_keys {
            let saved = self
                .settings_snapshot
                .as_ref()
                .and_then(|s| s.keys.as_ref())
                .unwrap_or(keys);
            for (group, name) in [
                (Group::Show, "Default menu shortcut"),
                (Group::Drag, DRAG.label),
            ] {
                add(
                    name,
                    keys.keys(group) != saved.keys(group)
                        || keys.inherited(group).0 != saved.inherited(group).0,
                );
            }
            if !keys.keys(Group::Show).is_empty() {
                add("Hold and steer", keys.hold() != saved.hold());
            }
        }
        let (a, b) = (now.interaction, old.interaction);
        add(
            "Folder travel",
            a.submenu_radius_px.to_bits() != b.submenu_radius_px.to_bits(),
        );
        add(
            "Dead zone",
            a.dead_zone_px.to_bits() != b.dead_zone_px.to_bits(),
        );
        add(
            "Selection radius",
            a.selection_radius_px.to_bits() != b.selection_radius_px.to_bits(),
        );
        add(
            "Selection stability",
            a.hysteresis_degrees.to_bits() != b.hysteresis_degrees.to_bits(),
        );
        add("Tap-to-open window", a.sticky_tap_ms != b.sticky_tap_ms);
        add(SHOW.label, now.default_menu != old.default_menu);
        for (index, (menu, original)) in now.menus.iter().zip(&old.menus).enumerate() {
            if menu.behavior == original.behavior && menu.theme == original.theme {
                continue;
            }
            let (a, b) = (menu.behavior, original.behavior);
            for (name, changed) in [
                ("Anchor rings", a.anchored != b.anchored),
                ("Hover folders", a.hover != b.hover),
                ("Require confirmation", a.click_required != b.click_required),
                (
                    "Confirm on release",
                    a.release_to_activate != b.release_to_activate,
                ),
                ("Position", a.centered != b.centered),
            ] {
                if changed {
                    fields.push(Field {
                        page: SettingsPage::Menu,
                        menu: Some(index),
                        name,
                    });
                }
            }
            theme(&mut fields, &menu.theme, &original.theme, Some(index));
        }
        fields
    }

    pub(super) fn settings_state(&mut self, ctx: &egui::Context) {
        if !cfg!(test) {
            o::remember_size(ctx, "Swirl", ctx.content_rect().size());
        }
        let Some(page) = self.settings_page else {
            return;
        };
        if !cfg!(test)
            && let Some((saved, y)) =
                o::remember(ctx, "Swirl", page.group(), self.navigation.scroll)
            && let Some((target, _)) = PAGES.iter().find(|(_, name)| *name == saved)
            && matches!(page, SettingsPage::Global(_)) == matches!(target, SettingsPage::Global(_))
        {
            self.settings_page = Some(*target);
            self.navigation.restore = Some(y);
        }
        self.navigation.fields = self.fields();
    }

    pub(super) fn mark_settings_fields(&self, ctx: &egui::Context, page: SettingsPage) {
        let dirty: Vec<_> = self
            .navigation
            .fields
            .iter()
            .filter(|f| f.page == page && f.menu == self.navigation.menu)
            .map(|f| f.name)
            .collect();
        ctx.data_mut(|d| {
            d.insert_temp(egui::Id::new("swirl-field-state"), Arc::new(dirty));
        });
    }
    pub(super) fn overlay(&mut self, ctx: &egui::Context) {
        // The toast sits directly over the error banner's Details and Retry buttons.
        if self.validation.is_none() && self.error.is_none() && self.save_failure.is_none() {
            o::show_toast(ctx);
        }
        let blocked = self.pending.is_some()
            || self.icon_picker.is_open()
            || self.recording_shortcut.is_some()
            || self.action_recording.is_some()
            || self.global_recorder.is_open()
            || self.deleting.is_some();
        if self.navigation.about_open
            && !blocked
            && o::about_dialog(
                ctx,
                "Swirl",
                env!("CARGO_PKG_VERSION"),
                option_env!("OVENLING_REVISION").unwrap_or("Local build"),
                Some(self.app_icon.id()),
                true,
            )
        {
            self.navigation.about_open = false;
        }
    }
}

pub(super) fn mark(ui: &egui::Ui, name: &str) {
    if ui.data(|d| {
        d.get_temp::<Arc<Vec<&'static str>>>(egui::Id::new("swirl-field-state"))
            .is_some_and(|dirty| dirty.contains(&name))
    }) {
        o::dirty_dot(ui, ui.cursor().min + egui::vec2(-7., 16.));
    }
}
