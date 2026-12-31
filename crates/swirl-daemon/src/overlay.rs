//! Native Wayland overlay adapter with shared rendering and input handling.

mod egui_renderer;
pub(crate) mod x11;
include!("overlay/scene.rs");
pub mod preview;
#[cfg(test)]
mod theme_tests;

// Frozen CPU implementation used only as a migration reference in tests.
#[cfg(test)]
mod reference_renderer;
#[cfg(test)]
use reference_renderer::*;
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
    zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
};

#[cfg(test)]
use std::f64::consts::TAU;
use std::sync::Arc;

use smithay_client_toolkit::reexports::protocols::wp::viewporter::client::{
    wp_viewport::{self, WpViewport},
    wp_viewporter::WpViewporter,
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData, Region, SurfaceData},
    delegate_registry,
    error::GlobalError,
    output::{OutputHandler, OutputInfo, OutputState},
    presentation_time::{PresentTime, PresentationTimeHandler, PresentationTimeState},
    reexports::protocols::wp::presentation_time::client::{
        wp_presentation, wp_presentation_feedback,
    },
    registry::{ProvidesRegistryState, RegistryState, SimpleGlobal},
    registry_handlers,
    seat::{
        Capability, SeatError, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardError, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{
            BTN_LEFT, BTN_RIGHT, CursorIcon, PointerEvent, PointerEventKind, PointerHandler,
            ThemeSpec, ThemedPointer,
        },
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{
        CreatePoolError, Shm, ShmHandler,
        slot::{ActivateSlotError, Buffer, CreateBufferError, SlotPool},
    },
};
use swirl_core::{geometry::Point, menu::MenuItem};
use thiserror::Error;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    globals::{BindError, GlobalList},
    protocol::{
        wl_callback, wl_display, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface,
    },
};

#[cfg(test)]
use crate::{
    icon_catalog::{ICON_LOGICAL_SIZE_PX, PreparedIcon},
    label_renderer::blend_mask_bgra,
};

use crate::{
    config::{MenuSnapshot, RING_INNER_RADIUS_PX},
    icon_catalog::IconCatalog,
    label_renderer::{LabelRenderer, LabelRendererError, PreparedLabel, PreparedLabels},
    overlay_shell::{OverlayShell, OverlaySurface},
    runtime::Daemon,
};

const MIN_ITEMS: usize = 1;
const MAX_ITEMS: usize = 32;
const BYTES_PER_PIXEL: i32 = 4;
const INNER_RADIUS: f64 = RING_INNER_RADIUS_PX;
#[cfg(test)]
const OUTER_RADIUS: f64 = 116.0;
#[cfg(test)]
const PRESENTATION_PADDING: f64 = 6.0;
#[cfg(test)]
const SECTOR_GAP_RADIANS: f64 = 0.035;
// Icons occupy the inner portion of sparse wedges and labels remain farther
// out along the same deterministic radial anchor.
#[cfg(test)]
const WEDGE_ICON_RADIUS: f64 = 50.0;
#[cfg(test)]
const WEDGE_LABEL_RADIUS: f64 = 89.0;
#[cfg(test)]
const DENSE_ICON_RADIUS: f64 = 82.0;
#[cfg(test)]
const DENSE_ICON_CIRCUMFERENCE_PX: usize = 515;
const MAX_PREPARED_RING_CACHE: usize = 64;

#[derive(Clone)]
pub(crate) struct OverlayConfig {
    pub(crate) invocation_id: u64,
    pub(crate) output_name: String,
    /// Surface-local logical coordinates on `output_name`.
    pub(crate) origin: Point,
    /// Immutable menu and interaction values captured for this invocation.
    pub(crate) menu: Arc<MenuSnapshot>,
    /// Immutable, fully prepared icon pixels captured for this invocation.
    pub(crate) icons: Arc<IconCatalog>,
    /// Stable branch IDs identifying the ring currently shown.
    pub(crate) path: Vec<String>,
    /// Monotonic content generation within this invocation.
    pub(crate) ring_generation: u64,
    pub(crate) file_drag: bool,
    pub(crate) discover_input: bool,
    pub(crate) file_labels: FileLabels,
}

impl OverlayConfig {
    fn ring(&self) -> Option<MenuRing<'_>> {
        menu_ring(&self.menu, &self.path)
    }

    fn item_count(&self) -> Option<usize> {
        self.ring().map(|ring| ring.items.len())
    }

    fn dead_zone_px(&self) -> f64 {
        self.menu.interaction.geometry.dead_zone_px
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum OverlayEvent {
    FirstFrame {
        invocation_id: u64,
        presentation: PresentationMetadata,
    },
    RingPresented {
        invocation_id: u64,
        generation: u64,
        presentation: PresentationMetadata,
    },
    HiddenPresented {
        invocation_id: u64,
        presentation: PresentationMetadata,
    },
    PointerEntered {
        invocation_id: u64,
    },
    /// Pointer position in surface-local logical coordinates.
    PointerMotion {
        invocation_id: u64,
        position: Point,
    },
    PointerFocusLost {
        invocation_id: u64,
    },
    SecondaryButton {
        invocation_id: u64,
    },
    PrimaryPress {
        invocation_id: u64,
    },
    PrimaryButton {
        invocation_id: u64,
        /// Pointer position translated into the menu output's logical space.
        position: Point,
    },
    Keyboard {
        invocation_id: u64,
        command: KeyboardCommand,
    },
    Closed {
        invocation_id: u64,
    },
    HideFailed {
        invocation_id: u64,
    },
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum KeyboardCommand {
    Previous,
    Next,
    SelectIndex(usize),
    ItemShortcut(swirl_core::menu::ItemShortcut),
    Activate,
    Back,
    Cancel,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) struct PresentationMetadata {
    pub(crate) clock_id: u32,
    pub(crate) tv_sec: u64,
    pub(crate) tv_nsec: u32,
    pub(crate) refresh_ns: u32,
    pub(crate) sequence: u64,
    pub(crate) flags: u32,
    /// The presented surface is confirmed on its assigned output: through
    /// `sync_output`, or the sole entered output of an output-bound layer.
    pub(crate) target_output_synced: bool,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
// These facts are intentionally independent so latency logs cannot call a
// configured-but-buffer-blocked activation warm.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct OverlayShowOutcome {
    pub(crate) same_output: bool,
    pub(crate) configure_reused: bool,
    pub(crate) buffers_reused: bool,
    pub(crate) ready_to_render: bool,
}

impl OverlayShowOutcome {
    pub(crate) const fn is_warm(self) -> bool {
        self.same_output && self.configure_reused && self.buffers_reused && self.ready_to_render
    }

    const fn cold() -> Self {
        Self {
            same_output: false,
            configure_reused: false,
            buffers_reused: false,
            ready_to_render: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum OverlayHideOutcome {
    AwaitingPresentation,
    NoVisibleContent,
}

#[derive(Debug, Error)]
pub(crate) enum OverlayError {
    #[error("output_name must not be empty")]
    EmptyOutputName,
    #[error("overlay origin coordinates must be finite")]
    NonFiniteOrigin,
    #[error("item_count must be in {MIN_ITEMS}..={MAX_ITEMS}, got {0}")]
    InvalidItemCount(usize),
    #[error("dead_zone_px must be finite, non-negative, and less than {INNER_RADIUS}, got {0}")]
    InvalidDeadZone(f64),
    #[error("failed to bind wl_compositor")]
    BindCompositor(#[source] BindError),
    #[error("native desktop integration failed: {0}")]
    NativeShell(String),
    #[error("failed to bind wl_shm")]
    BindShm(#[source] BindError),
    #[error("failed to bind wp_viewporter for all-output input blockers")]
    BindViewporter(#[source] BindError),
    #[error("wp_presentation version 1 is required for first-frame readiness")]
    MissingPresentation,
    #[error("failed to request presentation feedback")]
    PresentationFeedback(#[source] GlobalError),
    #[error("the first-frame presentation for invocation {invocation_id} was discarded")]
    FirstFrameDiscarded { invocation_id: u64 },
    #[error(
        "the ring presentation for invocation {invocation_id}, generation {generation} was discarded"
    )]
    RingPresentationDiscarded { invocation_id: u64, generation: u64 },
    #[error(
        "the active overlay surface is not ready for invocation {invocation_id}, ring generation {generation}"
    )]
    RingSurfaceNotReady { invocation_id: u64, generation: u64 },
    #[error("the transparent hide presentation for invocation {invocation_id} was discarded")]
    HidePresentationDiscarded { invocation_id: u64 },
    #[error("the retained overlay surface is not ready to hide invocation {invocation_id}")]
    HideSurfaceNotReady { invocation_id: u64 },
    #[error(
        "overlay surface contains invocation {actual} while invocation {expected} is being hidden"
    )]
    SurfaceContentMismatch { expected: u64, actual: u64 },
    #[error("failed to create the empty overlay input region")]
    CreateInputRegion(#[source] GlobalError),
    #[error("wp_viewporter disappeared while creating an all-output input blocker")]
    Viewporter(#[source] GlobalError),
    #[error("modal blocker on output {output_name:?} reconfigured while hide was pending")]
    BlockerReconfiguredWhileHiding { output_name: String },
    #[error("failed to create the shared-memory pool")]
    CreatePool(#[from] CreatePoolError),
    #[error("failed to create a shared-memory buffer")]
    CreateBuffer(#[from] CreateBufferError),
    #[error("failed to attach a shared-memory buffer")]
    AttachBuffer(#[from] ActivateSlotError),
    #[error("failed to create a pointer for a Wayland seat")]
    CreatePointer(#[from] SeatError),
    #[error("failed to create a keyboard for a Wayland seat")]
    CreateKeyboard(#[from] KeyboardError),
    #[error("output {0:?} was not advertised by Wayland")]
    OutputNotFound(String),
    #[error("output {0:?} has no usable logical size")]
    OutputHasNoSize(String),
    #[error("overlay buffer dimensions overflow Wayland's signed integer range")]
    BufferDimensionsOverflow,
    #[error("selected item {selected} is outside {item_count} items")]
    SelectionOutOfRange { selected: usize, item_count: usize },
    #[error("the overlay menu path does not resolve to a branch ring")]
    InvalidMenuPath,
    #[error(
        "ring generation {actual} must be greater than current generation {current} for invocation {invocation_id}"
    )]
    StaleRingGeneration {
        invocation_id: u64,
        current: u64,
        actual: u64,
    },
    #[error("failed to prepare or draw overlay labels")]
    LabelRenderer(#[from] LabelRendererError),
    #[error("overlay invocation {actual} does not match active invocation {expected}")]
    InvocationMismatch { expected: u64, actual: u64 },
    #[error("egui rendering failed: {0}")]
    Paint(#[from] crate::egui_shm::PaintError),
    #[error("overlay invocation {actual} is not active")]
    NoActiveInvocation { actual: u64 },
}

pub(crate) struct Overlay {
    display: wl_display::WlDisplay,
    egui_renderer: egui_renderer::EguiRenderer,
    compositor: CompositorState,
    layer_shell: OverlayShell,
    retain_hidden_surfaces: bool,
    presentation_time: PresentationTimeState,
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    shm: Shm,
    viewporter: SimpleGlobal<WpViewporter, 1>,
    pool: SlotPool,
    labels: PreparedRingCache,
    config: Option<OverlayConfig>,
    surface: Option<SurfaceState>,
    blockers: Vec<BlockerSurface>,
    hidden_presentation: Option<(u64, PresentationMetadata)>,
    pointers: Vec<OverlayPointer>,
    keyboards: Vec<(wl_seat::WlSeat, wl_keyboard::WlKeyboard)>,
    shortcut_manager: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
    shortcut_inhibitors: Vec<(wl_surface::WlSurface, ShortcutInhibitor)>,
    failure: Option<OverlayError>,
}

struct OverlayPointer {
    seat: wl_seat::WlSeat,
    themed: ThemedPointer,
    focus: Option<wl_surface::WlSurface>,
}

// Destruction is a protocol request, not just dropping a Rust proxy. Keep it
// tied to the surface/input lifetime, including error and cancellation paths.
struct ShortcutInhibitor(ZwpKeyboardShortcutsInhibitorV1);
impl Drop for ShortcutInhibitor {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

// These flags represent independent Wayland protocol facts, not one combined
// application state, so keeping them explicit makes event-order checks clear.
#[allow(clippy::struct_excessive_bools)]
struct SurfaceState {
    layer: OverlaySurface,
    output: wl_output::WlOutput,
    output_name: String,
    logical_origin: Option<(i32, i32)>,
    fallback_size: Option<(u32, u32)>,
    scale: i32,
    logical_size: Option<(u32, u32)>,
    buffers: [Option<Buffer>; 2],
    selected: Option<usize>,
    configured: bool,
    dirty: bool,
    frame_pending: bool,
    first_frame_emitted: bool,
    first_frame_retries: u8,
    mode: SurfaceMode,
    input_probe: Option<InputProbe>,
    content_invocation: Option<u64>,
    content_ring_generation: Option<u64>,
    // Each slot holds its own previous frame. The compositor needs the
    // union with the last submitted frame, which can be in the other slot.
    slot_damage: [DamageRect; 2],
    current_damage: Option<DamageRect>,
    presentation_feedbacks: Vec<PendingPresentationFeedback>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum InputProbe {
    NeedsBuffer,
    NeedsInput,
    Mapped,
}

struct InputProbeSync(u64);

struct PreparedRingCache {
    renderer: LabelRenderer,
    entries: Vec<PreparedMenuLabels>,
}

impl PreparedRingCache {
    fn get_or_prepare(
        &mut self,
        menu: &Arc<MenuSnapshot>,
        path: &[String],
        scale: i32,
        file_labels: &FileLabels,
    ) -> Result<&PreparedMenuLabels, LabelRendererError> {
        if let Some(index) = self.entries.iter().position(|prepared| {
            prepared.scale == scale
                && prepared.path == path
                && Arc::ptr_eq(&prepared.menu, menu)
                && &prepared.file_labels == file_labels
        }) {
            return Ok(&self.entries[index]);
        }
        let prepared =
            prepare_menu_labels_with_selection(&mut self.renderer, menu, path, scale, file_labels)?;
        if self.entries.len() == MAX_PREPARED_RING_CACHE {
            self.entries.remove(0);
        }
        self.entries.push(prepared);
        Ok(self.entries.last().expect("just inserted prepared ring"))
    }
}

// Keep secondary drawing storage separate from the warm primary pool.
// SlotPool recycles slots but never shrinks its mapping when buffers drop.
struct SecondaryDrawing {
    size: (i32, i32),
    buffers: [Buffer; 2],
    pool: SlotPool,
}

impl SecondaryDrawing {
    fn new(shm: &Shm, width: i32, height: i32, stride: i32) -> Result<Self, OverlayError> {
        let mut pool = SlotPool::new(1, shm)?;
        let (first, _) = pool.create_buffer(width, height, stride, wl_shm::Format::Argb8888)?;
        let (second, _) = pool.create_buffer(width, height, stride, wl_shm::Format::Argb8888)?;
        Ok(Self {
            size: (width, height),
            buffers: [first, second],
            pool,
        })
    }
}

/// A secondary output surface: modal input plus the continuation of the menu.
/// The one-pixel transparent buffer is retained for hiding without waiting for
/// a drawing buffer to become available.
struct BlockerSurface {
    layer: OverlaySurface,
    viewport: WpViewport,
    output: wl_output::WlOutput,
    output_name: String,
    logical_origin: Option<(i32, i32)>,
    fallback_size: Option<(u32, u32)>,
    logical_size: Option<(u32, u32)>,
    buffer: Option<Buffer>,
    drawing: Option<SecondaryDrawing>,
    renderer: egui_renderer::EguiRenderer,
    hidden_feedback: Option<wp_presentation_feedback::WpPresentationFeedback>,
    configured: bool,
    mapped: bool,
    input_mode: BlockerInputMode,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SurfaceMode {
    Active,
    Hiding { invocation_id: u64 },
    WarmIdle,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BlockerInputMode {
    Active,
    DeactivationPending,
    Inactive,
}

impl BlockerInputMode {
    const fn from_active(active: bool) -> Self {
        if active { Self::Active } else { Self::Inactive }
    }

    const fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }

    const fn captures_input(self) -> bool {
        !matches!(self, Self::Inactive)
    }

    fn prepare_deactivation(&mut self) {
        if *self == Self::Active {
            *self = Self::DeactivationPending;
        }
    }

    fn commit_deactivation(&mut self) -> bool {
        if *self != Self::DeactivationPending {
            return false;
        }
        *self = Self::Inactive;
        true
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HideReleaseStage {
    CaptureHeld,
    TargetCommitted,
    AllCommitted,
}

impl HideReleaseStage {
    fn record_target_commit(&mut self) {
        debug_assert_eq!(*self, Self::CaptureHeld);
        *self = Self::TargetCommitted;
    }

    fn record_blocker_commits(&mut self) {
        debug_assert_eq!(*self, Self::TargetCommitted);
        *self = Self::AllCommitted;
    }

    const fn may_emit_hidden(self) -> bool {
        matches!(self, Self::AllCommitted)
    }
}

struct PendingPresentationFeedback {
    proxy: wp_presentation_feedback::WpPresentationFeedback,
    invocation_id: u64,
    purpose: PresentationFeedbackPurpose,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PresentationFeedbackPurpose {
    FirstFrame,
    Ring { generation: u64 },
    Hidden,
}

impl Overlay {
    /// Bind all globals once for the lifetime of the daemon.
    pub(crate) fn bind(
        globals: &GlobalList,
        qh: &QueueHandle<Daemon>,
        connection: &Connection,
    ) -> Result<Self, OverlayError> {
        let compositor =
            CompositorState::bind(globals, qh).map_err(OverlayError::BindCompositor)?;
        let layer_shell =
            OverlayShell::bind(globals, qh, connection).map_err(OverlayError::NativeShell)?;
        // KWin keeps the active layer window until it unmaps, even after its
        // keyboard interactivity becomes None. A cold hide restores native
        // focus so the next invocation sees the original application again.
        let retain_hidden_surfaces = !layer_shell.is_gnome()
            && !globals.contents().with_list(|list| {
                list.iter()
                    .any(|global| global.interface == "org_kde_plasma_shell")
            });
        let shm = Shm::bind(globals, qh).map_err(OverlayError::BindShm)?;
        let viewporter = SimpleGlobal::<WpViewporter, 1>::bind(globals, qh)
            .map_err(OverlayError::BindViewporter)?;
        let has_presentation = globals.contents().with_list(|globals| {
            globals.iter().any(|global| {
                global.interface == wp_presentation::WpPresentation::interface().name
                    && global.version >= 1
            })
        });
        if !has_presentation {
            return Err(OverlayError::MissingPresentation);
        }
        let presentation_time = PresentationTimeState::bind(globals, qh);
        let pool = SlotPool::new(1, &shm)?;
        Ok(Self {
            display: connection.display(),
            compositor,
            layer_shell,
            retain_hidden_surfaces,
            presentation_time,
            registry_state: RegistryState::new(globals),
            output_state: OutputState::new(globals, qh),
            seat_state: SeatState::new(globals, qh),
            shm,
            viewporter,
            pool,
            labels: PreparedRingCache {
                renderer: LabelRenderer::from_env()?,
                entries: Vec::new(),
            },
            egui_renderer: egui_renderer::EguiRenderer::default(),
            config: None,
            surface: None,
            blockers: Vec::new(),
            hidden_presentation: None,
            pointers: Vec::new(),
            keyboards: Vec::new(),
            shortcut_manager: globals.bind(qh, 1..=1, ()).ok(),
            shortcut_inhibitors: Vec::new(),
            failure: None,
        })
    }

    /// Create a new surface from output information cached during startup dispatch.
    pub(crate) fn show(
        &mut self,
        qh: &QueueHandle<Daemon>,
        config: OverlayConfig,
    ) -> Result<OverlayShowOutcome, OverlayError> {
        self.hidden_presentation = None;
        self.egui_renderer.begin();
        validate_config(&config)?;
        self.failure = None;
        let target = self.output_state.outputs().find_map(|output| {
            let info = self.output_state.info(&output)?;
            (info.name.as_deref() == Some(config.output_name.as_str())).then_some((output, info))
        });
        let (output, info) =
            target.ok_or_else(|| OverlayError::OutputNotFound(config.output_name.clone()))?;
        if self
            .labels
            .entries
            .first()
            .is_some_and(|prepared| !Arc::ptr_eq(&prepared.menu, &config.menu))
        {
            self.labels.entries.clear();
        }
        // The input probe is transparent. Shape only the wheel we actually reveal.
        if !config.discover_input {
            self.labels.get_or_prepare(
                &config.menu,
                &config.path,
                info.scale_factor.max(1),
                &config.file_labels,
            )?;
        }
        let outcome = self.warm_reuse_outcome(&output, &info);
        if outcome.same_output && outcome.configure_reused && outcome.buffers_reused {
            let input_probe = config.discover_input.then_some(InputProbe::NeedsInput);
            self.config = Some(config);
            if let Some(surface) = self.surface.as_mut() {
                surface.mode = SurfaceMode::Active;
                surface.input_probe = input_probe;
                surface.logical_origin = info.logical_position;
                surface.selected = None;
                surface.dirty = true;
                surface.first_frame_emitted = false;
                surface.first_frame_retries = 0;
                surface.content_invocation = None;
                surface.content_ring_generation = None;
                surface.presentation_feedbacks.clear();
                surface
                    .layer
                    .set_keyboard_interactivity(modal_keyboard_interactivity(true));
            }
            if let Err(error) = self.reconcile_blockers(qh, &output, true) {
                self.config = None;
                self.unmap_and_drop_surface();
                return Err(error);
            }
            self.refresh_shortcut_inhibitors(qh);
            if let Err(error) = self.render_if_ready(qh) {
                self.config = None;
                self.unmap_and_drop_surface();
                return Err(error);
            }
            return Ok(outcome);
        }

        self.config = None;
        self.unmap_and_drop_surface();
        let output_name = config.output_name.clone();
        self.config = Some(config);
        self.open_surface(qh, output.clone(), &info, output_name)?;
        if let Err(error) = self.reconcile_blockers(qh, &output, true) {
            self.config = None;
            self.unmap_and_drop_surface();
            return Err(error);
        }
        Ok(outcome)
    }

    pub(crate) fn is_visible(&self) -> bool {
        let Some(invocation_id) = self.config.as_ref().map(|config| config.invocation_id) else {
            return false;
        };
        self.surface.as_ref().is_some_and(|surface| {
            surface.configured
                && surface.mode == SurfaceMode::Active
                && surface.content_invocation == Some(invocation_id)
        })
    }

    pub(crate) fn supports_input_probe(&self) -> bool {
        !self.layer_shell.is_gnome()
    }

    pub(crate) fn has_input_probe(&self, invocation_id: u64) -> bool {
        self.config
            .as_ref()
            .is_some_and(|config| config.invocation_id == invocation_id)
            && self.surface.as_ref().is_some_and(|surface| {
                surface.mode == SurfaceMode::Active && surface.input_probe.is_some()
            })
    }

    pub(crate) fn reveal_input_probe(
        &mut self,
        qh: &QueueHandle<Daemon>,
        invocation_id: u64,
    ) -> Result<(), OverlayError> {
        if self.has_input_probe(invocation_id) {
            if let Some(surface) = &mut self.surface {
                surface.input_probe = None;
            }
            self.egui_renderer.begin();
            self.render_if_ready(qh)?;
        }
        Ok(())
    }

    pub(crate) fn capture_context(
        &self,
        needs_window: bool,
    ) -> Result<
        (
            crate::hyprland::PointerSnapshot,
            Option<crate::hyprland::ActiveWindow>,
        ),
        String,
    > {
        self.layer_shell.capture(needs_window)
    }

    pub(crate) fn maintenance_timeout(&self) -> Option<std::time::Duration> {
        self.layer_shell.is_gnome().then(|| {
            let pending = self.surface.as_ref().is_some_and(|s| !s.layer.is_ready())
                || self.blockers.iter().any(|s| !s.layer.is_ready());
            std::time::Duration::from_millis(if pending { 16 } else { 500 })
        })
    }

    pub(crate) fn maintain(&mut self, qh: &QueueHandle<Daemon>) -> Result<bool, OverlayError> {
        if self
            .layer_shell
            .check()
            .map_err(OverlayError::NativeShell)?
        {
            return Ok(true);
        }
        if !self.layer_shell.is_gnome() {
            return Ok(false);
        }
        let mut changed = false;
        for blocker in &self.blockers {
            if !blocker.layer.is_ready()
                && blocker
                    .layer
                    .poll_ready()
                    .map_err(OverlayError::NativeShell)?
            {
                if blocker.input_mode.is_active() {
                    blocker.layer.wl_surface().set_input_region(None);
                    blocker.layer.commit();
                }
                changed = true;
            }
        }
        if let Some(surface) = &self.surface
            && !surface.layer.is_ready()
            && surface
                .layer
                .poll_ready()
                .map_err(OverlayError::NativeShell)?
        {
            changed = true;
        }
        if changed {
            self.render_if_ready(qh)?;
        }
        Ok(false)
    }

    pub(crate) fn set_pointer(&mut self, position: Point, dragging: bool) {
        self.egui_renderer.set_pointer(Some(position), dragging);
        if let Some(surface) = self.surface.as_mut() {
            surface.dirty = true;
        }
    }

    pub(crate) fn clear_pointer(&mut self) {
        self.egui_renderer.set_pointer(None, false);
        if let Some(surface) = self.surface.as_mut() {
            surface.dirty = true;
        }
    }

    pub(crate) fn set_selected(
        &mut self,
        qh: &QueueHandle<Daemon>,
        invocation_id: u64,
        selected: Option<usize>,
    ) -> Result<(), OverlayError> {
        let config = self
            .config
            .as_ref()
            .ok_or(OverlayError::NoActiveInvocation {
                actual: invocation_id,
            })?;
        if invocation_id != config.invocation_id {
            return Err(OverlayError::InvocationMismatch {
                expected: config.invocation_id,
                actual: invocation_id,
            });
        }
        if let Some(selected) = selected {
            let item_count = config.item_count().ok_or(OverlayError::InvalidMenuPath)?;
            if selected >= item_count {
                return Err(OverlayError::SelectionOutOfRange {
                    selected,
                    item_count,
                });
            }
        }
        let Some(surface) = self.surface.as_mut() else {
            return Ok(());
        };
        if surface.selected == selected && !surface.dirty {
            return Ok(());
        }
        surface.selected = selected;
        surface.dirty = true;
        self.render_if_ready(qh)
    }

    /// Replace the visible ring within one invocation and request proof that it was presented.
    pub(crate) fn set_ring(
        &mut self,
        qh: &QueueHandle<Daemon>,
        invocation_id: u64,
        generation: u64,
        path: &[String],
        center: Point,
        parents: &[Point],
    ) -> Result<(), OverlayError> {
        let config = self
            .config
            .as_mut()
            .ok_or(OverlayError::NoActiveInvocation {
                actual: invocation_id,
            })?;
        if invocation_id != config.invocation_id {
            return Err(OverlayError::InvocationMismatch {
                expected: config.invocation_id,
                actual: invocation_id,
            });
        }
        if generation <= config.ring_generation {
            return Err(OverlayError::StaleRingGeneration {
                invocation_id,
                current: config.ring_generation,
                actual: generation,
            });
        }
        if menu_ring(&config.menu, path).is_none() {
            return Err(OverlayError::InvalidMenuPath);
        }
        let scale = self.surface.as_ref().map_or(1, |surface| surface.scale);
        self.labels
            .get_or_prepare(&config.menu, path, scale, &config.file_labels)?;
        config.origin = center;
        self.egui_renderer.set_parents(parents);
        config.path = path.to_vec();
        config.ring_generation = generation;
        let Some(surface) = self
            .surface
            .as_mut()
            .filter(|surface| surface.mode == SurfaceMode::Active)
        else {
            return Err(OverlayError::RingSurfaceNotReady {
                invocation_id,
                generation,
            });
        };
        surface.selected = None;
        surface.dirty = true;
        self.render_if_ready(qh)
    }

    /// Keep the current surface and Wayland drag offer through a file-menu change.
    pub(crate) fn replace_file_ring(
        &mut self,
        qh: &QueueHandle<Daemon>,
        invocation_id: u64,
        generation: u64,
        menu: Arc<MenuSnapshot>,
        center: Point,
        file_labels: FileLabels,
    ) -> Result<(), OverlayError> {
        let config = self
            .config
            .as_mut()
            .ok_or(OverlayError::NoActiveInvocation {
                actual: invocation_id,
            })?;
        if config.invocation_id != invocation_id {
            return Err(OverlayError::InvocationMismatch {
                expected: config.invocation_id,
                actual: invocation_id,
            });
        }
        config.menu = menu;
        config.file_labels = file_labels;
        self.set_ring(qh, invocation_id, generation, &[], center, &[])?;
        self.reveal_input_probe(qh, invocation_id)
    }

    /// Disable input immediately, then wait for compositor proof that visible content is gone.
    pub(crate) fn hide(
        &mut self,
        qh: &QueueHandle<Daemon>,
        invocation_id: u64,
    ) -> Result<OverlayHideOutcome, OverlayError> {
        let pending_hide = self
            .surface
            .as_ref()
            .and_then(|surface| match surface.mode {
                SurfaceMode::Hiding { invocation_id } => Some(invocation_id),
                SurfaceMode::Active | SurfaceMode::WarmIdle => None,
            });
        if let Some(pending_invocation) = pending_hide {
            return if pending_invocation == invocation_id {
                Ok(OverlayHideOutcome::AwaitingPresentation)
            } else {
                let error = OverlayError::InvocationMismatch {
                    expected: pending_invocation,
                    actual: invocation_id,
                };
                self.config = None;
                self.unmap_and_drop_surface();
                Err(error)
            };
        }

        let active_invocation = self.config.as_ref().map(|config| config.invocation_id);
        match active_invocation {
            Some(active_invocation) if active_invocation != invocation_id => {
                let error = OverlayError::InvocationMismatch {
                    expected: active_invocation,
                    actual: invocation_id,
                };
                self.config = None;
                self.unmap_and_drop_surface();
                return Err(error);
            }
            None => {
                let error = OverlayError::NoActiveInvocation {
                    actual: invocation_id,
                };
                self.unmap_and_drop_surface();
                return Err(error);
            }
            Some(_) => {}
        }

        let content_invocation = self
            .surface
            .as_ref()
            .and_then(|surface| surface.content_invocation);
        if let Some(actual) = content_invocation
            && actual != invocation_id
        {
            self.config = None;
            self.unmap_and_drop_surface();
            return Err(OverlayError::SurfaceContentMismatch {
                expected: invocation_id,
                actual,
            });
        }

        self.config = None;
        if !hide_requires_presentation(content_invocation, invocation_id) {
            // No buffer carrying this invocation was ever submitted, so there is
            // no old menu content whose disappearance needs presentation proof.
            self.unmap_and_drop_surface();
            return Ok(OverlayHideOutcome::NoVisibleContent);
        }

        let empty_region = match Region::new(&self.compositor) {
            Ok(region) => region,
            Err(error) => {
                self.unmap_and_drop_surface();
                return Err(OverlayError::CreateInputRegion(error));
            }
        };
        let Some(surface) = self.surface.as_mut() else {
            self.unmap_and_drop_surface();
            return Err(OverlayError::HideSurfaceNotReady { invocation_id });
        };
        surface.mode = SurfaceMode::Hiding { invocation_id };
        surface.selected = None;
        surface.dirty = false;
        surface.first_frame_emitted = false;
        surface.presentation_feedbacks.clear();
        // Prepare blocker deactivation as pending surface state without
        // committing it. Every output keeps intercepting input until the
        // transparent frames on every output are proven presented.
        if let Err(error) = self.hide_secondary_outputs(qh) {
            self.unmap_and_drop_surface();
            return Err(error);
        }
        self.prepare_blocker_deactivation(&empty_region);

        if let Err(error) = self.submit_hidden_buffer_if_ready(qh, invocation_id) {
            self.unmap_and_drop_surface();
            return Err(error);
        }
        Ok(OverlayHideOutcome::AwaitingPresentation)
    }

    pub(crate) fn take_error(&mut self) -> Option<OverlayError> {
        self.failure.take()
    }

    /// Force a cold, non-interactive teardown for shutdown and hide-failure recovery.
    pub(crate) fn force_teardown(&mut self) {
        self.config = None;
        self.unmap_and_drop_surface();
    }

    fn warm_reuse_outcome(
        &self,
        output: &wl_output::WlOutput,
        info: &OutputInfo,
    ) -> OverlayShowOutcome {
        let Some(surface) = self.surface.as_ref() else {
            return OverlayShowOutcome::cold();
        };
        let same_output = &surface.output == output;
        let configure_reused = same_output
            && surface.mode == SurfaceMode::WarmIdle
            && surface.configured
            && surface.logical_size.is_some()
            && surface.scale == info.scale_factor.max(1)
            && surface.fallback_size == fallback_logical_size(info);
        let buffers_reused = configure_reused && buffers_match_surface_dimensions(surface);
        let ready_to_render = buffers_reused
            && !surface.frame_pending
            && surface
                .buffers
                .iter()
                .any(|buffer| buffer_is_available(buffer.as_ref()))
            && self.blockers_cover_outputs(output);
        OverlayShowOutcome {
            same_output,
            configure_reused,
            buffers_reused,
            ready_to_render,
        }
    }

    fn blockers_cover_outputs(&self, target: &wl_output::WlOutput) -> bool {
        let expected_count = self
            .output_state
            .outputs()
            .filter(|output| output != target)
            .count();
        expected_count == self.blockers.len()
            && self
                .output_state
                .outputs()
                .filter(|output| output != target)
                .all(|output| {
                    self.blockers.iter().any(|blocker| {
                        blocker.output == output
                            && blocker.configured
                            && blocker.mapped
                            && blocker.layer.is_ready()
                    })
                })
    }

    fn modal_input_ready(&self) -> bool {
        let Some(target) = self.surface.as_ref().map(|surface| &surface.output) else {
            return false;
        };
        self.blockers_cover_outputs(target)
            && self
                .blockers
                .iter()
                .all(|blocker| blocker.input_mode.is_active())
    }

    fn reconcile_blockers(
        &mut self,
        qh: &QueueHandle<Daemon>,
        target: &wl_output::WlOutput,
        input_active: bool,
    ) -> Result<(), OverlayError> {
        let outputs: Vec<_> = self.output_state.outputs().collect();
        let mut retained = Vec::with_capacity(self.blockers.len());
        for blocker in self.blockers.drain(..) {
            if blocker.output == *target || !outputs.iter().any(|output| output == &blocker.output)
            {
                unmap_blocker(&self.compositor, &blocker);
            } else {
                retained.push(blocker);
            }
        }
        self.blockers = retained;

        for output in outputs.iter().filter(|output| *output != target) {
            if self
                .blockers
                .iter()
                .any(|blocker| &blocker.output == output)
            {
                continue;
            }
            let info = self.output_state.info(output);
            self.open_blocker(qh, output.clone(), info.as_ref(), input_active)?;
        }

        let empty_region = if input_active {
            None
        } else {
            Some(Region::new(&self.compositor).map_err(OverlayError::CreateInputRegion)?)
        };
        for blocker in &mut self.blockers {
            if let Some(info) = self.output_state.info(&blocker.output) {
                blocker.logical_origin = info.logical_position;
                blocker.fallback_size = fallback_logical_size(&info);
                blocker.output_name = info.name.unwrap_or_else(|| format!("output-{}", info.id));
            }
            blocker.input_mode = BlockerInputMode::from_active(input_active);
            if !blocker.mapped {
                continue;
            }
            if let Some(empty_region) = empty_region.as_ref() {
                blocker
                    .layer
                    .wl_surface()
                    .set_input_region(Some(empty_region.wl_region()));
            } else {
                blocker.layer.wl_surface().set_input_region(None);
            }
            // Hyprland routes pointer input globally through its set of
            // Exclusive layer surfaces. Every per-output modal surface must
            // join that set, otherwise a blocker on another output can still
            // let buttons reach an application below it.
            blocker
                .layer
                .set_keyboard_interactivity(modal_keyboard_interactivity(input_active));
            blocker.layer.commit();
        }
        Ok(())
    }

    fn open_blocker(
        &mut self,
        qh: &QueueHandle<Daemon>,
        output: wl_output::WlOutput,
        info: Option<&OutputInfo>,
        input_active: bool,
    ) -> Result<(), OverlayError> {
        let wl_surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(
            qh,
            wl_surface,
            Layer::Overlay,
            Some("swirl-blocker"),
            Some(&output),
        );
        let viewport = self
            .viewporter
            .get()
            .map_err(OverlayError::Viewporter)?
            .get_viewport(layer.wl_surface(), qh, ());
        layer.set_anchor(Anchor::TOP | Anchor::RIGHT | Anchor::BOTTOM | Anchor::LEFT);
        layer.set_size(0, 0);
        layer
            .set_geometry(
                info.and_then(|i| i.logical_position),
                info.and_then(fallback_logical_size),
            )
            .map_err(OverlayError::NativeShell)?;
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(modal_keyboard_interactivity(input_active));
        let output_name = info
            .and_then(|info| info.name.clone())
            .unwrap_or_else(|| format!("output-{}", output.id().protocol_id()));
        self.blockers.push(BlockerSurface {
            layer: layer.clone(),
            viewport,
            output,
            output_name,
            logical_origin: info.and_then(|info| info.logical_position),
            fallback_size: info.and_then(fallback_logical_size),
            logical_size: None,
            buffer: None,
            drawing: None,
            renderer: egui_renderer::EguiRenderer::default(),
            hidden_feedback: None,
            configured: false,
            mapped: false,
            input_mode: BlockerInputMode::from_active(input_active),
        });
        self.refresh_shortcut_inhibitors(qh);
        layer.poll_ready().map_err(OverlayError::NativeShell)?;
        layer.commit();
        Ok(())
    }

    fn configure_blocker(
        &mut self,
        qh: &QueueHandle<Daemon>,
        layer: &wl_surface::WlSurface,
        new_size: (u32, u32),
    ) -> Result<bool, OverlayError> {
        let Some(index) = self
            .blockers
            .iter()
            .position(|blocker| blocker.layer.wl_surface() == layer)
        else {
            return Ok(false);
        };
        let output_name = self.blockers[index].output_name.clone();
        if self.blockers[index].input_mode == BlockerInputMode::DeactivationPending {
            return Err(OverlayError::BlockerReconfiguredWhileHiding { output_name });
        }
        let logical_size =
            resolve_configure_size(new_size, self.blockers[index].fallback_size, output_name)?;
        let destination_width =
            i32::try_from(logical_size.0).map_err(|_| OverlayError::BufferDimensionsOverflow)?;
        let destination_height =
            i32::try_from(logical_size.1).map_err(|_| OverlayError::BufferDimensionsOverflow)?;
        let input_active =
            self.blockers[index].input_mode.is_active() && self.blockers[index].layer.is_ready();
        let empty_region = if input_active {
            None
        } else {
            Some(Region::new(&self.compositor).map_err(OverlayError::CreateInputRegion)?)
        };
        let layer = self.blockers[index].layer.clone();
        let wl_surface = layer.wl_surface().clone();
        self.blockers[index]
            .viewport
            .set_destination(destination_width, destination_height);
        if let Some(empty_region) = empty_region.as_ref() {
            wl_surface.set_input_region(Some(empty_region.wl_region()));
        } else {
            wl_surface.set_input_region(None);
        }
        if self.blockers[index].buffer.is_none() {
            let (buffer, canvas) =
                self.pool
                    .create_buffer(1, 1, BYTES_PER_PIXEL, wl_shm::Format::Argb8888)?;
            canvas.fill(0);
            wl_surface.damage_buffer(0, 0, 1, 1);
            buffer.attach_to(&wl_surface)?;
            self.blockers[index].buffer = Some(buffer);
        }
        layer.commit();
        self.blockers[index].logical_size = Some(logical_size);
        self.blockers[index].configured = true;
        self.blockers[index].mapped = true;
        #[cfg(feature = "gnome")]
        layer.mark_bootstrapped();
        if let Some(surface) = self.surface.as_mut() {
            surface.dirty = true;
        }
        self.render_if_ready(qh)?;
        Ok(true)
    }

    fn prepare_blocker_deactivation(&mut self, empty_region: &Region) {
        for blocker in &mut self.blockers {
            blocker
                .layer
                .wl_surface()
                .set_input_region(Some(empty_region.wl_region()));
            blocker
                .layer
                .set_keyboard_interactivity(modal_keyboard_interactivity(false));
            blocker.input_mode.prepare_deactivation();
        }
    }

    fn commit_blocker_deactivation(&mut self) {
        for blocker in &mut self.blockers {
            if blocker.input_mode != BlockerInputMode::DeactivationPending {
                continue;
            }
            blocker.layer.commit();
            // The compositor has presented the transparent pixel on every
            // output. Retain that pixel and the layer for the next opening.
            blocker.drawing = None;
            let transitioned = blocker.input_mode.commit_deactivation();
            debug_assert!(transitioned);
        }
    }

    fn commit_hidden_input_release(&mut self, invocation_id: u64) -> Result<(), OverlayError> {
        let Some(surface) = self.surface.as_ref() else {
            return Err(OverlayError::HideSurfaceNotReady { invocation_id });
        };
        if surface.mode != (SurfaceMode::Hiding { invocation_id }) {
            return Err(OverlayError::NoActiveInvocation {
                actual: invocation_id,
            });
        }
        let empty_region =
            Region::new(&self.compositor).map_err(OverlayError::CreateInputRegion)?;
        let layer = surface.layer.clone();
        layer
            .wl_surface()
            .set_input_region(Some(empty_region.wl_region()));
        layer.set_keyboard_interactivity(modal_keyboard_interactivity(false));
        let mut release_stage = HideReleaseStage::CaptureHeld;
        // Target release is committed first. Blocker input state was prepared
        // during hide(), so each following commit applies its release. The
        // runtime's post-event display sync proves this whole request sequence.
        layer.commit();
        release_stage.record_target_commit();
        self.commit_blocker_deactivation();
        release_stage.record_blocker_commits();
        self.shortcut_inhibitors.clear();
        debug_assert!(release_stage.may_emit_hidden());

        let Some(surface) = self.surface.as_mut() else {
            return Err(OverlayError::HideSurfaceNotReady { invocation_id });
        };
        surface.mode = SurfaceMode::WarmIdle;
        surface.selected = None;
        surface.dirty = false;
        surface.first_frame_emitted = false;
        surface.content_invocation = None;
        surface.content_ring_generation = None;
        surface.current_damage = None;
        surface.presentation_feedbacks.clear();
        // Native xdg windows and KWin layers must unmap to restore the
        // previous application's focus. Other layer hosts retain warm reuse.
        if !self.retain_hidden_surfaces {
            self.unmap_and_drop_surface();
        }
        Ok(())
    }

    fn submit_hidden_buffer_if_ready(
        &mut self,
        qh: &QueueHandle<Daemon>,
        invocation_id: u64,
    ) -> Result<(), OverlayError> {
        let Some(surface) = self.surface.as_ref() else {
            return Err(OverlayError::HideSurfaceNotReady { invocation_id });
        };
        if surface.mode != (SurfaceMode::Hiding { invocation_id }) {
            return Err(OverlayError::NoActiveInvocation {
                actual: invocation_id,
            });
        }
        if self.hidden_presentation.is_some() {
            return Ok(());
        }
        if surface.presentation_feedbacks.iter().any(|pending| {
            pending.invocation_id == invocation_id
                && pending.purpose == PresentationFeedbackPurpose::Hidden
        }) {
            return Ok(());
        }
        if !surface.configured || !buffers_match_surface_dimensions(surface) {
            return Err(OverlayError::HideSurfaceNotReady { invocation_id });
        }
        let layer = surface.layer.clone();
        let wl_surface = layer.wl_surface().clone();
        let Some(current_damage) = surface.current_damage else {
            return Err(OverlayError::HideSurfaceNotReady { invocation_id });
        };
        let available = surface
            .buffers
            .iter()
            .position(|buffer| buffer_is_available(buffer.as_ref()));
        let Some(index) = available else {
            if let Some(surface) = self.surface.as_mut()
                && !surface.frame_pending
            {
                wl_surface.frame(qh, FrameCallbackData(wl_surface.clone()));
                surface.frame_pending = true;
                layer.commit();
            }
            return Ok(());
        };

        let Some(surface) = self.surface.as_mut() else {
            return Err(OverlayError::HideSurfaceNotReady { invocation_id });
        };
        let Some(buffer) = surface.buffers[index].as_ref() else {
            return Err(OverlayError::HideSurfaceNotReady { invocation_id });
        };
        let Some(canvas) = buffer.canvas(&mut self.pool) else {
            return Err(OverlayError::HideSurfaceNotReady { invocation_id });
        };
        let stride =
            usize::try_from(buffer.stride()).map_err(|_| OverlayError::BufferDimensionsOverflow)?;
        std::mem::take(&mut surface.slot_damage[index]).clear(canvas, stride);
        wl_surface.damage_buffer(
            current_damage.x,
            current_damage.y,
            current_damage.width,
            current_damage.height,
        );
        let feedback = self
            .presentation_time
            .feedback(&wl_surface, qh)
            .map_err(OverlayError::PresentationFeedback)?;
        // Keep full pointer interception and exclusive keyboard focus while
        // this transparent frame is submitted and presented. Input release is
        // committed only from the matching presentation callback.
        buffer.attach_to(&wl_surface)?;
        surface
            .presentation_feedbacks
            .push(PendingPresentationFeedback {
                proxy: feedback,
                invocation_id,
                purpose: PresentationFeedbackPurpose::Hidden,
            });
        layer.commit();

        surface.content_invocation = None;
        surface.content_ring_generation = None;
        surface.current_damage = None;
        Ok(())
    }

    /// Unmap before releasing the role. A null layer-shell buffer forces a future configure.
    fn unmap_and_drop_surface(&mut self) {
        self.hidden_presentation = None;
        self.shortcut_inhibitors.clear();
        for blocker in self.blockers.drain(..) {
            unmap_blocker(&self.compositor, &blocker);
        }
        if let Some(surface) = self.surface.take() {
            let wl_surface = surface.layer.wl_surface();
            if let Ok(empty_region) = Region::new(&self.compositor) {
                wl_surface.set_input_region(Some(empty_region.wl_region()));
            }
            surface
                .layer
                .set_keyboard_interactivity(modal_keyboard_interactivity(false));
            wl_surface.attach(None, 0, 0);
            surface.layer.commit();
        }
    }

    fn invalidate_nonactive_surface(
        &mut self,
        wl_surface: &wl_surface::WlSurface,
    ) -> Vec<OverlayEvent> {
        if let Some(index) = self
            .blockers
            .iter()
            .position(|blocker| blocker.layer.wl_surface() == wl_surface)
        {
            let blocker = self.blockers.swap_remove(index);
            let event = if blocker.input_mode.captures_input() {
                self.surface.as_ref().and_then(|surface| {
                    interruption_event(
                        surface.mode,
                        self.config.as_ref().map(|config| config.invocation_id),
                    )
                })
            } else {
                None
            };
            unmap_blocker(&self.compositor, &blocker);
            if let Some(event) = event {
                self.config = None;
                self.unmap_and_drop_surface();
                return vec![event];
            }
            return Vec::new();
        }
        let Some(surface) = self.surface.as_ref() else {
            return Vec::new();
        };
        if surface.layer.wl_surface() != wl_surface || surface.mode == SurfaceMode::Active {
            return Vec::new();
        }
        let event = interruption_event(
            surface.mode,
            self.config.as_ref().map(|config| config.invocation_id),
        );
        self.config = None;
        self.unmap_and_drop_surface();
        event.into_iter().collect()
    }

    fn output_changed(
        &mut self,
        qh: &QueueHandle<Daemon>,
        output: &wl_output::WlOutput,
    ) -> Result<Vec<OverlayEvent>, OverlayError> {
        if let Some(mode) = self.surface.as_ref().map(|surface| surface.mode)
            && mode != SurfaceMode::WarmIdle
        {
            let event = output_change_interruption(
                mode,
                self.config.as_ref().map(|config| config.invocation_id),
            );
            self.config = None;
            self.unmap_and_drop_surface();
            return Ok(event.into_iter().collect());
        }
        let Some(info) = self.output_state.info(output) else {
            return Ok(Vec::new());
        };
        if let Some(surface) = self
            .surface
            .as_ref()
            .filter(|surface| &surface.output == output && surface.mode != SurfaceMode::Active)
        {
            let event = interruption_event(
                surface.mode,
                self.config.as_ref().map(|config| config.invocation_id),
            );
            self.config = None;
            self.unmap_and_drop_surface();
            return Ok(event.into_iter().collect());
        }
        if self
            .surface
            .as_ref()
            .is_some_and(|surface| &surface.output == output)
        {
            let next_scale = info.scale_factor.max(1);
            let needs_buffers = self
                .surface
                .as_ref()
                .is_some_and(|surface| surface.scale != next_scale && surface.configured);
            if let Some(surface) = self.surface.as_mut() {
                surface.fallback_size = fallback_logical_size(&info);
                surface.logical_origin = info.logical_position;
                if surface.scale != next_scale {
                    surface.scale = next_scale;
                    surface.layer.wl_surface().set_buffer_scale(next_scale);
                    surface.dirty = true;
                }
            }
            if needs_buffers {
                self.rebuild_buffers()?;
                self.render_if_ready(qh)?;
            }
            return Ok(Vec::new());
        }

        if let Some(blocker) = self
            .blockers
            .iter_mut()
            .find(|blocker| &blocker.output == output)
        {
            blocker.logical_origin = info.logical_position;
            blocker.fallback_size = fallback_logical_size(&info);
            blocker.output_name = info.name.unwrap_or_else(|| format!("output-{}", info.id));
            if let Some(surface) = self.surface.as_mut() {
                surface.dirty = true;
            }
            self.render_if_ready(qh)?;
            return Ok(Vec::new());
        }

        if let Some(target) = self.surface.as_ref().map(|surface| surface.output.clone()) {
            debug_assert!(target != *output);
            self.open_blocker(qh, output.clone(), Some(&info), false)?;
        }
        Ok(Vec::new())
    }

    fn output_destroyed(&mut self, output: &wl_output::WlOutput) -> Vec<OverlayEvent> {
        if let Some(index) = self
            .blockers
            .iter()
            .position(|blocker| &blocker.output == output)
        {
            let blocker = self.blockers.swap_remove(index);
            unmap_blocker(&self.compositor, &blocker);
            return match self.finish_hidden_outputs() {
                Ok(events) => events,
                Err(error) => {
                    self.failure = Some(error);
                    Vec::new()
                }
            };
        }
        if self
            .surface
            .as_ref()
            .is_none_or(|surface| &surface.output != output)
        {
            return Vec::new();
        }
        let event = self.surface.as_ref().and_then(|surface| {
            interruption_event(
                surface.mode,
                self.config.as_ref().map(|config| config.invocation_id),
            )
        });
        self.config = None;
        self.unmap_and_drop_surface();
        event.into_iter().collect()
    }

    fn open_surface(
        &mut self,
        qh: &QueueHandle<Daemon>,
        output: wl_output::WlOutput,
        info: &OutputInfo,
        output_name: String,
    ) -> Result<(), OverlayError> {
        let wl_surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(
            qh,
            wl_surface,
            Layer::Overlay,
            Some("swirl"),
            Some(&output),
        );
        layer.set_anchor(Anchor::TOP | Anchor::RIGHT | Anchor::BOTTOM | Anchor::LEFT);
        layer.set_size(0, 0);
        layer
            .set_geometry(info.logical_position, fallback_logical_size(info))
            .map_err(OverlayError::NativeShell)?;
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(modal_keyboard_interactivity(true));
        self.surface = Some(SurfaceState {
            layer,
            output,
            output_name,
            logical_origin: info.logical_position,
            fallback_size: fallback_logical_size(info),
            scale: info.scale_factor.max(1),
            logical_size: None,
            buffers: [None, None],
            selected: None,
            configured: false,
            dirty: true,
            frame_pending: false,
            first_frame_emitted: false,
            first_frame_retries: 0,
            mode: SurfaceMode::Active,
            input_probe: self
                .config
                .as_ref()
                .is_some_and(|config| config.discover_input)
                .then_some(InputProbe::NeedsBuffer),
            content_invocation: None,
            content_ring_generation: None,
            slot_damage: [DamageRect::default(); 2],
            current_damage: None,
            presentation_feedbacks: Vec::new(),
        });
        self.refresh_shortcut_inhibitors(qh);
        // Layer-shell requires a bufferless initial commit before configure.
        if let Some(surface) = self.surface.as_ref() {
            surface
                .layer
                .poll_ready()
                .map_err(OverlayError::NativeShell)?;
            surface.layer.commit();
        }
        Ok(())
    }

    fn configured(
        &mut self,
        qh: &QueueHandle<Daemon>,
        layer: &wl_surface::WlSurface,
        new_size: (u32, u32),
    ) -> Result<Vec<OverlayEvent>, OverlayError> {
        if self.configure_blocker(qh, layer, new_size)? {
            return Ok(Vec::new());
        }
        let Some(surface) = self.surface.as_mut() else {
            return Ok(Vec::new());
        };
        if surface.layer.wl_surface() != layer {
            return Ok(Vec::new());
        }
        // Layer-shell compositors can repeat the current size when we
        // release keyboard focus. SCTK has already acknowledged the event.
        // Only an idle, transparent surface can keep its buffers here.
        if self.retain_hidden_surfaces
            && surface.mode == SurfaceMode::WarmIdle
            && surface.logical_size == Some(new_size)
        {
            return Ok(Vec::new());
        }
        if surface.mode != SurfaceMode::Active {
            let event = interruption_event(
                surface.mode,
                self.config.as_ref().map(|config| config.invocation_id),
            );
            self.config = None;
            self.unmap_and_drop_surface();
            return Ok(event.into_iter().collect());
        }
        let output_name = surface.output_name.clone();
        let logical_size = resolve_configure_size(new_size, surface.fallback_size, output_name)?;
        let dimensions_changed = surface.logical_size != Some(logical_size);
        surface.logical_size = Some(logical_size);
        surface.configured = true;
        surface.dirty = true;
        surface.layer.wl_surface().set_buffer_scale(surface.scale);
        if dimensions_changed || surface.buffers.iter().any(Option::is_none) {
            self.rebuild_buffers()?;
        }
        #[cfg(feature = "gnome")]
        if let Some(surface) = self.surface.as_ref()
            && surface.layer.needs_bootstrap()
        {
            let empty = Region::new(&self.compositor).map_err(OverlayError::CreateInputRegion)?;
            let wl_surface = surface.layer.wl_surface();
            wl_surface.set_input_region(Some(empty.wl_region()));
            if let Some(buffer) = &surface.buffers[0] {
                buffer.attach_to(wl_surface)?;
                wl_surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
                surface.layer.commit();
                surface.layer.mark_bootstrapped();
            }
        }
        self.render_if_ready(qh)?;
        Ok(Vec::new())
    }

    fn rebuild_buffers(&mut self) -> Result<(), OverlayError> {
        let Some(surface) = self.surface.as_ref() else {
            return Ok(());
        };
        let Some((logical_width, logical_height)) = surface.logical_size else {
            return Ok(());
        };
        let (width, height, stride) =
            buffer_dimensions(logical_width, logical_height, surface.scale)?;
        if let Some(surface) = self.surface.as_mut() {
            // Return every inactive slot before asking the pool to grow.
            surface.buffers = [None, None];
        }
        let (first, first_canvas) =
            self.pool
                .create_buffer(width, height, stride, wl_shm::Format::Argb8888)?;
        first_canvas.fill(0);
        let (second, second_canvas) =
            self.pool
                .create_buffer(width, height, stride, wl_shm::Format::Argb8888)?;
        second_canvas.fill(0);
        if let Some(surface) = self.surface.as_mut() {
            surface.buffers = [Some(first), Some(second)];
            surface.slot_damage = [DamageRect::default(); 2];
            if surface.input_probe.is_some() {
                surface.input_probe = Some(InputProbe::NeedsBuffer);
            }
            surface.dirty = true;
        }
        Ok(())
    }

    /// Paint every output in the same unbounded coordinate space used by input.
    /// Return true when a busy buffer needs another compositor-paced attempt.
    fn render_secondary_outputs(&mut self, scene: RadialScene) -> Result<bool, OverlayError> {
        let Some(config) = self.config.as_ref() else {
            return Ok(false);
        };
        let Some(target_origin) = self
            .surface
            .as_ref()
            .and_then(|surface| surface.logical_origin)
        else {
            return Ok(false);
        };
        let mut retry = false;
        for blocker in &mut self.blockers {
            if !blocker.configured || !blocker.input_mode.is_active() {
                continue;
            }
            let (Some(position), Some(size)) = (blocker.logical_origin, blocker.logical_size)
            else {
                continue;
            };
            let scale = self
                .output_state
                .info(&blocker.output)
                .map_or(1, |info| info.scale_factor.max(1));
            let prepared = self.labels.get_or_prepare(
                &config.menu,
                &config.path,
                scale,
                &config.file_labels,
            )?;
            let (width, height, stride) = buffer_dimensions(size.0, size.1, scale)?;
            // Check existing slots before advancing egui, so a busy output
            // never loses texture updates while waiting for a free buffer.
            let slot = match &blocker.drawing {
                Some(drawing) if drawing.size == (width, height) => {
                    let Some(slot) = drawing
                        .buffers
                        .iter()
                        .position(|b| buffer_is_available(Some(b)))
                    else {
                        retry = true;
                        continue;
                    };
                    slot
                }
                _ => 0,
            };
            blocker.renderer.sync_interaction(&self.egui_renderer);
            let frame = blocker.renderer.frame(
                [
                    usize::try_from(width).map_err(|_| OverlayError::BufferDimensionsOverflow)?,
                    usize::try_from(height).map_err(|_| OverlayError::BufferDimensionsOverflow)?,
                ],
                scale,
                scene,
                prepared,
                &config.icons,
                Point::new(
                    f64::from(position.0) - f64::from(target_origin.0),
                    f64::from(position.1) - f64::from(target_origin.1),
                ),
            );
            retry |= blocker.renderer.is_animating();
            // Until something crosses onto this output its one-pixel input
            // shield already displays the right image. Once drawn, even an
            // empty frame must erase the previous content.
            if blocker.drawing.is_none() && blocker.renderer.skip_empty_frame(&frame)? {
                continue;
            }
            if blocker
                .drawing
                .as_ref()
                .is_none_or(|d| d.size != (width, height))
            {
                blocker.drawing = Some(SecondaryDrawing::new(&self.shm, width, height, stride)?);
            }
            let drawing = blocker
                .drawing
                .as_mut()
                .expect("drawing storage initialized above");
            let buffer = &drawing.buffers[slot];
            let canvas = buffer
                .canvas(&mut drawing.pool)
                .ok_or(crate::egui_shm::PaintError::InvalidCanvas)?;
            blocker.renderer.paint_frame(canvas, frame, None)?;
            let wl_surface = blocker.layer.wl_surface();
            wl_surface.damage_buffer(0, 0, width, height);
            buffer.attach_to(wl_surface)?;
            blocker.layer.commit();
        }
        Ok(retry)
    }

    fn hide_secondary_outputs(&mut self, qh: &QueueHandle<Daemon>) -> Result<(), OverlayError> {
        for blocker in &mut self.blockers {
            if !blocker.mapped {
                continue;
            }
            let Some(buffer) = blocker.buffer.as_ref() else {
                continue;
            };
            let wl_surface = blocker.layer.wl_surface();
            let feedback = self
                .presentation_time
                .feedback(wl_surface, qh)
                .map_err(OverlayError::PresentationFeedback)?;
            // An untouched shield may still have its transparent buffer
            // attached. Request presentation without reactivating a busy slot.
            if blocker.drawing.is_some() || buffer_is_available(Some(buffer)) {
                buffer.attach_to(wl_surface)?;
            }
            wl_surface.damage_buffer(0, 0, 1, 1);
            blocker.hidden_feedback = Some(feedback);
            // Keep input captured until every output has presented transparency.
            blocker.layer.commit();
        }
        Ok(())
    }

    fn finish_hidden_outputs(&mut self) -> Result<Vec<OverlayEvent>, OverlayError> {
        if self
            .blockers
            .iter()
            .any(|blocker| blocker.hidden_feedback.is_some())
        {
            return Ok(Vec::new());
        }
        let Some((invocation_id, presentation)) = self.hidden_presentation.take() else {
            return Ok(Vec::new());
        };
        self.commit_hidden_input_release(invocation_id)?;
        Ok(vec![OverlayEvent::HiddenPresented {
            invocation_id,
            presentation,
        }])
    }

    // The ordering of buffer availability, frame throttling, presentation
    // feedback, damage, input restoration, and commit is one protocol unit.
    #[allow(clippy::too_many_lines)]
    fn render_if_ready(&mut self, qh: &QueueHandle<Daemon>) -> Result<(), OverlayError> {
        let Some(surface) = self.surface.as_ref() else {
            return Ok(());
        };
        if surface.input_probe.is_some() {
            return self.map_input_probe(qh);
        }
        if !surface.configured
            || !surface.dirty
            || surface.frame_pending
            || !surface.layer.is_ready()
            || !self.modal_input_ready()
        {
            return Ok(());
        }
        let scale = surface.scale;
        let Some(config) = self.config.as_ref() else {
            return Ok(());
        };
        let ring = config.ring().ok_or(OverlayError::InvalidMenuPath)?;
        let scene = RadialScene {
            origin: config.origin,
            item_count: ring.items.len(),
            dead_zone_px: config.dead_zone_px(),
            selected: surface.selected,
            branch_mask: branch_mask(ring.items),
            depth: config.path.len(),
            parent: self.egui_renderer.parent(),
            rotation: config.menu.interaction.geometry.rotation_radians,
        };
        let retry_secondary = self.render_secondary_outputs(scene)?;
        let (Some(surface), Some(config)) = (self.surface.as_mut(), self.config.as_ref()) else {
            return Ok(());
        };
        // Another output's scale can evict an older cache entry.
        let prepared_labels =
            self.labels
                .get_or_prepare(&config.menu, &config.path, scale, &config.file_labels)?;
        let invocation_id = config.invocation_id;
        let ring_generation = config.ring_generation;
        let Some((logical_width, logical_height)) = surface.logical_size else {
            return Ok(());
        };
        let (width, height, _) = buffer_dimensions(logical_width, logical_height, scale)?;
        let layer = surface.layer.clone();
        let available = surface.buffers.iter().position(|buffer| {
            buffer
                .as_ref()
                .is_some_and(|buffer| !buffer.slot().has_active_buffers())
        });
        let Some(index) = available else {
            // Retry at compositor cadence and never mutate an active slot.
            let wl_surface = layer.wl_surface();
            wl_surface.frame(qh, FrameCallbackData(wl_surface.clone()));
            if !surface.first_frame_emitted && surface.content_invocation == Some(invocation_id) {
                let feedback = self
                    .presentation_time
                    .feedback(wl_surface, qh)
                    .map_err(OverlayError::PresentationFeedback)?;
                surface
                    .presentation_feedbacks
                    .push(PendingPresentationFeedback {
                        proxy: feedback,
                        invocation_id,
                        purpose: PresentationFeedbackPurpose::FirstFrame,
                    });
            } else if surface.first_frame_emitted
                && surface.content_invocation == Some(invocation_id)
                && surface.content_ring_generation == Some(ring_generation)
                && !surface.presentation_feedbacks.iter().any(|pending| {
                    pending.invocation_id == invocation_id
                        && pending.purpose
                            == (PresentationFeedbackPurpose::Ring {
                                generation: ring_generation,
                            })
                })
            {
                let feedback = self
                    .presentation_time
                    .feedback(wl_surface, qh)
                    .map_err(OverlayError::PresentationFeedback)?;
                surface
                    .presentation_feedbacks
                    .push(PendingPresentationFeedback {
                        proxy: feedback,
                        invocation_id,
                        purpose: PresentationFeedbackPurpose::Ring {
                            generation: ring_generation,
                        },
                    });
            }
            layer.commit();
            surface.frame_pending = true;
            return Ok(());
        };
        let Some(buffer) = surface.buffers[index].as_ref() else {
            return Ok(());
        };
        let Some(canvas) = buffer.canvas(&mut self.pool) else {
            return Ok(());
        };
        let frame = self.egui_renderer.frame(
            [
                usize::try_from(width).map_err(|_| OverlayError::BufferDimensionsOverflow)?,
                usize::try_from(height).map_err(|_| OverlayError::BufferDimensionsOverflow)?,
            ],
            scale,
            scene,
            prepared_labels,
            &config.icons,
            Point::new(0., 0.),
        );
        let damage =
            self.egui_renderer
                .paint_frame(canvas, frame, Some(surface.slot_damage[index]))?;
        surface.slot_damage[index] = damage;
        let committed_damage = union_damage(surface.current_damage, damage);
        let wl_surface = layer.wl_surface();
        wl_surface.damage_buffer(
            committed_damage.x,
            committed_damage.y,
            committed_damage.width,
            committed_damage.height,
        );
        // Restore capture for the first visible buffer of an invocation only.
        // Reasserting layer-shell keyboard state on every animation frame can
        // make compositors send another configure, creating a redraw loop.
        if surface.content_invocation != Some(invocation_id) {
            wl_surface.set_input_region(None);
            layer.set_keyboard_interactivity(modal_keyboard_interactivity(true));
        }
        wl_surface.frame(qh, FrameCallbackData(wl_surface.clone()));
        let feedback_purpose = if !surface.first_frame_emitted {
            Some(PresentationFeedbackPurpose::FirstFrame)
        } else if surface.content_ring_generation != Some(ring_generation) {
            Some(PresentationFeedbackPurpose::Ring {
                generation: ring_generation,
            })
        } else {
            None
        };
        let feedback = feedback_purpose
            .map(|purpose| {
                self.presentation_time
                    .feedback(wl_surface, qh)
                    .map(|feedback| (feedback, purpose))
            })
            .transpose()
            .map_err(OverlayError::PresentationFeedback)?;
        buffer.attach_to(wl_surface)?;
        if let Some((feedback, purpose)) = feedback {
            surface
                .presentation_feedbacks
                .push(PendingPresentationFeedback {
                    proxy: feedback,
                    invocation_id,
                    purpose,
                });
        }
        layer.commit();
        surface.dirty = self.egui_renderer.is_animating() || retry_secondary;
        surface.frame_pending = true;
        surface.content_invocation = Some(invocation_id);
        surface.content_ring_generation = Some(ring_generation);
        surface.current_damage = Some(damage);
        Ok(())
    }

    fn map_input_probe(&mut self, qh: &QueueHandle<Daemon>) -> Result<(), OverlayError> {
        if !self.modal_input_ready() {
            return Ok(());
        }
        let (Some(config), Some(surface)) = (&self.config, &mut self.surface) else {
            return Ok(());
        };
        if !surface.configured || !surface.layer.is_ready() || surface.mode != SurfaceMode::Active {
            return Ok(());
        }
        let wl_surface = surface.layer.wl_surface();
        match surface.input_probe {
            Some(InputProbe::NeedsBuffer) => {
                // A newly configured surface has a cleared drawing buffer.
                let Some(buffer) = surface.buffers[0].as_ref() else {
                    return Ok(());
                };
                buffer.attach_to(wl_surface)?;
                wl_surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
            }
            Some(InputProbe::NeedsInput) => {
                // A retained surface already has the transparent hide buffer attached.
            }
            Some(InputProbe::Mapped) | None => return Ok(()),
        }
        wl_surface.set_input_region(None);
        surface.layer.commit();
        surface.input_probe = Some(InputProbe::Mapped);
        // Resolve retained pointer focus after the compositor processes the new capture.
        // A probe never requests a frame or counts as the wheel's first presentation.
        self.display.sync(qh, InputProbeSync(config.invocation_id));
        Ok(())
    }

    fn frame_done(
        &mut self,
        qh: &QueueHandle<Daemon>,
        wl_surface: &wl_surface::WlSurface,
    ) -> Result<Vec<OverlayEvent>, OverlayError> {
        let Some(surface) = self.surface.as_mut() else {
            return Ok(Vec::new());
        };
        if surface.layer.wl_surface() != wl_surface {
            return Ok(Vec::new());
        }
        surface.frame_pending = false;
        let hiding_invocation = match surface.mode {
            SurfaceMode::Hiding { invocation_id } => Some(invocation_id),
            SurfaceMode::Active | SurfaceMode::WarmIdle => None,
        };
        if let Some(invocation_id) = hiding_invocation {
            self.submit_hidden_buffer_if_ready(qh, invocation_id)?;
        } else {
            self.render_if_ready(qh)?;
        }
        Ok(Vec::new())
    }

    fn presentation_presented(
        &mut self,
        feedback: &wp_presentation_feedback::WpPresentationFeedback,
        wl_surface: &wl_surface::WlSurface,
        presentation: PresentationMetadata,
    ) -> Result<Vec<OverlayEvent>, OverlayError> {
        if let Some(blocker) = self.blockers.iter_mut().find(|blocker| {
            blocker.layer.wl_surface() == wl_surface
                && blocker.hidden_feedback.as_ref() == Some(feedback)
        }) {
            blocker.hidden_feedback = None;
            return self.finish_hidden_outputs();
        }
        let Some(surface) = self.surface.as_mut() else {
            return Ok(Vec::new());
        };
        if surface.layer.wl_surface() != wl_surface {
            return Ok(Vec::new());
        }
        let Some(index) = surface
            .presentation_feedbacks
            .iter()
            .position(|pending| &pending.proxy == feedback)
        else {
            return Ok(Vec::new());
        };
        let pending = surface.presentation_feedbacks.swap_remove(index);
        match pending.purpose {
            PresentationFeedbackPurpose::FirstFrame => {
                let active_invocation = self.config.as_ref().map(|config| config.invocation_id);
                if !feedback_belongs_to_active_invocation(
                    active_invocation,
                    pending.invocation_id,
                    surface.first_frame_emitted,
                ) {
                    return Ok(Vec::new());
                }
                // Mutter's input-region change does not invalidate its actor
                // picking cache. After the visible commit is proven applied,
                // ask the registered actor to relayout without moving input.
                surface
                    .layer
                    .refresh_input()
                    .map_err(OverlayError::NativeShell)?;
                for blocker in &self.blockers {
                    blocker
                        .layer
                        .refresh_input()
                        .map_err(OverlayError::NativeShell)?;
                }
                surface.first_frame_emitted = true;
                surface.presentation_feedbacks.clear();
                Ok(vec![OverlayEvent::FirstFrame {
                    invocation_id: pending.invocation_id,
                    presentation,
                }])
            }
            PresentationFeedbackPurpose::Ring { generation } => {
                let belongs = self.config.as_ref().is_some_and(|config| {
                    config.invocation_id == pending.invocation_id
                        && config.ring_generation == generation
                }) && surface.mode == SurfaceMode::Active
                    && surface.first_frame_emitted
                    && surface.content_invocation == Some(pending.invocation_id)
                    && surface.content_ring_generation == Some(generation);
                if !belongs {
                    return Ok(Vec::new());
                }
                surface.presentation_feedbacks.retain(|other| {
                    other.invocation_id != pending.invocation_id
                        || other.purpose != (PresentationFeedbackPurpose::Ring { generation })
                });
                Ok(vec![OverlayEvent::RingPresented {
                    invocation_id: pending.invocation_id,
                    generation,
                    presentation,
                }])
            }
            PresentationFeedbackPurpose::Hidden => {
                if !hidden_feedback_belongs_to_hiding_invocation(
                    surface.mode,
                    pending.invocation_id,
                ) {
                    return Ok(Vec::new());
                }
                self.hidden_presentation = Some((pending.invocation_id, presentation));
                self.finish_hidden_outputs()
            }
        }
    }

    fn presentation_discarded(
        &mut self,
        feedback: &wp_presentation_feedback::WpPresentationFeedback,
        wl_surface: &wl_surface::WlSurface,
    ) -> Result<Vec<OverlayEvent>, OverlayError> {
        if self.blockers.iter().any(|blocker| {
            blocker.layer.wl_surface() == wl_surface
                && blocker.hidden_feedback.as_ref() == Some(feedback)
        }) && let Some(SurfaceMode::Hiding { invocation_id }) =
            self.surface.as_ref().map(|s| s.mode)
        {
            return Err(OverlayError::HidePresentationDiscarded { invocation_id });
        }
        let Some(surface) = self.surface.as_mut() else {
            return Ok(Vec::new());
        };
        if surface.layer.wl_surface() != wl_surface {
            return Ok(Vec::new());
        }
        let Some(index) = surface
            .presentation_feedbacks
            .iter()
            .position(|pending| &pending.proxy == feedback)
        else {
            return Ok(Vec::new());
        };
        let pending = surface.presentation_feedbacks.swap_remove(index);
        match pending.purpose {
            PresentationFeedbackPurpose::FirstFrame => {
                let active_invocation = self.config.as_ref().map(|config| config.invocation_id);
                if !feedback_belongs_to_active_invocation(
                    active_invocation,
                    pending.invocation_id,
                    surface.first_frame_emitted,
                ) {
                    return Ok(Vec::new());
                }
                let has_another_first_frame_ticket =
                    surface.presentation_feedbacks.iter().any(|other| {
                        other.purpose == PresentationFeedbackPurpose::FirstFrame
                            && other.invocation_id == pending.invocation_id
                    });
                if !has_another_first_frame_ticket {
                    // Mutter can supersede the opening buffer while applying
                    // placement/focus. Retry at compositor cadence, but require
                    // an actual Presented event before allowing selection.
                    if self.layer_shell.is_gnome() && surface.first_frame_retries < 3 {
                        surface.first_frame_retries += 1;
                        surface.dirty = true;
                        return Ok(Vec::new());
                    }
                    return Err(OverlayError::FirstFrameDiscarded {
                        invocation_id: pending.invocation_id,
                    });
                }
            }
            PresentationFeedbackPurpose::Ring { generation } => {
                let belongs = self.config.as_ref().is_some_and(|config| {
                    config.invocation_id == pending.invocation_id
                        && config.ring_generation == generation
                }) && surface.mode == SurfaceMode::Active
                    && surface.first_frame_emitted
                    && surface.content_invocation == Some(pending.invocation_id)
                    && surface.content_ring_generation == Some(generation);
                if !belongs {
                    return Ok(Vec::new());
                }
                let has_another_ring_ticket = surface.presentation_feedbacks.iter().any(|other| {
                    other.invocation_id == pending.invocation_id
                        && other.purpose == (PresentationFeedbackPurpose::Ring { generation })
                });
                if !has_another_ring_ticket {
                    return Err(OverlayError::RingPresentationDiscarded {
                        invocation_id: pending.invocation_id,
                        generation,
                    });
                }
            }
            PresentationFeedbackPurpose::Hidden => {
                if hidden_feedback_belongs_to_hiding_invocation(surface.mode, pending.invocation_id)
                {
                    return Err(OverlayError::HidePresentationDiscarded {
                        invocation_id: pending.invocation_id,
                    });
                }
            }
        }
        Ok(Vec::new())
    }

    pub(crate) fn has_pointer_focus(&self) -> bool {
        self.pointers.iter().any(|pointer| {
            pointer
                .focus
                .as_ref()
                .is_some_and(|surface| self.is_active_modal_surface(surface))
        })
    }

    fn pointer_events(
        &mut self,
        connection: &Connection,
        pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) -> Vec<OverlayEvent> {
        // Retained surfaces can keep pointer focus between invocations.
        if let Some(pointer) = self
            .pointers
            .iter_mut()
            .find(|known| known.themed.pointer() == pointer)
        {
            for event in events {
                match event.kind {
                    PointerEventKind::Enter { .. } => {
                        // The previous client may have hidden the cursor. Request
                        // the normal arrow with this entry's serial, even on re-entry.
                        let _ = pointer.themed.set_cursor(connection, CursorIcon::Default);
                        pointer.focus = Some(event.surface.clone());
                    }
                    PointerEventKind::Leave { .. }
                        if pointer.focus.as_ref() == Some(&event.surface) =>
                    {
                        pointer.focus = None;
                    }
                    _ => {}
                }
            }
        }
        let Some(surface) = self.surface.as_ref() else {
            return Vec::new();
        };
        if surface.mode != SurfaceMode::Active || !surface.layer.is_ready() {
            return Vec::new();
        }
        let Some(invocation_id) = self.config.as_ref().map(|config| config.invocation_id) else {
            return Vec::new();
        };
        let mut emitted = Vec::new();
        let mut left_modal_surface = false;
        let mut translation_failed = false;
        let entered_modal_surface = events.iter().any(|event| {
            matches!(event.kind, PointerEventKind::Enter { .. })
                && self.is_active_modal_surface(&event.surface)
        });
        for event in events
            .iter()
            .filter(|event| self.is_active_modal_surface(&event.surface))
        {
            if pointer_event_changes_selection(&event.kind) {
                if let Some(position) = self.pointer_position_in_target_space(
                    &event.surface,
                    Point::new(event.position.0, event.position.1),
                ) {
                    emitted.push(OverlayEvent::PointerMotion {
                        invocation_id,
                        position,
                    });
                } else {
                    translation_failed = true;
                }
                continue;
            }
            // Mapping can focus the stationary pointer without selecting a wedge.
            match event.kind {
                PointerEventKind::Enter { .. } => {
                    emitted.push(OverlayEvent::PointerEntered { invocation_id });
                }
                PointerEventKind::Leave { .. } => {
                    left_modal_surface = true;
                }
                PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                    emitted.push(OverlayEvent::PrimaryPress { invocation_id });
                }
                PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                    if let Some(position) = self.pointer_position_in_target_space(
                        &event.surface,
                        Point::new(event.position.0, event.position.1),
                    ) {
                        emitted.push(OverlayEvent::PrimaryButton {
                            invocation_id,
                            position,
                        });
                    } else {
                        translation_failed = true;
                    }
                }
                PointerEventKind::Press { button, .. } if button == BTN_RIGHT => {
                    emitted.push(OverlayEvent::SecondaryButton { invocation_id });
                }
                _ => {}
            }
        }
        if translation_failed || pointer_focus_was_lost(left_modal_surface, entered_modal_surface) {
            emitted.push(OverlayEvent::PointerFocusLost { invocation_id });
        }
        emitted
    }

    fn is_active_modal_surface(&self, wl_surface: &wl_surface::WlSurface) -> bool {
        self.surface.as_ref().is_some_and(|surface| {
            surface.mode == SurfaceMode::Active && surface.layer.wl_surface() == wl_surface
        }) || self.blockers.iter().any(|blocker| {
            blocker.input_mode.is_active() && blocker.layer.wl_surface() == wl_surface
        })
    }

    fn pointer_position_in_target_space(
        &self,
        source_surface: &wl_surface::WlSurface,
        source_position: Point,
    ) -> Option<Point> {
        let target = self.surface.as_ref()?;
        if target.layer.wl_surface() == source_surface {
            // Hyprland's exclusive layer-surface fallback intentionally sends
            // coordinates outside this surface when the pointer crosses onto
            // another output. Keep those unbounded target-local coordinates.
            return Some(source_position);
        }
        let blocker = self.blockers.iter().find(|blocker| {
            blocker.input_mode.is_active() && blocker.layer.wl_surface() == source_surface
        })?;
        translate_surface_position(
            source_position,
            blocker.logical_origin,
            target.logical_origin,
        )
    }

    pub(crate) fn file_drag_position(
        &self,
        source_surface: &wl_surface::WlSurface,
        source_position: Point,
    ) -> Option<(u64, Point)> {
        let config = self.config.as_ref().filter(|config| config.file_drag)?;
        if !self.is_active_modal_surface(source_surface) {
            return None;
        }
        let size = self.surface.as_ref()?.logical_size?;
        let position = self.pointer_position_in_target_space(source_surface, source_position)?;
        (position.x >= 0.0
            && position.x < f64::from(size.0)
            && position.y >= 0.0
            && position.y < f64::from(size.1))
        .then_some((config.invocation_id, position))
    }

    fn layer_closed(&mut self, layer: &wl_surface::WlSurface) -> Vec<OverlayEvent> {
        if let Some(index) = self
            .blockers
            .iter()
            .position(|blocker| blocker.layer.wl_surface() == layer)
        {
            let blocker = self.blockers.swap_remove(index);
            let event = if blocker.input_mode.captures_input() {
                self.surface.as_ref().and_then(|surface| {
                    interruption_event(
                        surface.mode,
                        self.config.as_ref().map(|config| config.invocation_id),
                    )
                })
            } else {
                None
            };
            blocker.viewport.destroy();
            if let Some(event) = event {
                self.config = None;
                self.unmap_and_drop_surface();
                return vec![event];
            }
            return Vec::new();
        }
        if self
            .surface
            .as_ref()
            .is_none_or(|surface| surface.layer.wl_surface() != layer)
        {
            return Vec::new();
        }
        let event = self.surface.as_ref().and_then(|surface| {
            interruption_event(
                surface.mode,
                self.config.as_ref().map(|config| config.invocation_id),
            )
        });
        self.config = None;
        self.surface.take();
        self.unmap_and_drop_surface();
        event.into_iter().collect()
    }

    fn scale_changed(
        &mut self,
        qh: &QueueHandle<Daemon>,
        wl_surface: &wl_surface::WlSurface,
        scale: i32,
    ) -> Result<Vec<OverlayEvent>, OverlayError> {
        let Some(surface) = self.surface.as_mut() else {
            return Ok(Vec::new());
        };
        if surface.layer.wl_surface() == wl_surface && surface.mode != SurfaceMode::Active {
            let event = interruption_event(
                surface.mode,
                self.config.as_ref().map(|config| config.invocation_id),
            );
            self.config = None;
            self.unmap_and_drop_surface();
            return Ok(event.into_iter().collect());
        }
        if surface.layer.wl_surface() != wl_surface || surface.scale == scale.max(1) {
            return Ok(Vec::new());
        }
        surface.scale = scale.max(1);
        surface.layer.wl_surface().set_buffer_scale(surface.scale);
        surface.dirty = true;
        if surface.configured {
            self.rebuild_buffers()?;
            self.render_if_ready(qh)?;
        }
        Ok(Vec::new())
    }

    fn refresh_shortcut_inhibitors(&mut self, qh: &QueueHandle<Daemon>) {
        // GNOME presents a consent dialog for this protocol, obscuring the
        // transient menu. Native focus provides menu keys while Shell retains
        // its desktop shortcuts. Layer-shell keeps its existing inhibition.
        if self.layer_shell.is_gnome() {
            return;
        }
        let Some(manager) = &self.shortcut_manager else {
            return;
        };
        let Some(seat) = self.seat_state.seats().next() else {
            return;
        };
        let mut surfaces = Vec::new();
        if let Some(surface) = &self.surface
            && surface.mode != SurfaceMode::WarmIdle
        {
            surfaces.push(surface.layer.wl_surface().clone());
        }
        surfaces.extend(
            self.blockers
                .iter()
                .filter(|blocker| blocker.input_mode.captures_input())
                .map(|blocker| blocker.layer.wl_surface().clone()),
        );
        self.shortcut_inhibitors
            .retain(|(surface, _)| surfaces.contains(surface));
        for surface in surfaces {
            if !self
                .shortcut_inhibitors
                .iter()
                .any(|(known, _)| known == &surface)
            {
                let inhibitor = manager.inhibit_shortcuts(&surface, &seat, qh, ());
                self.shortcut_inhibitors
                    .push((surface, ShortcutInhibitor(inhibitor)));
            }
        }
    }

    fn add_pointer(
        &mut self,
        qh: &QueueHandle<Daemon>,
        seat: &wl_seat::WlSeat,
    ) -> Result<(), OverlayError> {
        if self.pointers.iter().any(|known| known.seat == *seat) {
            return Ok(());
        }
        let surface = self.compositor.create_surface(qh);
        let pointer = self
            .seat_state
            .get_pointer_with_theme::<Daemon, ()>(
                qh,
                seat,
                self.shm.wl_shm(),
                surface.clone(),
                ThemeSpec::default(),
            )
            .inspect_err(|_| surface.destroy())?;
        self.pointers.push(OverlayPointer {
            seat: seat.clone(),
            themed: pointer,
            focus: None,
        });
        Ok(())
    }

    fn remove_pointer(&mut self, seat: &wl_seat::WlSeat) {
        let Some(index) = self.pointers.iter().position(|known| known.seat == *seat) else {
            return;
        };
        // ThemedPointer releases the cursor surface and the pointer together.
        self.pointers.swap_remove(index);
    }

    fn add_keyboard(
        &mut self,
        qh: &QueueHandle<Daemon>,
        seat: &wl_seat::WlSeat,
    ) -> Result<(), OverlayError> {
        if self.keyboards.iter().any(|(known, _)| known == seat) {
            return Ok(());
        }
        let keyboard = self.seat_state.get_keyboard(qh, seat, None)?;
        self.keyboards.push((seat.clone(), keyboard));
        self.refresh_shortcut_inhibitors(qh);
        Ok(())
    }

    fn remove_keyboard(&mut self, seat: &wl_seat::WlSeat) {
        let Some(index) = self.keyboards.iter().position(|(known, _)| known == seat) else {
            return;
        };
        let (_, keyboard) = self.keyboards.swap_remove(index);
        if keyboard.version() >= 3 {
            keyboard.release();
        }
    }

    fn keyboard_event(&self, command: KeyboardCommand) -> Option<OverlayEvent> {
        let config = self.config.as_ref()?;
        self.surface
            .as_ref()
            .is_some_and(|surface| surface.mode == SurfaceMode::Active)
            .then_some(OverlayEvent::Keyboard {
                invocation_id: config.invocation_id,
                command,
            })
    }

    fn fail(&mut self, error: OverlayError) -> Vec<OverlayEvent> {
        self.failure = Some(error);
        let event = self.surface.as_ref().and_then(|surface| {
            interruption_event(
                surface.mode,
                self.config.as_ref().map(|config| config.invocation_id),
            )
        });
        self.config = None;
        self.unmap_and_drop_surface();
        event.into_iter().collect()
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.config = None;
        self.unmap_and_drop_surface();
        self.pointers.clear();
    }
}

impl CompositorHandler for Daemon {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        let result = self
            .overlay
            .wayland()
            .scale_changed(qh, surface, new_factor);
        dispatch_result(self, result);
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
        let events = self.overlay.wayland().invalidate_nonactive_surface(surface);
        dispatch_events(self, events);
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        let result = self.overlay.wayland().frame_done(qh, surface);
        dispatch_result(self, result);
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
        let events = self.overlay.wayland().invalidate_nonactive_surface(surface);
        dispatch_events(self, events);
    }
}

impl PresentationTimeHandler for Daemon {
    fn presentation_time_state(&mut self) -> &mut PresentationTimeState {
        &mut self.overlay.wayland().presentation_time
    }

    fn presented(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        feedback: &wp_presentation_feedback::WpPresentationFeedback,
        surface: &wl_surface::WlSurface,
        outputs: Vec<wl_output::WlOutput>,
        time: PresentTime,
        refresh: u32,
        seq: u64,
        flags: WEnum<wp_presentation_feedback::Kind>,
    ) {
        let overlay = self.overlay.wayland();
        let target_output_synced = overlay.surface.as_ref().is_some_and(|surface_state| {
            if surface_state.layer.wl_surface() != surface {
                return false;
            }
            // KWin sends Presented without sync_output. A layer role is bound
            // to a specific output; confirm it against actual surface-enter
            // state only when there is exactly one unambiguous output.
            let entered = surface
                .data::<SurfaceData<()>>()
                .map(|data| data.outputs().collect::<Vec<_>>())
                .unwrap_or_default();
            presentation_output_matches(
                &outputs,
                &entered,
                &surface_state.output,
                !overlay.layer_shell.is_gnome(),
            )
        });
        let presentation = PresentationMetadata {
            clock_id: time.clk_id,
            tv_sec: time.tv_sec,
            tv_nsec: time.tv_nsec,
            refresh_ns: refresh,
            sequence: seq,
            flags: u32::from(flags),
            target_output_synced,
        };
        let result = self
            .overlay
            .wayland()
            .presentation_presented(feedback, surface, presentation);
        dispatch_result(self, result);
    }

    fn discarded(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        feedback: &wp_presentation_feedback::WpPresentationFeedback,
        surface: &wl_surface::WlSurface,
    ) {
        let result = self
            .overlay
            .wayland()
            .presentation_discarded(feedback, surface);
        dispatch_result(self, result);
    }
}

impl OutputHandler for Daemon {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.overlay.wayland().output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let result = self.overlay.wayland().output_changed(qh, &output);
        dispatch_result(self, result);
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let result = self.overlay.wayland().output_changed(qh, &output);
        dispatch_result(self, result);
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let events = self.overlay.wayland().output_destroyed(&output);
        dispatch_events(self, events);
    }
}

impl LayerShellHandler for Daemon {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        let events = self.overlay.wayland().layer_closed(layer.wl_surface());
        dispatch_events(self, events);
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let result = self
            .overlay
            .wayland()
            .configured(qh, layer.wl_surface(), configure.new_size);
        dispatch_result(self, result);
    }
}

#[cfg(feature = "gnome")]
impl smithay_client_toolkit::shell::xdg::window::WindowHandler for Daemon {
    fn request_close(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        window: &smithay_client_toolkit::shell::xdg::window::Window,
    ) {
        let events = self.overlay.wayland().layer_closed(window.wl_surface());
        dispatch_events(self, events);
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        window: &smithay_client_toolkit::shell::xdg::window::Window,
        _configure: smithay_client_toolkit::shell::xdg::window::WindowConfigure,
        _serial: u32,
    ) {
        // The bridge owns full-output geometry; a toplevel's suggested size
        // can reflect its provisional placement before the extension sees it.
        let configured = self
            .overlay
            .wayland()
            .surface
            .as_ref()
            .filter(|surface| surface.layer.wl_surface() == window.wl_surface())
            .map(|surface| surface.configured)
            .or_else(|| {
                self.overlay
                    .wayland()
                    .blockers
                    .iter()
                    .find(|surface| surface.layer.wl_surface() == window.wl_surface())
                    .map(|surface| surface.configured)
            });
        if configured == Some(true) {
            // SCTK already acknowledged the configure. State-only activation
            // changes must not interrupt the transparent hide/presentation
            // handshake. Output geometry changes cancel via OutputHandler.
            window.commit();
            return;
        }
        let result = self
            .overlay
            .wayland()
            .configured(qh, window.wl_surface(), (0, 0));
        dispatch_result(self, result);
    }
}

impl SeatHandler for Daemon {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.overlay.wayland().seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer {
            self.file_drag_target.add_seat(qh, &seat);
            let result = self
                .overlay
                .wayland()
                .add_pointer(qh, &seat)
                .map(|()| Vec::new());
            dispatch_result(self, result);
        } else if capability == Capability::Keyboard {
            let result = self
                .overlay
                .wayland()
                .add_keyboard(qh, &seat)
                .map(|()| Vec::new());
            dispatch_result(self, result);
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer {
            self.file_drag_target.remove_seat(&seat);
            self.overlay.wayland().remove_pointer(&seat);
        } else if capability == Capability::Keyboard {
            self.overlay.wayland().remove_keyboard(&seat);
        }
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.file_drag_target.remove_seat(&seat);
        self.overlay.wayland().remove_pointer(&seat);
        self.overlay.wayland().remove_keyboard(&seat);
    }
}

impl PointerHandler for Daemon {
    fn pointer_frame(
        &mut self,
        connection: &Connection,
        _qh: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let emitted = self
            .overlay
            .wayland()
            .pointer_events(connection, pointer, events);
        dispatch_events(self, emitted);
    }
}

impl Dispatch<wl_callback::WlCallback, InputProbeSync> for Daemon {
    fn event(
        state: &mut Self,
        _callback: &wl_callback::WlCallback,
        event: wl_callback::Event,
        data: &InputProbeSync,
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.on_ordinary_pointer(data.0);
        }
    }
}

impl KeyboardHandler for Daemon {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
        _raw: &[u32],
        _keysyms: &[Keysym],
    ) {
    }

    fn leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
    ) {
    }

    fn press_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        if let Some(command) = keyboard_command(event.keysym)
            && let Some(event) = self.overlay.wayland().keyboard_event(command)
        {
            self.on_overlay_event(event);
        }
    }

    fn repeat_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        if let Some(command @ (KeyboardCommand::Previous | KeyboardCommand::Next)) =
            keyboard_command(event.keysym)
            && let Some(event) = self.overlay.wayland().keyboard_event(command)
        {
            self.on_overlay_event(event);
        }
    }

    fn release_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _event: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _modifiers: Modifiers,
        _raw_modifiers: RawModifiers,
        _layout: u32,
    ) {
    }
}

impl ShmHandler for Daemon {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.overlay.wayland().shm
    }
}

wayland_client::delegate_noop!(Daemon: WpViewporter);
wayland_client::delegate_noop!(Daemon: ZwpKeyboardShortcutsInhibitManagerV1);
wayland_client::delegate_noop!(Daemon: ignore ZwpKeyboardShortcutsInhibitorV1);

impl Dispatch<WpViewport, ()> for Daemon {
    fn event(
        _daemon: &mut Self,
        _viewport: &WpViewport,
        _event: wp_viewport::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        unreachable!("wp_viewport has no version 1 events")
    }
}

delegate_registry!(Daemon);

impl ProvidesRegistryState for Daemon {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.overlay.wayland().registry_state
    }

    registry_handlers![OutputState, SeatState];
}

smithay_client_toolkit::delegate_dispatch2!(Daemon);

fn dispatch_result(daemon: &mut Daemon, result: Result<Vec<OverlayEvent>, OverlayError>) {
    let events = match result {
        Ok(events) => events,
        Err(error) => daemon.overlay.wayland().fail(error),
    };
    dispatch_events(daemon, events);
}

fn dispatch_events(daemon: &mut Daemon, events: Vec<OverlayEvent>) {
    for event in events {
        daemon.on_overlay_event(event);
    }
}

fn feedback_belongs_to_active_invocation(
    active_invocation: Option<u64>,
    feedback_invocation: u64,
    first_frame_emitted: bool,
) -> bool {
    !first_frame_emitted && active_invocation == Some(feedback_invocation)
}

fn hidden_feedback_belongs_to_hiding_invocation(
    mode: SurfaceMode,
    feedback_invocation: u64,
) -> bool {
    mode == (SurfaceMode::Hiding {
        invocation_id: feedback_invocation,
    })
}

fn hide_requires_presentation(content_invocation: Option<u64>, invocation_id: u64) -> bool {
    content_invocation == Some(invocation_id)
}

fn interruption_event(mode: SurfaceMode, active_invocation: Option<u64>) -> Option<OverlayEvent> {
    match mode {
        SurfaceMode::Hiding { invocation_id } => Some(OverlayEvent::HideFailed { invocation_id }),
        SurfaceMode::Active => {
            active_invocation.map(|invocation_id| OverlayEvent::Closed { invocation_id })
        }
        SurfaceMode::WarmIdle => None,
    }
}

fn output_change_interruption(
    mode: SurfaceMode,
    active_invocation: Option<u64>,
) -> Option<OverlayEvent> {
    if mode == SurfaceMode::WarmIdle {
        None
    } else {
        interruption_event(mode, active_invocation)
    }
}

fn modal_keyboard_interactivity(input_active: bool) -> KeyboardInteractivity {
    if input_active {
        KeyboardInteractivity::Exclusive
    } else {
        KeyboardInteractivity::None
    }
}

fn keyboard_command(keysym: Keysym) -> Option<KeyboardCommand> {
    match keysym {
        Keysym::Super_L | Keysym::Super_R => Some(KeyboardCommand::ItemShortcut(
            swirl_core::menu::ItemShortcut::Super,
        )),
        Keysym::Left | Keysym::Up => Some(KeyboardCommand::Previous),
        Keysym::Right | Keysym::Down => Some(KeyboardCommand::Next),
        Keysym::Return | Keysym::KP_Enter => Some(KeyboardCommand::Activate),
        Keysym::BackSpace => Some(KeyboardCommand::Back),
        Keysym::Escape => Some(KeyboardCommand::Cancel),
        Keysym::_1 | Keysym::KP_1 => Some(KeyboardCommand::SelectIndex(0)),
        Keysym::_2 | Keysym::KP_2 => Some(KeyboardCommand::SelectIndex(1)),
        Keysym::_3 | Keysym::KP_3 => Some(KeyboardCommand::SelectIndex(2)),
        Keysym::_4 | Keysym::KP_4 => Some(KeyboardCommand::SelectIndex(3)),
        Keysym::_5 | Keysym::KP_5 => Some(KeyboardCommand::SelectIndex(4)),
        Keysym::_6 | Keysym::KP_6 => Some(KeyboardCommand::SelectIndex(5)),
        Keysym::_7 | Keysym::KP_7 => Some(KeyboardCommand::SelectIndex(6)),
        Keysym::_8 | Keysym::KP_8 => Some(KeyboardCommand::SelectIndex(7)),
        Keysym::_9 | Keysym::KP_9 => Some(KeyboardCommand::SelectIndex(8)),
        Keysym::_0 | Keysym::KP_0 => Some(KeyboardCommand::SelectIndex(9)),
        key if key.is_function_key() => Some(KeyboardCommand::ItemShortcut(
            swirl_core::menu::ItemShortcut::Function(
                u8::try_from(key.raw() - Keysym::F1.raw() + 1).ok()?,
            ),
        )),
        key => key.key_char().and_then(|character| {
            swirl_core::menu::ItemShortcut::parse(&character.to_string())
                .map(KeyboardCommand::ItemShortcut)
        }),
    }
}

fn translate_surface_position(
    position: Point,
    source_origin: Option<(i32, i32)>,
    target_origin: Option<(i32, i32)>,
) -> Option<Point> {
    let (source_x, source_y) = source_origin?;
    let (target_x, target_y) = target_origin?;
    Some(Point::new(
        position.x + f64::from(source_x) - f64::from(target_x),
        position.y + f64::from(source_y) - f64::from(target_y),
    ))
}

fn pointer_focus_was_lost(left_modal_surface: bool, entered_modal_surface: bool) -> bool {
    left_modal_surface && !entered_modal_surface
}

fn pointer_event_changes_selection(kind: &PointerEventKind) -> bool {
    matches!(kind, PointerEventKind::Motion { .. })
}

fn presentation_output_matches<T: PartialEq>(
    reported: &[T],
    entered: &[T],
    target: &T,
    layer_bound: bool,
) -> bool {
    if reported.is_empty() {
        layer_bound && entered.len() == 1 && &entered[0] == target
    } else {
        reported.contains(target)
    }
}

fn unmap_blocker(compositor: &CompositorState, blocker: &BlockerSurface) {
    let wl_surface = blocker.layer.wl_surface();
    if let Ok(empty_region) = Region::new(compositor) {
        wl_surface.set_input_region(Some(empty_region.wl_region()));
    }
    blocker
        .layer
        .set_keyboard_interactivity(modal_keyboard_interactivity(false));
    wl_surface.attach(None, 0, 0);
    blocker.layer.commit();
    blocker.viewport.destroy();
}

fn buffer_is_available(buffer: Option<&Buffer>) -> bool {
    buffer.is_some_and(|buffer| !buffer.slot().has_active_buffers())
}

fn buffers_match_surface_dimensions(surface: &SurfaceState) -> bool {
    let Some((logical_width, logical_height)) = surface.logical_size else {
        return false;
    };
    let Ok((_width, height, stride)) =
        buffer_dimensions(logical_width, logical_height, surface.scale)
    else {
        return false;
    };
    surface.buffers.iter().all(|buffer| {
        buffer
            .as_ref()
            .is_some_and(|buffer| buffer.height() == height && buffer.stride() == stride)
    })
}

fn union_damage(previous: Option<DamageRect>, current: DamageRect) -> DamageRect {
    let Some(previous) = previous else {
        return current;
    };
    let x = previous.x.min(current.x);
    let y = previous.y.min(current.y);
    let right = previous
        .x
        .saturating_add(previous.width)
        .max(current.x.saturating_add(current.width));
    let bottom = previous
        .y
        .saturating_add(previous.height)
        .max(current.y.saturating_add(current.height));
    DamageRect {
        x,
        y,
        width: right.saturating_sub(x),
        height: bottom.saturating_sub(y),
    }
}

fn validate_config(config: &OverlayConfig) -> Result<(), OverlayError> {
    if config.output_name.is_empty() {
        return Err(OverlayError::EmptyOutputName);
    }
    if !config.origin.x.is_finite() || !config.origin.y.is_finite() {
        return Err(OverlayError::NonFiniteOrigin);
    }
    let item_count = config.item_count().ok_or(OverlayError::InvalidMenuPath)?;
    if !(MIN_ITEMS..=MAX_ITEMS).contains(&item_count) {
        return Err(OverlayError::InvalidItemCount(item_count));
    }
    let dead_zone_px = config.dead_zone_px();
    if !(0.0..INNER_RADIUS).contains(&dead_zone_px) {
        return Err(OverlayError::InvalidDeadZone(dead_zone_px));
    }
    Ok(())
}

const fn nonzero_or(value: u32, fallback: u32) -> u32 {
    if value == 0 { fallback } else { value }
}

fn resolve_configure_size(
    configured: (u32, u32),
    fallback: Option<(u32, u32)>,
    output_name: String,
) -> Result<(u32, u32), OverlayError> {
    if configured.0 > 0 && configured.1 > 0 {
        return Ok(configured);
    }
    let fallback = fallback.ok_or(OverlayError::OutputHasNoSize(output_name))?;
    Ok((
        nonzero_or(configured.0, fallback.0),
        nonzero_or(configured.1, fallback.1),
    ))
}

fn fallback_logical_size(info: &OutputInfo) -> Option<(u32, u32)> {
    if let Some((width, height)) = info.logical_size
        && let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height))
        && width > 0
        && height > 0
    {
        return Some((width, height));
    }

    let mode = info
        .modes
        .iter()
        .find(|mode| mode.current)
        .or_else(|| info.modes.iter().find(|mode| mode.preferred))?;
    let (mut width, mut height) = mode.dimensions;
    if matches!(
        info.transform,
        wl_output::Transform::_90
            | wl_output::Transform::_270
            | wl_output::Transform::Flipped90
            | wl_output::Transform::Flipped270
    ) {
        std::mem::swap(&mut width, &mut height);
    }
    let (width, height) = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
    if width == 0 || height == 0 {
        return None;
    }
    let scale = u32::try_from(info.scale_factor.max(1)).ok()?;
    Some((width.div_ceil(scale), height.div_ceil(scale)))
}

fn buffer_dimensions(
    logical_width: u32,
    logical_height: u32,
    scale: i32,
) -> Result<(i32, i32, i32), OverlayError> {
    let scale = u32::try_from(scale.max(1)).map_err(|_| OverlayError::BufferDimensionsOverflow)?;
    let width = logical_width
        .checked_mul(scale)
        .ok_or(OverlayError::BufferDimensionsOverflow)?;
    let height = logical_height
        .checked_mul(scale)
        .ok_or(OverlayError::BufferDimensionsOverflow)?;
    let width = i32::try_from(width).map_err(|_| OverlayError::BufferDimensionsOverflow)?;
    let height = i32::try_from(height).map_err(|_| OverlayError::BufferDimensionsOverflow)?;
    let stride = width
        .checked_mul(BYTES_PER_PIXEL)
        .ok_or(OverlayError::BufferDimensionsOverflow)?;
    Ok((width, height, stride))
}

#[cfg(test)]
fn pull_presentation_inward(
    origin: Point,
    logical_width: u32,
    logical_height: u32,
    radial_extent: f64,
) -> Point {
    let margin = radial_extent + 2.0 + PRESENTATION_PADDING;
    let pull_axis = |coordinate: f64, extent: u32| {
        let extent = f64::from(extent);
        let available_margin = margin.min(extent / 2.0);
        coordinate.clamp(available_margin, extent - available_margin)
    };
    Point::new(
        pull_axis(origin.x, logical_width),
        pull_axis(origin.y, logical_height),
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg(test)]
struct IconPlacement {
    center: Point,
    logical_size: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg(test)]
struct PixelRect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[cfg(test)]
#[derive(Clone, Copy)]
struct CanvasLayout {
    width: usize,
    height: usize,
}

#[cfg(test)]
fn dense_icon_logical_size(item_count: usize) -> u32 {
    let maximum = usize::try_from(ICON_LOGICAL_SIZE_PX).expect("icon size fits usize");
    // About 1/sqrt(2) of the tangential spacing keeps axis-aligned square
    // canvases separate even where adjacent anchors straddle 45 degrees.
    let tangential_spacing = DENSE_ICON_CIRCUMFERENCE_PX
        .checked_div(item_count.max(1))
        .unwrap_or(maximum);
    let size = tangential_spacing
        .saturating_mul(7)
        .checked_div(10)
        .unwrap_or(maximum)
        .clamp(10, maximum);
    u32::try_from(size).expect("bounded icon size fits u32")
}

#[cfg(test)]
fn icon_placement(origin: Point, index: usize, item_count: usize) -> Option<IconPlacement> {
    let index = u32::try_from(index).ok()?;
    let item_count_u32 = u32::try_from(item_count).ok().filter(|count| *count > 0)?;
    let angle = TAU * f64::from(index) / f64::from(item_count_u32);
    let sparse = item_count <= MAX_WEDGE_LABEL_ITEMS;
    let radius = if sparse {
        WEDGE_ICON_RADIUS
    } else {
        DENSE_ICON_RADIUS
    };
    Some(IconPlacement {
        center: Point::new(
            origin.x + angle.cos() * radius,
            origin.y + angle.sin() * radius,
        ),
        logical_size: if sparse {
            ICON_LOGICAL_SIZE_PX
        } else {
            dense_icon_logical_size(item_count)
        },
    })
}

#[cfg(test)]
fn icon_destination_rect(placement: IconPlacement, scale: i32) -> Option<PixelRect> {
    let scale = u32::try_from(scale.max(1)).ok()?;
    let size = placement.logical_size.checked_mul(scale)?;
    let size = i32::try_from(size).ok().filter(|size| *size > 0)?;
    let center_x = logical_to_physical(placement.center.x, i32::try_from(scale).ok()?).ok()?;
    let center_y = logical_to_physical(placement.center.y, i32::try_from(scale).ok()?).ok()?;
    Some(PixelRect {
        x: center_x.saturating_sub(size / 2),
        y: center_y.saturating_sub(size / 2),
        width: size,
        height: size,
    })
}

#[allow(clippy::cast_possible_truncation)]
#[cfg(test)]
fn logical_to_physical(value: f64, scale: i32) -> Result<i32, LabelRendererError> {
    let physical = value * f64::from(scale.max(1));
    if !physical.is_finite() || physical < f64::from(i32::MIN) || physical > f64::from(i32::MAX) {
        return Err(LabelRendererError::InvalidCanvas);
    }
    Ok(physical.round() as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_layer_presentation_uses_its_single_entered_output_when_sync_is_omitted() {
        assert!(presentation_output_matches::<u32>(&[], &[7], &7, true));
        assert!(!presentation_output_matches::<u32>(&[], &[7], &7, false));
        assert!(!presentation_output_matches::<u32>(&[], &[], &7, true));
        assert!(!presentation_output_matches::<u32>(&[], &[8], &7, true));
        assert!(!presentation_output_matches::<u32>(&[], &[7, 8], &7, true));
    }

    #[test]
    fn explicit_presentation_output_is_never_overridden_by_current_surface_membership() {
        assert!(presentation_output_matches(&[7], &[8], &7, true));
        assert!(!presentation_output_matches(&[8], &[7], &7, true));
    }

    fn solid_icon(size: u32, pixel: [u8; 4]) -> PreparedIcon {
        let pixel_count = usize::try_from(size)
            .expect("fixture size fits usize")
            .checked_mul(usize::try_from(size).expect("fixture size fits usize"))
            .expect("fixture pixel count fits usize");
        let mut pixels = Vec::with_capacity(pixel_count * BYTES_PER_PIXEL as usize);
        for _ in 0..pixel_count {
            pixels.extend_from_slice(&pixel);
        }
        PreparedIcon::from_premultiplied_bgra(size, size, pixels)
            .expect("fixture contains valid premultiplied pixels")
    }

    pub(super) fn canvas_pixel(canvas: &[u8], width: i32, x: i32, y: i32) -> [u8; 4] {
        let index = usize::try_from((y * width + x) * BYTES_PER_PIXEL)
            .expect("fixture pixel offset fits usize");
        canvas[index..index + BYTES_PER_PIXEL as usize]
            .try_into()
            .expect("one BGRA pixel")
    }

    fn centered_test_rect(center: Point, width: i32, height: i32) -> PixelRect {
        PixelRect {
            x: logical_to_physical(center.x, 1)
                .expect("fixture x fits")
                .saturating_sub(width / 2),
            y: logical_to_physical(center.y, 1)
                .expect("fixture y fits")
                .saturating_sub(height / 2),
            width,
            height,
        }
    }

    fn rectangles_overlap(left: PixelRect, right: PixelRect) -> bool {
        left.x < right.x.saturating_add(right.width)
            && right.x < left.x.saturating_add(left.width)
            && left.y < right.y.saturating_add(right.height)
            && right.y < left.y.saturating_add(left.height)
    }

    pub(super) fn overlay_config(item_count: usize, dead_zone_px: f64) -> OverlayConfig {
        let mut interaction = crate::config::InteractionConfig::default();
        interaction.geometry.dead_zone_px = dead_zone_px;
        let items = (0..item_count)
            .map(|index| {
                swirl_core::menu::MenuItem::leaf(
                    format!("item-{index}"),
                    format!("Item {index}"),
                    swirl_core::menu::Action::exec(["true"]),
                )
            })
            .collect();
        OverlayConfig {
            invocation_id: 1,
            output_name: "DP-1".to_owned(),
            origin: Point::new(100.0, 100.0),
            icons: Arc::new(IconCatalog::for_test(std::iter::empty())),
            menu: Arc::new(MenuSnapshot {
                theme: Arc::default(),
                behavior: crate::config::MenuBehavior::default(),
                menu: swirl_core::menu::Menu::new("main", items),
                label: "Main".to_owned(),
                interaction,
            }),
            path: Vec::new(),
            ring_generation: 0,
            file_drag: false,
            discover_input: false,
            file_labels: FileLabels::None,
        }
    }

    pub(super) fn nested_overlay_config() -> OverlayConfig {
        let interaction = crate::config::InteractionConfig::default();
        let children = vec![
            MenuItem::leaf(
                "terminal",
                "Terminal",
                swirl_core::menu::Action::exec(["true"]),
            ),
            MenuItem::leaf("files", "Files", swirl_core::menu::Action::exec(["true"])),
        ];
        OverlayConfig {
            invocation_id: 1,
            output_name: "DP-1".to_owned(),
            origin: Point::new(100.0, 100.0),
            icons: Arc::new(IconCatalog::for_test(std::iter::empty())),
            menu: Arc::new(MenuSnapshot {
                theme: Arc::default(),
                behavior: crate::config::MenuBehavior::default(),
                menu: swirl_core::menu::Menu::new(
                    "main",
                    vec![
                        MenuItem::branch("tools", "Tools", children),
                        MenuItem::leaf(
                            "browser",
                            "Browser",
                            swirl_core::menu::Action::exec(["true"]),
                        ),
                    ],
                ),
                label: "Main".to_owned(),
                interaction,
            }),
            path: Vec::new(),
            ring_generation: 0,
            file_drag: false,
            discover_input: false,
            file_labels: FileLabels::None,
        }
    }

    #[test]
    fn secondary_output_renders_dragged_nodes_and_submenus_at_native_scale() {
        let config = overlay_config(4, 26.0);
        let mut labels = LabelRenderer::from_env().expect("test font");
        // Outputs may be left, right, above, or below the invocation output.
        for scale in [1, 2] {
            let prepared =
                prepare_menu_labels(&mut labels, &config.menu, &config.path, scale).unwrap();
            for offset in [
                Point::new(300.0, 0.0),
                Point::new(-300.0, 0.0),
                Point::new(0.0, 300.0),
                Point::new(0.0, -300.0),
            ] {
                for dragging in [false, true] {
                    let mut renderer = egui_renderer::EguiRenderer::default();
                    let center = if dragging {
                        Point::new(150.0, 150.0)
                    } else {
                        Point::new(offset.x + 150.0, offset.y + 150.0)
                    };
                    let pointer = Point::new(offset.x + 150.0, offset.y + 150.0);
                    renderer.set_parents(&[Point::new(150.0, 150.0)]);
                    renderer.set_pointer(Some(pointer), dragging);
                    let scene = RadialScene {
                        origin: center,
                        item_count: 4,
                        dead_zone_px: 26.0,
                        selected: Some(0),
                        branch_mask: 0,
                        depth: 1,
                        parent: Some(Point::new(150.0, 150.0)),
                        rotation: 0.0,
                    };
                    let size = 300 * scale;
                    let mut actual = vec![0; usize::try_from(size * size * 4).unwrap()];
                    renderer
                        .draw_viewport(
                            &mut actual,
                            size,
                            size,
                            scale,
                            scene,
                            &prepared,
                            &config.icons,
                            offset,
                        )
                        .unwrap();
                    let mut local = egui_renderer::EguiRenderer::default();
                    let translate =
                        |point: Point| Point::new(point.x - offset.x, point.y - offset.y);
                    local.set_parents(&[translate(Point::new(150.0, 150.0))]);
                    local.set_pointer(Some(translate(pointer)), dragging);
                    let mut expected = vec![0; actual.len()];
                    local
                        .draw(
                            &mut expected,
                            size,
                            size,
                            scale,
                            RadialScene {
                                origin: translate(center),
                                parent: scene.parent.map(translate),
                                ..scene
                            },
                            &prepared,
                            &config.icons,
                        )
                        .unwrap();
                    assert!(
                        actual.chunks_exact(4).any(|pixel| pixel[3] != 0),
                        "secondary output must contain menu pixels"
                    );
                    // Tessellation at translated float coordinates can differ by a
                    // rounding unit; compare coverage rather than byte identity.
                    let differing = actual
                        .iter()
                        .zip(&expected)
                        .filter(|(a, b)| a.abs_diff(**b) > 3)
                        .count();
                    assert!(
                        differing < actual.len() / 100,
                        "viewport translation changed rendering: {differing} bytes, scale={scale}, offset={offset:?}, dragging={dragging}"
                    );
                }
            }
        }
    }

    fn rendered_label_fixture(
        item_count: usize,
        scale: i32,
        selected: Option<usize>,
    ) -> (Vec<u8>, Vec<u8>, LabelLayout) {
        let config = overlay_config(item_count, 26.0);
        let mut renderer = LabelRenderer::from_env()
            .expect("SWIRL_FONT must name the explicit test font; use the Nix dev shell");
        let prepared = prepare_menu_labels(&mut renderer, &config.menu, &config.path, scale)
            .expect("valid fixture labels must render");
        let logical_size = 300_i32;
        let physical_size = logical_size
            .checked_mul(scale)
            .expect("fixture dimensions fit i32");
        let canvas_len = usize::try_from(physical_size)
            .expect("fixture dimensions fit usize")
            .checked_mul(usize::try_from(physical_size).expect("fixture dimensions fit usize"))
            .and_then(|pixels| pixels.checked_mul(BYTES_PER_PIXEL as usize))
            .expect("fixture canvas fits usize");
        let mut ring_only = vec![0_u8; canvas_len];
        let scene = RadialScene {
            origin: Point::new(150.0, 150.0),
            item_count,
            dead_zone_px: 26.0,
            selected,
            branch_mask: 0,
            depth: 0,
            parent: None,
            rotation: 0.0,
        };
        draw_radial_menu(&mut ring_only, physical_size, physical_size, scale, scene);
        let mut labeled = ring_only.clone();
        draw_menu_labels(
            &mut labeled,
            physical_size,
            physical_size,
            scale,
            scene.origin,
            selected,
            &prepared,
        )
        .expect("valid fixture labels fit the canvas");
        (ring_only, labeled, prepared.layout)
    }

    #[test]
    fn validates_supported_sector_range() {
        let valid = overlay_config(4, 26.0);
        assert!(validate_config(&valid).is_ok());
        let one_item = overlay_config(1, 26.0);
        assert!(validate_config(&one_item).is_ok());
        let invalid = overlay_config(33, 26.0);
        assert!(matches!(
            validate_config(&invalid),
            Err(OverlayError::InvalidItemCount(33))
        ));
    }

    #[test]
    fn rejects_non_finite_or_negative_visual_dead_zones() {
        let config = overlay_config(4, -1.0);
        assert!(matches!(
            validate_config(&config),
            Err(OverlayError::InvalidDeadZone(value)) if (value + 1.0).abs() < f64::EPSILON
        ));
        let config = overlay_config(4, f64::NAN);
        assert!(matches!(
            validate_config(&config),
            Err(OverlayError::InvalidDeadZone(value)) if value.is_nan()
        ));
        let config = overlay_config(4, INNER_RADIUS);
        assert!(matches!(
            validate_config(&config),
            Err(OverlayError::InvalidDeadZone(value)) if (value - INNER_RADIUS).abs() < f64::EPSILON
        ));
        let config = overlay_config(4, INNER_RADIUS - 0.001);
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn presentation_feedback_requires_the_current_unacknowledged_invocation() {
        assert!(feedback_belongs_to_active_invocation(Some(7), 7, false));
        assert!(!feedback_belongs_to_active_invocation(Some(8), 7, false));
        assert!(!feedback_belongs_to_active_invocation(None, 7, false));
        assert!(!feedback_belongs_to_active_invocation(Some(7), 7, true));
    }

    #[test]
    fn visible_content_requires_presented_hide_proof() {
        assert!(hide_requires_presentation(Some(7), 7));
        assert!(!hide_requires_presentation(None, 7));
        assert!(!hide_requires_presentation(Some(8), 7));
    }

    #[test]
    fn hidden_feedback_requires_the_exact_hiding_invocation() {
        assert!(hidden_feedback_belongs_to_hiding_invocation(
            SurfaceMode::Hiding { invocation_id: 7 },
            7,
        ));
        assert!(!hidden_feedback_belongs_to_hiding_invocation(
            SurfaceMode::Hiding { invocation_id: 8 },
            7,
        ));
        assert!(!hidden_feedback_belongs_to_hiding_invocation(
            SurfaceMode::Active,
            7,
        ));
        assert!(!hidden_feedback_belongs_to_hiding_invocation(
            SurfaceMode::WarmIdle,
            7,
        ));
    }

    #[test]
    fn hiding_interruption_is_never_reported_as_closed() {
        assert_eq!(
            interruption_event(SurfaceMode::Hiding { invocation_id: 7 }, Some(7)),
            Some(OverlayEvent::HideFailed { invocation_id: 7 })
        );
        assert_eq!(
            interruption_event(SurfaceMode::Active, Some(7)),
            Some(OverlayEvent::Closed { invocation_id: 7 })
        );
        assert_eq!(interruption_event(SurfaceMode::WarmIdle, Some(7)), None);
    }

    #[test]
    fn output_changes_fail_closed_for_visible_or_hiding_invocations() {
        assert_eq!(
            output_change_interruption(SurfaceMode::Active, Some(7)),
            Some(OverlayEvent::Closed { invocation_id: 7 })
        );
        assert_eq!(
            output_change_interruption(SurfaceMode::Hiding { invocation_id: 7 }, None),
            Some(OverlayEvent::HideFailed { invocation_id: 7 })
        );
        assert_eq!(
            output_change_interruption(SurfaceMode::WarmIdle, None),
            None
        );
    }

    #[test]
    fn every_active_modal_surface_requests_exclusive_input() {
        assert_eq!(
            modal_keyboard_interactivity(true),
            KeyboardInteractivity::Exclusive
        );
        assert_eq!(
            modal_keyboard_interactivity(false),
            KeyboardInteractivity::None
        );
    }

    #[test]
    fn keyboard_symbols_map_to_bounded_semantic_commands() {
        for (keysym, command) in [
            (Keysym::Left, KeyboardCommand::Previous),
            (Keysym::Down, KeyboardCommand::Next),
            (Keysym::Return, KeyboardCommand::Activate),
            (Keysym::BackSpace, KeyboardCommand::Back),
            (Keysym::Escape, KeyboardCommand::Cancel),
            (Keysym::_1, KeyboardCommand::SelectIndex(0)),
            (Keysym::KP_9, KeyboardCommand::SelectIndex(8)),
            (Keysym::_0, KeyboardCommand::SelectIndex(9)),
        ] {
            assert_eq!(keyboard_command(keysym), Some(command));
        }
        assert_eq!(
            keyboard_command(Keysym::F12),
            Some(KeyboardCommand::ItemShortcut(
                swirl_core::menu::ItemShortcut::Function(12)
            ))
        );
        assert_eq!(keyboard_command(Keysym::A), keyboard_command(Keysym::a));
        assert_eq!(
            keyboard_command(Keysym::Super_L),
            Some(KeyboardCommand::ItemShortcut(
                swirl_core::menu::ItemShortcut::Super
            ))
        );
        assert_eq!(keyboard_command(Keysym::space), None);
    }

    #[test]
    fn blocker_capture_remains_active_until_its_release_commit() {
        let mut mode = BlockerInputMode::Active;
        assert!(mode.is_active());
        assert!(mode.captures_input());

        mode.prepare_deactivation();
        assert_eq!(mode, BlockerInputMode::DeactivationPending);
        assert!(!mode.is_active());
        assert!(mode.captures_input());

        assert!(mode.commit_deactivation());
        assert_eq!(mode, BlockerInputMode::Inactive);
        assert!(!mode.captures_input());
        assert!(!mode.commit_deactivation());
    }

    #[test]
    fn hidden_event_waits_for_target_then_blocker_release_commits() {
        let mut stage = HideReleaseStage::CaptureHeld;
        assert!(!stage.may_emit_hidden());

        stage.record_target_commit();
        assert_eq!(stage, HideReleaseStage::TargetCommitted);
        assert!(!stage.may_emit_hidden());

        stage.record_blocker_commits();
        assert_eq!(stage, HideReleaseStage::AllCommitted);
        assert!(stage.may_emit_hidden());
    }

    #[test]
    fn blocker_pointer_positions_translate_into_unbounded_target_space() {
        assert_eq!(
            translate_surface_position(
                Point::new(20.0, 30.0),
                Some((2_560, -200)),
                Some((-1_920, 100)),
            ),
            Some(Point::new(4_500.0, -270.0))
        );
        assert_eq!(
            translate_surface_position(
                Point::new(0.0, 0.0),
                Some((i32::MAX, i32::MIN)),
                Some((i32::MIN, i32::MAX)),
            ),
            Some(Point::new(4_294_967_295.0, -4_294_967_295.0))
        );
    }

    #[test]
    fn unknown_output_origins_cannot_produce_an_action_position() {
        assert_eq!(
            translate_surface_position(Point::new(20.0, 30.0), None, Some((0, 0))),
            None
        );
        assert_eq!(
            translate_surface_position(Point::new(20.0, 30.0), Some((0, 0)), None),
            None
        );
    }

    #[test]
    fn crossing_between_owned_modal_surfaces_does_not_report_focus_loss() {
        assert!(!pointer_focus_was_lost(true, true));
        assert!(pointer_focus_was_lost(true, false));
        assert!(!pointer_focus_was_lost(false, true));
        assert!(!pointer_focus_was_lost(false, false));
    }

    #[test]
    fn entering_the_overlay_does_not_preselect_a_wedge() {
        assert!(!pointer_event_changes_selection(&PointerEventKind::Enter {
            serial: 1,
        }));
        assert!(pointer_event_changes_selection(&PointerEventKind::Motion {
            time: 2,
        }));
        assert!(!pointer_event_changes_selection(&PointerEventKind::Press {
            time: 3,
            button: BTN_LEFT,
            serial: 4,
        }));
    }

    #[test]
    fn feedback_purposes_keep_first_frame_and_hide_proof_distinct() {
        assert_ne!(
            PresentationFeedbackPurpose::FirstFrame,
            PresentationFeedbackPurpose::Hidden
        );
        assert_ne!(
            PresentationFeedbackPurpose::Ring { generation: 1 },
            PresentationFeedbackPurpose::FirstFrame
        );
        assert_ne!(
            PresentationFeedbackPurpose::Ring { generation: 1 },
            PresentationFeedbackPurpose::Ring { generation: 2 }
        );
    }

    #[test]
    fn warm_outcome_requires_every_reuse_fact_and_immediate_render_capacity() {
        let warm = OverlayShowOutcome {
            same_output: true,
            configure_reused: true,
            buffers_reused: true,
            ready_to_render: true,
        };
        assert!(warm.is_warm());
        for cold in [
            OverlayShowOutcome {
                same_output: false,
                ..warm
            },
            OverlayShowOutcome {
                configure_reused: false,
                ..warm
            },
            OverlayShowOutcome {
                buffers_reused: false,
                ..warm
            },
            OverlayShowOutcome {
                ready_to_render: false,
                ..warm
            },
        ] {
            assert!(!cold.is_warm());
        }
    }

    #[test]
    fn damage_union_clears_the_previous_and_current_radial_bounds() {
        let previous = DamageRect {
            x: 10,
            y: 20,
            width: 100,
            height: 80,
        };
        let current = DamageRect {
            x: 80,
            y: 5,
            width: 50,
            height: 40,
        };
        assert_eq!(
            union_damage(Some(previous), current),
            DamageRect {
                x: 10,
                y: 5,
                width: 120,
                height: 95,
            }
        );
        assert_eq!(union_damage(None, current), current);
    }

    #[test]
    fn argb8888_bytes_are_premultiplied_bgra_on_little_endian() {
        assert_eq!(premultiplied_bgra(200, 100, 50, 128), [25, 50, 100, 128]);
    }

    #[test]
    fn prepared_icons_are_composited_at_exact_integer_scales() {
        let item = MenuItem::leaf("item-0", "Item", swirl_core::menu::Action::exec(["true"]));
        let catalog = IconCatalog::for_test([
            (
                ("item-0".to_owned(), 1),
                solid_icon(ICON_LOGICAL_SIZE_PX, [0, 0, 255, 255]),
            ),
            (
                ("item-0".to_owned(), 2),
                solid_icon(ICON_LOGICAL_SIZE_PX * 2, [0, 255, 0, 255]),
            ),
        ]);
        for (scale, expected) in [(1, [0, 0, 255, 255]), (2, [0, 255, 0, 255])] {
            let physical_size = 300_i32 * scale;
            let canvas_len = usize::try_from(physical_size * physical_size * BYTES_PER_PIXEL)
                .expect("fixture canvas fits usize");
            let mut canvas = vec![0_u8; canvas_len];
            draw_menu_icons(
                &mut canvas,
                physical_size,
                physical_size,
                scale,
                Point::new(100.0, 100.0),
                None,
                std::slice::from_ref(&item),
                &catalog,
            );
            assert_eq!(
                canvas_pixel(&canvas, physical_size, 150 * scale, 100 * scale),
                expected
            );
            assert_eq!(
                canvas_pixel(&canvas, physical_size, 161 * scale, 100 * scale),
                [0, 0, 0, 0]
            );
        }
    }

    #[test]
    fn premultiplied_source_over_keeps_semitransparent_icon_edges_bright() {
        let icon = PreparedIcon::from_premultiplied_bgra(1, 1, vec![0, 0, 128, 128])
            .expect("half-transparent red is valid premultiplied BGRA");
        let mut canvas = vec![255, 0, 0, 255];
        composite_prepared_icon(
            &mut canvas,
            CanvasLayout {
                width: 1,
                height: 1,
            },
            PixelRect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            &icon,
        );
        assert_eq!(canvas, [127, 0, 128, 255]);
    }

    #[test]
    fn angular_icon_placement_is_deterministic_and_clockwise() {
        let origin = Point::new(100.0, 100.0);
        let right = icon_placement(origin, 0, 8).expect("valid placement");
        let bottom = icon_placement(origin, 2, 8).expect("valid placement");
        let left = icon_placement(origin, 4, 8).expect("valid placement");
        assert!((right.center.x - 150.0).abs() < 1.0e-9);
        assert!((right.center.y - 100.0).abs() < 1.0e-9);
        assert!((bottom.center.x - 100.0).abs() < 1.0e-9);
        assert!((bottom.center.y - 150.0).abs() < 1.0e-9);
        assert!((left.center.x - 50.0).abs() < 1.0e-9);
        assert!((left.center.y - 100.0).abs() < 1.0e-9);
        assert_eq!(right.logical_size, ICON_LOGICAL_SIZE_PX);

        let dense = icon_placement(origin, 0, 32).expect("valid dense placement");
        assert!((dense.center.x - 182.0).abs() < 1.0e-9);
        assert_eq!(dense.logical_size, 11);
    }

    #[test]
    fn sparse_icon_and_label_bounds_are_separate_and_within_damage_extent() {
        let origin = Point::new(150.0, 150.0);
        for item_count in 1..=MAX_WEDGE_LABEL_ITEMS {
            let label_width =
                logical_to_physical(f64::from(wedge_label_max_width(item_count)) + 4.0, 1)
                    .expect("bounded label width fits");
            // Includes the renderer's maximum glyph overhang and shadow row.
            let label_height = 19;
            let item_count_u32 = u32::try_from(item_count).expect("fixture count fits u32");
            for index in 0..item_count {
                let index_u32 = u32::try_from(index).expect("fixture index fits u32");
                let angle = TAU * f64::from(index_u32) / f64::from(item_count_u32);
                let icon = icon_destination_rect(
                    icon_placement(origin, index, item_count).expect("valid placement"),
                    1,
                )
                .expect("valid icon bounds");
                let label = centered_test_rect(
                    Point::new(
                        origin.x + angle.cos() * WEDGE_LABEL_RADIUS,
                        origin.y + angle.sin() * WEDGE_LABEL_RADIUS,
                    ),
                    label_width,
                    label_height,
                );
                assert!(
                    !rectangles_overlap(icon, label),
                    "item {index} of {item_count} overlaps"
                );
                for (x, y) in [
                    (label.x, label.y),
                    (label.x + label.width, label.y),
                    (label.x, label.y + label.height),
                    (label.x + label.width, label.y + label.height),
                ] {
                    assert!(f64::from((x - 150).abs()) <= OUTER_RADIUS + 2.0);
                    assert!(f64::from((y - 150).abs()) <= OUTER_RADIUS + 2.0);
                }
            }
        }
    }

    #[test]
    fn dense_icon_layout_stays_compact_and_clear_of_branch_markers() {
        let origin = Point::new(150.0, 150.0);
        for item_count in (MAX_WEDGE_LABEL_ITEMS + 1)..=MAX_ITEMS {
            for scale in 1..=4 {
                let placements = (0..item_count)
                    .map(|index| {
                        icon_destination_rect(
                            icon_placement(origin, index, item_count).expect("valid placement"),
                            scale,
                        )
                        .expect("valid icon bounds")
                    })
                    .collect::<Vec<_>>();
                for (index, placement) in placements.iter().enumerate() {
                    for (other_index, other) in placements[index + 1..].iter().enumerate() {
                        assert!(
                            !rectangles_overlap(*placement, *other),
                            "items {item_count} scale {scale}: {index} overlaps {}",
                            index + other_index + 1
                        );
                    }
                    for (x, y) in [
                        (placement.x, placement.y),
                        (placement.x + placement.width, placement.y),
                        (placement.x, placement.y + placement.height),
                        (
                            placement.x + placement.width,
                            placement.y + placement.height,
                        ),
                    ] {
                        let physical_origin = 150 * scale;
                        let radius = f64::from(x - physical_origin)
                            .hypot(f64::from(y - physical_origin))
                            / f64::from(scale);
                        assert!(radius < 99.0);
                    }
                }
            }
        }
    }

    #[test]
    fn absent_or_unsupported_prepared_icon_uses_procedural_fallback() {
        let item = MenuItem::leaf("item-0", "Item", swirl_core::menu::Action::exec(["true"]));
        let catalog = IconCatalog::for_test([(
            ("item-0".to_owned(), 1),
            solid_icon(ICON_LOGICAL_SIZE_PX, [0, 0, 255, 255]),
        )]);
        assert!(catalog.icon("item-0", 5).is_none());

        let scale = 5;
        let physical_size = 200 * scale;
        let canvas_len = usize::try_from(physical_size * physical_size * BYTES_PER_PIXEL)
            .expect("fixture canvas fits usize");
        let mut canvas = vec![0_u8; canvas_len];
        draw_menu_icons(
            &mut canvas,
            physical_size,
            physical_size,
            scale,
            Point::new(100.0, 100.0),
            None,
            std::slice::from_ref(&item),
            &catalog,
        );
        assert!(canvas_pixel(&canvas, physical_size, 720, 470)[3] > 0);
        assert_eq!(canvas_pixel(&canvas, physical_size, 750, 500), [0, 0, 0, 0]);
    }

    #[test]
    fn final_branch_affordance_pass_restores_marker_visibility() {
        let width = 300;
        let height = 300;
        let magenta = [255, 0, 255, 255];
        let mut canvas = vec![0_u8; usize::try_from(width * height * BYTES_PER_PIXEL).unwrap()];
        for pixel in canvas.chunks_exact_mut(BYTES_PER_PIXEL as usize) {
            pixel.copy_from_slice(&magenta);
        }
        draw_branch_affordances(
            &mut canvas,
            width,
            height,
            1,
            Point::new(150.0, 150.0),
            None,
            1,
            4,
        );
        let marker = canvas_pixel(&canvas, width, 254, 150);
        assert_eq!(marker, premultiplied_bgra(205, 220, 246, 245));
    }

    #[test]
    fn overlay_config_clones_keep_icon_snapshot_identity() {
        let mut config = overlay_config(1, 26.0);
        config.icons = Arc::new(IconCatalog::for_test([(
            ("item-0".to_owned(), 1),
            solid_icon(ICON_LOGICAL_SIZE_PX, [0, 0, 255, 255]),
        )]));
        let old_snapshot = config.clone();
        assert!(Arc::ptr_eq(&old_snapshot.menu, &config.menu));
        assert!(Arc::ptr_eq(&old_snapshot.icons, &config.icons));

        config.icons = Arc::new(IconCatalog::for_test([(
            ("item-0".to_owned(), 1),
            solid_icon(ICON_LOGICAL_SIZE_PX, [0, 255, 0, 255]),
        )]));
        assert!(Arc::ptr_eq(&old_snapshot.menu, &config.menu));
        assert!(!Arc::ptr_eq(&old_snapshot.icons, &config.icons));
        assert_eq!(
            old_snapshot.icons.icon("item-0", 1).unwrap().pixels_bgra()[..4],
            [0, 0, 255, 255]
        );
        assert_eq!(
            config.icons.icon("item-0", 1).unwrap().pixels_bgra()[..4],
            [0, 255, 0, 255]
        );
    }

    #[test]
    fn drawing_keeps_background_transparent_and_marks_selected_sector() {
        let width = 300_i32;
        let height = 300_i32;
        let canvas_len = usize::try_from(width * height * 4).expect("fixture fits usize");
        let mut normal = vec![0_u8; canvas_len];
        let mut selected = normal.clone();
        let origin = Point::new(150.0, 150.0);
        let scene = RadialScene {
            origin,
            item_count: 8,
            dead_zone_px: 26.0,
            selected: None,
            branch_mask: 0,
            depth: 0,
            parent: None,
            rotation: 0.0,
        };
        let damage = draw_radial_menu(&mut normal, width, height, 1, scene);
        draw_radial_menu(
            &mut selected,
            width,
            height,
            1,
            RadialScene {
                selected: Some(0),
                ..scene
            },
        );
        assert_eq!(&normal[..4], &[0, 0, 0, 0]);
        assert!(damage.width < width && damage.height < height);
        let sample = usize::try_from(((150 * width) + 230) * 4).expect("fixture fits usize");
        assert_ne!(&normal[sample..sample + 4], &selected[sample..sample + 4]);
        assert!(selected[sample + 3] > 0);
    }

    #[test]
    fn nested_paths_resolve_child_order_and_branch_label() {
        let config = nested_overlay_config();
        let root = config.ring().expect("root ring");
        assert_eq!(
            root.items.iter().map(MenuItem::id).collect::<Vec<_>>(),
            ["tools", "browser"]
        );
        assert_eq!(root.label, "Main");

        let child = menu_ring(&config.menu, &["tools".to_owned()]).expect("child ring");
        assert_eq!(
            child.items.iter().map(MenuItem::id).collect::<Vec<_>>(),
            ["terminal", "files"]
        );
        assert_eq!(child.label, "Tools");
        assert!(menu_ring(&config.menu, &["missing".to_owned()]).is_none());
    }

    #[test]
    fn branch_affordance_and_back_cue_change_only_their_bounded_regions() {
        let width = 300_i32;
        let height = 300_i32;
        let canvas_len =
            usize::try_from(width * height * BYTES_PER_PIXEL).expect("fixture canvas fits usize");
        let base = RadialScene {
            origin: Point::new(150.0, 150.0),
            item_count: 4,
            dead_zone_px: 26.0,
            selected: None,
            branch_mask: 0,
            depth: 0,
            parent: None,
            rotation: 0.0,
        };
        let mut plain = vec![0_u8; canvas_len];
        let mut nested = vec![0_u8; canvas_len];
        draw_radial_menu(&mut plain, width, height, 1, base);
        draw_radial_menu(
            &mut nested,
            width,
            height,
            1,
            RadialScene {
                branch_mask: 1,
                depth: 1,
                ..base
            },
        );
        let changed_pixels = plain
            .chunks_exact(BYTES_PER_PIXEL as usize)
            .zip(nested.chunks_exact(BYTES_PER_PIXEL as usize))
            .enumerate()
            .filter_map(|(index, (before, after))| (before != after).then_some(index))
            .collect::<Vec<_>>();
        assert!(!changed_pixels.is_empty());
        assert!(changed_pixels.iter().all(|index| {
            let x = i32::try_from(index % usize::try_from(width).unwrap()).unwrap();
            let y = i32::try_from(index / usize::try_from(width).unwrap()).unwrap();
            let radius = f64::from(x - 150).hypot(f64::from(y - 150));
            radius <= 27.0 || (97.0..=112.0).contains(&radius)
        }));
    }

    #[test]
    fn child_ring_labels_and_breadcrumb_render_at_integer_scales() {
        let config = nested_overlay_config();
        let path = vec!["tools".to_owned()];
        for scale in [1, 2] {
            let mut renderer = LabelRenderer::from_env()
                .expect("SWIRL_FONT must name the explicit test font; use the Nix dev shell");
            let prepared = prepare_menu_labels(&mut renderer, &config.menu, &path, scale)
                .expect("nested labels prepare");
            assert_eq!(prepared.path, path);
            assert_eq!(prepared.item_labels.len(), 2);
            let physical_size = 300_i32 * scale;
            let canvas_len = usize::try_from(physical_size * physical_size * BYTES_PER_PIXEL)
                .expect("fixture canvas fits usize");
            let mut ring_only = vec![0_u8; canvas_len];
            let scene = RadialScene {
                origin: Point::new(150.0, 150.0),
                item_count: 2,
                dead_zone_px: 26.0,
                selected: None,
                branch_mask: 0,
                depth: 1,
                parent: None,
                rotation: 0.0,
            };
            draw_radial_menu(&mut ring_only, physical_size, physical_size, scale, scene);
            let mut labeled = ring_only.clone();
            draw_menu_labels(
                &mut labeled,
                physical_size,
                physical_size,
                scale,
                scene.origin,
                None,
                &prepared,
            )
            .expect("nested labels draw");
            assert!(
                ring_only
                    .iter()
                    .zip(&labeled)
                    .any(|(before, after)| before != after)
            );
            let center =
                usize::try_from(((150 * scale * physical_size) + 150 * scale) * BYTES_PER_PIXEL)
                    .expect("center offset fits usize");
            let radius = usize::try_from(24 * scale * physical_size * BYTES_PER_PIXEL)
                .expect("center span fits usize");
            let start = center.saturating_sub(radius);
            let end = center.saturating_add(radius).min(labeled.len());
            assert!(
                ring_only[start..end]
                    .iter()
                    .zip(&labeled[start..end])
                    .any(|(before, after)| before != after)
            );
        }
    }

    #[test]
    fn labels_are_composited_over_wedges_at_integer_scales() {
        for scale in [1, 2] {
            let (ring_only, labeled, layout) = rendered_label_fixture(4, scale, None);
            assert_eq!(layout, LabelLayout::Wedges);
            assert!(
                ring_only
                    .iter()
                    .zip(&labeled)
                    .filter(|(before, after)| before != after)
                    .count()
                    > 100
            );

            let (selected_ring, selected_labels, _) = rendered_label_fixture(4, scale, Some(0));
            assert!(
                selected_ring
                    .iter()
                    .zip(&selected_labels)
                    .any(|(before, after)| before != after)
            );
        }
    }

    #[test]
    fn sparse_icon_and_label_pixels_are_both_present_without_overlap() {
        let config = overlay_config(4, 26.0);
        for scale in [1, 2] {
            let icon_size = ICON_LOGICAL_SIZE_PX
                .checked_mul(u32::try_from(scale).expect("fixture scale fits u32"))
                .expect("fixture icon size fits u32");
            let catalog = IconCatalog::for_test((0..4).map(|index| {
                (
                    (format!("item-{index}"), scale),
                    solid_icon(icon_size, [0, 0, 255, 255]),
                )
            }));
            let mut renderer = LabelRenderer::from_env()
                .expect("SWIRL_FONT must name the explicit test font; use the Nix dev shell");
            let prepared = prepare_menu_labels(&mut renderer, &config.menu, &config.path, scale)
                .expect("fixture labels prepare");
            let physical_size = 300_i32 * scale;
            let canvas_len = usize::try_from(physical_size * physical_size * BYTES_PER_PIXEL)
                .expect("fixture canvas fits usize");
            let mut icon_only = vec![0_u8; canvas_len];
            let scene = RadialScene {
                origin: Point::new(150.0, 150.0),
                item_count: 4,
                dead_zone_px: 26.0,
                selected: None,
                branch_mask: 0,
                depth: 0,
                parent: None,
                rotation: 0.0,
            };
            draw_radial_menu(&mut icon_only, physical_size, physical_size, scale, scene);
            let ring = config.ring().expect("fixture root ring");
            draw_menu_icons(
                &mut icon_only,
                physical_size,
                physical_size,
                scale,
                scene.origin,
                None,
                ring.items,
                &catalog,
            );
            let red_icon_pixels_before = icon_only
                .chunks_exact(BYTES_PER_PIXEL as usize)
                .filter(|pixel| *pixel == [0, 0, 255, 255])
                .count();
            assert!(red_icon_pixels_before > 0);

            let mut with_labels = icon_only.clone();
            draw_menu_labels(
                &mut with_labels,
                physical_size,
                physical_size,
                scale,
                scene.origin,
                None,
                &prepared,
            )
            .expect("fixture labels draw");
            let red_icon_pixels_after = with_labels
                .chunks_exact(BYTES_PER_PIXEL as usize)
                .filter(|pixel| *pixel == [0, 0, 255, 255])
                .count();
            assert_eq!(red_icon_pixels_after, red_icon_pixels_before);
            assert!(
                icon_only
                    .iter()
                    .zip(&with_labels)
                    .any(|(before, after)| before != after)
            );
        }
    }

    #[test]
    fn dense_rings_render_the_current_label_in_a_center_callout() {
        let (ring_only, neutral, layout) = rendered_label_fixture(9, 1, None);
        assert_eq!(layout, LabelLayout::Callout);
        assert_ne!(ring_only, neutral);

        let (_, selected, _) = rendered_label_fixture(9, 1, Some(0));
        assert_ne!(neutral, selected);
    }

    #[test]
    fn sector_zero_is_right_and_indices_run_clockwise() {
        assert_eq!(nominal_sector(0.0, 8), 0);
        assert_eq!(nominal_sector(TAU / 4.0, 8), 2);
        assert_eq!(nominal_sector(TAU - 0.01, 8), 0);
    }

    #[test]
    fn configure_zero_uses_output_fallback() {
        assert_eq!(nonzero_or(0, 1920), 1920);
        assert_eq!(nonzero_or(1080, 1200), 1080);
    }

    #[test]
    fn buffer_size_applies_integer_scale() {
        assert_eq!(
            buffer_dimensions(1920, 1080, 2).unwrap(),
            (3840, 2160, 15_360)
        );
    }

    #[test]
    fn near_edge_presentation_moves_inward_without_changing_the_origin() {
        let origin = Point::new(8.0, 1_075.0);
        let presentation = pull_presentation_inward(origin, 1_920, 1_080, OUTER_RADIUS);
        assert_eq!(origin, Point::new(8.0, 1_075.0));
        assert_eq!(presentation, Point::new(124.0, 956.0));
    }

    #[allow(clippy::cast_possible_truncation)]
    fn egui_fixture(
        config: &OverlayConfig,
        scale: i32,
        selected: Option<usize>,
    ) -> (Vec<u8>, Vec<u8>) {
        let mut shaper = LabelRenderer::from_env().expect("test font");
        let prepared = prepare_menu_labels(&mut shaper, &config.menu, &config.path, scale).unwrap();
        let ring = config.ring().unwrap();
        let half_size = (swirl_core::navigation::marking_ring_radius(
            ring.items.len(),
            !config.path.is_empty(),
        ) * 1.15
            + 60.0)
            .ceil();
        let size = i32::try_from(half_size as i64).unwrap() * 2 * scale;
        let scene = RadialScene {
            origin: Point::new(half_size, half_size),
            item_count: ring.items.len(),
            dead_zone_px: config.dead_zone_px(),
            selected,
            branch_mask: branch_mask(ring.items),
            depth: config.path.len(),
            parent: None,
            rotation: 0.0,
        };
        let mut expected = vec![0; usize::try_from(size * size * 4).unwrap()];
        draw_radial_menu(&mut expected, size, size, scale, scene);
        draw_menu_icons(
            &mut expected,
            size,
            size,
            scale,
            scene.origin,
            selected,
            ring.items,
            &config.icons,
        );
        draw_menu_labels(
            &mut expected,
            size,
            size,
            scale,
            scene.origin,
            selected,
            &prepared,
        )
        .unwrap();
        draw_branch_affordances(
            &mut expected,
            size,
            size,
            scale,
            scene.origin,
            selected,
            scene.branch_mask,
            scene.item_count,
        );
        let mut actual = vec![0; expected.len()];
        let mut renderer = egui_renderer::EguiRenderer::default();
        renderer
            .draw(
                &mut actual,
                size,
                size,
                scale,
                scene,
                &prepared,
                &config.icons,
            )
            .unwrap();
        // Exercise texture reuse and selection replacement in the actual path.
        let mut replacement = actual.clone();
        renderer
            .draw(
                &mut replacement,
                size,
                size,
                scale,
                RadialScene {
                    selected: Some((selected.unwrap_or(0) + 1) % scene.item_count),
                    ..scene
                },
                &prepared,
                &config.icons,
            )
            .unwrap();
        renderer
            .draw(
                &mut replacement,
                size,
                size,
                scale,
                scene,
                &prepared,
                &config.icons,
            )
            .unwrap();
        assert!(
            actual == replacement,
            "redraw must not accumulate alpha or retain a previous selection"
        );
        (expected, actual)
    }

    #[test]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    fn egui_connected_nodes_at_integer_scales() {
        for scale in [1, 2, 3] {
            for count in [1, 2, 4, 8, 9, 16, 32] {
                let config = overlay_config(count, 26.0);
                let (reference, actual) = egui_fixture(&config, scale, Some(0));
                let size = i32::try_from((actual.len() / 4).isqrt()).unwrap();
                let center = size / 2;
                assert_eq!(canvas_pixel(&actual, size, 0, 0), [0; 4]);
                // Connected nodes leave the old annulus transparent between spokes.
                if matches!(count, 1 | 2 | 4) {
                    assert_eq!(
                        canvas_pixel(&actual, size, center + 60 * scale, center + 60 * scale)[3],
                        0
                    );
                }
                assert!(
                    canvas_pixel(
                        &actual,
                        size,
                        center
                            + (swirl_core::navigation::marking_ring_radius(count, false)
                                * 1.15
                                * f64::from(scale))
                            .round() as i32,
                        center
                    )[3] > 200,
                    "east node is visible"
                );
                assert!(actual != reference, "node layout replaces the wedge layout");
                if let Ok(directory) = std::env::var("SWIRL_RENDER_FIXTURES")
                    && scale == 1
                {
                    save_fixture_png(&directory, &format!("egui-{count}"), &actual, size);
                    save_fixture_png(&directory, &format!("reference-{count}"), &reference, size);
                }
            }
        }
    }

    #[test]
    fn egui_connected_nested_ring_and_prepared_icon_content() {
        let mut config = nested_overlay_config();
        for path in [vec![], vec!["tools".to_owned()]] {
            config.path = path;
            config.icons = Arc::new(IconCatalog::for_test([(
                ("terminal".to_owned(), 1),
                solid_icon(20, [50, 90, 120, 128]),
            )]));
            let (reference, actual) = egui_fixture(&config, 1, None);
            assert!(actual != reference);
            let size = i32::try_from((actual.len() / 4).isqrt()).unwrap();
            assert!(canvas_pixel(&actual, size, size / 2 + 132, size / 2)[3] > 200);
            if let Ok(directory) = std::env::var("SWIRL_RENDER_FIXTURES") {
                save_fixture_png(
                    &directory,
                    &format!("egui-depth-{}", config.path.len()),
                    &actual,
                    size,
                );
            }
        }
    }

    pub(super) fn save_fixture_png(directory: &str, name: &str, canvas: &[u8], size: i32) {
        std::fs::create_dir_all(directory).unwrap();
        let file =
            std::fs::File::create(std::path::Path::new(directory).join(format!("{name}.png")))
                .unwrap();
        let mut encoder = png::Encoder::new(
            file,
            u32::try_from(size).unwrap(),
            u32::try_from(size).unwrap(),
        );
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let rgba: Vec<u8> = canvas
            .chunks_exact(4)
            .flat_map(|p| {
                let channel = |v: u8| {
                    if p[3] == 0 {
                        0
                    } else {
                        u8::try_from((u32::from(v) * 255 / u32::from(p[3])).min(255)).unwrap()
                    }
                };
                [channel(p[2]), channel(p[1]), channel(p[0]), p[3]]
            })
            .collect();
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&rgba)
            .unwrap();
    }

    #[test]
    fn egui_draws_shaped_label_ink_at_the_prepared_positions() {
        let config = overlay_config(4, 26.0);
        let (reference, actual) = egui_fixture(&config, 1, Some(0));
        let mut shaper = LabelRenderer::from_env().unwrap();
        let labels = prepare_menu_labels(&mut shaper, &config.menu, &[], 1).unwrap();
        let _ = reference;
        let size = i32::try_from((actual.len() / 4).isqrt()).unwrap();
        let label = labels.center_labels.get(0).unwrap();
        let (left, top) = centered_label_origin(
            Point::new(f64::from(size) / 2.0, f64::from(size) / 2.0),
            1,
            label,
        )
        .unwrap();
        let mut checked = 0;
        for (offset, &alpha) in label.mask().iter().enumerate() {
            if alpha < 240 {
                continue;
            }
            let x = left + i32::try_from(offset % usize::try_from(label.width()).unwrap()).unwrap();
            let y = top + i32::try_from(offset / usize::try_from(label.width()).unwrap()).unwrap();
            let observed = canvas_pixel(&actual, size, x, y);
            assert!(
                observed[0] > 200 && observed[1] > 200 && observed[2] > 200,
                "center label ink missing"
            );
            checked += 1;
        }
        assert!(checked > 10);
    }

    #[test]
    fn egui_replaces_texture_snapshots_on_ring_menu_and_scale_changes() {
        let mut renderer = egui_renderer::EguiRenderer::default();
        let mut shaper = LabelRenderer::from_env().unwrap();
        let mut config = nested_overlay_config();
        for (path, scale) in [
            (vec![], 1),
            (vec!["tools".to_owned()], 1),
            (vec!["tools".to_owned()], 2),
            (vec![], 1),
        ] {
            config.path = path;
            let prepared =
                prepare_menu_labels(&mut shaper, &config.menu, &config.path, scale).unwrap();
            let ring = config.ring().unwrap();
            let scene = RadialScene {
                origin: Point::new(150.0, 150.0),
                item_count: ring.items.len(),
                dead_zone_px: config.dead_zone_px(),
                selected: Some(0),
                branch_mask: branch_mask(ring.items),
                depth: config.path.len(),
                parent: None,
                rotation: 0.0,
            };
            let size = 300 * scale;
            let mut actual = vec![0; usize::try_from(size * size * 4).unwrap()];
            let mut fresh = actual.clone();
            renderer
                .draw(
                    &mut actual,
                    size,
                    size,
                    scale,
                    scene,
                    &prepared,
                    &config.icons,
                )
                .unwrap();
            egui_renderer::EguiRenderer::default()
                .draw(
                    &mut fresh,
                    size,
                    size,
                    scale,
                    scene,
                    &prepared,
                    &config.icons,
                )
                .unwrap();
            assert!(
                actual == fresh,
                "stale texture data after ring or scale change: path={:?} scale={scale}, differing bytes={}, first={:?}",
                config.path,
                actual.iter().zip(&fresh).filter(|(a, b)| a != b).count(),
                actual
                    .iter()
                    .zip(&fresh)
                    .enumerate()
                    .find(|(_, (a, b))| a != b)
            );
            // A reload may retain the same path and scale but replaces the
            // immutable snapshot identity. It must refresh texture ownership.
            config.menu = Arc::new((*config.menu).clone());
        }
    }
}
