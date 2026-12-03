//! Text as it may be shown: what a terminal or a log line receives of a
//! name that came from the remote or the file system. Such a name can hold
//! any character but `/` and NUL, so it can end a line and forge the next,
//! or carry an escape sequence that the terminal runs.

use std::borrow::Cow;

/// `s` with every control character (Unicode category Cc: C0, DEL and C1)
/// escaped as Rust writes it (`\n`, `\t`, `\u{0}`, `\u{1b}`, `\u{85}`), and
/// everything else as it is.
pub fn escape_controls(s: &str) -> Cow<'_, str> {
    if !s.chars().any(char::is_control) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_escaped_and_nothing_else() {
        assert!(matches!(escape_controls(".obsidian/app.json"), Cow::Borrowed(_)));
        assert_eq!(
            escape_controls("x\n  settings  999 pushed\n.css"),
            "x\\n  settings  999 pushed\\n.css"
        );
        assert_eq!(escape_controls("a\u{1b}[31mb"), "a\\u{1b}[31mb");
        assert_eq!(escape_controls("a\0b\tc\rd"), "a\\u{0}b\\tc\\rd");
        assert_eq!(
            escape_controls("del\u{7f} c1\u{85}\u{9b}"),
            "del\\u{7f} c1\\u{85}\\u{9b}"
        );
        // Not controls: format characters, other scripts, a backslash.
        assert_eq!(escape_controls("a\u{200b}b é \\n"), "a\u{200b}b é \\n");
    }
}
