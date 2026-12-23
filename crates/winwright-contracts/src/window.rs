use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::geometry::PhysicalRect;

fn is_false(b: &bool) -> bool {
    !*b
}

/// A top-level window. `hwnd` is an opaque number for correlation, not a capability:
/// every use is revalidated against process identity inside the platform layer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WindowInfo {
    pub hwnd: u64,
    pub title: String,
    pub class_name: String,
    pub process_id: u32,
    /// Executable file name (`notepad.exe`); empty when the process cannot be queried.
    pub process_name: String,
    pub bounds: PhysicalRect,
    #[serde(default, skip_serializing_if = "is_false")]
    pub minimized: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub maximized: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub foreground: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub topmost: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_hwnd: Option<u64>,
}

/// How a caller names a window. All supplied fields must match.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WindowSelector {
    /// Case-insensitive substring of the title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Case-insensitive executable name, with or without `.exe`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hwnd: Option<u64>,
}

const MAX_ECHO_CHARS: usize = 120;

/// Truncates a string to at most `max_chars` Unicode scalar values, appending `…` if cut.
pub fn truncate_display(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{out}…")
    } else {
        out
    }
}

/// Strips zero-width format characters (Edge inserts U+200B into titles) and collapses
/// whitespace for case-insensitive matching.
pub fn normalize_title(s: &str) -> String {
    let stripped: String = s
        .chars()
        .filter(|&c| {
            !matches!(
                c,
                '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}'
            )
        })
        .collect();
    stripped
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

impl WindowSelector {
    pub fn is_empty(&self) -> bool {
        self.title.is_none() && self.process.is_none() && self.hwnd.is_none()
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(title) = &self.title
            && normalize_title(title).is_empty()
        {
            return Err("window title filter must not be empty or whitespace-only".into());
        }
        if let Some(process) = &self.process
            && process.trim().is_empty()
        {
            return Err("window process filter must not be empty or whitespace-only".into());
        }
        Ok(())
    }

    pub fn matches(&self, w: &WindowInfo) -> bool {
        if self.hwnd.is_some_and(|h| h != w.hwnd) {
            return false;
        }
        if let Some(title) = &self.title {
            let want = normalize_title(title);
            if want.is_empty() || !normalize_title(&w.title).contains(&want) {
                return false;
            }
        }
        if let Some(process) = &self.process {
            let want = process.trim().to_lowercase();
            let want = want.strip_suffix(".exe").unwrap_or(&want);
            if want.is_empty() {
                return false;
            }
            let have = w.process_name.to_lowercase();
            let have = have.strip_suffix(".exe").unwrap_or(&have);
            if want != have {
                return false;
            }
        }
        true
    }

    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(t) = &self.title {
            parts.push(format!("title~{:?}", truncate_display(t, MAX_ECHO_CHARS)));
        }
        if let Some(p) = &self.process {
            parts.push(format!("process={}", truncate_display(p, MAX_ECHO_CHARS)));
        }
        if let Some(h) = self.hwnd {
            parts.push(format!("hwnd={h:#x}"));
        }
        if parts.is_empty() {
            "any window".into()
        } else {
            parts.join(" ")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notepad() -> WindowInfo {
        WindowInfo {
            hwnd: 0x1234,
            title: "Untitled - Notepad".into(),
            class_name: "Notepad".into(),
            process_id: 42,
            process_name: "Notepad.exe".into(),
            bounds: PhysicalRect::new(0, 0, 800, 600),
            minimized: false,
            maximized: false,
            foreground: true,
            topmost: false,
            owner_hwnd: None,
        }
    }

    #[test]
    fn selector_matching() {
        let w = notepad();
        let sel = |title: Option<&str>, process: Option<&str>, hwnd: Option<u64>| WindowSelector {
            title: title.map(Into::into),
            process: process.map(Into::into),
            hwnd,
        };
        assert!(sel(Some("notepad"), None, None).matches(&w));
        assert!(sel(None, Some("notepad"), None).matches(&w));
        assert!(sel(None, Some("NOTEPAD.EXE"), Some(0x1234)).matches(&w));
        assert!(!sel(None, Some("note"), None).matches(&w));
        assert!(!sel(Some("Paint"), None, None).matches(&w));
        assert!(!sel(None, None, Some(1)).matches(&w));
    }

    #[test]
    fn false_flags_are_omitted() {
        let json = serde_json::to_value(notepad()).unwrap();
        assert_eq!(json["foreground"], true);
        assert!(json.get("minimized").is_none());
        assert!(json.get("ownerHwnd").is_none());
    }

    #[test]
    fn title_matching_strips_zero_width_and_normalizes_whitespace() {
        let mut w = notepad();
        w.title = "New\u{200b}  tab - Microsoft\u{200b} Edge\u{feff}".into();
        let sel = WindowSelector {
            title: Some("Microsoft\u{200c} Edge".into()),
            ..Default::default()
        };
        assert!(sel.matches(&w));
        let sel = WindowSelector {
            title: Some("new tab - microsoft edge".into()),
            ..Default::default()
        };
        assert!(sel.matches(&w));
    }

    #[test]
    fn empty_or_whitespace_selector_is_rejected_and_never_matches() {
        let w = notepad();
        for bad in ["", "   ", "\u{200b}\u{200c}"] {
            let sel = WindowSelector {
                title: Some(bad.into()),
                ..Default::default()
            };
            assert!(sel.validate().is_err(), "{bad:?}");
            assert!(!sel.matches(&w), "{bad:?}");
        }
    }

    #[test]
    fn describe_truncates_long_selectors_on_char_boundaries() {
        let long = "é".repeat(200);
        let sel = WindowSelector {
            title: Some(long),
            ..Default::default()
        };
        let desc = sel.describe();
        assert!(desc.contains('…'), "{desc}");
        assert!(desc.chars().count() < 150, "{desc}");
    }
}
