use std::fmt;

use winwright_contracts::backend::UiProps;
use winwright_contracts::element::{ControlRole, UiPattern};

use crate::classify::{normalize, split_camel};

pub const REDACTED: &str = "[REDACTED]";

/// Name/AutomationId fragments that mark a field as secret even when the provider does not set
/// `IsPassword`. Over-redaction is the safe failure mode.
const SENSITIVE_HINTS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "passphrase",
    "passcode",
    "pin code",
    "pincode",
    "secret",
    "cvv",
    "cvc",
    "otp",
    "one time code",
    "security code",
    "api key",
    "apikey",
    "token",
];

/// The field's own name, its label (a field may have no name, only a `labeled_by` text
/// beside it), and its help text all count.
/// Static navigation/action controls (links, buttons, menu/tab/tree items) describe their
/// destination in help text, not a secret value they hold.
pub fn is_sensitive(props: &UiProps) -> bool {
    if props.is_password {
        return true;
    }
    let nav_label = matches!(
        props.role,
        ControlRole::Link
            | ControlRole::Button
            | ControlRole::MenuItem
            | ControlRole::TabItem
            | ControlRole::TreeItem
            | ControlRole::HeaderItem
            | ControlRole::SplitButton
    ) && props.value_read_only != Some(false);
    let lower = |text: &str| normalize(text).replace(['_', '-'], " ").to_lowercase();
    let label = props.labeled_by.as_deref().unwrap_or_default();
    let help = if nav_label { "" } else { &props.help_text };
    let texts = [
        lower(&props.name),
        lower(&split_camel(&normalize(&props.automation_id))),
        lower(label),
        lower(help),
    ];
    if SENSITIVE_HINTS
        .iter()
        .any(|hint| texts.iter().any(|t| t.contains(hint)))
    {
        return true;
    }
    // A bare "PIN" (Windows Hello, banking) is a secret on an input; on a button it is a verb.
    let input = props.role == ControlRole::Edit || props.has_pattern(UiPattern::Value);
    input
        && texts
            .iter()
            .any(|t| t.split(|c: char| !c.is_alphanumeric()).any(|w| w == "pin"))
}

/// The value the model may see for an element.
pub fn redacted_value(props: &UiProps) -> Option<String> {
    if is_sensitive(props) {
        props
            .has_pattern(winwright_contracts::element::UiPattern::Value)
            .then(|| REDACTED.to_owned())
    } else {
        props.value.clone()
    }
}

/// Log-safe summary of typed text: `chars=16 sensitive=true`, never the text itself.
pub fn summarize_text(text: &str, sensitive: bool) -> String {
    format!("chars={} sensitive={sensitive}", text.chars().count())
}

/// A secret the model must never see. Not `Serialize`, not `Display`, and `Debug` is redacted.
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretString({REDACTED})")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        // Best-effort wipe of the heap buffer before it is freed.
        // SAFETY: zero bytes are valid UTF-8, and `self.0` is not used after this.
        let bytes = unsafe { self.0.as_bytes_mut() };
        for byte in bytes {
            // SAFETY: `byte` is a valid, aligned mutable reference into `self.0`.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winwright_contracts::element::{ControlRole, UiPattern};

    fn edit(name: &str, is_password: bool, value: Option<&str>) -> UiProps {
        UiProps {
            role: ControlRole::Edit,
            name: name.into(),
            is_password,
            patterns: vec![UiPattern::Value],
            value: value.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn password_values_are_redacted() {
        let p = edit("Password", true, Some("hunter2"));
        assert!(is_sensitive(&p));
        assert_eq!(redacted_value(&p).as_deref(), Some(REDACTED));
    }

    #[test]
    fn name_heuristics_catch_unflagged_secrets() {
        for name in ["Enter PIN code", "API key", "One-time code", "CVV"] {
            assert!(is_sensitive(&edit(name, false, Some("x"))), "{name}");
        }
        let plain = edit("File name", false, Some("report.docx"));
        assert!(!is_sensitive(&plain));
        assert_eq!(redacted_value(&plain).as_deref(), Some("report.docx"));
    }

    #[test]
    fn pins_and_abbreviated_passwords_are_sensitive() {
        assert!(is_sensitive(&edit("PIN", false, Some("1234"))));
        assert!(is_sensitive(&edit("Passphrase", false, None)));
        let mut by_id = edit("Code", false, Some("x"));
        by_id.automation_id = "txtPwd".into();
        assert!(is_sensitive(&by_id));
        let pin_to_start = UiProps {
            role: ControlRole::Button,
            name: "Pin to Start".into(),
            ..Default::default()
        };
        assert!(!is_sensitive(&pin_to_start), "a verb, not a field");
        assert!(!is_sensitive(&edit("Shipping address", false, None)));
    }

    #[test]
    fn labels_help_text_and_hidden_characters_count() {
        let mut unnamed = edit("", false, Some("x"));
        unnamed.labeled_by = Some("Password".into());
        assert!(is_sensitive(&unnamed), "labelled by a text beside it");
        let mut pin = edit("", false, Some("x"));
        pin.labeled_by = Some("PIN".into());
        assert!(is_sensitive(&pin));
        let mut helped = edit("Key", false, Some("x"));
        helped.help_text = "Paste your API key here".into();
        assert!(is_sensitive(&helped));
        assert!(is_sensitive(&edit("Pass\u{200B}word", false, None)));
    }

    #[test]
    fn secrets_never_print() {
        let s = SecretString::new("hunter2".into());
        assert_eq!(format!("{s:?}"), "SecretString([REDACTED])");
        assert_eq!(s.expose(), "hunter2");
        assert_eq!(summarize_text(s.expose(), true), "chars=7 sensitive=true");
    }

    #[test]
    fn pin_and_separator_variants_are_sensitive() {
        let mut by_id = edit("", false, Some("secret"));
        by_id.automation_id = "api_key".into();
        assert!(is_sensitive(&by_id));

        assert!(is_sensitive(&edit("Enter pin_code", false, Some("1234"))));
        assert!(is_sensitive(&edit("Enter pin-code", false, Some("1234"))));
        assert!(is_sensitive(&edit("Enter pincode", false, Some("1234"))));
        assert!(is_sensitive(&edit("One time code", false, Some("1234"))));
        assert!(is_sensitive(&edit("api-key", false, Some("k"))));

        let mut by_help = edit("Code", false, Some("1234"));
        by_help.help_text = "Enter your PIN".into();
        assert!(is_sensitive(&by_help));

        let mut by_pin_id = edit("Code", false, Some("1234"));
        by_pin_id.automation_id = "txtPin".into();
        assert!(is_sensitive(&by_pin_id));
    }

    #[test]
    fn navigation_links_with_password_help_text_are_not_redacted() {
        let user_accounts = UiProps {
            role: ControlRole::Link,
            name: "User Accounts".into(),
            help_text: "Change account type and passwords".into(),
            patterns: vec![UiPattern::Invoke, UiPattern::Value],
            value_read_only: Some(true),
            value: Some("shell:::{60632754-c523-4b62-b45c-4172da012619}".into()),
            ..Default::default()
        };
        assert!(!is_sensitive(&user_accounts));
        assert_eq!(
            redacted_value(&user_accounts).as_deref(),
            Some("shell:::{60632754-c523-4b62-b45c-4172da012619}")
        );

        let secret_link = UiProps {
            role: ControlRole::Link,
            name: "API key".into(),
            patterns: vec![UiPattern::Value],
            value_read_only: Some(true),
            value: Some("sk-secret".into()),
            ..Default::default()
        };
        assert!(is_sensitive(&secret_link));
        assert_eq!(redacted_value(&secret_link).as_deref(), Some(REDACTED));

        let mut pw_link = user_accounts;
        pw_link.is_password = true;
        assert!(is_sensitive(&pw_link));
    }
}
