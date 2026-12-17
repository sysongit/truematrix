//! The message composer: a small multi-line editor with emacs/readline keys.
//!
//! Text is kept as a `Vec<char>` with a cursor index; good enough for chat
//! messages, and it keeps every edit trivially correct on char boundaries.

use unicode_width::UnicodeWidthChar;

#[derive(Default)]
pub struct Composer {
    text: Vec<char>,
    cursor: usize,
    /// Last killed text, for C-y.
    kill: Vec<char>,
    /// Consecutive kills append to the kill buffer, like emacs.
    last_was_kill: bool,
    undo: Vec<(Vec<char>, usize)>,
    /// Whether the last edit was a plain insert (inserts are undone together).
    last_was_insert: bool,
    /// Sent messages, oldest first; this session only (never written to disk).
    history: Vec<String>,
    /// Position while browsing history, and the draft that was being typed.
    history_pos: Option<usize>,
    draft: Vec<char>,
}

/// What the cursor movement keys do at the composer's first/last line.
pub enum Vertical {
    Moved,
    AtEdge,
}

impl Composer {
    pub fn text(&self) -> String {
        self.text.iter().collect()
    }

    /// Replace the text (e.g. to edit a sent message), cursor at the end.
    pub fn set_text(&mut self, s: &str) {
        self.snapshot();
        self.text = s.chars().collect();
        self.cursor = self.text.len();
        self.reset_chains();
    }

    /// Clear without adding to the history.
    pub fn take_silently(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.undo.clear();
        self.history_pos = None;
        self.reset_chains();
    }

    /// Take the text for sending; remembers it in the history.
    pub fn take(&mut self) -> String {
        let s = self.text();
        if !s.trim().is_empty() && self.history.last() != Some(&s) {
            self.history.push(s.clone());
        }
        self.text.clear();
        self.cursor = 0;
        self.undo.clear();
        self.history_pos = None;
        self.reset_chains();
        s
    }

    fn reset_chains(&mut self) {
        self.last_was_kill = false;
        self.last_was_insert = false;
    }

    fn snapshot(&mut self) {
        self.undo.push((self.text.clone(), self.cursor));
        if self.undo.len() > 200 {
            self.undo.remove(0);
        }
    }

    // ---- insertion ----

    pub fn insert_char(&mut self, c: char) {
        if !self.last_was_insert || c == ' ' || c == '\n' {
            self.snapshot();
        }
        self.text.insert(self.cursor, c);
        self.cursor += 1;
        self.last_was_kill = false;
        self.last_was_insert = true;
    }

    /// Insert pasted text. Control characters other than newline and tab
    /// are dropped (a paste can carry escape sequences).
    pub fn insert_str(&mut self, s: &str) {
        self.snapshot();
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        for c in s.chars() {
            let c = if c == '\t' { ' ' } else { c };
            if c == '\n' || !c.is_control() {
                self.text.insert(self.cursor, c);
                self.cursor += 1;
            }
        }
        self.reset_chains();
    }

    /// Where the cursor is, in characters.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Put the cursor here (in characters; e.g. where the mouse clicked).
    pub fn set_cursor(&mut self, at: usize) {
        self.cursor = at.min(self.text.len());
        self.reset_chains();
    }

    /// The text before the cursor.
    pub fn before_cursor(&self) -> &[char] {
        &self.text[..self.cursor]
    }

    /// Replace the text from `start` to the cursor (one undo step).
    pub fn replace_before_cursor(&mut self, start: usize, s: &str) {
        self.snapshot();
        let start = start.min(self.cursor);
        self.text.splice(start..self.cursor, s.chars());
        self.cursor = start + s.chars().count();
        self.reset_chains();
    }

    // ---- movement ----

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
        self.reset_chains();
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.text.len());
        self.reset_chains();
    }

    pub fn line_start(&mut self) {
        self.cursor = self.line_start_of(self.cursor);
        self.reset_chains();
    }

    pub fn line_end(&mut self) {
        self.cursor = self.line_end_of(self.cursor);
        self.reset_chains();
    }

    pub fn word_left(&mut self) {
        self.cursor = self.word_left_of(self.cursor);
        self.reset_chains();
    }

    pub fn word_right(&mut self) {
        self.cursor = self.word_right_of(self.cursor);
        self.reset_chains();
    }

    pub fn buffer_start(&mut self) {
        self.cursor = 0;
        self.reset_chains();
    }

    pub fn buffer_end(&mut self) {
        self.cursor = self.text.len();
        self.reset_chains();
    }

    /// Move to the previous logical line, keeping the column.
    pub fn up(&mut self) -> Vertical {
        let start = self.line_start_of(self.cursor);
        if start == 0 {
            return Vertical::AtEdge;
        }
        let col = self.cursor - start;
        let prev_start = self.line_start_of(start - 1);
        self.cursor = (prev_start + col).min(start - 1);
        self.reset_chains();
        Vertical::Moved
    }

    /// Move to the next logical line, keeping the column.
    pub fn down(&mut self) -> Vertical {
        let end = self.line_end_of(self.cursor);
        if end == self.text.len() {
            return Vertical::AtEdge;
        }
        let col = self.cursor - self.line_start_of(self.cursor);
        let next_start = end + 1;
        self.cursor = (next_start + col).min(self.line_end_of(next_start));
        self.reset_chains();
        Vertical::Moved
    }

    // ---- deletion ----

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.snapshot();
            self.cursor -= 1;
            self.text.remove(self.cursor);
        }
        self.reset_chains();
    }

    pub fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.snapshot();
            self.text.remove(self.cursor);
        }
        self.reset_chains();
    }

    fn kill_range(&mut self, from: usize, to: usize, prepend: bool) {
        if from == to {
            return;
        }
        self.snapshot();
        let killed: Vec<char> = self.text.drain(from..to).collect();
        if self.last_was_kill {
            if prepend {
                let mut k = killed;
                k.extend_from_slice(&self.kill);
                self.kill = k;
            } else {
                self.kill.extend(killed);
            }
        } else {
            self.kill = killed;
        }
        self.cursor = from;
        self.last_was_kill = true;
        self.last_was_insert = false;
    }

    /// C-k: kill to end of line; at the end of a line, kill the newline.
    pub fn kill_line(&mut self) {
        let end = self.line_end_of(self.cursor);
        let end = if end == self.cursor && end < self.text.len() {
            end + 1
        } else {
            end
        };
        self.kill_range(self.cursor, end, false);
    }

    /// C-u: kill to start of line.
    pub fn kill_line_backward(&mut self) {
        let start = self.line_start_of(self.cursor);
        self.kill_range(start, self.cursor, true);
    }

    /// M-d
    pub fn kill_word(&mut self) {
        let end = self.word_right_of(self.cursor);
        self.kill_range(self.cursor, end, false);
    }

    /// M-Backspace, C-w
    pub fn kill_word_backward(&mut self) {
        let start = self.word_left_of(self.cursor);
        self.kill_range(start, self.cursor, true);
    }

    /// C-y
    pub fn yank(&mut self) {
        if self.kill.is_empty() {
            return;
        }
        self.snapshot();
        let k = self.kill.clone();
        let n = k.len();
        self.text.splice(self.cursor..self.cursor, k);
        self.cursor += n;
        self.reset_chains();
    }

    /// C-t: swap the two characters around the cursor.
    pub fn transpose(&mut self) {
        if self.text.len() < 2 || self.cursor == 0 {
            return;
        }
        self.snapshot();
        let at = if self.cursor == self.text.len() {
            self.cursor - 1
        } else {
            self.cursor
        };
        self.text.swap(at - 1, at);
        self.cursor = at + 1;
        self.reset_chains();
    }

    /// C-/ or C-_
    pub fn undo(&mut self) {
        if let Some((text, cursor)) = self.undo.pop() {
            self.text = text;
            self.cursor = cursor;
        }
        self.reset_chains();
    }

    // ---- history ----

    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let pos = match self.history_pos {
            None => {
                self.draft = self.text.clone();
                self.history.len() - 1
            }
            Some(0) => return,
            Some(p) => p - 1,
        };
        self.history_pos = Some(pos);
        self.text = self.history[pos].chars().collect();
        self.cursor = self.text.len();
        self.undo.clear();
        self.reset_chains();
    }

    pub fn history_next(&mut self) {
        let Some(pos) = self.history_pos else { return };
        if pos + 1 < self.history.len() {
            self.history_pos = Some(pos + 1);
            self.text = self.history[pos + 1].chars().collect();
        } else {
            self.history_pos = None;
            self.text = std::mem::take(&mut self.draft);
        }
        self.cursor = self.text.len();
        self.undo.clear();
        self.reset_chains();
    }

    // ---- helpers ----

    fn line_start_of(&self, i: usize) -> usize {
        self.text[..i]
            .iter()
            .rposition(|&c| c == '\n')
            .map_or(0, |p| p + 1)
    }

    fn line_end_of(&self, i: usize) -> usize {
        self.text[i..]
            .iter()
            .position(|&c| c == '\n')
            .map_or(self.text.len(), |p| i + p)
    }

    fn word_left_of(&self, mut i: usize) -> usize {
        while i > 0 && !self.text[i - 1].is_alphanumeric() {
            i -= 1;
        }
        while i > 0 && self.text[i - 1].is_alphanumeric() {
            i -= 1;
        }
        i
    }

    fn word_right_of(&self, mut i: usize) -> usize {
        let n = self.text.len();
        while i < n && !self.text[i].is_alphanumeric() {
            i += 1;
        }
        while i < n && self.text[i].is_alphanumeric() {
            i += 1;
        }
        i
    }

    /// Lay the text out in rows of at most `width` columns (hard-wrapped at
    /// character level, so the cursor maps exactly). Returns the rows and the
    /// cursor's (row, column).
    pub fn layout(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        let width = width.max(2);
        let mut rows = vec![String::new()];
        let mut col = 0;
        let mut cursor = (0, 0);
        for (i, &c) in self.text.iter().enumerate() {
            if i == self.cursor {
                cursor = (rows.len() - 1, col);
            }
            if c == '\n' {
                rows.push(String::new());
                col = 0;
                continue;
            }
            let w = c.width().unwrap_or(0);
            if col + w > width {
                rows.push(String::new());
                col = 0;
                if i == self.cursor {
                    cursor = (rows.len() - 1, 0);
                }
            }
            rows.last_mut().expect("at least one row").push(c);
            col += w;
        }
        if self.cursor == self.text.len() {
            // A cursor past the last column wraps to the next row.
            if col >= width {
                rows.push(String::new());
                col = 0;
            }
            cursor = (rows.len() - 1, col);
        }
        (rows, cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(text: &str, cursor: usize) -> Composer {
        Composer {
            text: text.chars().collect(),
            cursor,
            ..Default::default()
        }
    }

    #[test]
    fn words_and_kills() {
        let mut c = with("hello brave new world", 21);
        c.kill_word_backward();
        assert_eq!(c.text(), "hello brave new ");
        c.kill_word_backward();
        assert_eq!(c.text(), "hello brave ");
        c.yank();
        assert_eq!(
            c.text(),
            "hello brave new world",
            "consecutive kills accumulate"
        );
        c.line_start();
        c.word_right();
        assert_eq!(c.cursor, 5);
        c.kill_line();
        assert_eq!(c.text(), "hello");
        c.undo();
        assert_eq!(c.text(), "hello brave new world");
    }

    #[test]
    fn multiline_movement() {
        let mut c = with("abc\nde\nfghij", 2);
        assert!(matches!(c.down(), Vertical::Moved));
        assert_eq!(c.cursor, 6); // end of "de"
        assert!(matches!(c.down(), Vertical::Moved));
        assert_eq!(c.cursor, 9); // col 2 of "fghij"
        assert!(matches!(c.down(), Vertical::AtEdge));
        c.line_start();
        assert_eq!(c.cursor, 7);
        c.kill_line_backward();
        assert_eq!(c.text(), "abc\nde\nfghij");
        c.left();
        c.kill_line(); // at end of line: kills the newline
        assert_eq!(c.text(), "abc\ndefghij");
    }

    #[test]
    fn history_keeps_draft() {
        let mut c = Composer::default();
        for m in ["one", "two"] {
            c.insert_str(m);
            c.take();
        }
        c.insert_str("draft");
        c.history_prev();
        assert_eq!(c.text(), "two");
        c.history_prev();
        assert_eq!(c.text(), "one");
        c.history_next();
        c.history_next();
        assert_eq!(c.text(), "draft");
    }

    #[test]
    fn paste_drops_controls() {
        let mut c = Composer::default();
        c.insert_str("a\x1b[31mb\r\nc\x07");
        assert_eq!(c.text(), "a[31mb\nc");
    }

    #[test]
    fn layout_wraps_and_places_cursor() {
        let c = with("abcdef\nxy", 4);
        let (rows, cur) = c.layout(4);
        assert_eq!(rows, ["abcd", "ef", "xy"]);
        assert_eq!(cur, (1, 0));
        let c = with("abcd", 4);
        assert_eq!(c.layout(4), (vec!["abcd".into(), "".into()], (1, 0)));
        let c = with("日本語", 3);
        let (rows, cur) = c.layout(4);
        assert_eq!(rows, ["日本", "語"]);
        assert_eq!(cur, (1, 2));
    }
}
