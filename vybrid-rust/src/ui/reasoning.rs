//! Display-only state for the latest interactive turn. No summaries enter the chat history.
use crate::client::groq::Delta;
use console::{style, Term};
use rustyline::{
    Cmd, ConditionalEventHandler, Event, EventContext, KeyCode, KeyEvent, RepeatCount,
};
use std::cell::RefCell;
use std::future::Future;
use std::sync::{Arc, Mutex};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

tokio::task_local! {
    static TURN: RefCell<Reasoning>;
}

#[derive(Default)]
pub struct Reasoning {
    text: String,
    summary: bool,
    truncated: bool,
}

impl Reasoning {
    pub(super) async fn capture<T>(reply: impl Future<Output = T>) -> (T, Self) {
        let mut task = std::pin::pin!(TURN.scope(RefCell::default(), reply));
        let result = task.as_mut().await;
        let reasoning = task.take_value().unwrap_or_default().into_inner();
        (result, reasoning)
    }

    pub fn for_attempt() -> Option<Self> {
        TURN.try_with(|_| Self::default()).ok()
    }

    pub fn push(&mut self, delta: &Delta) {
        for text in delta.summaries() {
            if !self.summary && !text.trim().is_empty() {
                *self = Self {
                    summary: true,
                    ..Self::default()
                };
            }
            if self.summary {
                self.append(text);
            }
        }
        // Retain the existing visible Thinking stream only when there is no summary.
        if !self.summary {
            if let Some(text) = &delta.reasoning_content {
                self.append(text);
            }
        }
    }

    fn append(&mut self, text: &str) {
        const LIMIT: usize = 32 * 1024;
        if !self.truncated {
            let end = text.floor_char_boundary(LIMIT - self.text.len());
            self.text.push_str(&text[..end]);
            self.truncated = end < text.len();
        }
    }

    /// Commit only a completed stream. Combine successful tool rounds, giving
    /// explicit summaries precedence over the pre-existing Thinking display.
    pub fn commit(self) {
        if self.text.trim().is_empty() {
            return;
        }
        TURN.with(|captured| {
            let mut turn = captured.borrow_mut();
            if turn.text.is_empty() || (self.summary && !turn.summary) {
                *turn = self;
            } else if turn.summary == self.summary {
                turn.append("\n");
                turn.append(&self.text);
                turn.truncated |= self.truncated;
            }
        });
    }
}

#[derive(Clone, Default)]
pub(super) struct Panel(Arc<Mutex<View>>);

#[derive(Default)]
struct View {
    reasoning: Reasoning,
    expanded: bool,
    page: usize,
    pages: usize,
    // The strip above Rustyline's first rule is ours. Only repaint it on
    // changes, leaving the editor responsible for the draft and cursor.
    painted: Vec<usize>,
    size: Option<(u16, u16)>,
    submitted: bool,
}

impl Panel {
    pub fn set(&self, mut reasoning: Reasoning) {
        reasoning.text = console::strip_ansi_codes(&reasoning.text)
            .chars()
            .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
            .collect::<String>()
            .trim()
            .to_owned();
        *self.0.lock().unwrap() = View {
            reasoning,
            ..View::default()
        };
    }

    pub fn toggle(&self) -> bool {
        let mut view = self.0.lock().unwrap();
        if view.reasoning.text.is_empty() {
            return false;
        }
        view.expanded = !view.expanded;
        view.size = None;
        true
    }

    pub fn submit(&self, submitted: bool) {
        let mut view = self.0.lock().unwrap();
        view.submitted = submitted;
        view.size = None;
    }

    pub fn draw(&self) -> String {
        let mut view = self.0.lock().unwrap();
        if view.reasoning.text.is_empty() {
            return String::new();
        }
        let size = Term::stdout().size();
        if view.size == Some(size) {
            return String::new();
        }
        view.size = Some(size);
        let (height, width) = (usize::from(size.0), usize::from(size.1).max(1));
        let mut out = String::new();
        let old_rows: usize = view
            .painted
            .drain(..)
            .map(|n| n.div_ceil(width).max(1))
            .sum();
        if old_rows > 0 {
            out.push_str(&format!("\x1b[{old_rows}A\r\x1b[J"));
        }
        if !view.submitted && height >= 4 && width >= 4 {
            for line in view.lines(width - 1, height.saturating_sub(5)) {
                view.painted.push(console::measure_text_width(&line));
                out.push_str(&line);
                out.push('\n');
            }
        }
        out
    }
}

impl ConditionalEventHandler for Panel {
    fn handle(&self, event: &Event, _: RepeatCount, _: bool, _: &EventContext) -> Option<Cmd> {
        let Event::KeySeq(keys) = event else {
            return None;
        };
        let key = *keys.first()?;
        if key == KeyEvent::ctrl('L') {
            let mut view = self.0.lock().unwrap();
            view.painted.clear();
            view.size = None;
            return Some(Cmd::ClearScreen);
        }
        match key.0 {
            KeyCode::PageDown | KeyCode::PageUp => {
                let mut view = self.0.lock().unwrap();
                if !view.expanded || view.pages < 2 {
                    return None;
                }
                view.page = if key.0 == KeyCode::PageDown {
                    (view.page + 1).min(view.pages - 1)
                } else {
                    view.page.saturating_sub(1)
                };
                view.size = None;
            }
            _ => {
                self.toggle();
            }
        }
        Some(Cmd::Repaint)
    }
}

impl View {
    fn lines(&mut self, width: usize, rows: usize) -> Vec<String> {
        let title = if self.reasoning.summary {
            "Reasoning summary"
        } else {
            "Thinking"
        };
        let expanded = self.expanded && rows >= 3;
        let prefix = if expanded { "╭─ ▾ " } else { "▸ " };
        let hint = if expanded {
            "Ctrl+O collapse"
        } else {
            "Ctrl+O expand"
        };
        let heading = format!("{prefix}{title}");
        let space = width.saturating_sub(heading.width() + hint.len());
        let header = if space >= 2 {
            format!(
                "{}{}{}",
                style(heading).color256(183),
                " ".repeat(space),
                style(hint).dim()
            )
        } else {
            style(console::truncate_str(&heading, width, "…"))
                .color256(183)
                .to_string()
        };
        let mut lines = vec![header];
        self.pages = 1;
        if !expanded {
            return lines;
        }

        let body = wrap(&self.reasoning.text, width - 2);
        let per_page = rows - 2;
        self.pages = body.len().div_ceil(per_page).max(1);
        self.page = self.page.min(self.pages - 1);
        for row in body.iter().skip(self.page * per_page).take(per_page) {
            lines.push(format!("{} {}", style("│").color256(139), style(row).dim()));
        }
        let mut footer = "╰─".to_string();
        if self.pages > 1 {
            footer.push_str(&format!(" {}/{}  PgUp/PgDn", self.page + 1, self.pages));
        }
        if self.reasoning.truncated {
            footer.push_str("  (truncated)");
        }
        lines.push(
            style(console::truncate_str(&footer, width, "…"))
                .color256(139)
                .to_string(),
        );
        lines
    }
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut row = String::new();
        let mut used = 0;
        for word in line.split_whitespace() {
            if used > 0 {
                if used + 1 + word.width() > width {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                } else {
                    row.push(' ');
                    used += 1;
                }
            }
            for glyph in word.graphemes(true) {
                if used > 0 && used + glyph.width() > width {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                }
                row.push_str(glyph);
                used += glyph.width();
            }
        }
        rows.push(row);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn only_completed_attempts_contribute_and_summaries_take_priority() {
        assert!(Reasoning::for_attempt().is_none());
        let (_, result) = Reasoning::capture(async {
            let mut retry = Reasoning::for_attempt().unwrap();
            retry.push(&serde_json::from_value(json!({"reasoning_summary":"cut off"})).unwrap());
            drop(retry);

            let mut first = Reasoning::for_attempt().unwrap();
            first.push(&serde_json::from_value(json!({"reasoning_content":"fallback"})).unwrap());
            first.commit();

            let mut next = Reasoning::for_attempt().unwrap();
            for chunk in [
                json!({"reasoning_content":"early fallback"}),
                json!({"reasoning_details":[
                    {"type":"reasoning.text", "text":"unrelated detail"},
                    {"type":"reasoning.encrypted", "data":"opaque"},
                    {"type":"reasoning.summary", "summary":"Checked"}
                ]}),
                json!({"reasoning_details":[{"type":"reasoning.summary","summary":" the file."}]}),
                json!({"reasoning_content":"late fallback"}),
            ] {
                let delta: Delta = serde_json::from_value(chunk).unwrap();
                assert!(serde_json::to_value(&delta)
                    .unwrap()
                    .get("reasoning_details")
                    .is_none());
                next.push(&delta);
            }
            next.commit();
            let mut last = Reasoning::for_attempt().unwrap();
            last.push(&serde_json::from_value(json!({"reasoning_summary":"Ran tests."})).unwrap());
            last.commit();
        })
        .await;
        assert!(result.summary);
        assert_eq!(result.text, "Checked the file.\nRan tests.");
        assert!(Reasoning::for_attempt().is_none());
    }

    #[test]
    fn folded_content_is_sanitized_bounded_and_cleared() {
        let panel = Panel::default();
        let mut text = Reasoning::default();
        text.append("\x1b[2JOne\r\nTwo\x07");
        text.append(&"界".repeat(20_000));
        assert!(text.truncated && text.text.len() <= 32 * 1024);
        panel.set(text);
        {
            let mut view = panel.0.lock().unwrap();
            assert!(view.reasoning.text.starts_with("One\nTwo界"));
            let folded = view.lines(60, 10);
            assert_eq!(folded.len(), 1);
            assert!(folded[0].contains("Ctrl+O expand"));
            assert!(!folded[0].contains("One"));
        }
        assert!(panel.toggle());
        panel.set(Reasoning::default());
        assert!(!panel.toggle());
        assert!(panel.draw().is_empty());
    }

    #[test]
    fn long_summaries_fit_the_viewport_and_wrap_whole_graphemes() {
        let mut view = View {
            reasoning: Reasoning {
                summary: true,
                text: "One\nTwo\nThree\nFour\nFive".into(),
                ..Reasoning::default()
            },
            expanded: true,
            ..View::default()
        };
        let page = view.lines(47, 4);
        assert_eq!(page.len(), 4);
        assert!(page[0].contains("Ctrl+O collapse"));
        assert!(page[3].contains("1/3"));
        assert!(!page.join("").contains("Three"));
        view.page = 2;
        assert!(view.lines(47, 4)[1].contains("Five"));
        for width in [12, 23, 45, 80] {
            let lines = view.lines(width, 12);
            assert!(lines
                .iter()
                .all(|line| console::measure_text_width(line) <= width));
            assert_eq!(view.page, 0);
        }
        assert_eq!(wrap("ab界👩‍💻e\u{301}", 4), ["ab界", "👩‍💻e\u{301}"]);
    }
}
