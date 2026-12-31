//! Native surface role selection; the renderer remains shared.

use smithay_client_toolkit::shell::{
    WaylandSurface,
    wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerSurface},
};
use wayland_client::{
    Connection, QueueHandle,
    globals::GlobalList,
    protocol::{wl_output, wl_surface},
};

use crate::{
    hyprland::{ActiveWindow, PointerSnapshot},
    runtime::Daemon,
};

#[cfg(feature = "gnome")]
use {
    crate::gnome::Bridge,
    smithay_client_toolkit::shell::xdg::{
        XdgShell,
        window::{Window, WindowDecorations},
    },
    std::{
        cell::Cell,
        rc::Rc,
        time::{Duration, Instant},
    },
};

#[derive(Debug, PartialEq, Eq)]
enum Backend {
    Layer,
    Gnome,
}

fn select_backend(layer: bool, gnome: bool) -> Result<Backend, &'static str> {
    if layer {
        Ok(Backend::Layer)
    } else if gnome {
        Ok(Backend::Gnome)
    } else {
        Err(
            "this compositor does not provide layer-shell; GNOME requires the swirl-gnome build and the enabled ing.ovenl.swirl extension",
        )
    }
}

pub(crate) enum OverlayShell {
    Layer(LayerShell, u32),
    #[cfg(feature = "gnome")]
    Gnome {
        shell: XdgShell,
        bridge: Rc<Bridge>,
    },
}

impl OverlayShell {
    pub(crate) fn bind(
        globals: &GlobalList,
        qh: &QueueHandle<Daemon>,
        connection: &Connection,
    ) -> Result<Self, String> {
        let server_pid = rustix::net::sockopt::socket_peercred(connection)
            .map_err(|error| format!("could not authenticate the Wayland server: {error}"))?
            .pid
            .as_raw_nonzero()
            .get()
            .unsigned_abs();
        let layer = globals
            .contents()
            .with_list(|list| list.iter().any(|g| g.interface == "zwlr_layer_shell_v1"));
        match select_backend(layer, cfg!(feature = "gnome"))? {
            Backend::Layer => LayerShell::bind(globals, qh)
                .map(|shell| Self::Layer(shell, server_pid))
                .map_err(|e| e.to_string()),
            #[cfg(feature = "gnome")]
            Backend::Gnome => Ok(Self::Gnome {
                bridge: Bridge::connect(server_pid)?,
                shell: XdgShell::bind(globals, qh).map_err(|e| e.to_string())?,
            }),
            #[cfg(not(feature = "gnome"))]
            Backend::Gnome => unreachable!("selection is gated by the GNOME feature"),
        }
    }

    pub(crate) fn is_gnome(&self) -> bool {
        match self {
            Self::Layer(..) => false,
            #[cfg(feature = "gnome")]
            Self::Gnome { .. } => true,
        }
    }

    pub(crate) fn capture(
        &self,
        needs_window: bool,
    ) -> Result<(PointerSnapshot, Option<ActiveWindow>), String> {
        match self {
            Self::Layer(_, server_pid) => crate::desktop::capture(*server_pid, needs_window),
            #[cfg(feature = "gnome")]
            Self::Gnome { bridge, .. } => bridge.snapshot(),
        }
    }

    #[cfg_attr(not(feature = "gnome"), allow(clippy::unnecessary_wraps))]
    pub(crate) fn check(&self) -> Result<bool, String> {
        match self {
            Self::Layer(..) => Ok(false),
            #[cfg(feature = "gnome")]
            Self::Gnome { bridge, .. } => bridge.check(),
        }
    }

    pub(crate) fn create_layer_surface(
        &self,
        qh: &QueueHandle<Daemon>,
        surface: wl_surface::WlSurface,
        layer: Layer,
        namespace: Option<&str>,
        output: Option<&wl_output::WlOutput>,
    ) -> OverlaySurface {
        match self {
            Self::Layer(shell, _) => OverlaySurface::Layer(
                shell.create_layer_surface(qh, surface, layer, namespace, output),
            ),
            #[cfg(feature = "gnome")]
            Self::Gnome { shell, bridge } => {
                let id = uuid::Uuid::new_v4().to_string();
                let window = shell.create_window(surface, WindowDecorations::ClientOnly, qh);
                window.set_app_id("ing.ovenl.swirl.gnome");
                window.set_title(format!("swirl:{}:{id}", bridge.token()));
                OverlaySurface::Gnome(Rc::new(GnomeSurface {
                    window,
                    bridge: Rc::clone(bridge),
                    id,
                    primary: namespace == Some("swirl"),
                    geometry: Cell::new(None),
                    keyboard: Cell::new(false),
                    ready: Cell::new(false),
                    bootstrapped: Cell::new(false),
                    started: Instant::now(),
                }))
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum OverlaySurface {
    Layer(LayerSurface),
    #[cfg(feature = "gnome")]
    Gnome(Rc<GnomeSurface>),
}

#[cfg(feature = "gnome")]
type NativeGeometry = ((i32, i32), (u32, u32));

#[cfg(feature = "gnome")]
#[derive(Debug)]
pub(crate) struct GnomeSurface {
    window: Window,
    bridge: Rc<Bridge>,
    id: String,
    primary: bool,
    geometry: Cell<Option<NativeGeometry>>,
    keyboard: Cell<bool>,
    ready: Cell<bool>,
    bootstrapped: Cell<bool>,
    started: Instant,
}

#[cfg(feature = "gnome")]
impl Drop for GnomeSurface {
    fn drop(&mut self) {
        self.bridge.release(&self.id);
    }
}

impl WaylandSurface for OverlaySurface {
    fn wl_surface(&self) -> &wl_surface::WlSurface {
        match self {
            Self::Layer(layer) => layer.wl_surface(),
            #[cfg(feature = "gnome")]
            Self::Gnome(surface) => surface.window.wl_surface(),
        }
    }
}

impl OverlaySurface {
    #[cfg_attr(not(feature = "gnome"), allow(clippy::unnecessary_wraps))]
    pub(crate) fn set_geometry(
        &self,
        origin: Option<(i32, i32)>,
        size: Option<(u32, u32)>,
    ) -> Result<(), String> {
        match self {
            Self::Layer(_) => {
                let _ = (origin, size);
                Ok(())
            }
            #[cfg(feature = "gnome")]
            Self::Gnome(surface) => {
                let origin = origin.ok_or("GNOME output has no logical origin")?;
                let size = size
                    .filter(|&(w, h)| w > 0 && h > 0 && w <= 65535 && h <= 65535)
                    .ok_or("GNOME output has no usable logical dimensions")?;
                if surface.geometry.replace(Some((origin, size))) != Some((origin, size)) {
                    surface.ready.set(false);
                    surface.window.set_min_size(Some(size));
                    surface.window.set_max_size(Some(size));
                }
                Ok(())
            }
        }
    }

    pub(crate) fn is_ready(&self) -> bool {
        match self {
            Self::Layer(_) => true,
            #[cfg(feature = "gnome")]
            Self::Gnome(surface) => surface.ready.get(),
        }
    }

    #[cfg_attr(not(feature = "gnome"), allow(clippy::unnecessary_wraps))]
    pub(crate) fn refresh_input(&self) -> Result<(), String> {
        match self {
            Self::Layer(_) => Ok(()),
            #[cfg(feature = "gnome")]
            Self::Gnome(surface) => {
                let (origin, size) = surface
                    .geometry
                    .get()
                    .ok_or("GNOME overlay geometry missing")?;
                if surface
                    .bridge
                    .place(&surface.id, origin, size, surface.keyboard.get())?
                {
                    Ok(())
                } else {
                    Err("GNOME menu placement was withdrawn before input became ready".into())
                }
            }
        }
    }

    #[cfg(feature = "gnome")]
    pub(crate) fn needs_bootstrap(&self) -> bool {
        matches!(self, Self::Gnome(surface) if !surface.bootstrapped.get())
    }

    #[cfg(feature = "gnome")]
    pub(crate) fn mark_bootstrapped(&self) {
        if let Self::Gnome(surface) = self {
            surface.bootstrapped.set(true);
        }
    }

    #[cfg_attr(not(feature = "gnome"), allow(clippy::unnecessary_wraps))]
    pub(crate) fn poll_ready(&self) -> Result<bool, String> {
        match self {
            Self::Layer(_) => Ok(true),
            #[cfg(feature = "gnome")]
            Self::Gnome(surface) => {
                if surface.ready.get() {
                    return Ok(true);
                }
                if surface.started.elapsed() >= Duration::from_secs(3) {
                    return Err("GNOME did not place the menu within three seconds".into());
                }
                let (origin, size) = surface
                    .geometry
                    .get()
                    .ok_or("GNOME overlay geometry missing")?;
                let ready =
                    surface
                        .bridge
                        .place(&surface.id, origin, size, surface.keyboard.get())?;
                surface.ready.set(ready);
                Ok(ready)
            }
        }
    }

    pub(crate) fn set_anchor(&self, anchor: Anchor) {
        match self {
            Self::Layer(layer) => layer.set_anchor(anchor),
            #[cfg(feature = "gnome")]
            Self::Gnome(_) => {}
        }
    }
    pub(crate) fn set_size(&self, width: u32, height: u32) {
        match self {
            Self::Layer(layer) => layer.set_size(width, height),
            #[cfg(feature = "gnome")]
            Self::Gnome(_) => {}
        }
    }
    pub(crate) fn set_exclusive_zone(&self, zone: i32) {
        match self {
            Self::Layer(layer) => layer.set_exclusive_zone(zone),
            #[cfg(feature = "gnome")]
            Self::Gnome(_) => {}
        }
    }
    pub(crate) fn set_keyboard_interactivity(&self, keyboard: KeyboardInteractivity) {
        match self {
            Self::Layer(layer) => layer.set_keyboard_interactivity(keyboard),
            #[cfg(feature = "gnome")]
            Self::Gnome(surface) => {
                let enabled = surface.primary && keyboard != KeyboardInteractivity::None;
                if surface.keyboard.replace(enabled) != enabled
                    && surface.ready.get()
                    && let Some((origin, size)) = surface.geometry.get()
                {
                    // Bridge errors are retained and checked on the next
                    // event-loop maintenance pass, including when idle.
                    let _ = surface.bridge.place(&surface.id, origin, size, enabled);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn layer_shell_is_preferred_even_in_a_gnome_enabled_build() {
        assert_eq!(super::select_backend(true, true), Ok(super::Backend::Layer));
        assert_eq!(
            super::select_backend(true, false),
            Ok(super::Backend::Layer)
        );
    }

    #[test]
    fn missing_layer_shell_requires_the_explicit_gnome_backend() {
        assert_eq!(
            super::select_backend(false, true),
            Ok(super::Backend::Gnome)
        );
        assert!(
            super::select_backend(false, false)
                .unwrap_err()
                .contains("swirl-gnome")
        );
    }
}
