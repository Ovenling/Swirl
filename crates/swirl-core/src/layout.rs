//! Shared placement and hit testing for rings with optional fixed item angles.

use crate::geometry::{GeometryConfig, GeometryError, Point, select_sector};
use crate::menu::MenuItem;
use crate::navigation::marking_angle;
use std::f64::consts::{PI, TAU};

/// Angular placement shared by rendering, pointer selection, and navigation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ItemLayout {
    /// Honor fixed angles and place automatic items in the remaining gaps.
    #[default]
    Directional,
    /// Use equal cells, fitting fixed angles without changing their saved values.
    Equal,
}

impl ItemLayout {
    /// Resolves positions in item order. Equal cells retain the requested
    /// clockwise order and minimize squared angular error for fixed items.
    #[must_use]
    pub fn angles(
        self,
        items: &[MenuItem],
        origin: Point,
        parent: Option<Point>,
        rotation: f64,
    ) -> Vec<f64> {
        let requested = item_angles(items, origin, parent, rotation);
        if self == Self::Directional || items.iter().all(|item| item.angle().is_none()) {
            return requested;
        }
        equal_angles(items, &requested, origin, parent)
    }
}

#[allow(clippy::cast_precision_loss)]
fn equal_angles(
    items: &[MenuItem],
    requested: &[f64],
    origin: Point,
    parent: Option<Point>,
) -> Vec<f64> {
    let count = items.len();
    let parent_angle = parent.map(|p| (p.y - origin.y).atan2(p.x - origin.x));
    let reference = parent_angle.unwrap_or(0.0);
    let mut order: Vec<_> = (0..count).collect();
    order.sort_by(|a, b| {
        (requested[*a] - reference)
            .rem_euclid(TAU)
            .total_cmp(&(requested[*b] - reference).rem_euclid(TAU))
    });
    let step = TAU / (count + usize::from(parent.is_some())) as f64;
    let mut result = vec![0.0; count];
    if let Some(parent_angle) = parent_angle {
        // The back direction is a fixed cell. Try each cyclic assignment of
        // children to the remaining cells, keeping their clockwise order.
        let mut best = f64::INFINITY;
        for shift in 0..count {
            let error = (0..count)
                .filter(|slot| items[order[(slot + shift) % count]].angle().is_some())
                .map(|slot| {
                    let index = order[(slot + shift) % count];
                    delta(parent_angle + step * (slot + 1) as f64, requested[index]).powi(2)
                })
                .sum::<f64>();
            if error < best - 1e-12 {
                best = error;
                for slot in 0..count {
                    result[order[(slot + shift) % count]] =
                        (parent_angle + step * (slot + 1) as f64).rem_euclid(TAU);
                }
            }
        }
    } else {
        let offsets: Vec<_> = order
            .iter()
            .enumerate()
            .filter(|(_, index)| items[**index].angle().is_some())
            .map(|(slot, index)| (requested[*index] - step * slot as f64).rem_euclid(TAU))
            .collect();
        let phase = closest_phase(&offsets);
        for (slot, index) in order.into_iter().enumerate() {
            result[index] = (phase + step * slot as f64).rem_euclid(TAU);
        }
    }
    result
}

#[allow(clippy::cast_precision_loss)]
fn closest_phase(offsets: &[f64]) -> f64 {
    let mut best = (f64::INFINITY, 0.0);
    // Each possible unwrap has an arithmetic-mean optimum. Compare them using
    // circular distance so requests on opposite sides of 0 degrees stay close.
    for cut in offsets {
        let phase = offsets
            .iter()
            .map(|offset| cut + (offset - cut).rem_euclid(TAU))
            .sum::<f64>()
            / offsets.len() as f64;
        let error = offsets
            .iter()
            .map(|offset| delta(phase, *offset).powi(2))
            .sum();
        if error < best.0 - 1e-12 {
            best = (error, phase.rem_euclid(TAU));
        }
    }
    best.1
}

/// Resolves item angles in array order. Explicit angles are absolute screen
/// directions. Automatic items evenly subdivide the available gaps, including
/// a reserved direction toward the parent. All-automatic rings retain the
/// original layout.
#[must_use]
#[allow(clippy::cast_precision_loss, clippy::missing_panics_doc)]
pub fn item_angles(
    items: &[MenuItem],
    origin: Point,
    parent: Option<Point>,
    rotation: f64,
) -> Vec<f64> {
    if items.iter().all(|item| item.angle().is_none()) {
        return (0..items.len())
            .map(|index| {
                marking_angle(origin, parent, index, items.len())
                    + if parent.is_none() { rotation } else { 0.0 }
            })
            .collect();
    }
    let mut anchors: Vec<f64> = items
        .iter()
        .filter_map(MenuItem::angle)
        .map(|angle| angle.degrees().to_radians())
        .collect();
    if let Some(parent) = parent {
        anchors.push(
            (parent.y - origin.y)
                .atan2(parent.x - origin.x)
                .rem_euclid(TAU),
        );
    }
    anchors.sort_by(f64::total_cmp);
    anchors.dedup_by(|a, b| (*a - *b).abs() < 1e-12);
    let gaps: Vec<f64> = (0..anchors.len())
        .map(|i| {
            if anchors.len() == 1 {
                TAU
            } else {
                (anchors[(i + 1) % anchors.len()] - anchors[i]).rem_euclid(TAU)
            }
        })
        .collect();
    let mut counts = vec![0usize; anchors.len()];
    for _ in items.iter().filter(|item| item.angle().is_none()) {
        let mut best = 0;
        for i in 1..gaps.len() {
            if gaps[i] / (counts[i] + 1) as f64 > gaps[best] / (counts[best] + 1) as f64 {
                best = i;
            }
        }
        counts[best] += 1;
    }
    let mut automatic = Vec::new();
    for (i, count) in counts.iter().copied().enumerate() {
        for slot in 1..=count {
            automatic
                .push((anchors[i] + gaps[i] * slot as f64 / (count + 1) as f64).rem_euclid(TAU));
        }
    }
    automatic.sort_by(f64::total_cmp);
    let mut automatic = automatic.into_iter();
    items
        .iter()
        .map(|item| {
            item.angle().map_or_else(
                || automatic.next().expect("one position per automatic item"),
                |angle| angle.degrees().to_radians(),
            )
        })
        .collect()
}

fn delta(a: f64, b: f64) -> f64 {
    (a - b + PI).rem_euclid(TAU) - PI
}

/// Selects the nearest angular center, with midpoint boundaries and hysteresis.
/// The parent direction is neutral; a fixed item at that exact angle takes
/// precedence. Physical back-node hit testing remains the navigator's job.
///
/// # Errors
/// Returns the same input validation errors as [`select_sector`].
pub fn select_item(
    items: &[MenuItem],
    origin: Point,
    parent: Option<Point>,
    pointer: Point,
    previous: Option<usize>,
    geometry: GeometryConfig,
) -> Result<Option<usize>, GeometryError> {
    ItemLayout::Directional.select_item(items, origin, parent, pointer, previous, geometry)
}

impl ItemLayout {
    /// Selects using this layout's visible angular centers and midpoint boundaries.
    ///
    /// # Errors
    /// Returns the same input validation errors as [`select_sector`].
    #[allow(clippy::too_many_arguments)]
    pub fn select_item(
        self,
        items: &[MenuItem],
        origin: Point,
        parent: Option<Point>,
        pointer: Point,
        previous: Option<usize>,
        geometry: GeometryConfig,
    ) -> Result<Option<usize>, GeometryError> {
        select_sector(origin, pointer, items.len(), previous, geometry)?;
        if (pointer.x - origin.x).hypot(pointer.y - origin.y) < geometry.dead_zone_px {
            return Ok(None);
        }
        let angles = self.angles(items, origin, parent, geometry.rotation_radians);
        let direction = (pointer.y - origin.y).atan2(pointer.x - origin.x);
        // Equal sectors never exceed a semicircle. The unused half of a
        // one-item root stays neutral, even if the item was already selected.
        if self == Self::Equal
            && parent.is_none()
            && angles.len() == 1
            && delta(direction, angles[0]).abs() > PI / 2.0
        {
            return Ok(None);
        }
        let mut centers: Vec<(Option<usize>, f64)> = angles
            .iter()
            .copied()
            .enumerate()
            .map(|(i, a)| (Some(i), a))
            .collect();
        if let Some(parent) = parent {
            let angle = (parent.y - origin.y).atan2(parent.x - origin.x);
            if !angles.iter().any(|a| delta(*a, angle).abs() < 1e-12) {
                centers.push((None, angle));
            }
        }
        let nearest = centers.iter().min_by(|a, b| {
            delta(direction, a.1)
                .abs()
                .total_cmp(&delta(direction, b.1).abs())
        });
        if let Some(index) = previous.filter(|index| *index < angles.len()) {
            let angle = angles[index];
            let clockwise = centers
                .iter()
                .filter(|c| c.0 != Some(index))
                .map(|c| (c.1 - angle).rem_euclid(TAU))
                .fold(TAU, f64::min);
            let counter = centers
                .iter()
                .filter(|c| c.0 != Some(index))
                .map(|c| (angle - c.1).rem_euclid(TAU))
                .fold(TAU, f64::min);
            let offset = delta(direction, angle);
            let margin = geometry.hysteresis_degrees.to_radians();
            if offset <= clockwise / 2.0 + margin.min(clockwise / 4.0)
                && offset >= -counter / 2.0 - margin.min(counter / 4.0)
            {
                return Ok(Some(index));
            }
        }
        Ok(nearest.and_then(|center| center.0))
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;
    use crate::menu::{Action, ItemAngle};
    fn item(angle: Option<f64>) -> MenuItem {
        MenuItem::leaf("a", "A", Action::exec(["true"]))
            .with_angle(angle.map(|a| ItemAngle::new(a).unwrap()))
    }
    #[test]
    fn fixed_and_automatic_items_share_gaps() {
        let items = [item(Some(0.0)), item(None), item(Some(180.0)), item(None)];
        let angles = item_angles(&items, Point::new(0.0, 0.0), None, 0.0);
        assert_eq!(angles, vec![0.0, PI / 2.0, PI, PI * 1.5]);
    }
    #[test]
    fn nested_fractional_angles_are_absolute_and_selectable() {
        let origin = Point::new(300.0, 300.0);
        let parent = Some(Point::new(100.0, 300.0));
        let items = [item(None), item(Some(359.5)), item(None), item(Some(85.25))];
        let angles = item_angles(&items, origin, parent, 0.7);
        assert_eq!(angles[1], 359.5_f64.to_radians());
        assert_eq!(angles[3], 85.25_f64.to_radians());
        for (index, angle) in angles.iter().enumerate() {
            let pointer = Point::new(
                origin.x + angle.cos() * 100.0,
                origin.y + angle.sin() * 100.0,
            );
            assert_eq!(
                select_item(
                    &items,
                    origin,
                    parent,
                    pointer,
                    None,
                    GeometryConfig::default()
                )
                .unwrap(),
                Some(index)
            );
        }
        assert_eq!(
            select_item(
                &items,
                origin,
                parent,
                Point::new(200.0, 300.0),
                None,
                GeometryConfig::default()
            )
            .unwrap(),
            None
        );
    }
    #[test]
    fn automatic_layout_is_unchanged() {
        let items = [item(None), item(None), item(None)];
        let origin = Point::new(0.0, 0.0);
        for parent in [None, Some(Point::new(-100.0, 0.0))] {
            for (i, angle) in item_angles(&items, origin, parent, 0.0).iter().enumerate() {
                assert_eq!(*angle, marking_angle(origin, parent, i, items.len()));
            }
        }
    }
    #[test]
    fn invalid_angles_are_rejected() {
        for angle in [f64::NAN, f64::INFINITY, -1.0, 360.0] {
            assert!(ItemAngle::new(angle).is_none());
        }
        assert_eq!(ItemAngle::new(-0.0), ItemAngle::new(0.0));
    }

    #[test]
    fn equal_cells_fit_custom_angles_and_preserve_the_original_requests() {
        let origin = Point::new(0.0, 0.0);
        let items = [item(Some(0.0)), item(Some(100.0)), item(Some(230.0))];
        let fitted = ItemLayout::Equal.angles(&items, origin, None, 0.0);
        for (actual, expected) in fitted.iter().zip([350.0_f64, 110.0, 230.0]) {
            assert!(delta(*actual, expected.to_radians()).abs() < 1e-10);
        }
        assert_eq!(
            item_angles(&items, origin, None, 0.0),
            vec![0.0, 100.0_f64.to_radians(), 230.0_f64.to_radians()]
        );
        let unordered = [
            item(Some(270.0)),
            item(Some(0.0)),
            item(Some(180.0)),
            item(Some(90.0)),
        ];
        let fitted = ItemLayout::Equal.angles(&unordered, origin, None, 0.0);
        for (actual, expected) in fitted.iter().zip([270.0_f64, 0.0, 180.0, 90.0]) {
            assert!(delta(*actual, expected.to_radians()).abs() < 1e-10);
        }
        // A single anchor can always be exact, including across the 0-degree seam.
        let mixed = [
            item(None),
            item(Some(359.5)),
            item(None),
            item(None),
            item(None),
        ];
        let fitted = ItemLayout::Equal.angles(&mixed, origin, None, 0.0);
        assert!(delta(fitted[1], 359.5_f64.to_radians()).abs() < 1e-10);
    }

    #[test]
    #[allow(clippy::cast_precision_loss)] // At most 33 cells, including the parent.
    fn equal_cells_cover_the_circle_and_selection_matches_every_visible_sector() {
        let origin = Point::new(500.0, 500.0);
        for count in 1..=32 {
            let items: Vec<_> = (0..count)
                .map(|i| item((i % 3 != 0).then_some(350.0 + i as f64 / 10.0)))
                .collect();
            for parent in [None, Some(Point::new(300.0, 500.0))] {
                let angles = ItemLayout::Equal.angles(&items, origin, parent, 0.7);
                let step = TAU / (count + usize::from(parent.is_some())) as f64;
                let mut sorted = angles.clone();
                sorted.extend(parent.map(|_| PI));
                sorted.sort_by(f64::total_cmp);
                for i in 0..sorted.len() {
                    let gap = if sorted.len() == 1 {
                        TAU
                    } else {
                        (sorted[(i + 1) % sorted.len()] - sorted[i]).rem_euclid(TAU)
                    };
                    assert!((gap - step).abs() < 1e-10);
                }
                for (index, angle) in angles.iter().enumerate() {
                    for offset in [-0.45, 0.0, 0.45] {
                        let direction = angle + offset * step.min(PI);
                        let pointer = Point::new(
                            origin.x + direction.cos() * 200.0,
                            origin.y + direction.sin() * 200.0,
                        );
                        assert_eq!(
                            ItemLayout::Equal
                                .select_item(
                                    &items,
                                    origin,
                                    parent,
                                    pointer,
                                    None,
                                    GeometryConfig {
                                        rotation_radians: 0.7,
                                        ..GeometryConfig::default()
                                    }
                                )
                                .unwrap(),
                            Some(index)
                        );
                    }
                }
                if let Some(parent) = parent {
                    assert_eq!(
                        ItemLayout::Equal
                            .select_item(
                                &items,
                                origin,
                                Some(parent),
                                parent,
                                None,
                                GeometryConfig::default()
                            )
                            .unwrap(),
                        None
                    );
                }
            }
        }
    }

    #[test]
    fn equal_nested_cells_keep_the_back_direction_and_choose_the_nearest_assignment() {
        let origin = Point::new(500.0, 500.0);
        let parent = Some(Point::new(300.0, 500.0));
        // 179 degrees must fit the 90-degree cell, not force a 91-degree move to 270.
        let items = [item(Some(179.0)), item(None), item(None)];
        let fitted = ItemLayout::Equal.angles(&items, origin, parent, 0.0);
        assert!(delta(fitted[0], PI / 2.0).abs() < 1e-10);
        let empty = ItemLayout::Equal.angles(&[], origin, parent, 0.0);
        assert!(empty.is_empty());
    }

    #[test]
    fn single_equal_item_leaves_the_opposite_half_neutral() {
        use crate::{menu::Menu, navigation::Navigation};
        let origin = Point::new(500.0, 500.0);
        for requested in [None, Some(270.0)] {
            let mut menu = Menu::new("main", vec![item(requested)]);
            menu.layout = ItemLayout::Equal;
            let angle = menu.layout.angles(&menu.items, origin, None, 0.0)[0];
            for held in [false, true] {
                let mut navigation = Navigation::new(origin);
                navigation.set_gesture_enabled(held);
                for offset in [0.0_f64, 89.9, 90.1, 0.0, -89.9, -90.1, 180.0] {
                    let direction = angle + offset.to_radians();
                    let pointer = Point::new(
                        origin.x + direction.cos() * 200.0,
                        origin.y + direction.sin() * 200.0,
                    );
                    let update = navigation
                        .update_at(
                            &menu,
                            pointer,
                            GeometryConfig::default(),
                            86.0,
                            std::time::Duration::ZERO,
                        )
                        .unwrap();
                    assert_eq!(update.selected_index, (offset.abs() <= 90.0).then_some(0));
                }
            }
        }
    }

    #[test]
    fn equal_layout_keyboard_descent_uses_the_fitted_branch_direction() {
        use crate::{menu::Menu, navigation::Navigation};
        let mut menu = Menu::new(
            "main",
            vec![
                MenuItem::branch(
                    "folder",
                    "Folder",
                    vec![MenuItem::leaf("child", "Child", Action::exec(["true"]))],
                )
                .with_angle(ItemAngle::new(0.0)),
                MenuItem::leaf("b", "B", Action::exec(["true"])).with_angle(ItemAngle::new(100.0)),
                MenuItem::leaf("c", "C", Action::exec(["true"])).with_angle(ItemAngle::new(230.0)),
            ],
        );
        menu.layout = ItemLayout::Equal;
        let origin = Point::new(500.0, 500.0);
        let mut navigation = Navigation::new(origin);
        navigation.select_index(&menu, 0).unwrap();
        navigation.activate_selected(&menu).unwrap();
        let moved = navigation.origin();
        let direction = (moved.y - origin.y).atan2(moved.x - origin.x);
        assert!(delta(direction, 350.0_f64.to_radians()).abs() < 1e-10);
        assert_eq!(navigation.current_ring(&menu).unwrap()[0].id(), "child");
    }
}
