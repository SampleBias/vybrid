use super::draft::Draft;
use super::reasoning::{Panel, Reasoning};
use console::style;
#[cfg(unix)]
use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{
    cursor::{MoveTo, MoveToColumn, MoveUp},
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute, queue,
    style::{Print, ResetColor},
    terminal::{self, Clear, ClearType},
};
use std::future::Future;
use std::io::{self, Write};
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

pub struct ChatPrompt {
    panel: Option<Panel>,
}

impl ChatPrompt {
    pub fn primary() -> io::Result<Self> {
        Ok(Self {
            panel: super::interactive_terminal().then(Panel::default),
        })
    }

    pub fn new() -> io::Result<Self> {
        Ok(Self { panel: None })
    }

    pub async fn capture<T>(&self, reply: impl Future<Output = T>) -> T {
        let Some(panel) = &self.panel else {
            return reply.await;
        };
        let (result, reasoning) = Reasoning::capture(reply).await;
        panel.set(reasoning);
        result
    }

    pub fn clear_reasoning(&self) {
        if let Some(panel) = &self.panel {
            panel.set(Reasoning::default());
        }
    }

    pub fn toggle_reasoning(&self) -> bool {
        self.panel.as_ref().is_some_and(Panel::toggle)
    }

    pub fn read_line(&mut self) -> io::Result<Option<String>> {
        if super::interactive_terminal() {
            return read_input(self.panel.as_ref(), None);
        }
        print!("{} ", style("You>").magenta().bold());
        crate::stdio::flush_stdout();
        let mut line = String::new();
        let bytes = io::stdin().read_line(&mut line)?;
        Ok((bytes > 0).then_some(line))
    }
}

pub fn read_with_notices(
    mut notices: impl FnMut() -> Option<String>,
) -> io::Result<Option<String>> {
    read_input(None, Some(&mut notices))
}

struct RawPrompt;

impl RawPrompt {
    fn open() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self;
        execute!(io::stdout(), EnableBracketedPaste)?;
        // Ask compatible terminals to report Shift+Enter separately from Enter.
        #[cfg(unix)]
        execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        Ok(guard)
    }
}

impl Drop for RawPrompt {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
        let _ = execute!(
            io::stdout(),
            ResetColor,
            DisableBracketedPaste,
            Print("\r\n")
        );
        let _ = terminal::disable_raw_mode();
    }
}

// Widths of the previous input rows up to the cursor. If the terminal
// narrows, each of those rows can reflow before the resize event arrives.
#[derive(Default)]
struct Frame {
    above: Vec<usize>,
    column: usize,
}

impl Frame {
    fn draw(
        &mut self,
        draft: &Draft,
        panel: Option<&Panel>,
        notice: Option<&str>,
        submit: bool,
    ) -> io::Result<usize> {
        let (cols, height) = terminal::size()?;
        let cols = usize::from(cols).max(1);
        let label = if cols >= 8 { "You> " } else { "" };
        let width = cols.saturating_sub(label.len() + 1).max(1);
        let framed = panel.is_some() && height >= 4;
        let (rows, row, col) = if !framed && !draft.text.contains('\n') {
            let (line, col) = draft.visible(width);
            (vec![(0, line)], 0, col)
        } else {
            draft.rows(width)
        };
        let limit = usize::from(height)
            .saturating_sub(if framed { 2 } else { 0 })
            .max(1);
        let start = (row + 1).saturating_sub(limit);
        let rows = &rows[start..rows.len().min(start + limit)];
        let row = row - start;
        let mut buf = Vec::new();
        let up = self
            .above
            .drain(..)
            .map(|n| n.div_ceil(cols).max(1))
            .sum::<usize>()
            + self.column / cols;
        queue!(buf, MoveToColumn(0))?;
        if up > 0 {
            queue!(buf, MoveUp(up.min(usize::from(height)) as u16))?;
        }
        queue!(buf, Clear(ClearType::FromCursorDown))?;
        if let Some(message) = notice {
            for line in message.lines() {
                queue!(buf, Print(line), Print("\r\n"))?;
            }
        }
        if let Some(panel) = panel {
            if submit {
                panel.submit(true);
            }
            let space = height.saturating_sub((rows.len() - 1) as u16);
            queue!(buf, Print(panel.draw((space, cols as u16))))?;
        }
        let rule = if framed {
            "─".repeat(cols - 1)
        } else {
            String::new()
        };
        if framed {
            self.above.push(cols - 1);
            queue!(buf, Print(style(&rule).dim()), Print("\r\n"))?;
        }
        for (i, (_, text)) in rows.iter().enumerate() {
            let text = text.replace('\t', " ");
            if i == 0 {
                queue!(buf, Print(style(label).magenta().bold()))?;
            } else {
                queue!(buf, Print("\r\n"))?;
                if !label.is_empty() {
                    queue!(buf, Print(style("  │  ").dim()))?;
                }
            }
            if i < row {
                self.above.push(label.len() + text.width());
            }
            queue!(buf, Print(text))?;
        }
        if framed {
            queue!(buf, Print("\r\n"), Print(style(rule).dim()))?;
        }
        if !submit {
            let back = rows.len() - 1 - row + usize::from(framed);
            if back > 0 {
                queue!(buf, MoveUp(back as u16))?;
            }
            self.column = (label.len() + col).min(cols - 1);
            queue!(buf, MoveToColumn(self.column as u16))?;
        }
        let mut out = io::stdout().lock();
        out.write_all(&buf)?;
        out.flush()?;
        Ok(width)
    }
}

fn read_input(
    panel: Option<&Panel>,
    mut notices: Option<&mut dyn FnMut() -> Option<String>>,
) -> io::Result<Option<String>> {
    let _restore = RawPrompt::open()?;
    let mut draft = Draft::default();
    let mut frame = Frame::default();
    if let Some(panel) = panel {
        panel.submit(false);
    }
    let mut redraw = true;
    let mut width = 1;
    loop {
        let message = notices.as_mut().and_then(|next| next());
        if redraw || message.is_some() {
            width = frame.draw(&draft, panel, message.as_deref(), false)?;
            redraw = false;
        }
        if notices.is_some() && !event::poll(Duration::from_millis(100))? {
            continue;
        }
        match event::read()? {
            Event::Resize(_, _) => {}
            Event::Paste(text) => draft.paste(&text),
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match (key.code, ctrl) {
                    (KeyCode::Enter, _)
                        if key
                            .modifiers
                            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
                    {
                        draft.insert("\n")
                    }
                    (KeyCode::Char('j'), true) if notices.is_none() => draft.insert("\n"),
                    // Between mesh screens, canonical mode may turn a queued Enter into LF.
                    (KeyCode::Enter, _) | (KeyCode::Char('j'), true) => {
                        if panel.is_some() || draft.text.contains('\n') {
                            frame.draw(&draft, panel, None, true)?;
                        }
                        return Ok(Some(draft.text));
                    }
                    (KeyCode::Char('d'), true) if draft.text.is_empty() => return Ok(None),
                    (KeyCode::Char('c'), true) if notices.is_none() => return Ok(None),
                    (KeyCode::Char('o'), true) => {
                        if let Some(panel) = panel {
                            panel.toggle();
                        }
                    }
                    (KeyCode::PageUp | KeyCode::PageDown, _) => {
                        if let Some(panel) = panel {
                            panel.page(key.code == KeyCode::PageDown);
                        }
                    }
                    (KeyCode::Char('l'), true) => {
                        execute!(io::stdout(), Clear(ClearType::All), MoveTo(0, 0))?;
                        frame = Frame::default();
                        if let Some(panel) = panel {
                            panel.clear_screen();
                        }
                    }
                    (code, _) => draft.key(code, key.modifiers, width),
                }
            }
            _ => continue,
        }
        redraw = true;
    }
}
