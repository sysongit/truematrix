//! Make untrusted text safe to print to a terminal.
//!
//! Everything that comes from the network (message bodies, display names,
//! room names, topics, file names...) goes through here before it reaches the
//! terminal. Raw control characters would let any remote user move the
//! cursor, rewrite the screen, set the window title or, through OSC 52, write
//! to the clipboard.

/// Single-line text: every control character becomes a visible placeholder,
/// newlines included.
pub fn line(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        push_safe(&mut out, c, false);
    }
    out
}

/// Multi-line text: like [`line`], but `\n` is kept and tabs become spaces.
pub fn multiline(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        push_safe(&mut out, c, true);
    }
    out
}

fn push_safe(out: &mut String, c: char, keep_newlines: bool) {
    match c {
        '\n' if keep_newlines => out.push('\n'),
        '\t' if keep_newlines => out.push_str("    "),
        '\r' if keep_newlines => {}
        // C0 controls and DEL: show them as Unicode "control pictures"
        // (U+2400 block) so they're visible but inert.
        '\0'..='\x1f' => out.push(char::from_u32(0x2400 + c as u32).unwrap_or('\u{fffd}')),
        '\x7f' => out.push('\u{2421}'),
        // C1 controls (U+0080..U+009F): CSI, OSC, DCS... in 8-bit form.
        '\u{80}'..='\u{9f}' => out.push('\u{fffd}'),
        // Bidirectional overrides/isolates can make text display in a
        // different order than it's stored ("Trojan Source"), e.g. to spoof
        // a URL. Drop them; ordinary RTL text still renders.
        '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
        // Line/paragraph separators would break the layout.
        '\u{2028}' | '\u{2029}' => out.push(if keep_newlines { '\n' } else { ' ' }),
        _ => out.push(c),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_escape_sequences() {
        let evil = "hi\x1b]52;c;cm0gLXJmIH4=\x07there\x1b[2J";
        let safe = line(evil);
        assert!(!safe.contains('\x1b'));
        assert!(!safe.contains('\x07'));
        assert!(safe.starts_with("hi"));
    }

    #[test]
    fn strips_c1_controls() {
        assert!(!line("a\u{9b}31mb").contains('\u{9b}'));
    }

    #[test]
    fn newlines() {
        assert_eq!(line("a\nb"), "a\u{240a}b");
        assert_eq!(multiline("a\r\nb\tc"), "a\nb    c");
    }

    #[test]
    fn drops_bidi_overrides() {
        assert_eq!(line("abc\u{202e}fed"), "abcfed");
    }

    #[test]
    fn keeps_normal_unicode() {
        let s = "héllo 世界 👋🏽 مرحبا";
        assert_eq!(line(s), s);
    }
}
