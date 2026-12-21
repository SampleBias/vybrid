#![allow(dead_code)]

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const INIT_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_LSP_OUTPUT_BYTES: usize = 96 * 1024;
type LspReply = oneshot::Sender<Result<Value, String>>;
type PendingRequests = Arc<Mutex<HashMap<u64, LspReply>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RustLspState {
    Off,
    Connecting,
    Connected,
    Error,
}

#[derive(Debug, Clone)]
pub struct RustLspStatus {
    pub state: RustLspState,
    pub command: String,
    pub root: Option<PathBuf>,
    pub message: Option<String>,
}

impl RustLspStatus {
    fn off() -> Self {
        Self {
            state: RustLspState::Off,
            command: "rust-analyzer".to_string(),
            root: None,
            message: None,
        }
    }

    pub fn summary(&self) -> String {
        let state = match self.state {
            RustLspState::Off => "off",
            RustLspState::Connecting => "connecting",
            RustLspState::Connected => "connected",
            RustLspState::Error => "error",
        };
        let root = self
            .root
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<default>".to_string());
        let message = self
            .message
            .as_ref()
            .map(|m| format!("\nmessage: {m}"))
            .unwrap_or_default();
        format!(
            "Rust LSP: {state}\ncommand: {}\nroot: {root}{message}",
            self.command
        )
    }
}

struct RustLspProcess {
    stdin: Arc<Mutex<ChildStdin>>,
    child: Child,
    reader_task: JoinHandle<()>,
    stderr_task: JoinHandle<()>,
}

struct RustLspInner {
    status: Arc<Mutex<RustLspStatus>>,
    process: Mutex<Option<RustLspProcess>>,
    startup: Mutex<Option<JoinHandle<()>>>,
    pending: PendingRequests,
    diagnostics: Arc<Mutex<HashMap<String, Value>>>,
    opened_documents: Mutex<HashMap<String, (i32, u64)>>,
    next_id: AtomicU64,
}

#[derive(Clone)]
pub struct RustLspManager {
    inner: Arc<RustLspInner>,
}

#[derive(Debug, Clone)]
pub enum RustLspOperation {
    Status,
    Diagnostics,
    Hover,
    Definition,
    References,
    DocumentSymbols,
    Completion,
    CodeActions,
    Formatting,
}

impl RustLspOperation {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "status" => Some(Self::Status),
            "diagnostics" | "diagnostic" => Some(Self::Diagnostics),
            "hover" => Some(Self::Hover),
            "definition" | "goto_definition" => Some(Self::Definition),
            "references" => Some(Self::References),
            "document_symbols" | "symbols" => Some(Self::DocumentSymbols),
            "completion" | "completions" => Some(Self::Completion),
            "code_actions" | "code_action" => Some(Self::CodeActions),
            "formatting" | "format" => Some(Self::Formatting),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RustLspQuery {
    pub operation: RustLspOperation,
    pub file_path: Option<String>,
    pub line: Option<u32>,
    pub character: Option<u32>,
}

impl RustLspManager {
    pub fn new(command: impl Into<String>, root: Option<PathBuf>) -> Self {
        let mut status = RustLspStatus::off();
        status.command = command.into();
        status.root = root;
        Self {
            inner: Arc::new(RustLspInner {
                status: Arc::new(Mutex::new(status)),
                process: Mutex::new(None),
                startup: Mutex::new(None),
                pending: Arc::new(Mutex::new(HashMap::new())),
                diagnostics: Arc::new(Mutex::new(HashMap::new())),
                opened_documents: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(1),
            }),
        }
    }

    pub async fn status(&self) -> RustLspStatus {
        self.inner.status.lock().await.clone()
    }

    pub async fn is_connected(&self) -> bool {
        self.status().await.state == RustLspState::Connected
    }

    pub async fn start_at_launch(&self, command: String, root: Result<PathBuf>) {
        let mut startup = self.inner.startup.lock().await;
        let root = match root {
            Ok(root) => root,
            Err(error) => {
                self.set_status(RustLspState::Error, &command, None, Some(error.to_string()))
                    .await;
                return;
            }
        };
        self.set_status(RustLspState::Connecting, &command, Some(root.clone()), None)
            .await;
        let manager = self.clone();
        *startup = Some(tokio::spawn(async move {
            let _ = manager.finish_connect(&command, root).await;
        }));
    }

    pub async fn connect(&self, command: &str, root: PathBuf) -> Result<()> {
        let mut startup = self.inner.startup.lock().await;
        self.disconnect_inner(&mut startup).await;
        self.set_status(RustLspState::Connecting, command, Some(root.clone()), None)
            .await;
        self.finish_connect(command, root).await
    }

    async fn finish_connect(&self, command: &str, root: PathBuf) -> Result<()> {
        let result = self.initialize(command, &root).await;
        let (state, message) = match &result {
            Ok(()) => (RustLspState::Connected, None),
            Err(error) => {
                self.stop_process().await;
                (RustLspState::Error, Some(format!("{error:#}")))
            }
        };
        self.set_status(state, command, Some(root), message).await;
        result
    }

    async fn initialize(&self, command: &str, root: &Path) -> Result<()> {
        let root_uri = path_to_file_uri(root)?;
        let mut parts = command.split_whitespace();
        let program = parts
            .next()
            .filter(|p| !p.trim().is_empty())
            .unwrap_or("rust-analyzer");
        let args = parts.collect::<Vec<_>>();

        let mut cmd = Command::new(program);
        crate::process_tree::strip_credentials(&mut cmd);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn {program}"))?;

        let stdin =
            Arc::new(Mutex::new(child.stdin.take().ok_or_else(|| {
                anyhow!("rust-analyzer stdin was not available")
            })?));
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("rust-analyzer stdout was not available"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("rust-analyzer stderr was not available"))?;

        let reader_task = spawn_reader(
            stdout,
            self.inner.pending.clone(),
            self.inner.diagnostics.clone(),
            self.inner.status.clone(),
        );
        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while matches!(reader.next_line().await, Ok(Some(_))) {}
        });

        {
            let mut process = self.inner.process.lock().await;
            *process = Some(RustLspProcess {
                stdin,
                child,
                reader_task,
                stderr_task,
            });
        }

        let init = json!({
            "processId": std::process::id(),
            "rootPath": root.to_string_lossy(),
            "rootUri": root_uri,
            "capabilities": {
                "textDocument": {
                    "hover": { "dynamicRegistration": false, "contentFormat": ["markdown", "plaintext"] },
                    "definition": { "dynamicRegistration": false },
                    "references": { "dynamicRegistration": false },
                    "documentSymbol": { "dynamicRegistration": false },
                    "completion": { "dynamicRegistration": false },
                    "codeAction": { "dynamicRegistration": false },
                    "formatting": { "dynamicRegistration": false },
                    "publishDiagnostics": { "relatedInformation": true }
                },
                "workspace": {
                    "workspaceFolders": true,
                    "configuration": false
                }
            },
            "workspaceFolders": [{
                "uri": root_uri,
                "name": root.file_name().and_then(|n| n.to_str()).unwrap_or("workspace")
            }]
        });

        timeout(INIT_TIMEOUT, async {
            self.request("initialize", init)
                .await
                .context("initialize failed")?;
            self.notify("initialized", json!({}))
                .await
                .context("could not send initialized notification")
        })
        .await
        .context("initialize timed out")?
    }

    pub async fn disconnect(&self) -> Result<()> {
        let mut startup = self.inner.startup.lock().await;
        self.disconnect_inner(&mut startup).await;
        Ok(())
    }

    async fn disconnect_inner(&self, startup: &mut Option<JoinHandle<()>>) {
        if let Some(task) = startup.take() {
            task.abort();
            let _ = task.await;
        }
        if self.is_connected().await {
            let _ = timeout(Duration::from_secs(1), async {
                let _ = self.request("shutdown", Value::Null).await;
                let _ = self.notify("exit", Value::Null).await;
            })
            .await;
        }
        self.stop_process().await;
        self.set_state_only(RustLspState::Off).await;
    }

    async fn stop_process(&self) {
        let process = self.inner.process.lock().await.take();
        if let Some(mut process) = process {
            process.reader_task.abort();
            process.stderr_task.abort();
            let _ = process.child.kill().await;
            let _ = process.reader_task.await;
            let _ = process.stderr_task.await;
        }
        self.inner.pending.lock().await.clear();
        self.inner.diagnostics.lock().await.clear();
        self.inner.opened_documents.lock().await.clear();
    }

    pub async fn restart(&self, command: &str, root: PathBuf) -> Result<()> {
        self.connect(command, root).await
    }

    pub async fn query(&self, query: RustLspQuery) -> Result<String> {
        self.query_with_text(query, None).await
    }

    /// Use an already authorized document snapshot when the caller owns file access.
    pub async fn query_with_text(
        &self,
        query: RustLspQuery,
        text: Option<String>,
    ) -> Result<String> {
        if !self.is_connected().await {
            return Ok(self.status().await.summary());
        }

        let document = match (&query.operation, query.file_path.as_deref(), text) {
            (RustLspOperation::Status, _, _) | (_, None, _) => None,
            (_, Some(path), Some(text)) => {
                Some(self.sync_document(&normalize_path(path), &text).await?)
            }
            (_, Some(path), None) => Some(self.open_document(path).await?),
        };
        let uri = || {
            document
                .clone()
                .context("rust_lsp_query: file_path is required")
        };
        let position = || -> Result<_> {
            let line = query
                .line
                .context("rust_lsp_query: line is required for this operation")?;
            let character = query
                .character
                .context("rust_lsp_query: character is required for this operation")?;
            Ok((uri()?, json!({"line":line,"character":character})))
        };
        match query.operation {
            RustLspOperation::Status => Ok(self.status().await.summary()),
            RustLspOperation::Diagnostics => self.diagnostics(document).await,
            RustLspOperation::Hover => {
                let (uri, position) = position()?;
                self.call_text_position("textDocument/hover", uri, position)
                    .await
            }
            RustLspOperation::Definition => {
                let (uri, position) = position()?;
                self.call_text_position("textDocument/definition", uri, position)
                    .await
            }
            RustLspOperation::References => {
                let (uri, position) = position()?;
                let result = self
                    .request(
                        "textDocument/references",
                        json!({
                            "textDocument": { "uri": uri },
                            "position": position,
                            "context": { "includeDeclaration": true }
                        }),
                    )
                    .await?;
                Ok(truncate_json("references", &result))
            }
            RustLspOperation::DocumentSymbols => {
                let uri = uri()?;
                let result = self
                    .request(
                        "textDocument/documentSymbol",
                        json!({ "textDocument": { "uri": uri } }),
                    )
                    .await?;
                Ok(truncate_json("document symbols", &result))
            }
            RustLspOperation::Completion => {
                let (uri, position) = position()?;
                self.call_text_position("textDocument/completion", uri, position)
                    .await
            }
            RustLspOperation::CodeActions => {
                let (uri, position) = position()?;
                let result = self
                    .request(
                        "textDocument/codeAction",
                        json!({
                            "textDocument": { "uri": uri },
                            "range": { "start": position, "end": position },
                            "context": { "diagnostics": [] }
                        }),
                    )
                    .await?;
                Ok(truncate_json("code actions", &result))
            }
            RustLspOperation::Formatting => {
                let uri = uri()?;
                let result = self
                    .request(
                        "textDocument/formatting",
                        json!({
                            "textDocument": { "uri": uri },
                            "options": { "tabSize": 4, "insertSpaces": true }
                        }),
                    )
                    .await?;
                Ok(truncate_json("formatting edits", &result))
            }
        }
    }

    async fn call_text_position(
        &self,
        method: &str,
        uri: String,
        position: Value,
    ) -> Result<String> {
        let result = self
            .request(
                method,
                json!({
                    "textDocument": { "uri": uri },
                    "position": position
                }),
            )
            .await?;
        Ok(truncate_json(method, &result))
    }

    async fn open_document(&self, file_path: &str) -> Result<String> {
        let path = normalize_path(file_path);
        let text = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("rust_lsp_query: failed to read {}", path.display()))?;
        self.sync_document(&path, &text).await
    }

    /// Keep a shared server current even when the next query targets another file.
    pub async fn sync_document(&self, path: &Path, text: &str) -> Result<String> {
        let uri = path_to_file_uri(path)?;
        let mut opened = self.inner.opened_documents.lock().await;
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        let fingerprint = hasher.finish();
        if let Some((version, previous)) = opened.get(&uri).copied() {
            if previous == fingerprint {
                return Ok(uri);
            }
            let version = version.saturating_add(1);
            self.inner.diagnostics.lock().await.remove(&uri);
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": version },
                    "contentChanges": [{ "text": text }]
                }),
            )
            .await?;
            opened.insert(uri.clone(), (version, fingerprint));
            return Ok(uri);
        }
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "rust",
                    "version": 1,
                    "text": text
                }
            }),
        )
        .await?;
        opened.insert(uri.clone(), (1, fingerprint));
        Ok(uri)
    }

    async fn diagnostics(&self, uri: Option<String>) -> Result<String> {
        let diagnostics = self.inner.diagnostics.lock().await;
        if diagnostics.is_empty() {
            return Ok("No Rust LSP diagnostics have been published yet.".to_string());
        }
        let selected = if let Some(uri) = uri {
            diagnostics
                .get(&uri)
                .cloned()
                .unwrap_or_else(|| json!({ "uri": uri, "diagnostics": [] }))
        } else {
            json!(diagnostics
                .iter()
                .map(|(uri, value)| json!({ "uri": uri, "diagnostics": value }))
                .collect::<Vec<_>>())
        };
        Ok(truncate_json("diagnostics", &selected))
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().await.insert(id, tx);
        if let Err(e) = self.write_message(&request).await {
            self.inner.pending.lock().await.remove(&id);
            return Err(e);
        }
        match timeout(REQUEST_TIMEOUT, rx).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(message))) => Err(anyhow!(message)),
            Ok(Err(_)) => Err(anyhow!("rust-analyzer response channel closed")),
            Err(_) => {
                self.inner.pending.lock().await.remove(&id);
                Err(anyhow!("{method} timed out after {:?}", REQUEST_TIMEOUT))
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.write_message(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        }))
        .await
    }

    async fn write_message(&self, value: &Value) -> Result<()> {
        let body = serde_json::to_vec(value)?;
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        let process = self.inner.process.lock().await;
        let stdin = process
            .as_ref()
            .map(|p| p.stdin.clone())
            .ok_or_else(|| anyhow!("Rust LSP is not connected"))?;
        drop(process);

        timeout(REQUEST_TIMEOUT, async {
            let mut stdin = stdin.lock().await;
            stdin.write_all(header.as_bytes()).await?;
            stdin.write_all(&body).await?;
            stdin.flush().await
        })
        .await
        .context("rust-analyzer input timed out")??;
        Ok(())
    }

    async fn set_status(
        &self,
        state: RustLspState,
        command: &str,
        root: Option<PathBuf>,
        message: Option<String>,
    ) {
        let mut status = self.inner.status.lock().await;
        status.state = state;
        status.command = command.to_string();
        status.root = root;
        status.message = message;
    }

    async fn set_state_only(&self, state: RustLspState) {
        let mut status = self.inner.status.lock().await;
        status.state = state;
        if state != RustLspState::Error {
            status.message = None;
        }
    }
}

fn spawn_reader<R>(
    stdout: R,
    pending: PendingRequests,
    diagnostics: Arc<Mutex<HashMap<String, Value>>>,
    status: Arc<Mutex<RustLspStatus>>,
) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        loop {
            let message = match read_lsp_message(&mut reader).await {
                Ok(Some(message)) => message,
                Ok(None) => break,
                Err(e) => {
                    let mut status = status.lock().await;
                    status.state = RustLspState::Error;
                    status.message = Some(format!("reader error: {e}"));
                    break;
                }
            };

            if let Some(id) = message.get("id").and_then(Value::as_u64) {
                if let Some(sender) = pending.lock().await.remove(&id) {
                    let result = if let Some(error) = message.get("error") {
                        Err(error.to_string())
                    } else {
                        Ok(message.get("result").cloned().unwrap_or(Value::Null))
                    };
                    let _ = sender.send(result);
                }
                continue;
            }

            if message.get("method").and_then(Value::as_str)
                == Some("textDocument/publishDiagnostics")
            {
                if let Some(params) = message.get("params") {
                    if let Some(uri) = params.get("uri").and_then(Value::as_str) {
                        let value = params
                            .get("diagnostics")
                            .cloned()
                            .unwrap_or_else(|| json!([]));
                        diagnostics.lock().await.insert(uri.to_string(), value);
                    }
                }
            }
        }
    })
}

async fn read_lsp_message<R>(reader: &mut BufReader<R>) -> Result<Option<Value>>
where
    R: AsyncRead + Unpin,
{
    let mut content_length = None;
    loop {
        let mut line = String::new();
        let bytes = reader.read_line(&mut line).await?;
        if bytes == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some(value) = trimmed.strip_prefix("Content-Length:") {
            content_length = Some(value.trim().parse::<usize>()?);
        }
    }

    let len = content_length.ok_or_else(|| anyhow!("missing Content-Length header"))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    let value = serde_json::from_slice(&body)?;
    Ok(Some(value))
}

fn normalize_path(file_path: &str) -> PathBuf {
    crate::project_context::resolve_path(file_path)
}

fn path_to_file_uri(path: &Path) -> Result<String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let path = absolute
        .to_str()
        .ok_or_else(|| anyhow!("path is not valid UTF-8: {}", absolute.display()))?;
    Ok(format!("file://{}", percent_encode_path(path)))
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn truncate_json(label: &str, value: &Value) -> String {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    format!(
        "Rust LSP {label}:\n{}",
        crate::tools::output::truncate_utf8_middle(&text, MAX_LSP_OUTPUT_BYTES, "LSP output")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_does_not_wait_for_initialize_and_disconnect_cancels_it() {
        let manager = RustLspManager::new("sleep 60", None);
        let root = std::env::current_dir().unwrap();
        timeout(
            Duration::from_secs(2),
            manager.start_at_launch("sleep 60".into(), Ok(root)),
        )
        .await
        .unwrap();
        assert_eq!(manager.status().await.state, RustLspState::Connecting);
        timeout(Duration::from_secs(2), async {
            while manager.inner.pending.lock().await.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        timeout(Duration::from_secs(2), manager.disconnect())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(manager.status().await.state, RustLspState::Off);
        assert!(manager.inner.process.lock().await.is_none());
        assert!(manager.inner.pending.lock().await.is_empty());
    }

    #[tokio::test]
    async fn startup_reports_invalid_root_and_spawn_failure() {
        let manager = RustLspManager::new("rust-analyzer", None);
        manager
            .start_at_launch("rust-analyzer".into(), Err(anyhow!("invalid root")))
            .await;
        let status = manager.status().await;
        assert_eq!(status.state, RustLspState::Error);
        assert_eq!(status.message.as_deref(), Some("invalid root"));

        let command = format!("vybrid-missing-lsp-{}", uuid::Uuid::new_v4());
        manager
            .start_at_launch(command.clone(), Ok(std::env::current_dir().unwrap()))
            .await;
        let task = manager.inner.startup.lock().await.take().unwrap();
        timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        let status = manager.status().await;
        assert_eq!(status.state, RustLspState::Error);
        assert!(status.message.unwrap().contains(&command));
        assert!(manager.inner.process.lock().await.is_none());
    }

    #[tokio::test]
    async fn editing_an_open_document_sends_a_versioned_change() {
        let path =
            std::env::temp_dir().join(format!("vybrid-lsp-sync-{}.rs", uuid::Uuid::new_v4()));
        tokio::fs::write(&path, "fn before() {}\n").await.unwrap();
        let manager = RustLspManager::new("cat", None);
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut echoed = BufReader::new(child.stdout.take().unwrap());
        let stdin = Arc::new(Mutex::new(child.stdin.take().unwrap()));
        *manager.inner.process.lock().await = Some(RustLspProcess {
            stdin,
            child,
            reader_task: tokio::spawn(async {}),
            stderr_task: tokio::spawn(async {}),
        });
        let uri = manager.open_document(path.to_str().unwrap()).await.unwrap();
        let opened = timeout(Duration::from_secs(2), read_lsp_message(&mut echoed))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(opened["method"], "textDocument/didOpen");
        assert_eq!(opened["params"]["textDocument"]["version"], 1);
        manager
            .inner
            .diagnostics
            .lock()
            .await
            .insert(uri.clone(), json!({"diagnostics": ["old"]}));
        tokio::fs::write(&path, "fn after() {}\n").await.unwrap();
        manager.open_document(path.to_str().unwrap()).await.unwrap();
        let changed = timeout(Duration::from_secs(2), read_lsp_message(&mut echoed))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(changed["method"], "textDocument/didChange");
        assert_eq!(changed["params"]["textDocument"]["version"], 2);
        assert_eq!(
            changed["params"]["contentChanges"][0]["text"],
            "fn after() {}\n"
        );
        assert!(!manager.inner.diagnostics.lock().await.contains_key(&uri));
        manager.open_document(path.to_str().unwrap()).await.unwrap();
        assert!(
            timeout(Duration::from_millis(20), read_lsp_message(&mut echoed))
                .await
                .is_err()
        );
        let mut process = manager.inner.process.lock().await.take().unwrap();
        process.child.kill().await.unwrap();
        tokio::fs::remove_file(path).await.unwrap();
    }
}
