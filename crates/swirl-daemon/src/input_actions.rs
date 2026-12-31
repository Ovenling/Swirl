//! Serialized desktop input execution, kept off the presentation thread.

#[cfg(unix)]
mod keyboard;
#[cfg(unix)]
mod x11;

#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::{Seek, Write};
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use swirl_core::input::{InputSequence, InputStep, chord, key};

/// Content-free outcomes for input actions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputError {
    /// Unknown key name or malformed input sequence.
    InvalidKey,
    /// A required keyboard or clipboard resource was unavailable.
    Unavailable,
    /// The compositor or helper rejected the operation.
    BackendFailed,
    /// Input execution exceeded its bounded time budget.
    Timeout,
    /// The daemon is shutting down.
    Cancelled,
}

#[cfg(unix)]
type Keymap = xkbcommon::xkb::Keymap;
#[cfg(windows)]
struct Keymap;

#[cfg(windows)]
fn resolve_key(_: &Keymap, name: &str) -> Option<(u32, u32)> {
    use swirl_windows::actions::{shifted_key, virtual_key};
    virtual_key(name)
        .map(|key| (u32::from(key), 0))
        .or_else(|| shifted_key(name).map(|key| (u32::from(key), 1)))
}

#[cfg(unix)]
/// Creates the fixed US virtual keymap used to make shortcuts independent of physical layout.
#[must_use]
fn keyboard_map() -> Option<xkbcommon::xkb::Keymap> {
    use xkbcommon::xkb;
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    xkb::Keymap::new_from_names(
        &context,
        "evdev",
        "pc105",
        "us",
        "",
        Some(String::new()),
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
}

#[cfg(unix)]
/// Resolves a key to an evdev code and the modifier mask it needs or holds.
#[must_use]
fn resolve_key(map: &xkbcommon::xkb::Keymap, name: &str) -> Option<(u32, u32)> {
    use xkbcommon::xkb;
    let (name, modifier_name) = match name {
        "ctrl" => ("Control_L", Some("Control")),
        "shift" => ("Shift_L", Some("Shift")),
        "alt" => ("Alt_L", Some("Mod1")),
        "logo" => ("Super_L", Some("Mod4")),
        _ => (name, None),
    };
    let sym = xkb::keysym_from_name(name, xkb::KEYSYM_CASE_INSENSITIVE);
    if sym.raw() == 0 {
        return None;
    }
    let shift = 1 << map.mod_get_index("Shift");
    for level in 0..=1 {
        for code in map.min_keycode().raw()..=map.max_keycode().raw() {
            if map
                .key_get_syms_by_level(code.into(), 0, level)
                .contains(&sym)
            {
                let mask = modifier_name.map_or(if level == 1 { shift } else { 0 }, |name| {
                    1 << map.mod_get_index(name)
                });
                return Some((code.checked_sub(8)?, mask));
            }
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
enum Step<'a> {
    Key { code: u32, mask: u32, down: bool },
    Delay(u32),
    Copy(&'a str),
}

pub(crate) fn validate(sequence: &InputSequence) -> Result<(), InputError> {
    #[cfg(unix)]
    let map = keyboard_map().ok_or(InputError::Unavailable)?;
    #[cfg(windows)]
    let map = Keymap;
    compile(sequence, &map).map(drop)
}

// Resolve the whole sequence before touching the keyboard or clipboard.
fn compile<'a>(sequence: &'a InputSequence, map: &Keymap) -> Result<Vec<Step<'a>>, InputError> {
    let mut plan = Vec::new();
    let mut held = std::collections::HashSet::new();
    for step in sequence.steps() {
        match step {
            InputStep::Delay(ms) => plan.push(Step::Delay(*ms)),
            InputStep::KeyDown(k) | InputStep::KeyUp(k) => {
                let k = key(k).map_err(|_| InputError::InvalidKey)?;
                let (code, mask) = resolve_key(map, &k).ok_or(InputError::InvalidKey)?;
                let down = matches!(step, InputStep::KeyDown(_));
                let valid = if down {
                    held.insert(code)
                } else {
                    held.remove(&code)
                };
                if !valid {
                    return Err(InputError::InvalidKey);
                }
                plan.push(Step::Key { code, mask, down });
            }
            InputStep::Hotkey(keys) | InputStep::Paste { keys, .. } => {
                if let InputStep::Paste { text, .. } = step {
                    plan.push(Step::Copy(text));
                }
                let mut pressed = Vec::new();
                for k in chord(keys).map_err(|_| InputError::InvalidKey)? {
                    let (code, mask) = resolve_key(map, &k).ok_or(InputError::InvalidKey)?;
                    if !held.insert(code) {
                        return Err(InputError::InvalidKey);
                    }
                    plan.push(Step::Key {
                        code,
                        mask,
                        down: true,
                    });
                    pressed.push((code, mask));
                }
                // Let clients observe a complete key press before releasing it.
                plan.push(Step::Delay(20));
                for (code, mask) in pressed.into_iter().rev() {
                    held.remove(&code);
                    plan.push(Step::Key {
                        code,
                        mask,
                        down: false,
                    });
                }
                if matches!(step, InputStep::Paste { .. }) {
                    plan.push(Step::Delay(100));
                }
            }
        }
    }
    #[cfg(windows)]
    let plan = with_symbol_modifiers(plan);
    Ok(plan)
}

#[cfg(windows)]
fn with_symbol_modifiers(plan: Vec<Step<'_>>) -> Vec<Step<'_>> {
    // A symbol and an explicitly held Shift can overlap. Emit transitions at
    // the outermost press and release only, in the original macro order.
    let shift = u32::from(swirl_windows::actions::virtual_key("shift").expect("Shift key"));
    expand_shift(plan, shift)
}

fn expand_shift(plan: Vec<Step<'_>>, shift: u32) -> Vec<Step<'_>> {
    let mut owners = 0usize;
    let mut output = Vec::with_capacity(plan.len());
    for step in plan {
        let Step::Key { code, mask, down } = step else {
            output.push(step);
            continue;
        };
        let modified = mask == 1 || code == shift;
        if modified && down {
            if owners == 0 {
                output.push(Step::Key {
                    code: shift,
                    mask: 0,
                    down: true,
                });
            }
            owners += 1;
        }
        if code != shift {
            output.push(step);
        }
        if modified && !down {
            owners -= 1;
            if owners == 0 {
                output.push(Step::Key {
                    code: shift,
                    mask: 0,
                    down: false,
                });
            }
        }
    }
    output
}

struct Budget<'a> {
    stop: &'a AtomicBool,
    deadline: Instant,
}

impl Budget<'_> {
    fn poll_interval(&self) -> Result<Duration, InputError> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(InputError::Cancelled);
        }
        self.deadline
            .checked_duration_since(Instant::now())
            .map(|remaining| remaining.min(Duration::from_millis(10)))
            .ok_or(InputError::Timeout)
    }

    fn delay(&self, ms: u32) -> Result<(), InputError> {
        let end = Instant::now() + Duration::from_millis(u64::from(ms));
        while let Some(remaining) = end.checked_duration_since(Instant::now()) {
            std::thread::sleep(remaining.min(self.poll_interval()?));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn command(program: &str) -> Command {
    let mut c = Command::new(program);
    c.env_remove("WAYLAND_SOCKET")
        .env_remove("LISTEN_FDS")
        .env_remove("LISTEN_PID")
        .env_remove("LISTEN_FDNAMES")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c
}

#[cfg(unix)]
struct ChildGuard(Child);
#[cfg(unix)]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
fn run(c: &mut Command, budget: &Budget<'_>) -> Result<(), InputError> {
    budget.poll_interval()?;
    close_fds::set_fds_cloexec_threadsafe(3, &[]);
    let mut child = ChildGuard(c.spawn().map_err(|_| InputError::Unavailable)?);
    loop {
        if let Some(status) = child.0.try_wait().map_err(|_| InputError::BackendFailed)? {
            return if status.success() {
                Ok(())
            } else {
                Err(InputError::BackendFailed)
            };
        }
        std::thread::sleep(budget.poll_interval()?);
    }
}

#[cfg(unix)]
fn copy_text(text: &str, budget: &Budget<'_>) -> Result<(), InputError> {
    // Anonymous memory-backed stdin keeps text out of argv and the filesystem.
    let fd = rustix::fs::memfd_create("swirl-paste", rustix::fs::MemfdFlags::CLOEXEC)
        .map_err(|_| InputError::Unavailable)?;
    let mut input = File::from(fd);
    input
        .write_all(text.as_bytes())
        .map_err(|_| InputError::Unavailable)?;
    input.rewind().map_err(|_| InputError::Unavailable)?;
    // wl-copy's parent returns once its clipboard owner is ready.
    let wl_copy = std::env::var("SWIRL_WL_COPY").unwrap_or_else(|_| "wl-copy".into());
    run(
        command(&wl_copy)
            .args(["--type", "text/plain;charset=utf-8"])
            .stdin(input),
        &Budget {
            stop: budget.stop,
            deadline: budget.deadline.min(Instant::now() + Duration::from_secs(3)),
        },
    )
}

#[cfg(unix)]
pub(crate) fn execute(sequence: &InputSequence, stop: &AtomicBool) -> Result<(), InputError> {
    let budget = Budget {
        stop,
        deadline: Instant::now() + Duration::from_secs(60),
    };
    budget.poll_interval()?;
    let map = keyboard_map().ok_or(InputError::Unavailable)?;
    let plan = compile(sequence, &map)?;
    if ovenling_hotkeys::x11_session() {
        return x11::execute(plan, &map, &budget);
    }
    let stream = crate::desktop::input_socket().map_err(|_| InputError::Unavailable)?;
    let mut keyboard = keyboard::Keyboard::connect(stream, &map, &budget)?;
    // The surface has been hidden; give the compositor time to restore keyboard focus.
    budget.delay(100)?;
    for step in plan {
        budget.poll_interval()?;
        match step {
            Step::Key { code, mask, down } => keyboard.send(code, mask, down, &budget)?,
            Step::Delay(ms) => budget.delay(ms)?,
            Step::Copy(text) => copy_text(text, &budget)?,
        }
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn execute(
    sequence: &InputSequence,
    stop: &AtomicBool,
    target: Option<swirl_windows::actions::Foreground>,
) -> Result<(), InputError> {
    use swirl_windows::actions::{copy_text, key_event, key_is_down, modifiers_active};

    struct Pressed(Vec<u16>);
    impl Drop for Pressed {
        fn drop(&mut self) {
            // Cancellation, timeout and focus loss must never leave a modifier stuck.
            for key in self.0.drain(..).rev() {
                key_event(key, false);
            }
        }
    }

    let plan = compile(sequence, &Keymap)?;
    let target = target.ok_or(InputError::Unavailable)?;
    let budget = Budget {
        stop,
        deadline: Instant::now() + Duration::from_secs(60),
    };
    // Wait for the menu shortcut to be released and focus to settle. Do not
    // redirect the sequence to a window that appeared while the menu was open.
    let deadline = Instant::now() + Duration::from_millis(750);
    let action_keys: std::collections::HashSet<_> = plan
        .iter()
        .filter_map(|step| {
            if let Step::Key { code, .. } = step {
                u16::try_from(*code).ok()
            } else {
                None
            }
        })
        .collect();
    while !target.is_current() || modifiers_active() || action_keys.iter().copied().any(key_is_down)
    {
        if Instant::now() >= deadline {
            return Err(InputError::Unavailable);
        }
        budget.delay(10)?;
    }
    let mut pressed = Pressed(Vec::new());
    for step in plan {
        budget.poll_interval()?;
        if !target.is_current() {
            return Err(InputError::Cancelled);
        }
        match step {
            Step::Key { code, down, .. } => {
                let key = u16::try_from(code).map_err(|_| InputError::InvalidKey)?;
                if down && key_is_down(key) {
                    return Err(InputError::Unavailable);
                }
                if !key_event(key, down) {
                    return Err(InputError::BackendFailed);
                }
                if down {
                    pressed.0.push(key);
                } else {
                    pressed.0.retain(|k| *k != key);
                }
            }
            Step::Delay(ms) => {
                let mut remaining = ms;
                while remaining != 0 {
                    let slice = remaining.min(10);
                    budget.delay(slice)?;
                    if !target.is_current() {
                        return Err(InputError::Cancelled);
                    }
                    remaining -= slice;
                }
            }
            Step::Copy(text) => {
                if !copy_text(target, text) {
                    return Err(InputError::BackendFailed);
                }
            }
        }
    }
    Ok(())
}

#[cfg(all(windows, test))]
mod windows_tests {
    use super::*;

    #[test]
    fn windows_input_validates_all_keys_before_sending_any() {
        let plan = InputSequence::new(vec![
            InputStep::KeyDown("Ctrl".into()),
            InputStep::Hotkey("a".into()),
            InputStep::KeyUp("Ctrl".into()),
            InputStep::Paste {
                text: "Hello".into(),
                keys: "Ctrl+v".into(),
            },
        ])
        .unwrap();
        assert!(validate(&plan).is_ok());
        let shortcut =
            InputSequence::new(vec![InputStep::Hotkey("Ctrl + Alt + Space".into())]).unwrap();
        assert!(validate(&shortcut).is_ok());
        let implicit = InputSequence::new(vec![InputStep::Hotkey("Ctrl+plus".into())]).unwrap();
        let explicit =
            InputSequence::new(vec![InputStep::Hotkey("Ctrl+Shift+plus".into())]).unwrap();
        assert_eq!(compile(&implicit, &Keymap), compile(&explicit, &Keymap));
        for chord in ["Ctrl+A+a", "Ctrl+UnknownKey", "F25"] {
            let seq = InputSequence::new(vec![InputStep::Hotkey(chord.into())]).unwrap();
            assert_eq!(validate(&seq), Err(InputError::InvalidKey));
        }
        assert_eq!(
            execute(&plan, &AtomicBool::new(false), None),
            Err(InputError::Unavailable)
        );
    }
}

#[cfg(all(unix, test))]
mod tests {
    use super::*;
    use std::{io::Read, os::unix::net::UnixStream};

    fn event(code: u32, mask: u32, down: bool) -> Step<'static> {
        Step::Key { code, mask, down }
    }

    #[test]
    #[ignore = "subprocess fixture for timeout cleanup"]
    fn helper_wait() {
        std::thread::sleep(Duration::from_secs(10));
    }

    #[test]
    fn clipboard_child_is_bounded_and_cancellable() {
        let stop = AtomicBool::new(false);
        let mut helper = Command::new(std::env::current_exe().unwrap());
        helper
            .args(["--exact", "input_actions::tests::helper_wait", "--ignored"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let start = Instant::now();
        assert_eq!(
            run(
                &mut helper,
                &Budget {
                    stop: &stop,
                    deadline: start + Duration::from_millis(30)
                }
            ),
            Err(InputError::Timeout)
        );
        assert!(start.elapsed() < Duration::from_secs(2));
        stop.store(true, Ordering::Relaxed);
        assert_eq!(
            run(
                &mut helper,
                &Budget {
                    stop: &stop,
                    deadline: Instant::now() + Duration::from_secs(1)
                }
            ),
            Err(InputError::Cancelled)
        );
    }

    #[test]
    fn missing_virtual_keyboard_protocol_fails_during_setup() {
        let (client, mut server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let budget = Budget {
            stop: &AtomicBool::new(false),
            deadline: Instant::now() + Duration::from_secs(3),
        };
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let map = keyboard_map().unwrap();
                keyboard::Keyboard::connect(client, &map, &budget).map(drop)
            });
            // Respond to wl_display.sync without advertising any registry globals.
            let mut requests = [0; 24]; // get_registry and sync, 12 bytes each
            server.read_exact(&mut requests).unwrap();
            let callback = &requests[20..24];
            server.write_all(callback).unwrap();
            server.write_all(&(12_u32 << 16).to_ne_bytes()).unwrap();
            server.write_all(&0_u32.to_ne_bytes()).unwrap();
            assert_eq!(worker.join().unwrap(), Err(InputError::BackendFailed));
        });
    }

    #[test]
    fn stalled_registry_times_out_and_closes_the_keyboard_connection() {
        let (client, mut server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let map = keyboard_map().unwrap();
        let budget = Budget {
            stop: &AtomicBool::new(false),
            deadline: Instant::now() + Duration::from_millis(60),
        };
        let result = keyboard::Keyboard::connect(client, &map, &budget);
        assert!(matches!(result, Err(InputError::Timeout)));
        let mut requests = Vec::new();
        server.read_to_end(&mut requests).unwrap();
        assert!(!requests.is_empty());
    }

    #[test]
    fn shutdown_interrupts_a_stalled_wayland_sync_and_long_delays() {
        let (client, mut server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let stop = AtomicBool::new(false);
        let budget = Budget {
            stop: &stop,
            deadline: Instant::now() + Duration::from_secs(3),
        };
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let map = keyboard_map().unwrap();
                keyboard::Keyboard::connect(client, &map, &budget).map(drop)
            });
            server.read_exact(&mut [0; 8]).unwrap();
            let start = Instant::now();
            stop.store(true, Ordering::Relaxed);
            assert_eq!(worker.join().unwrap(), Err(InputError::Cancelled));
            assert_eq!(budget.delay(30_000), Err(InputError::Cancelled));
            assert!(start.elapsed() < Duration::from_secs(1));
        });
    }

    #[test]
    fn native_keymap_uses_real_key_positions_and_modifier_masks() {
        let map = keyboard_map().unwrap();
        assert_eq!(resolve_key(&map, "v"), Some((47, 0)));
        assert_eq!(resolve_key(&map, "ctrl"), Some((29, 4)));
        assert_eq!(resolve_key(&map, "A"), Some((30, 0)));
        assert_eq!(resolve_key(&map, "exclam"), Some((2, 1)));
        let alias_chord = InputSequence::new(vec![InputStep::Hotkey("a+A".into())]).unwrap();
        assert_eq!(validate(&alias_chord), Err(InputError::InvalidKey));
    }

    #[test]
    fn releases_chords_in_reverse_order_and_rejects_unknown_names() {
        let seq = InputSequence::new(vec![InputStep::Hotkey("Ctrl+Shift+p".into())]).unwrap();
        let map = keyboard_map().unwrap();
        let steps = compile(&seq, &map).unwrap();
        assert_eq!(
            steps,
            [
                event(29, 4, true),
                event(42, 1, true),
                event(25, 0, true),
                Step::Delay(20),
                event(25, 0, false),
                event(42, 1, false),
                event(29, 4, false),
            ]
        );
        let sequence =
            InputSequence::new(vec![InputStep::Hotkey("Not_A_Real_Key".into())]).unwrap();
        assert_eq!(validate(&sequence), Err(InputError::InvalidKey));
    }

    #[test]
    fn paste_copies_only_after_held_keys_are_released_and_uses_the_configured_chord() {
        let seq = InputSequence::new(vec![
            InputStep::KeyDown("Alt".into()),
            InputStep::Delay(10),
            InputStep::KeyUp("Alt".into()),
            InputStep::Paste {
                text: "Привет".into(),
                keys: "Shift+Insert".into(),
            },
        ])
        .unwrap();
        let map = keyboard_map().unwrap();
        let steps = compile(&seq, &map).unwrap();
        assert_eq!(
            steps,
            [
                event(56, 8, true),
                Step::Delay(10),
                event(56, 8, false),
                Step::Copy("Привет"),
                event(42, 1, true),
                event(110, 0, true),
                Step::Delay(20),
                event(110, 0, false),
                event(42, 1, false),
                Step::Delay(100),
            ]
        );
    }
}
