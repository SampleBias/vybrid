use anyhow::Result;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const DEFAULT_READ_FILE_BYTES: usize = 12 * 1024;
const MIN_READ_FILE_BYTES: usize = 256;
const MAX_READ_FILE_BYTES: usize = 256 * 1024;
const MAX_CACHE_FILE_BYTES: u64 = 1024 * 1024;
const MAX_CACHE_BYTES: usize = 32 * 1024 * 1024;
const OUTLINE_MAX_BYTES: usize = 4 * 1024;
const OUTLINE_ITEM_LIMIT: usize = 64;
const OUTLINE_SCAN_BYTES: u64 = 8 * 1024 * 1024;
const SIGNATURE_CHARS: usize = 120;

#[derive(Debug, Clone, Default)]
pub struct FileReadCache {
    entries: Arc<Mutex<CacheState>>,
}

#[derive(Debug, Default)]
struct CacheState {
    files: HashMap<PathBuf, CachedFile>,
    bytes: usize,
    clock: u64,
}

#[derive(Debug)]
struct FileContents {
    text: String,
    starts: Vec<usize>,
}

impl FileContents {
    fn new(text: String) -> Self {
        let mut starts = Vec::new();
        if !text.is_empty() {
            starts.push(0);
        }
        starts.extend(
            text.bytes()
                .enumerate()
                .filter_map(|(i, b)| (b == b'\n' && i + 1 < text.len()).then_some(i + 1)),
        );
        Self { text, starts }
    }
    fn bytes(&self) -> usize {
        self.text.capacity() + self.starts.capacity() * std::mem::size_of::<usize>()
    }
}

#[derive(Debug, Clone)]
struct CachedFile {
    modified: Option<SystemTime>,
    len: u64,
    content: Arc<FileContents>,
    used: u64,
}

impl FileReadCache {
    fn read_or_load(
        &self,
        path: &Path,
        modified: Option<SystemTime>,
        len: u64,
    ) -> Result<Option<(Arc<FileContents>, String)>> {
        {
            let mut cache = self
                .entries
                .lock()
                .map_err(|_| anyhow::anyhow!("file read cache lock poisoned"))?;
            cache.clock += 1;
            let used = cache.clock;
            if let Some(cached) = cache.files.get_mut(path) {
                if modified.is_some() && cached.modified == modified && cached.len == len {
                    cached.used = used;
                    return Ok(Some((cached.content.clone(), "hit".to_string())));
                }
            }
        }
        let Some(text) = read_cacheable_text(path)? else {
            return Ok(None);
        };
        let content = Arc::new(FileContents::new(text));
        let mut cache = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("file read cache lock poisoned"))?;
        if let Some(old) = cache.files.remove(path) {
            cache.bytes -= old.content.bytes();
        }
        if content.bytes() <= MAX_CACHE_BYTES {
            while cache.bytes + content.bytes() > MAX_CACHE_BYTES {
                let Some(oldest) = cache
                    .files
                    .iter()
                    .min_by_key(|(_, file)| file.used)
                    .map(|(path, _)| path.clone())
                else {
                    break;
                };
                if let Some(old) = cache.files.remove(&oldest) {
                    cache.bytes -= old.content.bytes();
                }
            }
            cache.clock += 1;
            let used = cache.clock;
            cache.bytes += content.bytes();
            cache.files.insert(
                path.to_path_buf(),
                CachedFile {
                    modified,
                    len,
                    content: content.clone(),
                    used,
                },
            );
        }
        Ok(Some((content, "miss".to_string())))
    }
}

/// Stat is only a hint: a file can grow between checking metadata and reading it.
fn read_cacheable_text(path: &Path) -> Result<Option<String>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_CACHE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CACHE_FILE_BYTES {
        return Ok(None);
    }
    Ok(Some(String::from_utf8(bytes)?))
}

/// Normalize a file path (expand ~ and make absolute if needed)
pub fn normalize_path(path: &str) -> String {
    crate::project_context::resolve_path(path)
        .to_string_lossy()
        .to_string()
}

fn page_limit(max_bytes: Option<usize>) -> usize {
    max_bytes
        .unwrap_or(DEFAULT_READ_FILE_BYTES)
        .clamp(MIN_READ_FILE_BYTES, MAX_READ_FILE_BYTES)
}

struct RustItem {
    line: usize,
    name: String,
    signature: String,
}

fn is_rust_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
}

fn word_rest<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(word)?;
    (!rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')).then_some(rest)
}

fn ident_at(text: &str) -> Option<&str> {
    let text = text.trim_start();
    let end = text
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(text.len());
    let ident = &text[..end];
    (ident.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')).then_some(ident)
}

fn strip_visibility(text: &str) -> &str {
    let text = text.trim_start();
    let Some(rest) = word_rest(text, "pub") else {
        return text;
    };
    let rest = rest.trim_start();
    rest.strip_prefix('(')
        .and_then(|inside| inside.find(')').map(|end| inside[end + 1..].trim_start()))
        .unwrap_or(rest)
}

fn skip_generics(text: &str) -> &str {
    let text = text.trim_start();
    if !text.starts_with('<') {
        return text;
    }
    let mut depth = 0i32;
    for (index, byte) in text.bytes().enumerate() {
        match byte {
            b'<' => depth += 1,
            b'>' => {
                depth -= 1;
                if depth == 0 {
                    return text[index + 1..].trim_start();
                }
            }
            _ => {}
        }
    }
    text
}

fn extern_rest(text: &str) -> Option<&str> {
    let rest = word_rest(text.trim_start(), "extern")?;
    let rest = rest.trim_start();
    let Some(after_quote) = rest.strip_prefix('"') else {
        return Some(rest);
    };
    let end = after_quote.find('"')?;
    Some(&after_quote[end + 1..])
}

/// True when qualifiers in front of `text` still reach a `fn` item.
fn leads_to_fn(text: &str) -> bool {
    let mut rest = text.trim_start();
    loop {
        if word_rest(rest, "fn").is_some() {
            return true;
        }
        let Some(next) = word_rest(rest, "unsafe")
            .or_else(|| word_rest(rest, "async"))
            .or_else(|| word_rest(rest, "const"))
            .or_else(|| extern_rest(rest))
        else {
            return false;
        };
        rest = next.trim_start();
    }
}

/// Last path segment of a type, after references and a leading `::`.
fn path_tail(text: &str) -> Option<&str> {
    let mut rest = text.trim_start();
    while let Some(after) = rest.strip_prefix('&') {
        rest = after.trim_start();
        if let Some(after_life) = rest.strip_prefix('\'') {
            let life = ident_at(after_life).unwrap_or("");
            rest = &after_life[life.len()..];
        }
        if let Some(after_mut) = word_rest(rest.trim_start(), "mut") {
            rest = after_mut;
        }
        rest = rest.trim_start();
    }
    while let Some(after) = rest.trim_start().strip_prefix("::") {
        rest = after.trim_start();
    }
    rest = skip_generics(rest.trim_start());
    let mut name = None;
    loop {
        rest = rest.trim_start();
        let Some(segment) = ident_at(rest) else {
            break;
        };
        name = Some(segment);
        rest = &rest.trim_start()[segment.len()..];
        let after_generics = skip_generics(rest.trim_start());
        if let Some(after) = after_generics.trim_start().strip_prefix("::") {
            rest = after;
            continue;
        }
        break;
    }
    name
}

fn impl_name(text: &str) -> Option<&str> {
    let text = text.trim_start();
    let mut depth = 0i32;
    let bytes = text.as_bytes();
    let mut index = 0;
    while index + 5 <= bytes.len() {
        if text.is_char_boundary(index) {
            match bytes[index] {
                b'<' => depth += 1,
                b'>' if depth > 0 => depth -= 1,
                b' ' if depth == 0 && text[index..].starts_with(" for ") => {
                    return path_tail(&text[index + 5..]);
                }
                _ => {}
            }
        }
        index += 1;
    }
    path_tail(skip_generics(text))
}

/// Top-level item name. Indented lines and same-line attributes are skipped.
///
/// Qualifiers that still reach `fn` are not the name: `const unsafe fn run`
/// is `run`. A `static` or `const` item skips a following `mut`. An impl uses
/// the type after `for`, otherwise the last path segment.
fn item_name(line: &str) -> Option<&str> {
    if line.starts_with([' ', '\t']) {
        return None;
    }
    let mut rest = strip_visibility(line);
    loop {
        rest = rest.trim_start();
        if let Some(next) = word_rest(rest, "unsafe").or_else(|| word_rest(rest, "async")) {
            rest = next;
            continue;
        }
        if leads_to_fn(rest) {
            if let Some(next) = word_rest(rest, "const").or_else(|| extern_rest(rest)) {
                rest = next;
                continue;
            }
        }
        break;
    }
    let rest = rest.trim_start();
    for keyword in [
        "fn", "struct", "enum", "trait", "impl", "mod", "const", "type", "static",
    ] {
        let Some(after) = word_rest(rest, keyword) else {
            continue;
        };
        return if keyword == "impl" {
            impl_name(after)
        } else if keyword == "const" || keyword == "static" {
            let after = word_rest(after.trim_start(), "mut").unwrap_or(after);
            ident_at(after)
        } else {
            ident_at(after)
        };
    }
    None
}

fn clip_signature(line: &str) -> String {
    line.trim().chars().take(SIGNATURE_CHARS).collect()
}

fn rust_items(text: &str) -> Vec<RustItem> {
    text.lines()
        .enumerate()
        .filter_map(|(index, line)| {
            let name = item_name(line)?;
            Some(RustItem {
                line: index + 1,
                name: name.to_string(),
                signature: clip_signature(line),
            })
        })
        .collect()
}

fn named_items(path: &str, text: &str, symbol: &str) -> Vec<RustItem> {
    if !is_rust_path(path) {
        return Vec::new();
    }
    rust_items(text)
        .into_iter()
        .filter(|item| item.name == symbol)
        .collect()
}

/// What an unscoped read of text already in memory should return.
pub(crate) enum UnscopedRead {
    /// The text fits in the page. The caller renders that page.
    Page,
    /// One exact item. Read from this 1-based line and prefix `note`.
    Symbol { line: usize, note: String },
    /// An outline, a symbol miss, or several matches.
    Text(String),
}

/// Classify an unscoped read. A range is the caller's responsibility.
///
/// `symbol` matches a top-level Rust item exactly. A file larger than
/// `page_limit` with no symbol returns an outline. `limited` means `text` is
/// only a prefix of a longer file.
pub(crate) fn classify_unscoped(
    path: &str,
    text: &str,
    total_bytes: u64,
    limited: bool,
    page_limit: usize,
    symbol: Option<&str>,
) -> UnscopedRead {
    let symbol = symbol.map(str::trim).filter(|name| !name.is_empty());
    if let Some(symbol) = symbol {
        return match named_items(path, text, symbol).as_slice() {
            [one] => UnscopedRead::Symbol {
                line: one.line,
                note: format!("symbol: {symbol} at line {}", one.line),
            },
            [] => UnscopedRead::Text(format!(
                "{}\nsymbol not found: {symbol}",
                outline_for_text(path, text, total_bytes, limited)
            )),
            many => UnscopedRead::Text(list_symbol_matches(path, symbol, many)),
        };
    }
    if text.len() > page_limit || total_bytes > page_limit as u64 {
        UnscopedRead::Text(outline_for_text(path, text, total_bytes, limited))
    } else {
        UnscopedRead::Page
    }
}

/// Outline for a file that does not fit in one read page.
pub fn outline_for_text(path: &str, text: &str, total_bytes: u64, limited: bool) -> String {
    let lines = text.lines().count();
    let mut out = if limited {
        format!(
            "Outline of '{path}' (scanned_lines: {lines}, total_bytes: {total_bytes}). Outline scan stopped before the end of the file. Call read_file again with start_line or symbol.\n"
        )
    } else {
        format!(
            "Outline of '{path}' (total_lines: {lines}, total_bytes: {total_bytes}). Call read_file again with start_line or symbol.\n"
        )
    };
    if !is_rust_path(path) {
        return out;
    }
    let mut shown = 0usize;
    let mut omitted = 0usize;
    for item in rust_items(text) {
        let row = format!("{}: {}\n", item.line, item.signature);
        if shown >= OUTLINE_ITEM_LIMIT || out.len() + row.len() > OUTLINE_MAX_BYTES {
            omitted += 1;
            continue;
        }
        out.push_str(&row);
        shown += 1;
    }
    if omitted > 0 {
        let note = format!("{omitted} further items omitted.\n");
        if out.len() + note.len() <= OUTLINE_MAX_BYTES {
            out.push_str(&note);
        }
    }
    out
}

fn list_symbol_matches(path: &str, symbol: &str, items: &[RustItem]) -> String {
    let mut out = format!(
        "Symbol '{symbol}' matched {} items in '{path}'. Call read_file with start_line to read one.\n",
        items.len()
    );
    for item in items {
        out.push_str(&format!("{}: {}\n", item.line, item.signature));
    }
    out
}

fn scan_prefix(path: &Path) -> Result<String> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(OUTLINE_SCAN_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > OUTLINE_SCAN_BYTES {
        bytes.truncate(OUTLINE_SCAN_BYTES as usize);
        while std::str::from_utf8(&bytes).is_err() && !bytes.is_empty() {
            bytes.pop();
        }
    }
    String::from_utf8(bytes)
        .map_err(|error| anyhow::anyhow!("Invalid UTF-8 in '{}': {error}", path.display()))
}

fn locate_streamed(
    path: &str,
    file_path: &Path,
    len: u64,
    symbol: Option<&str>,
    page_limit: usize,
) -> Result<String> {
    let text = scan_prefix(file_path)?;
    let limited = len > OUTLINE_SCAN_BYTES;
    match classify_unscoped(path, &text, len, limited, page_limit, symbol) {
        UnscopedRead::Text(body) => Ok(body),
        UnscopedRead::Symbol { line, note } => {
            let body = read_streamed_range(path, line, None, None, None)?;
            Ok(format!("{note}\n{body}"))
        }
        UnscopedRead::Page => read_streamed_range(path, 1, None, None, None),
    }
}

/// Read a single file
pub fn read_file(path: &str) -> Result<String> {
    read_file_with_options(path, None, None, None)
}

/// Read a single file with optional 1-based line range and byte cap.
pub fn read_file_with_options(
    path: &str,
    start_line: Option<usize>,
    line_count: Option<usize>,
    max_bytes: Option<usize>,
) -> Result<String> {
    read_file_with_options_cached(path, start_line, line_count, max_bytes, None)
}

/// Read a single file using a metadata-aware session cache when available.
pub fn read_file_with_options_cached(
    path: &str,
    start_line: Option<usize>,
    line_count: Option<usize>,
    max_bytes: Option<usize>,
    cache: Option<&FileReadCache>,
) -> Result<String> {
    read_file_located(path, start_line, line_count, max_bytes, None, cache)
}

/// Read a file, a range, or a named Rust item.
///
/// An unscoped read of a file larger than the page cap returns an outline.
/// `start_line` or `line_count` keeps the ranged read. `symbol` matches an item
/// name exactly: `run` selects `fn run` and does not select `fn run_turn`.
pub fn read_file_located(
    path: &str,
    start_line: Option<usize>,
    line_count: Option<usize>,
    max_bytes: Option<usize>,
    symbol: Option<&str>,
    cache: Option<&FileReadCache>,
) -> Result<String> {
    let normalized = normalize_path(path);
    let file_path = Path::new(&normalized);
    if !file_path.exists() {
        return Err(anyhow::anyhow!(
            "{}",
            crate::project_context::path_not_found_message(path, file_path)
        ));
    }

    let metadata = fs::metadata(file_path)
        .map_err(|e| anyhow::anyhow!("Failed to stat '{}': {}", normalized, e))?;
    let modified = metadata.modified().ok();
    let len = metadata.len();
    let symbol = symbol.map(str::trim).filter(|name| !name.is_empty());
    let ranged = start_line.is_some() || line_count.is_some();
    let limit = page_limit(max_bytes);
    if len > MAX_CACHE_FILE_BYTES {
        if !ranged && (symbol.is_some() || len > limit as u64) {
            return locate_streamed(path, file_path, len, symbol, limit);
        }
        return read_streamed_range(path, start_line.unwrap_or(1), line_count, max_bytes, None);
    }
    let loaded = if let Some(cache) = cache {
        cache.read_or_load(file_path, modified, len)?
    } else {
        read_cacheable_text(file_path)?
            .map(|text| (Arc::new(FileContents::new(text)), "uncached".to_string()))
    };
    let Some((content, cache_status)) = loaded else {
        return read_streamed_range(path, start_line.unwrap_or(1), line_count, max_bytes, None);
    };

    let total_lines = content.starts.len();
    let total_bytes = content.text.len();
    let mut symbol_note = None;
    let mut start_line = start_line;
    if !ranged {
        match classify_unscoped(
            path,
            &content.text,
            total_bytes as u64,
            false,
            limit,
            symbol,
        ) {
            UnscopedRead::Page => {}
            UnscopedRead::Symbol { line, note } => {
                symbol_note = Some(note);
                start_line = Some(line);
            }
            UnscopedRead::Text(body) => return Ok(body),
        }
    }
    let start = start_line.unwrap_or(1).max(1);
    let count = line_count.unwrap_or(usize::MAX);
    let begin = content
        .starts
        .get(start - 1)
        .copied()
        .unwrap_or(total_bytes);
    let end = content
        .starts
        .get(start.saturating_sub(1).saturating_add(count))
        .copied()
        .unwrap_or(total_bytes);
    let selected = &content.text[begin..end];
    let body = &selected[..selected.floor_char_boundary(limit)];
    let display_path = crate::project_context::root_relative(file_path);

    let mut header = format!(
        "Content of '{}' (resolved: '{}', total_lines: {}, total_bytes: {}, returned_bytes: {}, cache: {}",
        path,
        display_path,
        total_lines,
        total_bytes,
        body.len(),
        cache_status
    );
    if start_line.is_some() || line_count.is_some() {
        if body.is_empty() {
            header.push_str(", returned_lines: none");
        } else {
            let end = start.saturating_add(body.lines().count()).saturating_sub(1);
            header.push_str(&format!(", returned_lines: {}-{}", start, end));
        }
    }
    if body.len() < selected.len() {
        header.push_str(", truncated: true");
    }
    header.push_str(&format!(
        ", next_byte: {}, more: {}",
        begin + body.len(),
        begin + body.len() < total_bytes
    ));
    header.push_str("):\n\n");

    let body = format!("{header}{body}");
    Ok(match symbol_note {
        Some(note) => format!("{note}\n{body}"),
        None => body,
    })
}

/// Bounded reads for large files and exact continuation through very long lines.
pub fn read_streamed_range(
    path: &str,
    start_line: usize,
    line_count: Option<usize>,
    max_bytes: Option<usize>,
    start_byte: Option<u64>,
) -> Result<String> {
    let normalized = normalize_path(path);
    let file = fs::File::open(&normalized)?;
    let total_bytes = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    let mut offset = 0;
    if let Some(byte) = start_byte {
        offset = reader.seek(SeekFrom::Start(byte.min(total_bytes)))?;
    } else {
        for _ in 1..start_line.max(1) {
            let skipped = reader.skip_until(b'\n')?;
            offset += skipped as u64;
            if skipped == 0 {
                break;
            }
        }
    }
    let limit = max_bytes
        .unwrap_or(DEFAULT_READ_FILE_BYTES)
        .clamp(MIN_READ_FILE_BYTES, MAX_READ_FILE_BYTES);
    let mut bytes = Vec::with_capacity(limit + 4);
    reader.take((limit + 4) as u64).read_to_end(&mut bytes)?;
    // Byte continuations must start on a UTF-8 boundary; returned next_byte always does.
    let valid = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()])?,
        Err(e) => {
            return Err(anyhow::anyhow!(
                "Invalid UTF-8 or start_byte inside a character: {e}"
            ))
        }
    };
    let mut end = valid.len().min(limit);
    while !valid.is_char_boundary(end) {
        end -= 1;
    }
    if let Some(count) = line_count {
        if count == 0 {
            end = 0;
        } else if let Some((i, _)) = valid
            .bytes()
            .enumerate()
            .filter(|(_, b)| *b == b'\n')
            .nth(count - 1)
        {
            end = end.min(i + 1);
        }
    }
    let next = offset + end as u64;
    Ok(format!("Content of '{}' (total_bytes: {}, returned_bytes: {}, start_byte: {}, next_byte: {}, more: {}, cache: streamed):\n\n{}", path, total_bytes, end, offset, next, next < total_bytes, &valid[..end]))
}

/// Read multiple files
#[allow(dead_code)]
pub fn read_multiple_files(paths: &[&str]) -> Result<String> {
    read_multiple_files_cached(paths, None)
}

/// Read multiple files through the same metadata-aware cache.
pub fn read_multiple_files_cached(paths: &[&str], cache: Option<&FileReadCache>) -> Result<String> {
    let mut results = Vec::new();
    let count = paths.len().min(32);
    let per_file = (16 * 1024 / count.max(1)).min(DEFAULT_READ_FILE_BYTES / 2);
    for path in paths.iter().take(count) {
        match read_file_with_options_cached(path, None, None, Some(per_file), cache) {
            Ok(content) => results.push(content),
            Err(e) => results.push(format!("Error reading '{}': {}", path, e)),
        }
    }
    if paths.len() > count {
        results.push(format!("[Read {count} files. {} additional paths were not read; request the remaining paths in a new batch.]", paths.len() - count));
    }

    let separator = format!("\n\n{}\n\n", "=".repeat(50));
    Ok(results.join(&separator))
}

/// Create or overwrite a file
pub fn create_file(path: &str, content: &str) -> Result<String> {
    let normalized = normalize_path(path);
    let file_path = Path::new(&normalized);

    // Create parent directories if they don't exist
    if let Some(parent) = file_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| anyhow::anyhow!("Failed to create directories for '{}': {}", path, e))?;
    }

    // Write the file
    fs::write(&normalized, content)
        .map_err(|e| anyhow::anyhow!("Failed to write '{}': {}", path, e))?;

    Ok(format!("Created/updated file '{}'", path))
}

/// Create multiple files
pub fn create_multiple_files(files: &[(String, String)]) -> Result<String> {
    let mut created = Vec::new();
    let mut errors = Vec::new();

    for (path, content) in files {
        match create_file(path, content) {
            Ok(_) => created.push(path.clone()),
            Err(e) => errors.push(format!("{}: {}", path, e)),
        }
    }

    let mut result = String::new();

    if !created.is_empty() {
        result.push_str(&format!(
            "Created {} files: {}",
            created.len(),
            created.join(", ")
        ));
    }

    if !errors.is_empty() {
        if !result.is_empty() {
            result.push('\n');
        }
        result.push_str(&format!("Errors: {}", errors.join("; ")));
    }

    Ok(result)
}

/// Edit a file by replacing a snippet
#[allow(dead_code)]
pub fn edit_file(path: &str, original_snippet: &str, new_snippet: &str) -> Result<String> {
    edit_file_with_options(path, original_snippet, new_snippet, false)
}

/// Edit a file by replacing a snippet, optionally returning a preview without writing.
pub fn edit_file_with_options(
    path: &str,
    original_snippet: &str,
    new_snippet: &str,
    dry_run: bool,
) -> Result<String> {
    edit_file_with_context_options(path, original_snippet, new_snippet, dry_run, None, None)
}

/// Edit a file by replacing a snippet, optionally disambiguating repeated matches with context.
pub fn edit_file_with_context_options(
    path: &str,
    original_snippet: &str,
    new_snippet: &str,
    dry_run: bool,
    context_before: Option<&str>,
    context_after: Option<&str>,
) -> Result<String> {
    let normalized = normalize_path(path);

    // Read the file
    let content = fs::read_to_string(&normalized)
        .map_err(|e| anyhow::anyhow!("Failed to read '{}': {}", path, e))?;

    let (updated, preview) = prepare_edit(
        content,
        path,
        original_snippet,
        new_snippet,
        context_before,
        context_after,
    )?;
    if dry_run {
        return Ok(format!("Dry run: no file written.\n{}", preview));
    }
    fs::write(&normalized, updated)
        .map_err(|e| anyhow::anyhow!("Failed to write '{}': {}", path, e))?;
    Ok(format!("Successfully edited '{}'\n{}", path, preview))
}

/// Prepare an exact-context edit without touching the filesystem.
pub fn prepare_edit(
    content: String,
    path: &str,
    original_snippet: &str,
    new_snippet: &str,
    context_before: Option<&str>,
    context_after: Option<&str>,
) -> Result<(String, String)> {
    // Check for the snippet
    let matches: Vec<usize> = content
        .match_indices(original_snippet)
        .map(|(idx, _)| idx)
        .collect();
    let count = matches.len();

    if count == 0 {
        return Err(anyhow::anyhow!(
            "Original snippet not found in '{}'. The file may have changed or the snippet doesn't match exactly.",
            path
        ));
    }

    let candidate_matches = filter_matches_by_context(
        &content,
        original_snippet,
        &matches,
        context_before,
        context_after,
    );

    if candidate_matches.len() != 1 {
        let context_hint = if context_before.is_some() || context_after.is_some() {
            " No occurrence matched the supplied context uniquely."
        } else {
            " Provide `context_before` and/or `context_after`, or include more surrounding lines in `original_snippet`."
        };
        return Err(anyhow::anyhow!(
            "Found {} occurrences of the snippet in '{}'.{} Candidate locations:\n{}",
            count,
            path,
            context_hint,
            occurrence_previews(&content, &candidate_matches, 3)
        ));
    }
    let match_start = candidate_matches[0];

    let preview = format!(
        "Edit preview for '{}':\n--- before\n{}\n--- after\n{}",
        path, original_snippet, new_snippet
    );

    let mut updated_content = content;
    updated_content.replace_range(
        match_start..match_start + original_snippet.len(),
        new_snippet,
    );
    Ok((updated_content, preview))
}

fn filter_matches_by_context(
    content: &str,
    original_snippet: &str,
    matches: &[usize],
    context_before: Option<&str>,
    context_after: Option<&str>,
) -> Vec<usize> {
    const CONTEXT_WINDOW_BYTES: usize = 8 * 1024;

    matches
        .iter()
        .copied()
        .filter(|match_start| {
            let match_end = match_start + original_snippet.len();
            let before_start = content[..*match_start]
                .char_indices()
                .rev()
                .take_while(|(idx, _)| match_start.saturating_sub(*idx) <= CONTEXT_WINDOW_BYTES)
                .last()
                .map(|(idx, _)| idx)
                .unwrap_or(0);
            let after_end = content[match_end..]
                .char_indices()
                .take_while(|(idx, _)| *idx <= CONTEXT_WINDOW_BYTES)
                .last()
                .map(|(idx, ch)| match_end + idx + ch.len_utf8())
                .unwrap_or(match_end);
            let before_window = &content[before_start..*match_start];
            let after_window = &content[match_end..after_end];

            context_before
                .map(|context| before_window.contains(context))
                .unwrap_or(true)
                && context_after
                    .map(|context| after_window.contains(context))
                    .unwrap_or(true)
        })
        .collect()
}

fn occurrence_previews(content: &str, matches: &[usize], max_previews: usize) -> String {
    if matches.is_empty() {
        return "  (no candidate locations after applying context filters)".to_string();
    }

    let lines: Vec<&str> = content.lines().collect();
    let mut previews = Vec::new();
    for (occurrence_idx, match_start) in matches.iter().take(max_previews).enumerate() {
        let line_no = content[..*match_start]
            .bytes()
            .filter(|b| *b == b'\n')
            .count()
            + 1;
        let start_line = line_no.saturating_sub(2).max(1);
        let end_line = (line_no + 2).min(lines.len().max(1));
        let mut preview = format!("  occurrence {} at line {}:", occurrence_idx + 1, line_no);
        for current_line in start_line..=end_line {
            if let Some(line) = lines.get(current_line - 1) {
                preview.push_str(&format!("\n    {:>4}: {}", current_line, line));
            }
        }
        previews.push(preview);
    }

    if matches.len() > max_previews {
        previews.push(format!(
            "  ... {} more occurrence(s) omitted",
            matches.len() - max_previews
        ));
    }

    previews.join("\n")
}

/// Check if a file exists
pub fn file_exists(path: &str) -> bool {
    let normalized = normalize_path(path);
    Path::new(&normalized).exists()
}

/// Append content to a file
pub fn append_to_file(path: &str, content: &str) -> Result<String> {
    use std::fs::OpenOptions;
    use std::io::Write;

    let normalized = normalize_path(path);
    let file_path = Path::new(&normalized);

    // Create parent directories if they don't exist
    if let Some(parent) = file_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| anyhow::anyhow!("Failed to create directories for '{}': {}", path, e))?;
    }

    // Open file in append mode
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&normalized)
        .map_err(|e| anyhow::anyhow!("Failed to open '{}' for appending: {}", path, e))?;

    file.write_all(content.as_bytes())
        .map_err(|e| anyhow::anyhow!("Failed to append to '{}': {}", path, e))?;

    Ok(format!("Appended content to '{}'", path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_hits_share_the_original_buffer_and_line_index() {
        let path =
            std::env::temp_dir().join(format!("vybrid-cache-shared-{}", uuid::Uuid::new_v4()));
        fs::write(&path, "first\nsecond\n").unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let cache = FileReadCache::default();
        let (first, _) = cache
            .read_or_load(&path, metadata.modified().ok(), metadata.len())
            .unwrap()
            .unwrap();
        let (second, status) = cache
            .read_or_load(&path, metadata.modified().ok(), metadata.len())
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(status, "hit");
        assert_eq!(first.starts, vec![0, 6]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn cache_load_is_bounded_even_when_metadata_understates_file_size() {
        let path =
            std::env::temp_dir().join(format!("vybrid-cache-growing-{}", uuid::Uuid::new_v4()));
        fs::write(&path, vec![b'x'; MAX_CACHE_FILE_BYTES as usize + 1]).unwrap();
        let cache = FileReadCache::default();
        assert!(cache.read_or_load(&path, None, 1).unwrap().is_none());
        assert_eq!(cache.entries.lock().unwrap().bytes, 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn edit_file_dry_run_does_not_write() {
        let path =
            std::env::temp_dir().join(format!("vybrid-edit-dry-run-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "hello world").unwrap();

        let result = edit_file_with_options(path.to_str().unwrap(), "hello", "goodbye", true)
            .expect("dry-run edit should validate");
        let content = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(result.contains("Dry run"));
        assert_eq!(content, "hello world");
    }

    #[test]
    fn edit_file_rejects_ambiguous_snippet() {
        let path =
            std::env::temp_dir().join(format!("vybrid-edit-ambiguous-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "same\nsame\n").unwrap();

        let err = edit_file(path.to_str().unwrap(), "same", "new").unwrap_err();
        let _ = std::fs::remove_file(&path);

        assert!(err.to_string().contains("occurrences"));
    }

    #[test]
    fn edit_file_context_disambiguates_repeated_snippet() {
        let path = std::env::temp_dir().join(format!(
            "vybrid-edit-context-disambiguates-{}.txt",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(
            &path,
            "fn first() {\n    same\n}\n\nfn second() {\n    same\n}\n",
        )
        .unwrap();

        edit_file_with_context_options(
            path.to_str().unwrap(),
            "    same",
            "    changed",
            false,
            Some("fn second() {"),
            Some("\n}"),
        )
        .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(content.contains("fn first() {\n    same\n}"));
        assert!(content.contains("fn second() {\n    changed\n}"));
    }

    #[test]
    fn read_file_can_return_line_range_with_cap() {
        let path =
            std::env::temp_dir().join(format!("vybrid-read-range-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();

        let result =
            read_file_with_options(path.to_str().unwrap(), Some(2), Some(2), Some(8)).unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(result.contains("returned_lines: 2-3"));
        assert!(result.contains("two"));
        assert!(result.contains("three"));
        assert!(!result.contains("four"));
    }

    #[test]
    fn read_file_cache_hits_when_metadata_is_unchanged() {
        let path = std::env::temp_dir().join(format!(
            "vybrid-read-cache-hit-{}-{}.txt",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "cached body\n").unwrap();
        let cache = FileReadCache::default();

        let first =
            read_file_with_options_cached(path.to_str().unwrap(), None, None, None, Some(&cache))
                .unwrap();
        let second =
            read_file_with_options_cached(path.to_str().unwrap(), None, None, None, Some(&cache))
                .unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(first.contains("cache: miss"));
        assert!(second.contains("cache: hit"));
        assert!(second.contains("cached body"));
    }

    #[test]
    fn read_file_cache_misses_after_file_changes() {
        let path = std::env::temp_dir().join(format!(
            "vybrid-read-cache-change-{}-{}.txt",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "first\n").unwrap();
        let cache = FileReadCache::default();

        read_file_with_options_cached(path.to_str().unwrap(), None, None, None, Some(&cache))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        std::fs::write(&path, "second and longer\n").unwrap();
        let changed =
            read_file_with_options_cached(path.to_str().unwrap(), None, None, None, Some(&cache))
                .unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(changed.contains("cache: miss"));
        assert!(changed.contains("second and longer"));
    }

    fn large_rust_source() -> (std::path::PathBuf, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.rs");
        let mut text = String::from("fn run() { let _ = \"RUN_BODY\"; }\n");
        text.push_str(&"// pad\n".repeat(4000));
        text.push_str("fn run_turn() {\n    let _ = \"LATE_BODY_SENTINEL\";\n}\n");
        text.push_str("fn run_turn() {\n    let _ = \"SECOND_BODY\";\n}\n");
        std::fs::write(&path, text).unwrap();
        (path, dir)
    }

    #[test]
    fn small_unscoped_read_returns_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.rs");
        std::fs::write(&path, "fn run() {}\n").unwrap();
        let result = read_file(path.to_str().unwrap()).unwrap();
        assert!(result.contains("fn run() {}"));
        assert!(!result.contains("Outline of"));
    }

    #[test]
    fn large_unscoped_read_returns_an_outline_without_the_later_body() {
        let (path, _dir) = large_rust_source();
        let result = read_file(path.to_str().unwrap()).unwrap();
        assert!(result.starts_with("Outline of"));
        assert!(result.contains("fn run_turn()"));
        assert!(!result.contains("LATE_BODY_SENTINEL"));
        assert!(result.contains("total_lines"));
        assert!(result.contains("total_bytes"));
    }

    #[test]
    fn symbol_reads_the_matching_item_and_not_a_longer_name() {
        let (path, _dir) = large_rust_source();
        let run =
            read_file_located(path.to_str().unwrap(), None, None, None, Some("run"), None).unwrap();
        assert!(run.contains("symbol: run at line 1"));
        assert!(run.contains("RUN_BODY"));
        assert!(!run.contains("LATE_BODY_SENTINEL"));

        let longer = read_file_located(
            path.to_str().unwrap(),
            None,
            None,
            None,
            Some("run_turn"),
            None,
        )
        .unwrap();
        assert!(longer.contains("matched 2 items"));
        assert!(!longer.contains("LATE_BODY_SENTINEL"));
        assert!(!longer.contains("SECOND_BODY"));

        let missing = read_file_located(
            path.to_str().unwrap(),
            None,
            None,
            None,
            Some("absent"),
            None,
        )
        .unwrap();
        assert!(missing.contains("symbol not found: absent"));
        assert!(missing.contains("Outline of"));
    }

    #[test]
    fn start_line_still_returns_the_requested_range() {
        let (path, _dir) = large_rust_source();
        let result =
            read_file_with_options(path.to_str().unwrap(), Some(1), Some(1), None).unwrap();
        assert!(result.contains("fn run()"));
        assert!(result.contains("returned_lines: 1-1"));
        assert!(!result.starts_with("Outline of"));
    }

    #[test]
    fn read_multiple_files_outlines_a_large_file() {
        let (path, _dir) = large_rust_source();
        let result = read_multiple_files(&[path.to_str().unwrap()]).unwrap();
        assert!(result.contains("Outline of"));
        assert!(!result.contains("LATE_BODY_SENTINEL"));
    }

    #[test]
    fn qualified_items_keep_their_real_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("qualified.rs");
        let text = [
            "fn unsafe() {",
            "    let _ = \"FALSE_UNSAFE\";",
            "}",
            "const unsafe fn run() {",
            "    let _ = \"UNSAFE_FN_BODY\";",
            "}",
            "fn mut() {",
            "    let _ = \"FALSE_MUT\";",
            "}",
            "static mut COUNTER: usize = 1;",
            "fn crate() {",
            "    let _ = \"FALSE_CRATE\";",
            "}",
            "impl crate::Foo {",
            "    fn method() { let _ = \"IMPL_BODY\"; }",
            "}",
            "impl crate::Trait for crate::Bar {",
            "}",
            "const VALUE: usize = 1;",
            "pub(crate) async unsafe fn launch() {",
            "    let _ = \"LAUNCH_BODY\";",
            "}",
            "",
        ]
        .join("\n");
        std::fs::write(&path, &text).unwrap();
        let path = path.to_str().unwrap();
        let read =
            |symbol: &str| read_file_located(path, None, None, None, Some(symbol), None).unwrap();

        let run = read("run");
        assert!(run.contains("symbol: run at line 4"), "{run}");
        assert!(run.contains("UNSAFE_FN_BODY"), "{run}");

        let unsafe_fn = read("unsafe");
        assert!(unsafe_fn.contains("FALSE_UNSAFE"), "{unsafe_fn}");
        assert!(!unsafe_fn.contains("matched"), "{unsafe_fn}");

        let counter = read("COUNTER");
        assert!(counter.contains("symbol: COUNTER at line 10"), "{counter}");
        let mut_fn = read("mut");
        assert!(mut_fn.contains("FALSE_MUT"), "{mut_fn}");
        assert!(!mut_fn.contains("matched"), "{mut_fn}");

        let foo = read("Foo");
        assert!(foo.contains("symbol: Foo at line 14"), "{foo}");
        assert!(foo.contains("IMPL_BODY"), "{foo}");
        let bar = read("Bar");
        assert!(bar.contains("symbol: Bar at line 17"), "{bar}");
        let crate_fn = read("crate");
        assert!(crate_fn.contains("FALSE_CRATE"), "{crate_fn}");
        assert!(!crate_fn.contains("matched"), "{crate_fn}");

        let value = read("VALUE");
        assert!(value.contains("symbol: VALUE at line 19"), "{value}");
        let launch = read("launch");
        assert!(launch.contains("symbol: launch at line 20"), "{launch}");
        assert!(launch.contains("LAUNCH_BODY"), "{launch}");
    }
}
