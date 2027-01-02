//! Per-session Win32 host. A selection is dispatched only after a confirmed hide.
use crate::global_shortcuts::{self, Target};
use ovenling_hotkeys::{Activation, Shortcut};
pub(crate) mod events;
mod interaction;

use self::interaction::Decision;
use crate::{
    action_runner::{ActionContext, ActionRunner},
    config::{self, MenuBehavior, MenuSnapshot, ValidatedConfig},
    dmenu,
    file_menus::{FILE_OFFER_TIMEOUT, FileMenu, FileMenus},
    gamepad,
    hyprland::{
        CursorPosition, LogicalSize, Monitor, OutputTransform, PhysicalSize, PointerSnapshot,
    },
    icon_catalog::IconCatalog,
    overlay::{FileLabels, Presentation},
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use swirl_control::{Request, Response};
use swirl_core::{
    geometry::Point,
    layout::ItemLayout,
    limits::MAX_CHILDREN_PER_RING,
    menu::{Menu, MenuItem},
    navigation::Navigation,
    session::{ExplicitCancellationReason, Selection, Session, SessionEffect, SessionEvent},
};
use swirl_windows::{
    actions::Foreground,
    drop_target::{self, DropTarget},
    window::{self, Display, Input, Window},
};

include!("../file_wheel.rs");
include!("../navigation_start.rs");

struct Library {
    config: Arc<ValidatedConfig>,
    icons: Arc<IconCatalog>,
    bindings: Vec<Shortcut<Target>>,
}
fn read_library(path: &Path) -> Result<(ValidatedConfig, Vec<Shortcut<Target>>), String> {
    let config = crate::script::load(path).map_err(|e| e.to_string())?;
    let bindings = global_shortcuts::load(path.parent().ok_or("No menu directory")?, &config)?;
    Ok((config, bindings))
}

/// Validate the same files used at startup without registering hotkeys or loading icons.
pub(crate) fn check_library(path: &Path) -> Result<(), String> {
    read_library(path).map(drop)
}

impl Library {
    fn load(path: &Path) -> Result<Self, String> {
        let (config, bindings) = read_library(path)?;
        let config = Arc::new(config);
        let icons = Arc::new(IconCatalog::prepare(&config));
        Ok(Self {
            config,
            icons,
            bindings,
        })
    }
}

fn error(code: &str, message: &str) -> Response {
    Response::Error {
        code: code.into(),
        message: message.into(),
    }
}

fn pointer(display: &Display) -> PointerSnapshot {
    let scale = display.scale;
    let local = Point::new(
        f64::from(display.pointer.0) / scale,
        f64::from(display.pointer.1) / scale,
    );
    let position = CursorPosition {
        x: f64::from(display.x) / scale,
        y: f64::from(display.y) / scale,
    };
    PointerSnapshot {
        global: Point::new(local.x + position.x, local.y + position.y),
        local,
        monitor: Monitor {
            id: 0,
            name: display.name.clone(),
            position,
            physical_size: PhysicalSize {
                width: display.width.unsigned_abs(),
                height: display.height.unsigned_abs(),
            },
            logical_size: LogicalSize {
                width: f64::from(display.width) / scale,
                height: f64::from(display.height) / scale,
            },
            transform: OutputTransform::Normal,
            scale,
            focused: true,
            disabled: false,
        },
    }
}

struct Drag {
    target: DropTarget,
    requested: Option<String>,
    files: Option<Vec<PathBuf>>,
}

struct Active {
    id: u64,
    display: Display,
    target: Option<Foreground>,
    library: Arc<Library>,
    menu: Arc<MenuSnapshot>,
    nav: Navigation,
    pointer: Option<Point>,
    started: Instant,
    hold_key: Option<u32>,
    wheel: Option<Arc<FileWheel>>,
    previous: Vec<(Arc<FileWheel>, Navigation)>,
    drag: Option<Drag>,
    pressed: bool,
    dirty: bool,
    generation: u64,
    presented_generation: Option<u64>,
    session: Session<MenuSnapshot>,
}

struct Daemon {
    // Revoke OLE before destroying its HWND.
    active: Option<Active>,
    temporary: Option<dmenu::Pending>,
    window: Window,
    painter: Presentation,
    library: Arc<Library>,
    runner: ActionRunner,
    controller: gamepad::State,
    serial: u64,
    revision: u64,
    shortcuts: ovenling_hotkeys::Session<Target>,
    rejected: bool,
    stopping: bool,
}

fn route(
    config: &ValidatedConfig,
    desired: Option<&str>,
    paths: &[PathBuf],
) -> Option<Arc<FileWheel>> {
    let menus = if let Some(id) = desired {
        FileMenus::Direct(config.file_menu(id, paths)?)
    } else {
        config.file_menus(paths)?
    };
    Some(FileWheel::for_selection(menus, config))
}

impl Daemon {
    fn new(library: Library) -> Result<Self, String> {
        let window = Window::new()?;
        let mut shortcuts = ovenling_hotkeys::Session::default();
        let wake = window.wake();
        if let Err(error) = shortcuts.set("ing.ovenl.swirl", library.bindings.clone(), move || {
            wake.notify();
        }) {
            eprintln!("Swirl shortcuts unavailable: {error}");
        }
        Ok(Self {
            active: None,
            temporary: None,
            window,
            painter: Presentation::new()?,
            library: Arc::new(library),
            runner: ActionRunner::new(),
            controller: gamepad::State::default(),
            serial: 0,
            revision: 1,
            shortcuts,
            rejected: false,
            stopping: false,
        })
    }

    fn control(&mut self, req: &Request) -> Response {
        match req {
            Request::Status => {
                let (phase, id, menu) = self.active.as_ref().map_or_else(
                    || ("idle", "none".to_owned(), "none"),
                    |a| {
                        (
                            if a.awaiting_files() {
                                "opening"
                            } else {
                                "tracking"
                            },
                            a.id.to_string(),
                            a.menu.menu.id.as_str(),
                        )
                    },
                );
                Response::Status {
                    text: format!(
                        "phase={phase} invocation={id} menu={menu} backend=win32 config={} revision={} shortcuts={}/{} running={}",
                        if self.rejected { "rejected" } else { "loaded" },
                        self.revision,
                        self.shortcuts.count(),
                        self.library.bindings.len(),
                        self.runner.running_count()
                    ),
                }
            }
            Request::Quit => {
                self.finish(false);
                self.stopping = true;
                Response::Ok {
                    text: "quitting".into(),
                }
            }
            Request::Release { id } => self.end(Some(*id), true),
            Request::ReleaseCurrent => self.end(None, true),
            Request::Cancel { id } => self.end(*id, false),
            request => self.open(request, None, Arc::clone(&self.library)),
        }
    }

    fn end(&mut self, id: Option<u64>, release: bool) -> Response {
        if let Some(a) = &mut self.active {
            if id.is_some_and(|id| id != a.id) {
                return error("stale", "Invocation has changed");
            }
            if release && a.drag.is_some() {
                return error("drag", "Drop files to confirm");
            }
            if release && a.menu.behavior.click_required && !a.menu.behavior.release_to_activate {
                a.hold_key = None;
                a.nav.set_gesture_enabled(false);
                return Response::Ok {
                    text: format!("awaiting click {}", a.id),
                };
            }
            let decision = if release {
                a.release_target()
            } else {
                Decision::Cancel
            };
            self.apply(decision);
        } else if id.is_some() {
            return error("stale", "No matching invocation");
        }
        Response::Ok {
            text: if release { "released" } else { "cancelled" }.into(),
        }
    }

    fn open(&mut self, req: &Request, hold_key: Option<u32>, library: Arc<Library>) -> Response {
        self.reap();
        if self.active.is_some() || self.runner.input_running() {
            return error("busy", "A menu or input action is already active");
        }
        match self.prepare(req, hold_key, library) {
            Ok(active) => {
                let id = active.id;
                let drag = active.drag.is_some();
                self.active = Some(active);
                self.painter.begin();
                if let Err(e) = self.paint() {
                    eprintln!("Swirl presentation: {e}");
                    self.finish(false);
                    return error("display", "Could not draw menu");
                }
                if !self.window.show(drag) {
                    self.finish(false);
                    return error("focus", "Windows did not grant the wheel keyboard focus");
                }
                if let Some(a) = &mut self.active {
                    if drag {
                        // The OLE target can only receive offers once it is mapped.
                        a.started = Instant::now();
                    } else {
                        a.session
                            .handle(SessionEvent::FirstFramePresented { invocation_id: id });
                    }
                }
                Response::Shown { id }
            }
            Err(message) => error("unavailable", &message),
        }
    }

    #[allow(clippy::too_many_lines)]
    fn prepare(
        &mut self,
        req: &Request,
        hold_key: Option<u32>,
        library: Arc<Library>,
    ) -> Result<Active, String> {
        let display = window::display()?;
        let target = Foreground::capture();
        let pointer = pointer(&display);
        let config = &library.config;
        let requested = if let Request::Show { menu_id } = req {
            Some(menu_id.as_str())
        } else {
            None
        };
        let dragging = matches!(req, Request::Drag)
            || requested.is_some_and(|id| config.has_file_menu(id))
            || matches!(req, Request::ShowDefault)
                && config.has_file_menus()
                && window::key_down(1);
        let mut drag = None;
        let (menu, wheel) = if dragging {
            if !config.has_file_menus() {
                return Err("No file menus configured".into());
            }
            let name = requested.map(str::to_owned);
            let rules = Arc::clone(config);
            let target = drop_target::register(self.window.hwnd(), move |paths| {
                swirl_control::file_uris::encode_uri_list(paths).is_some()
                    && route(&rules, name.as_deref(), paths).is_some()
            })?;
            drag = Some(Drag {
                target,
                requested: requested.map(str::to_owned),
                files: None,
            });
            let wheel = FileWheel::waiting(config);
            (Arc::clone(&wheel.menu), Some(wheel))
        } else if let Request::Files { paths } = req {
            let wheel = route(config, None, paths).ok_or("No matching file menu")?;
            (Arc::clone(&wheel.menu), Some(wheel))
        } else {
            let id = requested.unwrap_or_else(|| config.default_menu_id());
            let foreground = if config.condition_needs_window(id) {
                target.map(crate::desktop::active_window)
            } else {
                None
            };
            let matched = config
                .resolve_menu(id, foreground.as_ref(), &pointer)
                .ok_or("No matching menu")?;
            (config.menu(matched).ok_or("Menu unavailable")?, None)
        };
        let output = pointer.monitor.logical_size;
        let mut nav = navigation_for_menu(
            pointer.local,
            Point::new(output.width, output.height),
            menu.behavior,
            menu.interaction.geometry.rotation_radians,
            hold_key.is_some() && !dragging,
        );
        nav.fit_menu(&menu.menu);
        self.serial = self.serial.checked_add(1).ok_or("Invocation limit")?;
        let id = self.serial;
        let mut session = Session::new();
        session.handle(SessionEvent::Pressed {
            invocation_id: id,
            config_snapshot: Arc::clone(&menu),
        });
        Ok(Active {
            id,
            display,
            target,
            library,
            menu,
            nav,
            pointer: Some(pointer.local),
            started: Instant::now(),
            hold_key: hold_key.filter(|_| !dragging),
            wheel,
            previous: vec![],
            drag,
            pressed: false,
            dirty: true,
            generation: 0,
            presented_generation: None,
            session,
        })
    }

    fn paint(&mut self) -> Result<(), String> {
        if let Some(a) = &mut self.active {
            if a.awaiting_files() {
                // Clear the previous frame but leave the window hit-testable for OLE.
                a.dirty = false;
                if self.window.present_gpu(
                    &a.display,
                    a.display.pixels_per_point(),
                    &mut [],
                    &egui::TexturesDelta::default(),
                ) {
                    return Ok(());
                }
                return self.window.paint(&a.display, |_| Ok(()));
            }
            let labels = a.wheel.as_ref().map_or(FileLabels::None, |w| {
                w.selection_label
                    .clone()
                    .map_or(FileLabels::Chooser, FileLabels::Action)
            });
            self.painter.paint(
                &mut self.window,
                &a.display,
                &a.menu,
                &a.library.icons,
                &a.nav,
                &labels,
                a.pointer,
            )?;
            a.dirty = false;
            a.presented_generation = Some(a.generation);
            if a.drag.is_some() && a.session.phase() == swirl_core::session::SessionPhase::Opening {
                a.session.handle(SessionEvent::FirstFramePresented {
                    invocation_id: a.id,
                });
            }
        }
        Ok(())
    }

    fn finish(&mut self, execute: bool) {
        self.finish_target(execute, false);
    }

    fn finish_target(&mut self, execute: bool, center: bool) {
        let Some(mut a) = self.active.take() else {
            return;
        };
        let id = a.id;
        let selected = if center {
            a.menu
                .menu
                .center_at(a.nav.path())
                .filter(|_| a.presented_generation == Some(a.generation))
        } else {
            a.nav.selected_item(&a.menu.menu)
        };
        let selection = selected
            .filter(|item| item.is_leaf())
            .map_or(Selection::Neutral, |item| Selection::Leaf {
                item_id: item.id().to_owned(),
            });
        a.session.handle(SessionEvent::SelectionChanged {
            invocation_id: id,
            selection,
        });
        a.session.handle(if execute {
            SessionEvent::Released { invocation_id: id }
        } else {
            SessionEvent::Cancelled {
                invocation_id: id,
                reason: ExplicitCancellationReason::ShortcutBackend,
            }
        });
        drop(a.drag.take());
        let hidden = self.window.hide();
        if let Some(target) = a.target {
            target.restore();
        }
        let effects = a
            .session
            .handle(SessionEvent::OverlayHidden { invocation_id: id });
        let leaf = effects.into_iter().find_map(|effect| match effect {
            SessionEffect::Execute { leaf_id, .. } if hidden.is_ok() => Some(leaf_id),
            _ => None,
        });
        if let Some(pending) = self.temporary.take() {
            if pending.invocation_id == id {
                let _ = pending.reply.send(Response::Ok {
                    text: leaf.unwrap_or_else(|| "-1".into()),
                });
            }
        } else if let Some(item) = selected
            && leaf.as_deref() == Some(item.id())
            && let Some(action) = item.action()
        {
            let paths = a
                .wheel
                .as_ref()
                .map_or(&[][..], |wheel| wheel.paths.as_slice());
            if let Err(report) = self.runner.spawn_for_window(
                ActionContext::new(id, item.id()),
                action,
                paths,
                a.target,
            ) {
                eprintln!("Swirl action failed: {report:?}");
            }
        }
    }

    fn apply(&mut self, decision: Decision) {
        match decision {
            Decision::Continue => {}
            Decision::Cancel => self.finish(false),
            Decision::Choose => self.finish(true),
            Decision::Center => self.finish_target(true, true),
        }
    }

    fn process_input(&mut self, event: Input) {
        match event {
            Input::Quit => {
                self.finish(false);
                self.stopping = true;
            }
            other => {
                if let Some(active) = &mut self.active {
                    let decision = active.input(other);
                    self.apply(decision);
                }
            }
        }
    }

    fn process_shortcuts(&mut self) {
        while let Some(event) = self.shortcuts.poll() {
            match event {
                Activation::Pressed(id, target) => {
                    if self.active.is_some() {
                        self.finish(false);
                        continue;
                    }
                    let req = if target.drag {
                        Request::Drag
                    } else {
                        target
                            .menu
                            .map_or(Request::ShowDefault, |menu_id| Request::Show { menu_id })
                    };
                    self.open(&req, target.hold.then_some(id), Arc::clone(&self.library));
                }
                Activation::Released(id, _) => {
                    if let Some(active) = &mut self.active
                        && active.hold_key == Some(id)
                    {
                        let decision = active.release_shortcut();
                        self.apply(decision);
                    }
                }
                Activation::Disconnected(e) | Activation::Revoked(_, e) => {
                    self.cancel_unregistered_hold();
                    eprintln!("Swirl shortcut unavailable: {e}");
                }
            }
        }
    }

    fn cancel_unregistered_hold(&mut self) {
        if self
            .active
            .as_ref()
            .and_then(|a| a.hold_key)
            .is_some_and(|id| !self.shortcuts.contains(id))
        {
            self.finish(false);
        }
    }

    fn process_gamepad(&mut self, event: gamepad::Event) {
        use gamepad::{Command as Button, Input as Pad};
        if let Pad::Disconnected = event.input {
            if let Some(id) = self.controller.disconnect(event.device) {
                self.end(Some(id), false);
            }
            return;
        }
        if let Some(active) = &self.active {
            self.controller.enter_ring(active.id, active.generation);
        }
        let direction = if let Pad::Axis(axis, value) = event.input {
            self.controller.axis(event.device, axis, value)
        } else {
            None
        };
        let key = if let Pad::Button(button) = event.input {
            gamepad::button_command(button)
        } else {
            None
        };
        if matches!(key, Some(Button::Open)) && self.active.is_none() {
            if let Response::Shown { id } = self.control(&Request::ShowDefault) {
                self.controller.enter_ring(id, 0);
                self.controller.claim(id, event.device);
            }
            return;
        }
        let Some(a) = &mut self.active else {
            return;
        };
        if a.drag.is_some() {
            return;
        }
        let decision = match event.input {
            Pad::Axis(_, _) => {
                let Some(angle) = direction else {
                    return;
                };
                if !self.controller.claim(a.id, event.device) {
                    return;
                }
                let menu = &a.menu.menu;
                let Some(items) = a.nav.current_ring(menu) else {
                    return;
                };
                let angles = menu.layout.angles(
                    items,
                    a.nav.origin(),
                    a.nav.parents().last().copied(),
                    a.menu.interaction.geometry.rotation_radians,
                );
                if let Some(index) = gamepad::nearest_index(&angles, angle, a.nav.selected_index())
                {
                    a.select(index);
                }
                Decision::Continue
            }
            Pad::Button(_) if key.is_some() && self.controller.claim(a.id, event.device) => {
                match key {
                    Some(Button::Cancel | Button::Open) => Decision::Cancel,
                    Some(Button::Confirm) => a.confirm(None),
                    Some(Button::Back) => a.back(),
                    Some(Button::Next) => a.cycle(true),
                    Some(Button::Previous) => a.cycle(false),
                    None => Decision::Continue,
                }
            }
            _ => Decision::Continue,
        };
        self.apply(decision);
    }

    fn temporary(&mut self, message: dmenu::Message) {
        match message {
            dmenu::Message::Open {
                token,
                config,
                icons,
                reply,
            } => {
                let temporary = Library {
                    config,
                    icons,
                    bindings: vec![],
                };
                match self.open(&Request::ShowDefault, None, Arc::new(temporary)) {
                    Response::Shown { id } => {
                        self.temporary = Some(dmenu::Pending {
                            invocation_id: id,
                            token,
                            reply,
                        });
                    }
                    rejection => {
                        let _ = reply.send(rejection);
                    }
                }
            }
            dmenu::Message::Disconnected(token) => {
                if self
                    .temporary
                    .as_ref()
                    .is_some_and(|pending| pending.token == token)
                {
                    self.finish(false);
                }
            }
        }
    }

    fn reload(&mut self, update: Result<Library, String>) {
        match update {
            Ok(library) => {
                let wake = self.window.wake();
                if let Err(error) =
                    self.shortcuts
                        .set("ing.ovenl.swirl", library.bindings.clone(), move || {
                            wake.notify();
                        })
                {
                    self.rejected = true;
                    eprintln!("Swirl kept the last working shortcuts: {error}");
                    return;
                }
                self.cancel_unregistered_hold();
                self.library = Arc::new(library);
                self.revision += 1;
                self.rejected = false;
            }
            Err(e) => {
                self.rejected = true;
                eprintln!("Swirl kept the last valid configuration: {e}");
            }
        }
    }

    fn tick(&mut self) {
        if let Some(a) = &mut self.active {
            let decision = a.tick();
            self.apply(decision);
        }
        if self
            .active
            .as_ref()
            .is_some_and(|a| !a.awaiting_files() && (a.dirty || self.painter.animating()))
            && let Err(error) = self.paint()
        {
            eprintln!("Swirl render failed: {error}");
            self.finish(false);
        }
        self.reap();
    }

    fn reap(&mut self) {
        if !self.runner.has_running() {
            return;
        }
        let batch = self.runner.reap_finished();
        for report in batch.completed {
            if report.outcome != crate::action_runner::ActionOutcome::Success {
                eprintln!(
                    "Swirl action {} failed: {:?}",
                    report.ticket.get(),
                    report.outcome
                );
            }
        }
        for error in batch.errors {
            eprintln!("Swirl action {}: {:?}", error.ticket.get(), error.kind);
        }
    }

    fn wait_interval(&self) -> Option<Duration> {
        if let Some(a) = &self.active {
            if a.awaiting_files() {
                return Some(FILE_OFFER_TIMEOUT.saturating_sub(a.started.elapsed()));
            }
            if self.painter.animating() && self.window.display_paced() {
                return Some(Duration::ZERO);
            }
            if self.painter.animating() || a.nav.pause().is_some() || a.drag.is_some() {
                return Some(Duration::from_millis(12));
            }
        }
        self.runner
            .has_running()
            .then(|| Duration::from_millis(200))
    }
}

/// Run one user's Swirl session on the desktop input thread.
///
/// # Errors
/// Startup fails if the library, window class or per-session sockets are unavailable.
pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    config::seed_windows_library()?;
    let path = config::config_path()?;
    let mut daemon = Daemon::new(Library::load(&path)?)?;
    let events = events::Events::start(daemon.window.wake(), path)?;
    let _tray = crate::entry::tray();
    while !daemon.stopping {
        let input = daemon.window.events(daemon.wait_interval());
        if let Ok(failure) = events.failures.try_recv() {
            daemon.finish(false);
            return Err(failure.into());
        }
        for event in input {
            daemon.process_input(event);
        }
        daemon.process_shortcuts();
        for update in events.reload.try_iter() {
            daemon.reload(update);
        }
        for (request, mut client) in events.control.try_iter() {
            // Flush the bounded reply before returning from a Quit request.
            let response = daemon.control(&request);
            let _ = swirl_control::write_response(&mut client, &response);
            if daemon.stopping {
                break;
            }
        }
        if daemon.stopping {
            break;
        }
        for message in events.temporary.try_iter() {
            daemon.temporary(message);
        }
        for pad in events.pad.try_iter() {
            daemon.process_gamepad(pad);
        }
        daemon.tick();
    }
    Ok(())
}
