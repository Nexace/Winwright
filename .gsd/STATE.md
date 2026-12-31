# Winwright State

## Current state (2026-12-31)

**Latest published release:** v1.1.2 (2026-12-24, `023331e`). Workspace version is `1.1.2`.
The GitHub repo [Nexace/Winwright](https://github.com/Nexace/Winwright) is **public**.
Nothing has shipped on `main` since v1.1.2. No commits landed after 2026-12-26.

Published since the notes below stopped:

- **v1.0.0** (2026-12-23): `winwright serve` CLI daemon, CLI `ocr`/`hover`/`drag`/`mouse`,
  clipboard fill for long text, dialog screenshot fallbacks, Chromium/Electron accessibility
  wake, opt-in mouse-shake stop (`security.mouseJerkStop`), snapshot/diff/capture speedups,
  security hardening. x64 zip only.
- **v1.1.0 / v1.1.1**: tags exist; Release workflows failed, so no installable GitHub Release.
- **v1.1.2** (2026-12-24): first published 1.1.x build. Structured `winwright doctor --json`,
  flag-style `winwright wait`, ARM64 + x64 zips, `scripts/install.ps1`, multi-arch winget
  manifests, gated SignPath signing (`docs/SIGNING.md`). Releases remain unsigned.

Current product facts (checked against code, not invented):

- MCP stdio server exposes **31** tools (`mcp_stdio` keeps the surface at most 31).
- `winwright setup` registers Claude Desktop, Cursor, Windsurf, Antigravity, opencode, and
  Codex; Claude Code is registered with `claude mcp add` when `claude` is on PATH.
- Config keys are camelCase (`security.confirmationMode`, `security.mouseJerkStop`).
- Store/UWP windows report the app process from `Windows.UI.Core.CoreWindow` when present.
- winget package `Nexace.Winwright` is not in `microsoft/winget-pkgs` yet.
- `docs/app-compatibility.md` still holds the 2026-09-30 tree notes; action columns are empty.

History below is unchanged from 2026-10-06.

**Updated:** 2026-10-06
**RELEASED v0.3.6 (2026-10-06, resume here; Phase 27 "better than all of them"):** 27.1 per-app lessons (memory_save app+lesson, returned by app_launch), 27.2 approval dialog beep and a clearer timeout error, 27.3 OCR numbers in marks for windows with fewer than 8 numbered elements (canvas fixture draws a label; live test), 27.4 setup registers Claude Code itself. Unit tests, clippy and live tests (confirm 3/3, canvas 3/3) pass. Next: the user restarts their AI apps and tries a Store install by hand.
**v0.3.5 (2026-10-06, released and installed):** lazy start (ROADMAP 26.16): no tray icon or hotkey until an app's first tool call.
**After v0.3.4 (2026-10-06):** lazy start (ROADMAP 26.16): no tray icon or hotkey until an app's first tool call. The process itself still starts with each AI app (only a lazy proxy or removing the registration would stop that).
**RELEASED v0.3.4 (2026-10-06, resume here):** fixes the approval dialog on a first try (found from the audit log: two Microsoft Store Install clicks timed out). "Allow once" stayed off when Windows reported the dialog active while another window stayed in front; the arm timer now watches every 100 ms and counts the 0.8 s from when the dialog really is in front. Assistants now recall an app's name before working in it and end reports with "Lesson: ..." (instructions step 7). Per-app notes for Claude Code sessions are in memory `app-quirks`. Unit tests, clippy and live_confirm pass (the arming test failed once while the desktop was busy, then passed 4 of 4). Next: the user restarts their AI apps, then tries a Store install by hand (wait for the dialog, click Allow once).
**v0.3.3 (2026-10-06):** glowing teal border (OverlayStyle::Glow, breathing, drawn inside the window), app_launch brings the launched window to the front. v0.3.2 fixed the frame on maximized windows.
**RELEASED v0.3.1 (2026-10-06):** Phase 26 plus the tray tooltip (shared Local\Winwright.Activity slot). v0.3.0 and v0.3.1 published by the Release workflow (winget-manifests.zip attached), CI green, installed in ~\.cargo\bin and running in the user's restarted AI apps. Build cache, scratch files and old exe copies removed (the first build after this takes a few minutes). Live-checked: live_confirm 3/3 (ten-minute button too), live_overlay 7/7 (voice), live_capture 10/10, Settings window, mcp_stdio tool list. Still to see by hand with the user: Allow 10 min in a real chat, guide replay/speech, desktop_record end to end, the working frame, Done notice and tooltip during real actions. User-only: make the repo public (then submit winget), optional code signing.
**Phase 26 (2026-10-06):** everyday experience and visual work, version 0.3.0. Done and committed: Allow 10 min (grants per app, never deletes/programs/commands, stop clears), screenshots fitted to what the model sees + scale on pixel tools, hands-off waiting while the person uses the PC, OCR (desktop_screenshot ocr=true), teal working frame, Done notice, marks=true (set of marks), pixel-verified pointer actions, guide progress/replay/speak and desktop_record (subagent), tray Recent activity/Settings/Check this PC/update check (subagent), winget manifests per release. 26.6 needed no change. Not yet seen live: the Settings window, guide replay and speech, desktop_record end to end, the ten-minute button test (`live_confirm`), Done notice and working frame on screen. Next: those live checks with the user's OK, then install, push, tag v0.3.0, clean up.
**Earlier (2026-10-06):** the theme is teal blue (`BRAND` 0x0891B2; light-mode accent 0x0E7490 so white button text stays readable); overlays use the same color for every style. Screenshots keep up to 4 recent capture items (window or monitor, 60 s idle, reused only at the same bounds, dropped when the window closes): repeat captures of a window ~67 ms -> ~30 ms. An item alone captures nothing (no session or frames), so the never-continuous rule holds. Live test `a_resized_window_is_captured_at_its_new_size`.
**CHECKPOINT 2026-10-06:** after v0.2.0, the review's leftovers were done and committed (39783e4, pushed): tray Resume goes through the hardware-only Allow dialog; Y/N/Alt+letter in a dialog judged by its question; a modal too deep for the in-window search judged by its dialog ancestor's name; exec/session programs start suspended until inside the kill-on-close job. Decided not to do: reusing screenshot capture sessions (would mean continuous screen capture, against the never-continuous rule, and WGC only delivers frames on change); event-driven post-action settle (registering UIA event handlers per action costs more than the 60 ms polls). All checks pass. Next: bump to 0.2.1, install (`cargo install`, rename the running exe first), tag v0.2.1 for a release, then `cargo clean` and clear the scratchpad and old exe copies. The installed build is still 0.2.0.
**Current phase:** v0.2.0 (2026-10-05; ROADMAP Phase 25: launch any app by name, desktop_batch, review fixes). Before that: RELEASED v0.1.1 (2026-10-05, resume here; v0.1.1 = one emergency stop and tray icon shared by every `winwright mcp` process through `Local\Winwright.EmergencyStop` and the `Local\Winwright.Leader` mutex, plus doctor skipping a busy screen). Claude Desktop (Store build) is registered in its package config. Phases 14-18 and 20-24 done. The repo is still private: the user makes it public. New releases: bump `version` in Cargo.toml, then `git tag vX.Y.Z` + push (the Release workflow tests, builds and publishes the zip). Known: println panics when stdout is a closed pipe (e.g. piped into `Select-Object -First`). Tree green, everything committed, installed (`~\.cargo\bin\winwright.exe`, 29 tools) and pushed to origin/main. Phases 14-18 and 20-22 are done; 19 was dropped by the user. The build cache was deleted at the wrap-up: the first build after this takes a few minutes. Winwright is used only inside the user's AI apps (Claude Code, Codex, opencode, Antigravity); apps/jarvis is deleted. MCP idle shutdown stays 10 min (user's call).
**Phase 22 (2026-10-05):** teaching mode. `overlay_highlight` takes pixel spots and defaults to the pointer style (a blue arrowhead with the caption in a dark bubble); `desktop_guide` points at each step and waits for the person's own click inside it (a low-level mouse hook only while waiting, injected input skipped, keys never seen) or for the spot's pixels to change (keyboard steps); a wrong click marks the step "Not there" and it keeps waiting, the third stops the guide; the result lists every click and carries a screenshot.
**Since the 2026-10-04 checkpoint:** typing waits for each keystroke to show (Notepad garbling fixed; text fields too), `desktop_mouse` (move/click/drag/scroll by screen or window pixels), text files in `filesystem_operation` (read/write/edit/grep; Recycle Bin before replace/edit; secrets ask), `process_terminate`, `process_session` (background programs with input/output; every start and input asks; emergency stop ends them), keyboard layout of the target window, Store apps report their own process, in-window dialogs give Yes/OK their context, Win32 list/tab items clicked for real.
**Toolchain:** Rust 1.98.1 MSVC (pinned), windows-rs 0.62.2, tokio 1.53, schemars 1.2, regex 1.13, rmcp 3.5

## Done
- Phase 0: workspace, contracts, typed errors, config, logging, sessions/refs, lease, policy, redaction.
- Phase 1: Win32 windows + DPI, dedicated MTA UIA worker, compact snapshots with stable refs,
  inspect. Verified live on Notepad / Settings / File Explorer.
- Phase 2: locator engine (role/name/text/AutomationId/label/class/framework/ancestor/nth,
  exact/contains/regex, ranking, ambiguity with candidate refs, secret-safe text matching),
  `find`, stale-ref re-resolution by identity.
- Phase 3: pattern-first action engine with verification, activation-risk classifier,
  UIPI refusal, action lease, unknown-outcome timeouts; Win32 window control.
- Phase 4: `wait_for` (real-state polling, UIA events only wake the loop; listeners attached
  only while a wait runs), snapshot diff (`+`/`-`/`~`, focus moves).
- Phase 5: rmcp stdio MCP server, 29 tools (`winwright mcp`). Loopback HTTP dropped.
- Phase 6: engine wired to WGC capture + native overlays (`screenshot`, `highlight`); verified
  live at 125% scaling (highlight lands exactly on the target).
- Phase 8: native Yes/No confirmation dialog (default No, auto-deny on timeout), engine refuses
  its own windows, audit log `%LOCALAPPDATA%\winwright\audit.jsonl` (2 MB cap + 1 backup, no typed
  text), Ctrl+Alt+Esc emergency stop + re-arm.
- Phase 11: tray icon while `winwright mcp` runs (Active/Stopped, Stop, Re-enable, Inspector,
  audit log); `winwright inspector` native window (tree, details, 3 s pick, highlight, copy locator).
- Verification hardening: combo select verified by the combo's value (Enter commit only while the
  list is open, focused, and in front); precise expectations re-checked up to 600 ms for providers
  that update asynchronously; tri-state toggle never double-toggles.
- Security audit H1-L5 (2026-10-03, see checkpoint): hardware-only approval, arming only while
  in front, send shortcuts/Win chords/typed line breaks, launch allowlists, classifier hardening,
  dialog context, own folders protected, risky copies/moves confirmed, prompts show the resolved
  program and all arguments, reads and screenshots audited, 128 KB output cap.
- Taint rule (2026-10-03, 8569de4 Winwright + 24ef6a3 bridge; mechanism in INTEGRATION.md):
  `winwright mcp --taint-file`; once the bridge's PreToolUse hook writes the marker (before any
  web/Notion/sub-agent/third-party MCP tool), every allowed desktop change needs the native
  confirmation until a new conversation or Re-enable. Unit-tested on both sides
  (`node --test bridge/taint.test.mjs`). The bridge was deleted 2026-10-04, so nothing writes the
  marker today; the opt-in hook (ROADMAP Phase 19) was dropped by the user 2026-10-05.
- Tests: all workspace tests pass; clippy `-D warnings` clean. Live after the audit fixes
  (2026-10-03): `live_fixture` 7/7, `mcp_stdio` 2/2, `live_confirm` 2/2, `live_desktop` 3/3.
- Phase 7 live (2026-10-03, user OK'd): `live_canvas` 1/1 twice (click, right-click,
  double-click, type, Ctrl+K, wheel on the inaccessible canvas, all through SendInput) and
  `live_input` 2/2. The first canvas run found a wheel step sending 3 notches (fixed, 218bf04).
  Opt-in, moves the real mouse: `cargo test -p winwright-cli --test live_canvas -- --ignored`.

## How to verify on resume
- `cargo test --workspace`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test -p winwright-cli --test live_fixture --test mcp_stdio -- --ignored --test-threads=1`
  (opens the Win32 fixture; UIA patterns plus one guarded Enter for the combo; ~8 s)
- `cargo test -p winwright-overlay --test live_confirm -- --ignored --test-threads=1 --skip manual_`
  (shows the confirm dialog twice, ~5 s; do not click it). `... manual_` asks a person to click Allow.
- Ask the user to be hands-off first: `cargo test -p winwright-input --test live_input -- --ignored`
  and `cargo test -p winwright-cli --test live_canvas -- --ignored --test-threads=1` (move the real
  mouse). Last full live run 2026-10-05: fixture 7/7, mcp_stdio 2/2, input 2/2, canvas 2/2,
  confirm 2/2.
- Opt-in, puts two tiny files in the Recycle Bin: `cargo test -p winwright-files --lib -- --ignored replaced`.

## Next
The plan is `.gsd/ROADMAP.md` "Plan from 2026-10-04": all done (14-18, 20-22; 19 dropped by the user). Nothing is planned. After installing a new build, restart the AI apps that use it.. in <app>"). Disk after the wrap-up: the 23.1 GB `target` folder deleted; kept: .rustup 1.2 GB and the cargo registry 0.3 GB (needed to rebuild), installed exe ~7 MB.
Direction (user, 2026-10-04): "just use winwright in the app, no need of a separate web page for anything". apps/jarvis deleted (bridge, page, voice, push-to-talk); `winwright` alone now prints an overview. Lost with it: voice, and the outside-content (taint) rule, which only the bridge switched on (`--taint-file` stays for any client that wants it).

## Decisions
- One ref namespace (`eN`); refs per session; reused across snapshots when runtime id +
  static identity match; re-resolved by identity within the owning window when stale.
- Cancelling a session is terminal until an explicit user re-enable (MCP picks up a fresh session).
- Sensitive values are never read by the backend; `readText` on them -> `SENSITIVE_FIELD`.
- Window selectors and locators never guess between equally strong matches.
- UIA walks skip already-captured runtime ids (Win32 combo boxes expose cycles when expanded).
- No WebView/Tauri: all UI is native Win32 (user asked for minimal resource use).
- Capture is lazy; UIA event listeners exist only during waits.
- No worktree subagents (user asked to keep disk use minimal); debuginfo trimmed in profiles.

## Known gaps / follow-ups
- Capture: intermittent all-black region captures seen once by the capture agent (cause unknown).
- Overlays are visible in screen and region captures (not in window captures).
- By design (2026-10-06): each screenshot starts its own capture session (no continuous capture;
  only the capture item is kept);
  the post-action settle polls every 60 ms rather than registering UIA event handlers per action.
- A modal deep in a web app is judged by its dialog ancestor's name only (not its body text).
- `live_desktop focused_element_has_identity_and_ancestors` fails when nothing has keyboard
  focus (the PC idle or locked); unrelated to code changes.
- A minimized Store app still reports ApplicationFrameHost.exe (its frame holds no app then).
- In-window dialogs count only when UI Automation marks them as dialogs (IsDialog); web modals
  exposed as plain panes are judged by the button name.
- Typing into a field that never shows the first keystroke falls back to typing at once (old
  behaviour) and lets the final check judge; each such call costs about 1 s.
- Engine-level fakes (engine_tests.rs) do not cover desktop_mouse, the new file ops, sessions or
  guides; those are covered by unit tests in their modules (guide press pairing, Not there /
  give-up verdicts, keyboard-step change judging) and by live runs.
- Guides: a window screenshot does not show overlays (region and monitor captures do); a change
  step can still fire on an animation that only starts after the person's input; Windows drops
  a low-level hook whose thread stalls past its timeout, and a guide would then time out.
- Multi-monitor: each overlay stays on one monitor; `winwright doctor` checks every monitor's
  placement and scaling, but only one monitor (125 %) has been tested here.
- UI-driven execution: Enter in a terminal window or an editor's terminal (xterm.js, a field
  named "Terminal ..."), Enter in the Run box / Start search / Explorer address bar / Task
  Manager's "Run new task" on a shell command line, OK in the Run box or "Create new task" on
  one, a Start result for a typed shell command, and opening a .bat/.cmd/WSH/.hta file in
  Explorer are judged as Shell/PowerShell; Win+R and Win+X as PowerShell. Still open: scripts in
  Explorer when extensions are hidden (the item name has none), terminals that expose no UIA
  text field (JetBrains). Opening an empty shell window from Start or the taskbar is allowed:
  it runs nothing until Enter.
- Relaxed mode (2026-10-04): Sensitive is allowed; Destructive (now including spending and
  security phrases), file delete, process terminate and the shell still ask.
  The taint rule is off (nothing writes the marker; the hook, Phase 19, was dropped).
- `app_launch` URI allowlist is fixed in code (http, https, mailto, ms-settings, shell:<folder>);
  no config for extra schemes yet.
- Protecting the exe folder (M3) means file operations are refused in the folder winwright.exe
  runs from (e.g. Downloads if run from there): install it in its own folder.

## Apps
- Registering Winwright in the AI apps: `winwright setup` (README). Reinstall from source with
  `cargo install --path crates/winwright-cli --locked` (rename the running exe aside first if an
  app holds it).

## CHECKPOINT 2026-10-03 (history)
State of the tree: `cargo fmt --check`, `cargo clippy --workspace --all-targets -D warnings`, `cargo test --workspace` all pass (2026-10-03, after the audit fixes); live `live_fixture` 7/7, `mcp_stdio` 2/2, `live_confirm` 2/2 and `live_desktop` 3/3 after the fixes. `scripts/check.ps1` runs the same (`-Live` adds live tests).

COMMITTED 2026-10-03 as c48e464 (contracts/mcp/cli, incl. idle timer + push-to-talk), 1b6a954 files, c4afe04 uia, 9bb432d shell, 8c3ad61 overlay, e276d97 inspector, 39a2a16 core/security:
- contracts/mcp/cli: 20 fixes (camelCase file-op fields, typo-rejecting actions, stdout purity in mcp mode, negative coords, config switches honoured, overflow panics, CANCELLED hint, real elapsed ms) + my MCP idle timer (WINWRIGHT_IDLE_MINUTES) + `winwright assistant` push-to-talk hotkey (Ctrl+Space, /ptt relay).
- files/uia/shell: 8.3 short-name protected-path bypass fixed; UIA timeout labels, slot leaks, event-handler leaks, ELEMENT_STALE on inspect; script-host file types blocked.
- overlay/inspector: confirm dialog (abandon-before-poll, no WM_CLOSE to recycled handle, typing cannot approve, BN_CLICKED from Allow only, per-thread DPI), tray set() leaks + single menu, Inspector races/splitter/Esc/clipboard fixes.
- core/security: every Engine entry refuses after emergency stop (ensure_running); guard_self refuses any winwright.exe process; interpreters (cmd, powershell, python, wscript, mshta, rundll32, ..., and winwright itself) count as shell execution so app_launch of them is default-denied; PowerShell keeps its own switch in exec; shell_execute gets its requested timeout; Delete key, risky Select options and Enter on send-style buttons need confirmation; redaction/classifier extensions; snapshot/diff/wait fixes. 93 core tests.

Security audit items, all DONE 2026-10-03 (origin = github.com/Nexace/winwright, private):
- H1 327fa5f: Allow counts only for input whose GetCurrentInputMessageSource origin is IMO_HARDWARE, handled by the dialog's own loop (BM_CLICK, forged WM_COMMAND, UIA Invoke, SendInput, OSK, voice control refused; documented). Live-verified both ways: forged clicks refused; a real mouse click approved (the user clicked a test dialog).
- H2 d5a84fe: Win chords and Ctrl/Alt+Enter confirm; Enter in a message/reply/comment/chat/compose field confirms (classify_submit); typed \n/\r judged as Enter on the field (focused one when untargeted), Tab before the last line break confirms.
- H3 3736b4d: URI scheme allowlist; default-handler opens only for document/image/media types (.lnk/.url/scripts/unknown refused); bare names via System32/PATH/App Paths registry, never ShellExecute search; UNC/device/mapped-drive executables refused before any filesystem access.
- M1/M2 524bbaf: names normalized (format chars dropped, fullwidth folded), more verbs, dialog context for affirmative buttons; is_sensitive reads labeled_by/help_text.
- M3/M4 bd41edc: own config/log/exe folders protected (both spellings: MSIX redirects AppData); move/rename confirm; copies judged by transfer_risk (share, other volume, secrets, whole drives/profiles).
- M5/M6 97d726c: highlight guard_self + refused (and overlays cleared) while a confirm is open; prompts show resolved program + all args (600-char cap); policy judges the stricter of requested/resolved program; exec runs the path it resolved; dialog escapes control/bidi chars.
- L5 2b07b80: arming starts at each real activation, disarms on deactivation, and checks foreground + elapsed (forged WM_ACTIVATE/WM_TIMER cannot arm early).
- L2 755ad51 audit reads/screenshots/file reads; L4 d74cf6e 128 KB text cap in MCP.
- Bugs: c38315e real elapsed in capture/input timeouts; 6414e1f overlay disabled -> ACTION_BLOCKED; 4d40fd0 config value ranges + loopback-only httpHost; e40dadf depth-limit truncation reported.


## Footprint
- 2026-10-04: apps/jarvis deleted (311 MB with node_modules); Winwright is the only thing that runs.
- Winwright: idles ~23 MB / 11 threads (debug, 2026-10-01). Release profile: opt-level "s" + thin LTO + 1 codegen unit + stripped (not panic=abort: window procs use catch_unwind); `cargo install` builds with it.
- Cleanup at the end: `cargo clean` (~11 GB).
