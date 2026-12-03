//! A gated source of chunks that stands in for a slow network stream.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

#[derive(Debug, Default)]
struct GateState {
    open: bool,
    waiters: Vec<Waker>,
}

/// A latch that tasks can await. It starts closed and stays open once opened.
#[derive(Debug, Default)]
pub struct Gate {
    state: Mutex<GateState>,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Opens the gate and wakes every task parked on it.
    pub fn open(&self) {
        let mut state = self.state.lock().unwrap();
        state.open = true;
        for waker in state.waiters.drain(..) {
            waker.wake();
        }
    }

    /// Number of tasks currently parked on the gate.
    pub fn waiting(&self) -> usize {
        self.state.lock().unwrap().waiters.len()
    }

    /// Completes once the gate is open.
    pub fn opened(&self) -> Opened<'_> {
        Opened { gate: self }
    }
}

/// Future returned by [`Gate::opened`].
pub struct Opened<'a> {
    gate: &'a Gate,
}

impl Future for Opened<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let mut state = self.gate.state.lock().unwrap();
        if state.open {
            return Poll::Ready(());
        }
        if !state
            .waiters
            .iter()
            .any(|waker| waker.will_wake(context.waker()))
        {
            state.waiters.push(context.waker().clone());
        }
        Poll::Pending
    }
}

/// Chunks that only become available once the feed's gate is open.
#[derive(Debug)]
pub struct Feed {
    chunks: VecDeque<Vec<u8>>,
    gate: Arc<Gate>,
}

impl Feed {
    pub fn new(chunks: Vec<Vec<u8>>, gate: Arc<Gate>) -> Self {
        Self {
            chunks: chunks.into(),
            gate,
        }
    }

    /// Waits for the gate, then yields the next chunk. `None` when drained.
    pub async fn next_chunk(&mut self) -> Option<Vec<u8>> {
        self.gate.opened().await;
        self.chunks.pop_front()
    }
}
