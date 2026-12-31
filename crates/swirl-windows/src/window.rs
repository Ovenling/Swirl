//! The UI thread owns the native window and its premultiplied bitmap.
//! Like Rolling Pin, queue nested Win32 messages without borrowing the app.
use ovenling_windows::layered::Surface;
use std::{
    cell::RefCell,
    collections::VecDeque,
    io,
    mem::size_of,
    ptr::{null, null_mut},
    time::Duration,
};
use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::DwmFlush, Gdi::*},
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::w,
};
const CLASS: *const u16 = w!("ing.ovenl.swirl.overlay");

#[derive(Clone, Copy, Debug)]
pub enum Input {
    Motion(i32, i32),
    Press(i32, i32),
    Release(i32, i32),
    Key(u32),
    Character(char),
    Back,
    Blur,
    Cancel,
    Quit,
}

thread_local! { static EVENTS: RefCell<VecDeque<Input>> = const { RefCell::new(VecDeque::new()) }; }

fn push(input: Input) {
    EVENTS.with_borrow_mut(|events| {
        if matches!(input, Input::Motion(..)) && matches!(events.back(), Some(Input::Motion(..))) {
            events.pop_back();
        }
        if events.len() >= 1024 {
            events.clear();
            events.push_back(Input::Cancel);
        } else {
            events.push_back(input);
        }
    });
}

// A VM viewer or the previous window can leave the pointer unset. Windows
// does not always send WM_SETCURSOR before the first steering motion.
fn restore_missing_cursor() {
    // SAFETY: GetCursor and SetCursor refer to the calling UI thread. The
    // standard arrow is a shared system resource. Keep existing drag cursors.
    unsafe {
        if GetCursor().is_null() {
            let arrow = LoadCursorW(null_mut(), IDC_ARROW);
            if !arrow.is_null() {
                SetCursor(arrow);
            }
        }
    }
}

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let (x, y) = (i32::from(lparam as i16), i32::from((lparam >> 16) as i16));
    match message {
        WM_MOUSEMOVE => {
            restore_missing_cursor();
            push(Input::Motion(x, y));
        }
        WM_LBUTTONDOWN => push(Input::Press(x, y)),
        WM_LBUTTONUP => push(Input::Release(x, y)),
        WM_RBUTTONDOWN => push(Input::Back),
        WM_KEYDOWN | WM_SYSKEYDOWN if lparam & (1 << 30) == 0 => {
            if message == WM_SYSKEYDOWN && wparam == usize::from(VK_F4) {
                push(Input::Cancel);
            } else {
                push(Input::Key(wparam as u32));
            }
        }
        WM_CHAR | WM_SYSCHAR if lparam & (1 << 30) == 0 => {
            if let Some(c) = char::from_u32(wparam as u32).filter(|c| !c.is_control()) {
                push(Input::Character(c));
            }
        }
        WM_CLOSE | WM_DISPLAYCHANGE | WM_CANCELMODE => push(Input::Cancel),
        WM_KILLFOCUS => push(Input::Blur),
        WM_ENDSESSION if wparam != 0 => push(Input::Quit),
        WM_ERASEBKGND => return 1,
        // SAFETY: forward unhandled messages unchanged on the window thread.
        _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
    0
}

// Picker windows share a thread queue. Use virtual desktop coordinates and keep
// delivering the release to the starting monitor even across output boundaries.
unsafe extern "system" fn picker_procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_MOUSEACTIVATE {
        return MA_NOACTIVATE as LRESULT;
    }
    if matches!(message, WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP) {
        let mut p = POINT {
            x: i32::from(lparam as i16),
            y: i32::from((lparam >> 16) as i16),
        };
        // SAFETY: the window belongs to this callback thread and p is a writable stack point.
        unsafe {
            if ClientToScreen(hwnd, &mut p) == 0 {
                push(Input::Cancel);
                return 0;
            }
            if message == WM_LBUTTONDOWN {
                SetCapture(hwnd);
                push(Input::Press(p.x, p.y));
            } else if message == WM_LBUTTONUP {
                ReleaseCapture();
                push(Input::Release(p.x, p.y));
            } else {
                push(Input::Motion(p.x, p.y));
            }
        }
        return 0;
    }
    // SAFETY: forward the original arguments to the shared overlay procedure.
    unsafe { procedure(hwnd, message, wparam, lparam) }
}

#[derive(Clone, Debug)]
pub struct Display {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale: f64,
    pub pointer: (i32, i32),
}

impl Display {
    /// egui uses single precision for the monitor's 1× to 8× DPI scale.
    pub fn pixels_per_point(&self) -> f32 {
        self.scale as f32
    }
}

pub fn display() -> Result<Display, String> {
    let mut at = POINT::default();
    // SAFETY: GetCursorPos writes a stack point and MonitorFromPoint takes it by value.
    unsafe {
        if GetCursorPos(&mut at) == 0 {
            return Err(io::Error::last_os_error().to_string());
        }
        monitor_display(MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST), at)
    }
}

pub fn displays() -> Result<Vec<Display>, String> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> i32 {
        // SAFETY: EnumDisplayMonitors calls synchronously with the supplied vector pointer.
        unsafe { &mut *(data as *mut Vec<HMONITOR>) }.push(monitor);
        1
    }
    let mut monitors = Vec::<HMONITOR>::new();
    // SAFETY: monitors stays live for the entire enumeration and is only used by collect.
    if unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(collect),
            (&raw mut monitors) as LPARAM,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().to_string());
    }
    monitors
        .into_iter()
        .map(|monitor| monitor_display(monitor, POINT::default()))
        .collect()
}

fn monitor_display(monitor: HMONITOR, at: POINT) -> Result<Display, String> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let (mut dpi, mut vertical) = (96, 96);
    // SAFETY: both monitor queries write only into initialized stack values.
    unsafe {
        if GetMonitorInfoW(monitor, &mut info.monitorInfo) == 0 {
            return Err(io::Error::last_os_error().to_string());
        }
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut vertical) < 0 {
            dpi = 96;
        }
    }
    let rect = info.monitorInfo.rcMonitor;
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    if width < 1 || height < 1 || i64::from(width) * i64::from(height) > 40_000_000 {
        return Err("Unsupported display dimensions".into());
    }
    Ok(Display {
        name: String::from_utf16_lossy(&info.szDevice)
            .trim_end_matches('\0')
            .to_owned(),
        x: rect.left,
        y: rect.top,
        width,
        height,
        scale: (f64::from(dpi) / 96.).clamp(1., 8.),
        pointer: (at.x - rect.left, at.y - rect.top),
    })
}

#[derive(Clone, Copy)]
pub struct Wake(u32);
impl Wake {
    pub fn notify(self) {
        // SAFETY: WM_NULL contains no pointers and just wakes the UI thread.
        unsafe {
            PostThreadMessageW(self.0, WM_NULL, 0, 0);
        }
    }
}

pub fn key_down(key: u32) -> bool {
    // SAFETY: a read-only query of current button state.
    unsafe { GetAsyncKeyState(key as i32) < 0 }
}

pub struct Window {
    handle: HWND,
    surface: Option<Surface>,
    gpu: Option<crate::gpu::Gpu>,
    try_gpu: bool,
    bounds: Option<[i32; 4]>,
}

impl Window {
    pub fn new() -> Result<Self, String> {
        Self::create(false)
    }

    pub fn area_picker() -> Result<Self, String> {
        Self::create(true)
    }

    fn create(picker: bool) -> Result<Self, String> {
        // SAFETY: the class name and window procedure are static, and no
        // creation data is borrowed. HWND and GDI handles stay on this thread.
        unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let module = GetModuleHandleW(null());
            let class = WNDCLASSW {
                lpfnWndProc: Some(if picker { picker_procedure } else { procedure }),
                hInstance: module,
                lpszClassName: if picker {
                    w!("ing.ovenl.swirl.picker")
                } else {
                    CLASS
                },
                hCursor: LoadCursorW(null_mut(), if picker { IDC_CROSS } else { IDC_ARROW }),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0
                && (!picker || GetLastError() != ERROR_CLASS_ALREADY_EXISTS)
            {
                return Err(io::Error::last_os_error().to_string());
            }
            let handle = CreateWindowExW(
                WS_EX_TOOLWINDOW
                    | WS_EX_TOPMOST
                    | if picker {
                        WS_EX_LAYERED
                    } else {
                        WS_EX_NOREDIRECTIONBITMAP
                    },
                class.lpszClassName,
                w!("Swirl"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                module,
                null(),
            );
            if handle.is_null() {
                return Err(io::Error::last_os_error().to_string());
            }
            Ok(Self {
                handle,
                surface: None,
                gpu: None,
                try_gpu: !picker,
                bounds: None,
            })
        }
    }

    pub fn wake(&self) -> Wake {
        // SAFETY: creation of the window initialized this thread's queue.
        Wake(unsafe { GetCurrentThreadId() })
    }
    pub fn hwnd(&self) -> isize {
        self.handle as isize
    }
    /// Delay device and swap-chain allocation until the first invocation.
    pub fn present_gpu(
        &mut self,
        display: &Display,
        scale: f32,
        jobs: &mut [egui::ClippedPrimitive],
        delta: &egui::TexturesDelta,
    ) -> bool {
        if !self.try_gpu {
            return false;
        }
        let bounds = [display.x, display.y, display.width, display.height];
        if self.bounds != Some(bounds) {
            // SAFETY: this thread owns the overlay. Do not activate the
            // window when moving it during an external drag.
            if unsafe {
                SetWindowPos(
                    self.handle,
                    HWND_TOPMOST,
                    display.x,
                    display.y,
                    display.width,
                    display.height,
                    SWP_NOACTIVATE,
                )
            } != 0
            {
                self.bounds = Some(bounds);
            }
        }
        if self.gpu.is_none() {
            self.gpu = crate::gpu::Gpu::overlay(self.handle);
        }
        if self.bounds == Some(bounds)
            && self.gpu.as_mut().is_some_and(|g| {
                g.paint_overlay(
                    [display.width as u32, display.height as u32],
                    scale,
                    jobs,
                    delta,
                )
            })
        {
            return true;
        }
        self.gpu = None;
        self.try_gpu = false;
        // SAFETY: the composition target has been released. Restore the
        // layered-window style before the CPU painter submits this frame.
        unsafe {
            let style = GetWindowLongW(self.handle, GWL_EXSTYLE) as u32;
            SetWindowLongW(
                self.handle,
                GWL_EXSTYLE,
                ((style & !WS_EX_NOREDIRECTIONBITMAP) | WS_EX_LAYERED) as i32,
            );
        }
        false
    }

    pub fn paint(
        &mut self,
        display: &Display,
        paint: impl FnOnce(&mut [u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        let size = SIZE {
            cx: display.width,
            cy: display.height,
        };
        if self.surface.as_ref().is_none_or(|s| !s.matches(size)) {
            self.surface = Some(Surface::new(size)?);
        }
        let surface = self.surface.as_mut().unwrap();
        let pixels = surface.pixels();
        // A fully transparent pixel is click-through on a layered window. Keep
        // the neutral zone and gaps interactive without darkening the desktop visibly.
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.copy_from_slice(&[0, 0, 0, 1]);
        }
        paint(pixels)?;
        // SAFETY: the UI thread owns the live layered overlay.
        unsafe {
            surface.submit(
                self.handle,
                Some(POINT {
                    x: display.x,
                    y: display.y,
                }),
                1.,
            )
        }
    }
    pub fn show(&self, drag: bool) -> bool {
        // SAFETY: foreground activation is requested only for ordinary invocations;
        // changing focus during a shell drag can terminate the source operation.
        unsafe {
            ShowWindow(self.handle, if drag { SW_SHOWNOACTIVATE } else { SW_SHOW });
            if !drag {
                SetForegroundWindow(self.handle);
                SetFocus(self.handle);
                restore_missing_cursor();
            }
            IsWindowVisible(self.handle) != 0 && (drag || GetForegroundWindow() == self.handle)
        }
    }
    pub fn hide(&mut self) -> Result<(), String> {
        // SAFETY: remove input before performing any selected action. DwmFlush
        // confirms that the hide request reached desktop composition.
        unsafe {
            ShowWindow(self.handle, SW_HIDE);
            // SW_HIDE synchronously generates focus and cancellation messages.
            // They belong to this invocation, even if a new one starts immediately.
            EVENTS.with_borrow_mut(|queue| queue.retain(|input| matches!(input, Input::Quit)));
            self.surface = None;
            if IsWindowVisible(self.handle) != 0 || DwmFlush() < 0 {
                return Err("Could not confirm hidden Swirl menu".into());
            }
        }
        Ok(())
    }
    /// The DX12 FIFO swap chain blocks on its own frame-latency handle.
    pub fn display_paced(&self) -> bool {
        self.gpu.is_some()
    }

    pub fn events(&self, timeout: Option<Duration>) -> Vec<Input> {
        let delay = timeout.map_or(u32::MAX, |d| {
            d.as_millis().min(u128::from(u32::MAX - 1)) as u32
        });
        // SAFETY: the queue belongs to this thread. No borrowed application
        // references are held while DispatchMessage can re-enter the procedure.
        unsafe {
            if EVENTS.with_borrow(VecDeque::is_empty) {
                MsgWaitForMultipleObjectsEx(0, null(), delay, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
            let mut msg = MSG::default();
            for _ in 0..256 {
                if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                    break;
                }
                if msg.message == WM_QUIT {
                    push(Input::Quit);
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        EVENTS.with_borrow_mut(|queue| queue.drain(..).collect())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.gpu = None;
        // SAFETY: destroy the owned HWND on its creating thread.
        unsafe {
            DestroyWindow(self.handle);
        }
    }
}

/// Watch both settings and menu directories, including atomic replacements.
pub fn watch(directory: &std::path::Path, mut changed: impl FnMut()) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{Storage::FileSystem::*, System::Threading::*};
    let path: Vec<_> = directory.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: path is terminated, and the notification handle is used on a
    // dedicated thread until a wait or rearm fails or the process terminates.
    unsafe {
        let handle = FindFirstChangeNotificationW(
            path.as_ptr(),
            1,
            FILE_NOTIFY_CHANGE_FILE_NAME
                | FILE_NOTIFY_CHANGE_DIR_NAME
                | FILE_NOTIFY_CHANGE_LAST_WRITE
                | FILE_NOTIFY_CHANGE_SIZE,
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        while WaitForSingleObject(handle, INFINITE) == WAIT_OBJECT_0 {
            if FindNextChangeNotification(handle) == 0 {
                break;
            }
            changed();
        }
        let err = io::Error::last_os_error();
        FindCloseChangeNotification(handle);
        Err(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steering_motion_restores_an_unset_cursor() {
        let window = Window::new().unwrap();
        // SAFETY: exercise the hidden test window synchronously on its own
        // UI thread and restore this thread's original cursor before asserting.
        let (cursor, arrow, drag_cursor, preserved) = unsafe {
            let arrow = LoadCursorW(null_mut(), IDC_ARROW);
            let previous = SetCursor(null_mut());
            SendMessageW(window.handle, WM_MOUSEMOVE, 0, 0);
            let cursor = GetCursor();
            let drag_cursor = LoadCursorW(null_mut(), IDC_HAND);
            SetCursor(drag_cursor);
            SendMessageW(window.handle, WM_MOUSEMOVE, 0, 0);
            let preserved = GetCursor();
            SetCursor(previous);
            (cursor, arrow, drag_cursor, preserved)
        };
        assert!(!arrow.is_null());
        assert_eq!(cursor, arrow);
        assert!(!drag_cursor.is_null());
        assert_eq!(preserved, drag_cursor);
    }
}
