//! Daemon event loop and composition root.

mod file_drag;
mod host;
use host::Host;

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::error::Error;
use std::fs::{self, DirBuilder, Metadata, Permissions};
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::net::sockopt::socket_peercred;
use rustix::process::getuid;
use smithay_client_toolkit::reexports::calloop::{
    EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction,
    channel::{Channel, Event as ChannelEvent},
    generic::Generic,
};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use swirl_control::{
    ProtocolError, Request, Response, control_socket_path, request_frame_limit, write_response,
};
use swirl_core::geometry::Point;
use swirl_core::menu::{Action, Menu, MenuItem};
use swirl_core::navigation::{Navigation, NavigationError, NavigationTransition, NavigationUpdate};
use swirl_core::session::{
    ExplicitCancellationReason, InvocationId, Selection, Session, SessionEffect, SessionEvent,
    SessionPhase,
};
use thiserror::Error;
use wayland_client::{
    Connection, Dispatch, QueueHandle, globals::registry_queue_init, protocol::wl_callback,
};

use crate::action_runner::{
    ActionContext, ActionOutcome, ActionReport, ActionRunner, DEFAULT_REAP_INTERVAL, ReapError,
    SpawnError, action_executable_name,
};
use crate::config::{self, MenuSnapshot, ValidatedConfig};
use crate::config_watcher::{ConfigWatchEvent, ConfigWatcher};
use crate::hyprland;
use crate::icon_catalog::IconCatalog;
use crate::metric_clock::{ClockTimestamp, MetricClockError, sample_clock};
use crate::overlay::{
    FileLabels, KeyboardCommand, Overlay, OverlayConfig, OverlayError, OverlayEvent,
    OverlayHideOutcome, OverlayShowOutcome, PresentationMetadata,
};
use crate::portal_shortcuts::{
    PortalActivationToken, PortalCancellationReason, PortalRetryReason, PortalShortcutBackend,
    PortalShortcutConfig, PortalShortcutEvent,
};
use crate::script::{
    CallbackContext, GenerationId, MenuFactoryContext, PreparedGeneration, ScriptEvent,
    ScriptWorker,
};
use crate::wayland_io::FileDragTarget;
use file_drag::{AutomaticFileDrag, FileInvocation};

const MAX_CONTROL_CLIENTS: usize = 32;
const MAIN_MENU_ID: &str = "main";
const MAIN_SHORTCUT_ID: &str = "main";

/// Runs the persistent user daemon.
///
/// # Errors
///
/// Returns an error when required session services cannot be initialized or
/// the event loop loses a required connection.
pub fn run() -> Result<(), Box<dyn Error>> {
    let config_path = config::config_path()?;
    let (mut config_watcher, config_events) = ConfigWatcher::spawn(&config_path)?;
    let (scripts, script_events) = ScriptWorker::spawn()?;
    let initial = scripts.load_initial(config_path.clone()).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("TOML configuration rejected ({})", error.log_reason()),
        )
    })?;
    let (mut daemon, source) = if ovenling_hotkeys::x11_session() {
        let host = Host::X11(Box::new(crate::overlay::x11::Overlay::new()?));
        (
            Daemon::new(
                host,
                FileDragTarget::default(),
                initial,
                scripts,
                config_path,
            ),
            None,
        )
    } else {
        let connection = Connection::connect_to_env()?;
        let (globals, mut event_queue) = registry_queue_init::<Daemon>(&connection)?;
        let qh = event_queue.handle();
        let overlay = Overlay::bind(&globals, &qh, &connection)?;
        let file_drag_target = FileDragTarget::bind(&globals, &qh);
        let host = Host::Wayland {
            overlay: Box::new(overlay),
            qh,
            connection: connection.clone(),
        };
        let mut daemon = Daemon::new(host, file_drag_target, initial, scripts, config_path);
        event_queue.roundtrip(&mut daemon)?;
        (daemon, Some(WaylandSource::new(connection, event_queue)))
    };

    let socket_path = control_socket_path()?;
    let (listener, _socket_guard) = bind_control_socket(&socket_path)?;
    let mut event_loop = EventLoop::<Daemon>::try_new()?;
    let loop_handle = event_loop.handle();
    daemon.shortcut_wake = ovenling_hotkeys::supported().then(|| event_loop.get_signal());
    daemon.refresh_shortcuts();
    if let Some(source) = source {
        source.insert(loop_handle.clone())?;
    } else if let Host::X11(x) = &daemon.overlay {
        loop_handle
            .insert_source(
                Generic::new(x.display(), Interest::READ, Mode::Level),
                |_, _, _| Ok(PostAction::Continue),
            )
            .map_err(|e| e.error)?;
    }
    insert_control_listener(&loop_handle, listener)?;
    insert_gamepad_source(&loop_handle)?;
    let (dmenu_listener, _dmenu_guard) =
        bind_control_socket(&socket_path.with_file_name("dmenu.sock"))?;
    insert_dmenu_listener(&loop_handle, dmenu_listener)?;
    let _tray = crate::entry::tray();
    insert_config_watch_source(&loop_handle, config_events)?;
    insert_script_source(&loop_handle, script_events)?;

    eprintln!(
        "event=daemon_ready socket={} menu={} config_revision={}",
        socket_path.display(),
        daemon.config.value.default_menu_id(),
        daemon.config.revision
    );
    log_icon_catalog(daemon.config.revision, &daemon.config.icons);
    let mut shortcut_backend = start_portal_shortcuts(&loop_handle, &mut daemon);
    dispatch_events(&mut event_loop, &mut daemon)?;

    if let Some(backend) = shortcut_backend.as_mut()
        && let Err(error) = backend.shutdown()
    {
        eprintln!("event=shortcut_backend state=unavailable stage=shutdown error={error:?}");
    }
    if let Err(error) = config_watcher.shutdown() {
        eprintln!("event=config_watcher state=unavailable stage=shutdown error={error:?}");
    }
    if let Err(error) = daemon.scripts.shutdown() {
        eprintln!(
            "event=script_worker state=unavailable stage=shutdown reason={}",
            error.log_reason()
        );
    }
    daemon.reap_actions();
    let detached_actions = daemon.actions.running_count();
    if detached_actions > 0 {
        eprintln!("event=actions_detached count={detached_actions}");
    }
    daemon.overlay.force_teardown();
    daemon.overlay.flush();
    eprintln!("event=daemon_stopped");
    Ok(())
}

fn dispatch_events(
    event_loop: &mut EventLoop<'_, Daemon>,
    daemon: &mut Daemon,
) -> Result<(), Box<dyn Error>> {
    let loop_handle = event_loop.handle();
    while daemon.running {
        // Drag transfers use a separate socket or pipe. Wake on data instead of
        // polling, even if the pointer stays still throughout the offer.
        let fd = match &daemon.overlay {
            Host::Wayland { .. } => daemon.file_drag_target.transfer_fd(),
            Host::X11(x) => x.transfer_fd(),
        };
        let transfer = fd
            .map(|fd| {
                loop_handle
                    .insert_source(
                        Generic::new(fd.try_clone_to_owned()?, Interest::READ, Mode::Level),
                        |_, _, _| Ok(PostAction::Continue),
                    )
                    .map_err(|e| e.error)
            })
            .transpose()?;
        event_loop.dispatch(daemon.dispatch_timeout(), daemon)?;
        if let Some(token) = transfer {
            loop_handle.remove(token);
        }
        daemon.dispatch_iteration()?;
    }

    Ok(())
}

pub(crate) struct Daemon {
    pub(crate) overlay: Host,
    pub(crate) file_drag_target: FileDragTarget,

    session: Session<InvocationSnapshot>,
    config: RuntimeConfig,
    scripts: ScriptWorker,
    config_path: PathBuf,
    retired_generations: Vec<GenerationId>,
    actions: ActionRunner,
    active: Option<ActiveInvocation>,
    next_invocation_id: InvocationId,
    last_action: Option<String>,
    presentation_clock_id: Option<u32>,
    shortcut_status: ShortcutStatus,
    global_shortcuts: ovenling_hotkeys::Session<crate::global_shortcuts::Target>,
    shortcut_wake: Option<LoopSignal>,
    held: Option<(u32, InvocationId)>,
    gamepad: crate::gamepad::State,
    control_clients: usize,
    dmenu: Option<crate::dmenu::Pending>,
    running: bool,
}

struct ActiveInvocation {
    invocation_id: InvocationId,
    menu_id: String,
    config_revision: u64,
    config_generation: GenerationId,
    stage: InvocationStage,
    output_name: String,
    output_scale: f64,
    output_size: Point,
    automatic_file_drag: Option<AutomaticFileDrag>,
    file: Option<FileInvocation>,
    navigation: Navigation,
    ring_generation: u64,
    ring_ready: bool,
    pending_position: Option<Point>,
    pointer_position: Point,
    behavior: crate::config::MenuBehavior,
    activation_started_at: Instant,
    activation_metric_started_at: ActivationMetricStart,
    overlay_show_outcome: Option<OverlayShowOutcome>,
    hide_metric_started_at: Option<ClockTimestamp>,
    source: ActivationSource,
    sticky_tap_ms: u32,
    portal_release_state: PortalReleaseState,
    cancellation_requested: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PortalReleaseState {
    Held,
    Released,
    Sticky,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InvocationStage {
    Preparing,
    Active,
}

impl ActiveInvocation {
    const fn is_preparing(&self) -> bool {
        matches!(self.stage, InvocationStage::Preparing)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PointerMotionOutcome {
    Ignored,
    PendingPresentation,
    Grabbed,
    Neutral,
    Leaf,
    Branch,
    RingChanged,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PrimaryButtonAction {
    Ignore,
    StayOpen,
    Cancel,
    ActivateBranch,
    ReleaseLeaf,
}

#[derive(Clone, Debug)]
struct InvocationSnapshot {
    selection_only: bool,
    menu: Arc<MenuSnapshot>,
    icons: Arc<IconCatalog>,
    generation: GenerationId,
}

impl InvocationSnapshot {
    fn menu(&self) -> &Menu {
        &self.menu.menu
    }
}

#[derive(Debug)]
struct RuntimeConfig {
    revision: u64,
    value: Arc<ValidatedConfig>,
    icons: Arc<IconCatalog>,
    generation: GenerationId,
    dynamic_menus: Arc<HashSet<String>>,
    status: ConfigStatus,
}

impl RuntimeConfig {
    fn new(
        value: Arc<ValidatedConfig>,
        icons: Arc<IconCatalog>,
        generation: GenerationId,
        dynamic_menus: Arc<HashSet<String>>,
    ) -> Self {
        Self {
            revision: 1,
            value,
            icons,
            generation,
            dynamic_menus,
            status: ConfigStatus::Loaded,
        }
    }

    fn snapshot(&self, menu_id: &str) -> Option<Arc<InvocationSnapshot>> {
        self.value.menu(menu_id).map(|menu| {
            Arc::new(InvocationSnapshot {
                selection_only: false,
                menu,
                icons: Arc::clone(&self.icons),
                generation: self.generation,
            })
        })
    }

    fn install(
        &mut self,
        value: Arc<ValidatedConfig>,
        icons: Arc<IconCatalog>,
        generation: GenerationId,
        dynamic_menus: Arc<HashSet<String>>,
    ) -> Option<(u64, GenerationId)> {
        let revision = self.revision.checked_add(1)?;
        let previous = self.generation;
        self.revision = revision;
        self.value = value;
        self.icons = icons;
        self.generation = generation;
        self.dynamic_menus = dynamic_menus;
        self.status = ConfigStatus::Loaded;
        Some((revision, previous))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConfigStatus {
    Loaded,
    Stale,
    Unavailable,
}

impl ConfigStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Loaded => "loaded",
            Self::Stale => "stale",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ActivationSource {
    Control,
    Automatic,
    FileDrag,
    FilePaths,
    Portal {
        shortcut_id: String,
        activation: PortalActivationToken,
        timestamp_ms: u64,
    },
}

impl ActivationSource {
    const fn as_str(&self) -> &'static str {
        match self {
            Self::Control | Self::Automatic => "control",
            Self::FileDrag => "file_drag",
            Self::FilePaths => "file_paths",
            Self::Portal { .. } => "portal",
        }
    }
    fn matches_portal(&self, shortcut_id: &str, activation: PortalActivationToken) -> bool {
        matches!(
            self,
            Self::Portal {
                shortcut_id: active_shortcut_id,
                activation: active_activation,
                ..
            } if active_shortcut_id == shortcut_id && *active_activation == activation
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ShortcutStatus {
    Starting,
    Ready,
    Reconnecting,
    Denied,
    Unavailable,
}

impl ShortcutStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Ready => "ready",
            Self::Reconnecting => "reconnecting",
            Self::Denied => "denied",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ShortcutStatusEvent {
    Ready,
    Retrying,
    Denied,
    Unavailable,
}

fn transition_shortcut_status(
    current: ShortcutStatus,
    event: ShortcutStatusEvent,
) -> ShortcutStatus {
    match event {
        ShortcutStatusEvent::Ready => ShortcutStatus::Ready,
        ShortcutStatusEvent::Retrying | ShortcutStatusEvent::Unavailable
            if current == ShortcutStatus::Denied =>
        {
            ShortcutStatus::Denied
        }
        ShortcutStatusEvent::Retrying => ShortcutStatus::Reconnecting,
        ShortcutStatusEvent::Denied => ShortcutStatus::Denied,
        ShortcutStatusEvent::Unavailable => ShortcutStatus::Unavailable,
    }
}

#[derive(Clone, Copy, Debug)]
enum ActivationMetricStart {
    WaitingForPresentationClock,
    Sample(ClockTimestamp),
    Failed(MetricClockError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OverlayHiddenAuthorization {
    /// The target's hidden frame was presented before this server barrier was queued.
    TargetPresented,
    /// The barrier may complete cleanup, but must revoke any pending action first.
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct OverlayHiddenCallbackData {
    invocation_id: InvocationId,
    authorization: OverlayHiddenAuthorization,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OverlayHiddenCallbackAction {
    Ignore,
    CompletePresented,
    CancelThenComplete,
}

impl Daemon {
    fn refresh_shortcuts(&mut self) {
        // A key reserved by another application must not prevent menu edits.
        // Session::set keeps the previous registrations on failure.
        if let Err(error) = self.apply_shortcuts() {
            eprintln!("event=global_shortcuts state=unavailable error={error:?}");
        }
    }

    fn apply_shortcuts(&mut self) -> Result<(), String> {
        let Some(wake) = self.shortcut_wake.clone() else {
            return Ok(());
        };
        let root = self.config_path.parent().ok_or("Missing menu directory")?;
        let bindings = crate::global_shortcuts::load(root, &self.config.value)?;
        self.global_shortcuts
            .set("ing.ovenl.swirl", bindings, move || wake.wakeup())?;
        self.cancel_unregistered_hold();
        Ok(())
    }

    fn cancel_unregistered_hold(&mut self) {
        if let Some((id, invocation)) = self.held
            && !self.global_shortcuts.contains(id)
        {
            self.held = None;
            self.cancel(Some(invocation));
        }
    }

    fn dispatch_iteration(&mut self) -> Result<(), Box<dyn Error>> {
        self.dispatch_x11()?;
        self.dispatch_shortcuts();
        self.maintain_file_drag_target();
        self.expire_pending_file_drag();
        match self.overlay.maintain() {
            Ok(true) => self.desktop_locked(),
            Ok(false) => {}
            Err(error) => {
                self.overlay.force_teardown();
                self.overlay.flush();
                return Err(error.into());
            }
        }
        let pending = self
            .active
            .as_ref()
            .filter(|active| active.ring_ready)
            .and_then(|active| {
                active
                    .navigation
                    .pause()
                    .filter(|(_, deadline)| *deadline <= active.activation_started_at.elapsed())
                    .map(|(position, _)| (active.invocation_id, position))
            });
        if let Some((id, position)) = pending {
            self.pointer_motion(id, position);
        }
        self.reap_actions();
        Ok(())
    }
    fn dispatch_x11(&mut self) -> Result<(), OverlayError> {
        use crate::overlay::x11::Signal;
        let remaining = self.file_drag_timeout();
        let Host::X11(x) = &mut self.overlay else {
            return Ok(());
        };
        let events = x.poll(remaining)?;
        for event in events {
            match event {
                Signal::Input(event) => self.on_overlay_event(event),
                Signal::File(event) => self.on_file_drag_event(event),
                Signal::First(id) if self.session.invocation_id() == Some(id) => {
                    eprintln!("event=first_frame invocation_id={id} source=x11_server_ack");
                    self.first_frame_ready(id);
                }
                Signal::Ring(id, generation) => self.ring_presented(id, generation, true),
                Signal::Hidden(id)
                    if self.session.invocation_id() == Some(id)
                        && self.session.phase() == SessionPhase::Hiding =>
                {
                    eprintln!("event=overlay_hidden invocation_id={id} source=x11_server_ack");
                    self.complete_overlay_hidden(id);
                }
                Signal::First(_) | Signal::Hidden(_) => {}
            }
        }
        Ok(())
    }

    fn dispatch_shortcuts(&mut self) {
        use ovenling_hotkeys::Activation;
        while let Some(event) = self.global_shortcuts.poll() {
            match event {
                Activation::Pressed(id, target) => {
                    if let Some(current) = self.active.as_ref().map(|active| active.invocation_id) {
                        self.cancel(Some(current));
                        continue;
                    }
                    let response = if target.drag {
                        self.show_file_drag()
                    } else if let Some(menu) = &target.menu {
                        self.show_named(menu)
                    } else {
                        self.show_default()
                    };
                    match response {
                        Response::Shown { id: invocation } if target.hold => {
                            self.held = Some((id, invocation));
                        }
                        Response::Error { code, .. } => {
                            eprintln!("event=global_shortcut state=suppressed reason={code}");
                        }
                        _ => {}
                    }
                }
                Activation::Released(id, _) => {
                    if let Some((key, invocation)) = self.held
                        && id == key
                    {
                        self.held = None;
                        if let Some(active) = self
                            .active
                            .as_mut()
                            .filter(|a| a.invocation_id == invocation)
                        {
                            if !active.behavior.release_to_activate
                                && (active.navigation.hover_mode()
                                    || active.activation_started_at.elapsed()
                                        <= Duration::from_millis(u64::from(active.sticky_tap_ms)))
                            {
                                active.portal_release_state = PortalReleaseState::Sticky;
                                active.navigation.set_gesture_enabled(false);
                            } else {
                                self.release(Some(invocation));
                            }
                        }
                    }
                }
                Activation::Disconnected(reason) | Activation::Revoked(_, reason) => {
                    self.cancel_unregistered_hold();
                    eprintln!("event=global_shortcut state=unavailable reason={reason:?}");
                }
            }
        }
    }

    fn desktop_locked(&mut self) {
        if let Some(active) = self.active.as_ref().filter(|active| active.is_preparing()) {
            self.cancel_preparing(
                active.invocation_id,
                ExplicitCancellationReason::SessionLocked,
            );
            return;
        }
        let Some(invocation_id) = self.session.invocation_id() else {
            return;
        };
        if let Some(active) = self.active.as_mut() {
            active.cancellation_requested = true;
        }
        self.mark_hide_requested(invocation_id);
        let effects = self.session.handle(SessionEvent::Cancelled {
            invocation_id,
            reason: ExplicitCancellationReason::SessionLocked,
        });
        // The extension has already hidden/revoked these windows. Their
        // presentation feedback cannot complete while locked; perform the
        // Hide effect by destroying the native roots and acknowledge only a
        // cancelled invocation, never a pending action.
        debug_assert!(
            effects
                .iter()
                .all(|effect| matches!(effect, SessionEffect::Hide { .. }))
        );
        self.overlay.force_teardown();
        self.schedule_cancelled_hide_ack(invocation_id);
        eprintln!("event=cancel invocation_id={invocation_id} reason=SessionLocked");
    }

    fn dispatch_timeout(&self) -> Option<Duration> {
        let gesture = self
            .active
            .as_ref()
            .filter(|active| active.ring_ready && self.session.phase() == SessionPhase::Tracking)
            .and_then(|active| {
                active.navigation.pause().map(|(_, deadline)| {
                    deadline.saturating_sub(active.activation_started_at.elapsed())
                })
            });
        [
            self.actions.has_running().then_some(DEFAULT_REAP_INTERVAL),
            gesture,
            self.overlay.maintenance_timeout(),
            self.file_drag_target.poll_interval(),
            self.file_drag_timeout(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn new(
        overlay: Host,
        file_drag_target: FileDragTarget,
        initial: PreparedGeneration,
        scripts: ScriptWorker,
        config_path: PathBuf,
    ) -> Self {
        Self {
            overlay,
            file_drag_target,
            session: Session::new(),
            config: RuntimeConfig::new(
                initial.config,
                initial.icons,
                initial.id,
                initial.dynamic_menus,
            ),
            scripts,
            config_path,
            retired_generations: Vec::new(),
            actions: ActionRunner::new(),
            active: None,
            next_invocation_id: 1,
            last_action: None,
            presentation_clock_id: None,
            global_shortcuts: ovenling_hotkeys::Session::default(),
            shortcut_wake: None,
            held: None,
            shortcut_status: ShortcutStatus::Starting,
            gamepad: crate::gamepad::State::default(),
            control_clients: 0,
            dmenu: None,
            running: true,
        }
    }

    fn handle_request(&mut self, request: Request) -> Response {
        match request {
            Request::ShowDefault => self.show_default(),
            Request::Show { menu_id } => self.show_named(&menu_id),
            Request::Drag => self.show_file_drag(),
            Request::Files { paths } => self.show_file_paths(&paths),
            Request::Release { id } => self.release(Some(id)),
            Request::ReleaseCurrent => self.release(None),
            Request::Cancel { id } => self.cancel(id),
            Request::Status => Response::Status {
                text: self.status_text(),
            },
            Request::Quit => {
                if let Some(invocation_id) = self.session.invocation_id() {
                    self.cancel_session(invocation_id, ExplicitCancellationReason::ShortcutBackend);
                } else if let Some(invocation_id) =
                    self.active.as_ref().map(|active| active.invocation_id)
                {
                    self.cancel_preparing(
                        invocation_id,
                        ExplicitCancellationReason::ShortcutBackend,
                    );
                }
                self.running = false;
                Response::Ok {
                    text: "daemon stopping".to_owned(),
                }
            }
        }
    }

    fn show_menu(&mut self, menu_id: &str, source: ActivationSource) -> Response {
        self.show_menu_with_snapshot(menu_id, source, None)
    }

    fn resolve_menu_conditions(
        &self,
        requested: &str,
        menu: Arc<MenuSnapshot>,
        temporary: bool,
        pointer: &hyprland::PointerSnapshot,
        window: Option<&hyprland::ActiveWindow>,
    ) -> Result<(String, Arc<MenuSnapshot>), Response> {
        // Temporary dmenu definitions are independent of configured routing.
        if temporary {
            return Ok((requested.to_owned(), menu));
        }
        let id = self
            .config
            .value
            .resolve_menu(requested, window, pointer)
            .ok_or_else(|| {
                response_error("conditions_not_met", "the menu conditions do not match")
            })?;
        Ok((
            id.to_owned(),
            self.config
                .value
                .menu(id)
                .expect("resolved configured menu"),
        ))
    }

    fn activation_metric_start(&self) -> ActivationMetricStart {
        self.presentation_clock_id.map_or(
            ActivationMetricStart::WaitingForPresentationClock,
            |clock_id| match sample_clock(clock_id) {
                Ok(timestamp) => ActivationMetricStart::Sample(timestamp),
                Err(error) => ActivationMetricStart::Failed(error),
            },
        )
    }

    fn invocation_busy(&self) -> bool {
        self.session.phase() != SessionPhase::Idle
            || self.active.is_some()
            || self.actions.input_running()
    }

    fn capture_menu_context(
        &self,
        menu_id: &str,
        temporary: bool,
    ) -> Result<(hyprland::PointerSnapshot, Option<hyprland::ActiveWindow>), Response> {
        let needs_window = !temporary && self.config.value.condition_needs_window(menu_id);
        // Capture before a pointer probe or menu can change focus.
        self.overlay.capture_context(needs_window).map_err(|error| {
            eprintln!("event=activation_failed stage=desktop error={error:?}");
            response_error("platform_error", "failed to capture the pointer position")
        })
    }

    fn show_menu_with_snapshot(
        &mut self,
        menu_id: &str,
        source: ActivationSource,
        temporary: Option<Arc<InvocationSnapshot>>,
    ) -> Response {
        self.show_menu_with_context(menu_id, source, temporary, None)
    }

    fn show_menu_with_context(
        &mut self,
        menu_id: &str,
        source: ActivationSource,
        temporary: Option<Arc<InvocationSnapshot>>,
        file: Option<FileInvocation>,
    ) -> Response {
        if self.invocation_busy() {
            return response_error("busy", "a menu or keyboard action is already active");
        }
        let Some(menu) = temporary
            .as_ref()
            .map(|snapshot| Arc::clone(&snapshot.menu))
            .or_else(|| self.config.value.menu(menu_id))
        else {
            return response_error("unknown_menu", "the requested menu is not configured");
        };
        let activation_started_at = Instant::now();
        let activation_metric_started_at = self.activation_metric_start();
        let (snapshot, window) = match self.capture_menu_context(menu_id, temporary.is_some()) {
            Ok(snapshot) => snapshot,
            Err(error) => return error,
        };
        let (resolved_id, menu) = match self.resolve_menu_conditions(
            menu_id,
            menu,
            temporary.is_some(),
            &snapshot,
            window.as_ref(),
        ) {
            Ok(resolved) => resolved,
            Err(error) => return error,
        };
        let menu_id = resolved_id.as_str();
        let behavior = menu.behavior;
        let dynamic = temporary.is_none() && self.config.dynamic_menus.contains(menu_id);
        let Some(invocation_id) = self.allocate_invocation_id() else {
            return response_error("id_exhausted", "invocation identifiers are exhausted");
        };
        let output_size = Point::new(
            snapshot.monitor.logical_size.width,
            snapshot.monitor.logical_size.height,
        );
        let navigation = navigation_for_menu(
            snapshot.local,
            output_size,
            behavior,
            self.config.value.interaction().geometry.rotation_radians,
            matches!(source, ActivationSource::Portal { .. }),
        );
        self.active = Some(ActiveInvocation {
            invocation_id,
            menu_id: menu_id.to_owned(),
            config_revision: self.config.revision,
            config_generation: self.config.generation,
            stage: if dynamic {
                InvocationStage::Preparing
            } else {
                InvocationStage::Active
            },
            output_name: snapshot.monitor.name,
            output_scale: snapshot.monitor.scale,
            output_size,
            automatic_file_drag: (source == ActivationSource::Automatic)
                .then(|| AutomaticFileDrag::new(Arc::clone(&self.config.value), snapshot.local)),
            file,
            navigation,
            ring_generation: 0,
            ring_ready: false,
            pending_position: None,
            pointer_position: snapshot.local,
            behavior,
            activation_started_at,
            activation_metric_started_at,
            overlay_show_outcome: None,
            hide_metric_started_at: None,
            source,
            sticky_tap_ms: self.config.value.interaction().sticky_tap_ms,
            portal_release_state: PortalReleaseState::Held,
            cancellation_requested: false,
        });

        self.log_press(invocation_id);
        if dynamic {
            return self.show_dynamic_menu(invocation_id, menu_id);
        }

        let Some(config_snapshot) = temporary.or_else(|| self.config.snapshot(menu_id)) else {
            self.active = None;
            return response_error("unknown_menu", "the requested menu is not configured");
        };
        if let Err(error) = self.start_prepared_invocation(invocation_id, config_snapshot) {
            eprintln!(
                "event=activation_failed invocation_id={invocation_id} stage=overlay error={error:?}"
            );
            self.cancel_session(
                invocation_id,
                ExplicitCancellationReason::CompositorDisconnected,
            );
            return response_error("overlay_error", "failed to open the Wayland overlay");
        }

        Response::Shown { id: invocation_id }
    }

    fn show_dynamic_menu(&mut self, invocation_id: InvocationId, menu_id: &str) -> Response {
        if let Err(error) = self.queue_dynamic_menu(invocation_id, menu_id) {
            self.active = None;
            eprintln!(
                "event=menu_prepare_failed invocation_id={invocation_id} menu={menu_id:?} reason={}",
                error.log_reason()
            );
            return response_error("script_error", "failed to prepare the dynamic menu");
        }
        eprintln!(
            "event=menu_prepare_started invocation_id={invocation_id} menu={menu_id:?} generation={}",
            self.config.generation.get()
        );
        Response::Shown { id: invocation_id }
    }

    fn queue_dynamic_menu(
        &self,
        invocation_id: InvocationId,
        menu_id: &str,
    ) -> Result<(), crate::script::ScriptError> {
        let active = self
            .active
            .as_ref()
            .filter(|active| active.invocation_id == invocation_id)
            .ok_or(crate::script::ScriptError::Invalid {
                reason: "missing_context",
            })?;
        self.scripts.prepare_menu(
            self.config.generation,
            menu_id.to_owned(),
            MenuFactoryContext {
                invocation_id,
                menu_id: menu_id.to_owned(),
                source: active.source.as_str(),
                output_name: active.output_name.clone(),
                output_scale: active.output_scale,
            },
        )
    }

    fn start_prepared_invocation(
        &mut self,
        invocation_id: InvocationId,
        config_snapshot: Arc<InvocationSnapshot>,
    ) -> Result<(), RuntimeEffectError> {
        let effects = self.session.handle(SessionEvent::Pressed {
            invocation_id,
            config_snapshot,
        });
        self.apply_effects(effects)
    }

    fn release(&mut self, requested: Option<InvocationId>) -> Response {
        let Some(invocation_id) = self.match_active_invocation(requested) else {
            return response_error("stale_invocation", "the requested invocation is not active");
        };
        if self.is_file_drag(invocation_id) {
            return response_error("drag_active", "release the dragged files over an action");
        }
        if self.awaiting_ordinary_pointer(invocation_id) {
            return response_error("pointer_pending", "the menu has not received pointer focus");
        }
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.behavior.click_required && !active.behavior.release_to_activate)
        {
            active.portal_release_state = PortalReleaseState::Sticky;
            active.navigation.set_gesture_enabled(false);
            return Response::Ok {
                text: format!("awaiting click {invocation_id}"),
            };
        }
        if let Some(active) = &self.active
            && active.navigation.selected_index().is_none()
            && let Some(response) = self.confirm_center(invocation_id, active.pointer_position)
        {
            return response;
        }
        self.confirm_selection(Some(invocation_id))
    }

    // Only explicit releases can commit a center. Never arm it on motion.
    fn confirm_center(&mut self, id: InvocationId, position: Point) -> Option<Response> {
        if self.awaiting_ordinary_pointer(id)
            || !arm_center_for_release(&mut self.session, self.active.as_ref()?, id, position)
        {
            return None;
        }
        Some(self.release_armed(id))
    }

    fn confirm_selection(&mut self, requested: Option<InvocationId>) -> Response {
        let Some(invocation_id) = self.match_active_invocation(requested) else {
            return response_error("stale_invocation", "the requested invocation is not active");
        };
        if self.awaiting_ordinary_pointer(invocation_id) {
            return response_error("pointer_pending", "the menu has not received pointer focus");
        }
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.invocation_id == invocation_id && active.is_preparing())
        {
            self.cancel_preparing(invocation_id, ExplicitCancellationReason::ShortcutBackend);
            eprintln!("event=release invocation_id={invocation_id} state=cancelled_preparing");
            return Response::Ok {
                text: format!("released {invocation_id}"),
            };
        }
        if let Some(active) = &self.active {
            arm_selected_leaf_for_release(&mut self.session, active);
        }
        self.release_armed(invocation_id)
    }

    fn release_armed(&mut self, invocation_id: InvocationId) -> Response {
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.invocation_id == invocation_id)
        {
            active.portal_release_state = PortalReleaseState::Released;
        }
        self.mark_hide_requested(invocation_id);
        let effects = self
            .session
            .handle(SessionEvent::Released { invocation_id });
        if let Err(error) = self.apply_effects(effects) {
            eprintln!("event=release_failed invocation_id={invocation_id} error={error:?}");
            return response_error("overlay_error", "failed to hide the Wayland overlay");
        }
        eprintln!("event=release invocation_id={invocation_id}");
        Response::Ok {
            text: format!("released {invocation_id}"),
        }
    }

    fn cancel(&mut self, requested: Option<InvocationId>) -> Response {
        let Some(invocation_id) = self.match_active_invocation(requested) else {
            return response_error("stale_invocation", "the requested invocation is not active");
        };
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.invocation_id == invocation_id && active.is_preparing())
        {
            self.cancel_preparing(invocation_id, ExplicitCancellationReason::ShortcutBackend);
            return Response::Ok {
                text: format!("cancelled {invocation_id}"),
            };
        }
        self.cancel_session(invocation_id, ExplicitCancellationReason::ShortcutBackend);
        Response::Ok {
            text: format!("cancelled {invocation_id}"),
        }
    }

    fn cancel_session(&mut self, invocation_id: InvocationId, reason: ExplicitCancellationReason) {
        let was_active = self.session.invocation_id() == Some(invocation_id);
        if was_active {
            self.file_drag_target.cancel(invocation_id);
            if let Some(active) = self
                .active
                .as_mut()
                .filter(|active| active.invocation_id == invocation_id)
            {
                active.cancellation_requested = true;
            }
            self.mark_hide_requested(invocation_id);
        }
        let effects = self.session.handle(SessionEvent::Cancelled {
            invocation_id,
            reason,
        });
        if let Err(error) = self.apply_effects(effects) {
            eprintln!("event=cancel_failed invocation_id={invocation_id} error={error:?}");
        }
        if was_active {
            eprintln!("event=cancel invocation_id={invocation_id} reason={reason:?}");
        }
    }

    fn cancel_preparing(
        &mut self,
        invocation_id: InvocationId,
        reason: ExplicitCancellationReason,
    ) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.invocation_id == invocation_id && active.is_preparing())
        {
            self.active = None;
            self.release_retired_generations();
            eprintln!(
                "event=menu_prepare_cancelled invocation_id={invocation_id} reason={reason:?}"
            );
        }
    }

    fn mark_hide_requested(&mut self, invocation_id: InvocationId) {
        let metric_sample = self.presentation_clock_id.and_then(|clock_id| {
            match sample_clock(clock_id) {
                Ok(timestamp) => Some(timestamp),
                Err(error) => {
                    eprintln!(
                        "event=metric_clock_failed invocation_id={invocation_id} stage=hide_start error={error:?}"
                    );
                    None
                }
            }
        });
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.invocation_id == invocation_id)
            && active.hide_metric_started_at.is_none()
        {
            active.hide_metric_started_at = metric_sample;
        }
    }

    fn match_active_invocation(&self, requested: Option<InvocationId>) -> Option<InvocationId> {
        let active = self.session.invocation_id().or_else(|| {
            self.active
                .as_ref()
                .filter(|active| active.is_preparing())
                .map(|active| active.invocation_id)
        })?;
        if requested.is_none_or(|requested| requested == active) {
            Some(active)
        } else {
            None
        }
    }

    fn allocate_invocation_id(&mut self) -> Option<InvocationId> {
        let invocation_id = self.next_invocation_id;
        self.next_invocation_id = invocation_id.checked_add(1)?;
        Some(invocation_id)
    }

    fn apply_effects(
        &mut self,
        effects: Vec<SessionEffect<InvocationSnapshot>>,
    ) -> Result<(), RuntimeEffectError> {
        let mut effects = VecDeque::from(effects);
        while let Some(effect) = effects.pop_front() {
            match effect {
                SessionEffect::Show {
                    invocation_id,
                    config_snapshot,
                } => {
                    if let Some(active) = self.active.as_mut() {
                        active.fit_opening_menu(&config_snapshot);
                    }
                    let (output_name, origin) = self
                        .active
                        .as_ref()
                        .filter(|active| active.invocation_id == invocation_id)
                        .map(|active| (active.output_name.clone(), active.navigation.origin()))
                        .ok_or(RuntimeEffectError::MissingInvocation(invocation_id))?;
                    let outcome = self.overlay.show(OverlayConfig {
                        invocation_id,
                        output_name,
                        origin,
                        menu: Arc::clone(&config_snapshot.menu),
                        icons: Arc::clone(&config_snapshot.icons),
                        path: Vec::new(),
                        ring_generation: 0,
                        file_drag: self.accepts_file_drag(invocation_id),
                        discover_input: self.accepts_file_drag(invocation_id),
                        file_labels: self
                            .active
                            .as_ref()
                            .map_or(FileLabels::None, ActiveInvocation::file_labels),
                    })?;
                    if let Some(active) = self
                        .active
                        .as_mut()
                        .filter(|active| active.invocation_id == invocation_id)
                    {
                        active.overlay_show_outcome = Some(outcome);
                    }
                    eprintln!(
                        "event=surface_show invocation_id={invocation_id} class={} same_output={} configure_reused={} buffers_reused={} ready_to_render={}",
                        if outcome.is_warm() { "warm" } else { "cold" },
                        outcome.same_output,
                        outcome.configure_reused,
                        outcome.buffers_reused,
                        outcome.ready_to_render
                    );
                    self.overlay.flush();
                }
                SessionEffect::Hide { invocation_id } => match self.overlay.hide(invocation_id) {
                    Ok(OverlayHideOutcome::AwaitingPresentation) => {
                        self.overlay.flush();
                    }
                    Ok(OverlayHideOutcome::NoVisibleContent) => {
                        self.schedule_cancelled_hide_ack(invocation_id);
                    }
                    Err(error) => {
                        self.revoke_pending_commit(invocation_id);
                        self.schedule_cancelled_hide_ack(invocation_id);
                        return Err(error.into());
                    }
                },
                SessionEffect::Execute {
                    invocation_id,
                    config_snapshot,
                    leaf_id,
                } => {
                    if config_snapshot.selection_only {
                        if let Some(pending) = self.dmenu.take() {
                            let _ = pending.reply.try_send(Response::Ok { text: leaf_id });
                        }
                    } else {
                        self.start_action(invocation_id, &config_snapshot, &leaf_id);
                    }
                    self.active = None;
                    self.release_retired_generations();
                }
            }
        }
        Ok(())
    }

    fn start_action(
        &mut self,
        invocation_id: InvocationId,
        snapshot: &InvocationSnapshot,
        leaf_id: &str,
    ) {
        let interaction_ms = self
            .active
            .as_ref()
            .filter(|active| active.invocation_id == invocation_id)
            .map_or(0, |active| {
                active.activation_started_at.elapsed().as_millis()
            });
        let Some(action) = snapshot
            .menu()
            .item_by_id(leaf_id)
            .and_then(MenuItem::action)
        else {
            eprintln!(
                "event=action_failed invocation_id={invocation_id} leaf_id={leaf_id:?} reason=missing_leaf_action"
            );
            return;
        };

        if let Some(handler) = action.handler_id() {
            let Some(active) = self
                .active
                .as_ref()
                .filter(|active| active.invocation_id == invocation_id)
            else {
                eprintln!(
                    "event=callback_failed invocation_id={invocation_id} leaf_id={leaf_id:?} reason=missing_context"
                );
                return;
            };
            let context = CallbackContext {
                invocation_id,
                menu_id: active.menu_id.clone(),
                item_id: leaf_id.to_owned(),
                source: active.source.as_str(),
                output_name: active.output_name.clone(),
                output_scale: active.output_scale,
            };
            match self.scripts.invoke(snapshot.generation, handler, context) {
                Ok(()) => eprintln!(
                    "event=callback_started invocation_id={invocation_id} leaf_id={leaf_id:?} generation={}",
                    snapshot.generation.get()
                ),
                Err(error) => eprintln!(
                    "event=callback_failed invocation_id={invocation_id} leaf_id={leaf_id:?} reason={}",
                    error.log_reason()
                ),
            }
            return;
        }
        self.spawn_static_action(invocation_id, leaf_id, action, interaction_ms);
    }

    fn spawn_static_action(
        &mut self,
        invocation_id: InvocationId,
        leaf_id: &str,
        action: &Action,
        interaction_ms: u128,
    ) {
        if matches!(action, Action::Input { .. })
            && self
                .active
                .as_ref()
                .is_some_and(|active| active.invocation_id != invocation_id)
        {
            eprintln!(
                "event=action_failed invocation_id={invocation_id} reason=another_overlay_active"
            );
            return;
        }
        let context = ActionContext::new(invocation_id, leaf_id);
        let files = self
            .active
            .as_ref()
            .filter(|active| active.invocation_id == invocation_id)
            .and_then(|active| active.file.as_ref())
            .map_or(&[][..], FileInvocation::paths);
        match self.actions.spawn_with_files(context, action, files) {
            Ok(ticket) => {
                let executable = action_executable_name(action);
                eprintln!(
                    "event=action_started invocation_id={invocation_id} ticket={} leaf_id={leaf_id:?} executable={executable:?} args=redacted interaction_ms={interaction_ms}",
                    ticket.get()
                );
                self.last_action = Some(leaf_id.to_owned());
            }
            Err(report) => log_action_spawn_failure(&report),
        }
    }

    fn release_retired_generations(&mut self) {
        for generation in self.retired_generations.drain(..) {
            if let Err(error) = self.scripts.release(generation) {
                eprintln!(
                    "event=script_generation state=release_failed generation={} reason={}",
                    generation.get(),
                    error.log_reason()
                );
            }
        }
    }

    fn reap_actions(&mut self) {
        let batch = self.actions.reap_finished();
        for report in batch.completed {
            log_action_completion(&report);
        }
        for error in batch.errors {
            log_action_reap_error(&error);
        }
    }

    fn on_config_watch_event(&mut self, event: ConfigWatchEvent) {
        match event {
            ConfigWatchEvent::Changed => {
                if let Err(error) = self.scripts.reload(self.config_path.clone()) {
                    self.config.status = ConfigStatus::Stale;
                    eprintln!(
                        "event=config_reload state=rejected config_revision={} reason={}",
                        self.config.revision,
                        error.log_reason()
                    );
                }
            }
            ConfigWatchEvent::Unavailable(error) => {
                self.config.status = ConfigStatus::Unavailable;
                eprintln!(
                    "event=config_watcher state=unavailable config_revision={} error={error:?}",
                    self.config.revision
                );
            }
        }
    }

    fn on_script_event(&mut self, event: ScriptEvent) {
        match event {
            ScriptEvent::Reloaded(prepared) => {
                let prepared_id = prepared.id;
                let default_menu = prepared.config.default_menu_id().to_owned();
                let menu_count = prepared.config.menu_ids().len();
                let Some((revision, previous)) = self.config.install(
                    prepared.config,
                    prepared.icons,
                    prepared.id,
                    prepared.dynamic_menus,
                ) else {
                    self.config.status = ConfigStatus::Stale;
                    let _ = self.scripts.release(prepared_id);
                    eprintln!(
                        "event=config_reload state=rejected reason=revision_exhausted config_revision={}",
                        self.config.revision
                    );
                    return;
                };
                self.refresh_shortcuts();
                let active_uses_previous = self
                    .session
                    .config_snapshot()
                    .is_some_and(|snapshot| snapshot.generation == previous)
                    || self
                        .active
                        .as_ref()
                        .is_some_and(|active| active.config_generation == previous);
                if active_uses_previous {
                    self.retired_generations.push(previous);
                } else if let Err(error) = self.scripts.release(previous) {
                    eprintln!(
                        "event=script_generation state=release_failed generation={} reason={}",
                        previous.get(),
                        error.log_reason()
                    );
                }
                eprintln!(
                    "event=config_reload state=loaded config_revision={revision} generation={} default_menu={default_menu} menu_count={menu_count}",
                    prepared.id.get()
                );
                log_icon_catalog(revision, &self.config.icons);
            }
            ScriptEvent::ReloadRejected(error) => {
                self.config.status = ConfigStatus::Stale;
                eprintln!(
                    "event=config_reload state=rejected config_revision={} reason={}",
                    self.config.revision,
                    error.log_reason()
                );
            }
            ScriptEvent::CallbackCompleted {
                invocation_id,
                leaf_id,
                action,
            } => self.on_callback_completed(invocation_id, &leaf_id, action),
            ScriptEvent::CallbackFailed {
                invocation_id,
                leaf_id,
                reason,
            } => eprintln!(
                "event=callback_failed invocation_id={invocation_id} leaf_id={leaf_id:?} reason={reason}"
            ),
            ScriptEvent::ProviderCommandCompleted {
                invocation_id,
                leaf_id,
                command,
            } => eprintln!(
                "event=provider_command_finished invocation_id={invocation_id} leaf_id={leaf_id:?} command={command} outcome=success cache=invalidated"
            ),
            ScriptEvent::ProviderCommandFailed {
                invocation_id,
                leaf_id,
                command,
                reason,
            } => eprintln!(
                "event=provider_command_finished invocation_id={invocation_id} leaf_id={leaf_id:?} command={command} outcome=failed reason={reason} cache=invalidated"
            ),
            ScriptEvent::MenuPrepared {
                invocation_id,
                generation,
                menu_id,
                menu,
                icons,
                cache_hit,
            } => {
                eprintln!(
                    "event=dynamic_menu_cache invocation_id={invocation_id} menu={menu_id:?} state={}",
                    if cache_hit { "hit" } else { "refreshed" }
                );
                self.on_menu_prepared(invocation_id, generation, &menu_id, menu, icons);
            }
            ScriptEvent::MenuPreparationFailed {
                invocation_id,
                generation,
                menu_id,
                reason,
            } => self.on_menu_preparation_failed(invocation_id, generation, &menu_id, reason),
        }
    }

    fn on_callback_completed(
        &mut self,
        invocation_id: InvocationId,
        leaf_id: &str,
        action: Option<Action>,
    ) {
        match action {
            Some(action) if action.handler_id().is_none() => {
                self.spawn_static_action(invocation_id, leaf_id, &action, 0);
            }
            Some(_) => eprintln!(
                "event=callback_failed invocation_id={invocation_id} leaf_id={leaf_id:?} reason=invalid_nested_callback"
            ),
            None => eprintln!(
                "event=callback_finished invocation_id={invocation_id} leaf_id={leaf_id:?} outcome=no_action"
            ),
        }
    }

    fn on_menu_prepared(
        &mut self,
        invocation_id: InvocationId,
        generation: GenerationId,
        menu_id: &str,
        menu: Arc<MenuSnapshot>,
        icons: Arc<IconCatalog>,
    ) {
        let Some(active) = self
            .active
            .as_mut()
            .filter(|active| prepared_menu_matches(active, invocation_id, generation, menu_id))
        else {
            eprintln!("event=menu_prepare_ignored invocation_id={invocation_id} reason=stale");
            return;
        };
        active.stage = InvocationStage::Active;
        let snapshot = Arc::new(InvocationSnapshot {
            selection_only: false,
            menu,
            icons,
            generation,
        });
        if let Err(error) = self.start_prepared_invocation(invocation_id, snapshot) {
            eprintln!(
                "event=activation_failed invocation_id={invocation_id} stage=overlay error={error:?}"
            );
            self.cancel_session(
                invocation_id,
                ExplicitCancellationReason::CompositorDisconnected,
            );
        } else {
            eprintln!(
                "event=menu_prepare_finished invocation_id={invocation_id} menu={menu_id:?} generation={} outcome=shown",
                generation.get()
            );
        }
    }

    fn on_menu_preparation_failed(
        &mut self,
        invocation_id: InvocationId,
        generation: GenerationId,
        menu_id: &str,
        reason: &str,
    ) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| prepared_menu_matches(active, invocation_id, generation, menu_id))
        {
            self.active = None;
            self.release_retired_generations();
            eprintln!(
                "event=menu_prepare_failed invocation_id={invocation_id} menu={menu_id:?} generation={} reason={reason}",
                generation.get()
            );
        } else {
            eprintln!("event=menu_prepare_ignored invocation_id={invocation_id} reason=stale");
        }
    }

    fn on_script_channel_closed(&mut self) {
        self.config.status = ConfigStatus::Unavailable;
        eprintln!("event=script_worker state=unavailable reason=event_channel_closed");
    }

    fn on_config_channel_closed(&mut self) {
        self.config.status = ConfigStatus::Unavailable;
        eprintln!(
            "event=config_watcher state=unavailable config_revision={} reason=event_channel_closed",
            self.config.revision
        );
    }

    fn status_text(&self) -> String {
        let phase = if self
            .active
            .as_ref()
            .is_some_and(ActiveInvocation::is_preparing)
        {
            "preparing"
        } else {
            match self.session.phase() {
                SessionPhase::Idle => "idle",
                SessionPhase::Opening => "opening",
                SessionPhase::Tracking => "tracking",
                SessionPhase::Hiding => "hiding",
            }
        };
        let invocation = self
            .session
            .invocation_id()
            .or_else(|| {
                self.active
                    .as_ref()
                    .filter(|active| active.is_preparing())
                    .map(|active| active.invocation_id)
            })
            .map_or_else(|| "none".to_owned(), |id| id.to_string());
        let last_action = self.last_action.as_deref().unwrap_or("none");
        format!(
            "phase={phase} invocation={invocation} visible={} sticky={} running_actions={} last_action={last_action} shortcut={} config={} config_revision={} default_menu={} global_shortcuts={}",
            self.overlay.is_visible(),
            self.active
                .as_ref()
                .is_some_and(|active| active.portal_release_state == PortalReleaseState::Sticky),
            self.actions.running_count(),
            self.shortcut_status.as_str(),
            self.config.status.as_str(),
            self.config.revision,
            self.config.value.default_menu_id(),
            self.global_shortcuts.count()
        )
    }

    fn log_press(&self, invocation_id: InvocationId) {
        let Some(active) = self
            .active
            .as_ref()
            .filter(|active| active.invocation_id == invocation_id)
        else {
            return;
        };
        match &active.source {
            ActivationSource::Control
            | ActivationSource::Automatic
            | ActivationSource::FileDrag
            | ActivationSource::FilePaths => {
                eprintln!(
                    "event=press invocation_id={invocation_id} menu={} config_revision={} source={}",
                    active.menu_id,
                    active.config_revision,
                    active.source.as_str()
                );
            }
            ActivationSource::Portal {
                shortcut_id,
                activation,
                timestamp_ms,
            } => {
                eprintln!(
                    "event=press invocation_id={invocation_id} menu={} config_revision={} source=portal shortcut_id={shortcut_id:?} portal_token={activation} portal_timestamp_ms={timestamp_ms}",
                    active.menu_id, active.config_revision
                );
            }
        }
    }

    fn on_portal_shortcut_event(&mut self, event: PortalShortcutEvent) {
        match event {
            PortalShortcutEvent::Ready {
                portal_version,
                shortcut_id,
                menu_id,
                effective_trigger,
            } => self.portal_ready(
                portal_version,
                &shortcut_id,
                &menu_id,
                effective_trigger.as_deref(),
            ),
            PortalShortcutEvent::Pressed {
                shortcut_id,
                menu_id,
                activation,
                timestamp_ms,
            } => self.portal_pressed(&shortcut_id, &menu_id, activation, timestamp_ms),
            PortalShortcutEvent::Released {
                shortcut_id,
                menu_id,
                activation,
                timestamp_ms,
            } => self.portal_released(&shortcut_id, &menu_id, activation, timestamp_ms),
            PortalShortcutEvent::Cancelled {
                shortcut_id,
                menu_id,
                activation,
                reason,
            } => self.portal_cancelled(&shortcut_id, &menu_id, activation, reason),
            PortalShortcutEvent::Retrying {
                reason,
                attempt,
                delay,
            } => {
                self.shortcut_status =
                    transition_shortcut_status(self.shortcut_status, ShortcutStatusEvent::Retrying);
                self.cancel_active_portal(ExplicitCancellationReason::PortalDisconnected);
                log_portal_retry(&reason, attempt, delay);
            }
            PortalShortcutEvent::ApprovalDenied { response } => {
                self.shortcut_status =
                    transition_shortcut_status(self.shortcut_status, ShortcutStatusEvent::Denied);
                eprintln!(
                    "event=shortcut_backend state=denied backend=portal response={response:?}"
                );
            }
            PortalShortcutEvent::Unavailable { reason } => {
                self.shortcut_status = transition_shortcut_status(
                    self.shortcut_status,
                    ShortcutStatusEvent::Unavailable,
                );
                self.cancel_active_portal(ExplicitCancellationReason::PortalDisconnected);
                eprintln!(
                    "event=shortcut_backend state=unavailable backend=portal reason={reason:?}"
                );
            }
            PortalShortcutEvent::Error { stage, message } => {
                self.shortcut_status = transition_shortcut_status(
                    self.shortcut_status,
                    ShortcutStatusEvent::Unavailable,
                );
                self.cancel_active_portal(ExplicitCancellationReason::PortalDisconnected);
                eprintln!(
                    "event=shortcut_backend state=unavailable backend=portal stage={stage:?} error={message:?}"
                );
            }
        }
    }

    fn portal_ready(
        &mut self,
        portal_version: u32,
        shortcut_id: &str,
        menu_id: &str,
        effective_trigger: Option<&str>,
    ) {
        if shortcut_id != MAIN_SHORTCUT_ID || menu_id != MAIN_MENU_ID {
            self.shortcut_status =
                transition_shortcut_status(self.shortcut_status, ShortcutStatusEvent::Unavailable);
            eprintln!(
                "event=shortcut_backend state=unavailable backend=portal reason=unexpected_binding shortcut_id={shortcut_id:?} menu_id={menu_id:?}"
            );
            return;
        }
        self.shortcut_status =
            transition_shortcut_status(self.shortcut_status, ShortcutStatusEvent::Ready);
        eprintln!(
            "event=shortcut_backend state=ready backend=portal portal_version={portal_version} shortcut_id={shortcut_id:?} menu_id={menu_id:?} trigger={effective_trigger:?}"
        );
    }

    fn portal_pressed(
        &mut self,
        shortcut_id: &str,
        menu_id: &str,
        activation: PortalActivationToken,
        timestamp_ms: u64,
    ) {
        if self.shortcut_status != ShortcutStatus::Ready
            || shortcut_id != MAIN_SHORTCUT_ID
            || menu_id != MAIN_MENU_ID
        {
            eprintln!(
                "event=shortcut_press state=ignored backend=portal shortcut_id={shortcut_id:?} menu_id={menu_id:?} portal_token={activation} reason=not_ready_or_unknown"
            );
            return;
        }
        let source = ActivationSource::Portal {
            shortcut_id: shortcut_id.to_owned(),
            activation,
            timestamp_ms,
        };
        let target_menu_id = self.config.value.default_menu_id().to_owned();
        match self.show_menu(&target_menu_id, source) {
            Response::Shown { id } => eprintln!(
                "event=shortcut_press state=accepted backend=portal shortcut_id={shortcut_id:?} portal_token={activation} invocation_id={id} menu={target_menu_id}"
            ),
            Response::Error { code, .. } => eprintln!(
                "event=shortcut_press state=suppressed backend=portal shortcut_id={shortcut_id:?} portal_token={activation} reason={code:?}"
            ),
            response => eprintln!(
                "event=shortcut_press state=suppressed backend=portal shortcut_id={shortcut_id:?} portal_token={activation} reason=unexpected_response response={response:?}"
            ),
        }
    }

    fn portal_released(
        &mut self,
        shortcut_id: &str,
        menu_id: &str,
        activation: PortalActivationToken,
        timestamp_ms: u64,
    ) {
        let Some(invocation_id) = self.match_portal_invocation(shortcut_id, activation, true)
        else {
            eprintln!(
                "event=shortcut_release state=ignored backend=portal shortcut_id={shortcut_id:?} menu_id={menu_id:?} portal_token={activation} portal_timestamp_ms={timestamp_ms} reason=stale"
            );
            return;
        };
        if self.latch_sticky_tap(invocation_id, timestamp_ms) {
            eprintln!(
                "event=shortcut_release state=latched backend=portal shortcut_id={shortcut_id:?} portal_token={activation} portal_timestamp_ms={timestamp_ms} invocation_id={invocation_id}"
            );
            return;
        }
        match self.release(Some(invocation_id)) {
            Response::Ok { .. } => eprintln!(
                "event=shortcut_release state=accepted backend=portal shortcut_id={shortcut_id:?} portal_token={activation} portal_timestamp_ms={timestamp_ms} invocation_id={invocation_id}"
            ),
            Response::Error { code, .. } => eprintln!(
                "event=shortcut_release state=ignored backend=portal shortcut_id={shortcut_id:?} portal_token={activation} portal_timestamp_ms={timestamp_ms} invocation_id={invocation_id} reason={code:?}"
            ),
            _ => {}
        }
    }

    fn latch_sticky_tap(&mut self, invocation_id: InvocationId, release_timestamp_ms: u64) -> bool {
        let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.invocation_id == invocation_id)
        else {
            return false;
        };
        if active.behavior.release_to_activate
            || (!active.navigation.hover_mode() && !is_sticky_tap(active, release_timestamp_ms))
        {
            return false;
        }
        active.portal_release_state = PortalReleaseState::Sticky;
        active.navigation.set_gesture_enabled(false);
        true
    }

    fn portal_cancelled(
        &mut self,
        shortcut_id: &str,
        menu_id: &str,
        activation: PortalActivationToken,
        reason: PortalCancellationReason,
    ) {
        let Some(invocation_id) = self.match_portal_invocation(shortcut_id, activation, false)
        else {
            eprintln!(
                "event=shortcut_cancel state=ignored backend=portal shortcut_id={shortcut_id:?} menu_id={menu_id:?} portal_token={activation} reason=stale"
            );
            return;
        };
        let core_reason = match reason {
            PortalCancellationReason::SessionClosed
            | PortalCancellationReason::PortalDisconnected => {
                ExplicitCancellationReason::PortalDisconnected
            }
            PortalCancellationReason::ShortcutRemoved => {
                ExplicitCancellationReason::ShortcutBackend
            }
        };
        if self
            .active
            .as_ref()
            .is_some_and(ActiveInvocation::is_preparing)
        {
            self.cancel_preparing(invocation_id, core_reason);
        } else {
            self.cancel_session(invocation_id, core_reason);
        }
        eprintln!(
            "event=shortcut_cancel state=accepted backend=portal shortcut_id={shortcut_id:?} portal_token={activation} invocation_id={invocation_id} reason={reason:?}"
        );
    }

    fn match_portal_invocation(
        &self,
        shortcut_id: &str,
        activation: PortalActivationToken,
        require_unreleased: bool,
    ) -> Option<InvocationId> {
        match_portal_invocation(
            self.active.as_ref(),
            shortcut_id,
            activation,
            require_unreleased,
        )
    }

    fn cancel_active_portal(&mut self, reason: ExplicitCancellationReason) {
        let invocation_id = portal_invocation_to_cancel(self.active.as_ref());
        if let Some(invocation_id) = invocation_id {
            if self
                .active
                .as_ref()
                .is_some_and(ActiveInvocation::is_preparing)
            {
                self.cancel_preparing(invocation_id, reason);
            } else {
                self.cancel_session(invocation_id, reason);
            }
        }
    }

    fn on_portal_channel_closed(&mut self) {
        self.shortcut_status =
            transition_shortcut_status(self.shortcut_status, ShortcutStatusEvent::Unavailable);
        self.cancel_active_portal(ExplicitCancellationReason::PortalDisconnected);
        eprintln!(
            "event=shortcut_backend state={} backend=portal reason=worker_stopped",
            self.shortcut_status.as_str()
        );
    }

    pub(crate) fn on_overlay_event(&mut self, event: OverlayEvent) {
        if match event {
            OverlayEvent::PointerEntered { invocation_id }
            | OverlayEvent::PointerMotion { invocation_id, .. }
            | OverlayEvent::PointerFocusLost { invocation_id }
            | OverlayEvent::PrimaryPress { invocation_id }
            | OverlayEvent::PrimaryButton { invocation_id, .. }
            | OverlayEvent::SecondaryButton { invocation_id } => self.is_file_drag(invocation_id),
            _ => false,
        } {
            return;
        }
        match event {
            OverlayEvent::FirstFrame {
                invocation_id,
                presentation,
            } => self.first_frame_presented(invocation_id, presentation),
            OverlayEvent::RingPresented {
                invocation_id,
                generation,
                presentation,
            } => self.ring_presented(invocation_id, generation, presentation.target_output_synced),
            OverlayEvent::HiddenPresented {
                invocation_id,
                presentation,
            } => self.hidden_presented(invocation_id, presentation),
            OverlayEvent::HideFailed { invocation_id } => {
                self.hide_failed(invocation_id);
            }
            OverlayEvent::PointerEntered { invocation_id } => {
                self.on_ordinary_pointer(invocation_id);
            }
            OverlayEvent::PointerMotion {
                invocation_id,
                position,
            } => {
                self.pointer_motion(invocation_id, position);
            }
            OverlayEvent::PointerFocusLost { invocation_id } => {
                eprintln!("event=pointer_focus_lost invocation_id={invocation_id}");
                self.cancel_session(invocation_id, ExplicitCancellationReason::PointerFocusLost);
            }
            OverlayEvent::PrimaryPress { invocation_id } => {
                if let Some(active) = self
                    .active
                    .as_mut()
                    .filter(|active| active.invocation_id == invocation_id)
                {
                    active
                        .navigation
                        .set_gesture_enabled(!active.behavior.click_required);
                }
            }
            OverlayEvent::PrimaryButton {
                invocation_id,
                position,
            } => {
                if !self.awaiting_ordinary_pointer(invocation_id) {
                    self.primary_release(invocation_id, position);
                }
            }
            OverlayEvent::SecondaryButton { invocation_id } => {
                eprintln!("event=secondary_button invocation_id={invocation_id}");
                if self.session.invocation_id() != Some(invocation_id) {
                    return;
                }
                if self.active.as_ref().is_some_and(|active| {
                    active.invocation_id == invocation_id
                        && (!active.navigation.path().is_empty()
                            || active.file.as_ref().is_some_and(FileInvocation::has_parent))
                }) {
                    // Use the same presentation gate and selection reset as
                    // Backspace. A stale or unpresented ring cannot navigate.
                    if self.keyboard_navigation_ready(invocation_id) {
                        self.keyboard_back(invocation_id);
                    }
                } else {
                    self.cancel_session(
                        invocation_id,
                        ExplicitCancellationReason::SecondaryPointerButton,
                    );
                }
            }
            OverlayEvent::Keyboard {
                invocation_id,
                command,
            } => self.handle_keyboard_command(invocation_id, command),
            OverlayEvent::Closed { invocation_id } => {
                eprintln!("event=overlay_closed invocation_id={invocation_id}");
                if let Some(error) = self.overlay.take_error() {
                    eprintln!("event=overlay_failed invocation_id={invocation_id} error={error:?}");
                }
                self.cancel_session(invocation_id, ExplicitCancellationReason::OutputRemoved);
            }
        }
    }

    fn primary_release(&mut self, invocation_id: InvocationId, position: Point) {
        eprintln!("event=primary_button invocation_id={invocation_id}");
        if self.confirm_center(invocation_id, position).is_some() {
            return;
        }
        if self.primary_click_is_in_center(invocation_id, position) {
            if self.active.as_ref().is_some_and(|active| {
                !active.navigation.path().is_empty()
                    || active.file.as_ref().is_some_and(FileInvocation::has_parent)
            }) {
                self.keyboard_back(invocation_id);
                return;
            }
            eprintln!(
                "event=primary_button_cancel invocation_id={invocation_id} reason=neutral_center"
            );
            self.cancel_session(
                invocation_id,
                ExplicitCancellationReason::NeutralPrimaryButton,
            );
            return;
        }
        // A button event carries the compositor's final pointer position.
        // Apply it before release so coalesced motion cannot make the
        // click activate a neighboring sector. The outcome retains the
        // opening/ring-presentation gates: an early click stays open
        // and cannot execute unseen content.
        let outcome = self.pointer_motion(invocation_id, position);
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.invocation_id == invocation_id)
            && (!matches!(active.source, ActivationSource::Portal { .. })
                || active.portal_release_state != PortalReleaseState::Held)
        {
            active.navigation.set_gesture_enabled(false);
        }
        match primary_button_action(outcome) {
            PrimaryButtonAction::ReleaseLeaf => match self.confirm_selection(Some(invocation_id)) {
                Response::Ok { .. } => {}
                Response::Error { code, .. } => eprintln!(
                    "event=primary_button_ignored invocation_id={invocation_id} reason={code:?}"
                ),
                response => eprintln!(
                    "event=primary_button_ignored invocation_id={invocation_id} reason=unexpected_response response={response:?}"
                ),
            },
            PrimaryButtonAction::ActivateBranch => {
                self.activate_selected_branch(invocation_id, position);
            }
            PrimaryButtonAction::Cancel => {
                self.cancel_session(
                    invocation_id,
                    ExplicitCancellationReason::NeutralPrimaryButton,
                );
            }
            PrimaryButtonAction::StayOpen => {
                eprintln!(
                    "event=primary_button_stays_open invocation_id={invocation_id} pointer_outcome={outcome:?}"
                );
            }
            PrimaryButtonAction::Ignore => {
                eprintln!(
                    "event=primary_button_ignored invocation_id={invocation_id} pointer_outcome={outcome:?}"
                );
            }
        }
    }

    fn hidden_presented(
        &mut self,
        invocation_id: InvocationId,
        presentation: PresentationMetadata,
    ) {
        if self.session.invocation_id() != Some(invocation_id)
            || self.session.phase() != SessionPhase::Hiding
        {
            eprintln!("event=overlay_hidden_ignored invocation_id={invocation_id} reason=stale");
            return;
        }
        if !presentation.target_output_synced {
            eprintln!(
                "event=hide_failed invocation_id={invocation_id} reason=output_not_synchronized"
            );
            self.overlay.force_teardown();
            self.revoke_pending_commit(invocation_id);
            self.schedule_cancelled_hide_ack(invocation_id);
            return;
        }

        let measurement = self.measure_hide_presentation(invocation_id, presentation);
        if let Some(error) = measurement.error {
            eprintln!(
                "event=metric_clock_failed invocation_id={invocation_id} stage=hide_presentation error={error:?}"
            );
        }
        log_overlay_hidden(invocation_id, presentation, measurement);
        // `Overlay::hide` commits input deactivation for the target and every
        // blocker before it can emit HiddenPresented. Queueing this barrier
        // here therefore proves that the server processed those commits before
        // `complete_overlay_hidden` can launch an action.
        self.schedule_overlay_hidden_ack(
            invocation_id,
            OverlayHiddenAuthorization::TargetPresented,
        );
    }

    fn ring_presented(
        &mut self,
        invocation_id: InvocationId,
        generation: u64,
        target_output_synced: bool,
    ) {
        let matches = ring_presentation_matches(
            self.active.as_ref(),
            self.session.phase(),
            invocation_id,
            generation,
        );
        if !matches {
            eprintln!(
                "event=ring_presented_ignored invocation_id={invocation_id} generation={generation} reason=stale"
            );
            return;
        }
        if !target_output_synced {
            eprintln!(
                "event=ring_failed invocation_id={invocation_id} generation={generation} reason=output_not_synchronized"
            );
            self.cancel_session(
                invocation_id,
                ExplicitCancellationReason::CompositorDisconnected,
            );
            return;
        }
        let pending_position = self
            .active
            .as_mut()
            .filter(|active| active.invocation_id == invocation_id)
            .and_then(|active| {
                active.ring_ready = true;
                active.pending_position.take()
            });
        eprintln!(
            "event=ring_presented invocation_id={invocation_id} generation={generation} sync_output=true"
        );
        if let Some(position) = pending_position {
            self.pointer_motion(invocation_id, position);
        }
    }

    fn hide_failed(&mut self, invocation_id: InvocationId) {
        if self.session.invocation_id() != Some(invocation_id)
            || self.session.phase() != SessionPhase::Hiding
        {
            eprintln!("event=hide_failed_ignored invocation_id={invocation_id} reason=stale");
            return;
        }
        if let Some(error) = self.overlay.take_error() {
            eprintln!("event=hide_failed invocation_id={invocation_id} error={error:?}");
        } else {
            eprintln!("event=hide_failed invocation_id={invocation_id} error=unknown");
        }
        self.revoke_pending_commit(invocation_id);
        self.schedule_cancelled_hide_ack(invocation_id);
    }

    fn measure_hide_presentation(
        &self,
        invocation_id: InvocationId,
        presentation: PresentationMetadata,
    ) -> PresentationMeasurement {
        let start = self
            .active
            .as_ref()
            .filter(|active| active.invocation_id == invocation_id)
            .and_then(|active| active.hide_metric_started_at);
        measure_presentation_latency(start, presentation)
    }

    fn revoke_pending_commit(&mut self, invocation_id: InvocationId) {
        let effects = self.session.handle(SessionEvent::Cancelled {
            invocation_id,
            reason: ExplicitCancellationReason::CompositorDisconnected,
        });
        debug_assert!(effects.is_empty());
        if let Err(error) = self.apply_effects(effects) {
            eprintln!("event=hide_cancel_failed invocation_id={invocation_id} error={error:?}");
        }
    }

    fn schedule_cancelled_hide_ack(&mut self, invocation_id: InvocationId) {
        self.schedule_overlay_hidden_ack(invocation_id, OverlayHiddenAuthorization::Cancelled);
    }

    fn schedule_overlay_hidden_ack(
        &mut self,
        invocation_id: InvocationId,
        authorization: OverlayHiddenAuthorization,
    ) {
        let Host::Wayland { connection, qh, .. } = &self.overlay else {
            // X11 completes normal hides with a server round trip. Only a
            // cancelled or never-mapped activation comes through this path.
            if self.session.invocation_id() == Some(invocation_id)
                && self.session.phase() == SessionPhase::Hiding
            {
                self.revoke_pending_commit(invocation_id);
                self.complete_overlay_hidden(invocation_id);
            }
            return;
        };
        connection.display().sync(
            qh,
            OverlayHiddenCallbackData {
                invocation_id,
                authorization,
            },
        );
        self.overlay.flush();
    }

    fn complete_overlay_hidden(&mut self, invocation_id: InvocationId) {
        let effects = self
            .session
            .handle(SessionEvent::OverlayHidden { invocation_id });
        if let Err(error) = self.apply_effects(effects) {
            eprintln!("event=hide_ack_failed invocation_id={invocation_id} error={error:?}");
        }
        if self.session.phase() == SessionPhase::Idle {
            if let Some(pending) = self.dmenu.take() {
                let _ = pending.reply.try_send(Response::Ok { text: "-1".into() });
            }
            self.active = None;
            self.release_retired_generations();
        }
    }

    fn first_frame_presented(
        &mut self,
        invocation_id: InvocationId,
        presentation: PresentationMetadata,
    ) {
        let Some((metric_start, show_outcome)) = self
            .active
            .as_ref()
            .filter(|active| active.invocation_id == invocation_id)
            .map(|active| {
                (
                    active.activation_metric_started_at,
                    active.overlay_show_outcome,
                )
            })
        else {
            eprintln!("event=first_frame_ignored invocation_id={invocation_id} reason=stale");
            return;
        };

        let clock_stable = self
            .presentation_clock_id
            .is_none_or(|clock_id| clock_id == presentation.clock_id);
        self.presentation_clock_id
            .get_or_insert(presentation.clock_id);
        let measurement = measure_first_frame(clock_stable, metric_start, presentation);
        if let Some(error) = measurement.error {
            eprintln!(
                "event=metric_clock_failed invocation_id={invocation_id} stage=first_frame_metric error={error:?}"
            );
        }
        log_first_frame(invocation_id, presentation, show_outcome, measurement);

        if show_outcome.is_none() || !presentation.target_output_synced {
            self.cancel_session(
                invocation_id,
                ExplicitCancellationReason::CompositorDisconnected,
            );
            return;
        }

        self.first_frame_ready(invocation_id);
    }

    fn first_frame_ready(&mut self, invocation_id: InvocationId) {
        let effects = self
            .session
            .handle(SessionEvent::FirstFramePresented { invocation_id });
        if let Err(error) = self.apply_effects(effects) {
            eprintln!("event=first_frame_failed invocation_id={invocation_id} error={error:?}");
            self.cancel_session(
                invocation_id,
                ExplicitCancellationReason::CompositorDisconnected,
            );
            return;
        }
        let pending_position = self
            .active
            .as_mut()
            .filter(|active| active.invocation_id == invocation_id)
            .and_then(|active| {
                active.ring_ready = true;
                active.pending_position.take()
            });
        if let Some(position) = pending_position {
            self.pointer_motion(invocation_id, position);
        }
    }

    fn handle_ring_transition(
        &mut self,
        invocation_id: InvocationId,
        pending_position: Option<Point>,
        transition: NavigationTransition,
    ) -> bool {
        let (direction, branch_id) = match transition {
            NavigationTransition::Descended { branch_id } => ("descend", branch_id),
            NavigationTransition::Ascended { branch_id } => ("ascend", branch_id),
            NavigationTransition::Unchanged | NavigationTransition::SelectionChanged => {
                return false;
            }
        };
        let transition_state = self
            .active
            .as_mut()
            .filter(|active| active.invocation_id == invocation_id)
            .and_then(|active| {
                let generation = active.ring_generation.checked_add(1)?;
                active.ring_generation = generation;
                active.ring_ready = false;
                active.pending_position = pending_position;
                Some((
                    generation,
                    active.navigation.path().to_vec(),
                    active.navigation.origin(),
                    active.navigation.parents().to_vec(),
                ))
            });
        let Some((generation, path, center, parents)) = transition_state else {
            eprintln!(
                "event=navigation_failed invocation_id={invocation_id} error=ring_generation_exhausted"
            );
            self.cancel_session(
                invocation_id,
                ExplicitCancellationReason::CompositorDisconnected,
            );
            return true;
        };
        let depth = path.len();
        let effects = self.session.handle(SessionEvent::SelectionChanged {
            invocation_id,
            selection: Selection::Neutral,
        });
        let _ = self.apply_effects(effects);
        if let Err(error) =
            self.overlay
                .set_ring(invocation_id, generation, &path, center, &parents)
        {
            eprintln!(
                "event=overlay_failed invocation_id={invocation_id} stage=ring_change error={error:?}"
            );
            self.cancel_session(
                invocation_id,
                ExplicitCancellationReason::CompositorDisconnected,
            );
            return true;
        }
        self.overlay.flush();
        eprintln!(
            "event=navigation invocation_id={invocation_id} direction={direction} branch_id={branch_id:?} depth={depth} generation={generation}"
        );
        true
    }

    fn activate_selected_branch(&mut self, invocation_id: InvocationId, position: Point) {
        if self.session.phase() != SessionPhase::Tracking
            || self.session.invocation_id() != Some(invocation_id)
            || self.session.pointer_focus_lost()
        {
            return;
        }
        if self.enter_file_choice(invocation_id, position) {
            return;
        }
        let Some(snapshot) = self.session.config_snapshot().map(Arc::clone) else {
            self.cancel_session(
                invocation_id,
                ExplicitCancellationReason::CompositorDisconnected,
            );
            return;
        };
        let transition = {
            let Some(active) = self
                .active
                .as_mut()
                .filter(|active| active.invocation_id == invocation_id && active.ring_ready)
            else {
                return;
            };
            active.navigation.activate_at(snapshot.menu(), position)
        };
        match transition {
            Ok(NavigationTransition::Descended { branch_id }) => {
                self.handle_ring_transition(
                    invocation_id,
                    Some(position),
                    NavigationTransition::Descended { branch_id },
                );
            }
            Ok(
                NavigationTransition::Unchanged
                | NavigationTransition::SelectionChanged
                | NavigationTransition::Ascended { .. },
            ) => {
                eprintln!(
                    "event=primary_button_ignored invocation_id={invocation_id} reason=selection_changed"
                );
            }
            Err(error) => {
                eprintln!("event=navigation_failed invocation_id={invocation_id} error={error:?}");
                self.cancel_session(
                    invocation_id,
                    ExplicitCancellationReason::CompositorDisconnected,
                );
            }
        }
    }

    fn handle_gamepad(&mut self, event: crate::gamepad::Event) {
        use crate::gamepad::{Command, Input};
        if let Input::Disconnected = event.input {
            if let Some(id) = self.gamepad.disconnect(event.device) {
                let _ = self.cancel(Some(id));
            }
            return;
        }
        if let Some(active) = &self.active {
            self.gamepad
                .enter_ring(active.invocation_id, active.ring_generation);
        }
        let direction = if let Input::Axis(axis, value) = event.input {
            self.gamepad.axis(event.device, axis, value)
        } else {
            None
        };
        let command = if let Input::Button(button) = event.input {
            crate::gamepad::button_command(button)
        } else {
            None
        };
        if command == Some(Command::Open) && self.active.is_none() {
            let menu_id = self.config.value.default_menu_id().to_owned();
            if let Response::Shown { id } = self.show_menu(&menu_id, ActivationSource::Control) {
                self.gamepad.enter_ring(id, 0);
                self.gamepad.claim(id, event.device);
            }
            return;
        }
        let Some(active) = &self.active else {
            return;
        };
        let id = active.invocation_id;
        if self.is_file_drag(id) {
            return;
        }
        if (direction.is_none() && command.is_none()) || !self.gamepad.claim(id, event.device) {
            return;
        }
        if let Some(command) = command {
            let key = match command {
                Command::Open | Command::Cancel => KeyboardCommand::Cancel,
                Command::Confirm => KeyboardCommand::Activate,
                Command::Back if active.navigation.path().is_empty() => KeyboardCommand::Cancel,
                Command::Back => KeyboardCommand::Back,
                Command::Previous => KeyboardCommand::Previous,
                Command::Next => KeyboardCommand::Next,
            };
            if key == KeyboardCommand::Cancel {
                // A Lua menu may still be preparing and not have a core session.
                let _ = self.cancel(Some(id));
            } else {
                self.handle_keyboard_command(id, key);
            }
        } else if let Some(direction) = direction {
            if !self.keyboard_navigation_ready(id) {
                return;
            }
            let Some(snapshot) = self.session.config_snapshot() else {
                return;
            };
            let Some(items) = active.navigation.current_ring(snapshot.menu()) else {
                return;
            };
            let angles = snapshot.menu().layout.angles(
                items,
                active.navigation.origin(),
                active.navigation.parents().last().copied(),
                snapshot.menu.interaction.geometry.rotation_radians,
            );
            let selected = active.navigation.selected_index();
            if let Some(index) = crate::gamepad::nearest_index(&angles, direction, selected)
                && Some(index) != selected
            {
                self.keyboard_select(id, KeyboardCommand::SelectIndex(index));
            }
        }
    }

    fn handle_keyboard_command(&mut self, invocation_id: InvocationId, command: KeyboardCommand) {
        eprintln!("event=keyboard invocation_id={invocation_id} command={command:?}");
        if self.session.invocation_id() != Some(invocation_id) {
            return;
        }
        if command == KeyboardCommand::Cancel {
            self.cancel_session(invocation_id, ExplicitCancellationReason::ShortcutBackend);
            return;
        }
        if self.is_file_drag(invocation_id) || self.awaiting_ordinary_pointer(invocation_id) {
            return;
        }
        if !self.keyboard_navigation_ready(invocation_id) {
            eprintln!(
                "event=keyboard_ignored invocation_id={invocation_id} command={command:?} reason=not_presented"
            );
            return;
        }
        match command {
            KeyboardCommand::Previous | KeyboardCommand::Next | KeyboardCommand::SelectIndex(_) => {
                self.keyboard_select(invocation_id, command);
            }
            KeyboardCommand::ItemShortcut(key) => {
                let index = self.active.as_ref().and_then(|active| {
                    self.session
                        .config_snapshot()?
                        .menu()
                        .ring(active.navigation.path())?
                        .iter()
                        .position(|item| item.shortcut() == Some(key))
                });
                if let Some(index) = index {
                    self.keyboard_select(invocation_id, KeyboardCommand::SelectIndex(index));
                    if self.keyboard_navigation_ready(invocation_id) {
                        self.keyboard_activate(invocation_id);
                    }
                }
            }
            KeyboardCommand::Activate => self.keyboard_activate(invocation_id),
            KeyboardCommand::Back => self.keyboard_back(invocation_id),
            KeyboardCommand::Cancel => unreachable!("cancel handled before readiness gate"),
        }
    }

    fn keyboard_navigation_ready(&self, invocation_id: InvocationId) -> bool {
        self.session.phase() == SessionPhase::Tracking
            && !self.session.pointer_focus_lost()
            && self
                .active
                .as_ref()
                .is_some_and(|active| active.invocation_id == invocation_id && active.ring_ready)
    }

    fn keyboard_select(&mut self, invocation_id: InvocationId, command: KeyboardCommand) {
        self.overlay.clear_pointer();
        let Some(snapshot) = self.session.config_snapshot().map(Arc::clone) else {
            self.cancel_session(
                invocation_id,
                ExplicitCancellationReason::CompositorDisconnected,
            );
            return;
        };
        let result = {
            let Some(active) = self
                .active
                .as_mut()
                .filter(|active| active.invocation_id == invocation_id)
            else {
                return;
            };
            let update = match command {
                KeyboardCommand::Previous => active.navigation.select_previous(snapshot.menu()),
                KeyboardCommand::Next => active.navigation.select_next(snapshot.menu()),
                KeyboardCommand::SelectIndex(index) => {
                    active.navigation.select_index(snapshot.menu(), index)
                }
                KeyboardCommand::Activate
                | KeyboardCommand::Back
                | KeyboardCommand::Cancel
                | KeyboardCommand::ItemShortcut(_) => {
                    return;
                }
            };
            update.map(|update| {
                let selection = navigation_selection(&active.navigation, snapshot.menu());
                (update, selection)
            })
        };
        let (update, selection) = match result {
            Ok(result) => result,
            Err(error) => {
                eprintln!("event=navigation_failed invocation_id={invocation_id} error={error:?}");
                self.cancel_session(
                    invocation_id,
                    ExplicitCancellationReason::CompositorDisconnected,
                );
                return;
            }
        };
        let effects = self.session.handle(SessionEvent::SelectionChanged {
            invocation_id,
            selection,
        });
        let _ = self.apply_effects(effects);
        if let Err(error) = self
            .overlay
            .set_selected(invocation_id, update.selected_index)
        {
            eprintln!("event=overlay_failed invocation_id={invocation_id} error={error:?}");
            self.cancel_session(
                invocation_id,
                ExplicitCancellationReason::CompositorDisconnected,
            );
        }
    }

    fn keyboard_activate(&mut self, invocation_id: InvocationId) {
        if let Some(position) = self
            .active
            .as_ref()
            .map(|active| active.navigation.origin())
            && self.enter_file_choice(invocation_id, position)
        {
            return;
        }
        let Some(snapshot) = self.session.config_snapshot().map(Arc::clone) else {
            return;
        };
        let transition = {
            let Some(active) = self
                .active
                .as_mut()
                .filter(|active| active.invocation_id == invocation_id)
            else {
                return;
            };
            match active.navigation.selected_item(snapshot.menu()) {
                Some(item) if item.is_leaf() => None,
                Some(_) => Some(active.navigation.activate_selected(snapshot.menu())),
                None => return,
            }
        };
        let Some(transition) = transition else {
            let _ = self.confirm_selection(Some(invocation_id));
            return;
        };
        match transition {
            Ok(transition @ NavigationTransition::Descended { .. }) => {
                self.handle_ring_transition(invocation_id, None, transition);
            }
            Ok(_) => {}
            Err(error) => {
                eprintln!("event=navigation_failed invocation_id={invocation_id} error={error:?}");
                self.cancel_session(
                    invocation_id,
                    ExplicitCancellationReason::CompositorDisconnected,
                );
            }
        }
    }

    fn keyboard_back(&mut self, invocation_id: InvocationId) {
        if self.back_to_file_chooser(invocation_id) {
            return;
        }
        let Some(snapshot) = self.session.config_snapshot().map(Arc::clone) else {
            return;
        };
        let transition = {
            let Some(active) = self
                .active
                .as_mut()
                .filter(|active| active.invocation_id == invocation_id)
            else {
                return;
            };
            active
                .navigation
                .ascend_at(snapshot.menu(), active.pointer_position)
        };
        match transition {
            Ok(transition @ NavigationTransition::Ascended { .. }) => {
                self.handle_ring_transition(invocation_id, None, transition);
            }
            Ok(_) => {}
            Err(error) => {
                eprintln!("event=navigation_failed invocation_id={invocation_id} error={error:?}");
                self.cancel_session(
                    invocation_id,
                    ExplicitCancellationReason::CompositorDisconnected,
                );
            }
        }
    }

    fn pointer_motion(
        &mut self,
        invocation_id: InvocationId,
        position: Point,
    ) -> PointerMotionOutcome {
        let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.invocation_id == invocation_id)
        else {
            return PointerMotionOutcome::Ignored;
        };
        active.pointer_position = position;
        if active.awaiting_drag_files() || self.session.invocation_id() != Some(invocation_id) {
            return PointerMotionOutcome::Ignored;
        }
        match self.session.phase() {
            SessionPhase::Opening => {
                active.pending_position = Some(position);
                return PointerMotionOutcome::PendingPresentation;
            }
            SessionPhase::Tracking if !self.session.pointer_focus_lost() => {}
            _ => return PointerMotionOutcome::Ignored,
        }
        if !active.ring_ready {
            active.pending_position = Some(position);
            return PointerMotionOutcome::PendingPresentation;
        }
        let Some(snapshot) = self.session.config_snapshot().map(Arc::clone) else {
            eprintln!(
                "event=geometry_failed invocation_id={invocation_id} error=missing_config_snapshot"
            );
            self.cancel_session(
                invocation_id,
                ExplicitCancellationReason::CompositorDisconnected,
            );
            return PointerMotionOutcome::Failed;
        };
        let (update, core_selection) =
            match update_navigation_for_pointer(active, &snapshot, position) {
                Ok(result) => result,
                Err(error) => {
                    eprintln!(
                        "event=navigation_failed invocation_id={invocation_id} error={error:?}"
                    );
                    self.cancel_session(
                        invocation_id,
                        ExplicitCancellationReason::CompositorDisconnected,
                    );
                    return PointerMotionOutcome::Failed;
                }
            };
        let transition = update.transition;
        if self.handle_ring_transition(invocation_id, Some(position), transition) {
            return PointerMotionOutcome::RingChanged;
        }
        if matches!(core_selection, Selection::Branch { .. })
            && self.is_file_drag(invocation_id)
            && self.enter_file_choice(invocation_id, position)
        {
            return PointerMotionOutcome::RingChanged;
        }
        let dragging = self
            .active
            .as_ref()
            .is_some_and(|active| active.navigation.gesture_enabled());
        self.overlay.set_pointer(position, dragging);
        let selection = update.selected_index;
        let outcome = if core_selection == Selection::Neutral && update.selected_index.is_some() {
            PointerMotionOutcome::Grabbed
        } else {
            pointer_motion_outcome(&core_selection)
        };
        let effects = self.session.handle(SessionEvent::SelectionChanged {
            invocation_id,
            selection: core_selection,
        });
        let _ = self.apply_effects(effects);
        if let Err(error) = self.overlay.set_selected(invocation_id, selection) {
            eprintln!("event=overlay_failed invocation_id={invocation_id} error={error:?}");
            self.cancel_session(
                invocation_id,
                ExplicitCancellationReason::CompositorDisconnected,
            );
            return PointerMotionOutcome::Failed;
        }
        if self.active.as_ref().is_some_and(|active| {
            !active.behavior.click_required
                && !active.behavior.release_to_activate
                && active.navigation.hover_selected()
        }) {
            let _ = self.confirm_selection(Some(invocation_id));
        }
        outcome
    }

    fn primary_click_is_in_center(&self, invocation_id: InvocationId, position: Point) -> bool {
        if self.session.invocation_id() != Some(invocation_id) {
            return false;
        }
        let Some(active) = self
            .active
            .as_ref()
            .filter(|active| active.invocation_id == invocation_id)
        else {
            return false;
        };
        let Some(snapshot) = self.session.config_snapshot() else {
            return false;
        };
        active.navigation.parents().last().is_some_and(|parent| {
            point_is_in_dead_zone(
                *parent,
                position,
                snapshot.menu.interaction.geometry.dead_zone_px.max(36.8),
            )
        }) || point_is_in_dead_zone(
            active.navigation.origin(),
            position,
            snapshot.menu.interaction.geometry.dead_zone_px.max(44.0),
        )
    }
}

const fn pointer_motion_outcome(selection: &Selection) -> PointerMotionOutcome {
    match selection {
        Selection::Neutral => PointerMotionOutcome::Neutral,
        Selection::Leaf { .. } => PointerMotionOutcome::Leaf,
        Selection::Branch { .. } => PointerMotionOutcome::Branch,
    }
}

const fn primary_button_action(outcome: PointerMotionOutcome) -> PrimaryButtonAction {
    match outcome {
        PointerMotionOutcome::Leaf => PrimaryButtonAction::ReleaseLeaf,
        PointerMotionOutcome::Branch => PrimaryButtonAction::ActivateBranch,
        PointerMotionOutcome::Neutral => PrimaryButtonAction::Cancel,
        PointerMotionOutcome::PendingPresentation
        | PointerMotionOutcome::RingChanged
        | PointerMotionOutcome::Grabbed => PrimaryButtonAction::StayOpen,
        PointerMotionOutcome::Ignored | PointerMotionOutcome::Failed => PrimaryButtonAction::Ignore,
    }
}

fn point_is_in_dead_zone(origin: Point, position: Point, dead_zone_px: f64) -> bool {
    (position.x - origin.x).hypot(position.y - origin.y) < dead_zone_px
}

include!("navigation_start.rs");

fn update_navigation_for_pointer(
    active: &mut ActiveInvocation,
    snapshot: &InvocationSnapshot,
    position: Point,
) -> Result<(NavigationUpdate, Selection), NavigationError> {
    let radius = swirl_core::navigation::marking_ring_radius(
        active
            .navigation
            .current_ring(snapshot.menu())
            .map_or(0, <[swirl_core::menu::MenuItem]>::len),
        !active.navigation.path().is_empty(),
    );
    let mut geometry = snapshot.menu.interaction.geometry;
    geometry.dead_zone_px = radius * 0.5;
    active
        .navigation
        .update_at(
            snapshot.menu(),
            position,
            geometry,
            // Automatic hover/marking activation requires moving beyond the nodes.
            radius * 1.25,
            active.activation_started_at.elapsed(),
        )
        .map(|update| {
            // File drops can confirm a highlighted leaf. Other pointer
            // confirmation and chooser navigation use the full item radius.
            let selection = navigation_selection(&active.navigation, snapshot.menu());
            let drag_leaf = active.source == ActivationSource::FileDrag
                && matches!(selection, Selection::Leaf { .. });
            let selection = if !drag_leaf
                && point_is_in_dead_zone(active.navigation.origin(), position, radius)
            {
                Selection::Neutral
            } else {
                selection
            };
            (update, selection)
        })
}

fn release_ready(session: &Session<InvocationSnapshot>, active: &ActiveInvocation) -> bool {
    session.phase() == SessionPhase::Tracking
        && session.invocation_id() == Some(active.invocation_id)
        && !session.pointer_focus_lost()
        && active.ring_ready
        && !active.is_preparing()
}

fn arm_center_for_release(
    session: &mut Session<InvocationSnapshot>,
    active: &ActiveInvocation,
    invocation_id: InvocationId,
    position: Point,
) -> bool {
    if active.invocation_id != invocation_id
        || !release_ready(session, active)
        || active.awaiting_drag_files()
    {
        return false;
    }
    let Some(item) = session
        .config_snapshot()
        .and_then(|snapshot| snapshot.menu.center_hit(&active.navigation, position))
    else {
        return false;
    };
    let selection = Selection::Leaf {
        item_id: item.id().to_owned(),
    };
    let effects = session.handle(SessionEvent::SelectionChanged {
        invocation_id,
        selection,
    });
    debug_assert!(effects.is_empty());
    true
}

// Shortcut/control release accepts the visibly grabbed leaf. Mouse release
// reaches this path only after its separate full-radius click gate succeeds.
fn arm_selected_leaf_for_release(
    session: &mut Session<InvocationSnapshot>,
    active: &ActiveInvocation,
) {
    if !release_ready(session, active) {
        return;
    }
    let Some(snapshot) = session.config_snapshot() else {
        return;
    };
    let Some(item) = active
        .navigation
        .selected_item(snapshot.menu())
        .filter(|item| item.is_leaf())
    else {
        return;
    };
    let selection = Selection::Leaf {
        item_id: item.id().to_owned(),
    };
    let effects = session.handle(SessionEvent::SelectionChanged {
        invocation_id: active.invocation_id,
        selection,
    });
    debug_assert!(effects.is_empty());
}

fn navigation_selection(navigation: &Navigation, menu: &Menu) -> Selection {
    navigation
        .selected_item(menu)
        .map_or(Selection::Neutral, |item| {
            if item.is_leaf() {
                Selection::Leaf {
                    item_id: item.id().to_owned(),
                }
            } else {
                Selection::Branch {
                    item_id: item.id().to_owned(),
                }
            }
        })
}

fn log_icon_catalog(config_revision: u64, catalog: &IconCatalog) {
    let stats = catalog.stats();
    eprintln!(
        "event=icon_catalog state=prepared config_revision={config_revision} items={} requested={} unique_specs={} resolved_sources={} prepared_entries={} fallback_entries={} rejected_specs={} failed_attempts={} cached_bytes={}",
        stats.item_count,
        stats.requested_item_count,
        stats.unique_spec_count,
        stats.resolved_source_count,
        stats.prepared_entry_count,
        stats.fallback_entry_count,
        stats.rejected_spec_count,
        stats.failed_attempt_count,
        stats.cached_pixel_bytes
    );
}

#[cfg(test)]
fn config_rejection_log(revision: u64, error: &config::ConfigLoadError) -> String {
    format!(
        "event=config_reload state=rejected config_revision={revision} reason={}",
        error.log_reason()
    )
}

fn log_action_spawn_failure(report: &ActionReport) {
    let ActionOutcome::SpawnError(error) = report.outcome else {
        return;
    };
    let invocation_id = report.context.invocation_id;
    let leaf_id = &report.context.leaf_id;
    let executable = &report.executable;
    let ticket = report.ticket.get();
    let duration_ms = duration_ms(report.duration);
    match error {
        SpawnError::InputBusyOrInvalid => eprintln!(
            "event=action_failed invocation_id={invocation_id} reason=input_busy_or_invalid"
        ),
        SpawnError::ScriptCallback => eprintln!(
            "event=action_failed invocation_id={invocation_id} ticket={ticket} leaf_id={leaf_id:?} executable={executable:?} reason=script_callback_misrouted args=redacted duration_ms={duration_ms}"
        ),
        SpawnError::EmptyArgv => eprintln!(
            "event=action_failed invocation_id={invocation_id} ticket={ticket} leaf_id={leaf_id:?} executable={executable:?} reason=empty_argv args=redacted duration_ms={duration_ms}"
        ),
        SpawnError::BlankExecutable => eprintln!(
            "event=action_failed invocation_id={invocation_id} ticket={ticket} leaf_id={leaf_id:?} executable={executable:?} reason=blank_executable args=redacted duration_ms={duration_ms}"
        ),
        SpawnError::InvalidDesktopEntry { reason } => eprintln!(
            "event=action_failed invocation_id={invocation_id} ticket={ticket} leaf_id={leaf_id:?} executable={executable:?} reason=invalid_desktop_entry validation={reason:?} args=redacted duration_ms={duration_ms}"
        ),
        SpawnError::InvalidOpen { reason } => eprintln!(
            "event=action_failed invocation_id={invocation_id} ticket={ticket} leaf_id={leaf_id:?} executable={executable:?} reason=invalid_open validation={reason:?} args=redacted duration_ms={duration_ms}"
        ),
        SpawnError::AtCapacity { limit } => eprintln!(
            "event=action_failed invocation_id={invocation_id} ticket={ticket} leaf_id={leaf_id:?} executable={executable:?} reason=at_capacity limit={limit} args=redacted duration_ms={duration_ms}"
        ),
        SpawnError::Os { kind, raw_os_error } => eprintln!(
            "event=action_failed invocation_id={invocation_id} ticket={ticket} leaf_id={leaf_id:?} executable={executable:?} reason=spawn_os_error error_kind={kind:?} raw_os_error={} args=redacted duration_ms={duration_ms}",
            optional_i32(raw_os_error)
        ),
    }
}

fn log_action_completion(report: &ActionReport) {
    let invocation_id = report.context.invocation_id;
    let leaf_id = &report.context.leaf_id;
    let executable = &report.executable;
    let ticket = report.ticket.get();
    let duration_ms = duration_ms(report.duration);
    match report.outcome {
        ActionOutcome::InputError(error) => eprintln!(
            "event=action_finished invocation_id={invocation_id} outcome=input_failed reason={error:?}"
        ),
        ActionOutcome::Success => eprintln!(
            "event=action_finished invocation_id={invocation_id} ticket={ticket} leaf_id={leaf_id:?} executable={executable:?} outcome=success duration_ms={duration_ms}"
        ),
        ActionOutcome::ExitCode { code } => eprintln!(
            "event=action_finished invocation_id={invocation_id} ticket={ticket} leaf_id={leaf_id:?} executable={executable:?} outcome=exit_failure exit_code={code} duration_ms={duration_ms}"
        ),
        ActionOutcome::Signaled { signal } => eprintln!(
            "event=action_finished invocation_id={invocation_id} ticket={ticket} leaf_id={leaf_id:?} executable={executable:?} outcome=signaled signal={signal} duration_ms={duration_ms}"
        ),
        ActionOutcome::SpawnError(_) => log_action_spawn_failure(report),
    }
}

fn log_action_reap_error(error: &ReapError) {
    eprintln!(
        "event=action_reap_failed invocation_id={} ticket={} leaf_id={:?} executable={:?} error_kind={:?} raw_os_error={} args=redacted",
        error.context.invocation_id,
        error.ticket.get(),
        error.context.leaf_id,
        error.executable,
        error.kind,
        optional_i32(error.raw_os_error)
    );
}

fn duration_ms(duration: Duration) -> u128 {
    duration.as_millis()
}

#[derive(Clone, Copy, Debug)]
struct FirstFrameMeasurement {
    latency_ns: Option<u128>,
    status: &'static str,
    error: Option<MetricClockError>,
}

#[derive(Clone, Copy, Debug)]
struct PresentationMeasurement {
    latency_ns: Option<u128>,
    status: &'static str,
    error: Option<MetricClockError>,
}

fn measure_first_frame(
    clock_stable: bool,
    start: ActivationMetricStart,
    presentation: PresentationMetadata,
) -> FirstFrameMeasurement {
    let presented = match ClockTimestamp::from_presentation_parts(
        presentation.clock_id,
        presentation.tv_sec,
        presentation.tv_nsec,
    ) {
        Ok(presented) => presented,
        Err(error) => {
            return FirstFrameMeasurement {
                latency_ns: None,
                status: "presentation_timestamp_invalid",
                error: Some(error),
            };
        }
    };
    if !clock_stable {
        return FirstFrameMeasurement {
            latency_ns: None,
            status: "clock_changed",
            error: None,
        };
    }
    match start {
        ActivationMetricStart::WaitingForPresentationClock => FirstFrameMeasurement {
            latency_ns: None,
            status: "primer_clock_unavailable",
            error: None,
        },
        ActivationMetricStart::Failed(error) => FirstFrameMeasurement {
            latency_ns: None,
            status: "activation_clock_sample_failed",
            error: Some(error),
        },
        ActivationMetricStart::Sample(start) => match presented.checked_latency_since(start) {
            Ok(latency) => FirstFrameMeasurement {
                latency_ns: Some(latency.as_nanos()),
                status: "valid",
                error: None,
            },
            Err(error) => FirstFrameMeasurement {
                latency_ns: None,
                status: "activation_latency_invalid",
                error: Some(error),
            },
        },
    }
}

fn log_first_frame(
    invocation_id: InvocationId,
    presentation: PresentationMetadata,
    show_outcome: Option<OverlayShowOutcome>,
    measurement: FirstFrameMeasurement,
) {
    let class = show_outcome.map_or(
        "unknown",
        |outcome| {
            if outcome.is_warm() { "warm" } else { "cold" }
        },
    );
    let (same_output, configure_reused, buffers_reused, ready_to_render) =
        show_outcome.map_or((false, false, false, false), |outcome| {
            (
                outcome.same_output,
                outcome.configure_reused,
                outcome.buffers_reused,
                outcome.ready_to_render,
            )
        });
    let latency_ns = measurement
        .latency_ns
        .map_or_else(|| "unknown".to_owned(), |value| value.to_string());
    let metric_status = measurement.status;
    eprintln!(
        "event=first_frame invocation_id={invocation_id} source=wp_presentation class={class} latency_ns={latency_ns} metric_status={metric_status} clock_id={} presented_sec={} presented_nsec={} refresh_ns={} sequence={} flags={} sync_output={} same_output={same_output} configure_reused={configure_reused} buffers_reused={buffers_reused} ready_to_render={ready_to_render}",
        presentation.clock_id,
        presentation.tv_sec,
        presentation.tv_nsec,
        presentation.refresh_ns,
        presentation.sequence,
        presentation.flags,
        presentation.target_output_synced
    );
}

fn measure_presentation_latency(
    start: Option<ClockTimestamp>,
    presentation: PresentationMetadata,
) -> PresentationMeasurement {
    let presented = match ClockTimestamp::from_presentation_parts(
        presentation.clock_id,
        presentation.tv_sec,
        presentation.tv_nsec,
    ) {
        Ok(presented) => presented,
        Err(error) => {
            return PresentationMeasurement {
                latency_ns: None,
                status: "presentation_timestamp_invalid",
                error: Some(error),
            };
        }
    };
    let Some(start) = start else {
        return PresentationMeasurement {
            latency_ns: None,
            status: "hide_clock_unavailable",
            error: None,
        };
    };
    match presented.checked_latency_since(start) {
        Ok(latency) => PresentationMeasurement {
            latency_ns: Some(latency.as_nanos()),
            status: "valid",
            error: None,
        },
        Err(error) => PresentationMeasurement {
            latency_ns: None,
            status: "hide_latency_invalid",
            error: Some(error),
        },
    }
}

fn log_overlay_hidden(
    invocation_id: InvocationId,
    presentation: PresentationMetadata,
    measurement: PresentationMeasurement,
) {
    let latency_ns = measurement
        .latency_ns
        .map_or_else(|| "unknown".to_owned(), |value| value.to_string());
    eprintln!(
        "event=overlay_hidden invocation_id={invocation_id} source=wp_presentation hidden_kind=presentation latency_ns={latency_ns} metric_status={} clock_id={} presented_sec={} presented_nsec={} refresh_ns={} sequence={} flags={} sync_output={}",
        measurement.status,
        presentation.clock_id,
        presentation.tv_sec,
        presentation.tv_nsec,
        presentation.refresh_ns,
        presentation.sequence,
        presentation.flags,
        presentation.target_output_synced
    );
}

fn optional_i32(value: Option<i32>) -> String {
    value.map_or_else(|| "none".to_owned(), |value| value.to_string())
}

fn overlay_hidden_callback_action(
    active_invocation: Option<InvocationId>,
    phase: SessionPhase,
    data: OverlayHiddenCallbackData,
) -> OverlayHiddenCallbackAction {
    if active_invocation != Some(data.invocation_id) || phase != SessionPhase::Hiding {
        return OverlayHiddenCallbackAction::Ignore;
    }
    match data.authorization {
        OverlayHiddenAuthorization::TargetPresented => {
            OverlayHiddenCallbackAction::CompletePresented
        }
        OverlayHiddenAuthorization::Cancelled => OverlayHiddenCallbackAction::CancelThenComplete,
    }
}

impl Dispatch<wl_callback::WlCallback, OverlayHiddenCallbackData> for Daemon {
    fn event(
        daemon: &mut Self,
        _callback: &wl_callback::WlCallback,
        event: wl_callback::Event,
        data: &OverlayHiddenCallbackData,
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if !matches!(event, wl_callback::Event::Done { .. }) {
            return;
        }
        let invocation_id = data.invocation_id;
        match overlay_hidden_callback_action(
            daemon.session.invocation_id(),
            daemon.session.phase(),
            *data,
        ) {
            OverlayHiddenCallbackAction::Ignore => {
                eprintln!(
                    "event=overlay_hidden_ignored invocation_id={invocation_id} reason=stale"
                );
            }
            OverlayHiddenCallbackAction::CompletePresented => {
                eprintln!(
                    "event=overlay_input_released invocation_id={invocation_id} source=wl_display_sync authorization=presented"
                );
                daemon.complete_overlay_hidden(invocation_id);
            }
            OverlayHiddenCallbackAction::CancelThenComplete => {
                daemon.revoke_pending_commit(invocation_id);
                debug_assert!(daemon.session.cancellation_reason().is_some());
                eprintln!(
                    "event=overlay_hidden invocation_id={invocation_id} source=wl_display_sync hidden_kind=server_ack latency_ns=unknown metric_status=not_presentation sync_output=false"
                );
                daemon.complete_overlay_hidden(invocation_id);
            }
        }
    }
}

#[derive(Debug, Error)]
enum RuntimeEffectError {
    #[error("session effect references missing invocation {0}")]
    MissingInvocation(InvocationId),
    #[error(transparent)]
    Overlay(#[from] OverlayError),
}

fn response_error(code: &str, message: &str) -> Response {
    Response::Error {
        code: code.to_owned(),
        message: message.to_owned(),
    }
}

fn log_portal_retry(reason: &PortalRetryReason, attempt: u32, delay: Duration) {
    let delay_ms = delay.as_millis();
    match reason {
        PortalRetryReason::SessionClosed => eprintln!(
            "event=shortcut_backend state=reconnecting backend=portal retry_attempt={attempt} retry_delay_ms={delay_ms} reason=session_closed"
        ),
        PortalRetryReason::PortalDisconnected => eprintln!(
            "event=shortcut_backend state=reconnecting backend=portal retry_attempt={attempt} retry_delay_ms={delay_ms} reason=portal_disconnected"
        ),
        PortalRetryReason::Transport { stage, .. } => eprintln!(
            "event=shortcut_backend state=reconnecting backend=portal retry_attempt={attempt} retry_delay_ms={delay_ms} reason=transport stage={stage:?}"
        ),
    }
}

fn portal_invocation_to_cancel(active: Option<&ActiveInvocation>) -> Option<InvocationId> {
    active.and_then(|active| {
        (matches!(active.source, ActivationSource::Portal { .. }) && !active.cancellation_requested)
            .then_some(active.invocation_id)
    })
}

fn prepared_menu_matches(
    active: &ActiveInvocation,
    invocation_id: InvocationId,
    generation: GenerationId,
    menu_id: &str,
) -> bool {
    active.is_preparing()
        && active.invocation_id == invocation_id
        && active.config_generation == generation
        && active.menu_id == menu_id
}

fn match_portal_invocation(
    active: Option<&ActiveInvocation>,
    shortcut_id: &str,
    activation: PortalActivationToken,
    require_unreleased: bool,
) -> Option<InvocationId> {
    active.and_then(|active| {
        let eligible = !active.cancellation_requested
            && (!require_unreleased || active.portal_release_state == PortalReleaseState::Held)
            && active.source.matches_portal(shortcut_id, activation);
        eligible.then_some(active.invocation_id)
    })
}

fn is_sticky_tap(active: &ActiveInvocation, release_timestamp_ms: u64) -> bool {
    if active.sticky_tap_ms == 0 {
        return false;
    }
    let ActivationSource::Portal { timestamp_ms, .. } = &active.source else {
        return false;
    };
    release_timestamp_ms
        .checked_sub(*timestamp_ms)
        .is_some_and(|duration_ms| duration_ms <= u64::from(active.sticky_tap_ms))
}

fn ring_presentation_matches(
    active: Option<&ActiveInvocation>,
    phase: SessionPhase,
    invocation_id: InvocationId,
    generation: u64,
) -> bool {
    phase == SessionPhase::Tracking
        && active.is_some_and(|active| {
            active.invocation_id == invocation_id
                && active.ring_generation == generation
                && !active.ring_ready
        })
}

fn start_portal_shortcuts(
    handle: &LoopHandle<'static, Daemon>,
    daemon: &mut Daemon,
) -> Option<PortalShortcutBackend> {
    if matches!(daemon.overlay, Host::X11(_)) {
        daemon.shortcut_status = if daemon.shortcut_wake.is_some() {
            ShortcutStatus::Ready
        } else {
            ShortcutStatus::Unavailable
        };
        return None;
    }
    let (mut backend, event_source) = match PortalShortcutBackend::spawn(
        PortalShortcutConfig::main_menu(),
    ) {
        Ok(started) => started,
        Err(error) => {
            daemon.shortcut_status = transition_shortcut_status(
                daemon.shortcut_status,
                ShortcutStatusEvent::Unavailable,
            );
            eprintln!(
                "event=shortcut_backend state=unavailable backend=portal stage=spawn error={error:?}"
            );
            return None;
        }
    };
    match insert_portal_shortcut_source(handle, event_source) {
        Ok(()) => Some(backend),
        Err(error) => {
            daemon.shortcut_status = transition_shortcut_status(
                daemon.shortcut_status,
                ShortcutStatusEvent::Unavailable,
            );
            eprintln!(
                "event=shortcut_backend state=unavailable backend=portal stage=event_source error={error:?}"
            );
            if let Err(error) = backend.shutdown() {
                eprintln!(
                    "event=shortcut_backend state=unavailable backend=portal stage=shutdown error={error:?}"
                );
            }
            None
        }
    }
}

fn insert_portal_shortcut_source(
    handle: &LoopHandle<'static, Daemon>,
    source: Channel<PortalShortcutEvent>,
) -> Result<(), Box<dyn Error>> {
    handle.insert_source(source, |event, (), daemon| match event {
        ChannelEvent::Msg(event) => daemon.on_portal_shortcut_event(event),
        ChannelEvent::Closed => daemon.on_portal_channel_closed(),
    })?;
    Ok(())
}

fn insert_config_watch_source(
    handle: &LoopHandle<'static, Daemon>,
    source: Channel<ConfigWatchEvent>,
) -> Result<(), Box<dyn Error>> {
    handle.insert_source(source, |event, (), daemon| match event {
        ChannelEvent::Msg(event) => daemon.on_config_watch_event(event),
        ChannelEvent::Closed => daemon.on_config_channel_closed(),
    })?;
    Ok(())
}

fn insert_script_source(
    handle: &LoopHandle<'static, Daemon>,
    source: Channel<ScriptEvent>,
) -> Result<(), Box<dyn Error>> {
    handle.insert_source(source, |event, (), daemon| match event {
        ChannelEvent::Msg(event) => daemon.on_script_event(event),
        ChannelEvent::Closed => daemon.on_script_channel_closed(),
    })?;
    Ok(())
}

fn insert_gamepad_source(handle: &LoopHandle<'static, Daemon>) -> Result<(), Box<dyn Error>> {
    if std::env::var("SWIRL_GAMEPAD").is_ok_and(|value| value == "1") {
        let events = crate::gamepad::spawn()?;
        handle.insert_source(events, |event, (), daemon| {
            if let ChannelEvent::Msg(event) = event {
                daemon.handle_gamepad(event);
            }
        })?;
    }
    Ok(())
}

fn insert_dmenu_listener(
    handle: &LoopHandle<'static, Daemon>,
    listener: UnixListener,
) -> Result<(), Box<dyn Error>> {
    let (sender, channel) = smithay_client_toolkit::reexports::calloop::channel::channel();
    handle.insert_source(channel, |event, (), daemon| {
        let ChannelEvent::Msg(message) = event else {
            return;
        };
        match message {
            crate::dmenu::Message::Open {
                token,
                config,
                icons,
                reply,
            } => {
                let mut menu = config.default_menu();
                // Temporary selection menus inherit the currently configured appearance.
                Arc::make_mut(&mut menu).theme = Arc::clone(&daemon.config.value.global_theme);
                Arc::make_mut(&mut menu).menu.layout = menu.theme.item_layout();
                let id = menu.menu.id.clone();
                let snapshot = Arc::new(InvocationSnapshot {
                    selection_only: true,
                    menu,
                    icons,
                    generation: daemon.config.generation,
                });
                match daemon.show_menu_with_snapshot(&id, ActivationSource::Control, Some(snapshot))
                {
                    Response::Shown { id } => {
                        daemon.dmenu = Some(crate::dmenu::Pending {
                            token,
                            invocation_id: id,
                            reply,
                        });
                    }
                    response => {
                        let _ = reply.try_send(response);
                    }
                }
            }
            crate::dmenu::Message::Disconnected(token) => {
                if daemon
                    .dmenu
                    .as_ref()
                    .is_some_and(|pending| pending.token == token)
                {
                    let pending = daemon.dmenu.take().expect("matched pending client");
                    daemon.cancel_session(
                        pending.invocation_id,
                        ExplicitCancellationReason::ShortcutBackend,
                    );
                }
            }
        }
    })?;
    let mut workers = Vec::<std::thread::JoinHandle<()>>::new();
    handle.insert_source(
        Generic::new(listener, Interest::READ, Mode::Level),
        move |_, listener, _daemon| {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        workers.retain(|worker| !worker.is_finished());
                        if workers.len() >= 8 || socket_peercred(&stream)?.uid != getuid() {
                            continue;
                        }
                        let sender = sender.clone();
                        workers.push(std::thread::spawn(move || {
                            if let Err(error) = crate::dmenu::serve(stream, &sender) {
                                eprintln!("event=dmenu_client_failed error={error}");
                            }
                        }));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error),
                }
            }
            Ok(PostAction::Continue)
        },
    )?;
    Ok(())
}

fn insert_control_listener(
    handle: &LoopHandle<'static, Daemon>,
    listener: UnixListener,
) -> Result<(), Box<dyn Error>> {
    let client_handle = handle.clone();
    handle.insert_source(
        Generic::new(listener, Interest::READ, Mode::Level),
        move |_, listener, daemon| {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if let Err(error) = register_control_client(&client_handle, stream, daemon)
                        {
                            eprintln!("event=control_client_rejected error={error}");
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error),
                }
            }
            Ok(PostAction::Continue)
        },
    )?;
    Ok(())
}

fn register_control_client(
    handle: &LoopHandle<'static, Daemon>,
    stream: UnixStream,
    daemon: &mut Daemon,
) -> io::Result<()> {
    let peer = socket_peercred(&stream)?;
    if peer.uid != getuid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "control client UID does not match daemon UID",
        ));
    }
    if daemon.control_clients >= MAX_CONTROL_CLIENTS {
        return Err(io::Error::other("too many incomplete control clients"));
    }
    stream.set_nonblocking(true)?;
    handle
        .insert_source(
            Generic::new(ControlClient::new(stream), Interest::READ, Mode::Level),
            |_, client, daemon| Ok(control_client_ready(client, daemon)),
        )
        .map_err(|error| io::Error::other(error.to_string()))?;
    daemon.control_clients += 1;
    Ok(())
}

fn control_client_ready(client: &ControlClient, daemon: &mut Daemon) -> PostAction {
    let request = match client.read_request() {
        Ok(None) => return PostAction::Continue,
        Ok(Some(request)) => request,
        Err(error) => {
            daemon.control_clients = daemon.control_clients.saturating_sub(1);
            eprintln!("event=control_read_failed error={error}");
            return PostAction::Remove;
        }
    };
    let response = match request {
        Ok(request) => daemon.handle_request(request),
        Err(error) => {
            eprintln!("event=control_protocol_error error={error}");
            response_error("invalid_request", "the control request is malformed")
        }
    };
    let mut connection = &client.stream;
    if let Err(error) = write_response(&mut connection, &response) {
        eprintln!("event=control_write_failed error={error}");
    }
    daemon.control_clients = daemon.control_clients.saturating_sub(1);
    PostAction::Remove
}

#[derive(Debug)]
struct ControlClient {
    stream: UnixStream,
    payload: RefCell<Vec<u8>>,
}

impl ControlClient {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            payload: RefCell::new(Vec::with_capacity(64)),
        }
    }

    fn read_request(&self) -> io::Result<Option<Result<Request, ProtocolError>>> {
        let mut payload = self.payload.borrow_mut();
        let mut chunk = [0_u8; 128];
        let mut stream = &self.stream;
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => return Ok(Some(Err(ProtocolError::MissingTerminator))),
                Ok(byte_count) => {
                    for byte in &chunk[..byte_count] {
                        if *byte == b'\n' {
                            let payload = std::mem::take(&mut *payload);
                            let request = String::from_utf8(payload)
                                .map_err(|_| ProtocolError::InvalidUtf8)
                                .and_then(|payload| Request::parse(&payload));
                            return Ok(Some(request));
                        }
                        let limit = request_frame_limit(&payload);
                        if payload.len() == limit {
                            return Ok(Some(Err(ProtocolError::FrameTooLarge { limit })));
                        }
                        payload.push(*byte);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(error) => return Err(error),
            }
        }
    }
}

impl AsFd for ControlClient {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

fn bind_control_socket(path: &Path) -> io::Result<(UnixListener, SocketGuard)> {
    let directory = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "control socket has no parent")
    })?;
    secure_runtime_directory(directory)?;
    remove_stale_socket(path)?;

    let listener = UnixListener::bind(path)?;
    let guard = SocketGuard::new(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok((listener, guard))
}

fn secure_runtime_directory(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => validate_owned_directory(path, &metadata)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            builder.create(path)?;
            validate_owned_directory(path, &fs::symlink_metadata(path)?)?;
        }
        Err(error) => return Err(error),
    }
    fs::set_permissions(path, Permissions::from_mode(0o700))
}

fn validate_owned_directory(path: &Path, metadata: &Metadata) -> io::Result<()> {
    if !metadata.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("runtime path {} is not a directory", path.display()),
        ));
    }
    validate_owner(path, metadata)
}

fn remove_stale_socket(path: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("control path {} is not a socket", path.display()),
        ));
    }
    validate_owner(path, &metadata)?;

    match UnixStream::connect(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "another swirld instance is already listening",
        )),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn validate_owner(path: &Path, metadata: &Metadata) -> io::Result<()> {
    if metadata.uid() == getuid().as_raw() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("path {} is owned by another UID", path.display()),
        ))
    }
}

struct SocketGuard {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl SocketGuard {
    fn new(path: &Path) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(path)?;
        Ok(Self {
            path: path.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let Ok(metadata) = fs::symlink_metadata(&self.path) else {
            return;
        };
        if metadata.file_type().is_socket()
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use swirl_core::menu::Action;

    use super::*;

    fn presentation(clock_id: u32, seconds: u64, nanoseconds: u32) -> PresentationMetadata {
        PresentationMetadata {
            clock_id,
            tv_sec: seconds,
            tv_nsec: nanoseconds,
            refresh_ns: 16_666_667,
            sequence: 7,
            flags: 0,
            target_output_synced: true,
        }
    }

    fn configured_action(executable: &str, dead_zone_px: f64) -> Arc<ValidatedConfig> {
        let source = format!(
            r#"
schemaVersion = 1
defaultMenu = "main"

[interaction]
deadZonePx = {dead_zone_px}

[[menus]]
id = "main"
label = "Main"

[[menus.items]]
id = "east"
label = "{executable}"
action = {{ type = "exec", argv = ["{executable}"] }}
"#
        );
        Arc::new(ValidatedConfig::parse(&source).expect("valid runtime fixture"))
    }

    fn configured_nested_action() -> Arc<ValidatedConfig> {
        let source = r#"
schemaVersion = 1
defaultMenu = "main"

[[menus]]
id = "main"
label = "Main"

[[menus.items]]
id = "web"
label = "Web"

[[menus.items.children]]
id = "browser"
label = "Browser"
action = { type = "exec", argv = ["browser-action"] }
"#;
        Arc::new(ValidatedConfig::parse(source).expect("valid nested runtime fixture"))
    }

    fn configured_cardinal_actions() -> Arc<ValidatedConfig> {
        let source = r#"
schemaVersion = 1
defaultMenu = "main"

[[menus]]
id = "main"
label = "Main"

[[menus.items]]
id = "east"
label = "East"
action = { type = "exec", argv = ["east-action"] }

[[menus.items]]
id = "south"
label = "South"
action = { type = "exec", argv = ["south-action"] }

[[menus.items]]
id = "west"
label = "West"
action = { type = "exec", argv = ["west-action"] }

[[menus.items]]
id = "north"
label = "North"
action = { type = "exec", argv = ["north-action"] }
"#;
        Arc::new(ValidatedConfig::parse(source).expect("valid cardinal runtime fixture"))
    }

    fn configured_desktop_and_open_actions(
        desktop_id: &str,
        open_target: &str,
    ) -> Arc<ValidatedConfig> {
        let source = format!(
            r#"
schemaVersion = 1
defaultMenu = "main"

[[menus]]
id = "main"
label = "Main"

[[menus.items]]
id = "application"
label = "Application"
action = {{ type = "desktopEntry", id = "{desktop_id}" }}

[[menus.items]]
id = "website"
label = "Website"
action = {{ type = "open", target = "{open_target}" }}
"#
        );
        Arc::new(ValidatedConfig::parse(&source).expect("valid typed-action runtime fixture"))
    }

    fn runtime_config(value: Arc<ValidatedConfig>) -> RuntimeConfig {
        let icons = Arc::new(IconCatalog::prepare(&value));
        RuntimeConfig::new(value, icons, GenerationId::new(1), Arc::new(HashSet::new()))
    }

    fn test_icon_catalog(item_id: &str, pixel: [u8; 4]) -> Arc<IconCatalog> {
        let icon = crate::icon_catalog::PreparedIcon::from_premultiplied_bgra(1, 1, pixel.to_vec())
            .expect("valid premultiplied test icon");
        Arc::new(IconCatalog::for_test([((item_id.to_owned(), 1), icon)]))
    }

    fn install_runtime_config(
        runtime: &mut RuntimeConfig,
        value: Arc<ValidatedConfig>,
    ) -> Option<u64> {
        let icons = Arc::new(IconCatalog::prepare(&value));
        runtime
            .install(
                value,
                icons,
                GenerationId::new(runtime.revision + 1),
                Arc::new(HashSet::new()),
            )
            .map(|(revision, _)| revision)
    }

    fn start_tracking_session(
        snapshot: &Arc<InvocationSnapshot>,
        invocation_id: InvocationId,
    ) -> Session<InvocationSnapshot> {
        let mut session = Session::new();
        let show = session.handle(SessionEvent::Pressed {
            invocation_id,
            config_snapshot: Arc::clone(snapshot),
        });
        match show.as_slice() {
            [
                SessionEffect::Show {
                    invocation_id: shown,
                    config_snapshot,
                },
            ] => {
                assert_eq!(*shown, invocation_id);
                assert!(Arc::ptr_eq(config_snapshot, snapshot));
            }
            other => panic!("press should request one show, got {other:?}"),
        }
        assert!(
            session
                .handle(SessionEvent::FirstFramePresented { invocation_id })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Tracking);
        session
    }

    #[test]
    fn invocation_snapshot_retains_old_labels_argv_and_geometry_after_reload() {
        let mut config = runtime_config(configured_action("old-action", 26.0));
        let snapshot = config.snapshot("main").expect("configured main menu");
        let old_icons = Arc::clone(&snapshot.icons);

        assert_eq!(
            install_runtime_config(&mut config, configured_action("new-action", 31.0)),
            Some(2)
        );

        let old_action = snapshot
            .menu()
            .item_by_id("east")
            .and_then(MenuItem::action)
            .expect("old action");
        assert_eq!(
            old_action.exec_argv().expect("old exec action"),
            ["old-action"]
        );
        assert_eq!(snapshot.menu().items[0].label(), "old-action");
        assert!((snapshot.menu.interaction.geometry.dead_zone_px - 26.0).abs() < f64::EPSILON);

        let current = config.snapshot("main").expect("reloaded main menu");
        let current_action = current
            .menu()
            .item_by_id("east")
            .and_then(MenuItem::action)
            .expect("new action");
        assert_eq!(
            current_action.exec_argv().expect("new exec action"),
            ["new-action"]
        );
        assert_eq!(current.menu().items[0].label(), "new-action");
        assert!((current.menu.interaction.geometry.dead_zone_px - 31.0).abs() < f64::EPSILON);
        assert_eq!(config.revision, 2);
        assert!(Arc::ptr_eq(&snapshot.icons, &old_icons));
        assert!(!Arc::ptr_eq(&snapshot.icons, &current.icons));
    }

    #[test]
    fn invocation_snapshot_retains_old_prepared_icon_pixels_after_reload() {
        let initial = configured_action("old-action", 26.0);
        let old_icons = test_icon_catalog("east", [3, 2, 1, 4]);
        let mut config = RuntimeConfig::new(
            initial,
            Arc::clone(&old_icons),
            GenerationId::new(1),
            Arc::new(HashSet::new()),
        );
        let snapshot = config.snapshot("main").expect("configured main menu");

        let replacement = configured_action("new-action", 31.0);
        let new_icons = test_icon_catalog("east", [7, 6, 5, 8]);
        assert_eq!(
            config
                .install(
                    replacement,
                    Arc::clone(&new_icons),
                    GenerationId::new(2),
                    Arc::new(HashSet::new()),
                )
                .map(|(revision, _)| revision),
            Some(2)
        );

        assert_eq!(
            snapshot
                .icons
                .icon("east", 1)
                .expect("old prepared icon")
                .pixels_bgra(),
            [3, 2, 1, 4]
        );
        let current = config.snapshot("main").expect("reloaded main menu");
        assert_eq!(
            current
                .icons
                .icon("east", 1)
                .expect("new prepared icon")
                .pixels_bgra(),
            [7, 6, 5, 8]
        );
        assert!(Arc::ptr_eq(&snapshot.icons, &old_icons));
        assert!(Arc::ptr_eq(&current.icons, &new_icons));
    }

    #[test]
    fn invocation_snapshot_retains_desktop_and_open_payloads_after_reload() {
        let mut config = runtime_config(configured_desktop_and_open_actions(
            "old.desktop",
            "https://old.example",
        ));
        let snapshot = config.snapshot("main").expect("configured main menu");

        assert_eq!(
            install_runtime_config(
                &mut config,
                configured_desktop_and_open_actions("new.desktop", "https://new.example",),
            ),
            Some(2)
        );

        assert_eq!(
            snapshot
                .menu()
                .item_by_id("application")
                .and_then(MenuItem::action)
                .and_then(Action::desktop_entry_id),
            Some("old.desktop")
        );
        assert_eq!(
            snapshot
                .menu()
                .item_by_id("website")
                .and_then(MenuItem::action)
                .and_then(Action::open_target),
            Some("https://old.example")
        );

        let current = config.snapshot("main").expect("reloaded main menu");
        assert_eq!(
            current
                .menu()
                .item_by_id("application")
                .and_then(MenuItem::action)
                .and_then(Action::desktop_entry_id),
            Some("new.desktop")
        );
        assert_eq!(
            current
                .menu()
                .item_by_id("website")
                .and_then(MenuItem::action)
                .and_then(Action::open_target),
            Some("https://new.example")
        );
    }

    #[test]
    fn release_before_nested_ring_presentation_cannot_execute() {
        let config = runtime_config(configured_nested_action());
        let snapshot = config.snapshot("main").expect("configured main menu");
        let invocation_id = 41;
        let mut session = start_tracking_session(&snapshot, invocation_id);
        let mut navigation = Navigation::new(Point::new(0.0, 0.0));
        navigation.select_index(snapshot.menu(), 0).unwrap();
        assert!(matches!(
            navigation.activate_selected(snapshot.menu()).unwrap(),
            NavigationTransition::Descended { ref branch_id } if branch_id == "web"
        ));
        assert_eq!(navigation.selected_index(), None);
        assert!(
            session
                .handle(SessionEvent::SelectionChanged {
                    invocation_id,
                    selection: Selection::Neutral,
                })
                .is_empty()
        );

        let release = session.handle(SessionEvent::Released { invocation_id });
        assert!(matches!(
            release.as_slice(),
            [SessionEffect::Hide {
                invocation_id: hidden
            }] if *hidden == invocation_id
        ));
        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id })
                .is_empty(),
            "a release during the ring-presentation gap must stay cancelled"
        );
        assert_eq!(session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn nested_leaf_executes_only_after_matching_ring_and_hide_presentations() {
        let config = runtime_config(configured_nested_action());
        let snapshot = config.snapshot("main").expect("configured main menu");
        let invocation_id = 42;
        let mut session = start_tracking_session(&snapshot, invocation_id);
        let mut navigation = Navigation::new(Point::new(0.0, 0.0));
        navigation.select_index(snapshot.menu(), 0).unwrap();
        let descended = navigation.activate_selected(snapshot.menu()).unwrap();
        assert!(matches!(descended, NavigationTransition::Descended { .. }));
        assert!(
            session
                .handle(SessionEvent::SelectionChanged {
                    invocation_id,
                    selection: Selection::Neutral,
                })
                .is_empty()
        );

        let selected = navigation.select_index(snapshot.menu(), 0).unwrap();
        assert_eq!(selected.selected_index, Some(0));
        assert!(matches!(
            navigation.selected_item(snapshot.menu()),
            Some(MenuItem::Leaf { id, .. }) if id == "browser"
        ));
        assert!(
            session
                .handle(SessionEvent::SelectionChanged {
                    invocation_id,
                    selection: Selection::Leaf {
                        item_id: "browser".to_owned(),
                    },
                })
                .is_empty()
        );

        let release = session.handle(SessionEvent::Released { invocation_id });
        assert!(matches!(release.as_slice(), [SessionEffect::Hide { .. }]));
        assert!(
            session
                .handle(SessionEvent::OverlayHidden {
                    invocation_id: invocation_id + 1,
                })
                .is_empty(),
            "a stale hide presentation must not execute the nested leaf"
        );
        assert_eq!(session.phase(), SessionPhase::Hiding);

        let execute = session.handle(SessionEvent::OverlayHidden { invocation_id });
        match execute.as_slice() {
            [
                SessionEffect::Execute {
                    invocation_id: executed,
                    config_snapshot,
                    leaf_id,
                },
            ] => {
                assert_eq!(*executed, invocation_id);
                assert_eq!(leaf_id, "browser");
                assert!(Arc::ptr_eq(config_snapshot, &snapshot));
            }
            other => panic!("matching hide presentation should execute once, got {other:?}"),
        }
        assert_eq!(session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn shortcut_release_accepts_grabbed_leaves_but_not_folders_or_neutral() {
        for folder in [false, true] {
            let config = runtime_config(if folder {
                configured_nested_action()
            } else {
                configured_cardinal_actions()
            });
            let snapshot = config.snapshot("main").unwrap();
            let mut active = active_invocation(ActivationSource::Control);
            active.navigation = Navigation::new(Point::new(0.0, 0.0));
            active.navigation.set_gesture_enabled(false);
            active.ring_ready = true;
            for distance in [65.999, 66.0, 100.0, 131.999, 132.0, 160.0, 100.0, 65.0] {
                let (_, selection) = update_navigation_for_pointer(
                    &mut active,
                    &snapshot,
                    Point::new(distance, 0.0),
                )
                .unwrap();
                let mut session = start_tracking_session(&snapshot, active.invocation_id);
                session.handle(SessionEvent::SelectionChanged {
                    invocation_id: active.invocation_id,
                    selection,
                });
                arm_selected_leaf_for_release(&mut session, &active);
                let effects = session.handle(SessionEvent::Released {
                    invocation_id: active.invocation_id,
                });
                assert!(
                    !effects
                        .iter()
                        .any(|effect| matches!(effect, SessionEffect::Execute { .. }))
                );
                let effects = session.handle(SessionEvent::OverlayHidden {
                    invocation_id: active.invocation_id,
                });
                assert_eq!(
                    effects
                        .iter()
                        .any(|effect| matches!(effect, SessionEffect::Execute { .. })),
                    !folder && distance >= 66.0,
                    "folder={folder}, distance={distance}"
                );
                assert!(active.navigation.path().is_empty());
            }
        }
    }

    #[test]
    fn shortcut_release_keeps_presentation_focus_and_invocation_guards() {
        let config = runtime_config(configured_nested_action());
        let snapshot = config.snapshot("main").unwrap();
        let mut active = active_invocation(ActivationSource::Control);
        active.navigation = Navigation::new(Point::new(0.0, 0.0));
        active.navigation.select_index(snapshot.menu(), 0).unwrap();
        active
            .navigation
            .activate_selected(snapshot.menu())
            .unwrap();
        active.navigation.select_index(snapshot.menu(), 0).unwrap();
        for guard in ["ring", "first_frame", "focus", "stale", "ready"] {
            active.ring_ready = guard != "ring";
            let mut session = start_tracking_session(&snapshot, active.invocation_id);
            if guard == "first_frame" {
                session = Session::new();
                session.handle(SessionEvent::Pressed {
                    invocation_id: active.invocation_id,
                    config_snapshot: Arc::clone(&snapshot),
                });
            }
            if guard == "focus" {
                session.handle(SessionEvent::PointerFocusLost {
                    invocation_id: active.invocation_id,
                });
            }
            if guard == "stale" {
                active.invocation_id += 1;
            }
            arm_selected_leaf_for_release(&mut session, &active);
            if guard == "stale" {
                active.invocation_id -= 1;
            }
            session.handle(SessionEvent::Released {
                invocation_id: active.invocation_id,
            });
            let effects = session.handle(SessionEvent::OverlayHidden {
                invocation_id: active.invocation_id,
            });
            assert_eq!(
                effects
                    .iter()
                    .any(|effect| matches!(effect, SessionEffect::Execute { .. })),
                guard == "ready",
                "{guard}"
            );
        }
    }

    #[test]
    fn pointer_grabs_at_half_radius_and_arms_only_at_full_radius() {
        let config = runtime_config(configured_cardinal_actions());
        let snapshot = config.snapshot("main").unwrap();
        let mut active = active_invocation(ActivationSource::Control);
        active.navigation = Navigation::new(Point::new(0.0, 0.0));
        for (distance, grabbed, armed) in [
            (65.999, false, false),
            (66.0, true, false),
            (131.999, true, false),
            (132.0, true, true),
            (1000.0, true, true),
            (100.0, true, false),
            (65.0, false, false),
        ] {
            let (update, selection) =
                update_navigation_for_pointer(&mut active, &snapshot, Point::new(distance, 0.0))
                    .unwrap();
            assert_eq!(update.selected_index.is_some(), grabbed, "at {distance}");
            assert_eq!(
                matches!(selection, Selection::Leaf { .. }),
                armed,
                "at {distance}"
            );
            if !armed {
                let mut session = start_tracking_session(&snapshot, active.invocation_id);
                session.handle(SessionEvent::SelectionChanged {
                    invocation_id: active.invocation_id,
                    selection,
                });
                session.handle(SessionEvent::Released {
                    invocation_id: active.invocation_id,
                });
                let effects = session.handle(SessionEvent::OverlayHidden {
                    invocation_id: active.invocation_id,
                });
                assert!(
                    !effects
                        .iter()
                        .any(|effect| matches!(effect, SessionEffect::Execute { .. }))
                );
            }
        }
        assert_eq!(
            primary_button_action(PointerMotionOutcome::Grabbed),
            PrimaryButtonAction::StayOpen
        );
    }

    #[test]
    fn dense_and_nested_rings_scale_both_pointer_thresholds() {
        use std::fmt::Write as _;
        for nested in [false, true] {
            let mut source = String::from(
                "schemaVersion=1\ndefaultMenu='main'\n[[menus]]\nid='main'\nlabel='Main'\n",
            );
            if nested {
                source.push_str("[[menus.items]]\nid='folder'\nlabel='Folder'\n");
            }
            for index in 0..32 {
                let table = if nested {
                    "menus.items.children"
                } else {
                    "menus.items"
                };
                writeln!(source, "[[{table}]]\nid='item{index}'\nlabel='Item'\naction={{type='exec',argv=['true']}}").unwrap();
            }
            let config = runtime_config(Arc::new(ValidatedConfig::parse(&source).unwrap()));
            let snapshot = config.snapshot("main").unwrap();
            let mut active = active_invocation(ActivationSource::Control);
            active.navigation = Navigation::new(Point::new(500.0, 500.0));
            if nested {
                active.navigation.select_index(snapshot.menu(), 0).unwrap();
                active
                    .navigation
                    .activate_selected(snapshot.menu())
                    .unwrap();
            }
            let origin = active.navigation.origin();
            let angles = swirl_core::layout::item_angles(
                active.navigation.current_ring(snapshot.menu()).unwrap(),
                origin,
                active.navigation.parents().last().copied(),
                0.0,
            );
            let radius = if nested { 396.0 } else { 384.0 };
            for (distance, grabbed, armed) in [
                (radius * 0.5 - 0.1, false, false),
                (radius * 0.5 + 0.1, true, false),
                (radius - 0.1, true, false),
                (radius + 0.1, true, true),
            ] {
                let point = Point::new(
                    origin.x + angles[0].cos() * distance,
                    origin.y + angles[0].sin() * distance,
                );
                let (update, selection) =
                    update_navigation_for_pointer(&mut active, &snapshot, point).unwrap();
                assert_eq!(update.selected_index.is_some(), grabbed);
                assert_eq!(matches!(selection, Selection::Leaf { .. }), armed);
            }
        }
    }

    #[test]
    fn folder_hover_requires_125_percent_but_click_selection_still_arms_at_100() {
        let config = runtime_config(configured_nested_action());
        let snapshot = config.snapshot("main").unwrap();
        for fraction in [1.0, 1.249, 1.25, 1.251] {
            let mut active = active_invocation(ActivationSource::Control);
            active.navigation = Navigation::new(Point::new(0.0, 0.0));
            let point = Point::new(132.0 * fraction, 0.0);
            let (_, selection) =
                update_navigation_for_pointer(&mut active, &snapshot, point).unwrap();
            assert!(matches!(selection, Selection::Branch { .. }));
            active.activation_started_at =
                Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
            update_navigation_for_pointer(&mut active, &snapshot, point).unwrap();
            assert_eq!(!active.navigation.path().is_empty(), fraction >= 1.25);
        }
    }

    #[test]
    fn assigned_center_stays_neutral_through_dwell_and_retreat() {
        let config = runtime_config(Arc::new(
            ValidatedConfig::parse(
                r#"
schemaVersion=1
defaultMenu="main"
[[menus]]
id="main"
label="Main"
center={id="quick",label="Quick",action={type="exec",argv=["true"]}}
[[menus.items]]
id="east"
label="East"
action={type="exec",argv=["true"]}
"#,
            )
            .unwrap(),
        ));
        let snapshot = config.snapshot("main").unwrap();
        let mut active = active_invocation(ActivationSource::Control);
        let origin = Point::new(0.0, 0.0);
        active.navigation = Navigation::new(origin);
        active.navigation.set_modes(false, true);
        for point in [origin, Point::new(170.0, 0.0), origin, origin] {
            let (_, selection) =
                update_navigation_for_pointer(&mut active, &snapshot, point).unwrap();
            if point == origin {
                assert_eq!(selection, Selection::Neutral);
                assert!(!active.navigation.hover_selected());
                assert!(active.navigation.selected_index().is_none());
                assert_eq!(
                    snapshot
                        .menu
                        .center_hit(&active.navigation, point)
                        .unwrap()
                        .id(),
                    "quick"
                );
                active.activation_started_at =
                    Instant::now().checked_sub(Duration::from_secs(5)).unwrap();
            }
        }

        let invocation_id = active.invocation_id;
        let mut session = start_tracking_session(&snapshot, invocation_id);
        active.ring_ready = false;
        assert!(!arm_center_for_release(
            &mut session,
            &active,
            invocation_id,
            origin
        ));
        active.ring_ready = true;
        assert!(!arm_center_for_release(
            &mut session,
            &active,
            invocation_id + 1,
            origin
        ));
        assert!(!arm_center_for_release(
            &mut session,
            &active,
            invocation_id,
            Point::new(150.0, 0.0)
        ));
        // A coalesced release at the center takes precedence over an old outer selection.
        active.navigation.select_index(snapshot.menu(), 0).unwrap();
        assert!(arm_center_for_release(
            &mut session,
            &active,
            invocation_id,
            origin
        ));
        let effects = session.handle(SessionEvent::Released { invocation_id });
        assert!(matches!(effects.as_slice(), [SessionEffect::Hide { .. }]));
        let effects = session.handle(SessionEvent::OverlayHidden { invocation_id });
        assert!(
            matches!(effects.as_slice(),[SessionEffect::Execute{leaf_id,..}] if leaf_id=="quick")
        );
    }

    #[test]
    fn leaf_hover_requires_125_percent_and_retreat_disarms_it() {
        let config = runtime_config(configured_cardinal_actions());
        let snapshot = config.snapshot("main").unwrap();
        for fraction in [1.0, 1.249, 1.25, 1.251] {
            let mut active = active_invocation(ActivationSource::Control);
            active.navigation = Navigation::new(Point::new(0.0, 0.0));
            active.navigation.set_modes(false, true);
            let point = Point::new(132.0 * fraction, 0.0);
            let (_, selection) =
                update_navigation_for_pointer(&mut active, &snapshot, point).unwrap();
            assert!(matches!(selection, Selection::Leaf { .. }));
            active.activation_started_at =
                Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
            update_navigation_for_pointer(&mut active, &snapshot, point).unwrap();
            assert_eq!(active.navigation.hover_selected(), fraction >= 1.25);
        }
        let mut active = active_invocation(ActivationSource::Control);
        active.navigation = Navigation::new(Point::new(0.0, 0.0));
        active.navigation.set_modes(false, true);
        update_navigation_for_pointer(&mut active, &snapshot, Point::new(170.0, 0.0)).unwrap();
        assert!(active.navigation.pause().is_some());
        active.activation_started_at = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        update_navigation_for_pointer(&mut active, &snapshot, Point::new(140.0, 0.0)).unwrap();
        assert!(!active.navigation.hover_selected());
        assert!(active.navigation.pause().is_none());
    }

    #[test]
    fn retreat_disarms_a_pending_folder_pause() {
        let config = runtime_config(configured_nested_action());
        let snapshot = config.snapshot("main").unwrap();
        let mut active = active_invocation(ActivationSource::Control);
        active.navigation = Navigation::new(Point::new(0.0, 0.0));
        update_navigation_for_pointer(&mut active, &snapshot, Point::new(170.0, 0.0)).unwrap();
        active.activation_started_at = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        let (update, selection) =
            update_navigation_for_pointer(&mut active, &snapshot, Point::new(100.0, 0.0)).unwrap();
        assert!(active.navigation.path().is_empty());
        assert_eq!(update.selected_index, Some(0));
        assert_eq!(selection, Selection::Neutral);
        assert!(active.navigation.pause().is_none());
    }

    #[test]
    fn primary_click_uses_its_far_away_position_and_executes_only_after_hide() {
        let config = runtime_config(configured_cardinal_actions());
        let snapshot = config.snapshot("main").expect("configured main menu");
        let invocation_id = 43;
        let origin = Point::new(10.0, 20.0);
        let mut active = active_invocation(ActivationSource::Control);
        active.invocation_id = invocation_id;
        active.navigation = Navigation::new(origin);
        active.ring_ready = true;
        let mut session = start_tracking_session(&snapshot, invocation_id);

        let (_, prior_selection) = update_navigation_for_pointer(
            &mut active,
            &snapshot,
            Point::new(origin.x, origin.y + 150.0),
        )
        .expect("ordinary motion should select south");
        assert_eq!(
            prior_selection,
            Selection::Leaf {
                item_id: "south".to_owned()
            }
        );
        assert!(
            session
                .handle(SessionEvent::SelectionChanged {
                    invocation_id,
                    selection: prior_selection,
                })
                .is_empty()
        );

        // Model the pointer position carried by the primary-button press. It
        // is deliberately far beyond any rendered ring or previous surface
        // bounds; hit testing remains angular and corrects the prior sector.
        let (update, click_selection) = update_navigation_for_pointer(
            &mut active,
            &snapshot,
            Point::new(1_000_000.0, origin.y),
        )
        .expect("distant click position should remain valid");
        assert_eq!(update.selected_index, Some(0));
        assert_eq!(
            click_selection,
            Selection::Leaf {
                item_id: "east".to_owned()
            }
        );
        assert!(
            session
                .handle(SessionEvent::SelectionChanged {
                    invocation_id,
                    selection: click_selection,
                })
                .is_empty()
        );

        let hide = session.handle(SessionEvent::Released { invocation_id });
        assert!(matches!(
            hide.as_slice(),
            [SessionEffect::Hide {
                invocation_id: hidden
            }] if *hidden == invocation_id
        ));
        assert_eq!(session.phase(), SessionPhase::Hiding);
        assert!(
            session
                .handle(SessionEvent::OverlayHidden {
                    invocation_id: invocation_id + 1,
                })
                .is_empty(),
            "a stale hide acknowledgement must not authorize the click"
        );
        assert_eq!(session.phase(), SessionPhase::Hiding);

        let execute = session.handle(SessionEvent::OverlayHidden { invocation_id });
        assert!(matches!(
            execute.as_slice(),
            [SessionEffect::Execute {
                invocation_id: executed,
                leaf_id,
                ..
            }] if *executed == invocation_id && leaf_id == "east"
        ));
        assert_eq!(session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn primary_click_descends_a_branch_at_the_full_radius_and_stays_open() {
        let config = runtime_config(configured_nested_action());
        let snapshot = config.snapshot("main").expect("configured main menu");
        let invocation_id = 45;
        let origin = Point::new(0.0, 0.0);
        let mut active = active_invocation(ActivationSource::Control);
        active.invocation_id = invocation_id;
        active.navigation = Navigation::new(origin);
        active.navigation.set_gesture_enabled(false);
        active.ring_ready = true;
        let mut session = start_tracking_session(&snapshot, invocation_id);

        let (update, selection) =
            update_navigation_for_pointer(&mut active, &snapshot, Point::new(132.0, 0.0))
                .expect("branch should be armed at the full radius");
        assert_eq!(update.transition, NavigationTransition::SelectionChanged);
        assert!(matches!(
            selection,
            Selection::Branch { ref item_id } if item_id == "web"
        ));
        assert_eq!(
            primary_button_action(pointer_motion_outcome(&selection)),
            PrimaryButtonAction::ActivateBranch
        );
        assert!(
            session
                .handle(SessionEvent::SelectionChanged {
                    invocation_id,
                    selection,
                })
                .is_empty()
        );

        let transition = active
            .navigation
            .activate_selected(snapshot.menu())
            .expect("semantic click should open the selected branch");
        assert!(matches!(
            transition,
            NavigationTransition::Descended { ref branch_id } if branch_id == "web"
        ));
        assert_eq!(active.navigation.path(), &["web".to_owned()]);
        assert!(
            session
                .handle(SessionEvent::SelectionChanged {
                    invocation_id,
                    selection: Selection::Neutral,
                })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Tracking);
        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id })
                .is_empty(),
            "a branch click must not begin hiding or authorize an action"
        );
        assert_eq!(session.phase(), SessionPhase::Tracking);
    }

    #[test]
    fn primary_click_during_unpresented_content_stays_open_and_cannot_execute() {
        assert_eq!(
            primary_button_action(PointerMotionOutcome::PendingPresentation),
            PrimaryButtonAction::StayOpen
        );
        assert_eq!(
            primary_button_action(PointerMotionOutcome::RingChanged),
            PrimaryButtonAction::StayOpen
        );

        let config = runtime_config(configured_nested_action());
        let snapshot = config.snapshot("main").expect("configured main menu");
        let invocation_id = 46;
        let mut session = start_tracking_session(&snapshot, invocation_id);
        assert!(
            session
                .handle(SessionEvent::SelectionChanged {
                    invocation_id,
                    selection: Selection::Neutral,
                })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Tracking);
        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Tracking);
    }

    #[test]
    fn primary_click_in_neutral_center_cancels_without_executing() {
        let config = runtime_config(configured_action("leaf-action", 26.0));
        let snapshot = config.snapshot("main").expect("configured main menu");
        let invocation_id = 48;
        let origin = Point::new(100.0, 200.0);
        assert!(point_is_in_dead_zone(
            origin,
            Point::new(125.0, 200.0),
            26.0
        ));
        assert!(!point_is_in_dead_zone(
            origin,
            Point::new(126.0, 200.0),
            26.0
        ));
        assert_eq!(
            primary_button_action(PointerMotionOutcome::Neutral),
            PrimaryButtonAction::Cancel
        );

        let mut session = start_tracking_session(&snapshot, invocation_id);
        assert!(
            session
                .handle(SessionEvent::SelectionChanged {
                    invocation_id,
                    selection: Selection::Leaf {
                        item_id: "east".to_owned(),
                    },
                })
                .is_empty()
        );
        let hide = session.handle(SessionEvent::Cancelled {
            invocation_id,
            reason: ExplicitCancellationReason::NeutralPrimaryButton,
        });
        assert!(matches!(
            hide.as_slice(),
            [SessionEffect::Hide {
                invocation_id: hidden
            }] if *hidden == invocation_id
        ));
        assert_eq!(session.phase(), SessionPhase::Hiding);
        assert_eq!(
            session.cancellation_reason(),
            Some(&swirl_core::session::CancellationReason::Explicit(
                ExplicitCancellationReason::NeutralPrimaryButton
            ))
        );
        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id })
                .is_empty(),
            "a center click must never execute a previously selected leaf"
        );
        assert_eq!(session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn root_secondary_click_cancels_only_its_exact_invocation_and_never_executes() {
        let config = runtime_config(configured_action("leaf-action", 26.0));
        let snapshot = config.snapshot("main").expect("configured main menu");
        let invocation_id = 44;
        let mut session = start_tracking_session(&snapshot, invocation_id);
        assert!(
            session
                .handle(SessionEvent::SelectionChanged {
                    invocation_id,
                    selection: Selection::Leaf {
                        item_id: "east".to_owned(),
                    },
                })
                .is_empty()
        );

        assert!(
            session
                .handle(SessionEvent::Cancelled {
                    invocation_id: invocation_id + 1,
                    reason: ExplicitCancellationReason::SecondaryPointerButton,
                })
                .is_empty(),
            "a stale right click must not touch the active invocation"
        );
        assert_eq!(session.phase(), SessionPhase::Tracking);

        let hide = session.handle(SessionEvent::Cancelled {
            invocation_id,
            reason: ExplicitCancellationReason::SecondaryPointerButton,
        });
        assert!(matches!(
            hide.as_slice(),
            [SessionEffect::Hide {
                invocation_id: hidden
            }] if *hidden == invocation_id
        ));
        assert_eq!(session.phase(), SessionPhase::Hiding);
        assert_eq!(
            session.cancellation_reason(),
            Some(&swirl_core::session::CancellationReason::Explicit(
                ExplicitCancellationReason::SecondaryPointerButton
            ))
        );
        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id })
                .is_empty(),
            "secondary click cancellation must never execute the selected leaf"
        );
        assert_eq!(session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn genuine_pointer_focus_loss_cancels_immediately_and_never_executes() {
        let config = runtime_config(configured_action("leaf-action", 26.0));
        let snapshot = config.snapshot("main").expect("configured main menu");
        let invocation_id = 47;
        let mut session = start_tracking_session(&snapshot, invocation_id);
        assert!(
            session
                .handle(SessionEvent::SelectionChanged {
                    invocation_id,
                    selection: Selection::Leaf {
                        item_id: "east".to_owned(),
                    },
                })
                .is_empty()
        );

        let hide = session.handle(SessionEvent::Cancelled {
            invocation_id,
            reason: ExplicitCancellationReason::PointerFocusLost,
        });
        assert!(matches!(
            hide.as_slice(),
            [SessionEffect::Hide {
                invocation_id: hidden
            }] if *hidden == invocation_id
        ));
        assert_eq!(session.phase(), SessionPhase::Hiding);
        assert_eq!(
            session.cancellation_reason(),
            Some(&swirl_core::session::CancellationReason::Explicit(
                ExplicitCancellationReason::PointerFocusLost
            ))
        );
        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id })
                .is_empty(),
            "focus-loss cancellation must never execute the selected leaf"
        );
        assert_eq!(session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn rejected_config_log_never_contains_argv_input() {
        let secret = "super-secret-action-argument";
        let source = format!(
            r#"
schemaVersion = 1
defaultMenu = "main"
menus = [{{ action = ["{secret}"] }}]
"#
        );
        let error = config::ConfigLoadError::Invalid(
            ValidatedConfig::parse(&source).expect_err("fixture is invalid"),
        );

        let diagnostic = config_rejection_log(7, &error);
        assert_eq!(
            diagnostic,
            "event=config_reload state=rejected config_revision=7 reason=invalid_toml"
        );
        assert!(!diagnostic.contains(secret));
    }

    #[test]
    fn response_errors_are_protocol_safe() {
        let response = response_error("stale_invocation", "the invocation is not active");
        assert!(response.encode().is_ok());
    }

    #[test]
    fn primer_establishes_the_clock_without_inventing_a_latency() {
        let measurement = measure_first_frame(
            true,
            ActivationMetricStart::WaitingForPresentationClock,
            presentation(1, 12, 345),
        );

        assert_eq!(measurement.latency_ns, None);
        assert_eq!(measurement.status, "primer_clock_unavailable");
        assert_eq!(measurement.error, None);
    }

    #[test]
    fn first_frame_latency_uses_only_the_presentation_clock_domain() {
        let start = ClockTimestamp::from_presentation_parts(1, 12, 100).unwrap();
        let measurement = measure_first_frame(
            true,
            ActivationMetricStart::Sample(start),
            presentation(1, 12, 345),
        );

        assert_eq!(measurement.latency_ns, Some(245));
        assert_eq!(measurement.status, "valid");
        assert_eq!(measurement.error, None);
    }

    #[test]
    fn a_changed_presentation_clock_invalidates_the_metric() {
        let start = ClockTimestamp::from_presentation_parts(1, 12, 100).unwrap();
        let measurement = measure_first_frame(
            false,
            ActivationMetricStart::Sample(start),
            presentation(4, 12, 345),
        );

        assert_eq!(measurement.latency_ns, None);
        assert_eq!(measurement.status, "clock_changed");
        assert_eq!(measurement.error, None);
    }

    #[test]
    fn hide_latency_uses_the_presented_transparent_frame() {
        let start = ClockTimestamp::from_presentation_parts(1, 12, 100).unwrap();
        let measurement = measure_presentation_latency(Some(start), presentation(1, 12, 345));

        assert_eq!(measurement.latency_ns, Some(245));
        assert_eq!(measurement.status, "valid");
        assert_eq!(measurement.error, None);
    }

    #[test]
    fn hide_latency_requires_a_start_sample() {
        let measurement = measure_presentation_latency(None, presentation(1, 12, 345));

        assert_eq!(measurement.latency_ns, None);
        assert_eq!(measurement.status, "hide_clock_unavailable");
        assert_eq!(measurement.error, None);
    }

    #[test]
    fn hide_latency_rejects_a_changed_clock_domain() {
        let start = ClockTimestamp::from_presentation_parts(1, 12, 100).unwrap();
        let measurement = measure_presentation_latency(Some(start), presentation(4, 12, 345));

        assert_eq!(measurement.latency_ns, None);
        assert_eq!(measurement.status, "hide_latency_invalid");
        assert!(matches!(
            measurement.error,
            Some(MetricClockError::ClockMismatch {
                start_clock_id: 1,
                end_clock_id: 4
            })
        ));
    }

    #[test]
    fn overlay_hidden_sync_authorization_requires_the_exact_hiding_invocation() {
        let presented = OverlayHiddenCallbackData {
            invocation_id: 73,
            authorization: OverlayHiddenAuthorization::TargetPresented,
        };
        let cancelled = OverlayHiddenCallbackData {
            invocation_id: 73,
            authorization: OverlayHiddenAuthorization::Cancelled,
        };

        assert_eq!(
            overlay_hidden_callback_action(Some(73), SessionPhase::Hiding, presented),
            OverlayHiddenCallbackAction::CompletePresented
        );
        assert_eq!(
            overlay_hidden_callback_action(Some(73), SessionPhase::Hiding, cancelled),
            OverlayHiddenCallbackAction::CancelThenComplete
        );
        assert_eq!(
            overlay_hidden_callback_action(Some(72), SessionPhase::Hiding, presented),
            OverlayHiddenCallbackAction::Ignore
        );
        assert_eq!(
            overlay_hidden_callback_action(Some(73), SessionPhase::Tracking, presented),
            OverlayHiddenCallbackAction::Ignore
        );
        assert_eq!(
            overlay_hidden_callback_action(None, SessionPhase::Idle, cancelled),
            OverlayHiddenCallbackAction::Ignore
        );
    }

    #[test]
    fn only_presented_hidden_sync_can_authorize_a_pending_leaf_commit() {
        let config = runtime_config(configured_action("leaf-action", 26.0));
        let snapshot = config.snapshot("main").expect("configured main menu");
        let invocation_id = 74;

        let arm_commit = || {
            let mut session = start_tracking_session(&snapshot, invocation_id);
            assert!(
                session
                    .handle(SessionEvent::SelectionChanged {
                        invocation_id,
                        selection: Selection::Leaf {
                            item_id: "east".to_owned(),
                        },
                    })
                    .is_empty()
            );
            assert!(matches!(
                session
                    .handle(SessionEvent::Released { invocation_id })
                    .as_slice(),
                [SessionEffect::Hide { .. }]
            ));
            session
        };

        let mut presented_session = arm_commit();
        let presented = OverlayHiddenCallbackData {
            invocation_id,
            authorization: OverlayHiddenAuthorization::TargetPresented,
        };
        assert_eq!(
            overlay_hidden_callback_action(
                presented_session.invocation_id(),
                presented_session.phase(),
                presented,
            ),
            OverlayHiddenCallbackAction::CompletePresented
        );
        assert!(matches!(
            presented_session
                .handle(SessionEvent::OverlayHidden { invocation_id })
                .as_slice(),
            [SessionEffect::Execute {
                invocation_id: executed,
                leaf_id,
                ..
            }] if *executed == invocation_id && leaf_id == "east"
        ));

        let mut cancelled_session = arm_commit();
        let cancelled = OverlayHiddenCallbackData {
            invocation_id,
            authorization: OverlayHiddenAuthorization::Cancelled,
        };
        assert_eq!(
            overlay_hidden_callback_action(
                cancelled_session.invocation_id(),
                cancelled_session.phase(),
                cancelled,
            ),
            OverlayHiddenCallbackAction::CancelThenComplete
        );
        assert!(
            cancelled_session
                .handle(SessionEvent::Cancelled {
                    invocation_id,
                    reason: ExplicitCancellationReason::CompositorDisconnected,
                })
                .is_empty()
        );
        assert!(
            cancelled_session
                .handle(SessionEvent::OverlayHidden { invocation_id })
                .is_empty(),
            "a non-authorizing sync must revoke the leaf before completion"
        );
        assert_eq!(cancelled_session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn partial_control_frames_are_consumed_without_blocking() {
        let Ok((server, mut client)) = UnixStream::pair() else {
            // A small number of build sandboxes deny all AF_UNIX creation.
            return;
        };
        server
            .set_nonblocking(true)
            .expect("test server should become nonblocking");
        let server = ControlClient::new(server);

        if let Err(error) = client.write_all(b"sta") {
            if error.kind() == io::ErrorKind::PermissionDenied {
                return;
            }
            panic!("partial frame should write: {error}");
        }
        assert!(
            server
                .read_request()
                .expect("partial read should work")
                .is_none()
        );
        assert_eq!(server.payload.borrow().as_slice(), b"sta");

        client.write_all(b"tus\n").expect("frame tail should write");
        assert_eq!(
            server.read_request().expect("complete read should work"),
            Some(Ok(Request::Status))
        );
    }

    fn portal_token(generation: u128, ordinal: u64) -> PortalActivationToken {
        PortalActivationToken {
            generation,
            ordinal,
        }
    }

    #[test]
    fn click_confirmation_disables_held_marking_except_in_hover_mode() {
        let mut behavior = crate::config::MenuBehavior {
            click_required: true,
            ..Default::default()
        };
        let normal = navigation_for_menu(
            Point::new(500.0, 500.0),
            Point::new(1920.0, 1080.0),
            behavior,
            0.0,
            true,
        );
        assert!(!normal.gesture_enabled());
        behavior.hover = true;
        let hover = navigation_for_menu(
            Point::new(500.0, 500.0),
            Point::new(1920.0, 1080.0),
            behavior,
            0.0,
            false,
        );
        assert!(hover.gesture_enabled());
    }

    fn active_invocation(source: ActivationSource) -> ActiveInvocation {
        ActiveInvocation {
            invocation_id: 17,
            menu_id: "main".to_owned(),
            config_revision: 1,
            config_generation: GenerationId::new(1),
            stage: InvocationStage::Active,
            output_name: "DP-1".to_owned(),
            output_scale: 1.0,
            output_size: Point::new(1920.0, 1080.0),
            automatic_file_drag: None,
            file: None,
            navigation: Navigation::new(Point { x: 10.0, y: 20.0 }),
            ring_generation: 0,
            ring_ready: false,
            pending_position: None,
            pointer_position: Point::new(10.0, 20.0),
            behavior: crate::config::MenuBehavior::default(),
            activation_started_at: Instant::now(),
            activation_metric_started_at: ActivationMetricStart::WaitingForPresentationClock,
            overlay_show_outcome: None,
            hide_metric_started_at: None,
            source,
            sticky_tap_ms: 0,
            portal_release_state: PortalReleaseState::Held,
            cancellation_requested: false,
        }
    }

    #[test]
    fn prepared_menu_requires_exact_pending_invocation_and_generation() {
        let mut active = active_invocation(ActivationSource::Control);
        active.stage = InvocationStage::Preparing;
        assert!(prepared_menu_matches(
            &active,
            17,
            GenerationId::new(1),
            "main"
        ));
        assert!(!prepared_menu_matches(
            &active,
            18,
            GenerationId::new(1),
            "main"
        ));
        assert!(!prepared_menu_matches(
            &active,
            17,
            GenerationId::new(2),
            "main"
        ));
        active.stage = InvocationStage::Active;
        assert!(!prepared_menu_matches(
            &active,
            17,
            GenerationId::new(1),
            "main"
        ));
    }

    #[test]
    fn stale_ring_presentation_cannot_open_the_runtime_gate() {
        let mut active = active_invocation(ActivationSource::Control);
        active.ring_generation = 3;

        assert!(ring_presentation_matches(
            Some(&active),
            SessionPhase::Tracking,
            17,
            3,
        ));
        assert!(!ring_presentation_matches(
            Some(&active),
            SessionPhase::Tracking,
            16,
            3,
        ));
        assert!(!ring_presentation_matches(
            Some(&active),
            SessionPhase::Tracking,
            17,
            2,
        ));
        assert!(!ring_presentation_matches(
            Some(&active),
            SessionPhase::Hiding,
            17,
            3,
        ));

        active.ring_ready = true;
        assert!(!ring_presentation_matches(
            Some(&active),
            SessionPhase::Tracking,
            17,
            3,
        ));
    }

    #[test]
    fn portal_release_matches_only_the_exact_source_token() {
        let token = portal_token(9, 3);
        let active = active_invocation(ActivationSource::Portal {
            shortcut_id: "main".to_owned(),
            activation: token,
            timestamp_ms: 100,
        });

        assert_eq!(
            match_portal_invocation(Some(&active), "main", token, true),
            Some(17)
        );
        assert_eq!(
            match_portal_invocation(Some(&active), "other", token, true),
            None
        );
        assert_eq!(
            match_portal_invocation(Some(&active), "main", portal_token(8, 3), true),
            None
        );
        assert_eq!(
            match_portal_invocation(Some(&active), "main", portal_token(9, 4), true),
            None
        );
    }

    #[test]
    fn sticky_tap_uses_same_session_timestamps_and_is_opt_in() {
        let token = portal_token(9, 3);
        let mut active = active_invocation(ActivationSource::Portal {
            shortcut_id: "main".to_owned(),
            activation: token,
            timestamp_ms: 1_000,
        });
        assert!(!is_sticky_tap(&active, 1_001));

        active.sticky_tap_ms = 250;
        assert!(is_sticky_tap(&active, 1_000));
        assert!(is_sticky_tap(&active, 1_250));
        assert!(!is_sticky_tap(&active, 1_251));
        assert!(!is_sticky_tap(&active, 999));

        active.source = ActivationSource::Control;
        assert!(!is_sticky_tap(&active, 1_100));
    }

    #[test]
    fn portal_release_cannot_target_a_manual_invocation() {
        let active = active_invocation(ActivationSource::Control);
        assert_eq!(
            match_portal_invocation(Some(&active), "main", portal_token(1, 1), true),
            None
        );
    }

    #[test]
    fn shortcut_status_recovers_from_a_retrying_portal_worker() {
        let mut status = ShortcutStatus::Starting;
        status = transition_shortcut_status(status, ShortcutStatusEvent::Ready);
        assert_eq!(status, ShortcutStatus::Ready);

        status = transition_shortcut_status(status, ShortcutStatusEvent::Retrying);
        assert_eq!(status, ShortcutStatus::Reconnecting);
        assert_eq!(status.as_str(), "reconnecting");

        status = transition_shortcut_status(status, ShortcutStatusEvent::Ready);
        assert_eq!(status, ShortcutStatus::Ready);
    }

    #[test]
    fn portal_disconnect_targets_only_an_uncancelled_portal_invocation() {
        let token = portal_token(9, 3);
        let mut portal = active_invocation(ActivationSource::Portal {
            shortcut_id: "main".to_owned(),
            activation: token,
            timestamp_ms: 100,
        });
        assert_eq!(portal_invocation_to_cancel(Some(&portal)), Some(17));

        portal.cancellation_requested = true;
        assert_eq!(portal_invocation_to_cancel(Some(&portal)), None);

        let manual = active_invocation(ActivationSource::Control);
        assert_eq!(portal_invocation_to_cancel(Some(&manual)), None);
        assert_eq!(portal_invocation_to_cancel(None), None);
    }

    #[test]
    fn repeated_failure_events_preserve_denial_and_do_not_repeat_cancellation() {
        let mut status = ShortcutStatus::Ready;
        status = transition_shortcut_status(status, ShortcutStatusEvent::Unavailable);
        status = transition_shortcut_status(status, ShortcutStatusEvent::Retrying);
        status = transition_shortcut_status(status, ShortcutStatusEvent::Retrying);
        assert_eq!(status, ShortcutStatus::Reconnecting);

        status = transition_shortcut_status(status, ShortcutStatusEvent::Denied);
        status = transition_shortcut_status(status, ShortcutStatusEvent::Retrying);
        status = transition_shortcut_status(status, ShortcutStatusEvent::Unavailable);
        assert_eq!(status, ShortcutStatus::Denied);

        let token = portal_token(9, 3);
        let mut active = active_invocation(ActivationSource::Portal {
            shortcut_id: "main".to_owned(),
            activation: token,
            timestamp_ms: 100,
        });
        assert_eq!(portal_invocation_to_cancel(Some(&active)), Some(17));
        active.cancellation_requested = true;
        assert_eq!(portal_invocation_to_cancel(Some(&active)), None);
        assert_eq!(portal_invocation_to_cancel(Some(&active)), None);
    }

    #[test]
    fn release_from_a_previous_portal_generation_is_stale_after_reconnect() {
        let current_token = portal_token(10, 1);
        let active = active_invocation(ActivationSource::Portal {
            shortcut_id: "main".to_owned(),
            activation: current_token,
            timestamp_ms: 200,
        });

        assert_eq!(
            match_portal_invocation(Some(&active), "main", portal_token(9, 1), true),
            None
        );
        assert_eq!(
            match_portal_invocation(Some(&active), "main", current_token, true),
            Some(17)
        );
    }

    #[test]
    fn duplicate_portal_release_is_consumed_but_disconnect_can_still_cancel_hiding() {
        let token = portal_token(9, 3);
        let mut active = active_invocation(ActivationSource::Portal {
            shortcut_id: "main".to_owned(),
            activation: token,
            timestamp_ms: 100,
        });
        active.portal_release_state = PortalReleaseState::Released;

        assert_eq!(
            match_portal_invocation(Some(&active), "main", token, true),
            None
        );
        assert_eq!(
            match_portal_invocation(Some(&active), "main", token, false),
            Some(17)
        );

        active.portal_release_state = PortalReleaseState::Sticky;
        active.navigation.set_gesture_enabled(false);
        assert_eq!(
            match_portal_invocation(Some(&active), "main", token, true),
            None
        );
        assert_eq!(
            match_portal_invocation(Some(&active), "main", token, false),
            Some(17)
        );
    }

    #[test]
    fn cancelled_portal_invocation_rejects_later_release_and_cancel() {
        let token = portal_token(9, 3);
        let mut active = active_invocation(ActivationSource::Portal {
            shortcut_id: "main".to_owned(),
            activation: token,
            timestamp_ms: 100,
        });
        active.cancellation_requested = true;

        assert_eq!(
            match_portal_invocation(Some(&active), "main", token, true),
            None
        );
        assert_eq!(
            match_portal_invocation(Some(&active), "main", token, false),
            None
        );
    }
}
