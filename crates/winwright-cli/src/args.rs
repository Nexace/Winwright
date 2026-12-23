//! Command-line shapes and their conversion into engine requests.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use winwright_contracts::action::{ElementTarget, ScrollDirection, WindowAction};
use winwright_contracts::geometry::PhysicalPoint;
use winwright_contracts::locator::{ElementLocator, FindRequest, MatchMode};
use winwright_contracts::snapshot::SnapshotTarget;
use winwright_contracts::window::WindowSelector;
use winwright_contracts::{WinwrightError, WinwrightResult};

#[derive(Parser)]
#[command(
    name = "winwright",
    version,
    about = "Semantic Windows desktop automation",
    after_help = "Refs such as e14 are only valid inside one engine: one-shot commands take \
                  locator flags (--role/--name/--label/...) instead."
)]
pub struct Cli {
    /// Config file (default: %APPDATA%\winwright\config.json).
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    /// Emit machine-readable JSON.
    #[arg(long, global = true)]
    pub json: bool,

    /// Session name used for persistent refs when connected to `winwright serve`.
    #[arg(long, global = true, default_value = "cli")]
    pub session: String,

    /// With no command, `winwright` says what it is and lists the commands.
    #[command(subcommand)]
    pub command: Option<Command>,
}

impl Cli {
    /// `--json` errors go to stdout, except in MCP mode where stdout carries protocol frames only.
    pub fn json_errors(&self) -> bool {
        self.json && !matches!(self.command, Some(Command::Mcp(_)))
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// Print version and build information.
    Version,
    /// Print the effective configuration.
    Config,
    /// List visible top-level windows (foreground marked with *).
    Windows,
    /// Compact semantic snapshot of a window's UI Automation tree.
    Snapshot(SnapshotArgs),
    /// Inspect one element in detail.
    Inspect(InspectArgs),
    /// Find elements by semantic locator.
    Find(FindArgs),
    /// Click an element (InvokePattern first; physical click only as a fallback).
    Click(ClickArgs),
    /// Set an element's text (ValuePattern first).
    Fill(FillArgs),
    /// Type text with the keyboard into the focused element or a target.
    Type(TypeArgs),
    /// Move keyboard focus to an element.
    Focus(TargetArgs),
    /// Check a checkbox (or select a radio button).
    Check(TargetArgs),
    /// Uncheck a checkbox.
    Uncheck(TargetArgs),
    /// Toggle a checkbox or toggle button.
    Toggle(TargetArgs),
    /// Expand a tree item, combo box, or menu.
    Expand(TargetArgs),
    /// Collapse a tree item, combo box, or menu.
    Collapse(TargetArgs),
    /// Select an item, or an option inside a combo box / list / tab / tree.
    Select(SelectArgs),
    /// Scroll a container.
    Scroll(ScrollArgs),
    /// Press a key chord such as Ctrl+Shift+S, optionally after focusing a target.
    Press(PressArgs),
    /// Read an element's text (TextPattern, ValuePattern, then Name).
    Read(ReadArgs),
    /// Control a top-level window.
    Window(WindowArgs),
    /// Wait until an element or window reaches a state (no fixed sleeps).
    Wait(WaitArgs),
    /// Save an on-demand screenshot of a window, element region, monitor, or the desktop.
    Screenshot(ScreenshotArgs),
    /// Move the mouse pointer to physical screen coordinates (or window-relative with --window).
    Hover(HoverArgs),
    /// Drag the mouse between two points (physical screen or window-relative with --window).
    Drag(DragArgs),
    /// Low-level mouse input (move, click, drag, scroll), matching MCP desktop_mouse.
    Mouse(MouseArgs),
    /// Read text from a window, monitor, region, or the desktop using Windows OCR.
    Ocr(OcrArgs),
    /// Highlight an element with a click-through overlay (tutorial/debug).
    Highlight(HighlightArgs),
    /// Launch an app, shell URI (ms-settings:), or folder.
    Launch(LaunchArgs),
    /// List running processes.
    Processes,
    /// Run a persistent per-user daemon keeping a warm Engine alive for repeated CLI commands.
    Serve(ServeArgs),
    /// Serve MCP over stdio (launched by an AI client; exits when the client disconnects).
    Mcp(McpArgs),
    /// Show (or clear) the local audit log of what Winwright did and read (actions, text reads,
    /// screenshots, file listings).
    Audit(AuditArgs),
    /// Open the Inspector window: browse a window's UI tree, pick, highlight, copy locators.
    Inspector,
    /// Check this PC: each monitor's size and scaling, an overlay drawn and captured on each,
    /// UI Automation and the click watcher. Shows a small box per monitor; takes no input.
    Doctor,
    /// Install winwright.exe in a folder of its own and register it in every AI app found
    /// (Claude Desktop, Cursor, Windsurf, Antigravity, opencode, Codex; Claude Code gets the
    /// command to run). Each changed config is backed up first.
    Setup(SetupArgs),
}

#[derive(Args)]
pub struct SetupArgs {
    /// Show what would change without changing anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Take Winwright out of every app's config instead.
    #[arg(long)]
    pub remove: bool,
}

#[derive(Args)]
pub struct ServeArgs {
    /// Exit after this many idle minutes with no CLI requests (0 = never).
    #[arg(long, default_value_t = 10)]
    pub idle_minutes: u64,
}

#[derive(Args)]
pub struct McpArgs {
    /// A file the client creates once the conversation has read untrusted content (a web or
    /// Notion page). From then on every desktop change needs the user's approval.
    #[arg(long, value_name = "PATH")]
    pub taint_file: Option<PathBuf>,
}

#[derive(Args)]
pub struct AuditArgs {
    /// How many recent events to show.
    #[arg(long, default_value_t = 50)]
    pub last: usize,
    /// Delete the audit log.
    #[arg(long)]
    pub clear: bool,
}

#[derive(Args, Clone, Default)]
pub struct ScopeArgs {
    /// Window whose title contains this text (case-insensitive).
    #[arg(long)]
    pub window: Option<String>,
    /// Window owned by this executable (e.g. notepad or notepad.exe).
    #[arg(long)]
    pub process: Option<String>,
    /// Window handle (decimal or 0x-prefixed hex).
    #[arg(long, value_parser = parse_u64)]
    pub hwnd: Option<u64>,
    /// Search every visible window.
    #[arg(long, conflicts_with_all = ["window", "process", "hwnd"])]
    pub all_windows: bool,
}

impl ScopeArgs {
    pub fn selector(&self) -> WindowSelector {
        WindowSelector {
            title: self.window.clone(),
            process: self.process.clone(),
            hwnd: self.hwnd,
        }
    }

    pub fn target(&self) -> SnapshotTarget {
        let selector = self.selector();
        if self.all_windows {
            SnapshotTarget::AllWindows
        } else if selector.is_empty() {
            SnapshotTarget::Active
        } else {
            SnapshotTarget::Window(selector)
        }
    }
}

#[derive(Args, Clone, Default)]
pub struct LocatorArgs {
    /// UIA role: Button, Edit, CheckBox, ComboBox, ListItem, MenuItem, TabItem, Window, ...
    #[arg(long)]
    pub role: Option<String>,
    /// Accessible name.
    #[arg(long)]
    pub name: Option<String>,
    /// Visible text (name or value).
    #[arg(long)]
    pub text: Option<String>,
    /// UIA AutomationId.
    #[arg(long = "id")]
    pub automation_id: Option<String>,
    /// Label of an input (LabeledBy, preceding text, or enclosing group).
    #[arg(long)]
    pub label: Option<String>,
    /// Class name.
    #[arg(long = "class")]
    pub class_name: Option<String>,
    /// UI framework: Win32, WPF, WinForm, XAML, Chrome, DirectUI.
    #[arg(long)]
    pub framework: Option<String>,
    /// Ancestor role (with --ancestor-name) the element must be inside.
    #[arg(long)]
    pub ancestor_role: Option<String>,
    #[arg(long)]
    pub ancestor_name: Option<String>,
    /// Substring matching instead of exact.
    #[arg(long, conflicts_with = "regex")]
    pub contains: bool,
    /// Regular-expression matching.
    #[arg(long)]
    pub regex: bool,
    #[arg(long)]
    pub case_sensitive: bool,
    /// Include offscreen/hidden elements.
    #[arg(long)]
    pub include_hidden: bool,
    /// Zero-based explicit index among matches (document order).
    #[arg(long)]
    pub nth: Option<usize>,
}

impl LocatorArgs {
    pub fn is_empty(&self) -> bool {
        self.role.is_none()
            && self.name.is_none()
            && self.text.is_none()
            && self.automation_id.is_none()
            && self.label.is_none()
            && self.class_name.is_none()
            && self.framework.is_none()
    }

    pub fn match_mode(&self) -> MatchMode {
        if self.regex {
            MatchMode::Regex
        } else if self.contains {
            MatchMode::Contains
        } else {
            MatchMode::Exact
        }
    }

    pub fn locator(&self) -> ElementLocator {
        let ancestor = (self.ancestor_role.is_some() || self.ancestor_name.is_some()).then(|| {
            Box::new(ElementLocator {
                role: self.ancestor_role.clone(),
                name: self.ancestor_name.clone(),
                match_mode: self.match_mode(),
                case_sensitive: self.case_sensitive,
                visible_only: false,
                ..Default::default()
            })
        });
        ElementLocator {
            role: self.role.clone(),
            name: self.name.clone(),
            text: self.text.clone(),
            automation_id: self.automation_id.clone(),
            class_name: self.class_name.clone(),
            framework_id: self.framework.clone(),
            label: self.label.clone(),
            ancestor,
            match_mode: self.match_mode(),
            case_sensitive: self.case_sensitive,
            visible_only: !self.include_hidden,
            nth: self.nth,
        }
    }
}

#[derive(Args, Clone, Default)]
pub struct TargetArgs {
    /// Element ref from a snapshot/find in the same engine (e.g. e14).
    pub reference: Option<String>,
    #[command(flatten)]
    pub locator: LocatorArgs,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

impl TargetArgs {
    pub fn target(&self) -> WinwrightResult<ElementTarget> {
        match (&self.reference, self.locator.is_empty()) {
            (Some(r), true) => Ok(ElementTarget::by_ref(r.clone())),
            (None, false) => Ok(ElementTarget::by_locator(
                self.locator.locator(),
                self.scope.target(),
            )),
            (Some(_), false) => Err(WinwrightError::invalid(
                "give either a ref or locator flags, not both",
            )),
            (None, true) => Err(WinwrightError::invalid(
                "a target needs a ref (e14) or locator flags such as --role/--name/--label",
            )),
        }
    }

    pub fn optional_target(&self) -> WinwrightResult<Option<ElementTarget>> {
        if self.reference.is_none() && self.locator.is_empty() {
            match self.scope.target() {
                scope @ SnapshotTarget::Window(_) => Ok(Some(ElementTarget {
                    reference: None,
                    locator: None,
                    scope,
                })),
                _ => Ok(None),
            }
        } else {
            self.target().map(Some)
        }
    }
}

#[derive(Args)]
pub struct SnapshotArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,
    /// Include named non-interactive containers too.
    #[arg(long)]
    pub all: bool,
    /// Keep every node, including layout containers (debugging).
    #[arg(long)]
    pub raw: bool,
    #[arg(long)]
    pub no_text: bool,
    #[arg(long)]
    pub bounds: bool,
    #[arg(long)]
    pub patterns: bool,
    #[arg(long)]
    pub offscreen: bool,
    #[arg(long, default_value_t = 12)]
    pub max_depth: u32,
    #[arg(long)]
    pub max_nodes: Option<u32>,
    #[arg(long, default_value_t = 20)]
    pub max_list_items: u32,
    /// Include the structured node tree in JSON output.
    #[arg(long)]
    pub structured: bool,
    /// Only report changes since the previous snapshot in the same engine session.
    #[arg(long)]
    pub diff: bool,
}

#[derive(Args)]
#[group(multiple = false)]
pub struct InspectArgs {
    /// Element under the mouse cursor (default).
    #[arg(long)]
    pub under_cursor: bool,
    /// Element with keyboard focus.
    #[arg(long)]
    pub focused: bool,
    /// Element at physical screen coordinates X,Y (negative left of/above the primary monitor).
    #[arg(long, value_parser = parse_point, allow_hyphen_values = true)]
    pub at: Option<PhysicalPoint>,
}

#[derive(Args)]
pub struct FindArgs {
    #[command(flatten)]
    pub locator: LocatorArgs,
    #[command(flatten)]
    pub scope: ScopeArgs,
    #[arg(long, default_value_t = 50)]
    pub limit: u32,
}

impl FindArgs {
    pub fn request(&self) -> FindRequest {
        let l = self.locator.locator();
        FindRequest {
            scope: self.scope.target(),
            role: l.role,
            name: l.name,
            text: l.text,
            automation_id: l.automation_id,
            class_name: l.class_name,
            framework_id: l.framework_id,
            label: l.label,
            ancestor: l.ancestor,
            exact: None,
            match_mode: Some(l.match_mode),
            case_sensitive: l.case_sensitive,
            visible_only: l.visible_only,
            nth: l.nth,
            limit: self.limit,
        }
    }
}

#[derive(Args)]
pub struct ClickArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[arg(long, conflicts_with = "middle")]
    pub right: bool,
    #[arg(long)]
    pub middle: bool,
    #[arg(long)]
    pub double: bool,
    /// Click with real mouse input even if a UIA pattern exists.
    #[arg(long)]
    pub physical: bool,
}

#[derive(Args)]
pub struct FillArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Text to set.
    #[arg(long)]
    pub value: String,
    /// Append instead of replacing.
    #[arg(long)]
    pub append: bool,
}

#[derive(Args)]
pub struct TypeArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[arg(long)]
    pub value: String,
}

#[derive(Args)]
pub struct SelectArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Item to select inside the target; omit to select the target itself.
    #[arg(long)]
    pub option: Option<String>,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

impl From<Direction> for ScrollDirection {
    fn from(d: Direction) -> Self {
        match d {
            Direction::Up => ScrollDirection::Up,
            Direction::Down => ScrollDirection::Down,
            Direction::Left => ScrollDirection::Left,
            Direction::Right => ScrollDirection::Right,
        }
    }
}

#[derive(Args)]
pub struct ScrollArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[arg(long, value_enum, default_value = "down")]
    pub direction: Direction,
    #[arg(long, default_value_t = 1)]
    pub amount: u32,
}

#[derive(Args)]
pub struct PressArgs {
    /// Key chord, e.g. Ctrl+Shift+S, Enter, Alt+F4.
    pub keys: String,
    #[command(flatten)]
    pub target: TargetArgs,
}

#[derive(Args)]
pub struct ReadArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[arg(long, default_value_t = 4000)]
    pub max_chars: u32,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum WindowOp {
    Focus,
    Minimize,
    Maximize,
    Restore,
    Close,
    Move,
    Resize,
}

#[derive(Args)]
pub struct WindowArgs {
    #[arg(value_enum)]
    pub op: WindowOp,
    #[command(flatten)]
    pub scope: ScopeArgs,
    #[arg(long, allow_hyphen_values = true)]
    pub x: Option<i32>,
    #[arg(long, allow_hyphen_values = true)]
    pub y: Option<i32>,
    #[arg(long)]
    pub width: Option<i32>,
    #[arg(long)]
    pub height: Option<i32>,
}

impl WindowArgs {
    pub fn action(&self) -> WinwrightResult<WindowAction> {
        let window = self.scope.selector();
        if window.is_empty() {
            return Err(WinwrightError::invalid(
                "name the window with --window, --process or --hwnd",
            ));
        }
        let need = |v: Option<i32>, flag: &str| {
            v.ok_or_else(|| WinwrightError::invalid(format!("{flag} is required")))
        };
        Ok(match self.op {
            WindowOp::Focus => WindowAction::Focus { window },
            WindowOp::Minimize => WindowAction::Minimize { window },
            WindowOp::Maximize => WindowAction::Maximize { window },
            WindowOp::Restore => WindowAction::Restore { window },
            WindowOp::Close => WindowAction::Close { window },
            WindowOp::Move => WindowAction::Move {
                window,
                x: need(self.x, "--x")?,
                y: need(self.y, "--y")?,
            },
            WindowOp::Resize => WindowAction::Resize {
                window,
                width: need(self.width, "--width")?,
                height: need(self.height, "--height")?,
            },
        })
    }
}

fn parse_u64(s: &str) -> Result<u64, String> {
    let r = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => s.parse(),
    };
    r.map_err(|e| e.to_string())
}

fn parse_point(s: &str) -> Result<PhysicalPoint, String> {
    let (x, y) = s.split_once(',').ok_or("expected X,Y")?;
    Ok(PhysicalPoint {
        x: x.trim().parse().map_err(|e| format!("{e}"))?,
        y: y.trim().parse().map_err(|e| format!("{e}"))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn click_by_locator_builds_target() {
        let cli = Cli::try_parse_from([
            "winwright",
            "click",
            "--role",
            "Button",
            "--name",
            "Save",
            "--window",
            "Notepad",
        ])
        .unwrap();
        let Some(Command::Click(c)) = cli.command else {
            panic!()
        };
        let t = c.target.target().unwrap();
        assert!(t.reference.is_none());
        assert_eq!(t.locator.unwrap().name.as_deref(), Some("Save"));
        assert!(matches!(t.scope, SnapshotTarget::Window(_)));
    }

    #[test]
    fn ref_and_locator_conflict() {
        let cli = Cli::try_parse_from(["winwright", "focus", "e3", "--name", "x"]).unwrap();
        let Some(Command::Focus(t)) = cli.command else {
            panic!()
        };
        assert!(t.target().is_err());
    }

    #[test]
    fn press_takes_chord_then_optional_target() {
        let cli = Cli::try_parse_from(["winwright", "press", "Ctrl+Shift+S"]).unwrap();
        let Some(Command::Press(p)) = cli.command else {
            panic!()
        };
        assert_eq!(p.keys, "Ctrl+Shift+S");
        assert!(p.target.optional_target().unwrap().is_none());
    }

    #[test]
    fn type_and_press_preserve_window_scope_without_element_locator() {
        let cli = Cli::try_parse_from([
            "winwright",
            "type",
            "--window",
            "PowerShell",
            "--value",
            "echo hi",
        ])
        .unwrap();
        let Some(Command::Type(t)) = cli.command else {
            panic!()
        };
        let target = t.target.optional_target().unwrap().unwrap();
        assert!(target.reference.is_none() && target.locator.is_none());
        assert!(matches!(target.scope, SnapshotTarget::Window(_)));
    }

    #[test]
    fn window_move_accepts_negative_coordinates() {
        let cli = Cli::try_parse_from([
            "winwright",
            "window",
            "move",
            "--window",
            "Fixture",
            "--x",
            "-1500",
            "--y",
            "20",
        ])
        .unwrap();
        let Some(Command::Window(w)) = cli.command else {
            panic!()
        };
        assert!(matches!(
            w.action().unwrap(),
            WindowAction::Move {
                x: -1500,
                y: 20,
                ..
            }
        ));
    }

    #[test]
    fn regions_reject_overflow_instead_of_panicking() {
        assert_eq!(
            parse_region("-1920, 10, 800, 600").unwrap(),
            winwright_contracts::geometry::PhysicalRect::new(-1920, 10, -1120, 610)
        );
        assert!(parse_region("2147483000,0,1000,10").is_err());
        assert!(parse_region("0,2147483000,10,1000").is_err());
        assert!(parse_region("0,0,10").is_err());
    }

    #[test]
    fn points_and_regions_left_of_the_primary_monitor_parse() {
        let cli = Cli::try_parse_from(["winwright", "inspect", "--at", "-100,200"]).unwrap();
        let Some(Command::Inspect(i)) = cli.command else {
            panic!()
        };
        assert_eq!(i.at, Some(PhysicalPoint { x: -100, y: 200 }));
        let cli =
            Cli::try_parse_from(["winwright", "screenshot", "--region", "-1920,-200,800,600"])
                .unwrap();
        let Some(Command::Screenshot(s)) = cli.command else {
            panic!()
        };
        assert!(s.region.is_some());
    }

    #[test]
    fn mcp_mode_never_prints_errors_to_stdout() {
        let cli = Cli::try_parse_from(["winwright", "--json", "mcp"]).unwrap();
        assert!(!cli.json_errors());
        let cli = Cli::try_parse_from(["winwright", "--json", "windows"]).unwrap();
        assert!(cli.json_errors());
    }

    #[test]
    fn winwright_alone_parses_with_no_command() {
        let cli = Cli::try_parse_from(["winwright"]).unwrap();
        assert!(cli.command.is_none(), "main prints an overview");
        assert!(Cli::try_parse_from(["winwright", "--json"]).is_ok());
    }

    #[test]
    fn mcp_takes_an_optional_taint_file() {
        let cli =
            Cli::try_parse_from(["winwright", "mcp", "--taint-file", r"C:\t\conv-1"]).unwrap();
        let Some(Command::Mcp(m)) = cli.command else {
            panic!()
        };
        assert_eq!(m.taint_file, Some(PathBuf::from(r"C:\t\conv-1")));
        let Some(Command::Mcp(m)) = Cli::try_parse_from(["winwright", "mcp"]).unwrap().command
        else {
            panic!()
        };
        assert_eq!(m.taint_file, None);
    }

    #[test]
    fn screenshot_rejects_all_windows() {
        let cli = Cli::try_parse_from(["winwright", "screenshot", "--all-windows"]).unwrap();
        let Some(Command::Screenshot(s)) = cli.command else {
            panic!()
        };
        assert!(s.request().is_err());
    }

    #[test]
    fn ocr_parses_window_find_and_json_flags() {
        let cli = Cli::try_parse_from([
            "winwright",
            "--json",
            "ocr",
            "--hwnd",
            "0x1234",
            "--find",
            "Submit",
        ])
        .unwrap();
        assert!(cli.json);
        let Some(Command::Ocr(o)) = cli.command else {
            panic!()
        };
        assert_eq!(o.find.as_deref(), Some("Submit"));
        assert!(matches!(
            o.target().unwrap(),
            winwright_contracts::capture::ScreenshotTarget::Window(s) if s.hwnd == Some(0x1234)
        ));
    }

    #[test]
    fn hover_drag_and_mouse_support_negative_coords_and_scale() {
        let cli = Cli::try_parse_from([
            "winwright",
            "--session",
            "s1",
            "hover",
            "--x",
            "-100",
            "--y",
            "50",
            "--scale",
            "0.5",
        ])
        .unwrap();
        assert_eq!(cli.session, "s1");
        let Some(Command::Hover(h)) = cli.command else {
            panic!()
        };
        assert!(matches!(
            h.action().unwrap(),
            winwright_contracts::action::DesktopAction::MoveMouse { ref at } if at.x == -200 && at.y == 100
        ));

        let cli = Cli::try_parse_from([
            "winwright",
            "drag",
            "--x",
            "10",
            "--y",
            "20",
            "--to-x",
            "110",
            "--to-y",
            "120",
            "--window",
            "Paint",
            "--button",
            "right",
        ])
        .unwrap();
        let Some(Command::Drag(d)) = cli.command else {
            panic!()
        };
        assert!(matches!(
            d.action().unwrap(),
            winwright_contracts::action::DesktopAction::Drag {
                button: winwright_contracts::input::MouseButton::Right,
                ..
            }
        ));

        let cli = Cli::try_parse_from([
            "winwright",
            "mouse",
            "click",
            "--x",
            "5",
            "--y",
            "6",
            "--double",
        ])
        .unwrap();
        let Some(Command::Mouse(m)) = cli.command else {
            panic!()
        };
        assert!(matches!(
            m.action().unwrap(),
            winwright_contracts::action::DesktopAction::ClickAt { click_count: 2, .. }
        ));

        let cli =
            Cli::try_parse_from(["winwright", "mouse", "drag", "--x", "1", "--y", "2"]).unwrap();
        let Some(Command::Mouse(m)) = cli.command else {
            panic!()
        };
        assert!(m.action().is_err());

        let cli = Cli::try_parse_from(["winwright", "serve", "--idle-minutes", "5"]).unwrap();
        let Some(Command::Serve(s)) = cli.command else {
            panic!()
        };
        assert_eq!(s.idle_minutes, 5);
    }

    #[test]
    fn wait_supports_positional_and_flag_forms_and_rejects_conflicts() {
        use winwright_contracts::wait::WaitState;

        let parse_wait = |args: &[&str]| {
            let mut full = vec!["winwright", "wait"];
            full.extend_from_slice(args);
            let cli = Cli::try_parse_from(full).unwrap();
            let Some(Command::Wait(w)) = cli.command else {
                panic!()
            };
            w.request()
        };

        // Legacy positional form still works.
        let r = parse_wait(&["exists", "--role", "Button", "--name", "Save"]).unwrap();
        assert_eq!(r.state, WaitState::Exists);
        assert!(r.locator.is_some());
        let r = parse_wait(&["window-open", "--window", "Notepad"]).unwrap();
        assert_eq!(r.state, WaitState::WindowOpen);
        assert_eq!(r.window.unwrap().title.as_deref(), Some("Notepad"));
        let r = parse_wait(&["enabled", "e14"]).unwrap();
        assert_eq!(r.state, WaitState::Enabled);
        assert_eq!(r.reference.as_deref(), Some("e14"));

        // Flag-style window waits (including --process alone).
        let r = parse_wait(&[
            "--window",
            "Notepad",
            "--process",
            "notepad.exe",
            "--state",
            "appear",
        ])
        .unwrap();
        assert_eq!(r.state, WaitState::WindowOpen);
        assert_eq!(r.timeout_ms, Some(10_000));
        assert_eq!(
            r.window.as_ref().unwrap().process.as_deref(),
            Some("notepad.exe")
        );
        let r = parse_wait(&["--process", "notepad.exe", "--state", "disappear"]).unwrap();
        assert_eq!(r.state, WaitState::WindowClosed);
        let r = parse_wait(&["--window", "Notepad", "--state", "focus"]).unwrap();
        assert_eq!(r.state, WaitState::WindowFocused);

        // Flag-style control waits.
        let r = parse_wait(&[
            "--window", "Notepad", "--role", "Button", "--name", "Save", "--state", "enabled",
        ])
        .unwrap();
        assert_eq!(r.state, WaitState::Enabled);
        assert!(matches!(r.scope, SnapshotTarget::Window(_)));
        let r = parse_wait(&["--name", "Spinner", "--state", "disappear"]).unwrap();
        assert_eq!(r.state, WaitState::Missing);

        // Flag-style text substring wait.
        let r = parse_wait(&["--window", "Notepad", "--text", "Saved"]).unwrap();
        assert_eq!(r.state, WaitState::Text);
        assert_eq!(r.value.as_deref(), Some("Saved"));
        assert_eq!(r.value_match, MatchMode::Contains);

        // Flag-style idle wait (scoped and desktop-wide).
        let r = parse_wait(&["--idle-ms", "400"]).unwrap();
        assert_eq!(r.state, WaitState::Idle);
        assert_eq!(r.idle_ms, Some(400));
        assert!(r.window.is_none());
        let r = parse_wait(&[
            "--window",
            "Notepad",
            "--idle-ms",
            "400",
            "--timeout-ms",
            "2000",
        ])
        .unwrap();
        assert_eq!(r.window.unwrap().title.as_deref(), Some("Notepad"));
        assert_eq!(r.timeout_ms, Some(2000));

        // Contradictory or incomplete combinations fail clearly.
        assert!(parse_wait(&[]).is_err(), "no condition");
        assert!(
            parse_wait(&["--state", "appear"]).is_err(),
            "appear without target"
        );
        assert!(
            parse_wait(&["--state", "focus"]).is_err(),
            "focus without window"
        );
        assert!(
            parse_wait(&["--name", "Save", "--state", "focus"]).is_err(),
            "focus with element locator"
        );
        assert!(
            parse_wait(&["--window", "Notepad", "--state", "enabled"]).is_err(),
            "enabled without control"
        );
        assert!(
            parse_wait(&["--idle-ms", "200", "--state", "appear"]).is_err(),
            "idle-ms with --state"
        );
        assert!(
            parse_wait(&["--idle-ms", "200", "--name", "Save"]).is_err(),
            "idle-ms with locator"
        );
        assert!(
            parse_wait(&["--idle-ms", "5000", "--timeout-ms", "1000"]).is_err(),
            "idle-ms > timeout-ms"
        );
        assert!(parse_wait(&["--idle-ms", "0"]).is_err(), "idle-ms == 0");
        assert!(
            parse_wait(&["--text", "Done", "--value", "Other"]).is_err(),
            "text + value in flag form"
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum WaitStateArg {
    Exists,
    Missing,
    Visible,
    Hidden,
    Enabled,
    Disabled,
    Focused,
    Value,
    Text,
    WindowOpen,
    WindowClosed,
    WindowFocused,
    Idle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum WaitFlagState {
    /// Window opens or control exists.
    Appear,
    /// Window closes or control disappears.
    Disappear,
    /// Window becomes the foreground window.
    Focus,
    /// Control becomes enabled.
    Enabled,
}

#[derive(Args)]
pub struct WaitArgs {
    /// Positional state (legacy form): exists|missing|visible|hidden|enabled|disabled|focused|value|text|window-open|window-closed|window-focused|idle.
    #[arg(value_enum)]
    pub state: Option<WaitStateArg>,
    /// Flag-style state: appear|disappear|focus (window) or appear|disappear|enabled (control).
    #[arg(long = "state", value_enum, conflicts_with = "state")]
    pub flag_state: Option<WaitFlagState>,
    /// Element ref/locator; for window/idle waits use --window/--process/--hwnd.
    #[command(flatten)]
    pub target: TargetArgs,
    /// Expected value/text for the `value` and `text` states.
    #[arg(long)]
    pub value: Option<String>,
    /// Succeed when UIA emits no structure/property/focus events for this many ms.
    #[arg(long)]
    pub idle_ms: Option<u64>,
    /// Maximum wait time in ms (default 10000, max 600000).
    #[arg(long)]
    pub timeout_ms: Option<u64>,
}

impl WaitArgs {
    pub fn request(&self) -> WinwrightResult<winwright_contracts::wait::WaitRequest> {
        use winwright_contracts::wait::{WaitRequest, WaitState};

        let invalid = |msg: &str| Err(WinwrightError::invalid(msg.to_owned()));
        let window_sel = self.target.scope.selector();
        let has_window = !window_sel.is_empty();
        let has_ref = self.target.reference.is_some();
        let has_locator = !self.target.locator.is_empty();
        let has_element = has_ref || has_locator;
        // An idle wait longer than the default timeout could never succeed: stretch the default
        // timeout to fit --idle-ms unless the caller set --timeout-ms explicitly.
        let default_timeout = match self.idle_ms {
            Some(idle) if self.state.is_none() && self.flag_state.is_none() => {
                idle.max(WaitRequest::DEFAULT_TIMEOUT_MS)
            }
            _ => WaitRequest::DEFAULT_TIMEOUT_MS,
        };
        let timeout_ms = Some(self.timeout_ms.unwrap_or(default_timeout));

        let req = match (self.state, self.flag_state) {
            // Legacy positional form (plus positional window-focused / idle).
            (Some(pos), None) => {
                let state = match pos {
                    WaitStateArg::Exists => WaitState::Exists,
                    WaitStateArg::Missing => WaitState::Missing,
                    WaitStateArg::Visible => WaitState::Visible,
                    WaitStateArg::Hidden => WaitState::Hidden,
                    WaitStateArg::Enabled => WaitState::Enabled,
                    WaitStateArg::Disabled => WaitState::Disabled,
                    WaitStateArg::Focused => WaitState::Focused,
                    WaitStateArg::Value => WaitState::Value,
                    WaitStateArg::Text => WaitState::Text,
                    WaitStateArg::WindowOpen => WaitState::WindowOpen,
                    WaitStateArg::WindowClosed => WaitState::WindowClosed,
                    WaitStateArg::WindowFocused => WaitState::WindowFocused,
                    WaitStateArg::Idle => WaitState::Idle,
                };
                if state == WaitState::Idle {
                    if has_element {
                        return invalid(
                            "idle waits are window- or desktop-scoped; remove ref/locator flags",
                        );
                    }
                    if self.target.scope.all_windows {
                        return invalid("cannot combine idle wait with --all-windows");
                    }
                    WaitRequest {
                        state,
                        reference: None,
                        locator: None,
                        scope: SnapshotTarget::Active,
                        window: has_window.then_some(window_sel),
                        value: None,
                        value_match: MatchMode::Exact,
                        idle_ms: self.idle_ms,
                        timeout_ms: self.timeout_ms,
                    }
                } else if state.is_window_state() {
                    if has_element {
                        return invalid(
                            "window waits take --window/--process/--hwnd only; remove ref/locator flags",
                        );
                    }
                    WaitRequest {
                        state,
                        reference: None,
                        locator: None,
                        scope: SnapshotTarget::Active,
                        window: Some(window_sel),
                        value: None,
                        value_match: self.target.locator.match_mode(),
                        idle_ms: self.idle_ms,
                        timeout_ms: self.timeout_ms,
                    }
                } else {
                    let target = self.target.target()?;
                    WaitRequest {
                        state,
                        reference: target.reference,
                        locator: target.locator,
                        scope: target.scope,
                        window: None,
                        value: self.value.clone(),
                        value_match: self.target.locator.match_mode(),
                        idle_ms: self.idle_ms,
                        timeout_ms: self.timeout_ms,
                    }
                }
            }
            // Flag-style --state appear|disappear|focus|enabled.
            (None, Some(flag)) => {
                if self.idle_ms.is_some() {
                    return invalid(
                        "cannot combine --idle-ms with --state; use --idle-ms alone (optionally with --window)",
                    );
                }
                if self.value.is_some() {
                    return invalid(
                        "cannot combine --value with --state; use --text <substring> or positional `value`/`text`",
                    );
                }
                match flag {
                    WaitFlagState::Focus => {
                        if has_element {
                            return invalid(
                                "--state focus waits for a window; remove ref/locator flags or use positional `focused` for a control",
                            );
                        }
                        if !has_window {
                            return invalid("--state focus needs --window, --process, or --hwnd");
                        }
                        WaitRequest {
                            state: WaitState::WindowFocused,
                            reference: None,
                            locator: None,
                            scope: SnapshotTarget::Active,
                            window: Some(window_sel),
                            value: None,
                            value_match: MatchMode::Exact,
                            idle_ms: None,
                            timeout_ms,
                        }
                    }
                    WaitFlagState::Enabled => {
                        if !has_element {
                            return invalid(
                                "--state enabled needs a control target (ref or --role/--name/--id/--label)",
                            );
                        }
                        let target = self.target.target()?;
                        WaitRequest {
                            state: WaitState::Enabled,
                            reference: target.reference,
                            locator: target.locator,
                            scope: target.scope,
                            window: None,
                            value: None,
                            value_match: self.target.locator.match_mode(),
                            idle_ms: None,
                            timeout_ms,
                        }
                    }
                    WaitFlagState::Appear | WaitFlagState::Disappear => {
                        if has_element {
                            let target = self.target.target()?;
                            WaitRequest {
                                state: if flag == WaitFlagState::Appear {
                                    WaitState::Exists
                                } else {
                                    WaitState::Missing
                                },
                                reference: target.reference,
                                locator: target.locator,
                                scope: target.scope,
                                window: None,
                                value: None,
                                value_match: self.target.locator.match_mode(),
                                idle_ms: None,
                                timeout_ms,
                            }
                        } else if has_window {
                            WaitRequest {
                                state: if flag == WaitFlagState::Appear {
                                    WaitState::WindowOpen
                                } else {
                                    WaitState::WindowClosed
                                },
                                reference: None,
                                locator: None,
                                scope: SnapshotTarget::Active,
                                window: Some(window_sel),
                                value: None,
                                value_match: MatchMode::Exact,
                                idle_ms: None,
                                timeout_ms,
                            }
                        } else {
                            return invalid(
                                "--state appear/disappear needs a window (--window/--process/--hwnd) or a control (--role/--name/--id/ref)",
                            );
                        }
                    }
                }
            }
            // Flag-style --idle-ms <ms> [--window <scope>].
            (None, None) if self.idle_ms.is_some() => {
                if has_element {
                    return invalid(
                        "--idle-ms waits for the UI to go quiet; remove ref/locator flags (use --window/--process/--hwnd to scope)",
                    );
                }
                if self.value.is_some() {
                    return invalid("cannot combine --idle-ms with --value");
                }
                if self.target.scope.all_windows {
                    return invalid("cannot combine --idle-ms with --all-windows");
                }
                WaitRequest {
                    state: WaitState::Idle,
                    reference: None,
                    locator: None,
                    scope: SnapshotTarget::Active,
                    window: has_window.then_some(window_sel),
                    value: None,
                    value_match: MatchMode::Exact,
                    idle_ms: self.idle_ms,
                    timeout_ms,
                }
            }
            // Flag-style [--window <scope>] --text <substring> (case-insensitive contains).
            (None, None) if self.target.locator.text.is_some() => {
                if self.value.is_some() {
                    return invalid(
                        "cannot combine --text with --value in flag-style wait; pass the substring to --text alone",
                    );
                }
                let text = self.target.locator.text.clone().expect("checked");
                let mut locator = self.target.locator.locator();
                if !self.target.locator.regex {
                    locator.match_mode = MatchMode::Contains;
                }
                let value_match = locator.match_mode;
                WaitRequest {
                    state: WaitState::Text,
                    reference: self.target.reference.clone(),
                    locator: if has_ref { None } else { Some(locator) },
                    scope: self.target.scope.target(),
                    window: None,
                    value: Some(text),
                    value_match,
                    idle_ms: None,
                    timeout_ms,
                }
            }
            (None, None) => {
                return invalid(
                    "specify a wait condition: --state appear|disappear|focus|enabled, --text <substring>, --idle-ms <ms>, or a positional state",
                );
            }
            (Some(_), Some(_)) => {
                return invalid("give either a positional state or --state, not both");
            }
        };
        req.validate().map_err(WinwrightError::invalid)?;
        Ok(req)
    }
}

#[derive(Args)]
pub struct ScreenshotArgs {
    /// Output file (.png or .jpg).
    #[arg(long, default_value = "winwright-screenshot.png")]
    pub out: PathBuf,
    #[command(flatten)]
    pub scope: ScopeArgs,
    /// Monitor index (see --json output of a desktop capture for bounds).
    #[arg(long, conflicts_with_all = ["window", "process", "hwnd", "region", "desktop"])]
    pub monitor: Option<u32>,
    /// Physical desktop region X,Y,WIDTH,HEIGHT.
    #[arg(
        long,
        value_parser = parse_region,
        allow_hyphen_values = true,
        conflicts_with_all = ["window", "process", "hwnd", "desktop"]
    )]
    pub region: Option<winwright_contracts::geometry::PhysicalRect>,
    /// Every monitor composed into one image.
    #[arg(long, conflicts_with_all = ["window", "process", "hwnd"])]
    pub desktop: bool,
    #[arg(long, default_value_t = 85)]
    pub quality: u8,
}

impl ScreenshotArgs {
    pub fn request(&self) -> WinwrightResult<winwright_contracts::capture::ScreenshotRequest> {
        use winwright_contracts::capture::{ImageFormat, ScreenshotRequest, ScreenshotTarget};
        if self.scope.all_windows {
            return Err(WinwrightError::invalid(
                "screenshot takes one window; use --desktop for every monitor",
            ));
        }
        let selector = self.scope.selector();
        let target = if let Some(m) = self.monitor {
            ScreenshotTarget::Monitor(m)
        } else if let Some(r) = self.region {
            ScreenshotTarget::Region(r)
        } else if self.desktop {
            ScreenshotTarget::Desktop
        } else if !selector.is_empty() {
            ScreenshotTarget::Window(selector)
        } else {
            ScreenshotTarget::Active
        };
        let jpeg = self
            .out
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"));
        Ok(ScreenshotRequest {
            target,
            format: if jpeg {
                ImageFormat::Jpeg
            } else {
                ImageFormat::Png
            },
            quality: Some(self.quality),
            fit: false,
            marks: false,
        })
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum MouseButtonArg {
    Left,
    Right,
    Middle,
}

impl From<MouseButtonArg> for winwright_contracts::input::MouseButton {
    fn from(b: MouseButtonArg) -> Self {
        match b {
            MouseButtonArg::Left => Self::Left,
            MouseButtonArg::Right => Self::Right,
            MouseButtonArg::Middle => Self::Middle,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum MouseOpArg {
    Move,
    Click,
    Drag,
    Scroll,
}

fn unscale_coord(v: i32, scale: Option<f64>) -> WinwrightResult<i32> {
    let s = match scale {
        None => 1.0,
        Some(s) if s.is_finite() && s > 0.0 && s <= 1.0 => s,
        Some(s) => {
            return Err(WinwrightError::invalid(format!(
                "scale {s} must be in (0, 1]"
            )));
        }
    };
    let scaled = (f64::from(v) / s).round();
    if !scaled.is_finite() || scaled < f64::from(i32::MIN) || scaled > f64::from(i32::MAX) {
        return Err(WinwrightError::invalid(format!(
            "coordinate {v} with scale {s} is out of range"
        )));
    }
    Ok(scaled as i32)
}

fn screen_point(
    x: i32,
    y: i32,
    window: &Option<String>,
    scale: Option<f64>,
) -> WinwrightResult<winwright_contracts::action::ScreenPoint> {
    Ok(winwright_contracts::action::ScreenPoint {
        x: unscale_coord(x, scale)?,
        y: unscale_coord(y, scale)?,
        window: window.as_ref().map(|title| WindowSelector {
            title: Some(title.clone()),
            ..Default::default()
        }),
    })
}

#[derive(Args)]
pub struct HoverArgs {
    #[arg(long, allow_hyphen_values = true)]
    pub x: i32,
    #[arg(long, allow_hyphen_values = true)]
    pub y: i32,
    /// Title (substring) of the window x/y are relative to.
    #[arg(long)]
    pub window: Option<String>,
    /// Scale reported by a scaled-down screenshot (in (0, 1]).
    #[arg(long)]
    pub scale: Option<f64>,
}

impl HoverArgs {
    pub fn action(&self) -> WinwrightResult<winwright_contracts::action::DesktopAction> {
        Ok(winwright_contracts::action::DesktopAction::MoveMouse {
            at: screen_point(self.x, self.y, &self.window, self.scale)?,
        })
    }
}

#[derive(Args)]
pub struct DragArgs {
    #[arg(long, allow_hyphen_values = true)]
    pub x: i32,
    #[arg(long, allow_hyphen_values = true)]
    pub y: i32,
    #[arg(long, allow_hyphen_values = true)]
    pub to_x: i32,
    #[arg(long, allow_hyphen_values = true)]
    pub to_y: i32,
    /// Title (substring) of the window coordinates are relative to.
    #[arg(long)]
    pub window: Option<String>,
    /// Scale reported by a scaled-down screenshot (in (0, 1]).
    #[arg(long)]
    pub scale: Option<f64>,
    #[arg(long, value_enum, default_value = "left")]
    pub button: MouseButtonArg,
}

impl DragArgs {
    pub fn action(&self) -> WinwrightResult<winwright_contracts::action::DesktopAction> {
        Ok(winwright_contracts::action::DesktopAction::Drag {
            from: screen_point(self.x, self.y, &self.window, self.scale)?,
            to: screen_point(self.to_x, self.to_y, &self.window, self.scale)?,
            button: self.button.into(),
        })
    }
}

#[derive(Args)]
pub struct MouseArgs {
    #[arg(value_enum)]
    pub action: MouseOpArg,
    #[arg(long, allow_hyphen_values = true)]
    pub x: i32,
    #[arg(long, allow_hyphen_values = true)]
    pub y: i32,
    /// Drag end X (required for `drag`).
    #[arg(long, allow_hyphen_values = true)]
    pub to_x: Option<i32>,
    /// Drag end Y (required for `drag`).
    #[arg(long, allow_hyphen_values = true)]
    pub to_y: Option<i32>,
    /// Title (substring) of the window coordinates are relative to.
    #[arg(long)]
    pub window: Option<String>,
    /// Scale reported by a scaled-down screenshot (in (0, 1]).
    #[arg(long)]
    pub scale: Option<f64>,
    #[arg(long, value_enum, default_value = "left")]
    pub button: MouseButtonArg,
    #[arg(long)]
    pub double: bool,
    #[arg(long, value_enum, default_value = "down")]
    pub direction: Direction,
    #[arg(long, default_value_t = 3)]
    pub amount: u32,
}

impl MouseArgs {
    pub fn action(&self) -> WinwrightResult<winwright_contracts::action::DesktopAction> {
        use winwright_contracts::action::DesktopAction;
        let at = screen_point(self.x, self.y, &self.window, self.scale)?;
        Ok(match self.action {
            MouseOpArg::Move => DesktopAction::MoveMouse { at },
            MouseOpArg::Click => DesktopAction::ClickAt {
                at,
                button: self.button.into(),
                click_count: if self.double { 2 } else { 1 },
            },
            MouseOpArg::Drag => match (self.to_x, self.to_y) {
                (Some(to_x), Some(to_y)) => DesktopAction::Drag {
                    from: at,
                    to: screen_point(to_x, to_y, &self.window, self.scale)?,
                    button: self.button.into(),
                },
                _ => {
                    return Err(WinwrightError::invalid(
                        "mouse drag needs --to-x and --to-y",
                    ));
                }
            },
            MouseOpArg::Scroll => DesktopAction::ScrollAt {
                at,
                direction: self.direction.into(),
                amount: self.amount,
            },
        })
    }
}

#[derive(Args)]
pub struct OcrArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,
    /// Monitor index.
    #[arg(long, conflicts_with_all = ["window", "process", "hwnd", "region", "desktop"])]
    pub monitor: Option<u32>,
    /// Physical desktop region X,Y,WIDTH,HEIGHT.
    #[arg(
        long,
        value_parser = parse_region,
        allow_hyphen_values = true,
        conflicts_with_all = ["window", "process", "hwnd", "desktop"]
    )]
    pub region: Option<winwright_contracts::geometry::PhysicalRect>,
    /// Every monitor composed into one image.
    #[arg(long, conflicts_with_all = ["window", "process", "hwnd"])]
    pub desktop: bool,
    /// Return only matching words/lines (case-insensitive) with click screen coordinates.
    #[arg(long)]
    pub find: Option<String>,
}

impl OcrArgs {
    pub fn target(&self) -> WinwrightResult<winwright_contracts::capture::ScreenshotTarget> {
        use winwright_contracts::capture::ScreenshotTarget;
        if self.scope.all_windows {
            return Err(WinwrightError::invalid(
                "ocr takes one window; use --desktop for every monitor",
            ));
        }
        let selector = self.scope.selector();
        Ok(if let Some(m) = self.monitor {
            ScreenshotTarget::Monitor(m)
        } else if let Some(r) = self.region {
            ScreenshotTarget::Region(r)
        } else if self.desktop {
            ScreenshotTarget::Desktop
        } else if !selector.is_empty() {
            ScreenshotTarget::Window(selector)
        } else {
            ScreenshotTarget::Active
        })
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum OverlayStyleArg {
    Highlight,
    Arrow,
    ClickMarker,
}

#[derive(Args)]
pub struct HighlightArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Text shown next to the highlight (e.g. "Click this").
    #[arg(long)]
    pub caption: Option<String>,
    #[arg(long, value_enum, default_value = "highlight")]
    pub style: OverlayStyleArg,
    /// How long to keep it on screen; this command waits that long before exiting.
    #[arg(long, default_value_t = 3000)]
    pub duration_ms: u64,
}

#[derive(Args)]
pub struct LaunchArgs {
    /// Executable, shell URI (ms-settings:display), or folder/file path.
    pub app: String,
    /// Arguments passed to an executable.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

fn parse_region(s: &str) -> Result<winwright_contracts::geometry::PhysicalRect, String> {
    let parts: Vec<i32> = s
        .split(',')
        .map(|p| p.trim().parse::<i32>().map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    let [x, y, w, h] = parts[..] else {
        return Err("expected X,Y,WIDTH,HEIGHT".into());
    };
    if w <= 0 || h <= 0 {
        return Err("width and height must be positive".into());
    }
    let (Some(right), Some(bottom)) = (x.checked_add(w), y.checked_add(h)) else {
        return Err("region extends past the coordinate range".into());
    };
    Ok(winwright_contracts::geometry::PhysicalRect::new(
        x, y, right, bottom,
    ))
}
