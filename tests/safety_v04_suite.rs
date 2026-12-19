#[path = "control_support.rs"]
pub mod support;

use deskdive::{
    control::*,
    desktop::*,
    models::{decider::Decision, *},
    overlay::{OverlayEvent, PillState},
    ui_copy::ERR_DRIFT_CANCELLED,
};
use futures::{StreamExt, channel::mpsc, future::BoxFuture, stream::BoxStream};
use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};
use support::{Harness, config, envelope};
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

type Monitor = mpsc::UnboundedReceiver<Result<InputEvent, DesktopError>>;

#[derive(Default)]
struct Desktop {
    io: Arc<Harness>,
    monitors: Mutex<Vec<Monitor>>,
    requests: Mutex<Vec<CaptureRequest>>,
    bounds_queue: Mutex<std::collections::VecDeque<Rect>>,
    display_layout: Mutex<Vec<MonitorInfo>>,
    focus: Option<(&'static str, &'static str, Option<bool>)>,
    keyboard: bool,
}

impl DesktopBackend for Desktop {
    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.monitors
            .lock()
            .unwrap()
            .pop()
            .map(StreamExt::boxed)
            .unwrap_or_else(|| self.io.events())
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            keyboard_confirmation: self.keyboard,
            ..self.io.capabilities()
        }
    }
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.requests.lock().unwrap().push(request.clone());
        Box::pin(async move {
            let mut frame = self.io.observe(request).await?;
            if let Some(bounds) = self.bounds_queue.lock().unwrap().pop_front() {
                frame.bounds = bounds;
            }
            frame.monitors = self.display_layout.lock().unwrap().clone();
            if let Some((app, title, editable)) = self.focus {
                let window = frame.active_window.as_mut().unwrap();
                window.app = Some(app.into());
                window.title = title.into();
                window.editable = editable;
            }
            Ok(frame)
        })
    }
    fn apply(
        &self,
        id: u64,
        p: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.io.apply(id, p, token)
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.io.release_all_inputs()
    }
}

impl Desktop {
    async fn start(self: &Arc<Self>, decider: Arc<dyn Decider>) -> ControlHandle {
        let io = &self.io;
        start_control(
            config(),
            self.clone(),
            io.clone(),
            None,
            ModelBundle {
                decider,
                speech: io.clone(),
                brain: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap()
    }
}

fn key(name: &str) -> InputKind {
    InputKind::Key {
        key: name.into(),
        pressed: true,
    }
}

fn press(name: &str) -> Update {
    Update::Ready(Action::Key {
        chord: vec![name.into()],
    })
}

async fn submit(control: &ControlHandle, update: Update) -> ResultMsg {
    control
        .submit(envelope(&control.status().await.unwrap()), update)
        .await
        .unwrap()
}

async fn review(control: &ControlHandle, update: Update) -> u64 {
    assert!(matches!(
        submit(control, update).await,
        ResultMsg::Nack { .. }
    ));
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Reviewing);
    status.review_id.unwrap()
}

async fn stall(
    io: &Harness,
    control: &ControlHandle,
) -> tokio::task::JoinHandle<Result<ResultMsg, ControlError>> {
    let owner = control.clone();
    let header = envelope(&control.status().await.unwrap());
    let job = tokio::spawn(async move {
        owner
            .submit(header, Update::Ready(Action::Text("slow".into())))
            .await
    });
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&"holding") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    job
}

#[tokio::test(start_paused = true)]
async fn escape_cancels_active_and_queued_steps_and_stops_through_350_ms() {
    for (gap, state) in [(350, SessionState::Terminated), (351, SessionState::Paused)] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let active = stall(&io, &control).await;
        let header = envelope(&control.status().await.unwrap());
        let owner = control.clone();
        let queued = tokio::spawn(async move { owner.submit(header, press("a")).await });
        tokio::task::yield_now().await;
        io.physical(key("Escape"));
        assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
        assert!(matches!(
            active.await.unwrap(),
            Err(ControlError::Blocked(SessionState::Paused))
        ));
        assert!(matches!(queued.await.unwrap(), Ok(ResultMsg::Nack { .. })));
        assert!(io.tokens.lock().unwrap()[0].is_cancelled());
        tokio::time::advance(Duration::from_millis(gap)).await;
        io.physical(key("Escape"));
        assert_eq!(control.status().await.unwrap().state, state);
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn double_escape_uses_server_intervals_even_when_delivery_is_batched() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let escape = |ms| {
        io.input.push(InputEvent {
            source: InputSource::Physical,
            at: Instant::now(),
            server_time_ms: Some(ms),
            kind: key("Escape"),
        })
    };
    escape(u32::MAX - 451);
    escape(u32::MAX - 100);
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    escape(249);
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Terminated
    );
}

#[tokio::test]
async fn monitor_eof_and_errors_lock_idle_and_active_sessions_until_physical_recovery() {
    for active in [true, false] {
        for error in [true, false] {
            let desktop = Arc::new(Desktop::default());
            let (tx, rx) = mpsc::unbounded();
            desktop.monitors.lock().unwrap().push(rx);
            let control = desktop.start(Arc::new(NoopDecider)).await;
            let job = if active {
                Some(stall(&desktop.io, &control).await)
            } else {
                None
            };
            if error {
                tx.unbounded_send(Err(DesktopError::Backend("device lost".into())))
                    .unwrap();
            }
            drop(tx);
            assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
            if let Some(job) = job {
                assert!(job.await.unwrap().is_err());
                assert!(desktop.io.tokens.lock().unwrap()[0].is_cancelled());
            }
            assert!(
                matches!(control.resume().await,Err(ControlError::Desktop(DesktopError::Unavailable(s))) if s.contains("monitor"))
            );
            assert!(control.begin_edit().await.is_err());
            control.reconnect_monitor().await.unwrap();
            desktop.io.input.push(InputEvent {
                server_time_ms: None,
                at: Instant::now(),
                source: InputSource::Synthetic,
                kind: key("a"),
            });
            assert!(control.resume().await.is_err());
            desktop.io.physical(key("a"));
            control.resume().await.unwrap();
            assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
            assert!(desktop.io.applied.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn only_a_matching_hud_click_or_exclusively_consumed_physical_chord_can_confirm() {
    for keyboard in [false, true] {
        let desktop = Arc::new(Desktop {
            keyboard,
            ..Default::default()
        });
        let control = desktop.start(Arc::new(NoopDecider)).await;
        let io = &desktop.io;
        let id = review(&control, press("Delete")).await;
        let mut results = control.review_outcomes();
        io.confirm(id + 1);
        assert!(results.recv().await.unwrap().1.is_err());
        for name in ["Ctrl", "Enter"] {
            io.input.push(InputEvent {
                server_time_ms: None,
                at: Instant::now(),
                source: InputSource::Synthetic,
                kind: key(name),
            });
        }
        assert!(control.resume().await.is_err());
        assert_eq!(control.status().await.unwrap().review_id, Some(id));
        assert!(io.applied.lock().unwrap().is_empty());
        io.physical(key("Ctrl"));
        io.physical(key("Enter"));
        if !keyboard {
            assert_eq!(control.status().await.unwrap().review_id, Some(id));
            assert!(io.applied.lock().unwrap().is_empty());
            io.confirm(id);
        }
        let (approved, result) = timeout(Duration::from_secs(2), results.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(approved, id);
        assert!(matches!(result, Ok(ResultMsg::Executed { .. })));
        assert_eq!(io.applied.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn backspace_requires_positive_focused_control_evidence_and_no_modifier() {
    for (app, title, editable) in [
        ("Firefox", "Text Editor", None),
        ("Editor", "Draft", None),
        ("Notepad", "另存为", Some(false)),
        ("Editor", "Save As", Some(true)),
        ("Firefox", "Form", Some(true)),
    ] {
        let desktop = Arc::new(Desktop {
            focus: Some((app, title, editable)),
            ..Default::default()
        });
        let control = desktop.start(Arc::new(NoopDecider)).await;
        if editable != Some(true) {
            review(&control, press("Backspace")).await;
            assert!(desktop.io.applied.lock().unwrap().is_empty());
        } else {
            assert!(matches!(
                submit(&control, press("Backspace")).await,
                ResultMsg::Executed { .. }
            ));
            review(
                &control,
                Update::Ready(Action::Key {
                    chord: vec!["Ctrl".into(), "Backspace".into()],
                }),
            )
            .await;
            assert_eq!(desktop.io.applied.lock().unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn raw_backspace_is_a_named_key_and_multilingual_floors_survive_disabled_decisions() {
    for update in [
        press("\x08"),
        Update::Ready(Action::Text("\x08".into())),
        Update::Ready(Action::Key {
            chord: vec!["Ctrl".into(), "\x08".into()],
        }),
    ] {
        let desktop = Arc::new(Desktop {
            focus: Some(("Browser", "Canvas", Some(false))),
            ..Default::default()
        });
        let control = desktop.start(Arc::new(NoopDecider)).await;
        let id = review(&control, update).await;
        let mut outcomes = control.review_outcomes();
        desktop.io.confirm(id);
        outcomes.recv().await.unwrap().1.unwrap();
        assert!(
            matches!(&desktop.io.applied.lock().unwrap().last().unwrap().1,
            Primitive::Key { chord } if chord.last().unwrap() == "Backspace")
        );
    }
    let desktop = Arc::new(Desktop::default());
    let control = desktop.start(Arc::new(NoopDecider)).await;
    for label in [
        "永久删除文件",
        "发送邮件",
        "确认付款",
        "去支付",
        "清空回收站",
        "转账",
        "提交",
        "覆盖",
        "削除",
        "送信",
        "Supprimer",
        "Löschen",
        "Eliminar",
    ] {
        let id = review(
            &control,
            Update::Ready(Action::Click {
                target: Target::Query(label.into()),
                button: MouseButton::Left,
                count: 1,
            }),
        )
        .await;
        control.cancel_review(id).await.unwrap();
        control.resume().await.unwrap();
    }
    assert!(desktop.io.applied.lock().unwrap().is_empty());
}

struct Escalate;
impl Decider for Escalate {
    fn risk_escalation(&self, _: Ctx, input: RiskInput) -> Decision<RiskEscalation> {
        assert!(matches!(input.update, Update::Ready(Action::Click { .. })));
        assert_eq!(input.frame.unwrap().get_pixel(31, 23).0[1], 155);
        Box::pin(async { Ok(RiskEscalation::Review) })
    }
    fn addressability(&self, _: Ctx, _: String) -> Decision<AddressabilityVerdict> {
        unreachable!()
    }
    fn verify_frames(&self, _: Ctx, _: VerifyFramesInput) -> Decision<Verdict> {
        unreachable!()
    }
    fn rerank_candidates(&self, _: Ctx, _: RerankInput) -> Decision<RerankVerdict> {
        unreachable!()
    }
}

#[tokio::test]
async fn mandatory_classes_survive_allow_and_coordinate_clicks_can_escalate() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for intent in [
        "FileDelete",
        "ExternalSend",
        "TerminalExec",
        "Purchase",
        "terminal_exec",
    ] {
        let id = review(
            &control,
            Update::SemanticAction {
                intent: intent.into(),
                target: "item".into(),
                expected_effect: "done".into(),
            },
        )
        .await;
        control.cancel_review(id).await.unwrap();
        control.resume().await.unwrap();
    }
    review(
        &control,
        Update::Ready(Action::Key {
            chord: vec!["Alt".into(), "F4".into()],
        }),
    )
    .await;
    assert!(io.applied.lock().unwrap().is_empty());
    let desktop = Arc::new(Desktop::default());
    let control = desktop.start(Arc::new(Escalate)).await;
    control.observe(CaptureRequest::default()).await.unwrap();
    desktop.io.pixel.store(155, Ordering::Relaxed);
    review(
        &control,
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        }),
    )
    .await;
    assert!(desktop.io.applied.lock().unwrap().is_empty());
    assert!(desktop.io.goals.lock().unwrap().is_empty());
}

#[tokio::test]
async fn review_and_confirmation_ignore_cached_pixels_and_mcp_capture_options() {
    let desktop = Arc::new(Desktop::default());
    let control = desktop.start(Arc::new(NoopDecider)).await;
    let mcp = CaptureRequest {
        monitor_id: Some("remote".into()),
        max_size: None,
        region: None,
    };
    control.observe(mcp.clone()).await.unwrap();
    desktop.io.pixel.store(200, Ordering::Relaxed);
    let id = review(&control, press("Delete")).await;
    let mut results = control.review_outcomes();
    desktop.io.confirm(id);
    assert!(matches!(
        results.recv().await.unwrap().1,
        Ok(ResultMsg::Executed { .. })
    ));
    assert_eq!(
        *desktop.requests.lock().unwrap(),
        [mcp, config().capture, config().capture]
    );
    assert_eq!(desktop.io.applied.lock().unwrap()[0].0, 3);
}

#[tokio::test]
async fn invalid_steps_and_zero_timeout_are_rejected_before_desktop_work() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for step in [
        ActionBlockStep::Scroll {
            target: Target::Query("list".into()),
            delta: 21,
        },
        ActionBlockStep::PressKey {
            chord: vec![" ".into()],
        },
        ActionBlockStep::Move {
            target: Target::Point(NormPoint { x: f64::NAN, y: 0. }),
        },
    ] {
        assert!(ActionBlock::new(vec![step.clone()]).is_err());
        assert!(matches!(
            control
                .submit(
                    envelope(&control.status().await.unwrap()),
                    Update::Ready(step.into())
                )
                .await,
            Err(ControlError::InvalidRequest(_))
        ));
    }
    assert!(ActionBlock::new(vec![ActionBlockStep::Wait { ms: 1 }; 4]).is_err());
    assert!(ControlValidation::model_timeout_secs(Some(0)).is_err());
    let invalid = ControlConfig {
        model_timeout: Duration::ZERO,
        ..config()
    };
    assert!(
        matches!(start_control(invalid,io.clone(),io.clone(),None,ModelBundle {
        decider: Arc::new(NoopDecider), speech:io.clone(), brain:io.clone(), motor:io.clone(), verify:io.clone(), capabilities:io.capabilities,
    }).await, Err(ControlError::InvalidRequest(reason)) if reason.contains("model_timeout_secs"))
    );
    assert_eq!(io.captures.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn unverified_and_stale_clicks_preserve_the_prompt_and_allow_an_immediate_answer() {
    use deskdive::overlay::ReviewActivation;

    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let mut results = control.review_outcomes();
    // A previous session can reuse the same review number on this desktop.
    let earlier = Arc::new(Harness::default());
    let old_control = earlier.start().await;
    let old_id = review(&old_control, press("Delete")).await;
    let mut previous = earlier.last_review().presentation_id;
    old_control.stop().await.unwrap();
    for cancel in [false, true] {
        let id = review(&control, press("Delete")).await;
        let prompt = io.last_review();
        if !cancel {
            assert_eq!(id, old_id);
        }
        assert!(prompt.presentation_id > previous);
        for (presentation_id, verified_origin) in
            [(prompt.presentation_id, false), (previous, true)]
        {
            io.hud.push(OverlayEvent::ConfirmClicked(ReviewActivation {
                review_id: id,
                presentation_id,
                verified_origin,
            }));
            assert_eq!(control.status().await.unwrap().review_id, Some(id));
            assert_eq!(io.last_review(), prompt);
            assert!(results.try_recv().is_err());
        }
        previous = prompt.presentation_id;
        io.input.push(InputEvent {
            server_time_ms: None,
            at: Instant::now(),
            source: InputSource::Synthetic,
            kind: InputKind::Button {
                button: MouseButton::Left,
                pressed: true,
                on_overlay: true,
            },
        });
        if cancel {
            io.hud.push(OverlayEvent::CancelClicked(id));
            assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
        } else {
            io.confirm(id);
            assert!(matches!(
                timeout(Duration::from_secs(2), results.recv())
                    .await
                    .unwrap()
                    .unwrap()
                    .1,
                Ok(ResultMsg::Executed { .. })
            ));
        }
        assert_eq!(io.applied.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn dialog_and_super_actions_require_review() {
    let desktop = Arc::new(Desktop {
        focus: Some(("#32770", "Save As", Some(false))),
        ..Default::default()
    });
    let control = desktop.start(Arc::new(NoopDecider)).await;
    for update in [
        press("Backspace"),
        Update::Ready(Action::Key {
            chord: vec!["Super".into(), "q".into()],
        }),
        Update::Ready(Action::Text("ls\n".into())),
        Update::SemanticAction {
            intent: "clipboard_paste".into(),
            target: "rm -rf\r".into(),
            expected_effect: "paste".into(),
        },
    ] {
        let rid = review(&control, update).await;
        control.cancel_review(rid).await.unwrap();
        control.resume().await.unwrap();
    }
}

struct EscalateAny;
impl Decider for EscalateAny {
    fn risk_escalation(&self, _: Ctx, _: RiskInput) -> Decision<RiskEscalation> {
        Box::pin(async { Ok(RiskEscalation::Review) })
    }
    fn addressability(&self, _: Ctx, _: String) -> Decision<AddressabilityVerdict> {
        unreachable!()
    }
    fn verify_frames(&self, _: Ctx, _: VerifyFramesInput) -> Decision<Verdict> {
        unreachable!()
    }
    fn rerank_candidates(&self, _: Ctx, _: RerankInput) -> Decision<RerankVerdict> {
        unreachable!()
    }
}

#[tokio::test]
async fn display_gap_blocks_review_before_confirm_and_after_layout_change() {
    let desktop = Arc::new(Desktop::default());
    let monitor = |x, height| MonitorInfo {
        id: format!("display-{x}"),
        bounds: Rect {
            x,
            y: 10,
            width: 320,
            height,
        },
        scale_factor: 1.,
        primary: x == -20,
        work_area: None,
    };
    *desktop.display_layout.lock().unwrap() = vec![monitor(-20, 480), monitor(300, 240)];
    let control = desktop.start(Arc::new(EscalateAny)).await;
    let click = Update::Ready(Action::Click {
        target: Target::Point(NormPoint { x: 0.75, y: 0.75 }),
        button: MouseButton::Left,
        count: 1,
    });
    let result = control
        .submit(envelope(&control.status().await.unwrap()), click.clone())
        .await;
    assert!(matches!(
        result, Err(ControlError::InvalidRequest(reason)) if reason == "Target outside captured display"
    ));
    assert!(control.status().await.unwrap().review_id.is_none());
    assert!(
        !desktop
            .io
            .scenes
            .lock()
            .unwrap()
            .iter()
            .any(|scene| matches!(scene.pill, PillState::Reviewing(_)))
    );
    control.resume().await.unwrap();

    desktop.display_layout.lock().unwrap()[1].bounds.height = 480;
    let id = review(&control, click).await;
    let mut results = control.review_outcomes();
    desktop.display_layout.lock().unwrap()[1].bounds.height = 240;
    desktop.io.confirm(id);
    let (_, outcome) = timeout(Duration::from_secs(2), results.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, Ok(ResultMsg::Failed(reason)) if reason == ERR_DRIFT_CANCELLED));
    assert!(desktop.io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn display_bounds_change_remaps_or_blocks_reviewed_points() {
    let wide = Rect {
        x: 0,
        y: 0,
        width: 400,
        height: 100,
    };
    let narrow = Rect {
        x: 0,
        y: 0,
        width: 200,
        height: 100,
    };
    let desktop = Arc::new(Desktop::default());
    let control = desktop.start(Arc::new(EscalateAny)).await;
    let click = |x| {
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        })
    };

    // The client and risk assessment saw a wide screen. The target is
    // already gone on the capture used to draw the review.
    desktop
        .bounds_queue
        .lock()
        .unwrap()
        .extend([wide, wide, narrow]);
    control.observe(CaptureRequest::default()).await.unwrap();
    let result = control
        .submit(envelope(&control.status().await.unwrap()), click(0.75))
        .await;
    assert!(matches!(
        result, Err(ControlError::InvalidRequest(reason)) if reason == "Target outside captured display"
    ));
    assert!(control.status().await.unwrap().review_id.is_none());
    assert!(
        !desktop
            .io
            .scenes
            .lock()
            .unwrap()
            .iter()
            .any(|scene| { matches!(scene.pill, PillState::Reviewing(_)) })
    );
    assert!(desktop.io.applied.lock().unwrap().is_empty());
    control.resume().await.unwrap();

    // A second shrink happens after a valid review was drawn.
    desktop
        .bounds_queue
        .lock()
        .unwrap()
        .extend([wide, wide, wide, narrow]);

    control.observe(CaptureRequest::default()).await.unwrap();
    let mut results = control.review_outcomes();
    let id = review(&control, click(0.75)).await;
    desktop.io.confirm(id);
    let (_, outcome) = timeout(Duration::from_secs(2), results.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, Ok(ResultMsg::Failed(reason)) if reason == ERR_DRIFT_CANCELLED));
    assert!(desktop.io.applied.lock().unwrap().is_empty());
    control.resume().await.unwrap();

    // This point is still on screen and keeps its original pixel position.
    desktop
        .bounds_queue
        .lock()
        .unwrap()
        .extend([wide, wide, narrow, narrow, narrow]);
    control.observe(CaptureRequest::default()).await.unwrap();
    let id = review(&control, click(0.25)).await;
    desktop.io.confirm(id);
    let (_, outcome) = timeout(Duration::from_secs(2), results.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, Ok(ResultMsg::Verified(_))), "{outcome:?}");
    match desktop.io.applied.lock().unwrap()[0].1 {
        Primitive::Click { point, .. } => {
            assert!((point.x - (100.0 / 199.0)).abs() < 0.01, "{}", point.x);
        }
        ref other => panic!("unexpected primitive: {other:?}"),
    }
}

#[tokio::test]
async fn hud_resume_reconnects_failed_monitor_and_allows_physical_resume() {
    let desktop = Arc::new(Desktop::default());
    let (tx1, rx1) = mpsc::unbounded();
    let (tx2, rx2) = mpsc::unbounded();
    desktop.monitors.lock().unwrap().extend([rx2, rx1]);
    let control = desktop.start(Arc::new(NoopDecider)).await;
    drop(tx1);
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state != SessionState::Paused {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    desktop.io.hud.push(OverlayEvent::ResumeClicked);
    tokio::task::yield_now().await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(control.resume().await.is_err());
    tx2.unbounded_send(Ok(InputEvent {
        server_time_ms: None,
        at: Instant::now(),
        source: InputSource::Physical,
        kind: key("a"),
    }))
    .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            desktop.io.hud.push(OverlayEvent::ResumeClicked);
            if control.status().await.unwrap().state == SessionState::Ready {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn guide_and_step_confirm_cannot_be_downgraded_and_keep_read_only_actions() {
    for mode in [ExecutionMode::Guide, ExecutionMode::StepConfirm] {
        let mut cfg = config();
        cfg.restrict_execution_mode(mode);
        cfg.restrict_execution_mode(ExecutionMode::Standard);
        let io = Arc::new(Harness::default());
        let handle = io.start_with_config(cfg).await;
        for action in [
            Action::Clear,
            Action::Inspect {
                target: None,
                region: None,
            },
            Action::Wait(Duration::from_millis(1)),
        ] {
            let result = submit(&handle, Update::Ready(action)).await;
            assert!(!matches!(
                result,
                ResultMsg::Nack { .. } | ResultMsg::Failed(_)
            ));
        }
        for update in [
            support::query_click("folder"),
            press("a"),
            Update::Ready(Action::Text("draft".into())),
            Update::SemanticAction {
                intent: "launch_app".into(),
                target: "never-launch".into(),
                expected_effect: "opened".into(),
            },
        ] {
            if mode == ExecutionMode::Guide {
                assert!(matches!(
                    submit(&handle, update).await,
                    ResultMsg::Failed(_)
                ));
                assert!(io.goals.lock().unwrap().is_empty());
            } else {
                let id = review(&handle, update).await;
                assert_eq!(io.last_review().review_id, id);
                handle.cancel_review(id).await.unwrap();
                handle.resume().await.unwrap();
            }
            assert!(io.applied.lock().unwrap().is_empty());
        }
    }
}

enum RiskProbe {
    Offline,
    Slow,
}
impl Decider for RiskProbe {
    fn risk_escalation(&self, ctx: Ctx, input: RiskInput) -> Decision<RiskEscalation> {
        assert!(matches!(input.update, Update::Ready(Action::Click { .. })));
        assert!(
            (Duration::from_secs(2)..=Duration::from_secs(3))
                .contains(&(ctx.deadline - Instant::now()))
        );
        match self {
            Self::Offline => {
                Box::pin(async { Err(ModelError::Transport("connection reset".into())) })
            }
            Self::Slow => Box::pin(std::future::pending()),
        }
    }
    fn addressability(&self, _: Ctx, _: String) -> Decision<AddressabilityVerdict> {
        unreachable!()
    }
    fn verify_frames(&self, _: Ctx, _: VerifyFramesInput) -> Decision<Verdict> {
        unreachable!()
    }
    fn rerank_candidates(&self, _: Ctx, _: RerankInput) -> Decision<RerankVerdict> {
        unreachable!()
    }
}

#[tokio::test(start_paused = true)]
async fn risk_advice_requires_review_on_transport_loss_and_timeout() {
    let desktop = Arc::new(Desktop::default());
    let control = desktop.start(Arc::new(RiskProbe::Offline)).await;
    let id = review(&control, support::query_click("File")).await;
    control.cancel_review(id).await.unwrap();
    control.resume().await.unwrap();
    review(&control, press("Delete")).await;
    assert!(desktop.io.applied.lock().unwrap().is_empty());

    let desktop = Arc::new(Desktop::default());
    let control = desktop.start(Arc::new(RiskProbe::Slow)).await;
    let start = Instant::now();
    review(&control, support::query_click("File")).await;
    assert!(start.elapsed() <= Duration::from_secs(3));
    assert!(desktop.io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn selected_monitor_survives_risk_capture_preview_and_confirmation() {
    let desktop = Arc::new(Desktop::default());
    let monitor = |x| MonitorInfo {
        id: format!("screen-{x}"),
        bounds: Rect {
            x,
            y: 10,
            width: 640,
            height: 480,
        },
        scale_factor: 1.,
        primary: x != -20,
        work_area: None,
    };
    *desktop.display_layout.lock().unwrap() = vec![monitor(-20), monitor(620)];
    let control = desktop.start(Arc::new(Escalate)).await;
    let selected = CaptureRequest {
        monitor_id: Some("screen--20".into()),
        max_size: None,
        region: None,
    };
    let client = CaptureRequest {
        max_size: Some((20, 20)),
        ..selected.clone()
    };
    control.observe(client.clone()).await.unwrap();
    desktop.io.pixel.store(155, Ordering::Relaxed);
    let id = review(
        &control,
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        }),
    )
    .await;
    let mut results = control.review_outcomes();
    desktop.io.confirm(id);
    assert!(matches!(
        results.recv().await.unwrap().1,
        Ok(ResultMsg::Verified(_))
    ));
    let requests = desktop.requests.lock().unwrap();
    assert_eq!(requests[0], client);
    assert_eq!(requests.len(), 5);
    assert!(requests[1..].iter().all(|r| *r == selected));
}

#[tokio::test]
async fn candidate_selection_is_bound_to_the_observation_and_preserves_ambiguity() {
    let first = NormPoint { x: 0.1, y: 0.5 };
    let second = NormPoint { x: 0.9, y: 0.5 };
    for (label, id, selected) in [("File", 1, true), ("Save", 1, false), ("File", 2, false)] {
        let desktop = Arc::new(Desktop::default());
        let candidate = |s: &str, point| GroundingCandidate {
            label: s.into(),
            point,
            bounds: None,
        };
        *desktop.io.motor_events.lock().unwrap() = Some(vec![MotorEvent::Candidates {
            observation_id: id,
            candidates: vec![candidate(label, first), candidate("Save", second)],
        }]);
        let control = desktop.start(Arc::new(LocalDecider::default())).await;
        let update = support::query_click("Save");
        let result = control
            .submit(envelope(&control.status().await.unwrap()), update)
            .await;
        if selected {
            assert!(matches!(result, Ok(ResultMsg::Verified(_))));
            assert!(
                matches!(desktop.io.applied.lock().unwrap()[0].1, Primitive::Click { point, .. } if point == second)
            );
        } else {
            assert!(matches!(
                result,
                Err(ControlError::Model(ModelError::Protocol(_))) | Ok(ResultMsg::Nack { .. })
            ));
            assert!(desktop.io.applied.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn localized_title_does_not_hide_an_already_focused_application() {
    let desktop = Arc::new(Desktop {
        focus: Some(("Editor", "未命名文档", None)),
        ..Default::default()
    });
    let control = desktop.start(Arc::new(NoopDecider)).await;
    let result = submit(
        &control,
        Update::SemanticAction {
            intent: "focus_window".into(),
            target: "editor".into(),
            expected_effect: "focus editor".into(),
        },
    )
    .await;
    assert!(matches!(
        result,
        ResultMsg::Verified(Evidence {
            verdict: Verdict::Confirmed { .. },
            ..
        })
    ));
    assert!(desktop.io.applied.lock().unwrap().is_empty());
    assert!(desktop.io.checks.lock().unwrap().is_empty());
}
