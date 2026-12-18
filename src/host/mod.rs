pub mod ipc;
pub mod local;

pub use ipc::IpcHost;
pub use local::LocalHost;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    control::{
        BlockOutcome, ControlError, ControlStatus, Envelope, GrantOwner, ResultMsg,
        SessionResetOutcome, SessionState, Update, blocked,
    },
    desktop::{CaptureRequest, MonitorInfo, PointerState, Rect, WindowInfo},
    models::Verdict,
};

pub const IPC_PROTOCOL_VERSION: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReviewId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
    Busy(GrantOwner),
    Blocked(SessionState),
    Nack {
        reason: String,
        current_generation: u64,
        current_revision: u64,
    },
    Failed(String),
    Invalid(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned_steps: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionReceipt {
    pub observation_id: u64,
    pub queued_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grounding_ms: Option<u64>,
    pub execution_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Assessment {
    NotRequested,
    Evidence(Verdict),
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionOutcome {
    Rejected(Rejection),
    Reviewing(ReviewId),
    Planned(Plan),
    Applied {
        receipt: ExecutionReceipt,
        verification: Assessment,
    },
    Block(BlockOutcome),
}

impl SubmissionOutcome {
    pub fn from_result(msg: ResultMsg, pending_review: Option<u64>, state: SessionState) -> Self {
        match msg {
            ResultMsg::Executed {
                receipt,
                timings,
                message,
            } => Self::Applied {
                receipt: ExecutionReceipt {
                    observation_id: receipt.observation_id,
                    queued_ms: timings.queued.as_millis() as u64,
                    grounding_ms: timings.grounding.map(|d| d.as_millis() as u64),
                    execution_ms: timings.execution.as_millis() as u64,
                    message,
                },
                verification: Assessment::NotRequested,
            },
            ResultMsg::Verified(ev) => Self::Applied {
                receipt: ExecutionReceipt {
                    observation_id: ev.observation_id,
                    queued_ms: 0,
                    grounding_ms: None,
                    execution_ms: ev.elapsed.as_millis() as u64,
                    message: None,
                },
                verification: Assessment::Evidence(ev.verdict),
            },
            ResultMsg::AppliedUnverified { receipt, reason } => Self::Applied {
                receipt: ExecutionReceipt {
                    observation_id: receipt.observation_id,
                    queued_ms: 0,
                    grounding_ms: None,
                    execution_ms: receipt
                        .completed_at
                        .saturating_duration_since(receipt.started_at)
                        .as_millis() as u64,
                    message: None,
                },
                verification: Assessment::Unavailable(reason),
            },
            ResultMsg::Planned {
                observation_id,
                preview,
            } => Self::Planned(Plan {
                observation_id: Some(observation_id),
                planned_steps: None,
                label: preview.and_then(|p| p.label),
            }),
            ResultMsg::Block(outcome) => Self::Block(outcome),
            ResultMsg::Failed(reason) => Self::Rejected(Rejection::Failed(reason)),
            ResultMsg::Nack {
                reason,
                current_generation,
                current_revision,
            } => {
                if let Some(id) = pending_review {
                    Self::Reviewing(ReviewId(id))
                } else if blocked(state) {
                    Self::Rejected(Rejection::Blocked(state))
                } else {
                    Self::Rejected(Rejection::Nack {
                        reason,
                        current_generation,
                        current_revision,
                    })
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostObservation {
    pub observation_id: u64,
    pub bounds: Rect,
    pub image: Vec<u8>,
    #[serde(default)]
    pub monitors: Vec<MonitorInfo>,
    #[serde(default)]
    pub active_window: Option<WindowInfo>,
    #[serde(default)]
    pub pointer: Option<PointerState>,
}

#[derive(Debug, Error)]
pub enum HostError {
    #[error("Control busy (owned by {0:?})")]
    Busy(GrantOwner),
    #[error("Action blocked by session state ({0:?})")]
    Blocked(SessionState),
    #[error("IPC protocol mismatch: {0}")]
    ProtocolMismatch(String),
    #[error("Invalid request: {0}")]
    Invalid(String),
    #[error("Host unavailable: {0}")]
    Unavailable(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Control(#[from] ControlError),
}

pub trait Host: Send + Sync {
    fn status(&self) -> BoxFuture<'_, Result<ControlStatus, HostError>>;
    fn observe(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
    ) -> BoxFuture<'_, Result<HostObservation, HostError>>;
    fn submit(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
    ) -> BoxFuture<'_, Result<SubmissionOutcome, HostError>>;
    fn pause(&self) -> BoxFuture<'_, Result<(), HostError>>;
    fn resume(&self) -> BoxFuture<'_, Result<(), HostError>>;
    fn stop(&self) -> BoxFuture<'_, Result<(), HostError>>;
    fn reset_session(&self) -> BoxFuture<'_, Result<SessionResetOutcome, HostError>>;
}
