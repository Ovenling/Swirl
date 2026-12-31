//! Rasterize settled captions at their displayed density; filter during motion.
use crate::label_renderer::{LabelRecipe, LabelRenderer, PreparedLabel};
use egui::{Color32, ColorImage, Painter, Rect, TextureHandle, TextureId, TextureOptions, Vec2};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

const SETTLE: Duration = Duration::from_millis(80);

#[derive(Default)]
pub(super) struct TextCache {
    labels: HashMap<TextureId, CachedLabel>,
    renderer: Option<LabelRenderer>,
    density: f32,
}
struct CachedLabel {
    recipe: LabelRecipe,
    source_height: f32,
    texture: Option<TextureHandle>,
    height: u32,
    active: bool,
    pending: Option<(u32, Instant)>,
}
impl TextCache {
    pub(super) fn begin_frame(&mut self, density: f32) {
        self.density = density;
        for label in self.labels.values_mut() {
            label.active = false;
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.labels
            .values()
            .any(|label| label.active && label.pending.is_some())
    }

    pub(super) fn register(&mut self, texture: &TextureHandle, label: &PreparedLabel) {
        if let Some(recipe) = &label.recipe {
            self.labels.insert(
                texture.id(),
                CachedLabel {
                    recipe: recipe.clone(),
                    source_height: texture.size_vec2().y,
                    texture: None,
                    height: 0,
                    active: false,
                    pending: None,
                },
            );
        }
    }

    pub(super) fn paint(
        &mut self,
        painter: &Painter,
        original: &TextureHandle,
        rect: Rect,
        tint: Color32,
    ) {
        let density = self.density;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let height = (rect.height() * density).round().clamp(1.0, 4096.0) as u32;
        let Some(label) = self.labels.get_mut(&original.id()) else {
            paint(painter, original, rect, tint);
            return;
        };
        label.active = true;
        let now = Instant::now();
        if height == label.height {
            label.pending = None;
        } else {
            let since = match label.pending {
                Some((pending, since)) if pending == height => since,
                _ => {
                    label.pending = Some((height, now));
                    now
                }
            };
            if label.texture.is_none() || now.duration_since(since) >= SETTLE {
                if self.renderer.is_none() {
                    self.renderer = label.recipe.renderer().ok();
                }
                #[allow(clippy::cast_precision_loss)]
                let factor = height as f32 / label.source_height;
                if let Some(renderer) = &mut self.renderer
                    && let Ok(rendered) = label.recipe.rasterize(renderer, factor)
                    && !rendered.mask().is_empty()
                {
                    let pixels = rendered
                        .mask()
                        .iter()
                        .map(|&a| Color32::from_rgba_premultiplied(a, a, a, a))
                        .collect();
                    let image = ColorImage::new(
                        [rendered.width() as usize, rendered.height() as usize],
                        pixels,
                    );
                    if let Some(texture) = &mut label.texture {
                        texture.set(image, TextureOptions::LINEAR);
                    } else {
                        label.texture = Some(painter.ctx().load_texture(
                            "display-sized label",
                            image,
                            TextureOptions::LINEAR,
                        ));
                    }
                }
                label.height = height;
                label.pending = None;
            } else {
                painter
                    .ctx()
                    .request_repaint_after(SETTLE.saturating_sub(now.duration_since(since)));
            }
        }
        paint(
            painter,
            label.texture.as_ref().unwrap_or(original),
            rect,
            tint,
        );
    }
}
fn paint(painter: &Painter, texture: &TextureHandle, rect: Rect, tint: Color32) {
    painter.image(
        texture.id(),
        rect,
        Rect::from_min_size(egui::Pos2::ZERO, Vec2::splat(1.0)),
        tint,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_labels_do_not_keep_the_overlay_animating() {
        let mut renderer = LabelRenderer::from_env().unwrap();
        let labels = renderer
            .prepare_labels(&["Firefox"], 1, 96.0, 13.0)
            .unwrap();
        let label = labels.get(0).unwrap();
        let ctx = egui::Context::default();
        let mut cache = TextCache::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let original = ctx.load_texture(
                "test",
                ColorImage::new(
                    [label.width() as usize, label.height() as usize],
                    vec![Color32::WHITE; label.mask().len()],
                ),
                TextureOptions::LINEAR,
            );
            cache.register(&original, label);
            let painter = ctx.layer_painter(egui::LayerId::background());
            let rect = Rect::from_min_size(egui::Pos2::ZERO, original.size_vec2());
            cache.begin_frame(1.0);
            cache.paint(&painter, &original, rect, Color32::WHITE);
            assert!(!cache.pending());
            cache.paint(
                &painter,
                &original,
                Rect::from_min_size(rect.min, rect.size() * 1.5),
                Color32::WHITE,
            );
            assert!(cache.pending());
            cache.begin_frame(1.0);
            assert!(
                !cache.pending(),
                "a label hidden by a selection change must not request frames"
            );
        });
    }
}
