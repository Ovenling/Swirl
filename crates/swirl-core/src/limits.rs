//! Shared defensive limits for validated interaction data.

/// Largest configurable item depth accepted by menu validation.
pub const HARD_MAX_MENU_DEPTH: usize = 16;

/// Largest number of items accepted in one radial ring.
///
/// Besides bounding work, 32 keeps the default five-degree hysteresis smaller
/// than half of the narrowest supported sector.
pub const MAX_CHILDREN_PER_RING: usize = 32;
