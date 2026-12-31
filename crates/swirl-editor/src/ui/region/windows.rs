//! One layered window per output on a dedicated Win32 message thread.
use super::picker::{self, Drag, Painter};
use std::{sync::atomic::AtomicBool, time::Instant};
use swirl_windows::window::{Display, Input, Window, displays};

pub(super) fn monitors() -> Result<Vec<String>, String> {
    Ok(displays()?.into_iter().map(|d| d.name).collect())
}

fn size(d: &Display) -> [u32; 2] {
    [d.width.unsigned_abs(), d.height.unsigned_abs()]
}

#[allow(clippy::cast_precision_loss)]
fn local(d: &Display, x: i32, y: i32) -> egui::Pos2 {
    egui::pos2((x - d.x) as f32, (y - d.y) as f32)
}

pub(super) fn select(output: Option<&str>, cancel: &AtomicBool) -> picker::Result {
    let mut targets = Vec::new();
    let mut drag = Drag::default();
    let mut painter = Painter::default();
    for display in displays()?
        .into_iter()
        .filter(|d| output.is_none_or(|name| name == d.name))
    {
        let mut window = Window::area_picker()?;
        window.paint(&display, |pixels| {
            painter.paint(pixels, size(&display), &drag, true)
        })?;
        if !window.show(!targets.is_empty()) {
            return Err("Could not show the area selector".into());
        }
        targets.push((display, window));
    }
    if targets.is_empty() {
        return Err(picker::UNAVAILABLE.into());
    }
    let mut active: Option<usize> = None;
    let start = Instant::now();
    while picker::active(cancel, start) {
        let mut redraw = false;
        for event in targets[0].1.events(Some(picker::WAIT)) {
            match event {
                Input::Back | Input::Key(27) | Input::Quit | Input::Cancel | Input::Blur => {
                    return Ok(None);
                }
                Input::Press(x, y) => {
                    active = targets.iter().position(|(d, _)| {
                        x >= d.x && y >= d.y && x < d.x + d.width && y < d.y + d.height
                    });
                    if let Some(i) = active {
                        drag.press(local(&targets[i].0, x, y));
                        redraw = true;
                    }
                }
                Input::Motion(x, y) => {
                    if let Some(i) = active {
                        redraw |= drag.motion(local(&targets[i].0, x, y));
                    }
                }
                Input::Release(x, y) => {
                    if let Some(i) = active {
                        let d = &targets[i].0;
                        return Ok(drag.release(local(d, x, y), size(d)));
                    }
                }
                _ => {}
            }
        }
        if redraw && let Some(i) = active {
            let (d, window) = &mut targets[i];
            window.paint(d, |pixels| painter.paint(pixels, size(d), &drag, true))?;
        }
    }
    Ok(None)
}
