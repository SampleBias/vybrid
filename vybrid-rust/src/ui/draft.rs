use crossterm::event::{KeyCode, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct Draft {
    pub text: String,
    killed: String,
    // Byte offset of the insertion point. Movement and deletion use graphemes.
    cursor: usize,
}

impl Draft {
    fn left(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(n, _)| n)
    }

    fn right(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    pub fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    // Keep the insertion point visible, even when the terminal is resized.
    pub fn visible(&self, width: usize) -> (&str, usize) {
        let mut start = self.cursor;
        let mut cells = 0;
        for glyph in self.text[..self.cursor].graphemes(true).rev() {
            if cells + glyph.width() > width {
                break;
            }
            cells += glyph.width();
            start -= glyph.len();
        }
        let mut end = self.cursor;
        let mut space = width - cells;
        for glyph in self.text[self.cursor..].graphemes(true) {
            if glyph.width() > space {
                break;
            }
            space -= glyph.width();
            end += glyph.len();
        }
        (&self.text[start..end], cells)
    }

    pub fn paste(&mut self, text: &str) {
        let mut text = text.replace("\r\n", "\n").replace('\r', "\n");
        text.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
        self.insert(&text);
    }

    // Hard breaks are part of the message. Soft wraps exist only on screen.
    pub fn rows(&self, width: usize) -> (Vec<(usize, &str)>, usize, usize) {
        let mut rows = Vec::new();
        let (mut start, mut cells) = (0, 0);
        let mut cursor = (0, 0);
        for (at, glyph) in self.text.grapheme_indices(true) {
            let size = if glyph == "\t" { 1 } else { glyph.width() };
            if glyph != "\n" && cells > 0 && cells + size > width {
                rows.push((start, &self.text[start..at]));
                start = at;
                cells = 0;
            }
            if at == self.cursor {
                cursor = (rows.len(), cells);
            }
            if glyph == "\n" {
                rows.push((start, &self.text[start..at]));
                start = at + 1;
                cells = 0;
            } else {
                cells += size;
            }
        }
        if self.cursor == self.text.len() {
            cursor = (rows.len(), cells);
        }
        rows.push((start, &self.text[start..]));
        (rows, cursor.0, cursor.1)
    }

    fn vertical(&mut self, width: usize, down: bool) {
        let (rows, row, mut cells) = self.rows(width);
        let index = if down {
            row + 1
        } else if row > 0 {
            row - 1
        } else {
            return;
        };
        let Some(&(mut pos, line)) = rows.get(index) else {
            return;
        };
        for glyph in line.graphemes(true) {
            let size = if glyph == "\t" { 1 } else { glyph.width() };
            if size > cells {
                break;
            }
            pos += glyph.len();
            cells -= size;
        }
        self.cursor = pos;
    }

    fn word_left(&self) -> usize {
        let left = self.text[..self.cursor].trim_end();
        left.trim_end_matches(|c: char| !c.is_whitespace()).len()
    }

    pub fn key(&mut self, key: KeyCode, modifiers: KeyModifiers, width: usize) {
        let ctrl = modifiers.contains(KeyModifiers::CONTROL);
        let word = modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);
        let alt = modifiers.contains(KeyModifiers::ALT);
        match key {
            KeyCode::Up | KeyCode::Down => self.vertical(width, key == KeyCode::Down),
            KeyCode::Char('b') if alt => self.cursor = self.word_left(),
            KeyCode::Char('f') if alt => self.key(KeyCode::Right, modifiers, width),
            KeyCode::Left if word => self.cursor = self.word_left(),
            KeyCode::Right if word => {
                let tail = self.text[self.cursor..].trim_start();
                self.cursor =
                    self.text.len() - tail.trim_start_matches(|c: char| !c.is_whitespace()).len();
            }
            KeyCode::Backspace if word => self.edit(KeyCode::Char('w'), true),
            _ => self.edit(key, ctrl),
        }
    }

    fn edit(&mut self, key: KeyCode, ctrl: bool) {
        match (key, ctrl) {
            (KeyCode::Left, _) | (KeyCode::Char('b'), true) => self.cursor = self.left(),
            (KeyCode::Right, _) | (KeyCode::Char('f'), true) => self.cursor = self.right(),
            (KeyCode::Home, true) => self.cursor = 0,
            (KeyCode::End, true) => self.cursor = self.text.len(),
            (KeyCode::Home, _) | (KeyCode::Char('a'), true) => {
                self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
            }
            (KeyCode::End, _) | (KeyCode::Char('e'), true) => {
                self.cursor = self.text[self.cursor..]
                    .find('\n')
                    .map_or(self.text.len(), |i| self.cursor + i);
            }
            (KeyCode::Backspace, _) => {
                let from = self.left();
                self.text.drain(from..self.cursor);
                self.cursor = from;
            }
            (KeyCode::Delete, _) | (KeyCode::Char('d'), true) => {
                self.text.drain(self.cursor..self.right());
            }
            (KeyCode::Char('u' | 'w'), true) => {
                let start = if key == KeyCode::Char('w') {
                    self.word_left()
                } else {
                    self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
                };
                self.killed = self.text.drain(start..self.cursor).collect();
                self.cursor = start;
            }
            (KeyCode::Char('k'), true) => {
                let end = self.text[self.cursor..]
                    .find('\n')
                    .map_or(self.text.len(), |i| self.cursor + i.max(1));
                self.killed = self.text.drain(self.cursor..end).collect();
            }
            (KeyCode::Char('y'), true) => {
                self.text.insert_str(self.cursor, &self.killed);
                self.cursor += self.killed.len();
            }
            (KeyCode::Esc, _) | (KeyCode::Char('c'), true) => *self = Self::default(),
            (KeyCode::Char(c), false) if !c.is_control() => {
                self.text.insert(self.cursor, c);
                self.cursor += c.len_utf8();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_editing_and_resizing_keep_the_cursor_within_the_line() {
        let mut d = Draft::default();
        d.insert("a界e\u{301}");
        assert_eq!(d.visible(3), ("界e\u{301}", 3));
        d.edit(KeyCode::Left, false);
        d.edit(KeyCode::Delete, false);
        assert_eq!(d.text, "a界");
        d.edit(KeyCode::Backspace, false);
        d.insert("ed");
        d.edit(KeyCode::Home, false);
        d.edit(KeyCode::Char('b'), false);
        assert_eq!(d.visible(3), ("bae", 1));
        assert_eq!(d.visible(0), ("", 0));
        d.edit(KeyCode::Char('u'), true);
        assert_eq!(d.text, "aed");
        d.edit(KeyCode::Char('k'), true);
        assert!(d.text.is_empty());
    }

    #[test]
    fn paste_and_wrapping_preserve_real_line_breaks_and_cursor_position() {
        let mut d = Draft::default();
        d.paste("one\r\n\r\n界e\u{301}\rthree");
        assert_eq!(d.text, "one\n\n界e\u{301}\nthree");
        let (rows, row, col) = d.rows(3);
        assert_eq!((rows.len(), row, col), (5, 4, 2));
        assert_eq!(rows[2].1, "界e\u{301}");
        assert_eq!(rows[4].1, "ee");
        d.vertical(3, false);
        d.insert("!");
        assert_eq!(d.text, "one\n\n界e\u{301}\nth!ree");
        d.vertical(30, false);
        d.insert("?");
        assert_eq!(d.text, "one\n\n界e\u{301}?\nth!ree");
        d.edit(KeyCode::Home, false);
        d.edit(KeyCode::Backspace, false);
        assert_eq!(d.text, "one\n界e\u{301}?\nth!ree");
    }
}
