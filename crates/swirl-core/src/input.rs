//! Validated, bounded keyboard actions, independent of the input backend.

use std::collections::HashSet;

/// One step in a keyboard macro.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InputStep {
    /// Press and release a chord, such as `Ctrl+Shift+p`.
    Hotkey(String),
    /// Hold one key until a matching release later in the same macro.
    KeyDown(String),
    /// Release a key held by this macro.
    KeyUp(String),
    /// Pause for this many milliseconds.
    Delay(u32),
    /// Set the clipboard to UTF-8 text and send the specified paste chord.
    Paste { text: String, keys: String },
}

/// A fully validated sequence. Construction rejects unbalanced held keys.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InputSequence(Vec<InputStep>);

impl InputSequence {
    /// Validates up to 128 steps, 30 seconds of delays, and 64 KiB of text.
    ///
    /// # Errors
    /// Returns a content-free reason for invalid keys, sizes, or key ordering.
    pub fn new(steps: Vec<InputStep>) -> Result<Self, &'static str> {
        if steps.is_empty() || steps.len() > 128 {
            return Err("input_step_limit");
        }
        let mut held = HashSet::new();
        let mut delay = 0u64;
        let mut bytes = 0usize;
        for step in &steps {
            match step {
                InputStep::Hotkey(value) => {
                    if chord(value)?.iter().any(|k| held.contains(k)) {
                        return Err("hotkey_overlaps_held_key");
                    }
                }
                InputStep::KeyDown(value) => {
                    if !held.insert(key(value)?) {
                        return Err("key_already_held");
                    }
                }
                InputStep::KeyUp(value) => {
                    if !held.remove(&key(value)?) {
                        return Err("key_not_held");
                    }
                }
                InputStep::Delay(ms) => delay += u64::from(*ms),
                InputStep::Paste { text, keys } => {
                    chord(keys)?;
                    if !held.is_empty() {
                        return Err("paste_with_held_keys");
                    }
                    if text.is_empty() || text.contains('\0') {
                        return Err("invalid_paste_text");
                    }
                    bytes += text.len();
                }
            }
        }
        if !held.is_empty() {
            return Err("unreleased_macro_key");
        }
        if delay > 30_000 || bytes > 65_536 {
            return Err("input_size_limit");
        }
        Ok(Self(steps))
    }

    /// Returns the validated steps in execution order.
    #[must_use]
    pub fn steps(&self) -> &[InputStep] {
        &self.0
    }
}

/// Normalizes modifier aliases or validates an XKB key name.
///
/// # Errors
/// Returns a content-free error for malformed key names.
pub fn key(value: &str) -> Result<String, &'static str> {
    let value = value.trim();
    let normalized = match value.to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "control_l" | "control_r" => "ctrl",
        "alt" | "alt_l" | "alt_r" => "alt",
        "shift" | "shift_l" | "shift_r" => "shift",
        "super" | "win" | "logo" | "meta" | "super_l" | "super_r" | "meta_l" | "meta_r" => "logo",
        "enter" => "Return",
        "escape" | "esc" => "Escape",
        "space" => "space",
        _ => value,
    };
    if normalized.is_empty()
        || normalized.len() > 64
        || !normalized
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err("invalid_input_key");
    }
    Ok(normalized.to_owned())
}

/// Splits a chord into unique keys, preserving press order.
///
/// # Errors
/// Returns a content-free error for malformed or duplicate keys.
pub fn chord(value: &str) -> Result<Vec<String>, &'static str> {
    if value.len() > 512 {
        return Err("invalid_input_chord");
    }
    let keys = value.split('+').map(key).collect::<Result<Vec<_>, _>>()?;
    if keys.len() > 8 || keys.iter().collect::<HashSet<_>>().len() != keys.len() {
        return Err("invalid_input_chord");
    }
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_order_aliases_and_bounded_payloads() {
        assert_eq!(
            chord("Control + Shift + p").unwrap(),
            ["ctrl", "shift", "p"]
        );
        assert!(
            InputSequence::new(vec![
                InputStep::KeyDown("Ctrl".into()),
                InputStep::Hotkey("a".into()),
                InputStep::KeyUp("control".into())
            ])
            .is_ok()
        );
        for steps in [
            vec![],
            vec![InputStep::KeyDown("a".into())],
            vec![InputStep::KeyUp("a".into())],
            vec![InputStep::Hotkey("Ctrl+ctrl".into())],
            vec![InputStep::Delay(30_001)],
            vec![InputStep::Paste {
                text: "\0".into(),
                keys: "Ctrl+v".into(),
            }],
        ] {
            assert!(InputSequence::new(steps).is_err());
        }
        assert!(
            InputSequence::new(vec![InputStep::Paste {
                text: "Привет 👋\nnext line".into(),
                keys: "Ctrl+Shift+v".into()
            }])
            .is_ok()
        );
    }
}
