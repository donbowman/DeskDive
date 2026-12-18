use std::{sync::Arc, time::Duration};

use deskdive::{
    desktop::{NormPoint, Observation, Rect},
    models::{
        BrainEvent, BrainInput, Check, Ctx, ModelError, MotorEvent, MotorGoal, MotorStatus,
        OsPredicate, ProfileConfig, SpeechEvent, Target, Verdict, aggregate,
        routing::{RoutingConfig, build_models},
    },
    ui_copy::ERR_MISSING_ENV,
};
use futures::{SinkExt, StreamExt, TryStreamExt, stream};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::Instant,
};
use tokio_tungstenite::{
    accept_async, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
    },
};

const CONFIG: &str = r#"
[routing]
speech = "disabled"
brain = "fast"
motor = "direct"
verify = "os"

[profiles.fast]
adapter = "deepseek-chat"
model = "test"
api_key_env = "DESKDIVE_ROUTING_SUITE_MISSING_42"

[profiles.unused]
adapter = "gemini-live"
api_key_env = "ALSO_UNUSED"
"#;

#[test]
fn active_profile_diagnostic_names_only_the_missing_variable_and_profile() {
    let config = RoutingConfig::from_toml_str(CONFIG).unwrap();
    let error = build_models(&config).err().unwrap();
    assert!(matches!(error, ModelError::MissingEnv { .. }));
    assert_eq!(
        error.to_string(),
        ERR_MISSING_ENV
            .replacen("{}", "DESKDIVE_ROUTING_SUITE_MISSING_42", 1)
            .replacen("{}", "fast", 1)
    );
}

#[test]
fn parsing_rejects_embedded_credentials_without_quoting_input() {
    for line in [
        "api_key = 'must-not-appear'",
        "endpoint = 'https://example.test/?key=must-not-appear'",
        "endpoint = 'https://user:must-not-appear@example.test/'",
        "api_key_env = 'must-not-appear'",
    ] {
        let source = format!("{CONFIG}\n[profiles.bad]\nadapter='aggregate'\n{line}");
        let error = RoutingConfig::from_toml_str(&source).unwrap_err();
        assert!(!format!("{error:?} {error}").contains("must-not-appear"));
    }
}

fn ctx() -> Ctx {
    Ctx {
        session_id: "test".into(),
        generation_id: 7,
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation_token: Default::default(),
    }
}

fn screen(id: u64) -> Observation {
    Observation {
        observation_id: id,
        captured_at: Instant::now(),
        bounds: Rect {
            x: -10,
            y: 0,
            width: 8,
            height: 4,
        },
        frame: Arc::new(image::RgbaImage::new(8, 4)),
        monitors: vec![],
        active_window: None,
        pointer: None,
    }
}

async fn read_request(listener: &TcpListener, role: &str) -> (TcpStream, String, Vec<u8>) {
    let mut socket = BufReader::new(listener.accept().await.unwrap().0);
    let mut header = String::new();
    while !header.ends_with("\r\n\r\n") {
        assert_ne!(socket.read_line(&mut header).await.unwrap(), 0);
    }
    assert!(header.starts_with(&format!("POST /v1/{role} HTTP/1.1")));
    let size = header
        .lines()
        .find_map(|l| l.strip_prefix("content-length: "))
        .unwrap()
        .parse()
        .unwrap();
    let mut body = vec![0; size];
    socket.read_exact(&mut body).await.unwrap();
    (socket.into_inner(), header, body)
}

async fn respond(mut socket: TcpStream, mime: &str, reply: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

async fn serve(listener: &TcpListener, role: &str, key: &str, reply: &str) -> Value {
    let (socket, header, body) = read_request(listener, role).await;
    let auth = if role == "messages" {
        format!("x-api-key: {key}")
    } else {
        format!("authorization: Bearer {key}")
    };
    assert!(header.lines().any(|l| l == auth));
    let body: Value = serde_json::from_slice(&body).unwrap();
    if matches!(role, "chat/completions" | "messages" | "api/chat") {
        assert_eq!(body["model"], "fixture");
        assert!(body["messages"][0]["content"].to_string().contains("ping"));
    } else if role == "responses" {
        assert_eq!(body["model"], "fixture");
        assert_eq!(body["input"][0]["content"][0]["text"], "ping");
        assert!(body.get("reasoning").is_none());
    } else {
        assert_eq!(body["session_id"], "test");
        assert_eq!(body["generation_id"], 7);
    }
    respond(socket, "application/x-ndjson", reply).await;
    body["input"].clone()
}

#[test]
fn openai_credentials_follow_the_endpoint_host() {
    for adapter in [
        "openai-compat",
        "openai-responses",
        "openai-transcribe",
        "openai-transcription",
        "openai-stt",
    ] {
        let mut profile: ProfileConfig = toml::from_str(&format!("adapter='{adapter}'")).unwrap();
        for endpoint in [None, Some("https://api.openai.com/v1")] {
            profile.endpoint = endpoint.map(str::to_owned);
            assert_eq!(profile.endpoint_url().unwrap(), "https://api.openai.com/v1");
            assert_eq!(profile.credential_env(), Some("OPENAI_API_KEY"));
        }
        for endpoint in [
            "http://127.0.0.1:8080/v1",
            "http://192.168.1.10:8080/v1",
            "https://api.openai.com.example.test/v1",
        ] {
            profile.endpoint = Some(endpoint.into());
            assert_eq!(profile.credential_env(), None);
        }
        profile.api_key_env = Some("CUSTOM_KEY".into());
        assert_eq!(profile.credential_env(), Some("CUSTOM_KEY"));
    }
}

#[tokio::test]
async fn local_openai_speech_aliases_transcribe_without_authorization() {
    for adapter in ["openai-transcribe", "openai-transcription", "openai-stt"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = RoutingConfig::from_toml_str(&format!(
            r#"
[routing]
speech = "local"
brain = "disabled"
motor = "direct"
verify = "os"

[profiles.local]
adapter = "{adapter}"
model = "large-v3"
endpoint = "http://{}/v1"
"#,
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let models = build_models(&config).unwrap();
        let server = tokio::spawn(async move {
            let (socket, header, body) = read_request(&listener, "audio/transcriptions").await;
            assert!(!header.lines().any(|line| {
                line.split_once(':')
                    .is_some_and(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            }));
            assert!(String::from_utf8_lossy(&body).contains("name=\"stream\"\r\n\r\ntrue\r\n"));
            respond(socket, "application/json", r#"{"text":"local transcript"}"#).await;
        });
        let events = models
            .speech
            .open(ctx(), stream::iter([vec![1024]]).boxed())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(
            events,
            [
                SpeechEvent::SpeechStarted,
                SpeechEvent::Final("local transcript".into()),
                SpeechEvent::SpeechEnded,
            ]
        );
        server.await.unwrap();
    }
}

#[tokio::test]
async fn aggregate_routes_the_four_traits_and_keeps_clipboard_comparisons_local() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let profile: ProfileConfig = toml::from_str(&format!(
        "adapter='aggregate'\nendpoint='http://{}/v1/'",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let gateway = aggregate::build(&profile, Some("test-token")).unwrap();
    let server = tokio::spawn(async move {
        let speech = serve(
            &listener,
            "speech",
            "test-token",
            r#"{"type":"final","text":"hello"}"#,
        )
        .await;
        assert_eq!(speech["pcm"], serde_json::json!([42, -123]));
        let brain = serve(
            &listener,
            "brain",
            "test-token",
            r#"{"type":"text_delta","text":"hello"}
{"type":"finished"}"#,
        )
        .await;
        assert_eq!(brain["text"], "greet");
        let motor = serve(
            &listener,
            "motor",
            "test-token",
            r#"{"type":"target","observation_id":9,"point":{"x":0.5,"y":0.25}}
{"type":"finished","status":"completed"}"#,
        )
        .await;
        assert_eq!(motor["observation"]["observation_id"], 9);
        assert_eq!(motor["goal"]["locate"]["query"]["query"], "button");
        let check = serve(
            &listener,
            "verify",
            "test-token",
            r#"{"confirmed":{"reason":"visible"}}"#,
        )
        .await;
        assert_eq!(check["before"]["observation_id"], 9);
        assert_eq!(check["after"]["observation_id"], 10);
        assert!(check.get("predicate").is_none());
        assert!(!check.to_string().contains("987654321"));
    });
    let speech = gateway
        .speech
        .open(ctx(), stream::iter([vec![42, -123]]).boxed())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(speech, [SpeechEvent::Final("hello".into())]);
    let brain = gateway
        .brain
        .open(
            ctx(),
            stream::iter([BrainInput::Text("greet".into())]).boxed(),
        )
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(
        brain,
        [BrainEvent::TextDelta("hello".into()), BrainEvent::Finished]
    );
    let goal = MotorGoal::Locate {
        query: Target::Query("button".into()),
    };
    let motor = gateway
        .motor
        .run(ctx(), goal, stream::iter([screen(9)]).boxed())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(
        motor,
        [
            MotorEvent::Target {
                observation_id: 9,
                point: NormPoint { x: 0.5, y: 0.25 },
                bounds: None
            },
            MotorEvent::Finished {
                status: MotorStatus::Completed
            }
        ]
    );
    let check = Check {
        before: screen(9),
        after: screen(10),
        expected_effect: "opened".into(),
        stop_condition: None,
        predicate: Some(OsPredicate::ClipboardMatches {
            expected_digest: 987654321,
            actual_digest: 9,
        }),
    };
    assert_eq!(
        gateway.verify.assess(ctx(), check).await.unwrap(),
        Verdict::Confirmed {
            reason: "visible".into()
        }
    );
    server.await.unwrap();
}

fn gateway_config(endpoint: &str, variable: &str) -> String {
    format!(
        r#"
[routing]
speech = "gateway"
brain = "gateway"
motor = "gateway"
verify = "gateway"

[profiles.gateway]
adapter = "aggregate"
endpoint = "{endpoint}"
api_key_env = "{variable}"

[profiles.inactive]
adapter = "anthropic"
api_key_env = "NOT_PROVIDED"
"#
    )
}

// A child process gives the test a private home and environment without unsafe
// process-wide mutations or a dependency on the developer's credentials.
#[tokio::test]
async fn file_loading_redaction_and_process_precedence() {
    const CHILD: &str = "DESKDIVE_ROUTING_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join(".config/deskdive");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("env"),
            "# comment\nFILE_KEY=plain-value\nQUOTED_KEY=\"quoted=value\"\nSHELL_KEY=wrong\n",
        )
        .unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "file_loading_redaction_and_process_precedence"])
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env(CHILD, home.path())
            .env_remove("FILE_KEY")
            .env_remove("QUOTED_KEY")
            .env("SHELL_KEY", "shell-value")
            .status()
            .unwrap();
        assert!(child.success());
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let file = std::path::PathBuf::from(std::env::var_os(CHILD).unwrap()).join("models.toml");
    for (variable, expected) in [
        ("FILE_KEY", "plain-value"),
        ("QUOTED_KEY", "quoted=value"),
        ("SHELL_KEY", "shell-value"),
    ] {
        std::fs::write(&file, gateway_config(&endpoint, variable)).unwrap();
        let config = RoutingConfig::from_file(&file).unwrap();
        let bundle = build_models(&config).unwrap();
        assert!(bundle.capabilities.brain_audio_input && bundle.capabilities.continuous_motor);
        assert!(!format!("{config:?}").contains(expected));
        let speech = bundle.speech.open(ctx(), stream::iter([vec![4]]).boxed());
        let (_, result) = tokio::join!(
            serve(
                &listener,
                "speech",
                expected,
                r#"{"type":"final","text":"ok"}"#
            ),
            speech.try_collect::<Vec<_>>()
        );
        assert_eq!(result.unwrap(), [SpeechEvent::Final("ok".into())]);
    }
}

#[tokio::test]
async fn swapping_builtin_speech_and_disabled_verify_keeps_gateway_brain_and_motor() {
    let config = gateway_config("http://127.0.0.1:1/v1", "CARGO_PKG_NAME")
        .replace("verify = \"gateway\"", "verify = \"disabled\"")
        .replace("speech = \"gateway\"", "speech = \"disabled\"");
    let config = RoutingConfig::from_toml_str(&config).unwrap();
    let bundle = build_models(&config).unwrap();
    assert!(!bundle.capabilities.speech_input);
    assert!(!bundle.capabilities.visual_verification);
    assert!(bundle.capabilities.brain_video);
    assert!(
        bundle
            .speech
            .open(ctx(), stream::pending().boxed())
            .next()
            .await
            .is_none()
    );
    let check = Check {
        before: screen(1),
        after: screen(2),
        expected_effect: "".into(),
        stop_condition: None,
        predicate: None,
    };
    assert!(matches!(
        bundle.verify.assess(ctx(), check).await,
        Ok(Verdict::Uncertain { .. })
    ));

    let mut config = config;
    config.routing.speech = "passthrough".into();
    let bundle = build_models(&config).unwrap();
    let audio = bundle
        .speech
        .open(ctx(), stream::iter([vec![10, 20]]).boxed())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(audio, [SpeechEvent::Audio(vec![10, 20])]);
}

#[test]
fn direct_and_os_are_owned_by_the_motor_and_verify_factories() {
    let base = gateway_config("http://127.0.0.1:1/v1", "CARGO_PKG_NAME");
    for (role, name) in [("motor", "direct"), ("verify", "os")] {
        let mut config = RoutingConfig::from_toml_str(&base).unwrap();
        if role == "motor" {
            config.routing.motor = name.into();
        } else {
            config.routing.verify = name.into();
        }
        // Direct motor and OS verify resolve through their local factories.
        match build_models(&config) {
            Err(ModelError::Unavailable(stub)) => assert_eq!(stub, role),
            Ok(models) if role == "motor" => assert!(!models.capabilities.continuous_motor),
            Ok(models) => assert!(!models.capabilities.visual_verification),
            Err(error) => panic!("{error}"),
        }
    }
}

#[tokio::test]
async fn websocket_gateway_handles_duplex_brain_input_and_fences_stale_updates() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/v1", listener.local_addr().unwrap());
    let config =
        RoutingConfig::from_toml_str(&gateway_config(&endpoint, "CARGO_PKG_NAME")).unwrap();
    let bundle = build_models(&config).unwrap();
    let server = tokio::spawn(async move {
        let socket = listener.accept().await.unwrap().0;
        let mut ws = accept_hdr_async(socket, |request: &Request, response: Response| {
            assert_eq!(request.uri().path(), "/v1/brain");
            assert_eq!(request.headers()["authorization"], "Bearer deskdive");
            Ok(response)
        })
        .await
        .unwrap();
        let frame = ws.next().await.unwrap().unwrap();
        let message: Value = serde_json::from_slice(&frame.into_data()).unwrap();
        assert_eq!(message["input"]["pcm"], serde_json::json!([32, -1000]));
        ws.send(Message::text(r#"{"type":"audio","pcm":[42]}"#))
            .await
            .unwrap();
        ws.send(Message::text(r#"{"type":"update","envelope":{"session_id":"test","generation_id":6,"seq":1,"command_id":"cmd","observation_id":9,"scene_revision":4},"update":{"ready":"stop"}}"#)).await.unwrap();
    });
    let input = stream::iter([BrainInput::Audio(vec![32, -1000])])
        .chain(stream::pending())
        .boxed();
    let mut result = bundle.brain.open(ctx(), input);
    assert_eq!(
        result.try_next().await.unwrap(),
        Some(BrainEvent::Audio(vec![42]))
    );
    assert!(matches!(
        result.try_next().await,
        Err(ModelError::Protocol(_))
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn cancellation_preempts_buffered_audio_and_expired_deadlines_prevent_io() {
    let config = gateway_config("http://127.0.0.1:1/v1", "CARGO_PKG_NAME")
        .replace("speech = \"gateway\"", "speech = \"passthrough\"");
    let models = build_models(&RoutingConfig::from_toml_str(&config).unwrap()).unwrap();
    let mut context = ctx();
    let mut stream = models
        .speech
        .open(context.clone(), stream::iter([vec![1], vec![2]]).boxed());
    assert_eq!(
        stream.try_next().await.unwrap(),
        Some(SpeechEvent::Audio(vec![1]))
    );
    context.cancellation_token.cancel();
    assert!(matches!(
        stream.try_next().await,
        Err(ModelError::Cancelled)
    ));
    assert!(stream.next().await.is_none());
    context = ctx();
    context.deadline = Instant::now() - Duration::from_secs(1);
    let mut brain = models.brain.open(
        context,
        stream::iter([BrainInput::Text("ignore".into())]).boxed(),
    );
    assert!(matches!(
        brain.try_next().await,
        Err(ModelError::DeadlineExceeded)
    ));
}

#[tokio::test]
async fn reloading_toml_switches_cloud_and_local_adapters_behind_identical_brain_events() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let mut source = gateway_config(&endpoint, "CARGO_PKG_NAME");
    for adapter in [
        "deepseek-chat",
        "openai-compat",
        "openai-responses",
        "cerebras",
        "anthropic",
        "ollama",
    ] {
        source.push_str(&format!("\n[profiles.{adapter}]\nadapter='{adapter}'\nmodel='fixture'\nendpoint='{endpoint}'\napi_key_env='CARGO_PKG_NAME'\n"));
    }
    for (adapter, path, response) in [
        (
            "deepseek-chat",
            "chat/completions",
            r#"{"choices":[{"message":{"content":"same"}}]}"#,
        ),
        (
            "openai-compat",
            "chat/completions",
            r#"{"choices":[{"message":{"content":"same"}}]}"#,
        ),
        (
            "openai-responses",
            "responses",
            "{\"type\":\"response.output_text.delta\",\"delta\":\"same\"}\n{\"type\":\"response.completed\"}",
        ),
        (
            "cerebras",
            "chat/completions",
            r#"{"choices":[{"message":{"content":"same"}}]}"#,
        ),
        (
            "anthropic",
            "messages",
            "{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"same\"}}\n{\"type\":\"message_stop\"}",
        ),
        (
            "ollama",
            "api/chat",
            r#"{"message":{"content":"same"},"done":true}"#,
        ),
    ] {
        let config = RoutingConfig::from_toml_str(
            &source.replace("brain = \"gateway\"", &format!("brain = \"{adapter}\"")),
        )
        .unwrap();
        let models = build_models(&config).unwrap();
        assert!(!models.capabilities.brain_audio_input && models.capabilities.continuous_motor);
        let request = models.brain.open(
            ctx(),
            stream::iter([BrainInput::Text("ping".into())]).boxed(),
        );
        let (_, output) = tokio::join!(
            serve(&listener, path, "deskdive", response),
            request.try_collect::<Vec<_>>(),
        );
        assert_eq!(
            output.unwrap(),
            [BrainEvent::TextDelta("same".into()), BrainEvent::Finished]
        );
    }
}

#[tokio::test]
async fn gateway_ws_half_close_drains_every_brain_turn_until_end() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/v1", listener.local_addr().unwrap());
    let bundle = build_models(
        &RoutingConfig::from_toml_str(&gateway_config(&endpoint, "CARGO_PKG_NAME")).unwrap(),
    )
    .unwrap();
    let server = tokio::spawn(async move {
        let mut ws = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        for expected in ["text", "text", "end"] {
            let frame = ws.next().await.unwrap().unwrap();
            let message: Value = serde_json::from_slice(&frame.into_data()).unwrap();
            assert_eq!(message["input"]["type"], expected);
        }
        for text in ["one", "two"] {
            ws.send(Message::text(
                serde_json::json!({"type":"text_delta","text":text}).to_string(),
            ))
            .await
            .unwrap();
            ws.send(Message::text(r#"{"type":"finished"}"#))
                .await
                .unwrap();
        }
        ws.send(Message::text(r#"{"type":"end"}"#)).await.unwrap();
    });
    let inputs = stream::iter([BrainInput::Text("1".into()), BrainInput::Text("2".into())]).boxed();
    let result = bundle
        .brain
        .open(ctx(), inputs)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(
        result,
        [
            BrainEvent::TextDelta("one".into()),
            BrainEvent::Finished,
            BrainEvent::TextDelta("two".into()),
            BrainEvent::Finished
        ]
    );
    server.await.unwrap();
}

#[test]
fn image_limit_must_be_a_positive_bounded_pixel_count() {
    for limit in [1, 4096] {
        let source = CONFIG.replace(
            "adapter = \"deepseek-chat\"",
            &format!("adapter = \"deepseek-chat\"\nimage_limit = {limit}"),
        );
        let config = RoutingConfig::from_toml_str(&source).unwrap();
        assert_eq!(config.profiles["fast"].image_limit, Some(limit));
    }
    for limit in [0, 4097] {
        let source = CONFIG.replace(
            "adapter = \"deepseek-chat\"",
            &format!("adapter = \"deepseek-chat\"\nimage_limit = {limit}"),
        );
        let error = RoutingConfig::from_toml_str(&source).unwrap_err();
        assert!(matches!(error, ModelError::Config(_)), "{limit}: {error}");
        assert!(
            error.to_string().contains("image_limit"),
            "{limit}: {error}"
        );
    }
}

#[test]
fn invalid_config_reports_the_actual_line_without_echoing_the_value() {
    let config = "[routing]\nspeech='disabled'\nbrain='fast'\nmotor='direct'\nverify='os'\n[profiles.fast]\nadapter='deepseek-chat'\napi_key='hidden'\n";
    let error = RoutingConfig::from_toml_str(config).unwrap_err();
    assert!(error.to_string().contains("line 8"), "{error}");
    assert!(!format!("{error:?}").contains("hidden"));
}

#[tokio::test]
async fn gateway_ws_handles_speech_pointer_samples_and_visual_checks() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/v1", listener.local_addr().unwrap());
    let bundle = build_models(
        &RoutingConfig::from_toml_str(&gateway_config(&endpoint, "CARGO_PKG_NAME")).unwrap(),
    )
    .unwrap();
    let server = tokio::spawn(async move {
        for path in ["/v1/speech", "/v1/motor", "/v1/verify"] {
            let mut ws = accept_hdr_async(
                listener.accept().await.unwrap().0,
                move |req: &Request, res: Response| {
                    assert_eq!(req.uri().path(), path);
                    assert_eq!(req.headers()["authorization"], "Bearer deskdive");
                    Ok(res)
                },
            )
            .await
            .unwrap();
            let input: Value =
                serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
            let end: Value =
                serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
            assert_eq!(end["input"]["type"], "end");
            let replies = match path {
                "/v1/speech" => {
                    assert_eq!(input["input"]["pcm"], serde_json::json!([-1]));
                    vec![
                        r#"{"type":"partial","text":"a"}"#,
                        r#"{"type":"final","text":"ab"}"#,
                        r#"{"type":"end"}"#,
                    ]
                }
                "/v1/motor" => {
                    assert_eq!(input["input"]["observation"]["observation_id"], 40);
                    vec![
                        r#"{"type":"samples","observation_id":40,"timed_pointer_states":[{"offset":{"secs":0,"nanos":1000000},"state":{"point":{"x":0.5,"y":0.25},"left":true,"right":false,"scroll":0}}]}"#,
                        r#"{"type":"finished","status":"completed"}"#,
                    ]
                }
                _ => {
                    assert_eq!(input["input"]["predicate"]["type"], "focus_changed");
                    vec![r#"{"uncertain":{"reason":"ambiguous"}}"#]
                }
            };
            for reply in replies {
                ws.send(Message::text(reply)).await.unwrap();
            }
        }
    });
    let speech = bundle
        .speech
        .open(ctx(), stream::iter([vec![-1]]).boxed())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(
        speech,
        [
            SpeechEvent::Partial("a".into()),
            SpeechEvent::Final("ab".into())
        ]
    );
    let goal = MotorGoal::Move {
        query: Target::Query("button".into()),
    };
    let motor = bundle
        .motor
        .run(ctx(), goal, stream::iter([screen(40)]).boxed())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let MotorEvent::Samples {
        observation_id,
        timed_pointer_states,
    } = &motor[0]
    else {
        panic!()
    };
    assert_eq!(*observation_id, 40);
    assert_eq!(timed_pointer_states[0].offset, Duration::from_millis(1));
    assert!(timed_pointer_states[0].state.left);
    let verdict = bundle
        .verify
        .assess(
            ctx(),
            Check {
                before: screen(40),
                after: screen(41),
                expected_effect: "focus".into(),
                stop_condition: None,
                predicate: Some(OsPredicate::FocusChanged),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        verdict,
        Verdict::Uncertain {
            reason: "ambiguous".into()
        }
    );
    server.await.unwrap();
}

#[tokio::test]
async fn configured_verification_region_ignores_unrelated_pixels_and_keeps_the_os_fallback_local() {
    let input = r#"
[routing]
speech = "disabled"
brain = "disabled"
motor = "direct"
verify = "hybrid"

[profiles.hybrid]
adapter = "os_then_vlx"
endpoint = "http://127.0.0.1:1"

[verify_roi]
x = -10
y = 0
width = 3
height = 3
"#;
    let models = build_models(&RoutingConfig::from_toml_str(input).unwrap()).unwrap();
    for (x, inside) in [(7, false), (0, true)] {
        let mut after = screen(2);
        Arc::make_mut(&mut after.frame).put_pixel(x, 0, image::Rgba([255; 4]));
        let verdict = models
            .verify
            .assess(
                ctx(),
                Check {
                    before: screen(1),
                    after,
                    expected_effect: "Did the indicator change?".into(),
                    stop_condition: None,
                    predicate: None,
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            (verdict, inside),
            (Verdict::Confirmed { .. }, true) | (Verdict::Contradicted { .. }, false)
        ));
    }
    assert!(RoutingConfig::from_toml_str(&input.replace("width = 3", "width = 0")).is_err());
}

#[tokio::test]
async fn shared_live_profile_sends_mic_pcm_to_one_duplex_brain() {
    let config = RoutingConfig::from_toml_str(
        r#"
        [routing]
        speech = "live"
        brain = "live"
        motor = "direct"
        verify = "os"
        [profiles.live]
        adapter = "gemini-live"
        endpoint = "ws://127.0.0.1:1"
        api_key_env = "CARGO_PKG_NAME"
    "#,
    )
    .unwrap();
    let bundle = build_models(&config).unwrap();
    let pcm = vec![42, -51];
    let mut speech = bundle
        .speech
        .open(ctx(), stream::iter([pcm.clone()]).boxed());
    assert_eq!(
        speech.try_next().await.unwrap(),
        Some(SpeechEvent::Audio(pcm))
    );
    assert!(bundle.capabilities.brain_audio_input && bundle.capabilities.brain_audio_output);
}

#[test]
fn example_profiles_resolve_offline_without_provider_credentials() {
    let mut config = RoutingConfig::from_file("deskdive.example.toml").unwrap();
    assert_eq!(config.routing.speech, "disabled");
    assert_eq!(config.routing.brain, "fast");
    assert_eq!(config.routing.motor, "direct");
    assert_eq!(config.routing.verify, "os");
    assert_eq!(config.profiles["fast"].thinking, Some(false));
    assert_eq!(config.profiles["reason"].thinking, Some(true));
    assert_eq!(
        config.profiles["reason"].reasoning_effort.as_deref(),
        Some("low")
    );
    assert_eq!(
        config.profiles["grounder"].model.as_deref(),
        Some("Qwen/Qwen3.5-4B")
    );
    assert_eq!(
        config.profiles["live"].model.as_deref(),
        Some("gemini-4-live")
    );

    // Use a non-secret process variable to exercise construction, never open a connection.
    for (name, key) in [
        ("fast", "DEEPSEEK_API_KEY"),
        ("reason", "DEEPSEEK_API_KEY"),
        ("live", "GEMINI_API_KEY"),
        ("router", "DESKDIVE_ROUTER_KEY"),
    ] {
        let profile = config.profiles.get_mut(name).unwrap();
        assert_eq!(profile.credential_env(), Some(key));
        profile.api_key_env = Some("CARGO_PKG_NAME".into());
    }
    for (speech, brain, motor, verify) in [
        ("disabled", "fast", "direct", "os"),
        ("disabled", "reason", "direct", "os"),
        ("passthrough", "live", "direct", "os"),
        ("disabled", "disabled", "direct", "os"),
        ("disabled", "disabled", "grounder", "os"),
        ("disabled", "disabled", "dexter", "os"),
        ("disabled", "disabled", "direct", "vlx"),
        ("disabled", "disabled", "direct", "os_then_vlx"),
        ("router", "router", "router", "router"),
    ] {
        config.routing = deskdive::models::Routes {
            speech: speech.into(),
            brain: brain.into(),
            motor: motor.into(),
            verify: verify.into(),
        };
        let caps = build_models(&config).unwrap().capabilities;
        assert_eq!(caps.continuous_motor, matches!(motor, "dexter" | "router"));
        assert_eq!(caps.visual_verification, verify != "os");
        assert_eq!(caps.brain_audio_input, matches!(brain, "live" | "router"));
    }
}

#[tokio::test]
async fn target_guidance_follows_the_selected_motor() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let mut config = RoutingConfig::from_toml_str(&format!(
        r#"
        [routing]
        brain="chat"
        motor="direct"
        speech="disabled"
        verify="os"
        [profiles.chat]
        adapter="openai-compat"
        endpoint="{endpoint}"
        [profiles.vision]
        adapter="openai-grounding"
        endpoint="{endpoint}"
        [profiles.vla]
        adapter="vla-msgpack"
        [profiles.gateway]
        adapter="aggregate"
        endpoint="{endpoint}"
        api_key_env="CARGO_PKG_NAME"
    "#
    ))
    .unwrap();
    for (motor, expected) in [
        ("direct", "Text grounding is unavailable"),
        ("vision", "A grounding model locates the target"),
        ("vla", "A grounding model locates the target"),
        ("gateway", "only with a grounding model"),
        ("standalone", "only with a grounding model"),
    ] {
        let brain = if motor == "standalone" {
            deskdive::models::brain::build(&config.profiles["chat"], None).unwrap()
        } else {
            config.routing.motor = motor.into();
            build_models(&config).unwrap().brain
        };
        let input = stream::iter([BrainInput::Text("click".into())]).boxed();
        let client = tokio::spawn(brain.open(ctx(), input).try_collect::<Vec<_>>());
        let (socket, _, body) = read_request(&listener, "chat/completions").await;
        respond(
            socket,
            "application/json",
            r#"{"choices":[{"message":{"content":"ok"}}]}"#,
        )
        .await;
        client.await.unwrap().unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["messages"][0]["role"], "user");
        let click = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "click")
            .unwrap();
        let target = &click["function"]["parameters"]["properties"]["target"];
        let guidance = target["description"].as_str().unwrap();
        assert!(guidance.contains(expected), "{motor}: {guidance}");
        assert!(guidance.ends_with("Never guess its position."));
        if motor == "direct" {
            assert!(target["properties"].get("query").is_none(), "{target}");
            assert_eq!(target["required"], serde_json::json!(["point"]));
        } else {
            assert!(target["properties"].get("query").is_some(), "{target}");
        }
    }
}
