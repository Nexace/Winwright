# Winwright

Give your AI apps hands on the Windows desktop, with you in charge. Winwright is an
[MCP](https://modelcontextprotocol.io) server: Claude, Codex, Cursor, Windsurf, opencode or
Antigravity can see and use any Windows app through it, and it asks you before anything risky.

- **Sees apps the way screen readers do.** It reads Windows UI Automation into a compact tree
  with short element refs (`[e12]`), and acts through the app's own controls before it ever
  falls back to the mouse.
- **You stay in charge.** Risky steps (deleting, paying, closing programs, running commands)
  show Winwright's own Allow/Deny dialog that only your real mouse or keyboard can answer.
  Ctrl+Alt+Esc stops everything; every action goes to a local audit log.
- **It can teach you.** Ask "teach me how to crop a photo in Lightroom": a pointer glides to
  each step with a caption and waits for *your* click, saying "Not there" if you miss.
- **Sees like you do when it has to.** Screenshots can number every button and field so the AI
  picks by sight and acts exactly, Windows' built-in OCR reads text off games and canvases with
  its position, and a click by position counts as done only when the screen really changed.
- **Shares the PC with you.** It shows a thin teal frame around the window it works in, waits
  while you use the mouse or keyboard, and puts up a "Done" notice when a task finishes.

Windows 10 or 11, 64-bit (x64 and ARM64). Tested on Windows 11.

## Demo

![Winwright driving Windows apps locally](docs/assets/winwright-demo.gif)

[Watch the 720p demo video with audio](docs/assets/winwright-demo.mp4).

## Install

**PowerShell one-liner (recommended):**

```powershell
irm https://raw.githubusercontent.com/Nexace/Winwright/main/scripts/install.ps1 | iex
```

It picks `x64` or `arm64`, verifies the release SHA-256, installs to `%LOCALAPPDATA%\Winwright\bin`,
and adds it to your user `PATH`. Then run `winwright doctor` and `winwright setup`
(`winwright setup` copies itself to `%LOCALAPPDATA%\Programs\Winwright` and registers your AI apps).

**winget** (once accepted into `microsoft/winget-pkgs`):

```powershell
winget install Nexace.Winwright
```

**Manual download:**

1. Download `winwright-v<version>-windows-x64.zip` (or `winwright-v<version>-windows-arm64.zip`) from
   [Releases](https://github.com/Nexace/winwright/releases) and unzip it. The latest published
   release is **v1.1.2**.
2. Run `winwright setup` in that folder (in Terminal: `.\winwright setup`). It copies itself to
   `%LOCALAPPDATA%\Programs\Winwright` and registers itself in every AI app it finds (Claude
   Desktop, Cursor, Windsurf, Antigravity, opencode, Codex), backing up each config first. For
   Claude Code it runs `claude mcp add` when `claude` is on `PATH`, and otherwise prints that
   command. `--dry-run` shows what it would change.
3. Restart your AI apps, then run `winwright doctor` once to check this PC.

Windows may warn that the download is from an unknown publisher (the exe is not code-signed
yet): choose *More info*, then *Run anyway*. Each release lists the zip's SHA-256 so you can
check it (`Get-FileHash winwright-*.zip`).

To uninstall: `winwright setup --remove`, then delete `%LOCALAPPDATA%\Programs\Winwright`.
If you used the PowerShell installer, also delete `%LOCALAPPDATA%\Winwright\bin` and remove
that folder from your user `PATH`.

## Use it

Just ask your AI app: "open Discord and message Sam that I'm late", "rename the photos in
Downloads by date", "what is this error dialog saying?", "show me where the export button is",
"teach me to add a filter in Excel". The app starts `winwright mcp` itself and stops it when it
closes: no service, no startup entry. It also quits after 10 minutes without a tool call
(`WINWRIGHT_IDLE_MINUTES`, `0` = never). Typing `winwright` alone explains this and lists the
commands.

<details><summary>Registering by hand</summary>

Claude Code (all projects):

```powershell
claude mcp add winwright --scope user -- "$env:LOCALAPPDATA\Programs\Winwright\winwright.exe" mcp
```

Codex (`~\.codex\config.toml`). Codex passes only the environment variables you list:

```toml
[mcp_servers.winwright]
command = 'C:\Users\you\AppData\Local\Programs\Winwright\winwright.exe'
args = ["mcp"]
tool_timeout_sec = 120   # the Allow/Deny dialog waits up to 45 s
env_vars = ["APPDATA", "LOCALAPPDATA", "USERPROFILE", "SystemRoot", "WINWRIGHT_NOTION_TOKEN", "WINWRIGHT_NOTION_PARENT"]
```

opencode (`~\.config\opencode\opencode.json`, under `mcp`):

```json
"winwright": { "type": "local", "command": ["C:\\Users\\you\\AppData\\Local\\Programs\\Winwright\\winwright.exe", "mcp"], "enabled": true }
```

Claude Desktop (`claude_desktop_config.json`), Cursor (`~\.cursor\mcp.json`), Windsurf
(`~\.codeium\windsurf\mcp_config.json`) and Antigravity (`~\.gemini\config\mcp_config.json`),
under `mcpServers`:

```json
"winwright": { "command": "C:\\Users\\you\\AppData\\Local\\Programs\\Winwright\\winwright.exe", "args": ["mcp"] }
```

</details>

Tools: `desktop_snapshot` (use `diff: true` after actions), `desktop_find`, `desktop_click`,
`desktop_batch` (several known steps in one call, stopping at the first that fails),
`desktop_fill`, `desktop_type`, `desktop_press`, `desktop_select`, `desktop_check`,
`desktop_expand`, `desktop_scroll`, `desktop_focus`, `desktop_read_text`, `desktop_wait_for`,
`desktop_inspect`, `desktop_windows`, `window_control`, `desktop_screenshot` (scaled to what
the AI sees in full; `marks: true` numbers each element of a window on the image, `ocr: true`
returns the text on screen with positions instead), `desktop_mouse`
(move, click, drag or scroll at a point, for apps with no UI tree such as games; the element
under the point is judged like a click on it),
`overlay_highlight` (shows you where something is: a pointer with a caption bubble at an
element or at a spot on a screenshot), `desktop_guide` (teaches you: points at each step in
turn and waits until you click it, or press the keys it names; it never clicks for you; while
it waits it sees only your mouse clicks, never your keys; `speak: true` also reads each step
aloud), `desktop_record` (learns a task by watching you do it once: after you agree, it records
your clicks and the element under each until you stop for 15 s; keys are never recorded, a
field you typed in is noted by name only, never a password field), `overlay_clear`, `app_launch` (any app by the name the Start menu shows, Store apps too),
`process_list`, `process_session` (run a
program in the background, send it input, read its output; starting and every input ask, and
need `allowShell`; the emergency stop ends them all), `process_terminate`
(always asks; Windows' own processes and services are refused), `filesystem_operation`
(files and folders, and text files: read by lines, write, exact edits, grep; a replaced or
edited file goes to the Recycle Bin first, and secret files such as keys and `.env` ask first),
`shell_execute` (off by default), `memory_save`, `memory_recall`.

**Check your PC.** `winwright doctor` reports OS version & DPI awareness, UI Automation
(including the desktop root element), Windows Graphics Capture support, installed Windows OCR
language packs, `winwright serve` daemon status, detected MCP client configs, every monitor's
size and scaling, an overlay + screenshot check on each monitor, and the click watcher. Add
`--json` for structured output (`{"ok": bool, "checks": [...]}`); warnings exit 0 and only
failures exit non-zero. Run it once after installing, and after adding a monitor.

**Event-driven waits.** `winwright wait` wakes immediately on UI Automation events (with bounded
polling fallback) instead of fixed sleeps:

```powershell
winwright wait --window "Notepad" --state appear
winwright wait --process notepad.exe --state focus
winwright wait --window "Notepad" --role Button --name Save --state enabled
winwright wait --window "Notepad" --text "Saved"
winwright wait --window "Notepad" --idle-ms 500 --timeout-ms 10000
```

The legacy positional form (`winwright wait exists --role Button --name Save`,
`winwright wait window-open --window Notepad`) keeps working.

**Safety.** Before anything risky (deleting, spending money, changing security, closing
programs, running commands) Winwright shows its own Allow/Deny dialog, which only your real
mouse or keyboard can answer. For clicks, typing and sends in one app it can offer "Allow 10
min", so a chat or form does not ask at every step; deleting, programs and commands still ask,
and Ctrl+Alt+Esc ends it. Password values are never read; elevated apps are refused
(`UIPI_BLOCKED`). `security.confirmationMode` in `%APPDATA%\winwright\config.json` is
`balanced` (default), `strict` (ask before every change) or `relaxed` (ask only before the
risky ones). Ctrl+Alt+Esc stops everything at any time; every action goes to an audit log.

**Tray.** The teal W in the notification area (from whichever Winwright started first) has
*Recent activity* (what the AI did, in plain words), *Settings* (theme, how long the Allow
dialog waits, "Allow 10 min", the activity log, "Done" notices, an optional daily update check),
*Check this PC* (runs `winwright doctor`), and Stop/Resume.

**Memory.** After a desktop task the app's AI saves a short report with `memory_save` to
`%USERPROFILE%\.winwright\reports` (names and summaries only), and reads earlier ones with
`memory_recall`, so every app shares one memory. With `WINWRIGHT_NOTION_TOKEN` (a Notion
"API token" connection) and `WINWRIGHT_NOTION_PARENT` (the link of a page shared with it) set,
each report is also copied to Notion. `WINWRIGHT_MEMORY=0` turns memory off.

**Outside content.** A client that knows when its conversation read a web page can say so
with `winwright mcp --taint-file <path>` (it creates the file then); from that point every
desktop change needs your yes. Apps that do not do this get the normal rules.

## What's new in 1.1.2

**v1.1.2** (2026-12-24) is the latest published release. Tags `v1.1.0` and `v1.1.1` exist, but
those Release workflows failed before publishing installable zips. v1.1.2 ships the 1.1.0
feature set below, plus the release-workflow fixes that let packaging finish.

- **Structured `winwright doctor`.** Checks OS version/build, DPI awareness, UI Automation
  initialization and desktop root element, WGC support, installed OCR language packs,
  `winwright serve` daemon status (including stale `daemon.json`), detected MCP client configs,
  plus monitor/overlay/screenshot/click-watcher checks. Supports `--json` and exits non-zero only
  on failures (warnings exit 0).
- **Event-driven `winwright wait` flags & UI idle.** Adds flag-style waits (`--state
  appear|disappear|focus|enabled`, `--text <substring>`, `--idle-ms <ms>`) with `--timeout-ms`
  defaulting to 10000, while keeping legacy positional states. MCP `desktop_wait_for` adds
  `window-focused` and `idle` (`idleMs`).
- **Windows ARM64 releases, PowerShell installer & winget.** Releases build both `windows-x64`
  and `windows-arm64` archives with per-arch SHA-256 checksums and multi-arch winget manifests.
  Adds `scripts/install.ps1` and gated SignPath Foundation OSS signing (`docs/SIGNING.md`).
  Winwright is not in `microsoft/winget-pkgs` yet, so `winget install Nexace.Winwright` does
  not work until that package is accepted.

## What's new in 1.0.0

- **Faster command line: `winwright serve`.** A per-user daemon keeps a warm engine alive, so
  repeated CLI commands skip the cold UI Automation and capture startup. Start it once
  (`winwright serve`, or `winwright serve --idle-minutes 0` to keep it running); later commands
  are forwarded to it automatically and fall back to running directly when it is not up. It
  listens on `127.0.0.1` only, checks a random token kept in a user-private
  `%LOCALAPPDATA%\winwright\daemon.json`, and exits after 10 idle minutes by default.
- **CLI matches MCP for mouse and OCR.** `winwright ocr` reads text from a window, monitor,
  region or the desktop with Windows OCR (`--find` returns matching text with click
  coordinates). `winwright hover`, `winwright drag` and `winwright mouse` (move, click, drag,
  scroll) take physical screen coordinates, or window-relative ones with `--window`.
- **Instant fill for long text.** `fill` pastes long (over 32 characters), multiline
  or non-ASCII text through the clipboard instead of typing it character by character, then put
  your previous clipboard text back. If the clipboard holds non-text content, or the field is
  sensitive, Winwright types instead.
- **Screenshots of dialogs.** When Windows Graphics Capture refuses a window (modal dialogs
  such as Save As, Font or Replace), window screenshots fall back to `PrintWindow`, then
  `BitBlt`, instead of failing.
- **Chromium and Electron apps.** When a Chromium/Electron window (Edge, VS Code, Discord,
  Slack) exposes no page content, Winwright asks it to turn its accessibility tree on without
  bringing it to the front, including while it is in the background.
- **Mouse-shake emergency stop (opt-in).** With `security.mouseJerkStop: true` in
  `%APPDATA%\winwright\config.json`, shaking the mouse quickly side to side (4 swings of at
  least 250 px within 1.2 s) triggers the same emergency stop as Ctrl+Alt+Esc.
- **Faster, quieter snapshots and diffs.** Snapshots read a slim property set, `diff: true`
  uses UI Automation change events to skip re-walking an unchanged tree, and capture keeps warm
  sessions between screenshots. `desktop_batch` steps can include `waitFor`. MCP tool
  descriptions are shorter, so `tools/list` sends less.
- **More reliable actions.** `--window`/`--process` bring the target window forward before
  typing or pressing keys, `select --option` commits combo box choices, window titles match
  despite zero-width characters, `--max-depth` counts the tree you see, quotes are kept when
  typing, double- and right-clicks in File Explorer land on the item name, and elevated apps
  report `UIPI_BLOCKED` instead of an empty tree.
- **Security hardening.** Paths are checked after resolving symlinks, junctions, `..` and local
  UNC aliases; `AppData\Local\Temp` scratch files are no longer treated as secrets; listing
  secret folders, closing windows and launching with network-share arguments follow the
  confirmation rules; `.bat`/`.cmd` files count as running commands.
- **Overlay fix.** A highlight on a tall, narrow control could freeze the overlay thread and
  with it Ctrl+Alt+Esc; that is fixed.

## Build from source

Needs the Rust toolchain pinned in `rust-toolchain.toml` (MSVC) and the Windows SDK / C++
Build Tools.

```powershell
cargo install --path crates/winwright-cli --locked   # puts winwright.exe in ~\.cargo\bin
scripts\check.ps1                                    # format, lint, tests
scripts\check.ps1 -Live                              # also the real-desktop tests (hands off)
```

The command line drives the same engine: `winwright windows`, `winwright snapshot`,
`winwright inspect --under-cursor`, `winwright find --role Button --name Save`, `winwright ocr`,
`winwright hover`, `winwright drag`, `winwright mouse`, and more
(`winwright --help`). Logs go to stderr; set `WINWRIGHT_LOG=debug` for detail. Design notes
live in [.gsd](.gsd) and app-by-app results in [docs/app-compatibility.md](docs/app-compatibility.md).

## Security

Winwright acts on your desktop with your rights, so treat the AI app driving it as you would a
person at your keyboard. Report vulnerabilities privately: see [SECURITY.md](SECURITY.md).

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your
option. Contributions are accepted under the same terms.
