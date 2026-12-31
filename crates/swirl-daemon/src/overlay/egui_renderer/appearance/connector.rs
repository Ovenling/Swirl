use egui::{Painter, Pos2, Rect, Stroke, Vec2};
use std::ops::Range;

pub(super) fn paint_connector(
    painter: &Painter,
    points: [Pos2; 2],
    stroke: Stroke,
    label_bounds: &[Rect],
) {
    let [start, end] = points;
    let direction = end - start;
    // Leave three points of space around the label, plus the stroke's feathered edge.
    let padding = 3.0 + stroke.width * 0.5 + 1.0;
    let mut gaps: Vec<_> = label_bounds
        .iter()
        .filter_map(|bounds| segment_overlap(start, direction, bounds.expand(padding)))
        .collect();
    if gaps.is_empty() {
        painter.line_segment(points, stroke);
        return;
    }

    gaps.sort_unstable_by(|a, b| a.start.total_cmp(&b.start));
    let mut visible_from = 0.0_f32;
    for gap in gaps {
        if visible_from < gap.start {
            painter.line_segment(
                [start.lerp(end, visible_from), start.lerp(end, gap.start)],
                stroke,
            );
        }
        visible_from = visible_from.max(gap.end);
    }
    if visible_from < 1.0 {
        painter.line_segment([start.lerp(end, visible_from), end], stroke);
    }
}

fn segment_overlap(start: Pos2, direction: Vec2, bounds: Rect) -> Option<Range<f32>> {
    // Intersect the segment's parameter range with the label's slab on each axis.
    let mut enter = 0.0_f32;
    let mut exit = 1.0_f32;
    for (position, delta, min, max) in [
        (start.x, direction.x, bounds.min.x, bounds.max.x),
        (start.y, direction.y, bounds.min.y, bounds.max.y),
    ] {
        if delta == 0.0 {
            if position < min || position > max {
                return None;
            }
            continue;
        }
        let near = (min - position) / delta;
        let far = (max - position) / delta;
        enter = enter.max(near.min(far));
        exit = exit.min(near.max(far));
        if enter >= exit {
            return None;
        }
    }
    Some(enter..exit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, Context, LayerId, RawInput, Shape, pos2};

    fn painted_segments(points: [Pos2; 2], labels: &[Rect]) -> Vec<[Pos2; 2]> {
        Context::default()
            .run(RawInput::default(), |ctx| {
                paint_connector(
                    &ctx.layer_painter(LayerId::background()),
                    points,
                    Stroke::new(2.0, Color32::WHITE),
                    labels,
                );
            })
            .shapes
            .into_iter()
            .filter_map(|shape| match shape.shape {
                Shape::LineSegment { points, .. } => Some(points),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn connector_breaks_at_each_label_and_merges_overlapping_gaps() {
        let labels = [
            Rect::from_min_max(pos2(80.0, 58.0), pos2(100.0, 70.0)),
            Rect::from_min_max(pos2(38.0, 58.0), pos2(52.0, 70.0)),
            Rect::from_min_max(pos2(16.0, 58.0), pos2(36.0, 70.0)),
        ];
        assert_eq!(
            painted_segments([pos2(0.0, 64.0), pos2(128.0, 64.0)], &labels),
            [
                [pos2(0.0, 64.0), pos2(11.0, 64.0)],
                [pos2(57.0, 64.0), pos2(75.0, 64.0)],
                [pos2(105.0, 64.0), pos2(128.0, 64.0)],
            ]
        );
    }

    #[test]
    fn connector_breaks_where_the_diagonal_crosses_the_label() {
        let labels = [Rect::from_min_max(pos2(48.0, 48.0), pos2(80.0, 80.0))];
        assert_eq!(
            painted_segments([pos2(128.0, 0.0), pos2(0.0, 128.0)], &labels),
            [
                [pos2(128.0, 0.0), pos2(85.0, 43.0)],
                [pos2(43.0, 85.0), pos2(0.0, 128.0)],
            ]
        );
    }

    #[test]
    fn connector_starts_at_the_label_edge_when_an_endpoint_is_inside() {
        let labels = [Rect::from_min_max(pos2(0.0, 16.0), pos2(16.0, 32.0))];
        assert_eq!(
            painted_segments([pos2(8.0, 16.0), pos2(8.0, 144.0)], &labels),
            [[pos2(8.0, 37.0), pos2(8.0, 144.0)]]
        );
        assert!(painted_segments([pos2(8.0, 16.0), pos2(8.0, 32.0)], &labels).is_empty());
    }

    #[test]
    fn connector_stays_whole_when_labels_miss_the_segment() {
        let labels = [
            Rect::from_min_max(pos2(48.0, 44.0), pos2(80.0, 54.0)),
            Rect::from_min_max(pos2(144.0, 60.0), pos2(160.0, 68.0)),
        ];
        let points = [pos2(0.0, 64.0), pos2(128.0, 64.0)];
        assert_eq!(painted_segments(points, &labels), [points]);
    }
}
