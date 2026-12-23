//! Cached-property reads. Snapshots use a slim cache request containing only the properties and
//! patterns needed for tree compression, redaction, and locators; `inspect`/`refresh` request the
//! full set.

use windows::Win32::UI::Accessibility::*;
use winwright_contracts::backend::UiProps;
use winwright_contracts::element::{ControlRole, ExpandState, ToggleState, UiPattern};
use winwright_contracts::geometry::PhysicalRect;

use crate::com::{OwnedVariant, platform, take_i32_safearray};

/// Minimal property set needed for snapshots, redaction, and locators.
const SNAPSHOT_PROPERTIES: &[UIA_PROPERTY_ID] = &[
    UIA_ControlTypePropertyId,
    UIA_NamePropertyId,
    UIA_AutomationIdPropertyId,
    UIA_ClassNamePropertyId,
    UIA_FrameworkIdPropertyId,
    UIA_ProcessIdPropertyId,
    UIA_NativeWindowHandlePropertyId,
    UIA_RuntimeIdPropertyId,
    UIA_BoundingRectanglePropertyId,
    UIA_IsEnabledPropertyId,
    UIA_IsOffscreenPropertyId,
    UIA_HasKeyboardFocusPropertyId,
    UIA_IsPasswordPropertyId,
    UIA_LabeledByPropertyId,
    UIA_IsDialogPropertyId,
    UIA_ValueIsReadOnlyPropertyId,
    UIA_ToggleToggleStatePropertyId,
    UIA_ExpandCollapseExpandCollapseStatePropertyId,
    UIA_SelectionItemIsSelectedPropertyId,
];

/// Extra properties fetched only for full `inspect` / `refresh` / `execute` reads.
const EXTRA_INSPECT_PROPERTIES: &[UIA_PROPERTY_ID] = &[
    UIA_HelpTextPropertyId,
    UIA_IsKeyboardFocusablePropertyId,
    UIA_ScrollHorizontalScrollPercentPropertyId,
    UIA_ScrollVerticalScrollPercentPropertyId,
];

/// Pattern availability flags needed for snapshot rendering, redaction, and action dispatch.
const SNAPSHOT_PATTERNS: &[(UIA_PROPERTY_ID, UiPattern)] = &[
    (UIA_IsInvokePatternAvailablePropertyId, UiPattern::Invoke),
    (
        UIA_IsSelectionPatternAvailablePropertyId,
        UiPattern::Selection,
    ),
    (
        UIA_IsSelectionItemPatternAvailablePropertyId,
        UiPattern::SelectionItem,
    ),
    (UIA_IsValuePatternAvailablePropertyId, UiPattern::Value),
    (
        UIA_IsRangeValuePatternAvailablePropertyId,
        UiPattern::RangeValue,
    ),
    (UIA_IsScrollPatternAvailablePropertyId, UiPattern::Scroll),
    (
        UIA_IsScrollItemPatternAvailablePropertyId,
        UiPattern::ScrollItem,
    ),
    (
        UIA_IsExpandCollapsePatternAvailablePropertyId,
        UiPattern::ExpandCollapse,
    ),
    (UIA_IsTogglePatternAvailablePropertyId, UiPattern::Toggle),
    (UIA_IsTextPatternAvailablePropertyId, UiPattern::Text),
    (UIA_IsWindowPatternAvailablePropertyId, UiPattern::Window),
    (
        UIA_IsGridItemPatternAvailablePropertyId,
        UiPattern::GridItem,
    ),
    (
        UIA_IsTableItemPatternAvailablePropertyId,
        UiPattern::TableItem,
    ),
    // TextEdit is actionable: snapshots must see it to keep text-edit-only controls.
    (
        UIA_IsTextEditPatternAvailablePropertyId,
        UiPattern::TextEdit,
    ),
];

/// Additional pattern flags fetched only for full `inspect` / `refresh` reads.
const EXTRA_INSPECT_PATTERNS: &[(UIA_PROPERTY_ID, UiPattern)] = &[
    (
        UIA_IsTransformPatternAvailablePropertyId,
        UiPattern::Transform,
    ),
    (UIA_IsGridPatternAvailablePropertyId, UiPattern::Grid),
    (UIA_IsTablePatternAvailablePropertyId, UiPattern::Table),
    (
        UIA_IsLegacyIAccessiblePatternAvailablePropertyId,
        UiPattern::LegacyIAccessible,
    ),
    (
        UIA_IsVirtualizedItemPatternAvailablePropertyId,
        UiPattern::VirtualizedItem,
    ),
    (
        UIA_IsItemContainerPatternAvailablePropertyId,
        UiPattern::ItemContainer,
    ),
    (UIA_IsDragPatternAvailablePropertyId, UiPattern::Drag),
    (
        UIA_IsDropTargetPatternAvailablePropertyId,
        UiPattern::DropTarget,
    ),
];

/// Longest value string kept from a provider; snapshots truncate further for display.
const MAX_VALUE_CHARS: usize = 1_024;
const MIN_CANVAS_SIDE: i32 = 100;

/// Builds a UIA cache request: slim for tree walks/snapshots (`full = false`), full for element
/// inspection and pattern execution (`full = true`).
pub fn cache_request(
    automation: &IUIAutomation,
    scope: TreeScope,
    full: bool,
) -> Result<IUIAutomationCacheRequest, winwright_contracts::WinwrightError> {
    // SAFETY: plain COM calls on live interfaces owned by the worker thread.
    unsafe {
        let request = automation
            .CreateCacheRequest()
            .map_err(|e| platform("CreateCacheRequest", &e))?;
        let extra_props = if full { EXTRA_INSPECT_PROPERTIES } else { &[] };
        let extra_patterns = if full { EXTRA_INSPECT_PATTERNS } else { &[] };
        for &id in SNAPSHOT_PROPERTIES.iter().chain(extra_props.iter()).chain(
            SNAPSHOT_PATTERNS
                .iter()
                .chain(extra_patterns.iter())
                .map(|(id, _)| id),
        ) {
            request
                .AddProperty(id)
                .map_err(|e| platform("CacheRequest.AddProperty", &e))?;
        }
        request
            .SetTreeScope(scope)
            .map_err(|e| platform("CacheRequest.SetTreeScope", &e))?;
        Ok(request)
    }
}

fn cached(el: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<OwnedVariant> {
    // SAFETY: reads from the client-side cache of a live element owned by this thread.
    unsafe { el.GetCachedPropertyValue(id) }
        .ok()
        .map(OwnedVariant::new)
}

fn cached_bool(el: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> bool {
    cached(el, id).and_then(|v| v.as_bool()).unwrap_or(false)
}

/// True for roles where `LabeledBy` should be fetched even during a slim snapshot walk
/// (password/value detection and `--label` locators).
fn wants_labeled_by(role: ControlRole, has_value: bool) -> bool {
    has_value
        || matches!(
            role,
            ControlRole::Edit
                | ControlRole::ComboBox
                | ControlRole::Spinner
                | ControlRole::Slider
                | ControlRole::CheckBox
                | ControlRole::RadioButton
                | ControlRole::Custom
        )
}

/// Reads cached properties matching the `full` flag used when building the cache request.
/// Individual failures degrade to defaults: a provider omitting one property never hides the node.
pub fn read_props(el: &IUIAutomationElement, full: bool) -> UiProps {
    // SAFETY: cached getters read client-side data of a live element owned by this thread;
    // `GetRuntimeId` returns a SAFEARRAY that `take_i32_safearray` consumes exactly once.
    let mut props = unsafe {
        let text = |r: windows::core::Result<windows::core::BSTR>| {
            r.map(|b| b.to_string()).unwrap_or_default()
        };
        let control_type_id = el.CachedControlType().map(|t| t.0).unwrap_or(0);
        let bounds = el.CachedBoundingRectangle().ok().and_then(|r| {
            let rect = PhysicalRect::new(r.left, r.top, r.right, r.bottom);
            (!rect.is_empty()).then_some(rect)
        });
        UiProps {
            control_type_id,
            role: ControlRole::from_uia(control_type_id, cached_bool(el, UIA_IsDialogPropertyId)),
            name: text(el.CachedName()),
            automation_id: text(el.CachedAutomationId()),
            class_name: text(el.CachedClassName()),
            framework_id: text(el.CachedFrameworkId()),
            help_text: if full {
                text(el.CachedHelpText())
            } else {
                String::new()
            },
            process_id: el.CachedProcessId().map(|p| p as u32).unwrap_or(0),
            native_window_handle: el
                .CachedNativeWindowHandle()
                .ok()
                .filter(|h| !h.is_invalid())
                .map(|h| h.0 as usize as u64),
            runtime_id: el
                .GetRuntimeId()
                .map(|psa| take_i32_safearray(psa))
                .unwrap_or_default(),
            bounds,
            enabled: el.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(false),
            offscreen: el.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(false),
            focused: el
                .CachedHasKeyboardFocus()
                .map(|b| b.as_bool())
                .unwrap_or(false),
            keyboard_focusable: if full {
                el.CachedIsKeyboardFocusable()
                    .map(|b| b.as_bool())
                    .unwrap_or(false)
            } else {
                false
            },
            is_password: el.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(false),
            ..UiProps::default()
        }
    };

    let extra_patterns = if full { EXTRA_INSPECT_PATTERNS } else { &[] };
    props.patterns = SNAPSHOT_PATTERNS
        .iter()
        .chain(extra_patterns.iter())
        .filter(|(id, _)| cached_bool(el, *id))
        .map(|(_, p)| *p)
        .collect();

    if full || wants_labeled_by(props.role, props.has_pattern(UiPattern::Value)) {
        // Only labelled inputs (or full inspects) pay for the cross-process label name read.
        // SAFETY: reads cached element pointer and queries its current name on this thread.
        props.labeled_by = unsafe {
            el.CachedLabeledBy()
                .ok()
                .and_then(|label| label.CurrentName().ok())
                .map(|b| b.to_string())
                .filter(|s| !s.trim().is_empty())
        };
    }

    if props.has_pattern(UiPattern::Value) {
        props.value_read_only = cached(el, UIA_ValueIsReadOnlyPropertyId).and_then(|v| v.as_bool());
    }
    if props.has_pattern(UiPattern::Toggle) {
        props.toggle_state = cached(el, UIA_ToggleToggleStatePropertyId)
            .and_then(|v| v.as_i32())
            .and_then(|s| match s {
                0 => Some(ToggleState::Off),
                1 => Some(ToggleState::On),
                2 => Some(ToggleState::Indeterminate),
                _ => None,
            });
    }
    if props.has_pattern(UiPattern::ExpandCollapse) {
        props.expand_state = cached(el, UIA_ExpandCollapseExpandCollapseStatePropertyId)
            .and_then(|v| v.as_i32())
            .and_then(|s| match s {
                0 => Some(ExpandState::Collapsed),
                1 => Some(ExpandState::Expanded),
                2 => Some(ExpandState::PartiallyExpanded),
                3 => Some(ExpandState::LeafNode),
                _ => None,
            });
    }
    if full && props.has_pattern(UiPattern::Scroll) {
        let percent = |id| cached(el, id).and_then(|v| v.as_f64()).unwrap_or(-1.0);
        props.scroll_percent = Some((
            percent(UIA_ScrollHorizontalScrollPercentPropertyId),
            percent(UIA_ScrollVerticalScrollPercentPropertyId),
        ));
    }
    if props.has_pattern(UiPattern::SelectionItem) {
        props.selected =
            cached(el, UIA_SelectionItemIsSelectedPropertyId).and_then(|v| v.as_bool());
    }
    props
}

/// Roles whose `Value` is short and meaningful in a snapshot. Documents are excluded: their
/// value is the whole text and belongs to an explicit read-text call.
fn wants_value(role: ControlRole) -> bool {
    matches!(
        role,
        ControlRole::Edit
            | ControlRole::ComboBox
            | ControlRole::Spinner
            | ControlRole::DataItem
            | ControlRole::Custom
    )
}

/// True for console buffer elements whose text lives in `TextPattern` rather than `ValuePattern`.
fn is_console_buffer(props: &UiProps) -> bool {
    let class = props.class_name.as_str();
    class.eq_ignore_ascii_case("TermControl")
        || class.eq_ignore_ascii_case("ConsoleWindowClass")
        || class.eq_ignore_ascii_case("CASCADIA_HOSTING_WINDOW_CLASS")
        || (props.role == ControlRole::Document
            && (props.automation_id.eq_ignore_ascii_case("Text Area")
                || props.name.eq_ignore_ascii_case("Text Area")))
}

/// Tail summary of a console buffer read through `TextPattern` (non-empty lines near the end).
fn console_text_summary(raw: &str, max_chars: usize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let count = trimmed.chars().count();
    let summary = if count <= max_chars {
        trimmed.to_owned()
    } else {
        trimmed
            .chars()
            .skip(count - max_chars)
            .collect::<String>()
            .trim_start()
            .to_owned()
    };
    (!summary.is_empty()).then_some(summary)
}

/// Fetches `ValuePattern.Value` live (or a tail summary via `TextPattern` for console buffers)
/// — never for sensitive fields, which are not read at all.
pub fn read_value(el: &IUIAutomationElement, props: &mut UiProps) {
    if winwright_security::is_sensitive(props) {
        return;
    }
    if props.has_pattern(UiPattern::Value) && wants_value(props.role) {
        // SAFETY: live property read on an element owned by this thread.
        let value = unsafe { el.GetCurrentPropertyValue(UIA_ValueValuePropertyId) }
            .ok()
            .map(OwnedVariant::new)
            .and_then(|v| v.as_string());
        props.value = value.map(|v| v.chars().take(MAX_VALUE_CHARS).collect());
    }
    if props.value.is_none() && props.has_pattern(UiPattern::Text) && is_console_buffer(props) {
        // SAFETY: live TextPattern read on an element owned by this thread.
        let text = unsafe {
            el.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                .ok()
                .and_then(|t| t.DocumentRange().ok())
                .and_then(|r| r.GetText((MAX_VALUE_CHARS * 4) as i32).ok())
                .map(|b| b.to_string())
        };
        if let Some(raw) = text {
            props.value = console_text_summary(&raw, MAX_VALUE_CHARS);
        }
    }
}

/// True for drawable canvas surfaces (e.g. Paint's `Canvas` / `MSPaintView`) that must never be
/// pruned early even when they have no UIA children or patterns.
pub fn is_canvas_like(props: &UiProps) -> bool {
    if !matches!(props.role, ControlRole::Pane | ControlRole::Custom) {
        return false;
    }
    let Some(b) = props.bounds else {
        return false;
    };
    if b.width() < MIN_CANVAS_SIDE || b.height() < MIN_CANVAS_SIDE {
        return false;
    }
    let name = props.name.to_ascii_lowercase();
    let class = props.class_name.to_ascii_lowercase();
    name.contains("canvas") || class.contains("canvas") || class.contains("mspaintview")
}

/// Roles that never need their children walked for a snapshot.
pub fn skip_children(role: ControlRole) -> bool {
    matches!(
        role,
        ControlRole::ScrollBar
            | ControlRole::Thumb
            | ControlRole::Separator
            | ControlRole::Image
            | ControlRole::ProgressBar
    )
}

/// Safe early prune during tree walks before fetching a child's own subtree cache.
/// Never hides elements when `include_offscreen` (`includeHidden`) is requested, never drops
/// expanded popups, and preserves canvas-like custom controls.
pub fn prune_early(props: &UiProps, include_offscreen: bool, in_expanded_popup: bool) -> bool {
    if include_offscreen || in_expanded_popup || is_canvas_like(props) {
        return false;
    }
    if props.offscreen {
        return true;
    }
    // Office/Ribbon transient keytip overlays (`NetUIHWND` with empty/zero-width text).
    if props.class_name.eq_ignore_ascii_case("NetUIHWND")
        && props
            .bounds
            .is_some_and(|b| b.width() <= 40 && b.height() <= 40)
        && props.name.trim().is_empty()
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_buffer_detection_matches_terminal_and_conhost() {
        let mut p = UiProps {
            class_name: "TermControl".into(),
            ..Default::default()
        };
        assert!(is_console_buffer(&p));
        p.class_name = "ConsoleWindowClass".into();
        assert!(is_console_buffer(&p));
        p.class_name = "Edit".into();
        p.role = ControlRole::Document;
        p.automation_id = "Text Area".into();
        assert!(is_console_buffer(&p));
        p.automation_id = "NotepadEditor".into();
        assert!(!is_console_buffer(&p));
    }

    #[test]
    fn console_text_summary_keeps_recent_tail() {
        assert_eq!(console_text_summary("   \r\n  ", 20), None);
        assert_eq!(
            console_text_summary("PS C:\\> dir\n", 20).as_deref(),
            Some("PS C:\\> dir")
        );
        assert_eq!(
            console_text_summary("1234567890abcdefghij", 10).as_deref(),
            Some("abcdefghij")
        );
    }

    #[test]
    fn prune_early_respects_include_offscreen_popups_and_canvases() {
        let offscreen = UiProps {
            role: ControlRole::Button,
            offscreen: true,
            ..Default::default()
        };
        assert!(prune_early(&offscreen, false, false));
        assert!(!prune_early(&offscreen, true, false));
        assert!(!prune_early(&offscreen, false, true));

        let canvas = UiProps {
            role: ControlRole::Custom,
            name: "Canvas".into(),
            offscreen: false,
            bounds: Some(PhysicalRect::new(0, 0, 800, 600)),
            ..Default::default()
        };
        assert!(is_canvas_like(&canvas));
        assert!(!prune_early(&canvas, false, false));

        let keytip = UiProps {
            role: ControlRole::Pane,
            class_name: "NetUIHWND".into(),
            bounds: Some(PhysicalRect::new(0, 0, 20, 20)),
            ..Default::default()
        };
        assert!(prune_early(&keytip, false, false));
        assert!(!prune_early(&keytip, true, false));
    }

    #[test]
    fn slim_snapshot_cache_is_smaller_than_full_inspect_cache() {
        assert!(EXTRA_INSPECT_PROPERTIES.len() >= 3);
        assert!(EXTRA_INSPECT_PATTERNS.len() >= 5);
        assert!(!wants_labeled_by(ControlRole::Text, false));
        assert!(!wants_labeled_by(ControlRole::Button, false));
        assert!(wants_labeled_by(ControlRole::Edit, false));
        assert!(wants_labeled_by(ControlRole::Pane, true));
    }
}
