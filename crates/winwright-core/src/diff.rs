//! Snapshot diff (spec §41, §42). Matches rendered compact lines by ref first, then by
//! semantic identity (`role + name/id + structural path`) so ephemeral ref-number shifts never
//! produce noisy `+`/`-` churn.

use std::collections::{HashMap, VecDeque};

/// One rendered snapshot line, minus indentation, with its ref and structural identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub reference: String,
    pub text: String,
    /// Structural path + role + name/id (empty for legacy callers without path info).
    key: String,
}

/// `text` with the contents of its JSON-quoted names and values blanked out (byte offsets
/// kept), so quoted text such as `"Wiki [edit]"` or `"Stay focused"` is never read as markup.
fn unquoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let (mut quoted, mut escaped) = (false, false);
    for c in text.chars() {
        let closes = quoted && !escaped && c == '"';
        if quoted && !closes {
            escaped = !escaped && c == '\\';
            out.extend(std::iter::repeat_n(' ', c.len_utf8()));
        } else {
            quoted = c == '"' && !closes;
            out.push(c);
        }
    }
    out
}

/// Role plus optional quoted name or `id="..."`, ignoring volatile flags/bounds/refs.
fn semantic_label(text: &str) -> String {
    let Some(role) = text.split_whitespace().next() else {
        return String::new();
    };
    let rest = text[role.len()..].trim_start();
    if let Some(after_quote) = rest.strip_prefix('"') {
        let mut escaped = false;
        for (idx, c) in after_quote.char_indices() {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                return format!("{role} \"{}\"", &after_quote[..idx]);
            }
        }
    } else if let Some(after_id) = rest.strip_prefix("id=\"") {
        let mut escaped = false;
        for (idx, c) in after_id.char_indices() {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                return format!("{role} id=\"{}\"", &after_id[..idx]);
            }
        }
    }
    role.to_owned()
}

/// Extracts `(ref, line, semantic key)` from compact snapshot text. The ref is the first
/// ` [eN]` outside quotes; folded cells after it are quoted too.
pub fn lines(tree: &str) -> Vec<Line> {
    let mut stack: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for raw in tree.lines() {
        let text = raw.trim_start();
        let indent = (raw.len() - text.len()) / 2;
        let bare = unquoted(text);
        let Some(open) = bare.find(" [e") else {
            continue;
        };
        let Some(close) = bare[open..].find(']').map(|i| i + open) else {
            continue;
        };
        let label = semantic_label(text);
        stack.truncate(indent);
        let key = if stack.is_empty() {
            label.clone()
        } else {
            format!("{} > {label}", stack.join(" > "))
        };
        stack.push(label);
        out.push(Line {
            reference: text[open + 2..close].to_owned(),
            text: text.to_owned(),
            key,
        });
    }
    out
}

fn without_ref(text: &str, reference: &str) -> String {
    let token = format!(" [{reference}]");
    match unquoted(text).find(&token) {
        Some(at) => format!("{}{}", &text[..at], &text[at + token.len()..]),
        None => text.to_owned(),
    }
}

/// The `focused` flag, never the word inside a quoted name.
fn is_focused(text: &str, reference: &str) -> bool {
    let bare = unquoted(text);
    let head = bare
        .find(&format!(" [{reference}]"))
        .map_or(bare.as_str(), |at| &bare[..at]);
    head.split_whitespace().any(|w| w == "focused")
}

/// Renders the difference. Order: additions and changes in new document order, then removals,
/// then the focus move. Returns `(text, changed)`.
pub fn render(
    from_generation: &str,
    to_generation: &str,
    old: &[Line],
    new: &[Line],
) -> (String, bool) {
    let mut old_matched = vec![false; old.len()];
    let mut new_to_old: Vec<Option<usize>> = vec![None; new.len()];

    // Pass 1: same ref and same semantic label (fast path for stable refs).
    let mut old_by_ref: HashMap<&str, usize> = HashMap::with_capacity(old.len());
    for (i, line) in old.iter().enumerate() {
        old_by_ref.entry(line.reference.as_str()).or_insert(i);
    }
    for (ni, nl) in new.iter().enumerate() {
        if let Some(&oi) = old_by_ref.get(nl.reference.as_str())
            && !old_matched[oi]
            && semantic_label(&old[oi].text) == semantic_label(&nl.text)
        {
            old_matched[oi] = true;
            new_to_old[ni] = Some(oi);
        }
    }

    // Pass 2: unmatched lines with identical semantic key + content (pure ref-number shift).
    let mut old_by_content: HashMap<(&str, String), VecDeque<usize>> = HashMap::new();
    for (i, line) in old.iter().enumerate() {
        if !old_matched[i] {
            old_by_content
                .entry((line.key.as_str(), without_ref(&line.text, &line.reference)))
                .or_default()
                .push_back(i);
        }
    }
    for (ni, nl) in new.iter().enumerate() {
        if new_to_old[ni].is_some() {
            continue;
        }
        let body = without_ref(&nl.text, &nl.reference);
        if let Some(q) = old_by_content.get_mut(&(nl.key.as_str(), body))
            && let Some(oi) = q.pop_front()
        {
            old_matched[oi] = true;
            new_to_old[ni] = Some(oi);
        }
    }

    // Pass 3: remaining unmatched lines with same semantic key (changed despite ref shift).
    let mut old_by_key: HashMap<&str, VecDeque<usize>> = HashMap::new();
    for (i, line) in old.iter().enumerate() {
        if !old_matched[i] {
            old_by_key
                .entry(line.key.as_str())
                .or_default()
                .push_back(i);
        }
    }
    for (ni, nl) in new.iter().enumerate() {
        if new_to_old[ni].is_some() {
            continue;
        }
        if let Some(q) = old_by_key.get_mut(nl.key.as_str())
            && let Some(oi) = q.pop_front()
        {
            old_matched[oi] = true;
            new_to_old[ni] = Some(oi);
        }
    }

    let mut out = format!("DIFF {from_generation} -> {to_generation}\n");
    let mut changed = false;
    for (ni, line) in new.iter().enumerate() {
        match new_to_old[ni] {
            None => {
                out.push_str(&format!("+ {}\n", line.text));
                changed = true;
            }
            Some(oi) => {
                let prev = &old[oi];
                let prev_body = without_ref(&prev.text, &prev.reference);
                let new_body = without_ref(&line.text, &line.reference);
                if prev_body != new_body {
                    out.push_str(&format!("~ {prev_body} -> {}\n", line.text));
                    changed = true;
                }
            }
        }
    }
    for (oi, line) in old.iter().enumerate() {
        if !old_matched[oi] {
            out.push_str(&format!("- {}\n", line.text));
            changed = true;
        }
    }
    let old_focus = old
        .iter()
        .enumerate()
        .find(|(_, l)| is_focused(&l.text, &l.reference));
    let new_focus = new
        .iter()
        .enumerate()
        .find(|(_, l)| is_focused(&l.text, &l.reference));
    if let Some((ni, f)) = new_focus
        && old_focus.map(|(oi, _)| oi) != new_to_old[ni]
    {
        out.push_str(&format!("focus -> {}\n", f.text));
        changed = true;
    }
    if !changed {
        out.push_str("(no changes)\n");
    }
    (out, changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_refs_and_ignores_suffixes() {
        let ls = lines("WINDOW \"W\" [e1]\n  LIST \"Files\" [e7] children=384 showing=20\n");
        assert_eq!(ls.len(), 2);
        assert_eq!(ls[1].reference, "e7");
        assert_eq!(ls[1].text, "LIST \"Files\" [e7] children=384 showing=20");
    }

    #[test]
    fn reports_additions_changes_removals_and_focus() {
        let old = lines(
            "WINDOW \"Notepad\" [e1]\n  DOCUMENT \"Text\" focused [e2]\n  CHECKBOX \"Wrap\" unchecked [e3]\n  BUTTON \"Old\" [e4]\n",
        );
        let new = lines(
            "WINDOW \"Notepad\" [e1]\n  DOCUMENT \"Text\" [e2]\n  CHECKBOX \"Wrap\" checked [e3]\n  DIALOG \"Save As\" [e9]\n    EDIT \"File name:\" value=\"\" focused [e10]\n",
        );
        let (text, changed) = render("s_1", "s_2", &old, &new);
        assert!(changed);
        assert_eq!(
            text,
            "DIFF s_1 -> s_2\n\
             ~ DOCUMENT \"Text\" focused -> DOCUMENT \"Text\" [e2]\n\
             ~ CHECKBOX \"Wrap\" unchecked -> CHECKBOX \"Wrap\" checked [e3]\n\
             + DIALOG \"Save As\" [e9]\n\
             + EDIT \"File name:\" value=\"\" focused [e10]\n\
             - BUTTON \"Old\" [e4]\n\
             focus -> EDIT \"File name:\" value=\"\" focused [e10]\n"
        );
    }

    #[test]
    fn quoted_text_is_never_taken_for_a_ref_or_a_flag() {
        let ls = lines("LISTITEM \"a [e9]\" [e3] Title=\"Wiki [edit]\"\n");
        assert_eq!(ls[0].reference, "e3");
        let old = lines("BUTTON \"Stay focused today\" [e1]\nEDIT \"x\" focused [e2]\n");
        let new =
            lines("BUTTON \"Stay focused today\" [e1]\nEDIT \"x\" [e2]\nEDIT \"y\" focused [e3]\n");
        let (text, _) = render("s_1", "s_2", &old, &new);
        assert!(
            text.contains("focus -> EDIT \"y\" focused [e3]\n"),
            "{text}"
        );
        let (text, _) = render(
            "s_1",
            "s_2",
            &lines("BUTTON \"Go [e1]\" [e1]\n"),
            &lines("BUTTON \"Go [e1]\" disabled [e1]\n"),
        );
        assert!(
            text.contains("~ BUTTON \"Go [e1]\" -> BUTTON \"Go [e1]\" disabled [e1]"),
            "{text}"
        );
    }

    #[test]
    fn identical_snapshots_say_so() {
        let a = lines("WINDOW \"W\" [e1]\n");
        let (text, changed) = render("s_3", "s_4", &a, &a);
        assert!(!changed);
        assert_eq!(text, "DIFF s_3 -> s_4\n(no changes)\n");
    }

    #[test]
    fn shifted_refs_on_unchanged_menu_items_do_not_churn() {
        let old = lines(
            "WINDOW \"App\" [e1]\n  MENU \"Edit\" [e2]\n    MENUITEM \"Copy\" [e3]\n    MENUITEM \"Paste\" [e4]\n",
        );
        let new = lines(
            "WINDOW \"App\" [e1]\n  MENU \"Edit\" [e2]\n    MENUITEM \"Undo\" [e10]\n    MENUITEM \"Copy\" [e11]\n    MENUITEM \"Paste\" [e12]\n",
        );
        let (text, changed) = render("s_1", "s_2", &old, &new);
        assert!(changed);
        assert_eq!(text, "DIFF s_1 -> s_2\n+ MENUITEM \"Undo\" [e10]\n");
    }

    #[test]
    fn shifted_ref_still_reports_state_change_not_add_remove() {
        let old = lines("WINDOW \"App\" [e1]\n  CHECKBOX \"Wrap\" unchecked [e3]\n");
        let new = lines("WINDOW \"App\" [e1]\n  CHECKBOX \"Wrap\" checked [e9]\n");
        let (text, changed) = render("s_1", "s_2", &old, &new);
        assert!(changed);
        assert_eq!(
            text,
            "DIFF s_1 -> s_2\n~ CHECKBOX \"Wrap\" unchecked -> CHECKBOX \"Wrap\" checked [e9]\n"
        );
    }
}
