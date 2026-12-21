//! Read the interactive Primary prompt and display state changes on one thread.
//! Polling the terminal separately from a buffered line editor can strand the
//! rest of a pasted line until another key arrives. Here crossterm owns both.
use super::{chat::Notices, control::View, session::announcement};
use crossterm::{
    cursor::MoveToColumn,
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute, queue,
    style::{Print, ResetColor},
    terminal::{self, Clear, ClearType},
};
use std::io::{self, Write};
use std::time::Duration;
use tokio::sync::watch;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

struct RawPrompt;

impl Drop for RawPrompt {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            ResetColor,
            DisableBracketedPaste,
            Print("\r\n")
        );
        let _ = terminal::disable_raw_mode();
    }
}

#[derive(Default)]
struct Draft {
    text: String,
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

    fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    // Keep the insertion point visible, even when the terminal is resized.
    fn visible(&self, width: usize) -> (&str, usize) {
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

    fn draw(&self, notice: Option<&str>) -> io::Result<()> {
        let columns = usize::from(terminal::size()?.0);
        let label = if columns >= 7 { "You> " } else { "" };
        let (line, cursor) = self.visible(columns.saturating_sub(label.len() + 1));
        let mut out = io::stdout().lock();
        queue!(out, MoveToColumn(0), Clear(ClearType::CurrentLine))?;
        if let Some(message) = notice {
            for row in message.lines() {
                queue!(out, Print(row), Print("\r\n"))?;
            }
        }
        queue!(
            out,
            Print(console::style(label).magenta().bold()),
            Print(line),
            MoveToColumn((cursor + label.len()) as u16)
        )?;
        out.flush()
    }

    fn edit(&mut self, key: KeyCode, ctrl: bool) {
        match (key, ctrl) {
            (KeyCode::Left, _) | (KeyCode::Char('b'), true) => self.cursor = self.left(),
            (KeyCode::Right, _) | (KeyCode::Char('f'), true) => self.cursor = self.right(),
            (KeyCode::Home, _) | (KeyCode::Char('a'), true) => self.cursor = 0,
            (KeyCode::End, _) | (KeyCode::Char('e'), true) => self.cursor = self.text.len(),
            (KeyCode::Backspace, _) => {
                let from = self.left();
                self.text.drain(from..self.cursor);
                self.cursor = from;
            }
            (KeyCode::Delete, _) | (KeyCode::Char('d'), true) => {
                self.text.drain(self.cursor..self.right());
            }
            (KeyCode::Char('u'), true) => {
                self.text.drain(..self.cursor);
                self.cursor = 0;
            }
            (KeyCode::Char('k'), true) => self.text.truncate(self.cursor),
            (KeyCode::Esc, _) | (KeyCode::Char('c'), true) => *self = Self::default(),
            (KeyCode::Char(c), false) if !c.is_control() => {
                self.text.insert(self.cursor, c);
                self.cursor += c.len_utf8();
            }
            _ => {}
        }
    }
}

pub(super) fn read_line(
    mut changes: watch::Receiver<View>,
    mut previous: View,
    notices: Notices,
) -> io::Result<Option<String>> {
    let mut first = true;
    read_prompt(notices, || {
        if first || changes.has_changed().unwrap_or(false) {
            first = false;
            let view = changes.borrow_and_update().clone();
            let notice = announcement(&previous, &view);
            previous = view;
            notice
        } else {
            None
        }
    })
}

pub(super) fn read_prompt(
    notices: Notices,
    mut update: impl FnMut() -> Option<String>,
) -> io::Result<Option<String>> {
    terminal::enable_raw_mode()?;
    let _restore = RawPrompt;
    execute!(io::stdout(), EnableBracketedPaste)?;
    let mut draft = Draft::default();
    let mut redraw = true;
    loop {
        let notice = update();
        let reply = notices.take();
        if redraw || notice.is_some() {
            draft.draw(notice.as_deref())?;
            redraw = false;
        }
        if let Some(reply) = reply {
            draft.draw(Some(&reply))?;
        }
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        match event::read()? {
            Event::Paste(text) => {
                // A multiline paste is a single editable draft, never several commands.
                draft.insert(&super::clean(&text, text.len()));
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match (key.code, ctrl) {
                    // Between screens the terminal can translate Enter to LF,
                    // which crossterm delivers as Ctrl+J once raw mode resumes.
                    (KeyCode::Enter, _) | (KeyCode::Char('j'), true) => {
                        return Ok(Some(draft.text))
                    }
                    (KeyCode::Char('d'), true) if draft.text.is_empty() => return Ok(None),
                    (code, _) => draft.edit(code, ctrl),
                }
            }
            Event::Resize(_, _) => {}
            _ => continue,
        }
        redraw = true;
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
}
