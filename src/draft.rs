//! Text being typed into a TUI input field: the text, a cursor, and the
//! emacs-style keys that edit it.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::Line;
use unicode_width::UnicodeWidthChar;

/// A draft and its cursor. The cursor is a byte offset that always sits on a
/// char boundary of `text`.
#[derive(Default, Clone, PartialEq, Debug)]
pub struct Draft {
    text: String,
    cursor: usize,
}

impl From<String> for Draft {
    /// Starts editing `text` with the cursor at its end.
    fn from(text: String) -> Self {
        let cursor = text.len();
        Self { text, cursor }
    }
}

impl From<&str> for Draft {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl std::ops::Deref for Draft {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

impl Draft {
    #[cfg(test)]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    #[cfg(test)]
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Inserts `c` at the cursor unless that would make the draft longer than
    /// `limit` bytes.
    pub fn insert(&mut self, c: char, limit: usize) -> bool {
        if self.text.len() + c.len_utf8() > limit {
            return false;
        }
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        true
    }

    /// Inserts pasted text at the cursor, dropping control characters (other
    /// than newline and tab in a multi-line field) and stopping at `limit`.
    pub fn paste(&mut self, input: &str, limit: usize, multiline: bool) {
        for c in input.replace("\r\n", "\n").replace('\r', "\n").chars() {
            if c.is_control() && !(multiline && matches!(c, '\n' | '\t')) {
                continue;
            }
            if !self.insert(c, limit) {
                break;
            }
        }
    }

    /// Applies an editing key. Returns false when the key is not an editing
    /// key, so the caller can handle it (Enter, Esc, ...).
    ///
    /// Keys: characters insert at the cursor; Ctrl+J and Shift+Enter insert a
    /// newline in a multi-line field (and do nothing elsewhere); Ctrl+B/F and
    /// Left/Right move by a character; Ctrl+A/E and Home/End go to the start
    /// or end of the line; Ctrl+P/N and Up/Down move between lines; Backspace
    /// and Ctrl+H delete backward; Delete and Ctrl+D delete forward; Ctrl+K
    /// and Ctrl+U delete to the end or start of the line; Ctrl+W deletes the
    /// word before the cursor.
    pub fn edit(&mut self, key: KeyEvent, limit: usize, multiline: bool) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return false;
        }
        match key.code {
            KeyCode::Char('j') if ctrl && !shift => {
                if multiline {
                    self.insert('\n', limit);
                }
            }
            KeyCode::Enter if shift && !ctrl => {
                if multiline {
                    self.insert('\n', limit);
                }
            }
            KeyCode::Char(c) if !ctrl => {
                if !c.is_control() {
                    self.insert(c, limit);
                }
            }
            KeyCode::Char('b') | KeyCode::Left => self.left(),
            KeyCode::Char('f') | KeyCode::Right => self.right(),
            KeyCode::Char('a') | KeyCode::Home => self.cursor = self.line_start(),
            KeyCode::Char('e') | KeyCode::End => self.cursor = self.line_end(),
            KeyCode::Char('p') | KeyCode::Up if multiline => self.vertical(false),
            KeyCode::Char('n') | KeyCode::Down if multiline => self.vertical(true),
            KeyCode::Char('h') | KeyCode::Backspace => {
                let end = self.cursor;
                self.left();
                self.text.replace_range(self.cursor..end, "");
            }
            KeyCode::Char('d') | KeyCode::Delete => {
                let start = self.cursor;
                self.right();
                self.text.replace_range(start..self.cursor, "");
                self.cursor = start;
            }
            KeyCode::Char('k') => {
                // At the end of a line, join the next line as emacs does.
                let end = match self.line_end() {
                    end if end == self.cursor && end < self.text.len() => end + 1,
                    end => end,
                };
                self.text.replace_range(self.cursor..end, "");
            }
            KeyCode::Char('u') => {
                let start = self.line_start();
                self.text.replace_range(start..self.cursor, "");
                self.cursor = start;
            }
            KeyCode::Char('w') => {
                let before = &self.text[..self.cursor];
                let word = before.trim_end_matches([' ', '\t']);
                let start = word.rfind(char::is_whitespace).map_or(0, |i| {
                    i + word[i..].chars().next().map_or(0, char::len_utf8)
                });
                self.text.replace_range(start..self.cursor, "");
                self.cursor = start;
            }
            _ => return false,
        }
        true
    }

    fn left(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    fn right(&mut self) {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    /// Moves to the previous or next line, keeping the display column where
    /// the line is long enough.
    fn vertical(&mut self, down: bool) {
        let start = self.line_start();
        let column = width(&self.text[start..self.cursor]);
        let target = if down {
            let end = self.line_end();
            if end == self.text.len() {
                return;
            }
            end + 1
        } else {
            if start == 0 {
                return;
            }
            self.text[..start - 1].rfind('\n').map_or(0, |i| i + 1)
        };
        let mut cursor = target;
        let mut used = 0;
        for c in self.text[target..].chars() {
            let w = char_width(c);
            if c == '\n' || used + w > column {
                break;
            }
            used += w;
            cursor += c.len_utf8();
        }
        self.cursor = cursor;
    }

    /// Lays the draft out in `rows` rows of `width` columns, wrapping long
    /// lines, and scrolls so the cursor is visible. Returns the rows and the
    /// cursor's (column, row) inside them.
    pub fn view(&self, width: u16, rows: u16) -> (Vec<Line<'static>>, (u16, u16)) {
        let width = usize::from(width.max(1));
        let mut lines: Vec<String> = vec![String::new()];
        let mut used = 0;
        let mut at = (0, 0);
        for (i, c) in self.text.char_indices() {
            if i == self.cursor {
                at = (used, lines.len() - 1);
            }
            if c == '\n' {
                lines.push(String::new());
                used = 0;
                continue;
            }
            let w = char_width(c);
            if used + w > width {
                lines.push(String::new());
                used = 0;
                if i == self.cursor {
                    at = (0, lines.len() - 1);
                }
            }
            lines
                .last_mut()
                .unwrap()
                .push(if c == '\t' { ' ' } else { c });
            used += w;
        }
        if self.cursor == self.text.len() {
            if used >= width {
                lines.push(String::new());
                used = 0;
            }
            at = (used, lines.len() - 1);
        }
        let rows = usize::from(rows.max(1));
        let top = (at.1 + 1).saturating_sub(rows);
        let shown = lines
            .into_iter()
            .skip(top)
            .take(rows)
            .map(Line::from)
            .collect();
        (shown, (at.0 as u16, (at.1 - top) as u16))
    }
}

fn char_width(c: char) -> usize {
    if c == '\t' { 1 } else { c.width().unwrap_or(0) }
}

fn width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }
    fn ctrl(c: char) -> KeyEvent {
        key(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    fn typed(d: &mut Draft, s: &str) {
        for c in s.chars() {
            assert!(d.edit(key(KeyCode::Char(c), KeyModifiers::NONE), 100, true));
        }
    }

    #[test]
    fn emacs_keys_move_the_cursor_and_insert_there() {
        let mut d = Draft::default();
        typed(&mut d, "あいう");
        d.edit(ctrl('b'), 100, true);
        d.edit(ctrl('b'), 100, true);
        typed(&mut d, "X");
        assert_eq!(d.as_str(), "あXいう");
        d.edit(ctrl('f'), 100, true);
        typed(&mut d, "Y");
        assert_eq!(d.as_str(), "あXいYう");
        d.edit(ctrl('a'), 100, true);
        typed(&mut d, "<");
        d.edit(ctrl('e'), 100, true);
        typed(&mut d, ">");
        assert_eq!(d.as_str(), "<あXいYう>");
        d.edit(key(KeyCode::Left, KeyModifiers::NONE), 100, true);
        d.edit(key(KeyCode::Backspace, KeyModifiers::NONE), 100, true);
        d.edit(key(KeyCode::Home, KeyModifiers::NONE), 100, true);
        d.edit(ctrl('d'), 100, true);
        assert_eq!(d.as_str(), "あXいY>");
        // Moving past either end stays put.
        d.edit(ctrl('b'), 100, true);
        d.edit(ctrl('b'), 100, true);
        assert_eq!(d.cursor(), 0);
        d.edit(key(KeyCode::End, KeyModifiers::NONE), 100, true);
        d.edit(key(KeyCode::Right, KeyModifiers::NONE), 100, true);
        assert_eq!(d.cursor(), d.as_str().len());
    }

    #[test]
    fn ctrl_j_breaks_the_line_at_the_cursor_and_shows_it_at_once() {
        let mut d = Draft::default();
        typed(&mut d, "abcd");
        d.edit(ctrl('b'), 100, true);
        d.edit(ctrl('j'), 100, true);
        assert_eq!(d.as_str(), "abc\nd");
        d.edit(ctrl('e'), 100, true);
        d.edit(ctrl('j'), 100, true);
        // The new empty line is laid out and the cursor is on it.
        let (lines, at) = d.view(20, 5);
        assert_eq!(lines.len(), 3);
        assert_eq!(at, (0, 2));
        typed(&mut d, "e");
        assert_eq!(d.as_str(), "abc\nd\ne");
        d.edit(key(KeyCode::Enter, KeyModifiers::SHIFT), 100, true);
        assert_eq!(d.as_str(), "abc\nd\ne\n");
    }

    #[test]
    fn newline_keys_do_nothing_in_a_single_line_field() {
        let mut d = Draft::from("x");
        assert!(d.edit(ctrl('j'), 100, false));
        assert!(d.edit(key(KeyCode::Enter, KeyModifiers::SHIFT), 100, false));
        assert_eq!(d.as_str(), "x");
        assert!(!d.edit(key(KeyCode::Enter, KeyModifiers::NONE), 100, false));
        assert!(!d.edit(key(KeyCode::Esc, KeyModifiers::NONE), 100, true));
    }

    #[test]
    fn up_and_down_keep_the_column() {
        let mut d = Draft::from("一二三\nab\nwxyz");
        d.edit(key(KeyCode::Up, KeyModifiers::NONE), 100, true);
        assert_eq!(d.cursor(), "一二三\nab".len());
        d.edit(ctrl('p'), 100, true);
        // Column 2 of "一二三" is right after "一".
        assert_eq!(d.cursor(), "一".len());
        d.edit(ctrl('n'), 100, true);
        assert_eq!(d.cursor(), "一二三\nab".len());
        d.edit(key(KeyCode::Down, KeyModifiers::NONE), 100, true);
        assert_eq!(d.cursor(), "一二三\nab\nwx".len());
    }

    #[test]
    fn kill_keys_delete_to_the_line_ends_and_words() {
        let mut d = Draft::from("one two\nthree");
        d.edit(ctrl('w'), 100, true);
        assert_eq!(d.as_str(), "one two\n");
        d.edit(ctrl('b'), 100, true);
        d.edit(ctrl('w'), 100, true);
        assert_eq!(d.as_str(), "one \n");
        d.edit(ctrl('u'), 100, true);
        assert_eq!(d.as_str(), "\n");
        d.edit(ctrl('k'), 100, true);
        assert_eq!(d.as_str(), "");
    }

    #[test]
    fn limit_and_paste_insert_at_the_cursor() {
        let mut d = Draft::from("ad");
        d.edit(ctrl('b'), 100, true);
        d.paste("b\r\nc\u{7}", 100, true);
        assert_eq!(d.as_str(), "ab\ncd");
        d.paste("\nzz", 100, false);
        assert_eq!(d.as_str(), "ab\nczzd");
        let mut d = Draft::from("ab");
        assert!(!d.insert('c', 2));
        assert_eq!(d.as_str(), "ab");
    }

    #[test]
    fn view_wraps_wide_text_and_follows_the_cursor() {
        let d = Draft::from("あいうえ");
        let (lines, at) = d.view(4, 3);
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        assert_eq!(text, ["あい", "うえ", ""]);
        assert_eq!(at, (0, 2));
        let d = Draft::from("1\n2\n3\n4");
        let (lines, at) = d.view(10, 2);
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        assert_eq!(text, ["3", "4"]);
        assert_eq!(at, (1, 1));
    }
}
