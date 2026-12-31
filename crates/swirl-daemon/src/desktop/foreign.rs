//! Atomic, read-only snapshots from wlr foreign-toplevel events.

use crate::hyprland::ActiveWindow;
use smithay_client_toolkit::reexports::protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
};
use wayland_client::Proxy;

const MAX_TOPLEVELS: usize = 1024;
const MAX_TEXT_BYTES: usize = 16_384;
const MAX_STATE_BYTES: usize = 256;

#[derive(Default)]
pub(super) struct ForeignToplevels {
    manager: Option<(u32, ZwlrForeignToplevelManagerV1)>,
    windows: Vec<(ZwlrForeignToplevelHandleV1, Window)>,
    announced: usize,
}

impl ForeignToplevels {
    pub(super) fn bind(
        &mut self,
        name: u32,
        manager: ZwlrForeignToplevelManagerV1,
    ) -> Result<(), String> {
        if self.manager.is_some() {
            manager.stop();
            return Err("Desktop advertised multiple foreign-toplevel managers".into());
        }
        self.manager = Some((name, manager));
        Ok(())
    }

    pub(super) fn require_manager(&self) -> Result<(), String> {
        if self.manager.is_none() {
            return Err(
                "Focused application context requires zwlr_foreign_toplevel_manager_v1; on Wayfire enable the foreign-toplevel plugin"
                    .into(),
            );
        }
        Ok(())
    }

    pub(super) fn removed(&self, name: u32) -> bool {
        self.manager.as_ref().is_some_and(|(id, _)| *id == name)
    }

    pub(super) fn toplevel(&mut self, handle: ZwlrForeignToplevelHandleV1) -> Result<(), String> {
        // Count all announcements, including closed handles, to bound churn as
        // well as the number of windows retained for this one-shot snapshot.
        if self.announced >= MAX_TOPLEVELS {
            handle.destroy();
            return Err("Too many foreign toplevels for focused application capture".into());
        }
        self.announced += 1;
        self.windows.push((handle, Window::default()));
        Ok(())
    }

    pub(super) fn event(
        &mut self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
    ) -> Result<(), String> {
        let Some(index) = self
            .windows
            .iter()
            .position(|(candidate, _)| candidate == handle)
        else {
            return Ok(());
        };
        let window = &mut self.windows[index].1;
        match event {
            zwlr_foreign_toplevel_handle_v1::Event::Title { title } => window.title(title),
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => window.app_id(app_id),
            zwlr_foreign_toplevel_handle_v1::Event::State { state } => window.state(&state),
            zwlr_foreign_toplevel_handle_v1::Event::Done => window.done(),
            zwlr_foreign_toplevel_handle_v1::Event::Closed => {
                let (handle, _) = self.windows.swap_remove(index);
                handle.destroy();
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.windows
            .iter()
            .any(|(_, window)| window.committed.is_none() || window.dirty)
    }

    pub(super) fn snapshot(&self) -> Result<Option<ActiveWindow>, String> {
        self.require_manager()?;
        focused_window(self.windows.iter().map(|(_, window)| window))
    }
}

impl Drop for ForeignToplevels {
    fn drop(&mut self) {
        for (handle, _) in self.windows.drain(..) {
            handle.destroy();
        }
        if let Some((_, manager)) = self.manager.take()
            && manager.is_alive()
        {
            manager.stop();
        }
    }
}

#[derive(Default)]
struct Window {
    pending: ActiveWindow,
    activated: Option<bool>,
    committed: Option<(ActiveWindow, bool)>,
    dirty: bool,
}

impl Window {
    fn title(&mut self, title: String) -> Result<(), String> {
        if title.len() > MAX_TEXT_BYTES {
            return Err("Foreign toplevel title exceeds the capture limit".into());
        }
        self.pending.title = title;
        self.dirty = true;
        Ok(())
    }

    fn app_id(&mut self, app_id: String) -> Result<(), String> {
        if app_id.len() > MAX_TEXT_BYTES {
            return Err("Foreign toplevel app ID exceeds the capture limit".into());
        }
        self.pending.class = app_id;
        self.dirty = true;
        Ok(())
    }

    fn state(&mut self, state: &[u8]) -> Result<(), String> {
        if !state.len().is_multiple_of(4) || state.len() > MAX_STATE_BYTES {
            return Err("Foreign toplevel has a malformed or oversized state array".into());
        }
        // Wayland arrays use native-endian uint32 values. Unknown enum values
        // are harmless extensions; a truncated value must never imply focus.
        self.activated = Some(state.chunks_exact(4).any(|value| {
            u32::from_ne_bytes(value.try_into().unwrap())
                == u32::from(zwlr_foreign_toplevel_handle_v1::State::Activated)
        }));
        self.dirty = true;
        Ok(())
    }

    fn done(&mut self) -> Result<(), String> {
        let activated = self
            .activated
            .ok_or("Foreign toplevel omitted its initial activation state")?;
        self.committed = Some((self.pending.clone(), activated));
        self.dirty = false;
        Ok(())
    }
}

fn focused_window<'a>(
    windows: impl Iterator<Item = &'a Window>,
) -> Result<Option<ActiveWindow>, String> {
    let mut focused = None;
    for window in windows {
        let (value, activated) = window
            .committed
            .as_ref()
            .filter(|_| !window.dirty)
            .ok_or("Foreign toplevel update is incomplete (missing done)")?;
        if *activated && focused.replace(value.clone()).is_some() {
            return Err("Desktop reported multiple activated foreign toplevels".into());
        }
    }
    Ok(focused)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active() -> Window {
        let mut window = Window::default();
        window.title("Document – Editor".into()).unwrap();
        window.app_id("org.example.Editor".into()).unwrap();
        window.state(&2_u32.to_ne_bytes()).unwrap();
        window.done().unwrap();
        window
    }

    #[test]
    fn focused_window_preserves_reported_text_without_inventing_process_or_workspace() {
        let window = active();
        assert_eq!(
            focused_window(std::iter::once(&window)).unwrap(),
            Some(ActiveWindow {
                class: "org.example.Editor".into(),
                title: "Document – Editor".into(),
                ..ActiveWindow::default()
            })
        );
    }

    #[test]
    fn pending_changes_cannot_leak_or_reuse_stale_focus_before_done() {
        let mut window = active();
        window.title("Changed title".into()).unwrap();
        window.state(&[]).unwrap();
        assert!(focused_window(std::iter::once(&window)).is_err());
        assert_eq!(
            window.committed.as_ref().unwrap().0.title,
            "Document – Editor"
        );
        window.done().unwrap();
        assert_eq!(focused_window(std::iter::once(&window)).unwrap(), None);
        window.state(&2_u32.to_ne_bytes()).unwrap();
        window.done().unwrap();
        assert_eq!(
            focused_window(std::iter::once(&window))
                .unwrap()
                .unwrap()
                .title,
            "Changed title"
        );
    }

    #[test]
    fn incomplete_initial_state_does_not_mean_no_focused_window() {
        let mut window = Window::default();
        window.title("Incomplete".into()).unwrap();
        assert!(window.done().is_err());
        assert!(focused_window(std::iter::once(&window)).is_err());
    }

    #[test]
    fn simultaneous_activation_is_rejected_until_the_old_window_deactivates() {
        let first = active();
        let mut second = active();
        assert!(focused_window([&first, &second].into_iter()).is_err());
        second.state(&[]).unwrap();
        second.done().unwrap();
        assert_eq!(
            focused_window([&first, &second].into_iter())
                .unwrap()
                .unwrap()
                .class,
            "org.example.Editor"
        );
    }

    #[test]
    fn malformed_or_unbounded_state_and_text_are_rejected() {
        let mut window = Window::default();
        assert!(window.state(&[2, 0, 0]).is_err());
        assert!(window.state(&[0; 260]).is_err());
        assert!(window.title("x".repeat(16_385)).is_err());
        assert!(window.app_id("x".repeat(16_385)).is_err());
    }

    #[test]
    fn unknown_well_formed_states_do_not_hide_known_activation() {
        let mut window = Window::default();
        let states = [42_u32.to_ne_bytes(), 2_u32.to_ne_bytes()].concat();
        window.state(&states).unwrap();
        window.done().unwrap();
        assert!(focused_window(std::iter::once(&window)).unwrap().is_some());
    }
}
