//! Event-driven gamepad input and radial selection policy.
use gilrs::{Axis, Button, EventType, Gilrs};
#[cfg(unix)]
use smithay_client_toolkit::reexports::calloop::channel::{Channel, channel};
use std::collections::HashMap;
#[cfg(windows)]
use std::sync::mpsc::Receiver as Channel;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Input {
    Button(Button),
    Axis(Axis, f64),
    Disconnected,
}
#[derive(Clone, Copy, Debug)]
pub(crate) struct Event {
    pub device: usize,
    pub input: Input,
}

pub(crate) fn spawn() -> std::io::Result<Channel<Event>> {
    #[cfg(unix)]
    let (sender, receiver) = channel();
    #[cfg(windows)]
    let (sender, receiver) = std::sync::mpsc::sync_channel(64);
    std::thread::Builder::new()
        .name("swirl-gamepad".into())
        .spawn(move || {
            let mut gilrs = match Gilrs::new() {
                Ok(gilrs) => gilrs,
                Err(error) => {
                    eprintln!("event=gamepad state=unavailable error={error}");
                    return;
                }
            };
            eprintln!(
                "event=gamepad state=ready connected={}",
                gilrs.gamepads().count()
            );
            // The Linux backend blocks on input/hotplug events; no idle polling.
            while let Some(event) = gilrs.next_event_blocking(None) {
                let input = match event.event {
                    EventType::ButtonPressed(button, _) => Input::Button(button),
                    EventType::AxisChanged(
                        axis @ (Axis::LeftStickX | Axis::LeftStickY),
                        value,
                        _,
                    ) => Input::Axis(axis, f64::from(value)),
                    EventType::Disconnected => Input::Disconnected,
                    _ => continue,
                };
                if sender
                    .send(Event {
                        device: event.id.into(),
                        input,
                    })
                    .is_err()
                {
                    break;
                }
            }
        })?;
    Ok(receiver)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Command {
    Open,
    Confirm,
    Back,
    Cancel,
    Previous,
    Next,
}
pub(crate) fn button_command(button: Button) -> Option<Command> {
    match button {
        Button::Start => Some(Command::Open),
        Button::South => Some(Command::Confirm),
        Button::East => Some(Command::Back),
        Button::Select => Some(Command::Cancel),
        Button::DPadLeft | Button::DPadUp | Button::LeftTrigger => Some(Command::Previous),
        Button::DPadRight | Button::DPadDown | Button::RightTrigger => Some(Command::Next),
        _ => None,
    }
}

#[derive(Default)]
pub(crate) struct State {
    pub owner: Option<(u64, usize)>,
    ring: Option<(u64, u64)>,
    sticks: HashMap<usize, Stick>,
}
#[derive(Default)]
struct Stick {
    x: f64,
    y: f64,
    needs_neutral: bool,
}
impl State {
    pub fn enter_ring(&mut self, invocation: u64, generation: u64) {
        if self.ring != Some((invocation, generation)) {
            self.ring = Some((invocation, generation));
            for stick in self.sticks.values_mut() {
                stick.needs_neutral = stick.x.hypot(stick.y) > 0.25;
            }
        }
        if self.owner.is_some_and(|(id, _)| id != invocation) {
            self.owner = None;
        }
    }
    pub fn axis(&mut self, device: usize, axis: Axis, value: f64) -> Option<f64> {
        if !value.is_finite() {
            return None;
        }
        if !self.sticks.contains_key(&device) && self.sticks.len() >= 32 {
            return None;
        }
        let stick = self.sticks.entry(device).or_default();
        match axis {
            Axis::LeftStickX => stick.x = value.clamp(-1.0, 1.0),
            Axis::LeftStickY => stick.y = -value.clamp(-1.0, 1.0),
            _ => return None,
        }
        let distance = stick.x.hypot(stick.y);
        if distance <= 0.25 {
            stick.needs_neutral = false;
        }
        if stick.needs_neutral || distance < 0.45 {
            return None;
        }
        Some(stick.y.atan2(stick.x))
    }
    pub fn claim(&mut self, invocation: u64, device: usize) -> bool {
        if self.owner.is_none() {
            self.owner = Some((invocation, device));
        }
        self.owner == Some((invocation, device))
    }
    pub fn disconnect(&mut self, device: usize) -> Option<u64> {
        self.sticks.remove(&device);
        if self.owner.is_some_and(|(_, owner)| owner == device) {
            return self.owner.take().map(|(id, _)| id);
        }
        None
    }
}

pub(crate) fn nearest_index(
    angles: &[f64],
    direction: f64,
    selected: Option<usize>,
) -> Option<usize> {
    let distance = |angle: f64| {
        (angle - direction)
            .sin()
            .atan2((angle - direction).cos())
            .abs()
    };
    let best = angles
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| distance(**a).total_cmp(&distance(**b)))?
        .0;
    if let Some(selected) = selected.filter(|index| *index < angles.len())
        && distance(angles[selected]) <= distance(angles[best]) + 0.1
    {
        return Some(selected);
    }
    Some(best)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stick_deadzone_direction_and_return_to_neutral() {
        let mut state = State::default();
        state.enter_ring(1, 0);
        assert!(state.axis(1, Axis::LeftStickX, 0.2).is_none());
        assert_eq!(state.axis(1, Axis::LeftStickX, 0.8), Some(0.0));
        state.enter_ring(1, 1);
        assert!(state.axis(1, Axis::LeftStickX, 0.7).is_none());
        assert!(state.axis(1, Axis::LeftStickX, 0.0).is_none());
        assert_eq!(
            state.axis(1, Axis::LeftStickY, 0.8),
            Some(-std::f64::consts::FRAC_PI_2)
        );
        assert!(state.axis(1, Axis::LeftStickX, f64::NAN).is_none());
    }
    #[test]
    fn controls_and_ownership_are_scoped_to_an_invocation() {
        assert_eq!(button_command(Button::South), Some(Command::Confirm));
        assert_eq!(button_command(Button::East), Some(Command::Back));
        assert_eq!(button_command(Button::Select), Some(Command::Cancel));
        assert_eq!(button_command(Button::Start), Some(Command::Open));
        assert_eq!(button_command(Button::DPadRight), Some(Command::Next));
        let mut state = State::default();
        state.enter_ring(1, 0);
        assert!(state.claim(1, 1));
        assert!(!state.claim(1, 2));
        assert_eq!(state.disconnect(2), None);
        assert_eq!(state.disconnect(1), Some(1));
        state.enter_ring(2, 0);
        assert!(state.claim(2, 2));
    }
    #[test]
    fn angular_selection_handles_custom_angles_wrap_and_jitter() {
        let angles = [0.0, std::f64::consts::FRAC_PI_2, std::f64::consts::PI];
        assert_eq!(nearest_index(&angles, -0.01, None), Some(0));
        assert_eq!(
            nearest_index(&angles, std::f64::consts::PI + 0.01, None),
            Some(2)
        );
        assert_eq!(nearest_index(&angles, 0.79, Some(0)), Some(0));
        assert_eq!(nearest_index(&angles, 1.0, Some(0)), Some(1));
    }
}
