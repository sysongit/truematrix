//! Word wrapping by display width (CJK and emoji take two columns).

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Wrap `text` (which may contain newlines) into rows of at most `width`
/// columns. Breaks at spaces when possible; words longer than a row are split.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let chars: Vec<char> = line.chars().collect();
        for (a, b) in line_ranges(&chars, width) {
            rows.push(chars[a..b].iter().collect());
        }
    }
    rows
}

/// Wrap one line of styled text (no newlines): rows of (text, style) runs.
pub fn wrap_styled<T: Clone + PartialEq>(
    spans: &[(String, T)],
    width: usize,
) -> Vec<Vec<(String, T)>> {
    let tagged: Vec<(char, &T)> = spans
        .iter()
        .flat_map(|(s, t)| s.chars().map(move |c| (c, t)))
        .collect();
    let chars: Vec<char> = tagged.iter().map(|(c, _)| *c).collect();
    line_ranges(&chars, width.max(1))
        .into_iter()
        .map(|(a, b)| {
            let mut runs: Vec<(String, T)> = Vec::new();
            for (c, t) in &tagged[a..b] {
                match runs.last_mut() {
                    Some((s, last)) if last == *t => s.push(*c),
                    _ => runs.push((c.to_string(), (*t).clone())),
                }
            }
            runs
        })
        .collect()
}

/// Rows of one line, as char index ranges. Spaces where a row breaks are
/// dropped.
fn line_ranges(chars: &[char], width: usize) -> Vec<(usize, usize)> {
    let cw = |c: &char| c.width().unwrap_or(0);
    let trim = |start: usize, mut end: usize| {
        while end > start && chars[end - 1] == ' ' {
            end -= 1;
        }
        (start, end)
    };
    let mut rows = Vec::new();
    let (mut start, mut end, mut row_w) = (0, 0, 0);
    let mut i = 0;
    while i < chars.len() {
        // The next run of spaces or of non-spaces.
        let space = chars[i] == ' ';
        let mut j = i;
        while j < chars.len() && (chars[j] == ' ') == space {
            j += 1;
        }
        let w: usize = chars[i..j].iter().map(cw).sum();
        if row_w + w <= width {
            end = j;
            row_w += w;
        } else if space {
            rows.push(trim(start, end));
            (start, end, row_w) = (j, j, 0);
        } else if row_w > 0 && w <= width {
            rows.push(trim(start, end));
            (start, end, row_w) = (i, j, w);
        } else {
            // A word wider than a row: split it by characters.
            for (k, c) in chars.iter().enumerate().take(j).skip(i) {
                let w = cw(c);
                if row_w + w > width && row_w > 0 {
                    rows.push((start, end));
                    (start, row_w) = (k, 0);
                }
                end = k + 1;
                row_w += w;
            }
        }
        i = j;
    }
    rows.push((start, end));
    rows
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
    fn wraps_styles() {
        let spans = vec![("bold ".to_owned(), 1), ("plain text".to_owned(), 0)];
        assert_eq!(
            wrap_styled(&spans, 6),
            [
                vec![("bold".to_owned(), 1)],
                vec![("plain".to_owned(), 0)],
                vec![("text".to_owned(), 0)]
            ]
        );
    }

    #[test]
    fn truncates() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("a long display name", 8), "a long …");
    }
}
