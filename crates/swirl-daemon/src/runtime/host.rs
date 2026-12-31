//! Native presentation is a session property. The session, action runner,
//! navigation and timing rules stay in the common daemon.
use super::{
    Arc, Connection, Daemon, FileLabels, MenuSnapshot, Overlay, OverlayConfig, OverlayError,
    OverlayHideOutcome, OverlayShowOutcome, Point, QueueHandle, hyprland,
};
use crate::overlay::x11;
use std::time::Duration;

pub(crate) enum Host {
    Wayland {
        overlay: Box<Overlay>,
        qh: QueueHandle<Daemon>,
        connection: Connection,
    },
    X11(Box<x11::Overlay>),
}

impl Host {
    /// This is only called from SCTK delegates registered by the Wayland source.
    pub(crate) fn wayland(&mut self) -> &mut Overlay {
        let Self::Wayland { overlay, .. } = self else {
            unreachable!("Wayland event without a Wayland source")
        };
        overlay
    }
    pub(super) fn is_visible(&self) -> bool {
        match self {
            Self::Wayland { overlay, .. } => overlay.is_visible(),
            Self::X11(x) => x.is_visible(),
        }
    }
    pub(super) fn flush(&self) {
        if let Self::Wayland { connection, .. } = self {
            let _ = connection.flush();
        }
    }
    pub(super) fn force_teardown(&mut self) {
        match self {
            Self::Wayland { overlay, .. } => overlay.force_teardown(),
            Self::X11(x) => x.teardown(),
        }
    }
    pub(super) fn take_error(&mut self) -> Option<OverlayError> {
        match self {
            Self::Wayland { overlay, .. } => overlay.take_error(),
            Self::X11(_) => None,
        }
    }
    pub(super) fn maintenance_timeout(&self) -> Option<Duration> {
        match self {
            Self::Wayland { overlay, .. } => overlay.maintenance_timeout(),
            Self::X11(x) => x.timeout(),
        }
    }
    pub(super) fn maintain(&mut self) -> Result<bool, OverlayError> {
        if let Self::Wayland { overlay, qh, .. } = self {
            overlay.maintain(qh)
        } else {
            Ok(false)
        }
    }
    pub(super) fn capture_context(
        &self,
        needs_window: bool,
    ) -> Result<(hyprland::PointerSnapshot, Option<hyprland::ActiveWindow>), String> {
        match self {
            Self::Wayland { overlay, .. } => overlay.capture_context(needs_window),
            Self::X11(x) => x.capture_context(needs_window),
        }
    }
    pub(super) fn show(
        &mut self,
        config: OverlayConfig,
    ) -> Result<OverlayShowOutcome, OverlayError> {
        match self {
            Self::Wayland { overlay, qh, .. } => overlay.show(qh, config),
            Self::X11(x) => x.show(config),
        }
    }
    pub(super) fn hide(&mut self, id: u64) -> Result<OverlayHideOutcome, OverlayError> {
        match self {
            Self::Wayland { overlay, qh, .. } => overlay.hide(qh, id),
            Self::X11(x) => x.hide(id),
        }
    }
    pub(super) fn set_pointer(&mut self, p: Point, dragging: bool) {
        match self {
            Self::Wayland { overlay, .. } => overlay.set_pointer(p, dragging),
            Self::X11(x) => x.set_pointer(Some(p), dragging),
        }
    }
    pub(super) fn clear_pointer(&mut self) {
        match self {
            Self::Wayland { overlay, .. } => overlay.clear_pointer(),
            Self::X11(x) => x.set_pointer(None, false),
        }
    }
    pub(super) fn set_selected(
        &mut self,
        id: u64,
        index: Option<usize>,
    ) -> Result<(), OverlayError> {
        match self {
            Self::Wayland { overlay, qh, .. } => overlay.set_selected(qh, id, index),
            Self::X11(x) => x.set_selected(id, index),
        }
    }
    pub(super) fn set_ring(
        &mut self,
        id: u64,
        generation: u64,
        path: &[String],
        center: Point,
        parents: &[Point],
    ) -> Result<(), OverlayError> {
        match self {
            Self::Wayland { overlay, qh, .. } => {
                overlay.set_ring(qh, id, generation, path, center, parents)
            }
            Self::X11(x) => x.set_ring(id, generation, path, center, parents),
        }
    }
    pub(super) fn replace_file_ring(
        &mut self,
        id: u64,
        generation: u64,
        menu: Arc<MenuSnapshot>,
        center: Point,
        labels: FileLabels,
    ) -> Result<(), OverlayError> {
        match self {
            Self::Wayland { overlay, qh, .. } => {
                overlay.replace_file_ring(qh, id, generation, menu, center, labels)
            }
            Self::X11(x) => x.replace_file_ring(id, generation, menu, center, labels),
        }
    }
    pub(super) fn supports_input_probe(&self) -> bool {
        matches!(self,Self::Wayland{overlay,..} if overlay.supports_input_probe())
    }
    pub(super) fn has_input_probe(&self, id: u64) -> bool {
        matches!(self,Self::Wayland{overlay,..} if overlay.has_input_probe(id))
    }
    pub(super) fn has_pointer_focus(&self) -> bool {
        match self {
            Self::Wayland { overlay, .. } => overlay.has_pointer_focus(),
            Self::X11(_) => true,
        }
    }
    pub(super) fn reveal_input_probe(&mut self, id: u64) -> Result<(), OverlayError> {
        match self {
            Self::Wayland { overlay, qh, .. } => overlay.reveal_input_probe(qh, id),
            Self::X11(_) => Ok(()),
        }
    }
}
