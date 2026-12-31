//! Native hosts send output-local coordinates and present the same BGRA overlay.
use egui::{Color32, Pos2, Rect, Stroke, StrokeKind, pos2, vec2};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use swirl_daemon::egui_shm::SoftwarePainter;

pub(super) type Result = std::result::Result<Option<[f64; 4]>, String>;
pub(super) const WAIT: Duration = Duration::from_millis(100);
pub(super) const UNAVAILABLE: &str = "The selected monitor is no longer connected.";

pub(super) fn active(cancel: &AtomicBool, start: Instant) -> bool {
    !cancel.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(120)
}

#[derive(Default)]
pub(super) struct Drag {
    start: Option<Pos2>,
    cursor: Pos2,
}

impl Drag {
    pub(super) fn press(&mut self, point: Pos2) {
        self.start = Some(point);
        self.cursor = point;
    }

    pub(super) fn motion(&mut self, point: Pos2) -> bool {
        self.cursor = point;
        self.start.is_some()
    }

    pub(super) fn release(&mut self, point: Pos2, size: [u32; 2]) -> Option<[f64; 4]> {
        let start = self.start.take()?;
        let rect = Rect::from_two_pos(start, point);
        let axis = |low: f32, high: f32, length: u32| {
            let length = f64::from(length);
            let low = f64::from(low).clamp(0., length);
            let high = f64::from(high).clamp(0., length);
            if high <= low || length == 0. {
                return None;
            }
            // Pointer coordinates often stop one pixel short of the far edge.
            let end = if high >= length - 1. { length } else { high };
            // Normalize the distance once so half a display is exactly 0.5
            // even when the starting point is not exactly representable.
            Some((low / length, (end - low) / length))
        };
        let (x, width) = axis(rect.left(), rect.right(), size[0])?;
        let (y, height) = axis(rect.top(), rect.bottom(), size[1])?;
        Some([x, y, width, height])
    }
}

pub(super) struct Painter {
    context: egui::Context,
    software: SoftwarePainter,
}

impl Default for Painter {
    fn default() -> Self {
        let context = egui::Context::default();
        context.set_fonts(super::super::fonts::definitions(
            egui::FontData::from_static(swirl_daemon::INTER_REGULAR),
            None,
        ));
        Self {
            context,
            software: SoftwarePainter::default(),
        }
    }
}

impl Painter {
    #[allow(clippy::cast_precision_loss)] // Native outputs are bounded to desktop dimensions.
    pub(super) fn paint(
        &mut self,
        canvas: &mut [u8],
        size: [u32; 2],
        drag: &Drag,
        composited: bool,
    ) -> std::result::Result<(), String> {
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(size[0] as f32, size[1] as f32));
        let rect = drag
            .start
            .map(|start| Rect::from_two_pos(start, drag.cursor).intersect(screen));
        // On uncomposited X11 only the solid border and caption are shaped into the window.
        if composited {
            // Reuse two scanlines instead of evaluating the mask for every screen pixel.
            let stride = size[0] as usize * 4;
            let outside = [0, 0, 0, 86].repeat(size[0] as usize);
            let mut inside = outside.clone();
            if let Some(r) = rect {
                for (x, alpha) in inside[3..].iter_mut().step_by(4).enumerate() {
                    if r.x_range().contains(x as f32) {
                        // Layered Win32 windows let clicks through fully transparent pixels.
                        *alpha = 1;
                    }
                }
            }
            for (y, row) in canvas.chunks_exact_mut(stride).enumerate() {
                row.copy_from_slice(if rect.is_some_and(|r| r.y_range().contains(y as f32)) {
                    &inside
                } else {
                    &outside
                });
            }
        } else {
            canvas.fill(0);
        }
        let input = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let output = self.context.run(input, |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let caption = if let Some(r) = rect {
                painter.rect_stroke(r, 0., Stroke::new(4., Color32::BLACK), StrokeKind::Middle);
                painter.rect_stroke(
                    r,
                    0.,
                    Stroke::new(2., ovenling_ui::ACCENT),
                    StrokeKind::Middle,
                );
                format!(
                    "{:.1}% × {:.1}%    ·    Release to select    ·    Esc to cancel",
                    100. * r.width() / screen.width(),
                    100. * r.height() / screen.height()
                )
            } else {
                "Drag to select an area    ·    Esc or right-click to cancel".to_owned()
            };
            let text =
                painter.layout_no_wrap(caption, egui::FontId::proportional(15.), Color32::WHITE);
            let y = if drag.start.is_some() && drag.cursor.y > screen.height() / 2. {
                40.
            } else {
                screen.height() - 40.
            };
            let pill =
                Rect::from_center_size(pos2(screen.center().x, y), text.size() + vec2(32., 18.));
            painter.rect_filled(pill, 9., ovenling_ui::BODY);
            painter.rect_stroke(pill, 9., (1., ovenling_ui::ACCENT), StrokeKind::Inside);
            painter.galley(pill.center() - text.size() / 2., text, Color32::WHITE);
        });
        let shapes = self
            .context
            .tessellate(output.shapes, output.pixels_per_point);
        self.software
            .paint(
                canvas,
                [size[0] as usize, size[1] as usize],
                output.pixels_per_point,
                &shapes,
                &output.textures_delta,
            )
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_drag_is_direction_independent_and_clipped_to_one_output() {
        let mut drag = Drag::default();
        drag.press(pos2(720., 270.));
        assert_eq!(
            drag.release(pos2(240., 810.), [960, 1080]),
            Some([0.25, 0.25, 0.5, 0.5])
        );
        drag.press(pos2(672., 560.));
        assert_eq!(
            drag.release(pos2(192., 160.), [960, 800]),
            Some([0.2, 0.2, 0.5, 0.5])
        );
        drag.press(pos2(0., 0.));
        assert_eq!(
            drag.release(pos2(1919., 1200.), [1920, 1080]),
            Some([0., 0., 1., 1.])
        );
        drag.press(pos2(120., 300.));
        assert_eq!(drag.release(pos2(120., 120.), [960, 1080]), None);
    }
}
