//! Win32 adapters. All unsafe interop is confined to this crate's small private functions;
//! callers only see owned [`WindowInfo`] values.

mod control;
mod dpi;
mod process;
pub mod shared;
mod windows_enum;

pub use control::current_integrity;
pub use dpi::{current_dpi_awareness, enable_per_monitor_dpi_awareness};
pub use process::is_process_alive;

/// Product name for a Windows version triple: Windows 11 reports major 10 with build >= 22000.
pub fn os_name(major: u32, build: u32) -> &'static str {
    match (major, build) {
        (10, b) if b >= 22000 => "Windows 11",
        (10, _) => "Windows 10",
        (6, 3) => "Windows 8.1",
        (6, 2) => "Windows 8",
        (6, 1) => "Windows 7",
        _ => "Windows",
    }
}

/// Real Windows version `(major, minor, build)` via `ntdll!RtlGetVersion`, unaffected by
/// manifest shims. Returns `None` if the query fails.
pub fn os_version() -> Option<(u32, u32, u32)> {
    #[repr(C)]
    struct OsVersionInfoW {
        dw_os_version_info_size: u32,
        dw_major_version: u32,
        dw_minor_version: u32,
        dw_build_number: u32,
        dw_platform_id: u32,
        sz_csd_version: [u16; 128],
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(lp_version_information: *mut OsVersionInfoW) -> i32;
    }

    let mut info = OsVersionInfoW {
        dw_os_version_info_size: size_of::<OsVersionInfoW>() as u32,
        dw_major_version: 0,
        dw_minor_version: 0,
        dw_build_number: 0,
        dw_platform_id: 0,
        sz_csd_version: [0; 128],
    };
    // SAFETY: `info` is a valid zero-initialized `OSVERSIONINFOW` with its size field set.
    let status = unsafe { RtlGetVersion(&mut info) };
    (status == 0).then_some((
        info.dw_major_version,
        info.dw_minor_version,
        info.dw_build_number,
    ))
}

/// Generates `len` cryptographically random bytes encoded as lowercase hex using the OS CSPRNG.
pub fn random_token_hex(bytes: usize) -> Result<String, winwright_contracts::WinwrightError> {
    use windows::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    let mut buf = vec![0u8; bytes];
    // SAFETY: `buf` is a live writable slice of length `bytes` using the system RNG.
    unsafe { BCryptGenRandom(None, &mut buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }
        .ok()
        .map_err(|e| winwright_contracts::WinwrightError::Platform {
            operation: "BCryptGenRandom".into(),
            hresult: e.code().0,
        })?;
    let mut hex = String::with_capacity(bytes * 2);
    for b in buf {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

use winwright_contracts::WinwrightResult;
use winwright_contracts::action::WindowVisualState;
use winwright_contracts::backend::WindowBackend;
use winwright_contracts::geometry::{PhysicalPoint, PhysicalRect};
use winwright_contracts::window::WindowInfo;

/// Top-level window enumeration backed by `EnumWindows` and DWM.
#[derive(Clone, Copy, Debug, Default)]
pub struct Win32Windows;

impl WindowBackend for Win32Windows {
    fn list_windows(&self) -> WinwrightResult<Vec<WindowInfo>> {
        windows_enum::list_windows()
    }

    fn foreground_window(&self) -> WinwrightResult<Option<WindowInfo>> {
        Ok(windows_enum::foreground_window())
    }

    fn window(&self, hwnd: u64) -> WinwrightResult<Option<WindowInfo>> {
        Ok(windows_enum::window_info(hwnd))
    }

    fn cursor_position(&self) -> WinwrightResult<PhysicalPoint> {
        windows_enum::cursor_position()
    }

    fn process_name(&self, pid: u32) -> String {
        process::process_name(pid).unwrap_or_default()
    }

    fn virtual_screen(&self) -> Option<PhysicalRect> {
        windows_enum::virtual_screen()
    }

    fn last_input_ms(&self) -> Option<u64> {
        let mut info = windows::Win32::UI::Input::KeyboardAndMouse::LASTINPUTINFO {
            cbSize: size_of::<windows::Win32::UI::Input::KeyboardAndMouse::LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        // SAFETY: `info` is a valid out-parameter with `cbSize` set.
        unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetLastInputInfo(&mut info) }
            .as_bool()
            .then_some(u64::from(info.dwTime))
    }

    fn focus_window(&self, hwnd: u64) -> WinwrightResult<()> {
        control::focus_window(hwnd)
    }

    fn set_window_state(&self, hwnd: u64, state: WindowVisualState) -> WinwrightResult<()> {
        control::set_window_state(hwnd, state)
    }

    fn set_window_bounds(&self, hwnd: u64, bounds: PhysicalRect) -> WinwrightResult<()> {
        control::set_window_bounds(hwnd, bounds)
    }

    fn close_window(&self, hwnd: u64) -> WinwrightResult<()> {
        control::close_window(hwnd)
    }

    fn is_more_privileged(&self, pid: u32) -> bool {
        control::is_more_privileged(pid)
    }
}
