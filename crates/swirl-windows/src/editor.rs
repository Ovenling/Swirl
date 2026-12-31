//! Physical monitor bounds available for a regular desktop window.
use windows_sys::Win32::{
    Foundation::POINT,
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
};

#[derive(Clone, Copy)]
pub struct WorkArea {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Exclude the taskbar and any other reserved edges on the selected monitor.
#[must_use]
pub fn work_area(x: i32, y: i32) -> Option<WorkArea> {
    let mut info = MONITORINFO {
        cbSize: u32::try_from(std::mem::size_of::<MONITORINFO>()).ok()?,
        ..Default::default()
    };
    // SAFETY: the input is a screen point by value. The output has the expected
    // size and stays alive until GetMonitorInfoW finishes writing the bounds.
    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return None;
        }
    }
    let bounds = info.rcWork;
    if bounds.right <= bounds.left || bounds.bottom <= bounds.top {
        return None;
    }
    Some(WorkArea {
        x: bounds.left,
        y: bounds.top,
        width: bounds.right.abs_diff(bounds.left),
        height: bounds.bottom.abs_diff(bounds.top),
    })
}
