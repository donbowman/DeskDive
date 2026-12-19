#[path = "control_support.rs"]
pub mod support;

use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use deskdive::{
    audio::{AudioBackend, AudioError, Pcm},
    control::*,
    desktop::{
        Capabilities, CaptureRequest, DesktopBackend, DesktopError, FakeDesktop, FocusCandidate,
        InputEvent, InputKind, InputSource, MouseButton, NormPoint, NormRect, Observation,
        PointerState, Primitive, Receipt, Rect, WindowInfo,
    },
    models::{
        BrainEvent, BrainInput, Ctx, Input, ModelBundle, ModelCapabilities, ModelError, MotorEvent,
        MotorGoal, MotorStatus, NoopDecider, Output, ProfileConfig, Target, TimedPointerState,
        Verdict, verify,
    },
    overlay::{HudCueKind, OverlayEvent, OverlayShape, PillState},
    ui_copy::ERR_DRIFT_CANCELLED,
};
use futures::{Stream, StreamExt, future::BoxFuture, stream::BoxStream};
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout};

use support::*;

fn withdraw(command_id: impl Into<String>) -> BrainEvent {
    BrainEvent::ToolWithdrawn {
        command_id: command_id.into(),
        turn_id: 1,
    }
}

#[tokio::test]
async fn stale_generation_or_scene_is_rejected_without_side_effects() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let status = control.status().await.unwrap();
    let trace = io.trace.lock().unwrap().clone();
    let mut generation = envelope(&status);
    generation.generation_id += 1;
    let mut scene = envelope(&status);
    scene.scene_revision += 1;
    for (header, update) in [
        (generation, Update::Ready(Action::Text("stale".into()))),
        (scene, Update::Ready(Action::Clear)),
        (
            envelope(&status),
            Update::SceneDelta {
                base_revision: status.scene_revision + 1,
                changes: vec![],
            },
        ),
    ] {
        let result = control.submit(header, update).await.unwrap();
        assert!(
            matches!(result, ResultMsg::Nack { current_generation, current_revision, .. }
            if current_generation == status.generation_id && current_revision == status.scene_revision)
        );
    }
    assert_eq!(control.status().await.unwrap(), status);
    assert_eq!(*io.trace.lock().unwrap(), trace);
}

#[tokio::test]
async fn capture_excludes_the_hud_and_restores_even_after_a_backend_error() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let frame = control.observe(CaptureRequest::default()).await.unwrap();
    let result = control
        .observe(CaptureRequest {
            monitor_id: Some("missing".into()),
            max_size: None,
            region: None,
        })
        .await;
    assert!(matches!(
        result,
        Err(ControlError::Desktop(DesktopError::Unavailable(_)))
    ));
    assert_eq!(
        control.status().await.unwrap().observation_id,
        Some(frame.observation_id)
    );
    assert!(
        io.trace
            .lock()
            .unwrap()
            .ends_with(&["hide", "observe", "restore", "hide", "observe", "restore"])
    );
}

// A single voiced packet larger than the onset gate (300 ms at 16 kHz).
// Once awake the dialogue receives raw PCM of any size.
fn voiced_onset() -> Pcm {
    vec![2_048; 4_800]
}

fn duplex_harness() -> Arc<Harness> {
    Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            brain_audio_input: true,
            ..Default::default()
        },
        ..Default::default()
    })
}

async fn dormant_control() -> (Arc<Harness>, ControlHandle) {
    use deskdive::models::{ConnectionId, brain::history::EpochId};
    let io = duplex_harness();
    let control = io.start().await;
    control
        .command("describe the display".into())
        .await
        .unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain
        .unbounded_send(BrainEvent::EpochStarted {
            connection_id: ConnectionId(1),
            prompt_epoch: EpochId(1),
        })
        .unwrap();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    until_state(&control, SessionState::Listening).await;
    (io, control)
}

#[tokio::test]
async fn instant_commands_accept_client_captures_during_dormancy() {
    for command in ["scroll down", "clear"] {
        let (io, control) = dormant_control().await;
        let before = control.status().await.unwrap();
        let frame = control.observe(CaptureRequest::default()).await.unwrap();
        assert_ne!(before.observation_id, Some(frame.observation_id));
        control.command(command.into()).await.unwrap();
        until_state(&control, SessionState::Listening).await;
        if command == "scroll down" {
            assert!(matches!(
                io.applied.lock().unwrap().as_slice(),
                [(_, Primitive::Scroll { delta: -3, .. })]
            ));
        } else {
            assert!(control.status().await.unwrap().scene_revision > before.scene_revision);
        }
        assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn dormant_wake_drains_hidden_capture_before_presenting_the_next_turn() {
    for voice in [false, true] {
        let (io, control) = dormant_control().await;

        io.trace.lock().unwrap().clear();
        io.stall_capture.store(true, Ordering::Relaxed);
        let observer = control.clone();
        let capture =
            tokio::spawn(async move { observer.observe(CaptureRequest::default()).await });
        until_logged(&io, "capturing").await;
        io.stall_capture.store(false, Ordering::Relaxed);
        if voice {
            io.microphones.lock().unwrap()[0]
                .unbounded_send(voiced_onset())
                .unwrap();
        } else {
            control.command("describe again".into()).await.unwrap();
        }
        let result = timeout(Duration::from_secs(2), capture)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            result,
            Err(ControlError::Model(ModelError::Cancelled))
        ));
        until_inputs(&io, 4).await;
        assert_eq!(io.microphones.lock().unwrap().len(), 1);
        assert_eq!(
            matches!(io.brain_inputs.lock().unwrap()[2], BrainInput::Audio(_)),
            voice
        );
        let trace = io.trace.lock().unwrap();
        let hud: Vec<_> = trace
            .iter()
            .copied()
            .filter(|event| matches!(*event, "hide" | "restore" | "present"))
            .collect();
        assert_eq!(hud, ["hide", "restore", "present", "hide", "restore"]);
    }
}

#[tokio::test]
async fn capture_errors_reach_the_console_before_prompt_and_review_pauses() {
    for phase in ["voice", "command", "proposal", "confirmation"] {
        let io = duplex_harness();
        let control = io.start().await;
        let mut events = control.events().await.unwrap();
        let fail_capture = || io.fail_capture.store(true, Ordering::Relaxed);
        let result = match phase {
            "voice" => {
                fail_capture();
                io.microphones.lock().unwrap()[0]
                    .unbounded_send(voiced_onset())
                    .unwrap();
                None
            }
            "command" => {
                fail_capture();
                control.command("go".into()).await.err()
            }
            "proposal" => {
                fail_capture();
                submit(&control, delete()).await.err()
            }
            _ => {
                let id = review(&control, delete()).await;
                fail_capture();
                click_confirm(&io, &control, id)
                    .await
                    .err()
                    .map(|error| Arc::try_unwrap(error).unwrap())
            }
        };
        if phase != "voice" {
            assert!(matches!(
                result,
                Some(ControlError::Desktop(DesktopError::Unavailable(_)))
            ));
        }
        until_state(&control, SessionState::Paused).await;
        let mut errors = Vec::new();
        loop {
            match events.try_recv().unwrap() {
                SessionEvent::State(SessionState::Paused) => break,
                SessionEvent::Error(error) => errors.push(error),
                _ => {}
            }
        }
        assert_eq!(errors, ["Desktop unavailable: missing monitor"], "{phase}");
        assert!(io.applied.lock().unwrap().is_empty());
        assert!(io.brains.lock().unwrap().is_empty());
    }
}

fn semantic(intent: &str, target: &str) -> Update {
    Update::SemanticAction {
        intent: intent.into(),
        target: target.into(),
        expected_effect: "Done".into(),
    }
}

async fn submit(control: &ControlHandle, update: Update) -> Result<ResultMsg, ControlError> {
    control
        .submit(envelope(&control.status().await.unwrap()), update)
        .await
}

#[tokio::test]
async fn native_focus_and_paste_bypass_motor_and_use_the_source_observation() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let result = submit(&control, semantic("focus_window", "Editor"))
        .await
        .unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)));
    let id = control.status().await.unwrap().observation_id.unwrap();
    let result = submit(&control, semantic("clipboard_paste", "hello"))
        .await
        .unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)));
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(id, Primitive::Text("hello".into()))]
    );
    let trace = io.trace.lock().unwrap();
    assert!(!trace.contains(&"motor"));
    assert!(trace.contains(&"verify"));
}

/// A desktop that can be captured but not driven, such as native Wayland for
/// now, has no physical-takeover monitoring and no HUD. Nothing may reach the
/// desktop from it: not input, and not the launchers behind semantic actions.
#[tokio::test]
async fn a_capture_only_desktop_can_be_watched_but_never_driven() {
    let io = Arc::new(Harness::default());
    io.capture_only.store(true, Ordering::Relaxed);
    let control = io.start().await;
    control.observe(CaptureRequest::default()).await.unwrap();
    let before = control.status().await.unwrap();
    let query = || Target::Query("OK".into());
    let point = NormPoint { x: 0.5, y: 0.5 };
    let acting = [
        Update::Ready(Action::Move { target: query() }),
        Update::Ready(Action::Click {
            target: query(),
            button: MouseButton::Left,
            count: 1,
        }),
        Update::Ready(Action::Drag {
            from: query(),
            to: query(),
        }),
        Update::Ready(Action::Scroll {
            target: query(),
            delta: 3,
        }),
        Update::Ready(Action::Key {
            chord: vec!["Ctrl".into(), "a".into()],
        }),
        Update::Ready(Action::Text("hello".into())),
        // Each of these would start a process or send input.
        semantic("open_url", "deskdive-test://never"),
        semantic("launch_app", "deskdive-no-such-app"),
        semantic("focus_window", "Editor"),
        semantic("clipboard_paste", "hello"),
        semantic("click", "OK"),
        // Even one that would otherwise be held for review first.
        Update::SemanticAction {
            intent: "click".into(),
            target: "OK".into(),
            expected_effect: "Submit payment".into(),
        },
    ];
    for update in acting {
        let result = submit(&control, update.clone()).await;
        assert!(
            matches!(&result, Err(ControlError::Desktop(DesktopError::Unavailable(m)))
                if m.contains("not available")),
            "{update:?} -> {result:?}"
        );
    }
    let after = control.status().await.unwrap();
    assert_eq!(
        (after.state, after.next_seq),
        (before.state, before.next_seq)
    );
    assert!(io.applied.lock().unwrap().is_empty() && io.goals.lock().unwrap().is_empty());
    assert!(!matches!(
        io.scenes
            .lock()
            .unwrap()
            .last()
            .map(|scene| scene.pill.clone()),
        Some(PillState::Reviewing(_))
    ));

    // Looking, drawing and stopping stay available.
    let drawn = submit(
        &control,
        Update::Ready(Action::Circle {
            center: point,
            radius_px: 10.0,
        }),
    )
    .await;
    assert!(drawn.is_ok(), "{drawn:?}");
    let waited = submit(
        &control,
        Update::Ready(Action::Wait(Duration::from_millis(1))),
    )
    .await;
    assert!(waited.is_ok(), "{waited:?}");
    control.observe(CaptureRequest::default()).await.unwrap();
    let stopped = submit(&control, Update::Ready(Action::Stop)).await;
    assert!(stopped.is_ok(), "{stopped:?}");
}

/// The same updates are not refused where input is available.
#[tokio::test]
async fn the_capture_only_check_leaves_a_driveable_desktop_alone() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for update in [
        semantic("clipboard_paste", "hello"),
        Update::Ready(Action::Text("typed".into())),
    ] {
        let result = submit(&control, update).await;
        assert!(result.is_ok(), "{result:?}");
    }
    assert_eq!(io.applied.lock().unwrap().len(), 2);
}

async fn until_state(control: &ControlHandle, state: SessionState) -> ControlStatus {
    timeout(Duration::from_secs(2), async {
        loop {
            let status = control.status().await.unwrap();
            if status.state == state {
                break status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("state transition timed out")
}

async fn until_logged(io: &Harness, entry: &str) {
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&entry) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("event timed out")
}

#[tokio::test]
async fn only_physical_motion_over_the_deadband_cancels_even_a_blocked_actuator() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    submit(
        &control,
        Update::Ready(Action::Circle {
            center: NormPoint { x: 0.5, y: 0.25 },
            radius_px: 8.,
        }),
    )
    .await
    .unwrap();
    let before = control.status().await.unwrap();
    assert_eq!(io.scenes.lock().unwrap().last().unwrap().shapes.len(), 1);
    let active = control.clone();
    let pending =
        tokio::spawn(
            async move { submit(&active, Update::Ready(Action::Text("slow".into()))).await },
        );
    until_logged(&io, "holding").await;
    io.input.push(InputEvent {
        server_time_ms: None,
        source: InputSource::Synthetic,
        at: Instant::now(),
        kind: InputKind::Motion { dx: 300., dy: 300. },
    });
    io.physical(InputKind::Motion { dx: 6., dy: 0. });
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    io.physical(InputKind::Motion { dx: 5., dy: 5. });
    let paused = until_state(&control, SessionState::Paused).await;
    assert!(paused.generation_id > before.generation_id);
    assert!(paused.scene_revision > before.scene_revision);
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
    assert!(pending.await.unwrap().is_err());
    assert!(matches!(
        control
            .submit(envelope(&before), Update::Ready(Action::Clear))
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert!(io.applied.lock().unwrap().is_empty());
}

fn key(key: &str) -> InputKind {
    InputKind::Key {
        key: key.into(),
        pressed: true,
    }
}

#[tokio::test(start_paused = true)]
async fn double_escape_ignores_synthetic_keys_and_escapes_outside_the_window() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let mut events = control.events().await.unwrap();
    io.physical(key("Escape"));
    io.input.push(InputEvent {
        server_time_ms: None,
        kind: key("Escape"),
        source: InputSource::Synthetic,
        at: Instant::now(),
    });
    tokio::time::advance(config().double_escape_window + Duration::from_millis(1)).await;
    io.physical(key("Escape"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(matches!(
        events.try_recv(),
        Ok(SessionEvent::State(SessionState::Paused))
    ));
    io.physical(key("Escape"));
    until_state(&control, SessionState::Terminated).await;
    assert!(matches!(
        events.try_recv(),
        Ok(SessionEvent::State(SessionState::Terminated))
    ));
    assert!(io.trace.lock().unwrap().contains(&"flush"));
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(matches!(
        submit(&control, Update::Ready(Action::Text("blocked".into()))).await,
        Err(ControlError::Blocked(SessionState::Terminated))
    ));
    assert!(matches!(
        control.command("blocked".into()).await,
        Err(ControlError::Blocked(SessionState::Terminated))
    ));
    assert!(control.begin_edit().await.is_err());
    assert!(io.applied.lock().unwrap().is_empty());
    control.resume().await.unwrap();
    submit(&control, Update::Ready(Action::Text("allowed".into())))
        .await
        .unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    io.hud.push(OverlayEvent::StopClicked);
    until_state(&control, SessionState::Terminated).await;
}

#[tokio::test]
async fn cancelling_pill_edit_pauses_and_discards_late_submission() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    io.hud.push(OverlayEvent::CancelEdit);
    until_state(&control, SessionState::Paused).await;
    io.hud.push(OverlayEvent::ResumeClicked);
    until_state(&control, SessionState::Ready).await;
    io.hud.push(OverlayEvent::SubmitCommand("stale".into()));
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    assert!(io.brains.lock().unwrap().is_empty());
}

#[tokio::test]
async fn begin_edit_releases_before_focus_and_locks_execution_until_submit_or_resume() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    submit(&control, Update::Begin(Kind::Action)).await.unwrap();
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    assert_eq!(
        io.scenes.lock().unwrap().last().unwrap().pill,
        PillState::Editing
    );
    assert!(
        io.trace
            .lock()
            .unwrap()
            .ends_with(&["release", "flush", "present"])
    );
    assert!(matches!(
        submit(&control, Update::Ready(Action::Clear)).await,
        Err(ControlError::Blocked(SessionState::Editing))
    ));
    io.hud.push(OverlayEvent::ResumeClicked);
    until_state(&control, SessionState::Ready).await;
    submit(&control, Update::Begin(Kind::Action)).await.unwrap();
    io.physical(key("a"));
    until_state(&control, SessionState::Paused).await;
}

fn delete() -> Update {
    Update::Ready(Action::Key {
        chord: vec!["Shift".into(), "Delete".into()],
    })
}

async fn review(control: &ControlHandle, update: Update) -> u64 {
    let result = submit(control, update).await.unwrap();
    assert!(matches!(result, ResultMsg::Nack { .. }));
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Reviewing);
    status.review_id.unwrap()
}

#[tokio::test]
async fn review_frees_the_pointer_before_showing_the_prompt_and_requires_the_matching_id() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let id = review(&control, delete()).await;
    assert!(io.applied.lock().unwrap().is_empty());
    {
        let trace = io.trace.lock().unwrap();
        let released = trace.iter().position(|entry| *entry == "release").unwrap();
        let prompt = trace.iter().rposition(|entry| *entry == "present").unwrap();
        assert!(released < prompt);
    }
    assert!(matches!(&io.scenes.lock().unwrap().last().unwrap().pill,
        PillState::Reviewing(prompt) if prompt.review_id == id && prompt.deadline > Instant::now()));
    // The user must be able to reach Confirm with the pointer.
    io.physical(InputKind::Motion {
        dx: 260.,
        dy: -380.,
    });
    io.physical(InputKind::Button {
        button: MouseButton::Left,
        pressed: true,
        on_overlay: true,
    });
    assert_eq!(control.status().await.unwrap().review_id, Some(id));
    io.confirm(id + 1);
    assert!(control.resume().await.is_err());
    assert!(matches!(
        submit(&control, Update::Ready(Action::Clear)).await,
        Err(ControlError::Blocked(SessionState::Reviewing))
    ));
    assert!(io.applied.lock().unwrap().is_empty());
    io.confirm(id);
    until_logged(&io, "apply").await;
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Ready);
    assert_eq!(after.review_id, None);
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(
            2,
            Primitive::Key {
                chord: vec!["Shift".into(), "Delete".into()]
            }
        )]
    );
    io.confirm(id);
    control.status().await.unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn changing_the_focus_or_target_pixels_blocks_confirm_and_discards_the_proposal() {
    for focus_changed in [true, false] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let id = review(&control, delete()).await;
        if focus_changed {
            io.window.store(2, Ordering::Relaxed);
        } else {
            io.pixel.store(255, Ordering::Relaxed);
        }
        let result = click_confirm(&io, &control, id).await.unwrap();
        assert_eq!(result, ResultMsg::Failed(ERR_DRIFT_CANCELLED.into()));
        let paused = control.status().await.unwrap();
        assert_eq!(paused.state, SessionState::Paused);
        assert_eq!(paused.review_id, None);
        control.resume().await.unwrap();
        assert!(click_confirm(&io, &control, id).await.is_err());
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn timeout_does_not_execute_and_late_confirmation_cannot_revive_review() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let id = review(
        &control,
        Update::Ready(Action::Text("sudo rm -rf dir".into())),
    )
    .await;
    tokio::time::advance(config().review_timeout - Duration::from_millis(1)).await;
    assert_eq!(control.status().await.unwrap().review_id, Some(id));
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(click_confirm(&io, &control, id).await.is_err());
    io.confirm(id);
    tokio::time::advance(Duration::from_secs(30)).await;
    assert_eq!(control.status().await.unwrap().review_id, None);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_paths_discard_reviews_including_clicks_outside_the_hud() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for event in 0..5 {
        let id = review(&control, delete()).await;
        match event {
            0 => control.cancel_review(id).await.unwrap(),
            1 => io.hud.push(OverlayEvent::CancelClicked(id)),
            2 => io.physical(InputKind::Button {
                button: MouseButton::Left,
                pressed: true,
                on_overlay: false,
            }),
            3 => io.physical(InputKind::Scroll { delta: 1 }),
            _ => io.physical(key("Escape")),
        }
        let status = until_state(&control, SessionState::Paused).await;
        assert_eq!(status.review_id, None);
        control.resume().await.unwrap();
        assert!(click_confirm(&io, &control, id).await.is_err());
    }
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn destructive_intents_labels_shell_commands_and_chords_only_allow_locate_before_approval() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for update in [
        semantic("Send", "draft"),
        semantic("Submit", "form"),
        semantic("Purchase", "order"),
        semantic("delete_file", "archive"),
        semantic("grant_permission", "share"),
        semantic("clipboard_paste", "mkfs.ext4 /dev/example"),
        Update::Ready(Action::Text("dd if=example of=target".into())),
        Update::Ready(Action::Text("chmod 777 file".into())),
        Update::Ready(Action::Key {
            chord: vec!["CTRL".into(), "Backspace".into()],
        }),
        Update::Ready(Action::Click {
            target: Target::Query("Send email".into()),
            button: MouseButton::Left,
            count: 1,
        }),
    ] {
        let id = review(&control, update).await;
        control.cancel_review(id).await.unwrap();
        control.resume().await.unwrap();
    }
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(
        io.goals
            .lock()
            .unwrap()
            .iter()
            .all(|g| matches!(g, MotorGoal::Locate { .. }))
    );
}

#[tokio::test]
async fn emergency_stop_preempts_confirmation_capture_and_restores_the_overlay() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let id = review(&control, delete()).await;
    io.stall_capture.store(true, Ordering::Relaxed);
    io.confirm(id);
    until_logged(&io, "capturing").await;
    io.hud.push(OverlayEvent::StopClicked);
    let stopped = until_state(&control, SessionState::Terminated).await;
    assert_eq!(stopped.review_id, None);
    assert!(io.applied.lock().unwrap().is_empty());
    let trace = io.trace.lock().unwrap();
    assert_eq!(trace.iter().filter(|x| **x == "hide").count(), 2);
    assert_eq!(trace.iter().filter(|x| **x == "restore").count(), 2);
}

#[tokio::test]
async fn destructive_query_waits_for_confirmation_and_uses_the_rechecked_frame() {
    let hud = Arc::new(Recorder::default());
    let control = hud.start().await;
    control.command("send my draft".into()).await.unwrap();
    let accepted = control.status().await.unwrap();
    hud.cues.lock().unwrap().clear();
    let result = submit(&control, query_click("Send message")).await.unwrap();
    assert!(matches!(result, ResultMsg::Nack { .. }));
    let (scene, context) = hud.last();
    let PillState::Reviewing(review) = scene.pill else {
        panic!("missing local review")
    };
    assert_eq!(context.command.as_deref(), Some("send my draft"));
    assert!(context.review_target().is_some());
    assert_eq!(hud.io.goals.lock().unwrap().len(), 1);
    assert!(hud.io.applied.lock().unwrap().is_empty());
    assert!(hud.cues.lock().unwrap().is_empty());

    let result = click_confirm(&hud.io, &control, review.review_id)
        .await
        .unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)));
    assert_eq!(hud.last().0.pill, PillState::Running);
    assert_eq!(hud.last().1.command.as_deref(), Some("send my draft"));
    assert_eq!(hud.io.goals.lock().unwrap().len(), 1);
    assert!(matches!(
        hud.io.applied.lock().unwrap().as_slice(),
        [(3, Primitive::Click { .. })]
    ));
    let cues = hud.cues.lock().unwrap();
    assert!(
        cues.iter()
            .all(|c| c.generation_id == accepted.generation_id)
    );
    assert!(cues.iter().any(|c| matches!(c.kind, HudCueKind::Target(_))));
    assert!(
        cues.iter()
            .any(|c| matches!(c.kind, HudCueKind::Click { at: (140, 369) }))
    );
}

#[tokio::test]
async fn cancelling_during_review_recheck_cannot_leak_action_cues() {
    let hud = Arc::new(Recorder::default());
    let control = hud.start().await;
    submit(&control, query_click("Delete")).await.unwrap();
    let review = control.status().await.unwrap();
    let id = review.review_id.unwrap();
    assert_eq!(hud.io.goals.lock().unwrap().len(), 1);
    assert!(hud.last().1.review_target().is_some());
    assert!(hud.io.applied.lock().unwrap().is_empty());
    hud.io
        .stall_capture
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let mut pending = control.review_outcomes();
    hud.io.confirm(id);
    until_logged(&hud.io, "capturing").await;
    control.cancel_review(id).await.unwrap();
    let (attempt, result) = pending.recv().await.unwrap();
    assert_eq!(attempt, id);
    assert!(result.is_err());
    assert_eq!(hud.last().0.pill, PillState::Paused);
    assert!(hud.last().1.command.is_none());
    assert!(hud.last().1.generation_id > review.generation_id);
    assert!(click_confirm(&hud.io, &control, id).await.is_err());
    assert_eq!(hud.io.goals.lock().unwrap().len(), 1);
    assert!(hud.io.applied.lock().unwrap().is_empty());
    assert!(hud.cues.lock().unwrap().is_empty());
}

#[tokio::test]
async fn confirmed_semantic_send_is_grounded_once_then_verified_against_the_fresh_frame() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let id = review(&control, semantic("send", "Send message")).await;
    let result = click_confirm(&io, &control, id).await.unwrap();
    assert!(matches!(
        result,
        ResultMsg::Verified(Evidence {
            observation_id: 3,
            verdict: Verdict::Confirmed { .. },
            ..
        })
    ));
    let applied = io.applied.lock().unwrap();
    let [
        (
            2,
            Primitive::Click {
                point,
                button: MouseButton::Left,
                count: 1,
            },
        ),
    ] = applied.as_slice()
    else {
        panic!("unexpected input {applied:?}")
    };
    assert_eq!(
        point
            .to_pixel(io.checks.lock().unwrap()[0].before.bounds)
            .unwrap(),
        (140, 369)
    );
    assert_eq!(
        *io.goals.lock().unwrap(),
        [MotorGoal::Locate {
            query: Target::Query("Send message".into())
        }]
    );
    let checks = io.checks.lock().unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].before.observation_id, 2);
    assert_eq!(checks[0].after.observation_id, 3);
    assert_eq!(checks[0].expected_effect, "Done");
    assert_eq!(
        checks[0].target_roi,
        Some(Rect {
            x: 60,
            y: 309,
            width: 160,
            height: 120
        })
    );
}

#[tokio::test]
async fn grounded_click_confirms_a_change_inside_its_box_without_a_visual_worker() {
    let io = Arc::new(Harness::default());
    let profile: ProfileConfig =
        toml::from_str("adapter='systemone'\nendpoint='http://127.0.0.1:1'").unwrap();
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        None,
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: verify::build(&profile, None).unwrap(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let before = control.observe(CaptureRequest::default()).await.unwrap();
    *io.motor_events.lock().unwrap() = Some(vec![
        MotorEvent::Target {
            observation_id: before.observation_id,
            point: NormPoint { x: 0.7, y: 0.5 },
            bounds: Some(Rect {
                x: 290,
                y: 240,
                width: 140,
                height: 30,
            }),
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    // The changed pixel at (31, 23) lies inside the target box, over 80
    // desktop pixels left of the click on this downscaled capture.
    io.pixel.store(255, Ordering::Relaxed);
    let result = submit(&control, query_click("Downloads")).await.unwrap();
    assert!(
        matches!(
            result,
            ResultMsg::Verified(Evidence {
                verdict: Verdict::Confirmed { .. },
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn drag_verifies_both_target_boxes_clipped_to_the_captured_display() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let before = control.observe(CaptureRequest::default()).await.unwrap();
    let target = |point, bounds| MotorEvent::Target {
        observation_id: before.observation_id,
        point,
        bounds: Some(bounds),
    };
    *io.motor_events.lock().unwrap() = Some(vec![
        target(
            NormPoint { x: 0., y: 0. },
            Rect {
                x: -40,
                y: 0,
                width: 70,
                height: 60,
            },
        ),
        target(
            NormPoint { x: 0.5, y: 0.5 },
            Rect {
                x: 260,
                y: 220,
                width: 60,
                height: 80,
            },
        ),
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    let action = Action::Drag {
        from: Target::Query("handle".into()),
        to: Target::Query("panel".into()),
    };
    let result = submit(&control, Update::Ready(action)).await.unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
    assert_eq!(
        io.checks.lock().unwrap()[0].target_roi,
        Some(Rect {
            x: -20,
            y: 10,
            width: 340,
            height: 290
        })
    );
}

#[tokio::test]
async fn confirmed_drag_verifies_the_full_union_of_both_pinned_boxes() {
    let io = Arc::new(Harness::default());
    let control = io
        .start_with_config(ControlConfig {
            execution_mode: ExecutionMode::StepConfirm,
            ..config()
        })
        .await;
    let drag = Update::Ready(Action::Drag {
        from: Target::Query(r#"{"bounds":{"x":10,"y":310,"width":81,"height":51}}"#.into()),
        to: Target::Query(r#"{"bounds":{"x":300,"y":60,"width":121,"height":81}}"#.into()),
    });
    let id = review(&control, drag).await;
    let result = click_confirm(&io, &control, id).await.unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
    assert_eq!(
        io.checks.lock().unwrap()[0].target_roi,
        Some(Rect {
            x: 10,
            y: 60,
            width: 411,
            height: 301,
        })
    );
}

#[tokio::test]
async fn stale_motor_observation_cannot_inject_into_a_different_frame() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    *io.motor_events.lock().unwrap() = Some(vec![
        MotorEvent::Target {
            observation_id: 77,
            point: NormPoint { x: 0., y: 0. },
            bounds: None,
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    let result = submit(
        &control,
        Update::Ready(Action::Move {
            target: Target::Query("icon".into()),
        }),
    )
    .await;
    assert!(matches!(result, Ok(ResultMsg::Nack { .. })));
    assert!(io.applied.lock().unwrap().is_empty());
}

fn samples() -> Vec<MotorEvent> {
    let row = |ms, x, left, scroll| TimedPointerState {
        offset: Duration::from_millis(ms),
        state: PointerState {
            point: NormPoint { x, y: 0.5 },
            left,
            right: false,
            scroll,
        },
    };
    vec![
        MotorEvent::Samples {
            observation_id: 1,
            timed_pointer_states: vec![row(0, 0.2, true, 0), row(500, 0.9, false, 3)],
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]
}

async fn trajectory() -> (
    Arc<Harness>,
    ControlHandle,
    tokio::task::JoinHandle<Result<ResultMsg, ControlError>>,
) {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            continuous_motor: true,
            ..Default::default()
        },
        motor_events: std::sync::Mutex::new(Some(samples())),
        ..Default::default()
    });
    let control = io.start().await;
    let active = control.clone();
    let pending = tokio::spawn(async move {
        submit(
            &active,
            Update::Ready(Action::Drag {
                from: Target::Query("handle".into()),
                to: Target::Query("panel".into()),
            }),
        )
        .await
    });
    timeout(Duration::from_secs(1), async {
        while io.applied.lock().unwrap().len() < 2 {
            assert!(
                !pending.is_finished(),
                "trajectory ended before button down"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    (io, control, pending)
}

#[tokio::test(start_paused = true)]
async fn timed_trajectory_applies_button_edges_and_scroll_once_at_capture_offsets() {
    let (io, _control, pending) = trajectory().await;
    tokio::time::advance(Duration::from_millis(499)).await;
    assert_eq!(io.applied.lock().unwrap().len(), 2);
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(matches!(
        pending.await.unwrap().unwrap(),
        ResultMsg::Verified(_)
    ));
    let end = NormPoint { x: 0.9, y: 0.5 };
    assert_eq!(
        io.checks.lock().unwrap()[0].target_roi,
        Some(Rect {
            x: 108,
            y: 250,
            width: 448,
            height: 1
        })
    );
    assert_eq!(
        *io.applied.lock().unwrap(),
        [
            (
                1,
                Primitive::Move {
                    point: NormPoint { x: 0.2, y: 0.5 }
                }
            ),
            (
                1,
                Primitive::Press {
                    button: MouseButton::Left
                }
            ),
            (1, Primitive::Move { point: end }),
            (
                1,
                Primitive::Release {
                    button: MouseButton::Left
                }
            ),
            (
                1,
                Primitive::Scroll {
                    target: end,
                    delta: 3
                }
            ),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn physical_takeover_drops_remaining_motor_rows_during_held_drag() {
    let (io, control, pending) = trajectory().await;
    io.physical(InputKind::Motion { dx: -10., dy: 0. });
    until_state(&control, SessionState::Paused).await;
    assert!(pending.await.unwrap().is_err());
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(
        io.tokens
            .lock()
            .unwrap()
            .iter()
            .all(|token| token.is_cancelled())
    );
    tokio::time::advance(Duration::from_secs(4)).await;
    assert_eq!(io.applied.lock().unwrap().len(), 2);
    assert!(!io.trace.lock().unwrap().contains(&"verify"));
}

async fn until_inputs(io: &Harness, count: usize) {
    timeout(Duration::from_secs(2), async {
        while io.brain_inputs.lock().unwrap().len() < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("brain input timed out");
}

async fn queue_brain_update(io: &Harness, control: &ControlHandle, update: Update) -> String {
    let envelope = envelope(&control.status().await.unwrap());
    let command_id = envelope.command_id.clone();
    io.brains
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .1
        .unbounded_send(BrainEvent::Update { envelope, update })
        .unwrap();
    command_id
}

async fn brain_submit(io: &Harness, control: &ControlHandle, update: Update) -> ResultMsg {
    let offset = io.brain_inputs.lock().unwrap().len();
    let id = queue_brain_update(io, control, update).await;
    until_inputs(io, offset + 2).await;
    let status = control.status().await.unwrap();
    let inputs = io.brain_inputs.lock().unwrap();
    let BrainInput::ToolResult { command_id, result } = &inputs[offset] else {
        panic!("expected Brain tool result");
    };
    assert_eq!(command_id, &id);
    assert!(matches!(&inputs[offset + 1],
        BrainInput::Observation { observation, scene_revision }
        if Some(observation.observation_id) == status.observation_id
            && *scene_revision == status.scene_revision));
    result.clone()
}

fn repeat_nack(status: &ControlStatus) -> ResultMsg {
    ResultMsg::Nack {
        reason: "Repeated identical desktop action blocked. Inspect the screen or try a different approach.".into(),
        current_generation: status.generation_id,
        current_revision: status.scene_revision,
    }
}

#[tokio::test]
async fn brain_waits_can_repeat_without_injecting_input() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("wait".into()).await.unwrap();
    until_inputs(&io, 2).await;
    for _ in 0..6 {
        let update = Update::Ready(Action::Wait(Duration::from_millis(1)));
        assert!(matches!(
            brain_submit(&io, &control, update).await,
            ResultMsg::Executed { .. }
        ));
    }
    assert!(io.applied.lock().unwrap().is_empty());
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
}

struct AdvancingDesktop(Arc<Harness>);

impl DesktopBackend for AdvancingDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.0.observe(request)
    }

    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let inner = self.0.clone();
        Box::pin(async move {
            let receipt = inner.apply(id, primitive, token).await?;
            inner.pixel.fetch_add(37, Ordering::Relaxed);
            Ok(receipt)
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        DesktopBackend::events(self.0.as_ref())
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.0.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
}

async fn start_responsive(io: &Arc<Harness>) -> ControlHandle {
    start_control(
        config(),
        Arc::new(AdvancingDesktop(io.clone())),
        io.clone(),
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
    .unwrap()
}

#[tokio::test]
async fn fourth_brain_click_or_text_is_blocked_and_a_different_action_can_execute() {
    let clicks = [0.25, 0.254, 0.258, 0.262].map(|x| {
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        })
    });
    let texts = ["repeat"; 4].map(|text| Update::Ready(Action::Text(text.into())));
    for [first, second, third, fourth] in [clicks, texts] {
        let io = Arc::new(Harness::default());
        let control = start_responsive(&io).await;
        control.command("repeat".into()).await.unwrap();
        until_inputs(&io, 2).await;
        for (index, update) in [first, second, third].into_iter().enumerate() {
            assert!(matches!(
                brain_submit(&io, &control, update).await,
                ResultMsg::Executed { .. } | ResultMsg::Verified(_)
            ));
            assert_eq!(io.applied.lock().unwrap().len(), index + 1);
        }
        for action in [
            Action::Inspect {
                target: None,
                region: None,
            },
            Action::Clear,
        ] {
            assert!(matches!(
                brain_submit(&io, &control, Update::Ready(action)).await,
                ResultMsg::Executed { .. }
            ));
        }
        let invalid = Update::Ready(Action::Key { chord: vec![] });
        assert_eq!(
            brain_submit(&io, &control, invalid).await,
            ResultMsg::Failed("Empty key chord".into())
        );
        let before = control.status().await.unwrap();
        assert_eq!(
            brain_submit(&io, &control, fourth).await,
            repeat_nack(&before)
        );
        assert_eq!(io.applied.lock().unwrap().len(), 3);
        let after = control.status().await.unwrap();
        assert_eq!(after.state, SessionState::Running);
        assert_eq!(after.generation_id, before.generation_id);
        assert_eq!(after.observation_id, before.observation_id);

        let different = Update::Ready(Action::Text("different".into()));
        assert!(matches!(
            brain_submit(&io, &control, different).await,
            ResultMsg::Executed { .. }
        ));
        assert_eq!(io.applied.lock().unwrap().len(), 4);
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    }
}

#[tokio::test]
async fn a_new_command_gets_its_own_repeat_streak() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    let update = Update::Ready(Action::Text("repeat".into()));
    for command in ["first", "second"] {
        let inputs = io.brain_inputs.lock().unwrap().len();
        let before = control.status().await.unwrap().generation_id;
        control.command(command.into()).await.unwrap();
        until_inputs(&io, inputs + 2).await;
        assert!(control.status().await.unwrap().generation_id > before);
        for _ in 0..3 {
            assert!(matches!(
                brain_submit(&io, &control, update.clone()).await,
                ResultMsg::Executed { .. }
            ));
        }
    }
    assert_eq!(io.applied.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn direct_desktop_submissions_are_exempt_from_the_repeat_guard() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    for _ in 0..6 {
        assert!(matches!(
            submit(&control, Update::Ready(Action::Text("repeat".into()))).await,
            Ok(ResultMsg::Executed { .. })
        ));
    }
    assert_eq!(io.applied.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn each_physically_confirmed_brain_action_counts_once() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    control.command("review each action".into()).await.unwrap();
    until_inputs(&io, 2).await;
    for applied in 0..3 {
        io.trace.lock().unwrap().clear();
        let command_id = queue_brain_update(&io, &control, delete()).await;
        until_logged(&io, "present").await;
        let reviewing = control.status().await.unwrap();
        assert_eq!(reviewing.state, SessionState::Reviewing);
        assert_eq!(io.applied.lock().unwrap().len(), applied);
        io.confirm(reviewing.review_id.unwrap());
        let result_index = 2 + applied * 2;
        until_inputs(&io, result_index + 2).await;
        assert!(matches!(&io.brain_inputs.lock().unwrap()[result_index],
            BrainInput::ToolResult { command_id: id, result: ResultMsg::Executed { .. } }
            if id == &command_id));
    }
    let before = control.status().await.unwrap();
    assert_eq!(
        brain_submit(&io, &control, delete()).await,
        repeat_nack(&before)
    );
    assert_eq!(io.applied.lock().unwrap().len(), 3);
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Running);
    assert_eq!(after.review_id, None);
}

#[tokio::test]
async fn new_command_fences_old_brain_and_tool_result_returns_to_active_stream() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("first".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let old = control.status().await.unwrap();
    let first = io.brains.lock().unwrap()[0].0.clone();
    assert_eq!(old.generation_id, first.generation_id);
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    assert!(first.cancellation_token.is_cancelled());
    io.hud.push(OverlayEvent::SubmitCommand("second".into()));
    until_inputs(&io, 4).await;
    let current = control.status().await.unwrap();
    assert!(current.generation_id > old.generation_id);
    assert_eq!(current.state, SessionState::Running);
    assert!(matches!(io.brain_inputs.lock().unwrap().as_slice(),
        [BrainInput::Text(a), BrainInput::Observation { .. }, BrainInput::Text(b),
         BrainInput::Observation { observation, scene_revision }]
        if a == "first" && b == "second" && Some(observation.observation_id) == current.observation_id
        && *scene_revision == current.scene_revision));
    let (ctx, events) = io.brains.lock().unwrap()[1].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&old),
            update: Update::Ready(Action::Text("stale".into())),
        })
        .unwrap();
    until_inputs(&io, 5).await;
    assert!(matches!(
        io.brain_inputs.lock().unwrap()[4],
        BrainInput::ToolResult {
            result: ResultMsg::Nack { .. },
            ..
        }
    ));
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&current),
            update: Update::Ready(Action::Text("written".into())),
        })
        .unwrap();
    until_logged(&io, "apply").await;
    timeout(Duration::from_secs(2), async {
        while !io.brain_inputs.lock().unwrap().iter().any(|i| {
            matches!(
                i,
                BrainInput::ToolResult {
                    result: ResultMsg::Executed { .. },
                    ..
                }
            )
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    events.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
    until_logged(&io, "play").await;
    io.physical(key("Space"));
    until_state(&control, SessionState::Paused).await;
    assert!(ctx.cancellation_token.is_cancelled());
}

#[tokio::test]
async fn final_speech_starts_brain_and_review_returns_only_the_confirmed_tool_result() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![1]).unwrap();
    mic.unbounded_send(vec![2]).unwrap();
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 2).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Text(text) if text == "draft")
    );
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    let (_, events) = io.brains.lock().unwrap()[0].clone();
    let header = envelope(&control.status().await.unwrap());
    events
        .unbounded_send(BrainEvent::Update {
            envelope: header.clone(),
            update: delete(),
        })
        .unwrap();
    let waiting = until_state(&control, SessionState::Reviewing).await;
    assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
    assert!(io.applied.lock().unwrap().is_empty());
    click_confirm(&io, &control, waiting.review_id.unwrap())
        .await
        .unwrap();
    until_inputs(&io, 3).await;
    assert!(matches!(&io.brain_inputs.lock().unwrap()[2],
        BrainInput::ToolResult { command_id, result: ResultMsg::Executed { .. } } if command_id == &header.command_id));
    control.stop().await.unwrap();
    assert!(
        io.speech_tokens
            .lock()
            .unwrap()
            .iter()
            .all(|token| token.is_cancelled())
    );
}

#[tokio::test]
async fn duplex_speech_forwards_pcm_and_barge_in_flushes_playback() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 2).await;
    mic.unbounded_send(vec![7, 6]).unwrap();
    until_inputs(&io, 3).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[2], BrainInput::Audio(pcm) if pcm == &[7, 6])
    );
    let (ctx, events) = io.brains.lock().unwrap()[0].clone();
    events.unbounded_send(BrainEvent::Audio(vec![4])).unwrap();
    until_logged(&io, "play").await;
    io.trace.lock().unwrap().clear();
    mic.unbounded_send(vec![1]).unwrap();
    until_state(&control, SessionState::Listening).await;
    assert!(ctx.cancellation_token.is_cancelled());
    assert!(io.trace.lock().unwrap().contains(&"flush"));
    // The same recognizer that noticed speech owns the start of this utterance.
    mic.unbounded_send(vec![2]).unwrap();
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 5).await;
    assert!(matches!(&io.brain_inputs.lock().unwrap()[3], BrainInput::Text(s) if s == "draft"));
    control.stop().await.unwrap();
    assert!(
        io.speech_tokens
            .lock()
            .unwrap()
            .iter()
            .all(|t| t.is_cancelled())
    );
}

#[tokio::test]
async fn brain_barge_in_keeps_both_halves_of_the_utterance_on_one_dialogue() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 2).await;
    let before = control.status().await.unwrap();
    let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::Audio(vec![4])).unwrap();
    until_logged(&io, "play").await;
    // The server hears the start of the utterance before reporting interruption.
    mic.unbounded_send(vec![6]).unwrap();
    until_inputs(&io, 3).await;
    io.trace.lock().unwrap().clear();
    let mut events = control.events().await.unwrap();
    brain.unbounded_send(BrainEvent::Interrupted).unwrap();
    until_logged(&io, "flush").await;
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Running);
    assert!(events.try_recv().is_err());
    assert!(!ctx.cancellation_token.is_cancelled());
    assert!(after.generation_id > before.generation_id);
    assert_eq!(after.observation_id, None);
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
    mic.unbounded_send(vec![7]).unwrap();
    until_inputs(&io, 4).await;
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(matches!(&io.brain_inputs.lock().unwrap()[2..],
        [BrainInput::Audio(first), BrainInput::Audio(rest)] if first == &[6] && rest == &[7]));
    assert!(matches!(
        control
            .submit(
                envelope(&before),
                Update::Ready(Action::Text("late".into()))
            )
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert!(io.applied.lock().unwrap().is_empty());
    io.physical(key("Key"));
    until_state(&control, SessionState::Paused).await;
    assert!(ctx.cancellation_token.is_cancelled());
    assert!(io.speech_tokens.lock().unwrap()[0].is_cancelled());
}

#[tokio::test]
async fn brain_barge_in_without_a_microphone_returns_to_ready() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("first".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
    io.trace.lock().unwrap().clear();
    brain.unbounded_send(BrainEvent::Interrupted).unwrap();
    until_logged(&io, "flush").await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    assert!(ctx.cancellation_token.is_cancelled());
    control.command("next".into()).await.unwrap();
    until_inputs(&io, 4).await;
}

#[tokio::test(start_paused = true)]
async fn live_interruption_or_tool_cancellation_preempts_a_blocked_action() {
    for cancel_tool in [false, true] {
        let io = duplex_harness();
        let control = io.start().await;
        control.command("go".into()).await.unwrap();
        until_inputs(&io, 2).await;
        let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
        let envelope = envelope(&control.status().await.unwrap());
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: envelope.clone(),
                update: Update::Ready(Action::Text("slow".into())),
            })
            .unwrap();
        until_logged(&io, "holding").await;
        let token = io.tokens.lock().unwrap()[0].clone();
        let mut events = control.events().await.unwrap();
        brain
            .unbounded_send(BrainEvent::TextDelta("queued text".into()))
            .unwrap();
        brain.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: Envelope {
                    command_id: "queued".into(),
                    seq: envelope.seq + 1,
                    ..envelope.clone()
                },
                update: Update::Ready(Action::Text("sibling".into())),
            })
            .unwrap();
        brain
            .unbounded_send(if cancel_tool {
                withdraw(envelope.command_id)
            } else {
                BrainEvent::Interrupted
            })
            .unwrap();
        timeout(Duration::from_secs(1), token.cancelled())
            .await
            .unwrap();
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        assert!(!ctx.cancellation_token.is_cancelled());
        if cancel_tool {
            until_inputs(&io, 4).await;
            assert!(
                matches!(events.try_recv(), Ok(SessionEvent::Text(text)) if text == "queued text")
            );
            assert!(matches!(&io.brain_inputs.lock().unwrap()[2],
                BrainInput::ToolResult {command_id, ..} if command_id == "queued"));
            assert!(matches!(io.applied.lock().unwrap().as_slice(),
                [(_, Primitive::Text(text))] if text == "sibling"));
        } else {
            assert!(!io.trace.lock().unwrap().contains(&"play"));
            assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
            assert!(io.applied.lock().unwrap().is_empty());
        }
        assert!(events.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn ordinary_brain_events_resume_in_order_after_a_busy_job() {
    let io = duplex_harness();
    let control = io.start().await;
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let mut events = control.events().await.unwrap();
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    queue_brain_update(
        &io,
        &control,
        Update::Ready(Action::Wait(Duration::from_secs(1))),
    )
    .await;
    for text in ["one", "two", "three"] {
        brain
            .unbounded_send(BrainEvent::TextDelta(text.into()))
            .unwrap();
    }
    tokio::task::yield_now().await;
    assert!(events.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(1)).await;
    for expected in ["one", "two", "three"] {
        assert!(matches!(events.recv().await, Ok(SessionEvent::Text(s)) if s == expected));
    }
}

#[tokio::test(start_paused = true)]
async fn an_overfull_queue_cannot_hide_a_withdrawal_and_allow_confirmation() {
    let io = duplex_harness();
    let control = io.start().await;
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    queue_brain_update(&io, &control, delete()).await;
    let waiting = until_state(&control, SessionState::Reviewing).await;
    let mut events = control.events().await.unwrap();
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    for _ in 0..257 {
        brain.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
    }
    brain.unbounded_send(BrainEvent::Interrupted).unwrap();
    assert!(
        matches!(events.recv().await, Ok(SessionEvent::Error(error)) if error.contains("queued events"))
    );
    // Remote brain failures must never dismiss a pending human review.
    assert_eq!(control.status().await.unwrap(), waiting);
    assert_eq!(
        click_confirm(&io, &control, waiting.review_id.unwrap())
            .await
            .unwrap(),
        ResultMsg::Failed("Tool call cancelled before confirmation".into())
    );
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ordinary_brain_cancellation_still_pauses_an_audio_capable_gateway() {
    let io = duplex_harness();
    let control = io.start().await;
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    queue_brain_update(&io, &control, Update::Cancelled("abort".into())).await;
    until_state(&control, SessionState::Paused).await;
    assert!(
        io.brains.lock().unwrap()[0]
            .0
            .cancellation_token
            .is_cancelled()
    );
}

#[tokio::test]
async fn withdrawn_brain_tool_stays_in_review_but_cannot_be_confirmed() {
    for (interrupted, simultaneous_confirm) in [(false, false), (true, false), (false, true)] {
        let io = duplex_harness();
        let control = io.start().await;
        control.command("go".into()).await.unwrap();
        until_inputs(&io, 2).await;
        let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
        let header = envelope(&control.status().await.unwrap());
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: header.clone(),
                update: delete(),
            })
            .unwrap();
        let waiting = until_state(&control, SessionState::Reviewing).await;
        brain
            .unbounded_send(BrainEvent::TextDelta("queued".into()))
            .unwrap();
        brain
            .unbounded_send(if interrupted {
                BrainEvent::Interrupted
            } else {
                withdraw(header.command_id)
            })
            .unwrap();
        if !simultaneous_confirm {
            tokio::task::yield_now().await;
            assert_eq!(control.status().await.unwrap(), waiting);
            assert!(!ctx.cancellation_token.is_cancelled());
        }
        assert_eq!(
            click_confirm(&io, &control, waiting.review_id.unwrap())
                .await
                .unwrap(),
            ResultMsg::Failed("Tool call cancelled before confirmation".into())
        );
        assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
        assert!(io.applied.lock().unwrap().is_empty());
        assert!(ctx.cancellation_token.is_cancelled());
    }
}

#[tokio::test]
async fn unrelated_tool_cancellation_cannot_withdraw_a_local_or_different_review() {
    for local in [false, true] {
        let io = duplex_harness();
        let control = io.start().await;
        control.command("go".into()).await.unwrap();
        until_inputs(&io, 2).await;
        let id = if local {
            review(&control, delete()).await
        } else {
            queue_brain_update(&io, &control, delete()).await;
            until_state(&control, SessionState::Reviewing)
                .await
                .review_id
                .unwrap()
        };
        let (_, brain) = io.brains.lock().unwrap()[0].clone();
        let queued = envelope(&control.status().await.unwrap());
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: queued.clone(),
                update: Update::Ready(Action::Text("withdrawn".into())),
            })
            .unwrap();
        brain.unbounded_send(withdraw(queued.command_id)).unwrap();
        if local {
            brain.unbounded_send(BrainEvent::Interrupted).unwrap();
        }
        assert!(matches!(
            click_confirm(&io, &control, id).await,
            Ok(ResultMsg::Executed { .. })
        ));
        assert_eq!(io.applied.lock().unwrap().len(), 1);
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        assert_eq!(
            io.brain_inputs.lock().unwrap().len(),
            if local { 2 } else { 4 }
        );
    }
}

struct StalledAudio {
    io: Arc<Harness>,
    capture: Events<Result<Pcm, AudioError>>,
    fail_flush: bool,
}

impl AudioBackend for StalledAudio {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        Box::pin(self.capture.stream())
    }
    fn play_24k(&self, _: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.io.log("play");
        Box::pin(std::future::pending())
    }
    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async {
            self.io.log("flushing");
            tokio::time::sleep(Duration::from_millis(100)).await;
            if self.fail_flush {
                return Err(AudioError::Playback("device lost".into()));
            }
            Ok(())
        })
    }
    fn is_playing(&self) -> bool {
        false
    }
}

async fn with_stalled_audio(
    io: &Arc<Harness>,
    fail_flush: bool,
) -> (ControlHandle, Arc<StalledAudio>) {
    let audio = Arc::new(StalledAudio {
        io: io.clone(),
        capture: Events::default(),
        fail_flush,
    });
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(audio.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    (control, audio)
}

#[tokio::test(start_paused = true)]
async fn physical_input_during_local_speech_cleanup_still_takes_over() {
    for kind in [
        key("Key"),
        InputKind::Motion { dx: 10., dy: 0. },
        InputKind::Button {
            button: MouseButton::Left,
            pressed: true,
            on_overlay: false,
        },
        InputKind::Scroll { delta: 1 },
    ] {
        let io = Arc::new(Harness {
            capabilities: ModelCapabilities {
                speech_input: true,
                ..Default::default()
            },
            ..Default::default()
        });
        let (control, audio) = with_stalled_audio(&io, false).await;
        audio.capture.push(Ok(vec![3]));
        until_inputs(&io, 2).await;
        audio.capture.push(Ok(vec![1]));
        until_logged(&io, "flushing").await;
        tokio::time::advance(Duration::from_millis(50)).await;
        io.physical(kind);
        assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
        assert!(
            io.brains.lock().unwrap()[0]
                .0
                .cancellation_token
                .is_cancelled()
        );
        assert!(io.speech_tokens.lock().unwrap()[0].is_cancelled());
    }
}

#[tokio::test]
async fn microphone_capture_errors_reach_subscribers_but_normal_eof_is_quiet() {
    let io = duplex_harness();
    let (control, audio) = with_stalled_audio(&io, false).await;
    let mut events = control.events().await.unwrap();
    audio
        .capture
        .push(Err(AudioError::Capture("device lost".into())));
    until_state(&control, SessionState::Ready).await;
    assert!(
        matches!(events.try_recv(), Ok(SessionEvent::Error(s)) if s == "Audio capture failed: device lost")
    );
    assert!(matches!(
        events.try_recv(),
        Ok(SessionEvent::State(SessionState::Ready))
    ));
    assert!(events.try_recv().is_err());

    let io = duplex_harness();
    let control = io.start().await;
    let mut events = control.events().await.unwrap();
    io.microphones.lock().unwrap().clear();
    until_state(&control, SessionState::Ready).await;
    assert!(matches!(
        events.try_recv(),
        Ok(SessionEvent::State(SessionState::Ready))
    ));
    assert!(events.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn failed_flush_during_barge_in_reports_the_backend_error_and_stays_paused() {
    let io = duplex_harness();
    let (control, audio) = with_stalled_audio(&io, true).await;
    audio.capture.push(Ok(voiced_onset()));
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
    until_logged(&io, "play").await;
    let mut events = control.events().await.unwrap();
    brain.unbounded_send(BrainEvent::Audio(vec![43])).unwrap();
    brain
        .unbounded_send(BrainEvent::TextDelta("stale".into()))
        .unwrap();
    brain.unbounded_send(BrainEvent::Interrupted).unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(1), events.recv()).await.unwrap().unwrap(),
        SessionEvent::Error(error) if error == "Audio playback failed: device lost"
    ));
    assert!(matches!(
        events.recv().await,
        Ok(SessionEvent::State(SessionState::Paused))
    ));
    assert!(io.speech_tokens.lock().unwrap()[0].is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn continuous_motor_supplies_fresh_frames_after_a_slow_reader_drains_the_queue() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            continuous_motor: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    let update = Update::Ready(Action::Move {
        target: Target::Query("icon".into()),
    });
    let result = timeout(Duration::from_secs(1), submit(&control, update))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, ResultMsg::Executed { .. }));
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(
            3,
            Primitive::Move {
                point: NormPoint { x: 0.4, y: 0.5 }
            }
        )]
    );
}

#[tokio::test]
async fn stop_takes_effect_even_if_the_review_window_never_finishes_drawing() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.stall_prompt.store(true, Ordering::Relaxed);
    let active = control.clone();
    let proposal = tokio::spawn(async move { submit(&active, delete()).await });
    until_logged(&io, "drawing").await;
    assert!(io.trace.lock().unwrap().contains(&"release"));
    io.hud.push(OverlayEvent::StopClicked);
    until_state(&control, SessionState::Terminated).await;
    assert!(proposal.await.unwrap().is_err());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn start_subscribes_to_both_sources_before_returning_the_handle() {
    let io = Arc::new(Harness::default());
    let _control = io.start().await;
    let trace = io.trace.lock().unwrap();
    assert!(trace.contains(&"monitor") && trace.contains(&"hud"));
}

#[tokio::test(start_paused = true)]
async fn deadline_cancels_a_stalled_backend_and_releases_held_inputs() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let result = submit(&control, Update::Ready(Action::Text("slow".into()))).await;
    assert!(matches!(
        result,
        Err(ControlError::Model(ModelError::DeadlineExceeded))
    ));
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_wait_action_cannot_outlive_the_action_deadline() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let result = submit(
        &control,
        Update::Ready(Action::Wait(Duration::from_secs(120))),
    )
    .await;
    assert!(matches!(
        result,
        Err(ControlError::Model(ModelError::DeadlineExceeded))
    ));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn keyboard_takeover_preempts_a_stalled_canvas_update() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.stall_canvas.store(true, Ordering::Relaxed);
    let active = control.clone();
    let draw = tokio::spawn(async move {
        submit(
            &active,
            Update::Ready(Action::Label {
                at: NormPoint { x: 0.5, y: 0.4 },
                text: "here".into(),
            }),
        )
        .await
    });
    until_logged(&io, "canvas").await;
    io.physical(key("a"));
    until_state(&control, SessionState::Paused).await;
    assert!(draw.await.unwrap().is_err());
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
}

#[tokio::test]
async fn finishing_a_voice_turn_retires_its_generation_before_the_next_utterance() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    io.microphones.lock().unwrap()[0]
        .unbounded_send(vec![3])
        .unwrap();
    until_inputs(&io, 2).await;
    let first = control.status().await.unwrap();
    let (old, events) = io.brains.lock().unwrap()[0].clone();
    events.unbounded_send(BrainEvent::Finished).unwrap();
    let idle = until_state(&control, SessionState::Listening).await;
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(old.cancellation_token.is_cancelled());
    assert!(idle.generation_id > first.generation_id);
    io.microphones
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .unbounded_send(vec![3])
        .unwrap();
    until_inputs(&io, 4).await;
    let mut stale = envelope(&first);
    stale.observation_id = None;
    assert!(matches!(
        control
            .submit(stale, Update::Ready(Action::Text("old".into())))
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_command_supersedes_in_flight_and_queued_work_from_other_handles() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let first = control.clone();
    let pending =
        tokio::spawn(
            async move { submit(&first, Update::Ready(Action::Text("slow".into()))).await },
        );
    until_logged(&io, "holding").await;
    let header = envelope(&control.status().await.unwrap());
    let queued = control.submit(header, Update::Ready(Action::Text("queued".into())));
    tokio::pin!(queued);
    assert!(futures::poll!(&mut queued).is_pending());
    control.command("replace both".into()).await.unwrap();
    let status = control.status().await.unwrap();
    assert!(matches!(
        pending.await.unwrap(),
        Err(ControlError::Model(ModelError::Cancelled))
    ));
    assert!(
        matches!(queued.await, Ok(ResultMsg::Nack { current_generation, .. }) if current_generation == status.generation_id)
    );
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn high_risk_expected_effect_requires_review_even_for_a_generic_button_label() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    review(
        &control,
        Update::SemanticAction {
            intent: "click".into(),
            target: "OK".into(),
            expected_effect: "Submit payment".into(),
        },
    )
    .await;
    assert!(matches!(&io.scenes.lock().unwrap().last().unwrap().pill,
        PillState::Reviewing(prompt) if prompt.details.effect.as_deref() == Some("Submit payment")));
    assert!(matches!(
        io.goals.lock().unwrap().as_slice(),
        [MotorGoal::Locate { .. }]
    ));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn receipt_includes_the_time_spent_behind_another_request() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let previous = control.clone();
    let wait = tokio::spawn(async move {
        submit(
            &previous,
            Update::Ready(Action::Wait(Duration::from_millis(200))),
        )
        .await
    });
    let status = until_state(&control, SessionState::Running).await;
    let queued = control.submit(
        envelope(&status),
        Update::Ready(Action::Text("after".into())),
    );
    tokio::pin!(queued);
    assert!(futures::poll!(&mut queued).is_pending());
    tokio::time::advance(Duration::from_millis(199)).await;
    assert!(io.applied.lock().unwrap().is_empty());
    tokio::time::advance(Duration::from_millis(1)).await;
    wait.await.unwrap().unwrap();
    assert!(
        matches!(queued.await.unwrap(), ResultMsg::Executed { timings, .. }
        if timings.queued >= Duration::from_millis(200))
    );
}

#[tokio::test]
async fn locate_is_read_only_and_scene_deltas_append_until_a_clear() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    submit(
        &control,
        Update::Ready(Action::Inspect {
            target: Some(Target::Query("icon".into())),
            region: None,
        }),
    )
    .await
    .unwrap();
    let first = control.status().await.unwrap();
    let arrow = OverlayShape::Arrow {
        from: NormPoint { x: 0., y: 0. },
        to: NormPoint { x: 0.25, y: 0.75 },
    };
    let delta = Update::SceneDelta {
        base_revision: first.scene_revision,
        changes: vec![arrow.clone()],
    };
    control
        .submit(envelope(&first), delta.clone())
        .await
        .unwrap();
    let second = control.status().await.unwrap();
    assert_eq!(second.scene_revision, first.scene_revision + 1);
    let scene = io.scenes.lock().unwrap().last().unwrap().clone();
    assert_eq!(scene.bounds.x, -20);
    assert!(matches!(&scene.shapes[..], [OverlayShape::Circle {..}, shape] if *shape == arrow));
    assert!(matches!(
        control.submit(envelope(&second), delta).await.unwrap(),
        ResultMsg::Nack { .. }
    ));
    submit(&control, Update::Ready(Action::Clear))
        .await
        .unwrap();
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn inspect_region_captures_the_crop_and_inspect_without_region_resets_it() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let region = NormRect {
        x: 0.75,
        y: 0.0,
        width: 0.25,
        height: 0.1,
    };
    let status = control.status().await.unwrap();
    let result = control
        .submit(
            envelope(&status),
            Update::Ready(Action::Inspect {
                target: None,
                region: Some(region),
            }),
        )
        .await
        .unwrap();
    assert!(matches!(result, ResultMsg::Executed { .. }));
    let after = control.status().await.unwrap();
    assert_ne!(after.observation_id, status.observation_id);
    {
        let requests = io.requests.lock().unwrap();
        let last = requests.last().unwrap();
        assert_eq!(last.region, Some(region));
    }
    let result = control
        .submit(
            envelope(&after),
            Update::Ready(Action::Inspect {
                target: None,
                region: None,
            }),
        )
        .await
        .unwrap();
    assert!(matches!(result, ResultMsg::Executed { .. }));
    assert_eq!(io.requests.lock().unwrap().last().unwrap().region, None);
}

#[tokio::test]
async fn instant_command_after_cropped_inspect_resets_to_the_full_capture() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let region = NormRect {
        x: 0.75,
        y: 0.0,
        width: 0.25,
        height: 0.1,
    };
    let status = control.status().await.unwrap();
    control
        .submit(
            envelope(&status),
            Update::Ready(Action::Inspect {
                target: None,
                region: Some(region),
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        io.requests.lock().unwrap().last().unwrap().region,
        Some(region)
    );
    let crop_id = control.status().await.unwrap().observation_id.unwrap();
    let requests_before = io.requests.lock().unwrap().len();
    control.command("scroll down".into()).await.unwrap();
    timeout(Duration::from_secs(2), async {
        while io.applied.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(io.requests.lock().unwrap().last().unwrap().region, None);
    assert!(io.requests.lock().unwrap().len() > requests_before);
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(id, Primitive::Scroll { target, delta: -3 })]
            if *id != crop_id && *target == NormPoint { x: 0.5, y: 0.5 }
    ));
}

#[tokio::test]
async fn inspect_region_click_dispatches_in_crop_and_reset_uses_full_bounds() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    let region = NormRect {
        x: 0.25,
        y: 0.25,
        width: 0.5,
        height: 0.5,
    };
    submit(
        &control,
        Update::Ready(Action::Inspect {
            target: None,
            region: Some(region),
        }),
    )
    .await
    .unwrap();
    let crop = control.status().await.unwrap();
    let crop_id = crop.observation_id.unwrap();
    let target = Target::Point(NormPoint { x: 0.5, y: 0.5 });
    let click = Update::Ready(Action::Click {
        target: target.clone(),
        button: MouseButton::Left,
        count: 1,
    });
    assert!(matches!(
        submit(&control, click.clone()).await.unwrap(),
        ResultMsg::Executed { .. } | ResultMsg::Verified(_)
    ));
    {
        let applied = io.applied.lock().unwrap();
        assert_eq!(applied[0].0, crop_id);
        assert!(
            matches!(applied[0].1, Primitive::Click { point, .. } if point == NormPoint { x: 0.5, y: 0.5 })
        );
    }
    {
        let requests = io.requests.lock().unwrap();
        assert_eq!(requests.last().unwrap().region, Some(region));
    }
    submit(
        &control,
        Update::Ready(Action::Inspect {
            target: None,
            region: None,
        }),
    )
    .await
    .unwrap();
    let full = control.status().await.unwrap();
    assert_ne!(full.observation_id, Some(crop_id));
    assert!(matches!(
        submit(&control, click).await.unwrap(),
        ResultMsg::Executed { .. } | ResultMsg::Verified(_)
    ));
    let applied = io.applied.lock().unwrap().clone();
    assert_eq!(applied[1].0, full.observation_id.unwrap());
    assert_eq!(io.requests.lock().unwrap().last().unwrap().region, None);
}

#[tokio::test]
async fn confirmation_and_verification_preserve_the_active_inspect_region() {
    let io = Arc::new(Harness::default());
    let mut cfg = support::config();
    cfg.execution_mode = ExecutionMode::StepConfirm;
    let control = io.start_with_config(cfg).await;
    let region = NormRect {
        x: 0.5,
        y: 0.25,
        width: 0.5,
        height: 0.5,
    };
    submit(
        &control,
        Update::Ready(Action::Inspect {
            target: None,
            region: Some(region),
        }),
    )
    .await
    .unwrap();
    let observed = control.status().await.unwrap();
    let crop_id = observed.observation_id.unwrap();
    let requests_before = io.requests.lock().unwrap().len();
    let result = submit(
        &control,
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        }),
    )
    .await
    .unwrap();
    assert!(matches!(result, ResultMsg::Nack { .. }));
    let reviewing = control.status().await.unwrap();
    assert_eq!(reviewing.state, SessionState::Reviewing);
    let id = reviewing.review_id.unwrap();
    click_confirm(&io, &control, id).await.unwrap();
    timeout(Duration::from_secs(2), async {
        while io.applied.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let requests = io.requests.lock().unwrap();
    assert!(
        requests[requests_before..]
            .iter()
            .all(|request| request.region == Some(region)),
        "review and verification must keep the crop: {:?}",
        &requests[requests_before..]
    );
    assert_ne!(io.applied.lock().unwrap()[0].0, crop_id);
}

#[tokio::test]
async fn overlay_annotations_stay_anchored_to_desktop_pixels_across_crops() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let base = Rect {
        x: -20,
        y: 10,
        width: 640,
        height: 480,
    };
    let region = NormRect {
        x: 0.25,
        y: 0.25,
        width: 0.5,
        height: 0.5,
    };
    let crop = region.to_rect(base).unwrap();
    submit(
        &control,
        Update::Ready(Action::Inspect {
            target: None,
            region: Some(region),
        }),
    )
    .await
    .unwrap();
    let status = control.status().await.unwrap();
    let shapes = vec![
        OverlayShape::Circle {
            center: NormPoint { x: 0.5, y: 0.5 },
            radius_px: 8.0,
        },
        OverlayShape::Arrow {
            from: NormPoint { x: 0.25, y: 0.25 },
            to: NormPoint { x: 0.75, y: 0.75 },
        },
        OverlayShape::Label {
            at: NormPoint { x: 0.5, y: 0.25 },
            text: "here".into(),
        },
        OverlayShape::Box {
            bounds: Rect {
                x: 120,
                y: 100,
                width: 20,
                height: 10,
            },
        },
    ];
    submit(
        &control,
        Update::SceneDelta {
            base_revision: status.scene_revision,
            changes: shapes.clone(),
        },
    )
    .await
    .unwrap();
    let first = io.scenes.lock().unwrap().last().unwrap().clone();
    assert_eq!(first.bounds, base);
    assert_eq!(first.shapes.len(), shapes.len());
    let physical = |point: NormPoint| point.to_pixel(first.bounds).unwrap();
    let expected = |point: NormPoint| point.to_pixel(crop).unwrap();
    let OverlayShape::Circle { center, .. } = &first.shapes[0] else {
        panic!("expected circle");
    };
    assert_eq!(physical(*center), expected(NormPoint { x: 0.5, y: 0.5 }));
    let OverlayShape::Arrow { from, to } = &first.shapes[1] else {
        panic!("expected arrow");
    };
    assert_eq!(physical(*from), expected(NormPoint { x: 0.25, y: 0.25 }));
    assert_eq!(physical(*to), expected(NormPoint { x: 0.75, y: 0.75 }));
    let OverlayShape::Label { at, .. } = &first.shapes[2] else {
        panic!("expected label");
    };
    assert_eq!(physical(*at), expected(NormPoint { x: 0.5, y: 0.25 }));
    assert_eq!(
        first.shapes[3],
        OverlayShape::Box {
            bounds: Rect {
                x: 120,
                y: 100,
                width: 20,
                height: 10,
            },
        }
    );
    let next_region = NormRect {
        x: 0.5,
        y: 0.0,
        width: 0.25,
        height: 0.5,
    };
    submit(
        &control,
        Update::Ready(Action::Inspect {
            target: None,
            region: Some(next_region),
        }),
    )
    .await
    .unwrap();
    submit(
        &control,
        Update::Ready(Action::Label {
            at: NormPoint { x: 0.5, y: 0.5 },
            text: "new".into(),
        }),
    )
    .await
    .unwrap();
    let second = io.scenes.lock().unwrap().last().unwrap().clone();
    assert_eq!(second.bounds, base);
    for (before, after) in first.shapes.iter().zip(&second.shapes) {
        assert_eq!(before, after);
    }
    let next_crop = next_region.to_rect(base).unwrap();
    let OverlayShape::Label { at, text } = &second.shapes[shapes.len()] else {
        panic!("expected new label");
    };
    assert_eq!(text, "new");
    assert_eq!(
        at.to_pixel(second.bounds).unwrap(),
        NormPoint { x: 0.5, y: 0.5 }.to_pixel(next_crop).unwrap()
    );
}

#[tokio::test]
async fn center_clicks_in_different_crops_do_not_trip_the_repeat_guard() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    control.command("repeat".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let regions = [
        NormRect {
            x: 0.0,
            y: 0.0,
            width: 0.25,
            height: 0.25,
        },
        NormRect {
            x: 0.25,
            y: 0.0,
            width: 0.25,
            height: 0.25,
        },
        NormRect {
            x: 0.5,
            y: 0.0,
            width: 0.25,
            height: 0.25,
        },
        NormRect {
            x: 0.75,
            y: 0.0,
            width: 0.25,
            height: 0.25,
        },
    ];
    for (index, region) in regions.into_iter().enumerate() {
        assert!(matches!(
            brain_submit(
                &io,
                &control,
                Update::Ready(Action::Inspect {
                    target: None,
                    region: Some(region),
                })
            )
            .await,
            ResultMsg::Executed { .. }
        ));
        let result = brain_submit(
            &io,
            &control,
            Update::Ready(Action::Click {
                target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
                button: MouseButton::Left,
                count: 1,
            }),
        )
        .await;
        assert!(
            matches!(result, ResultMsg::Executed { .. } | ResultMsg::Verified(_)),
            "crop {index}: {result:?}"
        );
        assert_eq!(io.applied.lock().unwrap().len(), index + 1);
    }
}

#[tokio::test]
async fn grounded_direct_actions_keep_normalized_coordinates_and_button_details() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    let p = NormPoint { x: 0., y: 1. };
    let q = NormPoint { x: 0.85, y: 0.25 };
    for action in [
        Action::Move {
            target: Target::Point(p),
        },
        Action::Click {
            target: Target::Point(q),
            button: MouseButton::Right,
            count: 2,
        },
        Action::Drag {
            from: Target::Point(p),
            to: Target::Point(q),
        },
        Action::Scroll {
            target: Target::Point(p),
            delta: -3,
        },
    ] {
        submit(&control, Update::Ready(action)).await.unwrap();
    }
    // ProgressGuard captures post-action verification frames for every desktop primitive (including Move),
    // advancing observation_id monotonically across all four sequential actions.
    assert_eq!(
        *io.applied.lock().unwrap(),
        [
            (1, Primitive::Move { point: p }),
            (
                2,
                Primitive::Click {
                    point: q,
                    button: MouseButton::Right,
                    count: 2
                }
            ),
            (
                3,
                Primitive::Drag {
                    from: p,
                    to: q,
                    button: MouseButton::Left
                }
            ),
            (
                4,
                Primitive::Scroll {
                    target: p,
                    delta: -3
                }
            ),
        ]
    );
    let invalid = Action::Move {
        target: Target::Point(NormPoint { x: 1.1, y: 0.5 }),
    };
    assert!(matches!(
        submit(&control, Update::Ready(invalid)).await,
        Err(ControlError::InvalidRequest(_))
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn fragments_do_not_inject_and_cancellation_and_stop_invalidate_the_generation() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let before = control.status().await.unwrap();
    submit(&control, Update::Begin(Kind::Action)).await.unwrap();
    submit(&control, Update::Delta("rm -rf".into()))
        .await
        .unwrap();
    submit(&control, Update::Cancelled("abort".into()))
        .await
        .unwrap();
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Paused);
    assert!(after.generation_id > before.generation_id);
    assert_eq!(after.next_seq, before.next_seq + 3);
    control.resume().await.unwrap();
    submit(&control, Update::Ready(Action::Stop)).await.unwrap();
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Terminated
    );
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn duplex_audio_cannot_displace_an_outstanding_tool_result() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 2).await;
    let old = control.status().await.unwrap();
    let (_, events) = io.brains.lock().unwrap()[0].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&old),
            update: Update::Ready(Action::Wait(Duration::from_secs(1))),
        })
        .unwrap();
    for _ in 0..10 {
        tokio::task::yield_now().await;
        if control.status().await.unwrap().next_seq != old.next_seq {
            break;
        }
    }
    assert!(control.status().await.unwrap().next_seq > old.next_seq);
    for _ in 0..64 {
        mic.unbounded_send(vec![9]).unwrap();
    }
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let history = io.brain_inputs.lock().unwrap();
    assert!(history.iter().any(|input| matches!(
        input,
        BrainInput::ToolResult {
            result: ResultMsg::Executed { .. },
            ..
        }
    )));
    assert_eq!(
        history
            .iter()
            .filter(|i| matches!(i, BrainInput::Audio(_)))
            .count(),
        65
    );
}

#[tokio::test]
async fn brain_receives_a_fresh_observation_after_unverified_text_entry() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("write".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let first = control.status().await.unwrap();
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&first),
            update: Update::Ready(Action::Text("input".into())),
        })
        .unwrap();
    until_inputs(&io, 4).await;
    assert!(matches!(&io.brain_inputs.lock().unwrap()[3],
        BrainInput::Observation { observation, .. } if observation.observation_id > first.observation_id.unwrap()));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn post_action_capture_failure_invalidates_the_old_frame_without_repeating_input() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.observe(CaptureRequest::default()).await.unwrap();
    let old = envelope(&control.status().await.unwrap());
    io.fail_capture.store(true, Ordering::Relaxed);
    let result = control
        .submit(old.clone(), semantic("clipboard_paste", "once"))
        .await;
    assert!(
        matches!(result, Ok(ResultMsg::AppliedUnverified { receipt, reason })
        if Some(receipt.observation_id) == old.observation_id && reason.contains("executed"))
    );
    assert_eq!(control.status().await.unwrap().observation_id, None);
    assert!(matches!(
        control
            .submit(old, Update::Ready(Action::Text("retry".into())))
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(
        io.trace
            .lock()
            .unwrap()
            .ends_with(&["hide", "observe", "restore", "present"])
    );
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
}

#[tokio::test(start_paused = true)]
async fn targeted_live_cancellation_prunes_deferred_call_without_interrupting_active_call() {
    let io = duplex_harness();
    let control = io.start().await;
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let header_a = envelope(&control.status().await.unwrap());
    let header_b = Envelope {
        command_id: "command-b".into(),
        seq: header_a.seq + 1,
        ..header_a.clone()
    };
    let cancel_b = withdraw(header_b.command_id.clone());
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header_a.clone(),
            update: Update::Ready(Action::Wait(Duration::from_secs(1))),
        })
        .unwrap();
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header_b,
            update: Update::Ready(Action::Text("never".into())),
        })
        .unwrap();
    tokio::task::yield_now().await;
    brain.unbounded_send(cancel_b).unwrap();
    tokio::task::yield_now().await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    tokio::time::advance(Duration::from_secs(1)).await;
    until_inputs(&io, 4).await;
    let inputs = io.brain_inputs.lock().unwrap();
    assert!(inputs.iter().any(|item| matches!(
        item,
        BrainInput::ToolResult { command_id, result: ResultMsg::Executed { .. } }
            if command_id == &header_a.command_id
    )));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn idle_speech_wins_over_simultaneous_brain_completion() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let _control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    // Both streams become ready while the owner is idle: speech must win so
    // the new utterance starts instead of being dropped by generation retirement.
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    mic.unbounded_send(vec![3]).unwrap();
    timeout(Duration::from_secs(2), until_inputs(&io, 4))
        .await
        .expect("idle speech must not be dropped by simultaneous BrainEvent::Finished");
    assert_eq!(io.brains.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn duplex_speech_keeps_bounded_deadline_and_passthrough_ignores_idle_deadline() {
    let expired = Ctx {
        budget: None,
        execution_mode: Default::default(),
        command_origin: None,
        memory: Default::default(),
        session_id: "p".into(),
        generation_id: 1,
        deadline: Instant::now() - Duration::from_secs(1),
        cancellation_token: tokio_util::sync::CancellationToken::new(),
    };
    let cancel = expired.cancellation_token.clone();
    let pass = deskdive::models::speech::build(
        &ProfileConfig {
            adapter: "passthrough".into(),
            model: None,
            endpoint: None,
            api_key_env: None,
            thinking: None,
            reasoning_effort: None,
            cache: None,
        },
        None,
    )
    .unwrap();
    let (tx, rx) = futures::channel::mpsc::unbounded();
    let mut stream = pass.open(expired, Box::pin(rx));
    tx.unbounded_send(vec![7, 8]).unwrap();
    assert_eq!(
        futures::TryStreamExt::try_next(&mut stream).await.unwrap(),
        Some(deskdive::models::SpeechEvent::Audio(vec![7, 8]))
    );
    cancel.cancel();
    assert!(matches!(
        futures::TryStreamExt::try_next(&mut stream).await,
        Err(ModelError::Cancelled)
    ));

    struct SpeechDeadlineRecorder {
        io: Arc<Harness>,
        deadlines: Arc<std::sync::Mutex<Vec<Instant>>>,
    }
    impl deskdive::models::Speech for SpeechDeadlineRecorder {
        fn open(
            &self,
            ctx: Ctx,
            input: deskdive::models::Input<Pcm>,
        ) -> deskdive::models::Output<deskdive::models::SpeechEvent> {
            self.deadlines.lock().unwrap().push(ctx.deadline);
            self.io.open(ctx, input)
        }
    }
    let io = duplex_harness();
    let deadlines = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cfg = config();
    let max_expected = Instant::now() + cfg.model_timeout + Duration::from_secs(5);
    let _control = start_control(
        cfg,
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: Arc::new(SpeechDeadlineRecorder {
                io: io.clone(),
                deadlines: deadlines.clone(),
            }),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let recorded = *deadlines.lock().unwrap().first().unwrap();
    assert!(
        recorded <= max_expected,
        "speech deadline must remain bounded near model_timeout"
    );
}

#[tokio::test]
async fn brain_error_during_local_review_reports_error_without_cancelling_review() {
    type BrainFeed = futures::channel::mpsc::UnboundedSender<Result<BrainEvent, ModelError>>;
    struct FailBrain {
        tx: Arc<std::sync::Mutex<Option<BrainFeed>>>,
    }
    impl deskdive::models::Brain for FailBrain {
        fn open(
            &self,
            _ctx: Ctx,
            _input: deskdive::models::Input<BrainInput>,
        ) -> deskdive::models::Output<BrainEvent> {
            let (tx, rx) = futures::channel::mpsc::unbounded();
            *self.tx.lock().unwrap() = Some(tx);
            Box::pin(rx)
        }
    }
    let io = Arc::new(Harness::default());
    let brain_tx = Arc::new(std::sync::Mutex::new(None));
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        None,
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: Arc::new(FailBrain {
                tx: brain_tx.clone(),
            }),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    control.command("open".into()).await.unwrap();
    until_state(&control, SessionState::Running).await;
    while brain_tx.lock().unwrap().is_none() {
        tokio::task::yield_now().await;
    }
    let id = review(&control, delete()).await;
    let mut events = control.events().await.unwrap();
    brain_tx
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .unbounded_send(Err(ModelError::Transport("network dropped".into())))
        .unwrap();
    assert!(matches!(
        events.recv().await,
        Ok(SessionEvent::Error(msg)) if msg.contains("network dropped")
    ));
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Reviewing
    );
    assert!(matches!(
        click_confirm(&io, &control, id).await,
        Ok(ResultMsg::Executed { .. })
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn targeted_live_cancellation_during_playback_keeps_sibling_deferred_call() {
    struct GatedPlaybackAudio {
        io: Arc<Harness>,
        gate: Arc<tokio::sync::Notify>,
    }
    impl AudioBackend for GatedPlaybackAudio {
        fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
            self.io.capture_16k()
        }
        fn play_24k(&self, _: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
            let io = self.io.clone();
            let gate = self.gate.clone();
            Box::pin(async move {
                io.log("play");
                gate.notified().await;
                Ok(())
            })
        }
        fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
            self.io.flush_playback()
        }
        fn is_playing(&self) -> bool {
            false
        }
    }

    let io = duplex_harness();
    let gate = Arc::new(tokio::sync::Notify::new());
    let audio = Arc::new(GatedPlaybackAudio {
        io: io.clone(),
        gate: gate.clone(),
    });
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(audio),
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
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
    until_logged(&io, "play").await;
    io.trace.lock().unwrap().clear();

    let mut header_a = envelope(&control.status().await.unwrap());
    header_a.command_id = "call-a".into();
    let header_b = Envelope {
        command_id: "call-b".into(),
        seq: header_a.seq + 1,
        ..header_a.clone()
    };
    let cancel_b = withdraw(header_b.command_id.clone());
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header_a,
            update: Update::Ready(Action::Text("keep".into())),
        })
        .unwrap();
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header_b,
            update: Update::Ready(Action::Text("drop".into())),
        })
        .unwrap();
    brain.unbounded_send(cancel_b).unwrap();
    tokio::task::yield_now().await;
    assert!(!io.trace.lock().unwrap().contains(&"flush"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    gate.notify_waiters();
    until_inputs(&io, 4).await;
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(matches!(
        &io.applied.lock().unwrap()[0].1,
        Primitive::Text(text) if text == "keep"
    ));
}

#[tokio::test]
async fn brain_finished_preserves_active_microphone_recognizer() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    until_state(&control, SessionState::Listening).await;
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 4).await;
    assert_eq!(io.brains.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn brain_eof_during_playback_preserves_active_microphone_recognizer() {
    struct GatedAudio {
        io: Arc<Harness>,
        gate: Arc<tokio::sync::Notify>,
    }
    impl AudioBackend for GatedAudio {
        fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
            self.io.capture_16k()
        }
        fn play_24k(&self, _: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
            let io = self.io.clone();
            let gate = self.gate.clone();
            Box::pin(async move {
                io.log("play");
                gate.notified().await;
                Ok(())
            })
        }
        fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
            self.io.flush_playback()
        }
        fn is_playing(&self) -> bool {
            false
        }
    }
    struct ClosingBrain {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        drop_first: Arc<tokio::sync::Notify>,
    }
    impl deskdive::models::Brain for ClosingBrain {
        fn open(
            &self,
            _ctx: Ctx,
            mut input: deskdive::models::Input<BrainInput>,
        ) -> deskdive::models::Output<BrainEvent> {
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            let drop_first = self.drop_first.clone();
            if call == 0 {
                let (tx, rx) = futures::channel::mpsc::unbounded();
                tokio::spawn(async move {
                    let _ = futures::StreamExt::next(&mut input).await;
                    let _ = tx.unbounded_send(Ok(BrainEvent::Audio(vec![42])));
                    drop_first.notified().await;
                    drop(input);
                    drop(tx);
                });
                Box::pin(rx)
            } else {
                tokio::spawn(async move {
                    while futures::StreamExt::next(&mut input).await.is_some() {}
                });
                Box::pin(futures::stream::pending())
            }
        }
    }

    let io = duplex_harness();
    let gate = Arc::new(tokio::sync::Notify::new());
    let drop_first = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(Arc::new(GatedAudio {
            io: io.clone(),
            gate: gate.clone(),
        })),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: Arc::new(ClosingBrain {
                calls: calls.clone(),
                drop_first: drop_first.clone(),
            }),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_logged(&io, "play").await;
    drop_first.notify_waiters();
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    gate.notify_waiters();
    until_state(&control, SessionState::Listening).await;
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());

    mic.unbounded_send(voiced_onset()).unwrap();
    until_state(&control, SessionState::Running).await;
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[tokio::test(start_paused = true)]
async fn duplex_quiet_mic_stays_listening_and_voiced_pcm_carries_recent_preroll() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![9, 8]).unwrap();
    mic.unbounded_send(vec![0; 200]).unwrap();
    tokio::time::sleep(Duration::from_millis(1)).await;
    io.physical(InputKind::Motion { dx: 50., dy: 50. });
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(!io.trace.lock().unwrap().contains(&"observe"));

    mic.unbounded_send(vec![23; 4_500]).unwrap();
    mic.unbounded_send(vec![17; 250]).unwrap();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 2).await;
    let expected = [vec![0; 50], vec![23; 4_500], vec![17; 250], voiced_onset()].concat();
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Audio(pcm)
        if pcm == &expected && pcm.len() <= 9_600)
    );

    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    until_state(&control, SessionState::Listening).await;
    let mic = io.microphones.lock().unwrap().last().unwrap().clone();
    mic.unbounded_send([vec![12; 300], vec![19; 4_800]].concat())
        .unwrap();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 4).await;
    let expected = [vec![19; 4_800], voiced_onset()].concat();
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[2], BrainInput::Audio(pcm) if pcm == &expected)
    );
}

#[tokio::test(start_paused = true)]
async fn duplex_onset_requires_sustained_voice_across_capture_chunks() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    // A loud impulse and a short burst separated by quiet must never add up.
    mic.unbounded_send([vec![i16::MIN], vec![0; 4_799]].concat())
        .unwrap();
    mic.unbounded_send(vec![2_048; 800]).unwrap();
    mic.unbounded_send(vec![0; 4_800]).unwrap();
    for n in [17, 501, 1_081] {
        mic.unbounded_send(vec![2_048; n]).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(1)).await;
    io.physical(InputKind::Motion { dx: 50., dy: 50. });
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    assert_eq!(io.captures.load(Ordering::Relaxed), 0);
    assert!(io.brains.lock().unwrap().is_empty());

    // The final sample opens the turn. Keep the tail of that packet exactly once.
    mic.unbounded_send(vec![2_048, 17, 25]).unwrap();
    until_inputs(&io, 2).await;
    let expected = [vec![0; 4_800], vec![2_048; 1_600], vec![17, 25]].concat();
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Audio(pcm) if pcm == &expected)
    );
    assert_eq!(io.brains.lock().unwrap().len(), 1);
}

#[derive(Default)]
struct DuplexEvents(std::sync::Mutex<Events<Result<BrainEvent, ModelError>>>);

impl DuplexEvents {
    fn push(&self, event: Result<BrainEvent, ModelError>) {
        self.0.lock().unwrap().push(event);
    }
}

struct GatedDuplex {
    io: Arc<Harness>,
    events: DuplexEvents,
    played: Events<Pcm>,
    release_audio: Semaphore,
    playing: std::sync::atomic::AtomicBool,
    opens: std::sync::atomic::AtomicUsize,
    finished: Arc<Semaphore>,
    text_read: Arc<Semaphore>,
    input: std::sync::Mutex<Option<Input<BrainInput>>>,
}

impl GatedDuplex {
    async fn read_opening(&self) -> Input<BrainInput> {
        let mut input = self.input.lock().unwrap().take().unwrap();
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        input
    }

    async fn read_single_result(&self) {
        let mut input = self.read_opening().await;
        timeout(Duration::from_secs(2), async {
            assert!(matches!(
                input.next().await,
                Some(BrainInput::ToolResult { .. })
            ));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
        })
        .await
        .unwrap();
    }

    async fn until_text_read(&self) {
        timeout(Duration::from_secs(2), self.text_read.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
    }

    async fn start(io: Arc<Harness>) -> (Arc<Self>, ControlHandle) {
        let (duplex, control) = Self::connect(io).await;
        control.command("explain the frame".into()).await.unwrap();
        (duplex, control)
    }

    async fn start_responsive(io: Arc<Harness>) -> (Arc<Self>, ControlHandle) {
        let (duplex, control) =
            Self::connect_with_desktop(io.clone(), Arc::new(AdvancingDesktop(io))).await;
        control.command("explain the frame".into()).await.unwrap();
        (duplex, control)
    }

    async fn connect(io: Arc<Harness>) -> (Arc<Self>, ControlHandle) {
        Self::connect_with_desktop(io.clone(), io).await
    }

    async fn connect_with_desktop(
        io: Arc<Harness>,
        desktop: Arc<dyn DesktopBackend>,
    ) -> (Arc<Self>, ControlHandle) {
        let duplex = Arc::new(Self {
            io: io.clone(),
            events: DuplexEvents::default(),
            played: Events::default(),
            release_audio: Semaphore::new(0),
            playing: Default::default(),
            opens: Default::default(),
            finished: Arc::new(Semaphore::new(0)),
            text_read: Arc::new(Semaphore::new(0)),
            input: Default::default(),
        });
        let control = start_control(
            config(),
            desktop,
            io.clone(),
            Some(duplex.clone()),
            ModelBundle {
                decider: Arc::new(NoopDecider),
                brain: duplex.clone(),
                speech: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap();
        (duplex, control)
    }
}

impl deskdive::models::Brain for GatedDuplex {
    fn open(&self, _: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        *self.input.lock().unwrap() = Some(input);
        let mut events = self.events.0.lock().unwrap();
        if self.opens.fetch_add(1, Ordering::Relaxed) > 0 {
            *events = Events::default();
        }
        let finished = self.finished.clone();
        let text_read = self.text_read.clone();
        events
            .stream()
            .inspect(move |event| {
                if matches!(event, Ok(BrainEvent::Finished)) {
                    finished.add_permits(1);
                } else if matches!(event, Ok(BrainEvent::TextDelta(_))) {
                    text_read.add_permits(1);
                }
            })
            .boxed()
    }
}

impl AudioBackend for GatedDuplex {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        self.io.capture_16k()
    }

    fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async move {
            self.played.push(pcm);
            self.release_audio.acquire().await.unwrap().forget();
            self.io.log("audio submitted");
            Ok(())
        })
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        self.io.flush_playback()
    }

    fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }
}

async fn next_played(played: &mut (impl Stream<Item = Pcm> + Unpin)) -> Pcm {
    timeout(Duration::from_secs(2), played.next())
        .await
        .expect("playback did not start")
        .unwrap()
}

fn queue_text(duplex: &GatedDuplex, status: &ControlStatus, ids: std::ops::RangeInclusive<u64>) {
    for id in ids {
        let mut header = envelope(status);
        header.observation_id = None;
        header.seq = id;
        header.command_id = format!("command-{id}");
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: header,
            update: Update::Ready(Action::Text(format!("text-{id}"))),
        }));
    }
}

#[tokio::test]
async fn overflow_nack_follows_all_nine_executed_tools() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start_responsive(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let held = io.actuator.lock().await;
    let mut session = control.events().await.unwrap();
    queue_text(&duplex, &control.status().await.unwrap(), 1..=10);
    duplex
        .events
        .push(Ok(BrainEvent::TextDelta("queued".into())));
    duplex.until_text_read().await;
    drop(held);
    assert!(matches!(
        timeout(Duration::from_secs(2), session.recv())
            .await
            .unwrap(),
        Ok(SessionEvent::Text(_))
    ));
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(input.next().await, Some(BrainInput::Observation { .. })));
        for id in 1..=10 {
            let Some(BrainInput::ToolResult { command_id, result }) = input.next().await else {
                panic!("missing tool result {id}");
            };
            assert_eq!(command_id, format!("command-{id}"));
            if id == 10 {
                assert!(matches!(result, ResultMsg::Nack { reason, .. } if reason == "Too many queued updates"));
            } else {
                assert!(matches!(result, ResultMsg::Executed { .. }));
            }
            assert!(matches!(input.next().await, Some(BrainInput::Observation { .. })));
        }
    }).await.unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 9);
}

#[tokio::test]
async fn runaway_queue_pauses_after_32_waiting_tools() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let status = control.status().await.unwrap();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: envelope(&status),
        update: Update::Ready(Action::Text("slow".into())),
    }));
    until_logged(&io, "holding").await;
    let mut session = control.events().await.unwrap();
    queue_text(&duplex, &status, 2..=33);
    duplex.events.push(Ok(BrainEvent::TextDelta("full".into())));
    duplex.until_text_read().await;
    queue_text(&duplex, &status, 34..=34);
    assert!(
        matches!(timeout(Duration::from_secs(2), session.recv()).await.unwrap(),
        Ok(SessionEvent::Error(reason)) if reason == "Too many queued updates")
    );
    until_state(&control, SessionState::Paused).await;
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
}

#[tokio::test]
async fn two_finished_markers_bind_queued_tools_to_turn_three() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let status = control.status().await.unwrap();
    let first = envelope(&status);
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: first.clone(),
        update: Update::Ready(Action::Text("slow".into())),
    }));
    until_logged(&io, "holding").await;
    duplex.events.push(Ok(BrainEvent::Finished));
    duplex.events.push(Ok(BrainEvent::Finished));
    queue_text(&duplex, &status, 2..=3);
    for (id, turn_id) in [(2, 3), (3, 2)] {
        duplex.events.push(Ok(BrainEvent::ToolWithdrawn {
            command_id: format!("command-{id}"),
            turn_id,
        }));
    }
    duplex.events.push(Ok(withdraw(first.command_id)));
    duplex.events.push(Ok(BrainEvent::Finished));
    duplex.read_single_result().await;
    until_state(&control, SessionState::Listening).await;
    assert!(matches!(io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "text-3"));
}

#[tokio::test]
async fn finished_then_interrupted_binds_the_replacement_tool_to_turn_three() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    for (id, turn_id) in [("A", 1), ("B", 3)] {
        io.trace.lock().unwrap().clear();
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: Envelope {
                command_id: id.into(),
                ..envelope(&control.status().await.unwrap())
            },
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        let token = io.tokens.lock().unwrap().last().unwrap().clone();
        if turn_id == 1 {
            duplex.events.push(Ok(BrainEvent::Finished));
            duplex.events.push(Ok(BrainEvent::Interrupted));
        } else {
            duplex.events.push(Ok(BrainEvent::ToolWithdrawn {
                command_id: id.into(),
                turn_id,
            }));
        }
        timeout(Duration::from_secs(2), token.cancelled())
            .await
            .expect("tool still active");
    }
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn late_tool_withdrawal_preserves_newer_playing_and_queued_audio() {
    for old_playing in [true, false] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let _input = duplex.read_opening().await;
        let mut played = duplex.played.stream();
        let first = envelope(&control.status().await.unwrap());
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: first.clone(),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        io.trace.lock().unwrap().clear();
        if old_playing {
            duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
            assert_eq!(next_played(&mut played).await, vec![1]);
            duplex.events.push(Ok(BrainEvent::Audio(vec![11])));
        }
        duplex.events.push(Ok(BrainEvent::Finished));
        duplex.events.push(Ok(BrainEvent::Audio(vec![2])));
        if !old_playing {
            assert_eq!(next_played(&mut played).await, vec![2]);
        }
        duplex.events.push(Ok(BrainEvent::Audio(vec![3])));
        duplex.events.push(Ok(withdraw(first.command_id)));
        until_logged(&io, "release").await;
        assert_eq!(io.trace.lock().unwrap().contains(&"flush"), old_playing);
        if old_playing {
            assert_eq!(next_played(&mut played).await, vec![2]);
        }
        duplex.release_audio.add_permits(1);
        assert_eq!(next_played(&mut played).await, vec![3]);
        duplex.release_audio.add_permits(1);
        duplex.events.push(Ok(BrainEvent::Finished));
        until_state(&control, SessionState::Listening).await;
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn withdrawal_flushes_submitted_audio_only_while_its_turn_owns_the_sink() {
    for playing_turn in [1, 2] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut played = duplex.played.stream();
        let first = envelope(&control.status().await.unwrap());
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: first.clone(),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        duplex.playing.store(true, Ordering::Relaxed);
        for sample in 1..=playing_turn {
            io.trace.lock().unwrap().clear();
            if sample == 2 {
                duplex.events.push(Ok(BrainEvent::Finished));
            }
            duplex.events.push(Ok(BrainEvent::Audio(vec![sample])));
            assert_eq!(next_played(&mut played).await, vec![sample]);
            duplex.release_audio.add_permits(1);
            until_logged(&io, "audio submitted").await;
        }
        duplex.events.push(Ok(withdraw(first.command_id)));
        until_logged(&io, "release").await;
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        assert_eq!(
            io.trace.lock().unwrap().contains(&"flush"),
            playing_turn == 1
        );
    }
}

#[tokio::test]
async fn duplex_interruptions_and_brain_errors_preempt_work_and_playback() {
    for event in [
        Ok(BrainEvent::Interrupted),
        Err(ModelError::DeadlineExceeded),
    ] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut played = duplex.played.stream();
        duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
        assert_eq!(next_played(&mut played).await, vec![1]);

        let status = control.status().await.unwrap();
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&status),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        io.trace.lock().unwrap().clear();
        let mut session = control.events().await.unwrap();
        queue_text(&duplex, &status, 2..=10);
        let is_error = event.is_err();
        duplex.events.push(event);

        until_logged(&io, "flush").await;
        let after = control.status().await.unwrap();
        assert_eq!(
            after.state,
            if is_error {
                SessionState::Paused
            } else {
                SessionState::Running
            }
        );
        assert!(after.generation_id > status.generation_id);
        assert!(io.tokens.lock().unwrap()[0].is_cancelled());
        assert!(io.trace.lock().unwrap().contains(&"flush"));
        assert!(io.applied.lock().unwrap().is_empty());
        if is_error {
            assert!(matches!(session.try_recv(), Ok(SessionEvent::Error(text))
                if text == ModelError::DeadlineExceeded.to_string()));
        }
    }
}

#[tokio::test]
async fn brain_stop_and_cancel_preempt_a_held_actuator() {
    for (update, state) in [
        (Update::Cancelled("cancel".into()), SessionState::Paused),
        (Update::Ready(Action::Stop), SessionState::Terminated),
    ] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update,
        }));
        until_state(&control, state).await;
        assert!(io.tokens.lock().unwrap()[0].is_cancelled());
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn remote_interruption_cannot_clear_local_review() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: envelope(&control.status().await.unwrap()),
        update: delete(),
    }));
    let waiting = until_state(&control, SessionState::Reviewing).await;
    duplex.events.push(Ok(BrainEvent::Interrupted));
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(control.status().await.unwrap(), waiting);
    control
        .cancel_review(waiting.review_id.unwrap())
        .await
        .unwrap();
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_of_reviewed_delete_matches_only_the_original_tool_and_frame() {
    let io = duplex_harness();
    let control = io.start().await;
    control.command("manage files".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (ctx, events) = io.brains.lock().unwrap()[0].clone();
    let origin = envelope(&control.status().await.unwrap());
    assert!(origin.observation_id.is_some());
    events
        .unbounded_send(BrainEvent::Update {
            envelope: origin.clone(),
            update: delete(),
        })
        .unwrap();
    let review = until_state(&control, SessionState::Reviewing).await;
    let held = io.actuator.lock().await;
    io.confirm(review.review_id.unwrap());
    let active = until_state(&control, SessionState::Running).await;
    assert_ne!(active.observation_id, origin.observation_id);
    let cancel = Update::Cancelled("cancel".into());
    for wrong in [
        Envelope {
            command_id: "other".into(),
            ..origin.clone()
        },
        Envelope {
            observation_id: Some(999),
            ..origin.clone()
        },
        Envelope {
            scene_revision: origin.scene_revision + 1,
            ..origin.clone()
        },
    ] {
        assert!(matches!(
            control.submit(wrong, cancel.clone()).await.unwrap(),
            ResultMsg::Nack { .. }
        ));
    }
    events
        .unbounded_send(BrainEvent::Update {
            envelope: origin,
            update: cancel,
        })
        .unwrap();
    timeout(Duration::from_secs(2), ctx.cancellation_token.cancelled())
        .await
        .unwrap();
    drop(held);
    until_state(&control, SessionState::Paused).await;
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn full_brain_input_allows_barge_in_and_prioritizes_feedback_over_recent_audio() {
    for barge_in in [false, true] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mic = io.microphones.lock().unwrap()[0].clone();
        let mut input = duplex.input.lock().unwrap().take().unwrap();
        // Two initial inputs plus 126 chunks fill the channel. Only the last 64 queued chunks survive.
        for sample in 100..296 {
            mic.unbounded_send(vec![sample]).unwrap();
        }
        let mut session = control.events().await.unwrap();
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("done".into())),
        }));
        duplex
            .events
            .push(Ok(BrainEvent::TextDelta("processed".into())));
        assert!(matches!(
            timeout(Duration::from_secs(2), session.recv())
                .await
                .unwrap(),
            Ok(SessionEvent::Text(_))
        ));
        if barge_in {
            mic.unbounded_send(vec![1]).unwrap();
            until_state(&control, SessionState::Listening).await;
            assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
            continue;
        }
        timeout(Duration::from_secs(2), async {
            assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
            for sample in 100..226 {
                assert!(
                    matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [sample])
                );
            }
            assert!(matches!(
                input.next().await,
                Some(BrainInput::ToolResult {
                    result: ResultMsg::Executed { .. },
                    ..
                })
            ));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
            for sample in 232..296 {
                assert!(
                    matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [sample])
                );
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn simultaneous_finished_and_speech_keep_the_recognizer_and_start_a_new_turn() {
    for final_text in [true, false] {
        let io = duplex_harness();
        let control = io.start().await;
        control.command("first".into()).await.unwrap();
        until_inputs(&io, 2).await;
        let mic = io.microphones.lock().unwrap()[0].clone();
        let (ctx, events) = io.brains.lock().unwrap()[0].clone();
        events.unbounded_send(BrainEvent::Finished).unwrap();
        mic.unbounded_send(if final_text { vec![3] } else { voiced_onset() })
            .unwrap();
        timeout(Duration::from_secs(2), async {
            while io.brains.lock().unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        until_inputs(&io, 4).await;
        assert!(ctx.cancellation_token.is_cancelled());
        assert_eq!(io.microphones.lock().unwrap().len(), 1);
        assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
        let history = io.brain_inputs.lock().unwrap();
        assert!(matches!(
            history.last(),
            Some(BrainInput::Observation { .. })
        ));
        let prompt = &history[history.len() - 2];
        if final_text {
            assert!(matches!(prompt, BrainInput::Text(text) if text == "draft"));
        } else {
            assert!(matches!(prompt, BrainInput::Audio(pcm) if pcm == &voiced_onset()));
        }
    }
}

#[tokio::test]
async fn terminal_deferred_withdrawal_preserves_only_already_completed_steps() {
    for typed in [false, true] {
        for acted in [false, true] {
            let io = Arc::new(Harness::default());
            let (duplex, control) = GatedDuplex::connect(io.clone()).await;
            let handle = control.clone();
            let terminal = tokio::spawn(async move {
                handle
                    .command_with_origin(CommandOrigin::Cli, "inspect".into())
                    .await
            });
            until_state(&control, SessionState::Running).await;
            let mut input = duplex.read_opening().await;
            if acted {
                queue_text(&duplex, &control.status().await.unwrap(), 1..=1);
                assert!(matches!(
                    input.next().await,
                    Some(BrainInput::ToolResult {
                        result: ResultMsg::Executed { .. },
                        ..
                    })
                ));
                assert!(matches!(
                    input.next().await,
                    Some(BrainInput::Observation { .. })
                ));
            }
            let mut playing = duplex.played.stream();
            duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
            assert_eq!(next_played(&mut playing).await, [1]);
            let header = envelope(&control.status().await.unwrap());
            duplex.events.push(Ok(BrainEvent::Update {
                envelope: header.clone(),
                update: Update::Ready(Action::Text("queued".into())),
            }));
            duplex.events.push(Ok(if typed {
                withdraw(header.command_id)
            } else {
                BrainEvent::Update {
                    envelope: header,
                    update: Update::Cancelled("withdrawn".into()),
                }
            }));
            duplex.events.push(Ok(BrainEvent::Finished));
            timeout(Duration::from_secs(2), duplex.finished.acquire())
                .await
                .unwrap()
                .unwrap()
                .forget();
            assert!(!terminal.is_finished());
            duplex.release_audio.add_permits(1);
            let outcome = timeout(Duration::from_secs(2), terminal)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(io.applied.lock().unwrap().len(), usize::from(acted));
            assert_eq!(
                outcome,
                if acted {
                    CommandOutcome::Completed
                } else {
                    CommandOutcome::Cancelled
                },
                "typed={typed}, acted={acted}"
            );
        }
    }
}

#[tokio::test]
async fn withdrawal_cancels_an_inflight_dry_run_preview() {
    let io = Arc::new(Harness::default());
    let control = io
        .start_with_config(ControlConfig {
            execution_mode: ExecutionMode::DryRun,
            ..config()
        })
        .await;
    let handle = control.clone();
    let terminal = tokio::spawn(async move {
        handle
            .command_with_origin(CommandOrigin::Cli, "inspect".into())
            .await
    });
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let header = envelope(&control.status().await.unwrap());
    let held = io.preview_gate.lock().await;
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header.clone(),
            update: Update::Ready(Action::Move {
                target: Target::Point(NormPoint { x: 0.25, y: 0.75 }),
            }),
        })
        .unwrap();
    until_logged(&io, "preview queued").await;
    brain.unbounded_send(withdraw(header.command_id)).unwrap();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    drop(held);
    let outcome = timeout(Duration::from_secs(2), terminal)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(outcome, CommandOutcome::Cancelled);
    assert!(!io.trace.lock().unwrap().contains(&"preview drawn"));
    assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn withdrawing_a_committed_preview_allows_the_next_turn_before_ack() {
    let io = Arc::new(Harness::default());
    let control = io
        .start_with_config(ControlConfig {
            execution_mode: ExecutionMode::DryRun,
            ..config()
        })
        .await;
    control.command("inspect".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let preview = |header, x| BrainEvent::Update {
        envelope: header,
        update: Update::Ready(Action::Move {
            target: Target::Point(NormPoint { x, y: 0.5 }),
        }),
    };
    let first = envelope(&control.status().await.unwrap());
    let ack = io.preview_ack.lock().await;
    brain.unbounded_send(preview(first.clone(), 0.25)).unwrap();
    until_logged(&io, "preview drawn").await;
    // Queue the second turn while the first receipt is still outstanding.
    let second = envelope(&control.status().await.unwrap());
    io.trace.lock().unwrap().clear();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    brain.unbounded_send(preview(second.clone(), 0.75)).unwrap();
    brain.unbounded_send(withdraw(first.command_id)).unwrap();
    until_logged(&io, "release").await;
    drop(ack);
    until_inputs(&io, 4).await;
    let inputs = io.brain_inputs.lock().unwrap();
    let BrainInput::ToolResult { command_id, result } = &inputs[2] else {
        panic!("missing preview result")
    };
    assert_eq!(command_id, &second.command_id);
    assert!(
        matches!(
            result,
            ResultMsg::Planned {
                preview: Some(_),
                ..
            }
        ),
        "{result:?}"
    );
    assert!(io.trace.lock().unwrap().contains(&"preview drawn"));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn terminal_stop_during_an_inflight_job_is_stopped() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let handle = control.clone();
    let terminal = tokio::spawn(async move {
        handle
            .command_with_origin(CommandOrigin::Cli, "inspect".into())
            .await
    });
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    io.stall_capture.store(true, Ordering::Relaxed);
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Inspect {
                target: None,
                region: None,
            }),
        })
        .unwrap();
    until_logged(&io, "capturing").await;
    control.stop().await.unwrap();
    assert_eq!(terminal.await.unwrap().unwrap(), CommandOutcome::Stopped);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn terminal_interrupted_post_click_capture_preserves_the_review_receipt() {
    for stop in [false, true] {
        let io = Arc::new(Harness::default());
        let control = io
            .start_with_config(ControlConfig {
                execution_mode: ExecutionMode::StepConfirm,
                ..config()
            })
            .await;
        let handle = control.clone();
        let terminal = tokio::spawn(async move {
            handle
                .command_with_origin(CommandOrigin::Cli, "inspect".into())
                .await
        });
        until_inputs(&io, 2).await;
        let (_, brain) = io.brains.lock().unwrap()[0].clone();
        let header = envelope(&control.status().await.unwrap());
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: header.clone(),
                update: query_click("inbox"),
            })
            .unwrap();
        let review = until_state(&control, SessionState::Reviewing).await;
        let mut outcomes = control.review_outcomes();
        let held = io.actuator.lock().await;
        io.confirm(review.review_id.unwrap());
        until_state(&control, SessionState::Running).await;
        io.stall_capture.store(true, Ordering::Relaxed);
        drop(held);
        until_logged(&io, "capturing").await;
        if stop {
            control.stop().await.unwrap();
        } else {
            brain.unbounded_send(withdraw(header.command_id)).unwrap();
            brain.unbounded_send(BrainEvent::Finished).unwrap();
        }
        let result = timeout(Duration::from_secs(2), terminal)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(result, CommandOutcome::AppliedUnverified);
        let (id, result) = timeout(Duration::from_secs(2), outcomes.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Some(id), review.review_id);
        let message = result.unwrap();
        assert_eq!(message.wire_payload()["retryable"], false);
        assert!(
            matches!(message, ResultMsg::AppliedUnverified { receipt, .. }
            if receipt.observation_id == io.applied.lock().unwrap()[0].0)
        );
        assert_eq!(io.applied.lock().unwrap().len(), 1);
        assert_eq!(control.status().await.unwrap().observation_id, None);
        assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn stop_during_client_post_click_capture_returns_non_retryable_receipt() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let frame = control.observe(CaptureRequest::default()).await.unwrap();
    io.stall_capture.store(true, Ordering::Relaxed);
    let handle = control.clone();
    let call = tokio::spawn(async move { submit(&handle, query_click("inbox")).await });
    until_logged(&io, "capturing").await;
    control.stop().await.unwrap();
    let message = call.await.unwrap().unwrap();
    assert_eq!(message.wire_payload()["retryable"], false);
    assert!(
        matches!(message, ResultMsg::AppliedUnverified { receipt, .. }
        if receipt.observation_id == frame.observation_id)
    );
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn terminal_withdrawal_of_sole_active_tool_is_cancelled() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let handle = control.clone();
    let outcome = tokio::spawn(async move {
        handle
            .command_with_origin(CommandOrigin::Cli, "write".into())
            .await
    });
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let header = envelope(&control.status().await.unwrap());
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header.clone(),
            update: Update::Ready(Action::Text("slow".into())),
        })
        .unwrap();
    until_logged(&io, "holding").await;
    brain.unbounded_send(withdraw(header.command_id)).unwrap();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), outcome)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        CommandOutcome::Cancelled
    );
    assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn terminal_stream_cancellation_and_failure_have_distinct_outcomes() {
    for (error, expected) in [
        (ModelError::Cancelled, CommandOutcome::Cancelled),
        (
            ModelError::Transport("offline".into()),
            CommandOutcome::Failed,
        ),
    ] {
        let io = Arc::new(Harness::default());
        let (duplex, control) = GatedDuplex::connect(io.clone()).await;
        let handle = control.clone();
        let terminal = tokio::spawn(async move {
            handle
                .command_with_origin(CommandOrigin::Cli, "inspect".into())
                .await
        });
        until_state(&control, SessionState::Running).await;
        let _input = duplex.read_opening().await;
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        duplex.events.push(Err(error));
        assert_eq!(
            timeout(Duration::from_secs(2), terminal)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            expected
        );
        assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    }
}

#[tokio::test]
async fn terminal_retirement_does_not_wait_for_unread_microphone_audio() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.read_opening().await;
    io.microphones.lock().unwrap()[0]
        .unbounded_send(vec![9])
        .unwrap();
    duplex
        .events
        .push(Ok(BrainEvent::TextDelta("heard".into())));
    duplex.until_text_read().await;
    duplex.events.push(Ok(BrainEvent::Finished));
    until_state(&control, SessionState::Listening).await;
    assert!(matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [9]));
}

#[tokio::test]
async fn terminal_feedback_must_be_consumed_even_without_backpressure() {
    for disconnect in [false, true] {
        let io = Arc::new(Harness::default());
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut input = duplex.read_opening().await;
        let mut events = control.events().await.unwrap();
        let held = io.actuator.lock().await;
        queue_text(&duplex, &control.status().await.unwrap(), 1..=1);
        duplex.events.push(Ok(BrainEvent::Finished));
        duplex.finished.acquire().await.unwrap().forget();
        drop(held);
        until_logged(&io, "apply").await;
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        if disconnect {
            drop(input);
        } else {
            assert!(matches!(
                input.next().await,
                Some(BrainInput::ToolResult { .. })
            ));
            assert_eq!(control.status().await.unwrap().state, SessionState::Running);
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
        }
        // No status request may wake the reactor after the final read or disconnect.
        timeout(Duration::from_secs(2), async {
            while !matches!(
                events.recv().await.unwrap(),
                SessionEvent::State(SessionState::Ready)
            ) {}
        })
        .await
        .expect("feedback drain did not wake the owner");
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_output_only_waits_for_playback_to_drain() {
    let io = Arc::new(Harness::default());
    let (duplex, control) = GatedDuplex::connect(io.clone()).await;
    let handle = control.clone();
    let terminal = tokio::spawn(async move {
        handle
            .command_with_origin(CommandOrigin::Cli, "read".into())
            .await
    });
    until_state(&control, SessionState::Running).await;
    let _input = duplex.read_opening().await;
    assert!(io.microphones.lock().unwrap().is_empty());
    duplex.playing.store(true, Ordering::Relaxed);
    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    duplex.release_audio.add_permits(1);
    until_logged(&io, "audio submitted").await;
    duplex.events.push(Ok(BrainEvent::Finished));
    duplex.finished.acquire().await.unwrap().forget();
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(!terminal.is_finished());
    duplex.playing.store(false, Ordering::Relaxed);
    assert_eq!(
        timeout(Duration::from_millis(100), terminal)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        CommandOutcome::Completed
    );
}

#[tokio::test]
async fn finished_waits_for_backpressured_feedback_until_delivery_or_disconnect() {
    for disconnect in [false, true] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut input = duplex.input.lock().unwrap().take().unwrap();
        let held = io.actuator.lock().await;
        let status = control.status().await.unwrap();
        let mic = io.microphones.lock().unwrap()[0].clone();
        for _ in 0..126 {
            mic.unbounded_send(vec![9]).unwrap();
        }
        queue_text(&duplex, &status, 1..=1);
        duplex.events.push(Ok(BrainEvent::Finished));
        timeout(Duration::from_secs(2), duplex.finished.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        drop(held);
        until_logged(&io, "apply").await;
        let waiting = control.status().await.unwrap();
        assert_ne!(waiting.observation_id, status.observation_id);
        assert_eq!(waiting.state, SessionState::Running);
        if disconnect {
            drop(input);
        } else {
            timeout(Duration::from_secs(2), async {
                assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
                assert!(matches!(
                    input.next().await,
                    Some(BrainInput::Observation { .. })
                ));
                for _ in 0..126 {
                    assert!(matches!(input.next().await, Some(BrainInput::Audio(_))));
                }
                assert!(matches!(
                    input.next().await,
                    Some(BrainInput::ToolResult {
                        result: ResultMsg::Executed { .. },
                        ..
                    })
                ));
                assert!(
                    matches!(input.next().await, Some(BrainInput::Observation { observation, .. })
                    if Some(observation.observation_id) == waiting.observation_id)
                );
            })
            .await
            .unwrap();
        }
        until_state(&control, SessionState::Listening).await;
    }
}

#[tokio::test]
async fn finished_socket_still_handles_interruption_during_playback() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut played = duplex.played.stream();
    duplex.events.push(Ok(BrainEvent::Audio(vec![4])));
    assert_eq!(next_played(&mut played).await, vec![4]);
    io.trace.lock().unwrap().clear();
    duplex.events.push(Ok(BrainEvent::Finished));
    duplex.events.push(Ok(BrainEvent::Interrupted));
    until_logged(&io, "flush").await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert_eq!(duplex.opens.load(Ordering::Relaxed), 1);
    assert!(io.trace.lock().unwrap().contains(&"flush"));
}

#[tokio::test]
async fn duplex_finished_waits_for_work_and_playback_in_either_order() {
    for audio_first in [false, true] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut played = duplex.played.stream();
        duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
        assert_eq!(next_played(&mut played).await, vec![1]);
        for sample in 2..=5 {
            duplex.events.push(Ok(BrainEvent::Audio(vec![sample])));
        }

        let mut session = control.events().await.unwrap();
        let mut held = Some(io.actuator.lock().await);
        let status = control.status().await.unwrap();
        let mut header = envelope(&status);
        header.observation_id = None;
        for text in ["first", "second"] {
            duplex.events.push(Ok(BrainEvent::Update {
                envelope: header.clone(),
                update: Update::Ready(Action::Text(text.into())),
            }));
            header.seq += 1;
        }
        duplex
            .events
            .push(Ok(BrainEvent::TextDelta("queued".into())));
        duplex.events.push(Ok(BrainEvent::Finished));
        duplex.until_text_read().await;
        // Reading the text proves both tools arrived. Allow the owner to check
        // for an immediately queued withdrawal before dispatching the first one.
        timeout(Duration::from_secs(2), async {
            while control.status().await.unwrap().next_seq == status.next_seq {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            control.status().await.unwrap().next_seq,
            status.next_seq + 1
        );

        timeout(Duration::from_secs(2), duplex.finished.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        duplex.playing.store(true, Ordering::Relaxed);
        io.microphones.lock().unwrap()[0]
            .unbounded_send(vec![512, 512])
            .unwrap();
        let mut input = duplex.input.lock().unwrap().take().unwrap();
        timeout(Duration::from_secs(2), async {
            assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
            assert!(
                matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [512, 512])
            );
        })
        .await
        .unwrap();
        duplex.playing.store(false, Ordering::Relaxed);

        if !audio_first {
            drop(held.take());
            timeout(Duration::from_secs(2), async {
                while io.applied.lock().unwrap().len() < 2 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        // Queued chunks retain their full sequence aligned with playback.
        duplex.release_audio.add_permits(4);
        for sample in 2..=5 {
            assert_eq!(next_played(&mut played).await, vec![sample]);
        }
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        duplex.release_audio.add_permits(1);
        if let Some(held) = held {
            timeout(Duration::from_secs(2), async {
                while duplex.release_audio.available_permits() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(control.status().await.unwrap().state, SessionState::Running);
            drop(held);
        }

        assert!(
            matches!(timeout(Duration::from_secs(2), session.recv()).await.unwrap(),
            Ok(SessionEvent::Text(text)) if text == "queued")
        );
        for _ in 0..2 {
            assert!(matches!(
                input.next().await,
                Some(BrainInput::ToolResult {
                    result: ResultMsg::Executed { .. },
                    ..
                })
            ));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
        }
        let idle = until_state(&control, SessionState::Listening).await;
        assert!(idle.generation_id > status.generation_id);
        assert!(matches!(io.applied.lock().unwrap().as_slice(),
            [(_, Primitive::Text(first)), (_, Primitive::Text(second))]
            if first == "first" && second == "second"));
    }
}

struct SwitchingDesktop(Arc<Harness>);

impl DesktopBackend for SwitchingDesktop {
    fn paste_chord(&self) -> Vec<String> {
        vec!["Meta".into(), "v".into()]
    }

    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            let mut frame = self.0.observe(request).await?;
            let window = frame.active_window.as_mut().unwrap();
            match window.id.as_str() {
                "0" => window.app = Some("Chrome".into()),
                "1" => window.title = "Edge Case Handling — VS Code".into(),
                "2" => window.app = Some("Firefox".into()),
                id => {
                    let (app, title) = match id {
                        "3" => ("Chrome_WidgetWin_1", "main.rs — Visual Studio Code"),
                        "4" => ("Chrome_WidgetWin_1", "Inbox — Google Chrome"),
                        "5" => ("Chrome_WidgetWin_1", "Inbox — Microsoft Edge"),
                        "6" => ("MozillaWindowClass", "Docs — Mozilla Firefox"),
                        "7" => ("MozillaWindowClass", "Notes"),
                        _ => unreachable!(),
                    };
                    window.app = Some(app.into());
                    window.title = title.into();
                }
            }
            Ok(frame)
        })
    }

    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.0.apply(id, primitive, token)
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        DesktopBackend::events(self.0.as_ref())
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.0.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
}

#[tokio::test]
async fn clipboard_paste_preserves_the_desktop_chord_through_action_feedback() {
    for modifier in ["Ctrl", "Meta"] {
        let io = Arc::new(Harness::default());
        let desktop: Arc<dyn DesktopBackend> = if modifier == "Meta" {
            Arc::new(SwitchingDesktop(io.clone()))
        } else {
            io.clone()
        };
        let control = start_control(
            config(),
            desktop,
            io.clone(),
            None,
            ModelBundle {
                decider: Arc::new(NoopDecider),
                brain: io.clone(),
                speech: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap();
        submit(&control, semantic("clipboard_paste", ""))
            .await
            .unwrap();
        assert!(matches!(io.applied.lock().unwrap().as_slice(),
            [(_, Primitive::Key { chord })] if chord == &[modifier, "v"]
        ));
    }
}

#[tokio::test]
async fn next_tab_uses_the_live_foreground_on_first_command_and_after_focus_changes() {
    let io = duplex_harness();
    let control = start_control(
        config(),
        Arc::new(SwitchingDesktop(io.clone())),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    control.command("next tab".into()).await.unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(io.checks.lock().unwrap().is_empty());

    io.window.store(1, Ordering::Relaxed);
    control.command("next tab".into()).await.unwrap();
    until_inputs(&io, 2).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Text(text) if text == "next tab")
    );
    assert_eq!(io.applied.lock().unwrap().len(), 1);

    io.window.store(2, Ordering::Relaxed);
    control.command("next tab".into()).await.unwrap();
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    let applied = io.applied.lock().unwrap();
    assert_eq!(applied.len(), 2);
    for (_, primitive) in applied.iter() {
        assert!(matches!(primitive, Primitive::Key { chord } if chord == &["Ctrl", "Tab"]));
    }
}

#[tokio::test]
async fn instant_commands_use_the_desktop_and_leave_brain_for_other_prompts() {
    let io = duplex_harness();
    let control = io.start().await;
    let mut events = control.events().await.unwrap();
    control.command("scroll down 5".into()).await.unwrap();
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(matches!(io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Scroll { target, delta: -5 })] if *target == NormPoint { x: 0.5, y: 0.5 }));
    for expected in [SessionState::Running, SessionState::Listening] {
        assert!(
            matches!(timeout(Duration::from_secs(2), events.recv()).await.unwrap(), Ok(SessionEvent::State(state)) if state == expected)
        );
    }
    assert!(
        io.scenes
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.pill == PillState::Running)
    );

    submit(
        &control,
        Update::Ready(Action::Label {
            at: NormPoint { x: 0.5, y: 0.5 },
            text: "label".into(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(io.scenes.lock().unwrap().last().unwrap().shapes.len(), 1);
    let before = control.status().await.unwrap();
    assert!(before.observation_id.is_some());
    io.capture_only.store(true, Ordering::Relaxed);
    assert!(matches!(
        control.command("scroll down".into()).await,
        Err(ControlError::Desktop(DesktopError::Unavailable(_)))
    ));
    assert_eq!(control.status().await.unwrap(), before);
    assert_eq!(io.scenes.lock().unwrap().last().unwrap().shapes.len(), 1);
    control.command("clear".into()).await.unwrap();
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );

    let captures = io.captures.load(Ordering::Relaxed);
    assert!(matches!(
        control.command("scroll down".into()).await,
        Err(ControlError::Desktop(DesktopError::Unavailable(_)))
    ));
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    assert_eq!(io.captures.load(Ordering::Relaxed), captures);
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(io.checks.lock().unwrap().is_empty());

    let prompt = "clear and scroll down";
    control.command(prompt.into()).await.unwrap();
    until_inputs(&io, 2).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Text(text) if text == prompt)
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn instant_urls_use_the_native_launcher_and_require_destructive_review() {
    use std::{env, fs, os::unix::fs::PermissionsExt};

    const LOG: &str = "DESKDIVE_TEST_INSTANT_URL_LOG";
    let Some(log) = env::var_os(LOG) else {
        // Give only this test process a fake xdg-open, with no browser or network.
        let dir = tempfile::tempdir().unwrap();
        let launcher = dir.path().join("xdg-open");
        fs::write(
            &launcher,
            concat!(
                "#!/bin/sh\n",
                "[ \"$#\" -eq 1 ] || exit 1\n",
                "[ \"$1\" != \"https://example.com/delete/fail\" ] || exit 7\n",
                "printf '%s\\n' \"$1\" >> \"$DESKDIVE_TEST_INSTANT_URL_LOG\"\n",
            ),
        )
        .unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let output = tokio::process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "instant_urls_use_the_native_launcher_and_require_destructive_review",
                "--nocapture",
            ])
            .env("PATH", dir.path())
            .env(LOG, dir.path().join("urls"))
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };

    let io = duplex_harness();
    let control = io.start().await;
    control
        .command("open https://example.com".into())
        .await
        .unwrap();
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    control
        .command("open https://example.com/delete".into())
        .await
        .unwrap();
    let waiting = control.status().await.unwrap();
    assert_eq!(waiting.state, SessionState::Reviewing);
    assert!(
        click_confirm(&io, &control, waiting.review_id.unwrap() + 1)
            .await
            .is_err()
    );
    assert_eq!(control.status().await.unwrap(), waiting);
    assert_eq!(fs::read_to_string(&log).unwrap(), "https://example.com\n");
    assert!(matches!(
        control.command("clear".into()).await,
        Err(ControlError::Blocked(SessionState::Reviewing))
    ));
    io.confirm(waiting.review_id.unwrap());
    until_state(&control, SessionState::Listening).await;
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "https://example.com\nhttps://example.com/delete\n"
    );
    control
        .command("open https://example.com/delete/fail".into())
        .await
        .unwrap();
    let waiting = control.status().await.unwrap();
    let mut events = control.events().await.unwrap();
    io.confirm(waiting.review_id.unwrap());
    timeout(Duration::from_secs(2), async {
        let mut failed = false;
        loop {
            match events.recv().await.unwrap() {
                SessionEvent::Error(message) => {
                    assert!(message.contains("open_url failed"), "{message}");
                    failed = true;
                }
                SessionEvent::State(SessionState::Listening) => {
                    assert!(failed);
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    // A matching id does not authorize a different foreground window.
    control
        .command("open https://example.com/pay".into())
        .await
        .unwrap();
    let review = control.status().await.unwrap().review_id.unwrap();
    io.window.store(1, Ordering::Relaxed);
    assert_eq!(
        click_confirm(&io, &control, review).await.unwrap(),
        ResultMsg::Failed(ERR_DRIFT_CANCELLED.into())
    );
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "https://example.com\nhttps://example.com/delete\n"
    );
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(io.checks.lock().unwrap().is_empty());
}

#[tokio::test]
async fn closing_brain_input_does_not_suppress_interruption_during_a_held_job() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let mic = io.microphones.lock().unwrap()[0].clone();
    let status = control.status().await.unwrap();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: envelope(&status),
        update: Update::Ready(Action::Text("slow".into())),
    }));
    until_logged(&io, "holding").await;
    mic.unbounded_send(vec![9]).unwrap();
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [9]));
    })
    .await
    .unwrap();
    for _ in 0..140 {
        mic.unbounded_send(vec![9]).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(input);
    tokio::time::sleep(Duration::from_millis(10)).await;
    mic.unbounded_send(vec![2_048]).unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(duplex.opens.load(Ordering::Relaxed), 1);
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(!io.tokens.lock().unwrap()[0].is_cancelled());

    io.trace.lock().unwrap().clear();
    duplex.events.push(Ok(BrainEvent::Interrupted));
    until_logged(&io, "flush").await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert_eq!(duplex.opens.load(Ordering::Relaxed), 1);
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn trailing_silence_after_voiced_pcm_does_not_restart_a_finished_dialogue() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 2).await;
    mic.unbounded_send(vec![2_048]).unwrap();
    mic.unbounded_send(vec![0; 4_800]).unwrap();
    until_inputs(&io, 4).await;
    let (_, events) = io.brains.lock().unwrap()[0].clone();
    events.unbounded_send(BrainEvent::Finished).unwrap();
    until_state(&control, SessionState::Listening).await;
    assert_eq!(io.brains.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cancelling_a_queued_or_stale_other_tool_leaves_the_confirmed_action_running() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let mut origin = envelope(&control.status().await.unwrap());
    origin.command_id = "tool-a".into();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: origin.clone(),
        update: delete(),
    }));
    let review = until_state(&control, SessionState::Reviewing).await;
    let held = io.actuator.lock().await;
    io.confirm(review.review_id.unwrap());
    until_state(&control, SessionState::Running).await;

    let mut queued = origin.clone();
    queued.seq += 1;
    queued.command_id = "tool-b".into();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: queued.clone(),
        update: Update::Ready(Action::Text("after-b".into())),
    }));
    // Stale cancellation of an unqueued tool C must also avoid interrupting A or sending a ToolResult.
    duplex.events.push(Ok(withdraw("tool-c")));
    duplex.events.push(Ok(withdraw(queued.command_id)));
    duplex
        .events
        .push(Ok(BrainEvent::TextDelta("still-running".into())));
    let mut session = control.events().await.unwrap();
    duplex.until_text_read().await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    drop(held);
    duplex.events.push(Ok(BrainEvent::Finished));
    assert!(
        matches!(timeout(Duration::from_secs(2), session.recv()).await.unwrap(), Ok(SessionEvent::Text(text)) if text == "still-running")
    );

    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::ToolResult {
                command_id,
                result: ResultMsg::Executed { .. },
            }) if command_id == "tool-a"
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Listening).await;
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Key { .. })]
    ));
}

#[tokio::test]
async fn cancelling_a_fragmented_queued_tool_after_finished_drops_all_fragments_and_retires() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let held = io.actuator.lock().await;
    let mut first = envelope(&control.status().await.unwrap());
    first.command_id = "tool-a".into();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: first.clone(),
        update: Update::Ready(Action::Text("keep".into())),
    }));

    let mut second = first.clone();
    second.seq += 1;
    second.command_id = "tool-b".into();
    second.observation_id = None;
    for update in [
        Update::Begin(Kind::Action),
        Update::Delta("partial".into()),
        Update::Ready(Action::Text("never".into())),
    ] {
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: second.clone(),
            update,
        }));
    }
    duplex.events.push(Ok(BrainEvent::Finished));
    timeout(Duration::from_secs(2), duplex.finished.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    duplex.events.push(Ok(withdraw(second.command_id)));
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(held);

    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::ToolResult { command_id, .. }) if command_id == "tool-a"
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Listening).await;
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "keep"
    ));
}

#[tokio::test(start_paused = true)]
async fn cancelling_the_last_deferred_live_call_after_job_completion_finishes_the_turn() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let mut session = control.events().await.unwrap();
    let status = control.status().await.unwrap();
    let held = io.actuator.lock().await;
    queue_text(&duplex, &status, 1..=2);
    duplex.events.push(Ok(BrainEvent::Finished));
    timeout(Duration::from_secs(2), duplex.finished.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    io.trace.lock().unwrap().clear();
    drop(held);
    assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
    assert!(matches!(
        input.next().await,
        Some(BrainInput::Observation { .. })
    ));
    assert!(
        matches!(input.next().await, Some(BrainInput::ToolResult { command_id, .. }) if command_id == "command-1")
    );
    duplex.events.push(Ok(withdraw("command-2")));
    assert!(matches!(
        input.next().await,
        Some(BrainInput::Observation { .. })
    ));
    // No status poll or extra brain event should be needed to retire the turn.
    assert!(matches!(
        timeout(Duration::from_secs(2), session.recv())
            .await
            .unwrap(),
        Ok(SessionEvent::State(SessionState::Listening))
    ));
    assert!(!io.trace.lock().unwrap().contains(&"flush"));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
}

struct WakingBrain {
    events: Events<Result<BrainEvent, ModelError>>,
    input: std::sync::Mutex<Option<Input<BrainInput>>>,
    phase: Arc<std::sync::atomic::AtomicU8>,
    ordinary_polls: Arc<std::sync::atomic::AtomicUsize>,
    cancel: Arc<std::sync::Mutex<Option<BrainEvent>>>,
}

impl deskdive::models::Brain for WakingBrain {
    fn open(&self, _: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        *self.input.lock().unwrap() = Some(input);
        let mut rx = self.events.stream();
        let phase = self.phase.clone();
        let ordinary_polls = self.ordinary_polls.clone();
        let cancel = self.cancel.clone();
        futures::stream::poll_fn(move |cx| {
            use futures::StreamExt as _;
            use std::task::Poll;
            if let Poll::Ready(item) = rx.poll_next_unpin(cx) {
                ordinary_polls.store(0, Ordering::SeqCst);
                return Poll::Ready(item);
            }
            if phase
                .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if phase
                .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Poll::Ready(Some(Ok(cancel.lock().unwrap().take().expect("withdrawal"))));
            }
            if phase
                .compare_exchange(3, 4, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Poll::Ready(Some(Ok(BrainEvent::Finished)));
            }
            ordinary_polls.fetch_add(1, Ordering::SeqCst);
            Poll::Pending
        })
        .boxed()
    }
}

#[tokio::test]
async fn ready_cancellation_beats_draining_a_queued_tool_when_active_job_completes() {
    let io = duplex_harness();
    let phase = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let ordinary_polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let brain = Arc::new(WakingBrain {
        events: Events::default(),
        input: Default::default(),
        phase: phase.clone(),
        ordinary_polls: ordinary_polls.clone(),
        cancel: Default::default(),
    });
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: brain.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    control.command("explain the frame".into()).await.unwrap();
    let mut input = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(rx) = brain.input.lock().unwrap().take() {
                break rx;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let status = control.status().await.unwrap();
    let held = io.actuator.lock().await;
    let mut first = envelope(&status);
    first.command_id = "tool-a".into();
    let mut second = first.clone();
    second.seq += 1;
    second.command_id = "tool-b".into();
    second.observation_id = None;

    brain.events.push(Ok(BrainEvent::Update {
        envelope: first,
        update: Update::Ready(Action::Text("keep".into())),
    }));
    brain.events.push(Ok(BrainEvent::Update {
        envelope: second.clone(),
        update: Update::Ready(Action::Text("never".into())),
    }));
    timeout(Duration::from_secs(2), async {
        while ordinary_polls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // Trigger wake+Pending on first poll after `tool-a` completes, then withdraw tool-b on the next poll.
    *brain.cancel.lock().unwrap() = Some(withdraw(second.command_id));
    phase.store(1, Ordering::SeqCst);
    drop(held);
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::ToolResult { command_id, .. }) if command_id == "tool-a"
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(input.next().await.is_none());
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Listening).await;

    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "keep"
    ));
}

struct CoopBrain {
    tx: tokio::sync::mpsc::Sender<Result<BrainEvent, ModelError>>,
    rx: std::sync::Mutex<Option<tokio::sync::mpsc::Receiver<Result<BrainEvent, ModelError>>>>,
    input: std::sync::Mutex<Option<Input<BrainInput>>>,
    phase: Arc<std::sync::atomic::AtomicU8>,
    cancel: Arc<std::sync::Mutex<Option<BrainEvent>>>,
    budget_exhausted: Arc<std::sync::atomic::AtomicBool>,
}

impl deskdive::models::Brain for CoopBrain {
    fn open(&self, _: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        use futures::{FutureExt as _, stream};
        use std::task::Poll;

        *self.input.lock().unwrap() = Some(input);
        let rx = self.rx.lock().unwrap().take().unwrap();
        let tx = self.tx.clone();
        let phase = self.phase.clone();
        let cancel = self.cancel.clone();
        let budget_exhausted = self.budget_exhausted.clone();
        let (btx, mut brx) = tokio::sync::mpsc::channel(256);
        for _ in 0..256 {
            btx.try_send(()).unwrap();
        }
        let driver = async move {
            std::future::poll_fn(|cx| {
                if phase
                    .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    tx.try_send(Ok(cancel.lock().unwrap().take().expect("withdrawal")))
                        .unwrap();
                    tx.try_send(Ok(BrainEvent::Finished)).unwrap();
                    while tokio::task::coop::has_budget_remaining() {
                        match brx.poll_recv(cx) {
                            Poll::Ready(Some(())) => {}
                            Poll::Ready(None) | Poll::Pending => break,
                        }
                    }
                    budget_exhausted
                        .store(!tokio::task::coop::has_budget_remaining(), Ordering::SeqCst);
                }
                Poll::<()>::Pending
            })
            .await
        }
        .fuse()
        .boxed();

        stream::unfold(Some((rx, driver)), |state| async move {
            let (mut rx, mut driver) = state?;
            let item = tokio::select! {
                biased;
                item = rx.recv() => item,
                () = &mut driver => rx.recv().await,
            };
            item.map(|value| (value, Some((rx, driver))))
        })
        .boxed()
    }
}

#[tokio::test]
async fn exhausted_coop_budget_cancellation_still_beats_draining_a_queued_tool() {
    let io = duplex_harness();
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let phase = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let budget_exhausted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let brain = Arc::new(CoopBrain {
        tx: tx.clone(),
        rx: std::sync::Mutex::new(Some(rx)),
        input: Default::default(),
        phase: phase.clone(),
        cancel: Default::default(),
        budget_exhausted: budget_exhausted.clone(),
    });
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: brain.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    control.command("explain the frame".into()).await.unwrap();
    let mut input = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(rx) = brain.input.lock().unwrap().take() {
                break rx;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let status = control.status().await.unwrap();
    let held = io.actuator.lock().await;
    let mut first = envelope(&status);
    first.command_id = "tool-a".into();
    let mut second = first.clone();
    second.seq += 1;
    second.command_id = "tool-b".into();
    second.observation_id = None;

    tx.send(Ok(BrainEvent::Update {
        envelope: first,
        update: Update::Ready(Action::Text("keep".into())),
    }))
    .await
    .unwrap();
    tx.send(Ok(BrainEvent::Update {
        envelope: second.clone(),
        update: Update::Ready(Action::Text("never".into())),
    }))
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;

    *brain.cancel.lock().unwrap() = Some(withdraw(second.command_id));
    phase.store(1, Ordering::SeqCst);
    drop(held);
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::ToolResult { command_id, .. }) if command_id == "tool-a"
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(input.next().await.is_none());
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Listening).await;

    assert!(budget_exhausted.load(Ordering::SeqCst));
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "keep"
    ));
}

#[tokio::test]
async fn excess_unconsumed_tool_feedback_emits_error_and_pauses() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start_responsive(io.clone()).await;
    let _input = duplex.input.lock().unwrap().take().unwrap();
    let mut session = control.events().await.unwrap();
    let base = control.status().await.unwrap();
    timeout(Duration::from_secs(4), async {
        for seq in 1..=96 {
            if control.status().await.unwrap().state == SessionState::Paused {
                break;
            }
            let mut header = envelope(&base);
            header.observation_id = None;
            header.seq = seq;
            header.command_id = format!("cmd-{seq}");
            duplex.events.push(Ok(BrainEvent::Update {
                envelope: header,
                update: Update::Ready(Action::Text(format!("t-{seq}"))),
            }));
            while io.applied.lock().unwrap().len() < seq as usize
                && control.status().await.unwrap().state != SessionState::Paused
            {
                tokio::task::yield_now().await;
            }
        }
        loop {
            match session.recv().await.unwrap() {
                SessionEvent::Error(reason) => {
                    assert_eq!(reason, "Too many pending responses");
                    break;
                }
                _ => continue,
            }
        }
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Paused).await;
}

#[tokio::test]
async fn instant_tab_switch_invalidates_stale_pre_tab_observation() {
    let io = duplex_harness();
    let control = start_control(
        config(),
        Arc::new(SwitchingDesktop(io.clone())),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    control.command("next tab".into()).await.unwrap();
    assert_eq!(control.status().await.unwrap().observation_id, None);
    let mut next = envelope(&control.status().await.unwrap());
    next.observation_id = Some(1);
    assert!(matches!(
        control
            .submit(next, Update::Ready(Action::Text("x".into())))
            .await
            .unwrap(),
        ResultMsg::Nack { reason, .. } if reason == "Stale observation"
    ));
}

#[tokio::test(start_paused = true)]
async fn ambient_noise_adapts_speech_onset_floor_and_real_speech_opens_brain() {
    let ambient: Vec<i16> = (0..320)
        .map(|i| {
            let t = std::f64::consts::TAU * i as f64 / 320.0;
            (207.0 * (3.0 * t).cos() + 143.0 * (7.0 * t).cos() + 91.0 * (31.0 * t).cos()).round()
                as i16
        })
        .collect();
    let cold_ambient: Vec<i16> = ambient
        .iter()
        .map(|&s| (f32::from(s) * 2.65).round() as i16)
        .collect();
    let speech: Vec<i16> = (0..4_800)
        .map(|i| (4_417.0 * (std::f64::consts::TAU * i as f64 / 80.0).cos()).round() as i16)
        .collect();

    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    for _ in 0..200 {
        mic.unbounded_send(ambient.clone()).unwrap();
    }
    for _ in 0..100 {
        mic.unbounded_send(cold_ambient.clone()).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    assert!(io.brains.lock().unwrap().is_empty());

    mic.unbounded_send(speech).unwrap();
    until_inputs(&io, 2).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert_eq!(io.brains.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn interrupted_or_failed_brain_during_review_flushes_playback_while_preserving_review() {
    for fail in [false, true] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut played = duplex.played.stream();
        duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
        assert_eq!(next_played(&mut played).await, vec![1]);
        duplex.events.push(Ok(BrainEvent::Audio(vec![2])));

        let status = control.status().await.unwrap();
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&status),
            update: delete(),
        }));
        let review = until_state(&control, SessionState::Reviewing).await;

        io.trace.lock().unwrap().clear();
        if fail {
            duplex.events.push(Err(ModelError::Protocol("boom".into())));
        } else {
            duplex.events.push(Ok(BrainEvent::Interrupted));
        }
        until_logged(&io, "flush").await;
        duplex.release_audio.add_permits(4);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            control.status().await.unwrap().state,
            SessionState::Reviewing
        );
        assert!(played.try_recv().is_err());

        io.confirm(review.review_id.unwrap());
        until_state(&control, SessionState::Paused).await;
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn dialogue_stays_alive_for_barge_in_while_audio_is_playing_after_finished() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut played = duplex.played.stream();
    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    assert_eq!(next_played(&mut played).await, vec![1]);

    duplex.playing.store(true, Ordering::Relaxed);
    duplex.release_audio.add_permits(1);
    duplex.events.push(Ok(BrainEvent::Finished));
    timeout(Duration::from_secs(2), duplex.finished.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![2_048, 7]).unwrap();
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [2_048, 7]));
    })
    .await
    .unwrap();

    let mut events = control.events().await.unwrap();
    duplex.playing.store(false, Ordering::Relaxed);
    timeout(Duration::from_secs(2), async {
        while !matches!(
            events.recv().await,
            Ok(SessionEvent::State(SessionState::Listening))
        ) {}
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn excessive_queued_audio_fails_turn_and_flushes_playback() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut events = control.events().await.unwrap();
    let mut played = duplex.played.stream();
    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    assert_eq!(next_played(&mut played).await, vec![1]);

    for sample in 2..=514 {
        duplex.events.push(Ok(BrainEvent::Audio(vec![sample])));
    }
    timeout(Duration::from_secs(2), async {
        while !matches!(
            events.recv().await,
            Ok(SessionEvent::Error(reason)) if reason == "Too many queued audio chunks"
        ) {}
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Paused).await;
    assert!(io.trace.lock().unwrap().contains(&"flush"));
}

#[tokio::test]
async fn first_voiced_packets_after_playback_drain_are_not_lost_to_retiring_dialogue() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let _input = duplex.read_opening().await;
    let mut played = duplex.played.stream();
    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    assert_eq!(next_played(&mut played).await, vec![1]);

    duplex.playing.store(true, Ordering::Relaxed);
    duplex.release_audio.add_permits(1);
    duplex.events.push(Ok(BrainEvent::Finished));
    timeout(Duration::from_secs(2), duplex.finished.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    duplex.playing.store(false, Ordering::Relaxed);
    let mic = io.microphones.lock().unwrap()[0].clone();
    for _ in 0..15 {
        mic.unbounded_send(vec![2_048; 320]).unwrap();
    }
    timeout(Duration::from_secs(2), async {
        while duplex.opens.load(Ordering::Relaxed) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let mut input2 = duplex.input.lock().unwrap().take().unwrap();
    let opening = timeout(Duration::from_secs(2), async {
        let mut samples = 0;
        while let Some(item) = input2.next().await {
            if let BrainInput::Audio(pcm) = item {
                samples += pcm.len();
                if samples >= 15 * 320 {
                    return samples;
                }
            }
        }
        panic!("second turn closed without opening audio");
    })
    .await
    .unwrap();
    assert_eq!(opening, 15 * 320);
}

#[tokio::test]
async fn instant_tab_switch_rechecks_live_focus_before_sending_key() {
    struct FocusShiftDesktop {
        io: Arc<Harness>,
        observes: std::sync::atomic::AtomicUsize,
    }

    impl DesktopBackend for FocusShiftDesktop {
        fn observe(
            &self,
            request: CaptureRequest,
        ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            Box::pin(async move {
                let n = self.observes.fetch_add(1, Ordering::Relaxed);
                let mut frame = self.io.observe(request).await?;
                let window = frame.active_window.as_mut().unwrap();
                if n == 0 {
                    window.app = Some("Chrome".into());
                } else {
                    window.app = Some("Code".into());
                    window.title = "main.rs — Visual Studio Code".into();
                }
                Ok(frame)
            })
        }

        fn apply(
            &self,
            id: u64,
            primitive: Primitive,
            token: tokio_util::sync::CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            self.io.apply(id, primitive, token)
        }

        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            DesktopBackend::events(self.io.as_ref())
        }

        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            self.io.release_all_inputs()
        }

        fn capabilities(&self) -> Capabilities {
            self.io.capabilities()
        }
    }

    let io = duplex_harness();
    let desktop = Arc::new(FocusShiftDesktop {
        io: io.clone(),
        observes: Default::default(),
    });
    let control = start_control(
        config(),
        desktop.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    let err = control.command("next tab".into()).await.unwrap_err();
    assert!(
        matches!(err, ControlError::InvalidRequest(reason) if reason == "Focused window is no longer a browser")
    );
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(desktop.observes.load(Ordering::Relaxed) >= 2);

    desktop.observes.store(0, Ordering::Relaxed);
    let err = control.command("select all".into()).await.unwrap_err();
    assert!(
        matches!(err, ControlError::InvalidRequest(reason) if reason == "Focused window is no longer a browser")
    );
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.brains.lock().unwrap().is_empty());
}

#[tokio::test]
async fn voice_tab_switch_from_listening_retires_generation() {
    struct NextTabSpeech;

    impl deskdive::models::Speech for NextTabSpeech {
        fn open(&self, _ctx: Ctx, input: Input<Pcm>) -> Output<deskdive::models::SpeechEvent> {
            input
                .map(|_| Ok(deskdive::models::SpeechEvent::Final("next tab".into())))
                .boxed()
        }
    }

    let io = duplex_harness();
    let control = start_control(
        config(),
        Arc::new(SwitchingDesktop(io.clone())),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: Arc::new(NextTabSpeech),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    let before = control.status().await.unwrap();
    let mut stale = envelope(&before);
    stale.observation_id = None;

    io.microphones.lock().unwrap()[0]
        .unbounded_send(vec![9])
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while io.applied.lock().unwrap().is_empty()
            || control.status().await.unwrap().state != SessionState::Listening
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let after = control.status().await.unwrap();
    assert!(after.generation_id > before.generation_id);
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Key { chord })] if chord == &["Ctrl", "Tab"]
    ));
    assert!(matches!(
        control
            .submit(stale, Update::Ready(Action::Text("x".into())))
            .await
            .unwrap(),
        ResultMsg::Nack { reason, .. } if reason == "Stale session or generation"
    ));
}

#[tokio::test]
async fn review_deferred_audio_stays_fifo_when_new_audio_arrives_during_confirmed_job() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut played = duplex.played.stream();
    let status = control.status().await.unwrap();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: envelope(&status),
        update: delete(),
    }));
    let review = until_state(&control, SessionState::Reviewing).await;

    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(played.try_recv().is_err());

    let held = io.actuator.lock().await;
    io.confirm(review.review_id.unwrap());
    until_state(&control, SessionState::Running).await;

    duplex.events.push(Ok(BrainEvent::Audio(vec![2])));
    assert_eq!(next_played(&mut played).await, vec![1]);
    duplex.release_audio.add_permits(1);
    assert_eq!(next_played(&mut played).await, vec![2]);

    drop(held);
    duplex.release_audio.add_permits(1);
    duplex.events.push(Ok(BrainEvent::Finished));
    duplex.read_single_result().await;
    until_state(&control, SessionState::Listening).await;
}

#[tokio::test]
async fn browser_shortcuts_use_platform_chords_locally_only_when_driveable() {
    let io = duplex_harness();
    let control = start_control(
        config(),
        Arc::new(SwitchingDesktop(io.clone())),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let mac = cfg!(target_os = "macos");
    let modifier = if mac { "Cmd" } else { "Ctrl" };
    let cases: &[(&[&str], [&str; 2])] = &[
        (&["select all", "全选"], [modifier, "a"]),
        (
            &["reload", "refresh", "刷新", "刷新页面", "重新加载"],
            [modifier, "r"],
        ),
        (
            &["back", "go back", "后退", "返回上一页"],
            if mac { ["Cmd", "["] } else { ["Alt", "Left"] },
        ),
        (
            &["forward", "go forward", "前进"],
            if mac { ["Cmd", "]"] } else { ["Alt", "Right"] },
        ),
        (&["find", "查找", "页内查找"], [modifier, "f"]),
    ];
    for &(phrases, expected) in cases {
        for &phrase in phrases {
            control.command(phrase.into()).await.unwrap();
            let applied = std::mem::take(&mut *io.applied.lock().unwrap());
            assert!(
                matches!(applied.as_slice(),[(_, Primitive::Key {chord})] if chord==&expected),
                "{phrase}: {applied:?}"
            );
        }
    }
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(io.checks.lock().unwrap().is_empty());

    // Without injection capability the owner keeps the ordinary prompt path.
    io.capture_only.store(true, Ordering::Relaxed);
    control.command("reload".into()).await.unwrap();
    until_inputs(&io, 2).await;
    assert!(matches!(&io.brain_inputs.lock().unwrap()[0],BrainInput::Text(text) if text=="reload"));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn windows_browser_classes_require_a_browser_title_for_local_shortcuts() {
    for (id, browser) in [(3, false), (4, true), (5, true), (6, true), (7, false)] {
        let io = duplex_harness();
        io.window.store(id, Ordering::Relaxed);
        let control = start_control(
            config(),
            Arc::new(SwitchingDesktop(io.clone())),
            io.clone(),
            Some(io.clone()),
            ModelBundle {
                decider: Arc::new(NoopDecider),
                brain: io.clone(),
                speech: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap();
        control.command("next tab".into()).await.unwrap();
        if browser {
            assert!(
                matches!(io.applied.lock().unwrap().as_slice(), [(_, Primitive::Key { chord })] if chord == &["Ctrl","Tab"])
            );
            assert!(io.brains.lock().unwrap().is_empty());
        } else {
            until_inputs(&io, 2).await;
            assert!(io.applied.lock().unwrap().is_empty());
            assert!(
                matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Text(text) if text == "next tab")
            );
        }
    }
}

async fn click_confirm(
    io: &support::Harness,
    control: &ControlHandle,
    id: u64,
) -> Result<ResultMsg, Arc<deskdive::control::ControlError>> {
    let mut outcomes = control.review_outcomes();
    io.confirm(id);
    let (attempt, result) = tokio::time::timeout(Duration::from_secs(3), outcomes.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(attempt, id);
    result
}

#[tokio::test]
async fn dry_run_locates_and_returns_the_numbered_hud_preview_without_actuating() {
    use deskdive::overlay::HudPresentation;
    let io = Arc::new(Harness::default());
    io.capture_only.store(true, Ordering::Relaxed);
    let control = io
        .start_with_config(ControlConfig {
            execution_mode: ExecutionMode::DryRun,
            ..config()
        })
        .await;
    let result = submit(&control, query_click("Send")).await.unwrap();
    let ResultMsg::Planned {
        observation_id: 1,
        preview: Some(preview),
    } = result
    else {
        panic!("{result:?}")
    };
    assert_eq!(preview.step_index.unwrap().get(), 1);
    assert_eq!(
        io.preview_surface.presentation(),
        HudPresentation::DryRun(vec![preview])
    );
    assert!(matches!(
        io.goals.lock().unwrap().as_slice(),
        [MotorGoal::Locate { .. }]
    ));
    let drag = Update::Ready(Action::Drag {
        from: Target::Query("handle".into()),
        to: Target::Query("folder".into()),
    });
    assert!(matches!(
        submit(&control, drag).await,
        Ok(ResultMsg::Planned {
            preview: Some(_),
            ..
        })
    ));
    assert_eq!(io.goals.lock().unwrap().len(), 3);
    for update in [
        semantic("launch_app", "never-launch"),
        semantic("clipboard_paste", "hello"),
        delete(),
    ] {
        assert!(matches!(
            submit(&control, update).await,
            Ok(ResultMsg::Planned { preview: None, .. })
        ));
        assert_eq!(
            io.preview_surface.presentation(),
            HudPresentation::DryRun(vec![])
        );
    }
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(control.status().await.unwrap().review_id.is_none());
}

#[tokio::test]
async fn changed_pixels_or_invalid_locations_cannot_authorize_a_query() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let id = review(&control, query_click("Delete")).await;
    io.pixel.store(200, Ordering::Relaxed);
    assert_eq!(
        click_confirm(&io, &control, id).await.unwrap(),
        ResultMsg::Failed(ERR_DRIFT_CANCELLED.into())
    );
    assert_eq!(io.goals.lock().unwrap().len(), 1);
    control.resume().await.unwrap();
    *io.motor_events.lock().unwrap() = Some(vec![
        MotorEvent::Target {
            observation_id: 3,
            point: NormPoint { x: 1.1, y: 0.5 },
            bounds: None,
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    assert!(matches!(
        submit(&control, query_click("Send")).await,
        Err(ControlError::Model(ModelError::Protocol(_)))
    ));
    assert!(control.status().await.unwrap().review_id.is_none());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn review_listens_for_early_stop_but_spoken_confirmation_has_no_authority() {
    use deskdive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let control = recorder.start().await;
    review(&control, delete()).await;
    recorder.recognition.push(Ok(Partial("confirm".into())));
    recorder.recognition.push(Ok(Final("confirm".into())));
    recorder.recognition.push(Ok(Partial("stop".into())));
    until_state(&control, SessionState::Terminated).await;
    assert!(recorder.io.applied.lock().unwrap().is_empty());
    assert!(recorder.io.brains.lock().unwrap().is_empty());
}

#[tokio::test]
async fn wake_filters_pcm_and_background_before_provisional_and_committed_commands() {
    use deskdive::models::SpeechEvent::*;
    let recorder = Recorder::listening(true);
    let io = &recorder.io;
    let control = start_control(
        ControlConfig {
            wake_enabled: true,
            wake_words: vec!["Dive".into()],
            ..config()
        },
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    recorder.recognition.push(Ok(Audio(voiced_onset())));
    recorder
        .recognition
        .push(Ok(Final("Diver in the room".into())));
    recorder.recognition.push(Ok(Partial("Dive, draft".into())));
    timeout(Duration::from_secs(1), async {
        while recorder.partials().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(io.brains.lock().unwrap().is_empty());
    recorder.recognition.push(Ok(Final("Dive, draft".into())));
    until_inputs(io, 2).await;
    assert_eq!(recorder.partials(), ["draft", ""]);
    assert!(matches!(&io.brain_inputs.lock().unwrap()[0],BrainInput::Text(t) if t=="draft"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    recorder.recognition.push(Ok(Partial("Dive, stop".into())));
    until_state(&control, SessionState::Terminated).await;
}

#[tokio::test]
async fn dictated_text_is_sliced_only_from_committed_asr() {
    use deskdive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let control = recorder.start().await;
    recorder
        .recognition
        .push(Ok(Partial("type delete this".into())));
    recorder
        .recognition
        .push(Ok(Final("Type: MiXeD  字！  ".into())));
    timeout(Duration::from_secs(2), async {
        while recorder.io.applied.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(recorder.io.applied.lock().unwrap().as_slice(),[(_,Primitive::Text(t))] if t=="MiXeD  字！  ")
    );
    assert!(recorder.io.brains.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

#[test]
fn heard_prefix_requires_matching_playback_evidence() {
    use deskdive::{
        audio::{MockAudio, PlaybackPosition, heard_prefix},
        models::{OutputId, PlaybackKey, PlaybackPrecision::*, brain::history::EpochId},
    };
    let audio = MockAudio::new();
    let key = PlaybackKey {
        epoch: EpochId(1),
        output_id: OutputId(2),
    };
    let prefix = || heard_prefix(key, 4800, audio.playback_position());
    assert_eq!(prefix().precision, Unknown);
    for precision in [Confirmed, Estimated] {
        audio.set_playback_position(Some(PlaybackPosition {
            key,
            samples: 1200,
            precision,
        }));
        assert_eq!(prefix().samples, 1200);
        assert_eq!(prefix().precision, precision);
    }
    audio.set_playback_position(Some(PlaybackPosition {
        key: PlaybackKey {
            epoch: EpochId(2),
            ..key
        },
        samples: 1200,
        precision: Confirmed,
    }));
    assert_eq!(prefix().precision, Unknown);
    assert_eq!(prefix().samples, 0);
}

#[tokio::test]
async fn barge_in_samples_the_active_output_before_flushing() {
    use deskdive::{
        audio::{MockAudio, PlaybackPosition},
        models::PlaybackPrecision::*,
    };
    let io = duplex_harness();
    let audio = Arc::new(MockAudio::new());
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(audio.clone()),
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
    audio.push_capture(voiced_onset()).unwrap();
    until_inputs(&io, 2).await;
    let brain = io.brains.lock().unwrap()[0].1.clone();
    for precision in [Confirmed, Estimated, Unknown] {
        brain
            .unbounded_send(BrainEvent::Audio(vec![7; 4800]))
            .unwrap();
        let key = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(key) = audio.playback_key() {
                    break key;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        audio.set_playback_position((precision != Unknown).then_some(PlaybackPosition {
            key,
            samples: 1200,
            precision,
        }));
        brain.unbounded_send(BrainEvent::Interrupted).unwrap();
        timeout(Duration::from_secs(2), async {
            while audio.is_playing() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            audio.heard_prefix(),
            Some(PlaybackPosition {
                key,
                samples: if precision == Unknown { 0 } else { 1200 },
                precision
            })
        );
    }
    control.stop().await.unwrap();
}

#[tokio::test]
async fn resumed_speech_cancels_a_pending_decision_and_ignore_never_opens_brain() {
    use deskdive::models::{SpeechEvent::*, decider::*};
    type Request = (Ctx, String, Vec<String>);
    struct Decisions(tokio::sync::mpsc::UnboundedSender<Request>);
    impl Decider for Decisions {
        fn addressability(&self, _: Ctx, _: String) -> Decision<AddressabilityVerdict> {
            panic!("missing context")
        }
        fn addressability_with_context(
            &self,
            ctx: Ctx,
            text: String,
            recent: Vec<String>,
        ) -> Decision<AddressabilityVerdict> {
            let stalled = text == "stale";
            let ignore = text == "background";
            self.0.send((ctx, text, recent)).unwrap();
            Box::pin(async move {
                if stalled {
                    std::future::pending().await
                } else if ignore {
                    Ok(AddressabilityVerdict::Ignore)
                } else {
                    Ok(AddressabilityVerdict::Command)
                }
            })
        }
        fn verify_frames(&self, ctx: Ctx, input: VerifyFramesInput) -> Decision<Verdict> {
            NoopDecider.verify_frames(ctx, input)
        }
        fn risk_escalation(&self, ctx: Ctx, input: RiskInput) -> Decision<RiskEscalation> {
            NoopDecider.risk_escalation(ctx, input)
        }
        fn rerank_candidates(&self, ctx: Ctx, input: RerankInput) -> Decision<RerankVerdict> {
            NoopDecider.rerank_candidates(ctx, input)
        }
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = start_control(
        config(),
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(Decisions(tx)),
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    recorder.recognition.push(Ok(Partial("stale".into())));
    let (stale, _, _) = rx.recv().await.unwrap();
    recorder.recognition.push(Ok(Partial(String::new())));
    timeout(Duration::from_secs(1), stale.cancellation_token.cancelled())
        .await
        .unwrap();
    recorder.recognition.push(Ok(Partial("first".into())));
    recorder.recognition.push(Ok(Final("first".into())));
    until_inputs(io, 2).await;
    assert_eq!(rx.recv().await.unwrap().1, "first");
    io.brains.lock().unwrap()[0]
        .1
        .unbounded_send(BrainEvent::Finished)
        .unwrap();
    until_state(&control, SessionState::Listening).await;
    recorder.recognition.push(Ok(Final("background".into())));
    let (_, text, recent) = rx.recv().await.unwrap();
    assert_eq!(text, "background");
    assert_eq!(recent, ["user: first"]);
    recorder.recognition.push(Ok(Partial("next".into())));
    assert_eq!(rx.recv().await.unwrap().1, "next");
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    control.stop().await.unwrap();
}

#[tokio::test]
async fn replaced_utterance_cannot_commit_after_a_local_command() {
    use deskdive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let control = recorder.start().await;
    recorder.recognition.push(Ok(SpeechStarted));
    recorder.recognition.push(Ok(Partial("type stale".into())));
    timeout(Duration::from_secs(2), async {
        while recorder.partials().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    control.command("new turn".into()).await.unwrap();
    until_inputs(&recorder.io, 2).await;
    recorder.recognition.push(Ok(Final("type stale".into())));
    recorder.recognition.push(Ok(SpeechEnded));
    recorder.recognition.push(Err(ModelError::Cancelled));
    let token = recorder.microphone.lock().unwrap().clone().unwrap();
    timeout(Duration::from_secs(2), token.cancelled())
        .await
        .unwrap();
    assert!(recorder.io.applied.lock().unwrap().is_empty());
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    control.stop().await.unwrap();
}

#[tokio::test]
async fn wake_words_with_local_decider_do_not_drop_stripped_command() {
    use deskdive::models::{LocalDecider, SpeechEvent::*};
    let recorder = Recorder::listening(true);
    let io = &recorder.io;
    let control = start_control(
        ControlConfig {
            wake_enabled: true,
            wake_words: vec!["Dive".into()],
            ..config()
        },
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(LocalDecider {
                wake_words: vec!["Dive".into()],
            }),
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    recorder
        .recognition
        .push(Ok(Partial("Dive, click Save".into())));
    recorder
        .recognition
        .push(Ok(Final("Dive, click Save".into())));
    until_inputs(io, 2).await;
    assert!(matches!(
        &io.brain_inputs.lock().unwrap()[0],
        BrainInput::Text(text) if text == "click Save"
    ));
    recorder.recognition.push(Ok(Final("取消".into())));
    until_state(&control, SessionState::Paused).await;
}

#[tokio::test]
async fn hud_editing_remember_returns_to_active_state() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    io.hud.push(OverlayEvent::SubmitCommand("remember ".into()));
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state == SessionState::Editing {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    control.stop().await.unwrap();
}

#[tokio::test]
async fn noop_overlay_refuses_confirmation_gated_actions_outside_mcp() {
    use deskdive::{overlay::NoopOverlay, ui_copy::ERR_REVIEW_UNAVAILABLE};

    let io = Arc::new(Harness::default());
    let control = io
        .start_with_overlay(
            ControlConfig {
                action_block_enabled: true,
                ..config()
            },
            Arc::new(NoopOverlay::new()),
        )
        .await;

    // Direct non-MCP submission fails fast before entering Reviewing.
    let direct = submit(&control, delete()).await.unwrap();
    assert_eq!(direct, ResultMsg::Failed(ERR_REVIEW_UNAVAILABLE.into()));
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Ready);
    assert!(status.review_id.is_none());

    // Action block containing a destructive step aborts cleanly with the same error.
    let block = ActionBlock::new(vec![ActionBlockStep::PressKey {
        chord: vec!["Delete".into()],
    }])
    .unwrap();
    let block_result = submit(&control, Update::Block(block)).await.unwrap();
    assert!(matches!(
        block_result,
        ResultMsg::Block(BlockOutcome::Aborted {
            completed_steps: 0,
            planned_steps: 1,
            state: SessionState::Ready,
            ref reason,
        }) if reason == ERR_REVIEW_UNAVAILABLE
    ));
    assert!(control.status().await.unwrap().review_id.is_none());

    // Non-MCP Brain turn tool call also receives Failed instead of entering Reviewing.
    control.command("remove it".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let offset = io.brain_inputs.lock().unwrap().len();
    let id = queue_brain_update(&io, &control, delete()).await;
    until_inputs(&io, offset + 1).await;
    assert!(matches!(
        &io.brain_inputs.lock().unwrap()[offset],
        BrainInput::ToolResult {
            command_id,
            result: ResultMsg::Failed(reason),
        } if command_id == &id && reason == ERR_REVIEW_UNAVAILABLE
    ));
    let status = control.status().await.unwrap();
    assert_ne!(status.state, SessionState::Reviewing);
    assert!(status.review_id.is_none());
    assert!(io.applied.lock().unwrap().is_empty());

    // Subsequent safe action still executes normally.
    let safe = submit(&control, Update::Ready(Action::Text("safe".into())))
        .await
        .unwrap();
    assert!(matches!(safe, ResultMsg::Executed { .. }));
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "safe"
    ));
    control.stop().await.unwrap();
}

#[tokio::test]
async fn noop_overlay_step_confirm_refuses_safe_action_without_entering_reviewing() {
    use deskdive::{overlay::NoopOverlay, ui_copy::ERR_REVIEW_UNAVAILABLE};

    let io = Arc::new(Harness::default());
    let control = io
        .start_with_overlay(
            ControlConfig {
                execution_mode: ExecutionMode::StepConfirm,
                ..config()
            },
            Arc::new(NoopOverlay::new()),
        )
        .await;
    let mut events = control.events().await.unwrap();

    let result = submit(&control, Update::Ready(Action::Text("safe".into())))
        .await
        .unwrap();
    assert_eq!(result, ResultMsg::Failed(ERR_REVIEW_UNAVAILABLE.into()));
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Ready);
    assert!(status.review_id.is_none());
    assert!(io.applied.lock().unwrap().is_empty());
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(
            event,
            SessionEvent::State(SessionState::Reviewing)
        ));
    }
    control.stop().await.unwrap();
}

#[tokio::test]
async fn noop_overlay_mixed_action_block_aborts_on_destructive_step_without_reviewing() {
    use deskdive::{overlay::NoopOverlay, ui_copy::ERR_REVIEW_UNAVAILABLE};

    let io = Arc::new(Harness::default());
    let control = io
        .start_with_overlay(
            ControlConfig {
                action_block_enabled: true,
                ..config()
            },
            Arc::new(NoopOverlay::new()),
        )
        .await;
    let mut events = control.events().await.unwrap();

    let block = ActionBlock::new(vec![
        ActionBlockStep::TypeText {
            text: "first".into(),
        },
        ActionBlockStep::PressKey {
            chord: vec!["Delete".into()],
        },
        ActionBlockStep::TypeText {
            text: "tail".into(),
        },
    ])
    .unwrap();
    let result = submit(&control, Update::Block(block)).await.unwrap();
    assert!(matches!(
        result,
        ResultMsg::Block(BlockOutcome::Aborted {
            completed_steps: 1,
            planned_steps: 2,
            state,
            ref reason,
        }) if state != SessionState::Reviewing && reason == ERR_REVIEW_UNAVAILABLE
    ));
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "first"
    ));
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Ready);
    assert!(status.review_id.is_none());
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(
            event,
            SessionEvent::State(SessionState::Reviewing)
        ));
    }
    control.stop().await.unwrap();
}

#[tokio::test]
async fn noop_overlay_refusal_does_not_leave_stale_review_observation() {
    use deskdive::{desktop::FakeDesktop, overlay::NoopOverlay, ui_copy::ERR_REVIEW_UNAVAILABLE};

    let io = Arc::new(Harness::default());
    let desktop = Arc::new(FakeDesktop::new());
    let control = start_control(
        config(),
        desktop.clone(),
        Arc::new(NoopOverlay::new()),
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

    control.command("edit".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let refused_obs = control.status().await.unwrap().observation_id;
    assert_eq!(refused_obs, Some(1));

    // FakeDesktop has no active window, so single Backspace captures frame 2 before refusal.
    let offset = io.brain_inputs.lock().unwrap().len();
    let backspace_id = queue_brain_update(
        &io,
        &control,
        Update::Ready(Action::Key {
            chord: vec!["Backspace".into()],
        }),
    )
    .await;
    until_inputs(&io, offset + 2).await;
    assert!(matches!(
        &io.brain_inputs.lock().unwrap()[offset],
        BrainInput::ToolResult {
            command_id,
            result: ResultMsg::Failed(reason),
        } if command_id == &backspace_id && reason == ERR_REVIEW_UNAVAILABLE
    ));
    let after_refusal = control.status().await.unwrap();
    assert_ne!(after_refusal.observation_id, refused_obs);
    assert!(desktop.recorded().is_empty());

    // Action::Wait bypasses admission, keeping review_observation untouched if it had leaked.
    let wait_envelope = envelope(&after_refusal);
    let brain = io.brains.lock().unwrap().last().unwrap().1.clone();
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: wait_envelope.clone(),
            update: Update::Ready(Action::Wait(Duration::from_secs(60))),
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().next_seq <= wait_envelope.seq {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let stale_cancel = Envelope {
        observation_id: refused_obs,
        ..wait_envelope
    };
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: stale_cancel.clone(),
            update: Update::Cancelled("cancel".into()),
        })
        .unwrap();
    assert!(matches!(
        control
            .submit(stale_cancel, Update::Cancelled("cancel".into()))
            .await
            .unwrap(),
        ResultMsg::Nack { ref reason, .. } if reason == "Stale observation"
    ));
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    control.stop().await.unwrap();
}

struct FocusDesktopWrapper {
    inner: Arc<FakeDesktop>,
    focused_ids: Mutex<Vec<String>>,
    /// When set, `focus_window_by_id` switches active_window to this value instead of the requested candidate.
    post_focus_override: Mutex<Option<WindowInfo>>,
    /// When set, `list_windows` returns this operational error instead of delegating.
    list_error: Mutex<Option<String>>,
    /// When set, `list_windows` shifts `active_window` to this value once during enumeration.
    on_list_windows_active: Mutex<Option<WindowInfo>>,
}

impl FocusDesktopWrapper {
    fn new(inner: Arc<FakeDesktop>) -> Self {
        Self {
            inner,
            focused_ids: Mutex::new(Vec::new()),
            post_focus_override: Mutex::new(None),
            list_error: Mutex::new(None),
            on_list_windows_active: Mutex::new(None),
        }
    }
}

impl DesktopBackend for FocusDesktopWrapper {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.inner.observe(request)
    }

    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.inner.apply(id, primitive, token)
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.inner.events()
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.inner.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn list_windows(&self) -> BoxFuture<'_, Result<Option<Vec<FocusCandidate>>, DesktopError>> {
        if let Some(message) = self.list_error.lock().unwrap().clone() {
            return Box::pin(async move { Err(DesktopError::Backend(message)) });
        }
        if let Some(next_active) = self.on_list_windows_active.lock().unwrap().take() {
            self.inner.set_active_window(Some(next_active));
        }
        self.inner.list_windows()
    }

    fn focus_window_by_id(&self, id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
        let id = id.to_owned();
        Box::pin(async move {
            self.focused_ids.lock().unwrap().push(id.clone());
            if let Some(overridden) = self.post_focus_override.lock().unwrap().clone() {
                self.inner.set_active_window(Some(overridden));
                return Ok(true);
            }
            self.inner.focus_window_by_id(&id).await
        })
    }
}

#[tokio::test]
async fn focus_window_reports_ambiguity_even_when_one_matching_window_is_active() {
    let io = Arc::new(Harness::default());
    let fake = Arc::new(FakeDesktop::new());
    fake.set_windows(Some(vec![
        FocusCandidate {
            id: "0x10".into(),
            title: "Doc A - Editor".into(),
            app: Some("editor.exe".into()),
            class: Some("Editor".into()),
        },
        FocusCandidate {
            id: "0x20".into(),
            title: "Doc B - Editor".into(),
            app: Some("editor.exe".into()),
            class: Some("Editor".into()),
        },
    ]));
    // Active window's app matches the request ("Editor") verbatim so the old
    // native::focused shortcut would have returned Confirmed before ranking.
    fake.set_active_window(Some(WindowInfo {
        id: "0x10".into(),
        title: "Doc A - Editor".into(),
        app: Some("Editor".into()),
        editable: None,
        bounds: None,
    }));
    let desktop = Arc::new(FocusDesktopWrapper::new(fake));
    let control = start_control(
        config(),
        desktop.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    let result = submit(&control, semantic("focus_window", "Editor"))
        .await
        .unwrap();
    match result {
        ResultMsg::Failed(reason) => {
            assert!(reason.contains("\"Doc A - Editor\" (id: 0x10)"), "{reason}");
            assert!(reason.contains("\"Doc B - Editor\" (id: 0x20)"), "{reason}");
        }
        other => panic!("expected ResultMsg::Failed for ambiguous active window, got {other:?}"),
    }
    assert!(desktop.focused_ids.lock().unwrap().is_empty());
}

#[tokio::test]
async fn focus_window_prefers_higher_tier_window_over_active_app_match_and_verifies_exact_id() {
    let io = Arc::new(Harness::default());
    let fake = Arc::new(FakeDesktop::new());
    fake.set_windows(Some(vec![
        FocusCandidate {
            id: "0x10".into(),
            title: "Draft".into(),
            app: Some("editor.exe".into()),
            class: Some("Editor".into()),
        },
        FocusCandidate {
            id: "0x20".into(),
            title: "Editor".into(),
            app: Some("notepad.exe".into()),
            class: Some("Notepad".into()),
        },
    ]));
    // Active window's app matches the request ("Editor") verbatim so the old
    // native::focused shortcut would have confirmed 0x10 instead of ranking 0x20.
    fake.set_active_window(Some(WindowInfo {
        id: "0x10".into(),
        title: "Draft".into(),
        app: Some("Editor".into()),
        editable: None,
        bounds: None,
    }));
    let desktop = Arc::new(FocusDesktopWrapper::new(fake));
    let control = start_control(
        config(),
        desktop.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    let result = submit(&control, semantic("focus_window", "Editor"))
        .await
        .unwrap();
    assert!(matches!(
        result,
        ResultMsg::Verified(Evidence {
            verdict: Verdict::Confirmed { .. },
            ..
        })
    ));
    assert_eq!(*desktop.focused_ids.lock().unwrap(), ["0x20"]);
}

#[tokio::test]
async fn focus_window_refreshes_stale_cached_observation_before_already_focused_shortcut() {
    let io = Arc::new(Harness::default());
    let fake = Arc::new(FakeDesktop::new());
    fake.set_windows(Some(vec![
        FocusCandidate {
            id: "0x10".into(),
            title: "Window A".into(),
            app: Some("app_a.exe".into()),
            class: Some("ClassA".into()),
        },
        FocusCandidate {
            id: "0x20".into(),
            title: "Window B".into(),
            app: Some("app_b.exe".into()),
            class: Some("ClassB".into()),
        },
    ]));
    let desktop_bounds = Rect {
        x: 0,
        y: 0,
        width: 1280,
        height: 720,
    };
    fake.set_active_window(Some(WindowInfo {
        id: "0x10".into(),
        title: "Window A".into(),
        app: Some("ClassA".into()),
        editable: None,
        bounds: Some(desktop_bounds),
    }));
    let desktop = Arc::new(FocusDesktopWrapper::new(fake.clone()));
    let control = start_control(
        config(),
        desktop.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    // Populate Work's cached observation with Window A active.
    control.observe(CaptureRequest::default()).await.unwrap();

    // Repeat an external B -> A refocus four times with unchanged pixels.
    // Each call must refresh the stale cached baseline, activate 0x10, and
    // compare the refreshed pre-activation observation (0x20) against post-
    // activation (0x10) so ProgressGuard never falsely pauses after 3 tries.
    for attempt in 0..4 {
        fake.set_active_window(Some(WindowInfo {
            id: "0x20".into(),
            title: "Window B".into(),
            app: Some("ClassB".into()),
            editable: None,
            bounds: Some(desktop_bounds),
        }));

        let result = submit(&control, semantic("focus_window", "Window A"))
            .await
            .unwrap_or_else(|err| panic!("attempt {attempt} failed unexpectedly: {err:?}"));
        assert!(
            matches!(
                result,
                ResultMsg::Verified(Evidence {
                    verdict: Verdict::Confirmed { .. },
                    ..
                })
            ),
            "attempt {attempt}: expected Confirmed, got {result:?}"
        );
        assert_eq!(
            control.status().await.unwrap().state,
            SessionState::Ready,
            "attempt {attempt}: repeated B -> A refocus must not trip no-progress pause"
        );
    }

    assert_eq!(
        *desktop.focused_ids.lock().unwrap(),
        ["0x10", "0x10", "0x10", "0x10"]
    );
    let observed_ids: Vec<String> = fake
        .observations()
        .into_iter()
        .filter_map(|obs| obs.active_window.map(|w| w.id))
        .collect();
    assert_eq!(
        observed_ids,
        [
            "0x10", "0x20", "0x10", "0x20", "0x10", "0x20", "0x10", "0x20", "0x10"
        ]
    );
}

#[tokio::test]
async fn focus_window_contradicts_when_post_activation_focus_lands_on_wrong_window_id() {
    for wrong_window in [
        WindowInfo {
            id: "0x10".into(),
            title: "Editor tips".into(),
            app: Some("Chrome_WidgetWin_1".into()),
            editable: None,
            bounds: None,
        },
        WindowInfo {
            id: "0x30".into(),
            title: "Editor".into(),
            app: Some("EditorWindow".into()),
            editable: None,
            bounds: None,
        },
    ] {
        let io = Arc::new(Harness::default());
        let fake = Arc::new(FakeDesktop::new());
        fake.set_windows(Some(vec![
            FocusCandidate {
                id: "0x10".into(),
                title: "Editor tips".into(),
                app: Some("chrome.exe".into()),
                class: Some("Chrome_WidgetWin_1".into()),
            },
            FocusCandidate {
                id: "0x20".into(),
                title: "Editor".into(),
                app: Some("editor.exe".into()),
                class: Some("EditorWindow".into()),
            },
        ]));
        fake.set_active_window(Some(WindowInfo {
            id: "0x10".into(),
            title: "Editor tips".into(),
            app: Some("Chrome_WidgetWin_1".into()),
            editable: None,
            bounds: None,
        }));
        let desktop = Arc::new(FocusDesktopWrapper::new(fake));
        *desktop.post_focus_override.lock().unwrap() = Some(wrong_window);
        let control = start_control(
            config(),
            desktop.clone(),
            io.clone(),
            Some(io.clone()),
            ModelBundle {
                decider: Arc::new(NoopDecider),
                brain: io.clone(),
                speech: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap();

        let result = submit(&control, semantic("focus_window", "Editor"))
            .await
            .unwrap();
        assert!(
            matches!(
                result,
                ResultMsg::Verified(Evidence {
                    verdict: Verdict::Contradicted { .. },
                    ..
                })
            ),
            "wrong window ID must contradict verification, got {result:?}"
        );
        assert_eq!(*desktop.focused_ids.lock().unwrap(), ["0x20"]);
    }
}

#[tokio::test]
async fn focus_window_propagates_enumeration_errors_without_falling_back() {
    let io = Arc::new(Harness::default());
    let fake = Arc::new(FakeDesktop::new());
    let desktop = Arc::new(FocusDesktopWrapper::new(fake));
    *desktop.list_error.lock().unwrap() =
        Some("X11 window list (_NET_CLIENT_LIST) is unavailable".into());
    let control = start_control(
        config(),
        desktop.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    let err = submit(&control, semantic("focus_window", "Editor"))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            ControlError::Desktop(DesktopError::Backend(ref msg))
                if msg.contains("_NET_CLIENT_LIST")
        ),
        "expected enumeration error to propagate without fallback, got {err:?}"
    );
    assert!(desktop.focused_ids.lock().unwrap().is_empty());
}

#[tokio::test]
async fn focus_window_recaptures_when_focus_shifts_during_window_enumeration() {
    let io = Arc::new(Harness::default());
    let fake = Arc::new(FakeDesktop::new());
    fake.set_windows(Some(vec![
        FocusCandidate {
            id: "0x10".into(),
            title: "Window A".into(),
            app: Some("app_a.exe".into()),
            class: Some("ClassA".into()),
        },
        FocusCandidate {
            id: "0x20".into(),
            title: "Window B".into(),
            app: Some("app_b.exe".into()),
            class: Some("ClassB".into()),
        },
    ]));
    fake.set_active_window(Some(WindowInfo {
        id: "0x10".into(),
        title: "Window A".into(),
        app: Some("ClassA".into()),
        editable: None,
        bounds: None,
    }));
    let desktop = Arc::new(FocusDesktopWrapper::new(fake.clone()));
    // Shift foreground focus externally while list_windows() is running, with
    // no prior cached observation (`work.last` starts as None).
    *desktop.on_list_windows_active.lock().unwrap() = Some(WindowInfo {
        id: "0x20".into(),
        title: "Window B".into(),
        app: Some("ClassB".into()),
        editable: None,
        bounds: None,
    });
    let control = start_control(
        config(),
        desktop.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    let result = submit(&control, semantic("focus_window", "Window A"))
        .await
        .unwrap();
    assert!(matches!(
        result,
        ResultMsg::Verified(Evidence {
            verdict: Verdict::Confirmed { .. },
            ..
        })
    ));
    // Must re-capture after list_windows() (observing 0x20) and activate 0x10
    // rather than returning a false "Window already focused".
    assert_eq!(*desktop.focused_ids.lock().unwrap(), ["0x10"]);
    let observed_ids: Vec<String> = fake
        .observations()
        .into_iter()
        .filter_map(|obs| obs.active_window.map(|w| w.id))
        .collect();
    assert_eq!(observed_ids, ["0x10", "0x20", "0x10"]);
}
