//! Exercise the Live wire protocol with the real adapter and a loopback server.
#[path = "control_support.rs"]
pub mod support;

use std::{sync::Arc, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use deskdive::{
    control::{
        Action, ControlHandle, ResultMsg, SessionEvent, SessionState, Update, start_control,
    },
    desktop::{MouseButton, NormPoint, Rect},
    models::{
        Brain, BrainEvent, BrainInput, Ctx, ModelBundle, ModelCapabilities, ModelError,
        NoopDecider, ProfileConfig, Target, aggregate, brain, speech,
    },
};
use futures::{
    SinkExt, StreamExt,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    time::{Instant, timeout},
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

type Socket = WebSocketStream<TcpStream>;

async fn receive(socket: &mut Socket) -> Value {
    loop {
        let message = timeout(Duration::from_secs(15), socket.next())
            .await
            .expect("no response from Live adapter")
            .unwrap()
            .unwrap();
        if message.is_ping() {
            socket.flush().await.unwrap();
            continue;
        }
        return serde_json::from_slice(&message.into_data()).unwrap();
    }
}

async fn send(socket: &mut Socket, value: Value) {
    socket.send(Message::text(value.to_string())).await.unwrap();
}

async fn adapter() -> (TcpListener, Arc<dyn Brain>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let profile = ProfileConfig {
        adapter: "gemini-live".into(),
        model: Some("fixture".into()),
        api_key_env: None,
        endpoint: Some(format!("ws://{}", listener.local_addr().unwrap())),
        thinking: None,
        reasoning_effort: None,
        cache: None,
    };
    let brain = brain::build(&profile, Some("fixture")).unwrap();

    (listener, brain)
}

async fn live_setup(listener: &TcpListener) -> (Socket, Value) {
    let (stream, _) = timeout(Duration::from_secs(3), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut socket = accept_async(stream).await.unwrap();
    let setup = receive(&mut socket).await["setup"].take();
    send(&mut socket, json!({"setupComplete":{}})).await;

    (socket, setup)
}

async fn handshake(listener: &TcpListener) -> (Socket, Value) {
    let (socket, mut setup) = live_setup(listener).await;
    (socket, setup["tools"][0]["functionDeclarations"].take())
}

fn live_context(session_id: &str) -> Ctx {
    Ctx {
        budget: None,
        execution_mode: Default::default(),
        command_origin: None,
        memory: Default::default(),
        session_id: session_id.into(),
        generation_id: 1,
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation_token: Default::default(),
    }
}

struct Live {
    socket: Socket,
    input: UnboundedSender<BrainInput>,
    events: UnboundedReceiver<Result<BrainEvent, ModelError>>,
    declarations: Value,
}

impl Live {
    async fn open() -> Self {
        Self::open_with_context(live_context("test")).await.0
    }

    async fn open_with_context(ctx: Ctx) -> (Self, TcpListener) {
        let (listener, brain) = adapter().await;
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
        let (socket, declarations) = handshake(&listener).await;
        (
            Self {
                socket,
                input,
                events,
                declarations,
            },
            listener,
        )
    }

    async fn call(&mut self, id: &str, name: &str, args: Value) {
        send(
            &mut self.socket,
            json!({"toolCall":{"functionCalls":[{"id":id,"name":name,"args":args}]}}),
        )
        .await;
    }

    async fn rejected(&mut self, name: &str, args: Value, reason: &str) {
        self.call("retry", name, args).await;
        let reply = receive(&mut self.socket).await;
        let response = &reply["toolResponse"]["functionResponses"][0];
        assert_eq!(response["id"], "retry");
        assert_eq!(response["name"], name);
        let error = response["response"]["error"].as_str().unwrap();
        assert!(error.contains(reason), "{error}");
        assert!(!error.contains("PRIVATE"));
    }

    async fn accepted(&mut self, name: &str, args: Value, seq: u64) -> Update {
        self.call("retry", name, args).await;
        let BrainEvent::Update { envelope, update } = self.events.next().await.unwrap().unwrap()
        else {
            panic!("expected a corrected tool call");
        };
        assert_eq!(envelope.command_id, "retry");
        assert_eq!(envelope.seq, seq);
        self.input
            .unbounded_send(BrainInput::ToolResult {
                command_id: envelope.command_id,
                result: ResultMsg::Failed("fixture".into()),
            })
            .unwrap();
        let reply = receive(&mut self.socket).await;
        let response = &reply["toolResponse"]["functionResponses"][0];
        assert_eq!(response["id"], "retry");
        assert_eq!(response["name"], name);
        assert_eq!(response["response"]["result"]["status"], "failed");
        update
    }
}

#[tokio::test]
async fn live_rejects_out_of_range_click_then_runs_a_correction_on_the_same_socket() {
    let mut live = Live::open().await;
    live.rejected(
        "click",
        json!({"target":{"point":{"x":925,"y":20}}}),
        "[0,1]",
    )
    .await;
    assert_eq!(
        live.accepted(
            "click",
            json!({"target":{"point":{"x":0.925,"y":0.02}},"count":1.0}),
            1
        )
        .await,
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x: 0.925, y: 0.02 }),
            button: MouseButton::Left,
            count: 1,
        })
    );
    send(
        &mut live.socket,
        json!({"serverContent":{"turnComplete":true}}),
    )
    .await;
    assert_eq!(
        live.events.next().await.unwrap().unwrap(),
        BrainEvent::Finished
    );
}

#[tokio::test]
async fn live_accepts_exact_integral_numbers_and_unambiguous_queries() {
    let mut live = Live::open().await;
    assert_eq!(
        live.accepted(
            "box",
            json!({"bounds":{"x":-5.0,"y":0,"width":8.0,"height":1}}),
            1
        )
        .await,
        Update::Ready(Action::Box {
            bounds: Rect {
                x: -5,
                y: 0,
                width: 8,
                height: 1
            }
        })
    );
    assert_eq!(
        live.accepted("scroll", json!({"target":"Confirm","delta":-2.0}), 2)
            .await,
        Update::Ready(Action::Scroll {
            target: Target::Query("Confirm".into()),
            delta: -2
        })
    );
    assert_eq!(
        live.accepted("wait", json!({"ms":10.0}), 3).await,
        Update::Ready(Action::Wait(Duration::from_millis(10)))
    );
    assert_eq!(
        live.accepted(
            "click",
            json!({"target":{"query":"Ok"},"button":null,"count":null}),
            4
        )
        .await,
        Update::Ready(Action::Click {
            target: Target::Query("Ok".into()),
            button: MouseButton::Left,
            count: 1,
        })
    );
    assert_eq!(
        live.accepted("inspect", json!({"target":null}), 5).await,
        Update::Ready(Action::Inspect {
            target: None,
            region: None
        })
    );
}

#[tokio::test]
async fn live_declares_normalized_points_pixel_bounds_and_integer_constraints() {
    let live = Live::open().await;
    let properties = |name: &str| {
        &live
            .declarations
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap()["parameters"]["properties"]
    };
    let click = properties("click");
    assert_eq!(click["count"]["minimum"], 1);
    assert_eq!(click["count"]["maximum"], 255);
    assert!(click["target"].get("minProperties").is_none());
    assert!(click["target"].get("maxProperties").is_none());
    let point = &click["target"]["properties"]["point"];
    for axis in ["x", "y"] {
        assert_eq!(point["properties"][axis]["minimum"], 0);
        assert_eq!(point["properties"][axis]["maximum"], 1);
    }
    assert_eq!(point, &properties("circle")["center"]);
    assert_eq!(
        properties("box")["bounds"]["properties"]["width"]["minimum"],
        1
    );
    assert_eq!(properties("wait")["ms"]["minimum"], 0);
    assert!(properties("key")["chord"].get("minItems").is_none());
    assert!(
        properties("semantic_action")["intent"]
            .get("minLength")
            .is_none()
    );
    assert_eq!(properties("semantic_action")["target"]["type"], "string");
}

#[tokio::test]
async fn live_only_counts_consecutive_bad_calls_and_stops_before_the_third_correction() {
    let mut live = Live::open().await;
    live.rejected("key", json!({"chord":"Alt+F4"}), "array")
        .await;
    live.rejected("click", json!({"target":{"x":0,"y":1}}), "point")
        .await;
    assert_eq!(
        live.accepted("key", json!({"chord":["Alt","F4"]}), 1).await,
        Update::Ready(Action::Key {
            chord: vec!["Alt".into(), "F4".into()]
        })
    );
    for _ in 0..2 {
        live.rejected("click", json!({"target":"button","count":0}), "[1,255]")
            .await;
    }
    live.call("retry", "click", json!({"target":"button","count":0}))
        .await;
    assert!(
        matches!(live.events.next().await, Some(Err(ModelError::Protocol(reason)))
        if reason.contains("3 consecutive"))
    );
    assert!(!matches!(live.socket.next().await, Some(Ok(frame)) if frame.is_text()));
    assert!(live.events.next().await.is_none());
}

#[tokio::test]
async fn spending_limit_blocks_gemini_text_audio_and_encoded_video() {
    use deskdive::desktop::DesktopBackend;
    let frame = support::Harness::default()
        .observe(Default::default())
        .await
        .unwrap();
    for input in [
        BrainInput::Text("hello".into()),
        BrainInput::Audio(vec![1, -1]),
        BrainInput::Observation {
            observation: frame,
            scene_revision: 1,
        },
    ] {
        let mut ctx = live_context("budget");
        ctx.budget = Some(deskdive::models::BudgetGuard::new(|| true));
        let (mut live, _listener) = Live::open_with_context(ctx).await;
        live.input.unbounded_send(input).unwrap();
        let packet = timeout(Duration::from_secs(3), live.socket.next())
            .await
            .unwrap();
        assert!(!matches!(packet, Some(Ok(frame)) if frame.is_text()));
        assert!(
            matches!(live.events.next().await, Some(Err(ModelError::Unavailable(message))) if message == "Session spending limit reached")
        );
    }
}

#[tokio::test]
async fn spending_limit_stops_gemini_results_and_schema_feedback() {
    use std::sync::atomic::{AtomicBool, Ordering};

    for correction in [false, true] {
        let spent = Arc::new(AtomicBool::new(false));
        let meter = spent.clone();
        let mut ctx = live_context("budget");
        ctx.budget = Some(deskdive::models::BudgetGuard::new(move || {
            meter.load(Ordering::SeqCst)
        }));
        let (mut live, _listener) = Live::open_with_context(ctx).await;
        if correction {
            spent.store(true, Ordering::SeqCst);
            live.call("invalid", "click", json!({"target":"button","count":0}))
                .await;
        } else {
            live.call("check", "inspect", json!({})).await;
            assert!(matches!(
                live.events.next().await,
                Some(Ok(BrainEvent::Update { .. }))
            ));
            spent.store(true, Ordering::SeqCst);
            live.input
                .unbounded_send(BrainInput::ToolResult {
                    command_id: "check".into(),
                    result: ResultMsg::Planned {
                        observation_id: 3,
                        preview: None,
                    },
                })
                .unwrap();
        }
        let packet = timeout(Duration::from_secs(3), live.socket.next())
            .await
            .unwrap();
        assert!(!matches!(packet, Some(Ok(frame)) if frame.is_text()));
        assert!(
            matches!(live.events.next().await, Some(Err(ModelError::Unavailable(message))) if message == "Session spending limit reached")
        );
    }
}

#[tokio::test]
async fn live_rejects_the_whole_malformed_batch_and_reserves_no_ids() {
    let mut live = Live::open().await;
    send(
        &mut live.socket,
        json!({"toolCall":{"functionCalls":[
            {"id":"retry","name":"text","args":{"text":"must not run"}},
            {"id":"bad","name":"drag","args":{"from":"handle","to":{"point":{"x":1,"y":1.01}}}}
        ]}}),
    )
    .await;
    let reply = receive(&mut live.socket).await;
    let responses = reply["toolResponse"]["functionResponses"]
        .as_array()
        .unwrap();
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["id"], "retry");
    assert!(
        responses[0]["response"]["error"]
            .as_str()
            .unwrap()
            .contains("Skipped")
    );
    assert_eq!(responses[1]["id"], "bad");
    assert!(
        responses[1]["response"]["error"]
            .as_str()
            .unwrap()
            .contains("to.point.y")
    );
    send(
        &mut live.socket,
        json!({"toolCallCancellation":{"ids":["bad","retry"]}}),
    )
    .await;
    assert_eq!(
        live.accepted("inspect", json!({}), 1).await,
        Update::Ready(Action::Inspect {
            target: None,
            region: None
        })
    );
}

#[tokio::test]
async fn live_duplicate_ids_still_fail_closed_before_any_update() {
    let mut live = Live::open().await;
    send(
        &mut live.socket,
        json!({"toolCall":{"functionCalls":[
            {"id":"one","name":"clear"},{"id":"one","name":"stop"}
        ]}}),
    )
    .await;
    assert!(
        matches!(live.events.next().await, Some(Err(ModelError::Protocol(reason)))
        if reason.contains("Duplicate"))
    );
}

#[tokio::test]
async fn malformed_arguments_point_to_the_field_and_never_consume_a_sequence_number() {
    let mut live = Live::open().await;
    let cases = [
        ("move", json!({"target":"  "}), "query"),
        (
            "move",
            json!({"target":{"point":{"x":-0.01,"y":0}}}),
            "target.point.x",
        ),
        (
            "click",
            json!({"target":{"query":"ok","point":{"x":1,"y":1}}}),
            "exactly one",
        ),
        ("click", json!({"target":"ok","button":"PRIVATE"}), "button"),
        (
            "click",
            json!({"target":"ok","button":{"left":null}}),
            "button",
        ),
        ("click", json!({"target":"ok","count":256}), "[1,255]"),
        ("click", json!({"target":"ok","count":1.5}), "count"),
        (
            "scroll",
            json!({"target":"ok","delta":2147483648_i64}),
            "delta",
        ),
        ("key", json!({"chord":["Alt","  "]}), "chord"),
        ("key", json!({"chord":[]}), "chord"),
        ("wait", json!({"ms":-1}), "ms"),
        ("wait", json!({"ms":0.01}), "ms"),
        ("wait", json!({"ms":"123"}), "ms"),
        (
            "circle",
            json!({"center":{"x":0,"y":0},"radius_px":0}),
            "radius_px",
        ),
        (
            "box",
            json!({"bounds":{"x":-1,"y":0,"width":0,"height":2}}),
            "width",
        ),
        (
            "box",
            json!({"bounds":{"x":0.3,"y":0,"width":1,"height":2}}),
            "bounds.x",
        ),
        (
            "arrow",
            json!({"from":{"x":0,"y":1},"to":{"x":0,"y":2}}),
            "to.y",
        ),
        (
            "label",
            json!({"at":{"x":"PRIVATE","y":0},"text":"PRIVATE"}),
            "at.x",
        ),
        (
            "semantic_action",
            json!({"intent":"focus_window","target":"PRIVATE"}),
            "expected_effect",
        ),
        (
            "semantic_action",
            json!({"intent":"focus_window","target":{"query":"PRIVATE"},"expected_effect":"focused"}),
            "target",
        ),
        ("text", json!(["PRIVATE"]), "object"),
        ("unknown", json!({}), "declared"),
    ];
    for (i, (name, args, hint)) in cases.into_iter().enumerate() {
        live.rejected(name, args, hint).await;
        assert_eq!(
            live.accepted("clear", json!({}), i as u64 + 1).await,
            Update::Ready(Action::Clear)
        );
    }
}

#[tokio::test]
async fn rejected_tool_warnings_include_field_diagnostics_without_private_payloads() {
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let mut live = Live::open().await;
    live.rejected(
        "label",
        json!({
            "at":{"x":900,"y":0.5},
            "text":"PRIVATE label",
            "PRIVATE key":{"data":"QUJD".repeat(4096)}
        }),
        "at.x",
    )
    .await;
    live.rejected(
        "click",
        json!({
            "target":{"query":"PRIVATE query"},
            "button":"PRIVATE value"
        }),
        "button",
    )
    .await;

    let output = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(!output.contains("PRIVATE") && !output.contains("QUJD"));
    assert!(
        output.contains("WARN") && output.contains("tool=\"label\""),
        "{output:?}"
    );
    assert!(output.contains("reason=") && output.contains("at.x"));
    assert!(output.contains("args=") && output.contains("900"));
    assert!(output.contains("button must be left"));
}

async fn duplex() -> (Arc<support::Harness>, ControlHandle, Socket) {
    let (listener, brain) = adapter().await;
    let io = Arc::new(support::Harness::default());
    let passthrough = ProfileConfig {
        adapter: "passthrough".into(),
        model: None,
        api_key_env: None,
        endpoint: None,
        thinking: None,
        reasoning_effort: None,
        cache: None,
    };
    let control = start_control(
        support::config(),
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain,
            speech: speech::build(&passthrough, None).unwrap(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: ModelCapabilities {
                speech_input: true,
                brain_audio_input: true,
                ..Default::default()
            },
        },
    )
    .await
    .unwrap();
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![2_048; 4_800]).unwrap();
    let (mut socket, _) = handshake(&listener).await;
    assert!(receive(&mut socket).await["realtimeInput"]["audio"].is_object());
    assert!(receive(&mut socket).await["realtimeInput"]["video"].is_object());
    (io, control, socket)
}

async fn pcm(io: &support::Harness, socket: &mut Socket, sample: i16) {
    io.microphones.lock().unwrap()[0]
        .unbounded_send(vec![sample])
        .unwrap();
    assert_eq!(
        receive(socket).await["realtimeInput"]["audio"]["data"],
        STANDARD.encode(sample.to_le_bytes())
    );
}

#[tokio::test]
async fn duplex_correction_requires_local_confirm_then_barge_in_keeps_the_same_socket() {
    let (io, control, mut socket) = duplex().await;
    let mut events = control.events().await.unwrap();

    send(
        &mut socket,
        json!({"toolCall":{"functionCalls":[{
            "id":"bad","name":"click","args":{"target":{"point":{"x":600,"y":800}}}
        }]}}),
    )
    .await;
    assert!(
        receive(&mut socket).await["toolResponse"]["functionResponses"][0]["response"]["error"]
            .is_string()
    );
    send(
        &mut socket,
        json!({"toolCall":{"functionCalls":[{
            "id":"corrected","name":"click","args":{"target":"Delete"}
        }]}}),
    )
    .await;
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap(),
        SessionEvent::State(SessionState::Reviewing)
    ));
    let review = control.status().await.unwrap().review_id.unwrap();
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(click_confirm(&io, &control, review + 1).await.is_err());
    assert!(io.applied.lock().unwrap().is_empty());
    click_confirm(&io, &control, review).await.unwrap();
    let answer = receive(&mut socket).await;
    let response = &answer["toolResponse"]["functionResponses"][0];
    assert_eq!(response["id"], "corrected");
    assert_eq!(response["response"]["result"]["status"], "verified");
    assert_eq!(io.applied.lock().unwrap().len(), 1);

    let before = control.status().await.unwrap();
    let mut events = control.events().await.unwrap();
    pcm(&io, &mut socket, 10).await;
    send(&mut socket, json!({"serverContent":{"interrupted":true}})).await;
    // The interrupted reply can still end after the next utterance has begun.
    send(&mut socket, json!({"serverContent":{"turnComplete":true}})).await;
    send(
        &mut socket,
        json!({"serverContent":{"outputTranscription":{"text":"new turn"}}}),
    )
    .await;
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap(),
        SessionEvent::Text(text) if text == "new turn"
    ));
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Running);
    assert!(after.generation_id > before.generation_id);
    assert_eq!(after.observation_id, None);
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    pcm(&io, &mut socket, 11).await;
    send(
        &mut socket,
        json!({"toolCall":{"functionCalls":[{"id":"next","name":"inspect"}]}}),
    )
    .await;
    let response = receive(&mut socket).await;
    let call = &response["toolResponse"]["functionResponses"][0];
    assert_eq!(call["id"], "next");
    assert_eq!(call["response"]["result"]["status"], "executed");
    control.stop().await.unwrap();
}

#[tokio::test]
async fn live_withdrawal_during_review_prevents_execution_on_confirm() {
    let (io, control, mut socket) = duplex().await;
    let mut events = control.events().await.unwrap();
    send(
        &mut socket,
        json!({"toolCall":{"functionCalls":[
            {"id":"review","name":"key","args":{"chord":["Delete"]}}
        ]}}),
    )
    .await;
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap(),
        SessionEvent::State(SessionState::Reviewing)
    ));
    let id = control.status().await.unwrap().review_id.unwrap();
    send(
        &mut socket,
        json!({"toolCallCancellation":{"ids":["review"]}}),
    )
    .await;
    // A diagnostic response proves the adapter read the preceding cancellation.
    send(
        &mut socket,
        json!({"toolCall":{"functionCalls":[
            {"id":"bad","name":"click","args":{}}
        ]}}),
    )
    .await;
    assert_eq!(
        receive(&mut socket).await["toolResponse"]["functionResponses"][0]["id"],
        "bad"
    );
    assert_eq!(control.status().await.unwrap().review_id, Some(id));
    let captures = io.captures.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        click_confirm(&io, &control, id).await.unwrap(),
        ResultMsg::Failed("Tool call cancelled before confirmation".into())
    );
    assert_eq!(
        io.captures.load(std::sync::atomic::Ordering::Relaxed),
        captures
    );
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(io.applied.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

#[tokio::test]
async fn live_replacement_turn_gets_a_fresh_deadline_for_the_same_mic_and_socket() {
    let (io, control, mut socket) = duplex().await;
    let mut events = control.events().await.unwrap();
    let limit = support::config().model_timeout;
    tokio::time::pause();
    tokio::time::advance(limit - Duration::from_secs(5)).await;
    tokio::time::resume();
    pcm(&io, &mut socket, 101).await;
    send(&mut socket, json!({"serverContent":{"interrupted":true}})).await;
    send(
        &mut socket,
        json!({"serverContent":{"outputTranscription":{"text":"next"}}}),
    )
    .await;
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap(),
        SessionEvent::Text(s) if s == "next"
    ));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    tokio::task::yield_now().await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    pcm(&io, &mut socket, 102).await;
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    tokio::time::pause();
    tokio::time::advance(limit).await;
    assert!(
        matches!(events.recv().await.unwrap(), SessionEvent::Error(s) if s == ModelError::DeadlineExceeded.to_string())
    );
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
}

async fn block_action(io: &support::Harness, socket: &mut Socket) {
    send(
        socket,
        json!({"toolCall":{"functionCalls":[
            {"id":"job","name":"text","args":{"text":"slow"}}
        ]}}),
    )
    .await;
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&"holding") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    send(
        socket,
        json!({"serverContent":{"outputTranscription":{"text":"queued"}}}),
    )
    .await;
}

#[tokio::test]
async fn withdrawing_an_active_tool_keeps_its_queued_sibling_and_allows_rotation() {
    let (listener, io, handle) = routed_live().await;
    handle.command("abandoned request".into()).await.unwrap();
    let (mut ws, _) = handshake(&listener).await;
    assert!(receive(&mut ws).await["realtimeInput"]["text"].is_string());
    assert!(receive(&mut ws).await["realtimeInput"]["video"].is_object());
    send(
        &mut ws,
        json!({"toolCall":{"functionCalls":[
            {"id":"a","name":"text","args":{"text":"slow"}},
            {"id":"b","name":"inspect","args":{}}
        ]}}),
    )
    .await;
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&"holding") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    send(&mut ws, json!({"toolCallCancellation":{"ids":["a"]}})).await;
    let reply = receive(&mut ws).await;
    let result = &reply["toolResponse"]["functionResponses"][0];
    assert_eq!(result["id"], "b", "{reply}");
    assert_eq!(result["response"]["result"]["status"], "executed");
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.applied.lock().unwrap().is_empty());
    send(
        &mut ws,
        json!({"serverContent":{"turnComplete":true},"usageMetadata":{"promptTokenCount":96000}}),
    )
    .await;
    wait_listening(&handle).await;
    let (_next, setup) = live_setup(&listener).await;
    assert!(!setup.to_string().contains("abandoned request"));
    handle.stop().await.unwrap();
}

#[tokio::test]
async fn live_tool_cancellation_preempts_a_blocked_job_without_answering_the_cancelled_id() {
    let (io, control, mut socket) = duplex().await;
    let mut events = control.events().await.unwrap();
    block_action(&io, &mut socket).await;
    send(&mut socket, json!({"toolCallCancellation":{"ids":["job"]}})).await;
    send(
        &mut socket,
        json!({"toolCall":{"functionCalls":[{"id":"next","name":"inspect"}]}}),
    )
    .await;
    let response = receive(&mut socket).await;
    let call = &response["toolResponse"]["functionResponses"][0];
    assert_eq!(call["id"], "next");
    assert_eq!(call["response"]["result"]["status"], "executed");
    assert!(matches!(events.try_recv(), Ok(SessionEvent::Text(text)) if text == "queued"));
    assert!(events.try_recv().is_err());
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_protocol_error_behind_queued_output_preempts_a_blocked_job() {
    let (io, control, mut socket) = duplex().await;
    let mut events = control.events().await.unwrap();
    block_action(&io, &mut socket).await;
    send(&mut socket, json!({"toolCall":{"functionCalls":[]}})).await;
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap(),
        SessionEvent::Error(s) if s.contains("nonempty functionCalls")
    ));
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn aggregate_distinguishes_typed_withdrawal_from_ordinary_cancellation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = aggregate::build(
        &ProfileConfig {
            adapter: "aggregate".into(),
            model: None,
            api_key_env: None,
            endpoint: Some(format!("ws://{}", listener.local_addr().unwrap())),
            thinking: None,
            reasoning_effort: None,
            cache: None,
        },
        Some("fixture"),
    )
    .unwrap();
    let io = Arc::new(support::Harness::default());
    let control = start_control(support::config(), io.clone(), io.clone(), None, gateway)
        .await
        .unwrap();
    control.command("go".into()).await.unwrap();
    let (stream, _) = timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut socket = accept_async(stream).await.unwrap();
    assert_eq!(receive(&mut socket).await["input"]["type"], "text");
    assert_eq!(receive(&mut socket).await["input"]["type"], "observation");
    let mut events = control.events().await.unwrap();
    let header = support::envelope(&control.status().await.unwrap());
    send(
        &mut socket,
        json!({
            "type":"update", "envelope":header,
            "update":Update::Ready(Action::Text("slow".into()))
        }),
    )
    .await;
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&"holding") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let token = io.tokens.lock().unwrap()[0].clone();
    send(
        &mut socket,
        json!({
            "type":"tool_withdrawn", "command_id":header.command_id, "turn_id":1,
        }),
    )
    .await;
    timeout(Duration::from_secs(2), token.cancelled())
        .await
        .unwrap();
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    // A targeted withdrawal leaves the original generation and scene intact.
    let cancel = header;
    send(
        &mut socket,
        json!({
            "type":"update", "envelope":cancel,
            "update":Update::Cancelled("abort".into())
        }),
    )
    .await;
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap(),
        SessionEvent::State(SessionState::Paused)
    ));
}

#[tokio::test]
async fn live_declarations_omit_additional_properties_unsupported_by_gemini() {
    fn contains_key(value: &Value, key: &str) -> bool {
        match value {
            Value::Object(map) => {
                map.contains_key(key) || map.values().any(|entry| contains_key(entry, key))
            }
            Value::Array(items) => items.iter().any(|entry| contains_key(entry, key)),
            _ => false,
        }
    }
    let live = Live::open().await;
    assert!(!contains_key(&live.declarations, "additionalProperties"));
    let tools = live.declarations.as_array().unwrap();
    let inspect = tools.iter().find(|tool| tool["name"] == "inspect").unwrap();
    assert_eq!(
        inspect["parameters"]["properties"]["region"]["type"],
        "object"
    );
}

#[tokio::test]
async fn live_scroll_requires_whole_nonzero_wheel_ticks_in_range() {
    let mut live = Live::open().await;
    let tools = live.declarations.as_array().unwrap();
    assert!(tools.iter().all(|t| {
        t["parameters"]["properties"]
            .get("finish_on_success")
            .is_none()
    }));
    let scroll = tools.iter().find(|t| t["name"] == "scroll").unwrap();
    assert_eq!(
        scroll["parameters"]["properties"]["delta"],
        json!({"type":"integer","minimum":-20,"maximum":20})
    );
    let args = |delta: Value| json!({"target":"Page","delta":delta});
    // Successful calls reset the consecutive malformed-call limit.
    for (seq, bad, good, expected) in [
        (1, vec![json!(0), json!(-21)], json!(-20), -20),
        (2, vec![json!(21), json!(2147483648_i64)], json!(20), 20),
        (3, vec![json!(1.5)], json!(-2.0), -2),
    ] {
        for delta in bad {
            live.rejected("scroll", args(delta), "delta").await;
        }
        assert!(
            matches!(live.accepted("scroll",args(good),seq).await,Update::Ready(Action::Scroll{delta,..}) if delta==expected)
        );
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
async fn guide_restricts_live_tools_and_accounts_for_terminal_usage() {
    let (listener, brain) = adapter().await;
    let (_input, rx) = unbounded();
    let ctx = Ctx {
        budget: None,
        execution_mode: deskdive::control::ExecutionMode::Guide,
        command_origin: None,
        memory: Default::default(),
        session_id: "guide".into(),
        generation_id: 1,
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation_token: Default::default(),
    };
    let mut events = brain.open(ctx, rx.boxed());
    let server = async {
        let (mut ws, tools) = handshake(&listener).await;
        let names: Vec<_> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(
            names.contains(&"observe") && names.contains(&"annotate") && !names.contains(&"click")
        );
        send(
            &mut ws,
            json!({"toolCall":{"functionCalls":[{"id":"x","name":"text","args":{"text":"no"}}]}}),
        )
        .await;
        assert!(
            receive(&mut ws).await["toolResponse"]["functionResponses"][0]["response"]["error"]
                .is_string()
        );
        send(&mut ws,json!({"serverContent":{"turnComplete":true},"usageMetadata":{"promptTokenCount":11,"promptTokensDetails":[{"modality":"AUDIO","tokenCount":4},{"modality":"IMAGE","tokenCount":7}],"responseTokenCount":5,"responseTokensDetails":[{"modality":"AUDIO","tokenCount":5}]}})).await;
    };
    let client = async {
        assert!(matches!(
            events.next().await.unwrap().unwrap(),
            BrainEvent::EpochStarted { .. }
        ));
        assert_eq!(events.next().await.unwrap().unwrap(), BrainEvent::Finished);
    };
    tokio::join!(server, client);
    let usage = brain.usage();
    assert_eq!(usage.retries, 1);
    assert_eq!(
        (
            usage.input_tokens,
            usage.audio_input_tokens,
            usage.image_input_tokens,
            usage.audio_output_tokens
        ),
        (11, 4, 7, 5)
    );
}

#[tokio::test]
async fn live_compaction_offers_rotation_with_only_the_retained_history() {
    use brain::history::EpochRotationReason;
    let mut ctx = live_context("compaction");
    ctx.execution_mode = deskdive::control::ExecutionMode::Guide;
    let (mut live, listener) = Live::open_with_context(ctx).await;
    assert!(matches!(
        live.events.next().await,
        Some(Ok(BrainEvent::EpochStarted { .. }))
    ));
    for question in ["first", "second"] {
        let prompt = format!("{question} {}", "x".repeat(500));
        live.input
            .unbounded_send(BrainInput::Text(prompt.clone()))
            .unwrap();
        assert_eq!(
            receive(&mut live.socket).await["realtimeInput"]["text"],
            prompt
        );
        let answer = "y".repeat(500);
        send(
            &mut live.socket,
            json!({"serverContent":{"outputTranscription":{"text":answer},"turnComplete":true}}),
        )
        .await;
        assert_eq!(
            live.events.next().await.unwrap().unwrap(),
            BrainEvent::TextDelta(answer)
        );
        assert_eq!(
            live.events.next().await.unwrap().unwrap(),
            BrainEvent::Finished
        );
    }
    let Some(Ok(BrainEvent::BarrierReady(rotation))) =
        timeout(Duration::from_secs(2), live.events.next())
            .await
            .unwrap()
    else {
        panic!("expected a compaction barrier");
    };
    assert_eq!(rotation.reason, EpochRotationReason::Compaction);
    live.input
        .unbounded_send(BrainInput::RotateEpoch(rotation))
        .unwrap();
    let (_next, setup) = live_setup(&listener).await;
    let prefix = setup["systemInstruction"].to_string();
    assert!(prefix.contains("second") && !prefix.contains("first"));
}

#[tokio::test]
async fn withdrawing_one_sibling_discards_the_whole_staged_turn_before_rotation() {
    let mut ctx = live_context("withdrawal");
    ctx.execution_mode = deskdive::control::ExecutionMode::Guide;
    let (mut live, listener) = Live::open_with_context(ctx).await;
    assert!(matches!(
        live.events.next().await,
        Some(Ok(BrainEvent::EpochStarted { .. }))
    ));
    live.input
        .unbounded_send(BrainInput::Text("abandoned instruction".into()))
        .unwrap();
    assert_eq!(
        receive(&mut live.socket).await["realtimeInput"]["text"],
        "abandoned instruction"
    );
    send(
        &mut live.socket,
        json!({"toolCall":{"functionCalls":[
            {"id":"a","name":"observe","args":{}},
            {"id":"b","name":"observe","args":{}}
        ]}}),
    )
    .await;
    for id in ["a", "b"] {
        assert!(
            matches!(live.events.next().await, Some(Ok(BrainEvent::Update { envelope, .. })) if envelope.command_id == id)
        );
    }
    live.input
        .unbounded_send(BrainInput::ToolResult {
            command_id: "a".into(),
            result: ResultMsg::Planned {
                observation_id: 7,
                preview: None,
            },
        })
        .unwrap();
    assert_eq!(
        receive(&mut live.socket).await["toolResponse"]["functionResponses"][0]["id"],
        "a"
    );
    send(
        &mut live.socket,
        json!({"toolCallCancellation":{"ids":["b"]}}),
    )
    .await;
    assert!(
        matches!(live.events.next().await, Some(Ok(BrainEvent::ToolWithdrawn { command_id, .. })) if command_id == "b")
    );
    for answer in ["abandoned answer", "fresh answer"] {
        send(
            &mut live.socket,
            json!({"serverContent":{"outputTranscription":{"text":answer},"turnComplete":true}}),
        )
        .await;
        assert_eq!(
            live.events.next().await.unwrap().unwrap(),
            BrainEvent::TextDelta(answer.into())
        );
        assert_eq!(
            live.events.next().await.unwrap().unwrap(),
            BrainEvent::Finished
        );
    }
    send(
        &mut live.socket,
        json!({"usageMetadata":{"promptTokenCount":96000}}),
    )
    .await;
    let BrainEvent::BarrierReady(rotation) = live.events.next().await.unwrap().unwrap() else {
        panic!()
    };
    live.input
        .unbounded_send(BrainInput::RotateEpoch(rotation))
        .unwrap();
    let (_new, setup) = live_setup(&listener).await;
    let instructions = setup["systemInstruction"]["parts"][0]["text"]
        .as_str()
        .unwrap();
    assert!(instructions.contains("fresh answer"), "{instructions}");
    assert!(
        !instructions.contains("abandoned") && !instructions.contains("planned"),
        "{instructions}"
    );
}

#[tokio::test]
async fn live_commits_frame_then_drains_before_replacing_the_prefix() {
    use deskdive::{
        config::EpochSnapshot,
        control::ExecutionMode,
        frame::FrameDelivery,
        models::brain::{
            EpochRotation,
            history::{AnchorKind, EpochRotationReason, PinnedAnchors},
        },
    };
    let (listener, brain) = adapter().await;
    let (tx, rx) = unbounded();
    // The first upload exhausts the budget. Flush and rotation must still work.
    let meter = brain.clone();
    let ctx = Ctx {
        budget: Some(deskdive::models::BudgetGuard::new(move || {
            meter.usage().images_sent > 0
        })),
        execution_mode: ExecutionMode::Guide,
        command_origin: None,
        memory: Default::default(),
        session_id: "rotate".into(),
        generation_id: 1,
        deadline: Instant::now() + Duration::from_secs(20),
        cancellation_token: Default::default(),
    };
    let mut stream = brain.open(ctx.clone(), rx.boxed());
    let (out, mut events) = unbounded();
    tokio::spawn(async move {
        while let Some(e) = stream.next().await {
            if out.unbounded_send(e).is_err() {
                break;
            }
        }
    });
    let (mut old, _) = handshake(&listener).await;
    let BrainEvent::EpochStarted {
        connection_id,
        prompt_epoch,
    } = events.next().await.unwrap().unwrap()
    else {
        panic!()
    };
    let rotation = EpochRotation {
        connection_id,
        prompt_epoch,
        reason: EpochRotationReason::ModeChanged,
    };
    let mut seed = 1u32;
    let frame = image::RgbaImage::from_fn(1024, 1024, |_, _| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        image::Rgba(seed.to_le_bytes())
    });
    tx.unbounded_send(BrainInput::Observation {
        observation: deskdive::desktop::Observation {
            observation_id: 11,
            captured_at: Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1024,
                height: 1024,
            },
            frame: Arc::new(frame),
            monitors: vec![],
            active_window: None,
            pointer: None,
        },
        scene_revision: 2,
    })
    .unwrap();
    tx.unbounded_send(BrainInput::Audio(vec![12])).unwrap();
    assert!(receive(&mut old).await["realtimeInput"]["audio"].is_object());
    let data = receive(&mut old).await["realtimeInput"]["video"]["data"].take();
    assert!(data.as_str().unwrap().len() <= 256 * 1024);
    assert_eq!(
        events.next().await.unwrap().unwrap(),
        BrainEvent::FrameDelivery {
            epoch: rotation.epoch(),
            delivery: FrameDelivery::Sent(11)
        }
    );
    let mut anchors = PinnedAnchors::default();
    anchors
        .pin(AnchorKind::Objective, "keep this objective")
        .unwrap();
    tx.unbounded_send(BrainInput::FlushEpoch {
        rotation,
        replacement: Arc::new(EpochSnapshot {
            execution_mode: ExecutionMode::Standard,
            anchors,
            summary: "folded history".into(),
            memory: None,
        }),
    })
    .unwrap();
    tx.unbounded_send(BrainInput::RotateEpoch(rotation))
        .unwrap();
    assert!(
        timeout(Duration::from_millis(50), events.next())
            .await
            .is_err()
    );
    send(&mut old, json!({"serverContent":{"turnComplete":true}})).await;
    assert_eq!(events.next().await.unwrap().unwrap(), BrainEvent::Finished);
    assert_eq!(
        events.next().await.unwrap().unwrap(),
        BrainEvent::BarrierReady(rotation)
    );
    tx.unbounded_send(BrainInput::RotateEpoch(rotation))
        .unwrap();
    let mut new = accept_async(listener.accept().await.unwrap().0)
        .await
        .unwrap();
    let setup = receive(&mut new).await.to_string();
    for text in ["keep this objective", "folded history", "click"] {
        assert!(setup.contains(text));
    }
    send(&mut new, json!({"setupComplete":{}})).await;
    let BrainEvent::EpochStarted {
        connection_id: new_id,
        prompt_epoch: new_epoch,
    } = events.next().await.unwrap().unwrap()
    else {
        panic!()
    };
    assert_ne!(connection_id, new_id);
    assert_ne!(prompt_epoch, new_epoch);
    assert_eq!(brain.usage().rotations, 1);
    send(&mut new, json!({"serverContent":{"inputTranscription":{"text":"one more turn"},"turnComplete":true}})).await;
    assert_eq!(events.next().await.unwrap().unwrap(), BrainEvent::Finished);
    new.close(None).await.unwrap();
    assert!(events.next().await.is_none());

    // Reopen in the original Guide mode after the Standard epoch closed.
    let mut reopened = brain.open(ctx, futures::stream::pending().boxed());
    let ((_, setup), event) = tokio::join!(live_setup(&listener), reopened.next());
    assert!(matches!(event, Some(Ok(BrainEvent::EpochStarted { .. }))));
    let instructions = setup["systemInstruction"].to_string();
    for text in [
        "Guide the user",
        "keep this objective",
        "folded history",
        "one more turn",
    ] {
        assert!(instructions.contains(text), "{instructions}");
    }
}

async fn routed_live() -> (TcpListener, Arc<support::Harness>, ControlHandle) {
    use deskdive::models::routing::{RoutingConfig, build_models};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let routes = RoutingConfig::from_toml_str(&format!(
        r#"
        [routing]
        speech = "passthrough"
        brain = "test"
        motor = "direct"
        verify = "os"
        [profiles.test]
        adapter = "gemini-live"
        model = "fixture"
        api_key_env = "CARGO_PKG_NAME"
        endpoint = "ws://{}"
    "#,
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let io = Arc::new(support::Harness::default());
    let handle = start_control(
        support::config(),
        io.clone(),
        io.clone(),
        Some(io.clone()),
        build_models(&routes).unwrap(),
    )
    .await
    .unwrap();
    (listener, io, handle)
}

#[tokio::test]
async fn gemini_prefix_keeps_fixed_instructions_stable_across_direct_and_routed_rotations() {
    use deskdive::models::routing::{RoutingConfig, build_models};
    for (routed, enabled) in [(false, true), (true, true), (true, false)] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let routes = RoutingConfig::from_toml_str(&format!(
            r#"
            [routing]
            speech = "passthrough"
            brain = "live"
            motor = "direct"
            verify = "os"
            [profiles.live]
            adapter = "gemini-live"
            endpoint = "ws://{}"
            api_key_env = "CARGO_PKG_NAME"
            cache = {{ gemini_prefix = {enabled}, prompt_cache_key = "other-provider" }}
        "#,
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let brain = if routed {
            build_models(&routes).unwrap().brain
        } else {
            brain::build_with_vision(
                &routes.profiles["live"],
                Some("fixture"),
                brain::MotorMode::Direct,
                brain::Vision::default(),
            )
            .unwrap()
        };
        let mut ctx = live_context("prefix");
        ctx.execution_mode = deskdive::control::ExecutionMode::Guide;
        let (input, rx) = unbounded();
        let mut events = brain.open(ctx, rx.boxed());
        let ((mut old, first), event) = tokio::join!(live_setup(&listener), events.next());
        assert!(matches!(event, Some(Ok(BrainEvent::EpochStarted { .. }))));
        send(&mut old, json!({"serverContent":{"inputTranscription":{"text":"first question"},"turnComplete":true},"usageMetadata":{"promptTokenCount":96000}})).await;
        assert_eq!(events.next().await.unwrap().unwrap(), BrainEvent::Finished);
        let BrainEvent::BarrierReady(rotation) = events.next().await.unwrap().unwrap() else {
            panic!()
        };
        input
            .unbounded_send(BrainInput::RotateEpoch(rotation))
            .unwrap();
        let ((_new, second), event) = tokio::join!(live_setup(&listener), events.next());
        assert!(matches!(event, Some(Ok(BrainEvent::EpochStarted { .. }))));
        let parts = second["systemInstruction"]["parts"].as_array().unwrap();
        assert!(!second.to_string().contains("other-provider"));
        assert!(
            parts.last().unwrap()["text"]
                .as_str()
                .unwrap()
                .contains("first question")
        );
        if enabled {
            assert_eq!(parts[0], first["systemInstruction"]["parts"][0]);
        } else {
            assert_eq!(parts.len(), 1);
        }
    }
}

#[tokio::test]
async fn routed_gemini_text_uploads_first_screenshot_without_pcm() {
    let (listener, _io, handle) = routed_live().await;
    handle.command("Describe the screen".into()).await.unwrap();
    let (mut ws, _) = handshake(&listener).await;
    assert_eq!(
        receive(&mut ws).await["realtimeInput"]["text"],
        "Describe the screen"
    );
    assert_eq!(
        receive(&mut ws).await["realtimeInput"]["video"]["mimeType"],
        "image/jpeg"
    );
    handle.stop().await.unwrap();
}

async fn wait_listening(handle: &ControlHandle) {
    timeout(Duration::from_secs(3), async {
        loop {
            let state = handle.status().await.unwrap().state;
            if state == SessionState::Listening {
                return;
            }
            assert_eq!(state, SessionState::Running);
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unexpected_dormant_tool_call_retires_the_socket_without_acting_or_pausing() {
    let (listener, io, handle) = routed_live().await;
    handle.command("Describe the display".into()).await.unwrap();
    let (mut ws, _) = handshake(&listener).await;
    assert!(receive(&mut ws).await["realtimeInput"]["text"].is_string());
    assert!(receive(&mut ws).await["realtimeInput"]["video"].is_object());
    send(&mut ws, json!({"serverContent":{"turnComplete":true}})).await;
    wait_listening(&handle).await;
    let mut events = handle.events().await.unwrap();
    send(&mut ws, json!({"toolCall":{"functionCalls":[{"id":"stray","name":"text","args":{"text":"unprompted"}}]}})).await;
    let closed = timeout(Duration::from_secs(3), ws.next()).await.unwrap();
    assert!(!matches!(closed, Some(Ok(message)) if !message.is_close()));
    assert!(io.applied.lock().unwrap().is_empty());
    assert_eq!(
        handle.status().await.unwrap().state,
        SessionState::Listening
    );
    assert!(events.try_recv().is_err());

    handle.command("Describe it again".into()).await.unwrap();
    let (mut fresh, _) = handshake(&listener).await;
    assert_eq!(
        receive(&mut fresh).await["realtimeInput"]["text"],
        "Describe it again"
    );
    handle.stop().await.unwrap();
}

#[tokio::test]
async fn dormant_terminal_events_keep_the_next_tool_withdrawal_on_the_right_turn() {
    for interrupted in [false, true] {
        let (listener, io, handle) = routed_live().await;
        handle.command("describe this screen".into()).await.unwrap();
        let (mut old, _) = handshake(&listener).await;
        assert!(receive(&mut old).await["realtimeInput"]["text"].is_string());
        assert!(receive(&mut old).await["realtimeInput"]["video"].is_object());
        send(&mut old, json!({"serverContent":{"turnComplete":true}})).await;
        wait_listening(&handle).await;

        // The rotation barrier proves the owner saw the dormant terminal event
        // before accepting a new command on the retained stream.
        send(
            &mut old,
            json!({
                "serverContent":{"interrupted":interrupted,"turnComplete":true},
                "usageMetadata":{"promptTokenCount":96000}
            }),
        )
        .await;
        let (mut next, _) = handshake(&listener).await;
        assert!(
            timeout(Duration::from_secs(3), old.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .is_close()
        );
        handle.command("continue the task".into()).await.unwrap();
        assert!(receive(&mut next).await["realtimeInput"]["text"].is_string());
        assert!(receive(&mut next).await["realtimeInput"]["video"].is_object());
        block_action(&io, &mut next).await;
        let token = io.tokens.lock().unwrap()[0].clone();
        send(&mut next, json!({"toolCallCancellation":{"ids":["job"]}})).await;
        timeout(Duration::from_secs(2), token.cancelled())
            .await
            .expect("active call was not withdrawn");
        assert!(io.applied.lock().unwrap().is_empty());
        handle.stop().await.unwrap();
    }
}

#[tokio::test]
async fn idle_rotation_keeps_setup_for_usage_only_and_retries_after_new_work() {
    for passive in [true, false] {
        let (listener, _io, handle) = routed_live().await;
        handle.command("Describe this screen".into()).await.unwrap();
        let (mut old, _) = handshake(&listener).await;
        assert!(receive(&mut old).await["realtimeInput"]["text"].is_string());
        assert!(receive(&mut old).await["realtimeInput"]["video"].is_object());
        send(&mut old, json!({"serverContent":{"turnComplete":true},"usageMetadata":{"promptTokenCount":96000}})).await;
        wait_listening(&handle).await;

        let (stream, _) = timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut replacement = accept_async(stream).await.unwrap();
        assert!(receive(&mut replacement).await["setup"].is_object());
        if passive {
            send(&mut old, json!({"usageMetadata":{"promptTokenCount":1}})).await;
            // Receipt of the ping proves the old socket consumed the usage packet before setupComplete.
            old.send(Message::Ping(vec![1].into())).await.unwrap();
            assert_eq!(
                timeout(Duration::from_secs(3), old.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                Message::Pong(vec![1].into())
            );
            send(&mut replacement, json!({"setupComplete":{}})).await;
        } else {
            send(&mut old, json!({"serverContent":{"inputTranscription":{"text":"extra turn"},"turnComplete":true}})).await;
            let (retry, setup) = live_setup(&listener).await;
            assert!(
                setup["systemInstruction"]
                    .to_string()
                    .contains("extra turn")
            );
            replacement = retry;
        }
        assert!(
            timeout(Duration::from_secs(3), old.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .is_close()
        );
        handle.command("Continue".into()).await.unwrap();
        assert_eq!(
            receive(&mut replacement).await["realtimeInput"]["text"],
            "Continue"
        );
        handle.stop().await.unwrap();
    }
}

#[tokio::test]
async fn ordinary_utterances_share_one_socket_then_rotate_while_listening() {
    let (listener, io, handle) = routed_live().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![2048; 4800]).unwrap();
    let (mut ws, _) = handshake(&listener).await;
    assert!(receive(&mut ws).await["realtimeInput"]["audio"].is_object());
    assert!(receive(&mut ws).await["realtimeInput"]["video"].is_object());
    let first = handle.status().await.unwrap();
    send(&mut ws, json!({"serverContent":{"inputTranscription":{"text":"first question"},"outputTranscription":{"text":"first answer"},"turnComplete":true}})).await;
    wait_listening(&handle).await;
    assert!(handle.status().await.unwrap().generation_id > first.generation_id);
    mic.unbounded_send(vec![0; 4800]).unwrap();
    assert!(
        timeout(Duration::from_millis(100), ws.next())
            .await
            .is_err()
    );
    mic.unbounded_send(vec![3000; 4800]).unwrap();
    let onset = receive(&mut ws).await;
    let data = STANDARD
        .decode(onset["realtimeInput"]["audio"]["data"].as_str().unwrap())
        .unwrap();
    assert!(data.ends_with(&3000_i16.to_le_bytes().repeat(4800)));
    assert_eq!(handle.status().await.unwrap().state, SessionState::Running);
    send(&mut ws, json!({"serverContent":{"inputTranscription":{"text":"second question"},"outputTranscription":{"text":"second answer"},"turnComplete":true},"usageMetadata":{"promptTokenCount":96000}})).await;
    wait_listening(&handle).await;
    let (mut next, setup) = live_setup(&listener).await;
    let instructions = setup["systemInstruction"]["parts"][0]["text"]
        .as_str()
        .unwrap();
    for line in [
        "first question",
        "first answer",
        "second question",
        "second answer",
    ] {
        assert!(instructions.contains(line), "{instructions}");
    }
    assert!(
        timeout(Duration::from_secs(3), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .is_close()
    );
    handle.command("Describe my display".into()).await.unwrap();
    assert_eq!(
        receive(&mut next).await["realtimeInput"]["text"],
        "Describe my display"
    );
    assert!(receive(&mut next).await["realtimeInput"]["video"].is_object());
    send(
        &mut next,
        json!({"toolCall":{"functionCalls":[{"id":"inspect","name":"inspect","args":{}}]}}),
    )
    .await;
    let answer = receive(&mut next).await;
    assert_eq!(
        answer["toolResponse"]["functionResponses"][0]["response"]["result"]["status"], "executed",
        "{answer}"
    );
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    handle.stop().await.unwrap();
}

#[tokio::test]
async fn initial_memory_snapshot_is_not_read_again_on_reopen() {
    // Run with a private HOME without changing any parallel test's environment.
    const CHILD: &str = "DESKDIVE_TEST_REALTIME_HOME";
    let Some(home) = std::env::var_os(CHILD) else {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "initial_memory_snapshot_is_not_read_again_on_reopen",
                "--test-threads=1",
                "-q",
            ])
            .env(CHILD, dir.path())
            .env("HOME", dir.path())
            .env("USERPROFILE", dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    let root = std::path::PathBuf::from(home).join(".config/deskdive");
    let mut ctx = live_context("cached");
    ctx.memory.enabled = true;
    let store = deskdive::config::MemoryStore::new(&root, &ctx.memory.profile).unwrap();
    store
        .replace(store.load().unwrap().revision, "pinned preference")
        .unwrap();
    let (listener, brain) = adapter().await;
    for generation in 1..=3 {
        ctx.generation_id = generation;
        if generation == 3 {
            ctx.execution_mode = deskdive::control::ExecutionMode::Guide;
        }
        let mut events = brain.open(ctx.clone(), futures::stream::pending().boxed());
        let ((mut ws, setup), event) = tokio::join!(live_setup(&listener), events.next());
        assert!(matches!(event, Some(Ok(BrainEvent::EpochStarted { .. }))));
        assert!(
            setup["systemInstruction"]
                .to_string()
                .contains("pinned preference")
        );
        ws.close(None).await.unwrap();
        assert!(events.next().await.is_none());
        if generation == 1 {
            std::fs::rename(root.join("memory"), root.join("offline")).unwrap();
        }
    }
    // Even loading a missing file would have recreated the lock directory.
    assert!(!root.join("memory").exists());
}

#[tokio::test]
async fn dormant_socket_has_no_turn_timeout_and_graceful_close_allows_next_command() {
    let (listener, _io, handle) = routed_live().await;
    handle.command("Describe the display".into()).await.unwrap();
    let (mut ws, _) = handshake(&listener).await;
    assert!(receive(&mut ws).await["realtimeInput"]["text"].is_string());
    assert!(receive(&mut ws).await["realtimeInput"]["video"].is_object());
    send(&mut ws, json!({"serverContent":{"outputTranscription":{"text":"The editor is open"},"turnComplete":true}})).await;
    wait_listening(&handle).await;
    let mut events = handle.events().await.unwrap();
    tokio::time::pause();
    tokio::time::advance(support::config().model_timeout + Duration::from_secs(1)).await;
    tokio::time::resume();
    assert_eq!(
        handle.status().await.unwrap().state,
        SessionState::Listening
    );
    ws.close(None).await.unwrap();
    timeout(Duration::from_secs(3), async {
        while let Some(Ok(message)) = ws.next().await {
            if message.is_close() {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        handle.status().await.unwrap().state,
        SessionState::Listening
    );
    assert!(events.try_recv().is_err());
    handle
        .command("Start a new description".into())
        .await
        .unwrap();
    let (mut new, setup) = live_setup(&listener).await;
    let instructions = setup["systemInstruction"].to_string();
    assert!(
        instructions.contains("Describe the display"),
        "{instructions}"
    );
    assert!(
        instructions.contains("The editor is open"),
        "{instructions}"
    );
    assert_eq!(
        receive(&mut new).await["realtimeInput"]["text"],
        "Start a new description"
    );
    handle.stop().await.unwrap();
}
