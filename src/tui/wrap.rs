//! Word wrapping by display width (CJK and emoji take two columns).

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Wrap `text` (which may contain newlines) into rows of at most `width`
/// columns. Breaks at spaces when possible; words longer than a row are split.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.split('\n') {
        wrap_line(line, width, &mut rows);
    }
    rows
}

fn wrap_line(line: &str, width: usize, rows: &mut Vec<String>) {
    let mut row = String::new();
    let mut row_w = 0;
    for word in split_keep_spaces(line) {
        let w = word.width();
        if row_w + w <= width {
            row.push_str(word);
            row_w += w;
            continue;
        }
        // Doesn't fit: spaces at a break are dropped.
        if word.starts_with(' ') {
            rows.push(trimmed(&mut row));
            row_w = 0;
            continue;
        }
        if row_w > 0 && w <= width {
            rows.push(trimmed(&mut row));
            row.push_str(word);
            row_w = w;
            continue;
        }
        // A word wider than a row: split it by characters.
        for c in word.chars() {
            let cw = c.width().unwrap_or(0);
            if row_w + cw > width && row_w > 0 {
                rows.push(std::mem::take(&mut row));
                row_w = 0;
            }
            row.push(c);
            row_w += cw;
        }
    }
    rows.push(row);
}

/// Take a finished row, dropping the spaces where it was broken.
fn trimmed(row: &mut String) -> String {
    let r = std::mem::take(row);
    r.trim_end_matches(' ').to_owned()
}

/// Split into alternating runs of spaces and non-spaces.
fn split_keep_spaces(s: &str) -> impl Iterator<Item = &str> {
    let mut rest = s;
    std::iter::from_fn(move || {
        let first = rest.chars().next()?;
        let space = first == ' ';
        let end = rest
            .char_indices()
            .find(|&(_, c)| (c == ' ') != space)
            .map_or(rest.len(), |(i, _)| i);
        let (word, tail) = rest.split_at(end);
        rest = tail;
        Some(word)
    })
}

/// Cut `s` to at most `width` columns, ending with "…" if it was cut.
pub fn truncate(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw + 1 > width {
            break;
        }
        out.push(c);
        w += cw;
    }
    if width > 0 {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_at_spaces() {
        assert_eq!(wrap("the quick brown fox", 10), ["the quick", "brown fox"]);
        assert_eq!(wrap("a\n\nb", 10), ["a", "", "b"]);
        assert_eq!(wrap("", 10), [""]);
    }

    #[test]
    fn splits_long_words() {
        assert_eq!(wrap("abcdefghij kl", 4), ["abcd", "efgh", "ij", "kl"]);
        assert_eq!(wrap("日本語です", 4), ["日本", "語で", "す"]);
    }

    #[test]
    fn truncates() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("a long display name", 8), "a long …");
    }
}
