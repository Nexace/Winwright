//! Named objects shared by every Winwright process in this sign-in session: each AI app (and
//! each session of one) starts its own `winwright mcp`, but there is one emergency stop and one
//! tray icon for all of them.

use windows::Win32::Foundation::{
    CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, INFINITE, ReleaseMutex, ResetEvent, SetEvent, WaitForSingleObject,
};
use windows::core::{PCWSTR, w};
use winwright_contracts::{WinwrightError, WinwrightResult};

/// Set while the person has stopped Winwright (hotkey or tray); every process follows it.
pub struct StopSignal(HANDLE);

// SAFETY: an event handle may be used from any thread.
unsafe impl Send for StopSignal {}
// SAFETY: as above; SetEvent/ResetEvent/WaitForSingleObject are thread-safe.
unsafe impl Sync for StopSignal {}

impl StopSignal {
    /// The shared signal, or one of this process's own when it cannot be opened (an elevated
    /// Winwright created it): then the stop reaches this process only.
    pub fn open() -> WinwrightResult<Self> {
        // SAFETY: a named manual-reset event, created unsignaled or opened if it exists.
        match unsafe { CreateEventW(None, true, false, w!("Local\\Winwright.EmergencyStop")) } {
            Ok(handle) => Ok(Self(handle)),
            Err(err) => {
                tracing::warn!(%err, "shared emergency stop unavailable; this process stops alone");
                // SAFETY: an unnamed manual-reset event, owned by this process alone.
                unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                    .map(Self)
                    .map_err(|e| WinwrightError::Platform {
                        operation: "CreateEventW".into(),
                        hresult: e.code().0,
                    })
            }
        }
    }

    pub fn stop(&self) {
        // SAFETY: a live event handle.
        let _ = unsafe { SetEvent(self.0) };
    }

    pub fn resume(&self) {
        // SAFETY: a live event handle.
        let _ = unsafe { ResetEvent(self.0) };
    }

    pub fn is_stopped(&self) -> bool {
        // SAFETY: a zero timeout only polls the event.
        let wait = unsafe { WaitForSingleObject(self.0, 0) };
        wait == WAIT_OBJECT_0
    }
}

impl Drop for StopSignal {
    fn drop(&mut self) {
        // SAFETY: closes our own handle once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Held by the one process that shows the tray icon and owns the hotkey. Ownership belongs to
/// the thread that took it: keep it on that thread. When the process ends, the next one to
/// try takes it.
pub struct LeaderLock(HANDLE);

impl LeaderLock {
    pub fn try_acquire() -> Option<Self> {
        // SAFETY: a named mutex, opened if it exists.
        let handle = unsafe { CreateMutexW(None, false, w!("Local\\Winwright.Leader")) }.ok()?;
        // SAFETY: a zero timeout only tries; an abandoned mutex (its owner died) is ours.
        let wait = unsafe { WaitForSingleObject(handle, 0) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Some(Self(handle))
        } else {
            // SAFETY: our handle, closed once.
            let _ = unsafe { CloseHandle(handle) };
            None
        }
    }
}

impl Drop for LeaderLock {
    fn drop(&mut self) {
        // SAFETY: owned by this thread (see the type's doc); closed once.
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

/// Held by the one `winwright serve` daemon in this sign-in session. Deliberately separate from
/// [`LeaderLock`]: the daemon must never keep MCP processes from leading (tray icon and
/// Ctrl+Alt+Esc belong to the leader). A named mutex belongs to the thread that took it, so a
/// holder thread owns it for the daemon's lifetime and releases it when dropped from any
/// async worker thread, or when the process exits.
pub struct ServeLock {
    release: HANDLE,
    holder: Option<std::thread::JoinHandle<()>>,
}

// SAFETY: an event handle may be signalled from any thread.
unsafe impl Send for ServeLock {}

impl ServeLock {
    /// `None` when another `winwright serve` already holds it.
    pub fn try_acquire() -> Option<Self> {
        // SAFETY: a named manual-reset event, created unsignalled or opened if it exists.
        let release = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.ok()?;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let raw = release.0 as usize;
        let holder = std::thread::Builder::new()
            .name("winwright-serve-lock".into())
            .spawn(move || {
                let release = HANDLE(raw as *mut _);
                // SAFETY: a named mutex, opened if it exists.
                let Ok(mutex) =
                    (unsafe { CreateMutexW(None, false, w!("Local\\Winwright.Serve")) })
                else {
                    let _ = ready_tx.send(false);
                    return;
                };
                // SAFETY: a zero timeout only tries; an abandoned mutex (its owner died) is ours.
                let wait = unsafe { WaitForSingleObject(mutex, 0) };
                let owned = wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED;
                let _ = ready_tx.send(owned);
                if owned {
                    // SAFETY: waits until the owner drops the lock; this thread owns the mutex.
                    unsafe {
                        let _ = WaitForSingleObject(release, INFINITE);
                        let _ = ReleaseMutex(mutex);
                    }
                }
                // SAFETY: our handle, closed once.
                unsafe {
                    let _ = CloseHandle(mutex);
                }
            })
            .ok();
        if holder.is_some() && ready_rx.recv() == Ok(true) {
            Some(Self { release, holder })
        } else {
            // SAFETY: our handle, closed once.
            unsafe {
                let _ = CloseHandle(release);
            }
            None
        }
    }
}

impl Drop for ServeLock {
    fn drop(&mut self) {
        // SAFETY: signals the holder thread, which releases the mutex on its own thread.
        unsafe {
            let _ = SetEvent(self.release);
        }
        if let Some(holder) = self.holder.take() {
            let _ = holder.join();
        }
        // SAFETY: our handle, closed once after the holder finished.
        unsafe {
            let _ = CloseHandle(self.release);
        }
    }
}

/// What some Winwright process is doing right now (an action's summary, never typed text),
/// for the tray icon of the one that shows it. A small named shared memory block guarded by a
/// named mutex so concurrent processes never race and a crashed writer recovers via WAIT_ABANDONED.
pub struct Activity {
    lock: HANDLE,
    map: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

// SAFETY: the mapping is guarded by `lock`, which is acquired and released within each call on
// the calling thread; the handles themselves may be used across threads.
unsafe impl Send for Activity {}
// SAFETY: as above.
unsafe impl Sync for Activity {}

/// UTF-16 units kept; a tray tooltip holds 127.
const ACTIVITY_UNITS: usize = 120;
/// reserved/seq (u32), length (u32), tick (u64), text.
const ACTIVITY_SIZE: usize = 16 + ACTIVITY_UNITS * 2;
/// An activity older than this is over (its process ended mid-action).
const ACTIVITY_STALE_MS: u64 = 5_000;
/// How long `current` waits for the mutex before skipping this poll.
const ACTIVITY_READ_WAIT_MS: u32 = 50;

/// RAII guard for a held Win32 mutex on the current thread.
struct MutexGuard(HANDLE);

impl Drop for MutexGuard {
    fn drop(&mut self) {
        // SAFETY: acquired on this thread right before constructing the guard.
        let _ = unsafe { ReleaseMutex(self.0) };
    }
}

/// Encodes at most `max_units` UTF-16 code units without splitting a surrogate pair.
fn encode_utf16_bounded(text: &str, max_units: usize) -> Vec<u16> {
    let mut units = Vec::with_capacity(text.len().min(max_units));
    for c in text.chars() {
        if units.len() + c.len_utf16() > max_units {
            break;
        }
        let mut buf = [0u16; 2];
        units.extend_from_slice(c.encode_utf16(&mut buf));
    }
    units
}

impl Activity {
    pub fn open() -> Option<Self> {
        // SAFETY: a named mutex and page-file backed mapping, created or opened; mapped right after.
        unsafe {
            let lock = CreateMutexW(None, false, w!("Local\\Winwright.Activity.Lock")).ok()?;
            let Some(map) = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                ACTIVITY_SIZE as u32,
                w!("Local\\Winwright.Activity"),
            )
            .ok() else {
                let _ = CloseHandle(lock);
                return None;
            };
            let view = MapViewOfFile(map, FILE_MAP_ALL_ACCESS, 0, 0, ACTIVITY_SIZE);
            if view.Value.is_null() {
                let _ = CloseHandle(map);
                let _ = CloseHandle(lock);
                return None;
            }
            Some(Self { lock, map, view })
        }
    }

    fn try_lock(&self, timeout_ms: u32) -> Option<MutexGuard> {
        // SAFETY: waits on our live mutex handle; WAIT_ABANDONED recovers after a crashed writer.
        let wait = unsafe { WaitForSingleObject(self.lock, timeout_ms) };
        (wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED).then_some(MutexGuard(self.lock))
    }

    fn base(&self) -> *mut u8 {
        self.view.Value.cast()
    }

    /// Posts `text` (empty: nothing going on). Skipped when another process is writing.
    pub fn post(&self, text: &str) {
        let Some(_guard) = self.try_lock(0) else {
            return;
        };
        let units = encode_utf16_bounded(text, ACTIVITY_UNITS);
        // SAFETY: `self.lock` serializes all access to the mapping; GetTickCount64 reads a clock;
        // every write stays inside the mapped view.
        unsafe {
            let tick = windows::Win32::System::SystemInformation::GetTickCount64();
            std::ptr::write_volatile(self.base().add(4).cast::<u32>(), units.len() as u32);
            std::ptr::write_volatile(self.base().add(8).cast::<u64>(), tick);
            for (i, unit) in units.iter().enumerate() {
                std::ptr::write_volatile(self.base().add(16 + i * 2).cast::<u16>(), *unit);
            }
        }
    }

    /// The latest activity if it is recent and not empty.
    pub fn current(&self) -> Option<String> {
        let _guard = self.try_lock(ACTIVITY_READ_WAIT_MS)?;
        // SAFETY: `self.lock` serializes all access to the mapping; reads stay inside the view.
        let (len, tick, units) = unsafe {
            let len = (std::ptr::read_volatile(self.base().add(4).cast::<u32>()) as usize)
                .min(ACTIVITY_UNITS);
            let tick = std::ptr::read_volatile(self.base().add(8).cast::<u64>());
            let units: Vec<u16> = (0..len)
                .map(|i| std::ptr::read_volatile(self.base().add(16 + i * 2).cast::<u16>()))
                .collect();
            (len, tick, units)
        };
        drop(_guard);
        // SAFETY: reads a clock.
        let now = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
        (len > 0 && now.saturating_sub(tick) < ACTIVITY_STALE_MS)
            .then(|| String::from_utf16_lossy(&units))
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        // SAFETY: unmaps and closes our own view and handles once.
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.map);
            let _ = CloseHandle(self.lock);
        }
    }
}

/// Registers a Win32 console control handler for Ctrl+C, Ctrl+Break, close, logoff, and shutdown.
/// Removes `cleanup_path` synchronously inside the handler (covering hard termination on
/// `CTRL_CLOSE_EVENT`) and invokes `on_shutdown` so the caller can exit cleanly.
pub struct ConsoleCtrlGuard;

struct CtrlState {
    cleanup_path: std::path::PathBuf,
    on_shutdown: Box<dyn Fn() + Send + 'static>,
}

static CTRL_STATE: std::sync::Mutex<Option<CtrlState>> = std::sync::Mutex::new(None);

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> windows::core::BOOL {
    use windows::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    };
    if !matches!(
        ctrl_type,
        CTRL_C_EVENT
            | CTRL_BREAK_EVENT
            | CTRL_CLOSE_EVENT
            | CTRL_LOGOFF_EVENT
            | CTRL_SHUTDOWN_EVENT
    ) {
        return windows::core::BOOL(0);
    }
    if let Ok(guard) = CTRL_STATE.lock()
        && let Some(state) = guard.as_ref()
    {
        let _ = std::fs::remove_file(&state.cleanup_path);
        (state.on_shutdown)();
    }
    windows::core::BOOL(1)
}

impl ConsoleCtrlGuard {
    pub fn register(
        cleanup_path: std::path::PathBuf,
        on_shutdown: impl Fn() + Send + 'static,
    ) -> WinwrightResult<Self> {
        use windows::Win32::System::Console::SetConsoleCtrlHandler;
        *CTRL_STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CtrlState {
            cleanup_path,
            on_shutdown: Box::new(on_shutdown),
        });
        // SAFETY: `console_ctrl_handler` matches the Win32 `PHANDLER_ROUTINE` ABI and reads only
        // static synchronized state.
        if let Err(e) = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), true) } {
            *CTRL_STATE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            return Err(WinwrightError::Platform {
                operation: "SetConsoleCtrlHandler".into(),
                hresult: e.code().0,
            });
        }
        Ok(Self)
    }
}

impl Drop for ConsoleCtrlGuard {
    fn drop(&mut self) {
        use windows::Win32::System::Console::SetConsoleCtrlHandler;
        // SAFETY: unregisters the handler installed by `register`.
        let _ = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), false) };
        *CTRL_STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_activity_posted_by_one_handle_is_read_by_another() {
        let (a, b) = (Activity::open().unwrap(), Activity::open().unwrap());
        a.post("Click Button \"Send\" in Discord.exe");
        assert_eq!(
            b.current().as_deref(),
            Some("Click Button \"Send\" in Discord.exe")
        );
        a.post("");
        assert_eq!(b.current(), None, "empty means nothing going on");
        a.post(&"x".repeat(500));
        assert_eq!(
            b.current().unwrap().len(),
            ACTIVITY_UNITS,
            "cut to fit a tooltip"
        );
        a.post("");
    }

    #[test]
    fn encode_utf16_bounded_never_splits_surrogate_pairs() {
        let mut s = "a".repeat(ACTIVITY_UNITS - 1);
        s.push('😀');
        let units = encode_utf16_bounded(&s, ACTIVITY_UNITS);
        assert_eq!(units.len(), ACTIVITY_UNITS - 1);
        assert!(String::from_utf16(&units).is_ok());
    }
}
