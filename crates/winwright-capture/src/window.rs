//! Window pre-flight checks and geometry for window capture.

use std::ffi::c_void;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowDisplayAffinity, GetWindowRect, IsIconic, IsWindow, IsWindowVisible, WDA_NONE,
};
use winwright_contracts::geometry::PhysicalRect;
use winwright_contracts::{WinwrightError, WinwrightResult};

use crate::raster::{Bgra, LocalRect, MAX_EDGE, copy_rows, raw_len};

fn failed(reason: &str) -> WinwrightError {
    WinwrightError::CaptureFailed {
        reason: reason.to_owned(),
    }
}

/// Resolves `hwnd` and rejects windows Windows.Graphics.Capture cannot produce frames for,
/// so callers get a typed error instead of a first-frame timeout.
pub fn capturable(hwnd: u64) -> WinwrightResult<HWND> {
    let handle = HWND(hwnd as usize as *mut c_void);
    // SAFETY: IsWindow accepts any value and only reports whether it names a live window.
    if hwnd == 0 || !unsafe { IsWindow(Some(handle)) }.as_bool() {
        return Err(WinwrightError::WindowNotFound {
            query: format!("hwnd={hwnd:#x}"),
        });
    }
    // SAFETY: `handle` was just validated; these are read-only state queries.
    if unsafe { IsIconic(handle) }.as_bool() {
        return Err(failed("window is minimized"));
    }
    // SAFETY: as above.
    if !unsafe { IsWindowVisible(handle) }.as_bool() {
        return Err(failed("window is not visible"));
    }
    let mut cloaked: u32 = 0;
    // SAFETY: the out buffer is a u32 of exactly the size passed.
    let cloak_query = unsafe {
        DwmGetWindowAttribute(
            handle,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
    };
    if cloak_query.is_ok() && cloaked != 0 {
        return Err(failed(
            "window is cloaked (on another virtual desktop or hidden by the shell)",
        ));
    }
    let mut affinity: u32 = 0;
    // SAFETY: the out pointer is a valid u32; the query works for any process's window.
    if unsafe { GetWindowDisplayAffinity(handle, &mut affinity) }.is_ok() && affinity != WDA_NONE.0
    {
        return Err(failed(
            "window content is protected from capture (display affinity)",
        ));
    }
    Ok(handle)
}

/// The window's visible frame (`DWMWA_EXTENDED_FRAME_BOUNDS`, physical pixels, no invisible
/// resize borders); its top-left is where a window capture's first pixel sits.
pub fn frame_bounds(handle: HWND) -> PhysicalRect {
    let mut rect = RECT::default();
    // SAFETY: the out buffer is a RECT of exactly the size passed.
    let dwm = unsafe {
        DwmGetWindowAttribute(
            handle,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            size_of::<RECT>() as u32,
        )
    };
    if dwm.is_err() {
        // SAFETY: `rect` is a valid out pointer.
        let _ = unsafe { GetWindowRect(handle, &mut rect) };
    }
    PhysicalRect::new(rect.left, rect.top, rect.right, rect.bottom)
}

/// `PW_RENDERFULLCONTENT`: renders DWM/DirectComposition content into the target DC.
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(0x0000_0002);

struct OwnedDc {
    hwnd: Option<HWND>,
    hdc: HDC,
    memory: bool,
}

impl Drop for OwnedDc {
    fn drop(&mut self) {
        if !self.hdc.is_invalid() {
            // SAFETY: matches CreateCompatibleDC (DeleteDC) or GetDC (ReleaseDC).
            unsafe {
                if self.memory {
                    let _ = DeleteDC(self.hdc);
                } else {
                    let _ = ReleaseDC(self.hwnd, self.hdc);
                }
            }
        }
    }
}

struct OwnedBitmap {
    dc: HDC,
    prev: HGDIOBJ,
    bitmap: HBITMAP,
}

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        // SAFETY: restore previous object before deleting the bitmap created by CreateDIBSection.
        unsafe {
            if !self.prev.is_invalid() {
                let _ = SelectObject(self.dc, self.prev);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            }
        }
    }
}

/// Computes the crop rect for `frame` inside `window` when `frame` is strictly contained and
/// non-empty; otherwise returns the full `window` rect.
fn frame_crop(window: PhysicalRect, frame: PhysicalRect) -> LocalRect {
    let win_w = window.width().max(0) as u32;
    let win_h = window.height().max(0) as u32;
    let full = LocalRect {
        x: 0,
        y: 0,
        width: win_w,
        height: win_h,
    };
    if frame.is_empty()
        || frame.left < window.left
        || frame.top < window.top
        || frame.right > window.right
        || frame.bottom > window.bottom
    {
        return full;
    }
    LocalRect {
        x: (frame.left - window.left) as u32,
        y: (frame.top - window.top) as u32,
        width: frame.width() as u32,
        height: frame.height() as u32,
    }
}

fn is_all_zero_bgr(pixels: &[u8]) -> bool {
    pixels
        .as_chunks::<4>()
        .0
        .iter()
        .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0)
}

/// Fallback capture for windows that WGC refuses (notably Win32 modal dialogs returning
/// `0x80070057` from `CreateForWindow`): tries `PrintWindow(PW_RENDERFULLCONTENT)`, then plain
/// `PrintWindow(0)`, then `BitBlt` from the desktop screen DC.
pub fn gdi_capture(handle: HWND, frame: PhysicalRect) -> WinwrightResult<Bgra> {
    let mut win_rect = RECT::default();
    // SAFETY: `win_rect` is a valid out pointer for a live window.
    let _ = unsafe { GetWindowRect(handle, &mut win_rect) };
    let window = PhysicalRect::new(win_rect.left, win_rect.top, win_rect.right, win_rect.bottom);
    let target = if window.is_empty() { frame } else { window };
    let w = target.width();
    let h = target.height();
    if w <= 0 || h <= 0 || w as u32 > MAX_EDGE || h as u32 > MAX_EDGE {
        return Err(failed(&format!(
            "GDI fallback target size {w}x{h} is empty or exceeds {MAX_EDGE}px"
        )));
    }
    let width = w as u32;
    let height = h as u32;
    raw_len(width, height)?;

    // SAFETY: all GDI handles are owned by Drop guards and freed before return.
    let screen_raw = unsafe { GetDC(None) };
    if screen_raw.is_invalid() {
        return Err(failed("GetDC(None) failed during capture fallback"));
    }
    let screen = OwnedDc {
        hwnd: None,
        hdc: screen_raw,
        memory: false,
    };
    // SAFETY: `screen.hdc` is live.
    let mem_raw = unsafe { CreateCompatibleDC(Some(screen.hdc)) };
    if mem_raw.is_invalid() {
        return Err(failed("CreateCompatibleDC failed during capture fallback"));
    }
    let mem = OwnedDc {
        hwnd: None,
        hdc: mem_raw,
        memory: true,
    };
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            // Negative height creates a top-down DIB so rows match `Bgra` order.
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `info` describes a valid 32-bit top-down DIB; `bits` receives its pixel buffer.
    let bitmap =
        unsafe { CreateDIBSection(Some(mem.hdc), &info, DIB_RGB_COLORS, &mut bits, None, 0) }
            .map_err(|e| failed(&format!("CreateDIBSection failed: {e}")))?;
    if bits.is_null() {
        // SAFETY: `bitmap` is owned and not yet selected into any DC.
        let _ = unsafe { DeleteObject(HGDIOBJ(bitmap.0)) };
        return Err(failed("CreateDIBSection returned a null pixel buffer"));
    }
    // SAFETY: `mem.hdc` and `bitmap` are live.
    let prev = unsafe { SelectObject(mem.hdc, HGDIOBJ(bitmap.0)) };
    let _guard = OwnedBitmap {
        dc: mem.hdc,
        prev,
        bitmap,
    };

    let pitch = width as usize * 4;
    let total_len = pitch * height as usize;
    let read_dib = || -> Vec<u8> {
        // SAFETY: `bits` points to `width * height * 4` bytes owned by `_guard` until return.
        unsafe { std::slice::from_raw_parts(bits.cast::<u8>(), total_len) }.to_vec()
    };

    let mut captured = None;
    for flags in [PW_RENDERFULLCONTENT, PRINT_WINDOW_FLAGS(0)] {
        // SAFETY: `handle` is live and `mem.hdc` holds a DIB sized to `GetWindowRect`.
        let ok = unsafe { PrintWindow(handle, mem.hdc, flags) }.as_bool();
        if ok {
            let buf = read_dib();
            if !is_all_zero_bgr(&buf) {
                captured = Some((buf, frame_crop(target, frame)));
                break;
            }
        }
    }

    if captured.is_none() {
        let blt_rect = if frame.is_empty() { target } else { frame };
        let bw = blt_rect.width().min(w);
        let bh = blt_rect.height().min(h);
        if bw > 0 && bh > 0 {
            // SAFETY: copies the visible window region from the desktop DC into our DIB.
            let ok = unsafe {
                BitBlt(
                    mem.hdc,
                    0,
                    0,
                    bw,
                    bh,
                    Some(screen.hdc),
                    blt_rect.left,
                    blt_rect.top,
                    SRCCOPY,
                )
            }
            .is_ok();
            if ok {
                captured = Some((
                    read_dib(),
                    LocalRect {
                        x: 0,
                        y: 0,
                        width: bw as u32,
                        height: bh as u32,
                    },
                ));
            }
        }
    }

    let Some((full_pixels, crop)) = captured else {
        return Err(failed(
            "WGC capture failed and PrintWindow/BitBlt fallbacks returned no pixels",
        ));
    };
    let start = (crop.y as usize) * pitch + (crop.x as usize) * 4;
    let pixels = copy_rows(&full_pixels[start..], pitch, crop.width, crop.height);
    Ok(Bgra {
        width: crop.width,
        height: crop.height,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_crop_strips_invisible_resize_borders() {
        let window = PhysicalRect::new(93, 100, 907, 707);
        let frame = PhysicalRect::new(100, 100, 900, 700);
        assert_eq!(
            frame_crop(window, frame),
            LocalRect {
                x: 7,
                y: 0,
                width: 800,
                height: 600,
            }
        );
    }

    #[test]
    fn frame_crop_falls_back_to_full_window_when_frame_outside() {
        let window = PhysicalRect::new(100, 100, 500, 400);
        let outside = PhysicalRect::new(90, 100, 500, 400);
        assert_eq!(
            frame_crop(window, outside),
            LocalRect {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            }
        );
    }
}
