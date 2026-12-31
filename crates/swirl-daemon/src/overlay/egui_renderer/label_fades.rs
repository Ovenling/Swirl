use super::NodePose;
use egui::Rect;
use std::time::{Duration, Instant};

const DURATION: Duration = Duration::from_millis(120);

#[derive(Default)]
pub(super) struct LabelFades(Vec<Option<Fade>>);

pub(super) struct VisibleLabel {
    pub(super) bounds: Rect,
    pub(super) opacity: f32,
}

struct Fade {
    // Retain the last valid placement relative to the item during fade-out.
    relative_bounds: Option<Rect>,
    start_opacity: f32,
    shown: bool,
    started: Instant,
}

impl Fade {
    fn opacity(&self, now: Instant) -> f32 {
        let progress =
            (now.duration_since(self.started).as_secs_f32() / DURATION.as_secs_f32()).min(1.0);
        let eased = progress * progress * (3.0 - 2.0 * progress);
        egui::lerp(self.start_opacity..=f32::from(u8::from(self.shown)), eased)
    }
}

impl LabelFades {
    pub(super) fn update(
        &mut self,
        now: Option<Instant>,
        nodes: &[NodePose],
        placements: &[Option<Rect>],
    ) -> (Vec<Option<VisibleLabel>>, bool) {
        let Some(now) = now else {
            return (
                placements
                    .iter()
                    .map(|bounds| {
                        bounds.map(|bounds| VisibleLabel {
                            bounds,
                            opacity: 1.0,
                        })
                    })
                    .collect(),
                false,
            );
        };
        self.0.resize_with(placements.len(), || None);
        let mut moving = false;
        let labels = self
            .0
            .iter_mut()
            .zip(nodes)
            .zip(placements)
            .map(|((track, node), &placement)| {
                let center = node.center.to_vec2();
                let shown = placement.is_some();
                let target_opacity = f32::from(u8::from(shown));
                let fade = track.get_or_insert(Fade {
                    relative_bounds: None,
                    start_opacity: target_opacity,
                    shown,
                    started: now,
                });
                if fade.shown != shown {
                    fade.start_opacity = fade.opacity(now);
                    fade.shown = shown;
                    fade.started = now;
                }
                let opacity = fade.opacity(now);
                moving |= if shown { opacity < 1.0 } else { opacity > 0.0 };
                if let Some(bounds) = placement {
                    fade.relative_bounds = Some(bounds.translate(-center));
                } else if opacity <= 0.0 {
                    fade.relative_bounds = None;
                }
                fade.relative_bounds
                    .filter(|_| opacity > 0.0)
                    .map(|relative_bounds| VisibleLabel {
                        bounds: placement.unwrap_or_else(|| relative_bounds.translate(center)),
                        opacity,
                    })
            })
            .collect();
        (labels, moving)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2};

    #[test]
    fn labels_fade_in_both_directions_and_follow_their_item_while_fading_out() {
        let mut fades = LabelFades::default();
        let mut node = NodePose {
            center: pos2(0.0, 0.0),
            radius: 20.0,
        };
        let rect = Rect::from_min_size(pos2(10.0, 20.0), vec2(60.0, 14.0));
        let start = Instant::now();
        let mut frame = |ms, placement, node| {
            let (labels, moving) = fades.update(
                Some(start + Duration::from_millis(ms)),
                &[node],
                &[placement],
            );
            (
                labels[0]
                    .as_ref()
                    .map(|label| (label.bounds, label.opacity)),
                moving,
            )
        };

        assert_eq!(frame(0, None, node), (None, false));
        assert_eq!(frame(1000, Some(rect), node), (None, true));
        assert_eq!(frame(1060, Some(rect), node), (Some((rect, 0.5)), true));
        assert_eq!(frame(1120, Some(rect), node), (Some((rect, 1.0)), false));
        assert_eq!(frame(2000, None, node), (Some((rect, 1.0)), true));
        node.center += vec2(15.0, -10.0);
        let moved = rect.translate(vec2(15.0, -10.0));
        assert_eq!(frame(2060, None, node), (Some((moved, 0.5)), true));
        assert_eq!(frame(2060, Some(moved), node), (Some((moved, 0.5)), true));
        assert_eq!(frame(2180, Some(moved), node), (Some((moved, 1.0)), false));
        assert_eq!(frame(3000, None, node), (Some((moved, 1.0)), true));
        assert_eq!(frame(3120, None, node), (None, false));
    }
}
