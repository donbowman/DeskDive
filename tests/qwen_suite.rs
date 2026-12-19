//! End-to-end DashScope wire tests over loopback.
use deskdive::{
    control::{Action, BlockOutcome, ExecutionMode, ResultMsg, Update},
    desktop::{Observation, Rect},
    frame::FrameDelivery,
    models::{
        Brain, BrainEvent, BrainInput, BudgetGuard, Ctx, ModelError, ProfileConfig,
        brain::{self, EpochRotation, PromptEpoch, history::EpochRotationReason},
    },
};
use futures::{
    SinkExt, StreamExt,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    time::{Instant, timeout},
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
    },
};
type Socket = WebSocketStream<TcpStream>;
async fn read(ws: &mut Socket) -> Value {
    let msg = timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_slice(&msg.into_data()).unwrap()
}
async fn send(ws: &mut Socket, value: Value) {
    ws.send(Message::text(value.to_string())).await.unwrap();
}
async fn setup_request(listener: &TcpListener) -> (Socket, Value) {
    let stream = timeout(Duration::from_secs(3), listener.accept())
        .await
        .unwrap()
        .unwrap()
        .0;
    let mut ws = accept_hdr_async(stream, |req: &Request, res: Response| {
        assert_eq!(
            req.uri(),
            "/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime"
        );
        assert_eq!(req.headers()["authorization"], "Bearer loopback");
        Ok(res)
    })
    .await
    .unwrap();
    send(&mut ws, json!({"type":"session.created"})).await;
    let setup = read(&mut ws).await;
    assert_eq!(setup["type"], "session.update");
    (ws, setup["session"].clone())
}

async fn handshake(listener: &TcpListener) -> (Socket, Value) {
    let (mut ws, setup) = setup_request(listener).await;
    assert_eq!(
        setup["turn_detection"],
        json!({"type":"semantic_vad","create_response":false,"interrupt_response":true})
    );
    send(
        &mut ws,
        json!({"type":"session.updated","session":{"turn_detection":setup["turn_detection"]}}),
    )
    .await;
    (ws, setup)
}
struct Client {
    brain: Arc<dyn Brain>,
    input: UnboundedSender<BrainInput>,
    events: UnboundedReceiver<Result<BrainEvent, deskdive::models::ModelError>>,
}
impl Client {
    fn open(listener: &TcpListener, mode: ExecutionMode) -> Self {
        Self::with_budget(listener, mode, None)
    }

    fn with_budget(
        listener: &TcpListener,
        mode: ExecutionMode,
        budget: Option<BudgetGuard>,
    ) -> Self {
        let profile = ProfileConfig {
            adapter: "qwen-omni-realtime".into(),
            model: Some("qwen3.8-omni-flash-realtime".into()),
            endpoint: Some(format!("ws://{}", listener.local_addr().unwrap())),
            thinking: None,
            reasoning_effort: None,
            api_key_env: None,
            cache: None,
        };
        let brain = brain::build(&profile, Some("loopback")).unwrap();
        let ctx = Ctx {
            budget,
            execution_mode: mode,
            command_origin: None,
            memory: Default::default(),
            session_id: "session".into(),
            generation_id: 7,
            deadline: Instant::now() + Duration::from_secs(15),
            cancellation_token: Default::default(),
        };
        let (input, rx) = unbounded();
        let (tx, events) = unbounded();
        let mut output = brain.open(ctx, rx.boxed());
        tokio::spawn(async move {
            while let Some(event) = output.next().await {
                if tx.unbounded_send(event).is_err() {
                    break;
                }
            }
        });
        Self {
            brain,
            input,
            events,
        }
    }
    fn offer_screen(&self) {
        self.offer_frame(9, image::Rgba([0; 4]));
    }

    fn offer_frame(&self, observation_id: u64, pixel: image::Rgba<u8>) {
        self.input
            .unbounded_send(BrainInput::Observation {
                observation: Observation {
                    observation_id,
                    captured_at: Instant::now(),
                    bounds: Rect {
                        x: 0,
                        y: 0,
                        width: 64,
                        height: 64,
                    },
                    frame: Arc::new(image::RgbaImage::from_pixel(64, 64, pixel)),
                    monitors: vec![],
                    active_window: None,
                    pointer: None,
                },
                scene_revision: 3,
            })
            .unwrap();
    }

    async fn next(&mut self) -> BrainEvent {
        timeout(Duration::from_secs(3), self.events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }
    async fn epoch(&mut self) -> PromptEpoch {
        let BrainEvent::EpochStarted {
            connection_id,
            prompt_epoch,
        } = self.next().await
        else {
            panic!()
        };
        PromptEpoch {
            connection_id,
            prompt_epoch,
        }
    }
}
#[tokio::test]
async fn dashscope_waits_for_microphone_and_commits_only_sent_images() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::open(&listener, ExecutionMode::Standard);
    let (mut ws, _) = handshake(&listener).await;
    let epoch = client.epoch().await;
    client.offer_screen();
    assert!(
        timeout(Duration::from_millis(100), ws.next())
            .await
            .is_err()
    );
    ws.send(Message::Ping(vec![42].into())).await.unwrap();
    assert_eq!(
        ws.next().await.unwrap().unwrap(),
        Message::Pong(vec![42].into())
    );
    client
        .input
        .unbounded_send(BrainInput::Audio(vec![1, -1]))
        .unwrap();
    let audio = read(&mut ws).await;
    assert_eq!(audio["type"], "input_audio_buffer.append");
    assert_eq!(audio["audio"], "AQD//w==");
    let image = read(&mut ws).await;
    assert_eq!(image["type"], "input_image_buffer.append");
    assert!(image["image"].as_str().unwrap().starts_with("/9j/"));
    assert_eq!(
        client.next().await,
        BrainEvent::FrameDelivery {
            epoch,
            delivery: FrameDelivery::Sent(9)
        }
    );
    send(
        &mut ws,
        json!({"type":"response.audio.delta","delta":"AQD//w=="}),
    )
    .await;
    send(
        &mut ws,
        json!({"type":"response.audio_transcript.delta","delta":"done"}),
    )
    .await;
    send(&mut ws,json!({"type":"response.done","response":{"status":"completed","usage":{"input_tokens":12,"input_tokens_details":{"image_tokens":5,"audio_tokens":7,"cached_tokens":2,"cached_tokens_details":{"audio_tokens":2}},"output_tokens":4,"output_tokens_details":{"audio_tokens":4}}}})).await;
    assert_eq!(client.next().await, BrainEvent::Audio(vec![1, -1]));
    assert_eq!(client.next().await, BrainEvent::TextDelta("done".into()));
    assert_eq!(client.next().await, BrainEvent::Finished);
    let u = client.brain.usage();
    assert_eq!(
        (
            u.images_sent,
            u.input_tokens,
            u.image_input_tokens,
            u.audio_input_tokens,
            u.cached_audio_input_tokens,
            u.audio_output_tokens
        ),
        (1, 12, 5, 7, 2, 4)
    );
}

#[tokio::test]
async fn guide_rejects_actuation_and_returns_structured_results_before_rotation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::open(&listener, ExecutionMode::Guide);
    let (mut ws, session) = handshake(&listener).await;
    let tools = session["tools"].as_array().unwrap();
    assert!(
        tools
            .iter()
            .all(|t| t["type"] == "function" && t["name"] != "click")
    );
    assert!(tools.iter().any(|t| t["name"] == "observe"));
    let epoch = client.epoch().await;
    let rotation = EpochRotation {
        connection_id: epoch.connection_id,
        prompt_epoch: epoch.prompt_epoch,
        reason: EpochRotationReason::ContextBudget,
    };
    for (id, name, result) in [
        ("bad", "text", None),
        (
            "plan",
            "observe",
            Some(ResultMsg::Planned {
                observation_id: 44,
                preview: None,
            }),
        ),
        (
            "block",
            "clear",
            Some(ResultMsg::Block(BlockOutcome::Completed {
                completed_steps: 2,
            })),
        ),
    ] {
        send(&mut ws,json!({"type":"response.function_call_arguments.done","call_id":id,"name":name,"arguments":if name=="text"{r#"{"text":"danger"}"#}else{"{}"}})).await;
        if let Some(result) = &result {
            let BrainEvent::Update { envelope, .. } = client.next().await else {
                panic!()
            };
            assert_eq!(envelope.command_id, id);
            client
                .input
                .unbounded_send(BrainInput::ToolResult {
                    command_id: id.into(),
                    result: result.clone(),
                })
                .unwrap();
        }
        let reply = read(&mut ws).await;
        assert_eq!(reply["item"]["type"], "function_call_output");
        assert_eq!(reply["item"]["call_id"], id);
        let payload: Value =
            serde_json::from_str(reply["item"]["output"].as_str().unwrap()).unwrap();
        if let Some(result) = result {
            assert_eq!(payload, result.wire_payload())
        } else {
            assert_eq!(payload["status"], "failed")
        }
        assert_eq!(read(&mut ws).await["type"], "response.create");
    }
    send(&mut ws,json!({"type":"response.done","response":{"status":"completed","usage":{"input_tokens":100000}}})).await;
    assert_eq!(client.next().await, BrainEvent::Finished);
    assert_eq!(client.next().await, BrainEvent::BarrierReady(rotation));
    client
        .input
        .unbounded_send(BrainInput::RotateEpoch(rotation))
        .unwrap();
    let (mut new, _) = handshake(&listener).await;
    let current = client.epoch().await;
    assert_ne!(epoch.connection_id, current.connection_id);
    assert_ne!(epoch.prompt_epoch, current.prompt_epoch);
    client
        .input
        .unbounded_send(BrainInput::ToolResult {
            command_id: "plan".into(),
            result: ResultMsg::Failed("old".into()),
        })
        .unwrap();
    client
        .input
        .unbounded_send(BrainInput::Text("next".into()))
        .unwrap();
    let text = read(&mut new).await;
    assert_eq!(text["item"]["content"][0]["text"], "next");
    assert_eq!(client.brain.usage().rotations, 1);
    assert_eq!(client.brain.usage().input_tokens, 100000);
}

#[tokio::test]
async fn tool_response_completion_cannot_retire_the_follow_up_and_retirement_forgets_memory() {
    use deskdive::{
        config::EpochSnapshot,
        models::brain::history::{AnchorKind, PinnedAnchors},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::open(&listener, ExecutionMode::Guide);
    let (mut ws, _) = handshake(&listener).await;
    let epoch = client.epoch().await;
    let rotation = EpochRotation {
        connection_id: epoch.connection_id,
        prompt_epoch: epoch.prompt_epoch,
        reason: EpochRotationReason::Compaction,
    };
    send(&mut ws,json!({"type":"response.function_call_arguments.done","call_id":"call","name":"observe","arguments":"{}"})).await;
    assert!(matches!(client.next().await, BrainEvent::Update { .. }));
    let mut anchors = PinnedAnchors::default();
    anchors.pin(AnchorKind::Fact, "private anchor").unwrap();
    client
        .input
        .unbounded_send(BrainInput::FlushEpoch {
            rotation,
            replacement: Arc::new(EpochSnapshot {
                execution_mode: ExecutionMode::Guide,
                anchors,
                summary: "folded".into(),
                memory: None,
            }),
        })
        .unwrap();
    client
        .input
        .unbounded_send(BrainInput::ToolResult {
            command_id: "call".into(),
            result: ResultMsg::Planned {
                observation_id: 5,
                preview: None,
            },
        })
        .unwrap();
    assert_eq!(read(&mut ws).await["item"]["call_id"], "call");
    assert_eq!(read(&mut ws).await["type"], "response.create");
    send(&mut ws,json!({"type":"response.done","response":{"status":"completed","output":[{"type":"function_call","call_id":"call"}],"usage":{"input_tokens":5}}})).await;
    assert!(
        timeout(Duration::from_millis(100), client.events.next())
            .await
            .is_err()
    );
    send(&mut ws,json!({"type":"response.done","response":{"status":"completed","usage":{"input_tokens":10}}})).await;
    assert_eq!(client.next().await, BrainEvent::Finished);
    assert_eq!(client.next().await, BrainEvent::BarrierReady(rotation));
    client
        .input
        .unbounded_send(BrainInput::RotateEpoch(rotation))
        .unwrap();
    let (new, setup) = handshake(&listener).await;
    let instructions = setup["instructions"].as_str().unwrap();
    assert!(instructions.contains("private anchor"));
    assert!(
        instructions.contains("folded\nyou: planned"),
        "{instructions}"
    );
    client.epoch().await;
    drop(new);
    drop(client.input);
    while client.events.next().await.is_some() {}
    client.brain.retire_session("session").await;
    assert_eq!(client.brain.usage().input_tokens, 15);
    let ctx = Ctx {
        budget: None,
        execution_mode: ExecutionMode::Guide,
        command_origin: None,
        memory: Default::default(),
        session_id: "session".into(),
        generation_id: 8,
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation_token: Default::default(),
    };
    let mut output = client.brain.open(ctx, futures::stream::pending().boxed());
    let ((_, setup), event) = tokio::join!(handshake(&listener), output.next());
    assert!(matches!(event, Some(Ok(BrainEvent::EpochStarted { .. }))));
    assert!(!setup.to_string().contains("private anchor"));
}

#[tokio::test]
async fn spending_limit_blocks_tool_results_corrections_and_response_creation() {
    use std::sync::atomic::{AtomicBool, Ordering};

    for request in [
        "result",
        "correction",
        "text",
        "audio",
        "video",
        "speech",
        "eof",
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let spent = Arc::new(AtomicBool::new(false));
        let meter = spent.clone();
        let budget = BudgetGuard::new(move || meter.load(Ordering::SeqCst));
        let mut client = Client::with_budget(&listener, ExecutionMode::Guide, Some(budget));
        let (mut ws, _) = handshake(&listener).await;
        client.epoch().await;
        if request == "result" {
            send(&mut ws, json!({"type":"response.function_call_arguments.done","call_id":"check","name":"observe","arguments":"{}"})).await;
            assert!(matches!(client.next().await, BrainEvent::Update { .. }));
        }
        if matches!(request, "speech" | "eof" | "video") {
            client
                .input
                .unbounded_send(BrainInput::Audio(vec![1, -1]))
                .unwrap();
            assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.append");
        }
        spent.store(true, Ordering::SeqCst);
        match request {
            "result" => client.input.unbounded_send(BrainInput::ToolResult {
                command_id: "check".into(),
                result: ResultMsg::Planned { observation_id: 7, preview: None },
            }).unwrap(),
            "correction" => send(&mut ws, json!({"type":"response.function_call_arguments.done","call_id":"bad","name":"text","arguments":"{}"})).await,
            "text" => client.input.unbounded_send(BrainInput::Text("new request".into())).unwrap(),
            "audio" => client.input.unbounded_send(BrainInput::Audio(vec![1, -1])).unwrap(),
            "video" => client.offer_screen(),
            "speech" => send(&mut ws, json!({"type":"input_audio_buffer.speech_stopped"})).await,
            "eof" => client.input.close_channel(),
            _ => unreachable!(),
        }
        let packet = timeout(Duration::from_secs(3), ws.next()).await.unwrap();
        assert!(
            !matches!(packet, Some(Ok(frame)) if frame.is_text()),
            "{request}"
        );
        assert!(
            matches!(client.events.next().await, Some(Err(ModelError::Unavailable(message))) if message == "Session spending limit reached"),
            "{request}"
        );
        assert_eq!(client.brain.usage().retries, 0);
    }
}

#[tokio::test]
async fn malformed_tool_exhaustion_stops_before_another_correction_or_response() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::open(&listener, ExecutionMode::Guide);
    let (mut ws, _) = handshake(&listener).await;
    client.epoch().await;
    let bad = json!({"type":"response.function_call_arguments.done","call_id":"bad","name":"text","arguments":"{}"});
    for _ in 0..2 {
        send(&mut ws, bad.clone()).await;
        assert_eq!(read(&mut ws).await["item"]["call_id"], "bad");
        assert_eq!(read(&mut ws).await["type"], "response.create");
    }
    send(&mut ws, bad).await;
    assert!(
        matches!(client.events.next().await, Some(Err(ModelError::Protocol(message))) if message.contains("3 consecutive"))
    );
    assert_eq!(client.brain.usage().retries, 2);
    assert!(!matches!(ws.next().await, Some(Ok(frame)) if frame.is_text()));
}

#[tokio::test]
async fn provider_errors_do_not_echo_credentials_or_retry_after_setup() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::open(&listener, ExecutionMode::Standard);
    let (mut ws, _) = handshake(&listener).await;
    client.epoch().await;
    send(
        &mut ws,
        json!({"type":"error","error":{"code":"loopback","message":"Bearer loopback"}}),
    )
    .await;
    let error = client.events.next().await.unwrap().unwrap_err();
    assert!(!format!("{error:?} {error}").contains("loopback"));
    assert!(client.events.next().await.is_none());
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn interrupted_response_cannot_issue_a_call_under_the_next_turn() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::open(&listener, ExecutionMode::Standard);
    let (mut ws, _) = handshake(&listener).await;
    client.epoch().await;
    for event in [
        json!({"type":"response.created","response":{"id":"old"}}),
        json!({"type":"input_audio_buffer.speech_started"}),
        json!({"type":"input_audio_buffer.speech_started"}),
        json!({"type":"response.text.delta","delta":"stale"}),
        json!({"type":"response.created","response_id":"next"}),
        json!({"type":"response.function_call_arguments.done","response_id":"old","call_id":"late","name":"text","arguments":r#"{"text":"stale"}"#}),
        json!({"type":"response.audio.delta","response_id":"old","delta":"AQD//w=="}),
        json!({"type":"response.done","response_id":"old","response":{"status":"cancelled","usage":{"input_tokens":10}}}),
        json!({"type":"response.text.delta","response_id":"next","delta":"fresh"}),
        json!({"type":"response.done","response":{"id":"next","status":"completed","usage":{"input_tokens":3}}}),
    ] {
        send(&mut ws, event).await;
    }
    assert_eq!(client.next().await, BrainEvent::Interrupted);
    assert_eq!(client.next().await, BrainEvent::TextDelta("fresh".into()));
    assert_eq!(client.next().await, BrainEvent::Finished);
    assert_eq!(client.brain.usage().input_tokens, 13);
}

#[tokio::test]
async fn failed_interrupted_response_is_metered_without_ending_the_new_turn() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::open(&listener, ExecutionMode::Standard);
    let (mut ws, _) = handshake(&listener).await;
    client.epoch().await;
    for packet in [
        json!({"type":"response.created","response":{"id":"old"}}),
        json!({"type":"input_audio_buffer.speech_started"}),
        json!({"type":"response.created","response":{"id":"current"}}),
        json!({"type":"response.done","response":{"id":"old","status":"failed","usage":{"input_tokens":96000}}}),
        json!({"type":"response.done","response":{"id":"other","status":"incomplete","usage":{"input_tokens":3}}}),
        json!({"type":"response.text.delta","response_id":"current","delta":"ok"}),
        json!({"type":"response.done","response":{"id":"current","status":"completed"}}),
        json!({"type":"response.function_call_arguments.done","response_id":"other","call_id":"late","name":"inspect","arguments":"{}"}),
        json!({"type":"response.audio.delta","response_id":"other","delta":"not-base64!"}),
        json!({"type":"response.text.delta","response_id":"next","delta":"still live"}),
    ] {
        send(&mut ws, packet).await;
    }
    assert_eq!(client.next().await, BrainEvent::Interrupted);
    assert_eq!(client.next().await, BrainEvent::TextDelta("ok".into()));
    assert_eq!(client.next().await, BrainEvent::Finished);
    assert!(matches!(client.next().await, BrainEvent::BarrierReady(_)));
    assert_eq!(
        client.next().await,
        BrainEvent::TextDelta("still live".into())
    );
    assert_eq!(client.brain.usage().input_tokens, 96003);
}

#[tokio::test]
async fn interrupted_id_stays_retired_after_done_and_only_the_active_response_can_act() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::open(&listener, ExecutionMode::Standard);
    let (mut ws, _) = handshake(&listener).await;
    client.epoch().await;
    for packet in [
        json!({"type":"response.created","response_id":"old"}),
        json!({"type":"input_audio_buffer.speech_started"}),
        json!({"type":"response.done","response_id":"old","response":{"status":"cancelled","usage":{"input_tokens":11}}}),
        json!({"type":"response.function_call_arguments.done","response_id":"old","call_id":"late","name":"inspect","arguments":"{}"}),
        json!({"type":"response.done","response_id":"old","response":{"status":"cancelled","usage":{"input_tokens":11}}}),
        json!({"type":"response.created","response_id":"new"}),
        json!({"type":"response.audio.delta","response_id":"other","delta":"AQD//w=="}),
        json!({"type":"response.text.delta","response_id":"other","delta":"wrong"}),
        json!({"type":"response.function_call_arguments.done","response_id":"other","call_id":"wrong","name":"inspect","arguments":"{}"}),
        json!({"type":"response.text.delta","response_id":"new","delta":"fresh"}),
        json!({"type":"response.done","response_id":"new","response":{"status":"completed"}}),
    ] {
        send(&mut ws, packet).await;
    }
    assert_eq!(client.next().await, BrainEvent::Interrupted);
    assert_eq!(client.next().await, BrainEvent::TextDelta("fresh".into()));
    assert_eq!(client.next().await, BrainEvent::Finished);
    assert_eq!(client.brain.usage().input_tokens, 11);
}

#[tokio::test]
async fn provider_cancellation_retires_the_id_but_an_active_failure_still_ends_the_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::open(&listener, ExecutionMode::Standard);
    let (mut ws, _) = handshake(&listener).await;
    client.epoch().await;
    for event in [
        json!({"type":"response.created","response_id":"old"}),
        json!({"type":"response.done","response":{"id":"old","status":"cancelled"}}),
        json!({"type":"response.function_call_arguments.done","response_id":"old","call_id":"late","name":"inspect","arguments":"{}"}),
        json!({"type":"response.created","response_id":"current"}),
        json!({"type":"response.done","response":{"id":"current","status":"incomplete","usage":{"input_tokens":7}}}),
    ] {
        send(&mut ws, event).await;
    }
    assert_eq!(client.next().await, BrainEvent::Interrupted);
    let failure = client.events.next().await.unwrap();
    assert!(
        matches!(failure, Err(ModelError::Protocol(_))),
        "{failure:?}"
    );
    assert_eq!(client.brain.usage().input_tokens, 7);
}

#[tokio::test]
async fn only_the_active_response_decodes_call_arguments_and_audio() {
    for malformed in [
        json!({"type":"response.function_call_arguments.done","call_id":"bad","name":"inspect","arguments":"{"}),
        json!({"type":"response.audio.delta","delta":"not-base64!"}),
        json!({"type":"response.function_call_arguments.done","call_id":"bad","name":"inspect","arguments":null}),
        json!({"type":"response.audio.delta","delta":[]}),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = Client::open(&listener, ExecutionMode::Standard);
        let (mut ws, _) = handshake(&listener).await;
        client.epoch().await;
        send(
            &mut ws,
            json!({"type":"response.done","response":{"id":"retired","status":"completed"}}),
        )
        .await;
        assert_eq!(client.next().await, BrainEvent::Finished);
        send(
            &mut ws,
            json!({"type":"response.created","response_id":"active"}),
        )
        .await;
        for id in ["retired", "unrelated", "active"] {
            let mut packet = malformed.clone();
            packet["response_id"] = json!(id);
            send(&mut ws, packet).await;
            if id == "active" {
                assert!(matches!(
                    client.events.next().await,
                    Some(Err(ModelError::Protocol(_)))
                ));
            } else {
                send(
                    &mut ws,
                    json!({"type":"response.text.delta","response_id":"active","delta":"ok"}),
                )
                .await;
                assert_eq!(client.next().await, BrainEvent::TextDelta("ok".into()));
            }
        }
    }
}

#[tokio::test]
async fn qwen_call_cannot_replay_after_result_before_response_done() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::open(&listener, ExecutionMode::Standard);
    let (mut ws, _) = handshake(&listener).await;
    client.epoch().await;
    let call = json!({"type":"response.function_call_arguments.done","response_id":"tool","call_id":"a","name":"inspect","arguments":"{}"});
    send(
        &mut ws,
        json!({"type":"response.created","response_id":"tool"}),
    )
    .await;
    send(&mut ws, call.clone()).await;
    let BrainEvent::Update { envelope, .. } = client.next().await else {
        panic!()
    };
    client
        .input
        .unbounded_send(BrainInput::ToolResult {
            command_id: envelope.command_id,
            result: ResultMsg::Block(BlockOutcome::Completed { completed_steps: 1 }),
        })
        .unwrap();
    assert_eq!(read(&mut ws).await["item"]["call_id"], "a");
    assert_eq!(read(&mut ws).await["type"], "response.create");
    send(&mut ws, call).await;
    send(&mut ws, json!({"type":"response.done","response":{"id":"tool","status":"completed","output":[{"type":"function_call","call_id":"a"}]}})).await;
    send(
        &mut ws,
        json!({"type":"response.done","response":{"id":"answer","status":"completed"}}),
    )
    .await;
    assert_eq!(client.next().await, BrainEvent::Finished);
}

#[tokio::test]
async fn completed_response_cannot_reissue_a_call_before_the_next_response() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::open(&listener, ExecutionMode::Standard);
    let (mut ws, _) = handshake(&listener).await;
    client.epoch().await;
    let call = json!({"type":"response.function_call_arguments.done","response_id":"tool","call_id":"a","name":"inspect","arguments":"{}"});
    for event in [
        json!({"type":"response.created","response_id":"tool"}),
        call.clone(),
        json!({"type":"response.done","response":{"status":"completed","output":[{"type":"function_call","call_id":"a"}]}}),
        call,
    ] {
        send(&mut ws, event).await;
    }
    assert!(matches!(client.next().await, BrainEvent::Update { .. }));
    client
        .input
        .unbounded_send(BrainInput::ToolResult {
            command_id: "a".into(),
            result: ResultMsg::Planned {
                observation_id: 1,
                preview: None,
            },
        })
        .unwrap();
    assert_eq!(read(&mut ws).await["item"]["call_id"], "a");
    assert_eq!(read(&mut ws).await["type"], "response.create");
    for event in [
        json!({"type":"response.done","response":{"id":"answer","status":"completed"}}),
        json!({"type":"response.function_call_arguments.done","response_id":"answer","call_id":"late","name":"inspect","arguments":"{}"}),
        json!({"type":"response.created","response_id":"next"}),
        json!({"type":"response.text.delta","response_id":"next","delta":"ok"}),
    ] {
        send(&mut ws, event).await;
    }
    assert_eq!(client.next().await, BrainEvent::Finished);
    assert_eq!(client.next().await, BrainEvent::TextDelta("ok".into()));
}

#[tokio::test]
async fn interrupt_after_tool_response_done_allows_rotation_and_graceful_eof() {
    for close in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = Client::open(&listener, ExecutionMode::Standard);
        let (mut ws, _) = handshake(&listener).await;
        client.epoch().await;
        for event in [
            json!({"type":"response.created","response":{"id":"tool"}}),
            json!({"type":"response.function_call_arguments.done","response_id":"tool","call_id":"a","name":"inspect","arguments":"{}"}),
            json!({"type":"response.done","response":{"id":"tool","status":"completed","output":[{"type":"function_call","call_id":"a"}],"usage":{"input_tokens":if close {1} else {96000}}}}),
            json!({"type":"input_audio_buffer.speech_started"}),
        ] {
            send(&mut ws, event).await;
        }
        assert!(matches!(client.next().await, BrainEvent::Update { .. }));
        assert_eq!(client.next().await, BrainEvent::Interrupted);
        if !close {
            let BrainEvent::BarrierReady(rotation) = client.next().await else {
                panic!()
            };
            client
                .input
                .unbounded_send(BrainInput::RotateEpoch(rotation))
                .unwrap();
            let (_new, _) = handshake(&listener).await;
            client.epoch().await;
            assert_eq!(client.brain.usage().rotations, 1);
        } else {
            client.input.close_channel();
            assert!(
                timeout(Duration::from_secs(3), client.events.next())
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(ws.next().await.unwrap().unwrap().is_close());
        }
    }
}

#[tokio::test]
async fn rotation_and_close_wait_for_interrupted_response_usage() {
    for (close, tagged) in [(false, true), (true, true), (false, false), (true, false)] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = Client::open(&listener, ExecutionMode::Standard);
        let (mut ws, _) = handshake(&listener).await;
        client.epoch().await;
        for event in [
            json!({"type":"response.created","response_id":"old"}),
            json!({"type":"input_audio_buffer.speech_started"}),
            json!({"type":"response.created","response_id":"next"}),
            json!({"type":"response.done","response_id":"next","response":{"status":"completed","usage":{"input_tokens":96000}}}),
        ] {
            send(&mut ws, event).await;
        }
        assert_eq!(client.next().await, BrainEvent::Interrupted);
        assert_eq!(client.next().await, BrainEvent::Finished);
        if close {
            client.input.close_channel();
        }
        assert!(
            timeout(Duration::from_millis(100), client.events.next())
                .await
                .is_err()
        );
        let mut done = json!({"type":"response.done","response":{"status":"cancelled","usage":{"input_tokens":7}}});
        if tagged {
            done["response_id"] = json!("old");
        }
        send(&mut ws, done).await;
        if close {
            assert!(
                timeout(Duration::from_secs(3), client.events.next())
                    .await
                    .unwrap()
                    .is_none()
            );
        } else {
            assert!(matches!(client.next().await, BrainEvent::BarrierReady(_)));
        }
        assert_eq!(client.brain.usage().input_tokens, 96007);
    }
}

#[tokio::test]
async fn incompatible_turn_detection_is_a_protocol_error() {
    for detection in [
        json!({"type":"server_vad","create_response":false,"interrupt_response":true}),
        json!({"type":"semantic_vad","create_response":true,"interrupt_response":true}),
        json!({"type":"semantic_vad","create_response":false,"interrupt_response":false}),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = Client::open(&listener, ExecutionMode::Standard);
        let (mut ws, _) = setup_request(&listener).await;
        send(
            &mut ws,
            json!({"type":"session.updated","session":{"turn_detection":detection}}),
        )
        .await;
        assert!(matches!(
            client.events.next().await,
            Some(Err(deskdive::models::ModelError::Protocol(_)))
        ));
    }
}

#[tokio::test]
async fn semantic_vad_stop_and_uncommitted_eof_each_request_one_response() {
    for eof in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = Client::open(&listener, ExecutionMode::Standard);
        let (mut ws, _) = handshake(&listener).await;
        client.epoch().await;
        client
            .input
            .unbounded_send(BrainInput::Audio(vec![42; 320]))
            .unwrap();
        assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.append");
        if eof {
            client.input.close_channel();
            assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.commit");
        } else {
            send(&mut ws, json!({"type":"input_audio_buffer.speech_stopped"})).await;
        }
        assert_eq!(read(&mut ws).await, json!({"type":"response.create"}));
        client.input.close_channel();
        send(
            &mut ws,
            json!({"type":"response.done","response":{"status":"completed"}}),
        )
        .await;
        assert_eq!(client.next().await, BrainEvent::Finished);
        assert!(ws.next().await.unwrap().unwrap().is_close());
    }
}

#[tokio::test]
async fn budget_rotation_keeps_completed_text_and_tool_outcomes_only() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::open(&listener, ExecutionMode::Standard);
    let (mut ws, _) = handshake(&listener).await;
    client.epoch().await;
    for (id, prompt) in [("drop", "obsolete instruction"), ("keep", "show recap")] {
        client
            .input
            .unbounded_send(BrainInput::Text(prompt.into()))
            .unwrap();
        assert_eq!(read(&mut ws).await["item"]["content"][0]["text"], prompt);
        assert_eq!(read(&mut ws).await["type"], "response.create");
        send(
            &mut ws,
            json!({"type":"response.created","response":{"id":id}}),
        )
        .await;
        if id == "drop" {
            send(
                &mut ws,
                json!({"type":"response.text.delta","response_id":id,"delta":"abandoned answer"}),
            )
            .await;
            assert!(matches!(client.next().await, BrainEvent::TextDelta(_)));
            send(&mut ws, json!({"type":"input_audio_buffer.speech_started"})).await;
            assert_eq!(client.next().await, BrainEvent::Interrupted);
            send(
                &mut ws,
                json!({"type":"response.done","response":{"id":id,"status":"cancelled"}}),
            )
            .await;
        }
    }
    send(&mut ws, json!({"type":"response.function_call_arguments.done","response_id":"keep","call_id":"check","name":"inspect","arguments":"{}"})).await;
    assert!(matches!(client.next().await, BrainEvent::Update { .. }));
    client
        .input
        .unbounded_send(BrainInput::ToolResult {
            command_id: "check".into(),
            result: ResultMsg::Block(BlockOutcome::Completed { completed_steps: 1 }),
        })
        .unwrap();
    assert_eq!(read(&mut ws).await["item"]["call_id"], "check");
    assert_eq!(read(&mut ws).await["type"], "response.create");
    send(
        &mut ws,
        json!({"type":"response.audio_transcript.delta","delta":"recap ready"}),
    )
    .await;
    send(&mut ws, json!({"type":"response.done","response":{"status":"completed","usage":{"input_tokens":96000}}})).await;
    assert_eq!(
        client.next().await,
        BrainEvent::TextDelta("recap ready".into())
    );
    assert_eq!(client.next().await, BrainEvent::Finished);
    let BrainEvent::BarrierReady(rotation) = client.next().await else {
        panic!()
    };
    client
        .input
        .unbounded_send(BrainInput::RotateEpoch(rotation))
        .unwrap();
    let (_new, setup) = handshake(&listener).await;
    let instructions = setup["instructions"].as_str().unwrap();
    for expected in ["show recap", "you: done", "recap ready"] {
        assert!(instructions.contains(expected), "{instructions}");
    }
    assert!(!instructions.contains("obsolete") && !instructions.contains("abandoned"));
}

#[tokio::test]
async fn dashscope_text_turn_sends_the_screen_before_each_response() {
    use deskdive::{control::Evidence, models::Verdict};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::open(&listener, ExecutionMode::Standard);
    let (mut ws, _) = handshake(&listener).await;
    let epoch = client.epoch().await;
    let sent = |id| BrainEvent::FrameDelivery {
        epoch,
        delivery: FrameDelivery::Sent(id),
    };
    client.offer_screen();
    assert!(
        timeout(Duration::from_millis(100), ws.next())
            .await
            .is_err()
    );
    client
        .input
        .unbounded_send(BrainInput::Text("Click SAVE once.".into()))
        .unwrap();
    let prompt = read(&mut ws).await;
    assert_eq!(prompt["type"], "conversation.item.create");
    assert_eq!(prompt["item"]["content"][0]["text"], "Click SAVE once.");
    let before = read(&mut ws).await;
    assert_eq!(before["type"], "input_image_buffer.append");
    assert_eq!(read(&mut ws).await["type"], "response.create");
    assert_eq!(client.next().await, sent(9));

    send(
        &mut ws,
        json!({"type":"response.function_call_arguments.done","call_id":"save",
            "name":"click","arguments":r#"{"target":"SAVE","count":1}"#}),
    )
    .await;
    let BrainEvent::Update {
        envelope,
        update: Update::Ready(Action::Click { count: 1, .. }),
    } = client.next().await
    else {
        panic!("expected a single click")
    };
    assert_eq!(envelope.observation_id, Some(9));
    assert_eq!(envelope.scene_revision, 3);
    client
        .input
        .unbounded_send(BrainInput::ToolResult {
            command_id: envelope.command_id,
            result: ResultMsg::Verified(Evidence {
                observation_id: 10,
                verdict: Verdict::Confirmed {
                    reason: "Saved".into(),
                },
                elapsed: Duration::ZERO,
            }),
        })
        .unwrap();
    client.offer_frame(10, image::Rgba([255; 4]));
    let reply = read(&mut ws).await;
    assert_eq!(reply["type"], "conversation.item.create");
    assert_eq!(reply["item"]["type"], "function_call_output");
    assert_eq!(reply["item"]["call_id"], "save");
    let after = read(&mut ws).await;
    assert_eq!(after["type"], "input_image_buffer.append");
    assert_ne!(after["image"], before["image"]);
    assert_eq!(read(&mut ws).await["type"], "response.create");
    assert_eq!(client.next().await, sent(10));

    client.input.close_channel();
    send(
        &mut ws,
        json!({"type":"response.done","response":{"status":"completed"}}),
    )
    .await;
    assert_eq!(client.next().await, BrainEvent::Finished);
    assert!(ws.next().await.unwrap().unwrap().is_close());
}

#[tokio::test]
async fn dashscope_text_without_a_screen_responds_immediately() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::open(&listener, ExecutionMode::Standard);
    let (mut ws, _) = handshake(&listener).await;
    let epoch = client.epoch().await;
    client
        .input
        .unbounded_send(BrainInput::Text("read it".into()))
        .unwrap();
    assert_eq!(read(&mut ws).await["type"], "conversation.item.create");
    assert_eq!(read(&mut ws).await["type"], "response.create");
    assert!(
        timeout(Duration::from_millis(100), ws.next())
            .await
            .is_err()
    );
    assert_eq!(client.brain.usage().images_sent, 0);
    send(&mut ws, json!({"type":"response.function_call_arguments.done","call_id":"check","name":"inspect","arguments":"{}"})).await;
    let BrainEvent::Update {
        envelope,
        update:
            Update::Ready(Action::Inspect {
                target: None,
                region: None,
            }),
    } = client.next().await
    else {
        panic!("expected inspect on the text-only turn")
    };
    assert_eq!(envelope.scene_revision, 0);
    assert_eq!(envelope.observation_id, None);
    client
        .input
        .unbounded_send(BrainInput::ToolResult {
            command_id: envelope.command_id,
            result: ResultMsg::Block(BlockOutcome::Completed { completed_steps: 1 }),
        })
        .unwrap();
    assert_eq!(read(&mut ws).await["item"]["call_id"], "check");
    assert_eq!(read(&mut ws).await["type"], "response.create");
    client
        .input
        .unbounded_send(BrainInput::Audio(vec![1, -1]))
        .unwrap();
    client.offer_screen();
    assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.append");
    assert_eq!(read(&mut ws).await["type"], "input_image_buffer.append");
    assert_eq!(
        client.next().await,
        BrainEvent::FrameDelivery {
            epoch,
            delivery: FrameDelivery::Sent(9)
        }
    );
}
