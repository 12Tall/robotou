//! Operation identity, protocol dispatch receipts, and exactly-once terminal completion.
//!
//! A mutation is admitted before preparation, but is not considered dispatched until
//! [`MutationContext::before_command`] succeeds immediately beside the protocol library call.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// One enabled service incarnation under one keyring generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ServiceStamp {
    pub generation: u64,
    pub incarnation: u64,
}

/// Mailbox identity captured when a request is admitted.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MailboxStamp {
    pub name: String,
    pub expected_uid_validity: Option<u32>,
}

/// Identity fixed when a request is admitted.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RequestStamp {
    pub service: ServiceStamp,
    pub account: Option<u64>,
    pub request_id: u64,
    pub client_id: u64,
    pub mailbox: Option<MailboxStamp>,
}

/// Why admitted work reached a terminal state without dispatching a mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    AuthorityClosed,
    ClientCancelled,
    QueueShutdown,
    WorkerFailed,
    ConsumerGone,
    InvalidInput,
    CounterExhausted,
}

/// A protocol command that can change remote state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StepKind {
    ImapStore,
    ImapMove,
    ImapCopy,
    ImapExpunge,
    ImapAppend,
    ImapCreate,
    ImapRename,
    ImapDelete,
    SmtpMailFrom,
    OAuthTokenExchange,
}

/// The dispatch record created before invoking one mutating protocol command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandReceipt {
    pub command_id: u64,
    pub step: StepKind,
}

/// Protocol proof retained independently from private result delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolProof {
    Acknowledged,
    Rejected,
}

/// Proof for one dispatched command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepReceipt {
    pub command: CommandReceipt,
    pub proof: ProtocolProof,
}

/// A fully known mutation result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProvenResult {
    Applied,
    NotApplied,
    NoOp,
    Partial { not_dispatched: Vec<StepKind> },
}

/// Safe terminal facts. This contains no request body, address, folder, or message data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperationOutcome {
    CancelledBeforeDispatch {
        reason: CancelReason,
    },
    Proven {
        steps: Vec<StepReceipt>,
        result: ProvenResult,
    },
    Unknown {
        proven: Vec<StepReceipt>,
        uncertain: StepKind,
    },
}

/// Safe outcome of a related mutation, such as the optional Sent-folder copy after SMTP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelatedOutcome {
    NotAttempted,
    Operation(OperationOutcome),
}

/// A terminal outcome plus an optional private compatibility payload.
#[derive(Debug)]
pub struct Completion<T> {
    pub stamp: RequestStamp,
    pub outcome: OperationOutcome,
    pub related_outcome: Option<RelatedOutcome>,
    pub payload: Option<T>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled {
    pub reason: CancelReason,
}

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "operation cancelled before dispatch: {:?}", self.reason)
    }
}

impl std::error::Error for Cancelled {}

#[derive(Default)]
struct MutationState {
    dispatched: Vec<CommandReceipt>,
    proven: Vec<StepReceipt>,
    uncertain: Option<StepKind>,
    pending: Vec<StepKind>,
    related_outcome: Option<RelatedOutcome>,
}

/// Fixed request authority and its shared mutation receipt tracker.
#[derive(Clone)]
pub struct MutationContext {
    stamp: RequestStamp,
    valid: Arc<dyn Fn() -> bool + Send + Sync>,
    cancelled: Arc<AtomicBool>,
    state: Arc<Mutex<MutationState>>,
    #[cfg(any(test, feature = "testing"))]
    before_command_hook: Arc<Mutex<Option<TestBeforeCommandHook>>>,
}

#[cfg(any(test, feature = "testing"))]
#[derive(Clone)]
struct TestBeforeCommandHook {
    step: StepKind,
    reached: Arc<std::sync::Barrier>,
    release: Arc<std::sync::Barrier>,
}

impl fmt::Debug for MutationContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MutationContext")
            .field("stamp", &self.stamp)
            .finish_non_exhaustive()
    }
}

impl MutationContext {
    pub fn new(
        stamp: RequestStamp,
        valid: Arc<dyn Fn() -> bool + Send + Sync>,
        cancelled: Arc<AtomicBool>,
    ) -> Self {
        Self {
            stamp,
            valid,
            cancelled,
            state: Arc::new(Mutex::new(MutationState::default())),
            #[cfg(any(test, feature = "testing"))]
            before_command_hook: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn fixture() -> Self {
        Self::new(
            RequestStamp {
                service: ServiceStamp {
                    generation: 1,
                    incarnation: 1,
                },
                account: None,
                request_id: 1,
                client_id: 1,
                mailbox: None,
            },
            Arc::new(|| true),
            Arc::new(AtomicBool::new(false)),
        )
    }

    pub fn stamp(&self) -> &RequestStamp {
        &self.stamp
    }

    /// A separately receipted operation under the same fixed authority and cancellation.
    pub fn fork(&self) -> Self {
        Self {
            stamp: self.stamp.clone(),
            valid: Arc::clone(&self.valid),
            cancelled: Arc::clone(&self.cancelled),
            state: Arc::new(Mutex::new(MutationState::default())),
            #[cfg(any(test, feature = "testing"))]
            before_command_hook: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn set_before_command_hook(
        &mut self,
        step: StepKind,
        reached: Arc<std::sync::Barrier>,
        release: Arc<std::sync::Barrier>,
    ) {
        *self
            .before_command_hook
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(TestBeforeCommandHook {
            step,
            reached,
            release,
        });
    }

    pub fn check_preparation(&self) -> Result<(), Cancelled> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(Cancelled {
                reason: CancelReason::ClientCancelled,
            })
        } else if !(self.valid)() {
            Err(Cancelled {
                reason: CancelReason::AuthorityClosed,
            })
        } else {
            Ok(())
        }
    }

    /// Records the steps a compound operation still intends to admit. A step leaves this list
    /// only when its gate admits it, so terminal `not_dispatched` facts are exact.
    pub fn plan_steps(&mut self, steps: impl IntoIterator<Item = StepKind>) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pending
            .extend(steps);
    }

    /// Records dispatch after the final authority check. Call this directly beside the
    /// underlying mutating protocol invocation.
    pub fn before_command(&mut self, step: StepKind) -> Result<CommandReceipt, Cancelled> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(hook) = self
            .before_command_hook
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .filter(|hook| hook.step == step)
        {
            hook.reached.wait();
            hook.release.wait();
        }
        self.check_preparation()?;
        static NEXT_COMMAND: AtomicU64 = AtomicU64::new(1);
        let command_id = NEXT_COMMAND
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .map_err(|_| Cancelled {
                reason: CancelReason::CounterExhausted,
            })?;
        let receipt = CommandReceipt { command_id, step };
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(index) = state.pending.iter().position(|pending| *pending == step) {
            state.pending.remove(index);
        }
        state.dispatched.push(receipt);
        Ok(receipt)
    }

    pub fn acknowledged(&mut self, receipt: CommandReceipt, proof: ProtocolProof) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .proven
            .push(StepReceipt {
                command: receipt,
                proof,
            });
    }

    pub fn uncertain(&mut self, receipt: CommandReceipt) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .uncertain = Some(receipt.step);
    }

    pub fn acknowledge_latest(&mut self, step: StepKind, proof: ProtocolProof) {
        let receipt = self
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .dispatched
            .iter()
            .rev()
            .find(|receipt| receipt.step == step)
            .copied();
        if let Some(receipt) = receipt {
            self.acknowledged(receipt, proof);
        }
    }

    pub fn uncertain_latest(&mut self, step: StepKind) {
        let receipt = self
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .dispatched
            .iter()
            .rev()
            .find(|receipt| receipt.step == step)
            .copied();
        if let Some(receipt) = receipt {
            self.uncertain(receipt);
        }
    }

    pub fn set_related_outcome(&mut self, outcome: RelatedOutcome) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .related_outcome = Some(outcome);
    }

    pub fn related_outcome(&self) -> Option<RelatedOutcome> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .related_outcome
            .clone()
    }

    pub fn has_uncertain(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .uncertain
            .is_some()
    }

    pub fn has_dispatched(&self) -> bool {
        !self
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .dispatched
            .is_empty()
    }

    pub fn outcome_cancelled(&self, reason: CancelReason) -> OperationOutcome {
        // Losing the responder does not turn a confirmed rejection into a partial write.
        self.outcome_failed(reason)
    }

    /// Derives a failed compound operation from its dispatch/proof ledger.
    pub fn outcome_failed(&self, reason: CancelReason) -> OperationOutcome {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(uncertain) = state.uncertain {
            return OperationOutcome::Unknown {
                proven: state.proven.clone(),
                uncertain,
            };
        }
        if let Some(command) = state
            .dispatched
            .iter()
            .find(|command| !state.proven.iter().any(|proof| proof.command == **command))
        {
            return OperationOutcome::Unknown {
                proven: state.proven.clone(),
                uncertain: command.step,
            };
        }
        if state.dispatched.is_empty() {
            return OperationOutcome::CancelledBeforeDispatch { reason };
        }
        let acknowledged = state
            .proven
            .iter()
            .any(|receipt| receipt.proof == ProtocolProof::Acknowledged);
        OperationOutcome::Proven {
            steps: state.proven.clone(),
            result: if acknowledged {
                ProvenResult::Partial {
                    not_dispatched: state.pending.clone(),
                }
            } else {
                ProvenResult::NotApplied
            },
        }
    }

    pub fn outcome_proven(&self, result: ProvenResult) -> OperationOutcome {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(uncertain) = state.uncertain {
            OperationOutcome::Unknown {
                proven: state.proven.clone(),
                uncertain,
            }
        } else {
            OperationOutcome::Proven {
                steps: state.proven.clone(),
                result,
            }
        }
    }

    pub fn outcome_partial(&self) -> OperationOutcome {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(uncertain) = state.uncertain {
            OperationOutcome::Unknown {
                proven: state.proven.clone(),
                uncertain,
            }
        } else {
            OperationOutcome::Proven {
                steps: state.proven.clone(),
                result: ProvenResult::Partial {
                    not_dispatched: state.pending.clone(),
                },
            }
        }
    }

    pub fn outcome_unknown(&self, fallback: StepKind) -> OperationOutcome {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        OperationOutcome::Unknown {
            proven: state.proven.clone(),
            uncertain: state.uncertain.unwrap_or(fallback),
        }
    }
}

/// Resolves one admitted request exactly once. Dropping it publishes a truthful fallback.
pub struct TerminalResponder<T> {
    tx: Option<std::sync::mpsc::Sender<Completion<T>>>,
    stamp: RequestStamp,
    context: MutationContext,
    fallback: CancelReason,
    include_cancelled_payload: bool,
    fallback_payload: Option<T>,
}

impl<T> fmt::Debug for TerminalResponder<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TerminalResponder")
            .field("stamp", &self.stamp)
            .finish_non_exhaustive()
    }
}

impl<T> TerminalResponder<T> {
    pub fn from_sender(
        context: MutationContext,
        tx: std::sync::mpsc::Sender<Completion<T>>,
        fallback_payload: Option<T>,
    ) -> Self {
        let stamp = context.stamp().clone();
        Self {
            tx: Some(tx),
            stamp,
            context,
            fallback: CancelReason::WorkerFailed,
            include_cancelled_payload: true,
            fallback_payload,
        }
    }

    pub fn pair(context: MutationContext) -> (Self, OperationTicket<T>) {
        let (tx, rx) = channel();
        let stamp = context.stamp().clone();
        (
            Self {
                tx: Some(tx),
                stamp: stamp.clone(),
                context,
                fallback: CancelReason::WorkerFailed,
                include_cancelled_payload: false,
                fallback_payload: None,
            },
            OperationTicket { stamp, rx },
        )
    }

    pub fn set_fallback(&mut self, fallback: CancelReason) {
        self.fallback = fallback;
    }

    pub fn resolve(mut self, outcome: OperationOutcome, payload: Option<T>) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Completion {
                stamp: self.stamp.clone(),
                outcome,
                related_outcome: self.context.related_outcome(),
                payload,
            });
        }
    }

    pub fn resolve_cancelled(mut self, outcome: OperationOutcome, compatibility_payload: T) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Completion {
                stamp: self.stamp.clone(),
                outcome,
                related_outcome: self.context.related_outcome(),
                payload: self
                    .include_cancelled_payload
                    .then_some(compatibility_payload),
            });
        }
    }

    pub fn context(&self) -> &MutationContext {
        &self.context
    }
}

impl<T> Drop for TerminalResponder<T> {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Completion {
                stamp: self.stamp.clone(),
                outcome: self.context.outcome_cancelled(self.fallback),
                related_outcome: self.context.related_outcome(),
                payload: self.fallback_payload.take(),
            });
        }
    }
}

/// The request-specific terminal receiver.
pub struct OperationTicket<T> {
    stamp: RequestStamp,
    rx: Receiver<Completion<T>>,
}

impl<T> OperationTicket<T> {
    pub fn stamp(&self) -> &RequestStamp {
        &self.stamp
    }

    pub fn recv(self) -> Result<Completion<T>, std::sync::mpsc::RecvError> {
        self.rx.recv()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<Completion<T>, RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    pub fn try_recv(&self) -> Result<Completion<T>, TryRecvError> {
        self.rx.try_recv()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responder_drop_classifies_before_and_after_dispatch() {
        let cx = MutationContext::fixture();
        let (responder, ticket) = TerminalResponder::<()>::pair(cx);
        drop(responder);
        assert!(matches!(
            ticket.recv().unwrap().outcome,
            OperationOutcome::CancelledBeforeDispatch {
                reason: CancelReason::WorkerFailed
            }
        ));

        let mut cx = MutationContext::fixture();
        let receipt = cx.before_command(StepKind::ImapStore).unwrap();
        let (responder, ticket) = TerminalResponder::<()>::pair(cx);
        drop(responder);
        assert!(matches!(
            ticket.recv().unwrap().outcome,
            OperationOutcome::Unknown {
                uncertain: StepKind::ImapStore,
                ..
            }
        ));
        let _ = receipt;
    }

    #[test]
    fn responder_drop_preserves_a_definitive_rejection() {
        let mut cx = MutationContext::fixture();
        let command = cx.before_command(StepKind::ImapStore).unwrap();
        cx.acknowledged(command, ProtocolProof::Rejected);
        let (responder, ticket) = TerminalResponder::<()>::pair(cx);
        drop(responder);
        assert_eq!(
            ticket.recv().unwrap().outcome,
            OperationOutcome::Proven {
                steps: vec![StepReceipt {
                    command,
                    proof: ProtocolProof::Rejected,
                }],
                result: ProvenResult::NotApplied,
            }
        );
    }

    #[test]
    fn responder_drop_after_mixed_proofs_preserves_pending_steps() {
        let mut cx = MutationContext::fixture();
        cx.plan_steps([
            StepKind::ImapCopy,
            StepKind::ImapStore,
            StepKind::ImapExpunge,
        ]);
        let copy = cx.before_command(StepKind::ImapCopy).unwrap();
        cx.acknowledged(copy, ProtocolProof::Acknowledged);
        let store = cx.before_command(StepKind::ImapStore).unwrap();
        cx.acknowledged(store, ProtocolProof::Rejected);
        let (responder, ticket) = TerminalResponder::<()>::pair(cx);
        drop(responder);
        assert!(matches!(
            ticket.recv().unwrap().outcome,
            OperationOutcome::Proven {
                result: ProvenResult::Partial { not_dispatched },
                ..
            } if not_dispatched == [StepKind::ImapExpunge]
        ));
    }

    #[test]
    fn proof_survives_private_payload_loss() {
        let mut cx = MutationContext::fixture();
        let receipt = cx.before_command(StepKind::ImapCopy).unwrap();
        cx.acknowledged(receipt, ProtocolProof::Acknowledged);
        let outcome = cx.outcome_proven(ProvenResult::Partial {
            not_dispatched: vec![StepKind::ImapStore, StepKind::ImapExpunge],
        });
        let (responder, ticket) = TerminalResponder::<String>::pair(cx);
        responder.resolve(outcome, None);
        let completion = ticket.recv().unwrap();
        assert!(completion.payload.is_none());
        assert!(matches!(
            completion.outcome,
            OperationOutcome::Proven {
                ref steps,
                result: ProvenResult::Partial { .. },
            } if steps == &[StepReceipt {
                command: receipt,
                proof: ProtocolProof::Acknowledged,
            }]
        ));
    }
}
