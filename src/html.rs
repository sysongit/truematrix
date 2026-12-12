//! Matrix HTML (`org.matrix.custom.html`) to styled lines for the terminal.
//!
//! Covers what clients and bridges send: bold, italic, underline,
//! strikethrough, inline code and code blocks, links, headings, quotes,
//! lists, line breaks, colours, spoilers, simple tables. Reply fallbacks
//! (`<mx-reply>`) are dropped (the reply is shown from the event itself).
//! Every piece of text goes through the sanitizer, like plain bodies.

use ruma_html::{Html, NodeData, NodeRef};

use crate::sanitize;

/// How deep elements may nest before the rest is flattened (hostile input).
const MAX_DEPTH: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fmt {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub code: bool,
    pub link: bool,
    pub heading: bool,
    pub spoiler: bool,
    /// Quote bars, list bullets, link targets: drawn faint.
    pub faint: bool,
    pub color: Option<[u8; 3]>,
}

pub type Span = (String, Fmt);

/// One line of a message. Wrapped rows repeat `prefix` (quote bars, list
/// indentation); the first row shows `first` instead, when set (a bullet).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Line {
    pub first: Option<Vec<Span>>,
    pub prefix: Vec<Span>,
    pub spans: Vec<Span>,
}

impl Line {
    fn is_empty(&self) -> bool {
        self.spans.iter().all(|(t, _)| t.is_empty())
    }
}

/// Convert; None if nothing visible is left (then show the plain body).
pub fn to_lines(html: &str) -> Option<Vec<Line>> {
    let doc = Html::parse(html);
    let mut c = Converter::default();
    for child in doc.children() {
        c.node(&child, Fmt::default(), 0);
    }
    c.finish()
}

#[derive(Default)]
struct Converter {
    lines: Vec<Line>,
    cur: Line,
    /// Prefix spans of the enclosing blocks (quotes, list items).
    prefix: Vec<Span>,
    /// Inside <pre>: keep spaces and newlines.
    pre: usize,
    /// List counters: None for bullets, Some(next number) for ordered.
    lists: Vec<Option<u64>>,
}

impl Converter {
    fn finish(mut self) -> Option<Vec<Line>> {
        self.break_line();
        while self.lines.last().is_some_and(Line::is_empty) {
            self.lines.pop();
        }
        while self.lines.first().is_some_and(Line::is_empty) {
            self.lines.remove(0);
        }
        (!self.lines.is_empty()).then_some(self.lines)
    }

    /// End the current line (an empty one too).
    fn newline(&mut self) {
        let next = Line {
            prefix: self.prefix.clone(),
            ..Default::default()
        };
        let done = std::mem::replace(&mut self.cur, next);
        self.lines.push(done);
    }

    /// End the current line unless it's empty (between blocks).
    fn break_line(&mut self) {
        if self.cur.is_empty() && self.cur.first.is_none() {
            self.cur.prefix = self.prefix.clone();
        } else {
            self.newline();
        }
    }

    /// A blank line between paragraphs, but not at the very start or twice.
    fn gap(&mut self) {
        self.break_line();
        if self.lines.last().is_some_and(|l| !l.is_empty()) {
            self.newline();
        }
    }

    fn push(&mut self, text: &str, fmt: Fmt) {
        if text.is_empty() {
            return;
        }
        match self.cur.spans.last_mut() {
            Some((t, f)) if *f == fmt => t.push_str(text),
            _ => self.cur.spans.push((text.to_owned(), fmt)),
        }
    }

    fn text(&mut self, raw: &str, fmt: Fmt) {
        if self.pre > 0 {
            for (i, line) in raw.split('\n').enumerate() {
                if i > 0 {
                    self.newline();
                }
                self.push(&sanitize::multiline(line), fmt);
            }
            return;
        }
        // Collapse whitespace like a browser; none at the start of a line.
        let mut out = String::new();
        let mut space = self.cur.spans.last().is_none_or(|(t, _)| t.ends_with(' '));
        for c in raw.chars() {
            if c.is_whitespace() {
                if !space {
                    out.push(' ');
                    space = true;
                }
            } else {
                out.push(c);
                space = false;
            }
        }
        self.push(&sanitize::line(&out), fmt);
    }

    fn children(&mut self, node: &NodeRef, fmt: Fmt, depth: usize) {
        for child in node.children() {
            self.node(&child, fmt, depth + 1);
        }
    }

    fn node(&mut self, node: &NodeRef, fmt: Fmt, depth: usize) {
        match node.data() {
            NodeData::Text(t) => self.text(&t.borrow(), fmt),
            NodeData::Element(el) => {
                if depth > MAX_DEPTH {
                    self.flat_text(node, fmt);
                    return;
                }
                let name = el.name.local.as_ref().to_ascii_lowercase();
                let attr = |key: &str| {
                    el.attrs
                        .borrow()
                        .iter()
                        .find(|a| a.name.local.as_ref().eq_ignore_ascii_case(key))
                        .map(|a| a.value.to_string())
                };
                self.element(node, &name, &attr, fmt, depth);
            }
            NodeData::Document | NodeData::Other => self.children(node, fmt, depth),
        }
    }

    fn element(
        &mut self,
        node: &NodeRef,
        name: &str,
        attr: &dyn Fn(&str) -> Option<String>,
        fmt: Fmt,
        depth: usize,
    ) {
        let mut f = fmt;
        match name {
            "mx-reply" | "script" | "style" | "head" | "title" => {}
            "b" | "strong" => {
                f.bold = true;
                self.children(node, f, depth);
            }
            "i" | "em" | "cite" => {
                f.italic = true;
                self.children(node, f, depth);
            }
            "u" | "ins" => {
                f.underline = true;
                self.children(node, f, depth);
            }
            "s" | "del" | "strike" => {
                f.strike = true;
                self.children(node, f, depth);
            }
            "code" => {
                f.code = true;
                self.children(node, f, depth);
            }
            "br" => self.newline(),
            "hr" => {
                self.break_line();
                self.push(
                    "──────────",
                    Fmt {
                        faint: true,
                        ..Fmt::default()
                    },
                );
                self.newline();
            }
            "p" | "div" | "section" | "article" | "details" | "summary" => {
                if name == "p" {
                    self.gap();
                } else {
                    self.break_line();
                }
                self.children(node, f, depth);
                self.break_line();
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.gap();
                f.bold = true;
                f.heading = true;
                self.children(node, f, depth);
                self.break_line();
            }
            "pre" => {
                self.break_line();
                f.code = true;
                self.pre += 1;
                self.children(node, f, depth);
                self.pre -= 1;
                self.break_line();
            }
            "blockquote" => {
                self.break_line();
                self.prefix.push((
                    "▌ ".into(),
                    Fmt {
                        faint: true,
                        ..Fmt::default()
                    },
                ));
                self.cur.prefix = self.prefix.clone();
                self.children(node, f, depth);
                self.break_line();
                self.prefix.pop();
                self.cur.prefix = self.prefix.clone();
            }
            "ul" | "ol" => {
                self.break_line();
                let start = attr("start").and_then(|s| s.parse().ok()).unwrap_or(1);
                self.lists.push((name == "ol").then_some(start));
                self.children(node, f, depth);
                self.lists.pop();
                self.break_line();
            }
            "li" => {
                self.break_line();
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let m = format!("{n}. ");
                        *n += 1;
                        m
                    }
                    _ => "• ".to_owned(),
                };
                let faint = Fmt {
                    faint: true,
                    ..Fmt::default()
                };
                let mut first = self.prefix.clone();
                first.push((marker.clone(), faint));
                self.prefix
                    .push((" ".repeat(marker.chars().count()), Fmt::default()));
                self.cur.prefix = self.prefix.clone();
                self.cur.first = Some(first);
                self.children(node, f, depth);
                self.break_line();
                self.prefix.pop();
                self.cur.prefix = self.prefix.clone();
            }
            "a" => {
                f.link = true;
                let before = self.visible_text_len();
                self.children(node, f, depth);
                let shown = self.text_since(before);
                // Show where a link goes when its text says something else
                // (mentions, matrix.to links to rooms, stay as their text).
                if let Some(href) = attr("href") {
                    let href = sanitize::line(&href);
                    let plain_target = href
                        .strip_prefix("mailto:")
                        .unwrap_or(&href)
                        .trim_end_matches('/');
                    let is_mention = href.starts_with("https://matrix.to/#/");
                    if !is_mention && shown.trim().trim_end_matches('/') != plain_target {
                        self.push(
                            &format!(" ({href})"),
                            Fmt {
                                faint: true,
                                ..Fmt::default()
                            },
                        );
                    }
                }
            }
            "img" => {
                let alt = attr("alt").or_else(|| attr("title")).unwrap_or_default();
                let label = if alt.trim().is_empty() {
                    "[image]".to_owned()
                } else {
                    // Custom emoji are images with their :shortcode: as alt.
                    sanitize::line(&alt)
                };
                f.italic = true;
                self.push(&label, f);
            }
            "span" | "font" => {
                if attr("data-mx-spoiler").is_some() {
                    f.spoiler = true;
                }
                if let Some(c) = attr("data-mx-color").or_else(|| attr("color")) {
                    f.color = parse_color(&c).or(f.color);
                }
                self.children(node, f, depth);
            }
            "tr" => {
                self.break_line();
                self.children(node, f, depth);
                self.break_line();
            }
            "td" | "th" => {
                if !self.cur.is_empty() {
                    self.push(
                        " │ ",
                        Fmt {
                            faint: true,
                            ..Fmt::default()
                        },
                    );
                }
                if name == "th" {
                    f.bold = true;
                }
                self.children(node, f, depth);
            }
            _ => self.children(node, f, depth),
        }
    }

    /// Just the text under `node`, without recursion (absurdly deep input).
    fn flat_text(&mut self, node: &NodeRef, fmt: Fmt) {
        let mut stack = vec![node.clone()];
        while let Some(n) = stack.pop() {
            if let NodeData::Text(t) = n.data() {
                self.text(&t.borrow(), fmt);
            }
            let kids: Vec<NodeRef> = n.children().collect();
            stack.extend(kids.into_iter().rev());
        }
    }

    /// Characters on the current line so far (to see what a link showed).
    fn visible_text_len(&self) -> usize {
        self.cur.spans.iter().map(|(t, _)| t.chars().count()).sum()
    }

    fn text_since(&self, start: usize) -> String {
        let all: String = self.cur.spans.iter().map(|(t, _)| t.as_str()).collect();
        all.chars().skip(start).collect()
    }
}

/// `#rrggbb` (or `#rgb`).
fn parse_color(s: &str) -> Option<[u8; 3]> {
    let h = s.trim().strip_prefix('#')?;
    let digit = |i: usize, len: usize| u8::from_str_radix(h.get(i..i + len)?, 16).ok();
    match h.len() {
        6 => Some([digit(0, 2)?, digit(2, 2)?, digit(4, 2)?]),
        3 => Some([digit(0, 1)? * 17, digit(1, 1)? * 17, digit(2, 1)? * 17]),
        _ => None,
    }
}

/// The lines as plain text (for tests and the command line).
#[cfg(test)]
fn plain(lines: &[Line]) -> Vec<String> {
    lines
        .iter()
        .map(|l| {
            let pre = l.first.as_ref().unwrap_or(&l.prefix);
            pre.iter()
                .chain(&l.spans)
                .map(|(t, _)| t.as_str())
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(html: &str) -> Vec<String> {
        plain(&to_lines(html).unwrap())
    }

    #[test]
    fn inline() {
        let l = to_lines("a <b>bold</b> and <code>x</code>").unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].spans[1].0, "bold");
        assert!(l[0].spans[1].1.bold);
        assert!(l[0].spans[3].1.code);
    }

    #[test]
    fn blocks() {
        assert_eq!(p("<p>one</p><p>two</p>"), ["one", "", "two"]);
        assert_eq!(p("a<br>b"), ["a", "b"]);
        assert_eq!(p("<ul><li>x</li><li>y</li></ul>"), ["• x", "• y"]);
        assert_eq!(
            p("<ol start=\"3\"><li>x</li><li>y</li></ol>"),
            ["3. x", "4. y"]
        );
        assert_eq!(p("<blockquote>q</blockquote>after"), ["▌ q", "after"]);
        assert_eq!(p("<pre><code>a\n  b\n</code></pre>"), ["a", "  b"]);
    }

    #[test]
    fn replies_and_links() {
        assert_eq!(
            p("<mx-reply><blockquote>old</blockquote></mx-reply>new"),
            ["new"]
        );
        assert_eq!(
            p("<a href=\"https://e.org\">https://e.org</a>"),
            ["https://e.org"]
        );
        assert_eq!(
            p("<a href=\"https://e.org\">site</a>"),
            ["site (https://e.org)"]
        );
        assert_eq!(p("<a href=\"https://matrix.to/#/@bob:x\">Bob</a>"), ["Bob"]);
    }

    #[test]
    fn hostile() {
        // Escapes are made inert, deep nesting doesn't overflow the stack.
        assert_eq!(p("a\u{1b}[31mb"), ["a␛[31mb"]);
        let deep = "<b>".repeat(5000) + "x";
        assert_eq!(p(&deep), ["x"]);
        assert!(to_lines("<mx-reply>only</mx-reply>").is_none());
        assert_eq!(parse_color("#ff0080"), Some([255, 0, 128]));
        assert_eq!(parse_color("red"), None);
    }
}
