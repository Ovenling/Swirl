//! Run an already validated Swirl input macro on the active X display.
//! Resolve the whole plan before pressing keys, and release our keys even
//! if a later step times out or the daemon is asked to stop.
use super::{Budget, InputError, Keymap, Step, expand_shift};
use ovenling_x11::{
    Desktop, Keyboard, Keysym,
    x11rb::{
        CURRENT_TIME,
        connection::Connection,
        protocol::{
            xproto::{ConnectionExt as _, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, KeyButMask},
            xtest::ConnectionExt as _,
        },
    },
};
use std::time::Duration;

struct Input {
    d: Desktop,
    pressed: Vec<u8>,
}
impl Drop for Input {
    fn drop(&mut self) {
        for code in self.pressed.drain(..).rev() {
            let _ = self.d.xtest_fake_input(
                KEY_RELEASE_EVENT,
                code,
                CURRENT_TIME,
                self.d.root,
                0,
                0,
                0,
            );
        }
        let _ = self.d.flush();
    }
}
fn copy(text: &str) -> Result<(), InputError> {
    ovenling_x11::selection::publish_text(text).map_err(|_| InputError::BackendFailed)
}
pub(super) fn execute(
    mut plan: Vec<Step<'_>>,
    keymap: &Keymap,
    budget: &Budget<'_>,
) -> Result<(), InputError> {
    let d = Desktop::connect().map_err(|_| InputError::Unavailable)?;
    d.xtest_get_version(2, 2)
        .map_err(|_| InputError::Unavailable)?
        .reply()
        .map_err(|_| InputError::Unavailable)?;
    let keys = Keyboard::load(&d).map_err(|_| InputError::Unavailable)?;
    let (shift, _) = keys.code(Keysym::Shift_L).ok_or(InputError::InvalidKey)?;
    for step in &mut plan {
        if let Step::Key { code, mask, .. } = step {
            let id = (*code + 8).into();
            let shifted = u32::from(*mask == 1);
            let sym = keymap
                .key_get_syms_by_level(id, 0, shifted)
                .first()
                .or_else(|| keymap.key_get_syms_by_level(id, 0, 0).first())
                .ok_or(InputError::InvalidKey)?;
            let (physical, requires_shift) = keys.code(*sym).ok_or(InputError::InvalidKey)?;
            *code = u32::from(physical);
            *mask = u32::from(requires_shift);
        }
    }
    let plan = expand_shift(plan, shift.into());
    // Do not accidentally send the triggering shortcut's held modifiers.
    let modifiers = KeyButMask::CONTROL | KeyButMask::SHIFT | KeyButMask::MOD1 | KeyButMask::MOD4;
    let start = std::time::Instant::now();
    while d
        .pointer()
        .map_err(|_| InputError::Unavailable)?
        .mask
        .intersects(modifiers)
    {
        if start.elapsed() > Duration::from_secs(2) {
            return Err(InputError::Timeout);
        }
        budget.delay(10)?;
    }
    let mut input = Input { d, pressed: vec![] };
    for step in plan {
        budget.poll_interval()?;
        match step {
            Step::Key { code, down, .. } => {
                let code = u8::try_from(code).map_err(|_| InputError::InvalidKey)?;
                if down {
                    let pressed = input
                        .d
                        .query_keymap()
                        .map_err(|_| InputError::Unavailable)?
                        .reply()
                        .map_err(|_| InputError::Unavailable)?;
                    if pressed.keys[usize::from(code / 8)] & (1 << (code % 8)) != 0 {
                        return Err(InputError::BackendFailed);
                    }
                }
                let event = if down {
                    KEY_PRESS_EVENT
                } else {
                    KEY_RELEASE_EVENT
                };
                input
                    .d
                    .xtest_fake_input(event, code, CURRENT_TIME, input.d.root, 0, 0, 0)
                    .map_err(|_| InputError::BackendFailed)?
                    .check()
                    .map_err(|_| InputError::BackendFailed)?;
                if down {
                    input.pressed.push(code);
                } else {
                    input.pressed.retain(|key| *key != code);
                }
            }
            Step::Delay(ms) => budget.delay(ms)?,
            Step::Copy(text) => copy(text)?,
        }
    }
    Ok(())
}
