# App Compatibility Matrix

Observed on Windows 11 (build 26300), 125% scale, release build, 2026-09-30.
"Tree" = semantic snapshot quality.

**Note (2026-12-31):** this matrix predates v1.0.0 and the current release (v1.1.2). The
action columns (Locators, Click, Fill, Scroll, Text, Dialogs, Menus, Fallback needed) were
never filled in. Existing automated tests cover the Win32 fixture (`live_fixture`) and the
custom canvas (`live_canvas`); they do not record per-app results for Notepad, Settings,
File Explorer, or OpenCode, so those cells stay `—` until a new observation pass.

| App | Framework | Tree | Locators | Click | Fill | Scroll | Text | Dialogs | Menus | Fallback needed | Notes |
|---|---|---|---|---|---|---|---|---|---|---|---|
| Notepad (Win11, tabbed) | XAML | good | — | — | — | — | — | — | — | — | Document, tabs, menu bar, status text all named. |
| Settings | XAML (ApplicationFrameHost) | good | — | — | — | — | — | — | — | — | Top-level window is owned by `ApplicationFrameHost.exe`, not `SystemSettings.exe`; match by title. Nested `WINDOW` hosts for the title bar and content. |
| File Explorer | XAML + DirectUI | good | — | — | — | — | — | — | — | — | Grid cells fold into rows; writable `Name` cell stays a separate EDIT. Dates carry bidi marks (stripped in snapshots). |
| OpenCode / Electron | Chrome | readable | — | — | — | — | — | — | — | — | Deep unnamed `Pane` chains above `RootWebArea`; flattened in snapshots. |

## Known platform quirks

- UWP/XAML apps hosted by `ApplicationFrameHost.exe` draw inside a frame owned by that host.
  Winwright reports the real app process from the `Windows.UI.Core.CoreWindow` child when the
  frame holds one. A minimized Store app can still report `ApplicationFrameHost.exe`, because
  the frame then holds no app process.
- Win11 Notepad restores previous-session tabs on launch; tests must not assume an empty document.
