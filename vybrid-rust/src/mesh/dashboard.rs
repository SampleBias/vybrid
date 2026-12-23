use super::control::{Status, View};
use super::{clean, Board, COUNT};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute, queue,
    style::{Color, Print, ResetColor, SetForegroundColor},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::io::{self, IsTerminal, Write};
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const MINT: Color = Color::Rgb {
    r: 94,
    g: 225,
    b: 185,
};
const ACCENT: Color = Color::Rgb {
    r: 208,
    g: 153,
    b: 255,
};
const MUTED: Color = Color::Rgb {
    r: 151,
    g: 164,
    b: 192,
};
const WARN: Color = Color::Rgb {
    r: 251,
    g: 184,
    b: 99,
};
const TEXT: Color = Color::Rgb {
    r: 226,
    g: 231,
    b: 245,
};

fn fit(text: &str, width: usize) -> String {
    let text = clean(text, 2048);
    let mut value = String::new();
    let mut used = 0;
    for cluster in text.graphemes(true) {
        let size = cluster.width();
        if used + size > width {
            break;
        }
        used += size;
        value.push_str(cluster);
    }
    value.push_str(&" ".repeat(width - used));
    value
}

fn elapsed(seconds: u64) -> String {
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

fn warming(v: &View) -> bool {
    v.busy && v.workers.iter().all(|worker| worker.assignment.is_none())
}

fn warmup_detail(v: &View) -> String {
    if v.workers
        .iter()
        .any(|worker| worker.status == Status::Disconnected)
    {
        return "A link failed · /mesh retry".into();
    }
    let seconds = v.progress.elapsed().as_secs();
    let detail = if v.phase == "Waiting for five workers" {
        "Linking the five nodes"
    } else if v.phase == "Checking baseline" {
        "Checking the workspace before the first wave"
    } else if v.phase == "Primary planning" {
        "Primary is composing the first wave"
    } else if v.phase.starts_with("Correcting invalid plan") {
        v.phase.as_str()
    } else {
        "Mesh is warming up"
    };
    format!("{detail} · {seconds}s")
}

fn mesh_frame(frame: usize) -> [&'static str; 4] {
    const FRAMES: [[&str; 4]; 6] = [
        [
            "         o         ",
            "                   ",
            "    o         o    ",
            "       o   o       ",
        ],
        [
            "         o         ",
            "       /           ",
            "    o         o    ",
            "       o   o       ",
        ],
        [
            "         o         ",
            "       /   \\       ",
            "    o         o    ",
            "       o   o       ",
        ],
        [
            "         o         ",
            "       /   \\       ",
            "    o─────────o    ",
            "       o   o       ",
        ],
        [
            "         o         ",
            "       /   \\       ",
            "    o─────────o    ",
            "       o───o       ",
        ],
        [
            "         o         ",
            "       /   \\       ",
            "    o────┼────o    ",
            "       o───o       ",
        ],
    ];
    FRAMES[frame % FRAMES.len()]
}

/// Spare rows under the status block while Primary is still composing work.
///
/// Six or more rows include the mesh. Two to five rows are the captions only.
fn warmup_lines(v: &View, width: usize, rows: usize, frame: u64) -> Vec<(Color, String)> {
    if !warming(v) || rows < 2 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    if rows >= 6 {
        for row in mesh_frame(frame as usize) {
            lines.push((ACCENT, fit(&format!(" {row}"), width)));
        }
    }
    let captions = rows - lines.len();
    if captions >= 1 {
        lines.push((MINT, fit(" ASSEMBLING MESH", width)));
    }
    if captions >= 2 {
        lines.push((MUTED, fit(&format!(" {}", warmup_detail(v)), width)));
    }
    lines.truncate(rows);
    lines
}

fn header(online: usize, seconds: u64, width: usize, available: usize) -> Vec<(Color, String)> {
    #[rustfmt::skip]
    const VYBRID: &[&str] = &[
        "━┓ ┏━       ━┓       •  ━┓",
        " ┃ ┃  ━┓ ┏━  ┣━┓ ┏━┓ ┃ ┏━┫",
        " ┃ ┃   ┃ ┃   ┃ ┃ ┃   ┃ ┃ ┃",
        " ┗━┛   ┗━┫   ┗━┛ ┛   ┃ ┗━┛",
        "        ━┛",
    ];
    const PLAIN: &[&str] = &["       ", " VYBRID", "       "];
    const MESH: [&str; 3] = ["┳┳┓   ┓", "┃┃┃┏┓┏┣┓", "┛ ┗┗ ┛┛┗"];
    let status = format!(
        "Primary    {online}/5 online    UT on    {}",
        elapsed(seconds)
    );
    for brand in [VYBRID, PLAIN] {
        if available < brand.len()
            || brand[1].width() + MESH[1].width() + 6 + status.width() > width
        {
            continue;
        }
        let mut lines = vec![
            (ACCENT, format!("{}   {}", brand[0], MESH[0])),
            (ACCENT, format!("{}   {}   {status}", brand[1], MESH[1])),
            (ACCENT, format!("{}   {}", brand[2], MESH[2])),
        ];
        for tail in brand.iter().skip(3) {
            lines.push((ACCENT, (*tail).to_owned()));
        }
        return lines;
    }
    vec![(ACCENT, format!(" VYBRID   MESH   {status}"))]
}

fn body_rows(v: &View, selected: usize, inspect: bool, width: usize) -> Vec<(Color, String)> {
    let width = width.min(140);
    let short = width < 76;
    let mut lines = Vec::new();
    lines.push((
        MINT,
        format!(" {}   •   Rust Analyzer {}", v.state(), v.lsp),
    ));
    lines.push((
        TEXT,
        format!(
            " {}  /  {}   •   limit {} in flight   •   {} tokens",
            v.selection.provider, v.selection.model, v.selection.capacity, v.ledger.total_tokens
        ),
    ));
    lines.push((MUTED, format!(" {}", v.cwd.display())));
    lines.push((
        TEXT,
        format!(
            " Goal   {}",
            if v.goal.is_empty() {
                "Waiting for a task"
            } else {
                &v.goal
            }
        ),
    ));
    lines.push((MUTED, "─".repeat(width)));
    if !short {
        lines.push((
            MUTED,
            format!(
                "    ID   {}  {}  {}   Tokens",
                fit("Assignment", 21),
                fit("State", 12),
                fit("Latest activity", width.saturating_sub(56))
            ),
        ));
    }
    for w in &v.workers {
        let color = match w.status {
            Status::Blocked | Status::Disconnected => WARN,
            _ if w.slot == selected => ACCENT,
            Status::Ready => MINT,
            Status::Idle | Status::Stopped => MUTED,
            _ => TEXT,
        };
        let state = format!("{:?}", w.status);
        let title = w
            .assignment
            .as_ref()
            .map(|a| a.title.as_str())
            .unwrap_or("Subagent");
        let mark = if selected == w.slot { "▸" } else { " " };
        let row = if short {
            format!(" {mark} {:02}  {}  {}", w.slot, fit(&state, 12), w.activity)
        } else {
            format!(
                " {mark}  {:02}   {}  {}  {}  {:>7}",
                w.slot,
                fit(title, 21),
                fit(&state, 12),
                fit(&w.activity, width.saturating_sub(56)),
                w.ledger.total_tokens
            )
        };
        lines.push((color, row));
    }
    lines.push((MUTED, "─".repeat(width)));
    lines.push((TEXT, format!(" Gates   {}", v.gates)));
    lines.push((
        TEXT,
        format!(
            " Review  {}   •   Repairs {}/{}",
            v.review, v.repairs, v.repair_limit
        ),
    ));
    if !v.alert.is_empty() {
        lines.push((WARN, v.alert.clone()));
    }
    if inspect {
        let w = &v.workers[selected - 1];
        lines.push((
            ACCENT,
            format!(
                " Agent {:02}   •   Generation {}   •   Updated {} ago   •   {} calls, {} failed",
                w.slot,
                w.generation,
                elapsed(w.updated.elapsed().as_secs()),
                w.ledger.tool_calls,
                w.ledger.tool_failures
            ),
        ));
        if let Some(a) = &w.assignment {
            lines.push((TEXT, format!(" {}  {}", a.title, a.instructions)));
            lines.push((
                MUTED,
                format!(
                    " Owns  {}   •   Needs {:?}",
                    if a.files.is_empty() {
                        "Read only".into()
                    } else {
                        a.files.join(", ")
                    },
                    a.depends_on
                ),
            ));
            lines.push((MUTED, format!(" Evidence   {}", a.evidence)));
        }
        lines.push((TEXT, format!(" Changed   {}", w.files.join(", "))));
        lines.push((MINT, format!(" Handoff   {}", w.handoff)));
        for msg in w.history.iter().rev() {
            lines.push((MUTED, format!("   ·  {msg}")));
        }
    } else {
        if !v.result.is_empty() {
            for line in v.result.lines().take(6) {
                lines.push((TEXT, format!(" {line}")));
            }
        }
        lines.push((
            MUTED,
            format!(
                " {}   •   reasoning {}   •   context {}   •   output {}",
                v.selection.endpoint,
                v.selection.reasoning.as_deref().unwrap_or("default"),
                v.selection.context,
                v.selection.completion
            ),
        ));
        if let Some(path) = &v.evidence {
            lines.push((MUTED, format!(" Report  {}", path.display())));
        }
        if v.ledger.usage_missing_requests > 0 {
            lines.push((
                WARN,
                format!(
                    " Requests missing usage: {} • tokens are a lower bound",
                    v.ledger.usage_missing_requests
                ),
            ));
        }
    }
    lines
}

pub(super) fn summary(v: &View) -> String {
    let mut lines = vec![
        format!(
            "Primary • {} • {}/5 online • UT on • Rust Analyzer {}",
            v.state(),
            v.online(),
            v.lsp
        ),
        format!(
            "{} / {}  •  {} tokens  •  {} requests  •  {} missing usage",
            v.selection.provider,
            v.selection.model,
            v.ledger.total_tokens,
            v.ledger.requests,
            v.ledger.usage_missing_requests
        ),
    ];
    for w in &v.workers {
        let title = w
            .assignment
            .as_ref()
            .map(|a| clean(&a.title, 120))
            .unwrap_or_default();
        lines.push(format!(
            "  {:02}  {:?}  {}  {}  {}",
            w.slot,
            w.status,
            title,
            w.files.join(", "),
            w.activity
        ));
    }
    if !v.alert.is_empty() {
        lines.push(v.alert.clone());
    }
    if !v.result.is_empty() {
        lines.push(v.result.clone());
    }
    if let Some(path) = &v.evidence {
        lines.push(format!("Mesh report  {}", path.display()));
    }
    lines.join("\n")
}

enum Mode {
    Browse,
    Guide(String),
    Reassign,
    Confirm(String, String),
}

pub(super) struct Dashboard {
    selected: usize,
    inspect: bool,
    mode: Mode,
    notice: String,
    warming: bool,
}

impl Drop for Dashboard {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            ResetColor,
            Show,
            LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}

impl Dashboard {
    pub fn open() -> io::Result<Option<Self>> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Ok(None);
        }
        terminal::enable_raw_mode()?;
        let screen = Self {
            selected: 1,
            inspect: false,
            mode: Mode::Browse,
            notice: String::new(),
            warming: false,
        };
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            Hide,
            Clear(ClearType::All)
        )?;
        Ok(Some(screen))
    }

    pub fn notify(&mut self, msg: &str) {
        self.notice = clean(msg, 200);
    }

    fn draw(&self, v: &View) -> io::Result<()> {
        let (width, height) = terminal::size()?;
        let width = usize::from(width.saturating_sub(1));
        let height = usize::from(height);
        let content_height = height.saturating_sub(3);
        let hint = match &self.mode {
            Mode::Browse if width < 76 => " ↑↓  Enter  g guide  p pause  r retry  q back".into(),
            Mode::Browse => {
                " ↑↓ select   Enter inspect   g guide   p pause/resume   r retry   q return".into()
            }
            Mode::Guide(s) => format!(" Guide {:02} › {s}▏", self.selected),
            Mode::Reassign => " Transfer to ready agent 1–5   Esc back".into(),
            Mode::Confirm(_, label) => format!(" {label}   y confirm / n back"),
        };
        let mut lines = if height < 15 {
            std::iter::once((MINT, format!(" {}/5  {}  UT on", v.online(), v.state())))
                .chain(v.workers.iter().map(|w| {
                    (
                        if w.slot == self.selected {
                            ACCENT
                        } else {
                            TEXT
                        },
                        format!(
                            " {} {:02} {:?}  {}",
                            if w.slot == self.selected { "▸" } else { " " },
                            w.slot,
                            w.status,
                            w.activity
                        ),
                    )
                }))
                .collect()
        } else {
            let mut body = body_rows(v, self.selected, self.inspect, width);
            // Use only spare rows for art so inspection and status stay visible.
            let available = content_height.saturating_sub(body.len());
            body.splice(
                ..0,
                header(v.online(), v.started.elapsed().as_secs(), width, available),
            );
            let spare = content_height.saturating_sub(body.len());
            let frame = (v.progress.elapsed().as_millis() / 200) as u64;
            body.extend(warmup_lines(v, width, spare, frame));
            body
        };
        lines.resize(content_height, (TEXT, String::new()));
        lines.push((WARN, format!(" {}", self.notice)));
        lines.push((
            MUTED,
            " a reassign   l retry LSP   c cancel task   s stop mesh".into(),
        ));
        lines.push((MINT, hint));
        let mut out = io::stdout().lock();
        for (i, (color, line)) in lines.into_iter().take(height).enumerate() {
            queue!(
                out,
                MoveTo(0, i as u16),
                SetForegroundColor(color),
                Print(fit(&line, width))
            )?;
        }
        queue!(out, ResetColor)?;
        out.flush()
    }

    pub fn command(&mut self, board: &Board) -> io::Result<Option<String>> {
        let mut updates = board.events();
        let mut last = Instant::now();
        let mut redraw = true;
        loop {
            let refresh = if self.warming {
                Duration::from_millis(200)
            } else {
                Duration::from_secs(1)
            };
            if redraw || last.elapsed() >= refresh || updates.has_changed().unwrap_or(false) {
                let view = updates.borrow_and_update().clone();
                self.warming = warming(&view);
                self.draw(&view)?;
                last = Instant::now();
                redraw = false;
            }
            if !event::poll(Duration::from_millis(125))? {
                continue;
            }
            redraw = true;
            let key = match event::read()? {
                Event::Key(key) => key,
                Event::Paste(value) => {
                    if let Mode::Guide(text) = &mut self.mode {
                        text.push_str(&clean(&value, 2048));
                        text.truncate(text.floor_char_boundary(2048));
                    }
                    continue;
                }
                _ => continue,
            };
            if key.kind == KeyEventKind::Release {
                continue;
            }
            self.notice.clear();
            let code = if key.code == KeyCode::Char('c')
                && key.modifiers.contains(KeyModifiers::CONTROL)
            {
                KeyCode::Esc
            } else {
                key.code
            };
            match &mut self.mode {
                Mode::Guide(text) => match code {
                    KeyCode::Enter if !text.trim().is_empty() => {
                        let command = format!("guide {} {text}", self.selected);
                        self.mode = Mode::Browse;
                        return Ok(Some(command));
                    }
                    KeyCode::Backspace => {
                        text.pop();
                    }
                    KeyCode::Char(ch) if !ch.is_control() && text.len() < 2048 => text.push(ch),
                    KeyCode::Esc => self.mode = Mode::Browse,
                    _ => {}
                },
                Mode::Confirm(command, _) => {
                    let answer = matches!(code, KeyCode::Char('y' | 'Y')).then(|| command.clone());
                    self.mode = Mode::Browse;
                    if answer.is_some() {
                        return Ok(answer);
                    }
                }
                Mode::Reassign => match code {
                    KeyCode::Char(to @ '1'..='5') => {
                        self.mode = Mode::Confirm(
                            format!("reassign {} {to}", self.selected),
                            format!("Reassign {:02} to {to}?", self.selected),
                        );
                    }
                    KeyCode::Esc => self.mode = Mode::Browse,
                    _ => {}
                },
                Mode::Browse => match code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(None),
                    KeyCode::Down | KeyCode::Char('j') => self.selected = self.selected % COUNT + 1,
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.selected = (self.selected + COUNT - 2) % COUNT + 1
                    }
                    KeyCode::Enter => self.inspect = !self.inspect,
                    KeyCode::Char('g') => self.mode = Mode::Guide(String::new()),
                    KeyCode::Char('a') => self.mode = Mode::Reassign,
                    KeyCode::Char('c') => {
                        self.mode =
                            Mode::Confirm("cancel".into(), "Cancel task and preserve edits?".into())
                    }
                    KeyCode::Char('s') => {
                        self.mode = Mode::Confirm("stop".into(), "Close all five workers?".into())
                    }
                    KeyCode::Char('p') => {
                        return Ok(Some(
                            if board.view().paused {
                                "resume"
                            } else {
                                "pause"
                            }
                            .into(),
                        ))
                    }
                    KeyCode::Char('r') => return Ok(Some(format!("retry {}", self.selected))),
                    KeyCode::Char('l') => return Ok(Some("lsp".into())),
                    _ => {}
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wordmark_keeps_status_visible_and_falls_back_in_tight_spaces() {
        let wide = header(5, 72, 79, 5);
        assert_eq!(wide.len(), 5);
        assert_eq!(wide[3].1, " ┗━┛   ┗━┫   ┗━┛ ┛   ┃ ┗━┛");
        assert_eq!(wide[4].1, "        ━┛");
        for (width, available, rows, offset) in [
            (79, 5, 5, 29),
            (65, 4, 3, 10),
            (60, 4, 3, 10),
            (79, 3, 3, 10),
        ] {
            let art = header(5, 72, width, available);
            assert_eq!(art.len(), rows);
            for ((color, line), glyphs) in art.iter().zip(["┳┳┓   ┓", "┃┃┃┏┓┏┣┓", "┛ ┗┗ ┛┛┗"])
            {
                assert_eq!(*color, ACCENT);
                assert_eq!(line.split_once(glyphs).unwrap().0.width(), offset);
                assert!(line.width() <= width);
            }
            assert!(art[1]
                .1
                .ends_with("Primary    5/5 online    UT on    01:12"));
        }
        for compact in [header(5, 72, 56, 3), header(5, 72, 79, 2)] {
            assert_eq!(compact.len(), 1);
            assert_eq!(
                compact[0].1,
                " VYBRID   MESH   Primary    5/5 online    UT on    01:12"
            );
        }
    }

    fn planning_view() -> View {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::Config::load_in(dir.path().into(), false).unwrap();
        config.llm_provider = crate::LlmProvider::Groq;
        config.groq_api_key = Some("test-credential".into());
        config.override_active_model("openai/gpt-oss-120b".into());
        let pin = super::super::Selection::from_config(&config).unwrap();
        let board = Board::new(pin, dir.path().into());
        board.update(|view| {
            view.busy = true;
            view.phase = "Primary planning".into();
            view.goal = "optimize the game".into();
            for worker in &mut view.workers {
                worker.set(Status::Idle, "Awaiting assignment");
            }
        });
        board.view()
    }

    #[test]
    fn warmup_fills_spare_rows_until_a_worker_is_assigned() {
        let view = planning_view();
        let lines = warmup_lines(&view, 80, 12, 5);
        assert!(lines.len() >= 6, "{}", lines.len());
        assert!(lines.len() <= 12);
        assert!(lines
            .iter()
            .any(|(_, line)| line.contains("ASSEMBLING MESH")));
        assert!(lines
            .iter()
            .any(|(_, line)| { line.contains("Primary is composing the first wave") }));
        assert!(lines.iter().all(|(_, line)| line.width() <= 80));
        for row in mesh_frame(5) {
            assert!(row.width() <= 40, "{row}");
        }

        let mut assigned = view.clone();
        assigned.workers[0].assignment = Some(super::super::Assignment {
            id: 1,
            title: "First wave".into(),
            instructions: "Build the path".into(),
            files: vec!["src/lib.rs".into()],
            depends_on: vec![],
            evidence: "compiles".into(),
            done_when: "the file builds".into(),
        });
        assert!(warmup_lines(&assigned, 80, 12, 5).is_empty());
    }

    #[test]
    fn short_warmup_is_captions_only() {
        let view = planning_view();
        let lines = warmup_lines(&view, 80, 4, 0);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].1.contains("ASSEMBLING MESH"));
        assert!(lines[1].1.contains("Primary is composing the first wave"));
        assert!(lines.iter().all(|(_, line)| !line.contains("o────")));
        assert!(warmup_lines(&view, 80, 1, 0).is_empty());
    }

    #[test]
    fn clipping_preserves_graphemes_and_strips_controls() {
        assert_eq!(fit("a界b", 3), "a界");
        assert_eq!(fit("a界b", 2), "a ");
        assert_eq!(fit("\x1b\nb", 3), "  b");
        assert_eq!(fit("abc", 0), "");
    }
}
