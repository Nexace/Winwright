use windows::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_CONTEXT_SYSTEM_AWARE,
    DPI_AWARENESS_CONTEXT_UNAWARE, DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED,
    GetAwarenessFromDpiAwarenessContext, GetThreadDpiAwarenessContext,
    SetProcessDpiAwarenessContext,
};

/// Declares Per-Monitor-V2 awareness so UIA rectangles, cursor positions, and window bounds
/// are all physical pixels (spec §43). Must run before any HWND is created.
/// Returns false when awareness was already fixed (by a manifest or an earlier call).
pub fn enable_per_monitor_dpi_awareness() -> bool {
    // SAFETY: plain process-wide flag; no pointers are passed.
    match unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) } {
        Ok(()) => true,
        Err(err) => {
            tracing::debug!(%err, "DPI awareness already set");
            false
        }
    }
}

/// Reports the calling thread's effective DPI awareness mode as a stable label.
pub fn current_dpi_awareness() -> &'static str {
    // SAFETY: query-only calls returning an opaque context handle/enum with no pointers.
    unsafe {
        let ctx = GetThreadDpiAwarenessContext();
        if AreDpiAwarenessContextsEqual(ctx, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).as_bool() {
            return "per-monitor-v2";
        }
        if AreDpiAwarenessContextsEqual(ctx, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE).as_bool() {
            return "per-monitor-v1";
        }
        if AreDpiAwarenessContextsEqual(ctx, DPI_AWARENESS_CONTEXT_SYSTEM_AWARE).as_bool() {
            return "system";
        }
        if AreDpiAwarenessContextsEqual(ctx, DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED).as_bool() {
            return "unaware-gdi-scaled";
        }
        if AreDpiAwarenessContextsEqual(ctx, DPI_AWARENESS_CONTEXT_UNAWARE).as_bool() {
            return "unaware";
        }
        match GetAwarenessFromDpiAwarenessContext(ctx).0 {
            0 => "unaware",
            1 => "system",
            2 => "per-monitor",
            _ => "unknown",
        }
    }
}
