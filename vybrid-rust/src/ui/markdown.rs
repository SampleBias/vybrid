//! Presentation only. The conversation, tool payloads and reports retain the exact response.
use super::TerminalWriter;
use console::Style;
use regex::Regex;
use std::sync::LazyLock;

#[derive(Default)]
pub(super) struct Markdown {
    breaks: TerminalWriter,
    pending: String,
    in_line: bool,
    after_word: bool,
    fence: Option<(char, usize)>,
}

impl Markdown {
    pub fn push(&mut self, text: &str) -> String {
        let mut out = String::new();
        let normalized = self.breaks.push(text);
        for part in normalized.split_inclusive("\r\n") {
            if let Some(end) = part.strip_suffix("\r\n") {
                self.pending.push_str(end);
                self.end_line(&mut out, true);
                continue;
            }
            // Stream ordinary prose immediately. Hold ambiguous prefixes and
            // paired delimiters until the end of their line, even across chunks.
            if !self.pending.is_empty()
                || self.fence.is_some()
                || (!self.in_line && part.starts_with(['#', '-', '+', '>', ' ', '\t']))
            {
                self.pending.push_str(part);
            } else {
                let mut split = part.len();
                for (at, c) in part.char_indices() {
                    if matches!(c, '*' | '`' | '[' | '~' | '\\')
                        || (matches!(c, '_' | '\'') && !self.after_word)
                    {
                        split = at;
                        break;
                    }
                    self.after_word = c.is_alphanumeric() || c == '_';
                }
                out.push_str(&part[..split]);
                self.in_line |= split > 0;
                self.pending.push_str(&part[split..]);
            }
        }
        out
    }

    pub fn finish(&mut self) -> String {
        let mut out = String::new();
        let newline = !self.breaks.finish().is_empty();
        self.end_line(&mut out, newline);
        out
    }

    fn end_line(&mut self, out: &mut String, newline: bool) {
        let line = self.pending.as_str();
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        let marker = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'));
        let run = marker.map_or(0, |m| trimmed.chars().take_while(|&c| c == m).count());
        let mut omit = false;
        if self.in_line {
            inline(line, out);
        } else if let Some((ch, count)) = self.fence {
            if marker == Some(ch) && run >= count && trimmed[run..].trim().is_empty() {
                self.fence = None;
                omit = true;
            } else {
                out.push_str(line);
            }
        } else if indent >= 4 || trimmed.starts_with('\t') {
            out.push_str(line);
        } else if let Some(mark) = marker.filter(|_| run >= 3 && !trimmed[run..].contains('`')) {
            self.fence = Some((mark, run));
            omit = true;
        } else {
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            out.push_str(&line[..indent]);
            if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with([' ', '\t']) {
                let mut title = String::new();
                let body = trimmed[hashes..].trim();
                let without_hashes = body.trim_end_matches('#');
                inline(
                    if without_hashes.ends_with([' ', '\t']) {
                        without_hashes.trim_end()
                    } else {
                        body
                    },
                    &mut title,
                );
                out.push_str(&Style::new().magenta().bold().apply_to(title).to_string());
            } else if let Some(rest) = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
                .or_else(|| trimmed.strip_prefix("+ "))
            {
                out.push_str("• ");
                inline(rest, out);
            } else if let Some(rest) = trimmed.strip_prefix("> ") {
                out.push_str("│ ");
                inline(rest, out);
            } else {
                inline(trimmed, out);
            }
        }
        if newline && !omit {
            out.push_str("\r\n");
        }
        self.pending.clear();
        self.in_line = false;
        self.after_word = false;
    }
}

fn inline(line: &str, out: &mut String) {
    // Match complete pairs only. Escapes and code spans consume their
    // contents first so punctuation inside a command stays literal.
    static SPAN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"\\(?P<escaped>[*_`#~\[\]\\])",
            r"|``(?P<double>.+?)``|`(?P<code>[^`]+)`|''(?P<quoted>\S(?:.*?\S)??)''",
            r"|\[(?P<label>[^\]]+)\]\((?P<url>[^)\s]+)\)",
            r"|\*\*(?P<bold>\S(?:.*?\S)??)\*\*|\b__(?P<strong>\S(?:.*?\S)??)__\b",
            r"|\*(?P<italic>[^*\s](?:[^*]*?[^*\s])?)\*|\b_(?P<em>[^_\s](?:[^_]*?[^_\s])?)_\b",
        ))
        .unwrap()
    });
    let mut last = 0;
    for cap in SPAN.captures_iter(line) {
        let span = cap.get(0).unwrap();
        out.push_str(&line[last..span.start()]);
        if let Some(literal) = cap.name("escaped") {
            out.push_str(literal.as_str());
        } else if let Some(code) = cap
            .name("code")
            .or_else(|| cap.name("double"))
            .or_else(|| cap.name("quoted"))
        {
            out.push_str(&Style::new().cyan().apply_to(code.as_str()).to_string());
        } else if let Some(label) = cap.name("label") {
            out.push_str(
                &Style::new()
                    .underlined()
                    .apply_to(label.as_str())
                    .to_string(),
            );
            if label.as_str() != &cap["url"] {
                out.push_str(&format!(" ({})", &cap["url"]));
            }
        } else if let Some(bold) = cap.name("bold").or_else(|| cap.name("strong")) {
            let text = bold.as_str();
            let text = text
                .strip_prefix('`')
                .and_then(|t| t.strip_suffix('`'))
                .unwrap_or(text);
            out.push_str(&Style::new().bold().apply_to(text).to_string());
        } else if let Some(em) = cap.name("italic").or_else(|| cap.name("em")) {
            out.push_str(&Style::new().italic().apply_to(em.as_str()).to_string());
        }
        last = span.end();
    }
    out.push_str(&line[last..]);
}

pub fn render(text: &str) -> String {
    let mut markdown = Markdown::default();
    let mut out = markdown.push(text);
    out.push_str(&markdown.finish());
    out.replace("\r\n", "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(input: &str, expected: &str) {
        let plain = |s: &str| console::strip_ansi_codes(s).replace("\r\n", "\n");
        assert_eq!(plain(&render(input)), expected);
        let mut writer = Markdown::default();
        let mut output = String::new();
        for c in input.chars() {
            output.push_str(&writer.push(&c.to_string()));
        }
        output.push_str(&writer.finish());
        assert_eq!(plain(&output), expected);
    }

    #[test]
    fn handles_markers_split_across_stream_chunks() {
        check("## **Build** results ##\r\n- **A** and **B** are ready.\n* Run `cargo test` or ''cargo check''.",
              "Build results\n• A and B are ready.\n• Run cargo test or cargo check.");
        check(
            "### **`src/main.rs`**\n> Read [the file](src/main.rs) for _details_.",
            "src/main.rs\n│ Read the file (src/main.rs) for details.",
        );
    }

    #[test]
    fn preserves_commands_quotes_and_literal_code() {
        check(
            "Keep `**bold**`, snake_case_name, #12, don't, and 'a'.",
            "Keep **bold**, snake_case_name, #12, don't, and 'a'.",
        );
        check(
            "```rust\n#[test]\nfn a_b() { assert_eq!(s, \"**literal**\"); }\n```\n**Done**",
            "#[test]\nfn a_b() { assert_eq!(s, \"**literal**\"); }\nDone",
        );
        check("~~~sh\n## comment\necho ''\n~~~\n", "## comment\necho ''\n");
        check(
            "    ## literal **text**\n2 * 3 * 4\n##123\n**unfinished",
            "    ## literal **text**\n2 * 3 * 4\n##123\n**unfinished",
        );
    }

    #[test]
    fn unformatted_prose_is_still_streamed_immediately() {
        let mut format = Markdown::default();
        assert_eq!(format.push("This isn't delayed"), "This isn't delayed");
        assert_eq!(
            format.push(" in a plain sentence."),
            " in a plain sentence."
        );
        assert_eq!(format.finish(), "");
    }
}
