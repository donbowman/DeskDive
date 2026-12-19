#[path = "models_motor_fixtures.rs"]
pub mod fixture;
#[path = "control_support.rs"]
pub mod support;

use deskdive::{control::*, desktop::*, models::*, overlay::*, ui_copy::ERR_DRIFT_CANCELLED};
use futures::{FutureExt, StreamExt, TryStreamExt, future::pending, poll, stream};
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use support::{Harness, envelope};
use tokio::sync::Notify;
use tokio::time::{Instant, advance, timeout};
use tokio_util::sync::CancellationToken;

const ZERO: NormPoint = NormPoint { x: 0., y: 0. };
const END: NormPoint = NormPoint { x: 1., y: 0. };

fn monitor(x: i32, width: u32) -> MonitorInfo {
    MonitorInfo {
        id: x.to_string(),
        primary: x < 0,
        scale_factor: 1.,
        bounds: Rect {
            x,
            y: -20,
            width,
            height: 175,
        },
        work_area: None,
    }
}

async fn screen(monitors: Vec<MonitorInfo>) -> (FakeDesktop, u64) {
    let d = FakeDesktop::with_monitors(monitors).unwrap();
    let id = d.observe(Default::default()).await.unwrap().observation_id;
    (d, id)
}

fn click(point: NormPoint, count: u8) -> Primitive {
    Primitive::Click {
        point,
        count,
        button: MouseButton::Left,
    }
}

#[tokio::test(start_paused = true)]
async fn horizontal_glides_ease_out_and_land_once_across_negative_coordinates_and_gaps() {
    for (width, gap) in [
        (1, false),
        (4, false),
        (5, false),
        (538, false),
        (538, true),
    ] {
        let monitors = if gap {
            vec![monitor(-300, 150), monitor(50, 188)]
        } else {
            vec![monitor(-300, width)]
        };
        let (d, id) = screen(monitors).await;
        let mut events = d.events();
        d.apply(id, click(END, 1), CancellationToken::new())
            .await
            .unwrap();
        let mut steps = vec![];
        let mut x = -300.;
        loop {
            match events.next().await.unwrap().unwrap().kind {
                InputKind::Motion { dx, dy } => {
                    assert!(dx > 0. && dy == 0.);
                    x += dx;
                    assert!(!gap || !(-150. ..50.).contains(&x));
                    steps.push(dx);
                }
                InputKind::Button { pressed: true, .. } => break,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(x, -300. + f64::from(width - 1));
        if width <= 4 {
            assert_eq!(steps.len(), usize::from(width > 1));
        }
        if width == 538 && !gap {
            assert_eq!(steps.len(), 12);
            assert!(steps.windows(2).all(|w| w[0] > w[1]));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn geometry_changes_and_cancellation_stop_glide_before_click() {
    for stale in [false, true] {
        let (d, id) = screen(vec![monitor(-300, 538)]).await;
        let token = CancellationToken::new();
        let mut events = d.events();
        let mut action = d.apply(id, click(END, 1), token.clone());
        assert!(poll!(&mut action).is_pending());
        advance(Duration::from_millis(25)).await;
        assert!(poll!(&mut action).is_pending());
        assert!(matches!(
            events.next().await.unwrap().unwrap().kind,
            InputKind::Motion { .. }
        ));
        if stale {
            d.set_monitors(vec![monitor(-300, 539)]).unwrap();
            assert!(matches!(
                action.await,
                Err(DesktopError::StaleObservation(_))
            ));
        } else {
            token.cancel();
            assert!(matches!(action.await, Err(DesktopError::Cancelled)));
        }
        while let Some(Some(event)) = events.next().now_or_never() {
            assert!(stale && matches!(event.unwrap().kind, InputKind::Motion { .. }));
        }
        assert!(d.held_buttons().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn cancellation_between_clicks_or_ticks_has_no_tail() {
    for primitive in [
        click(ZERO, 3),
        Primitive::Scroll {
            target: ZERO,
            delta: -4,
        },
    ] {
        let (d, id) = screen(vec![monitor(-300, 538)]).await;
        let token = CancellationToken::new();
        let mut events = d.events();
        let mut action = d.apply(id, primitive.clone(), token.clone());
        assert!(poll!(&mut action).is_pending());
        assert!(poll!(&mut action).is_pending());
        if matches!(primitive, Primitive::Click { .. }) {
            advance(Duration::from_millis(25)).await;
            assert!(poll!(&mut action).is_pending());
            assert_eq!(d.held_buttons(), [MouseButton::Left]);
            advance(Duration::from_millis(17)).await;
            assert!(poll!(&mut action).is_pending());
            assert!(d.held_buttons().is_empty());
        }
        token.cancel();
        assert!(matches!(action.await, Err(DesktopError::Cancelled)));
        let mut kinds = vec![];
        while let Some(Some(event)) = events.next().now_or_never() {
            kinds.push(event.unwrap().kind);
        }
        if matches!(primitive, Primitive::Scroll { .. }) {
            assert_eq!(kinds, [InputKind::Scroll { delta: -1 }]);
        } else {
            assert!(matches!(
                &kinds[..],
                [
                    InputKind::Button { pressed: true, .. },
                    InputKind::Button { pressed: false, .. }
                ]
            ));
        }
        assert!(d.held_buttons().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn drag_presses_synchronously_and_keeps_exact_axis_totals() {
    for to in [END, NormPoint { x: 0., y: 1. }, NormPoint { x: 1., y: 1. }] {
        let (d, id) = screen(vec![monitor(-150, 350)]).await;
        let mut events = d.events();
        let mut action = d.apply(
            id,
            Primitive::Drag {
                from: ZERO,
                to,
                button: MouseButton::Left,
            },
            CancellationToken::new(),
        );
        assert!(poll!(&mut action).is_pending());
        assert_eq!(d.held_buttons(), [MouseButton::Left]);
        action.await.unwrap();
        let mut total = (0., 0.);
        let mut down = false;
        while let Some(Some(event)) = events.next().now_or_never() {
            match event.unwrap().kind {
                InputKind::Button { pressed, .. } => down = pressed,
                InputKind::Motion { dx, dy } if down => {
                    assert_eq!(dx > 0., to.x > 0.);
                    assert_eq!(dy > 0., to.y > 0.);
                    total.0 += dx;
                    total.1 += dy;
                }
                _ => {}
            }
        }
        assert_eq!(total, (349. * to.x, 174. * to.y));
        assert!(!down);
    }
}

fn harness(events: Vec<MotorEvent>) -> Arc<Harness> {
    Arc::new(Harness {
        capabilities: ModelCapabilities {
            continuous_motor: true,
            ..Default::default()
        },
        motor_events: std::sync::Mutex::new(Some(events)),
        ..Default::default()
    })
}

fn row(ms: u64, x: f64, left: bool) -> TimedPointerState {
    TimedPointerState {
        offset: Duration::from_millis(ms),
        state: PointerState {
            point: NormPoint { x, y: 0.5 },
            left,
            right: false,
            scroll: 0,
        },
    }
}

fn samples(rows: Vec<TimedPointerState>) -> MotorEvent {
    MotorEvent::Samples {
        observation_id: 1,
        timed_pointer_states: rows,
    }
}

fn query() -> Target {
    Target::Query("icon".into())
}
fn clicks(count: u8) -> Action {
    Action::Click {
        target: query(),
        button: MouseButton::Left,
        count,
    }
}
async fn submit(control: &ControlHandle, action: Action) -> Result<ResultMsg, ControlError> {
    control
        .submit(envelope(&control.status().await?), Update::Ready(action))
        .await
}

#[tokio::test(start_paused = true)]
async fn click_freezes_press_and_release_and_stops_inside_burst() {
    let counts = if cfg!(target_os = "macos") {
        vec![1]
    } else {
        vec![1, 2]
    };
    for count in counts {
        let io = harness(vec![samples(vec![
            row(0, 0.1, true),
            row(5, 0.4, true),
            row(10, 0.5, false),
            row(55, 0.6, true),
            row(65, 0.7, false),
            row(800, 0.8, true),
        ])]);
        let control = io.start().await;
        let start = Instant::now();
        assert!(matches!(
            submit(&control, clicks(count)).await.unwrap(),
            ResultMsg::Verified(_)
        ));
        assert!(start.elapsed() < Duration::from_millis(if count == 1 { 50 } else { 100 }));
        let actions = io.applied.lock().unwrap();
        assert_eq!(actions.len(), 1 + 4 * usize::from(count));
        for (_, p) in actions.iter() {
            if let Primitive::Move { point } = p {
                assert_eq!(point.x, 0.1);
            }
        }
        assert!(matches!(
            actions.last(),
            Some((_, Primitive::Release { .. }))
        ));
    }
}

#[cfg(target_os = "macos")]
#[tokio::test(start_paused = true)]
async fn macos_multi_click_resolves_once_for_native_click_count() {
    let io = harness(vec![MotorEvent::Target {
        observation_id: 1,
        point: END,
        bounds: None,
    }]);
    let control = io.start().await;
    submit(&control, clicks(2)).await.unwrap();
    assert_eq!(*io.applied.lock().unwrap(), [(1, click(END, 2))]);
    assert_eq!(
        *io.goals.lock().unwrap(),
        [MotorGoal::Locate { query: query() }]
    );
}

#[tokio::test(start_paused = true)]
async fn incomplete_single_click_fails_and_releases_held_button() {
    let io = harness(vec![
        samples(vec![row(0, 0.1, true)]),
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    let control = io.start().await;
    assert!(matches!(
        submit(&control, clicks(1)).await,
        Err(ControlError::Model(ModelError::Protocol(msg))) if msg == "Incomplete click trajectory"
    ));
    assert!(io.trace.lock().unwrap().contains(&"release"));
}

#[cfg(not(target_os = "macos"))]
#[tokio::test(start_paused = true)]
async fn incomplete_or_late_click_sequences_fail() {
    for end in [
        None,
        Some(MotorEvent::Finished {
            status: MotorStatus::Completed,
        }),
        Some(samples(vec![row(310, 0.3, true)])),
        Some(samples(vec![row(400, 0.2, false)])),
    ] {
        let mut events = vec![samples(vec![row(0, 0.1, true), row(5, 0.1, false)])];
        events.extend(end);
        let io = harness(events);
        let control = io.start().await;
        let start = Instant::now();
        assert!(matches!(
            submit(&control, clicks(2)).await,
            Err(ControlError::Model(ModelError::Protocol(_)))
        ));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(
            io.applied
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, p)| matches!(p, Primitive::Press { .. }))
                .count(),
            1
        );
        assert!(io.trace.lock().unwrap().contains(&"release"));
    }
}

#[cfg(not(target_os = "macos"))]
#[tokio::test(start_paused = true)]
async fn triple_click_updates_interval_from_latest_press() {
    let io = harness(vec![
        samples(vec![row(0, 0.1, true), row(10, 0.1, false)]),
        samples(vec![
            row(180, 0.2, true),
            row(190, 0.2, false),
            row(360, 0.3, true),
            row(370, 0.3, false),
        ]),
    ]);
    let control = io.start().await;
    assert!(matches!(
        submit(&control, clicks(3)).await.unwrap(),
        ResultMsg::Verified(_)
    ));
    assert_eq!(
        io.applied
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| matches!(p, Primitive::Press { .. }))
            .count(),
        3
    );
}

#[tokio::test(start_paused = true)]
async fn forbidden_rows_reject_the_entire_batch_before_input() {
    let mut wheel = row(5, 0.1, false);
    wheel.state.scroll = 1;
    let mut right = row(5, 0.2, false);
    right.state.right = true;
    for (action, bad) in [
        (
            Action::Inspect {
                target: Some(query()),
                region: None,
            },
            wheel,
        ),
        (Action::Move { target: query() }, row(5, 0.3, true)),
        (Action::Move { target: query() }, wheel),
        (clicks(1), right),
        (clicks(1), wheel),
        (
            Action::Click {
                target: query(),
                button: MouseButton::Right,
                count: 1,
            },
            row(5, 0.2, true),
        ),
        (
            Action::Drag {
                from: query(),
                to: query(),
            },
            right,
        ),
    ] {
        let io = harness(vec![samples(vec![row(0, 0.1, false), bad])]);
        let control = io.start().await;
        assert!(matches!(
            submit(&control, action).await,
            Err(ControlError::Model(ModelError::Protocol(_)))
        ));
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn late_release_aborts_but_overdue_motion_coalesces() {
    for press in [true, false] {
        let io = harness(vec![samples(vec![
            row(0, 0.1, press),
            row(50, 0.2, false),
            row(60, 0.3, false),
            row(70, 0.4, false),
        ])]);
        let control = io.start().await;
        let task = tokio::spawn(async move {
            submit(
                &control,
                if press {
                    clicks(1)
                } else {
                    Action::Move { target: query() }
                },
            )
            .await
        });
        let initial = if press { 2 } else { 1 };
        while io.applied.lock().unwrap().len() < initial {
            assert!(!task.is_finished());
            tokio::task::yield_now().await;
        }
        advance(Duration::from_millis(200)).await;
        let result = task.await.unwrap();
        if press {
            assert!(
                matches!(result,Err(ControlError::Model(ModelError::Protocol(msg))) if msg == "Expired trajectory input")
            );
            assert_eq!(io.applied.lock().unwrap().len(), 2);
            assert!(io.trace.lock().unwrap().contains(&"release"));
        } else {
            result.unwrap();
            let actions = io.applied.lock().unwrap();
            assert_eq!(actions.len(), 2);
            assert_eq!(
                actions[1].1,
                Primitive::Move {
                    point: row(70, 0.4, false).state.point
                }
            );
        }
    }
}

struct SlowReader(Arc<Harness>);

impl Motor for SlowReader {
    fn run(&self, _: Ctx, _: MotorGoal, input: Input<Observation>) -> Output<MotorEvent> {
        // Keep the subscription open across both bursts, including the stalled capture.
        stream::unfold(
            (input, self.0.clone(), 0),
            |(mut input, io, burst)| async move {
                let event = match burst {
                    0 => {
                        assert_eq!(input.next().await.unwrap().observation_id, 1);
                        samples(vec![row(0, 0.1, false), row(115, 0.2, false)])
                    }
                    1 => {
                        let latest = input.next().await.unwrap();
                        assert_eq!(latest.observation_id, 2);
                        io.stall_capture.store(true, Ordering::Relaxed);
                        MotorEvent::Samples {
                            observation_id: latest.observation_id,
                            timed_pointer_states: vec![row(120, 0.3, false)],
                        }
                    }
                    _ => return None,
                };
                Some((Ok(event), (input, io, burst + 1)))
            },
        )
        .boxed()
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_capture_is_restored_without_blocking_scheduled_input() {
    let io = harness(vec![]);
    let control = start_control(
        support::config(),
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: Arc::new(SlowReader(io.clone())),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let result = timeout(
        Duration::from_millis(250),
        submit(&control, Action::Move { target: query() }),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(result, ResultMsg::Executed { .. }));
    assert_eq!(io.applied.lock().unwrap().len(), 3);
    assert!(io.tokens.lock().unwrap().iter().all(|t| !t.is_cancelled()));
    let trace = io.trace.lock().unwrap();
    assert!(
        trace
            .windows(3)
            .any(|w| w == ["capturing", "apply", "restore"]),
        "{trace:?}"
    );
    assert_eq!(
        trace.iter().filter(|&&v| v == "hide").count(),
        trace.iter().filter(|&&v| v == "restore").count()
    );
}

#[tokio::test(start_paused = true)]
async fn explicit_targets_bypass_motor_and_query_fallbacks_only_locate() {
    let bounds = Target::Query(r#"{"bounds":{"x":-20,"y":10,"width":1,"height":1}}"#.into());
    for (action, expected, locate) in [
        (
            Action::Move { target: bounds },
            Primitive::Move { point: ZERO },
            false,
        ),
        (
            Action::Click {
                target: Target::Point(END),
                button: MouseButton::Left,
                count: 2,
            },
            click(END, 2),
            false,
        ),
        (
            Action::Scroll {
                target: Target::Point(END),
                delta: 2,
            },
            Primitive::Scroll {
                target: END,
                delta: 2,
            },
            false,
        ),
        (
            Action::Drag {
                from: Target::Point(ZERO),
                to: Target::Point(END),
            },
            Primitive::Drag {
                from: ZERO,
                to: END,
                button: MouseButton::Left,
            },
            false,
        ),
        (
            Action::Scroll {
                target: query(),
                delta: -3,
            },
            Primitive::Scroll {
                target: END,
                delta: -3,
            },
            true,
        ),
        (
            Action::Drag {
                from: Target::Point(ZERO),
                to: query(),
            },
            Primitive::Drag {
                from: ZERO,
                to: END,
                button: MouseButton::Left,
            },
            true,
        ),
        (
            Action::Click {
                target: query(),
                button: MouseButton::Middle,
                count: 1,
            },
            Primitive::Click {
                point: END,
                button: MouseButton::Middle,
                count: 1,
            },
            true,
        ),
    ] {
        let io = harness(vec![MotorEvent::Target {
            observation_id: 1,
            point: END,
            bounds: None,
        }]);
        let control = io.start().await;
        submit(&control, action).await.unwrap();
        assert_eq!(*io.applied.lock().unwrap(), [(1, expected)]);
        let goals = io.goals.lock().unwrap();
        if locate {
            assert_eq!(*goals, [MotorGoal::Locate { query: query() }]);
        } else {
            assert!(goals.is_empty());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn stale_cached_frame_is_refreshed_for_both_click_and_verification() {
    let io = harness(vec![MotorEvent::Samples {
        observation_id: 2,
        timed_pointer_states: vec![row(0, 0.1, true), row(5, 0.1, false)],
    }]);
    let control = io.start().await;
    control.observe(Default::default()).await.unwrap();
    advance(Duration::from_millis(40)).await;
    assert!(matches!(
        submit(&control, clicks(1)).await.unwrap(),
        ResultMsg::Verified(_)
    ));
    assert_eq!(io.checks.lock().unwrap()[0].before.observation_id, 2);
    assert!(io.applied.lock().unwrap().iter().all(|(id, _)| *id == 2));
}

#[tokio::test]
async fn thousand_coordinates_project_into_the_roi_and_never_clamp() {
    let replies = vec![
        json!({"space":"norm1000","x":30,"y":100}),
        json!({"space":"thousand","bounds":[250,200,750,400]}),
        json!({"space":"0-1000","point":[1000,0]}),
        json!({"space":"norm1000","bounds":{"x":250,"y":200,"width":500,"height":200}}),
        json!({"space":"norm1000","x":1001,"y":50}),
        json!({"space":"thousand","bounds":[-1,0,20,30]}),
        json!({"bounds":[30,20,50,55]}),
    ];
    let n = replies.len();
    let (url, requests) = fixture::http(replies).await;
    let motor = motor::build(&fixture::profile("openai-grounding", Some(url)), None).unwrap();
    for idx in 0..n {
        let query = if idx == 2 {
            Target::Query(
                r#"{"query":"icon","roi":{"x":-150,"y":70,"width":101,"height":61}}"#.into(),
            )
        } else {
            Target::Query(format!("icon {idx}"))
        };
        let event = motor
            .run(
                fixture::ctx(),
                MotorGoal::Locate { query },
                stream::iter([fixture::observation(1)]).boxed(),
            )
            .try_next()
            .await;
        let (point, bounds) = match idx {
            0 => (NormPoint { x: 0.03, y: 0.1 }, None),
            1 | 3 => (
                NormPoint { x: 0.5, y: 0.3 },
                Some(Rect {
                    x: -150,
                    y: 70,
                    width: 101,
                    height: 21,
                }),
            ),
            2 => (NormPoint { x: 0.75, y: 0.2 }, None),
            _ => {
                assert!(matches!(event, Err(ModelError::Protocol(_))));
                continue;
            }
        };
        assert_eq!(
            event.unwrap(),
            Some(MotorEvent::Target {
                observation_id: 1,
                point,
                bounds
            })
        );
    }
    for req in requests.await.unwrap() {
        let prompt = req.body["messages"][0]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(
            prompt.contains("Localize the UI element") && prompt.contains(r#""space":"norm1000""#)
        );
    }
}

struct WarmupDelayMotor;

impl Motor for WarmupDelayMotor {
    fn run(&self, _: Ctx, _: MotorGoal, mut input: Input<Observation>) -> Output<MotorEvent> {
        stream::once(async move {
            let first = input.next().await.unwrap();
            tokio::time::sleep(Duration::from_millis(1200)).await;
            Ok(MotorEvent::Samples {
                observation_id: first.observation_id,
                timed_pointer_states: vec![row(0, 0.4, false)],
            })
        })
        .chain(stream::iter([Ok(MotorEvent::Finished {
            status: MotorStatus::Completed,
        })]))
        .boxed()
    }
}

#[tokio::test(start_paused = true)]
async fn slow_warmup_does_not_evict_initial_observation() {
    let io = harness(vec![]);
    let control = start_control(
        support::config(),
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: Arc::new(WarmupDelayMotor),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let result = timeout(
        Duration::from_secs(2),
        submit(&control, Action::Move { target: query() }),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(result, ResultMsg::Executed { .. }));
    assert!(io.captures.load(Ordering::Relaxed) <= 3);
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(
            1,
            Primitive::Move {
                point: row(0, 0.4, false).state.point
            }
        )]
    );
}

struct SlowPresentOverlay(Arc<Harness>);

impl Overlay for SlowPresentOverlay {
    fn presentation_slot(&self) -> &PresentationSlot {
        self.0.presentation_slot()
    }

    fn supports_confirmation(&self) -> bool {
        true
    }

    fn present(&self, scene: Scene) -> futures::future::BoxFuture<'_, Result<(), OverlayError>> {
        let io = self.0.clone();
        let is_running = matches!(scene.pill, PillState::Running);
        Box::pin(async move {
            let fut = io.present(scene);
            if is_running {
                // Delay past FRAME_PERIOD after the HUD confirmation's recheck so drive_fresh re-captures,
                // then change the frame pixel before drive_fresh captures.
                tokio::time::sleep(Duration::from_millis(45)).await;
                io.pixel.store(40, Ordering::Relaxed);
            }
            fut.await
        })
    }

    fn events(&self) -> futures::stream::BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        Overlay::events(&*self.0)
    }

    fn hide_for_capture(&self) -> futures::future::BoxFuture<'_, Result<(), OverlayError>> {
        self.0.hide_for_capture()
    }

    fn restore_after_capture(&self) -> futures::future::BoxFuture<'_, Result<(), OverlayError>> {
        self.0.restore_after_capture()
    }
}

#[tokio::test(start_paused = true)]
async fn reviewed_continuous_action_aborts_if_refreshed_frame_drifts() {
    let io = harness(vec![samples(vec![row(0, 0.1, true), row(5, 0.1, false)])]);
    let control = start_control(
        support::config(),
        io.clone(),
        Arc::new(SlowPresentOverlay(io.clone())),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let status = control.status().await.unwrap();
    let submitted = control
        .submit(
            envelope(&status),
            Update::Ready(Action::Click {
                target: Target::Query("Delete item".into()),
                button: MouseButton::Left,
                count: 1,
            }),
        )
        .await
        .unwrap();
    assert!(matches!(submitted, ResultMsg::Nack { .. }));
    let review_id = control.status().await.unwrap().review_id.unwrap();
    let mut outcomes = control.review_outcomes();
    io.confirm(review_id);
    let (attempt, result) = outcomes.recv().await.unwrap();
    assert_eq!(attempt, review_id);
    let result = result.unwrap();
    assert_eq!(result, ResultMsg::Failed(ERR_DRIFT_CANCELLED.into()));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn aggregate_target_and_incomplete_drag_and_last_observation_are_preserved() {
    // 1. Aggregate-style Target response on a query Move still executes cleanly.
    let io = harness(vec![
        MotorEvent::Target {
            observation_id: 1,
            point: END,
            bounds: None,
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    let control = io.start().await;
    submit(&control, Action::Move { target: query() })
        .await
        .unwrap();
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(1, Primitive::Move { point: END })]
    );

    // 2. Press-only or movement-only Drag rejects cleanly and releases held buttons.
    for rows in [vec![row(0, 0.2, true)], vec![row(0, 0.2, false)]] {
        let io = harness(vec![
            samples(rows),
            MotorEvent::Finished {
                status: MotorStatus::Completed,
            },
        ]);
        let control = io.start().await;
        let err = submit(
            &control,
            Action::Drag {
                from: query(),
                to: query(),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            ControlError::Model(ModelError::Protocol(msg)) if msg == "Incomplete drag trajectory"
        ));
        assert!(io.trace.lock().unwrap().contains(&"release"));
    }

    // 3. Slow continuous Move advances Owner observation_id via latest captured frame.
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            continuous_motor: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    submit(&control, Action::Move { target: query() })
        .await
        .unwrap();
    assert_eq!(control.status().await.unwrap().observation_id, Some(3));
}

struct CaptureControlOverlay {
    inner: Arc<Harness>,
    stall_hide_on_call: usize,
    fail_restore_on_call: usize,
    hide_calls: AtomicUsize,
    restore_calls: Arc<AtomicUsize>,
    hide_started: Arc<Notify>,
}

impl Overlay for CaptureControlOverlay {
    fn presentation_slot(&self) -> &PresentationSlot {
        self.inner.presentation_slot()
    }

    fn present(&self, scene: Scene) -> futures::future::BoxFuture<'_, Result<(), OverlayError>> {
        self.inner.present(scene)
    }

    fn events(&self) -> futures::stream::BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        Overlay::events(&*self.inner)
    }

    fn hide_for_capture(&self) -> futures::future::BoxFuture<'_, Result<(), OverlayError>> {
        let call = self.hide_calls.fetch_add(1, Ordering::Relaxed) + 1;
        let inner = self.inner.clone();
        let hide_started = self.hide_started.clone();
        let stall = call == self.stall_hide_on_call;
        Box::pin(async move {
            if stall {
                hide_started.notify_one();
                return pending::<Result<(), OverlayError>>().await;
            }
            inner.hide_for_capture().await
        })
    }

    fn restore_after_capture(&self) -> futures::future::BoxFuture<'_, Result<(), OverlayError>> {
        let call = self.restore_calls.fetch_add(1, Ordering::Relaxed) + 1;
        let inner = self.inner.clone();
        let fail = call == self.fail_restore_on_call;
        Box::pin(async move {
            let res = inner.restore_after_capture().await;
            if fail {
                return Err(OverlayError::Unavailable("restore failed".into()));
            }
            res
        })
    }
}

struct NotifyMotor {
    gate: Arc<Notify>,
    second_burst_gate: Option<Arc<Notify>>,
    rows: Vec<TimedPointerState>,
    second_rows: Vec<TimedPointerState>,
    on_second_burst_yield_delay_ms: Option<(u64, Arc<AtomicBool>)>,
}

impl Motor for NotifyMotor {
    fn run(&self, _ctx: Ctx, _goal: MotorGoal, input: Input<Observation>) -> Output<MotorEvent> {
        let gate = self.gate.clone();
        let second_gate = self.second_burst_gate.clone();
        let rows = self.rows.clone();
        let second_rows = self.second_rows.clone();
        let yield_delay = self.on_second_burst_yield_delay_ms.clone();
        Box::pin(stream::unfold((0u8, input), move |(stage, mut input)| {
            let gate = gate.clone();
            let second_gate = second_gate.clone();
            let rows = rows.clone();
            let second_rows = second_rows.clone();
            let yield_delay = yield_delay.clone();
            async move {
                match stage {
                    0 => {
                        let frame = input.next().await?;
                        gate.notified().await;
                        Some((
                            Ok(MotorEvent::Samples {
                                observation_id: frame.observation_id,
                                timed_pointer_states: rows,
                            }),
                            (1, input),
                        ))
                    }
                    1 => {
                        if let Some(second_gate) = second_gate {
                            second_gate.notified().await;
                            if let Some((ms, ran)) = yield_delay {
                                tokio::spawn(async move {
                                    std::thread::sleep(Duration::from_millis(ms));
                                    ran.store(true, Ordering::SeqCst);
                                });
                            }
                            return Some((
                                Ok(MotorEvent::Samples {
                                    observation_id: 1,
                                    timed_pointer_states: second_rows,
                                }),
                                (2, input),
                            ));
                        }
                        Some((
                            Ok(MotorEvent::Finished {
                                status: MotorStatus::Completed,
                            }),
                            (3, input),
                        ))
                    }
                    2 => Some((
                        Ok(MotorEvent::Finished {
                            status: MotorStatus::Completed,
                        }),
                        (3, input),
                    )),
                    _ => None,
                }
            }
        }))
    }
}

#[tokio::test(start_paused = true)]
async fn capture_cancel_during_hide_and_local_stop_restore_error() {
    // Part A: Stop interrupts a stalled hide_for_capture without hanging and runs restore.
    let io = harness(vec![]);
    let hide_started = Arc::new(Notify::new());
    let restore_calls = Arc::new(AtomicUsize::new(0));
    let overlay = Arc::new(CaptureControlOverlay {
        inner: io.clone(),
        stall_hide_on_call: 1,
        fail_restore_on_call: 0,
        hide_calls: AtomicUsize::new(0),
        restore_calls: restore_calls.clone(),
        hide_started: hide_started.clone(),
    });
    let control = start_control(
        support::config(),
        io.clone(),
        overlay,
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let active = control.clone();
    let task = tokio::spawn(async move { submit(&active, Action::Move { target: query() }).await });
    hide_started.notified().await;
    timeout(Duration::from_secs(1), control.stop())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        task.await.unwrap(),
        Err(ControlError::Blocked(SessionState::Terminated))
    ));
    assert_eq!(restore_calls.load(Ordering::Relaxed), 1);

    // Part B: Restoration failure during local playback-stop must propagate rather than return Ok.
    let io = harness(vec![]);
    let hide_started = Arc::new(Notify::new());
    let restore_calls = Arc::new(AtomicUsize::new(0));
    let overlay = Arc::new(CaptureControlOverlay {
        inner: io.clone(),
        stall_hide_on_call: 2,
        fail_restore_on_call: 2,
        hide_calls: AtomicUsize::new(0),
        restore_calls: restore_calls.clone(),
        hide_started: hide_started.clone(),
    });
    let motor = Arc::new(NotifyMotor {
        gate: hide_started.clone(),
        second_burst_gate: None,
        rows: vec![row(0, 0.4, false)],
        second_rows: Vec::new(),
        on_second_burst_yield_delay_ms: None,
    });
    let control = start_control(
        support::config(),
        io.clone(),
        overlay,
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor,
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let err = submit(&control, Action::Move { target: query() })
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ControlError::Overlay(OverlayError::Unavailable(msg)) if msg == "restore failed"
    ));
    assert_eq!(restore_calls.load(Ordering::Relaxed), 2);
}

#[tokio::test(start_paused = true)]
async fn expired_held_drag_burst_aborts_before_moving_pointer() {
    let first_gate = Arc::new(Notify::new());
    first_gate.notify_one();
    let second_gate = Arc::new(Notify::new());
    let io = harness(vec![]);
    let motor = Arc::new(NotifyMotor {
        gate: first_gate,
        second_burst_gate: Some(second_gate.clone()),
        rows: vec![row(0, 0.2, true)],
        second_rows: vec![
            row(0, 0.3, true),
            row(10, 0.4, true),
            row(20, 0.5, true),
            row(30, 0.6, false),
        ],
        on_second_burst_yield_delay_ms: None,
    });
    let control = start_control(
        support::config(),
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor,
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let active = control.clone();
    let task = tokio::spawn(async move {
        submit(
            &active,
            Action::Drag {
                from: query(),
                to: query(),
            },
        )
        .await
    });
    while io.applied.lock().unwrap().len() < 2 {
        assert!(!task.is_finished());
        tokio::task::yield_now().await;
    }
    advance(Duration::from_millis(300)).await;
    second_gate.notify_one();
    let err = task.await.unwrap().unwrap_err();
    assert!(matches!(
        err,
        ControlError::Model(ModelError::Protocol(msg)) if msg == "Expired trajectory input"
    ));
    assert_eq!(
        *io.applied.lock().unwrap(),
        [
            (
                1,
                Primitive::Move {
                    point: row(0, 0.2, true).state.point
                }
            ),
            (
                1,
                Primitive::Press {
                    button: MouseButton::Left
                }
            ),
        ]
    );
    assert!(io.trace.lock().unwrap().contains(&"release"));
}

#[tokio::test(start_paused = true)]
async fn drag_completes_on_release_without_trailing_click() {
    let io = harness(vec![
        samples(vec![
            row(0, 0.2, true),
            row(20, 0.7, false),
            row(30, 0.9, true),
            row(40, 0.9, false),
        ]),
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    let control = io.start().await;
    let res = submit(
        &control,
        Action::Drag {
            from: query(),
            to: query(),
        },
    )
    .await
    .unwrap();
    assert!(matches!(res, ResultMsg::Verified(_)));
    assert_eq!(
        *io.applied.lock().unwrap(),
        [
            (
                1,
                Primitive::Move {
                    point: row(0, 0.2, true).state.point
                }
            ),
            (
                1,
                Primitive::Press {
                    button: MouseButton::Left
                }
            ),
            (
                1,
                Primitive::Move {
                    point: row(20, 0.7, false).state.point
                }
            ),
            (
                1,
                Primitive::Release {
                    button: MouseButton::Left
                }
            ),
        ]
    );
}

#[tokio::test]
async fn expired_held_drag_across_pre_move_yield_aborts_before_moving_pointer() {
    let first_gate = Arc::new(Notify::new());
    first_gate.notify_one();
    let second_gate = Arc::new(Notify::new());
    let advancer_ran = Arc::new(AtomicBool::new(false));
    let io = harness(vec![]);
    let motor = Arc::new(NotifyMotor {
        gate: first_gate,
        second_burst_gate: Some(second_gate.clone()),
        rows: vec![row(0, 0.2, true)],
        second_rows: vec![
            row(0, 0.3, true),
            row(15, 0.4, true),
            row(30, 0.5, true),
            row(40, 0.6, false),
        ],
        on_second_burst_yield_delay_ms: Some((100, advancer_ran.clone())),
    });
    let control = start_control(
        support::config(),
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor,
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let active = control.clone();
    let task = tokio::spawn(async move {
        submit(
            &active,
            Action::Drag {
                from: query(),
                to: query(),
            },
        )
        .await
    });
    while io.applied.lock().unwrap().len() < 2 {
        assert!(!task.is_finished());
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(85)).await;
    second_gate.notify_one();
    let err = task.await.unwrap().unwrap_err();
    assert!(advancer_ran.load(Ordering::SeqCst));
    assert!(matches!(
        err,
        ControlError::Model(ModelError::Protocol(msg)) if msg == "Expired trajectory input"
    ));
    assert_eq!(
        *io.applied.lock().unwrap(),
        [
            (
                1,
                Primitive::Move {
                    point: row(0, 0.2, true).state.point
                }
            ),
            (
                1,
                Primitive::Press {
                    button: MouseButton::Left
                }
            ),
        ]
    );
    assert!(io.trace.lock().unwrap().contains(&"release"));
}

#[tokio::test(start_paused = true)]
async fn paced_glide_hover_hold_and_single_dwell_for_double_click() {
    let mut previous = Duration::ZERO;
    for (pacing, hover, hold) in [
        (ActionPacing::Fast, 4, 4),
        (ActionPacing::Standard, 24, 16),
        (ActionPacing::Calm, 300, 32),
    ] {
        let (d, id) = screen(vec![monitor(-300, 538)]).await;
        let mut events = d.events();
        let receipt = d
            .apply_paced(id, click(END, 2), pacing, CancellationToken::new())
            .await
            .unwrap();
        let mut motion = vec![];
        let mut buttons = vec![];
        while let Some(Some(e)) = events.next().now_or_never() {
            let e = e.unwrap();
            match e.kind {
                InputKind::Motion { dx, .. } => motion.push((dx, e.at)),
                InputKind::Button { pressed, .. } => buttons.push((pressed, e.at)),
                _ => unreachable!(),
            }
        }
        let landed = motion.last().unwrap().1;
        let travel = landed - receipt.started_at;
        assert!(travel > previous);
        previous = travel;
        if pacing == ActionPacing::Calm {
            assert!(motion[0].0 < motion[motion.len() / 2].0);
        }
        let [(true, first), (false, up), (true, second), (false, last)] = buttons[..] else {
            panic!("{buttons:?}")
        };
        let near = |elapsed: Duration, ms| assert!((ms..=ms + 2).contains(&elapsed.as_millis()));
        near(first - landed, hover);
        near(up - first, hold);
        near(second - first, 50);
        near(last - second, hold);
    }
}

#[tokio::test(start_paused = true)]
async fn calm_dwell_checks_the_live_cursor_before_press() {
    let (desktop, id) = screen(vec![monitor(-300, 538)]).await;
    let mut events = desktop.events();
    let mut action = desktop.apply_paced(
        id,
        click(ZERO, 1),
        ActionPacing::Calm,
        CancellationToken::new(),
    );
    assert!(poll!(&mut action).is_pending());
    assert!(poll!(&mut action).is_pending());
    advance(Duration::from_millis(240)).await;
    desktop.inject_physical(InputKind::Motion { dx: 5., dy: 0. });
    assert!(matches!(action.await, Err(DesktopError::Cancelled)));
    assert_eq!(
        events.next().await.unwrap().unwrap().source,
        InputSource::Physical
    );
    assert!(events.next().now_or_never().is_none());
    assert!(desktop.held_buttons().is_empty());
    assert!(desktop.recorded().is_empty());
}

#[tokio::test(start_paused = true)]
async fn calm_dwell_clicks_at_two_pixels_and_cancels_at_three() {
    for dx in [2., 3.] {
        let (desktop, id) = screen(vec![monitor(-300, 538)]).await;
        let mut events = desktop.events();
        let mut action = desktop.apply_paced(
            id,
            click(ZERO, 1),
            ActionPacing::Calm,
            CancellationToken::new(),
        );
        assert!(poll!(&mut action).is_pending());
        assert!(poll!(&mut action).is_pending());
        advance(Duration::from_millis(299)).await;
        desktop.inject_physical(InputKind::Motion { dx, dy: 0. });
        let result = action.await;
        let mut buttons = vec![];
        while let Some(Some(event)) = events.next().now_or_never() {
            if let InputKind::Button { pressed, .. } = event.unwrap().kind {
                buttons.push(pressed);
            }
        }
        if dx == 2. {
            result.unwrap();
            assert_eq!(buttons, [true, false]);
        } else {
            assert!(matches!(result, Err(DesktopError::Cancelled)));
            assert!(buttons.is_empty());
        }
        assert!(desktop.held_buttons().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn move_and_drag_approach_share_the_paced_glide() {
    let mut previous = Duration::ZERO;
    for pacing in [
        ActionPacing::Fast,
        ActionPacing::Standard,
        ActionPacing::Calm,
    ] {
        let mut paths = vec![];
        for primitive in [
            Primitive::Move { point: END },
            Primitive::Drag {
                from: END,
                to: ZERO,
                button: MouseButton::Left,
            },
        ] {
            let (desktop, id) = screen(vec![monitor(-300, 538)]).await;
            let mut events = desktop.events();
            let receipt = desktop
                .apply_paced(id, primitive, pacing, CancellationToken::new())
                .await
                .unwrap();
            let mut path = vec![];
            while let Some(Some(event)) = events.next().now_or_never() {
                let event = event.unwrap();
                let InputKind::Motion { dx, .. } = event.kind else {
                    break;
                };
                path.push((dx, event.at - receipt.started_at));
            }
            assert!(path.len() > 1);
            assert_eq!(path.iter().map(|sample| sample.0).sum::<f64>(), 537.);
            paths.push(path);
        }
        assert_eq!(paths[0], paths[1]);
        let duration = paths[0].last().unwrap().1;
        assert!(duration > previous);
        previous = duration;
    }
}

#[tokio::test(start_paused = true)]
async fn calm_dwell_token_cancels_without_a_single_button_event() {
    let (d, id) = screen(vec![monitor(-300, 538)]).await;
    let token = CancellationToken::new();
    let mut events = d.events();
    let mut action = d.apply_paced(id, click(ZERO, 2), ActionPacing::Calm, token.clone());
    assert!(poll!(&mut action).is_pending());
    assert!(poll!(&mut action).is_pending());
    advance(Duration::from_millis(240)).await;
    token.cancel();
    assert!(matches!(
        poll!(&mut action),
        std::task::Poll::Ready(Err(DesktopError::Cancelled))
    ));
    assert!(events.next().now_or_never().is_none());
    assert!(d.held_buttons().is_empty());
}

#[tokio::test(start_paused = true)]
async fn physical_escape_during_calm_dwell_through_owner_stops_before_first_press() {
    let desktop = Arc::new(FakeDesktop::with_monitors(vec![monitor(-300, 100)]).unwrap());
    let mut events = desktop.events();
    let hud = Arc::new(support::Recorder::default());
    let io = &hud.io;
    let control = start_control(
        ControlConfig {
            pacing: ActionPacing::Calm,
            motion_trail: true,
            ..support::config()
        },
        desktop.clone(),
        hud.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let mut task = Box::pin(submit(
        &control,
        Action::Click {
            target: Target::Point(END),
            button: MouseButton::Left,
            count: 2,
        },
    ));
    let mut distance = 0.;
    while distance < 99. {
        tokio::select! {
            result = &mut task => panic!("early completion: {result:?}"),
            e = events.next() => {
                let InputKind::Motion {dx,..} = e.unwrap().unwrap().kind else {panic!("unexpected input")};
                distance += dx;
            }
        }
    }
    assert!(
        hud.cues
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c.kind, HudCueKind::Pointer { at: (-201, -20) }))
    );
    advance(Duration::from_millis(150)).await;
    desktop.inject_physical(InputKind::Key {
        key: "Escape".into(),
        pressed: true,
    });
    assert!(
        timeout(Duration::from_millis(40), task)
            .await
            .unwrap()
            .is_err()
    );
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    while let Some(Some(e)) = events.next().now_or_never() {
        assert!(!matches!(e.unwrap().kind, InputKind::Button { .. }));
    }
    assert!(desktop.recorded().is_empty());
}

#[tokio::test(start_paused = true)]
async fn sampled_click_uses_the_motor_clock_through_the_desktop_driver() {
    let io = harness(vec![samples(vec![row(0, 0.9, true), row(40, 0.9, false)])]);
    let desktop = Arc::new(FakeDesktop::with_monitors(vec![monitor(0, 800)]).unwrap());
    let mut events = desktop.events();
    let owner = start_control(
        ControlConfig {
            pacing: ActionPacing::Calm,
            ..support::config()
        },
        desktop.clone(),
        io.clone(),
        None,
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        submit(&owner, clicks(1)).await.unwrap(),
        ResultMsg::Verified(_)
    ));
    let first = events.next().await.unwrap().unwrap();
    assert!(matches!(first.kind, InputKind::Motion { dx: 719., .. }));
    let pressed = events.next().await.unwrap().unwrap();
    assert!(matches!(
        pressed.kind,
        InputKind::Button { pressed: true, .. }
    ));
    assert!(pressed.at - first.at < Duration::from_millis(120));
    assert!(desktop.held_buttons().is_empty());
}

#[tokio::test(start_paused = true)]
async fn continuous_release_accepts_120_ms_drift_and_rejects_121_even_in_calm() {
    for drift in [120, 121] {
        let io = harness(vec![samples(vec![row(0, 0.1, true), row(50, 0.1, false)])]);
        let control = io
            .start_with_config(ControlConfig {
                pacing: ActionPacing::Calm,
                ..support::config()
            })
            .await;
        let task = tokio::spawn(async move { submit(&control, clicks(1)).await });
        while io.applied.lock().unwrap().len() < 2 {
            assert!(!task.is_finished());
            tokio::task::yield_now().await;
        }
        advance(Duration::from_millis(50 + drift)).await;
        let result = task.await.unwrap();
        if drift == 120 {
            result.unwrap();
        } else {
            assert!(
                matches!(result,Err(ControlError::Model(ModelError::Protocol(msg))) if msg == "Expired trajectory input")
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_trail_and_canvas_replay_without_raw_input() -> Result<(), Box<dyn std::error::Error>>
{
    use deskdive::telemetry::history::*;
    use x11rb::{
        connection::Connection,
        protocol::{
            xinput::{ConnectionExt as _, Device, EventMask, XIEventMask as Mask},
            xproto::{ConnectionExt as _, ImageFormat},
        },
    };
    const CHILD: &str = "DESKDIVE_XVFB_TRAIL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new("xvfb-run")
            .args(["-a", "-n", "182", "-s", "-screen 0 800x600x24"])
            .arg(std::env::current_exe()?)
            .args([
                "--exact",
                "native_trail_and_canvas_replay_without_raw_input",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .status();
        if matches!(&status,Err(e) if e.kind()==std::io::ErrorKind::NotFound) {
            eprintln!("Skipping native Canvas test because xvfb-run is unavailable.");
            return Ok(());
        }
        assert!(status?.success());
        return Ok(());
    }
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    // Advertise compositing in the isolated server so the ARGB canvas stays transparent.
    let cm = conn.intern_atom(false, b"_NET_WM_CM_S0")?.reply()?.atom;
    conn.set_selection_owner(root, cm, x11rb::CURRENT_TIME)?
        .check()?;
    conn.xinput_xi_query_version(2, 1)?.reply()?;
    conn.xinput_xi_select_events(
        root,
        &[EventMask {
            deviceid: Device::ALL_MASTER.into(),
            mask: vec![
                Mask::RAW_MOTION
                    | Mask::RAW_BUTTON_PRESS
                    | Mask::RAW_BUTTON_RELEASE
                    | Mask::RAW_KEY_PRESS
                    | Mask::RAW_KEY_RELEASE,
            ],
        }],
    )?
    .check()?;
    let overlay = NativeOverlay::new()?;
    overlay.set_motion_trail(true);
    let scene = |pill| Scene {
        revision: 1,
        bounds: Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        },
        shapes: vec![],
        pill,
    };
    overlay
        .present_hud(scene(PillState::Running), HudContext::default())
        .await?;
    let canvas = conn
        .query_tree(root)?
        .reply()?
        .children
        .into_iter()
        .find(|&w| {
            let g = conn.get_geometry(w).unwrap().reply().unwrap();
            g.width == 800 && g.height == 600 && g.depth == 32
        })
        .expect("transparent canvas");
    let pixel = |x, y| -> [u8; 4] {
        conn.get_image(ImageFormat::Z_PIXMAP, canvas, x, y, 1, 1, u32::MAX)
            .unwrap()
            .reply()
            .unwrap()
            .data
            .try_into()
            .unwrap()
    };
    let send = |seq, at| {
        overlay.feedback(HudCue {
            generation_id: 0,
            seq,
            at: Instant::now(),
            kind: HudCueKind::Pointer { at },
        })
    };
    let burst = |seq| {
        send(seq, (100, 200));
        send(seq + 1, (200, 200));
        send(seq + 2, (200, 300));
    };
    let wait = |ms| tokio::time::sleep(Duration::from_millis(ms));
    burst(1);
    wait(130).await;
    let [b, g, r, a] = pixel(150, 200);
    assert!(
        a > 0 && pixel(200, 250)[3] > a,
        "both tapered legs must survive coalescing"
    );
    for (channel, expected) in [(r, 125), (g, 211), (b, 252)] {
        assert!((i32::from(channel) * 255 / i32::from(a) - expected).abs() <= 4);
    }
    assert!(
        (208..234).all(|x| pixel(x, 300)[3] == 0),
        "pointer samples alone must not emit a landing ripple"
    );
    overlay.feedback(HudCue {
        generation_id: 0,
        seq: 4,
        at: Instant::now(),
        kind: HudCueKind::Click { at: (200, 300) },
    });
    wait(80).await;
    assert!(
        (208..234).any(|x| pixel(x, 300)[3] > 0),
        "click receipt ripple"
    );
    wait(190).await;
    assert!((1..a).contains(&pixel(150, 200)[3]));
    wait(400).await;
    assert_eq!(pixel(150, 200)[3], 0);
    burst(5);
    wait(100).await;
    assert!(pixel(150, 200)[3] > 0);
    overlay.set_motion_trail(false);
    burst(8);
    wait(100).await;
    assert_eq!(pixel(150, 200)[3], 0);
    overlay.set_motion_trail(true);
    burst(11);
    wait(100).await;
    assert!(pixel(150, 200)[3] > 0);

    overlay.present(scene(PillState::Ready)).await?;
    let steps = [0.25, 0.5, 0.75]
        .into_iter()
        .map(|x| HistoryStep {
            version: HistoryVersion::V1,
            action: HistoryAction::Click,
            descriptor: HistoryDescriptor::Point(HistoryPoint::try_from([x, 0.5]).unwrap()),
            display_ref: 0,
            offset_ms: 0,
            disposition: HistoryDisposition::Executed,
            confirmed: false,
            dry_run: false,
        })
        .collect::<Vec<_>>();
    overlay
        .start_visual_replay(HistorySteps::try_from(steps)?)
        .await?;
    assert!(pixel(200, 266)[3] > 0);
    assert_eq!(pixel(400, 266)[3], 0);
    wait(1350).await;
    assert!(pixel(300, 300)[3] > 0 && pixel(400, 266)[3] > 0);
    assert_eq!(pixel(600, 266)[3], 0);
    wait(800).await;
    assert!(pixel(500, 300)[3] > 0 && pixel(600, 266)[3] > 0);
    overlay.cancel_visual_replay();
    wait(80).await;
    for (x, y) in [(200, 266), (400, 266), (600, 266), (300, 300), (500, 300)] {
        assert_eq!(pixel(x, y)[3], 0);
    }
    assert!(
        conn.poll_for_event()?.is_none(),
        "unexpected raw mouse or keyboard input"
    );
    Ok(())
}
