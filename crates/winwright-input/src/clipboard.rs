//! Temporary clipboard write/restore for fast pasting of long, multiline, or Unicode text.
//! Saves prior `CF_UNICODETEXT` (if any), refuses to clobber non-text clipboard contents, retries
//! briefly when another process holds the clipboard, and always restores on drop.

use std::time::Duration;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, CountClipboardFormats, EmptyClipboard, GetClipboardData,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};

const CF_UNICODETEXT: u32 = 13;
const OPEN_RETRIES: u32 = 5;
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(12);
const RESTORE_RETRIES: u32 = 10;
const RESTORE_RETRY_DELAY: Duration = Duration::from_millis(15);

/// Retries `op` up to `retries` times with `delay` between failed attempts.
fn retry_open<T>(retries: u32, delay: Duration, mut op: impl FnMut() -> Option<T>) -> Option<T> {
    for attempt in 0..retries {
        if let Some(v) = op() {
            return Some(v);
        }
        if attempt + 1 < retries {
            std::thread::sleep(delay);
        }
    }
    None
}

/// Encodes `text` as a NUL-terminated UTF-16 buffer, normalizing line breaks to `\r\n` so both
/// classic Win32 edit controls and modern apps paste lines cleanly.
pub(crate) fn encode_utf16_nul(text: &str) -> Vec<u16> {
    let normalized = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n");
    let mut units: Vec<u16> = normalized.encode_utf16().collect();
    units.push(0);
    units
}

/// Original clipboard contents to put back after pasting.
pub(crate) enum SavedClipboard {
    Empty,
    UnicodeText(Vec<u16>),
}

/// Closes the clipboard on drop.
struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: balances a successful `OpenClipboard` on this thread.
        let _ = unsafe { CloseClipboard() };
    }
}

/// Restores the saved clipboard contents on drop so target text is never left behind.
pub(crate) struct RestoreGuard(Option<SavedClipboard>);

impl RestoreGuard {
    pub(crate) fn new(saved: SavedClipboard) -> Self {
        Self(Some(saved))
    }

    pub(crate) fn restore_now(mut self) {
        if let Some(saved) = self.0.take() {
            restore(saved);
        }
    }
}

impl Drop for RestoreGuard {
    fn drop(&mut self) {
        if let Some(saved) = self.0.take() {
            restore(saved);
        }
    }
}

fn open_guard(retries: u32, delay: Duration) -> Option<ClipboardGuard> {
    retry_open(retries, delay, || {
        // SAFETY: `None` associates the open clipboard with the current task.
        unsafe { OpenClipboard(None) }.ok().map(|()| ClipboardGuard)
    })
}

fn read_unicode_text() -> Result<SavedClipboard, &'static str> {
    // SAFETY: clipboard is open on this thread.
    let has_text = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) }.is_ok();
    if !has_text {
        // SAFETY: clipboard is open on this thread.
        let formats = unsafe { CountClipboardFormats() };
        return if formats == 0 {
            Ok(SavedClipboard::Empty)
        } else {
            // Preserve images/files/rich formats by refusing to overwrite them.
            Err("clipboard contains non-text data")
        };
    }
    // SAFETY: clipboard is open on this thread; handle stays valid until CloseClipboard.
    let handle =
        unsafe { GetClipboardData(CF_UNICODETEXT) }.map_err(|_| "GetClipboardData failed")?;
    let hglobal = HGLOBAL(handle.0);
    // SAFETY: `hglobal` belongs to the clipboard and stays valid while it is open.
    let size_bytes = unsafe { GlobalSize(hglobal) };
    if size_bytes < 2 {
        return Ok(SavedClipboard::Empty);
    }
    // SAFETY: locks the clipboard memory block while reading it.
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return Err("GlobalLock failed reading clipboard");
    }
    let unit_count = size_bytes / 2;
    // SAFETY: `ptr` points to `size_bytes` readable bytes until GlobalUnlock.
    let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), unit_count) };
    let mut saved = match slice.iter().position(|&u| u == 0) {
        Some(end) => slice[..=end].to_vec(),
        None => {
            let mut v = slice.to_vec();
            v.push(0);
            v
        }
    };
    // SAFETY: balances GlobalLock above.
    let _ = unsafe { GlobalUnlock(hglobal) };
    if saved.is_empty() {
        saved.push(0);
    }
    Ok(SavedClipboard::UnicodeText(saved))
}

fn write_unicode_text(units: &[u16]) -> Result<(), &'static str> {
    let bytes = units
        .len()
        .checked_mul(2)
        .ok_or("clipboard text too large")?;
    // SAFETY: clipboard is open; emptying takes ownership of replacing previous data.
    unsafe { EmptyClipboard() }.map_err(|_| "EmptyClipboard failed")?;
    // SAFETY: allocates movable global memory sized to `bytes`.
    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) }.map_err(|_| "GlobalAlloc failed")?;
    // SAFETY: `hmem` is a freshly allocated block owned by this call.
    let ptr = unsafe { GlobalLock(hmem) };
    if ptr.is_null() {
        // SAFETY: `SetClipboardData` was not called, so we still own `hmem`.
        let _ = unsafe { GlobalFree(Some(hmem)) };
        return Err("GlobalLock failed writing clipboard");
    }
    // SAFETY: `ptr` is writable for `bytes` = `units.len() * 2`.
    unsafe {
        std::ptr::copy_nonoverlapping(units.as_ptr().cast::<u8>(), ptr.cast::<u8>(), bytes);
        let _ = GlobalUnlock(hmem);
    }
    // SAFETY: on success the OS owns `hmem`; on failure we free it immediately.
    if unsafe { SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))) }.is_err() {
        // SAFETY: `SetClipboardData` failed, so we retain ownership of `hmem`.
        let _ = unsafe { GlobalFree(Some(hmem)) };
        return Err("SetClipboardData failed");
    }
    Ok(())
}

/// Saves the user's current clipboard text (if any) and puts `text` on the clipboard.
pub(crate) fn save_and_set(text: &str) -> Result<RestoreGuard, &'static str> {
    let units = encode_utf16_nul(text);
    let _guard = open_guard(OPEN_RETRIES, OPEN_RETRY_DELAY).ok_or("clipboard is locked")?;
    let saved = read_unicode_text()?;
    write_unicode_text(&units)?;
    Ok(RestoreGuard::new(saved))
}

fn restore(saved: SavedClipboard) {
    let Some(_guard) = open_guard(RESTORE_RETRIES, RESTORE_RETRY_DELAY) else {
        tracing::warn!("could not re-open clipboard to restore prior contents");
        return;
    };
    let result = match saved {
        // SAFETY: clipboard is open; clear our temporary text so it never lingers.
        SavedClipboard::Empty => unsafe { EmptyClipboard() }.map_err(|_| "EmptyClipboard failed"),
        SavedClipboard::UnicodeText(units) => write_unicode_text(&units),
    };
    if let Err(err) = result {
        tracing::warn!(err, "could not restore prior clipboard contents");
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn encode_utf16_nul_normalizes_newlines_and_preserves_quotes_and_unicode() {
        let units = encode_utf16_nul("a\nb\r\nc\rd \"hi\" 😀");
        assert_eq!(units.last(), Some(&0));
        let decoded = String::from_utf16(&units[..units.len() - 1]).unwrap();
        assert_eq!(decoded, "a\r\nb\r\nc\r\nd \"hi\" 😀");
    }

    #[test]
    fn retry_open_succeeds_after_transient_lock() {
        let attempts = Cell::new(0);
        let res = retry_open(4, Duration::ZERO, || {
            let n = attempts.get() + 1;
            attempts.set(n);
            (n == 3).then_some("opened")
        });
        assert_eq!(res, Some("opened"));
        assert_eq!(attempts.get(), 3);
    }

    #[test]
    fn retry_open_stops_after_limit() {
        let attempts = Cell::new(0);
        let res: Option<()> = retry_open(3, Duration::ZERO, || {
            attempts.set(attempts.get() + 1);
            None
        });
        assert_eq!(res, None);
        assert_eq!(attempts.get(), 3);
    }
}
