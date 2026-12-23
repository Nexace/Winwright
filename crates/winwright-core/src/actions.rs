//! Semantic action resolver (spec §11, §14, §33): resolve -> validate -> policy -> choose the
//! least invasive method -> execute -> verify -> report. Physical input only when UIA cannot.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use winwright_contracts::action::{
    ActionMethod, ActionResult, DesktopAction, ScreenPoint, ScrollDirection, WindowAction,
    WindowVisualState,
};
use winwright_contracts::backend::{
    InspectTarget, OperationContext, ScrollAmount, TreeRoot, UiActionOutcome, UiNode,
    UiPatternAction, UiProps, UiTreeRequest,
};
use winwright_contracts::capture::{CaptureRequest, CaptureTarget, ImageFormat};
use winwright_contracts::element::{ControlRole, ExpandState, ToggleState, UiPattern};
use winwright_contracts::geometry::{PhysicalPoint, PhysicalRect};
use winwright_contracts::input::{InputBackend, Key, MouseButton, validate_chord};
use winwright_contracts::security::{ActionRisk, Capability, ProposedAction, TargetSummary};

/// One-line description shown in confirmation dialogs (never includes typed text).
/// `focused` names the element untargeted keys reach, when known.
fn describe(
    action: &DesktopAction,
    target: Option<&Resolved>,
    focused: Option<&UiProps>,
) -> String {
    let on = match (target, focused) {
        (Some(r), _) => r.label(),
        (None, Some(p)) => format!("{} (focused)", p.label()),
        (None, None) => "the focused window".to_owned(),
    };
    match action {
        DesktopAction::Click { click_count, .. } if *click_count > 1 => {
            format!("Double-click {on}")
        }
        DesktopAction::Click { .. } => format!("Click {on}"),
        DesktopAction::Fill { text, .. } => {
            format!("Enter {} characters into {on}", text.chars().count())
        }
        DesktopAction::TypeText { text, .. } => {
            format!("Type {} characters into {on}", text.chars().count())
        }
        DesktopAction::Focus { .. } => format!("Focus {on}"),
        DesktopAction::Select {
            option: Some(o), ..
        } => format!("Select {o:?} in {on}"),
        DesktopAction::Select { option: None, .. } => format!("Select {on}"),
        DesktopAction::Check { .. } => format!("Check {on}"),
        DesktopAction::Uncheck { .. } => format!("Uncheck {on}"),
        DesktopAction::Toggle { .. } => format!("Toggle {on}"),
        DesktopAction::Expand { .. } => format!("Expand {on}"),
        DesktopAction::Collapse { .. } => format!("Collapse {on}"),
        DesktopAction::Scroll { .. } | DesktopAction::ScrollIntoView { .. } => {
            format!("Scroll {on}")
        }
        DesktopAction::Press { keys, .. } => {
            let chord: Vec<String> = keys.iter().map(ToString::to_string).collect();
            format!("Press {} in {on}", chord.join("+"))
        }
        DesktopAction::ReadText { .. } => format!("Read text of {on}"),
        DesktopAction::MoveMouse { .. } => format!("Move the mouse pointer over {on}"),
        // `focused` is what the click acts on: the button around an icon, say.
        DesktopAction::ClickAt {
            button,
            click_count,
            ..
        } => {
            let verb = match (button, click_count) {
                (_, 2..) => "Double-click",
                (MouseButton::Right, _) => "Right-click",
                _ => "Click",
            };
            let what = focused.map_or(on, UiProps::label);
            format!("{verb} {what} (by screen position)")
        }
        DesktopAction::Drag { .. } => format!(
            "Drag from {on} to {}",
            focused.map_or_else(|| "a point".to_owned(), UiProps::label)
        ),
        DesktopAction::ScrollAt { .. } => format!("Scroll {on} with the mouse wheel"),
    }
}
use winwright_contracts::snapshot::SnapshotTarget;
use winwright_contracts::window::WindowInfo;
use winwright_contracts::{WinwrightError, WinwrightResult};
use winwright_security::{
    classify_activation, classify_submit, command_capability, console_capability, is_affirmative,
    is_launcher, is_sensitive, is_terminal_field, opened_capability, redacted_value, stricter,
};

use crate::engine::Engine;
use crate::find::{Resolved, all_keys};
use crate::session::Session;

/// How long an action may take to show an observable effect before we report "unverified".
/// Time for an action: typing waits for each keystroke to show, so text gets time per character
/// on top of the usual budget (at most two minutes).
fn action_timeout(base: Duration, action: &DesktopAction) -> Duration {
    const PER_CHAR: Duration = Duration::from_millis(40);
    const MAX: Duration = Duration::from_secs(120);
    let chars = match action {
        DesktopAction::TypeText { text, .. } | DesktopAction::Fill { text, .. } => {
            text.chars().count()
        }
        _ => 0,
    };
    (base + PER_CHAR * u32::try_from(chars).unwrap_or(u32::MAX)).min(MAX.max(base))
}

const SETTLE: Duration = Duration::from_millis(200);
const SETTLE_POLL: Duration = Duration::from_millis(15);
const MAX_TEXT_CHARS: usize = 10_000;
const CLIPBOARD_PASTE_MIN_CHARS: usize = 32;

/// True when `fill` should prefer clipboard paste over per-character `SendInput`: long,
/// multiline, or non-ASCII text, unless the target is sensitive and clipboard secrets are blocked.
fn should_clipboard_paste(text: &str, sensitive: bool, allow_clipboard_secrets: bool) -> bool {
    if sensitive && !allow_clipboard_secrets {
        return false;
    }
    !text.is_empty()
        && (text.chars().count() > CLIPBOARD_PASTE_MIN_CHARS
            || text.contains(['\n', '\r'])
            || !text.is_ascii())
}

/// Benign OS window-management chords (snap / maximize / minimize).
fn is_benign_win_chord(keys: &[Key]) -> bool {
    matches!(
        keys,
        [Key::Win, Key::Left | Key::Right | Key::Up | Key::Down]
    )
}

/// Office/Ribbon keytip popups (e.g. `NetUIHWND`, `"O\u{200c}"`, tiny owned tooltips) that
/// should not pollute `opened_windows` / `closed_windows`.
fn is_transient_keytip(w: &WindowInfo) -> bool {
    if w.class_name.eq_ignore_ascii_case("NetUIHWND")
        || w.class_name.to_ascii_lowercase().starts_with("netui")
    {
        return true;
    }
    let has_zw = w.title.chars().any(|c| {
        matches!(
            c,
            '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}'
        )
    });
    if has_zw {
        let visible_len = winwright_contracts::window::normalize_title(&w.title)
            .chars()
            .count();
        if visible_len <= 2 {
            return true;
        }
    }
    !w.minimized
        && w.owner_hwnd.is_some()
        && w.bounds.width() > 0
        && w.bounds.width() <= 60
        && w.bounds.height() > 0
        && w.bounds.height() <= 40
}

/// Outcome of one dispatch before window/focus evidence is attached.
struct Step {
    method: ActionMethod,
    verified: bool,
    after: Option<UiProps>,
    text: Option<String>,
    warnings: Vec<String>,
    /// The exact state the target must reach; re-checked briefly because some providers
    /// (Win32 radio buttons, list boxes) update a moment after the call returns.
    expect: Option<Expect>,
    /// The target as this step left it just before its input (e.g. after focusing it), so the
    /// step's own preparation is never mistaken for an effect of the action.
    baseline: Option<UiProps>,
}

impl Step {
    fn new(method: ActionMethod) -> Self {
        Self {
            method,
            verified: false,
            after: None,
            text: None,
            warnings: Vec::new(),
            expect: None,
            baseline: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Expect {
    Selected,
    ToggleChangedFrom(Option<ToggleState>),
    Expand(ExpandState),
    Visible,
    /// What a combo box shows (trimmed, ASCII case-insensitive).
    Value(String),
    /// The field's exact value after a keyboard fill.
    ExactValue(String),
    /// Typed text arrived: the value changed and now contains it.
    Typed {
        before: Option<String>,
        text: String,
    },
}

impl Expect {
    fn met(&self, p: &UiProps) -> bool {
        match self {
            Self::Selected => p.selected == Some(true),
            Self::ToggleChangedFrom(before) => {
                p.toggle_state.is_some() && p.toggle_state != *before
            }
            Self::Expand(e) => p.expand_state == Some(*e),
            Self::Visible => !p.offscreen,
            Self::Value(v) => p
                .value
                .as_deref()
                .is_some_and(|x| x.trim().eq_ignore_ascii_case(v)),
            Self::ExactValue(v) => p
                .value
                .as_deref()
                .is_some_and(|x| line_breaks_as_newlines(x) == line_breaks_as_newlines(v)),
            Self::Typed { before, text } => {
                let want = line_breaks_as_newlines(text);
                p.value != *before
                    && p.value
                        .as_deref()
                        .is_some_and(|v| line_breaks_as_newlines(v).contains(want.as_str()))
            }
        }
    }
}

type WindowSet = HashMap<u64, String>;

fn window_label(title: &str, process: &str) -> String {
    if process.is_empty() {
        format!("{title:?}")
    } else {
        format!("{title:?} ({process})")
    }
}

/// Short, redacted state summary for `ActionResult.after`.
fn summarize(p: &UiProps) -> Option<String> {
    let mut parts = Vec::new();
    match p.toggle_state {
        Some(ToggleState::On) => parts.push("checked".to_owned()),
        Some(ToggleState::Off) => parts.push("unchecked".to_owned()),
        Some(ToggleState::Indeterminate) => parts.push("mixed".to_owned()),
        None => {}
    }
    match p.expand_state {
        Some(ExpandState::Expanded) => parts.push("expanded".to_owned()),
        Some(ExpandState::Collapsed) => parts.push("collapsed".to_owned()),
        _ => {}
    }
    if p.selected == Some(true) {
        parts.push("selected".to_owned());
    }
    if let Some(v) = redacted_value(p) {
        let short: String = v.chars().take(80).collect();
        parts.push(format!("value={short:?}"));
    }
    if p.focused {
        parts.push("focused".to_owned());
    }
    if !p.enabled {
        parts.push("disabled".to_owned());
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Observable differences worth calling a state change.
fn changed(before: &UiProps, after: &UiProps) -> bool {
    before.name != after.name
        || before.enabled != after.enabled
        || before.toggle_state != after.toggle_state
        || before.expand_state != after.expand_state
        || before.selected != after.selected
        || before.value != after.value
        || before.focused != after.focused
        || before.offscreen != after.offscreen
        || before.bounds != after.bounds
}

fn ensure_enabled(r: &Resolved) -> WinwrightResult<()> {
    if r.props.enabled {
        Ok(())
    } else {
        Err(WinwrightError::invalid(format!(
            "{} is disabled",
            r.label()
        )))
    }
}

/// Text fields, where Delete edits text instead of deleting the item.
fn is_text_input(p: &UiProps) -> bool {
    matches!(p.role, ControlRole::Edit | ControlRole::Document)
        || (p.has_pattern(UiPattern::Value) && p.value_read_only == Some(false))
}

/// Risk of Enter reaching `receiver`: it activates a control, and submits a text field (in a
/// message box, that sends the message).
fn enter_risk(receiver: Option<&UiProps>) -> ActionRisk {
    receiver.map_or(ActionRisk::Normal, |p| {
        if is_text_input(p) {
            classify_submit(&p.name, &p.automation_id)
        } else {
            classify_activation(&p.name, &p.automation_id)
        }
    })
}

/// Typed `\n` and `\r` are Enter presses and `\t` is Tab (winwright-input), so typed text can
/// submit the field it goes into or, after a Tab, whatever control has focus by then.
fn typed_risk(text: &str, receiver: Option<&UiProps>) -> ActionRisk {
    match text.rfind(['\n', '\r']) {
        None => ActionRisk::Normal,
        Some(last_enter) if text[..last_enter].contains('\t') => ActionRisk::Sensitive,
        Some(_) => enter_risk(receiver),
    }
}

/// Documents longer than this are not read back to check typing.
const DOCUMENT_COMPARE_CHARS: u32 = 200_000;
/// Longest wait for a document to show one typed keystroke before typing stops there.
const KEYSTROKE_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
/// Pause between reads of a document while waiting for a keystroke.
const KEYSTROKE_POLL: std::time::Duration = std::time::Duration::from_millis(5);

/// Marks `step` unverified: the text stopped changing after `done` of the keystrokes of `text`.
fn stalled_warning(step: &mut Step, done: usize, text: &str) {
    step.verified = false;
    step.warnings.push(format!(
        "the text stopped changing after {done} of {} keystrokes, so typing stopped there: read \
         it with desktop_read_text before typing the rest",
        keystrokes(text).len()
    ));
}

/// `text` as single keystrokes: one character each, with `\r\n` together (one Enter).
fn keystrokes(text: &str) -> Vec<&str> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let len = if rest.starts_with("\r\n") {
            2
        } else {
            c.len_utf8()
        };
        let (stroke, tail) = rest.split_at(len);
        out.push(stroke);
        rest = tail;
    }
    out
}

/// `\r\n` and `\r` (how rich edit controls store line breaks) as `\n`.
fn line_breaks_as_newlines(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\u{00A0}', " ")
}

/// Computes a click point guaranteed to fall inside the intersection of `bounds` with all
/// supplied `visible_areas` (virtual screen and/or window bounds). Returns `None` if the
/// element has no visible intersection at all.
fn visible_click_point(
    candidate: Option<PhysicalPoint>,
    bounds: Option<PhysicalRect>,
    visible_areas: &[PhysicalRect],
) -> Option<PhysicalPoint> {
    let mut visible = bounds;
    for area in visible_areas.iter().filter(|a| !a.is_empty()) {
        if let Some(current) = visible {
            visible = current.intersection(area);
            visible?;
        } else {
            visible = Some(*area);
        }
    }
    if let Some(p) = candidate
        && (visible.is_none() || visible.is_some_and(|v| v.contains(p)))
    {
        return Some(p);
    }
    if let Some(v) = visible {
        return Some(v.center());
    }
    candidate.or_else(|| bounds.map(|b| b.center()))
}

/// Checks whether a point hit landed on `target` or one of its descendants. When `runtime_id`
/// is empty, falls back to matching stable element properties and post-scroll bounds.
fn hit_matches_target(
    target: &UiProps,
    target_bounds: Option<PhysicalRect>,
    hit: &UiProps,
    ancestors: &[UiProps],
) -> bool {
    if !target.runtime_id.is_empty() {
        return hit.runtime_id == target.runtime_id
            || ancestors.iter().any(|a| a.runtime_id == target.runtime_id);
    }
    let same = |p: &UiProps| {
        p.process_id == target.process_id
            && p.control_type_id == target.control_type_id
            && p.automation_id == target.automation_id
            && p.class_name == target.class_name
            && p.name == target.name
            && p.bounds == target_bounds
    };
    same(hit) || ancestors.iter().any(same)
}

/// Whether typed `text` arrived in a document that read `before` and now reads `after`: the
/// document holds it and grew by exactly its length, or holds only it (typing replaced a
/// selection). Typing that went elsewhere, was garbled, or landed twice fails.
fn arrived(before: &str, after: &str, text: &str) -> bool {
    let before = line_breaks_as_newlines(before);
    let after = line_breaks_as_newlines(after);
    let text = line_breaks_as_newlines(text);
    let len = |s: &str| s.chars().count();
    after.contains(text.as_str())
        && (len(&after) == len(&before) + len(&text) || after.trim_end_matches('\n') == text)
}

/// The lines typed text submits, one per line break; text after the last break is only typed.
/// The first line is judged both alone (typing replaced a selected value, as in an address bar)
/// and after the field's current value.
fn submitted_lines(value: Option<&str>, text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text.split(['\n', '\r']).map(str::to_owned).collect();
    lines.pop();
    if let (Some(first), Some(value)) = (lines.first(), value.filter(|v| !v.is_empty())) {
        let joined = format!("{value}{first}");
        lines.push(joined);
    }
    lines
}

/// The innermost dialog (`ControlRole::Dialog`) around the element with `runtime_id` in the
/// tree under `node`; `None` when it is in none, or not in the tree.
fn dialog_around<'a>(
    node: &'a UiNode,
    runtime_id: &[i32],
    outer: Option<&'a UiNode>,
) -> Option<&'a UiNode> {
    if runtime_id.is_empty() {
        return None;
    }
    let around = if node.props.role == ControlRole::Dialog {
        Some(node)
    } else {
        outer
    };
    if node.props.runtime_id == runtime_id {
        return around;
    }
    node.children
        .iter()
        .find_map(|c| dialog_around(c, runtime_id, around))
}

/// Win32 list boxes and tab controls change their selection through UI Automation without
/// telling their app (no LBN_SELCHANGE or TCN_SELCHANGE), so the app never reacts: their items
/// are clicked for real, as a person would. Drop-down lists keep their own path.
fn selects_by_click(p: &UiProps) -> bool {
    p.framework_id.eq_ignore_ascii_case("Win32")
        && matches!(p.role, ControlRole::ListItem | ControlRole::TabItem)
}

/// Where a mouse action lands, past the element under its first point.
struct Pointer {
    /// Screen points in order: one, or a drag's start and end.
    points: Vec<PhysicalPoint>,
    /// What a click acts on (the element under the point or its nearest clickable ancestor),
    /// or for a drag the element at the drop point.
    beneath: UiProps,
}

/// How long a drag takes from press to release.
const DRAG_DURATION: Duration = Duration::from_millis(300);

/// What a click on `hit` acts on: the element itself or its nearest ancestor that responds to
/// clicks, so an icon inside a "Delete" button counts as the button. `ancestors` run outermost
/// first.
fn clicked_element<'a>(hit: &'a UiProps, ancestors: &'a [UiProps]) -> &'a UiProps {
    let acts_on_clicks = |p: &UiProps| {
        [
            UiPattern::Invoke,
            UiPattern::Toggle,
            UiPattern::SelectionItem,
            UiPattern::ExpandCollapse,
        ]
        .into_iter()
        .any(|pattern| p.has_pattern(pattern))
            || matches!(
                p.role,
                ControlRole::Button
                    | ControlRole::CheckBox
                    | ControlRole::Link
                    | ControlRole::ListItem
                    | ControlRole::MenuItem
                    | ControlRole::RadioButton
                    | ControlRole::SplitButton
                    | ControlRole::TabItem
                    | ControlRole::TreeItem
            )
    };
    std::iter::once(hit)
        .chain(ancestors.iter().rev())
        .find(|p| acts_on_clicks(p))
        .unwrap_or(hit)
}

/// Dragging in Explorer or on the desktop moves files, and onto the Recycle Bin deletes them.
fn drag_risk(from_process: &str, to_process: &str) -> ActionRisk {
    if [from_process, to_process]
        .iter()
        .any(|p| p.eq_ignore_ascii_case("explorer.exe"))
    {
        ActionRisk::Destructive
    } else {
        ActionRisk::Normal
    }
}

/// What saying yes to a dialog does: the risk of what it asks, and the command it runs (the
/// Run box).
#[derive(Clone, Copy)]
struct DialogAnswer {
    risk: ActionRisk,
    command: Option<Capability>,
}

/// Window edges beyond this are refused; real virtual desktops are far smaller.
const MAX_WINDOW_COORD: i64 = 1 << 20;

/// Validated window bounds from a position and size (model input: never overflow or invert).
fn window_rect(left: i32, top: i32, width: i64, height: i64) -> WinwrightResult<PhysicalRect> {
    let (l, t) = (i64::from(left), i64::from(top));
    let (r, b) = (l + width, t + height);
    if width <= 0 || height <= 0 || [l, t, r, b].iter().any(|v| v.abs() > MAX_WINDOW_COORD) {
        return Err(WinwrightError::invalid(format!(
            "window bounds at {left},{top} sized {width}x{height} are out of range"
        )));
    }
    // In range of i32 by the check above.
    Ok(PhysicalRect::new(left, top, r as i32, b as i32))
}

fn require(r: &Resolved, pattern: UiPattern) -> WinwrightResult<()> {
    if r.props.has_pattern(pattern) {
        Ok(())
    } else {
        Err(WinwrightError::UnsupportedPattern {
            element: r.label(),
            pattern: format!("{pattern:?}"),
        })
    }
}

impl Engine {
    fn input(&self) -> WinwrightResult<&dyn InputBackend> {
        self.input
            .as_deref()
            .ok_or_else(|| WinwrightError::BackendUnavailable {
                backend: "input".into(),
                reason: "physical input is not enabled in this engine".into(),
            })
    }

    /// Top-level windows, without Winwright's own or Office/Ribbon keytip popups.
    fn window_set(&self) -> WindowSet {
        self.windows
            .list_windows()
            .map(|ws| {
                ws.into_iter()
                    .filter(|w| {
                        !w.process_name.eq_ignore_ascii_case("winwright.exe")
                            && !is_transient_keytip(w)
                    })
                    .map(|w| (w.hwnd, window_label(&w.title, &w.process_name)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Risk of what a dialog asks when the action says yes to it ("Delete 3 files?", then
    /// "Yes"): its title and text, never its other buttons. Only owned windows and standard
    /// dialogs count, so unrelated text in a main window cannot make "OK" look risky. In the
    /// Run box and Task Manager's "Create new task", OK runs the typed command, so its fields
    /// are judged as a command line. `None` when the action does not answer a dialog.
    async fn dialog_risk(
        &self,
        action: &DesktopAction,
        target: Option<&Resolved>,
        focused: Option<&UiProps>,
        ctx: &OperationContext,
    ) -> Option<DialogAnswer> {
        let activates = match action {
            DesktopAction::Click { .. } | DesktopAction::ClickAt { .. } => true,
            DesktopAction::Press { keys, .. } => {
                keys.iter().any(|k| matches!(k, Key::Enter | Key::Space))
            }
            _ => false,
        };
        // A click by position answers with the button around the point, not the label in it.
        let receiver = match action {
            DesktopAction::ClickAt { .. } => focused.or(target.map(|r| &r.props)),
            _ => target.map(|r| &r.props).or(focused),
        };
        // Y, N, or Alt+Y outside a text field press the dialog button with that mnemonic.
        let in_text = focused.is_some_and(|p| {
            matches!(
                p.role,
                ControlRole::Edit | ControlRole::Document | ControlRole::ComboBox
            )
        });
        let mnemonic = match action {
            DesktopAction::Press { keys, .. } => {
                !in_text
                    && keys
                        .iter()
                        .any(|k| matches!(k, Key::Char(c) if c.is_ascii_alphabetic()))
                    && !keys.iter().any(|k| matches!(k, Key::Ctrl | Key::Win))
            }
            _ => false,
        };
        let answers = activates && receiver.is_some_and(|p| is_affirmative(&p.name));
        if !answers && !mnemonic {
            return None;
        }
        let window = match target {
            Some(r) => r.window.and_then(|w| self.windows.window(w).ok().flatten()),
            None => self.windows.foreground_window().ok().flatten(),
        }?;
        // A separate dialog window, or a dialog drawn inside the app's window (WinUI's
        // ContentDialog, web modals), found around the button in the window's tree.
        let separate = window.owner_hwnd.is_some() || window.class_name == "#32770";
        let receiver_id = receiver.map(|p| p.runtime_id.clone()).unwrap_or_default();
        let mut text = Vec::new();
        let mut fields = Vec::new();
        let request = UiTreeRequest {
            root: TreeRoot::Window(window.hwnd),
            max_depth: if separate { 6 } else { 16 },
            max_nodes: if separate { 300 } else { 1_500 },
            max_children: 100,
            include_offscreen: false,
        };
        fn walk(n: &UiNode, text: &mut Vec<String>, fields: &mut Vec<String>) {
            match n.props.role {
                ControlRole::Text => text.push(n.props.name.clone()),
                ControlRole::Edit | ControlRole::ComboBox => fields.extend(n.props.value.clone()),
                _ => {}
            }
            for c in &n.children {
                walk(c, text, fields);
            }
        }
        match self.uia.capture_tree(request, ctx).await {
            Ok(tree) => {
                let scope = if separate {
                    text.push(window.title.clone());
                    Some(&tree.root)
                } else {
                    // Only dialogs inside the window: unrelated text in a main window (even one
                    // flagged as a dialog) must not make "OK" look risky.
                    tree.root
                        .children
                        .iter()
                        .find_map(|c| dialog_around(c, &receiver_id, None))
                };
                if let Some(dialog) = scope {
                    if !separate {
                        text.push(dialog.props.name.clone());
                    }
                    walk(dialog, &mut text, &mut fields);
                }
                let found = scope.is_some();
                let mut keys = Vec::new();
                all_keys(&tree.root, &mut keys);
                self.release(keys).await;
                if !found {
                    // A modal deep in a web app's tree, beyond the search's reach: judge it by
                    // the name of the dialog around the button, often its question.
                    text.push(self.dialog_ancestor_name(target, ctx).await?);
                }
            }
            // Without the tree a dialog window's title still says a lot ("Delete File").
            Err(_) if separate => text.push(window.title.clone()),
            Err(_) => return None,
        }
        let command = is_launcher(&window.process_name)
            .then(|| {
                fields
                    .iter()
                    .map(|f| command_capability(f))
                    .fold(Capability::ProcessLaunch, stricter)
            })
            .filter(|c| matches!(c, Capability::Shell | Capability::PowerShell));
        Some(DialogAnswer {
            risk: classify_activation(&text.join("\n"), ""),
            command,
        })
    }

    /// The name of the nearest dialog around `target` (or the focused element).
    async fn dialog_ancestor_name(
        &self,
        target: Option<&Resolved>,
        ctx: &OperationContext,
    ) -> Option<String> {
        let inspected = match target {
            Some(r) => self.uia.inspect(InspectTarget::Element(r.key), ctx).await,
            None => self.uia.inspect(InspectTarget::Focused, ctx).await,
        }
        .ok()?;
        if target.is_none_or(|r| r.key != inspected.key) {
            self.release(vec![inspected.key]).await;
        }
        inspected
            .ancestors
            .iter()
            .rev()
            .find(|a| a.role == ControlRole::Dialog && !a.name.trim().is_empty())
            .map(|a| a.name.clone())
    }

    /// `focused` is the element keys without a target would reach; `dialog` is what an
    /// affirmative button's dialog asks or runs.
    fn proposed(
        &self,
        action: &DesktopAction,
        target: Option<&Resolved>,
        focused: Option<&UiProps>,
        dialog: Option<DialogAnswer>,
    ) -> ProposedAction {
        let summary = target
            .map(|r| TargetSummary {
                process: Some(self.windows.process_name(r.props.process_id))
                    .filter(|p| !p.is_empty()),
                window: r
                    .window
                    .and_then(|w| self.windows.window(w).ok().flatten())
                    .map(|w| w.title),
                role: Some(r.props.role.as_str().to_owned()),
                name: Some(r.props.name.clone()).filter(|n| !n.is_empty()),
            })
            .or_else(|| {
                focused.map(|p| TargetSummary {
                    process: Some(self.windows.process_name(p.process_id))
                        .filter(|p| !p.is_empty()),
                    window: None,
                    role: Some(p.role.as_str().to_owned()),
                    name: Some(p.name.clone()).filter(|n| !n.is_empty()),
                })
            });
        let activation = || {
            target
                .map(|r| &r.props)
                .or(focused)
                .map_or(ActionRisk::Normal, |p| {
                    classify_activation(&p.name, &p.automation_id)
                })
        };
        let sensitive_target = target.is_some_and(|r| is_sensitive(&r.props));
        let receiver = target.map(|r| &r.props).or(focused);
        // Enter that runs a command line is shell execution, however the text got there: in a
        // terminal (its own window or one inside an editor), or in the Run box, Start search,
        // or an address bar holding a shell command.
        let process = receiver.map(|p| self.windows.process_name(p.process_id));
        let in_text = receiver.is_some_and(is_text_input);
        let runs = |lines: &[String]| -> Option<Capability> {
            let process = process.as_deref().filter(|_| !lines.is_empty())?;
            if let Some(shell) = console_capability(process) {
                return Some(shell);
            }
            if in_text && receiver.is_some_and(|p| is_terminal_field(&p.name, &p.class_name)) {
                return Some(Capability::PowerShell);
            }
            if !(is_launcher(process) && in_text) {
                return None;
            }
            let command = lines
                .iter()
                .map(|l| command_capability(l))
                .fold(Capability::ProcessLaunch, stricter);
            matches!(command, Capability::Shell | Capability::PowerShell).then_some(command)
        };
        // Opening an item can run a command too: a Start "Run command" result, a batch file.
        let opens = || {
            process
                .as_deref()
                .zip(receiver.filter(|_| !in_text))
                .and_then(|(process, p)| opened_capability(process, &p.name))
        };
        let value = receiver.and_then(|p| p.value.as_deref());
        let (capability, risk) = match action {
            DesktopAction::ReadText { .. } if sensitive_target => {
                (Capability::ReadSensitive, ActionRisk::Sensitive)
            }
            DesktopAction::ReadText { .. } => (Capability::Observe, ActionRisk::ReadOnly),
            DesktopAction::Focus { .. }
            | DesktopAction::Scroll { .. }
            | DesktopAction::ScrollIntoView { .. }
            | DesktopAction::Expand { .. }
            | DesktopAction::Collapse { .. } => (Capability::Interact, ActionRisk::Normal),
            // Fill types too when the field has no settable value.
            DesktopAction::Fill { text, .. } | DesktopAction::TypeText { text, .. } => (
                runs(&submitted_lines(value, text)).unwrap_or(Capability::Interact),
                typed_risk(text, receiver).max(if sensitive_target {
                    ActionRisk::Sensitive
                } else {
                    ActionRisk::Normal
                }),
            ),
            DesktopAction::Press { keys, .. } => {
                let has = |key| keys.contains(&key);
                // Win chords open Run, the Start search and system menus, which start anything;
                // Ctrl+Enter and Alt+Enter send in most mail and chat apps, whatever has focus.
                // Benign snap/maximize/minimize chords (Win+Arrow) remain Normal.
                let mut risk = if (has(Key::Win) && !is_benign_win_chord(keys))
                    || (has(Key::Enter) && (has(Key::Ctrl) || has(Key::Alt)))
                {
                    ActionRisk::Sensitive
                } else {
                    ActionRisk::Normal
                };
                if has(Key::Enter) {
                    risk = risk.max(enter_risk(receiver));
                }
                // Space activates a focused control; in a text field it is just a space.
                if has(Key::Space) && !in_text {
                    risk = risk.max(activation());
                }
                // Delete outside a text field deletes the item itself (a file in Explorer).
                if has(Key::Delete) && !in_text {
                    risk = risk.max(ActionRisk::Destructive);
                }
                // Win+R opens the Run box and Win+X a menu with Terminal and Run: both run
                // any command, so they are judged as PowerShell.
                let capability = if has(Key::Win) && (has(Key::Char('r')) || has(Key::Char('x'))) {
                    Capability::PowerShell
                } else if has(Key::Enter) {
                    runs(&[value.unwrap_or_default().to_owned()])
                        .or_else(opens)
                        .unwrap_or(Capability::PhysicalInput)
                } else if has(Key::Space) {
                    opens().unwrap_or(Capability::PhysicalInput)
                } else {
                    Capability::PhysicalInput
                };
                (capability, risk)
            }
            DesktopAction::Click { force_physical, .. } => (
                opens().unwrap_or(if *force_physical {
                    Capability::PhysicalInput
                } else {
                    Capability::Interact
                }),
                activation(),
            ),
            // The option is what gets selected or invoked (a "Delete" menu item, a "Buy" choice).
            DesktopAction::Select { option, .. } => (
                Capability::Interact,
                activation().max(
                    option
                        .as_deref()
                        .map_or(ActionRisk::Normal, |o| classify_activation(o, "")),
                ),
            ),
            DesktopAction::Check { .. }
            | DesktopAction::Uncheck { .. }
            | DesktopAction::Toggle { .. } => (Capability::Interact, activation()),
            DesktopAction::MoveMouse { .. } | DesktopAction::ScrollAt { .. } => {
                (Capability::PhysicalInput, ActionRisk::Normal)
            }
            // Judged as clicking the element under the point and what that click acts on.
            DesktopAction::ClickAt { .. } => (
                opens().unwrap_or(Capability::PhysicalInput),
                activation().max(focused.map_or(ActionRisk::Normal, |p| {
                    classify_activation(&p.name, &p.automation_id)
                })),
            ),
            DesktopAction::Drag { .. } => (
                Capability::PhysicalInput,
                drag_risk(
                    &target.map_or_else(String::new, |r| {
                        self.windows.process_name(r.props.process_id)
                    }),
                    &focused.map_or_else(String::new, |p| self.windows.process_name(p.process_id)),
                ),
            ),
        };
        ProposedAction {
            tool: format!("desktop_{}", action.name()),
            capability: dialog
                .and_then(|d| d.command)
                .map_or(capability, |c| stricter(capability, c)),
            // No dialog context leaves the risk as it is (a read stays ReadOnly).
            risk: dialog.map_or(risk, |d| risk.max(d.risk)),
            target: summary,
        }
    }

    async fn pattern(
        &self,
        r: &Resolved,
        action: UiPatternAction,
        ctx: &OperationContext,
    ) -> WinwrightResult<UiActionOutcome> {
        ctx.check("action")?;
        self.uia.execute_pattern(r.key, action, ctx).await
    }

    /// Re-reads the target until `pred` holds or the settle window passes.
    async fn poll_until(
        &self,
        r: &Resolved,
        ctx: &OperationContext,
        pred: impl Fn(&UiProps) -> bool,
    ) -> Option<UiProps> {
        let deadline = Instant::now() + SETTLE.min(ctx.remaining());
        loop {
            if let Ok(props) = self.uia.refresh(r.key, ctx).await
                && pred(&props)
            {
                return Some(props);
            }
            if Instant::now() >= deadline || ctx.cancel.is_cancelled() {
                return None;
            }
            tokio::time::sleep(SETTLE_POLL).await;
        }
    }

    /// Polls for any observable effect: target state, target disappearance, window changes.
    /// The target is compared with `baseline` when the step prepared it, else as resolved.
    async fn settle(
        &self,
        r: Option<&Resolved>,
        baseline: Option<&UiProps>,
        before_windows: &WindowSet,
        ctx: &OperationContext,
    ) -> (bool, Option<UiProps>) {
        let deadline = Instant::now() + SETTLE.min(ctx.remaining());
        loop {
            let now_windows = self.window_set();
            if now_windows.len() != before_windows.len()
                || now_windows.keys().any(|k| !before_windows.contains_key(k))
            {
                return (true, None);
            }
            if let Some(r) = r {
                match self.uia.refresh(r.key, ctx).await {
                    Ok(now) if changed(baseline.unwrap_or(&r.props), &now) => {
                        return (true, Some(now));
                    }
                    Ok(_) => {}
                    Err(WinwrightError::ElementStale { .. }) => return (true, None),
                    Err(_) => return (false, None),
                }
            }
            if Instant::now() >= deadline || ctx.cancel.is_cancelled() {
                return (false, None);
            }
            tokio::time::sleep(SETTLE_POLL).await;
        }
    }

    /// Execute an element-level action (spec §14). Every action is audited, reading text too.
    pub async fn execute(
        &self,
        session: &Session,
        action: DesktopAction,
    ) -> WinwrightResult<ActionResult> {
        let started = Instant::now();
        let tool = format!("desktop_{}", action.name());
        let mut target = None;
        let mut confirmed = false;
        let result = self
            .execute_inner(session, action, &mut target, &mut confirmed)
            .await;
        let method = result.as_ref().ok().map(|r| r.method);
        self.record(
            session,
            &tool,
            target.as_ref(),
            method,
            &result,
            confirmed,
            started,
        );
        result
    }

    async fn execute_inner(
        &self,
        session: &Session,
        action: DesktopAction,
        audit_target: &mut Option<TargetSummary>,
        confirmed: &mut bool,
    ) -> WinwrightResult<ActionResult> {
        let started = Instant::now();
        let ctx = session.operation(action_timeout(self.timeout(), &action))?;
        // Mouse input at a point acts on whatever is there: that element is the target.
        let mut pointer = None;
        let mut target_window: Option<WindowInfo> = None;
        let resolved = match action.target() {
            Some(t)
                if t.reference.is_none()
                    && t.locator.is_none()
                    && matches!(t.scope, SnapshotTarget::Window(_)) =>
            {
                let SnapshotTarget::Window(sel) = &t.scope else {
                    unreachable!()
                };
                let w = self.find_window(sel)?;
                let label = window_label(&w.title, &w.process_name);
                self.guard_self(w.process_id, &label)?;
                if self.windows.is_more_privileged(w.process_id) {
                    return Err(WinwrightError::UipiBlocked { target: label });
                }
                target_window = Some(w);
                None
            }
            Some(t) => Some(
                self.resolve_target_with_offscreen(
                    session,
                    t,
                    matches!(
                        action,
                        DesktopAction::ScrollIntoView { .. }
                            | DesktopAction::Click { .. }
                            | DesktopAction::Select { .. }
                            | DesktopAction::Focus { .. }
                            | DesktopAction::Scroll { .. }
                    ),
                    &ctx,
                )
                .await?,
            ),
            None if !action.points().is_empty() => {
                let (hit, at) = self
                    .resolve_pointer(session, &action.points(), &ctx)
                    .await?;
                pointer = Some(at);
                Some(hit)
            }
            None => None,
        };
        if let (DesktopAction::ReadText { .. }, Some(r)) = (&action, &resolved)
            && is_sensitive(&r.props)
        {
            return Err(WinwrightError::SensitiveField { element: r.label() });
        }
        if let Some(r) = &resolved {
            self.guard_self(r.props.process_id, &r.label())?;
        }
        if let Some(p) = &pointer {
            self.guard_self(p.beneath.process_id, &p.beneath.label())?;
        }
        if let Some(r) = &resolved
            && self.windows.is_more_privileged(r.props.process_id)
            && !matches!(action, DesktopAction::ReadText { .. })
        {
            return Err(WinwrightError::UipiBlocked {
                target: format!(
                    "{} in {}",
                    r.label(),
                    self.windows.process_name(r.props.process_id)
                ),
            });
        }
        if let Some(p) = &pointer
            && self.windows.is_more_privileged(p.beneath.process_id)
        {
            return Err(WinwrightError::UipiBlocked {
                target: format!(
                    "{} in {}",
                    p.beneath.label(),
                    self.windows.process_name(p.beneath.process_id)
                ),
            });
        }
        if resolved.is_none()
            && target_window.is_none()
            && matches!(
                action,
                DesktopAction::Press { .. } | DesktopAction::TypeText { .. }
            )
        {
            // Keys go to the foreground window: never let them answer Winwright's own dialogs.
            if let Some(fg) = self.windows.foreground_window()? {
                if fg.process_id == std::process::id()
                    || fg.process_name.eq_ignore_ascii_case("winwright.exe")
                {
                    return Err(WinwrightError::ActionBlocked {
                        reason: "keyboard input to Winwright's own windows is blocked".into(),
                    });
                }
                // Windows silently drops input to a more privileged window.
                if self.windows.is_more_privileged(fg.process_id) {
                    return Err(WinwrightError::UipiBlocked {
                        target: window_label(&fg.title, &fg.process_name),
                    });
                }
            }
        }
        let mutating = !matches!(action, DesktopAction::ReadText { .. });
        let mut lease = if mutating {
            Some(self.lease.try_acquire(&session.id)?)
        } else {
            None
        };
        // Enter/Space/Delete (or a typed line break) without a target act on whatever has
        // focus: judge that element.
        let acts_on_focus = match &action {
            DesktopAction::Press { keys, .. } => keys
                .iter()
                .any(|k| matches!(k, Key::Enter | Key::Space | Key::Delete)),
            DesktopAction::TypeText { text, .. } => text.contains(['\n', '\r']),
            _ => false,
        };
        let focused = if let Some(p) = &pointer {
            Some(p.beneath.clone())
        } else if resolved.is_none() && acts_on_focus {
            match self.uia.inspect(InspectTarget::Focused, &ctx).await {
                Ok(hit) => {
                    self.release(vec![hit.key]).await;
                    Some(hit.props)
                }
                Err(_) => None,
            }
        } else {
            None
        };
        let dialog = self
            .dialog_risk(&action, resolved.as_ref(), focused.as_ref(), &ctx)
            .await;
        let mut proposed = self.proposed(&action, resolved.as_ref(), focused.as_ref(), dialog);
        if let Some(w) = &target_window {
            proposed.target = Some(TargetSummary {
                process: (!w.process_name.is_empty()).then(|| w.process_name.clone()),
                window: Some(w.title.clone()),
                role: Some("Window".into()),
                name: None,
            });
            if matches!(
                &action,
                DesktopAction::Press { keys, .. } if keys.contains(&Key::Enter)
            ) && let Some(cap) = console_capability(&w.process_name)
            {
                proposed.capability = stricter(proposed.capability, cap);
            }
        }
        *audit_target = proposed.target.clone();
        let summary = describe(&action, resolved.as_ref(), focused.as_ref());
        *confirmed = self
            .permit(session, proposed, summary.clone(), &mut lease)
            .await?;
        // A confirmation may have taken a while: give the action its own full deadline.
        let ctx = if *confirmed {
            session.operation(action_timeout(self.timeout(), &action))?
        } else {
            ctx
        };
        let before_windows = if mutating {
            self.window_set()
        } else {
            WindowSet::new()
        };
        tracing::debug!(action = ?action, target = resolved.as_ref().map(|r| r.label()), "executing");
        // The person sees where the AI works: a frame around the window, while it acts.
        let _working = match (&self.overlay, mutating && self.config.overlay.enabled) {
            (Some(overlay), true) => self
                .working_bounds(resolved.as_ref(), pointer.as_ref())
                .map(|bounds| self.working.show(overlay, bounds)),
            _ => None,
        };
        let _posted = match (&self.activity, mutating) {
            (Some(post), true) => {
                let app = audit_target.as_ref().and_then(|t| t.process.as_deref());
                post(&match app {
                    Some(app) => format!("{summary} in {app}"),
                    None => summary.clone(),
                });
                Some(crate::engine::Posted(std::sync::Arc::clone(post)))
            }
            _ => None,
        };
        // Pixels around a pointer action, for canvases and games whose tree shows no change.
        let near = match pointer.as_ref().and_then(|p| p.points.last()) {
            Some(&at) if mutating => self.pixels_near(at, &ctx).await.map(|px| (at, px)),
            _ => None,
        };

        let r = resolved.as_ref();
        // Snapshot readable display/result text for small controls like Calculator before Invoke.
        let before_display = match (&action, r) {
            (DesktopAction::Click { .. }, Some(r))
                if r.props.role == ControlRole::Button
                    && r.props.has_pattern(UiPattern::Invoke)
                    && r.window.is_some() =>
            {
                self.window_display_text(r.window.expect("checked"), &ctx)
                    .await
            }
            _ => None,
        };
        let at = |i: usize| pointer.as_ref().expect("mouse actions have points").points[i];
        let mut step = match &action {
            DesktopAction::Click {
                button,
                click_count,
                force_physical,
                ..
            } => {
                let r = r.expect("click has a target");
                self.click(r, *button, *click_count, *force_physical, &ctx)
                    .await?
            }
            DesktopAction::Fill { text, clear, .. } => {
                self.fill(r.expect("fill has a target"), text, *clear, &ctx)
                    .await?
            }
            DesktopAction::TypeText { text, .. } => {
                if let Some(w) = &target_window {
                    self.ensure_window_foreground(w).await?;
                }
                self.type_text(r, text, &ctx).await?
            }
            DesktopAction::Focus { .. } => self.focus(r.expect("target"), &ctx).await?,
            DesktopAction::Select { option, .. } => {
                self.select(session, r.expect("target"), option.as_deref(), &ctx)
                    .await?
            }
            DesktopAction::Check { .. } => {
                self.set_toggle(r.expect("target"), Some(true), &ctx)
                    .await?
            }
            DesktopAction::Uncheck { .. } => {
                self.set_toggle(r.expect("target"), Some(false), &ctx)
                    .await?
            }
            DesktopAction::Toggle { .. } => self.set_toggle(r.expect("target"), None, &ctx).await?,
            DesktopAction::Expand { .. } => self.expand(r.expect("target"), true, &ctx).await?,
            DesktopAction::Collapse { .. } => self.expand(r.expect("target"), false, &ctx).await?,
            DesktopAction::Scroll {
                direction, amount, ..
            } => {
                self.scroll(r.expect("target"), *direction, *amount, &ctx)
                    .await?
            }
            DesktopAction::ScrollIntoView { .. } => {
                self.scroll_into_view(r.expect("target"), &ctx).await?
            }
            DesktopAction::Press { keys, .. } => {
                if let Some(w) = &target_window {
                    self.ensure_window_foreground(w).await?;
                }
                self.press(r, keys, &ctx).await?
            }
            DesktopAction::ReadText { max_chars, .. } => {
                self.read_text(r.expect("target"), *max_chars, &ctx).await?
            }
            DesktopAction::MoveMouse { .. } => self.move_mouse(at(0), &ctx).await?,
            DesktopAction::ClickAt {
                button,
                click_count,
                ..
            } => {
                self.input()?
                    .click(at(0), *button, *click_count, &ctx)
                    .await?;
                Step::new(ActionMethod::PhysicalClick)
            }
            DesktopAction::Drag { button, .. } => {
                self.input()?
                    .drag(at(0), at(1), *button, DRAG_DURATION, &ctx)
                    .await?;
                Step::new(ActionMethod::PhysicalDrag)
            }
            DesktopAction::ScrollAt {
                direction, amount, ..
            } => self.scroll_at(at(0), *direction, *amount, &ctx).await?,
        };

        if !step.verified
            && let (Some(expect), Some(r)) = (step.expect.clone(), r)
            && let Some(props) = self.poll_until(r, &ctx, |p| expect.met(p)).await
        {
            step.verified = true;
            step.after = Some(props);
            step.warnings
                .retain(|w| !w.starts_with("the combo box still shows"));
        }
        let mut result = ActionResult {
            success: true,
            executed: true,
            verified: step.verified,
            method: step.method,
            // A position says the action went by coordinates, not by a UI element.
            target: match (r, &pointer, &target_window) {
                (Some(r), Some(p), _) => {
                    format!("{} at {},{}", r.label(), p.points[0].x, p.points[0].y)
                }
                (Some(r), _, _) => r.label(),
                (None, _, Some(w)) => format!("Window {}", window_label(&w.title, &w.process_name)),
                (None, _, None) => String::new(),
            },
            reference: r.map(|r| r.reference.clone()),
            duration_ms: 0,
            after: None,
            text: step.text.take(),
            opened_windows: Vec::new(),
            closed_windows: Vec::new(),
            focus: None,
            warnings: std::mem::take(&mut step.warnings),
        };
        // Invoke and physical input can only be verified by side effects; every other method
        // checked the control's own state and that answer stands. So does a precise
        // expectation (a combo's value, a typed field's text) whatever the method was.
        let evidence_based = step.expect.is_none()
            && matches!(
                step.method,
                ActionMethod::InvokePattern
                    | ActionMethod::PhysicalClick
                    | ActionMethod::PhysicalKeyboard
                    | ActionMethod::PhysicalScroll
                    | ActionMethod::PhysicalDrag
            );
        if mutating {
            if evidence_based
                && !step.verified
                && let (Some(before), Some(hwnd)) = (&before_display, r.and_then(|r| r.window))
            {
                let after = self.window_display_text(hwnd, &ctx).await;
                if after.as_deref().is_some_and(|a| a != before) {
                    step.verified = true;
                    result.verified = true;
                }
            }
            if evidence_based && !step.verified {
                let (mut seen, after) = self
                    .settle(r, step.baseline.as_ref(), &before_windows, &ctx)
                    .await;
                if !seen && let Some((at, before)) = &near {
                    seen = self
                        .pixels_near(*at, &ctx)
                        .await
                        .is_some_and(|now| now != *before);
                }
                result.verified = seen;
                if after.is_some() {
                    step.after = after;
                }
                if !seen {
                    result
                        .warnings
                        .push("the action ran but no observable state change was detected".into());
                }
            }
            let after_windows = self.window_set();
            for (hwnd, label) in &after_windows {
                if !before_windows.contains_key(hwnd) {
                    result.opened_windows.push(label.clone());
                }
            }
            for (hwnd, label) in &before_windows {
                if !after_windows.contains_key(hwnd) {
                    result.closed_windows.push(label.clone());
                }
            }
            if evidence_based
                && (!result.opened_windows.is_empty() || !result.closed_windows.is_empty())
            {
                result.verified = true;
                result
                    .warnings
                    .retain(|w| !w.starts_with("the action ran but no observable"));
            }
        }
        result.after = step.after.as_ref().and_then(summarize);
        result.duration_ms = started.elapsed().as_millis() as u64;
        Ok(result)
    }

    /// The screen around `at` as PNG bytes (equal bytes, equal pixels), or `None` without
    /// capture. Overlays show in it, the same before and after.
    async fn pixels_near(&self, at: PhysicalPoint, ctx: &OperationContext) -> Option<Vec<u8>> {
        const NEAR: i32 = 120;
        let capture = self.capture.as_deref()?;
        let request = CaptureRequest {
            target: CaptureTarget::Region(PhysicalRect::new(
                at.x - NEAR,
                at.y - NEAR,
                at.x + NEAR,
                at.y + NEAR,
            )),
            format: ImageFormat::Png,
            quality: 85,
            fit: None,
            marks: Vec::new(),
        };
        capture.capture(request, ctx).await.ok().map(|i| i.bytes)
    }

    /// The window an action works in: the target's, the one under the pointer, else the
    /// foreground window.
    fn working_bounds(
        &self,
        resolved: Option<&Resolved>,
        pointer: Option<&Pointer>,
    ) -> Option<PhysicalRect> {
        if let Some(hwnd) = resolved.and_then(|r| r.window) {
            let w = self.windows.window(hwnd).ok().flatten()?;
            return (!w.minimized).then_some(w.bounds);
        }
        if let Some(p) = pointer {
            let at = *p.points.first()?;
            return self
                .windows
                .list_windows()
                .ok()?
                .into_iter()
                .find(|w| {
                    !w.minimized && w.bounds.contains(at) && w.process_id == p.beneath.process_id
                })
                .map(|w| w.bounds);
        }
        self.windows
            .foreground_window()
            .ok()
            .flatten()
            .map(|w| w.bounds)
    }

    /// The point to click, plus the target's state just before the click (after any scrolling).
    async fn physical_point(
        &self,
        r: &Resolved,
        ctx: &OperationContext,
    ) -> WinwrightResult<(PhysicalPoint, UiProps)> {
        if r.props.offscreen && r.props.has_pattern(UiPattern::ScrollItem) {
            let _ = self.pattern(r, UiPatternAction::ScrollIntoView, ctx).await;
        }
        let outcome = self
            .pattern(r, UiPatternAction::ClickablePoint, ctx)
            .await?;
        let bounds: Option<PhysicalRect> = outcome
            .props_after
            .as_ref()
            .and_then(|p| p.bounds)
            .or(r.props.bounds);
        let mut visible_areas = Vec::new();
        if let Some(screen) = self.windows.virtual_screen() {
            visible_areas.push(screen);
        }
        if let Some(hwnd) = r.window
            && let Ok(Some(w)) = self.windows.window(hwnd)
            && !w.minimized
        {
            visible_areas.push(w.bounds);
        }
        let point =
            visible_click_point(outcome.point, bounds, &visible_areas).ok_or_else(|| {
                WinwrightError::InputFailed {
                    reason: format!("{} is off-screen (no visible area to click)", r.label()),
                }
            })?;
        // Revalidate: the element at that point must be the target or inside it.
        let hit = self.uia.inspect(InspectTarget::Point(point), ctx).await?;
        let hit_target = hit_matches_target(&r.props, bounds, &hit.props, &hit.ancestors);
        self.release(vec![hit.key]).await;
        if !hit_target {
            return Err(WinwrightError::InputFailed {
                reason: format!(
                    "the point {},{} for {} is covered by {}",
                    point.x,
                    point.y,
                    r.label(),
                    hit.props.label()
                ),
            });
        }
        Ok((
            point,
            outcome.props_after.unwrap_or_else(|| r.props.clone()),
        ))
    }

    /// Ensures `w` (or another window of its process) is foreground before sending keyboard
    /// input, never silently typing into the wrong app.
    async fn ensure_window_foreground(&self, w: &WindowInfo) -> WinwrightResult<()> {
        let matches_target = |fg: Option<&WindowInfo>| {
            fg.is_some_and(|f| {
                f.hwnd == w.hwnd || (w.process_id != 0 && f.process_id == w.process_id)
            })
        };
        if matches_target(self.windows.foreground_window()?.as_ref()) {
            return Ok(());
        }
        self.focus_window_off_thread(w.hwnd).await?;
        let fg = self.windows.foreground_window()?;
        if matches_target(fg.as_ref()) {
            Ok(())
        } else {
            Err(WinwrightError::WindowNotFocused {
                window: window_label(&w.title, &w.process_name),
            })
        }
    }

    /// Lightweight snapshot of readable display/result text in `hwnd` (e.g. Calculator's
    /// `CalculatorResults` text) used to verify `InvokePattern` clicks whose button itself
    /// does not change state.
    async fn window_display_text(&self, hwnd: u64, ctx: &OperationContext) -> Option<String> {
        let tree = self
            .uia
            .capture_tree(
                UiTreeRequest {
                    root: TreeRoot::Window(hwnd),
                    max_depth: 5,
                    max_nodes: 80,
                    max_children: 30,
                    include_offscreen: false,
                },
                ctx,
            )
            .await
            .ok()?;
        let mut keys = Vec::new();
        let mut calc = None;
        let mut texts = Vec::new();
        fn walk(
            n: &UiNode,
            keys: &mut Vec<winwright_contracts::backend::ElementKey>,
            calc: &mut Option<String>,
            texts: &mut Vec<String>,
        ) {
            keys.push(n.key);
            if n.props.automation_id == "CalculatorResults" && !n.props.name.is_empty() {
                *calc = Some(n.props.name.clone());
            } else if matches!(n.props.role, ControlRole::Text)
                && !n.props.name.is_empty()
                && texts.len() < 16
            {
                texts.push(n.props.name.clone());
            } else if matches!(n.props.role, ControlRole::Edit)
                && let Some(v) = n.props.value.as_deref().filter(|v| !v.is_empty())
                && texts.len() < 16
            {
                texts.push(v.to_owned());
            }
            for c in &n.children {
                walk(c, keys, calc, texts);
            }
        }
        walk(&tree.root, &mut keys, &mut calc, &mut texts);
        self.release(keys).await;
        calc.or_else(|| (!texts.is_empty()).then(|| texts.join("\n")))
    }

    async fn physical_click(
        &self,
        r: &Resolved,
        button: MouseButton,
        count: u32,
        ctx: &OperationContext,
    ) -> WinwrightResult<Step> {
        if button == MouseButton::Right
            && let Some(w) = r.window
            && self.windows.foreground_window()?.map(|f| f.hwnd) != Some(w)
        {
            let _ = self.focus_window_off_thread(w).await;
        }
        let input = self.input()?;
        let (point, before) = self.physical_point(r, ctx).await?;
        input.click(point, button, count, ctx).await?;
        let mut step = Step::new(ActionMethod::PhysicalClick);
        // Scrolling the target into view is not an effect of the click.
        step.baseline = Some(before);
        step.warnings
            .push("used physical input (no suitable UIA pattern)".into());
        Ok(step)
    }

    async fn click(
        &self,
        r: &Resolved,
        button: MouseButton,
        count: u32,
        force_physical: bool,
        ctx: &OperationContext,
    ) -> WinwrightResult<Step> {
        ensure_enabled(r)?;
        if !(1..=3).contains(&count) {
            return Err(WinwrightError::invalid("clickCount must be 1, 2 or 3"));
        }
        if force_physical || button != MouseButton::Left || count != 1 {
            return self.physical_click(r, button, count, ctx).await;
        }
        if r.props.offscreen && r.props.has_pattern(UiPattern::ScrollItem) {
            let _ = self.pattern(r, UiPatternAction::ScrollIntoView, ctx).await;
        }
        let p = &r.props;
        if p.has_pattern(UiPattern::Invoke) {
            let out = self.pattern(r, UiPatternAction::Invoke, ctx).await?;
            let mut step = Step::new(ActionMethod::InvokePattern);
            if let Some(after) = out.props_after {
                step.verified = changed(p, &after);
                step.after = Some(after);
            } else {
                step.verified = true; // the element vanished (e.g. its dialog closed)
            }
            return Ok(step);
        }
        if p.has_pattern(UiPattern::SelectionItem) {
            return self.select_item(r, ctx).await;
        }
        if p.has_pattern(UiPattern::Toggle)
            && matches!(
                p.role,
                ControlRole::CheckBox | ControlRole::Button | ControlRole::RadioButton
            )
        {
            let out = self.pattern(r, UiPatternAction::Toggle, ctx).await?;
            let mut step = Step::new(ActionMethod::TogglePattern);
            step.verified = out
                .props_after
                .as_ref()
                .is_some_and(|a| a.toggle_state != p.toggle_state);
            step.after = out.props_after;
            step.expect = Some(Expect::ToggleChangedFrom(p.toggle_state));
            return Ok(step);
        }
        if p.has_pattern(UiPattern::ExpandCollapse) {
            let expand = p.expand_state != Some(ExpandState::Expanded);
            return self.expand(r, expand, ctx).await;
        }
        if self.input.is_some() {
            return self.physical_click(r, button, count, ctx).await;
        }
        Err(WinwrightError::UnsupportedPattern {
            element: r.label(),
            pattern: "Invoke/SelectionItem/Toggle/ExpandCollapse".into(),
        })
    }

    async fn fill(
        &self,
        r: &Resolved,
        text: &str,
        clear: bool,
        ctx: &OperationContext,
    ) -> WinwrightResult<Step> {
        ensure_enabled(r)?;
        if text.chars().count() > MAX_TEXT_CHARS {
            return Err(WinwrightError::invalid(format!(
                "text is limited to {MAX_TEXT_CHARS} characters"
            )));
        }
        let p = &r.props;
        let sensitive = is_sensitive(p);
        let writable = p.has_pattern(UiPattern::Value) && p.value_read_only != Some(true);
        if writable && (clear || !sensitive) {
            let wanted = if clear {
                text.to_owned()
            } else {
                format!("{}{}", p.value.clone().unwrap_or_default(), text)
            };
            let out = self
                .pattern(r, UiPatternAction::SetValue(wanted.clone()), ctx)
                .await?;
            let mut step = Step::new(ActionMethod::ValuePattern);
            if sensitive {
                step.warnings
                    .push("value not read back: sensitive field".into());
                step.after = out.props_after;
                return Ok(step);
            }
            let wanted_norm = line_breaks_as_newlines(&wanted);
            let shows_wanted = |p: &UiProps| {
                p.value
                    .as_deref()
                    .is_some_and(|v| line_breaks_as_newlines(v) == wanted_norm)
            };
            let landed = match &out.props_after {
                Some(after) if shows_wanted(after) => Some(after.clone()),
                // Some providers report the new value a moment later; retyping it before then
                // would apply the text twice.
                _ => self.poll_until(r, ctx, shows_wanted).await,
            };
            if let Some(after) = landed {
                step.verified = true;
                step.after = Some(after);
                return Ok(step);
            }
            // Read-back proves the semantic write did not take effect, so a physical retype
            // cannot double-apply it.
            if self.input.is_none() {
                step.warnings
                    .push("SetValue ran but the control reports a different value".into());
                step.after = out.props_after;
                return Ok(step);
            }
            tracing::debug!("SetValue not reflected; falling back to keyboard");
        }
        self.keyboard_fill(r, text, clear, ctx).await
    }

    /// Focuses the target and returns its state with focus.
    async fn focus_target(&self, r: &Resolved, ctx: &OperationContext) -> WinwrightResult<UiProps> {
        if let Some(hwnd) = r.window
            && let Some(w) = self.windows.window(hwnd)?
        {
            self.ensure_window_foreground(&w).await?;
        }
        let out = self.pattern(r, UiPatternAction::SetFocus, ctx).await?;
        if let Some(after) = out.props_after.filter(|a| a.focused) {
            return Ok(after);
        }
        // Some providers take a moment to report focus.
        tokio::time::sleep(Duration::from_millis(50)).await;
        match self.uia.refresh(r.key, ctx).await {
            Ok(p) if p.focused => Ok(p),
            _ => Err(WinwrightError::WindowNotFocused { window: r.label() }),
        }
    }

    async fn keyboard_fill(
        &self,
        r: &Resolved,
        text: &str,
        clear: bool,
        ctx: &OperationContext,
    ) -> WinwrightResult<Step> {
        let input = self.input()?;
        let focused = self.focus_target(r, ctx).await?;
        if clear {
            input.press_keys(&[Key::Ctrl, Key::Char('a')], ctx).await?;
            input.press_keys(&[Key::Delete], ctx).await?;
        } else if r.props.value.is_none() && r.props.has_pattern(UiPattern::Text) {
            // Contenteditable/document editors often place the caret at the start on focus.
            input.press_keys(&[Key::Ctrl, Key::End], ctx).await?;
        }
        let sensitive = is_sensitive(&r.props);
        let use_clipboard = should_clipboard_paste(
            text,
            sensitive,
            self.policy.config().allow_clipboard_secrets,
        );
        let (watched_before, pasted, stalled) = if use_clipboard {
            let watched = if sensitive {
                None
            } else {
                self.watched_text(r, ctx).await
            };
            match input.paste_text(text, ctx).await {
                Ok(true) => (watched, true, None),
                Ok(false) => {
                    let stalled = match watched.as_deref() {
                        Some(before) => self.type_watching(r, before, text, ctx).await?,
                        None => {
                            input.type_text(text, ctx).await?;
                            None
                        }
                    };
                    (watched, false, stalled)
                }
                Err(e) => return Err(e),
            }
        } else {
            let watched = self.watched_text(r, ctx).await;
            let stalled = match watched.as_deref() {
                Some(before) => self.type_watching(r, before, text, ctx).await?,
                None => {
                    input.type_text(text, ctx).await?;
                    None
                }
            };
            (watched, false, stalled)
        };
        let mut step = Step::new(ActionMethod::PhysicalKeyboard);
        step.warnings.push(if pasted {
            "used clipboard paste (restored prior clipboard)".into()
        } else {
            "used physical keyboard input".into()
        });
        if let Some(done) = stalled {
            stalled_warning(&mut step, done, text);
            step.baseline = Some(focused);
            return Ok(step);
        }
        let wanted = if clear {
            text.to_owned()
        } else {
            format!("{}{text}", focused.value.as_deref().unwrap_or_default())
        };
        step.baseline = Some(focused);
        if sensitive {
            step.warnings
                .push("value not read back: sensitive field".into());
            return Ok(step);
        }
        if let Ok(after) = self.uia.refresh(r.key, ctx).await {
            // A readable value is the whole truth: the field must hold exactly the result.
            if after.value.is_some() {
                let expect = Expect::ExactValue(wanted);
                step.verified = expect.met(&after);
                step.expect = Some(expect);
            } else if let Some(now) = self.document_text(r, ctx).await {
                // Documents (Notepad, contenteditable) expose TextPattern rather than ValuePattern.
                step.verified = if clear {
                    line_breaks_as_newlines(&now) == line_breaks_as_newlines(&wanted)
                } else {
                    watched_before
                        .as_deref()
                        .is_some_and(|before| arrived(before, &now, text))
                };
            }
            step.after = Some(after);
        }
        Ok(step)
    }

    async fn type_text(
        &self,
        r: Option<&Resolved>,
        text: &str,
        ctx: &OperationContext,
    ) -> WinwrightResult<Step> {
        if text.chars().count() > MAX_TEXT_CHARS {
            return Err(WinwrightError::invalid(format!(
                "text is limited to {MAX_TEXT_CHARS} characters"
            )));
        }
        let input = self.input()?;
        let mut step = Step::new(ActionMethod::PhysicalKeyboard);
        if let Some(r) = r {
            ensure_enabled(r)?;
            step.baseline = Some(self.focus_target(r, ctx).await?);
        }
        let watched_before = match r {
            Some(r) => self.watched_text(r, ctx).await,
            None => None,
        };
        // Contenteditable / document controls often leave the caret at offset 0 after SetFocus.
        if let Some(r) = r
            && r.props.value.is_none()
            && r.props.has_pattern(UiPattern::Text)
            && watched_before.as_deref().is_some_and(|s| !s.is_empty())
        {
            input.press_keys(&[Key::Ctrl, Key::End], ctx).await?;
        }
        let stalled = match (r, watched_before.as_deref()) {
            (Some(r), Some(before)) => self.type_watching(r, before, text, ctx).await?,
            _ => {
                input.type_text(text, ctx).await?;
                None
            }
        };
        if let Some(r) = r
            && !is_sensitive(&r.props)
            && let Ok(after) = self.uia.refresh(r.key, ctx).await
        {
            if after.value.is_some() {
                let expect = Expect::Typed {
                    before: step.baseline.as_ref().and_then(|b| b.value.clone()),
                    text: text.to_owned(),
                };
                step.verified = expect.met(&after);
                step.expect = Some(expect);
            } else if let Some(before) = watched_before
                && let Some(now) = self.document_text(r, ctx).await
            {
                // Documents (Notepad, Word) have no value to compare, but their text says
                // whether the typing arrived.
                step.verified = arrived(&before, &now, text);
                if !step.verified {
                    step.warnings.push(
                        "the typed text is not in the document as expected: read it with \
                         desktop_read_text before typing again"
                            .into(),
                    );
                }
            }
            step.after = Some(after);
        }
        if let Some(done) = stalled {
            stalled_warning(&mut step, done, text);
        }
        Ok(step)
    }

    /// What typing into `r` changes, read back: the field's value, or else a document's text.
    /// `None` for sensitive fields and for what cannot be read.
    async fn watched_text(&self, r: &Resolved, ctx: &OperationContext) -> Option<String> {
        if is_sensitive(&r.props) {
            return None;
        }
        if r.props.value.is_some() {
            return self
                .uia
                .refresh(r.key, ctx)
                .await
                .ok()
                .and_then(|p| p.value);
        }
        self.document_text(r, ctx).await
    }

    /// Types into `r` one keystroke at a time, sending each only once its text (see
    /// [`Self::watched_text`]) shows the one before. Apps whose text services queue keys while
    /// busy (Windows 11 Notepad's spell checker, WinUI text boxes) replay them later against the
    /// keyboard state of that moment, so keys sent ahead come out as the last Unicode character
    /// sent, or without their Shift or Ctrl. With one key in flight there is nothing to misread.
    /// Returns how many keystrokes went in when the text stopped changing (or could no longer
    /// be read) before the end.
    async fn type_watching(
        &self,
        r: &Resolved,
        before: &str,
        text: &str,
        ctx: &OperationContext,
    ) -> WinwrightResult<Option<usize>> {
        let input = self.input()?;
        let strokes = keystrokes(text);
        let mut seen = before.to_owned();
        // Out of time part-way: report how far it got (the caller warns with the count), so
        // the model continues from there instead of typing everything again.
        let partial = |err: WinwrightError, done: usize| match err {
            WinwrightError::Timeout { .. } => Ok(Some(done)),
            other => Err(other),
        };
        for (done, stroke) in strokes.iter().enumerate() {
            if let Err(err) = input.type_text(stroke, ctx).await {
                return partial(err, done);
            }
            let deadline = std::time::Instant::now() + KEYSTROKE_WAIT;
            let shown = loop {
                match self.watched_text(r, ctx).await {
                    Some(now) if now != seen => {
                        seen = now;
                        break true;
                    }
                    None => break false,
                    Some(_) if std::time::Instant::now() >= deadline => break false,
                    Some(_) => {}
                }
                tokio::time::sleep(KEYSTROKE_POLL).await;
                if let Err(err) = ctx.check("type_text") {
                    return partial(err, done);
                }
            };
            if shown {
                continue;
            }
            // A field that never shows the first key (some update only when left) cannot be
            // watched: type the rest at once and let the final check judge.
            if done == 0 {
                if let Err(err) = input.type_text(&strokes[1..].concat(), ctx).await {
                    return partial(err, 0);
                }
                return Ok(None);
            }
            return Ok(Some(done));
        }
        Ok(None)
    }

    /// A document's text through TextPattern, with line breaks as `\n`, for checking typing
    /// where the element has no readable value. `None` when it has one, cannot be read, is
    /// sensitive, or is too long to compare.
    async fn document_text(&self, r: &Resolved, ctx: &OperationContext) -> Option<String> {
        if r.props.value.is_some()
            || !r.props.has_pattern(UiPattern::Text)
            || is_sensitive(&r.props)
        {
            return None;
        }
        let max_chars = DOCUMENT_COMPARE_CHARS;
        let out = self
            .pattern(r, UiPatternAction::GetText { max_chars }, ctx)
            .await
            .ok()?;
        let (text, source) = out.text?;
        (source == "TextPattern" && text.chars().count() < max_chars as usize)
            .then(|| line_breaks_as_newlines(&text))
    }

    async fn focus(&self, r: &Resolved, ctx: &OperationContext) -> WinwrightResult<Step> {
        ensure_enabled(r)?;
        let focused = self.focus_target(r, ctx).await?;
        let mut step = Step::new(ActionMethod::SetFocus);
        step.verified = true;
        step.after = Some(focused);
        Ok(step)
    }

    async fn set_toggle(
        &self,
        r: &Resolved,
        want: Option<bool>,
        ctx: &OperationContext,
    ) -> WinwrightResult<Step> {
        ensure_enabled(r)?;
        let p = &r.props;
        // Radio buttons are "checked" by selecting them.
        if p.role == ControlRole::RadioButton && !p.has_pattern(UiPattern::Toggle) {
            return match want {
                Some(true) | None => {
                    if p.selected == Some(true) {
                        let mut step = Step::new(ActionMethod::NoOp);
                        step.verified = true;
                        step.after = Some(p.clone());
                        return Ok(step);
                    }
                    require(r, UiPattern::SelectionItem)?;
                    let out = self.pattern(r, UiPatternAction::Select, ctx).await?;
                    let mut step = Step::new(ActionMethod::SelectionItemPattern);
                    step.verified = out
                        .props_after
                        .as_ref()
                        .is_some_and(|a| a.selected == Some(true));
                    step.after = out.props_after;
                    step.expect = Some(Expect::Selected);
                    Ok(step)
                }
                Some(false) => Err(WinwrightError::invalid(
                    "a radio button cannot be unchecked directly; select another option",
                )),
            };
        }
        require(r, UiPattern::Toggle)?;
        let target_state = match want {
            Some(true) => Some(ToggleState::On),
            Some(false) => Some(ToggleState::Off),
            None => None,
        };
        if target_state.is_some() && p.toggle_state == target_state {
            let mut step = Step::new(ActionMethod::NoOp);
            step.verified = true;
            step.after = Some(p.clone());
            return Ok(step);
        }
        let mut current = p.toggle_state;
        let mut after = None;
        // Tri-state checkboxes may need two toggles to reach On/Off.
        let attempts = if target_state.is_some() { 3 } else { 1 };
        for _ in 0..attempts {
            let out = self.pattern(r, UiPatternAction::Toggle, ctx).await?;
            // Never toggle again on a stale read: wait for this toggle to land first.
            let before = current;
            after = match self.poll_until(r, ctx, |p| p.toggle_state != before).await {
                Some(props) => Some(props),
                None => out.props_after,
            };
            let now = after.as_ref().and_then(|a| a.toggle_state);
            // No reading at all is no reading: a toggle that lands late must not be undone.
            if target_state.is_none() || now.is_none() || now == target_state || now == current {
                break;
            }
            current = now;
        }
        let mut step = Step::new(ActionMethod::TogglePattern);
        let final_state = after.as_ref().and_then(|a| a.toggle_state);
        step.verified = match target_state {
            Some(t) => final_state == Some(t),
            None => final_state.is_some() && final_state != p.toggle_state,
        };
        step.after = after;
        // `set_toggle` already polled up to SETTLE after toggling; don't double-wait in `execute_inner`.
        step.expect = None;
        Ok(step)
    }

    async fn expand(
        &self,
        r: &Resolved,
        expand: bool,
        ctx: &OperationContext,
    ) -> WinwrightResult<Step> {
        ensure_enabled(r)?;
        require(r, UiPattern::ExpandCollapse)?;
        let want = if expand {
            ExpandState::Expanded
        } else {
            ExpandState::Collapsed
        };
        match r.props.expand_state {
            Some(ExpandState::LeafNode) => {
                return Err(WinwrightError::invalid(format!(
                    "{} has nothing to expand",
                    r.label()
                )));
            }
            Some(s) if s == want => {
                let mut step = Step::new(ActionMethod::NoOp);
                step.verified = true;
                step.after = Some(r.props.clone());
                return Ok(step);
            }
            _ => {}
        }
        let action = if expand {
            UiPatternAction::Expand
        } else {
            UiPatternAction::Collapse
        };
        let out = self.pattern(r, action, ctx).await?;
        let mut step = Step::new(ActionMethod::ExpandCollapsePattern);
        step.verified = out
            .props_after
            .as_ref()
            .is_some_and(|a| a.expand_state == Some(want));
        step.after = out.props_after;
        step.expect = Some(Expect::Expand(want));
        Ok(step)
    }

    async fn scroll_into_view(
        &self,
        r: &Resolved,
        ctx: &OperationContext,
    ) -> WinwrightResult<Step> {
        require(r, UiPattern::ScrollItem)?;
        let out = self
            .pattern(r, UiPatternAction::ScrollIntoView, ctx)
            .await?;
        let mut step = Step::new(ActionMethod::ScrollItemPattern);
        step.verified = out.props_after.as_ref().is_some_and(|a| !a.offscreen);
        step.after = out.props_after;
        step.expect = Some(Expect::Visible);
        Ok(step)
    }

    async fn scroll(
        &self,
        r: &Resolved,
        direction: ScrollDirection,
        amount: u32,
        ctx: &OperationContext,
    ) -> WinwrightResult<Step> {
        let amount = amount.clamp(1, 50);
        if r.props.has_pattern(UiPattern::Scroll) {
            let (h, v) = match direction {
                ScrollDirection::Up => (ScrollAmount::NoAmount, ScrollAmount::LargeDecrement),
                ScrollDirection::Down => (ScrollAmount::NoAmount, ScrollAmount::LargeIncrement),
                ScrollDirection::Left => (ScrollAmount::LargeDecrement, ScrollAmount::NoAmount),
                ScrollDirection::Right => (ScrollAmount::LargeIncrement, ScrollAmount::NoAmount),
            };
            let mut after = None;
            for _ in 0..amount {
                let out = self
                    .pattern(
                        r,
                        UiPatternAction::Scroll {
                            horizontal: h,
                            vertical: v,
                        },
                        ctx,
                    )
                    .await?;
                after = out.props_after;
            }
            let mut step = Step::new(ActionMethod::ScrollPattern);
            step.verified = after
                .as_ref()
                .and_then(|a| a.scroll_percent)
                .zip(r.props.scroll_percent)
                .is_some_and(|(a, b)| a != b);
            if !step.verified {
                step.warnings
                    .push("scroll position did not change (already at the end?)".into());
            }
            step.after = after;
            return Ok(step);
        }
        let point =
            r.props
                .bounds
                .map(|b| b.center())
                .ok_or_else(|| WinwrightError::InputFailed {
                    reason: format!("{} has no bounds to scroll over", r.label()),
                })?;
        let mut step = self.scroll_at(point, direction, amount, ctx).await?;
        step.warnings
            .push("used the mouse wheel (no ScrollPattern)".into());
        Ok(step)
    }

    /// Mouse wheel at `point`: one step is one notch (3 lines with Windows' default setting).
    async fn scroll_at(
        &self,
        point: PhysicalPoint,
        direction: ScrollDirection,
        amount: u32,
        ctx: &OperationContext,
    ) -> WinwrightResult<Step> {
        let notches = amount.clamp(1, 50) as i32;
        let (x, y) = match direction {
            ScrollDirection::Up => (0, -notches),
            ScrollDirection::Down => (0, notches),
            ScrollDirection::Left => (-notches, 0),
            ScrollDirection::Right => (notches, 0),
        };
        self.input()?.scroll(point, x, y, ctx).await?;
        Ok(Step::new(ActionMethod::PhysicalScroll))
    }

    async fn move_mouse(
        &self,
        point: PhysicalPoint,
        ctx: &OperationContext,
    ) -> WinwrightResult<Step> {
        self.input()?.move_to(point, ctx).await?;
        let mut step = Step::new(ActionMethod::PhysicalMove);
        step.verified = self.windows.cursor_position().is_ok_and(|p| p == point);
        if !step.verified {
            step.warnings
                .push("the pointer is not where it was sent".into());
        }
        Ok(step)
    }

    /// The screen points of a mouse action and what lies under them. The element under the
    /// first point, with a ref, is the action's target; [`Pointer::beneath`] is what a click
    /// there acts on, or for a drag the element at the drop point.
    async fn resolve_pointer(
        &self,
        session: &Session,
        ends: &[&ScreenPoint],
        ctx: &OperationContext,
    ) -> WinwrightResult<(Resolved, Pointer)> {
        let points = ends
            .iter()
            .map(|p| self.screen_point(p))
            .collect::<WinwrightResult<Vec<_>>>()?;
        let hit = self
            .uia
            .inspect(InspectTarget::Point(points[0]), ctx)
            .await?;
        if let Err(err) = self.guard_self(hit.props.process_id, &hit.props.label()) {
            self.release(vec![hit.key]).await;
            return Err(err);
        }
        let beneath = match points.get(1) {
            Some(&drop) => {
                let dropped = match self.uia.inspect(InspectTarget::Point(drop), ctx).await {
                    Ok(dropped) => dropped,
                    Err(err) => {
                        self.release(vec![hit.key]).await;
                        return Err(err);
                    }
                };
                self.release(vec![dropped.key]).await;
                dropped.props
            }
            None => clicked_element(&hit.props, &hit.ancestors).clone(),
        };
        if let Err(err) = self.guard_self(beneath.process_id, &beneath.label()) {
            self.release(vec![hit.key]).await;
            return Err(err);
        }
        let (reference, window) = self.remember(session, &hit, None).await;
        let target = Resolved {
            reference,
            key: hit.key,
            props: hit.props,
            window,
        };
        Ok((target, Pointer { points, beneath }))
    }

    /// A mouse point in screen pixels. One relative to a window must fall inside it.
    pub(crate) fn screen_point(&self, p: &ScreenPoint) -> WinwrightResult<PhysicalPoint> {
        let Some(selector) = &p.window else {
            let point = PhysicalPoint { x: p.x, y: p.y };
            self.validate_virtual_point(point)?;
            return Ok(point);
        };
        let bounds = self.find_window(selector)?.bounds;
        let point = PhysicalPoint {
            x: bounds.left.saturating_add(p.x),
            y: bounds.top.saturating_add(p.y),
        };
        if p.x < 0 || p.y < 0 || !bounds.contains(point) {
            return Err(WinwrightError::invalid(format!(
                "{},{} is outside window {} ({}x{} pixels)",
                p.x,
                p.y,
                selector.describe(),
                bounds.width(),
                bounds.height()
            )));
        }
        Ok(point)
    }

    async fn press(
        &self,
        r: Option<&Resolved>,
        keys: &[Key],
        ctx: &OperationContext,
    ) -> WinwrightResult<Step> {
        validate_chord(keys).map_err(WinwrightError::invalid)?;
        let input = self.input()?;
        let mut step = Step::new(ActionMethod::PhysicalKeyboard);
        if let Some(r) = r {
            ensure_enabled(r)?;
            step.baseline = Some(self.focus_target(r, ctx).await?);
        }
        input.press_keys(keys, ctx).await?;
        Ok(step)
    }

    async fn read_text(
        &self,
        r: &Resolved,
        max_chars: u32,
        ctx: &OperationContext,
    ) -> WinwrightResult<Step> {
        if is_sensitive(&r.props) {
            return Err(WinwrightError::SensitiveField { element: r.label() });
        }
        let out = self
            .pattern(
                r,
                UiPatternAction::GetText {
                    max_chars: max_chars.clamp(1, 1_000_000),
                },
                ctx,
            )
            .await?;
        let (text, source) = out.text.unwrap_or_default();
        let mut step = Step::new(match source {
            "TextPattern" => ActionMethod::TextPattern,
            "ValuePattern" => ActionMethod::ValuePattern,
            _ => ActionMethod::Name,
        });
        step.verified = true;
        step.text = Some(text);
        Ok(step)
    }

    /// Selects an item: the target itself, or `option` inside a combo box / list / tab / tree.
    /// Selects an item: by SelectionItemPattern, or with a real click where that would not tell
    /// the app (see [`selects_by_click`]).
    async fn select_item(&self, r: &Resolved, ctx: &OperationContext) -> WinwrightResult<Step> {
        if selects_by_click(&r.props) && self.input.is_some() {
            let mut step = self.physical_click(r, MouseButton::Left, 1, ctx).await?;
            step.warnings.clear();
            step.expect = Some(Expect::Selected);
            return Ok(step);
        }
        let out = self.pattern(r, UiPatternAction::Select, ctx).await?;
        let mut step = Step::new(ActionMethod::SelectionItemPattern);
        step.verified = out
            .props_after
            .as_ref()
            .is_some_and(|a| a.selected == Some(true));
        step.after = out.props_after;
        step.expect = Some(Expect::Selected);
        Ok(step)
    }

    async fn select(
        &self,
        session: &Session,
        r: &Resolved,
        option: Option<&str>,
        ctx: &OperationContext,
    ) -> WinwrightResult<Step> {
        ensure_enabled(r)?;
        let Some(option) = option else {
            require(r, UiPattern::SelectionItem)?;
            return self.select_item(r, ctx).await;
        };
        if option.trim().is_empty() {
            // An empty option would "contain"-match every item.
            return Err(WinwrightError::invalid("option is empty"));
        }
        let is_combo = r.props.role == ControlRole::ComboBox;
        let was_collapsed = r.props.has_pattern(UiPattern::ExpandCollapse)
            && r.props.expand_state == Some(ExpandState::Collapsed);
        // A classic drop-down may need Enter to commit; its window must be in front before the
        // list opens, because activating it later would close the list.
        if is_combo
            && self.input.is_some()
            && let Some(window) = r.window
            && self.windows.foreground_window()?.map(|w| w.hwnd) != Some(window)
        {
            let _ = self.focus_window_off_thread(window).await;
        }
        if was_collapsed {
            // Many combo boxes only materialize their items while open.
            let _ = self.pattern(r, UiPatternAction::Expand, ctx).await;
            if self.input.is_some()
                && let Ok(after) = self.uia.refresh(r.key, ctx).await
                && after.expand_state == Some(ExpandState::Collapsed)
            {
                // HTML <select> and custom combos sometimes ignore UIA Expand; click to open.
                let _ = self.physical_click(r, MouseButton::Left, 1, ctx).await;
            }
        }
        let chosen = self.choose_option(session, r, option, is_combo, ctx).await;
        // Success or not, a drop-down this action opened does not stay open.
        self.collapse_if_opened(r, was_collapsed, ctx).await;
        let (mut step, expected) = chosen?;
        let shows_expected = |p: &UiProps| {
            p.value
                .as_deref()
                .is_some_and(|v| v.trim().eq_ignore_ascii_case(&expected))
        };
        let now = self.uia.refresh(r.key, ctx).await?;
        if is_combo {
            step.verified = shows_expected(&now);
            step.expect = Some(Expect::Value(expected.clone()));
            if !step.verified {
                step.warnings.push(format!(
                    "the combo box still shows {:?}, not {expected:?}",
                    redacted_value(&now).unwrap_or_default()
                ));
            }
        } else if !step.verified {
            step.verified = shows_expected(&now);
        }
        step.after = Some(now);
        Ok(step)
    }

    /// Scrolls an off-screen item into view and updates `item.props` with the post-scroll state.
    async fn scroll_item_fresh(&self, item: &mut Resolved, ctx: &OperationContext) {
        if !item.props.offscreen || !item.props.has_pattern(UiPattern::ScrollItem) {
            return;
        }
        let scrolled = self
            .pattern(item, UiPatternAction::ScrollIntoView, ctx)
            .await;
        if let Ok(out) = scrolled
            && let Some(after) = out.props_after
        {
            item.props = after;
        } else if let Ok(refreshed) = self.uia.refresh(item.key, ctx).await {
            item.props = refreshed;
        }
    }

    /// Clickable point for an option item that is currently on-screen (never returns a stale
    /// off-screen coordinate).
    fn visible_item_point(&self, props: &UiProps) -> Option<PhysicalPoint> {
        if props.offscreen {
            return None;
        }
        let bounds = props.bounds?;
        let mut areas = Vec::new();
        if let Some(screen) = self.windows.virtual_screen() {
            areas.push(screen);
        }
        visible_click_point(Some(bounds.center()), Some(bounds), &areas)
    }

    /// Selects or invokes `option` (or writes it into an editable container) and commits a
    /// classic drop-down whose list is still open. Returns the step and the text the container
    /// must show afterwards (combo boxes are verified by value).
    async fn choose_option(
        &self,
        session: &Session,
        r: &Resolved,
        option: &str,
        is_combo: bool,
        ctx: &OperationContext,
    ) -> WinwrightResult<(Step, String)> {
        let (mut step, expected) = match self.find_item(session, r, option, ctx).await {
            Ok(mut item) => {
                self.scroll_item_fresh(&mut item, ctx).await;
                if !is_combo && selects_by_click(&item.props) && self.input.is_some() {
                    let clicked = self.select_item(&item, ctx).await;
                    let selected = match &clicked {
                        Ok(_) => self
                            .poll_until(&item, ctx, |p| p.selected == Some(true))
                            .await
                            .is_some(),
                        Err(_) => false,
                    };
                    self.release(vec![item.key]).await;
                    let mut step = clicked?;
                    step.verified = selected;
                    return Ok((step, item.props.name.trim().to_owned()));
                }
                let (action, method) = if item.props.has_pattern(UiPattern::SelectionItem) {
                    (UiPatternAction::Select, ActionMethod::SelectionItemPattern)
                } else if item.props.has_pattern(UiPattern::Invoke) {
                    (UiPatternAction::Invoke, ActionMethod::InvokePattern)
                } else if is_combo && self.input.is_some() {
                    let Some(pt) = self.visible_item_point(&item.props) else {
                        self.release(vec![item.key]).await;
                        return Err(WinwrightError::UnsupportedPattern {
                            element: item.label(),
                            pattern: "SelectionItem/Invoke".into(),
                        });
                    };
                    let expected = item.props.name.trim().to_owned();
                    self.release(vec![item.key]).await;
                    self.input()?.click(pt, MouseButton::Left, 1, ctx).await?;
                    let mut step = Step::new(ActionMethod::PhysicalClick);
                    step.warnings
                        .push("clicked combo option directly (no SelectionItem/Invoke)".into());
                    return Ok((step, expected));
                } else {
                    self.release(vec![item.key]).await;
                    return Err(WinwrightError::UnsupportedPattern {
                        element: item.label(),
                        pattern: "SelectionItem/Invoke".into(),
                    });
                };
                let expected = item.props.name.trim().to_owned();
                let out = match self.pattern(&item, action, ctx).await {
                    Ok(out) => out,
                    Err(e) => {
                        self.release(vec![item.key]).await;
                        return Err(e);
                    }
                };
                if let Some(after) = &out.props_after {
                    item.props = after.clone();
                }
                let mut step = Step::new(method);
                // For lists/tabs/trees the item's own state is the truth; a combo box is
                // checked by its value.
                step.verified = !is_combo
                    && out
                        .props_after
                        .as_ref()
                        .is_some_and(|a| a.selected == Some(true));
                // HTML <select> and Win32 Font dialog comboboxes often ignore UIA Select alone;
                // refresh the item's post-scroll/post-select bounds before falling back to a click,
                // then to ValuePattern on editable combos if the item stayed off-screen or ignored clicks.
                let combo_matches = |p: &UiProps| {
                    p.value
                        .as_deref()
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case(&expected))
                };
                if is_combo
                    && let Ok(now) = self.uia.refresh(r.key, ctx).await
                    && !combo_matches(&now)
                    && now.expand_state != Some(ExpandState::Collapsed)
                {
                    let mut clicked_fallback = false;
                    if let Some(input) = self.input.as_deref() {
                        if let Ok(refreshed) = self.uia.refresh(item.key, ctx).await {
                            item.props = refreshed;
                        }
                        if item.props.offscreen {
                            self.scroll_item_fresh(&mut item, ctx).await;
                        }
                        if let Some(pt) = self.visible_item_point(&item.props) {
                            let _ = input.click(pt, MouseButton::Left, 1, ctx).await;
                            clicked_fallback = true;
                            step.warnings
                                .push("clicked combo option to commit selection".into());
                        }
                    }
                    let committed =
                        clicked_fallback && self.poll_until(r, ctx, combo_matches).await.is_some();
                    if !committed
                        && r.props.has_pattern(UiPattern::Value)
                        && r.props.value_read_only == Some(false)
                        && let Ok(set_out) = self
                            .pattern(r, UiPatternAction::SetValue(expected.clone()), ctx)
                            .await
                    {
                        if set_out.props_after.as_ref().is_some_and(combo_matches) {
                            step.method = ActionMethod::ValuePattern;
                        }
                        step.warnings
                            .push("set editable combo box value to commit option".into());
                    }
                }
                self.release(vec![item.key]).await;
                (step, expected)
            }
            Err(WinwrightError::ElementNotFound { .. })
                if r.props.has_pattern(UiPattern::Value)
                    && r.props.value_read_only == Some(false) =>
            {
                let out = self
                    .pattern(r, UiPatternAction::SetValue(option.to_owned()), ctx)
                    .await?;
                let mut step = Step::new(ActionMethod::ValuePattern);
                step.verified =
                    out.props_after.as_ref().and_then(|a| a.value.as_deref()) == Some(option);
                (step, option.trim().to_owned())
            }
            Err(e) => return Err(e),
        };
        if is_combo {
            let now = self.uia.refresh(r.key, ctx).await?;
            if now.expand_state == Some(ExpandState::Expanded) {
                // Classic Win32 drop-downs only highlight the item on Select and revert when
                // the list is closed; Enter commits it (spec §11 keyboard fallback). Only while
                // this combo's list is open, focused, and its window is in front, so the key
                // cannot reach anything else. Modern combos close themselves on Select.
                let foreground = self.windows.foreground_window()?.map(|w| w.hwnd);
                let safe = now.focused && foreground.is_some() && foreground == r.window;
                tracing::debug!(
                    safe,
                    focused = now.focused,
                    "drop-down still open after Select"
                );
                if let Some(input) = self.input.as_deref()
                    && safe
                {
                    input.press_keys(&[Key::Enter], ctx).await?;
                    step.warnings
                        .push("committed the drop-down choice with Enter".into());
                }
            }
        }
        Ok((step, expected))
    }

    /// Closes a drop-down this action opened, if it is still open.
    async fn collapse_if_opened(&self, r: &Resolved, opened: bool, ctx: &OperationContext) {
        if opened
            && let Ok(now) = self.uia.refresh(r.key, ctx).await
            && now.expand_state == Some(ExpandState::Expanded)
        {
            let _ = self.pattern(r, UiPatternAction::Collapse, ctx).await;
        }
    }

    /// Finds `option` among the target's descendants (exact name, else a unique contains).
    async fn find_item(
        &self,
        _session: &Session,
        container: &Resolved,
        option: &str,
        ctx: &OperationContext,
    ) -> WinwrightResult<Resolved> {
        let tree = self
            .uia
            .capture_tree(
                UiTreeRequest {
                    root: winwright_contracts::backend::TreeRoot::Element(container.key),
                    max_depth: 6,
                    max_nodes: 3_000,
                    max_children: 2_000,
                    include_offscreen: true,
                },
                ctx,
            )
            .await?;
        let mut all = Vec::new();
        let mut exact = Vec::new();
        let mut partial = Vec::new();
        fn walk<'a>(
            n: &'a winwright_contracts::backend::UiNode,
            depth: usize,
            all: &mut Vec<winwright_contracts::backend::ElementKey>,
            exact: &mut Vec<&'a winwright_contracts::backend::UiNode>,
            partial: &mut Vec<&'a winwright_contracts::backend::UiNode>,
            option: &str,
        ) {
            all.push(n.key);
            let item_role = matches!(
                n.props.role,
                ControlRole::ListItem
                    | ControlRole::TreeItem
                    | ControlRole::TabItem
                    | ControlRole::MenuItem
                    | ControlRole::DataItem
                    | ControlRole::RadioButton
            );
            if depth > 0 && item_role {
                let name = n.props.name.trim().to_lowercase();
                if name == option {
                    exact.push(n);
                } else if name.contains(option) {
                    partial.push(n);
                }
            }
            for c in &n.children {
                walk(c, depth + 1, all, exact, partial, option);
            }
        }
        let want = option.trim().to_lowercase();
        walk(&tree.root, 0, &mut all, &mut exact, &mut partial, &want);
        // The same element can surface twice through provider quirks; count it once.
        let dedupe = |v: &mut Vec<&winwright_contracts::backend::UiNode>| {
            let mut seen = std::collections::HashSet::new();
            v.retain(|n| n.props.runtime_id.is_empty() || seen.insert(n.props.runtime_id.clone()));
        };
        dedupe(&mut exact);
        dedupe(&mut partial);
        let pick = match (exact.len(), partial.len()) {
            (1, _) => Some(exact[0]),
            (0, 1) => Some(partial[0]),
            _ => None,
        };
        let ambiguous = exact.len() > 1 || (exact.is_empty() && partial.len() > 1);
        let picked = pick.map(|n| Resolved {
            reference: String::new(),
            key: n.key,
            props: n.props.clone(),
            window: container.window,
        });
        let keep = picked.as_ref().map(|p| p.key);
        self.release(all.into_iter().filter(|k| Some(*k) != keep).collect())
            .await;
        match picked {
            Some(p) => Ok(p),
            None if ambiguous => Err(WinwrightError::ElementAmbiguous {
                locator: format!("option {option:?} in {}", container.label()),
                matches: exact
                    .iter()
                    .chain(partial.iter())
                    .take(10)
                    .map(|n| n.props.label())
                    .collect(),
            }),
            None => Err(WinwrightError::ElementNotFound {
                locator: format!("option {option:?} in {}", container.label()),
            }),
        }
    }

    /// Top-level window control (spec §17). Audited.
    pub async fn window_action(
        &self,
        session: &Session,
        action: WindowAction,
    ) -> WinwrightResult<ActionResult> {
        let started = Instant::now();
        let tool = action.name();
        let mut target = None;
        let mut confirmed = false;
        let result = self
            .window_action_inner(session, action, &mut target, &mut confirmed)
            .await;
        let method = result.as_ref().ok().map(|r| r.method);
        self.record(
            session,
            tool,
            target.as_ref(),
            method,
            &result,
            confirmed,
            started,
        );
        result
    }

    async fn window_action_inner(
        &self,
        session: &Session,
        action: WindowAction,
        audit_target: &mut Option<TargetSummary>,
        confirmed: &mut bool,
    ) -> WinwrightResult<ActionResult> {
        let started = Instant::now();
        let ctx = session.operation(self.timeout())?;
        let window = self.find_window(action.selector())?;
        let label = window_label(&window.title, &window.process_name);
        self.guard_self(window.process_id, &format!("Window {label}"))?;
        if self.windows.is_more_privileged(window.process_id) {
            return Err(WinwrightError::UipiBlocked { target: label });
        }
        let size = |r: &PhysicalRect| {
            (
                i64::from(r.right) - i64::from(r.left),
                i64::from(r.bottom) - i64::from(r.top),
            )
        };
        let expected_bounds = match &action {
            WindowAction::Move { x, y, .. } => {
                let (w, h) = size(&window.bounds);
                Some(window_rect(*x, *y, w, h)?)
            }
            WindowAction::Resize { width, height, .. } => Some(window_rect(
                window.bounds.left,
                window.bounds.top,
                i64::from(*width),
                i64::from(*height),
            )?),
            WindowAction::SetBounds { bounds, .. } => {
                let (w, h) = size(bounds);
                Some(window_rect(bounds.left, bounds.top, w, h)?)
            }
            _ => None,
        };
        let mut lease = Some(self.lease.try_acquire(&session.id)?);
        let proposed = ProposedAction {
            tool: action.name().into(),
            capability: Capability::WindowControl,
            risk: if matches!(action, WindowAction::Close { .. }) {
                ActionRisk::Sensitive
            } else {
                ActionRisk::Normal
            },
            target: Some(TargetSummary {
                process: Some(window.process_name.clone()),
                window: Some(window.title.clone()),
                role: Some("Window".into()),
                name: None,
            }),
        };
        *audit_target = proposed.target.clone();
        let verb = action
            .name()
            .trim_start_matches("window_")
            .replace('_', " ");
        *confirmed = self
            .permit(
                session,
                proposed,
                format!("{verb} window {label}"),
                &mut lease,
            )
            .await?;
        let hwnd = window.hwnd;
        let mut warnings = Vec::new();
        match &action {
            WindowAction::Focus { .. } => self.focus_window_off_thread(hwnd).await?,
            WindowAction::Move { .. }
            | WindowAction::Resize { .. }
            | WindowAction::SetBounds { .. } => self
                .windows
                .set_window_bounds(hwnd, expected_bounds.expect("bounds action"))?,
            WindowAction::Minimize { .. } => self
                .windows
                .set_window_state(hwnd, WindowVisualState::Minimized)?,
            WindowAction::Maximize { .. } => self
                .windows
                .set_window_state(hwnd, WindowVisualState::Maximized)?,
            WindowAction::Restore { .. } => self
                .windows
                .set_window_state(hwnd, WindowVisualState::Normal)?,
            WindowAction::Close { .. } => self.windows.close_window(hwnd)?,
        }
        // Verify by polling the window's state.
        let deadline = Instant::now()
            + Duration::from_millis(if matches!(action, WindowAction::Close { .. }) {
                2_000
            } else {
                800
            });
        let verified = loop {
            let now = self.windows.window(hwnd)?;
            let ok = match (&action, &now) {
                (WindowAction::Close { .. }, None) => true,
                (WindowAction::Close { .. }, Some(_)) => false,
                (_, None) => false,
                (WindowAction::Focus { .. }, Some(w)) => w.foreground,
                (WindowAction::Minimize { .. }, Some(w)) => w.minimized,
                (WindowAction::Maximize { .. }, Some(w)) => w.maximized,
                (WindowAction::Restore { .. }, Some(w)) => !w.minimized && !w.maximized,
                (_, Some(w)) => expected_bounds.is_some_and(|e| {
                    (w.bounds.left - e.left).abs() <= 2
                        && (w.bounds.top - e.top).abs() <= 2
                        && (w.bounds.right - e.right).abs() <= 2
                        && (w.bounds.bottom - e.bottom).abs() <= 2
                }),
            };
            if ok || Instant::now() >= deadline || ctx.cancel.is_cancelled() {
                break ok;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        if !verified {
            warnings.push(match action {
                WindowAction::Close { .. } => {
                    "the window is still open (it may be asking to save changes)".to_owned()
                }
                _ => "the window did not reach the requested state".to_owned(),
            });
        }
        Ok(ActionResult {
            success: true,
            executed: true,
            verified,
            method: ActionMethod::WindowApi,
            target: format!(
                "Window {}",
                window_label(&window.title, &window.process_name)
            ),
            reference: None,
            duration_ms: started.elapsed().as_millis() as u64,
            after: None,
            text: None,
            opened_windows: Vec::new(),
            closed_windows: if matches!(action, WindowAction::Close { .. }) && verified {
                vec![window_label(&window.title, &window.process_name)]
            } else {
                Vec::new()
            },
            focus: None,
            warnings,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_by_position_acts_on_the_nearest_clickable_element() {
        let props = |role, name: &str| UiProps {
            role,
            name: name.to_owned(),
            ..UiProps::default()
        };
        let window = props(ControlRole::Window, "Files");
        let delete = props(ControlRole::Button, "Delete");
        let icon = props(ControlRole::Image, "");
        // An icon inside a button is the button.
        let ancestors = [window.clone(), delete.clone()];
        assert_eq!(clicked_element(&icon, &ancestors).name, "Delete");
        // A button hit directly is itself.
        assert_eq!(
            clicked_element(&delete, std::slice::from_ref(&window)).name,
            "Delete"
        );
        // Nothing clickable around a canvas: the canvas itself.
        let canvas = props(ControlRole::Pane, "Canvas");
        assert_eq!(clicked_element(&canvas, &[window]).name, "Canvas");
        // Patterns count, whatever the role.
        let mut item = props(ControlRole::Custom, "Remove");
        item.patterns.push(UiPattern::Invoke);
        assert_eq!(clicked_element(&icon, &[item]).name, "Remove");
    }

    #[test]
    fn a_dialog_inside_a_window_is_found_around_its_button() {
        let node = |role, name: &str, id: i32, children| UiNode {
            key: winwright_contracts::backend::ElementKey {
                worker_epoch: 0,
                slot: id as u64,
            },
            props: UiProps {
                role,
                name: name.to_owned(),
                runtime_id: vec![id],
                ..UiProps::default()
            },
            children,
            children_total: 0,
        };
        let tree = node(
            ControlRole::Window,
            "Files",
            1,
            vec![
                node(ControlRole::Button, "Delete", 2, vec![]),
                node(
                    ControlRole::Dialog,
                    "Delete 3 items?",
                    3,
                    vec![node(
                        ControlRole::Group,
                        "",
                        4,
                        vec![node(ControlRole::Button, "Yes", 5, vec![])],
                    )],
                ),
            ],
        );
        let around = dialog_around(&tree, &[5], None).map(|d| d.props.name.as_str());
        assert_eq!(around, Some("Delete 3 items?"));
        // A button outside any dialog, an unknown element, and no runtime id: none.
        assert!(dialog_around(&tree, &[2], None).is_none());
        assert!(dialog_around(&tree, &[99], None).is_none());
        assert!(dialog_around(&tree, &[], None).is_none());
    }

    #[test]
    fn win32_list_and_tab_items_are_selected_by_click() {
        let item = |role, framework: &str| UiProps {
            role,
            framework_id: framework.to_owned(),
            ..UiProps::default()
        };
        assert!(selects_by_click(&item(ControlRole::ListItem, "Win32")));
        assert!(selects_by_click(&item(ControlRole::TabItem, "Win32")));
        // Other frameworks tell their app themselves; tree items notify too.
        assert!(!selects_by_click(&item(ControlRole::ListItem, "XAML")));
        assert!(!selects_by_click(&item(ControlRole::ListItem, "WPF")));
        assert!(!selects_by_click(&item(ControlRole::TreeItem, "Win32")));
    }

    #[test]
    fn dragging_files_is_destructive() {
        assert_eq!(
            drag_risk("explorer.exe", "notepad.exe"),
            ActionRisk::Destructive
        );
        assert_eq!(
            drag_risk("chrome.exe", "Explorer.EXE"),
            ActionRisk::Destructive
        );
        assert_eq!(drag_risk("mspaint.exe", "mspaint.exe"), ActionRisk::Normal);
    }

    #[test]
    fn text_splits_into_keystrokes() {
        assert_eq!(
            keystrokes("a😀\r\nb\nc"),
            ["a", "😀", "\r\n", "b", "\n", "c"]
        );
        assert!(keystrokes("").is_empty());
    }

    #[test]
    fn typing_into_a_document_is_judged_by_its_text() {
        // Appended at the caret, or typed over a selection: arrived.
        assert!(arrived("", "Hello, Ada.", "Hello, Ada."));
        assert!(arrived("Dear Ann,\n", "Dear Ann,\nHello", "Hello"));
        assert!(arrived("garbled", "Hello, Ada.\n", "Hello, Ada."));
        // Rich edit controls store line breaks as \r.
        let after = line_breaks_as_newlines("one\rtwo");
        assert!(arrived("", &after, "one\ntwo"));
        // Garbled, lost, or typed twice: not arrived.
        assert!(!arrived("", "Hlelo, Aad.", "Hello, Ada."));
        assert!(!arrived("", "", "Hello, Ada."));
        assert!(!arrived(
            "Hello, Ada.",
            "Hello, Ada.Hello, Ada.Hello, Ada.",
            "Hello, Ada."
        ));
    }

    #[test]
    fn expect_normalizes_line_breaks_for_exact_and_typed_values() {
        let p = UiProps {
            value: Some("line1\r\nline2\rline3".into()),
            ..UiProps::default()
        };
        assert!(Expect::ExactValue("line1\nline2\nline3".into()).met(&p));
        assert!(
            Expect::Typed {
                before: Some("line1".into()),
                text: "line2\nline3".into(),
            }
            .met(&p)
        );
    }

    #[test]
    fn hit_matches_target_supports_empty_runtime_id() {
        let bounds = Some(PhysicalRect::new(10, 10, 100, 40));
        let target = UiProps {
            process_id: 42,
            control_type_id: 50000,
            automation_id: "btn".into(),
            class_name: "Button".into(),
            name: "OK".into(),
            bounds,
            ..UiProps::default()
        };
        let other = UiProps {
            name: "Popup".into(),
            ..target.clone()
        };
        assert!(hit_matches_target(&target, bounds, &target, &[]));
        assert!(hit_matches_target(
            &target,
            bounds,
            &other,
            std::slice::from_ref(&target)
        ));
        assert!(!hit_matches_target(&target, bounds, &other, &[]));
    }

    #[test]
    fn benign_win_arrow_chords_are_allowed_without_weakening_sensitive_ones() {
        for arrow in [Key::Left, Key::Right, Key::Up, Key::Down] {
            assert!(is_benign_win_chord(&[Key::Win, arrow]), "{arrow:?}");
        }
        assert!(!is_benign_win_chord(&[Key::Win]));
        assert!(!is_benign_win_chord(&[Key::Win, Key::Char('r')]));
        assert!(!is_benign_win_chord(&[Key::Win, Key::Char('x')]));
        assert!(!is_benign_win_chord(&[Key::Win, Key::Shift, Key::Left]));
    }

    #[test]
    fn ribbon_keytip_popups_are_filtered_from_window_diffs() {
        let base = |title: &str, class_name: &str| WindowInfo {
            hwnd: 1,
            title: title.into(),
            class_name: class_name.into(),
            process_id: 1,
            process_name: "WINWORD.EXE".into(),
            bounds: PhysicalRect::new(0, 0, 200, 100),
            minimized: false,
            maximized: false,
            foreground: false,
            topmost: false,
            owner_hwnd: None,
        };
        assert!(is_transient_keytip(&base("KeyTip", "NetUIHWND")));
        assert!(is_transient_keytip(&base("O\u{200c}", "HwndWrapper")));
        assert!(is_transient_keytip(&base("V\u{200c}", "Other")));
        let mut tiny = base("x", "Popup");
        tiny.owner_hwnd = Some(99);
        tiny.bounds = PhysicalRect::new(0, 0, 24, 24);
        assert!(is_transient_keytip(&tiny));
        assert!(!is_transient_keytip(&base("Document1 - Word", "OpusApp")));
        assert!(!is_transient_keytip(&base(
            "New tab - Microsoft\u{200b} Edge",
            "Chrome_WidgetWin_1"
        )));
    }

    #[test]
    fn contenteditable_nbsp_matches_space() {
        assert!(arrived("", "hello\u{00a0}world", "hello world"));
        assert!(Expect::ExactValue("a b".into()).met(&UiProps {
            value: Some("a\u{00a0}b".into()),
            ..UiProps::default()
        }));
    }

    #[test]
    fn partially_offscreen_click_targets_visible_intersection() {
        let screen = PhysicalRect::new(0, 0, 1920, 1080);
        // Right half extends off-screen; raw center (1930, 120) is outside screen.
        let half_off = PhysicalRect::new(1880, 100, 1980, 140);
        assert_eq!(
            visible_click_point(Some(half_off.center()), Some(half_off), &[screen]),
            Some(PhysicalPoint { x: 1900, y: 120 })
        );
        // Entirely off-screen returns None.
        let gone = PhysicalRect::new(2000, 100, 2100, 140);
        assert_eq!(visible_click_point(None, Some(gone), &[screen]), None);
        // Candidate already inside visible intersection is preserved (e.g. Name cell).
        let name_pt = PhysicalPoint { x: 1890, y: 120 };
        assert_eq!(
            visible_click_point(Some(name_pt), Some(half_off), &[screen]),
            Some(name_pt)
        );
    }

    #[test]
    fn clipboard_paste_triggers_for_long_multiline_or_unicode_and_respects_policy() {
        assert!(!should_clipboard_paste("", false, false));
        assert!(!should_clipboard_paste(
            "short ascii \"quotes\"",
            false,
            false
        ));
        assert!(!should_clipboard_paste(&"a".repeat(32), false, false));
        assert!(should_clipboard_paste(&"a".repeat(33), false, false));
        assert!(should_clipboard_paste("line1\nline2", false, false));
        assert!(should_clipboard_paste("line1\rline2", false, false));
        assert!(should_clipboard_paste("héllo 😀", false, false));
        assert!(!should_clipboard_paste("secret\nline2", true, false));
        assert!(should_clipboard_paste("secret\nline2", true, true));
    }
}
