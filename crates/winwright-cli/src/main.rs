mod args;
mod daemon;
mod doctor;
mod setup;
mod tray_menu;
mod update;

use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use winwright_contracts::WinwrightError;
use winwright_contracts::action::{ActionResult, DesktopAction};
use winwright_contracts::config::Config;
use winwright_contracts::element::ElementDetails;
use winwright_contracts::ids::SessionId;
use winwright_contracts::input::{MouseButton, parse_chord};
use winwright_contracts::locator::FindResult;
use winwright_contracts::security::{ConfirmationPrompt, Confirmer};
use winwright_contracts::snapshot::SnapshotRequest;
use winwright_contracts::window::WindowInfo;
use winwright_core::{Engine, InspectRequest};

use crate::args::{Cli, Command};

fn init_logging() {
    // stderr only: stdout is reserved for command output and, later, MCP frames.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("WINWRIGHT_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
}

/// Captured output of one CLI command, shared identically between local execution and `winwright serve`.
struct CmdOutput {
    stdout: String,
    stderr: String,
}

impl CmdOutput {
    fn new() -> Self {
        Self {
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn push_json<T: serde::Serialize>(&mut self, value: &T) {
        let _ = writeln!(
            self.stdout,
            "{}",
            serde_json::to_string_pretty(value).expect("DTOs serialize")
        );
    }
}

fn format_error(err: &WinwrightError, json: bool) -> (String, String) {
    if json {
        let line = serde_json::to_string(&err.payload()).expect("payload serializes");
        (format!("{line}\n"), String::new())
    } else {
        let mut stderr = String::new();
        let _ = writeln!(stderr, "error [{}]: {err}", err.code().as_str());
        if let Some(hint) = err.hint() {
            let _ = writeln!(stderr, "hint: {hint}");
        }
        for m in err.payload().matches {
            let _ = writeln!(stderr, "  candidate: {m}");
        }
        (String::new(), stderr)
    }
}

/// Optional backends, started only for the commands that need them.
#[derive(Clone, Copy, Default)]
struct Extras {
    capture: bool,
    overlay: bool,
    system: bool,
}

impl Extras {
    fn for_command(command: &Command, config: &Config) -> Self {
        Self {
            capture: matches!(command, Command::Screenshot(_) | Command::Ocr(_)),
            overlay: matches!(command, Command::Highlight(_)) && config.overlay.enabled,
            system: matches!(command, Command::Launch(_) | Command::Processes),
        }
    }
}

fn overlays_disabled() -> WinwrightError {
    WinwrightError::ActionBlocked {
        reason: "overlays are disabled in config (overlay.enabled)".into(),
    }
}

/// `server.mcpStdio: false` turns the stdio MCP server off.
fn check_mcp_enabled(config: &Config) -> Result<(), WinwrightError> {
    if config.server.mcp_stdio {
        Ok(())
    } else {
        Err(WinwrightError::ActionBlocked {
            reason: "MCP over stdio is disabled in config (server.mcpStdio)".into(),
        })
    }
}

/// Confirmations always go to the person at this machine; audit follows config.
fn with_safety(engine: Engine) -> Engine {
    let audit = engine.config().security.audit;
    let engine = engine.with_confirmer(Arc::new(winwright_overlay::NativeConfirmer::new()));
    match (audit, winwright_core::audit::AuditLog::default_path()) {
        (true, Some(path)) => engine.with_audit(winwright_core::audit::AuditLog::new(
            path,
            winwright_core::audit::DEFAULT_MAX_BYTES,
        )),
        _ => engine,
    }
}

fn build_engine(config: Config, extras: Extras) -> Result<Engine, WinwrightError> {
    let uia = winwright_uia::UiaBackend::start()?;
    let mut engine = with_safety(
        Engine::new(
            config,
            Arc::new(winwright_win32::Win32Windows),
            Arc::new(uia),
        )
        .with_input(Arc::new(winwright_input::SendInputBackend::new())),
    );
    if extras.capture {
        engine = engine.with_capture(Arc::new(winwright_capture::WgcCapture::start()?));
    }
    if extras.overlay {
        engine = engine.with_overlay(Arc::new(winwright_overlay::NativeOverlay::start()?));
    }
    if extras.system {
        engine = engine
            .with_processes(Arc::new(winwright_shell::SystemProcesses::new()))
            .with_files(Arc::new(winwright_files::LocalFiles::new()));
    }
    Ok(engine)
}

fn write_windows(out: &mut CmdOutput, windows: &[WindowInfo]) {
    for w in windows {
        let mut flags = String::new();
        if w.minimized {
            flags.push_str(" (minimized)");
        }
        if w.topmost {
            flags.push_str(" (topmost)");
        }
        let _ = writeln!(
            out.stdout,
            "{} {:#010x} {:>6} {:<24} {:?}{flags}",
            if w.foreground { '*' } else { ' ' },
            w.hwnd,
            w.process_id,
            w.process_name,
            w.title,
        );
    }
}

fn write_ocr(
    out: &mut CmdOutput,
    text: &winwright_contracts::capture::ScreenText,
    find: Option<&str>,
    json: bool,
) {
    let rect = |r: &winwright_contracts::geometry::PhysicalRect| {
        serde_json::json!([r.left, r.top, r.width(), r.height()])
    };
    let center = |r: &winwright_contracts::geometry::PhysicalRect| {
        serde_json::json!([r.left + r.width() / 2, r.top + r.height() / 2])
    };
    let needle = find.map(str::to_lowercase).filter(|f| !f.trim().is_empty());
    if json {
        let value = match needle {
            None => {
                let lines: Vec<_> = text
                    .lines
                    .iter()
                    .map(|l| serde_json::json!({"text": l.text, "box": rect(&l.bounds)}))
                    .collect();
                serde_json::json!({"language": text.language, "lines": lines, "pixels": "screen"})
            }
            Some(q) => {
                let mut matches = Vec::new();
                for line in &text.lines {
                    let words: Vec<_> = line
                        .words
                        .iter()
                        .filter(|w| w.text.to_lowercase().contains(&q))
                        .collect();
                    if words.is_empty() && line.text.to_lowercase().contains(&q) {
                        matches.push(
                            serde_json::json!({"text": line.text, "click": center(&line.bounds)}),
                        );
                    }
                    for w in words {
                        matches.push(serde_json::json!({
                            "text": w.text,
                            "line": line.text,
                            "click": center(&w.bounds),
                        }));
                    }
                }
                serde_json::json!({
                    "matches": matches,
                    "hint": "click points are screen pixels",
                })
            }
        };
        out.push_json(&value);
        return;
    }
    match needle {
        None => {
            if text.lines.is_empty() {
                let _ = writeln!(out.stderr, "no text found");
                return;
            }
            for line in &text.lines {
                let _ = writeln!(out.stdout, "{}", line.text);
            }
        }
        Some(q) => {
            let mut found = 0usize;
            for line in &text.lines {
                let words: Vec<_> = line
                    .words
                    .iter()
                    .filter(|w| w.text.to_lowercase().contains(&q))
                    .collect();
                if words.is_empty() && line.text.to_lowercase().contains(&q) {
                    let c = line.bounds.center();
                    let _ = writeln!(out.stdout, "{},{}  {}", c.x, c.y, line.text);
                    found += 1;
                }
                for w in words {
                    let c = w.bounds.center();
                    let _ = writeln!(out.stdout, "{},{}  {}", c.x, c.y, w.text);
                    found += 1;
                }
            }
            if found == 0 {
                let _ = writeln!(out.stderr, "no matches");
            }
        }
    }
}

fn write_details(out: &mut CmdOutput, d: &ElementDetails) {
    let e = &d.element;
    let _ = writeln!(out.stdout, "{}  [{}]", d.element.path, e.reference);
    let mut row = |k: &str, v: String| {
        if !v.is_empty() {
            let _ = writeln!(out.stdout, "  {k:<18} {v}");
        }
    };
    row("Role", format!("{:?} ({})", e.role, d.control_type_id));
    row("Name", e.name.clone());
    row("AutomationId", e.automation_id.clone());
    row("ClassName", e.class_name.clone());
    row("FrameworkId", e.framework.clone());
    row("Process", format!("{} ({})", d.process_name, d.process_id));
    row(
        "Bounds",
        e.bounds
            .map(|b| format!("[{}, {}, {}, {}]", b.left, b.top, b.right, b.bottom))
            .unwrap_or_default(),
    );
    row(
        "State",
        format!(
            "enabled={} focused={} offscreen={} focusable={}",
            e.enabled, e.focused, d.offscreen, d.keyboard_focusable
        ),
    );
    row("Patterns", format!("{:?}", e.patterns));
    row("Value", e.value.clone().unwrap_or_default());
    row("RuntimeId", format!("{:?}", d.runtime_id));
    row("HelpText", d.help_text.clone());
}

fn write_found(out: &mut CmdOutput, found: &FindResult) {
    for m in &found.matches {
        let mut line = format!("{:<5} {}", m.reference, m.path);
        if !m.automation_id.is_empty() {
            line.push_str(&format!("  id={:?}", m.automation_id));
        }
        if !m.enabled {
            line.push_str("  disabled");
        }
        let _ = writeln!(out.stdout, "{line}");
    }
    if found.count as usize > found.matches.len() {
        let _ = writeln!(
            out.stdout,
            "... {} more",
            found.count as usize - found.matches.len()
        );
    }
    if found.count == 0 {
        let _ = writeln!(out.stderr, "no matches");
    }
    for w in &found.warnings {
        let _ = writeln!(out.stderr, "warning: {w}");
    }
}

fn write_action(out: &mut CmdOutput, r: &ActionResult) {
    let mut line = format!(
        "{} {:?} {}",
        if r.verified { "ok" } else { "done" },
        r.method,
        r.target
    );
    if let Some(reference) = &r.reference {
        line.push_str(&format!(" [{reference}]"));
    }
    line.push_str(&format!(
        " {} {} ms",
        if r.verified { "verified" } else { "unverified" },
        r.duration_ms
    ));
    let _ = writeln!(out.stdout, "{line}");
    if let Some(after) = &r.after {
        let _ = writeln!(out.stdout, "  after: {after}");
    }
    for w in &r.opened_windows {
        let _ = writeln!(out.stdout, "  opened: {w}");
    }
    for w in &r.closed_windows {
        let _ = writeln!(out.stdout, "  closed: {w}");
    }
    if let Some(text) = &r.text {
        let _ = writeln!(out.stdout, "{text}");
    }
    for w in &r.warnings {
        let _ = writeln!(out.stderr, "warning: {w}");
    }
}

/// MCP mode: stdout carries protocol frames only. Capture starts on first use; overlays and
/// the emergency-stop hotkey share one small native UI thread. Nothing persists after exit.
async fn serve_mcp(
    config: Config,
    taint_file: Option<std::path::PathBuf>,
) -> Result<(), WinwrightError> {
    let native = winwright_overlay::NativeUi::start()?;
    let uia = winwright_uia::UiaBackend::start()?;
    let overlays = config.overlay.enabled;
    let mut engine = with_safety(Engine::new(
        config,
        Arc::new(winwright_win32::Win32Windows),
        Arc::new(uia),
    ))
    .with_input(Arc::new(winwright_input::SendInputBackend::new()))
    .with_capture(Arc::new(winwright_capture::WgcCapture::lazy()))
    .with_processes(Arc::new(winwright_shell::SystemProcesses::new()))
    .with_files(Arc::new(winwright_files::LocalFiles::new()));
    if let Some(file) = taint_file {
        engine = engine.with_taint_file(file);
    }
    if let Some(activity) = shared_activity() {
        engine = engine.with_activity(Arc::new(move |text: &str| activity.post(text)));
    }
    if let Some(memory) = winwright_memory::Memory::from_env() {
        tracing::info!(dir = %memory.dir().display(), notion = memory.copies_to_notion(), "memory on");
        engine = engine.with_memory(Arc::new(memory));
    }
    let engine = Arc::new(if overlays {
        engine.with_overlay(Arc::new(native.overlay))
    } else {
        engine
    });
    // Every AI app (and every session of one) starts its own `winwright mcp`; they share one
    // emergency stop, and one tray icon and hotkey held by whichever runs first.
    let stop = Arc::new(winwright_win32::shared::StopSignal::open()?);
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let leader = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Until the AI app makes its first tool call this process stays out of sight: no tray icon
    // and no hotkey, so an app that only has Winwright registered shows and takes nothing.
    let used = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let coordinator = {
        let (engine, stop, done, leader, used) = (
            Arc::downgrade(&engine),
            Arc::clone(&stop),
            Arc::clone(&done),
            Arc::clone(&leader),
            Arc::clone(&used),
        );
        let (tray, hotkeys) = (native.tray.clone(), native.hotkeys.clone());
        let runtime = tokio::runtime::Handle::current();
        std::thread::Builder::new()
            .name("winwright-coordinator".into())
            .spawn(move || {
                coordinate(
                    &engine,
                    &stop,
                    &done,
                    &leader,
                    &used,
                    (&tray, &hotkeys),
                    &runtime,
                );
            })
            .map_err(|e| WinwrightError::BackendUnavailable {
                backend: "mcp".into(),
                reason: format!("cannot start the coordinator thread: {e}"),
            })?
    };
    let served = winwright_mcp::serve_stdio(Arc::clone(&engine), mcp_idle_timeout(), used)
        .await
        .map_err(|e| WinwrightError::BackendUnavailable {
            backend: "mcp".into(),
            reason: e.to_string(),
        });
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = coordinator.join();
    // The coordinator removed its icon and hotkey; this also covers a failed handshake.
    if leader.load(std::sync::atomic::Ordering::SeqCst) {
        native.tray.remove();
    }
    native.hotkeys.shutdown();
    if matches!(served, Ok(winwright_mcp::Ended::Idle)) {
        // The pending stdin read would keep the runtime from shutting down.
        std::process::exit(0);
    }
    served.map(|_| ())
}

/// How often a non-leading process checks whether it should lead (the leader exited).
const LEAD_RETRY: std::time::Duration = std::time::Duration::from_secs(2);
/// How quickly every process follows a stop or resume.
const STOP_POLL: std::time::Duration = std::time::Duration::from_millis(200);

/// Follows the shared stop signal in this process and, while it leads, shows the tray icon and
/// owns the emergency-stop hotkey. Returns once `done` is set; the lead goes with it.
fn coordinate(
    engine: &std::sync::Weak<Engine>,
    stop: &Arc<winwright_win32::shared::StopSignal>,
    done: &std::sync::atomic::AtomicBool,
    leader: &std::sync::atomic::AtomicBool,
    used: &std::sync::atomic::AtomicBool,
    (tray, hotkeys): (&winwright_overlay::TrayHost, &winwright_overlay::HotkeyHost),
    runtime: &tokio::runtime::Handle,
) {
    use std::sync::atomic::Ordering;
    let mut lead_state: Option<(
        winwright_win32::shared::LeaderLock,
        winwright_overlay::HotkeyId,
    )> = None;
    let mut last_try: Option<std::time::Instant> = None;
    let mut stopped = false;
    let mut shown_activity: Option<String> = None;
    while !done.load(Ordering::SeqCst) {
        let Some(e) = engine.upgrade() else { break };
        let now = stop.is_stopped();
        if now != stopped {
            stopped = now;
            if stopped {
                e.emergency_stop();
            } else {
                e.rearm();
            }
            if lead_state.is_some() {
                tray.update(tray_state(stopped));
                if stopped {
                    tray.notify(
                        "Winwright stopped",
                        "All AI actions are blocked in every app. Choose Resume in the tray menu to allow them again.",
                    );
                }
            }
        }
        drop(e);
        // The tray names what any Winwright process is doing right now.
        if lead_state.is_some() {
            let activity = shared_activity().and_then(|a| a.current());
            if activity != shown_activity {
                shown_activity = activity;
                tray.update(tray_state(stopped));
            }
        }
        if lead_state.is_none()
            && used.load(Ordering::Relaxed)
            && last_try.is_none_or(|t| t.elapsed() >= LEAD_RETRY)
        {
            last_try = Some(std::time::Instant::now());
            if let Some(lock) = winwright_win32::shared::LeaderLock::try_acquire() {
                // Leading without the hotkey (an older Winwright still holds it) would leave
                // nobody able to stop everything: let the lock go and try again later.
                if let Some(hotkey) = lead(engine, stop, tray, hotkeys, runtime, stopped) {
                    leader.store(true, Ordering::SeqCst);
                    lead_state = Some((lock, hotkey));
                }
            }
        }
        std::thread::sleep(STOP_POLL);
    }
    // Hand over cleanly: icon, kill switch, and hotkey go before the lock, so the next leader can take all.
    if let Some((lock, hotkey)) = lead_state {
        tray.remove();
        let _ = hotkeys.set_mouse_jerk_stop(None);
        let _ = hotkeys.unregister(hotkey);
        leader.store(false, Ordering::SeqCst);
        drop(lock);
    }
}

/// The hotkey and the tray icon for every Winwright process: both act through the shared stop
/// signal (and at once in this process). `None`, with nothing shown, when the hotkey is taken.
fn lead(
    engine: &std::sync::Weak<Engine>,
    stop: &Arc<winwright_win32::shared::StopSignal>,
    tray: &winwright_overlay::TrayHost,
    hotkeys: &winwright_overlay::HotkeyHost,
    runtime: &tokio::runtime::Handle,
    stopped: bool,
) -> Option<winwright_overlay::HotkeyId> {
    let (weak, signal) = (engine.clone(), Arc::clone(stop));
    let hotkey = match hotkeys.register_emergency_stop(
        None,
        Box::new(move || {
            signal.stop();
            if let Some(engine) = weak.upgrade() {
                engine.emergency_stop();
            }
        }),
    ) {
        Ok(id) => id,
        Err(err) => {
            tracing::debug!(%err, "emergency-stop hotkey taken; not leading yet");
            return None;
        }
    };
    let mouse_jerk_stop = engine
        .upgrade()
        .is_some_and(|e| e.config().security.mouse_jerk_stop);
    if mouse_jerk_stop {
        let (weak, signal) = (engine.clone(), Arc::clone(stop));
        if let Err(err) = hotkeys.set_mouse_jerk_stop(Some(Box::new(move || {
            signal.stop();
            if let Some(engine) = weak.upgrade() {
                engine.emergency_stop();
            }
        }))) {
            tracing::warn!(%err, "mouse-jerk kill switch unavailable");
        }
    }
    tracing::info!(
        "leading: the tray icon and emergency stop ({}) for every Winwright process",
        winwright_overlay::EMERGENCY_STOP_DEFAULT
    );
    let (weak, signal, menu_tray) = (engine.clone(), Arc::clone(stop), tray.clone());
    let runtime = runtime.clone();
    if let Err(err) = tray.show(
        tray_state(stopped),
        Box::new(move |id| match id {
            TRAY_STOP => {
                signal.stop();
                if let Some(engine) = weak.upgrade() {
                    engine.emergency_stop();
                }
                menu_tray.update(tray_state(true));
            }
            TRAY_REARM => {
                // A program clicking this menu must not undo the person's stop: resuming asks
                // through the dialog only real mouse or keyboard input can answer.
                let (signal, weak, tray) = (Arc::clone(&signal), weak.clone(), menu_tray.clone());
                runtime.spawn(async move {
                    let prompt = ConfirmationPrompt {
                        summary: "Resume AI actions in every app".into(),
                        target: None,
                        reason: "You stopped Winwright. Resuming lets AI apps use this PC again."
                            .into(),
                        timeout_ms: 45_000,
                        grant: None,
                    };
                    let confirmer = winwright_overlay::NativeConfirmer::new();
                    if matches!(confirmer.confirm(prompt).await, Ok(true)) {
                        signal.resume();
                        if let Some(engine) = weak.upgrade() {
                            engine.rearm();
                        }
                        tray.update(tray_state(false));
                    }
                });
            }
            TRAY_INSPECTOR => open_inspector(),
            TRAY_SETTINGS => tray_menu::open_settings(&menu_tray),
            TRAY_CHECK => tray_menu::check_this_pc(&menu_tray),
            TRAY_UPDATE => {
                if let Some(release) = update::available()
                    && update::is_valid_release_url(&release.url)
                {
                    spawn_detached(std::process::Command::new("explorer.exe").arg(release.url));
                }
            }
            TRAY_AUDIT if !open_recent_activity() => menu_tray.notify(
                "No activity yet",
                "Winwright lists every AI action here once an assistant acts (unless the activity log is off in Settings).",
            ),
            _ => {}
        }),
    ) {
        tracing::warn!(%err, "tray icon unavailable");
    }
    let (found_tray, menu_tray, signal) = (tray.clone(), tray.clone(), Arc::clone(stop));
    update::start(
        tray_menu::updates_enabled,
        move |release| {
            found_tray.notify(
                &format!("Winwright {} available", release.label()),
                "Choose \"Get Winwright\" in the tray menu to open the release page.",
            )
        },
        move || menu_tray.update(tray_state(signal.is_stopped())),
    );
    Some(hotkey)
}

/// Idle shutdown for `winwright mcp`: `WINWRIGHT_IDLE_MINUTES` (default 10, 0 = never), so
/// nothing keeps running unused. Some apps do not restart a server that quit on its own:
/// restart the app, or set 0 in its config.
fn parse_idle_timeout(raw: Option<&str>) -> Option<std::time::Duration> {
    let minutes = raw.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(10);
    (minutes > 0).then(|| std::time::Duration::from_secs(minutes.saturating_mul(60)))
}

fn mcp_idle_timeout() -> Option<std::time::Duration> {
    parse_idle_timeout(std::env::var("WINWRIGHT_IDLE_MINUTES").ok().as_deref())
}

const TRAY_STOP: u32 = 1;
const TRAY_REARM: u32 = 2;
const TRAY_INSPECTOR: u32 = 3;
const TRAY_AUDIT: u32 = 4;
const TRAY_SETTINGS: u32 = 5;
const TRAY_CHECK: u32 = 6;
const TRAY_UPDATE: u32 = 7;

/// The slot every Winwright process posts its current action to (see `shared::Activity`).
fn shared_activity() -> Option<&'static winwright_win32::shared::Activity> {
    static ACTIVITY: std::sync::OnceLock<Option<winwright_win32::shared::Activity>> =
        std::sync::OnceLock::new();
    ACTIVITY
        .get_or_init(winwright_win32::shared::Activity::open)
        .as_ref()
}

fn tray_state(stopped: bool) -> winwright_overlay::TrayState {
    use winwright_overlay::theme::glyph;
    use winwright_overlay::{TrayMenuItem, TrayState};
    let item = |id, label: &str, glyph, separator_before| TrayMenuItem {
        id,
        label: label.into(),
        enabled: true,
        glyph: Some(glyph),
        separator_before,
    };
    let working = (!stopped)
        .then(|| shared_activity().and_then(|a| a.current()))
        .flatten();
    let mut state = TrayState {
        tooltip: match (&working, stopped) {
            (_, true) => "Winwright \u{00B7} stopped (AI actions are blocked)".into(),
            (Some(doing), false) => format!("Winwright \u{00B7} {doing}"),
            (None, false) => "Winwright \u{00B7} ready for your AI assistant".into(),
        },
        active: !stopped,
        status: match (&working, stopped) {
            (_, true) => "Stopped \u{00B7} AI actions are blocked".into(),
            (Some(doing), false) => format!("Working \u{00B7} {doing}"),
            (None, false) => "Active \u{00B7} your AI assistant can act".into(),
        },
        items: vec![
            if stopped {
                item(TRAY_REARM, "Resume AI actions", glyph::PLAY, false)
            } else {
                item(
                    TRAY_STOP,
                    "Stop all AI actions\tCtrl+Alt+Esc",
                    glyph::STOP,
                    false,
                )
            },
            item(TRAY_INSPECTOR, "Open Inspector", glyph::SEARCH, true),
            item(TRAY_AUDIT, "Recent activity", glyph::HISTORY, false),
            item(TRAY_CHECK, "Check this PC", glyph::DIAGNOSTIC, false),
            item(TRAY_SETTINGS, "Settings", glyph::SETTINGS, true),
        ],
    };
    if let Some(release) = update::available() {
        let label = format!("Get Winwright {}", release.label());
        state
            .items
            .push(item(TRAY_UPDATE, &label, glyph::DOWNLOAD, false));
    }
    state
}

/// Starts a program for the user without waiting for it. Its stdio is never the MCP pipes:
/// stdout carries protocol frames, and a child holding the pipes keeps them open after exit.
fn spawn_detached(command: &mut std::process::Command) {
    if let Err(err) = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        tracing::warn!(%err, "could not start {:?}", command.get_program());
    }
}

/// Starts another `winwright` process (the Inspector).
fn open_inspector() {
    match std::env::current_exe() {
        Ok(exe) => spawn_detached(std::process::Command::new(exe).arg("inspector")),
        Err(err) => tracing::warn!(%err, "cannot locate winwright.exe"),
    }
}

/// How many of the latest audit events "Recent activity" lists.
const RECENT_ACTIVITY: usize = 200;

/// Opens the latest audit events as a plain list in Notepad (the user's own click from the tray
/// menu). False when nothing is recorded yet.
fn open_recent_activity() -> bool {
    use winwright_core::audit::{AuditLog, readable};
    let Some(log) = AuditLog::default_path() else {
        return false;
    };
    let lines = AuditLog::tail(&log, RECENT_ACTIVITY).unwrap_or_default();
    if lines.is_empty() {
        return false;
    }
    let text = format!(
        "Winwright: what your AI apps did on this PC, newest first (the last {RECENT_ACTIVITY} \
         actions).\nTyped text and field values are never recorded.\nFull log: {}\n\n{}",
        log.display(),
        readable(&lines, winwright_memory::local_ms)
    );
    let list = std::env::temp_dir().join("winwright-recent-activity.txt");
    if let Err(err) = std::fs::write(&list, text) {
        tracing::warn!(%err, "cannot write the activity list; opening the raw log");
        spawn_detached(std::process::Command::new("notepad.exe").arg(&log));
        return true;
    }
    spawn_detached(std::process::Command::new("notepad.exe").arg(&list));
    true
}

/// Persistent per-user daemon (`winwright serve`): keeps a warm `Engine` alive under
/// `ServeLock`, accepts authenticated loopback CLI commands, and cleans up all `process_session`
/// children and `daemon.json` on exit.
async fn serve_daemon(config: Config, idle_minutes: u64) -> Result<(), WinwrightError> {
    let _serve_lock = winwright_win32::shared::ServeLock::try_acquire().ok_or_else(|| {
        WinwrightError::ActionBlocked {
            reason: "another `winwright serve` daemon is already running in this session".into(),
        }
    })?;
    let path =
        daemon::info_path().ok_or_else(|| WinwrightError::invalid("LOCALAPPDATA is not set"))?;
    let token = winwright_win32::random_token_hex(32)?;
    let (listener, info, _info_guard) = daemon::bind_listener(&path, token.clone())?;
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let _ctrl_guard = winwright_win32::shared::ConsoleCtrlGuard::register(path, move || {
        let _ = shutdown_tx.send(true);
    })?;

    let overlays = config.overlay.enabled;
    let uia = winwright_uia::UiaBackend::start()?;
    let mut engine = with_safety(
        Engine::new(
            config,
            Arc::new(winwright_win32::Win32Windows),
            Arc::new(uia),
        )
        .with_input(Arc::new(winwright_input::SendInputBackend::new()))
        .with_capture(Arc::new(winwright_capture::WgcCapture::lazy()))
        .with_processes(Arc::new(winwright_shell::SystemProcesses::new()))
        .with_files(Arc::new(winwright_files::LocalFiles::new())),
    );
    if overlays {
        engine = engine.with_overlay(Arc::new(winwright_overlay::NativeOverlay::start()?));
    }
    let engine = Arc::new(engine);
    let stop = winwright_win32::shared::StopSignal::open()?;
    let idle =
        (idle_minutes > 0).then(|| std::time::Duration::from_secs(idle_minutes.saturating_mul(60)));
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    daemon::spawn_accept_loop(listener, token, tx);
    eprintln!(
        "winwright serve listening on 127.0.0.1:{} (pid {}, idle {}m)",
        info.port, info.pid, idle_minutes
    );
    let engine_sessions = Arc::clone(&engine);
    let engine_cleanup = Arc::clone(&engine);
    daemon::serve_loop(
        rx,
        idle,
        shutdown_rx,
        move || {
            engine_sessions
                .session_list()
                .is_ok_and(|list| list.iter().any(|s| s.running))
        },
        move |req| {
            let engine = Arc::clone(&engine);
            let stopped = stop.is_stopped();
            async move {
                if stopped {
                    engine.emergency_stop();
                }
                let parsed = match Cli::try_parse_from(&req.args) {
                    Ok(c) => c,
                    Err(e) => {
                        return daemon::DaemonResponse {
                            stdout: String::new(),
                            stderr: format!("{e}"),
                            exit_code: 2,
                        };
                    }
                };
                let Some(cmd) = parsed.command else {
                    return daemon::DaemonResponse {
                        stdout: String::new(),
                        stderr: "error [INVALID_REQUEST]: missing command\n".into(),
                        exit_code: 1,
                    };
                };
                if !daemon::is_forwardable(&cmd) {
                    return daemon::DaemonResponse {
                        stdout: String::new(),
                        stderr:
                            "error [ACTION_BLOCKED]: command cannot be run via winwright serve\n"
                                .into(),
                        exit_code: 1,
                    };
                }
                let Some(session_id) = SessionId::parse(&req.session) else {
                    let (stdout, stderr) = format_error(
                        &WinwrightError::invalid(format!("invalid session name {:?}", req.session)),
                        req.json,
                    );
                    return daemon::DaemonResponse {
                        stdout,
                        stderr,
                        exit_code: 1,
                    };
                };
                match execute_command(&engine, &session_id, cmd, req.json, req.cwd.as_deref()).await
                {
                    Ok(out) => daemon::DaemonResponse {
                        stdout: out.stdout,
                        stderr: out.stderr,
                        exit_code: 0,
                    },
                    Err(err) => {
                        let (stdout, stderr) = format_error(&err, req.json);
                        daemon::DaemonResponse {
                            stdout,
                            stderr,
                            exit_code: 1,
                        }
                    }
                }
            }
        },
    )
    .await;
    // `_info_guard` removes `daemon.json` when dropped; stop any lingering process sessions too.
    engine_cleanup.stop_all_sessions();
    Ok(())
}

async fn act(
    engine: &Engine,
    session_id: &SessionId,
    action: DesktopAction,
    json: bool,
    out: &mut CmdOutput,
) -> Result<(), WinwrightError> {
    let session = engine.session(session_id, "cli")?;
    let result = engine.execute(&session, action).await?;
    if json {
        out.push_json(&result);
    } else {
        write_action(out, &result);
    }
    Ok(())
}

async fn execute_command(
    engine: &Engine,
    session_id: &SessionId,
    command: Command,
    json: bool,
    cwd: Option<&Path>,
) -> Result<CmdOutput, WinwrightError> {
    let mut out = CmdOutput::new();
    let max_nodes = engine.config().automation.max_snapshot_nodes;
    let overlays = engine.config().overlay.enabled;
    match command {
        Command::Version
        | Command::Config
        | Command::Mcp(_)
        | Command::Serve(_)
        | Command::Audit(_)
        | Command::Doctor
        | Command::Setup(_)
        | Command::Inspector => unreachable!("handled outside execute_command"),
        Command::Windows => {
            let windows = engine.list_windows()?;
            if json {
                out.push_json(&windows);
            } else {
                write_windows(&mut out, &windows);
            }
        }
        Command::Snapshot(a) => {
            let request = SnapshotRequest {
                target: a.scope.target(),
                interactive_only: !a.all,
                include_text: !a.no_text,
                include_bounds: a.bounds,
                include_patterns: a.patterns,
                max_depth: a.max_depth,
                max_nodes: a.max_nodes.unwrap_or(max_nodes),
                include_offscreen: a.offscreen,
                max_list_items: a.max_list_items,
                raw_debug: a.raw,
                structured: a.structured,
                diff: a.diff,
            };
            let session = engine.session(session_id, "cli")?;
            let snapshot = engine.snapshot(&session, request).await?;
            if json {
                out.push_json(&snapshot);
            } else {
                out.stdout.push_str(&snapshot.tree);
                if let Some(diff) = &snapshot.diff {
                    out.stdout.push_str(diff);
                }
                for w in &snapshot.warnings {
                    let _ = writeln!(out.stderr, "warning: {w}");
                }
            }
        }
        Command::Inspect(a) => {
            let request = match (a.focused, a.at) {
                (true, _) => InspectRequest::Focused,
                (_, Some(p)) => InspectRequest::Point(p),
                _ => InspectRequest::UnderCursor,
            };
            let session = engine.session(session_id, "cli")?;
            let details = engine.inspect(&session, request).await?;
            if json {
                out.push_json(&details);
            } else {
                write_details(&mut out, &details);
            }
        }
        Command::Find(a) => {
            let session = engine.session(session_id, "cli")?;
            let found = engine.find(&session, a.request()).await?;
            if json {
                out.push_json(&found);
            } else {
                write_found(&mut out, &found);
            }
        }
        Command::Click(a) => {
            let button = if a.right {
                MouseButton::Right
            } else if a.middle {
                MouseButton::Middle
            } else {
                MouseButton::Left
            };
            let action = DesktopAction::Click {
                target: a.target.target()?,
                button,
                click_count: if a.double { 2 } else { 1 },
                force_physical: a.physical,
            };
            act(engine, session_id, action, json, &mut out).await?;
        }
        Command::Fill(a) => {
            let action = DesktopAction::Fill {
                target: a.target.target()?,
                text: a.value,
                clear: !a.append,
            };
            act(engine, session_id, action, json, &mut out).await?;
        }
        Command::Type(a) => {
            let action = DesktopAction::TypeText {
                target: a.target.optional_target()?,
                text: a.value,
            };
            act(engine, session_id, action, json, &mut out).await?;
        }
        Command::Focus(t) => {
            act(
                engine,
                session_id,
                DesktopAction::Focus {
                    target: t.target()?,
                },
                json,
                &mut out,
            )
            .await?
        }
        Command::Check(t) => {
            act(
                engine,
                session_id,
                DesktopAction::Check {
                    target: t.target()?,
                },
                json,
                &mut out,
            )
            .await?
        }
        Command::Uncheck(t) => {
            act(
                engine,
                session_id,
                DesktopAction::Uncheck {
                    target: t.target()?,
                },
                json,
                &mut out,
            )
            .await?
        }
        Command::Toggle(t) => {
            act(
                engine,
                session_id,
                DesktopAction::Toggle {
                    target: t.target()?,
                },
                json,
                &mut out,
            )
            .await?
        }
        Command::Expand(t) => {
            act(
                engine,
                session_id,
                DesktopAction::Expand {
                    target: t.target()?,
                },
                json,
                &mut out,
            )
            .await?
        }
        Command::Collapse(t) => {
            act(
                engine,
                session_id,
                DesktopAction::Collapse {
                    target: t.target()?,
                },
                json,
                &mut out,
            )
            .await?
        }
        Command::Select(a) => {
            let action = DesktopAction::Select {
                target: a.target.target()?,
                option: a.option,
            };
            act(engine, session_id, action, json, &mut out).await?;
        }
        Command::Scroll(a) => {
            let action = DesktopAction::Scroll {
                target: a.target.target()?,
                direction: a.direction.into(),
                amount: a.amount,
            };
            act(engine, session_id, action, json, &mut out).await?;
        }
        Command::Press(a) => {
            let action = DesktopAction::Press {
                target: a.target.optional_target()?,
                keys: parse_chord(&a.keys).map_err(WinwrightError::invalid)?,
            };
            act(engine, session_id, action, json, &mut out).await?;
        }
        Command::Read(a) => {
            let action = DesktopAction::ReadText {
                target: a.target.target()?,
                max_chars: a.max_chars,
            };
            act(engine, session_id, action, json, &mut out).await?;
        }
        Command::Hover(a) => {
            act(engine, session_id, a.action()?, json, &mut out).await?;
        }
        Command::Drag(a) => {
            act(engine, session_id, a.action()?, json, &mut out).await?;
        }
        Command::Mouse(a) => {
            act(engine, session_id, a.action()?, json, &mut out).await?;
        }
        Command::Window(a) => {
            let session = engine.session(session_id, "cli")?;
            let result = engine.window_action(&session, a.action()?).await?;
            if json {
                out.push_json(&result);
            } else {
                write_action(&mut out, &result);
            }
        }
        Command::Wait(a) => {
            let session = engine.session(session_id, "cli")?;
            let result = engine.wait_for(&session, a.request()?).await?;
            if json {
                out.push_json(&result);
            } else {
                let what = result
                    .element
                    .as_ref()
                    .map(|e| format!(" {:?} {:?} [{}]", e.role, e.name, e.reference))
                    .or_else(|| {
                        result
                            .window
                            .as_ref()
                            .map(|w| format!(" window {:?}", w.title))
                    })
                    .unwrap_or_default();
                let _ = writeln!(
                    out.stdout,
                    "ok {:?}{what} after {} ms ({} checks, {} events)",
                    result.state, result.elapsed_ms, result.checks, result.events
                );
            }
        }
        Command::Screenshot(a) => {
            let session = engine.session(session_id, "cli")?;
            let image = engine.screenshot(&session, a.request()?).await?;
            let out_path = if a.out.is_relative()
                && let Some(dir) = cwd
            {
                dir.join(&a.out)
            } else {
                a.out.clone()
            };
            std::fs::write(&out_path, &image.bytes).map_err(|e| {
                WinwrightError::invalid(format!("cannot write {}: {e}", out_path.display()))
            })?;
            let info = serde_json::json!({
                "path": out_path.display().to_string(),
                "width": image.width,
                "height": image.height,
                "origin": [image.origin.x, image.origin.y],
                "dpi": image.dpi,
                "bytes": image.bytes.len(),
            });
            if json {
                out.push_json(&info);
            } else {
                let _ = writeln!(
                    out.stdout,
                    "saved {} ({}x{} at {},{}; {} dpi)",
                    out_path.display(),
                    image.width,
                    image.height,
                    image.origin.x,
                    image.origin.y,
                    image.dpi
                );
            }
        }
        Command::Ocr(a) => {
            let session = engine.session(session_id, "cli")?;
            let text = engine.screen_text(&session, a.target()?).await?;
            write_ocr(&mut out, &text, a.find.as_deref(), json);
        }
        Command::Highlight(a) => {
            use winwright_contracts::overlay::{HighlightRequest, OverlayStyle};
            if !overlays {
                return Err(overlays_disabled());
            }
            let session = engine.session(session_id, "cli")?;
            let result = engine
                .highlight(
                    &session,
                    HighlightRequest {
                        target: a.target.target()?,
                        style: match a.style {
                            args::OverlayStyleArg::Highlight => OverlayStyle::Highlight,
                            args::OverlayStyleArg::Arrow => OverlayStyle::Arrow,
                            args::OverlayStyleArg::ClickMarker => OverlayStyle::ClickMarker,
                        },
                        label: a.caption,
                        step: None,
                        color: None,
                        duration_ms: Some(a.duration_ms.max(1)),
                    },
                )
                .await?;
            if json {
                out.push_json(&result);
            } else {
                let _ = writeln!(
                    out.stdout,
                    "highlighting {} [{}]",
                    result.target, result.reference
                );
            }
            // Overlays live on this process's UI thread: stay alive while one is shown.
            tokio::time::sleep(std::time::Duration::from_millis(a.duration_ms)).await;
            engine.clear_overlays(None)?;
        }
        Command::Launch(a) => {
            let session = engine.session(session_id, "cli")?;
            let result = engine
                .launch_app(
                    &session,
                    winwright_contracts::system::LaunchRequest {
                        app: a.app,
                        args: a.args,
                        working_dir: None,
                    },
                )
                .await?;
            if json {
                out.push_json(&result);
            } else {
                match result.process_id {
                    Some(pid) => {
                        let _ = writeln!(out.stdout, "launched ({}) pid {pid}", result.method);
                    }
                    None => {
                        let _ = writeln!(out.stdout, "launched ({})", result.method);
                    }
                }
            }
        }
        Command::Processes => {
            let list = engine.process_list()?;
            if json {
                out.push_json(&list);
            } else {
                for p in &list {
                    let _ = writeln!(
                        out.stdout,
                        "{:>6} {:<8} {}",
                        p.process_id,
                        p.integrity.as_deref().unwrap_or("-"),
                        p.name
                    );
                }
            }
        }
    }
    Ok(out)
}

async fn run(cli: Cli, raw_args: Vec<String>) -> Result<ExitCode, WinwrightError> {
    let config = winwright_core::config::load_config(cli.config.as_deref())?;
    winwright_overlay::theme::set_choice(config.overlay.theme);
    tray_menu::remember_config_path(cli.config.clone());
    let json = cli.json;
    let session_name = cli.session.clone();
    let custom_config = cli.config.is_some();
    let Some(command) = cli.command else {
        unreachable!("main answers a missing command itself")
    };
    let command = match command {
        Command::Version => {
            let info = serde_json::json!({
                "name": "winwright",
                "version": env!("CARGO_PKG_VERSION"),
                "target": format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
            });
            if json {
                println!("{info}");
            } else {
                println!("winwright {}", env!("CARGO_PKG_VERSION"));
            }
            return Ok(ExitCode::SUCCESS);
        }
        Command::Config => {
            println!(
                "{}",
                serde_json::to_string_pretty(&config).expect("DTOs serialize")
            );
            return Ok(ExitCode::SUCCESS);
        }
        Command::Doctor => {
            let report = doctor::run(config).await;
            if json {
                println!("{}", report.render_json());
            } else {
                print!("{}", report.render_table());
            }
            return Ok(report.exit_code());
        }
        Command::Setup(s) => {
            return setup::run(s.dry_run, s.remove).map(|()| ExitCode::SUCCESS);
        }
        Command::Mcp(m) => {
            check_mcp_enabled(&config)?;
            return serve_mcp(config, m.taint_file)
                .await
                .map(|()| ExitCode::SUCCESS);
        }
        Command::Serve(s) => {
            return serve_daemon(config, s.idle_minutes)
                .await
                .map(|()| ExitCode::SUCCESS);
        }
        Command::Audit(a) => {
            let Some(path) = winwright_core::audit::AuditLog::default_path() else {
                return Err(WinwrightError::invalid("LOCALAPPDATA is not set"));
            };
            if a.clear {
                winwright_core::audit::AuditLog::clear(&path)
                    .map_err(|e| WinwrightError::invalid(format!("cannot clear audit log: {e}")))?;
                println!("cleared {}", path.display());
            } else {
                let lines = winwright_core::audit::AuditLog::tail(&path, a.last)
                    .map_err(|e| WinwrightError::invalid(format!("cannot read audit log: {e}")))?;
                if lines.is_empty() {
                    eprintln!("no audit events ({})", path.display());
                }
                for line in lines {
                    println!("{line}");
                }
            }
            return Ok(ExitCode::SUCCESS);
        }
        other => other,
    };

    // Auto-connect to a running per-user daemon unless custom --config was passed or the command
    // is interactive/long-lived.
    if !custom_config
        && daemon::is_forwardable(&command)
        && let Some(path) = daemon::info_path()
        && let Some(resp) = daemon::try_forward(&path, &session_name, json, &raw_args)
    {
        print!("{}", resp.stdout);
        eprint!("{}", resp.stderr);
        return Ok(if resp.exit_code == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(resp.exit_code.clamp(1, 255) as u8)
        });
    }

    let session_id = SessionId::parse(&session_name)
        .ok_or_else(|| WinwrightError::invalid(format!("invalid session name {session_name:?}")))?;
    let extras = Extras::for_command(&command, &config);
    let engine = build_engine(config, extras)?;
    let out = execute_command(&engine, &session_id, command, json, None).await?;
    print!("{}", out.stdout);
    eprint!("{}", out.stderr);
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    init_logging();
    // Must precede any HWND creation so every coordinate is physical pixels.
    winwright_win32::enable_per_monitor_dpi_awareness();
    let raw_args: Vec<String> = std::env::args().collect();
    let cli = Cli::parse_from(&raw_args);
    let json = cli.json_errors();
    match cli.command {
        // The Inspector drives its own window loop and runtime on this thread.
        Some(Command::Inspector) => return report(run_inspector(cli.config.as_deref()), json),
        None => {
            print_overview();
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("tokio runtime");
    match runtime.block_on(run(cli, raw_args)) {
        Ok(code) => code,
        Err(err) => report(Err(err), json),
    }
}

/// `winwright` alone: what it is and where it runs, then the commands.
fn print_overview() {
    println!(
        "Winwright lets your AI apps (Claude Code, Codex, opencode, Antigravity, ...) use this \
         PC's desktop, asking you before anything risky. The apps start it themselves as \
         `winwright mcp`: just ask them.\n\
         Task reports: %USERPROFILE%\\.winwright\\reports. Ctrl+Alt+Esc stops it at any time.\n"
    );
    let _ = <Cli as clap::CommandFactory>::command().print_help();
}

fn run_inspector(config: Option<&std::path::Path>) -> Result<(), WinwrightError> {
    let config = winwright_core::config::load_config(config)?;
    winwright_overlay::theme::set_choice(config.overlay.theme);
    let engine = Engine::new(
        config,
        Arc::new(winwright_win32::Win32Windows),
        Arc::new(winwright_uia::UiaBackend::start()?),
    )
    .with_overlay(Arc::new(winwright_overlay::NativeOverlay::start()?));
    winwright_inspector::run(engine)
}

fn report(result: Result<(), WinwrightError>, json: bool) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&err.payload()).expect("payload serializes")
                );
            } else {
                eprintln!("error [{}]: {err}", err.code().as_str());
                if let Some(hint) = err.hint() {
                    eprintln!("hint: {hint}");
                }
                for m in err.payload().matches {
                    eprintln!("  candidate: {m}");
                }
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(args: &[&str]) -> Command {
        Cli::try_parse_from(args)
            .unwrap()
            .command
            .expect("a command")
    }

    #[test]
    fn mcp_respects_server_mcp_stdio() {
        let mut config = Config::default();
        assert!(check_mcp_enabled(&config).is_ok());
        config.server.mcp_stdio = false;
        let err = check_mcp_enabled(&config).unwrap_err();
        assert_eq!(err.code().as_str(), "ACTION_BLOCKED");
        assert!(err.to_string().contains("mcpStdio"), "{err}");
    }

    #[test]
    fn overlays_follow_overlay_enabled() {
        let highlight = command(&["winwright", "highlight", "--name", "Save"]);
        let mut config = Config::default();
        assert!(Extras::for_command(&highlight, &config).overlay);
        config.overlay.enabled = false;
        assert!(!Extras::for_command(&highlight, &config).overlay);
        let shot = command(&["winwright", "screenshot"]);
        assert!(Extras::for_command(&shot, &config).capture);
    }

    #[test]
    fn idle_timeout_saturates_instead_of_overflowing() {
        assert_eq!(parse_idle_timeout(Some("0")), None);
        assert_eq!(
            parse_idle_timeout(Some("5")),
            Some(std::time::Duration::from_secs(300))
        );
        assert_eq!(
            parse_idle_timeout(Some("18446744073709551615")),
            Some(std::time::Duration::from_secs(u64::MAX))
        );
    }
}
