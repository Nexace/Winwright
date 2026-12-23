use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, STILL_ACTIVE};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::core::PWSTR;

/// True when `pid` refers to a currently running process. Fails open on access-denied so a live
/// higher-privilege process is not mistakenly treated as dead.
pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: OpenProcess has no pointer arguments; the handle is closed below on every path.
    let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => h,
        Err(e) => return e.code() == ERROR_ACCESS_DENIED.to_hresult(),
    };
    let mut exit_code = 0u32;
    // SAFETY: `handle` is live and `exit_code` is a valid out pointer.
    let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) }.is_ok();
    // SAFETY: `handle` was returned by OpenProcess above and is not used afterwards.
    let _ = unsafe { CloseHandle(handle) };
    !ok || exit_code == STILL_ACTIVE.0 as u32
}

/// Executable file name for `pid` (`notepad.exe`), or `None` if the process is gone or
/// protected. Uses the limited-information right so it works on most other-user processes.
pub fn process_name(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // SAFETY: OpenProcess has no pointer arguments; the handle is closed below on every path.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = vec![0u16; 32_768];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` outlives the call and `len` holds its capacity in u16 units, as required.
    let result = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    };
    // SAFETY: `handle` was returned by OpenProcess above and is not used afterwards.
    let _ = unsafe { CloseHandle(handle) };
    result.ok()?;
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    path.rsplit('\\').next().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_process_name_resolves() {
        let name = process_name(std::process::id()).expect("own process is queryable");
        assert!(name.to_lowercase().ends_with(".exe"), "{name}");
    }

    #[test]
    fn pid_zero_is_none() {
        assert_eq!(process_name(0), None);
    }

    #[test]
    fn own_process_is_alive_and_pid_zero_is_not() {
        assert!(is_process_alive(std::process::id()));
        assert!(!is_process_alive(0));
    }
}
