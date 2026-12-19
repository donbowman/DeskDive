use std::{io, sync::Arc};

use futures::{TryFutureExt, future::BoxFuture};

use super::{Host, HostError, HostObservation, IPC_PROTOCOL_VERSION, SubmissionOutcome};
use crate::{
    control::{
        Action, CommandOutcome, ControlStatus, Envelope, GrantOwner, SessionResetOutcome, Update,
    },
    daemon::{DaemonIpc, IpcRequest, IpcResponse},
    desktop::{CaptureRequest, Rect},
};

#[derive(Clone)]
pub struct IpcHost {
    ipc: Arc<dyn DaemonIpc>,
}

impl IpcHost {
    pub fn new(ipc: Arc<dyn DaemonIpc>) -> Self {
        Self { ipc }
    }

    /// Only an absent listener permits starting a standalone owner.
    pub async fn attach(ipc: Arc<dyn DaemonIpc>) -> Result<Option<Self>, HostError> {
        let host = Self::new(ipc);
        match host.status().await {
            Ok(_) => Ok(Some(host)),
            Err(HostError::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    async fn require_capture_regions(&self) -> Result<(), HostError> {
        match self.request(IpcRequest::Status).await? {
            IpcResponse::Status(status) => {
                if status
                    .instance
                    .as_ref()
                    .is_none_or(|i| i.protocol_version != IPC_PROTOCOL_VERSION)
                {
                    return Err(HostError::ProtocolMismatch(format!(
                        "Upgrade daemon to IPC v{IPC_PROTOCOL_VERSION}"
                    )));
                }
                if !status.capture_regions {
                    return Err(HostError::ProtocolMismatch(
                        "Normalized capture regions require a newer daemon; restart or upgrade deskdive"
                            .into(),
                    ));
                }
                Ok(())
            }
            _ => Err(HostError::Unavailable(
                "Unexpected IPC status response".into(),
            )),
        }
    }

    async fn request(&self, request: IpcRequest) -> Result<IpcResponse, HostError> {
        let response = self.ipc.request(request).await.map_err(|e| {
            if e.kind() == io::ErrorKind::TimedOut {
                HostError::Unavailable(
                    "IPC request timed out. Outcome unknown. Check status before retrying.".into(),
                )
            } else {
                HostError::Io(e)
            }
        })?;
        match response {
            IpcResponse::Busy { owner } => Err(HostError::Busy(owner)),
            IpcResponse::Error { code, message } => Err(match code.as_str() {
                "protocol_mismatch" => HostError::ProtocolMismatch(message),
                "invalid_request" | "invalid_data" => HostError::Invalid(message),
                "blocked" => {
                    // A read-only status query is safe even after a failed mutation.
                    match self.ipc.request(IpcRequest::Status).await? {
                        IpcResponse::Status(status) => HostError::Blocked(status.session.state),
                        _ => HostError::Unavailable(message),
                    }
                }
                _ => HostError::Unavailable(message),
            }),
            reply => Ok(reply),
        }
    }

    /// Session controls and older v2 daemons only acknowledge acceptance.
    pub async fn command(&self, request: IpcRequest) -> Result<Option<CommandOutcome>, HostError> {
        if !matches!(
            request,
            IpcRequest::Prompt { .. } | IpcRequest::Pause | IpcRequest::Resume | IpcRequest::Stop
        ) {
            return Err(HostError::Invalid("Expected session command".into()));
        }
        match self.request(request).await? {
            IpcResponse::CommandOutcome(outcome) => Ok(Some(outcome)),
            IpcResponse::Accepted => Ok(None),
            _ => Err(HostError::Unavailable(
                "Unexpected IPC command response".into(),
            )),
        }
    }
}

impl Host for IpcHost {
    fn status(&self) -> BoxFuture<'_, Result<ControlStatus, HostError>> {
        Box::pin(async move {
            match self.request(IpcRequest::Status).await? {
                IpcResponse::Status(status) => {
                    if status
                        .instance
                        .is_none_or(|i| i.protocol_version != IPC_PROTOCOL_VERSION)
                    {
                        return Err(HostError::ProtocolMismatch(format!(
                            "Upgrade daemon to IPC v{IPC_PROTOCOL_VERSION}"
                        )));
                    }
                    Ok(status.session)
                }
                _ => Err(HostError::Unavailable(
                    "Unexpected IPC status response".into(),
                )),
            }
        })
    }

    fn observe(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
    ) -> BoxFuture<'_, Result<HostObservation, HostError>> {
        Box::pin(async move {
            if request.region.is_some() {
                self.require_capture_regions().await?;
            }
            let req = match roi {
                Some(roi) => IpcRequest::ObserveRoi { request, roi },
                None => IpcRequest::Observe(request),
            };
            match self.request(req).await? {
                IpcResponse::Observation {
                    observation_id,
                    bounds,
                    image,
                    monitors,
                    active_window,
                    pointer,
                } => Ok(HostObservation {
                    observation_id,
                    bounds,
                    image,
                    monitors,
                    active_window,
                    pointer,
                }),
                _ => Err(HostError::Unavailable(
                    "Unexpected IPC observation response".into(),
                )),
            }
        })
    }

    fn submit(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
    ) -> BoxFuture<'_, Result<SubmissionOutcome, HostError>> {
        Box::pin(async move {
            if matches!(
                update,
                Update::Ready(Action::Inspect {
                    region: Some(_),
                    ..
                })
            ) {
                self.require_capture_regions().await?;
            }
            match self
                .request(IpcRequest::Submit {
                    envelope,
                    update,
                    owner,
                })
                .await?
            {
                IpcResponse::Submitted(outcome) => Ok(outcome),
                _ => Err(HostError::ProtocolMismatch(
                    "Expected a typed IPC v2 submission outcome".into(),
                )),
            }
        })
    }

    fn pause(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(self.command(IpcRequest::Pause).map_ok(drop))
    }

    fn resume(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(self.command(IpcRequest::Resume).map_ok(drop))
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(self.command(IpcRequest::Stop).map_ok(drop))
    }

    fn reset_session(&self) -> BoxFuture<'_, Result<SessionResetOutcome, HostError>> {
        Box::pin(async move {
            match self.request(IpcRequest::ResetSession).await? {
                IpcResponse::Reset(outcome) => Ok(outcome),
                _ => Err(HostError::Unavailable(
                    "Unexpected IPC reset response".into(),
                )),
            }
        })
    }
}
