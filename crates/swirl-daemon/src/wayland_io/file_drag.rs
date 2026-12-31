//! Receive file drag offers on the daemon's own overlay surfaces.

use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rustix::fs::{self, OFlags};
use smithay_client_toolkit::data_device_manager::{ReadPipe, data_offer};
use swirl_control::file_uris::{MAX_URI_LIST_BYTES, decode_uri_list};
use swirl_core::geometry::Point;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    globals::GlobalList,
    protocol::{
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::{DndAction, WlDataDeviceManager},
        wl_data_offer::{self, WlDataOffer},
        wl_seat::WlSeat,
        wl_surface::WlSurface,
    },
};

use crate::runtime::Daemon;

const URI_LIST: &str = "text/uri-list";
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) enum FileDragEvent {
    Enter {
        invocation_id: u64,
    },
    Files {
        invocation_id: u64,
        paths: Vec<PathBuf>,
    },
    Motion {
        invocation_id: u64,
        position: Point,
    },
    Drop {
        invocation_id: u64,
        position: Point,
    },
    Leave {
        invocation_id: u64,
    },
}

#[derive(Default)]
pub(crate) struct FileDragTarget {
    manager: Option<WlDataDeviceManager>,
    devices: Vec<(WlSeat, WlDataDevice)>,
    drag: Option<Drag>,
    pending_leave: Option<u64>,
}

impl FileDragTarget {
    pub(crate) fn bind(globals: &GlobalList, qh: &QueueHandle<Daemon>) -> Self {
        Self {
            // Version 3 introduced explicit Copy/Move negotiation.
            manager: globals.bind(qh, 3..=3, ()).ok(),
            ..Self::default()
        }
    }

    pub(crate) fn is_available(&self) -> bool {
        !self.devices.is_empty()
    }

    pub(crate) fn add_seat(&mut self, qh: &QueueHandle<Daemon>, seat: &WlSeat) {
        if let Some(manager) = &self.manager
            && !self
                .devices
                .iter()
                .any(|(registered, _)| registered == seat)
        {
            self.devices
                .push((seat.clone(), manager.get_data_device(seat, qh, ())));
        }
    }

    pub(crate) fn remove_seat(&mut self, seat: &WlSeat) {
        if let Some(index) = self
            .devices
            .iter()
            .position(|(registered, _)| registered == seat)
        {
            let (_, device) = self.devices.swap_remove(index);
            self.leave(&device);
            device.release();
        }
    }

    pub(crate) fn cancel(&mut self, invocation_id: u64) {
        if self
            .drag
            .as_ref()
            .is_some_and(|drag| drag.invocation_id == invocation_id)
        {
            self.drag = None;
        }
        if self.pending_leave == Some(invocation_id) {
            self.pending_leave = None;
        }
    }

    pub(crate) fn transfer_fd(&self) -> Option<BorrowedFd<'_>> {
        match &self.drag.as_ref()?.transfer {
            Transfer::Reading { pipe, .. } => Some(pipe.as_fd()),
            _ => None,
        }
    }

    pub(crate) fn poll_interval(&self) -> Option<Duration> {
        if self.pending_leave.is_some() {
            return Some(Duration::ZERO);
        }
        self.drag
            .as_ref()
            .filter(|drag| !matches!(drag.transfer, Transfer::Ready))
            .map(|drag| drag.deadline.saturating_duration_since(Instant::now()))
    }

    fn enter(&mut self, drag: Drag) -> Option<FileDragEvent> {
        // Seat hotplug can produce more than one data device. The first drag
        // to reach an invocation owns it until it drops or leaves the overlay.
        if self.drag.is_some() {
            return None;
        }
        let event = FileDragEvent::Enter {
            invocation_id: drag.invocation_id,
        };
        // A leave/enter pair can be a crossing between two of our surfaces.
        if self.pending_leave == Some(drag.invocation_id) {
            self.pending_leave = None;
        }
        drag.offer.0.set_actions(DndAction::Copy, DndAction::Copy);
        self.drag = Some(drag);
        Some(event)
    }

    fn take_drag(&mut self, device: &WlDataDevice) -> Option<Drag> {
        if self
            .drag
            .as_ref()
            .is_some_and(|drag| &drag.device == device)
        {
            return self.drag.take();
        }
        None
    }

    fn leave(&mut self, device: &WlDataDevice) {
        if let Some(drag) = self.take_drag(device) {
            self.pending_leave = Some(drag.invocation_id);
        }
    }

    fn maintain(&mut self) -> Option<FileDragEvent> {
        if let Some(invocation_id) = self.pending_leave.take() {
            return Some(FileDragEvent::Leave { invocation_id });
        }
        let drag = self.drag.as_mut()?;
        match drag.read_paths() {
            Ok(Some(paths)) => Some(FileDragEvent::Files {
                invocation_id: drag.invocation_id,
                paths,
            }),
            Ok(None) => None,
            Err(error) => {
                let invocation_id = drag.invocation_id;
                eprintln!(
                    "event=file_drag_transfer_rejected invocation_id={invocation_id} reason={error}"
                );
                self.drag = None;
                Some(FileDragEvent::Leave { invocation_id })
            }
        }
    }
}

struct OfferedFiles(WlDataOffer);

impl OfferedFiles {
    fn metadata(&self) -> OfferMetadata {
        *self
            .0
            .data::<Mutex<OfferMetadata>>()
            .expect("file drag offer metadata")
            .lock()
            .expect("file drag offer metadata lock")
    }
}

impl Drop for OfferedFiles {
    fn drop(&mut self) {
        if self.0.is_alive() {
            self.0.destroy();
        }
    }
}

#[derive(Clone, Copy, Default)]
struct OfferMetadata {
    has_uri_list: bool,
    source_actions: Option<WEnum<DndAction>>,
    selected_action: Option<WEnum<DndAction>>,
}

impl OfferMetadata {
    fn supports_copy(self) -> bool {
        match self.source_actions {
            None => true,
            Some(WEnum::Value(actions)) => actions.contains(DndAction::Copy),
            Some(WEnum::Unknown(_)) => false,
        }
    }

    fn copy_selected(self) -> bool {
        self.selected_action == Some(WEnum::Value(DndAction::Copy))
    }
}

struct Drag {
    device: WlDataDevice,
    offer: OfferedFiles,
    surface: WlSurface,
    serial: u32,
    invocation_id: u64,
    position: Option<Point>,
    deadline: Instant,
    transfer: Transfer,
}

enum Transfer {
    Negotiating,
    Reading { pipe: ReadPipe, bytes: Vec<u8> },
    Ready,
}

impl Drag {
    fn read_paths(&mut self) -> io::Result<Option<Vec<PathBuf>>> {
        if matches!(self.transfer, Transfer::Ready) {
            return Ok(None);
        }
        let metadata = self.offer.metadata();
        if !metadata.supports_copy() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "source does not offer Copy",
            ));
        }
        if Instant::now() >= self.deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if matches!(self.transfer, Transfer::Negotiating) && metadata.copy_selected() {
            // Accept and read only after the compositor has selected Copy.
            // Read before the drop so the files can determine the menu.
            let pipe = data_offer::receive(&self.offer.0, URI_LIST.to_owned())?;
            fs::fcntl_setfl(&pipe, fs::fcntl_getfl(&pipe)? | OFlags::NONBLOCK)?;
            self.offer.0.accept(self.serial, Some(URI_LIST.to_owned()));
            self.transfer = Transfer::Reading {
                pipe,
                bytes: Vec::new(),
            };
        }
        let Transfer::Reading { pipe, bytes } = &mut self.transfer else {
            return Ok(None);
        };
        if !read_available(pipe, bytes, self.deadline)? {
            return Ok(None);
        }
        let paths = decode_uri_list(bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid or empty local file list",
            )
        })?;
        self.transfer = Transfer::Ready;
        Ok(Some(paths))
    }

    fn can_acknowledge_drop(&self) -> bool {
        let metadata = self.offer.metadata();
        !matches!(self.transfer, Transfer::Negotiating)
            && metadata.supports_copy()
            && metadata.copy_selected()
    }

    fn action_position(&self) -> Option<Point> {
        // Hyprland can report surface-center coordinates on Enter. A drop
        // without a Motion event must never select a wedge at that location.
        if matches!(self.transfer, Transfer::Ready) && self.can_acknowledge_drop() {
            return self.position;
        }
        None
    }
}

fn read_available(
    pipe: &mut impl Read,
    bytes: &mut Vec<u8>,
    deadline: Instant,
) -> io::Result<bool> {
    let mut buffer = [0; 8192];
    while Instant::now() < deadline {
        match pipe.read(&mut buffer) {
            Ok(0) => return Ok(true),
            Ok(count) if bytes.len() + count <= MAX_URI_LIST_BYTES => {
                bytes.extend_from_slice(&buffer[..count]);
            }
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "file list is too long",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) => return Err(error),
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

impl Daemon {
    pub(crate) fn maintain_file_drag_target(&mut self) {
        if let Some(event) = self.file_drag_target.maintain() {
            self.on_file_drag_event(event);
        }
    }

    fn file_drag_motion(&mut self, device: &WlDataDevice, position: Point) {
        let Some(drag) = self
            .file_drag_target
            .drag
            .as_mut()
            .filter(|drag| &drag.device == device)
        else {
            return;
        };
        let Some((invocation_id, position)) = self
            .overlay
            .wayland()
            .file_drag_position(&drag.surface, position)
        else {
            self.file_drag_target.leave(device);
            return;
        };
        if invocation_id == drag.invocation_id {
            drag.position = Some(position);
            self.on_file_drag_event(FileDragEvent::Motion {
                invocation_id,
                position,
            });
        }
    }

    fn file_drag_drop(&mut self, device: &WlDataDevice) {
        let Some(mut drag) = self.file_drag_target.take_drag(device) else {
            return;
        };
        let invocation_id = drag.invocation_id;
        if drag.can_acknowledge_drop() {
            if let Ok(Some(paths)) = drag.read_paths() {
                self.on_file_drag_event(FileDragEvent::Files {
                    invocation_id,
                    paths,
                });
            }
            // Acknowledge the Copy transport even when release selects no
            // action. Hyprland waits for finish after delivering a Drop.
            drag.offer.0.finish();
        }
        if let Some(position) = drag.action_position() {
            self.on_file_drag_event(FileDragEvent::Drop {
                invocation_id,
                position,
            });
        } else {
            self.on_file_drag_event(FileDragEvent::Leave { invocation_id });
        }
    }
}

impl Dispatch<WlDataDevice, ()> for Daemon {
    wayland_client::event_created_child!(Daemon, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, Mutex::<OfferMetadata>::default())
    ]);

    fn event(
        state: &mut Self,
        device: &WlDataDevice,
        event: wl_data_device::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Enter {
                serial,
                surface,
                x,
                y,
                id,
            } => {
                let offer = id.map(OfferedFiles);
                let Some((invocation_id, _)) = state
                    .overlay
                    .wayland()
                    .file_drag_position(&surface, Point::new(x, y))
                else {
                    return;
                };
                let Some(offer) = offer.filter(|offer| offer.metadata().has_uri_list) else {
                    if state.file_drag_target.drag.is_none() {
                        state.on_file_drag_event(FileDragEvent::Leave { invocation_id });
                    }
                    return;
                };
                let drag = Drag {
                    device: device.clone(),
                    offer,
                    surface,
                    serial,
                    invocation_id,
                    position: None,
                    deadline: Instant::now() + TRANSFER_TIMEOUT,
                    transfer: Transfer::Negotiating,
                };
                if let Some(event) = state.file_drag_target.enter(drag) {
                    state.on_file_drag_event(event);
                }
            }
            wl_data_device::Event::Leave => state.file_drag_target.leave(device),
            wl_data_device::Event::Motion { x, y, .. } => {
                state.file_drag_motion(device, Point::new(x, y));
            }
            wl_data_device::Event::Drop => state.file_drag_drop(device),
            wl_data_device::Event::Selection { id: Some(offer) } => offer.destroy(),
            _ => (),
        }
    }
}

impl Dispatch<WlDataOffer, Mutex<OfferMetadata>> for Daemon {
    fn event(
        _: &mut Self,
        _: &WlDataOffer,
        event: wl_data_offer::Event,
        metadata: &Mutex<OfferMetadata>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Some compositors send source and selected actions before enter.
        let mut metadata = metadata.lock().expect("file drag offer metadata lock");
        match event {
            wl_data_offer::Event::Offer { mime_type } => {
                metadata.has_uri_list |= mime_type == URI_LIST;
            }
            wl_data_offer::Event::SourceActions { source_actions } => {
                metadata.source_actions = Some(source_actions);
            }
            wl_data_offer::Event::Action { dnd_action } => {
                metadata.selected_action = Some(dnd_action);
            }
            _ => (),
        }
    }
}

wayland_client::delegate_noop!(Daemon: WlDataDeviceManager);

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    use super::*;

    #[test]
    fn receives_a_file_list_without_waiting_for_a_writer() {
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + TRANSFER_TIMEOUT;
        let mut bytes = Vec::new();

        writer.write_all(b"file:///tmp/first\r\n").unwrap();
        assert!(!read_available(&mut reader, &mut bytes, deadline).unwrap());
        writer.write_all(b"file:///tmp/second\r\n").unwrap();
        drop(writer);

        assert!(read_available(&mut reader, &mut bytes, deadline).unwrap());
        assert_eq!(bytes, b"file:///tmp/first\r\nfile:///tmp/second\r\n");
    }

    #[test]
    fn rejects_a_file_list_beyond_the_transfer_limit() {
        let mut payload = vec![b'x'; MAX_URI_LIST_BYTES + 1];
        let mut bytes = Vec::new();
        let deadline = Instant::now() + TRANSFER_TIMEOUT;

        let error = read_available(&mut payload.as_slice(), &mut bytes, deadline).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        payload.pop();
        bytes.clear();
        assert!(read_available(&mut payload.as_slice(), &mut bytes, deadline).unwrap());
        assert_eq!(bytes.len(), MAX_URI_LIST_BYTES);
    }

    #[test]
    fn requires_the_compositor_to_select_copy() {
        let mut offer = OfferMetadata {
            source_actions: Some(WEnum::Value(DndAction::Copy | DndAction::Move)),
            ..OfferMetadata::default()
        };
        assert!(offer.supports_copy());
        assert!(!offer.copy_selected());

        offer.selected_action = Some(WEnum::Value(DndAction::Copy));
        assert!(offer.copy_selected());

        offer.selected_action = Some(WEnum::Value(DndAction::Move));
        assert!(!offer.copy_selected());

        offer.source_actions = Some(WEnum::Value(DndAction::Move));
        assert!(!offer.supports_copy());
    }
}
