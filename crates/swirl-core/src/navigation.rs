//! Pure navigation through a tree of radial menu rings.
//!
//! Marking navigation opens branches on slowdowns, pauses, or turns, and
//! retains parent centers for backtracking. All pointer updates carry a timestamp.

use std::error::Error;
use std::fmt;

use crate::geometry::{GeometryConfig, GeometryError, Point, select_sector};
use crate::menu::{Menu, MenuItem};

/// The visible state produced by one pointer update.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NavigationUpdate {
    /// Selected child index in the current ring after the update.
    ///
    /// A level change resets selection, so this is `None` after descending or
    /// ascending.
    pub selected_index: Option<usize>,
    /// The logical state transition caused by the update.
    pub transition: NavigationTransition,
}

/// A logical change produced by a pointer update.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NavigationTransition {
    /// Neither the selected sector nor the current ring changed.
    Unchanged,
    /// The selected sector changed without changing rings.
    SelectionChanged,
    /// The selected branch opened.
    Descended {
        /// Stable ID of the branch that was opened.
        branch_id: String,
    },
    /// Navigation returned to the parent ring.
    Ascended {
        /// Stable ID of the branch that was closed.
        branch_id: String,
    },
}

/// Invalid input or state supplied to [`Navigation::update_at`].
#[derive(Clone, Debug, PartialEq)]
pub enum NavigationError {
    /// The submenu threshold is not finite.
    NonFiniteSubmenuRadius {
        /// Invalid threshold value.
        submenu_radius_px: f64,
    },
    /// The submenu threshold is negative.
    NegativeSubmenuRadius {
        /// Invalid threshold value.
        submenu_radius_px: f64,
    },
    /// The submenu threshold does not lie outside the dead/back zone.
    SubmenuRadiusNotBeyondDeadZone {
        /// Configured submenu threshold.
        submenu_radius_px: f64,
        /// Configured dead/back-zone radius.
        dead_zone_px: f64,
    },
    /// The stored branch path cannot be resolved in the supplied menu.
    InvalidPath {
        /// Stable branch IDs that failed to resolve.
        path: Vec<String>,
    },
    /// Sector hit testing rejected an input.
    Geometry(GeometryError),
}

impl fmt::Display for NavigationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonFiniteSubmenuRadius { submenu_radius_px } => write!(
                formatter,
                "submenu_radius_px must be finite, got {submenu_radius_px}"
            ),
            Self::NegativeSubmenuRadius { submenu_radius_px } => write!(
                formatter,
                "submenu_radius_px must be non-negative, got {submenu_radius_px}"
            ),
            Self::SubmenuRadiusNotBeyondDeadZone {
                submenu_radius_px,
                dead_zone_px,
            } => write!(
                formatter,
                "submenu_radius_px ({submenu_radius_px}) must be greater than dead_zone_px ({dead_zone_px})"
            ),
            Self::InvalidPath { path } => {
                write!(formatter, "branch path does not resolve in menu: {path:?}")
            }
            Self::Geometry(error) => write!(formatter, "sector hit testing failed: {error}"),
        }
    }
}

impl Error for NavigationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Geometry(error) => Some(error),
            Self::NonFiniteSubmenuRadius { .. }
            | Self::NegativeSubmenuRadius { .. }
            | Self::SubmenuRadiusNotBeyondDeadZone { .. }
            | Self::InvalidPath { .. } => None,
        }
    }
}

impl From<GeometryError> for NavigationError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

/// Angle of a child node, reserving a gap toward the parent in nested rings.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn marking_angle(origin: Point, parent: Option<Point>, index: usize, count: usize) -> f64 {
    parent.map_or(
        std::f64::consts::TAU * index as f64 / count.max(1) as f64,
        |parent| {
            (parent.y - origin.y).atan2(parent.x - origin.x)
                + std::f64::consts::TAU * (index + 1) as f64 / (count + 1) as f64
        },
    )
}

/// Nominal child distance, expanded for dense rings so enlarged circles fit.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn marking_ring_radius(count: usize, nested: bool) -> f64 {
    ((count + usize::from(nested)) as f64 * 12.0).max(132.0)
}

/// Short time windows make slowdown detection independent of pointer report rate.
#[derive(Clone, Debug, Default, PartialEq)]
struct MotionSpeed {
    sample: Option<(Point, std::time::Duration)>,
    peak: f64,
}

impl MotionSpeed {
    fn slowed(&mut self, point: Point, now: std::time::Duration) -> bool {
        let Some((previous, since)) = self.sample else {
            self.sample = Some((point, now));
            return false;
        };
        let Some(elapsed) = now.checked_sub(since) else {
            return false;
        };
        if elapsed < std::time::Duration::from_millis(12) {
            return false;
        }
        self.sample = Some((point, now));
        // Long gaps are pauses or stalled delivery, not useful speed samples.
        if elapsed > std::time::Duration::from_millis(80) {
            self.peak = 0.0;
            return false;
        }
        let speed = distance(previous, point) / elapsed.as_secs_f64();
        // Allow a pixel of coordinate quantization before declaring a slowdown.
        let slowed = self.peak >= 80.0 && speed + 1.0 / elapsed.as_secs_f64() <= self.peak * 0.55;
        // Forget old peaks so one fast movement cannot arm the whole gesture.
        self.peak = speed.max(self.peak * (-elapsed.as_secs_f64() / 0.12).exp());
        slowed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoverState {
    Off,
    Tracking,
    Selected,
}

/// Stateful, deterministic navigation for one held-menu gesture.
#[derive(Clone, Debug, PartialEq)]
pub struct Navigation {
    origin: Point,
    path: Vec<String>,
    selected_index: Option<usize>,
    gesture_enabled: bool,
    anchor: Option<Point>,
    awaiting_center: bool,
    hover: HoverState,
    rotation: f64,
    bounds: Option<Point>,
    extent: f64,
    parents: Vec<Point>,
    stroke: Option<(Point, std::time::Duration, Point)>,
    last_pointer: Option<Point>,
    speed: MotionSpeed,
    pause_motion: Option<(Point, std::time::Duration)>,
}

impl Navigation {
    /// Starts pointer-centered marking navigation at `origin`.
    #[must_use]
    pub const fn new(origin: Point) -> Self {
        Self {
            origin,
            path: Vec::new(),
            selected_index: None,
            gesture_enabled: true,
            anchor: None,
            awaiting_center: false,
            hover: HoverState::Off,
            rotation: 0.0,
            bounds: None,
            extent: 202.0,
            parents: Vec::new(),
            stroke: None,
            last_pointer: None,
            pause_motion: None,
            speed: MotionSpeed {
                sample: None,
                peak: 0.0,
            },
        }
    }

    /// Sets the root ring rotation for keyboard-driven folder placement.
    pub fn set_rotation(&mut self, radians: f64) {
        if radians.is_finite() {
            self.rotation = radians;
        }
    }

    /// Whether a shortcut or mouse button currently enables dragging.
    #[must_use]
    pub fn gesture_enabled(&self) -> bool {
        self.gesture_enabled
    }

    /// Fits the current ring, including enlarged nodes, inside the output.
    pub fn fit_menu(&mut self, menu: &Menu) {
        if let Some(ring) = self.current_ring(menu) {
            self.extent =
                (marking_ring_radius(ring.len(), !self.path.is_empty()) * 1.15 + 50.0).ceil();
            self.origin = self.anchor.unwrap_or_else(|| self.constrain(self.origin));
        }
    }

    /// Clear selection until the pointer reaches the wheel's neutral zone.
    pub fn require_neutral_entry(&mut self) {
        self.selected_index = None;
        self.awaiting_center = true;
    }

    /// Keeps menu nodes on the output, using the same center for painting and input.
    pub fn set_bounds(&mut self, width: f64, height: f64) {
        if width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0 {
            self.bounds = Some(Point::new(width, height));
            self.origin = self.anchor.unwrap_or_else(|| self.constrain(self.origin));
        }
    }

    fn constrain(&self, point: Point) -> Point {
        self.bounds.map_or(point, |size| {
            Point::new(
                point.x.clamp(
                    self.extent.min(size.x / 2.0),
                    (size.x - self.extent).max(size.x / 2.0),
                ),
                point.y.clamp(
                    self.extent.min(size.y / 2.0),
                    (size.y - self.extent).max(size.y / 2.0),
                ),
            )
        })
    }

    /// Opts into a fixed center and/or unheld hover navigation.
    pub fn set_modes(&mut self, anchored: bool, hover: bool) {
        self.anchor = anchored.then_some(self.origin);
        self.hover = if hover {
            HoverState::Tracking
        } else {
            HoverState::Off
        };
        if hover {
            self.set_gesture_enabled(true);
        }
    }

    /// Whether hover navigation remains active without a held input.
    #[must_use]
    pub const fn hover_mode(&self) -> bool {
        !matches!(self.hover, HoverState::Off)
    }

    /// Whether a full-radius leaf dwell completed on the last update.
    #[must_use]
    pub const fn hover_selected(&self) -> bool {
        matches!(self.hover, HoverState::Selected)
    }

    /// Enables marking while a shortcut or primary mouse button is held.
    pub fn set_gesture_enabled(&mut self, enabled: bool) {
        let enabled = enabled || self.hover_mode();
        self.gesture_enabled = enabled;
        if !enabled {
            self.stroke = None;
            self.last_pointer = None;
            self.pause_motion = None;
            self.speed = MotionSpeed::default();
        }
    }

    /// Opens a selected folder at the pointer on an explicit click.
    ///
    /// # Errors
    /// Returns an error if the current path is absent from the menu.
    pub fn activate_at(
        &mut self,
        menu: &Menu,
        point: Point,
    ) -> Result<NavigationTransition, NavigationError> {
        let transition = self.activate_selected(menu)?;
        if self.anchor.is_none() && matches!(transition, NavigationTransition::Descended { .. }) {
            self.origin = self.constrain(point);
        }
        Ok(transition)
    }

    /// Ancestor centers, from root to immediate parent.
    #[must_use]
    pub fn parents(&self) -> &[Point] {
        if self.anchor.is_some() {
            &self.parents[self.parents.len().saturating_sub(1)..]
        } else {
            &self.parents
        }
    }

    /// Pending pause position and deadline; callers can sleep until this deadline.
    #[must_use]
    pub fn pause(&self) -> Option<(Point, std::time::Duration)> {
        self.stroke.map(|fallback| {
            let (point, time) = self.pause_motion.unwrap_or((fallback.0, fallback.1));
            (point, time + std::time::Duration::from_millis(100))
        })
    }

    /// Applies timestamped marking input. Leaves are selected but never executed.
    ///
    /// # Errors
    /// Returns an error for invalid geometry or a path absent from the menu.
    #[allow(
        clippy::too_many_lines,
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    pub fn update_at(
        &mut self,
        menu: &Menu,
        pointer: Point,
        geometry: GeometryConfig,
        submenu_radius_px: f64,
        now: std::time::Duration,
    ) -> Result<NavigationUpdate, NavigationError> {
        validate_submenu_radius(submenu_radius_px, geometry.dead_zone_px)?;
        if self.hover_mode() {
            self.hover = HoverState::Tracking;
        }
        if self.awaiting_center {
            if distance(self.origin, pointer) >= geometry.dead_zone_px {
                self.selected_index = None;
                return Ok(NavigationUpdate {
                    selected_index: None,
                    transition: NavigationTransition::Unchanged,
                });
            }
            self.awaiting_center = false;
        }
        let ring = self
            .current_ring(menu)
            .ok_or_else(|| NavigationError::InvalidPath {
                path: self.path.clone(),
            })?;
        let mut next = select_sector(
            self.origin,
            pointer,
            ring.len(),
            self.selected_index,
            geometry,
        )?;
        if let Some(parent) = self.parents.last() {
            let direction = (parent.y - self.origin.y).atan2(parent.x - self.origin.x);
            let angle = (pointer.y - self.origin.y).atan2(pointer.x - self.origin.x);
            let step = std::f64::consts::TAU / (ring.len() + 1) as f64;
            let slot = ((angle - direction).rem_euclid(std::f64::consts::TAU) / step).round()
                as usize
                % (ring.len() + 1);
            next = if distance(self.origin, pointer) < geometry.dead_zone_px || slot == 0 {
                None
            } else {
                Some(slot - 1)
            };
            if distance(self.origin, pointer) >= geometry.dead_zone_px
                && let Some(previous) = self.selected_index
            {
                let previous_angle =
                    marking_angle(self.origin, Some(*parent), previous, ring.len());
                let delta = (angle - previous_angle + std::f64::consts::PI)
                    .rem_euclid(std::f64::consts::TAU)
                    - std::f64::consts::PI;
                if delta.abs() <= step / 2.0 + geometry.hysteresis_degrees.to_radians() {
                    next = Some(previous);
                }
            }
        }
        if menu.layout == crate::layout::ItemLayout::Equal
            || ring.iter().any(|item| item.angle().is_some())
        {
            next = menu.layout.select_item(
                ring,
                self.origin,
                self.parents.last().copied(),
                pointer,
                self.selected_index,
                geometry,
            )?;
        }
        let previous_pointer = self.last_pointer.replace(pointer).unwrap_or(self.origin);
        let changed = self.selected_index != next;
        if changed {
            // A new item starts its own gesture: neither an expired pause nor
            // a stroke/velocity peak from its neighbor can open it.
            self.stroke = None;
            self.pause_motion = None;
            self.speed = MotionSpeed::default();
        }
        // Returning to the actual parent node goes back without executing a leaf.
        if self.gesture_enabled
            && self
                .parents
                .last()
                .is_some_and(|parent| distance(*parent, pointer) < 36.8)
        {
            let transition = self.ascend(menu)?;
            return Ok(NavigationUpdate {
                selected_index: None,
                transition,
            });
        }
        if self
            .pause_motion
            .is_none_or(|(point, _)| distance(point, pointer) >= 3.0)
        {
            self.pause_motion = Some((pointer, now));
        }
        let slowed = self.gesture_enabled && self.speed.slowed(pointer, now);
        // A slowdown can cross the minimum radius in the same event. Use the
        // currently hit folder and current pointer, never the old jitter anchor.
        if slowed
            && next == self.selected_index
            && distance(self.origin, pointer) >= submenu_radius_px
            && next
                .and_then(|i| ring.get(i))
                .is_some_and(|item| !item.is_leaf())
        {
            let transition = self.activate_at(menu, pointer)?;
            return Ok(NavigationUpdate {
                selected_index: None,
                transition,
            });
        }
        // Retreating inside the activation radius disarms an old stroke before
        // turn/pause detection can open its folder.
        if distance(self.origin, pointer) < submenu_radius_px {
            self.stroke = None;
        }
        if let Some((tip, _, direction)) = self.stroke {
            let motion = distance(tip, pointer);
            let stroke_length = direction.x.hypot(direction.y);
            let dot = direction.x * (pointer.x - tip.x) + direction.y * (pointer.y - tip.y);
            let turn = motion >= 10.0
                && stroke_length > 0.0
                && dot / (stroke_length * motion) < 20_f64.to_radians().cos();
            let pause = self.pause().is_some_and(|(_, deadline)| now >= deadline);
            if pause
                && self.hover_mode()
                && next
                    .and_then(|i| ring.get(i))
                    .is_some_and(MenuItem::is_leaf)
            {
                self.hover = HoverState::Selected;
                self.stroke = None;
                self.pause_motion = None;
                self.selected_index = next;
                return Ok(NavigationUpdate {
                    selected_index: next,
                    transition: NavigationTransition::SelectionChanged,
                });
            }
            if turn || pause {
                let transition = self.activate_selected(menu)?;
                if matches!(transition, NavigationTransition::Descended { .. }) {
                    self.origin = self
                        .anchor
                        .unwrap_or_else(|| self.constrain(if turn { tip } else { pointer }));
                    self.stroke = None;
                    self.pause_motion = None;
                    self.speed = MotionSpeed::default();
                    return Ok(NavigationUpdate {
                        selected_index: None,
                        transition,
                    });
                }
            }
        }
        let ring = self
            .current_ring(menu)
            .ok_or_else(|| NavigationError::InvalidPath {
                path: self.path.clone(),
            })?;
        let is_branch = next
            .and_then(|i| ring.get(i))
            .is_some_and(|item| !item.is_leaf());
        self.selected_index = next;
        if self.gesture_enabled
            && (is_branch || self.hover_mode())
            && next.is_some()
            && distance(self.origin, pointer) >= submenu_radius_px
        {
            if changed
                || self
                    .stroke
                    .is_none_or(|(tip, _, _)| distance(tip, pointer) >= 10.0)
            {
                let from = self.stroke.map_or(previous_pointer, |(tip, _, _)| tip);
                let direction = Point::new(pointer.x - from.x, pointer.y - from.y);
                self.stroke = Some((pointer, now, direction));
            }
        } else {
            self.stroke = None;
            self.pause_motion = None;
            if next.is_none() || changed {
                self.speed = MotionSpeed::default();
            }
        }
        Ok(NavigationUpdate {
            selected_index: next,
            transition: if changed {
                NavigationTransition::SelectionChanged
            } else {
                NavigationTransition::Unchanged
            },
        })
    }

    /// Returns the current ring center.
    #[must_use]
    pub const fn origin(&self) -> Point {
        self.origin
    }

    /// Returns the opened branch path as stable IDs from root to current ring.
    #[must_use]
    pub fn path(&self) -> &[String] {
        &self.path
    }

    /// Returns the currently visible ordered ring in `menu`.
    #[must_use]
    pub fn current_ring<'menu>(&self, menu: &'menu Menu) -> Option<&'menu [MenuItem]> {
        menu.ring(&self.path)
    }

    /// Returns the selected child index in the current ring.
    #[must_use]
    pub const fn selected_index(&self) -> Option<usize> {
        self.selected_index
    }

    /// Returns the selected item in the current ring.
    #[must_use]
    pub fn selected_item<'menu>(&self, menu: &'menu Menu) -> Option<&'menu MenuItem> {
        self.current_ring(menu)?.get(self.selected_index?)
    }

    /// Selects one visible item by its zero-based ring index.
    ///
    /// An index outside the current ring is ignored so number-key shortcuts
    /// can share one mapping across sparse and dense rings.
    ///
    /// # Errors
    ///
    /// Returns [`NavigationError::InvalidPath`] when the current branch path
    /// does not exist in `menu`.
    pub fn select_index(
        &mut self,
        menu: &Menu,
        index: usize,
    ) -> Result<NavigationUpdate, NavigationError> {
        let ring = self
            .current_ring(menu)
            .ok_or_else(|| NavigationError::InvalidPath {
                path: self.path.clone(),
            })?;
        if index >= ring.len() {
            return Ok(NavigationUpdate {
                selected_index: self.selected_index,
                transition: NavigationTransition::Unchanged,
            });
        }
        Ok(self.set_selection(Some(index)))
    }

    /// Selects the next item clockwise, wrapping at the end of the ring.
    ///
    /// # Errors
    ///
    /// Returns [`NavigationError::InvalidPath`] when the current branch path
    /// does not exist in `menu`.
    pub fn select_next(&mut self, menu: &Menu) -> Result<NavigationUpdate, NavigationError> {
        self.cycle_selection(menu, true)
    }

    /// Selects the previous item counterclockwise, wrapping at the start.
    ///
    /// # Errors
    ///
    /// Returns [`NavigationError::InvalidPath`] when the current branch path
    /// does not exist in `menu`.
    pub fn select_previous(&mut self, menu: &Menu) -> Result<NavigationUpdate, NavigationError> {
        self.cycle_selection(menu, false)
    }

    /// Closes one branch ring without requiring a pointer back-zone crossing.
    /// At the root this is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`NavigationError::InvalidPath`] when the current branch path
    /// does not exist in `menu`.
    pub fn ascend(&mut self, menu: &Menu) -> Result<NavigationTransition, NavigationError> {
        self.current_ring(menu)
            .ok_or_else(|| NavigationError::InvalidPath {
                path: self.path.clone(),
            })?;
        let Some(branch_id) = self.path.pop() else {
            return Ok(NavigationTransition::Unchanged);
        };
        if let Some(parent) = self.parents.pop() {
            self.origin = self.anchor.unwrap_or(parent);
        }
        self.awaiting_center = self.anchor.is_some();
        if self.hover_mode() {
            self.hover = HoverState::Tracking;
        }
        self.stroke = None;
        self.last_pointer = None;
        self.pause_motion = None;
        self.speed = MotionSpeed::default();
        self.selected_index = None;
        self.fit_menu(menu);
        Ok(NavigationTransition::Ascended { branch_id })
    }

    /// Returns one level and centers the parent exactly under the pointer.
    /// Existing ancestor offsets are retained, and all gesture state is reset.
    ///
    /// # Errors
    /// Returns an error if the current path is absent from the menu.
    pub fn ascend_at(
        &mut self,
        menu: &Menu,
        pointer: Point,
    ) -> Result<NavigationTransition, NavigationError> {
        let transition = self.ascend(menu)?;
        if self.anchor.is_none() && matches!(transition, NavigationTransition::Ascended { .. }) {
            let delta = Point::new(pointer.x - self.origin.x, pointer.y - self.origin.y);
            self.origin = pointer;
            for parent in &mut self.parents {
                parent.x += delta.x;
                parent.y += delta.y;
            }
            self.last_pointer = Some(pointer);
        }
        Ok(transition)
    }

    /// Activates the currently selected branch without requiring a radial
    /// threshold crossing.
    ///
    /// This is the semantic counterpart to clicking a visible wedge: a branch
    /// opens its child ring, while a selected leaf or neutral selection remains
    /// unchanged for the caller to handle. Selection resets after descent just
    /// as it does for gesture-driven navigation.
    ///
    /// # Errors
    ///
    /// Returns [`NavigationError::InvalidPath`] when this navigator's current
    /// branch path does not exist in `menu`.
    pub fn activate_selected(
        &mut self,
        menu: &Menu,
    ) -> Result<NavigationTransition, NavigationError> {
        let ring = self
            .current_ring(menu)
            .ok_or_else(|| NavigationError::InvalidPath {
                path: self.path.clone(),
            })?;
        let Some(MenuItem::Branch { id, children, .. }) =
            self.selected_index.and_then(|index| ring.get(index))
        else {
            return Ok(NavigationTransition::Unchanged);
        };

        // Placeholder folders have no ring to navigate into.
        if children.is_empty() {
            return Ok(NavigationTransition::Unchanged);
        }
        let branch_id = id.clone();
        let angle = menu.layout.angles(
            ring,
            self.origin,
            self.parents.last().copied(),
            self.rotation,
        )[self.selected_index.unwrap_or(0)];
        let radius = marking_ring_radius(ring.len(), !self.parents.is_empty());
        if self.anchor.is_some() {
            self.parents.push(Point::new(
                self.origin.x - angle.cos() * radius,
                self.origin.y - angle.sin() * radius,
            ));
            self.awaiting_center = true;
        } else {
            self.parents.push(self.origin);
            self.origin = Point::new(
                self.origin.x + angle.cos() * radius,
                self.origin.y + angle.sin() * radius,
            );
        }
        self.origin = self.anchor.unwrap_or_else(|| self.constrain(self.origin));
        self.stroke = None;
        self.last_pointer = None;
        self.pause_motion = None;
        self.speed = MotionSpeed::default();
        self.path.push(branch_id.clone());
        self.fit_menu(menu);
        self.selected_index = None;
        Ok(NavigationTransition::Descended { branch_id })
    }

    fn cycle_selection(
        &mut self,
        menu: &Menu,
        forward: bool,
    ) -> Result<NavigationUpdate, NavigationError> {
        let ring = self
            .current_ring(menu)
            .ok_or_else(|| NavigationError::InvalidPath {
                path: self.path.clone(),
            })?;
        if ring.is_empty() {
            return Ok(self.set_selection(None));
        }
        let next = match (self.selected_index, forward) {
            (None, true) => 0,
            (None | Some(0), false) => ring.len() - 1,
            (Some(index), true) => (index + 1) % ring.len(),
            (Some(index), false) => index - 1,
        };
        Ok(self.set_selection(Some(next)))
    }

    fn set_selection(&mut self, selection: Option<usize>) -> NavigationUpdate {
        self.stroke = None;
        self.last_pointer = None;
        self.pause_motion = None;
        self.speed = MotionSpeed::default();
        let transition = if self.selected_index == selection {
            NavigationTransition::Unchanged
        } else {
            NavigationTransition::SelectionChanged
        };
        self.selected_index = selection;
        NavigationUpdate {
            selected_index: selection,
            transition,
        }
    }
}

fn validate_submenu_radius(
    submenu_radius_px: f64,
    dead_zone_px: f64,
) -> Result<(), NavigationError> {
    if !submenu_radius_px.is_finite() {
        return Err(NavigationError::NonFiniteSubmenuRadius { submenu_radius_px });
    }
    if submenu_radius_px < 0.0 {
        return Err(NavigationError::NegativeSubmenuRadius { submenu_radius_px });
    }
    if dead_zone_px.is_finite() && dead_zone_px >= 0.0 && submenu_radius_px <= dead_zone_px {
        return Err(NavigationError::SubmenuRadiusNotBeyondDeadZone {
            submenu_radius_px,
            dead_zone_px,
        });
    }
    Ok(())
}

fn distance(origin: Point, pointer: Point) -> f64 {
    (pointer.x - origin.x).hypot(pointer.y - origin.y)
}

#[cfg(test)]
mod tests {
    use std::f64::consts::PI;

    use super::*;
    use crate::geometry::{GeometryConfigField, PointKind};
    use crate::menu::Action;

    const ORIGIN: Point = Point::new(100.0, 50.0);
    const GEOMETRY: GeometryConfig = GeometryConfig {
        dead_zone_px: 10.0,
        rotation_radians: 0.0,
        hysteresis_degrees: 0.0,
    };
    const SUBMENU_RADIUS: f64 = 30.0;

    fn leaf(id: &str) -> MenuItem {
        MenuItem::leaf(id, id, Action::exec([id]))
    }

    fn menu() -> Menu {
        Menu::new(
            "main",
            vec![
                MenuItem::branch(
                    "tools",
                    "Tools",
                    vec![
                        MenuItem::branch("system", "System", vec![leaf("terminal"), leaf("files")]),
                        leaf("editor"),
                    ],
                ),
                leaf("browser"),
            ],
        )
    }

    fn point(angle: f64, radius: f64) -> Point {
        Point::new(
            ORIGIN.x + angle.cos() * radius,
            ORIGIN.y + angle.sin() * radius,
        )
    }

    fn update(navigation: &mut Navigation, menu: &Menu, pointer: Point) -> NavigationUpdate {
        navigation
            .update_at(
                menu,
                pointer,
                GEOMETRY,
                SUBMENU_RADIUS,
                std::time::Duration::ZERO,
            )
            .unwrap()
    }

    #[test]
    fn starts_at_the_root_with_the_original_origin_and_no_selection() {
        let navigation = Navigation::new(ORIGIN);
        let menu = menu();

        assert_eq!(navigation.origin(), ORIGIN);
        assert!(navigation.path().is_empty());
        assert_eq!(navigation.current_ring(&menu), Some(menu.items.as_slice()));
        assert_eq!(navigation.selected_index(), None);
        assert_eq!(navigation.selected_item(&menu), None);
    }

    #[test]
    fn selects_current_ring_sectors_and_reports_only_real_changes() {
        let menu = menu();
        let mut navigation = Navigation::new(ORIGIN);

        assert_eq!(
            update(&mut navigation, &menu, point(0.0, 20.0)).transition,
            NavigationTransition::SelectionChanged
        );
        assert_eq!(navigation.selected_index(), Some(0));
        assert_eq!(
            navigation.selected_item(&menu).map(MenuItem::id),
            Some("tools")
        );

        assert_eq!(
            update(&mut navigation, &menu, point(0.1, 21.0)),
            NavigationUpdate {
                selected_index: Some(0),
                transition: NavigationTransition::Unchanged,
            }
        );

        assert_eq!(
            update(&mut navigation, &menu, point(PI, 21.0)),
            NavigationUpdate {
                selected_index: Some(1),
                transition: NavigationTransition::SelectionChanged,
            }
        );
        assert_eq!(
            navigation.selected_item(&menu).map(MenuItem::id),
            Some("browser")
        );
    }

    #[test]
    fn crossing_the_radius_alone_does_not_open_a_branch() {
        let menu = menu();
        let mut nav = Navigation::new(ORIGIN);
        let tip = point(0.0, SUBMENU_RADIUS + 5.0);
        let update = nav
            .update_at(
                &menu,
                tip,
                GEOMETRY,
                SUBMENU_RADIUS,
                std::time::Duration::ZERO,
            )
            .unwrap();
        assert_eq!(update.selected_index, Some(0));
        assert!(nav.path().is_empty());
        assert_eq!(
            nav.activate_at(&menu, tip).unwrap(),
            NavigationTransition::Descended {
                branch_id: "tools".to_owned()
            }
        );
        assert_eq!(nav.origin(), tip);
        assert_eq!(nav.parents(), &[ORIGIN]);
    }

    #[test]
    fn semantic_activation_descends_a_selected_branch_inside_the_threshold() {
        let menu = menu();
        let mut navigation = Navigation::new(ORIGIN);

        let selected = update(&mut navigation, &menu, point(0.0, 20.0));
        assert_eq!(selected.selected_index, Some(0));
        assert!(navigation.path().is_empty());
        assert_eq!(
            navigation.activate_selected(&menu).unwrap(),
            NavigationTransition::Descended {
                branch_id: "tools".to_owned(),
            }
        );
        assert_eq!(navigation.path(), &["tools".to_owned()]);
        assert_eq!(navigation.selected_index(), None);
    }

    #[test]
    fn semantic_activation_leaves_leaf_and_neutral_selections_unchanged() {
        let menu = menu();
        let mut navigation = Navigation::new(ORIGIN);

        assert_eq!(
            navigation.activate_selected(&menu).unwrap(),
            NavigationTransition::Unchanged
        );
        assert!(navigation.path().is_empty());
        assert_eq!(navigation.selected_index(), None);

        update(&mut navigation, &menu, point(PI, 20.0));
        assert_eq!(
            navigation.selected_item(&menu).map(MenuItem::id),
            Some("browser")
        );
        assert_eq!(
            navigation.activate_selected(&menu).unwrap(),
            NavigationTransition::Unchanged
        );
        assert!(navigation.path().is_empty());
        assert_eq!(navigation.selected_index(), Some(1));
    }

    #[test]
    fn keyboard_selection_wraps_and_ignores_unavailable_numbers() {
        let menu = menu();
        let mut navigation = Navigation::new(ORIGIN);

        assert_eq!(
            navigation.select_next(&menu).unwrap().selected_index,
            Some(0)
        );
        assert_eq!(
            navigation.select_next(&menu).unwrap().selected_index,
            Some(1)
        );
        assert_eq!(
            navigation.select_next(&menu).unwrap().selected_index,
            Some(0)
        );
        assert_eq!(
            navigation.select_previous(&menu).unwrap().selected_index,
            Some(1)
        );
        assert_eq!(
            navigation.select_index(&menu, 0).unwrap().transition,
            NavigationTransition::SelectionChanged
        );
        assert_eq!(
            navigation.selected_item(&menu).map(MenuItem::id),
            Some("tools")
        );
        assert_eq!(
            navigation.select_index(&menu, 9).unwrap(),
            NavigationUpdate {
                selected_index: Some(0),
                transition: NavigationTransition::Unchanged,
            }
        );
    }

    #[test]
    fn empty_folder_stays_on_the_current_ring() {
        let menu = Menu::new(
            "main",
            vec![MenuItem::branch("empty", "Empty", vec![]), leaf("next")],
        );
        let mut nav = Navigation::new(ORIGIN);
        nav.select_index(&menu, 0).unwrap();
        assert_eq!(
            nav.activate_selected(&menu).unwrap(),
            NavigationTransition::Unchanged
        );
        assert!(nav.path().is_empty());
        assert_eq!(nav.select_next(&menu).unwrap().selected_index, Some(1));
    }

    #[test]
    fn keyboard_back_ascends_one_ring_and_root_is_unchanged() {
        let menu = menu();
        let mut navigation = Navigation::new(ORIGIN);
        navigation.select_index(&menu, 0).unwrap();
        assert!(matches!(
            navigation.activate_selected(&menu).unwrap(),
            NavigationTransition::Descended { .. }
        ));
        navigation.select_index(&menu, 1).unwrap();

        assert_eq!(
            navigation.ascend(&menu).unwrap(),
            NavigationTransition::Ascended {
                branch_id: "tools".to_owned(),
            }
        );
        assert!(navigation.path().is_empty());
        assert_eq!(navigation.selected_index(), None);
        assert_eq!(
            navigation.ascend(&menu).unwrap(),
            NavigationTransition::Unchanged
        );
    }

    #[test]
    fn stationary_pointer_in_the_dead_zone_is_neutral() {
        let menu = menu();
        let mut navigation = Navigation::new(ORIGIN);
        update(&mut navigation, &menu, point(0.0, 20.0));
        assert_eq!(update(&mut navigation, &menu, ORIGIN).selected_index, None);
        assert_eq!(
            update(&mut navigation, &menu, ORIGIN).transition,
            NavigationTransition::Unchanged
        );
        assert!(navigation.path().is_empty());
    }

    #[test]
    fn rejects_invalid_submenu_thresholds_without_mutating_state() {
        let menu = menu();
        let cases = [
            (
                f64::NAN,
                NavigationError::NonFiniteSubmenuRadius {
                    submenu_radius_px: f64::NAN,
                },
            ),
            (
                f64::INFINITY,
                NavigationError::NonFiniteSubmenuRadius {
                    submenu_radius_px: f64::INFINITY,
                },
            ),
            (
                -1.0,
                NavigationError::NegativeSubmenuRadius {
                    submenu_radius_px: -1.0,
                },
            ),
            (
                GEOMETRY.dead_zone_px,
                NavigationError::SubmenuRadiusNotBeyondDeadZone {
                    submenu_radius_px: GEOMETRY.dead_zone_px,
                    dead_zone_px: GEOMETRY.dead_zone_px,
                },
            ),
        ];

        for (threshold, expected) in cases {
            let mut navigation = Navigation::new(ORIGIN);
            let error = navigation
                .update_at(
                    &menu,
                    point(0.0, 20.0),
                    GEOMETRY,
                    threshold,
                    std::time::Duration::ZERO,
                )
                .unwrap_err();
            if threshold.is_nan() {
                assert!(matches!(
                    error,
                    NavigationError::NonFiniteSubmenuRadius { submenu_radius_px }
                        if submenu_radius_px.is_nan()
                ));
            } else {
                assert_eq!(error, expected);
            }
            assert!(navigation.path().is_empty());
            assert_eq!(navigation.selected_index(), None);
        }
    }

    #[test]
    fn forwards_geometry_errors_without_mutating_state() {
        let menu = menu();
        let mut navigation = Navigation::new(ORIGIN);
        let invalid = GeometryConfig {
            dead_zone_px: GEOMETRY.dead_zone_px,
            rotation_radians: f64::NAN,
            hysteresis_degrees: GEOMETRY.hysteresis_degrees,
        };

        let error = navigation
            .update_at(
                &menu,
                point(0.0, 20.0),
                invalid,
                SUBMENU_RADIUS,
                std::time::Duration::ZERO,
            )
            .unwrap_err();

        assert!(matches!(
            error,
            NavigationError::Geometry(GeometryError::NonFiniteConfig {
                field: GeometryConfigField::RotationRadians,
            })
        ));
        assert!(navigation.path().is_empty());
        assert_eq!(navigation.selected_index(), None);
    }

    #[test]
    fn rejects_non_finite_pointer_before_changing_selection() {
        let menu = menu();
        let mut navigation = Navigation::new(ORIGIN);

        let error = navigation
            .update_at(
                &menu,
                Point::new(f64::INFINITY, ORIGIN.y),
                GEOMETRY,
                SUBMENU_RADIUS,
                std::time::Duration::ZERO,
            )
            .unwrap_err();
        assert!(matches!(
            error,
            NavigationError::Geometry(GeometryError::NonFinitePoint {
                point: PointKind::Pointer,
                ..
            })
        ));

        assert!(navigation.path().is_empty());
        assert_eq!(navigation.selected_index(), None);
    }

    #[test]
    fn rejects_a_path_that_is_not_in_the_supplied_menu() {
        let mut navigation = Navigation::new(ORIGIN);
        navigation.path.push("missing".to_owned());
        let menu = menu();

        assert_eq!(
            navigation
                .update_at(
                    &menu,
                    point(0.0, 20.0),
                    GEOMETRY,
                    SUBMENU_RADIUS,
                    std::time::Duration::ZERO
                )
                .unwrap_err(),
            NavigationError::InvalidPath {
                path: vec!["missing".to_owned()],
            }
        );
    }

    #[test]
    fn error_source_is_exposed_only_for_geometry_failures() {
        let geometry = NavigationError::Geometry(GeometryError::ZeroChildren);
        let threshold = NavigationError::NegativeSubmenuRadius {
            submenu_radius_px: -1.0,
        };

        assert!(geometry.source().is_some());
        assert!(threshold.source().is_none());
    }
    #[test]
    fn fixed_angle_drives_pointer_selection_and_keyboard_descent() {
        use crate::menu::ItemAngle;
        let branch = MenuItem::branch(
            "fixed",
            "Fixed",
            vec![
                MenuItem::leaf("child", "Child", Action::exec(["true"]))
                    .with_angle(ItemAngle::new(0.0)),
            ],
        )
        .with_angle(ItemAngle::new(270.0));
        let menu = Menu::new(
            "main",
            vec![
                branch,
                MenuItem::leaf("auto", "Auto", Action::exec(["true"])),
            ],
        );
        let mut nav = Navigation::new(ORIGIN);
        nav.update_at(
            &menu,
            point(0.0, -40.0),
            GEOMETRY,
            SUBMENU_RADIUS,
            std::time::Duration::ZERO,
        )
        .unwrap();
        assert_eq!(nav.selected_index(), Some(0));
        nav.activate_selected(&menu).unwrap();
        assert!((nav.origin().x - ORIGIN.x).abs() < 1e-9);
        assert!((nav.origin().y - (ORIGIN.y - 132.0)).abs() < 1e-9);
        let pointer = Point::new(nav.origin().x + 40.0, nav.origin().y);
        nav.update_at(
            &menu,
            pointer,
            GEOMETRY,
            SUBMENU_RADIUS,
            std::time::Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(nav.selected_index(), Some(0));
    }

    #[test]
    fn marking_pause_moves_center_and_reserves_parent_gap() {
        use std::time::Duration;
        let mut nav = Navigation::new(ORIGIN);
        let menu = menu();
        let tip = point(0.0, 40.0);
        nav.update_at(&menu, tip, GEOMETRY, SUBMENU_RADIUS, Duration::ZERO)
            .unwrap();
        assert!(nav.path().is_empty());
        nav.update_at(
            &menu,
            Point::new(tip.x + 2.0, tip.y),
            GEOMETRY,
            SUBMENU_RADIUS,
            Duration::from_millis(99),
        )
        .unwrap();
        assert!(nav.path().is_empty());
        let update = nav
            .update_at(
                &menu,
                tip,
                GEOMETRY,
                SUBMENU_RADIUS,
                Duration::from_millis(100),
            )
            .unwrap();
        assert!(matches!(
            update.transition,
            NavigationTransition::Descended { .. }
        ));
        assert_eq!(nav.origin(), tip);
        assert_eq!(nav.parents(), &[ORIGIN]);
        assert_eq!(nav.selected_index(), None);
        assert_eq!(nav.pause(), None);
        // A stationary replay at the new center must not undo the descent.
        nav.update_at(
            &menu,
            tip,
            GEOMETRY,
            SUBMENU_RADIUS,
            Duration::from_millis(300),
        )
        .unwrap();
        assert_eq!(nav.path(), &["tools"]);
        let angle = marking_angle(tip, Some(ORIGIN), 0, 2);
        let child = Point::new(tip.x + angle.cos() * 40.0, tip.y + angle.sin() * 40.0);
        nav.update_at(
            &menu,
            child,
            GEOMETRY,
            SUBMENU_RADIUS,
            Duration::from_millis(310),
        )
        .unwrap();
        assert_eq!(nav.selected_index(), Some(0));
        nav.update_at(
            &menu,
            child,
            GEOMETRY,
            SUBMENU_RADIUS,
            Duration::from_millis(410),
        )
        .unwrap();
        assert_eq!(nav.path(), &["tools", "system"]);
        nav.update_at(
            &menu,
            tip,
            GEOMETRY,
            SUBMENU_RADIUS,
            Duration::from_millis(420),
        )
        .unwrap();
        assert_eq!(nav.path(), &["tools"]);
        assert_eq!(nav.origin(), tip);
    }

    fn sweep_menu() -> Menu {
        Menu::new(
            "sweep",
            vec![
                leaf("east"),
                MenuItem::branch("south", "South", vec![leaf("child")]),
                leaf("west"),
                leaf("north"),
            ],
        )
    }

    #[test]
    fn crossing_from_leaf_to_folder_does_not_treat_sideways_motion_as_a_turn() {
        use std::time::Duration;
        for finish_with_slowdown in [false, true] {
            let menu = sweep_menu();
            let mut nav = Navigation::new(Point::new(0.0, 0.0));
            let geometry = GeometryConfig {
                dead_zone_px: 66.0,
                ..GeometryConfig::default()
            };
            for step in 0_u32..=10 {
                let pointer = Point::new(180.0, f64::from(step) * 30.0);
                nav.update_at(
                    &menu,
                    pointer,
                    geometry,
                    132.0,
                    Duration::from_millis(u64::from(step) * 12),
                )
                .unwrap();
                assert!(nav.path().is_empty(), "sweep step {step} opened a folder");
            }
            assert_eq!(nav.selected_index(), Some(1));
            let (pointer, ms, expected_origin) = if finish_with_slowdown {
                (Point::new(180.0, 303.0), 132, Point::new(180.0, 303.0))
            } else {
                (Point::new(195.0, 300.0), 121, Point::new(180.0, 300.0))
            };
            let update = nav
                .update_at(&menu, pointer, geometry, 132.0, Duration::from_millis(ms))
                .unwrap();
            assert!(
                matches!(update.transition, NavigationTransition::Descended { ref branch_id } if branch_id == "south")
            );
            assert_eq!(nav.origin(), expected_origin);
        }
    }

    #[test]
    fn switching_folders_starts_a_fresh_pause_and_discards_the_old_turn() {
        use std::time::Duration;
        let mut menu = sweep_menu();
        menu.items[0] = MenuItem::branch("east", "East", vec![leaf("east-child")]);
        let mut nav = Navigation::new(Point::new(0.0, 0.0));
        let geometry = GeometryConfig {
            dead_zone_px: 66.0,
            ..GeometryConfig::default()
        };
        nav.update_at(
            &menu,
            Point::new(180.0, 0.0),
            geometry,
            132.0,
            Duration::ZERO,
        )
        .unwrap();
        let pointer = Point::new(0.0, 180.0);
        let update = nav
            .update_at(&menu, pointer, geometry, 132.0, Duration::from_millis(200))
            .unwrap();
        assert_eq!(update.transition, NavigationTransition::SelectionChanged);
        assert_eq!(nav.selected_index(), Some(1));
        assert!(nav.path().is_empty());
        assert_eq!(nav.pause(), Some((pointer, Duration::from_millis(300))));
        nav.update_at(&menu, pointer, geometry, 132.0, Duration::from_millis(299))
            .unwrap();
        assert!(nav.path().is_empty());
        let update = nav
            .update_at(&menu, pointer, geometry, 132.0, Duration::from_millis(300))
            .unwrap();
        assert!(
            matches!(update.transition,NavigationTransition::Descended {ref branch_id} if branch_id=="south")
        );
    }

    #[test]
    fn marking_turn_opens_at_previous_tip_without_waiting() {
        use std::time::Duration;
        let menu = menu();
        let mut nav = Navigation::new(ORIGIN);
        let tip = point(0.0, 40.0);
        nav.update_at(&menu, tip, GEOMETRY, SUBMENU_RADIUS, Duration::ZERO)
            .unwrap();
        let update = nav
            .update_at(
                &menu,
                Point::new(tip.x, tip.y + 15.0),
                GEOMETRY,
                SUBMENU_RADIUS,
                Duration::from_millis(10),
            )
            .unwrap();
        assert!(matches!(
            update.transition,
            NavigationTransition::Descended { .. }
        ));
        assert_eq!(nav.origin(), tip);
    }

    #[test]
    fn marking_straight_stroke_and_leaf_pause_do_not_open() {
        use std::time::Duration;
        let menu = menu();
        let mut nav = Navigation::new(ORIGIN);
        for ms in 0_u32..10 {
            nav.update_at(
                &menu,
                point(0.0, 40.0 + f64::from(ms) * 11.0),
                GEOMETRY,
                SUBMENU_RADIUS,
                Duration::from_millis(u64::from(ms) * 20),
            )
            .unwrap();
        }
        assert!(nav.path().is_empty());
        // A fresh invocation can dwell over a leaf indefinitely without a timer.
        let mut leaf_nav = Navigation::new(ORIGIN);
        for ms in [0, 100, 1000] {
            leaf_nav
                .update_at(
                    &menu,
                    point(std::f64::consts::PI, 40.0),
                    GEOMETRY,
                    SUBMENU_RADIUS,
                    Duration::from_millis(ms),
                )
                .unwrap();
            assert!(leaf_nav.path().is_empty());
            assert_eq!(leaf_nav.selected_index(), Some(1));
            assert_eq!(leaf_nav.pause(), None);
        }
    }

    #[test]
    fn released_marking_and_keyboard_selection_cancel_pause() {
        use std::time::Duration;
        let menu = menu();
        let mut nav = Navigation::new(ORIGIN);
        nav.update_at(
            &menu,
            point(0.0, 40.0),
            GEOMETRY,
            SUBMENU_RADIUS,
            Duration::ZERO,
        )
        .unwrap();
        nav.set_gesture_enabled(false);
        assert_eq!(nav.pause(), None);
        nav.update_at(
            &menu,
            point(0.0, 40.0),
            GEOMETRY,
            SUBMENU_RADIUS,
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(nav.path().is_empty());
        nav.set_gesture_enabled(true);
        nav.update_at(
            &menu,
            point(0.0, 40.0),
            GEOMETRY,
            SUBMENU_RADIUS,
            Duration::from_secs(2),
        )
        .unwrap();
        nav.select_next(&menu).unwrap();
        assert_eq!(nav.pause(), None);
    }
    #[test]
    fn anchored_rings_keep_center_and_require_a_fresh_center_crossing() {
        use std::time::Duration;
        let menu = menu();
        let mut nav = Navigation::new(ORIGIN);
        nav.set_modes(true, false);
        let outward = Point::new(ORIGIN.x + 180.0, ORIGIN.y);
        nav.select_index(&menu, 0).unwrap();
        nav.activate_at(&menu, outward).unwrap();
        assert_eq!(nav.origin(), ORIGIN);
        assert_ne!(nav.parents()[0], ORIGIN);
        nav.select_index(&menu, 1).unwrap();
        for ms in [0, 100, 1000] {
            nav.update_at(&menu, outward, GEOMETRY, 132.0, Duration::from_millis(ms))
                .unwrap();
            assert_eq!(nav.path(), &["tools"]);
            assert_eq!(nav.selected_index(), None);
            assert_eq!(nav.pause(), None);
        }
        nav.update_at(&menu, ORIGIN, GEOMETRY, 132.0, Duration::from_millis(1100))
            .unwrap();
        nav.select_index(&menu, 0).unwrap();
        nav.activate_at(&menu, outward).unwrap();
        assert_eq!(nav.origin(), ORIGIN);
        assert_eq!(nav.path(), &["tools", "system"]);
        assert_eq!(nav.parents().len(), 1);
        nav.ascend_at(&menu, outward).unwrap();
        assert_eq!(nav.origin(), ORIGIN);
        assert_eq!(nav.path(), &["tools"]);
    }

    #[test]
    fn hover_leaf_requires_full_radius_and_a_fresh_dwell() {
        use std::time::Duration;
        let menu = menu();
        let mut nav = Navigation::new(ORIGIN);
        nav.set_modes(false, true);
        nav.set_gesture_enabled(false);
        assert!(nav.gesture_enabled());
        let outward = Point::new(ORIGIN.x - 180.0, ORIGIN.y);
        for ms in [0, 99] {
            nav.update_at(&menu, outward, GEOMETRY, 132.0, Duration::from_millis(ms))
                .unwrap();
            assert!(!nav.hover_selected());
        }
        // Retreat disarms the pending activation.
        nav.update_at(&menu, ORIGIN, GEOMETRY, 132.0, Duration::from_millis(100))
            .unwrap();
        assert_eq!(nav.pause(), None);
        assert!(!nav.hover_selected());
        nav.update_at(&menu, outward, GEOMETRY, 132.0, Duration::from_millis(200))
            .unwrap();
        assert!(!nav.hover_selected());
        nav.update_at(&menu, outward, GEOMETRY, 132.0, Duration::from_millis(300))
            .unwrap();
        assert!(nav.hover_selected());
        assert_eq!(nav.selected_item(&menu).unwrap().id(), "browser");
        assert_eq!(nav.pause(), None);
    }

    #[test]
    fn ordinary_unheld_menu_does_not_hover_activate() {
        use std::time::Duration;
        let menu = menu();
        let mut nav = Navigation::new(ORIGIN);
        nav.set_modes(false, false);
        nav.set_gesture_enabled(false);
        for ms in [0, 1000] {
            nav.update_at(
                &menu,
                Point::new(ORIGIN.x - 180.0, ORIGIN.y),
                GEOMETRY,
                132.0,
                Duration::from_millis(ms),
            )
            .unwrap();
            assert!(!nav.hover_selected());
            assert_eq!(nav.pause(), None);
        }
    }

    #[test]
    fn returning_parent_tracks_pointer_and_does_not_reopen_on_jitter() {
        use std::time::Duration;
        let menu = menu();
        let mut nav = Navigation::new(ORIGIN);
        nav.select_index(&menu, 0).unwrap();
        nav.activate_at(&menu, Point::new(300.0, 200.0)).unwrap();
        nav.select_index(&menu, 0).unwrap();
        nav.activate_at(&menu, Point::new(500.0, 200.0)).unwrap();
        // This point used to lie over another item relative to the old parent.
        let pointer = Point::new(680.0, 240.0);
        nav.ascend_at(&menu, pointer).unwrap();
        assert_eq!(nav.origin(), pointer);
        assert_eq!(nav.parents(), &[Point::new(480.0, 90.0)]);
        assert_eq!(nav.selected_index(), None);
        assert_eq!(nav.pause(), None);
        for ms in [0, 50, 200, 1000] {
            nav.update_at(
                &menu,
                Point::new(681.0, 240.0),
                GEOMETRY,
                132.0,
                Duration::from_millis(ms),
            )
            .unwrap();
            assert_eq!(nav.path(), &["tools"]);
            assert_eq!(nav.selected_index(), None);
            assert_eq!(nav.pause(), None);
        }
        nav.ascend_at(&menu, pointer).unwrap();
        assert!(nav.path().is_empty());
        assert_eq!(nav.origin(), pointer);
        assert_eq!(
            nav.ascend_at(&menu, ORIGIN).unwrap(),
            NavigationTransition::Unchanged
        );
        assert_eq!(nav.origin(), pointer);
    }

    #[test]
    fn marking_bounds_and_keyboard_back_share_centers() {
        let menu = menu();
        let mut nav = Navigation::new(Point::new(5.0, 5.0));
        nav.set_bounds(800.0, 600.0);
        assert_eq!(nav.origin(), Point::new(202.0, 202.0));
        nav.select_index(&menu, 0).unwrap();
        nav.activate_at(&menu, Point::new(790.0, 590.0)).unwrap();
        assert_eq!(nav.origin(), Point::new(598.0, 398.0));
        assert_eq!(nav.parents(), &[Point::new(202.0, 202.0)]);
        nav.ascend(&menu).unwrap();
        assert_eq!(nav.origin(), Point::new(202.0, 202.0));
        assert!(nav.parents().is_empty());
    }

    #[test]
    fn nested_marking_keeps_hysteresis_at_child_boundary() {
        use std::time::Duration;
        let menu = menu();
        let mut nav = Navigation::new(ORIGIN);
        nav.select_index(&menu, 0).unwrap();
        nav.activate_selected(&menu).unwrap();
        nav.set_gesture_enabled(false);
        let mut geometry = GEOMETRY;
        geometry.hysteresis_degrees = 5.0;
        let origin = nav.origin();
        // Parent is west; child zero is at 300 degrees, child one at 60.
        for (degrees, expected) in [(350_f64, 0), (3.0, 0), (6.0, 1)] {
            let angle = degrees.to_radians();
            nav.update_at(
                &menu,
                Point::new(origin.x + 40.0 * angle.cos(), origin.y + 40.0 * angle.sin()),
                geometry,
                SUBMENU_RADIUS,
                Duration::ZERO,
            )
            .unwrap();
            assert_eq!(nav.selected_index(), Some(expected));
        }
    }
    #[test]
    fn slowdown_opens_while_still_moving_at_current_pointer() {
        use std::time::Duration;
        let mut nav = Navigation::new(ORIGIN);
        let menu = menu();
        for (ms, radius) in [(0, 20.0), (12, 32.0), (24, 44.0), (36, 56.0)] {
            nav.update_at(
                &menu,
                point(0.0, radius),
                GEOMETRY,
                SUBMENU_RADIUS,
                Duration::from_millis(ms),
            )
            .unwrap();
            assert!(nav.path().is_empty());
        }
        let pointer = point(0.0, 60.0);
        let update = nav
            .update_at(
                &menu,
                pointer,
                GEOMETRY,
                SUBMENU_RADIUS,
                Duration::from_millis(48),
            )
            .unwrap();
        assert!(matches!(
            update.transition,
            NavigationTransition::Descended { .. }
        ));
        assert_eq!(nav.origin(), pointer);
        assert_eq!(nav.pause(), None);
        nav.update_at(
            &menu,
            pointer,
            GEOMETRY,
            SUBMENU_RADIUS,
            Duration::from_millis(60),
        )
        .unwrap();
        assert_eq!(nav.path(), &["tools"]);
    }

    #[test]
    fn steady_motion_does_not_open_at_different_report_rates() {
        use std::time::Duration;
        for interval in [1, 4, 8, 16, 33] {
            let mut nav = Navigation::new(ORIGIN);
            let menu = menu();
            for ms in (0_u32..200).step_by(interval) {
                nav.update_at(
                    &menu,
                    point(0.0, 20.0 + f64::from(ms) * 0.5),
                    GEOMETRY,
                    SUBMENU_RADIUS,
                    Duration::from_millis(u64::from(ms)),
                )
                .unwrap();
                assert!(nav.path().is_empty(), "steady motion at {interval} ms");
            }
        }
    }

    #[test]
    fn slowdown_below_threshold_or_on_leaf_cannot_open() {
        use std::time::Duration;
        for (angle, offset) in [(0.0, 0.0), (std::f64::consts::PI, 40.0)] {
            let mut nav = Navigation::new(ORIGIN);
            let menu = menu();
            for (ms, radius) in [(0, 11.0), (12, 17.0), (24, 23.0), (36, 25.0)] {
                nav.update_at(
                    &menu,
                    point(angle, radius + offset),
                    GEOMETRY,
                    SUBMENU_RADIUS,
                    Duration::from_millis(ms),
                )
                .unwrap();
            }
            assert!(nav.path().is_empty());
        }
    }
    #[test]
    fn quantized_steady_motion_does_not_look_like_deceleration() {
        use std::time::Duration;
        for speed in [90.0_f64, 125.0, 200.0, 500.0] {
            let mut nav = Navigation::new(ORIGIN);
            let menu = menu();
            for ms in 0_u32..300 {
                let radius = 40.0 + (f64::from(ms) * speed / 1000.0).round();
                nav.update_at(
                    &menu,
                    point(0.0, radius),
                    GEOMETRY,
                    SUBMENU_RADIUS,
                    Duration::from_millis(u64::from(ms)),
                )
                .unwrap();
                assert!(
                    nav.path().is_empty(),
                    "quantized steady motion at {speed} px/s"
                );
            }
        }
    }

    #[test]
    fn speed_sampling_rejects_stale_and_same_time_events() {
        use std::time::Duration;
        let mut speed = MotionSpeed::default();
        assert!(!speed.slowed(Point::new(0.0, 0.0), Duration::from_millis(20)));
        assert!(!speed.slowed(Point::new(10.0, 0.0), Duration::from_millis(20)));
        assert!(!speed.slowed(Point::new(10.0, 0.0), Duration::from_millis(19)));
        assert!(!speed.slowed(Point::new(12.0, 0.0), Duration::from_millis(32)));
        assert!(!speed.slowed(Point::new(13.0, 0.0), Duration::from_millis(200)));
        assert!(speed.peak.abs() < f64::EPSILON);
    }
}
