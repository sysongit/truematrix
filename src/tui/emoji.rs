//! The emoji picker: typing `:` and a few letters of a shortcode (`:tada`)
//! offers matching emoji; Tab or Enter puts the chosen one in place of the
//! shortcode. A complete `:shortcode:` is replaced as the closing colon is
//! typed. Shortcodes are GitHub's (gemoji), as on Slack and Element.

/// Results shown at once.
pub const MAX: usize = 8;

/// An open picker.
pub struct Picker {
    /// Where the query's colon is in the composer.
    pub colon: usize,
    pub query: String,
    /// (shortcode, emoji), best first.
    pub found: Vec<(&'static str, &'static str)>,
    pub selected: usize,
}

/// The `:query` being typed right before the cursor: where its colon is and
/// the text after it. Only after a space (or at the start) and with at least
/// two characters, so times (12:30), smileys (:D) and URLs don't trigger it.
pub fn query(before: &[char]) -> Option<(usize, String)> {
    let mut start = before.len();
    while start > 0 && is_code_char(before[start - 1]) {
        start -= 1;
    }
    let colon = start.checked_sub(1)?;
    if before[colon] != ':' || before.len() - start < 2 {
        return None;
    }
    if colon > 0 && !before[colon - 1].is_whitespace() && !"([{\"'".contains(before[colon - 1]) {
        return None;
    }
    Some((
        colon,
        before[start..].iter().collect::<String>().to_lowercase(),
    ))
}

fn is_code_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-')
}

/// Emoji whose shortcodes match, best first: exact, then starting with
/// the query, then a word of the shortcode starting with it, then
/// containing it. Each emoji once, under its best-matching shortcode.
pub fn search(q: &str) -> Vec<(&'static str, &'static str)> {
    let mut found: Vec<(u8, usize, &'static str, &'static str)> = Vec::new();
    for e in emojis::iter() {
        let best = e
            .shortcodes()
            .filter_map(|code| {
                let rank = if code == q {
                    0
                } else if code.starts_with(q) {
                    1
                } else if code.split(['_', '-']).any(|w| w.starts_with(q)) {
                    2
                } else if code.contains(q) {
                    3
                } else {
                    return None;
                };
                Some((rank, code.len(), code))
            })
            .min();
        if let Some((rank, len, code)) = best {
            found.push((rank, len, code, e.as_str()));
        }
    }
    // Stable: equal ones keep the emoji set's order (most common first).
    found.sort_by_key(|&(rank, len, ..)| (rank, len));
    found
        .into_iter()
        .take(MAX)
        .map(|(_, _, c, e)| (c, e))
        .collect()
}

/// The emoji for an exact shortcode (without colons).
pub fn exact(code: &str) -> Option<&'static str> {
    emojis::get_by_shortcode(code).map(|e| e.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(s: &str) -> Option<(usize, String)> {
        query(&s.chars().collect::<Vec<_>>())
    }

    #[test]
    fn finds_the_query() {
        assert_eq!(q(":ta"), Some((0, "ta".into())));
        assert_eq!(q("well :Thumbs"), Some((5, "thumbs".into())));
        assert_eq!(q("(:+1"), Some((1, "+1".into())));
        assert_eq!(q(":t"), None); // too short
        assert_eq!(q("at 12:30"), None); // a time
        assert_eq!(q("https://ex"), None);
        assert_eq!(q(":tada: "), None); // finished
        assert_eq!(q("no colon"), None);
    }

    #[test]
    fn ranks() {
        let r = search("tada");
        assert_eq!(r[0], ("tada", "🎉"));
        let r = search("thumbs");
        assert!(r.iter().any(|&(_, e)| e == "👍"), "{r:?}");
        assert!(search("heart").iter().any(|&(c, _)| c == "heart"));
        // A word inside: "smile" finds "smile_cat" after the "smile..." ones.
        let r = search("cat");
        assert_eq!(r[0].0, "cat");
        assert!(r.len() <= MAX);
        assert!(search("zzzzqq").is_empty());
        assert_eq!(exact("+1"), Some("👍"));
        assert_eq!(exact("nope_not_one"), None);
    }
}
