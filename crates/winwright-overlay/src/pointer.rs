//! Low-level mouse hook (native UI thread only): reports the person's own button clicks for
//! guides, and optionally detects rapid horizontal mouse-jerk reversals as an opt-in hardware
//! kill switch alongside Ctrl+Alt+Escape. Installed while someone watches or kill-switch detection
//! is enabled, skips injected input, and never sees the keyboard.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::Arc;

use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, HC_ACTION, HHOOK, LLMHF_INJECTED, MSLLHOOKSTRUCT, SetWindowsHookExW,
    UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP,
};
use winwright_contracts::WinwrightResult;
use winwright_contracts::geometry::PhysicalPoint;
use winwright_contracts::input::MouseButton;
use winwright_contracts::overlay::PointerEvent;

use crate::platform;

pub type Watcher = Arc<dyn Fn(PointerEvent) + Send + Sync>;
pub type KillCallback = Arc<dyn Fn() + Send + Sync>;

/// Minimum horizontal travel (px) in one direction before a reversal counts as a jerk swing.
const JERK_MIN_SWING_PX: i32 = 250;
/// Number of qualifying direction reversals required to trigger the kill switch.
const JERK_REVERSALS_NEEDED: usize = 4;
/// Sliding time window (ms) for qualifying direction reversals.
const JERK_WINDOW_MS: u32 = 1_200;

/// Detects rapid back-and-forth horizontal mouse shakes while ignoring normal cursor movement.
#[derive(Default)]
pub(crate) struct JerkDetector {
    last_x: Option<i32>,
    dir: i8,
    travel: i32,
    reversals: VecDeque<u32>,
}

impl JerkDetector {
    /// Feeds one non-injected cursor sample `(x, time_ms)`. Returns `true` when the kill-switch
    /// gesture completes, clearing internal state so it triggers once per shake.
    pub(crate) fn push(&mut self, x: i32, time_ms: u32) -> bool {
        let Some(prev_x) = self.last_x.replace(x) else {
            return false;
        };
        let dx = x.saturating_sub(prev_x);
        if dx == 0 {
            return false;
        }
        let step_dir: i8 = if dx > 0 { 1 } else { -1 };
        if self.dir == 0 {
            self.dir = step_dir;
            self.travel = dx.saturating_abs();
            return false;
        }
        if step_dir == self.dir {
            self.travel = self.travel.saturating_add(dx.saturating_abs());
            return false;
        }
        if self.travel < JERK_MIN_SWING_PX {
            // Small jitter does not count as a swing; restart tracking in the new direction.
            self.dir = step_dir;
            self.travel = dx.saturating_abs();
            return false;
        }
        self.dir = step_dir;
        self.travel = dx.saturating_abs();
        while let Some(&oldest) = self.reversals.front() {
            if time_ms.wrapping_sub(oldest) > JERK_WINDOW_MS {
                self.reversals.pop_front();
            } else {
                break;
            }
        }
        self.reversals.push_back(time_ms);
        if self.reversals.len() >= JERK_REVERSALS_NEEDED {
            self.reversals.clear();
            self.travel = 0;
            self.dir = 0;
            return true;
        }
        false
    }
}

thread_local! {
    static WATCHERS: RefCell<Vec<(u64, Watcher)>> = const { RefCell::new(Vec::new()) };
    static KILL_SWITCH: RefCell<Option<KillCallback>> = const { RefCell::new(None) };
    static JERK: RefCell<JerkDetector> = const { RefCell::new(JerkDetector {
        last_x: None,
        dir: 0,
        travel: 0,
        reversals: VecDeque::new(),
    }) };
    static HOOK: Cell<Option<HHOOK>> = const { Cell::new(None) };
}

/// Low-integrity injected flag for `MSLLHOOKSTRUCT::flags`.
const LLMHF_LOWER_IL_INJECTED: u32 = 0x0000_0002;

fn is_injected(info: &MSLLHOOKSTRUCT) -> bool {
    info.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED) != 0
}

/// The event for one hooked mouse message, or `None` for moves, wheels and injected input.
pub(crate) fn event(message: u32, info: &MSLLHOOKSTRUCT) -> Option<PointerEvent> {
    if is_injected(info) {
        return None;
    }
    let (button, down) = match message {
        WM_LBUTTONDOWN => (MouseButton::Left, true),
        WM_LBUTTONUP => (MouseButton::Left, false),
        WM_RBUTTONDOWN => (MouseButton::Right, true),
        WM_RBUTTONUP => (MouseButton::Right, false),
        WM_MBUTTONDOWN => (MouseButton::Middle, true),
        WM_MBUTTONUP => (MouseButton::Middle, false),
        _ => return None,
    };
    Some(PointerEvent {
        point: PhysicalPoint {
            x: info.pt.x,
            y: info.pt.y,
        },
        button,
        down,
    })
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lParam points at this event's MSLLHOOKSTRUCT.
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        let message = wparam.0 as u32;
        if message == WM_MOUSEMOVE && !is_injected(info) {
            let triggered = JERK.with(|j| {
                j.try_borrow_mut()
                    .ok()
                    .is_some_and(|mut d| d.push(info.pt.x, info.time))
            });
            if triggered {
                crate::thread::guarded("kill-switch", fire_kill_switch);
            }
        } else if let Some(event) = event(message, info) {
            crate::thread::guarded("pointer", || notify(event));
        }
    }
    // SAFETY: passes the event on unchanged; every hook must.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn fire_kill_switch() {
    let cb = KILL_SWITCH.with(|k| k.try_borrow().ok().and_then(|g| g.clone()));
    if let Some(cb) = cb {
        tracing::warn!("hardware kill switch triggered by rapid mouse-jerk gesture");
        cb();
    }
}

fn notify(event: PointerEvent) {
    let watchers: Vec<Watcher> = WATCHERS.with(|w| {
        w.try_borrow()
            .map(|w| w.iter().map(|(_, f)| Arc::clone(f)).collect())
            .unwrap_or_default()
    });
    for watcher in watchers {
        watcher(event);
    }
}

fn ensure_hook(hinstance: HINSTANCE) -> WinwrightResult<()> {
    if HOOK.get().is_none() {
        // SAFETY: a global low-level hook; Windows calls `mouse_hook` on this thread, which
        // pumps messages.
        let hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), Some(hinstance), 0) }
            .map_err(|e| platform("SetWindowsHookExW", &e))?;
        HOOK.set(Some(hook));
    }
    Ok(())
}

fn maybe_unhook() {
    let watchers_empty = WATCHERS.with(|w| w.borrow().is_empty());
    let kill_none = KILL_SWITCH.with(|k| k.borrow().is_none());
    if watchers_empty
        && kill_none
        && let Some(hook) = HOOK.take()
    {
        // SAFETY: installed by this thread and removed once.
        let _ = unsafe { UnhookWindowsHookEx(hook) };
    }
}

pub fn watch(hinstance: HINSTANCE, id: u64, watcher: Watcher) -> WinwrightResult<()> {
    ensure_hook(hinstance)?;
    WATCHERS.with(|w| w.borrow_mut().push((id, watcher)));
    Ok(())
}

pub fn unwatch(id: u64) {
    WATCHERS.with(|w| w.borrow_mut().retain(|(i, _)| *i != id));
    maybe_unhook();
}

/// Enables or clears the opt-in mouse-jerk emergency-stop listener.
pub fn set_kill_switch(
    hinstance: HINSTANCE,
    callback: Option<KillCallback>,
) -> WinwrightResult<()> {
    if let Some(cb) = callback {
        ensure_hook(hinstance)?;
        JERK.with(|j| *j.borrow_mut() = JerkDetector::default());
        KILL_SWITCH.with(|k| *k.borrow_mut() = Some(cb));
    } else {
        KILL_SWITCH.with(|k| *k.borrow_mut() = None);
        JERK.with(|j| *j.borrow_mut() = JerkDetector::default());
        maybe_unhook();
    }
    Ok(())
}

/// Removes the hook, watchers, and kill-switch callback.
pub fn stop() {
    WATCHERS.with(|w| w.borrow_mut().clear());
    KILL_SWITCH.with(|k| *k.borrow_mut() = None);
    JERK.with(|j| *j.borrow_mut() = JerkDetector::default());
    if let Some(hook) = HOOK.take() {
        // SAFETY: installed by this thread and removed once.
        let _ = unsafe { UnhookWindowsHookEx(hook) };
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEWHEEL;

    use super::*;

    fn info(flags: u32) -> MSLLHOOKSTRUCT {
        MSLLHOOKSTRUCT {
            pt: POINT { x: -20, y: 300 },
            flags,
            ..Default::default()
        }
    }

    #[test]
    fn only_the_persons_own_button_presses_and_releases_count() {
        let press = event(WM_RBUTTONDOWN, &info(0)).unwrap();
        assert_eq!(
            press,
            PointerEvent {
                point: PhysicalPoint { x: -20, y: 300 },
                button: MouseButton::Right,
                down: true,
            }
        );
        let release = event(WM_LBUTTONUP, &info(0)).unwrap();
        assert_eq!((release.button, release.down), (MouseButton::Left, false));
        assert_eq!(
            event(WM_MBUTTONDOWN, &info(0)).unwrap().button,
            MouseButton::Middle
        );
        // Winwright's own clicks (and any other injected input) are not the person's.
        assert_eq!(event(WM_LBUTTONDOWN, &info(LLMHF_INJECTED)), None);
        assert_eq!(event(WM_LBUTTONDOWN, &info(LLMHF_LOWER_IL_INJECTED)), None);
        assert_eq!(
            event(
                WM_LBUTTONDOWN,
                &info(LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED)
            ),
            None
        );
        assert_eq!(event(WM_MOUSEMOVE, &info(0)), None);
        assert_eq!(event(WM_MOUSEWHEEL, &info(0)), None);
    }

    #[test]
    fn jerk_detector_triggers_only_on_rapid_large_reversals() {
        let mut d = JerkDetector::default();
        // Normal small wiggles never trigger.
        for (x, t) in [
            (0, 0),
            (80, 100),
            (20, 200),
            (100, 300),
            (10, 400),
            (90, 500),
        ] {
            assert!(!d.push(x, t));
        }
        // Slow large moves outside the time window never trigger.
        let mut d = JerkDetector::default();
        for (x, t) in [
            (0, 0),
            (300, 500),
            (0, 1_500),
            (300, 2_500),
            (0, 3_500),
            (300, 4_500),
        ] {
            assert!(!d.push(x, t));
        }
        // Rapid large horizontal shake triggers on the 4th reversal and resets cleanly.
        let mut d = JerkDetector::default();
        assert!(!d.push(0, 0));
        assert!(!d.push(300, 100));
        assert!(!d.push(0, 200)); // reversal 1
        assert!(!d.push(320, 300)); // reversal 2
        assert!(!d.push(-10, 400)); // reversal 3
        assert!(d.push(310, 500)); // reversal 4 -> trigger!
        assert!(!d.push(0, 550), "resets after firing");
    }
}
