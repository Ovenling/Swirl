//! Win32 presentation of the shared egui scene.
use crate::{
    config::MenuSnapshot,
    icon_catalog::IconCatalog,
    label_renderer::{LabelRenderer, LabelRendererError, PreparedLabel, PreparedLabels},
};
use std::sync::Arc;
use swirl_core::{geometry::Point, menu::MenuItem};
mod egui_renderer;
pub mod preview;
include!("scene.rs");

use swirl_core::navigation::Navigation;
use swirl_windows::window::{Display, Window};

pub(crate) struct Presentation {
    renderer: egui_renderer::EguiRenderer,
    labels: LabelRenderer,
    prepared: Option<PreparedMenuLabels>,
}

impl Presentation {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            renderer: egui_renderer::EguiRenderer::default(),
            labels: LabelRenderer::from_env().map_err(|e| e.to_string())?,
            prepared: None,
        })
    }
    pub fn begin(&mut self) {
        self.renderer.begin();
    }
    pub fn animating(&self) -> bool {
        self.renderer.is_animating()
    }

    #[allow(clippy::too_many_arguments, clippy::cast_possible_truncation)]
    pub fn paint(
        &mut self,
        window: &mut Window,
        display: &Display,
        menu: &Arc<MenuSnapshot>,
        icons: &Arc<IconCatalog>,
        nav: &Navigation,
        labels: &FileLabels,
        pointer: Option<Point>,
    ) -> Result<(), String> {
        let scale = display.scale.ceil() as i32;
        if self.prepared.as_ref().is_none_or(|p| {
            !Arc::ptr_eq(menu, &p.menu)
                || p.path != nav.path()
                || p.scale != scale
                || p.file_labels != *labels
        }) {
            self.prepared = Some(
                prepare_menu_labels_with_selection(
                    &mut self.labels,
                    menu,
                    nav.path(),
                    scale,
                    labels,
                )
                .map_err(|e| e.to_string())?,
            );
        }
        let prepared = self
            .prepared
            .as_ref()
            .expect("labels prepared before presentation");
        self.renderer.native_scale = Some(display.pixels_per_point());
        self.renderer.set_parents(nav.parents());
        self.renderer.set_pointer(pointer, nav.gesture_enabled());
        let items = nav
            .current_ring(&menu.menu)
            .ok_or("Menu no longer available")?;
        let scene = RadialScene {
            origin: nav.origin(),
            item_count: items.len(),
            dead_zone_px: menu.interaction.geometry.dead_zone_px,
            selected: nav.selected_index(),
            branch_mask: branch_mask(items),
            depth: nav.path().len(),
            parent: self.renderer.parent(),
            rotation: menu.interaction.geometry.rotation_radians,
        };
        self.renderer
            .present(window, display, scale, scene, prepared, icons)
    }
}
