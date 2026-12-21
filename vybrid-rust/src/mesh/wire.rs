//! One authenticated, ordered stream per worker incarnation. Heartbeats continue
//! while a turn is waiting for a model, a permit or a Cargo process.
use super::{Assignment, Selection};
use crate::client::groq::{Message, StreamChunk};
use anyhow::{bail, ensure, Context, Result};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::time::{interval, timeout, Duration, MissedTickBehavior};
use tokio_util::codec::{Framed, LinesCodec};
use tokio_util::sync::CancellationToken;

pub(super) const TICKET: &str = "VYBRID_MESH_TICKET";
const MAX_FRAME: usize = 8 * 1024 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(2);
const EXPIRE: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Identity {
    pub session: String,
    pub slot: usize,
    pub generation: u64,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Event {
    Hello {
        ticket: String,
        cwd: PathBuf,
    },
    Select(Selection),
    Selected(Selection),
    Assign {
        assignment: Assignment,
        instructions: String,
    },
    Model {
        messages: Vec<Message>,
        tools: bool,
    },
    Streaming,
    Chunk(StreamChunk),
    End,
    Tool {
        name: String,
        args: String,
    },
    // The fresh verifier runs its restricted tools locally. Only counts,
    // duration and a tool label are needed by the Primary ledger.
    ToolReport {
        name: String,
        success: bool,
        bytes: usize,
        elapsed_ms: u64,
    },
    Output(String),
    Error(String),
    Done {
        summary: String,
        blocked: bool,
        retryable: bool,
        exhausted: bool,
    },
    Cancel,
    Beat,
}

#[derive(Serialize, Deserialize)]
struct Frame {
    who: Identity,
    seq: u64,
    task: u64,
    event: Event,
}

impl Frame {
    fn decode(line: &str, who: &Identity, next: u64) -> Result<Self> {
        let frame: Self = serde_json::from_str(line)?;
        ensure!(
            frame.who == *who && frame.seq == next,
            "stale or unordered mesh frame"
        );
        Ok(frame)
    }
}

pub(super) struct Link {
    send: mpsc::Sender<(u64, Event)>,
    recv: mpsc::Receiver<(u64, Event)>,
    pub lost: CancellationToken,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.lost.cancel();
    }
}

impl Link {
    pub fn new(socket: UnixStream, who: Identity) -> Self {
        let framed = Framed::new(socket, LinesCodec::new_with_max_length(MAX_FRAME));
        let (mut sink, mut source) = framed.split();
        let (send, mut outgoing) = mpsc::channel(8);
        let (incoming, recv) = mpsc::channel(8);
        let lost = CancellationToken::new();
        let reader = lost.clone();
        let expected = who.clone();
        tokio::spawn(async move {
            let _exit = reader.clone().drop_guard();
            let mut seq = 0;
            loop {
                let line = tokio::select! {
                    _ = reader.cancelled() => break,
                    line = timeout(EXPIRE, source.next()) => match line {
                        Ok(Some(Ok(line))) => line,
                        _ => break,
                    }
                };
                let Ok(frame) = Frame::decode(&line, &expected, seq) else {
                    break;
                };
                seq += 1;
                if !matches!(frame.event, Event::Beat)
                    && !matches!(
                        timeout(EXPIRE, incoming.send((frame.task, frame.event))).await,
                        Ok(Ok(()))
                    )
                {
                    break;
                }
            }
        });
        let writer = lost.clone();
        tokio::spawn(async move {
            let _exit = writer.clone().drop_guard();
            let mut beat = interval(HEARTBEAT);
            beat.set_missed_tick_behavior(MissedTickBehavior::Skip);
            beat.tick().await;
            let mut seq = 0;
            loop {
                let (task, event) = tokio::select! {
                    _ = writer.cancelled() => break,
                    _ = beat.tick() => (0, Event::Beat),
                    msg = outgoing.recv() => match msg { Some(msg) => msg, None => break },
                };
                let Ok(line) = serde_json::to_string(&Frame {
                    who: who.clone(),
                    seq,
                    task,
                    event,
                }) else {
                    break;
                };
                if line.len() > MAX_FRAME
                    || !matches!(timeout(EXPIRE, sink.send(line)).await, Ok(Ok(())))
                {
                    break;
                }
                seq += 1;
            }
        });
        Self { send, recv, lost }
    }

    pub async fn send(&self, task: u64, event: Event) -> Result<()> {
        timeout(EXPIRE, self.send.send((task, event)))
            .await
            .context("mesh send timeout")?
            .map_err(|_| anyhow::anyhow!("mesh disconnected"))
    }

    pub async fn next(&mut self) -> Result<(u64, Event)> {
        tokio::select! {
            biased;
            _ = self.lost.cancelled() => bail!("mesh connection lost or heartbeat overdue"),
            msg = self.recv.recv() => msg.context("mesh connection closed"),
        }
    }

    pub async fn receive(&mut self, task: u64) -> Result<Event> {
        let (id, event) = self.next().await?;
        ensure!(id == task, "unexpected mesh task id");
        Ok(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> Identity {
        Identity {
            session: "test".into(),
            slot: 2,
            generation: 3,
        }
    }

    #[test]
    fn rejects_duplicated_reordered_and_replaced_frames() {
        let frame = Frame {
            who: identity(),
            seq: 42,
            task: 5,
            event: Event::Cancel,
        };
        let line = serde_json::to_string(&frame).unwrap();
        assert!(Frame::decode(&line, &identity(), 42).is_ok());
        for seq in [41, 43] {
            assert!(Frame::decode(&line, &identity(), seq).is_err());
        }
        for who in [
            Identity {
                generation: 4,
                ..identity()
            },
            Identity {
                slot: 1,
                ..identity()
            },
            Identity {
                session: "old".into(),
                ..identity()
            },
        ] {
            assert!(Frame::decode(&line, &who, 42).is_err());
        }
    }

    #[tokio::test]
    async fn stale_task_and_lost_primary_cannot_be_used() {
        let (a, b) = UnixStream::pair().unwrap();
        let a = Link::new(a, identity());
        let mut b = Link::new(b, identity());
        a.send(1, Event::Cancel).await.unwrap();
        assert!(b.receive(2).await.is_err());
        drop(a);
        assert!(timeout(Duration::from_secs(1), b.next())
            .await
            .unwrap()
            .is_err());
    }
}
