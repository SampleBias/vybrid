use super::{clean, Assignment, Selection, COUNT};
use crate::metrics::Ledger;
use anyhow::{ensure, Result};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) enum Status {
    Starting,
    Idle,
    Assigned,
    Waiting,
    Working,
    Reviewing,
    Ready,
    Blocked,
    Disconnected,
    Stopped,
}

#[derive(Clone, Serialize)]
pub(super) struct Worker {
    pub slot: usize,
    pub generation: u64,
    pub status: Status,
    pub assignment: Option<Assignment>,
    pub activity: String,
    pub history: Vec<String>,
    pub files: Vec<String>,
    pub ledger: Ledger,
    pub handoff: String,
    #[serde(skip)]
    pub updated: Instant,
}

impl Worker {
    fn new(slot: usize) -> Self {
        Self {
            slot,
            generation: 0,
            status: Status::Starting,
            assignment: None,
            activity: "Opening terminal".into(),
            history: Vec::new(),
            files: Vec::new(),
            ledger: Ledger::default(),
            handoff: String::new(),
            updated: Instant::now(),
        }
    }

    pub fn online(&self) -> bool {
        !matches!(
            self.status,
            Status::Starting | Status::Disconnected | Status::Stopped
        )
    }

    pub fn set(&mut self, status: Status, activity: &str) {
        self.status = status;
        self.activity = clean(activity, 320);
        self.updated = Instant::now();
        if self.history.last() != Some(&self.activity) {
            if self.history.len() >= 16 {
                self.history.remove(0);
            }
            self.history.push(self.activity.clone());
        }
    }
}

#[derive(Clone, Serialize)]
pub(super) struct View {
    pub workers: [Worker; COUNT],
    pub selection: Selection,
    pub cwd: PathBuf,
    pub goal: String,
    pub phase: String,
    pub lsp: String,
    pub gates: String,
    pub review: String,
    pub repairs: u32,
    pub repair_limit: u32,
    pub result: String,
    pub busy: bool,
    pub paused: bool,
    pub active_operations: usize,
    pub ledger: Ledger,
    pub verifier_tokens: u64,
    pub evidence: Option<PathBuf>,
    #[serde(skip)]
    pub started: Instant,
}

impl View {
    pub fn online(&self) -> usize {
        self.workers.iter().filter(|row| row.online()).count()
    }

    pub fn state(&self) -> &str {
        match (self.paused, self.active_operations) {
            (true, 0) => "Paused",
            (true, _) => "Pausing after current operations",
            _ => &self.phase,
        }
    }
}

#[derive(Clone)]
pub(super) struct Board(watch::Sender<View>);

impl Board {
    pub fn new(selection: Selection, cwd: PathBuf) -> Self {
        Self(
            watch::channel(View {
                workers: std::array::from_fn(|i| Worker::new(i + 1)),
                selection,
                cwd,
                goal: String::new(),
                phase: "Launching".into(),
                lsp: "Connecting".into(),
                gates: "Pending".into(),
                review: "Pending".into(),
                repairs: 0,
                repair_limit: 0,
                result: String::new(),
                busy: false,
                paused: false,
                active_operations: 0,
                ledger: Ledger::default(),
                verifier_tokens: 0,
                evidence: None,
                started: Instant::now(),
            })
            .0,
        )
    }

    pub fn reset(&self, goal: &str, selection: Selection, repairs: u32) {
        self.update(|v| {
            v.goal = clean(goal, 1024);
            v.phase = "Waiting for five workers".into();
            v.selection = selection;
            v.gates = "Pending".into();
            v.review = "Pending".into();
            v.repairs = 0;
            v.repair_limit = repairs;
            v.result.clear();
            v.evidence = None;
            v.started = Instant::now();
            v.ledger = Ledger::default();
            v.verifier_tokens = 0;
            v.paused = false;
            v.busy = true;
            for worker in &mut v.workers {
                worker.assignment = None;
                worker.files.clear();
                worker.history.clear();
                worker.handoff.clear();
                worker.ledger = Ledger::default();
                if worker.online() {
                    worker.set(Status::Idle, "Awaiting assignment");
                }
            }
        });
    }

    pub fn view(&self) -> View {
        self.0.borrow().clone()
    }

    pub fn update(&self, change: impl FnOnce(&mut View)) {
        self.0.send_modify(change);
    }

    pub fn worker(&self, slot: usize, change: impl FnOnce(&mut Worker)) {
        self.update(|v| change(&mut v.workers[slot - 1]));
    }

    pub fn phase(&self, label: impl Into<String>) {
        self.update(|v| v.phase = label.into());
    }

    pub fn events(&self) -> watch::Receiver<View> {
        self.0.subscribe()
    }
}

pub(super) enum Recovery {
    Retry(usize),
    Reassign { from: usize, to: usize },
}

pub(super) struct Controls {
    pub board: Board,
    pub cancel: CancellationToken,
    pub recover: mpsc::Sender<Recovery>,
    guidance: std::sync::Mutex<[String; COUNT + 1]>,
}

impl Controls {
    pub fn new(board: Board) -> (Arc<Self>, mpsc::Receiver<Recovery>) {
        let (recover, rx) = mpsc::channel(10);
        (
            Arc::new(Self {
                board,
                cancel: CancellationToken::new(),
                recover,
                guidance: std::sync::Mutex::new(std::array::from_fn(|_| String::new())),
            }),
            rx,
        )
    }

    pub fn check(&self) -> Result<()> {
        ensure!(
            !self.cancel.is_cancelled(),
            "task cancelled. Already applied changes are preserved"
        );
        Ok(())
    }

    pub fn stop(&self) {
        self.cancel.cancel();
        self.board.update(|v| {
            v.paused = false;
            v.phase = "Cancelling and draining active tools".into();
        });
    }

    pub fn guide(&self, slot: usize, text: &str) {
        let mut notes = self.guidance.lock().unwrap();
        let previous = &notes[slot];
        notes[slot] = crate::tools::output::truncate_utf8_middle(
            &format!("{previous}\n{}", clean(text, 2048)),
            4096,
            "guidance",
        );
    }

    pub fn guidance(&self, slot: usize) -> String {
        let notes = self.guidance.lock().unwrap();
        if slot == 0 {
            return notes[0].clone();
        }
        format!("{}{}", notes[0], notes[slot])
    }

    // Admission and pause share the same lock. "Paused" means even previously
    // admitted tools have finished, including the snapshot after a write.
    pub async fn permit(&self) -> Result<Permit> {
        let mut updates = self.board.events();
        loop {
            if let Some(permit) = self.try_permit()? {
                return Ok(permit);
            }
            tokio::select! {
                _ = self.cancel.cancelled() => self.check()?,
                _ = updates.changed() => {}
            }
        }
    }

    pub fn try_permit(&self) -> Result<Option<Permit>> {
        self.check()?;
        let admitted = self.board.0.send_if_modified(|v| {
            if v.paused || self.cancel.is_cancelled() {
                return false;
            }
            v.active_operations += 1;
            true
        });
        Ok(admitted.then(|| Permit(self.board.clone())))
    }
}

pub(crate) struct Permit(Board);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.update(|v| v.active_operations -= 1);
    }
}
