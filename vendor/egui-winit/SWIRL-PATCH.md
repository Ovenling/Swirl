Based on egui-winit 0.33.3 from crates.io (MIT OR Apache-2.0).

Swirl adds opt-in, bounded key-edge capture in `on_keyboard_input`, before
clipboard command filtering and modifier removal. The editor enables it only
while a keyboard recorder is open and drains it each frame. Disabling recording
clears the queue. Events include modifier keys, down/up state, and capture time;
key repeat is excluded. Standard egui input behavior is unchanged.

This small adapter patch is needed because egui has no modifier-key events and
its Linux Modifiers value omits Super. Retain this hook when updating egui-winit.
