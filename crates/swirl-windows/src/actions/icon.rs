//! Query Windows for an application's icon without executing the application.
use super::{Apartment, wide};
use std::{path::Path, ptr::null_mut};
use windows_sys::Win32::{
    Graphics::Gdi::*,
    UI::{
        Shell::{SHFILEINFOW, SHGFI_ICON, SHGetFileInfoW},
        WindowsAndMessaging::{DI_NORMAL, DestroyIcon, DrawIconEx, HICON},
    },
};

/// Return premultiplied, top-down BGRA for an application or shortcut.
pub fn application_icon(path: &Path, side: u32) -> Option<Vec<u8>> {
    if !(1..=256).contains(&side) {
        return None;
    }
    // Canonicalization uses the verbatim prefix. SHGetFileInfoW expects a
    // conventional local path; avoid looking up shell providers on UNC shares.
    let absolute = wide(path.as_os_str()).ok()?;
    let path = match path.components().next()? {
        std::path::Component::Prefix(prefix) => match prefix.kind() {
            std::path::Prefix::VerbatimDisk(_) => &absolute[4..],
            std::path::Prefix::Disk(_) => &absolute[..],
            _ => return None,
        },
        _ => return None,
    };
    if path.len() > 260 {
        return None;
    }
    let _apartment = Apartment::enter();
    let mut info = SHFILEINFOW::default();
    // SAFETY: path is NUL-terminated, info is writable, and the returned HICON
    // belongs to this call and is destroyed immediately after drawing.
    unsafe {
        if SHGetFileInfoW(
            path.as_ptr(),
            0,
            &mut info,
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON,
        ) == 0
            || info.hIcon.is_null()
        {
            return None;
        }
        let result = render_icon(info.hIcon, side as i32);
        DestroyIcon(info.hIcon);
        result
    }
}

fn render_icon(icon: HICON, side: i32) -> Option<Vec<u8>> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: side,
            biHeight: -side,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: side is limited to 256. GDI allocates a top-down 32-bit DIB.
    // Flush pending GDI writes before CPU reads and unselect it before deletion.
    unsafe {
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return None;
        }
        let mut bits = null_mut();
        let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bmp.is_null() {
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bmp);
        let mut result = None;
        if !old.is_null() {
            // Render against black and white to recover correct alpha even
            // for legacy mask icons with no alpha channel of their own.
            let len = (side * side * 4) as usize;
            let draw = |background| {
                std::ptr::write_bytes(bits.cast::<u8>(), background, len);
                let ok = DrawIconEx(dc, 0, 0, icon, side, side, 0, null_mut(), DI_NORMAL) != 0;
                GdiFlush();
                ok.then(|| std::slice::from_raw_parts(bits.cast::<u8>(), len).to_vec())
            };
            if let Some(mut black) = draw(0)
                && let Some(white) = draw(255)
            {
                for (b, w) in black.chunks_exact_mut(4).zip(white.chunks_exact(4)) {
                    let transparency = (0..3).map(|i| w[i].saturating_sub(b[i])).min().unwrap_or(0);
                    b[3] = 255 - transparency;
                }
                result = Some(black);
            }
            SelectObject(dc, old);
        }
        DeleteObject(bmp);
        DeleteDC(dc);
        result
    }
}
