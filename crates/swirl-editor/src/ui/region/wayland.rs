//! A short-lived connection owns the selection layers, independent of the editor window.
use super::picker::{self, Drag, Painter};
use ovenling_wayland::{WaylandSetupWatchdog, connect_wayland_to_env_with_timeout, dispatch_once};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_dispatch2, delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{
            CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
        },
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        xdg::{
            XdgShell,
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
        },
    },
    shm::{Shm, ShmHandler, slot::SlotPool},
};
use std::{
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, EventQueue, QueueHandle,
    globals::{GlobalList, registry_queue_init},
    protocol::{
        wl_keyboard::WlKeyboard,
        wl_output::{Transform, WlOutput},
        wl_pointer::WlPointer,
        wl_seat::WlSeat,
        wl_shm::Format,
        wl_surface::WlSurface,
    },
};

type Failure = Box<dyn std::error::Error>;
type Q = QueueHandle<State>;

struct Session {
    connection: Connection,
    queue: EventQueue<State>,
    globals: GlobalList,
    state: State,
}

struct State {
    registry: RegistryState,
    outputs: OutputState,
    seats: SeatState,
    shm: Shm,
    pointer: Option<ThemedPointer<()>>,
    targets: Vec<Target>,
    result: Option<picker::Result>,
}

enum Role {
    Layer(LayerSurface),
    Fullscreen(Window),
}

struct Target {
    role: Role,
    size: [u32; 2],
    drag: Drag,
    dirty: bool,
    frame_pending: bool,
}

impl Target {
    fn surface(&self) -> &WlSurface {
        match &self.role {
            Role::Layer(layer) => layer.wl_surface(),
            Role::Fullscreen(window) => window.wl_surface(),
        }
    }

    fn draw(&mut self, qh: &Q, pool: &mut SlotPool, painter: &mut Painter) -> Result<(), Failure> {
        if !self.dirty || self.frame_pending {
            return Ok(());
        }
        let [w, h] = self.size;
        if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 40_000_000 {
            return Err("Unsupported monitor dimensions".into());
        }
        let (w, h) = (i32::try_from(w)?, i32::try_from(h)?);
        let (buffer, canvas) = pool.create_buffer(w, h, w * 4, Format::Argb8888)?;
        painter.paint(canvas, self.size, &self.drag, true)?;
        let surface = self.surface();
        buffer.attach_to(surface)?;
        surface.damage(0, 0, w, h);
        surface.frame(qh, FrameCallbackData(surface.clone()));
        surface.commit();
        self.frame_pending = true;
        self.dirty = false;
        Ok(())
    }
}

impl Session {
    fn connect() -> Result<Self, Failure> {
        let timeout = Duration::from_secs(2);
        let connection = connect_wayland_to_env_with_timeout(timeout)?;
        let guard = WaylandSetupWatchdog::arm(&connection, timeout)?;
        let (globals, mut queue) = registry_queue_init(&connection)?;
        let qh = queue.handle();
        let mut state = State {
            registry: RegistryState::new(&globals),
            outputs: OutputState::new(&globals, &qh),
            seats: SeatState::new(&globals, &qh),
            shm: Shm::bind(&globals, &qh)?,
            pointer: None,
            targets: Vec::new(),
            result: None,
        };
        queue.roundtrip(&mut state)?;
        if !guard.disarm()?.is_disarmed() {
            return Err("Monitor discovery timed out".into());
        }
        Ok(Self {
            connection,
            queue,
            globals,
            state,
        })
    }

    fn run(mut self, output: Option<&str>, cancel: &AtomicBool) -> Result<picker::Result, Failure> {
        let qh = self.queue.handle();
        let state = &mut self.state;
        let compositor = CompositorState::bind(&self.globals, &qh)?;
        let seat = state
            .seats
            .seats()
            .find(|s| state.seats.info(s).is_some_and(|info| info.has_pointer))
            .ok_or("No pointer available")?;
        state.pointer = Some(state.seats.get_pointer_with_theme::<_, ()>(
            &qh,
            &seat,
            state.shm.wl_shm(),
            compositor.create_surface(&qh),
            ThemeSpec::default(),
        )?);
        let _keyboard = state.seats.get_keyboard(&qh, &seat, None).ok();
        let layer = LayerShell::bind(&self.globals, &qh).ok();
        let xdg = if layer.is_none() {
            Some(XdgShell::bind(&self.globals, &qh)?)
        } else {
            None
        };
        for monitor in state.outputs.outputs() {
            if output.is_some()
                && state.outputs.info(&monitor).and_then(|i| i.name).as_deref() != output
            {
                continue;
            }
            let surface = compositor.create_surface(&qh);
            let role = if let Some(shell) = &layer {
                let layer = shell.create_layer_surface(
                    &qh,
                    surface,
                    Layer::Overlay,
                    Some("ing.ovenl.swirl.picker"),
                    Some(&monitor),
                );
                layer.set_anchor(Anchor::all());
                layer.set_exclusive_zone(-1);
                layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
                layer.commit();
                Role::Layer(layer)
            } else {
                // GNOME and other desktops without layer-shell.
                let window = xdg.as_ref().ok_or("Missing desktop shell")?.create_window(
                    surface,
                    WindowDecorations::None,
                    &qh,
                );
                window.set_title("Select screen area");
                window.set_app_id("ing.ovenl.swirl.editor");
                window.set_fullscreen(Some(&monitor));
                window.commit();
                Role::Fullscreen(window)
            };
            state.targets.push(Target {
                role,
                size: [0, 0],
                drag: Drag::default(),
                dirty: false,
                frame_pending: false,
            });
        }
        if state.targets.is_empty() {
            return Err(picker::UNAVAILABLE.into());
        }
        let mut pool = SlotPool::new(4096, &state.shm)?;
        let mut painter = Painter::default();
        let start = Instant::now();
        while picker::active(cancel, start) {
            dispatch_once(&self.connection, &mut self.queue, state, picker::WAIT)?;
            if let Some(result) = state.result.take() {
                return Ok(result);
            }
            for target in &mut state.targets {
                target.draw(&qh, &mut pool, &mut painter)?;
            }
            if start.elapsed() > Duration::from_secs(3)
                && state.targets.iter().all(|t| t.size == [0, 0])
            {
                return Err("The compositor did not open the selector".into());
            }
        }
        Ok(Ok(None))
    }
}

pub(super) fn monitors() -> Result<Vec<String>, String> {
    let session = Session::connect().map_err(|error| error.to_string())?;
    let outputs = &session.state.outputs;
    Ok(outputs
        .outputs()
        .filter_map(|m| outputs.info(&m)?.name)
        .collect())
}

pub(super) fn select(output: Option<&str>, cancel: &AtomicBool) -> picker::Result {
    Session::connect()
        .and_then(|s| s.run(output, cancel))
        .map_err(|error| error.to_string())?
}

impl State {
    fn configure_target(&mut self, surface: &WlSurface, size: [u32; 2]) {
        if let Some(t) = self.targets.iter_mut().find(|t| t.surface() == surface) {
            if t.size != [0, 0] && t.size != size {
                self.result = Some(Ok(None));
            }
            t.size = size;
            t.dirty = true;
        }
    }
}

impl LayerShellHandler for State {
    fn closed(&mut self, _: &Connection, _: &Q, _: &LayerSurface) {
        self.result = Some(Ok(None));
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &Q,
        layer: &LayerSurface,
        config: LayerSurfaceConfigure,
        _: u32,
    ) {
        self.configure_target(layer.wl_surface(), config.new_size.into());
    }
}

impl WindowHandler for State {
    fn request_close(&mut self, _: &Connection, _: &Q, _: &Window) {
        self.result = Some(Ok(None));
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &Q,
        window: &Window,
        config: WindowConfigure,
        _: u32,
    ) {
        if config.is_fullscreen()
            && let (Some(w), Some(h)) = config.new_size
        {
            self.configure_target(window.wl_surface(), [w.get(), h.get()]);
        } else {
            self.result = Some(Err(
                "The compositor did not grant fullscreen selection".into()
            ));
        }
    }
}

impl PointerHandler for State {
    #[allow(clippy::cast_possible_truncation)] // Surface-local logical coordinates fit in egui points.
    fn pointer_frame(&mut self, conn: &Connection, _: &Q, _: &WlPointer, events: &[PointerEvent]) {
        for event in events {
            if self.result.is_some() {
                return;
            }
            let Some(t) = self
                .targets
                .iter_mut()
                .find(|t| *t.surface() == event.surface)
            else {
                continue;
            };
            let point = egui::pos2(event.position.0 as f32, event.position.1 as f32);
            match event.kind {
                PointerEventKind::Enter { .. } => {
                    if let Some(pointer) = &self.pointer {
                        let _ = pointer.set_cursor(conn, CursorIcon::Crosshair);
                    }
                }
                PointerEventKind::Press { button: 0x110, .. } => {
                    t.drag.press(point);
                    t.dirty = true;
                }
                PointerEventKind::Motion { .. } => t.dirty |= t.drag.motion(point),
                PointerEventKind::Release { button: 0x110, .. } => {
                    self.result = Some(Ok(t.drag.release(point, t.size)));
                    return;
                }
                PointerEventKind::Press { button: 0x111, .. } => {
                    self.result = Some(Ok(None));
                    return;
                }
                _ => {}
            }
        }
    }
}

impl KeyboardHandler for State {
    fn press_key(&mut self, _: &Connection, _: &Q, _: &WlKeyboard, _: u32, event: KeyEvent) {
        if event.keysym == Keysym::Escape {
            self.result = Some(Ok(None));
        }
    }
    fn enter(
        &mut self,
        _: &Connection,
        _: &Q,
        _: &WlKeyboard,
        _: &WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }
    fn leave(&mut self, _: &Connection, _: &Q, _: &WlKeyboard, _: &WlSurface, _: u32) {}
    fn repeat_key(&mut self, _: &Connection, _: &Q, _: &WlKeyboard, _: u32, _: KeyEvent) {}
    fn release_key(&mut self, _: &Connection, _: &Q, _: &WlKeyboard, _: u32, _: KeyEvent) {}
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &Q,
        _: &WlKeyboard,
        _: u32,
        _: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
    }
}

impl CompositorHandler for State {
    fn frame(&mut self, _: &Connection, _: &Q, surface: &WlSurface, _: u32) {
        if let Some(t) = self.targets.iter_mut().find(|t| t.surface() == surface) {
            t.frame_pending = false;
        }
    }
    fn scale_factor_changed(&mut self, _: &Connection, _: &Q, _: &WlSurface, _: i32) {}
    fn transform_changed(&mut self, _: &Connection, _: &Q, _: &WlSurface, _: Transform) {}
    fn surface_enter(&mut self, _: &Connection, _: &Q, _: &WlSurface, _: &WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &Q, _: &WlSurface, _: &WlOutput) {}
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &Q, _: WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &Q, _: WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &Q, _: WlOutput) {
        self.result = Some(Ok(None));
    }
}

impl SeatHandler for State {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }
    fn new_seat(&mut self, _: &Connection, _: &Q, _: WlSeat) {}
    fn new_capability(&mut self, _: &Connection, _: &Q, _: WlSeat, _: Capability) {}
    fn remove_capability(&mut self, _: &Connection, _: &Q, _: WlSeat, capability: Capability) {
        if capability == Capability::Pointer {
            self.result = Some(Ok(None));
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &Q, _: WlSeat) {
        self.result = Some(Ok(None));
    }
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(State);
delegate_dispatch2!(State);
