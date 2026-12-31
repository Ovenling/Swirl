//! Use the daemon's `RandR` names and monitor rectangles, including its Xinerama fallback.
use super::picker::{self, Drag, Painter};
use ovenling_x11::{
    Desktop, Keyboard, Keysym, Rect, Surface,
    x11rb::{
        CURRENT_TIME, NONE,
        connection::Connection,
        protocol::{
            Event,
            xproto::{ConnectionExt, EventMask, GrabMode, GrabStatus},
        },
    },
};
use rustix::event::{PollFd, PollFlags, poll};
use std::{io, sync::atomic::AtomicBool, time::Instant};

pub(super) fn monitors() -> Result<Vec<String>, String> {
    Desktop::connect()
        .and_then(|d| d.monitors())
        .map(|list| list.into_iter().map(|m| m.name).collect())
        .map_err(|error| error.to_string())
}

pub(super) fn select(output: Option<&str>, cancel: &AtomicBool) -> picker::Result {
    run(output, cancel).map_err(|error| error.to_string())
}

fn paint(
    painter: &mut Painter,
    surface: &mut Surface,
    drag: &Drag,
    pixels: &mut Vec<u8>,
) -> ovenling_x11::Result<()> {
    let Rect { width, height, .. } = surface.rect();
    if u64::from(width) * u64::from(height) > 40_000_000 {
        return Err(io::Error::other("Unsupported monitor dimensions").into());
    }
    pixels.resize(width as usize * height as usize * 4, 0);
    painter
        .paint(pixels, [width, height], drag, surface.composited())
        .map_err(io::Error::other)?;
    surface.present(pixels)
}

fn run(output: Option<&str>, cancel: &AtomicBool) -> ovenling_x11::Result<Option<[f64; 4]>> {
    let d = Desktop::connect()?;
    let keyboard = Keyboard::load(&d)?;
    let _ = d.watch_monitors();
    let mut surfaces = Vec::new();
    let mut painter = Painter::default();
    let mut pixels = Vec::new();
    let mut drag = Drag::default();
    for monitor in d
        .monitors()?
        .into_iter()
        .filter(|m| output.is_none_or(|name| name == m.name))
    {
        let mut surface = Surface::new(
            &d,
            monitor.rect,
            "ing.ovenl.swirl.picker",
            "Select screen area",
            true,
        )?;
        paint(&mut painter, &mut surface, &drag, &mut pixels)?;
        surface.show()?;
        surfaces.push(surface);
    }
    if surfaces.is_empty() {
        return Err(io::Error::other(picker::UNAVAILABLE).into());
    }
    grab_input(&d)?;
    let start = Instant::now();
    let mut active: Option<usize> = None;
    let local = |rect: Rect, x: i16, y: i16| -> egui::Pos2 {
        #[allow(clippy::cast_precision_loss)]
        egui::pos2(
            (i32::from(x) - rect.x) as f32,
            (i32::from(y) - rect.y) as f32,
        )
    };
    let wait = picker::WAIT.try_into()?;
    while picker::active(cancel, start) {
        let mut redraw = false;
        while let Some(event) = d.poll_for_event()? {
            match event {
                Event::KeyPress(e) if keyboard.symbol(e.detail, e.state) == Keysym::Escape => {
                    return Ok(None);
                }
                Event::ButtonPress(e) if e.detail == 3 => return Ok(None),
                Event::RandrNotify(_) | Event::RandrScreenChangeNotify(_) => return Ok(None),
                Event::ButtonPress(e) if e.detail == 1 => {
                    active = surfaces
                        .iter()
                        .position(|s| s.rect().contains(e.root_x.into(), e.root_y.into()));
                    if let Some(i) = active {
                        drag.press(local(surfaces[i].rect(), e.root_x, e.root_y));
                        redraw = true;
                    }
                }
                Event::MotionNotify(e) => {
                    if let Some(i) = active {
                        redraw |= drag.motion(local(surfaces[i].rect(), e.root_x, e.root_y));
                    }
                }
                Event::ButtonRelease(e) if e.detail == 1 => {
                    if let Some(i) = active {
                        let r = surfaces[i].rect();
                        return Ok(drag.release(local(r, e.root_x, e.root_y), [r.width, r.height]));
                    }
                }
                _ => {}
            }
        }
        if redraw && let Some(i) = active {
            paint(&mut painter, &mut surfaces[i], &drag, &mut pixels)?;
            d.flush()?;
        }
        poll(&mut [PollFd::new(&d, PollFlags::IN)], Some(&wait))?;
    }
    Ok(None)
}

fn grab_input(d: &Desktop) -> ovenling_x11::Result<()> {
    // This dedicated connection owns both grabs. Dropping it also releases them on errors.
    let font = d.generate_id()?;
    let cursor = d.generate_id()?;
    d.open_font(font, b"cursor")?;
    // XC_crosshair and its mask in the standard X cursor font.
    d.create_glyph_cursor(
        cursor,
        font,
        font,
        34,
        35,
        0,
        0,
        0,
        u16::MAX,
        u16::MAX,
        u16::MAX,
    )?;
    let mask = EventMask::POINTER_MOTION | EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE;
    let pointer = d
        .grab_pointer(
            false,
            d.root,
            mask,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            NONE,
            cursor,
            CURRENT_TIME,
        )?
        .reply()?
        .status;
    let keyboard = d
        .grab_keyboard(
            false,
            d.root,
            CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )?
        .reply()?
        .status;
    if pointer != GrabStatus::SUCCESS || keyboard != GrabStatus::SUCCESS {
        return Err(io::Error::other("Another app is using the mouse or keyboard").into());
    }
    Ok(())
}
