//! Native server coordinates and XI-independent core button/key events.
//! Keep the wheel on a small ARGB surface, with a separate input-only target
//! for foreign file drags. This also works without a compositing manager.
use super::{
    Arc, FileLabels, LabelRenderer, MenuSnapshot, OverlayConfig, OverlayError, OverlayEvent,
    OverlayHideOutcome, OverlayShowOutcome, Point, PreparedMenuLabels, RadialScene, branch_mask,
    egui_renderer::EguiRenderer, keyboard_command, prepare_menu_labels_with_selection,
    validate_config,
};
use crate::{
    hyprland::{
        ActiveWindow, CursorPosition, LogicalSize, Monitor, OutputTransform, PhysicalSize,
        PointerSnapshot, WorkspaceReference,
    },
    wayland_io::FileDragEvent,
};
use ovenling_x11::{
    Desktop, Keyboard, Rect, Surface,
    dnd::{DropEvent, Target},
    x11rb::{
        CURRENT_TIME, NONE,
        connection::Connection,
        protocol::{
            Event,
            xproto::{
                AtomEnum, ConnectionExt, CreateWindowAux, EventMask, GrabMode, GrabStatus,
                KeyButMask, Window, WindowClass,
            },
        },
        wrapper::ConnectionExt as _,
    },
};
use std::os::fd::{AsFd, BorrowedFd};
use std::time::Duration;
use swirl_control::file_uris::{MAX_URI_LIST_BYTES, decode_uri_list};
type Error = OverlayError;
fn native(e: impl std::fmt::Display) -> Error {
    OverlayError::NativeShell(e.to_string())
}

pub(crate) enum Signal {
    Input(OverlayEvent),
    First(u64),
    Ring(u64, u64),
    Hidden(u64),
    File(FileDragEvent),
}
struct Active {
    config: OverlayConfig,
    monitor: Rect,
    surface: Surface,
    prepared: PreparedMenuLabels,
    selected: Option<usize>,
    keyboard: bool,
    pointer: bool,
    files: Option<FileTarget>,
    dirty: bool,
}

struct FileTarget {
    desktop: Desktop,
    win: Window,
    target: Target,
    entered: bool,
}
impl Drop for FileTarget {
    fn drop(&mut self) {
        let _ = self.desktop.destroy_window(self.win);
        let _ = self.desktop.flush();
    }
}
impl FileTarget {
    fn new(d: &Desktop) -> Result<Self, Error> {
        let bounds = d.bounds().map_err(native)?;
        let win = d.generate_id().map_err(native)?;
        d.create_window(
            0,
            win,
            d.root,
            0,
            0,
            bounds.width.try_into().map_err(native)?,
            bounds.height.try_into().map_err(native)?,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().override_redirect(1),
        )
        .map_err(native)?
        .check()
        .map_err(native)?;
        let target = Target::attach(win).map_err(native)?;
        d.map_window(win).map_err(native)?.check().map_err(native)?;
        Ok(Self {
            desktop: d.clone(),
            win,
            target,
            entered: false,
        })
    }
    fn poll(
        &mut self,
        invocation_id: u64,
        origin: Rect,
        scale: f64,
        events: &mut Vec<Signal>,
        remaining: Option<Duration>,
    ) -> Result<(), Error> {
        let point = |p: [i32; 2]| {
            Point::new(
                f64::from(p[0] - origin.x) / scale,
                f64::from(p[1] - origin.y) / scale,
            )
        };
        for _ in 0..32 {
            let Some(event) = self
                .target
                .poll(|types| types.iter().any(|t| t == "text/uri-list"))
                .map_err(native)?
            else {
                break;
            };
            match event {
                DropEvent::Hover(p) => {
                    if !self.entered {
                        let files = self
                            .target
                            .reader()
                            .and_then(|r| {
                                r.read(
                                    "text/uri-list",
                                    MAX_URI_LIST_BYTES,
                                    remaining.unwrap_or_default(),
                                )
                            })
                            .ok()
                            .and_then(|bytes| decode_uri_list(&bytes));
                        let Some(paths) = files.filter(|f| !f.is_empty()) else {
                            events.push(Signal::File(FileDragEvent::Leave { invocation_id }));
                            break;
                        };
                        self.entered = true;
                        events.push(Signal::File(FileDragEvent::Enter { invocation_id }));
                        events.push(Signal::File(FileDragEvent::Files {
                            invocation_id,
                            paths,
                        }));
                    }
                    events.push(Signal::File(FileDragEvent::Motion {
                        invocation_id,
                        position: point(p),
                    }));
                }
                DropEvent::Drop(offer) => {
                    let position = point(offer.point);
                    let _ = offer.finish(self.entered);
                    events.push(Signal::File(FileDragEvent::Drop {
                        invocation_id,
                        position,
                    }));
                    break;
                }
                DropEvent::Leave => {
                    events.push(Signal::File(FileDragEvent::Leave { invocation_id }));
                    break;
                }
            }
        }
        Ok(())
    }
}
pub(crate) struct Overlay {
    d: Desktop,
    keyboard: Keyboard,
    scale: i32,
    active: Option<Active>,
    renderer: EguiRenderer,
    labels: LabelRenderer,
    pixels: Vec<u8>,
    queued: Vec<Signal>,
}
impl Overlay {
    pub(crate) fn new() -> Result<Self, Error> {
        let d = Desktop::connect().map_err(native)?;
        let keyboard = Keyboard::load(&d).map_err(native)?;
        let _ = d.watch_monitors();
        let scale = logical_to_scale(d.scale());
        Ok(Self {
            d,
            keyboard,
            scale,
            active: None,
            renderer: EguiRenderer::default(),
            labels: LabelRenderer::from_env()?,
            pixels: vec![],
            queued: vec![],
        })
    }
    pub(crate) fn capture_context(
        &self,
        needs_window: bool,
    ) -> Result<(PointerSnapshot, Option<ActiveWindow>), String> {
        let d = &self.d;
        let scale = f64::from(self.scale);
        let pointer = d.pointer().map_err(|e| e.to_string())?;
        let x = i32::from(pointer.root_x);
        let y = i32::from(pointer.root_y);
        let (idx, monitor) = d
            .monitors()
            .map_err(|e| e.to_string())?
            .into_iter()
            .enumerate()
            .find(|(_, m)| m.rect.contains(x, y))
            .ok_or("No X11 monitor at the pointer")?;
        let r = monitor.rect;
        let global = Point::new(f64::from(x) / scale, f64::from(y) / scale);
        let local = Point::new(f64::from(x - r.x) / scale, f64::from(y - r.y) / scale);
        let monitor = Monitor {
            id: i64::try_from(idx).unwrap_or(0),
            name: monitor.name,
            position: CursorPosition {
                x: f64::from(r.x) / scale,
                y: f64::from(r.y) / scale,
            },
            physical_size: PhysicalSize {
                width: r.width,
                height: r.height,
            },
            logical_size: LogicalSize {
                width: f64::from(r.width) / scale,
                height: f64::from(r.height) / scale,
            },
            transform: OutputTransform::Normal,
            scale,
            focused: true,
            disabled: false,
        };
        let window = if needs_window {
            let mut workspace = WorkspaceReference::default();
            if let Ok(atom) = d.atom("_NET_CURRENT_DESKTOP")
                && let Ok(values) = d.property32(d.root, atom, AtomEnum::CARDINAL.into(), 1)
                && let Some(&id) = values.first()
            {
                workspace.id = i64::from(id);
                if let Ok(atom) = d.atom("_NET_DESKTOP_NAMES")
                    && let Ok(cookie) = d.get_property(false, d.root, atom, AtomEnum::ANY, 0, 4096)
                    && let Ok(reply) = cookie.reply()
                    && let Some(name) = reply.value.split(|b| *b == 0).nth(id as usize)
                {
                    workspace.name = String::from_utf8_lossy(name).into_owned();
                }
            }
            d.active_window().map(|w| ActiveWindow {
                class: if w.class.is_empty() {
                    w.instance
                } else {
                    w.class
                },
                title: w.title,
                pid: i64::from(w.pid.unwrap_or(0)),
                workspace,
            })
        } else {
            None
        };
        Ok((
            PointerSnapshot {
                global,
                local,
                monitor,
            },
            window,
        ))
    }
    pub(crate) fn is_visible(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| !a.config.discover_input)
    }
    pub(crate) fn drag_active(&self) -> bool {
        self.d
            .atom("XdndSelection")
            .ok()
            .and_then(|a| self.d.get_selection_owner(a).ok()?.reply().ok())
            .is_some_and(|r| r.owner != NONE)
            && self
                .d
                .pointer()
                .is_ok_and(|p| p.mask.contains(KeyButMask::BUTTON1))
    }
    pub(crate) fn display(&self) -> Desktop {
        self.d.clone()
    }
    pub(crate) fn transfer_fd(&self) -> Option<BorrowedFd<'_>> {
        let active = self.active.as_ref()?;
        let files = active.files.as_ref()?;
        active
            .config
            .discover_input
            .then(|| files.target.display().as_fd())
    }
    pub(crate) fn timeout(&self) -> Option<Duration> {
        if !self.queued.is_empty() {
            return Some(Duration::ZERO);
        }
        let active = self.active.as_ref()?;
        if active.config.discover_input {
            return None;
        }
        // An idle menu sleeps on the display fd. Only animation, XDND
        // and a passive shortcut grab require a periodic wake.
        (active.dirty || self.renderer.is_animating() || active.files.is_some() || !active.keyboard)
            .then(|| Duration::from_millis(12))
    }
    pub(crate) fn show(&mut self, config: OverlayConfig) -> Result<OverlayShowOutcome, Error> {
        validate_config(&config)?;
        self.teardown();
        let d = &self.d;
        let monitor = d
            .monitors()
            .map_err(native)?
            .into_iter()
            .find(|m| m.name == config.output_name)
            .ok_or_else(|| Error::OutputNotFound(config.output_name.clone()))?
            .rect;
        let prepared = prepare_menu_labels_with_selection(
            &mut self.labels,
            &config.menu,
            &config.path,
            self.scale,
            &config.file_labels,
        )?;
        self.renderer.begin();
        let surface = Surface::new(
            d,
            Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            "ing.ovenl.swirl",
            "Swirl",
            true,
        )
        .map_err(native)?;
        surface.input(Some(&[])).map_err(native)?;
        let files = config.file_drag.then(|| FileTarget::new(d)).transpose()?;
        let id = config.invocation_id;
        let mut active = Active {
            surface,
            config,
            monitor,
            prepared,
            dirty: true,
            files,
            selected: None,
            keyboard: false,
            pointer: false,
        };
        if active.files.is_none() {
            Self::draw(
                &mut self.renderer,
                &mut self.pixels,
                &mut active,
                self.scale,
                d,
            )?;
            active.surface.show().map_err(native)?;
            let result = d
                .grab_pointer(
                    false,
                    active.surface.id,
                    EventMask::POINTER_MOTION | EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    NONE,
                    NONE,
                    CURRENT_TIME,
                )
                .map_err(native)?
                .reply()
                .map_err(native)?;
            if result.status != GrabStatus::SUCCESS {
                return Err(native("Another X11 client owns the pointer"));
            }
            active.pointer = true;
            active.keyboard = grab_keys(d, active.surface.id)?;
        }
        d.sync().map_err(native)?;
        if !active.config.discover_input {
            self.queued.push(Signal::First(id));
        }
        self.active = Some(active);
        Ok(OverlayShowOutcome {
            ready_to_render: true,
            ..OverlayShowOutcome::cold()
        })
    }
    pub(crate) fn teardown(&mut self) {
        if let Some(a) = self.active.take() {
            if a.pointer {
                let _ = self.d.ungrab_pointer(CURRENT_TIME);
            }
            if a.keyboard {
                let _ = self.d.ungrab_keyboard(CURRENT_TIME);
            }
            drop(a);
            let _ = self.d.flush();
        }
    }
    pub(crate) fn hide(&mut self, id: u64) -> Result<OverlayHideOutcome, Error> {
        if self
            .active
            .as_ref()
            .is_none_or(|a| a.config.invocation_id != id)
        {
            return Ok(OverlayHideOutcome::NoVisibleContent);
        }
        self.teardown();
        self.d.sync().map_err(native)?;
        self.queued.push(Signal::Hidden(id));
        Ok(OverlayHideOutcome::AwaitingPresentation)
    }
    fn current(&mut self, id: u64) -> Result<&mut Active, Error> {
        self.active
            .as_mut()
            .filter(|a| a.config.invocation_id == id)
            .ok_or(Error::NoActiveInvocation { actual: id })
    }
    pub(crate) fn set_pointer(&mut self, point: Option<Point>, dragging: bool) {
        self.renderer.set_pointer(point, dragging);
        if let Some(a) = &mut self.active {
            a.dirty = true;
        }
    }
    pub(crate) fn set_selected(&mut self, id: u64, index: Option<usize>) -> Result<(), Error> {
        let a = self.current(id)?;
        if a.selected != index {
            a.selected = index;
            a.dirty = true;
        }
        Ok(())
    }
    pub(crate) fn set_ring(
        &mut self,
        id: u64,
        generation: u64,
        path: &[String],
        origin: Point,
        parents: &[Point],
    ) -> Result<(), Error> {
        let a = self.current(id)?;
        path.clone_into(&mut a.config.path);
        a.config.origin = origin;
        a.config.ring_generation = generation;
        a.selected = None;
        self.renderer.set_parents(parents);
        self.redraw_ring(id, generation)
    }
    pub(crate) fn replace_file_ring(
        &mut self,
        id: u64,
        generation: u64,
        menu: Arc<MenuSnapshot>,
        center: Point,
        labels: FileLabels,
    ) -> Result<(), Error> {
        let a = self.current(id)?;
        a.config.menu = menu;
        a.config.origin = center;
        a.config.path.clear();
        a.config.ring_generation = generation;
        a.config.file_labels = labels;
        a.selected = None;
        self.renderer.set_parents(&[]);
        self.redraw_ring(id, generation)
    }
    fn redraw_ring(&mut self, id: u64, generation: u64) -> Result<(), Error> {
        let a = self
            .active
            .as_mut()
            .ok_or(Error::NoActiveInvocation { actual: id })?;
        a.prepared = prepare_menu_labels_with_selection(
            &mut self.labels,
            &a.config.menu,
            &a.config.path,
            self.scale,
            &a.config.file_labels,
        )?;
        Self::draw(&mut self.renderer, &mut self.pixels, a, self.scale, &self.d)?;
        if a.config.discover_input {
            a.surface.show().map_err(native)?;
            a.config.discover_input = false;
            self.queued.push(Signal::First(id));
        } else {
            self.queued.push(Signal::Ring(id, generation));
        }
        self.d.sync().map_err(native)?;
        Ok(())
    }

    fn draw(
        renderer: &mut EguiRenderer,
        pixels: &mut Vec<u8>,
        active: &mut Active,
        scale: i32,
        d: &Desktop,
    ) -> Result<(), Error> {
        let config = &active.config;
        let ring = config.ring().ok_or(Error::InvalidMenuPath)?;
        let scene = RadialScene {
            origin: config.origin,
            item_count: ring.items.len(),
            dead_zone_px: config.dead_zone_px(),
            selected: active.selected,
            branch_mask: branch_mask(ring.items),
            depth: config.path.len(),
            parent: renderer.parent(),
            rotation: config.menu.interaction.geometry.rotation_radians,
        };
        // Include the center path and the space occupied by the labels, even
        // across adjacent outputs. Don't upload active full virtual desktop per frame.
        let point = |p: Point| {
            (
                active.monitor.x + rounded(p.x * f64::from(scale)),
                active.monitor.y + rounded(p.y * f64::from(scale)),
            )
        };
        let (x, y) = point(config.origin);
        let (px, py) = scene.parent.map_or((x, y), point);
        let pad = 250 * scale;
        let canvas = Rect {
            x: x.min(px) - pad,
            y: y.min(py) - pad,
            width: x.abs_diff(px) + 2 * pad.unsigned_abs(),
            height: y.abs_diff(py) + 2 * pad.unsigned_abs(),
        };
        let bounds = d.bounds().map_err(native)?;
        let rect = canvas
            .intersection(bounds)
            .ok_or_else(|| native("Menu is outside the X11 display"))?;
        let offset = Point::new(
            f64::from(rect.x - active.monitor.x) / f64::from(scale),
            f64::from(rect.y - active.monitor.y) / f64::from(scale),
        );
        let size =
            usize::try_from(u64::from(rect.width) * u64::from(rect.height) * 4).map_err(native)?;
        if size > 128 * 1024 * 1024 {
            return Err(native("Menu exceeds the X11 overlay memory limit"));
        }
        pixels.resize(size, 0);
        renderer.draw_viewport(
            pixels,
            i32::try_from(rect.width).map_err(native)?,
            i32::try_from(rect.height).map_err(native)?,
            scale,
            scene,
            &active.prepared,
            &config.icons,
            offset,
        )?;
        active.surface.configure(rect).map_err(native)?;
        active.surface.present(pixels).map_err(native)?;
        active.dirty = false;
        Ok(())
    }

    pub(crate) fn poll(&mut self, remaining: Option<Duration>) -> Result<Vec<Signal>, Error> {
        let mut signals = std::mem::take(&mut self.queued);
        let Some(a) = self.active.as_mut() else {
            while let Some(e) = self.d.poll_for_event().map_err(native)? {
                if matches!(e, Event::MappingNotify(_)) {
                    self.keyboard = Keyboard::load(&self.d).map_err(native)?;
                }
            }
            return Ok(signals);
        };
        let d = &self.d;
        let id = a.config.invocation_id;
        if let Some(target) = &mut a.files {
            target.poll(
                id,
                a.monitor,
                f64::from(self.scale),
                &mut signals,
                remaining,
            )?;
        } else if !a.keyboard {
            // A passive shortcut grab can be held until the trigger key is
            // released. Don't interrupt it or miss the hold-and-steer release.
            a.keyboard = grab_keys(d, a.surface.id)?;
        }
        let pos = |x: i16, y: i16| {
            Point::new(
                f64::from(i32::from(x) - a.monitor.x) / f64::from(self.scale),
                f64::from(i32::from(y) - a.monitor.y) / f64::from(self.scale),
            )
        };
        for _ in 0..256 {
            let Some(event) = d.poll_for_event().map_err(native)? else {
                break;
            };
            let input = match event {
                Event::MappingNotify(_) => {
                    self.keyboard = Keyboard::load(d).map_err(native)?;
                    continue;
                }
                Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                    if d.monitors()
                        .map_err(native)?
                        .iter()
                        .any(|m| m.name == a.config.output_name && m.rect == a.monitor)
                    {
                        continue;
                    }
                    OverlayEvent::Closed { invocation_id: id }
                }
                Event::KeyPress(k) if k.event == a.surface.id => {
                    let Some(command) = keyboard_command(self.keyboard.symbol(k.detail, k.state))
                    else {
                        continue;
                    };
                    OverlayEvent::Keyboard {
                        invocation_id: id,
                        command,
                    }
                }
                Event::MotionNotify(e) if e.event == a.surface.id => OverlayEvent::PointerMotion {
                    invocation_id: id,
                    position: pos(e.root_x, e.root_y),
                },
                Event::ButtonPress(e) if e.event == a.surface.id && e.detail == 1 => {
                    OverlayEvent::PrimaryPress { invocation_id: id }
                }
                Event::ButtonRelease(e) if e.event == a.surface.id && e.detail == 1 => {
                    OverlayEvent::PrimaryButton {
                        invocation_id: id,
                        position: pos(e.root_x, e.root_y),
                    }
                }
                Event::ButtonRelease(e) if e.event == a.surface.id && e.detail == 3 => {
                    OverlayEvent::SecondaryButton { invocation_id: id }
                }
                _ => continue,
            };
            signals.push(Signal::Input(input));
        }
        if !a.config.discover_input && (a.dirty || self.renderer.is_animating()) {
            Self::draw(&mut self.renderer, &mut self.pixels, a, self.scale, d)?;
        }
        Ok(signals)
    }
}

#[allow(clippy::cast_possible_truncation)]
fn rounded(value: f64) -> i32 {
    value.round() as i32
}
fn logical_to_scale(scale: f64) -> i32 {
    rounded(scale).clamp(1, 4)
}
fn grab_keys(d: &Desktop, w: Window) -> Result<bool, Error> {
    Ok(
        d.grab_keyboard(false, w, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
            .map_err(native)?
            .reply()
            .map_err(native)?
            .status
            == GrabStatus::SUCCESS,
    )
}
impl Drop for Overlay {
    fn drop(&mut self) {
        self.teardown();
    }
}
