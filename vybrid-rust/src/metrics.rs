//! Optional local JSONL metrics. Never records prompts, tool arguments, or secrets.
use crate::client::groq::Usage;
use serde::Serialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

static WRITER: Mutex<()> = Mutex::new(());
/// Ledgers of tasks still running, keyed by task ID. [`TaskMetrics`] owns each entry.
static LEDGERS: Mutex<BTreeMap<String, Ledger>> = Mutex::new(BTreeMap::new());

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ToolLedger {
    pub calls: u64,
    pub failures: u64,
    pub returned_bytes: u64,
    pub elapsed_ms: u64,
}

/// What a task spent. Token fields sum provider-reported usage, so they are a
/// lower bound whenever `usage_missing_requests` is non-zero.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Ledger {
    pub requests: u64,
    pub incomplete_requests: u64,
    pub usage_missing_requests: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub first_chunk_ms: Option<u64>,
    pub tool_calls: u64,
    pub tool_failures: u64,
    pub tools: BTreeMap<String, ToolLedger>,
}

impl Ledger {
    /// Add a later task's spending. The first task's `first_chunk_ms` is kept.
    pub fn merge(&mut self, later: &Ledger) {
        self.requests += later.requests;
        self.incomplete_requests += later.incomplete_requests;
        self.usage_missing_requests += later.usage_missing_requests;
        self.prompt_tokens += later.prompt_tokens;
        self.cached_tokens += later.cached_tokens;
        self.completion_tokens += later.completion_tokens;
        self.total_tokens += later.total_tokens;
        self.first_chunk_ms = self.first_chunk_ms.or(later.first_chunk_ms);
        self.tool_calls += later.tool_calls;
        self.tool_failures += later.tool_failures;
        for (name, tool) in &later.tools {
            let total = self.tools.entry(name.clone()).or_default();
            total.calls += tool.calls;
            total.failures += tool.failures;
            total.returned_bytes += tool.returned_bytes;
            total.elapsed_ms += tool.elapsed_ms;
        }
    }

    fn record_request(
        &mut self,
        completed: bool,
        usage: Option<Usage>,
        first_chunk_ms: Option<u128>,
    ) {
        self.requests += 1;
        if !completed {
            self.incomplete_requests += 1;
        }
        match usage {
            Some(usage) => {
                let prompt = u64::from(usage.prompt_tokens.unwrap_or(0));
                let completion = u64::from(usage.completion_tokens.unwrap_or(0));
                self.prompt_tokens += prompt;
                self.completion_tokens += completion;
                self.cached_tokens += u64::from(usage.cached_tokens());
                self.total_tokens += usage.total_tokens.map_or(prompt + completion, u64::from);
            }
            None => self.usage_missing_requests += 1,
        }
        if self.first_chunk_ms.is_none() {
            self.first_chunk_ms = first_chunk_ms.map(saturating_ms);
        }
    }

    pub(crate) fn record_tool(
        &mut self,
        name: &str,
        success: bool,
        bytes: usize,
        elapsed_ms: u128,
    ) {
        self.tool_calls += 1;
        let tool = self.tools.entry(name.to_owned()).or_default();
        tool.calls += 1;
        if !success {
            self.tool_failures += 1;
            tool.failures += 1;
        }
        tool.returned_bytes += bytes as u64;
        tool.elapsed_ms += saturating_ms(elapsed_ms);
    }
}

fn saturating_ms(milliseconds: u128) -> u64 {
    u64::try_from(milliseconds).unwrap_or(u64::MAX)
}

/// Update the ledger of a running task. Requests and tools outside a task, or
/// for a task that has already finished, are not accumulated.
fn with_ledger(task_id: Option<&str>, update: impl FnOnce(&mut Ledger)) {
    let Some(task_id) = task_id else {
        return;
    };
    if let Ok(mut ledgers) = LEDGERS.lock() {
        if let Some(ledger) = ledgers.get_mut(task_id) {
            update(ledger);
        }
    }
}

fn destination() -> Option<PathBuf> {
    std::env::var_os("VYBRID_METRICS_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn emit(path: Option<&PathBuf>, record: serde_json::Value) {
    let Some(path) = path else {
        return;
    };
    let Ok(_guard) = WRITER.lock() else {
        return;
    };
    let write = || -> std::io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        writeln!(file, "{record}")
    };
    if let Err(error) = write() {
        eprintln!("Metrics write failed: {error}");
    }
}

pub struct RequestMetrics {
    path: Option<PathBuf>,
    started: Instant,
    first_chunk_ms: Option<u128>,
    model: String,
    task_id: Option<String>,
    estimated_tokens: u32,
    usage: Option<Usage>,
    status: &'static str,
    finish_reason: Option<String>,
    phase: &'static str,
}

impl RequestMetrics {
    pub fn new(model: &str, task_id: Option<&str>, estimate: u32, phase: &'static str) -> Self {
        Self {
            path: destination(),
            started: Instant::now(),
            first_chunk_ms: None,
            model: model.into(),
            task_id: task_id.map(str::to_owned),
            estimated_tokens: estimate,
            usage: None,
            status: "failed_or_cancelled",
            finish_reason: None,
            phase,
        }
    }
    pub fn chunk(&mut self, usage: Option<Usage>, finish: Option<&str>) {
        self.first_chunk_ms
            .get_or_insert_with(|| self.started.elapsed().as_millis());
        if usage.is_some() {
            self.usage = usage;
        }
        if let Some(finish) = finish {
            self.finish_reason = Some(finish.into());
        }
    }
    pub fn complete(&mut self) {
        self.status = match self.finish_reason.as_deref() {
            Some("stop" | "tool_calls") => "completed",
            _ => "incomplete",
        };
    }
}

impl Drop for RequestMetrics {
    fn drop(&mut self) {
        with_ledger(self.task_id.as_deref(), |ledger| {
            ledger.record_request(self.status == "completed", self.usage, self.first_chunk_ms);
        });
        if self.path.is_none() {
            return;
        }
        emit(
            self.path.as_ref(),
            json!({
                "event": "request", "timestamp": chrono::Utc::now().to_rfc3339(),
                "task_id": self.task_id, "model": self.model, "phase": self.phase,
                "elapsed_ms": self.started.elapsed().as_millis(), "first_chunk_ms": self.first_chunk_ms,
                "estimated_tokens": self.estimated_tokens, "status": self.status, "finish_reason": self.finish_reason,
                "prompt_tokens": self.usage.and_then(|u| u.prompt_tokens),
                "cached_tokens": self.usage.and_then(|u| u.prompt_tokens_details.and_then(|d| d.cached_tokens)),
                "completion_tokens": self.usage.and_then(|u| u.completion_tokens),
                "total_tokens": self.usage.and_then(|u| u.total_tokens)
            }),
        );
    }
}

pub struct TaskMetrics {
    pub id: String,
    started: Instant,
    path: Option<PathBuf>,
    interactive_chat: bool,
}
impl Default for TaskMetrics {
    fn default() -> Self {
        Self::new()
    }
}
impl TaskMetrics {
    pub fn new() -> Self {
        Self::for_turn(false)
    }

    pub fn for_turn(interactive_chat: bool) -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        if let Ok(mut ledgers) = LEDGERS.lock() {
            ledgers.insert(id.clone(), Ledger::default());
        }
        Self {
            id,
            started: Instant::now(),
            path: destination(),
            interactive_chat,
        }
    }

    /// Local reads are neither provider requests nor model-issued tool calls.
    #[cfg(unix)]
    pub fn file_context(&self, files: usize, bytes: usize) {
        if self.path.is_some() {
            emit(
                self.path.as_ref(),
                json!({"event": "file_context", "task_id": self.id, "files": files, "bytes": bytes}),
            );
        }
    }

    /// End the task and return what it spent.
    pub fn finish(self, success: bool) -> Ledger {
        let ledger = self.take_ledger();
        emit(
            self.path.as_ref(),
            json!({
                "event": "task", "task_id": self.id, "interactive_chat": self.interactive_chat,
                "elapsed_ms": self.started.elapsed().as_millis(), "returned_successfully": success,
                "requests": ledger.requests, "incomplete_requests": ledger.incomplete_requests,
                "usage_missing_requests": ledger.usage_missing_requests,
                "total_tokens": ledger.total_tokens, "cached_tokens": ledger.cached_tokens,
                "tool_calls": ledger.tool_calls, "tool_failures": ledger.tool_failures,
            }),
        );
        ledger
    }

    fn take_ledger(&self) -> Ledger {
        LEDGERS
            .lock()
            .ok()
            .and_then(|mut ledgers| ledgers.remove(&self.id))
            .unwrap_or_default()
    }
}

impl Drop for TaskMetrics {
    fn drop(&mut self) {
        // A task abandoned without `finish` must not leave its ledger behind.
        self.take_ledger();
    }
}

pub fn tool(task_id: Option<&str>, name: &str, started: Instant, success: bool, bytes: usize) {
    let elapsed_ms = started.elapsed().as_millis();
    with_ledger(task_id, |ledger| {
        ledger.record_tool(name, success, bytes, elapsed_ms);
    });
    let path = destination();
    if path.is_some() {
        emit(
            path.as_ref(),
            json!({ "event": "tool", "task_id": task_id, "tool": name, "elapsed_ms": elapsed_ms, "success": success, "returned_bytes": bytes }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_attempts_keep_reported_usage_and_missing_usage_is_null() {
        let path =
            std::env::temp_dir().join(format!("vybrid-metrics-{}.jsonl", uuid::Uuid::new_v4()));
        {
            let mut record = RequestMetrics::new("test-model", Some("task"), 100, "generation");
            record.path = Some(path.clone());
            record.chunk(
                Some(Usage {
                    prompt_tokens: Some(100),
                    completion_tokens: Some(20),
                    total_tokens: Some(120),
                    prompt_tokens_details: None,
                }),
                Some("length"),
            );
            record.complete();
        }
        {
            let mut record = RequestMetrics::new("test-model", Some("task"), 100, "generation");
            record.path = Some(path.clone());
        }
        let lines = std::fs::read_to_string(&path).unwrap();
        let records: Vec<serde_json::Value> = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records[0]["status"], "incomplete");
        assert_eq!(records[0]["total_tokens"], 120);
        assert!(records[0]["cached_tokens"].is_null());
        assert_eq!(records[1]["status"], "failed_or_cancelled");
        assert!(records[1]["total_tokens"].is_null());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn ledger_sums_a_running_task_and_ignores_other_and_finished_tasks() {
        let task = TaskMetrics::new();
        let id = task.id.clone();
        let usage = |prompt, completion, total, cached| Usage {
            prompt_tokens: Some(prompt),
            completion_tokens: Some(completion),
            total_tokens: total,
            prompt_tokens_details: Some(crate::client::groq::PromptTokensDetails {
                cached_tokens: cached,
            }),
        };
        {
            let mut request = RequestMetrics::new("model", Some(&id), 0, "generation");
            request.chunk(
                Some(usage(100, 20, Some(120), Some(60))),
                Some("tool_calls"),
            );
            request.complete();
        }
        {
            // A missing total falls back to prompt plus completion.
            let mut request = RequestMetrics::new("model", Some(&id), 0, "generation");
            request.chunk(Some(usage(40, 5, None, None)), Some("length"));
            request.complete();
        }
        drop(RequestMetrics::new("model", Some(&id), 0, "generation"));
        drop(RequestMetrics::new(
            "model",
            Some("another-task"),
            0,
            "generation",
        ));
        drop(RequestMetrics::new("model", None, 0, "generation"));
        tool(Some(&id), "read_file", Instant::now(), true, 300);
        tool(Some(&id), "read_file", Instant::now(), false, 0);
        tool(Some(&id), "run_cargo", Instant::now(), true, 50);
        tool(None, "read_file", Instant::now(), true, 999);

        let ledger = task.finish(true);
        assert_eq!(
            (
                ledger.requests,
                ledger.incomplete_requests,
                ledger.usage_missing_requests
            ),
            (3, 2, 1)
        );
        assert_eq!(
            (
                ledger.prompt_tokens,
                ledger.completion_tokens,
                ledger.cached_tokens
            ),
            (140, 25, 60)
        );
        assert_eq!(ledger.total_tokens, 165);
        assert!(ledger.first_chunk_ms.is_some());
        assert_eq!((ledger.tool_calls, ledger.tool_failures), (3, 1));
        assert_eq!(
            ledger.tools["read_file"],
            ToolLedger {
                calls: 2,
                failures: 1,
                returned_bytes: 300,
                elapsed_ms: ledger.tools["read_file"].elapsed_ms,
            }
        );

        // Work recorded after the task finished is not attributed anywhere.
        tool(Some(&id), "read_file", Instant::now(), true, 1);
        assert!(!LEDGERS.lock().unwrap().contains_key(&id));

        let mut total = ledger.clone();
        total.merge(&ledger);
        assert_eq!(total.total_tokens, 330);
        assert_eq!(total.tools["read_file"].calls, 4);
        assert_eq!(total.first_chunk_ms, ledger.first_chunk_ms);
    }

    #[test]
    fn an_abandoned_task_does_not_leave_a_ledger_behind() {
        let id = {
            let task = TaskMetrics::new();
            assert!(LEDGERS.lock().unwrap().contains_key(&task.id));
            task.id.clone()
        };
        assert!(!LEDGERS.lock().unwrap().contains_key(&id));
    }
}
