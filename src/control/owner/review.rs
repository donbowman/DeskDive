use crate::overlay::{ReviewPrompt, TrustedPresentation};

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewOrigin {
    PhysicalHud,
    PhysicalShortcut,
}

/// Evidence for one presentation of a review. Only control can mint it after
/// checking physical HUD activation or an exclusively consumed shortcut.
///
/// ```compile_fail
/// use deskdive::control::{ReviewApproval, ReviewOrigin};
/// let _ = ReviewApproval {
///     review_id: 1,
///     presentation_id: 2,
///     origin: ReviewOrigin::PhysicalHud,
/// };
/// ```
pub struct ReviewApproval {
    review_id: u64,
    presentation_id: u64,
    origin: ReviewOrigin,
    proposal: ProposalOrigin,
}

impl ReviewApproval {
    pub fn review_id(&self) -> u64 {
        self.review_id
    }

    pub fn presentation_id(&self) -> u64 {
        self.presentation_id
    }

    pub fn origin(&self) -> ReviewOrigin {
        self.origin
    }
}

pub(super) struct Pending {
    pub prompt: ReviewPrompt,
    pub update: Update,
    pub(super) pin: Option<ResolvedAction>,
    origin: ProposalOrigin,
    tool: Option<String>,
    pub(super) grant: Option<GrantLease>,
    withdrawn: bool,
}

impl Pending {
    pub(super) fn withdraw(&mut self, id: Option<&str>) -> bool {
        // A model may withdraw its own proposal. The prompt belongs to the user.
        if let Some(tool) = &self.tool
            && id.is_none_or(|id| id == tool)
        {
            self.withdrawn = true;
            return true;
        }
        false
    }

    pub(super) fn matches_withdrawal(&self, tool: &ToolCall) -> bool {
        self.origin == tool.origin && self.tool.as_ref() == Some(&tool.command_id)
    }
}

fn on_display(action: &ResolvedAction, monitors: &[crate::desktop::MonitorInfo]) -> bool {
    let inside = |(x, y)| {
        action.bounds.contains(x, y)
            && (monitors.is_empty() || monitors.iter().any(|m| m.bounds.contains(x, y)))
    };
    match action.step {
        ResolvedStep::Click { target, .. }
        | ResolvedStep::Scroll { target, .. }
        | ResolvedStep::Move(target) => inside(target.point),
        ResolvedStep::Drag { from, to } => inside(from.point) && inside(to.point),
        _ => true,
    }
}

impl Owner {
    pub(super) fn propose(
        &mut self,
        update: Update,
        mut reply: Destination,
        review_id: u64,
        deadline: Instant,
    ) {
        if !self.permits(&reply.origin) {
            self.finish_step(reply, None, Ok(self.nack("Execution authority expired")));
            return;
        }
        self.review_ctrl = false;
        self.status.state = Reviewing;
        self.status.review_id = Some(review_id);
        let original_bounds = if reply.caller.is_some() {
            self.client_observation.as_ref().or(self.last.as_ref())
        } else {
            self.last.as_ref()
        }
        .map(|o| o.bounds);
        // An overlay can outlive a session. Review numbers restart, presentations do not.
        static NEXT_PRESENTATION_ID: AtomicU64 = AtomicU64::new(1);
        let presentation_id =
            NEXT_PRESENTATION_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let prompt = ReviewPrompt {
            presentation_id,
            review_id,
            deadline,
            details: gate::details(&update),
        };
        self.pending = Some(Pending {
            prompt: prompt.clone(),
            update: update.clone(),
            pin: None,
            origin: reply.origin.clone(),
            tool: reply.tool.take(),
            grant: reply.grant.take(),
            withdrawn: false,
        });
        let mut scene = self.scene();
        let context = self.hud_context();
        let mut work = self.work();
        work.capture_request = self.target_capture(&reply);
        self.job = Some(Box::pin(async move {
            let result = async {
                work.wait(work.desktop.release_all_inputs()).await?;
                let frame = work.capture(work.capture_request.clone()).await?;
                scene.bounds = source_bounds(&work.capture_request, &frame).unwrap_or(frame.bounds);
                let pin = match update {
                    Update::Ready(Action::Wait(delay)) => ResolvedAction::wait(&frame, delay),
                    _ => {
                        work.resolve(&update, &frame, original_bounds.unwrap_or(frame.bounds))
                            .await?
                    }
                };
                if !on_display(&pin, &frame.monitors) {
                    return Err(ControlError::InvalidRequest(
                        "Target outside captured display".into(),
                    ));
                }
                let preview = pin.preview();
                work.wait(work.overlay.present_trusted(
                    scene,
                    context,
                    TrustedPresentation::DesktopReview { prompt, preview },
                ))
                .await?;
                Ok(pin)
            }
            .await;
            (work, Completion::Proposed(reply, result))
        }));
    }

    pub(super) async fn cancel_review(&mut self, id: u64) -> Result<(), ControlError> {
        if self.status.review_id != Some(id) {
            return Err(ControlError::InvalidRequest("No matching review".into()));
        }
        self.interrupt(Paused).await
    }

    pub(super) fn finish_review(
        &mut self,
        approval: ReviewApproval,
        reply: Option<Destination>,
        result: Result<ResultMsg, ControlError>,
    ) {
        self.finalize_active_step(&result);
        let outcome_result = result.map_err(Arc::new);
        // The original submitter has already received its Nack. The brain and
        // instant command consume the same message as an unreviewed action.
        let mut message = match &outcome_result {
            Ok(message) => message.clone(),
            Err(error) => ResultMsg::Failed(error.to_string()),
        };
        if let Some(mut run) = self.block.take()
            && let std::ops::ControlFlow::Break(block_msg) =
                run.advance(Ok(message.clone()), self.status.state)
        {
            message = block_msg;
        }
        if let Some(reply) = reply {
            self.respond(reply, Ok(message));
        }
        let _ = self.outcomes.send((approval.review_id(), outcome_result));
    }

    async fn refuse_withdrawn(&mut self, approval: ReviewApproval) {
        let _ = self.interrupt(Paused).await;
        self.finish_review(
            approval,
            None,
            Ok(ResultMsg::Failed(
                "Tool call cancelled before confirmation".into(),
            )),
        );
    }

    pub(super) async fn activate_review(&mut self, id: u64, origin: ReviewOrigin) {
        if origin == ReviewOrigin::PhysicalShortcut
            && !self.desktop.capabilities().keyboard_confirmation
        {
            self.report_error("Keyboard confirmation unavailable. Click Confirm on the desktop.");
            return;
        }
        let Some(pending) = self.pending.as_ref().filter(|pending| {
            pending.prompt.review_id == id
                && Instant::now() < pending.prompt.deadline
                && self.permits(&pending.origin)
                && self.intervention_available()
        }) else {
            let _ = self.outcomes.send((
                id,
                Err(Arc::new(ControlError::InvalidRequest(
                    "No matching review".into(),
                ))),
            ));
            return;
        };
        // The first eligible activation owns recheck. Cancel remains independent.
        if self.job.is_some() {
            return;
        }
        let approval = ReviewApproval {
            review_id: id,
            presentation_id: pending.prompt.presentation_id,
            origin,
            proposal: pending.origin.clone(),
        };
        if pending.withdrawn {
            self.refuse_withdrawn(approval).await;
            return;
        }
        let Some(pin) = pending.pin.clone() else {
            return;
        };
        let baseline = (pin.observation_id, pin.bounds);
        let mut work = self.work();
        let mut scene = self.scene();
        scene.pill = PillState::Running;
        let context = self.hud_context();
        self.job = Some(Box::pin(async move {
            let result = async {
                let Some(before) = work
                    .last
                    .clone()
                    .filter(|o| (o.observation_id, o.bounds) == baseline)
                else {
                    return Ok(Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into()));
                };
                let after = work.capture(work.capture_request.clone()).await?;
                if !on_display(&pin, &after.monitors) {
                    return Ok(Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into()));
                }
                let gate = gate::recheck(&before, &after);
                if gate == Gate::Allow {
                    work.wait(work.overlay.present_hud(scene, context)).await?;
                }
                Ok(gate)
            }
            .await;
            (work, Completion::Rechecked(approval, result))
        }));
    }

    pub(super) async fn rechecked(
        &mut self,
        approval: ReviewApproval,
        result: Result<Gate, ControlError>,
    ) {
        let pending = self
            .pending
            .take()
            .expect("recheck belongs to active review");
        // A withdrawal can also arrive during the asynchronous screen capture.
        if pending.withdrawn {
            self.refuse_withdrawn(approval).await;
            return;
        }
        let reply = Destination {
            tool: pending.tool,
            grant: pending.grant,
            ..Destination::new(pending.origin)
        };
        self.status.review_id = None;
        let pin = pending
            .pin
            .expect("only a presented review can be approved");
        let result = match result {
            Ok(Gate::Allow)
                if self.permits(&approval.proposal)
                    && approval.proposal == reply.origin
                    && self.intervention_available()
                    && approval.presentation_id() == pending.prompt.presentation_id
                    && Instant::now() < pending.prompt.deadline =>
            {
                self.status.state = Running;
                self.execute(pending.update, reply, Some((approval, pin)));
                return;
            }
            Ok(Gate::Block(reason)) => Ok(ResultMsg::Failed(reason)),
            Ok(_) => Ok(ResultMsg::Failed("Review expired".into())),
            Err(err) => Err(err),
        };
        let _ = self.interrupt(Paused).await;
        self.finish_review(approval, Some(reply), result);
    }
}
