use super::{EditorApp, Selection};
use egui::{Pos2, Vec2, emath::TSTransform};
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc,
    mpsc::{self, Receiver, SyncSender},
};
use swirl_core::menu::{Action, MenuItem};
use swirl_daemon::{
    config::{RawItem, ValidatedConfig},
    icon_catalog::IconCatalog,
    overlay::preview::PreviewRenderer,
    script::EditorConfig,
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum IconSource {
    Reference(String),
    DesktopEntry(String),
}

/// Artwork inputs for a validated menu generation.
#[derive(Clone, Debug, PartialEq, Eq)]
struct IconKey {
    epoch: u64,
    items: HashMap<String, IconSource>,
}
impl IconKey {
    fn new(epoch: u64, config: &ValidatedConfig) -> Self {
        fn collect(items: &[MenuItem], out: &mut HashMap<String, IconSource>) {
            for item in items {
                if let Some(reference) = item.icon() {
                    out.insert(item.id().into(), IconSource::Reference(reference.into()));
                } else if let Some(id) = item.action().and_then(Action::desktop_entry_id) {
                    out.insert(item.id().into(), IconSource::DesktopEntry(id.into()));
                }
                if let Some(children) = item.children() {
                    collect(children, out);
                }
            }
        }
        let mut items = HashMap::new();
        for id in config.menu_ids() {
            if let Some(menu) = config.menu(id) {
                collect(&menu.menu.items, &mut items);
                for c in menu.menu.centers.values() {
                    collect(std::slice::from_ref(c), &mut items);
                }
            }
        }
        Self { epoch, items }
    }

    fn pending(&self, shown: Option<&Self>) -> HashSet<String> {
        let Some(shown) = shown.filter(|shown| shown.epoch == self.epoch) else {
            return self.items.keys().cloned().collect();
        };
        self.items
            .keys()
            .chain(shown.items.keys())
            .filter(|id| self.items.get(*id) != shown.items.get(*id))
            .cloned()
            .collect()
    }
}

struct Request {
    key: IconKey,
    config: Arc<ValidatedConfig>,
}
struct Reply {
    key: IconKey,
    icons: Arc<IconCatalog>,
}

#[derive(Clone, Copy, Debug)]
struct Camera {
    zoom: f32,
    pan: Vec2,
}
impl Default for Camera {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan: Vec2::ZERO,
        }
    }
}
impl Camera {
    fn transform(self, area: egui::Rect, size: f32) -> TSTransform {
        let scale = area.width().min(area.height()) / size * self.zoom;
        TSTransform::new(
            area.center().to_vec2() + self.pan - Vec2::splat(size / 2.0) * scale,
            scale,
        )
    }
    fn zoom_at(&mut self, factor: f32, pointer: Pos2, center: Pos2) {
        let next = (self.zoom * factor).clamp(0.2, 6.0);
        self.pan = pointer - center - (pointer - center - self.pan) * (next / self.zoom);
        self.zoom = next;
    }
}

enum Drag {
    Item(Selection),
    Pan,
}

/// Keep angle errors editable on the canvas without weakening save validation
/// or silently rewriting the draft. Other validation rules still apply.
fn preview_config(document: &EditorConfig) -> Result<ValidatedConfig, String> {
    fn repair(items: &mut [RawItem]) {
        let mut seen = Vec::new();
        for item in items {
            if let Some(angle) = item.angle {
                if !angle.is_finite() || !(0.0..360.0).contains(&angle) || seen.contains(&angle) {
                    item.angle = None;
                } else {
                    seen.push(angle);
                }
            }
            if let Some(children) = &mut item.children {
                repair(children);
            }
        }
    }
    if let Ok(config) = document.validate() {
        return Ok(config);
    }
    let mut preview = document.clone();
    for menu in &mut preview.raw.menus {
        repair(&mut menu.items);
    }
    preview.validate().map_err(|e| e.to_string())
}

fn same_preview_tree(config: &ValidatedConfig, document: &EditorConfig) -> bool {
    fn same(items: &[swirl_core::menu::MenuItem], raw: &[RawItem]) -> bool {
        items.len() == raw.len()
            && items.iter().zip(raw).all(|(item, raw)| {
                item.id() == raw.id
                    && match (item, &raw.children) {
                        (swirl_core::menu::MenuItem::Branch { children, .. }, Some(raw)) => {
                            same(children, raw)
                        }
                        (swirl_core::menu::MenuItem::Leaf { .. }, None) => true,
                        _ => false,
                    }
            })
    }
    config.menu_ids().len() == document.raw.menus.len()
        && document.raw.menus.iter().all(|raw| {
            config
                .menu(&raw.id)
                .is_some_and(|menu| same(&menu.menu.items, &raw.items))
        })
}

pub(super) struct Preview {
    send: SyncSender<Request>,
    receive: Receiver<Reply>,
    wanted: Option<IconKey>,
    last: Option<IconKey>,
    shown: Option<IconKey>,
    pending: HashSet<String>,
    epoch: u64,
    config: Option<(u64, Arc<ValidatedConfig>)>,
    icons: Arc<IconCatalog>,
    inspector_icons: HashMap<String, egui::TextureHandle>,
    renderer: Result<PreviewRenderer, String>,
    camera: Camera,
    drag: Option<Drag>,
    pub(super) ring: Selection,
}
impl Preview {
    pub(super) fn icon_texture(
        &mut self,
        ctx: &egui::Context,
        id: &str,
    ) -> Option<egui::TextureHandle> {
        if self.pending.contains(id) {
            return None;
        }
        if !self.inspector_icons.contains_key(id) {
            let icon = self.icons.icon(id, 2)?;
            let pixels = icon
                .pixels_bgra()
                .chunks_exact(4)
                .map(|p| egui::Color32::from_rgba_premultiplied(p[2], p[1], p[0], p[3]))
                .collect();
            let image =
                egui::ColorImage::new([icon.width() as usize, icon.height() as usize], pixels);
            self.inspector_icons.insert(
                id.to_owned(),
                ctx.load_texture(
                    format!("inspector-{id}"),
                    image,
                    egui::TextureOptions::LINEAR,
                ),
            );
        }
        self.inspector_icons.get(id).cloned()
    }

    pub(super) fn thumbnail(&mut self, ui: &mut egui::Ui, id: &str, size: f32) {
        let size = Vec2::splat(size);
        if let Some(texture) = self.icon_texture(ui.ctx(), id) {
            ui.image((texture.id(), size));
        } else if self
            .wanted
            .as_ref()
            .is_some_and(|key| key.items.contains_key(id))
        {
            ui.allocate_space(size);
        }
    }

    pub fn new(ctx: egui::Context) -> Self {
        let (send, requests) = mpsc::sync_channel::<Request>(1);
        let (replies, receive) = mpsc::channel();
        std::thread::Builder::new()
            .name("swirl-editor-icons".into())
            .spawn(move || {
                while let Ok(mut request) = requests.recv() {
                    while let Ok(next) = requests.try_recv() {
                        request = next;
                    }
                    let icons = Arc::new(IconCatalog::prepare(&request.config));
                    if replies
                        .send(Reply {
                            key: request.key,
                            icons,
                        })
                        .is_err()
                    {
                        break;
                    }
                    ctx.request_repaint();
                }
            })
            .expect("start icon worker");
        Self {
            send,
            receive,
            wanted: None,
            last: None,
            shown: None,
            pending: HashSet::new(),
            epoch: 0,
            config: None,
            icons: Arc::default(),
            inspector_icons: HashMap::new(),
            renderer: PreviewRenderer::new(),
            camera: Camera::default(),
            drag: None,
            ring: Selection::default(),
        }
    }
    pub fn reset(&mut self) {
        self.epoch += 1;
        self.wanted = None;
        self.last = None;
        self.shown = None;
        self.pending.clear();
        self.config = None;
        self.icons = Arc::default();
        self.inspector_icons.clear();
        self.camera = Camera::default();
        self.drag = None;
        self.ring = Selection::default();
    }
    pub(super) fn set_config(&mut self, revision: u64, config: ValidatedConfig) {
        let key = IconKey::new(self.epoch, &config);
        self.pending = key.pending(self.shown.as_ref());
        self.wanted = Some(key);
        self.config = Some((revision, Arc::new(config)));
    }
    pub(super) fn prepare(
        &mut self,
        revision: u64,
        document: &EditorConfig,
    ) -> Result<Arc<ValidatedConfig>, String> {
        if self
            .config
            .as_ref()
            .is_none_or(|(current, _)| *current != revision)
        {
            match preview_config(document) {
                Ok(config) => self.set_config(revision, config),
                Err(error) => {
                    let (current, _) = self
                        .config
                        .as_mut()
                        .filter(|(_, config)| same_preview_tree(config, document))
                        .ok_or(error)?;
                    *current = revision;
                }
            }
        }
        let config = Arc::clone(&self.config.as_ref().ok_or("Preview not ready")?.1);
        let key = self.wanted.as_ref().ok_or("Preview not ready")?;
        if self.last.as_ref() != Some(key)
            && self
                .send
                .try_send(Request {
                    key: key.clone(),
                    config: Arc::clone(&config),
                })
                .is_ok()
        {
            self.last = Some(key.clone());
        }
        while let Ok(reply) = self.receive.try_recv() {
            if &reply.key == key {
                self.shown = Some(reply.key);
                self.pending.clear();
                self.icons = reply.icons;
                self.inspector_icons.clear();
            }
        }
        Ok(config)
    }
}

impl EditorApp {
    #[allow(clippy::too_many_lines)] // Preview layout and its pointer gesture are kept together.
    pub(super) fn preview_panel(
        &mut self,
        ui: &mut egui::Ui,
        prepared: Result<Arc<ValidatedConfig>, String>,
    ) {
        let settings = self.settings_page.is_some();
        let preview_menu = if settings {
            self.navigation.menu.unwrap_or(self.selection.menu)
        } else {
            self.selection.menu
        };
        let muted = ovenling_ui::muted(ui);
        let global_appearance = matches!(
            self.settings_page,
            Some(super::SettingsPage::Global(
                super::SettingsTab::Appearance | super::SettingsTab::Advanced
            ))
        );
        let Some(menu) = self.document.config.raw.menus.get(preview_menu) else {
            if ovenling_ui::empty(
                ui,
                "No preview",
                "Add a menu to get started.",
                (!settings).then_some("New menu"),
            ) {
                self.create_menu();
            }
            return;
        };
        if self.preview.ring.menu != self.selection.menu {
            self.preview.ring = Selection {
                center: false,
                menu: self.selection.menu,
                items: vec![],
            };
        }
        while !self.preview.ring.items.is_empty()
            && self
                .preview
                .ring
                .item(&self.document.config.raw)
                .is_none_or(|i| i.children.as_ref().is_none_or(Vec::is_empty))
        {
            self.preview.ring.items.pop();
        }
        let mut trail = if preview_menu == self.preview.ring.menu {
            self.preview.ring.items.clone()
        } else {
            Vec::new()
        };
        let mut selected_parent = self.selection.clone();
        let selected = selected_parent
            .items
            .pop()
            .filter(|_| selected_parent == self.preview.ring);
        let selected = if settings { None } else { selected };
        let mut path = vec![];
        let mut items = &menu.items;
        let mut labels = vec![];
        for index in &trail {
            let Some(item) = items.get(*index) else {
                return;
            };
            path.push(item.id.clone());
            labels.push(item.label.clone());
            let Some(children) = &item.children else {
                return;
            };
            items = children;
        }
        let item_count = items.len();
        let menu_id = menu.id.clone();
        let menu_label = menu.label.clone();
        let behavior = menu.behavior;
        if settings {
            ovenling_ui::heading(
                ui,
                match self.settings_page {
                    Some(super::SettingsPage::Global(super::SettingsTab::Interaction)) => {
                        "Interaction preview"
                    }
                    _ if global_appearance => "Global appearance preview",
                    Some(
                        super::SettingsPage::MenuAppearance | super::SettingsPage::MenuAdvanced,
                    ) => "Appearance preview",
                    _ => "Menu preview",
                },
            );
            ui.label(
                egui::RichText::new(format!("{menu_label} · preview never runs actions"))
                    .color(muted),
            );
        } else {
            ui.horizontal_wrapped(|ui| {
                if ui.link(&menu_label).clicked() {
                    self.choose(Selection {
                        center: false,
                        menu: self.selection.menu,
                        items: vec![],
                    });
                }
                for (index, label) in labels.iter().enumerate() {
                    ui.label("/");
                    if ui.link(label).clicked() {
                        self.choose(Selection {
                            center: false,
                            menu: self.selection.menu,
                            items: trail[..=index].to_vec(),
                        });
                        self.preview.ring = self.selection.clone();
                    }
                }
            });
        }
        ui.add_space(12.0);
        if self.validation.is_some() {
            ui.label(
                egui::RichText::new("Draft preview: temporary positions or the last valid view.")
                    .size(12.0)
                    .color(muted),
            );
        }
        let available = ui.available_size();
        let (area, response) = ui.allocate_exact_size(
            Vec2::new(available.x, (available.y - 98.0).max(100.0)),
            egui::Sense::click_and_drag(),
        );
        let rendered = (|| -> Result<(), String> {
            let config = prepared?;
            let menu = if global_appearance {
                config.preview_global_appearance(&menu_id)
            } else {
                config.menu(&menu_id)
            }
            .ok_or("Select a menu")?;
            let geometry = PreviewRenderer::geometry(&menu, &path, selected)?;
            if response.hovered() {
                let factor = ui.input_mut(|i| {
                    let factor = (i.smooth_scroll_delta.y * 0.0025).exp() * i.zoom_delta();
                    i.smooth_scroll_delta.y = 0.0;
                    factor
                });
                if let Some(pointer) = response.hover_pos() {
                    self.preview.camera.zoom_at(factor, pointer, area.center());
                }
            }
            let size = f32::from(geometry.logical_size);
            let transform = self.preview.camera.transform(area, size);
            let nearest = |pointer: Pos2| geometry.item_at(transform.inverse() * pointer);
            if response.drag_started() {
                let origin = ui.input(|i| i.pointer.press_origin());
                let item = if settings {
                    None
                } else {
                    origin.and_then(nearest)
                };
                self.preview.drag = if response.drag_started_by(egui::PointerButton::Middle)
                    || ui.input(|i| i.key_down(egui::Key::Space))
                {
                    Some(Drag::Pan)
                } else if response.drag_started_by(egui::PointerButton::Primary) {
                    Some(item.map_or(Drag::Pan, |index| {
                        let mut items = trail.clone();
                        items.push(index);
                        Drag::Item(Selection {
                            center: false,
                            menu: self.selection.menu,
                            items,
                        })
                    }))
                } else {
                    None
                };
            }
            match &self.preview.drag {
                Some(Drag::Pan) if response.dragged() => {
                    self.preview.camera.pan += response.drag_delta();
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                }
                Some(Drag::Item(selection)) if response.dragged() => {
                    let selection = selection.clone();
                    if let Some(pointer) = response.interact_pointer_pos() {
                        let vector =
                            transform.inverse() * pointer - Pos2::new(size / 2.0, size / 2.0);
                        if vector.length() > 25.0 {
                            let mut degrees =
                                f64::from(vector.angle().to_degrees()).rem_euclid(360.0);
                            if ui.input(|i| i.modifiers.shift) {
                                degrees = (degrees / 15.0).round() * 15.0;
                            }
                            self.queue_angle(&selection, Some(degrees.rem_euclid(360.0)));
                            self.choose(selection);
                        }
                    }
                }
                _ => {}
            }
            if response.drag_stopped() {
                self.preview.drag = None;
            }
            if !settings && (response.clicked() || response.double_clicked()) {
                if response.interact_pointer_pos().is_some_and(|p| {
                    (transform.inverse() * p).distance(Pos2::new(size / 2.0, size / 2.0))
                        < menu.center_radius().max(18.0)
                }) {
                    let mut center = self.preview.ring.clone();
                    center.center = true;
                    self.choose(center);
                } else if let Some(index) = response.interact_pointer_pos().and_then(nearest) {
                    let mut items = trail.clone();
                    items.push(index);
                    self.choose(Selection {
                        center: false,
                        menu: self.selection.menu,
                        items,
                    });
                    if response.double_clicked()
                        && self
                            .selection
                            .item(&self.document.config.raw)
                            .is_some_and(|item| item.children.is_some())
                    {
                        self.preview.ring = self.selection.clone();
                    }
                } else if response.interact_pointer_pos().is_some_and(|p| {
                    geometry.back.is_some_and(|back| {
                        (transform * back).distance(p) < 40.0 * transform.scaling
                    })
                }) {
                    let mut parent = trail.clone();
                    parent.pop();
                    self.choose(Selection {
                        center: false,
                        menu: self.selection.menu,
                        items: parent,
                    });
                    self.preview.ring = self.selection.clone();
                }
            }
            let transform = self.preview.camera.transform(area, size);
            let density = ui.ctx().pixels_per_point() * transform.scaling;
            let renderer = self.preview.renderer.as_mut().map_err(|e| e.clone())?;
            ui.with_visual_transform(transform, |ui| {
                let painter = egui::Painter::new(
                    ui.ctx().clone(),
                    ui.layer_id(),
                    transform.inverse() * area.intersect(ui.clip_rect()),
                );
                renderer.paint_with_pending_icons(
                    &painter,
                    &menu,
                    &self.preview.icons,
                    &path,
                    selected,
                    density,
                    &self.preview.pending,
                )
            })
            .inner?;
            if let Some((radius, label)) = &self.distance_guide {
                let center = transform * egui::pos2(size / 2.0, size / 2.0);
                let painter = ui.painter().with_clip_rect(area);
                let radius = radius * transform.scaling;
                let color = ovenling_ui::surface(ui, ovenling_ui::ACCENT);
                if settings {
                    let points: Vec<_> = (0..=96_u16)
                        .map(|index| {
                            let angle = f32::from(index) / 96.0 * std::f32::consts::TAU;
                            center + radius * egui::vec2(angle.cos(), angle.sin())
                        })
                        .collect();
                    painter.extend(egui::Shape::dashed_line(
                        &points,
                        egui::Stroke::new(1.5_f32, color),
                        8.0,
                        6.0,
                    ));
                } else {
                    painter.circle_stroke(center, radius, egui::Stroke::new(2.0_f32, color));
                }
                let caption = area.left_top() + egui::vec2(12., 12.);
                painter.text(
                    caption,
                    egui::Align2::LEFT_CENTER,
                    label,
                    egui::FontId::proportional(14.0),
                    color,
                );
            }
            Ok(())
        })();
        if let Err(error) = rendered {
            self.preview.drag = None;
            ui.painter().text(
                area.center(),
                egui::Align2::CENTER_CENTER,
                error,
                egui::FontId::proportional(14.0),
                muted,
            );
        }
        if !settings && response.secondary_clicked() && !trail.is_empty() {
            trail.pop();
            self.choose(Selection {
                center: false,
                menu: self.selection.menu,
                items: trail,
            });
            self.preview.ring = self.selection.clone();
        }
        ui.horizontal(|ui| {
            ui.add_space(((ui.available_width() - 218.0) / 2.0).max(0.0));
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                if ui.add(super::Icon::ZoomOut.control("Zoom out")).clicked() {
                    self.preview.camera.zoom = (self.preview.camera.zoom / 1.2).max(0.2);
                }
                ui.add(
                    egui::DragValue::new(&mut self.preview.camera.zoom)
                        .range(0.2..=6.0)
                        .speed(0.01)
                        .fixed_decimals(2)
                        .suffix("×"),
                );
                if ui.add(super::Icon::ZoomIn.control("Zoom in")).clicked() {
                    self.preview.camera.zoom = (self.preview.camera.zoom * 1.2).min(6.0);
                }
                if ui.add(super::Icon::Fit.button("Fit")).clicked() {
                    self.preview.camera = Camera::default();
                }
            });
        });
        if self.settings_page == Some(super::SettingsPage::Menu) {
            ui.add_space(8.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    egui::RichText::new(super::properties::mode_description(behavior)).color(muted),
                );
            });
        } else if !settings {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(format!("{item_count} items")).color(muted));
                ui.separator();
                ui.label(
                    egui::RichText::new(if self.preview.pending.is_empty() {
                        "Preview never runs actions"
                    } else {
                        "Loading icons…"
                    })
                    .color(muted),
                );
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use swirl_daemon::config::RawAction;

    #[test]
    fn conflicting_angles_remain_selectable_without_rewriting_the_draft() {
        let mut document = Document::new_menu();
        document.config.raw.menus[0].items[0].angle = Some(270.0);
        document.config.raw.menus[0].items[1].angle = Some(270.0);
        assert!(document.config.validate().is_err());
        let config = preview_config(&document.config).unwrap();
        let menu = config.default_menu();
        let geometry = PreviewRenderer::geometry(&menu, &[], None).unwrap();
        assert_eq!(geometry.centers.len(), 3);
        for (index, point) in geometry.centers.iter().enumerate() {
            assert_eq!(geometry.item_at(*point), Some(index));
        }
        assert_eq!(document.config.raw.menus[0].items[1].angle, Some(270.0));
        assert!(document.config.validate().is_err());
        document.config.raw.menus[0].items[1].angle = Some(0.0);
        assert!(document.config.validate().is_ok());
        assert!(preview_config(&document.config).is_ok());
    }

    #[test]
    fn action_errors_keep_the_last_preview_but_structural_edits_cannot_use_stale_targets() {
        let mut document = Document::new_menu();
        let mut preview = Preview::new(egui::Context::default());
        assert!(preview.prepare(0, &document.config).is_ok());
        document.config.raw.menus[0].items[0].action = Some(RawAction::Exec { argv: vec![] });
        assert!(document.config.validate().is_err());
        assert!(preview.prepare(1, &document.config).is_ok());
        document.config.raw.menus[0].items.swap(0, 1);
        assert!(preview.prepare(2, &document.config).is_err());
    }

    #[test]
    fn zoom_keeps_the_pointer_on_the_same_logical_point_and_pan_is_in_screen_units() {
        let rect = egui::Rect::from_min_size(Pos2::new(100.0, 80.0), Vec2::new(600.0, 400.0));
        let mut camera = Camera {
            pan: Vec2::new(50.0, -30.0),
            ..Default::default()
        };
        let pointer = Pos2::new(450.0, 170.0);
        let logical = camera.transform(rect, 512.0).inverse() * pointer;
        for factor in [1.4, 0.25, 100.0, 0.001] {
            camera.zoom_at(factor, pointer, rect.center());
            assert!((camera.transform(rect, 512.0) * logical).distance(pointer) < 0.001);
        }
        let before = camera.transform(rect, 512.0) * logical;
        camera.pan += Vec2::new(70.0, -20.0);
        assert!(
            (camera.transform(rect, 512.0) * logical - before - Vec2::new(70.0, -20.0)).length()
                < 0.001
        );
    }

    #[test]
    fn editing_geometry_text_and_colors_does_not_reload_icons() {
        let mut document = Document::new_menu();
        let original = IconKey::new(0, &document.config.validate().unwrap());
        document.config.raw.menus[0].items[0].angle = Some(42.0);
        document.config.raw.menus[0].items[0].label = "Another name".into();
        document.config.raw.theme.colors.item = Some("#aabbcc44".into());
        document.config.raw.menus[0].items.reverse();
        assert_eq!(
            original,
            IconKey::new(0, &document.config.validate().unwrap())
        );
    }

    #[test]
    fn startup_and_edits_only_hide_artwork_awaiting_its_catalog() {
        let mut document = Document::new_menu();
        let items = &mut document.config.raw.menus[0].items;
        items[0].icon = Some("lucide:house".into());
        items[1].icon = None;
        items[1].action = Some(RawAction::DesktopEntry {
            id: if cfg!(windows) {
                "explorer.exe"
            } else {
                "files.desktop"
            }
            .into(),
        });
        items[2].icon = None;
        let original = IconKey::new(0, &document.config.validate().unwrap());
        assert_eq!(
            original.pending(None),
            HashSet::from(["browser".into(), "files".into()])
        );

        document.config.raw.menus[0].items[0].icon = None;
        let next = IconKey::new(0, &document.config.validate().unwrap());
        assert_eq!(
            next.pending(Some(&original)),
            HashSet::from(["browser".into()])
        );
        assert!(next.pending(Some(&next)).is_empty());
    }

    #[test]
    fn first_paint_keeps_pending_icon_space_without_drawing_wrong_artwork() {
        let mut document = Document::new_menu();
        document.config.raw.menus[0].items[0].icon = Some("lucide:house".into());
        let tint = egui::Color32::from_rgb(248, 0, 142);
        document.config.raw.theme.colors.icon = Some("#f8008e".into());
        let config = document.config.validate().unwrap();
        let menu = config.default_menu();
        let icon_center = PreviewRenderer::geometry(&menu, &[], None).unwrap().centers[0];
        let ctx = egui::Context::default();
        let mut preview = Preview::new(ctx.clone());
        let mut paint = |catalog, pending: &HashSet<String>| {
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                let geometry = preview
                    .renderer
                    .as_mut()
                    .unwrap()
                    .paint_with_pending_icons(
                        &ctx.layer_painter(egui::LayerId::background()),
                        &menu,
                        &catalog,
                        &[],
                        None,
                        1.0,
                        pending,
                    )
                    .unwrap();
                assert_eq!(geometry.centers[0], icon_center);
            });
            output.shapes
        };
        let pending = IconKey::new(0, &config).pending(None);
        let start = paint(Arc::default(), &pending);
        let is_fallback_at_icon = |shape: &egui::epaint::ClippedShape| {
            matches!(&shape.shape, egui::Shape::Rect(rect)
                if rect.fill == tint && rect.rect.center().distance(icon_center) < 15.0)
        };
        assert_eq!(
            start
                .iter()
                .filter(|shape| is_fallback_at_icon(shape))
                .count(),
            0
        );

        let catalog = Arc::new(IconCatalog::prepare(&config));
        let loaded = paint(Arc::clone(&catalog), &HashSet::new());
        assert!(loaded.iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Mesh(mesh)
                if mesh.vertices.iter().all(|vertex| vertex.color == tint)
                    && mesh.calc_bounds().center().distance(icon_center) < 1.0)
        }));
        let missing = paint(Arc::default(), &HashSet::new());
        assert_eq!(
            missing
                .iter()
                .filter(|shape| is_fallback_at_icon(shape))
                .count(),
            4
        );
    }
}
