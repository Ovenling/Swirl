//! Native operations used by the action worker and read-only menu context.
use std::{
    ffi::{OsStr, OsString},
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HWND},
    System::{
        Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
        Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
    },
    UI::{
        Shell::{
            FOLDERID_CommonPrograms, FOLDERID_Programs, FOLDERID_System, SEE_MASK_FLAG_NO_UI,
            SEE_MASK_NOASYNC, SEE_MASK_UNICODE, SHELLEXECUTEINFOW, SHGetKnownFolderPath,
            ShellExecuteExW,
        },
        WindowsAndMessaging::{
            GetClassNameW, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
            SW_SHOWNORMAL, SetForegroundWindow,
        },
    },
};

mod clipboard;
mod icon;
mod keys;

pub use clipboard::copy_text;
pub use icon::application_icon;
pub use keys::{key_event, key_is_down, modifiers_active, shifted_key, virtual_key};

/// A window handle can be reused. Bind it to the process and owning thread.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Foreground {
    handle: usize,
    pid: u32,
    thread: u32,
}

impl Foreground {
    fn from_handle(hwnd: HWND) -> Option<Self> {
        if hwnd.is_null() {
            return None;
        }
        let mut pid = 0;
        // SAFETY: Windows validates the handle. pid is writable for this call.
        let thread = unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        (pid != 0 && thread != 0).then_some(Self {
            handle: hwnd as usize,
            pid,
            thread,
        })
    }

    #[must_use]
    pub fn capture() -> Option<Self> {
        // SAFETY: returns a borrowed handle which we only use in Win32 calls.
        Self::from_handle(unsafe { GetForegroundWindow() })
    }

    #[must_use]
    pub fn is_current(self) -> bool {
        Self::capture() == Some(self)
    }

    #[must_use]
    pub fn can_restore(self) -> bool {
        Self::from_handle(self.handle as HWND) == Some(self)
            && Self::capture()
                .is_none_or(|window| window.pid == std::process::id() || window == self)
    }

    /// Only yield focus from our own overlay. Never steal it from an unrelated app.
    pub fn restore(self) -> bool {
        if self.is_current() {
            return true;
        }
        // SAFETY: SetForegroundWindow validates the handle after the identity check.
        self.can_restore() && unsafe { SetForegroundWindow(self.handle as HWND) != 0 }
    }

    #[must_use]
    pub fn pid(self) -> u32 {
        self.pid
    }

    #[must_use]
    pub fn title(self) -> String {
        let mut buffer = [0u16; 4096];
        // SAFETY: the mutable UTF-16 buffer has the advertised capacity.
        let len = unsafe { GetWindowTextW(self.handle as HWND, buffer.as_mut_ptr(), 4096) };
        String::from_utf16_lossy(&buffer[..len.max(0) as usize])
    }

    #[must_use]
    pub fn application(self) -> String {
        // SAFETY: Only request the executable name. No handle is inherited.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, self.pid) };
        if !process.is_null() {
            let mut buffer = vec![0u16; 32768];
            let mut len = 32768;
            // SAFETY: the process handle is owned and released exactly once.
            let available = unsafe {
                let result = QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut len);
                CloseHandle(process);
                result != 0
            };
            if available {
                let path = OsString::from_wide(&buffer[..len as usize]);
                if let Some(name) = Path::new(&path).file_name() {
                    return name.to_string_lossy().into_owned();
                }
            }
        }
        // Some system windows deny process queries. Their class is still useful.
        let mut buffer = [0u16; 256];
        // SAFETY: the UTF-16 buffer has the advertised capacity.
        let len = unsafe { GetClassNameW(self.handle as HWND, buffer.as_mut_ptr(), 256) };
        String::from_utf16_lossy(&buffer[..len.max(0) as usize])
    }
}

fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<u16> = value.encode_wide().collect();
    if units.contains(&0) || units.is_empty() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    units.push(0);
    Ok(units)
}

struct Apartment(bool);
impl Apartment {
    fn enter() -> Self {
        // SAFETY: both S_OK and S_FALSE require a matching CoUninitialize.
        Self(unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) >= 0 })
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: created and dropped on the same worker thread.
            unsafe { CoUninitialize() }
        }
    }
}

fn folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    let mut address = null_mut();
    // SAFETY: SHGetKnownFolderPath returns a CoTaskMem-owned UTF-16 string.
    unsafe {
        if SHGetKnownFolderPath(id, 0, null_mut(), &mut address) < 0 || address.is_null() {
            return None;
        }
        let text = windows::core::PWSTR(address);
        let path = PathBuf::from(OsString::from_wide(text.as_wide()));
        CoTaskMemFree(address.cast());
        Some(path)
    }
}

/// Per-user shortcuts take precedence over identically named system shortcuts.
pub fn program_folders() -> impl Iterator<Item = PathBuf> {
    let _apartment = Apartment::enter();
    [folder(&FOLDERID_Programs), folder(&FOLDERID_CommonPrograms)]
        .into_iter()
        .flatten()
}

#[must_use]
pub fn system_folder() -> Option<PathBuf> {
    let _apartment = Apartment::enter();
    folder(&FOLDERID_System)
}

/// Ask the Windows shell to open the single target with its registered handler.
/// No argument string, interpreter or command substitution is involved.
pub fn open(target: &OsStr) -> io::Result<()> {
    let target = wide(target)?;
    let _apartment = Apartment::enter();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC | SEE_MASK_UNICODE,
        lpFile: target.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // SAFETY: lpFile points to a NUL-terminated UTF-16 string valid for the
    // entire synchronous request. We don't request a child process handle.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
