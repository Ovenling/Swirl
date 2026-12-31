//! Pure radial-sector hit testing.
//!
//! Angles follow screen coordinates: positive `y` points down, so increasing
//! angles and sector indices move clockwise. Sector zero is centered on the
//! positive `x` axis before [`GeometryConfig::rotation_radians`] is applied.

use std::f64::consts::TAU;
use std::fmt;

use crate::limits::MAX_CHILDREN_PER_RING;

/// A point in compositor-independent logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    #[must_use]
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Tuning parameters for radial-sector selection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GeometryConfig {
    /// Radius around the activation point that has no selection.
    pub dead_zone_px: f64,
    /// Clockwise rotation of sector zero, in radians.
    pub rotation_radians: f64,
    /// Extra angular distance needed to leave the previous sector.
    pub hysteresis_degrees: f64,
}

impl Default for GeometryConfig {
    fn default() -> Self {
        Self {
            dead_zone_px: 26.0,
            rotation_radians: 0.0,
            hysteresis_degrees: 5.0,
        }
    }
}

/// Identifies a point argument in a validation error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointKind {
    Origin,
    Pointer,
}

impl fmt::Display for PointKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Origin => formatter.write_str("origin"),
            Self::Pointer => formatter.write_str("pointer"),
        }
    }
}

/// Identifies a coordinate in a validation error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Axis {
    X,
    Y,
}

impl fmt::Display for Axis {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::X => formatter.write_str("x"),
            Self::Y => formatter.write_str("y"),
        }
    }
}

/// Identifies a geometry parameter in a validation error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeometryConfigField {
    DeadZonePx,
    RotationRadians,
    HysteresisDegrees,
}

impl fmt::Display for GeometryConfigField {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeadZonePx => formatter.write_str("dead_zone_px"),
            Self::RotationRadians => formatter.write_str("rotation_radians"),
            Self::HysteresisDegrees => formatter.write_str("hysteresis_degrees"),
        }
    }
}

/// Invalid input to [`select_sector`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GeometryError {
    ZeroChildren,
    TooManyChildren {
        child_count: usize,
        maximum: usize,
    },
    NonFinitePoint {
        point: PointKind,
        axis: Axis,
    },
    NonFiniteConfig {
        field: GeometryConfigField,
    },
    NegativeDeadZone {
        dead_zone_px: f64,
    },
    NegativeHysteresis {
        hysteresis_degrees: f64,
    },
    PreviousSelectionOutOfRange {
        previous_selection: usize,
        child_count: usize,
    },
    HysteresisTooLarge {
        hysteresis_degrees: f64,
        maximum_exclusive_degrees: f64,
    },
}

impl fmt::Display for GeometryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroChildren => formatter.write_str("a radial menu must have at least one child"),
            Self::TooManyChildren {
                child_count,
                maximum,
            } => write!(
                formatter,
                "child count {child_count} exceeds the supported maximum of {maximum}"
            ),
            Self::NonFinitePoint { point, axis } => {
                write!(formatter, "{point}.{axis} must be finite")
            }
            Self::NonFiniteConfig { field } => write!(formatter, "{field} must be finite"),
            Self::NegativeDeadZone { dead_zone_px } => {
                write!(
                    formatter,
                    "dead_zone_px must be non-negative, got {dead_zone_px}"
                )
            }
            Self::NegativeHysteresis { hysteresis_degrees } => write!(
                formatter,
                "hysteresis_degrees must be non-negative, got {hysteresis_degrees}"
            ),
            Self::PreviousSelectionOutOfRange {
                previous_selection,
                child_count,
            } => write!(
                formatter,
                "previous selection {previous_selection} is outside {child_count} children"
            ),
            Self::HysteresisTooLarge {
                hysteresis_degrees,
                maximum_exclusive_degrees,
            } => write!(
                formatter,
                "hysteresis_degrees ({hysteresis_degrees}) must be less than half a sector ({maximum_exclusive_degrees} degrees)"
            ),
        }
    }
}

impl std::error::Error for GeometryError {}

/// Selects the sector under `pointer`, retaining `previous_selection` within
/// the configured angular hysteresis margin.
///
/// The dead zone is half-open: distances strictly below `dead_zone_px` clear
/// selection, while a pointer exactly on its edge participates in hit testing.
/// A previous sector is retained at its extended boundary and changes only
/// after that boundary has been crossed.
///
/// # Errors
///
/// Returns [`GeometryError`] when there are no children, an input is not
/// finite, a distance or margin is negative, the previous selection is not a
/// child, or the hysteresis margin leaves no interior within a sector.
pub fn select_sector(
    origin: Point,
    pointer: Point,
    child_count: usize,
    previous_selection: Option<usize>,
    config: GeometryConfig,
) -> Result<Option<usize>, GeometryError> {
    let precise_child_count =
        validate_inputs(origin, pointer, child_count, previous_selection, config)?;

    let (delta_x, delta_y, radius) = displacement(origin, pointer);
    if radius < config.dead_zone_px {
        return Ok(None);
    }

    let sector_width = TAU / f64::from(precise_child_count);
    let rotation = config.rotation_radians.rem_euclid(TAU);
    let angle = (delta_y.atan2(delta_x) - rotation).rem_euclid(TAU);

    if let Some(previous) = previous_selection {
        let previous_center = precise_usize_as_f64(previous) * sector_width;
        let hysteresis = config.hysteresis_degrees.to_radians();
        let retention_half_width = sector_width / 2.0 + hysteresis;
        if at_or_below_boundary(
            angular_distance(angle, previous_center),
            retention_half_width,
        ) {
            return Ok(Some(previous));
        }
    }

    Ok(Some(nominal_sector(angle, sector_width, child_count)))
}

fn validate_inputs(
    origin: Point,
    pointer: Point,
    child_count: usize,
    previous_selection: Option<usize>,
    config: GeometryConfig,
) -> Result<u32, GeometryError> {
    if child_count == 0 {
        return Err(GeometryError::ZeroChildren);
    }
    if child_count > MAX_CHILDREN_PER_RING {
        return Err(GeometryError::TooManyChildren {
            child_count,
            maximum: MAX_CHILDREN_PER_RING,
        });
    }
    let precise_child_count =
        u32::try_from(child_count).expect("the shared child-count limit is representable as u32");

    validate_point(origin, PointKind::Origin)?;
    validate_point(pointer, PointKind::Pointer)?;
    validate_config(config)?;

    if let Some(previous) = previous_selection
        && previous >= child_count
    {
        return Err(GeometryError::PreviousSelectionOutOfRange {
            previous_selection: previous,
            child_count,
        });
    }

    let maximum_exclusive_degrees = 180.0 / f64::from(precise_child_count);
    if config.hysteresis_degrees >= maximum_exclusive_degrees {
        return Err(GeometryError::HysteresisTooLarge {
            hysteresis_degrees: config.hysteresis_degrees,
            maximum_exclusive_degrees,
        });
    }

    Ok(precise_child_count)
}

fn validate_point(point: Point, kind: PointKind) -> Result<(), GeometryError> {
    if !point.x.is_finite() {
        return Err(GeometryError::NonFinitePoint {
            point: kind,
            axis: Axis::X,
        });
    }
    if !point.y.is_finite() {
        return Err(GeometryError::NonFinitePoint {
            point: kind,
            axis: Axis::Y,
        });
    }
    Ok(())
}

fn validate_config(config: GeometryConfig) -> Result<(), GeometryError> {
    for (value, field) in [
        (config.dead_zone_px, GeometryConfigField::DeadZonePx),
        (
            config.rotation_radians,
            GeometryConfigField::RotationRadians,
        ),
        (
            config.hysteresis_degrees,
            GeometryConfigField::HysteresisDegrees,
        ),
    ] {
        if !value.is_finite() {
            return Err(GeometryError::NonFiniteConfig { field });
        }
    }
    if config.dead_zone_px < 0.0 {
        return Err(GeometryError::NegativeDeadZone {
            dead_zone_px: config.dead_zone_px,
        });
    }
    if config.hysteresis_degrees < 0.0 {
        return Err(GeometryError::NegativeHysteresis {
            hysteresis_degrees: config.hysteresis_degrees,
        });
    }
    Ok(())
}

fn displacement(origin: Point, pointer: Point) -> (f64, f64, f64) {
    let delta_x = pointer.x - origin.x;
    let delta_y = pointer.y - origin.y;

    if delta_x.is_finite() && delta_y.is_finite() {
        return (delta_x, delta_y, delta_x.hypot(delta_y));
    }

    // Subtraction can overflow even when both points are finite. Scaling both
    // points by the same positive value preserves direction; an overflowed
    // component also proves the true radius exceeds every finite dead zone.
    let scale = origin
        .x
        .abs()
        .max(origin.y.abs())
        .max(pointer.x.abs())
        .max(pointer.y.abs());
    let scaled_x = pointer.x / scale - origin.x / scale;
    let scaled_y = pointer.y / scale - origin.y / scale;
    (scaled_x, scaled_y, f64::INFINITY)
}

fn angular_distance(left: f64, right: f64) -> f64 {
    let difference = (left - right).rem_euclid(TAU);
    difference.min(TAU - difference)
}

fn at_or_below_boundary(value: f64, boundary: f64) -> bool {
    const ROUNDING_TOLERANCE: f64 = 8.0 * f64::EPSILON;

    value <= boundary || value - boundary <= ROUNDING_TOLERANCE * boundary.max(1.0)
}

fn precise_usize_as_f64(value: usize) -> f64 {
    let Ok(value) = u32::try_from(value) else {
        unreachable!("child and sector indices are validated as u32-representable")
    };
    f64::from(value)
}

fn nominal_sector(angle: f64, sector_width: f64, child_count: usize) -> usize {
    let centered_angle = (angle + sector_width / 2.0).rem_euclid(TAU);
    float_sector_index(centered_angle / sector_width) % child_count
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn float_sector_index(value: f64) -> usize {
    // `value` is finite, non-negative, floored by the cast, and less than the
    // validated u32 child-count bound.
    value as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    const ORIGIN: Point = Point::new(0.0, 0.0);

    fn config(dead_zone_px: f64, rotation_radians: f64, hysteresis_degrees: f64) -> GeometryConfig {
        GeometryConfig {
            dead_zone_px,
            rotation_radians,
            hysteresis_degrees,
        }
    }

    fn point_at(angle: f64, radius: f64) -> Point {
        Point::new(radius * angle.cos(), radius * angle.sin())
    }

    fn selected(
        pointer: Point,
        child_count: usize,
        previous: Option<usize>,
        tuning: GeometryConfig,
    ) -> Option<usize> {
        select_sector(ORIGIN, pointer, child_count, previous, tuning).unwrap()
    }

    #[test]
    fn four_way_cardinal_directions_advance_clockwise() {
        let cases = [
            (Point::new(10.0, 0.0), 0),
            (Point::new(0.0, 10.0), 1),
            (Point::new(-10.0, 0.0), 2),
            (Point::new(0.0, -10.0), 3),
        ];

        for (pointer, expected) in cases {
            assert_eq!(
                selected(pointer, 4, None, config(0.0, 0.0, 0.0)),
                Some(expected)
            );
        }
    }

    #[test]
    fn eight_way_compass_directions_advance_clockwise() {
        let cases = [
            (Point::new(1.0, 0.0), 0),
            (Point::new(1.0, 1.0), 1),
            (Point::new(0.0, 1.0), 2),
            (Point::new(-1.0, 1.0), 3),
            (Point::new(-1.0, 0.0), 4),
            (Point::new(-1.0, -1.0), 5),
            (Point::new(0.0, -1.0), 6),
            (Point::new(1.0, -1.0), 7),
        ];

        for (pointer, expected) in cases {
            assert_eq!(
                selected(pointer, 8, None, config(0.0, 0.0, 0.0)),
                Some(expected)
            );
        }
    }

    #[test]
    fn rotation_moves_sector_zero_clockwise_and_wraps() {
        let quarter_turn = config(0.0, PI / 2.0, 0.0);
        assert_eq!(
            selected(Point::new(0.0, 1.0), 4, None, quarter_turn),
            Some(0)
        );
        assert_eq!(
            selected(Point::new(-1.0, 0.0), 4, None, quarter_turn),
            Some(1)
        );

        let equivalent_large_rotation = config(0.0, 9.0 * TAU + PI / 2.0, 0.0);
        assert_eq!(
            selected(Point::new(0.0, 1.0), 4, None, equivalent_large_rotation),
            Some(0)
        );
    }

    #[test]
    fn dead_zone_is_half_open_and_clears_previous_selection() {
        let tuning = config(10.0, 0.0, 5.0);
        assert_eq!(selected(Point::new(9.999, 0.0), 4, Some(2), tuning), None);
        assert_eq!(selected(Point::new(10.0, 0.0), 4, None, tuning), Some(0));
    }

    #[test]
    fn hysteresis_retains_until_clockwise_margin_is_crossed() {
        let tuning = config(0.0, 0.0, 5.0);
        let threshold = 50.0_f64.to_radians();

        assert_eq!(
            selected(point_at(45.0_f64.to_radians(), 1.0), 4, Some(0), tuning),
            Some(0)
        );
        assert_eq!(
            selected(point_at(threshold, 1.0), 4, Some(0), tuning),
            Some(0)
        );
        assert_eq!(
            selected(point_at(threshold + 1.0e-10, 1.0), 4, Some(0), tuning),
            Some(1)
        );
    }

    #[test]
    fn hysteresis_retains_until_counterclockwise_margin_is_crossed() {
        let tuning = config(0.0, 0.0, 5.0);
        let threshold = -50.0_f64.to_radians();

        assert_eq!(
            selected(point_at(threshold, 1.0), 4, Some(0), tuning),
            Some(0)
        );
        assert_eq!(
            selected(point_at(threshold - 1.0e-10, 1.0), 4, Some(0), tuning),
            Some(3)
        );
    }

    #[test]
    fn hysteresis_handles_previous_sector_across_angle_wrap() {
        let tuning = config(0.0, 0.0, 5.0);

        assert_eq!(
            selected(point_at(342.0_f64.to_radians(), 1.0), 8, Some(7), tuning),
            Some(7)
        );
        assert_eq!(
            selected(point_at(343.0_f64.to_radians(), 1.0), 8, Some(7), tuning),
            Some(0)
        );
        assert_eq!(
            selected(point_at(-2.0_f64.to_radians(), 1.0), 8, Some(0), tuning),
            Some(0)
        );
        assert_eq!(
            selected(point_at(-28.0_f64.to_radians(), 1.0), 8, Some(0), tuning),
            Some(7)
        );

        // Sector four straddles atan2's positive/negative 180-degree branch
        // cut; neither crossing direction may lose the previous selection.
        assert_eq!(
            selected(point_at(153.0_f64.to_radians(), 1.0), 8, Some(4), tuning),
            Some(4)
        );
        assert_eq!(
            selected(point_at(152.0_f64.to_radians(), 1.0), 8, Some(4), tuning),
            Some(3)
        );
        assert_eq!(
            selected(point_at(-153.0_f64.to_radians(), 1.0), 8, Some(4), tuning),
            Some(4)
        );
        assert_eq!(
            selected(point_at(-152.0_f64.to_radians(), 1.0), 8, Some(4), tuning),
            Some(5)
        );
    }

    #[test]
    fn zero_hysteresis_retains_previous_at_nominal_boundary() {
        let tuning = config(0.0, 0.0, 0.0);
        let boundary = PI / 4.0;

        assert_eq!(selected(point_at(boundary, 1.0), 4, None, tuning), Some(1));
        assert_eq!(
            selected(point_at(boundary, 1.0), 4, Some(0), tuning),
            Some(0)
        );
        assert_eq!(
            selected(point_at(boundary + 1.0e-10, 1.0), 4, Some(0), tuning),
            Some(1)
        );
    }

    #[test]
    fn direct_motion_can_skip_multiple_sectors() {
        let tuning = config(0.0, 0.0, 5.0);
        assert_eq!(selected(Point::new(-1.0, 0.0), 8, Some(0), tuning), Some(4));
    }

    #[test]
    fn sector_centers_are_selected_for_many_child_counts_and_rotations() {
        let rotations = [0.0, 0.123, -PI / 3.0, 19.0 * TAU + 0.7];

        for child_count in 1..=MAX_CHILDREN_PER_RING {
            let width = TAU / precise_usize_as_f64(child_count);
            for rotation in rotations {
                for expected in 0..child_count {
                    let angle = rotation + precise_usize_as_f64(expected) * width;
                    assert_eq!(
                        selected(
                            point_at(angle, 100.0),
                            child_count,
                            None,
                            config(0.0, rotation, 0.0)
                        ),
                        Some(expected),
                        "child_count={child_count}, rotation={rotation}, expected={expected}"
                    );
                }
            }
        }
    }

    #[test]
    fn every_sector_obeys_both_hysteresis_boundaries() {
        for child_count in 2..=32 {
            let width = TAU / precise_usize_as_f64(child_count);
            let margin = (width / 4.0).to_degrees();
            let tuning = config(0.0, 0.37, margin);
            let epsilon = width * 1.0e-7;

            for previous in 0..child_count {
                let center = tuning.rotation_radians + precise_usize_as_f64(previous) * width;
                let threshold = width / 2.0 + margin.to_radians();
                for direction in [-1.0, 1.0] {
                    assert_eq!(
                        selected(
                            point_at(center + direction * (threshold - epsilon), 2.0),
                            child_count,
                            Some(previous),
                            tuning
                        ),
                        Some(previous)
                    );
                    assert_ne!(
                        selected(
                            point_at(center + direction * (threshold + epsilon), 2.0),
                            child_count,
                            Some(previous),
                            tuning
                        ),
                        Some(previous)
                    );
                }
            }
        }
    }

    #[test]
    fn huge_finite_coordinates_preserve_direction_even_when_delta_overflows() {
        let maximum = f64::MAX;
        assert_eq!(
            select_sector(
                Point::new(-maximum, -maximum),
                Point::new(maximum, maximum),
                8,
                None,
                config(maximum, 0.0, 0.0)
            ),
            Ok(Some(1))
        );
        assert_eq!(
            select_sector(
                Point::new(maximum, maximum),
                Point::new(-maximum, -maximum),
                8,
                None,
                config(maximum, 0.0, 0.0)
            ),
            Ok(Some(5))
        );
    }

    #[test]
    fn zero_children_is_rejected() {
        assert_eq!(
            select_sector(ORIGIN, ORIGIN, 0, None, GeometryConfig::default()),
            Err(GeometryError::ZeroChildren)
        );
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn child_count_must_stay_within_the_shared_ring_limit() {
        assert_eq!(
            select_sector(
                ORIGIN,
                Point::new(1.0, 0.0),
                usize::MAX,
                None,
                config(0.0, 0.0, 0.0)
            ),
            Err(GeometryError::TooManyChildren {
                child_count: usize::MAX,
                maximum: MAX_CHILDREN_PER_RING,
            })
        );
    }

    #[test]
    fn every_non_finite_point_component_is_rejected() {
        let non_finite = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY];

        for value in non_finite {
            for (origin, pointer, point, axis) in [
                (Point::new(value, 0.0), ORIGIN, PointKind::Origin, Axis::X),
                (Point::new(0.0, value), ORIGIN, PointKind::Origin, Axis::Y),
                (ORIGIN, Point::new(value, 0.0), PointKind::Pointer, Axis::X),
                (ORIGIN, Point::new(0.0, value), PointKind::Pointer, Axis::Y),
            ] {
                assert_eq!(
                    select_sector(origin, pointer, 4, None, config(0.0, 0.0, 0.0)),
                    Err(GeometryError::NonFinitePoint { point, axis })
                );
            }
        }
    }

    #[test]
    fn every_non_finite_config_value_is_rejected() {
        let non_finite = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY];

        for value in non_finite {
            for (tuning, field) in [
                (config(value, 0.0, 0.0), GeometryConfigField::DeadZonePx),
                (
                    config(0.0, value, 0.0),
                    GeometryConfigField::RotationRadians,
                ),
                (
                    config(0.0, 0.0, value),
                    GeometryConfigField::HysteresisDegrees,
                ),
            ] {
                assert_eq!(
                    select_sector(ORIGIN, Point::new(1.0, 0.0), 4, None, tuning),
                    Err(GeometryError::NonFiniteConfig { field })
                );
            }
        }
    }

    #[test]
    fn negative_distances_and_margins_are_rejected() {
        assert_eq!(
            select_sector(
                ORIGIN,
                Point::new(1.0, 0.0),
                4,
                None,
                config(-1.0, 0.0, 0.0)
            ),
            Err(GeometryError::NegativeDeadZone { dead_zone_px: -1.0 })
        );
        assert_eq!(
            select_sector(
                ORIGIN,
                Point::new(1.0, 0.0),
                4,
                None,
                config(0.0, 0.0, -1.0)
            ),
            Err(GeometryError::NegativeHysteresis {
                hysteresis_degrees: -1.0
            })
        );
    }

    #[test]
    fn previous_selection_must_name_a_child_even_inside_dead_zone() {
        assert_eq!(
            select_sector(ORIGIN, ORIGIN, 4, Some(4), config(10.0, 0.0, 0.0)),
            Err(GeometryError::PreviousSelectionOutOfRange {
                previous_selection: 4,
                child_count: 4
            })
        );
    }

    #[test]
    fn hysteresis_must_leave_a_sector_interior() {
        assert!(matches!(
            select_sector(
                ORIGIN,
                Point::new(1.0, 0.0),
                8,
                None,
                config(0.0, 0.0, 22.5)
            ),
            Err(GeometryError::HysteresisTooLarge { .. })
        ));
        assert!(matches!(
            select_sector(
                ORIGIN,
                Point::new(1.0, 0.0),
                8,
                None,
                config(0.0, 0.0, 22.499)
            ),
            Ok(Some(0))
        ));
    }
}
