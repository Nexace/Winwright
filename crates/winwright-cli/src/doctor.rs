//! `winwright doctor`: structured diagnostics for this PC. Checks OS version & DPI awareness,
//! UI Automation initialization & desktop root element, Windows Graphics Capture support,
//! installed Windows OCR language packs, `winwright serve` daemon state, detected MCP client
//! configs, monitor geometry/scaling, overlay + screenshot round-trip per monitor, and the click
//! watcher. Human-readable aligned table by default; `--json` prints structured JSON.
//! Exits non-zero only when at least one check reports `fail` (`warn` exits 0).

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use winwright_contracts::backend::{
    OperationContext, TreeRoot, UiAutomationBackend, UiTreeRequest,
};
use winwright_contracts::capture::{
    CaptureRequest, CaptureService, CaptureTarget, ImageFormat, MonitorInfo,
};
use winwright_contracts::config::Config;
use winwright_contracts::geometry::PhysicalRect;
use winwright_contracts::ids::SessionId;
use winwright_contracts::overlay::{OverlayRequest, OverlayService, OverlayStyle};
use winwright_contracts::snapshot::SnapshotRequest;
use winwright_core::Engine;

use crate::{daemon, setup};

const BOX: (i32, i32) = (200, 100);
/// Long enough for an overlay to be composed onto the screen.
const SETTLE: Duration = Duration::from_millis(300);
const ATTEMPTS: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

impl CheckStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CheckResult {
    pub id: String,
    pub status: CheckStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl CheckResult {
    fn ok(id: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            status: CheckStatus::Ok,
            detail: detail.into(),
            hint: None,
        }
    }

    fn warn(id: impl Into<String>, detail: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            status: CheckStatus::Warn,
            detail: detail.into(),
            hint: Some(hint.into()),
        }
    }

    fn fail(id: impl Into<String>, detail: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            status: CheckStatus::Fail,
            detail: detail.into(),
            hint: Some(hint.into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<CheckResult>,
}

impl DoctorReport {
    /// Aggregates `checks`: `ok` is true iff no check failed (warnings do not fail the report).
    pub fn from_checks(checks: Vec<CheckResult>) -> Self {
        let ok = !checks.iter().any(|c| c.status == CheckStatus::Fail);
        Self { ok, checks }
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let mut ok = 0;
        let mut warn = 0;
        let mut fail = 0;
        for c in &self.checks {
            match c.status {
                CheckStatus::Ok => ok += 1,
                CheckStatus::Warn => warn += 1,
                CheckStatus::Fail => fail += 1,
            }
        }
        (ok, warn, fail)
    }

    /// Non-zero exit code ONLY when at least one check is `fail`.
    pub fn exit_code(&self) -> ExitCode {
        if self.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }

    pub fn render_table(&self) -> String {
        let id_width = self
            .checks
            .iter()
            .map(|c| c.id.len())
            .max()
            .unwrap_or(10)
            .max(5);
        let mut out = String::new();
        for c in &self.checks {
            let _ = writeln!(
                out,
                "{:<4}  {:<id_width$}  {}",
                c.status.label(),
                c.id,
                c.detail
            );
            if let Some(hint) = &c.hint {
                let _ = writeln!(out, "{:<4}  {:<id_width$}  hint: {hint}", "", "");
            }
        }
        let (ok, warn, fail) = self.counts();
        let _ = writeln!(
            out,
            "\n{} ({ok} ok, {warn} warn, {fail} fail)",
            if self.ok { "Ready." } else { "Not ready." }
        );
        out
    }

    pub fn render_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("DoctorReport serializes")
    }
}

/// Evaluates Windows OS version/build and thread DPI awareness mode.
fn check_os(version: Option<(u32, u32, u32)>, dpi: &str) -> CheckResult {
    let ver_text = match version {
        Some((major, minor, build)) => format!(
            "{} {major}.{minor} (build {build})",
            winwright_win32::os_name(major, build)
        ),
        None => "Windows version unavailable".to_owned(),
    };
    let detail = format!("{ver_text}, DPI awareness: {dpi}");
    if matches!(version, Some((major, _, _)) if major < 10) {
        return CheckResult::fail("os", detail, "Winwright requires Windows 10 or Windows 11");
    }
    if version.is_none() {
        return CheckResult::warn("os", detail, "could not read OS version via RtlGetVersion");
    }
    if dpi != "per-monitor-v2" {
        return CheckResult::warn(
            "os",
            detail,
            "expected per-monitor-v2 DPI awareness; check compatibility overrides on winwright.exe",
        );
    }
    CheckResult::ok("os", detail)
}

/// Evaluates Windows Graphics Capture support.
fn check_wgc(supported: bool) -> CheckResult {
    if supported {
        CheckResult::ok("wgc", "Windows.Graphics.Capture supported")
    } else {
        CheckResult::fail(
            "wgc",
            "Windows.Graphics.Capture is not supported on this system",
            "requires Windows 10 1903+ with a supported display driver",
        )
    }
}

/// Evaluates installed Windows OCR language packs.
fn check_ocr(languages: &[String]) -> CheckResult {
    if languages.is_empty() {
        CheckResult::warn(
            "ocr",
            "no Windows OCR language packs installed",
            "install a language pack in Settings > Time & language > Language",
        )
    } else {
        CheckResult::ok("ocr", format!("languages: {}", languages.join(", ")))
    }
}

/// Classifies `winwright serve` daemon state from `daemon.json` and a PID liveness probe.
fn check_daemon(path: Option<&Path>, is_alive: impl FnOnce(u32) -> bool) -> CheckResult {
    let Some(path) = path else {
        return CheckResult::warn(
            "daemon",
            "LOCALAPPDATA is not set; cannot check daemon.json",
            "set LOCALAPPDATA to enable `winwright serve`",
        );
    };
    if !path.exists() {
        return CheckResult::ok("daemon", "stopped");
    }
    let Some(info) = daemon::read_info(path) else {
        return CheckResult::warn(
            "daemon",
            format!("unreadable daemon metadata at {}", path.display()),
            format!("remove {} and restart `winwright serve`", path.display()),
        );
    };
    if is_alive(info.pid) {
        CheckResult::ok(
            "daemon",
            format!("running (pid {}, port {})", info.pid, info.port),
        )
    } else {
        CheckResult::warn(
            "daemon",
            format!("stale daemon.json (pid {} is not running)", info.pid),
            format!(
                "delete {} or run a CLI command / `winwright serve` to replace it",
                path.display()
            ),
        )
    }
}

fn slug(name: &str) -> String {
    name.to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_owned()
}

/// Evaluates detected MCP client configs using `setup::apps()` discovery rules.
fn check_mcp_clients(apps: &[setup::App], claude_code: Option<bool>) -> Vec<CheckResult> {
    let mut results = Vec::new();
    for app in apps {
        let Some(dir) = app.config.parent() else {
            continue;
        };
        if !dir.exists() {
            continue;
        }
        let id = format!("mcp:{}", slug(app.name));
        let path = app.config.display();
        let text = match std::fs::read_to_string(&app.config) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                results.push(CheckResult::warn(
                    id,
                    format!("{}: config missing ({path})", app.name),
                    "run `winwright setup`",
                ));
                continue;
            }
            Err(e) => {
                results.push(CheckResult::warn(
                    id,
                    format!("{}: cannot read {path} ({e})", app.name),
                    "check file permissions or run `winwright setup`",
                ));
                continue;
            }
        };
        match setup::configured_in(&text, &app.format) {
            Ok(true) => results.push(CheckResult::ok(
                id,
                format!("{}: winwright configured ({path})", app.name),
            )),
            Ok(false) => results.push(CheckResult::warn(
                id,
                format!("{}: winwright not configured ({path})", app.name),
                "run `winwright setup`",
            )),
            Err(why) => results.push(CheckResult::warn(
                id,
                format!("{}: cannot parse {path} ({why})", app.name),
                "fix config syntax or add winwright manually (run `winwright setup`)",
            )),
        }
    }
    match claude_code {
        Some(true) => results.push(CheckResult::ok(
            "mcp:claude-code",
            "Claude Code: winwright configured",
        )),
        Some(false) => results.push(CheckResult::warn(
            "mcp:claude-code",
            "Claude Code: winwright not configured",
            "run `winwright setup`",
        )),
        None => {}
    }
    if results.is_empty() {
        results.push(CheckResult::ok(
            "mcp:clients",
            "no supported AI client configs detected",
        ));
    }
    results
}

/// The highlight's border at `dpi`, as the overlay draws it (3 px at 100 %).
fn border(dpi: u32) -> i32 {
    ((3 * dpi as i32 + 48) / 96).max(1)
}

/// Where a highlight of `target` must land on `monitor`: the target plus its border.
fn expected(target: PhysicalRect, monitor: &MonitorInfo) -> PhysicalRect {
    let b = border(monitor.dpi);
    let r = PhysicalRect::new(
        target.left - b,
        target.top - b,
        target.right + b,
        target.bottom + b,
    );
    PhysicalRect::new(
        r.left.max(monitor.bounds.left),
        r.top.max(monitor.bounds.top),
        r.right.min(monitor.bounds.right),
        r.bottom.min(monitor.bounds.bottom),
    )
}

fn centered_box(work: PhysicalRect) -> PhysicalRect {
    let c = work.center();
    PhysicalRect::new(
        c.x - BOX.0 / 2,
        c.y - BOX.1 / 2,
        c.x + BOX.0 / 2,
        c.y + BOX.1 / 2,
    )
}

async fn shot(
    capture: &dyn CaptureService,
    rect: PhysicalRect,
    ctx: &OperationContext,
) -> Result<Vec<u8>, String> {
    let request = CaptureRequest {
        fit: None,
        marks: Vec::new(),
        target: CaptureTarget::Region(rect),
        format: ImageFormat::Png,
        quality: 100,
    };
    capture
        .capture(request, ctx)
        .await
        .map(|image| image.bytes)
        .map_err(|e| e.to_string())
}

async fn check_monitor(
    m: &MonitorInfo,
    overlay: &winwright_overlay::NativeOverlay,
    capture: &dyn CaptureService,
    ctx: &OperationContext,
    checks: &mut Vec<CheckResult>,
) {
    let b = m.bounds;
    checks.push(CheckResult::ok(
        format!("monitor:{}", m.index),
        format!(
            "{}{}: {}x{} at {},{}, {} % scaling ({} dpi), work area {}x{}",
            m.name,
            if m.primary { " (main)" } else { "" },
            b.width(),
            b.height(),
            b.left,
            b.top,
            m.scale_percent,
            m.dpi,
            m.work_area.width(),
            m.work_area.height(),
        ),
    ));
    let target = centered_box(m.work_area);
    let want = expected(target, m);
    let mut placed = false;
    // Something else may be moving under the box (a video, streaming text): try a few times.
    for attempt in 1..=ATTEMPTS {
        let before = shot(capture, want, ctx).await;
        let id = match overlay.show(OverlayRequest {
            rect: target,
            style: OverlayStyle::Highlight,
            label: None,
            step: None,
            steps: None,
            color: 0x00FF_00FF,
            duration_ms: Some(5_000),
        }) {
            Ok(id) => id,
            Err(e) => {
                checks.push(CheckResult::fail(
                    format!("monitor:{}:overlay", m.index),
                    e.to_string(),
                    "check display session and overlay permissions",
                ));
                return;
            }
        };
        if !placed {
            placed = true;
            let overlay_id = format!("monitor:{}:overlay", m.index);
            match overlay.window_rect(id) {
                Ok(Some(got)) if got == want => checks.push(CheckResult::ok(
                    overlay_id,
                    format!("drawn exactly in place with a {} px border", border(m.dpi)),
                )),
                Ok(Some(got)) => checks.push(CheckResult::fail(
                    overlay_id,
                    format!("drawn at {got:?}, expected {want:?}"),
                    "check DPI scaling and monitor layout",
                )),
                Ok(None) => checks.push(CheckResult::fail(
                    overlay_id,
                    "nothing was drawn",
                    "check overlay thread status",
                )),
                Err(e) => checks.push(CheckResult::fail(
                    overlay_id,
                    e.to_string(),
                    "check display session and overlay permissions",
                )),
            }
        }
        tokio::time::sleep(SETTLE).await;
        let with_box = shot(capture, want, ctx).await;
        let _ = overlay.clear(Some(id));
        tokio::time::sleep(SETTLE).await;
        let after = shot(capture, want, ctx).await;
        let shot_id = format!("monitor:{}:screenshot", m.index);
        match (before, with_box, after) {
            (Ok(before), Ok(with_box), Ok(after)) => {
                if before != after {
                    if attempt < ATTEMPTS {
                        continue;
                    }
                    checks.push(CheckResult::warn(
                        shot_id,
                        "screen kept changing at the center of this monitor",
                        "move busy windows aside and re-run `winwright doctor`",
                    ));
                    return;
                }
                if with_box == before {
                    checks.push(CheckResult::fail(
                        shot_id,
                        "screenshot of that spot does not show the box",
                        "check Windows Graphics Capture compatibility and display driver",
                    ));
                } else {
                    checks.push(CheckResult::ok(
                        shot_id,
                        "screenshot of that spot shows the box",
                    ));
                }
                return;
            }
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                checks.push(CheckResult::fail(
                    shot_id,
                    e,
                    "check Windows Graphics Capture availability",
                ));
                return;
            }
        }
    }
}

/// Runs all diagnostic checks and returns a structured report. Does not short-circuit on the
/// first failure so callers always see the full picture.
pub async fn run(config: Config) -> DoctorReport {
    let mut checks = Vec::new();

    // 1. OS version & DPI awareness.
    checks.push(check_os(
        winwright_win32::os_version(),
        winwright_win32::current_dpi_awareness(),
    ));

    // 2. WGC support & OCR language packs.
    checks.push(check_wgc(winwright_capture::wgc_supported()));
    checks.push(check_ocr(&winwright_capture::ocr_languages()));

    // 3. `winwright serve` daemon status.
    let daemon_path = daemon::info_path();
    checks.push(check_daemon(
        daemon_path.as_deref(),
        winwright_win32::is_process_alive,
    ));

    // 4. Detected MCP client configs (reuses setup::apps()).
    let apps = setup::apps();
    checks.extend(check_mcp_clients(&apps, setup::claude_code_status()));

    // 5. UI Automation initialization + desktop root element + foreground snapshot.
    let uia_state = match winwright_uia::UiaBackend::start() {
        Ok(uia) => {
            let uia: Arc<dyn UiAutomationBackend> = Arc::new(uia);
            let engine = Engine::new(
                config,
                Arc::new(winwright_win32::Win32Windows),
                Arc::clone(&uia),
            );
            let session = engine
                .session(&SessionId::parse("doctor").expect("valid id"), "doctor")
                .ok();
            let ctx = session
                .as_ref()
                .and_then(|s| s.operation(Duration::from_secs(60)).ok());
            match (&session, &ctx) {
                (Some(session), Some(ctx)) => {
                    let root_req = UiTreeRequest {
                        root: TreeRoot::Desktop,
                        max_depth: 0,
                        max_nodes: 1,
                        max_children: 0,
                        include_offscreen: false,
                    };
                    match uia.capture_tree(root_req, ctx).await {
                        Ok(_) => match engine.snapshot(session, SnapshotRequest::default()).await {
                            Ok(snap) => checks.push(CheckResult::ok(
                                "uia",
                                format!(
                                    "desktop root ok; read {} lines of foreground window",
                                    snap.tree.lines().count()
                                ),
                            )),
                            Err(e) => checks.push(CheckResult::warn(
                                "uia",
                                format!("desktop root ok; foreground snapshot skipped: {e}"),
                                "open a normal desktop window and re-run `winwright doctor`",
                            )),
                        },
                        Err(e) => checks.push(CheckResult::fail(
                            "uia",
                            format!("desktop root element check failed: {e}"),
                            "ensure an interactive Windows desktop session is active",
                        )),
                    }
                }
                _ => checks.push(CheckResult::fail(
                    "uia",
                    "failed to create doctor session",
                    "re-run `winwright doctor`",
                )),
            }
            ctx
        }
        Err(e) => {
            checks.push(CheckResult::fail(
                "uia",
                format!("UI Automation failed to initialize: {e}"),
                "ensure an interactive Windows desktop session is active",
            ));
            None
        }
    };

    // 6. Existing monitors / overlay / screenshot / click-watcher checks.
    let capture = winwright_capture::WgcCapture::start();
    let ui = winwright_overlay::NativeUi::start();
    match (capture, ui) {
        (Ok(capture), Ok(ui)) => {
            match capture.monitors() {
                Ok(monitors) => {
                    let scales: BTreeSet<u32> = monitors.iter().map(|m| m.scale_percent).collect();
                    if scales.len() > 1 {
                        checks.push(CheckResult::ok(
                            "monitors",
                            format!(
                                "{} monitor(s) with mixed scaling; each checked separately",
                                monitors.len()
                            ),
                        ));
                    }
                    if let Some(ctx) = &uia_state {
                        for m in &monitors {
                            check_monitor(m, &ui.overlay, &capture, ctx, &mut checks).await;
                        }
                    } else {
                        checks.push(CheckResult::warn(
                            "monitors",
                            format!(
                                "{} monitor(s) detected; overlay round-trip skipped",
                                monitors.len()
                            ),
                            "fix UI Automation check above to run overlay round-trip",
                        ));
                    }
                }
                Err(e) => checks.push(CheckResult::fail(
                    "monitors",
                    format!("failed to enumerate monitors: {e}"),
                    "ensure a display is attached",
                )),
            }
            match ui.overlay.watch_pointer(Box::new(|_| {})) {
                Ok(_) => checks.push(CheckResult::ok(
                    "click_watcher",
                    "can see where you click during a lesson (never your keys)",
                )),
                Err(e) => checks.push(CheckResult::fail(
                    "click_watcher",
                    e.to_string(),
                    "check desktop session and input hook permissions",
                )),
            }
        }
        (Err(e), _) => checks.push(CheckResult::warn(
            "overlay_checks",
            format!("skipped monitor overlay round-trip: capture unavailable ({e})"),
            "ensure Windows Graphics Capture is available",
        )),
        (_, Err(e)) => checks.push(CheckResult::fail(
            "click_watcher",
            format!("native overlay UI failed to start: {e}"),
            "ensure an interactive desktop session is active",
        )),
    }

    DoctorReport::from_checks(checks)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(bounds: PhysicalRect, dpi: u32) -> MonitorInfo {
        MonitorInfo {
            index: 1,
            name: "\\\\.\\DISPLAY2".into(),
            bounds,
            work_area: bounds,
            dpi,
            scale_percent: dpi * 100 / 96,
            primary: false,
        }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("winwright-doctor-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_box_and_its_border_follow_each_monitors_scaling() {
        assert_eq!(
            (border(96), border(120), border(144), border(192)),
            (3, 4, 5, 6)
        );
        // A 150 % monitor left of the main one (negative coordinates).
        let left = monitor(PhysicalRect::new(-2560, 0, 0, 1440), 144);
        let target = centered_box(left.work_area);
        assert_eq!(target, PhysicalRect::new(-1380, 670, -1180, 770));
        assert_eq!(
            expected(target, &left),
            PhysicalRect::new(-1385, 665, -1175, 775)
        );
        // Clipped to its monitor.
        let edge = PhysicalRect::new(-2560, 0, -2400, 50);
        assert_eq!(
            expected(edge, &left),
            PhysicalRect::new(-2560, 0, -2395, 55)
        );
    }

    #[test]
    fn status_aggregation_and_exit_code_fail_only_on_fail() {
        let warn_only = DoctorReport::from_checks(vec![
            CheckResult::ok(
                "os",
                "Windows 10.0 (build 22631), DPI awareness: per-monitor-v2",
            ),
            CheckResult::warn("ocr", "no OCR packs", "install a language pack"),
        ]);
        assert!(warn_only.ok);
        assert_eq!(warn_only.counts(), (1, 1, 0));
        assert_eq!(warn_only.exit_code(), ExitCode::SUCCESS);

        let with_fail = DoctorReport::from_checks(vec![
            CheckResult::ok("os", "ok"),
            CheckResult::warn("ocr", "warn", "hint"),
            CheckResult::fail("wgc", "unsupported", "upgrade"),
        ]);
        assert!(!with_fail.ok);
        assert_eq!(with_fail.counts(), (1, 1, 1));
        assert_eq!(with_fail.exit_code(), ExitCode::FAILURE);
    }

    #[test]
    fn table_and_json_formatting_include_status_detail_and_hint() {
        let report = DoctorReport::from_checks(vec![
            CheckResult::ok(
                "os",
                "Windows 10.0 (build 26100), DPI awareness: per-monitor-v2",
            ),
            CheckResult::warn("ocr", "no OCR packs", "install one"),
        ]);
        let table = report.render_table();
        assert!(table.contains("ok    os"));
        assert!(table.contains("warn  ocr"));
        assert!(table.contains("hint: install one"));
        assert!(table.contains("Ready. (1 ok, 1 warn, 0 fail)"));

        let parsed: serde_json::Value = serde_json::from_str(&report.render_json()).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["checks"][0]["id"], "os");
        assert_eq!(parsed["checks"][0]["status"], "ok");
        assert!(parsed["checks"][0].get("hint").is_none());
        assert_eq!(parsed["checks"][1]["status"], "warn");
        assert_eq!(parsed["checks"][1]["hint"], "install one");
    }

    #[test]
    fn os_wgc_and_ocr_checks_classify_properly() {
        assert_eq!(
            check_os(Some((10, 0, 26100)), "per-monitor-v2").status,
            CheckStatus::Ok
        );
        assert_eq!(
            check_os(Some((10, 0, 26100)), "system").status,
            CheckStatus::Warn
        );
        assert_eq!(
            check_os(Some((6, 3, 9600)), "per-monitor-v2").status,
            CheckStatus::Fail
        );
        assert_eq!(check_wgc(true).status, CheckStatus::Ok);
        assert_eq!(check_wgc(false).status, CheckStatus::Fail);
        assert_eq!(check_ocr(&[]).status, CheckStatus::Warn);
        assert_eq!(check_ocr(&["en-US".into()]).status, CheckStatus::Ok);
    }

    #[test]
    fn daemon_check_classifies_stopped_running_stale_and_corrupt() {
        assert_eq!(check_daemon(None, |_| false).status, CheckStatus::Warn);
        let dir = temp_dir("daemon");
        let path = dir.join("daemon.json");

        let stopped = check_daemon(Some(&path), |_| false);
        assert_eq!(stopped.status, CheckStatus::Ok);
        assert!(stopped.detail.contains("stopped"));

        daemon::write_info_atomic(
            &path,
            &daemon::DaemonInfo {
                port: 5000,
                token: "abc".into(),
                pid: 4242,
            },
        )
        .unwrap();
        let running = check_daemon(Some(&path), |pid| pid == 4242);
        assert_eq!(running.status, CheckStatus::Ok);
        assert!(running.detail.contains("running"));

        let stale = check_daemon(Some(&path), |_| false);
        assert_eq!(stale.status, CheckStatus::Warn);
        assert!(stale.detail.contains("stale"));
        assert!(stale.hint.is_some());

        std::fs::write(&path, "{not json").unwrap();
        let corrupt = check_daemon(Some(&path), |_| true);
        assert_eq!(corrupt.status, CheckStatus::Warn);
        assert!(corrupt.detail.contains("unreadable"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_client_checks_detect_configured_missing_and_unreadable_configs() {
        let dir = temp_dir("mcp");
        let cursor_dir = dir.join("cursor");
        let windsurf_dir = dir.join("windsurf");
        let opencode_dir = dir.join("opencode");
        let codex_dir = dir.join("codex");
        for d in [&cursor_dir, &windsurf_dir, &opencode_dir, &codex_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            cursor_dir.join("mcp.json"),
            r#"{"mcpServers":{"winwright":{"command":"C:\\winwright.exe","args":["mcp"]}}}"#,
        )
        .unwrap();
        std::fs::write(windsurf_dir.join("mcp_config.json"), r#"{"mcpServers":{}}"#).unwrap();
        std::fs::write(
            opencode_dir.join("opencode.json"),
            r#"{ // comment not valid JSON }"#,
        )
        .unwrap();
        std::fs::write(
            codex_dir.join("config.toml"),
            "[mcp_servers.winwright]\ncommand = 'C:\\winwright.exe'\n",
        )
        .unwrap();

        let apps = vec![
            setup::App {
                name: "Cursor",
                config: cursor_dir.join("mcp.json"),
                format: setup::Format::Json(setup::Flavor::McpServers),
            },
            setup::App {
                name: "Windsurf",
                config: windsurf_dir.join("mcp_config.json"),
                format: setup::Format::Json(setup::Flavor::McpServers),
            },
            setup::App {
                name: "opencode",
                config: opencode_dir.join("opencode.json"),
                format: setup::Format::Json(setup::Flavor::Opencode),
            },
            setup::App {
                name: "Codex",
                config: codex_dir.join("config.toml"),
                format: setup::Format::Codex,
            },
            setup::App {
                name: "Absent",
                config: dir.join("absent").join("mcp.json"),
                format: setup::Format::Json(setup::Flavor::McpServers),
            },
        ];

        let results = check_mcp_clients(&apps, Some(false));
        let by_id = |id: &str| results.iter().find(|r| r.id == id).unwrap();
        assert_eq!(by_id("mcp:cursor").status, CheckStatus::Ok);
        assert_eq!(by_id("mcp:windsurf").status, CheckStatus::Warn);
        assert_eq!(
            by_id("mcp:windsurf").hint.as_deref(),
            Some("run `winwright setup`")
        );
        assert_eq!(by_id("mcp:opencode").status, CheckStatus::Warn);
        assert_eq!(by_id("mcp:codex").status, CheckStatus::Ok);
        assert_eq!(by_id("mcp:claude-code").status, CheckStatus::Warn);
        assert!(results.iter().all(|r| r.id != "mcp:absent"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
