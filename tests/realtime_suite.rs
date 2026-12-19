//! Public role bindings exercised against real loopback WebSocket peers.
use std::{sync::Arc, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use deskdive::{
    config::{AppConfig, EnvFileStore},
    control::{ExecutionMode, ResultMsg},
    desktop::{Observation, Rect},
    frame::FrameDelivery,
    models::{
        Brain, BrainEvent, BrainInput, Catalog, Ctx, ModelBundle, ModelError, RoutePlan,
        SessionMeter, SpeechEvent,
    },
};
use futures::{
    SinkExt, StreamExt, TryStreamExt,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
    stream,
};
use serde_json::{Value, json};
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
const WAIT: Duration = Duration::from_secs(4);

fn context(mode: ExecutionMode) -> Ctx {
    Ctx {
        budget: None,
        memory: Default::default(),
        execution_mode: mode,
        command_origin: None,
        session_id: "realtime".into(),
        generation_id: 42,
        deadline: Instant::now() + Duration::from_secs(15),
        cancellation_token: Default::default(),
    }
}

fn models(
    listener: &TcpListener,
    kind: &str,
    protocol: &str,
    path: &str,
    extra: &str,
    routing: &str,
    meter: &SessionMeter,
) -> ModelBundle {
    let app = AppConfig::from_toml_str(&format!(
        r#"
        version=1
        [routing]
        {routing}
        [providers.peer]
        kind="{kind}"
        protocol="{protocol}"
        endpoint="ws://{}{path}"
        {extra}
    "#,
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let plan = RoutePlan::resolve(&app, &Catalog::builtin()).unwrap();
    let home = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(home.path().join("env"));
    plan.bind(&app, &store, Some(meter.clone())).unwrap()
}

struct Client {
    brain: Arc<dyn Brain>,
    input: UnboundedSender<BrainInput>,
    events: UnboundedReceiver<Result<BrainEvent, ModelError>>,
}

impl Client {
    fn open(models: ModelBundle, ctx: Ctx) -> Self {
        assert!(models.capabilities.brain_audio_input);
        assert!(models.capabilities.brain_video);
        let (input, source) = unbounded();
        let (tx, events) = unbounded();
        let mut stream = models.brain.open(ctx, source.boxed());
        tokio::spawn(async move {
            while let Some(event) = stream.next().await {
                if tx.unbounded_send(event).is_err() {
                    break;
                }
            }
        });
        Self {
            brain: models.brain,
            input,
            events,
        }
    }
    async fn next(&mut self) -> BrainEvent {
        timeout(WAIT, self.events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    async fn standard(listener: &TcpListener) -> (Self, Socket) {
        let models = models(
            listener,
            "vllm-omni",
            "openai-realtime",
            "/v1",
            r#"model="vision""#,
            r#"brain="peer""#,
            &SessionMeter::new(None),
        );
        let mut client = Self::open(models, context(ExecutionMode::Standard));
        let mut socket = accept(listener, "/v1/realtime?model=vision", None).await;
        configure(&mut socket).await;
        assert!(matches!(
            client.next().await,
            BrainEvent::EpochStarted { .. }
        ));
        (client, socket)
    }
}

async fn read(socket: &mut Socket) -> Value {
    let frame = timeout(WAIT, socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_slice(&frame.into_data()).unwrap()
}

async fn send(socket: &mut Socket, value: Value) {
    socket.send(Message::text(value.to_string())).await.unwrap()
}

async fn accept(listener: &TcpListener, path: &str, header: Option<&str>) -> Socket {
    let (tcp, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    accept_hdr_async(tcp, |req: &Request, res: Response| {
        assert_eq!(req.uri().to_string(), path);
        let auth = req.headers().get("authorization");
        let google = req.headers().get("x-goog-api-key");
        match header {
            Some("google") => {
                assert_eq!(google.unwrap(), "deskdive");
                assert!(auth.is_none());
            }
            Some("bearer") => {
                assert_eq!(auth.unwrap(), "Bearer deskdive");
                assert!(google.is_none());
            }
            _ => assert!(auth.is_none() && google.is_none()),
        }
        Ok(res)
    })
    .await
    .unwrap()
}

async fn configure(socket: &mut Socket) -> Value {
    send(socket, json!({"type":"session.created"})).await;
    let mut update = read(socket).await;
    assert_eq!(update["type"], "session.update");
    send(
        socket,
        json!({"type":"session.updated","session":update["session"]}),
    )
    .await;
    update["session"].take()
}

#[tokio::test]
async fn standard_realtime_uses_one_wire_for_local_and_authenticated_presets() {
    for (kind, base) in [
        ("vllm-omni", "/edge"),
        ("sglang-omni", "/edge/v1/"),
        ("llama.cpp", "/edge/v1/realtime"),
        ("openai", "/edge/v1/realtime/"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let auth = kind == "openai";
        let key = if auth {
            r#"api_key_env="CARGO_PKG_NAME""#
        } else {
            ""
        };
        let extra = format!("model='family/vision'\n{key}");
        let models = models(
            &listener,
            kind,
            "openai-realtime",
            base,
            &extra,
            r#"brain="peer""#,
            &SessionMeter::new(None),
        );
        let mut client = Client::open(models, context(ExecutionMode::Guide));
        client
            .input
            .unbounded_send(BrainInput::Text("status".into()))
            .unwrap();
        let mut ws = accept(
            &listener,
            "/edge/v1/realtime?model=family%2Fvision",
            auth.then_some("bearer"),
        )
        .await;
        send(&mut ws, json!({"type":"session.created"})).await;
        let update = read(&mut ws).await;
        let session = &update["session"];
        assert_eq!(session["type"], "realtime");
        assert_eq!(
            session["audio"]["input"]["format"],
            json!({"type":"audio/pcm","rate":24000})
        );
        assert_eq!(
            session["audio"]["input"]["turn_detection"]["create_response"],
            false
        );
        assert_eq!(session["output_modalities"], json!(["audio"]));
        assert!(session.get("turn_detection").is_none());
        let tools = session["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "observe"));
        assert!(
            !tools
                .iter()
                .any(|t| t["name"] == "click" || t["name"] == "action_block")
        );
        assert!(timeout(Duration::from_millis(50), ws.next()).await.is_err());
        send(&mut ws, json!({"type":"session.updated","session":session})).await;
        assert!(matches!(
            client.next().await,
            BrainEvent::EpochStarted { .. }
        ));
        assert_eq!(
            read(&mut ws).await["item"]["content"][0],
            json!({"type":"input_text","text":"status"})
        );
        assert_eq!(read(&mut ws).await["type"], "response.create");
        send(
            &mut ws,
            json!({"type":"response.created","response":{"id":"turn"}}),
        )
        .await;
        send(
            &mut ws,
            json!({"type":"response.output_text.delta","response_id":"turn","delta":"ok"}),
        )
        .await;
        send(
            &mut ws,
            json!({"type":"response.done","response":{"id":"turn","status":"completed"}}),
        )
        .await;
        assert_eq!(client.next().await, BrainEvent::TextDelta("ok".into()));
        assert_eq!(client.next().await, BrainEvent::Finished);
    }
}

#[tokio::test]
async fn routed_realtime_brain_applies_default_and_configured_vision_max_edge() {
    for (configured, frame_size, expected) in [
        (None, (2048, 1024), (1568, 784)),
        (Some(320), (1024, 512), (320, 160)),
    ] {
        for (kind, protocol, model, path, qwen) in [
            (
                "openai",
                "openai-realtime",
                "gpt-4o",
                "/v1/realtime?model=gpt-4o",
                false,
            ),
            (
                "qwen",
                "dashscope-realtime",
                "qwen3.8-omni-flash-realtime",
                "/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime",
                true,
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let vision = configured
                .map(|edge| format!("vision_max_edge={edge}"))
                .unwrap_or_default();
            let extra = format!("model=\"{model}\"\napi_key_env=\"CARGO_PKG_NAME\"\n{vision}");
            let models = models(
                &listener,
                kind,
                protocol,
                "",
                &extra,
                r#"brain="peer""#,
                &SessionMeter::new(None),
            );
            let mut client = Client::open(models, context(ExecutionMode::Standard));
            let mut ws = accept(&listener, path, Some("bearer")).await;
            configure(&mut ws).await;
            assert!(matches!(
                client.next().await,
                BrainEvent::EpochStarted { .. }
            ));
            let observation = || BrainInput::Observation {
                scene_revision: 4,
                observation: Observation {
                    observation_id: 19,
                    captured_at: Instant::now(),
                    bounds: Rect {
                        x: 0,
                        y: 0,
                        width: frame_size.0,
                        height: frame_size.1,
                    },
                    frame: Arc::new(image::RgbaImage::new(frame_size.0, frame_size.1)),
                    monitors: vec![],
                    active_window: None,
                    pointer: None,
                },
            };
            if qwen {
                client
                    .input
                    .unbounded_send(BrainInput::Audio(vec![1, -1]))
                    .unwrap();
                assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.append");
                client.input.unbounded_send(observation()).unwrap();
            } else {
                client
                    .input
                    .unbounded_send(BrainInput::Text("inspect".into()))
                    .unwrap();
                client.input.unbounded_send(observation()).unwrap();
                let text = read(&mut ws).await;
                assert_eq!(text["item"]["content"][0]["text"], "inspect");
            }
            let message = read(&mut ws).await;
            let encoded = if qwen {
                assert_eq!(message["type"], "input_image_buffer.append");
                message["image"].as_str().unwrap().to_owned()
            } else {
                assert_eq!(message["type"], "conversation.item.create");
                let content = &message["item"]["content"][0];
                assert_eq!(content["type"], "input_image");
                content["image_url"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("data:image/jpeg;base64,")
                    .unwrap()
                    .to_owned()
            };
            let bytes = STANDARD.decode(encoded).unwrap();
            let image = image::load_from_memory(&bytes).unwrap();
            assert_eq!(
                (image.width(), image.height()),
                expected,
                "{kind} configured={configured:?}"
            );
            client.input.close_channel();
        }
    }
}

#[tokio::test]
async fn three_protocols_share_warm_turns_pricing_and_the_next_dispatch_limit() {
    for (kind, protocol, model, path, unit_cost) in [
        (
            "openai",
            "openai-realtime",
            "gpt-4o",
            "/v1/realtime?model=gpt-4o",
            35,
        ),
        (
            "qwen",
            "dashscope-realtime",
            "qwen3.8-omni-flash-realtime",
            "/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime",
            3,
        ),
        (
            "gemini",
            "gemini-live",
            "gemini-4-live",
            "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent",
            12,
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let meter = SessionMeter::new(Some(2 * unit_cost));
        let gemini = protocol == "gemini-live";
        let extra = format!(
            r#"
            model="{model}"
            api_key_env="CARGO_PKG_NAME"
            cache={{id_slot=3,prompt_cache_key="fixed"}}
            [control]
            action_block_enabled=true
        "#
        );
        let models = models(
            &listener,
            kind,
            protocol,
            "",
            &extra,
            r#"brain="peer""#,
            &meter,
        );
        let mut client = Client::open(models, context(ExecutionMode::Standard));
        let mut ws = accept(
            &listener,
            path,
            Some(if gemini { "google" } else { "bearer" }),
        )
        .await;
        let tools = if gemini {
            let setup = read(&mut ws).await;
            assert_eq!(setup["setup"]["model"], "models/gemini-4-live");
            send(&mut ws, json!({"setupComplete":{}})).await;
            setup["setup"]["tools"][0]["functionDeclarations"].clone()
        } else {
            let session = configure(&mut ws).await;
            if kind == "qwen" {
                assert_eq!(session["turn_detection"]["type"], "semantic_vad");
                assert_eq!(session["cache_prompt"], true);
                assert_eq!(session["id_slot"], 3);
                assert_eq!(session["prompt_cache_key"], "fixed");
            }
            session["tools"].clone()
        };
        assert!(
            tools
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "action_block")
        );
        assert!(matches!(
            client.next().await,
            BrainEvent::EpochStarted { .. }
        ));
        for (index, id) in [(1, "first"), (2, "next")] {
            client
                .input
                .unbounded_send(BrainInput::Text(id.into()))
                .unwrap();
            let input = read(&mut ws).await;
            if gemini {
                assert_eq!(input["realtimeInput"]["text"], id);
                send(&mut ws,json!({"serverContent":{"turnComplete":true},"usageMetadata":{"promptTokenCount":10,"responseTokenCount":1}})).await;
            } else {
                assert_eq!(input["item"]["content"][0]["text"], id);
                assert_eq!(read(&mut ws).await["type"], "response.create");
                send(&mut ws,json!({"type":"response.done","response":{"id":id,"status":"completed","usage":{"input_tokens":10,"output_tokens":1}}})).await;
            }
            assert_eq!(client.next().await, BrainEvent::Finished);
            assert_eq!(meter.known_micro_usd(), index * unit_cost);
        }
        assert_eq!(client.brain.usage().input_tokens, 20);
        client
            .input
            .unbounded_send(BrainInput::Text("blocked".into()))
            .unwrap();
        assert!(matches!(
            timeout(WAIT, client.events.next()).await.unwrap(),
            Some(Err(ModelError::Unavailable(_)))
        ));
        assert!(!matches!(ws.next().await,Some(Ok(frame)) if frame.is_text()));
    }
}

async fn gemini_with_early_turn_complete() -> (Client, Socket) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let models = models(
        &listener,
        "gemini",
        "gemini-live",
        "",
        "model='gemini-4-live'\napi_key_env='CARGO_PKG_NAME'",
        r#"brain="peer""#,
        &SessionMeter::new(None),
    );
    let mut client = Client::open(models, context(ExecutionMode::Standard));
    let mut ws = accept(
        &listener,
        "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent",
        Some("google"),
    )
    .await;
    assert_eq!(
        read(&mut ws).await["setup"]["model"],
        "models/gemini-4-live"
    );
    send(&mut ws, json!({"setupComplete":{}})).await;
    assert!(matches!(
        client.next().await,
        BrainEvent::EpochStarted { .. }
    ));
    client
        .input
        .unbounded_send(BrainInput::Text("go".into()))
        .unwrap();
    assert_eq!(read(&mut ws).await["realtimeInput"]["text"], "go");
    send(
        &mut ws,
        json!({"toolCall":{"functionCalls":[{"id":"first","name":"inspect","args":{}}]}}),
    )
    .await;
    send(&mut ws, json!({"serverContent":{"turnComplete":true}})).await;
    assert!(matches!(
        client.next().await,
        BrainEvent::Update { envelope, .. } if envelope.command_id == "first"
    ));

    // A pong confirms the client processed turnComplete before we answer or drop input.
    ws.send(Message::Ping(Default::default())).await.unwrap();
    assert!(matches!(
        timeout(WAIT, ws.next()).await.unwrap(),
        Some(Ok(Message::Pong(_)))
    ));
    let early = futures::poll!(client.events.next());
    assert!(
        early.is_pending(),
        "unexpected event before tool result: {early:?}"
    );
    (client, ws)
}

#[tokio::test]
async fn gemini_early_turn_complete_keeps_audio_and_the_next_tool_in_the_same_turn() {
    async fn answer(client: &Client, ws: &mut Socket, id: &str) {
        client
            .input
            .unbounded_send(BrainInput::ToolResult {
                command_id: id.into(),
                result: ResultMsg::Planned {
                    observation_id: 8,
                    preview: None,
                },
            })
            .unwrap();
        assert_eq!(
            read(ws).await["toolResponse"]["functionResponses"][0]["id"],
            id
        );
    }

    let (mut client, mut ws) = gemini_with_early_turn_complete().await;
    answer(&client, &mut ws, "first").await;
    send(
        &mut ws,
        json!({"serverContent":{"modelTurn":{"parts":[
            {"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AQD//w=="}}
        ]}}}),
    )
    .await;
    send(
        &mut ws,
        json!({"toolCall":{"functionCalls":[{"id":"second","name":"inspect","args":{}}]}}),
    )
    .await;
    assert_eq!(client.next().await, BrainEvent::Audio(vec![1, -1]));
    assert!(matches!(
        client.next().await,
        BrainEvent::Update { envelope, .. } if envelope.command_id == "second"
    ));
    answer(&client, &mut ws, "second").await;
    send(&mut ws, json!({"serverContent":{"turnComplete":true}})).await;
    assert_eq!(client.next().await, BrainEvent::Finished);
    client.input.close_channel();
    assert!(timeout(WAIT, client.events.next()).await.unwrap().is_none());
}

#[tokio::test]
async fn gemini_early_turn_complete_finishes_on_eof_with_an_unanswered_tool() {
    let (mut client, mut ws) = gemini_with_early_turn_complete().await;
    drop(client.input);
    assert!(matches!(
        timeout(WAIT, client.events.next()).await.unwrap(),
        Some(Ok(BrainEvent::Finished))
    ));
    assert!(timeout(WAIT, client.events.next()).await.unwrap().is_none());
    assert!(matches!(
        timeout(WAIT, ws.next()).await.unwrap(),
        Some(Ok(Message::Close(_)))
    ));
}

#[tokio::test]
async fn image_is_a_conversation_item_without_pcm_and_microphone_keeps_its_rate_across_packets() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut client, mut ws) = Client::standard(&listener).await;
    client
        .input
        .unbounded_send(BrainInput::Text("inspect".into()))
        .unwrap();
    client
        .input
        .unbounded_send(BrainInput::Observation {
            scene_revision: 4,
            observation: Observation {
                observation_id: 19,
                captured_at: Instant::now(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 32,
                    height: 32,
                },
                frame: Arc::new(image::RgbaImage::new(32, 32)),
                monitors: vec![],
                active_window: None,
                pointer: None,
            },
        })
        .unwrap();
    assert_eq!(read(&mut ws).await["item"]["content"][0]["text"], "inspect");
    let image = read(&mut ws).await;
    assert_eq!(image["type"], "conversation.item.create");
    let content = &image["item"]["content"][0];
    assert_eq!(content["type"], "input_image");
    assert!(
        content["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/jpeg;base64,/9j/")
    );
    assert!(matches!(
        client.next().await,
        BrainEvent::FrameDelivery {
            delivery: FrameDelivery::Sent(19),
            ..
        }
    ));
    assert_eq!(read(&mut ws).await["type"], "response.create");
    send(
        &mut ws,
        json!({"type":"response.done","response":{"id":"text","status":"completed"}}),
    )
    .await;
    assert_eq!(client.next().await, BrainEvent::Finished);
    let mut bytes = Vec::new();
    for samples in [vec![1], vec![5, 10, 14]] {
        client
            .input
            .unbounded_send(BrainInput::Audio(samples))
            .unwrap();
        let audio = read(&mut ws).await;
        assert_eq!(audio["type"], "input_audio_buffer.append");
        bytes.extend(STANDARD.decode(audio["audio"].as_str().unwrap()).unwrap());
    }
    let expected: Vec<_> = [1i16, 3, 5, 10, 12, 14]
        .into_iter()
        .flat_map(i16::to_le_bytes)
        .collect();
    assert_eq!(bytes, expected);
    client.input.close_channel();
    assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.commit");
    assert_eq!(read(&mut ws).await["type"], "response.create");
    send(
        &mut ws,
        json!({"type":"response.output_audio.delta","delta":"AQD//w=="}),
    )
    .await;
    send(
        &mut ws,
        json!({"type":"response.output_audio_transcript.delta","delta":"ready"}),
    )
    .await;
    send(&mut ws,json!({"type":"response.done","response":{"id":"spoken","status":"completed","usage":{"input_tokens":9,"input_tokens_details":{"audio_tokens":4,"image_tokens":5}}}})).await;
    assert_eq!(client.next().await, BrainEvent::Audio(vec![1, -1]));
    assert_eq!(client.next().await, BrainEvent::TextDelta("ready".into()));
    assert_eq!(client.next().await, BrainEvent::Finished);
    assert!(timeout(WAIT, client.events.next()).await.unwrap().is_none());
    let usage = client.brain.usage();
    assert_eq!(
        (
            usage.images_sent,
            usage.audio_input_tokens,
            usage.image_input_tokens
        ),
        (1, 4, 5)
    );
}

#[tokio::test]
async fn interrupted_response_is_cancelled_once_and_late_payloads_cannot_run_tools() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut client, mut ws) = Client::standard(&listener).await;
    for packet in [
        json!({"type":"response.created","response":{"id":"old"}}),
        json!({"type":"response.function_call_arguments.done","response_id":"old","name":"inspect","call_id":"stale","arguments":"{}"}),
        json!({"type":"input_audio_buffer.speech_started"}),
        json!({"type":"input_audio_buffer.speech_started"}),
    ] {
        send(&mut ws, packet).await;
    }
    assert_eq!(
        read(&mut ws).await,
        json!({"type":"response.cancel","response_id":"old"})
    );
    assert_eq!(client.next().await, BrainEvent::Interrupted);
    client
        .input
        .unbounded_send(BrainInput::Audio(vec![1; 320]))
        .unwrap();
    assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.append");
    send(&mut ws, json!({"type":"input_audio_buffer.speech_stopped"})).await;
    assert_eq!(read(&mut ws).await["type"], "response.create");
    let cancelled = json!({"type":"response.done","response":{"id":"old","status":"cancelled","usage":{"input_tokens":4}}});
    for packet in [
        json!({"type":"response.created","response":{"id":"fresh"}}),
        json!({"type":"response.output_audio.delta","response_id":"old","delta":"not valid base64"}),
        json!({"type":"response.function_call_arguments.done","response_id":"old","name":"inspect","call_id":"stale","arguments":"{"}),
        cancelled.clone(),
        cancelled,
        json!({"type":"response.output_text.delta","response_id":"fresh","delta":"ok"}),
        json!({"type":"response.done","response":{"id":"fresh","status":"completed","usage":{"input_tokens":7}}}),
    ] {
        send(&mut ws, packet).await;
    }
    assert_eq!(client.next().await, BrainEvent::TextDelta("ok".into()));
    assert_eq!(client.next().await, BrainEvent::Finished);
    assert_eq!(client.brain.usage().input_tokens, 11);
}

#[tokio::test]
async fn standard_tool_batch_waits_for_success_returns_every_result_and_retries_together() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut client, mut ws) = Client::standard(&listener).await;
    let first = json!({"type":"function_call","name":"inspect","call_id":"a","arguments":"{}"});
    let bad = json!({"type":"function_call","name":"action_block","call_id":"b","arguments":r#"{"steps":[{"wait":{"ms":1}}]}"#});
    send(&mut ws,json!({"type":"response.done","response":{"id":"bad","status":"completed","output":[first,bad]}})).await;
    for (id, status) in [("a", "skipped"), ("b", "failed")] {
        let message = read(&mut ws).await;
        assert_eq!(message["item"]["call_id"], id);
        let feedback: Value =
            serde_json::from_str(message["item"]["output"].as_str().unwrap()).unwrap();
        assert_eq!(feedback["status"], status);
    }
    assert_eq!(read(&mut ws).await["type"], "response.create");
    assert_eq!(client.brain.usage().retries, 1);
    let corrected =
        json!({"type":"function_call","name":"wait","call_id":"b","arguments":r#"{"ms":1}"#});
    send(
        &mut ws,
        json!({"type":"response.created","response":{"id":"fixed"}}),
    )
    .await;
    send(&mut ws,json!({"type":"response.function_call_arguments.done","response_id":"fixed","name":"inspect","call_id":"a","arguments":"{}"})).await;
    send(&mut ws,json!({"type":"response.done","response":{"id":"fixed","status":"completed","output":[{"type":"function_call","call_id":"a"},corrected]}})).await;
    for (seq, id) in [(1, "a"), (2, "b")] {
        let BrainEvent::Update { envelope, .. } = client.next().await else {
            panic!("expected tool")
        };
        assert_eq!(envelope.seq, seq);
        assert_eq!(envelope.command_id, id);
        client
            .input
            .unbounded_send(BrainInput::ToolResult {
                command_id: id.into(),
                result: ResultMsg::Planned {
                    observation_id: 8,
                    preview: None,
                },
            })
            .unwrap();
        let answer = read(&mut ws).await;
        assert_eq!(answer["item"]["type"], "function_call_output");
        assert_eq!(answer["item"]["call_id"], id);
    }
    assert_eq!(read(&mut ws).await["type"], "response.create");
    send(
        &mut ws,
        json!({"type":"response.done","response":{"id":"final","status":"completed"}}),
    )
    .await;
    assert_eq!(client.next().await, BrainEvent::Finished);
}

#[tokio::test]
async fn realtime_peer_close_is_clean_only_after_turn_completion() {
    for completed in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut client, mut ws) = Client::standard(&listener).await;
        client
            .input
            .unbounded_send(BrainInput::Text("hello".into()))
            .unwrap();
        assert_eq!(read(&mut ws).await["type"], "conversation.item.create");
        assert_eq!(read(&mut ws).await["type"], "response.create");
        if completed {
            send(
                &mut ws,
                json!({"type":"response.done","response":{"id":"one","status":"completed"}}),
            )
            .await;
            assert_eq!(client.next().await, BrainEvent::Finished);
        }
        ws.close(None).await.unwrap();
        if !completed {
            assert!(matches!(timeout(WAIT, client.events.next()).await.unwrap(),
                Some(Err(ModelError::Transport(message))) if message == "WebSocket closed before turn completed"));
        }
        assert!(timeout(WAIT, client.events.next()).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn standalone_realtime_speech_commits_once_without_creating_a_model_response() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let models = models(
        &listener,
        "openai",
        "openai-realtime",
        "/v1",
        r#"model="transcribe""#,
        r#"speech="peer""#,
        &SessionMeter::new(None),
    );
    let input = stream::iter([vec![5, 10]]).boxed();
    let events = models.speech.open(context(ExecutionMode::Standard), input);
    let server = async {
        let mut ws = accept(&listener, "/v1/realtime?intent=transcription", None).await;
        let session = configure(&mut ws).await;
        assert_eq!(session["type"], "transcription");
        assert_eq!(
            session["audio"]["input"]["turn_detection"],
            json!({"type":"server_vad"})
        );
        assert_eq!(
            session["audio"]["input"]["transcription"]["model"],
            "transcribe"
        );
        assert!(session.get("tools").is_none());
        assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.append");
        assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.commit");
        send(
            &mut ws,
            json!({"type":"conversation.item.input_audio_transcription.delta","delta":"go"}),
        )
        .await;
        send(&mut ws,json!({"type":"conversation.item.input_audio_transcription.completed","transcript":"go now"})).await;
        assert!(
            timeout(WAIT, ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .is_close()
        );
    };
    let (events, ()) = tokio::join!(events.try_collect::<Vec<_>>(), server);
    assert_eq!(
        events.unwrap(),
        [
            SpeechEvent::SpeechStarted,
            SpeechEvent::Partial("go".into()),
            SpeechEvent::Final("go now".into()),
            SpeechEvent::SpeechEnded
        ]
    );
}
