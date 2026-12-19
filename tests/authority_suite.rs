#[path = "control_support.rs"]
pub mod support;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use deskdive::{
    config::MemoryStore,
    control::*,
    desktop::*,
    frame::FrameDelivery,
    models::{
        brain::{PromptEpoch, history::EpochId},
        *,
    },
    overlay::{OverlayEvent, ReviewActivation},
    telemetry::{
        TelemetryEvent, TelemetrySink,
        history::{HistoryAction, HistoryDescriptor, HistoryDisposition},
    },
};
use futures::{
    StreamExt,
    future::BoxFuture,
    stream::{self, BoxStream},
};
use support::{Harness, config, envelope, query_click};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;

fn models(io: &Arc<Harness>) -> ModelBundle {
    ModelBundle {
        decider: Arc::new(NoopDecider),
        speech: io.clone(),
        brain: io.clone(),
        motor: io.clone(),
        verify: io.clone(),
        capabilities: io.capabilities,
    }
}

async fn wait_for(state: SessionState, owner: &ControlHandle) -> ControlStatus {
    timeout(Duration::from_secs(3), async {
        loop {
            let status = owner.status().await.unwrap();
            if status.state == state {
                break status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

fn text(value: &str) -> Update {
    Update::Ready(Action::Text(value.into()))
}

#[tokio::test]
async fn epoch_12_physical_takeover_permanently_rejects_delayed_proposal_in_epoch_13() {
    let io = Arc::new(Harness::default());
    let owner = io.start().await;
    for _ in 1..12 {
        owner.pause().await.unwrap();
        owner.resume().await.unwrap();
    }
    let lease = owner
        .acquire_grant(GrantOwner::Cli, None)
        .await
        .unwrap()
        .unwrap();
    for turn in 0..2 {
        owner.command("describe this window".into()).await.unwrap();
        io.brains.lock().unwrap()[turn]
            .1
            .unbounded_send(BrainEvent::Finished)
            .unwrap();
        let idle = wait_for(SessionState::Ready, &owner).await;
        assert_eq!(idle.execution_epoch, ExecutionEpoch(12));
        assert_eq!(idle.grant_owner, Some(GrantOwner::Cli));
    }
    owner.command("look for the file".into()).await.unwrap();
    let old = envelope(&owner.status().await.unwrap());
    let (ctx, stream) = io.brains.lock().unwrap().last().unwrap().clone();
    io.physical(InputKind::Motion { dx: 40., dy: 0. });
    let paused = wait_for(SessionState::Paused, &owner).await;
    assert!(ctx.cancellation_token.is_cancelled());
    assert_eq!(paused.execution_epoch, ExecutionEpoch(13));
    assert_eq!(paused.grant_owner, None);
    assert!(owner.command("ordinary prompt".into()).await.is_err());
    owner.resume().await.unwrap();
    let renewed = owner
        .acquire_grant(GrantOwner::Cli, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(renewed.epoch, ExecutionEpoch(13));
    assert_ne!(lease.id, renewed.id);
    assert!(
        stream
            .unbounded_send(BrainEvent::Update {
                envelope: old.clone(),
                update: text("late")
            })
            .is_err()
    );
    assert!(matches!(
        owner.submit(old, text("late")).await.unwrap(),
        ResultMsg::Nack { .. }
    ));
    assert!(io.applied.lock().unwrap().is_empty());
    owner.release_grant(renewed.id).await.unwrap();
    let fresh = envelope(&owner.status().await.unwrap());
    assert!(matches!(
        owner
            .submit_with_owner(GrantOwner::Mcp, fresh, text("fresh"))
            .await
            .unwrap(),
        ResultMsg::Executed { .. }
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[test]
fn epoch_is_independent_of_conversation_and_grant_expiry() {
    let mut auth = Authority::new();
    let now = Instant::now();
    for _ in 1..12 {
        auth.revoke();
        auth.reactivate();
    }
    let mut proposal = ProposalOrigin {
        session_id: "warm".into(),
        generation_id: 7,
        turn_id: 1,
        epoch: auth.epoch(),
    };
    let old = auth
        .acquire(GrantOwner::Cli, Some(Duration::from_secs(1)), now)
        .unwrap();
    assert!(auth.permits(&proposal));
    proposal.turn_id += 1;
    assert!(auth.permits(&proposal));
    let fresh = auth
        .acquire(GrantOwner::Mcp, None, now + Duration::from_secs(1))
        .unwrap();
    assert!(!auth.release(old.id));
    assert_eq!(auth.current_owner(), Some(GrantOwner::Mcp));
    assert_eq!(auth.revoke(), ExecutionEpoch(13));
    assert!(!auth.permits(&proposal));
    auth.reactivate();
    let next = auth.acquire(GrantOwner::Mcp, None, now).unwrap();
    assert!(!auth.release(fresh.id));
    assert!(!auth.permits(&proposal));
    assert!(auth.permits(&ProposalOrigin {
        epoch: next.epoch,
        ..proposal
    }));
    assert!(auth.release(next.id));
}

#[tokio::test]
async fn old_confirmation_cannot_spend_the_new_review_grant() {
    let io = Arc::new(Harness::default());
    let owner = io.start().await;
    let open_review = || async {
        let status = owner.status().await.unwrap();
        let delete = Update::Ready(Action::Key {
            chord: vec!["Delete".into()],
        });
        assert!(matches!(
            owner
                .submit_with_owner(GrantOwner::Mcp, envelope(&status), delete)
                .await
                .unwrap(),
            ResultMsg::Nack { .. }
        ));
        assert_eq!(
            owner.status().await.unwrap().grant_owner,
            Some(GrantOwner::Mcp)
        );
        io.last_review()
    };
    let old = open_review().await;
    io.physical(InputKind::Key {
        key: "Escape".into(),
        pressed: true,
    });
    wait_for(SessionState::Paused, &owner).await;
    owner.resume().await.unwrap();
    let fresh = open_review().await;
    assert_ne!(old.presentation_id, fresh.presentation_id);
    io.hud.push(OverlayEvent::ConfirmClicked(ReviewActivation {
        review_id: fresh.review_id,
        presentation_id: old.presentation_id,
        verified_origin: true,
    }));
    let waiting = owner.status().await.unwrap();
    assert_eq!(waiting.review_id, Some(fresh.review_id));
    assert!(io.applied.lock().unwrap().is_empty());
    let mut outcomes = owner.review_outcomes();
    io.confirm(fresh.review_id);
    assert!(outcomes.recv().await.unwrap().1.is_ok());
    assert_eq!(
        wait_for(SessionState::Ready, &owner).await.grant_owner,
        None
    );
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn ordinary_commands_and_grants_cannot_reactivate_blocked_states() {
    let io = Arc::new(Harness::default());
    let owner = io.start().await;
    for state in [
        SessionState::Paused,
        SessionState::Terminated,
        SessionState::Editing,
    ] {
        match state {
            SessionState::Paused => owner.pause().await.unwrap(),
            SessionState::Terminated => owner.stop().await.unwrap(),
            _ => owner.begin_edit().await.unwrap(),
        }
        let before = owner.status().await.unwrap();
        assert!(
            matches!(owner.command("type hello".into()).await, Err(ControlError::Blocked(s)) if s == state)
        );
        assert!(
            matches!(owner.acquire_grant(GrantOwner::Cli, None).await, Err(ControlError::Blocked(s)) if s == state)
        );
        assert!(
            matches!(owner.submit_with_owner(GrantOwner::Mcp, envelope(&before), text("hello")).await, Err(ControlError::Blocked(s)) if s == state)
        );
        assert_eq!(owner.status().await.unwrap().state, state);
        owner.resume().await.unwrap();
        assert_eq!(
            owner.status().await.unwrap().execution_epoch,
            before.execution_epoch
        );
    }
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.brains.lock().unwrap().is_empty());
}

struct Monitored {
    desktop: FakeDesktop,
    caps: Capabilities,
    eof: AtomicBool,
}

impl DesktopBackend for Monitored {
    fn capabilities(&self) -> Capabilities {
        self.caps
    }
    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        if self.eof.swap(false, Ordering::Relaxed) {
            stream::empty().boxed()
        } else {
            self.desktop.events()
        }
    }
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.desktop.observe(request)
    }
    fn apply(
        &self,
        id: u64,
        action: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.desktop.apply(id, action, token)
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.desktop.release_all_inputs()
    }
}

#[tokio::test]
async fn monitor_eof_needs_reconnection_physical_proof_then_resume() {
    let io = Arc::new(Harness::default());
    let desktop = FakeDesktop::new();
    let backend = Arc::new(Monitored {
        caps: desktop.capabilities(),
        desktop: desktop.clone(),
        eof: true.into(),
    });
    let owner = start_control(config(), backend, io.clone(), None, models(&io))
        .await
        .unwrap();
    let paused = wait_for(SessionState::Paused, &owner).await;
    assert!(owner.resume().await.is_err());
    owner.reconnect_monitor().await.unwrap();
    let motion = InputKind::Motion { dx: 1., dy: 0. };
    desktop.inject_synthetic(motion.clone());
    assert!(owner.resume().await.is_err());
    desktop.inject_physical(motion);
    assert_eq!(owner.status().await.unwrap().state, SessionState::Paused);
    owner.resume().await.unwrap();
    assert_eq!(
        owner.status().await.unwrap().execution_epoch,
        paused.execution_epoch
    );
    assert!(desktop.recorded().is_empty());
}

#[tokio::test]
async fn intervention_capability_and_live_input_monitor_are_independent_prerequisites() {
    for no_source in [false, true] {
        let io = Arc::new(Harness::default());
        let desktop = FakeDesktop::new();
        let mut caps = desktop.capabilities();
        if no_source {
            caps.intervention = None
        } else {
            caps.physical_input_monitoring = false
        }
        let backend = Arc::new(Monitored {
            desktop: desktop.clone(),
            caps,
            eof: false.into(),
        });
        let owner = start_control(config(), backend, io.clone(), None, models(&io))
            .await
            .unwrap();
        for update in [text("hello"), query_click("Delete")] {
            let status = owner.status().await.unwrap();
            assert!(matches!(
                owner.submit(envelope(&status), update).await,
                Err(ControlError::Desktop(DesktopError::Unavailable(_)))
            ));
        }
        assert!(io.goals.lock().unwrap().is_empty());
        assert!(desktop.recorded().is_empty());
        owner
            .set_execution_mode(ExecutionMode::DryRun)
            .await
            .unwrap();
        let status = owner.status().await.unwrap();
        assert!(matches!(
            owner
                .submit(envelope(&status), text("preview"))
                .await
                .unwrap(),
            ResultMsg::Planned { .. }
        ));
        assert!(desktop.recorded().is_empty());
    }
}

#[tokio::test]
async fn paused_reload_retains_the_snapshot_until_the_next_dialogue() {
    const CHILD: &str = "DESKDIVE_CONTROL_MEMORY_HOME";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .env("HOME", root.path())
                .env("USERPROFILE", root.path())
                .env(CHILD, root.path())
                .args([
                    "--exact",
                    "paused_reload_retains_the_snapshot_until_the_next_dialogue",
                    "--test-threads=1",
                    "-q"
                ])
                .status()
                .unwrap()
                .success()
        );
        return;
    }
    let home = std::env::home_dir().unwrap();
    assert_eq!(home.as_os_str(), std::env::var_os(CHILD).unwrap());
    let io = Arc::new(Harness::default());
    let mut cfg = config();
    cfg.memory.enabled = true;
    let store = MemoryStore::new(
        deskdive::config::default_config_dir().unwrap(),
        &cfg.memory.profile,
    )
    .unwrap();
    let owner = io.start_with_config(cfg).await;
    owner.pause().await.unwrap();
    let snapshot = store
        .replace(store.load().unwrap().revision, "captured while paused")
        .unwrap();
    owner.reload_memory().await.unwrap();
    store
        .replace(snapshot.revision, "later disk change")
        .unwrap();
    assert!(io.brains.lock().unwrap().is_empty());
    assert_eq!(owner.status().await.unwrap().state, SessionState::Paused);
    owner.resume().await.unwrap();
    owner.command("describe the screen".into()).await.unwrap();
    let brains = io.brains.lock().unwrap();
    assert_eq!(brains[0].0.memory.snapshot.as_ref(), Some(&snapshot));
}

struct Records(mpsc::UnboundedSender<TelemetryEvent>);
impl TelemetrySink for Records {
    fn record(&self, event: TelemetryEvent) -> std::io::Result<()> {
        self.0.send(event).map_err(std::io::Error::other)
    }
}

fn telemetry() -> (ControlRuntime, mpsc::UnboundedReceiver<TelemetryEvent>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        ControlRuntime {
            telemetry: Some((Arc::new(Records(tx)), "local".into(), "fixture".into())),
            ..Default::default()
        },
        rx,
    )
}

#[tokio::test]
async fn external_turn_settles_ready_or_listening_and_records_monitor_local_geometry() {
    let display = |id: &str, x| MonitorInfo {
        id: id.into(),
        primary: x == 0,
        scale_factor: 1.,
        work_area: None,
        bounds: Rect {
            x,
            y: 0,
            width: 101,
            height: 101,
        },
    };
    for listening in [false, true] {
        let io = Arc::new(Harness {
            capabilities: ModelCapabilities {
                speech_input: listening,
                ..Default::default()
            },
            ..Default::default()
        });
        // Enumeration order differs from the display ordering used by replay.
        let desktop = Arc::new(
            FakeDesktop::with_monitors(vec![display("main", 0), display("left", -101)]).unwrap(),
        );
        let (runtime, mut events) = telemetry();
        let owner = ControlHandle::start_with_runtime(
            ControlConfig {
                pacing: ActionPacing::Fast,
                ..config()
            },
            desktop.clone(),
            io.clone(),
            Some(io.clone()),
            models(&io),
            runtime,
        )
        .await
        .unwrap();
        let idle = if listening {
            SessionState::Listening
        } else {
            SessionState::Ready
        };
        for (action, update) in [
            (HistoryAction::Click, query_click("File")),
            (
                HistoryAction::Scroll,
                Update::Ready(Action::Scroll {
                    target: Target::Query("List".into()),
                    delta: 1,
                }),
            ),
            (
                HistoryAction::Drag,
                Update::Ready(Action::Drag {
                    from: Target::Point(NormPoint { x: 0., y: 0. }),
                    to: Target::Query("Folder".into()),
                }),
            ),
        ] {
            owner
                .observe(CaptureRequest {
                    monitor_id: Some("main".into()),
                    max_size: Some((32, 32)),
                    region: None,
                })
                .await
                .unwrap();
            let status = owner.status().await.unwrap();
            let result = owner
                .submit_with_owner(GrantOwner::Mcp, envelope(&status), update)
                .await
                .unwrap();
            assert!(matches!(result, ResultMsg::Verified(_)));
            let after = owner.status().await.unwrap();
            assert_eq!(after.state, idle);
            assert_eq!(after.grant_owner, None);
            assert_eq!(after.execution_epoch, status.execution_epoch);
            let TelemetryEvent::History(record) = timeout(Duration::from_secs(2), events.recv())
                .await
                .unwrap()
                .unwrap()
            else {
                panic!("missing turn history")
            };
            assert_eq!(record.state, idle);
            let [step] = record.steps.steps() else {
                panic!("expected one action")
            };
            assert_eq!(step.action, action);
            assert_eq!(step.display_ref, 1);
            assert_eq!(step.disposition, HistoryDisposition::Verified);
            match (action, step.descriptor) {
                (HistoryAction::Drag, HistoryDescriptor::Vector { from, to }) => {
                    let union = Rect {
                        x: -101,
                        y: 0,
                        width: 202,
                        height: 101,
                    };
                    assert_eq!(NormPoint::from(from).to_pixel(union).unwrap(), (0, 0));
                    assert_eq!(NormPoint::from(to).to_pixel(union).unwrap(), (25, 75));
                }
                (HistoryAction::Click | HistoryAction::Scroll, HistoryDescriptor::Point(point)) => {
                    assert_eq!(NormPoint::from(point), NormPoint { x: 0.25, y: 0.75 });
                }
                _ => panic!("wrong recorded geometry"),
            }
        }
    }
}

struct OfflineVerifier;
impl Verify for OfflineVerifier {
    fn assess(&self, _: Ctx, _: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
        Box::pin(async { Err(ModelError::Transport("offline".into())) })
    }
}

#[tokio::test]
async fn lost_verification_preserves_the_receipt_and_caps_repeated_failures_per_turn() {
    let io = Arc::new(Harness::default());
    let owner = start_control(
        config(),
        io.clone(),
        io.clone(),
        None,
        ModelBundle {
            verify: Arc::new(OfflineVerifier),
            ..models(&io)
        },
    )
    .await
    .unwrap();
    let before = owner.observe(Default::default()).await.unwrap();
    let status = owner.status().await.unwrap();
    let result = owner
        .submit(envelope(&status), query_click("File"))
        .await
        .unwrap();
    assert!(
        matches!(result, ResultMsg::AppliedUnverified { receipt, reason } if receipt.observation_id == before.observation_id && reason.contains("offline"))
    );
    assert_eq!(io.applied.lock().unwrap().len(), 1);

    owner.command("open the file".into()).await.unwrap();
    let brain = io.brains.lock().unwrap()[0].1.clone();
    for i in 0..4 {
        io.pixel.store(40 + i * 40, Ordering::Relaxed);
        let status = owner.status().await.unwrap();
        if status.state == SessionState::Paused {
            break;
        }
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: envelope(&status),
                update: query_click(&format!("file {i}")),
            })
            .unwrap();
        timeout(Duration::from_secs(2), async {
            while io.applied.lock().unwrap().len() < i as usize + 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    wait_for(SessionState::Paused, &owner).await;
    assert_eq!(io.applied.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn telemetry_counts_only_acknowledged_skips_and_bypassed_risk_calls() {
    let io = Arc::new(Harness::default());
    let (runtime, mut records) = telemetry();
    let owner = ControlHandle::start_with_runtime(
        config(),
        io.clone(),
        io.clone(),
        None,
        models(&io),
        runtime,
    )
    .await
    .unwrap();
    owner.command("review a change".into()).await.unwrap();
    let brain = io.brains.lock().unwrap()[0].1.clone();
    let epoch = PromptEpoch {
        connection_id: ConnectionId(2),
        prompt_epoch: EpochId(1),
    };
    let first = owner.status().await.unwrap();
    brain
        .unbounded_send(BrainEvent::EpochStarted {
            connection_id: epoch.connection_id,
            prompt_epoch: epoch.prompt_epoch,
        })
        .unwrap();
    let sent = first.observation_id.unwrap();
    brain
        .unbounded_send(BrainEvent::FrameDelivery {
            epoch,
            delivery: FrameDelivery::Sent(sent),
        })
        .unwrap();
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&first),
            update: Update::Ready(Action::Key {
                chord: vec!["Enter".into()],
            }),
        })
        .unwrap();
    let review = wait_for(SessionState::Reviewing, &owner).await;
    let mut results = owner.review_outcomes();
    io.confirm(review.review_id.unwrap());
    assert!(results.recv().await.unwrap().1.is_ok());
    let id = owner.status().await.unwrap().observation_id.unwrap();
    assert_ne!(id, sent);
    for last_sent_observation_id in [sent + 100, sent, sent] {
        brain
            .unbounded_send(BrainEvent::FrameDelivery {
                epoch,
                delivery: FrameDelivery::Unchanged {
                    observation_id: id,
                    last_sent_observation_id,
                },
            })
            .unwrap();
    }
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    let TelemetryEvent::Usage(usage) = timeout(Duration::from_secs(2), records.recv())
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("missing usage")
    };
    assert_eq!(usage.bytes_avoided, 64 * 48 * 4);
    assert_eq!(usage.decider_calls_saved, 1);
}
