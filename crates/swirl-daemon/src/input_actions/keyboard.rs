//! A private Wayland connection and virtual keyboard for one input sequence.

use super::{Budget, InputError};
use std::fs::File;
use std::io::Write;
use std::os::{fd::AsFd, unix::net::UnixStream};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, delegate_noop,
    protocol::{wl_callback, wl_registry, wl_seat::WlSeat},
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use xkbcommon::xkb;

#[derive(Default)]
struct State {
    seat: Option<WlSeat>,
    manager: Option<ZwpVirtualKeyboardManagerV1>,
    synced: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, 1, qh, ()));
                }
                "zwp_virtual_keyboard_manager_v1" if state.manager.is_none() => {
                    state.manager = Some(registry.bind(name, 1, qh, ()));
                }
                _ => (),
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.synced = true;
    }
}

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ignore ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ignore ZwpVirtualKeyboardV1);

struct Session {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
}

impl Session {
    // registry_queue_init and roundtrip can block indefinitely on a stalled
    // compositor. Shutdown must be able to join this worker even then.
    fn sync(&mut self, budget: &Budget<'_>) -> Result<(), InputError> {
        self.state.synced = false;
        self.connection.display().sync(&self.queue.handle(), ());
        while !self.state.synced {
            crate::wayland_io::dispatch_once(
                &self.connection,
                &mut self.queue,
                &mut self.state,
                budget.poll_interval()?,
            )
            .map_err(|_| InputError::BackendFailed)?;
        }
        Ok(())
    }
}

pub(super) struct Keyboard {
    session: Session,
    proxy: ZwpVirtualKeyboardV1,
    held: Vec<(u32, u32)>,
}

impl Keyboard {
    pub(super) fn connect(
        stream: UnixStream,
        map: &xkb::Keymap,
        budget: &Budget<'_>,
    ) -> Result<Self, InputError> {
        let connection = Connection::from_socket(stream).map_err(|_| InputError::Unavailable)?;
        let queue = connection.new_event_queue();
        let qh = queue.handle();
        connection.display().get_registry(&qh, ());
        let mut session = Session {
            connection,
            queue,
            state: State::default(),
        };
        session.sync(budget)?;
        let seat = session
            .state
            .seat
            .as_ref()
            .ok_or(InputError::BackendFailed)?;
        let manager = session
            .state
            .manager
            .as_ref()
            .ok_or(InputError::BackendFailed)?;
        let keyboard = manager.create_virtual_keyboard(seat, &qh, ());
        let mut keymap = map.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1).into_bytes();
        keymap.push(0);
        let mut file = File::from(
            rustix::fs::memfd_create("swirl-keymap", rustix::fs::MemfdFlags::CLOEXEC)
                .map_err(|_| InputError::Unavailable)?,
        );
        file.write_all(&keymap)
            .map_err(|_| InputError::Unavailable)?;
        let len = u32::try_from(keymap.len()).map_err(|_| InputError::Unavailable)?;
        keyboard.keymap(1, file.as_fd(), len);
        keyboard.modifiers(0, 0, 0, 0);
        session.sync(budget)?;
        Ok(Self {
            session,
            proxy: keyboard,
            held: Vec::new(),
        })
    }

    pub(super) fn send(
        &mut self,
        code: u32,
        mask: u32,
        down: bool,
        budget: &Budget<'_>,
    ) -> Result<(), InputError> {
        if down {
            self.held.push((code, mask));
        } else {
            self.proxy.key(0, code, 0);
            self.held.retain(|&(held, _)| held != code);
        }
        let modifiers = self.held.iter().fold(0, |bits, &(_, mask)| bits | mask);
        self.proxy.modifiers(modifiers, 0, 0, 0);
        if down {
            self.proxy.key(0, code, 1);
        }
        self.session.sync(budget)
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        // Also runs if shutdown interrupts a delay or a round trip mid-chord.
        for &(code, _) in self.held.iter().rev() {
            self.proxy.key(0, code, 0);
        }
        self.proxy.modifiers(0, 0, 0, 0);
        self.proxy.destroy();
        let _ = self.session.connection.flush();
    }
}
