//! A transparent, non-keyboard-grabbing pointer probe on its own connection.

use super::foreign::ForeignToplevels;
use crate::hyprland::{
    ActiveWindow, CursorPosition, LogicalSize, Monitor, OutputTransform, PhysicalSize,
    PointerSnapshot,
};
use smithay_client_toolkit::reexports::protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};
use smithay_client_toolkit::reexports::protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
};
use std::{
    fs::File,
    io::Write,
    net::Shutdown,
    os::{fd::AsFd, unix::net::UnixStream},
    time::{Duration, Instant},
};
use swirl_core::geometry::Point;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    protocol::{
        wl_buffer::WlBuffer, wl_callback, wl_compositor::WlCompositor, wl_output, wl_pointer,
        wl_region::WlRegion, wl_registry, wl_seat, wl_shm, wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::{
    wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
    xdg::xdg_output::zv1::client::{
        zxdg_output_manager_v1::ZxdgOutputManagerV1,
        zxdg_output_v1::{self, ZxdgOutputV1},
    },
};

const PROBE_TIMEOUT: Duration = Duration::from_millis(750);
const MAX_OUTPUTS: usize = 64;

pub(super) fn capture_window(stream: UnixStream) -> Result<Option<ActiveWindow>, String> {
    capture_window_until(stream, Instant::now() + PROBE_TIMEOUT)
}

fn capture_window_until(
    stream: UnixStream,
    deadline: Instant,
) -> Result<Option<ActiveWindow>, String> {
    let _disconnect = Disconnect(stream.try_clone().map_err(|error| error.to_string())?);
    let conn = Connection::from_socket(stream).map_err(|error| error.to_string())?;
    let mut queue = conn.new_event_queue::<Probe>();
    let mut state = Probe::new(true);
    conn.display().get_registry(&queue.handle(), ());
    synchronize(&conn, &mut queue, &mut state, deadline)?;
    state.foreign.as_ref().unwrap().require_manager()?;
    // Binding during registry dispatch queues the initial toplevel list. No
    // output metadata or pointer surface is required to observe activation.
    synchronize(&conn, &mut queue, &mut state, deadline)?;
    let window = capture_foreign(&conn, &mut queue, &mut state, deadline)?;
    drop(state);
    let _ = conn.flush();
    Ok(window)
}

struct Disconnect(UnixStream);
impl Drop for Disconnect {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

#[derive(Default)]
struct OutputGeometry {
    id: u32,
    name: Option<String>,
    position: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
    mode: Option<(i32, i32)>,
    transform: u32,
}

fn snapshot(
    output: &OutputGeometry,
    local: Point,
    size: (u32, u32),
) -> Result<PointerSnapshot, String> {
    let name = output
        .name
        .as_ref()
        .filter(|name| !name.is_empty())
        .ok_or("Pointer output has no name")?;
    let (x, y) = output
        .position
        .ok_or("Pointer output has no logical position")?;
    let (width, height) = output
        .logical_size
        .ok_or("Pointer output has no logical size")?;
    let (physical_width, physical_height) =
        output.mode.ok_or("Pointer output has no current mode")?;
    if !(1..=65536).contains(&width)
        || !(1..=65536).contains(&height)
        || physical_width <= 0
        || physical_height <= 0
        || i64::from(size.0) != i64::from(width)
        || i64::from(size.1) != i64::from(height)
        || !local.x.is_finite()
        || !local.y.is_finite()
        || local.x < 0.0
        || local.y < 0.0
        || local.x >= f64::from(width)
        || local.y >= f64::from(height)
    {
        return Err("Pointer output geometry changed or is invalid".into());
    }
    let transform = match output.transform {
        0 => OutputTransform::Normal,
        1 => OutputTransform::Rotate90,
        2 => OutputTransform::Rotate180,
        3 => OutputTransform::Rotate270,
        4 => OutputTransform::Flipped,
        5 => OutputTransform::Flipped90,
        6 => OutputTransform::Flipped180,
        7 => OutputTransform::Flipped270,
        _ => return Err("Pointer output has an unknown transform".into()),
    };
    let rotated = matches!(output.transform, 1 | 3 | 5 | 7);
    let scale = f64::from(if rotated {
        physical_height
    } else {
        physical_width
    }) / f64::from(width);
    Ok(PointerSnapshot {
        global: Point::new(f64::from(x) + local.x, f64::from(y) + local.y),
        local,
        monitor: Monitor {
            id: i64::from(output.id),
            name: name.clone(),
            position: CursorPosition {
                x: f64::from(x),
                y: f64::from(y),
            },
            physical_size: PhysicalSize {
                width: physical_width.unsigned_abs(),
                height: physical_height.unsigned_abs(),
            },
            logical_size: LogicalSize {
                width: f64::from(width),
                height: f64::from(height),
            },
            transform,
            scale,
            focused: true,
            disabled: false,
        },
    })
}

struct Output {
    proxy: wl_output::WlOutput,
    xdg: Option<ZxdgOutputV1>,
    geometry: OutputGeometry,
}

struct Surface {
    output: u32,
    captures_pointer: bool,
    proxy: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: WpViewport,
    size: (u32, u32),
}

#[derive(Default)]
struct Probe {
    foreign: Option<ForeignToplevels>,
    compositor: Option<WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<ZwlrLayerShellV1>,
    viewporter: Option<WpViewporter>,
    xdg_output_manager: Option<ZxdgOutputManagerV1>,
    outputs: Vec<Output>,
    seats: Vec<(wl_seat::WlSeat, Option<wl_pointer::WlPointer>)>,
    surfaces: Vec<Surface>,
    buffer: Option<WlBuffer>,
    completed_sync: u32,
    result: Option<Result<PointerSnapshot, String>>,
    rebase_requested: bool,
}

/// A second connection is intentional: closing it removes every probe surface,
/// including when the compositor fails before it can process destroy requests.
pub(super) fn capture(
    stream: UnixStream,
    needs_window: bool,
) -> Result<(PointerSnapshot, Option<ActiveWindow>), String> {
    capture_until(stream, needs_window, Instant::now() + PROBE_TIMEOUT)
}

fn capture_until(
    stream: UnixStream,
    needs_window: bool,
    deadline: Instant,
) -> Result<(PointerSnapshot, Option<ActiveWindow>), String> {
    let _disconnect = Disconnect(stream.try_clone().map_err(|error| error.to_string())?);
    let conn = Connection::from_socket(stream).map_err(|error| error.to_string())?;
    let mut queue = conn.new_event_queue::<Probe>();
    let qh = queue.handle();
    let mut state = Probe::new(needs_window);
    conn.display().get_registry(&qh, ());
    synchronize(&conn, &mut queue, &mut state, deadline)?;
    if let Some(foreign) = &state.foreign {
        foreign.require_manager()?;
    }
    let manager = state
        .xdg_output_manager
        .as_ref()
        .ok_or("Desktop lacks logical output metadata (xdg-output)")?;
    for output in &mut state.outputs {
        output.xdg = Some(manager.get_xdg_output(&output.proxy, &qh, output.geometry.id));
    }
    synchronize(&conn, &mut queue, &mut state, deadline)?;
    let window = capture_foreign(&conn, &mut queue, &mut state, deadline)?;
    state.map(&qh)?;
    while state.result.is_none() {
        dispatch(&conn, &mut queue, &mut state, deadline)?;
        if state.result.is_none()
            && !state.rebase_requested
            && state.surfaces.iter().all(|surface| surface.size != (0, 0))
        {
            // Sway 1.12 rebases in the map handler before the scene reflects
            // the new buffer. After it has processed every probe commit, map
            // an input-empty layer to request its ordinary focus recalculation.
            // Neither surface takes keyboard focus or changes pointer position.
            state.rebase_requested = true;
            synchronize(&conn, &mut queue, &mut state, deadline)?;
            if state.result.is_none() {
                state.map_rebase_trigger(&qh)?;
            }
        }
    }
    let result = state.result.take().unwrap();
    // Normal completion explicitly destroys roles, viewports and surfaces, then
    // disconnects. The same Drop path runs on every early error.
    drop(state);
    let _ = conn.flush();
    result.map(|pointer| (pointer, window))
}

fn capture_foreign(
    conn: &Connection,
    queue: &mut EventQueue<Probe>,
    state: &mut Probe,
    deadline: Instant,
) -> Result<Option<ActiveWindow>, String> {
    // The manager shares this authenticated connection and is bound during
    // registry discovery. Its initial toplevel list precedes the second sync;
    // wait for any deferred atomic updates before creating pointer surfaces.
    while state
        .foreign
        .as_ref()
        .is_some_and(ForeignToplevels::pending)
    {
        dispatch(conn, queue, state, deadline)?;
        if let Some(Err(error)) = state.result.as_ref() {
            return Err(error.clone());
        }
    }
    state
        .foreign
        .take()
        .map(|foreign| foreign.snapshot())
        .transpose()
        .map(Option::flatten)
}

fn synchronize(
    conn: &Connection,
    queue: &mut EventQueue<Probe>,
    state: &mut Probe,
    deadline: Instant,
) -> Result<(), String> {
    let serial = state.completed_sync + 1;
    conn.display().sync(&queue.handle(), serial);
    while state.completed_sync != serial {
        dispatch(conn, queue, state, deadline)?;
        if let Some(Err(error)) = state.result.as_ref() {
            return Err(error.clone());
        }
    }
    Ok(())
}

fn dispatch(
    conn: &Connection,
    queue: &mut EventQueue<Probe>,
    state: &mut Probe,
    deadline: Instant,
) -> Result<(), String> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or("Desktop context capture timed out")?;
    crate::wayland_io::dispatch_once(conn, queue, state, remaining)
}

impl Probe {
    fn new(needs_window: bool) -> Self {
        let mut state = Self::default();
        if needs_window {
            state.foreign = Some(ForeignToplevels::default());
        }
        state
    }

    fn map(&mut self, qh: &QueueHandle<Self>) -> Result<(), String> {
        let compositor = self
            .compositor
            .as_ref()
            .ok_or("Desktop lacks wl_compositor")?;
        let shm = self.shm.as_ref().ok_or("Desktop lacks wl_shm")?;
        let layer_shell = self
            .layer_shell
            .as_ref()
            .ok_or("Desktop lacks layer-shell pointer capture")?;
        let viewporter = self
            .viewporter
            .as_ref()
            .ok_or("Desktop lacks wp_viewporter")?;
        if self.outputs.is_empty() {
            return Err("Desktop has no outputs".into());
        }
        let fd = rustix::fs::memfd_create("swirl-pointer-probe", rustix::fs::MemfdFlags::CLOEXEC)
            .map_err(|error| error.to_string())?;
        let mut file = File::from(fd);
        file.write_all(&[0; 4]).map_err(|error| error.to_string())?;
        let pool = shm.create_pool(file.as_fd(), 4, qh, ());
        self.buffer = Some(pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, qh, ()));
        pool.destroy();
        for output in &self.outputs {
            let proxy = compositor.create_surface(qh, ());
            let viewport = viewporter.get_viewport(&proxy, qh, ());
            let layer = layer_shell.get_layer_surface(
                &proxy,
                Some(&output.proxy),
                zwlr_layer_shell_v1::Layer::Overlay,
                "swirl-pointer-probe".into(),
                qh,
                output.geometry.id,
            );
            layer.set_anchor(
                zwlr_layer_surface_v1::Anchor::Top
                    | zwlr_layer_surface_v1::Anchor::Bottom
                    | zwlr_layer_surface_v1::Anchor::Left
                    | zwlr_layer_surface_v1::Anchor::Right,
            );
            layer.set_size(0, 0);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            proxy.commit();
            self.surfaces.push(Surface {
                output: output.geometry.id,
                captures_pointer: true,
                proxy,
                layer,
                viewport,
                size: (0, 0),
            });
        }
        Ok(())
    }

    fn map_rebase_trigger(&mut self, qh: &QueueHandle<Self>) -> Result<(), String> {
        let compositor = self
            .compositor
            .as_ref()
            .ok_or("Desktop compositor disappeared")?;
        let layer_shell = self
            .layer_shell
            .as_ref()
            .ok_or("Desktop layer shell disappeared")?;
        let viewporter = self
            .viewporter
            .as_ref()
            .ok_or("Desktop viewporter disappeared")?;
        let output = self.outputs.first().ok_or("Desktop outputs disappeared")?;
        let proxy = compositor.create_surface(qh, ());
        let region = compositor.create_region(qh, ());
        proxy.set_input_region(Some(&region));
        region.destroy();
        let viewport = viewporter.get_viewport(&proxy, qh, ());
        let layer = layer_shell.get_layer_surface(
            &proxy,
            Some(&output.proxy),
            zwlr_layer_shell_v1::Layer::Overlay,
            "swirl-pointer-rebase".into(),
            qh,
            output.geometry.id,
        );
        layer.set_size(1, 1);
        layer.set_anchor(zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
        proxy.commit();
        self.surfaces.push(Surface {
            output: output.geometry.id,
            captures_pointer: false,
            proxy,
            layer,
            viewport,
            size: (0, 0),
        });
        Ok(())
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        for surface in self.surfaces.drain(..) {
            surface.layer.destroy();
            surface.viewport.destroy();
            surface.proxy.destroy();
        }
        if let Some(buffer) = self.buffer.take() {
            buffer.destroy();
        }
        for (seat, pointer) in self.seats.drain(..) {
            if let Some(pointer) = pointer
                && pointer.version() >= 3
            {
                pointer.release();
            }
            if seat.version() >= 5 {
                seat.release();
            }
        }
        for output in self.outputs.drain(..) {
            if let Some(xdg) = output.xdg {
                xdg.destroy();
            }
            if output.proxy.version() >= 3 {
                output.proxy.release();
            }
        }
        if let Some(manager) = self.xdg_output_manager.take() {
            manager.destroy();
        }
        if let Some(viewporter) = self.viewporter.take() {
            viewporter.destroy();
        }
        if let Some(shell) = self.layer_shell.take()
            && shell.version() >= 3
        {
            shell.destroy();
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Probe {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "zwlr_foreign_toplevel_manager_v1" => {
                    if let Some(foreign) = &mut state.foreign
                        && let Err(error) =
                            foreign.bind(name, registry.bind(name, version.min(3), qh, ()))
                    {
                        state.result = Some(Err(error));
                    }
                }
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                "wp_viewporter" => state.viewporter = Some(registry.bind(name, 1, qh, ())),
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "zxdg_output_manager_v1" => {
                    state.xdg_output_manager = Some(registry.bind(name, version.min(3), qh, ()));
                }
                "wl_output" if state.outputs.len() < MAX_OUTPUTS => state.outputs.push(Output {
                    proxy: registry.bind(name, version.min(4), qh, name),
                    xdg: None,
                    geometry: OutputGeometry {
                        id: name,
                        ..OutputGeometry::default()
                    },
                }),
                "wl_seat" if state.seats.len() < 16 => state
                    .seats
                    .push((registry.bind(name, version.min(8), qh, ()), None)),
                "wl_output" | "wl_seat" => {
                    state.result = Some(Err(
                        "Too many desktop outputs or seats for pointer capture".into(),
                    ));
                }
                _ => (),
            },
            wl_registry::Event::GlobalRemove { name }
                if state
                    .foreign
                    .as_ref()
                    .is_some_and(|foreign| foreign.removed(name)) =>
            {
                state.result = Some(Err(
                    "Foreign-toplevel manager disappeared during context capture".into(),
                ));
            }
            wl_registry::Event::GlobalRemove { name }
                if state
                    .outputs
                    .iter()
                    .any(|output| output.geometry.id == name) =>
            {
                state.result = Some(Err("Output disappeared during pointer capture".into()));
            }
            _ => (),
        }
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } => {
                if let Some(foreign) = &mut state.foreign {
                    if let Err(error) = foreign.toplevel(toplevel) {
                        state.result = Some(Err(error));
                    }
                } else {
                    // stop permits already queued announcements until finished.
                    toplevel.destroy();
                }
            }
            zwlr_foreign_toplevel_manager_v1::Event::Finished if state.foreign.is_some() => {
                state.result = Some(Err(
                    "Desktop ended foreign-toplevel capture before the snapshot".into(),
                ));
            }
            _ => (),
        }
    }

    wayland_client::event_created_child!(Probe, ZwlrForeignToplevelManagerV1, [
        0 => (ZwlrForeignToplevelHandleV1, ())
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for Probe {
    fn event(
        state: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(foreign) = &mut state.foreign
            && let Err(error) = foreign.event(handle, event)
        {
            state.result = Some(Err(error));
        }
    }
}

impl Dispatch<wl_callback::WlCallback, u32> for Probe {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        serial: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.completed_sync = *serial;
    }
}

impl Dispatch<wl_output::WlOutput, u32> for Probe {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state
            .outputs
            .iter_mut()
            .find(|output| output.geometry.id == *id)
        else {
            return;
        };
        match event {
            wl_output::Event::Geometry { transform, .. } => {
                output.geometry.transform = transform.into();
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => {
                output.geometry.mode = Some((width, height));
            }
            wl_output::Event::Name { name } => output.geometry.name = Some(name),
            _ => (),
        }
    }
}

impl Dispatch<ZxdgOutputV1, u32> for Probe {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state
            .outputs
            .iter_mut()
            .find(|output| output.geometry.id == *id)
        else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                output.geometry.position = Some((x, y));
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.geometry.logical_size = Some((width, height));
            }
            zxdg_output_v1::Event::Name { name } => output.geometry.name = Some(name),
            _ => (),
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Probe {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        (): &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            let Some((_, pointer)) = state
                .seats
                .iter_mut()
                .find(|(candidate, _)| candidate == seat)
            else {
                return;
            };
            if capabilities.contains(wl_seat::Capability::Pointer) && pointer.is_none() {
                *pointer = Some(seat.get_pointer(qh, ()));
            } else if !capabilities.contains(wl_seat::Capability::Pointer)
                && let Some(pointer) = pointer.take()
                && pointer.version() >= 3
            {
                pointer.release();
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u32> for Probe {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                if width == 0 || height == 0 || width > 65536 || height > 65536 {
                    state.result = Some(Err("Invalid pointer probe configure size".into()));
                    return;
                }
                let Some(surface) = state
                    .surfaces
                    .iter_mut()
                    .find(|surface| surface.layer == *layer)
                else {
                    return;
                };
                surface.size = (width, height);
                surface.viewport.set_destination(
                    i32::try_from(width).unwrap(),
                    i32::try_from(height).unwrap(),
                );
                surface.proxy.attach(state.buffer.as_ref(), 0, 0);
                surface.proxy.damage(0, 0, i32::MAX, i32::MAX);
                surface.proxy.commit();
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.result = Some(Err("Desktop closed the pointer probe".into()));
            }
            _ => (),
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if state.result.is_some() {
            return;
        }
        if let wl_pointer::Event::Enter {
            surface,
            surface_x,
            surface_y,
            ..
        } = event
            && let Some(surface) = state
                .surfaces
                .iter()
                .find(|candidate| candidate.captures_pointer && candidate.proxy == surface)
            && let Some(output) = state
                .outputs
                .iter()
                .find(|output| output.geometry.id == surface.output)
        {
            state.result = Some(snapshot(
                &output.geometry,
                Point::new(surface_x, surface_y),
                surface.size,
            ));
        }
    }
}

wayland_client::delegate_noop!(Probe: ignore WlCompositor);
wayland_client::delegate_noop!(Probe: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(Probe: ignore WlShmPool);
wayland_client::delegate_noop!(Probe: ignore WlBuffer);
wayland_client::delegate_noop!(Probe: ignore WlSurface);
wayland_client::delegate_noop!(Probe: ignore WlRegion);
wayland_client::delegate_noop!(Probe: ignore ZwlrLayerShellV1);
wayland_client::delegate_noop!(Probe: ignore WpViewporter);
wayland_client::delegate_noop!(Probe: ignore WpViewport);
wayland_client::delegate_noop!(Probe: ignore ZxdgOutputManagerV1);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hyprland::OutputTransform;
    use std::{collections::HashMap, io::Read};

    struct ForeignWindow {
        active: bool,
        done: bool,
        closed: bool,
    }

    impl Default for ForeignWindow {
        fn default() -> Self {
            Self {
                active: true,
                done: true,
                closed: false,
            }
        }
    }

    #[derive(Default)]
    struct Requests {
        foreign_bound: bool,
        mapped: bool,
        handles_destroyed: usize,
        manager_stopped: bool,
    }

    // A wire-level compositor fixture exercises the real Wayland connection,
    // registry, new-id dispatch, synchronization, and teardown. It deliberately
    // changes the active window as soon as a probe surface is created.
    struct ProtocolPeer {
        stream: UnixStream,
        windows: Option<Vec<ForeignWindow>>,
        objects: HashMap<u32, String>,
        layers: HashMap<u32, u32>,
        configured: Vec<u32>,
        pointer: Option<u32>,
        requests: Requests,
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_ne_bytes())
            .collect()
    }

    fn string(value: &str) -> Vec<u8> {
        let mut bytes = words(&[u32::try_from(value.len() + 1).unwrap()]);
        bytes.extend_from_slice(value.as_bytes());
        bytes.push(0);
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        bytes
    }

    fn word(bytes: &[u8], offset: usize) -> u32 {
        u32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    impl ProtocolPeer {
        fn send(&mut self, object: u32, opcode: u16, body: &[u8]) -> std::io::Result<()> {
            let size = u32::try_from(body.len() + 8).unwrap();
            let header = words(&[object, (size << 16) | u32::from(opcode)]);
            let result = self
                .stream
                .write_all(&header)
                .and_then(|()| self.stream.write_all(body));
            // The client can shut down its read side before trailing events arrive.
            // Keep draining the socket so queued cleanup requests are recorded.
            match result {
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                result => result,
            }
        }

        fn bind(&mut self, body: &[u8]) -> std::io::Result<()> {
            let length = usize::try_from(word(body, 4)).unwrap();
            let interface = std::str::from_utf8(&body[8..8 + length - 1])
                .unwrap()
                .to_owned();
            let id = word(body, body.len() - 4);
            self.objects.insert(id, interface.clone());
            match interface.as_str() {
                "wl_output" => {
                    self.send(
                        id,
                        0,
                        &[
                            words(&[0, 0, 320, 240, 0]),
                            string("Fixture"),
                            string("Output"),
                            words(&[0]),
                        ]
                        .concat(),
                    )?;
                    self.send(id, 1, &words(&[1, 800, 600, 60_000]))?;
                    self.send(id, 4, &string("TEST-1"))?;
                }
                "wl_seat" => self.send(id, 0, &words(&[1]))?,
                "zwlr_foreign_toplevel_manager_v1" => {
                    self.requests.foreign_bound = true;
                    for index in 0..self.windows.as_ref().unwrap().len() {
                        let handle = 0xff00_0000 + u32::try_from(index).unwrap();
                        self.objects.insert(handle, "foreign_handle".into());
                        self.send(id, 0, &words(&[handle]))?;
                        self.send(handle, 0, &string(&format!("Window {index}")))?;
                        self.send(handle, 1, &string(&format!("org.example.App{index}")))?;
                        let window = &self.windows.as_ref().unwrap()[index];
                        let (active, done, closed) = (window.active, window.done, window.closed);
                        let states = if active { words(&[2]) } else { Vec::new() };
                        self.send(
                            handle,
                            4,
                            &[words(&[u32::try_from(states.len()).unwrap()]), states].concat(),
                        )?;
                        if done {
                            self.send(handle, 5, &[])?;
                        }
                        if closed {
                            self.send(handle, 6, &[])?;
                        }
                    }
                }
                _ => (),
            }
            Ok(())
        }

        fn run(&mut self) -> std::io::Result<()> {
            loop {
                let mut header = [0; 8];
                self.stream.read_exact(&mut header)?;
                let object = word(&header, 0);
                let opcode = word(&header, 4) & 0xffff;
                let mut body = vec![0; usize::try_from(word(&header, 4) >> 16).unwrap() - 8];
                self.stream.read_exact(&mut body)?;
                let interface = self.objects.get(&object).unwrap().clone();
                match (interface.as_str(), opcode) {
                    ("wl_display", 1) => {
                        let registry = word(&body, 0);
                        self.objects.insert(registry, "wl_registry".into());
                        let mut globals = vec![
                            (1, "wl_compositor", 4),
                            (2, "wl_shm", 1),
                            (3, "zwlr_layer_shell_v1", 4),
                            (4, "wp_viewporter", 1),
                            (5, "zxdg_output_manager_v1", 3),
                            (6, "wl_output", 4),
                            (7, "wl_seat", 8),
                        ];
                        if self.windows.is_some() {
                            globals.push((8, "zwlr_foreign_toplevel_manager_v1", 3));
                        }
                        for (name, interface, version) in globals {
                            self.send(
                                registry,
                                0,
                                &[words(&[name]), string(interface), words(&[version])].concat(),
                            )?;
                        }
                    }
                    ("wl_display", 0) => {
                        let callback = word(&body, 0);
                        self.send(callback, 0, &words(&[0]))?;
                        self.send(1, 1, &words(&[callback]))?;
                    }
                    ("wl_registry", 0) => self.bind(&body)?,
                    ("zxdg_output_manager_v1", 1) => {
                        let id = word(&body, 0);
                        self.objects.insert(id, "zxdg_output_v1".into());
                        self.send(id, 0, &words(&[0, 0]))?;
                        self.send(id, 1, &words(&[800, 600]))?;
                        self.send(id, 2, &[])?;
                    }
                    ("wl_seat", 0) => {
                        let id = word(&body, 0);
                        self.pointer = Some(id);
                        self.objects.insert(id, "wl_pointer".into());
                    }
                    ("wl_shm", 0) => {
                        self.objects.insert(word(&body, 0), "wl_shm_pool".into());
                    }
                    ("wl_shm_pool", 0) => {
                        self.objects.insert(word(&body, 0), "wl_buffer".into());
                    }
                    ("wl_compositor", 0) => {
                        self.requests.mapped = true;
                        self.objects.insert(word(&body, 0), "wl_surface".into());
                        if self.requests.foreign_bound && self.requests.handles_destroyed == 0 {
                            self.send(0xff00_0000, 0, &string("Probe stole context"))?;
                            self.send(0xff00_0000, 5, &[])?;
                        }
                    }
                    ("wl_compositor", 1) => {
                        self.objects.insert(word(&body, 0), "wl_region".into());
                    }
                    ("wp_viewporter", 1) => {
                        self.objects.insert(word(&body, 0), "wp_viewport".into());
                    }
                    ("zwlr_layer_shell_v1", 0) => {
                        let layer = word(&body, 0);
                        self.objects.insert(layer, "zwlr_layer_surface_v1".into());
                        self.layers.insert(word(&body, 4), layer);
                    }
                    ("wl_surface", 6) => {
                        if self.configured.contains(&object) {
                            self.send(
                                self.pointer.unwrap(),
                                0,
                                &words(&[2, object, 128 * 256, 96 * 256]),
                            )?;
                        } else {
                            self.configured.push(object);
                            self.send(self.layers[&object], 0, &words(&[1, 800, 600]))?;
                        }
                    }
                    ("foreign_handle", 7) => self.requests.handles_destroyed += 1,
                    ("foreign_handle", _) => {
                        panic!("read-only capture sent handle opcode {opcode}")
                    }
                    ("zwlr_foreign_toplevel_manager_v1", 0) => {
                        self.requests.manager_stopped = true;
                        self.send(object, 1, &[])?;
                        self.send(1, 1, &words(&[object]))?;
                    }
                    _ => (),
                }
            }
        }
    }

    fn protocol_capture(
        windows: Option<Vec<ForeignWindow>>,
        needs_window: bool,
    ) -> (
        Result<(PointerSnapshot, Option<ActiveWindow>), String>,
        Requests,
    ) {
        protocol_peer(windows, |client| {
            capture_until(
                client,
                needs_window,
                Instant::now() + Duration::from_secs(1),
            )
        })
    }

    fn protocol_peer<T>(
        windows: Option<Vec<ForeignWindow>>,
        capture: impl FnOnce(UnixStream) -> Result<T, String>,
    ) -> (Result<T, String>, Requests) {
        let (client, server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let peer = std::thread::spawn(move || {
            let mut peer = ProtocolPeer {
                stream: server,
                windows,
                objects: HashMap::from([(1, "wl_display".into())]),
                layers: HashMap::new(),
                configured: Vec::new(),
                pointer: None,
                requests: Requests::default(),
            };
            let error = peer.run().unwrap_err();
            assert!(
                matches!(
                    error.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionReset
                ),
                "fixture failed: {error}"
            );
            peer.requests
        });
        let result = capture(client);
        (result, peer.join().unwrap())
    }

    #[test]
    fn window_only_capture_returns_atomic_context_without_creating_any_surface() {
        let (result, requests) =
            protocol_peer(Some(vec![ForeignWindow::default()]), capture_window);
        assert_eq!(result.unwrap().unwrap().class, "org.example.App0");
        assert!(!requests.mapped);
        assert_eq!(requests.handles_destroyed, 1);
        assert!(requests.manager_stopped);
    }

    #[test]
    fn window_only_capture_does_not_match_an_inactive_selected_application() {
        let (result, requests) = protocol_peer(
            Some(vec![ForeignWindow {
                active: false,
                ..ForeignWindow::default()
            }]),
            capture_window,
        );
        assert_eq!(result.unwrap(), None);
        assert!(!requests.mapped);
    }

    #[test]
    fn window_only_capture_reports_missing_protocol_and_incomplete_updates_without_surfaces() {
        let (result, requests) = protocol_peer(None, capture_window);
        assert!(
            result
                .unwrap_err()
                .contains("zwlr_foreign_toplevel_manager_v1")
        );
        assert!(!requests.mapped);
        let (result, requests) = protocol_peer(
            Some(vec![ForeignWindow {
                done: false,
                ..ForeignWindow::default()
            }]),
            |client| capture_window_until(client, Instant::now() + Duration::from_millis(60)),
        );
        assert!(result.unwrap_err().contains("timed out"));
        assert!(!requests.mapped);
    }

    #[test]
    fn foreign_context_is_captured_on_the_probe_connection_before_any_surface_is_created() {
        let (result, requests) = protocol_capture(Some(vec![ForeignWindow::default()]), true);
        let (pointer, window) = result.unwrap();
        assert_eq!(pointer.local, Point::new(128.0, 96.0));
        assert_eq!(
            window.unwrap(),
            ActiveWindow {
                class: "org.example.App0".into(),
                title: "Window 0".into(),
                ..ActiveWindow::default()
            }
        );
        assert!(requests.foreign_bound);
        assert!(requests.mapped);
        assert_eq!(requests.handles_destroyed, 1);
        assert!(requests.manager_stopped);
    }

    #[test]
    fn missing_foreign_protocol_has_an_explicit_error_before_any_probe_surface() {
        let (result, requests) = protocol_capture(None, true);
        assert!(
            result
                .unwrap_err()
                .contains("zwlr_foreign_toplevel_manager_v1")
        );
        assert!(!requests.mapped);
    }

    #[test]
    fn unconditioned_capture_does_not_require_or_bind_foreign_toplevels() {
        for windows in [None, Some(vec![ForeignWindow::default()])] {
            let (result, requests) = protocol_capture(windows, false);
            assert!(result.unwrap().1.is_none());
            assert!(!requests.foreign_bound);
            assert!(requests.mapped);
        }
    }

    #[test]
    fn closed_foreign_toplevel_is_removed_before_focus_selection() {
        let (result, requests) = protocol_capture(
            Some(vec![
                ForeignWindow {
                    closed: true,
                    ..ForeignWindow::default()
                },
                ForeignWindow::default(),
            ]),
            true,
        );
        assert_eq!(result.unwrap().1.unwrap().class, "org.example.App1");
        assert_eq!(requests.handles_destroyed, 2);
    }

    #[test]
    fn ambiguous_foreign_activation_fails_before_any_probe_surface() {
        let (result, requests) = protocol_capture(
            Some(vec![ForeignWindow::default(), ForeignWindow::default()]),
            true,
        );
        assert!(result.unwrap_err().contains("multiple activated"));
        assert!(!requests.mapped);
    }

    #[test]
    fn incomplete_foreign_update_times_out_without_mapping_and_disconnects() {
        let (result, requests) = protocol_capture(
            Some(vec![ForeignWindow {
                done: false,
                ..ForeignWindow::default()
            }]),
            true,
        );
        assert!(result.unwrap_err().contains("timed out"));
        assert!(!requests.mapped);
    }

    #[test]
    fn foreign_toplevel_population_is_bounded_before_any_probe_surface() {
        let windows = std::iter::repeat_with(ForeignWindow::default)
            .take(1025)
            .collect();
        let (result, requests) = protocol_capture(Some(windows), true);
        assert!(result.unwrap_err().contains("Too many foreign toplevels"));
        assert!(!requests.mapped);
    }

    fn output() -> OutputGeometry {
        OutputGeometry {
            id: 8,
            name: Some("DP-2".into()),
            position: Some((-1200, -300)),
            logical_size: Some((1200, 800)),
            mode: Some((1200, 1800)),
            transform: 1,
        }
    }

    #[test]
    fn pointer_entry_preserves_exact_local_position_on_negative_rotated_fractional_output() {
        let result = snapshot(&output(), Point::new(123.75, 599.5), (1200, 800)).unwrap();
        assert_eq!(result.local, Point::new(123.75, 599.5));
        assert_eq!(result.global, Point::new(-1076.25, 299.5));
        assert!((result.monitor.scale - 1.5).abs() < f64::EPSILON);
        assert_eq!(result.monitor.transform, OutputTransform::Rotate90);
        assert_eq!(result.monitor.name, "DP-2");
        assert_eq!(result.monitor.physical_size.width, 1200);
    }

    #[test]
    fn probe_rejects_missing_metadata_instead_of_guessing_output_origin_or_name() {
        let mut value = output();
        value.position = None;
        assert!(snapshot(&value, Point::new(10.0, 20.0), (1200, 800)).is_err());
        value = output();
        value.name = None;
        assert!(snapshot(&value, Point::new(10.0, 20.0), (1200, 800)).is_err());
    }

    #[test]
    fn probe_rejects_out_of_bounds_nonfinite_and_changed_output_geometry() {
        for local in [
            Point::new(-1.0, 10.0),
            Point::new(1201.0, 10.0),
            Point::new(f64::NAN, 1.0),
        ] {
            assert!(snapshot(&output(), local, (1200, 800)).is_err());
        }
        assert!(snapshot(&output(), Point::new(1.0, 2.0), (1100, 800)).is_err());
    }

    #[test]
    fn unresponsive_wayland_registry_times_out_and_closes_its_connection() {
        use std::io::Read;
        let (client, mut server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let start = Instant::now();
        let result = capture_until(client, false, start + Duration::from_millis(60));
        assert!(result.unwrap_err().contains("timed out"));
        assert!(start.elapsed() < Duration::from_millis(500));
        let mut requests = Vec::new();
        server
            .read_to_end(&mut requests)
            .expect("probe connection must close even while registry is stalled");
        assert!(
            !requests.is_empty(),
            "the real registry request must reach the peer"
        );
    }

    #[test]
    fn disconnected_wayland_peer_fails_without_waiting_for_the_deadline() {
        let (client, server) = UnixStream::pair().unwrap();
        drop(server);
        let start = Instant::now();
        assert!(capture_until(client, false, start + Duration::from_secs(1)).is_err());
        assert!(start.elapsed() < Duration::from_millis(500));
    }
}
