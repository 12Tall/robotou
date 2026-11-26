//! A scripted provider for tests. Each `stream` call replays the next scripted [`Reply`], so
//! no test touches the network. Every request is recorded for inspection.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde_json::Value;

use crate::pane::Factory;
use crate::provider::{Provider, ProviderConfig};
use crate::types::{Block, ChatRequest, Message, Role, StopReason, StreamEvent, Turn};

/// One thing a scripted reply does before it ends.
pub enum Step {
    /// Send this event to the caller.
    Emit(StreamEvent),
    /// The stream fails with this error, as a dropped connection or an API error would.
    Fail(String),
    /// Wait until the test sends on, or drops, the sender. A cancel while waiting ends the reply
    /// early, as the real providers do.
    Wait(Receiver<()>),
}

/// A scripted reply. `turn` is what the stream returns once the steps have run. When the stream
/// is cancelled, the same turn comes back with `StopReason::Other("cancelled")`.
pub struct Reply {
    pub steps: Vec<Step>,
    pub turn: Turn,
}

impl Reply {
    /// A reply that streams `parts` as text deltas and ends with `end_turn`.
    pub fn text(parts: &[&str]) -> Reply {
        let mut steps = vec![Step::Emit(StreamEvent::Started {
            model: "fake-model".into(),
        })];
        steps.extend(
            parts
                .iter()
                .map(|p| Step::Emit(StreamEvent::TextDelta((*p).to_string()))),
        );
        Reply {
            steps,
            turn: Turn {
                message: Message {
                    role: Role::Assistant,
                    blocks: vec![Block::Text(parts.concat())],
                    provider_raw: Some(Value::Array(vec![serde_json::json!({
                        "type": "text",
                        "text": parts.concat(),
                    })])),
                },
                stop: StopReason::EndTurn,
                served_by: "fake-model".into(),
            },
        }
    }

    /// A reply with no steps, returning `turn`.
    pub fn turn(turn: Turn) -> Reply {
        Reply {
            steps: Vec::new(),
            turn,
        }
    }
}

/// Builds a turn with the given content, stop reason and raw content.
pub fn turn(blocks: Vec<Block>, stop: StopReason, raw: Option<Value>) -> Turn {
    Turn {
        message: Message {
            role: Role::Assistant,
            blocks,
            provider_raw: raw,
        },
        stop,
        served_by: "fake-model".into(),
    }
}

/// What the fake has been asked: the scripted replies still to come, and every request.
#[derive(Default)]
pub struct Script {
    pub replies: VecDeque<Reply>,
    pub requests: Vec<ChatRequest>,
}

/// Shared handle to a [`Script`].
#[derive(Clone, Default)]
pub struct Fake {
    script: Arc<Mutex<Script>>,
}

impl Fake {
    /// An empty script.
    pub fn new() -> Fake {
        Fake::default()
    }

    fn lock(&self) -> MutexGuard<'_, Script> {
        self.script.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues a reply for the next stream.
    pub fn push(&self, reply: Reply) {
        self.lock().replies.push_back(reply);
    }

    /// Every request streamed so far, oldest first.
    pub fn requests(&self) -> Vec<ChatRequest> {
        self.lock().requests.clone()
    }

    /// A factory that gives every provider a [`FakeProvider`] on this script. Providers whose
    /// name is in `missing` fail to build with the message a missing key gives.
    pub fn factory(&self, missing: &[&str]) -> Factory {
        let fake = self.clone();
        let missing: Vec<String> = missing.iter().map(|s| (*s).to_string()).collect();
        Box::new(move |cfg: &ProviderConfig| {
            if missing.contains(&cfg.name) {
                let var = cfg.api_key_env.clone().unwrap_or_default();
                return Err(anyhow!("set {var} to use the {} provider", cfg.name));
            }
            Ok(Box::new(FakeProvider {
                name: cfg.name.clone(),
                fake: fake.clone(),
            }) as Box<dyn Provider>)
        })
    }
}

/// A provider that replays the script of its [`Fake`].
pub struct FakeProvider {
    name: String,
    fake: Fake,
}

impl Provider for FakeProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(
        &self,
        req: &ChatRequest,
        cancel: &AtomicBool,
        sink: &mut dyn FnMut(StreamEvent),
    ) -> Result<Turn> {
        let reply = {
            let mut script = self.fake.lock();
            script.requests.push(req.clone());
            script.replies.pop_front()
        };
        let Some(reply) = reply else {
            bail!("the fake provider has no reply scripted");
        };
        let cancelled = |turn: Turn| {
            let mut turn = turn;
            turn.stop = StopReason::Other("cancelled".into());
            Ok(turn)
        };
        for step in reply.steps {
            if cancel.load(Ordering::Relaxed) {
                return cancelled(reply.turn);
            }
            match step {
                Step::Emit(event) => sink(event),
                Step::Fail(message) => bail!("{message}"),
                Step::Wait(gate) => loop {
                    if cancel.load(Ordering::Relaxed) {
                        return cancelled(reply.turn);
                    }
                    match gate.recv_timeout(Duration::from_millis(5)) {
                        Err(RecvTimeoutError::Timeout) => continue,
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                    }
                },
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return cancelled(reply.turn);
        }
        Ok(reply.turn)
    }
}
