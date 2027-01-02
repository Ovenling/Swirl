//! Recorded input is staged until applied; recording never sends input.
use super::{EditorApp, Selection};
use egui_winit::CapturedKey;
use swirl_daemon::config::{RawAction, RawInputStep};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ShortcutKind {
    Menu,
    Paste,
}

pub(super) struct ShortcutRecording {
    selection: Selection,
    kind: ShortcutKind,
    held: Vec<&'static str>,
}

impl ShortcutRecording {
    pub(super) fn new(selection: Selection, kind: ShortcutKind) -> Self {
        Self {
            selection,
            kind,
            held: Vec::new(),
        }
    }

    pub(super) fn matches(&self, selection: &Selection, kind: ShortcutKind) -> bool {
        self.selection == *selection && self.kind == kind
    }

    fn paste_chord(
        &mut self,
        native: &[egui_winit::CapturedKeyEvent],
        events: &[egui::Event],
    ) -> Option<String> {
        if native.is_empty() {
            return events.iter().find_map(|event| {
                let (key, pressed, modifiers) = input_key(event)?;
                pressed.then(|| chord(key, modifiers)).flatten()
            });
        }
        for event in native {
            match event.key {
                CapturedKey::Modifier(name) if event.pressed && !self.held.contains(&name) => {
                    self.held.push(name);
                }
                CapturedKey::Modifier(name) if !event.pressed && self.held.contains(&name) => {
                    return Some(self.held.join("+"));
                }
                CapturedKey::Key(key) if event.pressed => {
                    let mut modifiers = event.modifiers;
                    modifiers.ctrl |= self.held.contains(&"Ctrl");
                    modifiers.alt |= self.held.contains(&"Alt");
                    modifiers.shift |= self.held.contains(&"Shift");
                    modifiers.mac_cmd |= self.held.contains(&"Super");
                    if let Some(keys) = chord(key, modifiers) {
                        return Some(keys);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

fn take_input_events(ctx: &egui::Context) -> Vec<egui::Event> {
    ctx.input_mut(|input| {
        let mut events = Vec::new();
        input.events.retain(|event| {
            let captured = matches!(
                event,
                egui::Event::Key { .. }
                    | egui::Event::Text(_)
                    | egui::Event::Copy
                    | egui::Event::Cut
                    | egui::Event::Paste(_)
            );
            if captured {
                events.push(event.clone());
            }
            !captured
        });
        events
    })
}

fn input_key(event: &egui::Event) -> Option<(egui::Key, bool, egui::Modifiers)> {
    use egui::{Event, Key, Modifiers};
    match *event {
        Event::Copy => Some((Key::C, true, Modifiers::CTRL)),
        Event::Cut => Some((Key::X, true, Modifiers::CTRL)),
        Event::Paste(_) => Some((Key::V, true, Modifiers::CTRL)),
        Event::Key {
            key,
            pressed,
            repeat: false,
            modifiers,
            ..
        } => Some((key, pressed, modifiers)),
        _ => None,
    }
}

#[allow(clippy::struct_excessive_bools)] // Independent recording mode, source, timing, and lifecycle flags.
pub(super) struct ActionRecording {
    selection: Selection,
    macro_mode: bool,
    native: bool,
    chords: Vec<(String, f64)>,
    events: Vec<(RawInputStep, f64)>,
    held: Vec<String>,
    pauses: bool,
    stopped: bool,
    replacement: Option<(Vec<RawInputStep>, usize)>,
}
impl ActionRecording {
    pub(super) fn new(selection: Selection, macro_mode: bool) -> Self {
        Self {
            selection,
            macro_mode,
            native: false,
            chords: Vec::new(),
            events: Vec::new(),
            held: Vec::new(),
            pauses: false,
            stopped: false,
            replacement: None,
        }
    }
    pub(super) fn single(selection: Selection, steps: Vec<RawInputStep>, index: usize) -> Self {
        let mut result = Self::new(selection, true);
        result.replacement = Some((steps, index));
        result
    }
    fn key(&mut self, key: String, down: bool, time: f64) {
        if self.stopped {
            return;
        }
        if self.replacement.is_some() {
            if down {
                self.events.push((RawInputStep::KeyDown { key }, time));
                self.stopped = true;
            }
            return;
        }
        if down {
            if self.held.contains(&key) {
                return;
            }
            // Reserve room for every held key's release and its delay.
            if self.events.len() + self.held.len() + 2 > 64 {
                return;
            }
            self.held.push(key.clone());
            self.events.push((RawInputStep::KeyDown { key }, time));
        } else if let Some(index) = self.held.iter().position(|held| held == &key) {
            self.held.remove(index);
            self.events.push((RawInputStep::KeyUp { key }, time));
        }
        if self.events.len() == 64 {
            self.stopped = true;
        }
    }
    fn modifiers(&mut self, modifiers: egui::Modifiers, time: f64) {
        for (key, down) in [
            ("Ctrl", modifiers.ctrl),
            ("Alt", modifiers.alt),
            ("Shift", modifiers.shift),
            (
                "Super",
                modifiers.mac_cmd || (modifiers.command && !modifiers.ctrl),
            ),
        ] {
            let held = self.held.iter().any(|value| value == key);
            if held != down {
                self.key(key.into(), down, time);
            }
        }
    }
    fn stop(&mut self, time: f64) {
        if self.replacement.is_none() {
            self.stopped = false;
            for key in self.held.clone().into_iter().rev() {
                self.key(key, false, time);
            }
        }
        self.stopped = true;
    }
    fn action(&self) -> RawAction {
        if let Some((original, index)) = &self.replacement {
            let mut steps = original.clone();
            if let Some((RawInputStep::KeyDown { key }, _)) = self.events.first() {
                steps[*index] = match &steps[*index] {
                    RawInputStep::KeyUp { .. } => RawInputStep::KeyUp { key: key.clone() },
                    RawInputStep::Hotkey { .. } => RawInputStep::Hotkey { keys: key.clone() },
                    _ => RawInputStep::KeyDown { key: key.clone() },
                };
            }
            return RawAction::Macro { steps };
        }
        if !self.macro_mode {
            return RawAction::Hotkey {
                keys: self.chords[0].0.clone(),
            };
        }
        let mut steps = Vec::new();
        let mut remaining = 30_000;
        for (index, (step, time)) in self.events.iter().enumerate() {
            steps.push(step.clone());
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let ms = if self.pauses {
                self.events.get(index + 1).map_or(16, |(_, next)| {
                    ((next - time) * 1000.0).clamp(0.0, 10_000.0) as u32
                })
            } else {
                16
            };
            let ms = ms.min(remaining);
            if ms > 0 {
                steps.push(RawInputStep::Delay { ms });
                remaining -= ms;
            }
        }
        RawAction::Macro { steps }
    }
}
impl EditorApp {
    pub(super) fn record_inline_shortcut(&mut self, ctx: &egui::Context) {
        let Some(mut recording) = self.recording_shortcut.take() else {
            return;
        };
        let events = take_input_events(ctx);
        let native = egui_winit::take_key_capture();
        if !ctx.input(|input| input.focused)
            || events
                .iter()
                .any(|event| matches!(input_key(event), Some((egui::Key::Escape, true, _))))
            || native.iter().any(|event| {
                event.pressed && matches!(event.key, CapturedKey::Key(egui::Key::Escape))
            })
        {
            return;
        }
        let path = recording.selection.path();
        match recording.kind {
            ShortcutKind::Paste => {
                if let Some(keys) = recording.paste_chord(&native, &events) {
                    self.queue_set(path.field("action").field("keys"), &keys);
                    return;
                }
            }
            ShortcutKind::Menu => {
                if native.iter().any(|event| {
                    event.pressed && matches!(event.key, CapturedKey::Modifier("Super"))
                }) {
                    self.queue_set(path.field("shortcut"), &"Super");
                    return;
                }
                if let Some((key, _, modifiers)) = events
                    .iter()
                    .filter_map(input_key)
                    .find(|(_, down, _)| *down)
                {
                    let value = events
                        .iter()
                        .find_map(|event| match event {
                            egui::Event::Text(value) => Some(value.as_str()),
                            _ => None,
                        })
                        .unwrap_or_else(|| key.name());
                    if !modifiers.ctrl
                        && !modifiers.alt
                        && !modifiers.mac_cmd
                        && swirl_core::menu::ItemShortcut::parse(value).is_some()
                    {
                        self.queue_set(path.field("shortcut"), &value);
                    } else {
                        self.report_error("Use a letter, symbol or function key. Navigation keys and modified shortcuts are reserved.".into());
                    }
                    return;
                }
            }
        }
        self.recording_shortcut = Some(recording);
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn record_action(&mut self, ctx: &egui::Context) {
        let Some(mut recording) = self.action_recording.take() else {
            return;
        };
        let events = take_input_events(ctx);
        let time = ctx.input(|i| i.time);
        let mut cancel = false;
        if !ctx.input(|i| i.focused) {
            recording.stop(time);
        }
        let native = egui_winit::take_key_capture();
        recording.native |= !native.is_empty();
        for event in native {
            let time = time - event.at.elapsed().as_secs_f64();
            let name = match event.key {
                CapturedKey::Modifier(name) => Some(name.to_owned()),
                CapturedKey::Key(key) => {
                    if key == egui::Key::Escape && recording.replacement.is_none() {
                        cancel = true;
                        break;
                    }
                    chord(key, egui::Modifiers::NONE)
                }
            };
            if let Some(name) = name {
                if recording.macro_mode {
                    recording.key(name, event.pressed, time);
                } else if !recording.stopped {
                    if matches!(event.key, CapturedKey::Modifier(_)) {
                        if event.pressed {
                            recording.held.push(name);
                        } else if !recording.held.is_empty() {
                            recording.chords.push((recording.held.join("+"), time));
                            recording.stopped = true;
                        }
                    } else if event.pressed {
                        let mut keys = recording.held.clone();
                        keys.push(name);
                        recording.chords.push((keys.join("+"), time));
                        recording.stopped = true;
                    }
                }
            }
        }
        for event in events {
            if recording.native {
                break;
            }

            if let Some((key, down, modifiers)) = input_key(&event) {
                if key == egui::Key::Escape && recording.replacement.is_none() {
                    cancel = true;
                    break;
                }
                if recording.macro_mode {
                    recording.modifiers(modifiers, time);
                    if let Some(name) = chord(key, egui::Modifiers::NONE) {
                        // egui-winit suppresses Paste key-down when the clipboard is empty.
                        if key == egui::Key::V
                            && !down
                            && modifiers.ctrl
                            && !recording.held.contains(&name)
                        {
                            recording.key(name.clone(), true, time);
                        }
                        recording.key(name, down, time);
                    }
                } else if down
                    && !recording.stopped
                    && let Some(keys) = chord(key, modifiers)
                {
                    recording.chords.push((keys, time));
                    recording.stopped = true;
                }
            }
        }
        if recording.macro_mode && !recording.native {
            recording.modifiers(ctx.input(|i| i.modifiers), time);
        }
        if !recording.macro_mode && !recording.stopped && !recording.native {
            let mods = ctx.input(|i| i.modifiers);
            if mods.mac_cmd || (mods.command && !mods.ctrl) {
                recording.held = vec!["Super".into()];
            } else if !recording.held.is_empty() {
                recording.chords.push(("Super".into(), time));
                recording.stopped = true;
            }
        }
        let mut apply = false;
        egui::Modal::new(egui::Id::new("record-action")).show(ctx, |ui| {
            ui.set_width(420.0_f32.min(ctx.content_rect().width() - 40.0));
            ui.set_height((ctx.content_rect().height() - 80.0).clamp(
                100.0,
                if recording.macro_mode && recording.replacement.is_none() {
                    500.0
                } else {
                    240.0
                },
            ));
            ui.heading(if recording.replacement.is_some() {
                "Record one key"
            } else if recording.macro_mode {
                "Record macro"
            } else {
                "Record shortcut"
            });
            ui.label(if recording.stopped {
                "Review the recorded keys."
            } else {
                "Press keys here. Nothing is executed."
            });
            if recording.macro_mode && recording.replacement.is_none() {
                ui.label("Each press and release is a separate step. Stop releases any held keys.");
                ui.checkbox(
                    &mut recording.pauses,
                    "Use recorded timing instead of 16 ms pauses",
                );
            }
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!recording.stopped, super::Icon::Stop.button("Stop"))
                    .on_hover_text("Stop recording")
                    .clicked()
                {
                    recording.stop(time);
                }
                if ui.add(super::Icon::Reset.button("Start over")).clicked() {
                    recording.chords.clear();
                    recording.events.clear();
                    recording.held.clear();
                    recording.stopped = false;
                }
                if ui
                    .add_enabled(
                        !recording.chords.is_empty() || !recording.events.is_empty(),
                        super::Icon::Check.button("Use recording"),
                    )
                    .clicked()
                {
                    recording.stop(time);
                    apply = true;
                }
                if ui.add(super::Icon::Close.button("Cancel")).clicked() {
                    cancel = true;
                }
            });
            ui.add_space(8.0);
            egui::ScrollArea::vertical()
                .id_salt("recorded-events")
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .max_height(ui.available_height())
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    if recording.macro_mode {
                        for (step, _) in &recording.events {
                            ui.label(step_label(step));
                        }
                    } else {
                        for (keys, _) in &recording.chords {
                            ui.label(keys);
                        }
                    }
                });
        });
        if cancel {
            return;
        }
        if apply {
            self.queue_set(
                recording.selection.path().field("action"),
                &recording.action(),
            );
        } else {
            self.action_recording = Some(recording);
        }
    }
}
pub(super) fn step_label(step: &RawInputStep) -> String {
    match step {
        RawInputStep::Hotkey { keys } => keys.clone(),
        RawInputStep::KeyDown { key } => format!("{key} down"),
        RawInputStep::KeyUp { key } => format!("{key} up"),
        RawInputStep::Delay { ms } => format!("Wait {ms} ms"),
        RawInputStep::Paste { text, .. } => format!("Paste {text}"),
    }
}
fn chord(key: egui::Key, modifiers: egui::Modifiers) -> Option<String> {
    use egui::Key;
    let name = match key {
        Key::ArrowUp => "Up",
        Key::ArrowDown => "Down",
        Key::ArrowLeft => "Left",
        Key::ArrowRight => "Right",
        Key::Enter => "Return",
        Key::Backspace => "BackSpace",
        Key::Space => "space",
        Key::PageUp => "Page_Up",
        Key::PageDown => "Page_Down",
        Key::Pipe => "bar",
        Key::Questionmark => "question",
        Key::Exclamationmark => "exclam",
        Key::OpenCurlyBracket => "braceleft",
        Key::CloseCurlyBracket => "braceright",
        Key::Plus => "plus",
        Key::Minus => "minus",
        Key::Equals => "equal",
        Key::Comma => "comma",
        Key::Period => "period",
        Key::Slash => "slash",
        Key::Backslash => "backslash",
        Key::Semicolon => "semicolon",
        Key::Colon => "colon",
        Key::Quote => "apostrophe",
        Key::Backtick => "grave",
        Key::OpenBracket => "bracketleft",
        Key::CloseBracket => "bracketright",
        _ => key.name(),
    };
    let mut parts = Vec::new();
    if modifiers.ctrl {
        parts.push("Ctrl".to_owned());
    }
    if modifiers.alt {
        parts.push("Alt".to_owned());
    }
    if modifiers.shift {
        parts.push("Shift".to_owned());
    }
    if modifiers.mac_cmd || (modifiers.command && !modifiers.ctrl) {
        parts.push("Super".to_owned());
    }
    parts.push(if name.len() == 1 {
        name.to_ascii_lowercase()
    } else {
        name.to_owned()
    });
    let keys = parts.join("+");
    swirl_core::input::chord(&keys).ok().map(|_| keys)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_chord_uses_native_modifiers_when_egui_filters_the_key() {
        let mut recording = ShortcutRecording::new(Selection::default(), ShortcutKind::Paste);
        let event = egui_winit::CapturedKeyEvent {
            key: CapturedKey::Key(egui::Key::V),
            pressed: true,
            at: std::time::Instant::now(),
            modifiers: egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
        };
        assert_eq!(
            recording.paste_chord(&[event], &[]).as_deref(),
            Some("Ctrl+Shift+v")
        );
    }

    #[test]
    fn recording_consumes_editor_shortcuts_and_cancel_preserves_action() {
        let ctx = egui::Context::default();
        let path =
            std::env::temp_dir().join(format!("swirl-action-record-{}.lua", uuid::Uuid::new_v4()));
        std::fs::write(&path, crate::document::NEW_CONFIG).unwrap();
        let mut app = EditorApp::create(&ctx, Some(path.clone()));
        app.choose(Selection {
            center: false,
            menu: 0,
            items: vec![0],
        });
        let original = app.document.source().unwrap();
        app.action_recording = Some(ActionRecording::new(app.selection.clone(), true));
        for key in [egui::Key::S, egui::Key::N, egui::Key::Escape] {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1515.0, 1038.0),
                    )),
                    events: vec![egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::CTRL,
                    }],
                    ..Default::default()
                },
                |ctx| app.frame_ui(ctx),
            );
            assert_eq!(app.document.source().unwrap(), original);
            assert!(app.pending.is_none());
        }
        assert!(app.action_recording.is_none());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            crate::document::NEW_CONFIG
        );
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn captures_modifiers_and_xkb_navigation_names() {
        assert_eq!(
            chord(egui::Key::T, egui::Modifiers::CTRL | egui::Modifiers::SHIFT).as_deref(),
            Some("Ctrl+Shift+t")
        );
        assert_eq!(
            chord(egui::Key::ArrowLeft, egui::Modifiers::NONE).as_deref(),
            Some("Left")
        );
        assert_eq!(
            chord(egui::Key::Plus, egui::Modifiers::NONE).as_deref(),
            Some("plus")
        );
    }
    #[test]
    fn macro_records_individual_edges_with_trailing_wait() {
        let mut r = ActionRecording::new(Selection::default(), true);
        r.modifiers(egui::Modifiers::CTRL, 0.0);
        r.modifiers(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, 0.1);
        r.key("f".into(), true, 0.2);
        r.key("f".into(), true, 0.3); // repeats do not add a second press
        r.key("f".into(), false, 0.4);
        r.modifiers(egui::Modifiers::CTRL, 0.5);
        r.modifiers(egui::Modifiers::NONE, 0.6);
        let RawAction::Macro { steps } = r.action() else {
            panic!()
        };
        assert_eq!(steps.len(), 12);
        let labels: Vec<_> = steps.iter().step_by(2).map(step_label).collect();
        assert_eq!(
            labels,
            [
                "Ctrl down",
                "Shift down",
                "f down",
                "f up",
                "Shift up",
                "Ctrl up"
            ]
        );
        assert!(
            steps
                .iter()
                .skip(1)
                .step_by(2)
                .all(|s| *s == RawInputStep::Delay { ms: 16 })
        );
    }
    #[test]
    fn stop_balances_keys_and_reserves_release_capacity() {
        let mut r = ActionRecording::new(Selection::default(), true);
        for i in 0..100 {
            r.key(format!("F{}", i + 1), true, 0.0);
        }
        r.stop(1.0);
        assert!(r.held.is_empty());
        let RawAction::Macro { steps } = r.action() else {
            panic!()
        };
        assert_eq!(steps.len(), 128);
    }
    #[test]
    fn single_key_recording_accepts_super_and_preserves_release() {
        let mut r = ActionRecording::single(
            Selection::default(),
            vec![RawInputStep::KeyUp { key: "a".into() }],
            0,
        );
        r.modifiers(
            egui::Modifiers {
                command: true,
                mac_cmd: true,
                ..Default::default()
            },
            0.0,
        );
        assert_eq!(
            r.action(),
            RawAction::Macro {
                steps: vec![RawInputStep::KeyUp {
                    key: "Super".into()
                }]
            }
        );
    }
}
