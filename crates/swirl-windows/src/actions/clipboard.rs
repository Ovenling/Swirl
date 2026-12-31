//! Win32 clipboard ownership for the Paste action.
use super::Foreground;
use std::{
    ptr::{copy_nonoverlapping, null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::GlobalFree,
    System::{
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
    },
    UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE},
};
use windows_sys::core::w;

/// Set Unicode text using a temporary message-only owner. Once accepted,
/// Windows owns the movable allocation even after this owner is destroyed.
pub fn copy_text(target: Foreground, text: &str) -> bool {
    const CF_UNICODETEXT: u32 = 13;
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    if text.is_empty() || text.contains('\0') || units.len() > 65537 {
        return false;
    }
    // SAFETY: use a predefined class and no user callbacks. The hidden window
    // is created, used and destroyed on this thread before returning.
    unsafe {
        let owner = CreateWindowExW(
            0,
            w!("STATIC"),
            null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            null_mut(),
            null(),
        );
        if owner.is_null() {
            return false;
        }
        let end = Instant::now() + Duration::from_millis(300);
        while OpenClipboard(owner) == 0 {
            if !target.is_current() || Instant::now() >= end {
                DestroyWindow(owner);
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let memory = GlobalAlloc(GMEM_MOVEABLE, size_of_val(units.as_slice()));
        let mut published = false;
        if !memory.is_null() {
            let address = GlobalLock(memory);
            if !address.is_null() {
                copy_nonoverlapping(units.as_ptr(), address.cast::<u16>(), units.len());
                GlobalUnlock(memory);
                published = target.is_current()
                    && EmptyClipboard() != 0
                    && !SetClipboardData(CF_UNICODETEXT, memory).is_null();
            }
            if !published {
                GlobalFree(memory);
            }
        }
        CloseClipboard();
        DestroyWindow(owner);
        published
    }
}
