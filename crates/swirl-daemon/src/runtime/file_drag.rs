use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use swirl_control::Response;
use swirl_core::geometry::Point;
use swirl_core::layout::ItemLayout;
use swirl_core::limits::MAX_CHILDREN_PER_RING;
use swirl_core::menu::{Menu, MenuItem};
use swirl_core::navigation::Navigation;
use swirl_core::session::{
    ExplicitCancellationReason, InvocationId, Selection, SessionEvent, SessionPhase,
};

use super::{
    ActivationSource, ActiveInvocation, Daemon, InvocationSnapshot, PointerMotionOutcome,
    response_error,
};
use crate::config::{MenuBehavior, MenuSnapshot, ValidatedConfig};
use crate::file_menus::{FILE_OFFER_TIMEOUT, FileMenu, FileMenus};
use crate::overlay::FileLabels;
use crate::wayland_io::FileDragEvent;

const POINTER_PROBE_TIMEOUT: Duration = Duration::from_secs(4);

pub(super) struct AutomaticFileDrag {
    config: Arc<ValidatedConfig>,
    opening_position: Point,
    deadline: Option<Instant>,
}

impl AutomaticFileDrag {
    pub(super) fn new(config: Arc<ValidatedConfig>, opening_position: Point) -> Self {
        Self {
            config,
            opening_position,
            deadline: Some(Instant::now() + POINTER_PROBE_TIMEOUT),
        }
    }
}

include!("../file_wheel.rs");

pub(super) struct FileInvocation {
    config: Arc<ValidatedConfig>,
    wheel: Arc<FileWheel>,
    requested_menu_id: Option<String>,
    history: Vec<(Arc<FileWheel>, Point)>,
    deadline: Option<Instant>,
    offered_paths: Option<Vec<PathBuf>>,
    opening_position: Point,
    moved: bool,
}

impl FileInvocation {
    pub(super) fn has_parent(&self) -> bool {
        !self.history.is_empty()
    }
    fn new(
        config: Arc<ValidatedConfig>,
        wheel: Arc<FileWheel>,
        drag_started: Option<Instant>,
        requested_menu_id: Option<&str>,
    ) -> Self {
        Self {
            config,
            wheel,
            requested_menu_id: requested_menu_id.map(str::to_owned),
            history: Vec::new(),
            deadline: drag_started.map(|start| start + FILE_OFFER_TIMEOUT),
            offered_paths: None,
            opening_position: Point::new(0.0, 0.0),
            moved: false,
        }
    }

    pub(super) fn paths(&self) -> &[PathBuf] {
        &self.wheel.paths
    }
}

impl ActiveInvocation {
    pub(super) fn fit_opening_menu(&mut self, snapshot: &InvocationSnapshot) {
        if let Some(file) = &mut self.file {
            file.opening_position = self.pointer_position;
            self.navigation = self.file_navigation(snapshot, self.pointer_position);
        } else {
            self.navigation.fit_menu(snapshot.menu());
        }
    }

    fn file_navigation(&self, snapshot: &InvocationSnapshot, origin: Point) -> Navigation {
        let mut navigation = Navigation::new(origin);
        navigation.set_rotation(snapshot.menu.interaction.geometry.rotation_radians);
        navigation.fit_menu(snapshot.menu());
        navigation.set_bounds(self.output_size.x, self.output_size.y);
        if self.source == ActivationSource::FileDrag {
            let radius =
                swirl_core::navigation::marking_ring_radius(snapshot.menu().items.len(), false);
            let center = navigation.origin();
            if (center.x - origin.x).hypot(center.y - origin.y) >= radius * 0.5 {
                navigation.require_neutral_entry();
            }
        }
        navigation.set_gesture_enabled(
            self.source == ActivationSource::FileDrag
                && self
                    .file
                    .as_ref()
                    .is_some_and(|file| !file.paths().is_empty()),
        );
        navigation
    }

    pub(super) fn file_labels(&self) -> FileLabels {
        self.file.as_ref().map_or(FileLabels::None, |file| {
            file.wheel
                .selection_label
                .clone()
                .map_or(FileLabels::Chooser, FileLabels::Action)
        })
    }

    pub(super) fn awaiting_drag_files(&self) -> bool {
        self.file
            .as_ref()
            .is_some_and(|file| file.wheel.paths.is_empty() && file.wheel.choices.is_empty())
    }
}

impl Daemon {
    pub(super) fn show_default(&mut self) -> Response {
        let menu_id = self.config.value.default_menu_id().to_owned();
        if let super::Host::X11(host) = &self.overlay
            && self.config.value.has_file_menus()
            && host.drag_active()
        {
            return self.show_file_drag();
        }
        // A fresh install has only the starter menu. Do not wait for a drag
        // offer when no file rule could possibly select a different wheel.
        if !self.config.value.has_file_menus()
            || !self.file_drag_target.is_available()
            || !self.overlay.supports_input_probe()
        {
            return self.show_menu(&menu_id, ActivationSource::Control);
        }
        let response = self.show_menu(&menu_id, ActivationSource::Automatic);
        if matches!(&response, Response::Error { code, .. }
            if matches!(code.as_str(), "conditions_not_met" | "unknown_menu"))
        {
            return self.show_file_drop_target(None);
        }
        response
    }

    pub(super) fn show_named(&mut self, menu_id: &str) -> Response {
        if !self.config.value.has_file_menu(menu_id) {
            return self.show_menu(menu_id, ActivationSource::Control);
        }
        self.show_file_drop_target(Some(menu_id))
    }

    pub(super) fn accepts_file_drag(&self, id: InvocationId) -> bool {
        self.active.as_ref().is_some_and(|active| {
            active.invocation_id == id
                && (active.source == ActivationSource::FileDrag
                    || active.automatic_file_drag.is_some())
        })
    }

    pub(super) fn awaiting_ordinary_pointer(&self, id: InvocationId) -> bool {
        self.active.as_ref().is_some_and(|active| {
            active.invocation_id == id && active.automatic_file_drag.is_some()
        }) && !self.overlay.has_pointer_focus()
    }

    pub(crate) fn on_ordinary_pointer(&mut self, id: InvocationId) {
        if !self.overlay.has_input_probe(id) || !self.overlay.has_pointer_focus() {
            return;
        }
        let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.invocation_id == id)
        else {
            return;
        };
        let Some(drag) = &mut active.automatic_file_drag else {
            return;
        };
        drag.deadline = None;
        if let Err(error) = self.overlay.reveal_input_probe(id) {
            eprintln!("event=overlay_failed invocation_id={id} error={error:?}");
            self.cancel_session(id, ExplicitCancellationReason::CompositorDisconnected);
        }
    }

    pub(super) fn is_file_drag(&self, invocation_id: InvocationId) -> bool {
        self.active.as_ref().is_some_and(|active| {
            active.invocation_id == invocation_id && active.source == ActivationSource::FileDrag
        })
    }

    pub(super) fn show_file_drag(&mut self) -> Response {
        self.show_file_drop_target(None)
    }

    fn show_file_drop_target(&mut self, requested_menu_id: Option<&str>) -> Response {
        if !matches!(self.overlay, super::Host::X11(_)) && !self.file_drag_target.is_available() {
            return response_error(
                "drag_unavailable",
                "Wayland file drag and drop is unavailable",
            );
        }
        if !self.config.value.has_file_menus() {
            return response_error("no_file_menus", "no menus have a file selection rule");
        }
        let wheel = FileWheel::waiting(&self.config.value);
        self.show_file_wheel(wheel, ActivationSource::FileDrag, requested_menu_id)
    }

    pub(super) fn show_file_paths(&mut self, paths: &[PathBuf]) -> Response {
        let Some(menus) = self.config.value.file_menus(paths) else {
            return response_error("no_matching_files", "no menu matches the supplied files");
        };
        let wheel = FileWheel::for_selection(menus, &self.config.value);
        self.show_file_wheel(wheel, ActivationSource::FilePaths, None)
    }

    fn show_file_wheel(
        &mut self,
        wheel: Arc<FileWheel>,
        source: ActivationSource,
        requested_menu_id: Option<&str>,
    ) -> Response {
        let snapshot = Arc::new(InvocationSnapshot {
            selection_only: false,
            menu: Arc::clone(&wheel.menu),
            icons: Arc::clone(&self.config.icons),
            generation: self.config.generation,
        });
        let file = FileInvocation::new(
            Arc::clone(&self.config.value),
            wheel,
            (source == ActivationSource::FileDrag).then(Instant::now),
            requested_menu_id,
        );
        let id = snapshot.menu.menu.id.clone();
        self.show_menu_with_context(&id, source, Some(snapshot), Some(file))
    }

    pub(super) fn file_drag_timeout(&self) -> Option<Duration> {
        let active = self.active.as_ref()?;
        active
            .file
            .as_ref()
            .and_then(|file| file.deadline)
            .or_else(|| {
                active
                    .automatic_file_drag
                    .as_ref()
                    .and_then(|drag| drag.deadline)
            })
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    pub(super) fn expire_pending_file_drag(&mut self) {
        if self.file_drag_timeout() == Some(Duration::ZERO)
            && let Some(active) = self.active.as_mut()
        {
            if let Some(file) = &mut active.file {
                file.deadline = None;
            }
            if let Some(drag) = &mut active.automatic_file_drag {
                drag.deadline = None;
            }
            let id = active.invocation_id;
            eprintln!("event=file_drag invocation_id={id} state=offer_timeout");
            self.cancel_session(id, ExplicitCancellationReason::ShortcutBackend);
        }
    }

    pub(crate) fn on_file_drag_event(&mut self, event: FileDragEvent) {
        match event {
            FileDragEvent::Enter { invocation_id }
                if self.accepts_file_drag(invocation_id)
                    && self.session.phase() != SessionPhase::Hiding =>
            {
                self.begin_automatic_file_drag(invocation_id);
                eprintln!("event=file_drag invocation_id={invocation_id} state=entered");
            }
            FileDragEvent::Files {
                invocation_id,
                paths,
            } if self.is_file_drag(invocation_id)
                && self.session.phase() != SessionPhase::Hiding =>
            {
                self.receive_drag_files(invocation_id, paths);
            }
            FileDragEvent::Motion {
                invocation_id,
                position,
            } if self.is_file_drag(invocation_id) => {
                if let Some(file) = self.active.as_mut().and_then(|active| active.file.as_mut()) {
                    file.moved = true;
                }
                self.pointer_motion(invocation_id, position);
            }
            FileDragEvent::Drop {
                invocation_id,
                position,
            } if self.is_file_drag(invocation_id) => {
                if self.confirm_center(invocation_id, position).is_some() {
                    return;
                }
                if !self.primary_click_is_in_center(invocation_id, position)
                    && self.pointer_motion(invocation_id, position) == PointerMotionOutcome::Leaf
                {
                    let accepted = matches!(
                        self.confirm_selection(Some(invocation_id)),
                        Response::Ok { .. }
                    );
                    eprintln!(
                        "event=file_drag invocation_id={invocation_id} state=drop accepted={accepted}"
                    );
                    return;
                }
                self.cancel_session(
                    invocation_id,
                    ExplicitCancellationReason::NeutralPrimaryButton,
                );
            }
            FileDragEvent::Leave { invocation_id }
                if self.accepts_file_drag(invocation_id)
                    && self.session.phase() != SessionPhase::Hiding =>
            {
                self.cancel_session(invocation_id, ExplicitCancellationReason::PointerFocusLost);
            }
            _ => {}
        }
    }

    fn begin_automatic_file_drag(&mut self, invocation_id: InvocationId) {
        let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.invocation_id == invocation_id)
        else {
            return;
        };
        let Some(drag) = active.automatic_file_drag.take() else {
            return;
        };
        let wheel = FileWheel::waiting(&drag.config);
        let mut file =
            FileInvocation::new(drag.config, wheel, Some(active.activation_started_at), None);
        file.opening_position = drag.opening_position;
        active.file = Some(file);
        active.source = ActivationSource::FileDrag;
        active.behavior = MenuBehavior::default();
        active.pending_position = None;
        active.ring_ready = false;
        self.overlay.clear_pointer();
        let effects = self.session.handle(SessionEvent::SelectionChanged {
            invocation_id,
            selection: Selection::Neutral,
        });
        let _ = self.apply_effects(effects);
    }

    fn receive_drag_files(&mut self, id: InvocationId, paths: Vec<PathBuf>) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let Some(file) = active.file.as_mut() else {
            return;
        };
        // Events are dispatched before the timer. Reject late data even on that same turn.
        if file
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.expire_pending_file_drag();
            return;
        }
        if file.deadline.take().is_none() {
            if file
                .offered_paths
                .as_ref()
                .is_some_and(|offered| offered != &paths)
            {
                eprintln!("event=file_drag invocation_id={id} state=offer_changed");
                self.cancel_session(id, ExplicitCancellationReason::PointerFocusLost);
            }
            return;
        }
        eprintln!(
            "event=file_drag invocation_id={id} state=files_received count={} moved={}",
            paths.len(),
            file.moved
        );
        let menus = match file.requested_menu_id.as_deref() {
            Some(menu_id) => file
                .config
                .file_menu(menu_id, &paths)
                .map(FileMenus::Direct),
            None => file.config.file_menus(&paths),
        };
        let Some(menus) = menus else {
            if let Some(menu_id) = &file.requested_menu_id {
                eprintln!(
                    "event=file_drag invocation_id={id} state=rule_mismatch menu={menu_id:?}"
                );
            }
            self.cancel_session(id, ExplicitCancellationReason::ShortcutBackend);
            return;
        };
        file.offered_paths = Some(paths);
        let wheel = FileWheel::for_selection(menus, &file.config);
        let origin = file.opening_position;
        let pending = file.moved.then_some(active.pointer_position);
        self.replace_file_wheel(id, wheel, origin, pending);
    }

    pub(super) fn enter_file_choice(&mut self, id: InvocationId, position: Point) -> bool {
        let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.invocation_id == id)
        else {
            return false;
        };
        let Some(file) = active.file.as_mut() else {
            return false;
        };
        let Some(wheel) = active
            .navigation
            .selected_index()
            .and_then(|index| file.wheel.choices.get(index))
            .cloned()
        else {
            return false;
        };
        file.history
            .push((Arc::clone(&file.wheel), active.navigation.origin()));
        self.replace_file_wheel(id, wheel, position, None);
        true
    }

    pub(super) fn back_to_file_chooser(&mut self, id: InvocationId) -> bool {
        let Some((wheel, origin)) = self
            .active
            .as_mut()
            .filter(|active| active.invocation_id == id && active.navigation.path().is_empty())
            .and_then(|active| active.file.as_mut())
            .and_then(|file| file.history.pop())
        else {
            return false;
        };
        self.replace_file_wheel(id, wheel, origin, None);
        true
    }

    fn replace_file_wheel(
        &mut self,
        id: InvocationId,
        wheel: Arc<FileWheel>,
        position: Point,
        pending: Option<Point>,
    ) {
        let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.invocation_id == id)
        else {
            return;
        };
        let Some(snapshot) = self.session.config_snapshot() else {
            return;
        };
        let snapshot = Arc::new(InvocationSnapshot {
            menu: Arc::clone(&wheel.menu),
            ..(**snapshot).clone()
        });
        if !self.session.replace_snapshot(id, Arc::clone(&snapshot)) {
            return;
        }
        active.file.as_mut().expect("file invocation").wheel = wheel;
        active.menu_id.clone_from(&snapshot.menu.menu.id);
        active.navigation = active.file_navigation(&snapshot, position);
        active.ring_generation += 1;
        active.ring_ready = false;
        active.pending_position = pending;
        let center = active.navigation.origin();
        let generation = active.ring_generation;
        self.overlay.clear_pointer();
        if let Err(error) = self.overlay.replace_file_ring(
            id,
            generation,
            snapshot.menu.clone(),
            center,
            active.file_labels(),
        ) {
            eprintln!("event=overlay_failed invocation_id={id} stage=file_ring error={error:?}");
            self.cancel_session(id, ExplicitCancellationReason::CompositorDisconnected);
            return;
        }
        self.overlay.flush();
        eprintln!(
            "event=file_wheel invocation_id={id} menu={:?} generation={generation} x={} y={}",
            active.menu_id, center.x, center.y
        );
    }
}
