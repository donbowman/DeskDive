use std::{sync::Arc, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};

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
        budget: None,
        execution_mode: Default::default(),
        command_origin: None,
        memory: Default::default(),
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
fn local_engines_keep_their_endpoint_and_credentials_across_protocols() {
    use deskdive::config::{CredentialsStore, EnvFileStore, ProviderConfig, SecretSource};
    use deskdive::models::{CapabilityRole, Catalog, CredentialRef, Tariff};
    let dir = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(dir.path().join("env"));
    for (kind, endpoint) in [
        ("vllm", "http://127.0.0.1:8000/v1"),
        ("vllm-omni", "http://127.0.0.1:8000/v1"),
        ("sglang", "http://127.0.0.1:30000/v1"),
        ("sglang-omni", "http://127.0.0.1:30000/v1"),
        ("llama-cpp", "http://127.0.0.1:8080/v1"),
        ("strata", "http://127.0.0.1:8080/v1"),
        ("seppia", "http://127.0.0.1:8080/v1"),
        ("ollama", "http://127.0.0.1:11434"),
    ] {
        for protocol in [None, Some("anthropic-messages")] {
            let mut provider = ProviderConfig {
                kind: kind.into(),
                protocol: protocol.map(str::to_owned),
                model: (kind == "ollama").then(|| "local-model".into()),
                ..Default::default()
            };
            let route = Catalog::builtin()
                .resolve_provider("peer", &provider, CapabilityRole::Brain)
                .unwrap();
            assert_eq!(route.endpoint.as_str(), endpoint, "{kind}");
            assert_eq!(
                provider.profile().probe_url().unwrap(),
                route.endpoint.parse_url().unwrap()
            );
            assert_eq!(route.credential, CredentialRef::Keyless);
            assert_eq!(route.tariff, Some(Tariff::FreeLocal));
            assert_eq!(store.resolve(&provider).unwrap().1, SecretSource::Keyless);
            provider.endpoint = Some("https://inference.example.test/v1".into());
            assert_eq!(store.resolve(&provider).unwrap().1, SecretSource::Keyless);
            provider.api_key_env = Some("CARGO_PKG_NAME".into());
            assert_eq!(store.resolve(&provider).unwrap().1, SecretSource::EnvVar);
        }
    }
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
        let image = serve(&listener, "brain", "test-token", "").await;
        assert_eq!(image["type"], "observation");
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
            stream::iter([
                BrainInput::Observation {
                    observation: screen(9),
                    scene_revision: 4,
                },
                BrainInput::Text("greet".into()),
            ])
            .boxed(),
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
        target_roi: None,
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
    assert_eq!(gateway.brain.usage().images_sent, 1);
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
        let env_file = directory.join("env");
        let store = deskdive::config::EnvFileStore::new(&env_file);
        deskdive::config::CredentialsStore::store(
            &store,
            "FILE_KEY",
            &deskdive::config::SecretValue::new("seed"),
        )
        .unwrap();
        std::fs::write(
            &env_file,
            "# comment\nFILE_KEY=plain-value\nQUOTED_KEY=\"quoted=value\"\nSHELL_KEY=wrong\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&env_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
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
        target_roi: None,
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

fn gateway_update(id: u64, update: Value) -> Value {
    serde_json::json!({
        "type":"update", "envelope":{"session_id":"test","generation_id":7,"seq":id,
            "command_id":format!("tool-{id}"), "observation_id":9, "scene_revision":4},
        "update":update
    })
}

#[tokio::test]
async fn aggregate_http_streams_non_tool_events_and_emergencies_before_close() {
    use serde_json::json;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let config =
        RoutingConfig::from_toml_str(&gateway_config(&endpoint, "CARGO_PKG_NAME")).unwrap();
    let brain = build_models(&config).unwrap().brain;
    let mut events = brain.open(ctx(), stream::iter([BrainInput::Text("go".into())]).boxed());
    let server = async {
        let (mut socket, _, _) = read_request(&listener, "brain").await;
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n{\"type\":\"text_delta\",\"text\":\"hello\"}\n").await.unwrap();
        socket
    };
    let (mut socket, first) = tokio::join!(
        server,
        tokio::time::timeout(Duration::from_secs(2), events.try_next())
    );
    assert_eq!(
        first.unwrap().unwrap(),
        Some(BrainEvent::TextDelta("hello".into()))
    );
    for (record, expected) in [
        (
            json!({"type":"audio","pcm":[42]}),
            BrainEvent::Audio(vec![42]),
        ),
        (json!({"type":"interrupted"}), BrainEvent::Interrupted),
        (
            json!({"type":"tool_withdrawn","command_id":"a","turn_id":1}),
            BrainEvent::ToolWithdrawn {
                command_id: "a".into(),
                turn_id: 1,
            },
        ),
        (json!({"type":"finished"}), BrainEvent::Finished),
    ] {
        socket
            .write_all(format!("{record}\n").as_bytes())
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), events.try_next())
                .await
                .unwrap()
                .unwrap(),
            Some(expected)
        );
    }
    // Keep the response open with no turn marker after either control.
    use deskdive::control::{Action, Update};
    for emergency in [
        Update::Ready(Action::Stop),
        Update::Cancelled("abort".into()),
    ] {
        let record = gateway_update(1, json!(emergency));
        socket
            .write_all(format!("{record}\n").as_bytes())
            .await
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(2), events.try_next())
            .await
            .expect("emergency control waited for a later record")
            .unwrap();
        assert!(matches!(event, Some(BrainEvent::Update { update, .. }) if update == emergency));
    }
}

fn grounded_gateway(endpoint: &str) -> Arc<dyn deskdive::models::Brain> {
    let source = gateway_config(endpoint, "CARGO_PKG_NAME")
        .replace("motor = \"gateway\"", "motor = \"vision\"");
    let routes = RoutingConfig::from_toml_str(&format!("{source}\n[profiles.vision]\nadapter='openai-grounding'\nmodel='fixture'\nendpoint='http://127.0.0.1:1'")).unwrap();
    build_models(&routes).unwrap().brain
}

#[tokio::test]
async fn aggregate_grounded_batches_validate_every_call_before_the_first_event() {
    use serde_json::json;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let brain = grounded_gateway(&endpoint);
    let update = |id, action: Value| gateway_update(id, json!({"ready":action}));
    let first = update(1, json!({"move":{"target":{"query":"Save"}}}));
    let point = json!({"x":0.5,"y":0.25});
    for (index, bad) in [
        json!({"move":{"target":{"point":point}}}),
        json!({"move":{"target":{"query":"Save","point":point}}}),
        json!({"move":{"target":{"query":"Save"},"point":point}}),
        json!({"move":{"target":{"query":"Save"},"bounds":[1,2,3,4]}}),
        json!({"inspect":[{"point":point}]}),
        json!({"drag":{"from":{"query":"A"},"to":{"point":point}}}),
        json!({"scroll":{"target":{"query":r#"{"bounds":[1,2,3,4]}"#},"delta":1}}),
    ]
    .into_iter()
    .enumerate()
    {
        let second = update(2, bad.clone());
        let batch = match index {
            0 => json!([first, second]).to_string(),
            1 => format!("{first}\n[{second}]"),
            _ => format!("{first}\n{second}"),
        };
        let boundary = if index == 2 {
            json!({"type":"tool_withdrawn","command_id":"prior","turn_id":1})
        } else {
            json!({"type":"finished"})
        };
        let reply = format!("{batch}\n{boundary}");
        let mut events = brain.open(ctx(), stream::iter([BrainInput::Text("go".into())]).boxed());
        let server = async {
            serve(&listener, "brain", "deskdive", &reply).await;
            let skipped = serve(&listener, "brain", "deskdive", "").await;
            assert_eq!(skipped["type"], "tool_result");
            assert_eq!(skipped["command_id"], "tool-1");
            assert_eq!(skipped["result"]["status"], "skipped");
            let corrected = update(3, json!({"move":{"target":{"query":"OK"}}}));
            let failed = serve(&listener, "brain", "deskdive", &corrected.to_string()).await;
            assert_eq!(failed["command_id"], "tool-2");
            assert_eq!(failed["result"]["code"], "TARGET_MODE_MISMATCH");
            assert!(
                failed["result"]["error"]
                    .as_str()
                    .unwrap()
                    .contains("query only")
            );
        };
        let client = async {
            if index == 2 {
                assert_eq!(
                    events.try_next().await.unwrap(),
                    Some(BrainEvent::ToolWithdrawn {
                        command_id: "prior".into(),
                        turn_id: 1,
                    })
                );
            }
            let event = events.try_next().await.unwrap();
            assert!(
                matches!(&event, Some(BrainEvent::Update {envelope,..}) if envelope.command_id == "tool-3"),
                "{bad}: {event:?}"
            );
            assert!(events.next().await.is_none());
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(client, server)
        })
        .await
        .unwrap();
    }
    for bad in [json!({"text":""}), json!({"label":{"at":point,"text":" "}})] {
        let reply = format!("{}\n{}", first, update(2, bad.clone()));
        let mut events = brain.open(ctx(), stream::iter([BrainInput::Text("go".into())]).boxed());
        let (event, _) = tokio::join!(
            events.try_next(),
            serve(&listener, "brain", "deskdive", &reply)
        );
        assert!(
            matches!(event, Err(ModelError::Protocol(_))),
            "{bad} published {event:?}"
        );
        assert!(events.next().await.is_none());
    }
    // A preceding single update belongs ahead of the array, in the same batch.
    let reply = format!(
        "{first}\n[{}]",
        update(2, json!({"inspect":{"target":null}}))
    );
    let events = brain.open(ctx(), stream::iter([BrainInput::Text("go".into())]).boxed());
    let (batch, _) = tokio::join!(
        events.try_collect::<Vec<_>>(),
        serve(&listener, "brain", "deskdive", &reply)
    );
    let ids: Vec<_> = batch
        .unwrap()
        .into_iter()
        .map(|event| match event {
            BrainEvent::Update { envelope, .. } => envelope.command_id,
            _ => panic!("unexpected event"),
        })
        .collect();
    assert_eq!(ids, ["tool-1", "tool-2"]);
}

#[tokio::test]
async fn aggregate_http_rejection_keeps_trailing_controls_and_discards_ordinary_records() {
    use deskdive::control::{Action, Update};
    use serde_json::json;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let brain = grounded_gateway(&format!("http://{}/v1", listener.local_addr().unwrap()));
    for (boundary, array) in [
        ("finished", false),
        ("end", false),
        ("finished", true),
        ("end", true),
    ] {
        let bad = gateway_update(
            1,
            json!({"ready":{"move":{"target":{"point":{"x":0.5,"y":0.5}}}}}),
        );
        let controls = [
            json!({"type":"text_delta","text":"discard"}),
            gateway_update(2, json!({"ready":{"text":"discard"}})),
            json!({"type":"tool_withdrawn","command_id":"prior","turn_id":1}),
            gateway_update(3, json!({"ready":"stop"})),
            gateway_update(4, json!({"cancelled":"abort"})),
            json!({"type":"interrupted"}),
            json!({"type":boundary}),
            json!({"type":"interrupted"}),
        ];
        let tail = if array {
            json!(controls).to_string()
        } else {
            controls.map(|record| record.to_string()).join("\n")
        };
        let reply = format!("[{bad}]\n{tail}\n{{\"type\":\"interrupted\"}}");
        let server = async {
            serve(&listener, "brain", "deskdive", &reply).await;
            let feedback = serve(&listener, "brain", "deskdive", r#"{"type":"end"}"#).await;
            assert_eq!(feedback["result"]["code"], "TARGET_MODE_MISMATCH");
        };
        let input = stream::iter([BrainInput::Text("go".into())]).boxed();
        let (events, ()) = tokio::join!(brain.open(ctx(), input).try_collect::<Vec<_>>(), server);
        let events = events.unwrap();
        assert!(
            matches!(events.as_slice(), [
                BrainEvent::ToolWithdrawn { command_id, turn_id: 1 },
                BrainEvent::Update { update: Update::Ready(Action::Stop), .. },
                BrainEvent::Update { update: Update::Cancelled(reason), .. },
                BrainEvent::Interrupted
            ] if command_id == "prior" && reason == "abort"),
            "{events:?}"
        );
    }
}

#[tokio::test]
async fn aggregate_websocket_suppresses_only_the_rejected_turns_trailing_finish() {
    use serde_json::json;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let brain = grounded_gateway(&format!("ws://{}/v1", listener.local_addr().unwrap()));
    for (trailing_finish, withdrawal) in [(true, false), (false, false), (true, true)] {
        let input = stream::iter([BrainInput::Text("go".into())])
            .chain(stream::pending())
            .boxed();
        let events = brain.open(ctx(), input);
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            ws.next().await.unwrap().unwrap();
            let bad = gateway_update(
                1,
                json!({"ready":{"move":{"target":{"point":{"x":0.5,"y":0.5}}}}}),
            );
            ws.send(Message::text(bad.to_string())).await.unwrap();
            let frame = ws.next().await.unwrap().unwrap();
            let sent: Value = serde_json::from_slice(&frame.into_data()).unwrap();
            assert_eq!(sent["input"]["result"]["code"], "TARGET_MODE_MISMATCH");
            let finish = Message::text(r#"{"type":"finished"}"#);
            if withdrawal {
                ws.send(Message::text(
                    r#"{"type":"tool_withdrawn","command_id":"prior","turn_id":1}"#,
                ))
                .await
                .unwrap();
            }
            if trailing_finish {
                ws.send(finish.clone()).await.unwrap();
            }
            let corrected = gateway_update(2, json!({"ready":{"move":{"target":{"query":"OK"}}}}));
            ws.send(Message::text(corrected.to_string())).await.unwrap();
            ws.send(finish).await.unwrap();
            ws.send(Message::text(r#"{"type":"end"}"#)).await.unwrap();
        };
        let (events, ()) = tokio::join!(events.try_collect::<Vec<_>>(), server);
        let mut events = events.unwrap().into_iter();
        if withdrawal {
            assert_eq!(
                events.next(),
                Some(BrainEvent::ToolWithdrawn {
                    command_id: "prior".into(),
                    turn_id: 1,
                })
            );
        }
        assert!(
            matches!(events.as_slice(),
                [BrainEvent::Update {envelope,..}, BrainEvent::Finished] if envelope.command_id == "tool-2"
            ),
            "{events:?}"
        );
    }
}

#[tokio::test]
async fn aggregate_live_target_mismatch_stops_after_two_corrections() {
    use deskdive::control::{Action, Update};
    use serde_json::json;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/v1", listener.local_addr().unwrap());
    let brain = grounded_gateway(&endpoint);
    let input = stream::iter([BrainInput::Text("go".into())])
        .chain(stream::pending())
        .boxed();
    let events = brain.open(ctx(), input);
    let server = async {
        let mut ws = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        ws.next().await.unwrap().unwrap();
        let bad = |id| {
            gateway_update(
                id,
                json!({"ready":{"move":{"target":{"query":"OK","point":{"x":0.5,"y":0.5}}}}}),
            )
        };
        for id in 1..=2 {
            ws.send(Message::text(bad(id).to_string())).await.unwrap();
            let frame = ws.next().await.unwrap().unwrap();
            let sent: Value = serde_json::from_slice(&frame.into_data()).unwrap();
            assert_eq!(sent["input"]["type"], "tool_result");
            assert_eq!(sent["input"]["result"]["code"], "TARGET_MODE_MISMATCH");
        }
        let exhausted = json!([
            gateway_update(3, json!({"ready":"stop"})),
            bad(4),
            gateway_update(5, json!({"ready":"clear"})),
            {"type":"interrupted"},
            gateway_update(6, json!({"cancelled":"abort"})),
            {"type":"tool_withdrawn","command_id":"prior","turn_id":1},
            {"type":"finished"}
        ]);
        ws.send(Message::text(exhausted.to_string())).await.unwrap();
        ws
    };
    let (events, _socket) = tokio::join!(events.collect::<Vec<_>>(), server);
    assert!(
        matches!(events.as_slice(), [
            Ok(BrainEvent::Update { update: Update::Ready(Action::Stop), .. }),
            Ok(BrainEvent::Interrupted),
            Ok(BrainEvent::Update { update: Update::Cancelled(reason), .. }),
            Ok(BrainEvent::ToolWithdrawn { command_id, turn_id: 1 }),
            Err(ModelError::Protocol(error))
        ] if reason == "abort" && command_id == "prior" && error.contains("TARGET_MODE_MISMATCH")),
        "{events:?}"
    );
    assert_eq!(brain.usage().retries, 2);
}

#[tokio::test]
async fn aggregate_websocket_stages_the_entire_frame_including_scene_limits() {
    use serde_json::json;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/v1", listener.local_addr().unwrap());
    let routes =
        RoutingConfig::from_toml_str(&gateway_config(&endpoint, "CARGO_PKG_NAME")).unwrap();
    let brain = build_models(&routes).unwrap().brain;
    let shape = json!({"circle":{"center":{"x":0.5,"y":0.5},"radius_px":0.5}});
    let update = |id, count| {
        json!({
            "type":"update","envelope":{"session_id":"test","generation_id":7,"seq":id,
                "command_id":format!("tool-{id}"),"observation_id":9,"scene_revision":4},
            "update":{"scene_delta":{"base_revision":4,"changes":vec![shape.clone();count]}}
        })
    };
    for (id, count) in [(2, 16), (2, 17), (1, 1)] {
        let input = stream::iter([BrainInput::Text("go".into())])
            .chain(stream::pending())
            .boxed();
        let mut events = brain.open(ctx(), input);
        let send = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            ws.next().await.unwrap().unwrap();
            ws.send(Message::text(
                json!([update(1, 0), update(id, count)]).to_string(),
            ))
            .await
            .unwrap();
            ws
        };
        let (first, _socket) = tokio::join!(events.try_next(), send);
        if count == 16 {
            for event in [first, events.try_next().await] {
                assert!(
                    matches!(event, Ok(Some(BrainEvent::Update { .. }))),
                    "{event:?}"
                );
            }
        } else {
            assert!(matches!(first, Err(ModelError::Protocol(_))), "{first:?}");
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
        for expected in ["observation", "text", "observation", "text", "end"] {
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
    let inputs = stream::iter([1, 2].into_iter().flat_map(|id| {
        [
            BrainInput::Observation {
                observation: screen(id),
                scene_revision: id,
            },
            BrainInput::Text(id.to_string()),
        ]
    }))
    .boxed();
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
    assert_eq!(bundle.brain.usage().images_sent, 2);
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
                target_roi: None,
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
                    target_roi: None,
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
async fn equivalent_live_routes_share_the_probed_endpoint_and_normalized_model() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let home = tempfile::tempdir().unwrap();
    let store = deskdive::config::EnvFileStore::new(home.path().join("env"));
    let endpoint = format!("ws://{}/proxy/", listener.local_addr().unwrap());
    for (brain, model) in [
        (r#"{ provider = "live", model = "models/voice" }"#, "voice"),
        (r#""live""#, "gemini-4-live"),
    ] {
        let app = deskdive::config::AppConfig::from_toml_str(&format!(r#"
            version = 1
            [routing]
            speech = {{ provider = "mic", model = "{model}" }}
            brain = {brain}
            [providers.live]
            kind = "gemini-live"
            endpoint = "{endpoint}"
            api_key_env = "CARGO_PKG_NAME"
            [providers.mic]
            kind = "gemini-live"
            endpoint = "{endpoint}ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
            api_key_env = "CARGO_PKG_NAME"
        "#)).unwrap();
        let bundle = deskdive::models::routing::build_models_for_app(&app, &store).unwrap();
        let probe = app.providers["live"].profile().probe_url().unwrap();
        assert_eq!(
            probe.path(),
            "/proxy/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
        );
        let pcm = vec![42, -51];
        let mut speech = bundle
            .speech
            .open(ctx(), stream::iter([pcm.clone()]).boxed());
        tokio::select! {
            item = speech.try_next() => assert_eq!(item.unwrap(),Some(SpeechEvent::Audio(pcm))),
            _ = listener.accept() => panic!("speech opened a second Live socket"),
        }
        let read_setup = async {
            let socket = listener.accept().await.unwrap().0;
            let mut ws = accept_hdr_async(socket, |request: &Request, response: Response| {
                assert_eq!(request.uri().path(), probe.path());
                Ok(response)
            })
            .await
            .unwrap();
            let frame = ws.next().await.unwrap().unwrap();
            let setup: Value = serde_json::from_slice(&frame.into_data()).unwrap();
            assert_eq!(setup["setup"]["model"], format!("models/{model}"));
        };
        let mut brain = bundle.brain.open(ctx(), stream::pending().boxed());
        tokio::select! {
            _ = read_setup => {}
            _ = brain.next() => panic!("missing Live setup for {model}"),
        }
    }
}

#[test]
fn incompatible_live_roles_are_rejected_before_opening_sockets() {
    for (model, endpoint) in [("other", "ws://127.0.0.1:1"), ("voice", "ws://127.0.0.1:2")] {
        let config = RoutingConfig::from_toml_str(&format!(
            r#"
            [routing]
            speech = "speech"
            brain = "brain"
            motor = "direct"
            verify = "os"
            [profiles.speech]
            adapter = "gemini-live"
            endpoint = "{endpoint}"
            model = "{model}"
            api_key_env = "CARGO_PKG_NAME"
            [profiles.brain]
            adapter = "gemini-live"
            endpoint = "ws://127.0.0.1:1"
            model = "voice"
            api_key_env = "CARGO_PKG_NAME"
        "#
        ))
        .unwrap();
        assert!(
            matches!(build_models(&config), Err(ModelError::Config(reason)) if reason.contains("Gemini Live") && reason.contains("speech") && reason.contains("brain"))
        );
    }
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
    let example = deskdive::config::AppConfig::from_file("deskdive.example.toml").unwrap();
    assert_eq!(example.version, Some(1));
    assert_eq!(
        example.routing.brain,
        deskdive::config::RoleRoute::WithModel {
            provider: "shared".into(),
            model: "deepseek-chat".into(),
        }
    );
    assert_eq!(
        example.routing.verify,
        deskdive::config::RoleRoute::WithModel {
            provider: "shared".into(),
            model: "deepseek-reasoner".into(),
        }
    );
    assert_eq!(
        example.routing.decide,
        deskdive::config::RoleRoute::Named("local".into())
    );
    assert_eq!(
        example.routing.motor,
        deskdive::config::RoleRoute::Named("direct".into())
    );
    assert_eq!(
        example.providers["shared"].credential_name.as_deref(),
        Some("work")
    );
    let projected =
        RoutingConfig::from_toml_str(&std::fs::read_to_string("deskdive.example.toml").unwrap())
            .unwrap();
    assert!(projected.profiles.contains_key("shared"));
    assert_eq!(
        projected.profiles["shared"].api_key_env.as_deref(),
        Some("DEEPSEEK_API_KEY")
    );

    let mut config = RoutingConfig::from_toml_str(
        r#"
        [routing]
        speech = "disabled"
        brain = "fast"
        motor = "direct"
        verify = "os"

        [profiles.fast]
        adapter = "deepseek-chat"
        thinking = false

        [profiles.reason]
        adapter = "deepseek-chat"
        thinking = true
        reasoning_effort = "low"

        [profiles.grounder]
        adapter = "openai-grounding"
        model = "Qwen/Qwen3.5-4B"
        endpoint = "http://127.0.0.1:8001/v1"

        [profiles.dexter]
        adapter = "vla-msgpack"

        [profiles.vlx]
        adapter = "systemone"

        [profiles.os_then_vlx]
        adapter = "os_then_vlx"

        [profiles.live]
        adapter = "gemini-live"
        model = "gemini-4-live"

        [profiles.router]
        adapter = "aggregate"
        endpoint = "https://router.example.com/v1"
        api_key_env = "DESKDIVE_ROUTER_KEY"
        "#,
    )
    .unwrap();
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

#[tokio::test]
async fn app_config_vision_tool_guards_and_no_midstream_text_replay() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let store = deskdive::config::EnvFileStore::new(temp.path().join("env"));
    let app = deskdive::config::AppConfig::from_toml_str(&format!(
        r#"
        version = 1
        [routing]
        speech = "disabled"
        brain = "openai"
        motor = "grounder"
        verify = "os"
        [providers.openai]
        kind = "openai"
        model = "gpt-4o"
        endpoint = "{endpoint}"
        api_key_env = "CARGO_PKG_NAME"
        vision_max_edge = 512
        vision_detail = "low"
        [providers.grounder]
        kind = "openai-grounding"
        model = "qwen"
        endpoint = "{endpoint}"
    "#
    ))
    .unwrap();
    let brain = deskdive::models::routing::build_models_for_app(&app, &store)
        .unwrap()
        .brain;

    let input = stream::iter([
        BrainInput::Observation {
            observation: screen(1),
            scene_revision: 0,
        },
        BrainInput::Text("go".into()),
    ])
    .boxed();
    let client = tokio::spawn({
        let brain = brain.clone();
        async move { brain.open(ctx(), input).try_collect::<Vec<_>>().await }
    });

    // 1. Rejects JSON coordinates inside grounded query and passes vision_detail = "low", then retries bad tool call (empty `text`), then succeeds.
    let (socket, _, body) = tokio::time::timeout(
        Duration::from_secs(3),
        read_request(&listener, "chat/completions"),
    )
    .await
    .expect("req1");
    let body: Value = serde_json::from_slice(&body).unwrap();
    let parts = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(parts[1]["image_url"]["detail"], "low");
    let args1 = serde_json::json!({"target": {"query": "{\"bounds\":[0,0,10,10]}"}}).to_string();
    let sse1 = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({
            "choices": [{
                "delta": {"tool_calls": [{"index": 0, "id": "c1", "type": "function", "function": {"name": "click", "arguments": args1}}]},
                "finish_reason": "tool_calls"
            }]
        })
    );
    respond(socket, "text/event-stream", &sse1).await;

    let (socket, _, body) = tokio::time::timeout(
        Duration::from_secs(3),
        read_request(&listener, "chat/completions"),
    )
    .await
    .expect("req2");
    let feedback = |body: &[u8], id: &str| -> Value {
        let request: Value = serde_json::from_slice(body).unwrap();
        let message = request["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(message["role"], "tool");
        assert_eq!(message["tool_call_id"], id);
        serde_json::from_str(message["content"].as_str().unwrap()).unwrap()
    };
    assert_eq!(feedback(&body, "c1")["code"], "TARGET_MODE_MISMATCH");
    let args2 = serde_json::json!({"text": ""}).to_string();
    let sse2 = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({
            "choices": [{
                "delta": {"tool_calls": [{"index": 0, "id": "c2", "type": "function", "function": {"name": "text", "arguments": args2}}]},
                "finish_reason": "tool_calls"
            }]
        })
    );
    respond(socket, "text/event-stream", &sse2).await;

    let (socket, _, body) = tokio::time::timeout(
        Duration::from_secs(3),
        read_request(&listener, "chat/completions"),
    )
    .await
    .expect("req3");
    let rejected = feedback(&body, "c2");
    assert_eq!(rejected["code"], "INVALID_TOOL_ARGUMENTS");
    assert!(
        rejected["error"]
            .as_str()
            .unwrap()
            .contains("Text must not be empty"),
        "{rejected}"
    );
    respond(
        socket,
        "text/event-stream",
        "data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\ndata: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    )
    .await;
    let events = tokio::time::timeout(Duration::from_secs(3), client)
        .await
        .expect("client1")
        .unwrap()
        .unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, BrainEvent::TextDelta(t) if t == "done"))
    );

    // 2. Mid-stream 429 rate_limit_exceeded after TextDelta("ok") must NOT retry/duplicate text.
    let input2 = stream::iter([BrainInput::Text("hello".into())]).boxed();
    let mut ctx2 = ctx();
    ctx2.session_id = "test-2".into();
    let client2 = tokio::spawn(brain.open(ctx2, input2).try_collect::<Vec<_>>());
    let (mut socket, _, _) = tokio::time::timeout(
        Duration::from_secs(3),
        read_request(&listener, "chat/completions"),
    )
    .await
    .expect("req4");
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
        "data: {\"error\":{\"code\":\"rate_limit_exceeded\"}}\n\n"
    );
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
        sse.len()
    );
    socket.write_all(reply.as_bytes()).await.unwrap();
    drop(socket);
    assert!(
        tokio::time::timeout(Duration::from_secs(3), client2)
            .await
            .expect("client2")
            .unwrap()
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn app_memory_does_not_override_a_disabled_default_session() {
    use deskdive::{
        config::{AppConfig, EnvFileStore, EpochSnapshot, MemoryRevision, MemorySnapshot},
        models::{
            ConnectionId,
            brain::{
                EpochRotation,
                history::{EpochId, EpochRotationReason},
            },
            routing::build_models_for_app,
        },
    };
    let app = AppConfig::from_toml_str(
        r#"
        version=1
        [routing]
        speech="disabled"
        brain="local"
        [providers.local]
        kind="openai"
        model="fixture"
        endpoint="http://127.0.0.1:8080/v1"
        [memory]
        enabled=true
    "#,
    )
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(root.path().join("env"));
    let brain = build_models_for_app(&app, &store).unwrap().brain;
    let flush = BrainInput::FlushEpoch {
        rotation: EpochRotation {
            connection_id: ConnectionId(1),
            prompt_epoch: EpochId(1),
            reason: EpochRotationReason::MemoryReloaded,
        },
        replacement: Arc::new(EpochSnapshot {
            execution_mode: Default::default(),
            anchors: Default::default(),
            summary: String::new(),
            memory: Some(MemorySnapshot {
                profile: Default::default(),
                revision: MemoryRevision(1),
                text: "private".into(),
            }),
        }),
    };
    let mut session = ctx();
    session.memory.enabled = false;
    let result = brain
        .open(session, stream::iter([flush]).boxed())
        .try_next()
        .await;
    assert!(
        matches!(result, Err(ModelError::Config(reason)) if reason == "Memory profile mismatch")
    );
}

#[tokio::test]
async fn app_routes_qwen_with_cached_profile_and_guide_policy() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = deskdive::config::AppConfig::from_toml_str(&format!(
        r#"
        version=1
        [routing]
        brain="omni"
        speech="passthrough"
        [providers.omni]
        kind="qwen-omni-realtime"
        model="qwen3.8-omni-flash-realtime"
        endpoint="ws://{}"
        api_key_env="CARGO_PKG_NAME"
        cache={{cache_prompt=true,id_slot=7}}
        [control]
        execution_mode="guide"
        [memory]
        enabled=false
        profile="routing-fixture"
    "#,
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let profile = app.providers["omni"].profile();
    assert_eq!(profile.cache.as_ref().unwrap().id_slot, Some(7));
    let home = tempfile::tempdir().unwrap();
    let store = deskdive::config::EnvFileStore::new(home.path().join("env"));
    let bundle = deskdive::models::routing::build_models_for_app(&app, &store).unwrap();
    let caps = bundle.capabilities;
    assert!(caps.brain_audio_input && caps.brain_audio_output && caps.brain_video);
    let mut qwen_ctx = ctx();
    qwen_ctx.execution_mode = app.control.execution_mode;
    let mut output = bundle.brain.open(qwen_ctx, stream::pending().boxed());
    let server = async {
        let mut socket = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        socket
            .send(Message::text(r#"{"type":"session.created"}"#))
            .await
            .unwrap();
        let setup: Value =
            serde_json::from_slice(&socket.next().await.unwrap().unwrap().into_data()).unwrap();
        assert_eq!(setup["session"]["cache_prompt"], true);
        assert_eq!(setup["session"]["id_slot"], 7);
        let tools = setup["session"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "observe"));
        assert!(!tools.iter().any(|t| t["name"] == "click"));
        socket
            .send(Message::text(serde_json::json!({"type":"session.updated","session":{"turn_detection":setup["session"]["turn_detection"]}}).to_string()))
            .await
            .unwrap();
    };
    let ((), event) = tokio::join!(server, output.try_next());
    assert!(matches!(event, Ok(Some(BrainEvent::EpochStarted { .. }))));
}

#[test]
fn qwen_probe_uses_the_selected_regional_workspace_and_model() {
    let provider = deskdive::config::ProviderConfig {
        kind: "qwen-omni-realtime".into(),
        model: Some("qwen3.8-omni-flash-realtime".into()),
        region: Some(deskdive::config::QwenRegion::Singapore),
        workspace_id: Some("ws-42".into()),
        ..Default::default()
    };
    let profile = provider.profile();
    assert_eq!(profile.credential_env(), Some("DASHSCOPE_API_KEY"));
    assert_eq!(
        profile.probe_url().unwrap().as_str(),
        "wss://ws-42.ap-southeast-1.maas.aliyuncs.com/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime"
    );
}

#[tokio::test]
async fn doctor_auth_attempts_each_realtime_route_once_and_never_prints_credentials() {
    for (adapter, success) in [
        ("qwen-omni-realtime", true),
        ("gemini-live", true),
        ("gemini-live", false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
            version=1
            [routing]
            brain="live"
            [providers.live]
            kind="{adapter}"
            api_key_env="TEST_AUTH"
            endpoint="ws://{}"
            model="fixture"
        "#,
                listener.local_addr().unwrap()
            ),
        )
        .unwrap();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_deskdive"));
        command
            .env_clear()
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("TEST_AUTH", "private-fixture")
            .args(["doctor", "--auth", "--json", "--config"])
            .arg(path);
        #[cfg(windows)]
        for key in [
            "SystemRoot",
            "WINDIR",
            "SYSTEMDRIVE",
            "PATH",
            "TEMP",
            "TMP",
            "COMSPEC",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let serve = async {
            let (tcp, _) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let result = accept_hdr_async(tcp, |req: &Request, res: Response| {
                assert!(!req.uri().to_string().contains("private-fixture"));
                if adapter == "gemini-live" {
                    assert_eq!(req.headers()["x-goog-api-key"], "private-fixture");
                } else {
                    assert_eq!(req.headers()["authorization"], "Bearer private-fixture");
                }
                if success {
                    Ok(res)
                } else {
                    Err(tokio_tungstenite::tungstenite::http::Response::builder()
                        .status(503)
                        .body(Some("private-fixture".to_string()))
                        .unwrap())
                }
            })
            .await;
            if success {
                let mut ws = result.unwrap();
                if adapter == "gemini-live" {
                    let setup: Value =
                        serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data())
                            .unwrap();
                    assert_eq!(setup["setup"]["model"], "models/fixture");
                    assert!(setup["setup"].get("systemInstruction").is_none());
                    ws.send(Message::text(r#"{"setupComplete":{}}"#))
                        .await
                        .unwrap();
                } else {
                    ws.send(Message::text(r#"{"type":"session.created"}"#))
                        .await
                        .unwrap();
                    let update: Value =
                        serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data())
                            .unwrap();
                    let detection = serde_json::json!({"type":"semantic_vad","create_response":false,"interrupt_response":true});
                    assert_eq!(
                        update,
                        serde_json::json!({"type":"session.update","session":{"modalities":["text","audio"],"turn_detection":detection}})
                    );
                    ws.send(Message::text(serde_json::json!({"type":"session.updated","session":{"turn_detection":detection}}).to_string())).await.unwrap();
                }
                assert!(ws.next().await.unwrap().unwrap().is_close());
            }
        };
        let ((), output) = tokio::join!(serve, command.output());
        let output = output.unwrap();
        for bytes in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(bytes).contains("private-fixture"));
        }
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["status"], if success { "ok" } else { "issues" });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn qwen_auth_requires_session_updated_even_after_session_created() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let home = tempfile::tempdir().unwrap();
    let store = deskdive::config::EnvFileStore::new(home.path().join("env"));
    let provider = deskdive::config::ProviderConfig {
        kind: "qwen-omni-realtime".into(),
        endpoint: Some(format!("ws://{}", listener.local_addr().unwrap())),
        api_key_env: Some("CARGO_PKG_NAME".into()),
        ..Default::default()
    };
    let serve = async {
        let mut ws = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        ws.send(Message::text(r#"{"type":"session.created"}"#))
            .await
            .unwrap();
        ws.close(None).await.unwrap();
    };
    let ((), authenticated) = tokio::join!(
        serve,
        deskdive::models::routing::authenticate_realtime(&provider, &store)
    );
    assert!(!authenticated);
}

#[tokio::test]
async fn aggregate_usage_stops_a_paid_http_correction_at_the_ceiling() {
    use deskdive::models::BudgetGuard;
    use serde_json::json;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let brain = grounded_gateway(&format!("http://{}/v1", listener.local_addr().unwrap()));
    let metered = brain.clone();
    let mut context = ctx();
    context.budget = Some(BudgetGuard::new(move || metered.usage().input_tokens >= 10));
    let input = stream::iter([BrainInput::Text("go".into())]).boxed();
    let mut events = brain.open(context, input);
    let mut bad = gateway_update(
        1,
        json!({"ready":{"move":{"target":{"point":{"x":0.5,"y":0.5}}}}}),
    );
    bad["usage"] = json!({"input_tokens":10});
    let server = async {
        serve(&listener, "brain", "deskdive", &bad.to_string()).await;
        listener.accept().await.unwrap()
    };
    tokio::select! {
        result = events.try_next() => assert!(matches!(result, Err(ModelError::Unavailable(message)) if message == "Session spending limit reached")),
        _ = server => panic!("gateway issued a paid correction after exhausting the budget"),
    }
    assert_eq!(brain.usage().retries, 0);
}

#[tokio::test]
async fn local_decider_distinguishes_instructions_and_requires_the_configured_wake_word() {
    use deskdive::models::{AddressabilityVerdict::*, Decider, LocalDecider};
    let local = LocalDecider::default();
    for (phrase, expected) in [
        ("Please open Settings", Command),
        ("点击保存", Command),
        ("um", Ignore),
        ("I was talking to Sam", Ignore),
        ("maybe that one?", Uncertain),
    ] {
        assert_eq!(
            local.addressability(ctx(), phrase.into()).await.unwrap(),
            expected
        );
    }
    let awake = LocalDecider {
        wake_words: vec!["Desk".into()],
    };
    for (phrase, expected) in [
        ("click Save", Ignore),
        ("Desktop click Save", Ignore),
        ("Desk, click Save", Command),
    ] {
        assert_eq!(
            awake.addressability(ctx(), phrase.into()).await.unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn local_decider_requires_clear_visual_and_label_evidence_and_reviews_risk() {
    use deskdive::{
        control::Update,
        models::{
            Decider, LocalDecider, RerankInput, RerankVerdict, RiskEscalation, RiskInput,
            VerifyFramesInput,
        },
    };
    let local = LocalDecider::default();
    for (shade, expected) in [(0, 0), (30, 1), (255, 2)] {
        let input = VerifyFramesInput {
            before: screen(1).frame,
            after: Arc::new(image::RgbaImage::from_pixel(8, 4, image::Rgba([shade; 4]))),
            expected_effect: "changed".into(),
            stop_condition: None,
        };
        let actual = match local.verify_frames(ctx(), input).await.unwrap() {
            Verdict::Contradicted { .. } => 0,
            Verdict::Uncertain { .. } => 1,
            Verdict::Confirmed { .. } => 2,
        };
        assert_eq!(actual, expected);
    }
    for (first, expected) in [
        ("Save as", RerankVerdict::Selected { index: 1 }),
        ("SAVE", RerankVerdict::Uncertain),
    ] {
        let input = RerankInput {
            query: "Save".into(),
            candidates: vec![first.into(), " save ".into()],
            frame: None,
        };
        assert_eq!(
            local.rerank_candidates(ctx(), input).await.unwrap(),
            expected
        );
    }
    for (intent, expected) in [
        ("delete", RiskEscalation::Review),
        ("open", RiskEscalation::Allow),
    ] {
        let input = RiskInput {
            update: Update::SemanticAction {
                intent: intent.into(),
                target: "folder".into(),
                expected_effect: "folder changed".into(),
            },
            frame: None,
        };
        assert_eq!(local.risk_escalation(ctx(), input).await.unwrap(), expected);
    }
}

#[tokio::test]
async fn app_decider_composes_local_with_keyless_sglang_and_legacy_stays_inert() {
    use deskdive::{
        config::{AppConfig, EnvFileStore},
        models::{AddressabilityVerdict::*, routing::build_models_for_app},
    };
    let store = EnvFileStore::new("unused");
    let legacy = build_models(&RoutingConfig::default()).unwrap();
    assert_eq!(
        legacy
            .decider
            .addressability(ctx(), "click Save".into())
            .await
            .unwrap(),
        Uncertain
    );
    let app = AppConfig::from_toml_str("version=1\n[routing]\ndecide='local'").unwrap();
    let bundle = build_models_for_app(&app, &store).unwrap();
    assert_eq!(
        bundle
            .decider
            .addressability(ctx(), "click Save".into())
            .await
            .unwrap(),
        Command
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut app = AppConfig::from_toml_str(
        r#"version=1
[providers.short]
kind="sglang-omni"
model="local"
[routing]
brain="short"
decide="short"
motor="short"
verify="short"
"#,
    )
    .unwrap();
    let profile = app
        .resolve_role("decide", &store)
        .unwrap()
        .unwrap()
        .provider
        .profile();
    assert_eq!(profile.endpoint_url().unwrap(), "http://127.0.0.1:30000/v1");
    assert_eq!(profile.credential_env(), None);
    app.providers.get_mut("short").unwrap().endpoint =
        Some(format!("http://{}/v1", listener.local_addr().unwrap()));
    let bundle = build_models_for_app(&app, &store).unwrap();
    let server = tokio::spawn(async move {
        let (socket, header, body) = read_request(&listener, "chat/completions").await;
        assert!(!header.to_lowercase().contains("authorization:"));
        assert!(String::from_utf8(body).unwrap().contains("that one"));
        respond(socket, "application/json", r#"{"verdict":"ignore"}"#).await;
    });
    for (phrase, expected) in [
        ("click Save", Command),
        ("thanks", Ignore),
        ("that one?", Ignore),
    ] {
        assert_eq!(
            bundle
                .decider
                .addressability(ctx(), phrase.into())
                .await
                .unwrap(),
            expected
        );
    }
    server.await.unwrap();
}

#[tokio::test]
async fn decider_ranks_specific_labels_and_reviews_missing_visual_targets_and_batches() {
    use deskdive::{
        control::{Action, ActionBlock, ActionBlockStep, Update},
        models::{Decider, LocalDecider, RerankInput, RerankVerdict, RiskEscalation, RiskInput},
    };
    let d = LocalDecider::default();
    for (labels, expected) in [
        (["Close", "Save"], RerankVerdict::Selected { index: 1 }),
        (["Save as", "Save copy"], RerankVerdict::Uncertain),
    ] {
        let input = RerankInput {
            query: "the Save button".into(),
            candidates: labels.map(str::to_owned).to_vec(),
            frame: None,
        };
        assert_eq!(d.rerank_candidates(ctx(), input).await.unwrap(), expected);
    }
    let click = |q: &str| {
        Update::Ready(Action::Click {
            target: Target::Query(q.into()),
            button: deskdive::desktop::MouseButton::Left,
            count: 1,
        })
    };
    let batch = ActionBlock::new(vec![
        ActionBlockStep::TypeText {
            text: "hello".into(),
        },
        ActionBlockStep::PressKey {
            chord: vec!["Enter".into()],
        },
    ])
    .unwrap();
    for (update, frame) in [
        (click("unknown payment button"), None),
        (click("Open"), Some(screen(1).frame)),
        (Update::Block(batch), None),
    ] {
        assert_eq!(
            d.risk_escalation(ctx(), RiskInput { update, frame })
                .await
                .unwrap(),
            RiskEscalation::Review
        );
    }
}

#[test]
fn legacy_shared_sglang_profile_keeps_inert_decider_and_supports_visual_roles() {
    let config = RoutingConfig::from_toml_str(
        r#"
[routing]
speech="disabled"
brain="shared"
motor="shared"
verify="shared"
[profiles.shared]
adapter="sglang-omni"
model="local"
"#,
    )
    .unwrap();
    assert!(
        build_models(&config)
            .unwrap()
            .capabilities
            .visual_verification
    );
}

fn metered_routes(
    endpoint: &str,
    meter: deskdive::models::SessionMeter,
) -> deskdive::models::ModelBundle {
    use deskdive::{
        config::{AppConfig, EnvFileStore},
        models::{Catalog, RoutePlan},
    };
    let app = AppConfig::from_toml_str(&format!(
        r#"
        version=1
        [providers.p]
        kind="openai-compat"
        endpoint="{endpoint}"
        model="gpt-4o"
        [routing]
        speech="p"
        brain="p"
        motor="p"
        decide="p"
        verify="p"
    "#
    ))
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    RoutePlan::resolve(&app, &Catalog::builtin())
        .unwrap()
        .bind(
            &app,
            &EnvFileStore::new(home.path().join("env")),
            Some(meter),
        )
        .unwrap()
}

#[tokio::test]
async fn every_role_settles_into_the_same_session_before_the_next_attempt() {
    use deskdive::models::{AddressabilityVerdict, SessionMeter};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let meter = SessionMeter::new(Some(25));
    let bundle = metered_routes(
        &format!("http://{}/v1", listener.local_addr().unwrap()),
        meter.clone(),
    );
    let server = tokio::spawn(async move {
        for (role, response) in [
            ("audio/transcriptions", serde_json::json!({"text":"hello"})),
            (
                "chat/completions",
                serde_json::json!({"choices":[{"message":{"content":"hello"}}]}),
            ),
            ("chat/completions", serde_json::json!({"verdict":"ignore"})),
            ("chat/completions", serde_json::json!({"point":[0.25,0.5]})),
            (
                "chat/completions",
                serde_json::json!({"verdict":"confirmed","reason":"Done"}),
            ),
        ] {
            let (socket, _, _) = read_request(&listener, role).await;
            let mut reply = response;
            reply["usage"] = serde_json::json!({"input_tokens":2});
            respond(socket, "application/json", &reply.to_string()).await;
        }
        listener
    });
    bundle
        .speech
        .open(ctx(), stream::iter([vec![1024]]).boxed())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(meter.known_micro_usd(), 5);
    let ask = || {
        bundle
            .brain
            .open(
                ctx(),
                stream::iter([BrainInput::Text("hello".into())]).boxed(),
            )
            .try_collect::<Vec<_>>()
    };
    ask().await.unwrap();
    assert_eq!(meter.known_micro_usd(), 10);
    assert_eq!(
        bundle
            .decider
            .addressability(ctx(), "that one?".into())
            .await
            .unwrap(),
        AddressabilityVerdict::Ignore
    );
    assert_eq!(meter.known_micro_usd(), 15);
    let goal = MotorGoal::Locate {
        query: Target::Query("File".into()),
    };
    bundle
        .motor
        .run(ctx(), goal, stream::iter([screen(6)]).boxed())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(meter.known_micro_usd(), 20);
    let check = Check {
        target_roi: Some(screen(6).bounds),
        before: screen(6),
        after: screen(7),
        predicate: None,
        expected_effect: "Did File open?".into(),
        stop_condition: None,
    };
    assert!(matches!(
        bundle.verify.assess(ctx(), check).await.unwrap(),
        Verdict::Confirmed { .. }
    ));
    assert_eq!(meter.known_micro_usd(), 25);
    assert_eq!(bundle.brain.usage().input_tokens, 2);
    let listener = server.await.unwrap();
    tokio::select! {
        result=ask()=>assert!(matches!(result,Err(ModelError::Unavailable(message)) if message.contains("spending limit"))),
        _=listener.accept()=>panic!("dispatched after the fifth role exhausted the cap"),
    }
}

#[tokio::test]
async fn concurrent_paid_attempts_recheck_the_cap_after_the_first_settles() {
    use deskdive::models::SessionMeter;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let meter = SessionMeter::new(Some(5));
    let bundle = metered_routes(
        &format!("http://{}/v1", listener.local_addr().unwrap()),
        meter.clone(),
    );
    let server = async {
        let (socket, _, _) = read_request(&listener, "chat/completions").await;
        respond(
            socket,
            "application/json",
            r#"{"choices":[{"message":{"content":"hello"}}],"usage":{"prompt_tokens":2}}"#,
        )
        .await;
    };
    let request = |session: &str| {
        let mut context = ctx();
        context.session_id = session.to_owned();
        bundle
            .brain
            .open(
                context,
                stream::iter([BrainInput::Text("hi".into())]).boxed(),
            )
            .try_collect::<Vec<_>>()
    };
    let (_, a, b) = tokio::join!(server, request("one"), request("two"));
    assert!(matches!(
        (a, b),
        (Ok(_), Err(ModelError::Unavailable(_))) | (Err(ModelError::Unavailable(_)), Ok(_))
    ));
    assert_eq!(meter.known_micro_usd(), 5);
}

#[tokio::test]
async fn unpriced_remote_calls_are_refused_before_transport_only_when_capped() {
    use deskdive::{
        config::{AppConfig, EnvFileStore},
        models::{Catalog, RoutePlan, SessionMeter},
    };
    for limit in [Some(0), Some(100), None] {
        let app = AppConfig::from_toml_str(
            r#"
            version=1
            [providers.remote]
            kind="openai-compat"
            endpoint="https://example.invalid/v1"
            model="unknown"
            [routing]
            brain="remote"
        "#,
        )
        .unwrap();
        let meter = SessionMeter::new(limit);
        let home = tempfile::tempdir().unwrap();
        let plan = RoutePlan::resolve(&app, &Catalog::builtin()).unwrap();
        let bundle = plan
            .bind(
                &app,
                &EnvFileStore::new(home.path().join("env")),
                Some(meter.clone()),
            )
            .unwrap();
        if limit.is_some() {
            let result = bundle
                .brain
                .open(ctx(), stream::iter([BrainInput::Text("hi".into())]).boxed())
                .try_next()
                .await;
            let expected = if limit == Some(0) {
                "spending limit reached"
            } else {
                "Unpriced"
            };
            assert!(
                matches!(result, Err(ModelError::Unavailable(message)) if message.contains(expected))
            );
        } else {
            let deskdive::models::BrainPlan::Remote(route) = plan.brain else {
                unreachable!()
            };
            meter.reserve(&route).unwrap();
            assert!(meter.has_unknown());
        }
    }
}

#[tokio::test]
async fn routed_aggregate_applies_only_explicit_vision_max_edge() {
    use deskdive::{
        config::{AppConfig, EnvFileStore},
        models::routing::build_models_for_app,
    };
    for (limit, expected) in [(None, (1024, 512)), (Some(500), (500, 250))] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let vision = limit
            .map(|edge| format!("vision_max_edge={edge}"))
            .unwrap_or_default();
        let app = AppConfig::from_toml_str(&format!(
            r#"
            version=1
            [routing]
            brain="router"
            [providers.router]
            kind="aggregate"
            endpoint="http://{}/v1"
            api_key_env="CARGO_PKG_NAME"
            {vision}
        "#,
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let home = tempfile::tempdir().unwrap();
        let brain = build_models_for_app(&app, &EnvFileStore::new(home.path().join("env")))
            .unwrap()
            .brain;
        let server = tokio::spawn(async move {
            let (socket, header, body) = read_request(&listener, "brain").await;
            assert!(
                header
                    .lines()
                    .any(|line| line.starts_with("authorization: Bearer "))
            );
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["input"]["type"], "observation");
            let jpeg = body["input"]["observation"]["jpeg"].as_str().unwrap();
            let bytes = STANDARD.decode(jpeg).unwrap();
            let image = image::load_from_memory(&bytes).unwrap();
            assert_eq!((image.width(), image.height()), expected);
            respond(socket, "application/x-ndjson", r#"{"type":"finished"}"#).await;
        });
        let observation = Observation {
            observation_id: 9,
            captured_at: Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1024,
                height: 512,
            },
            frame: Arc::new(image::RgbaImage::new(1024, 512)),
            monitors: vec![],
            active_window: None,
            pointer: None,
        };
        let events = brain
            .open(
                ctx(),
                stream::iter([BrainInput::Observation {
                    observation,
                    scene_revision: 4,
                }])
                .boxed(),
            )
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(events, [BrainEvent::Finished]);
        server.await.unwrap();
    }
}

#[tokio::test]
async fn aggregate_rechecks_guide_after_a_mode_switch_even_for_raw_blocks() {
    use deskdive::{
        config::{AppConfig, EnvFileStore},
        control::ExecutionMode,
        models::routing::build_models_for_app,
    };
    use serde_json::json;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = AppConfig::from_toml_str(&format!(
        r#"
        version=1
        [routing]
        brain="router"
        [providers.router]
        kind="aggregate"
        endpoint="http://{}/v1"
        api_key_env="CARGO_PKG_NAME"
        [control]
        action_block_enabled=true
    "#,
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let brain = build_models_for_app(&app, &EnvFileStore::new(home.path().join("env")))
        .unwrap()
        .brain;
    let server = tokio::spawn(async move {
        for turn in 0..3 {
            let (socket, _, body) = read_request(&listener, "brain").await;
            let body: Value = serde_json::from_slice(&body).unwrap();
            let tools = body["tools"].as_array().unwrap();
            assert_eq!(tools.iter().any(|t| t["name"] == "action_block"), turn == 0);
            let event = match turn {
                0 => json!({"type":"finished"}),
                1 => gateway_update(1, json!({"block":[{"wait":{"ms":50}}]})),
                _ => {
                    assert_eq!(body["input"]["type"], "tool_result");
                    assert_eq!(body["input"]["command_id"], "tool-1");
                    assert!(body["input"]["result"].to_string().contains("Guide"));
                    json!({"type":"finished"})
                }
            };
            respond(socket, "application/json", &event.to_string()).await;
        }
    });
    for mode in [ExecutionMode::Standard, ExecutionMode::Guide] {
        let mut context = ctx();
        context.execution_mode = mode;
        let events = brain
            .open(
                context,
                stream::iter([BrainInput::Text("go".into())]).boxed(),
            )
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(events, [BrainEvent::Finished]);
    }
    server.await.unwrap();
}

#[test]
fn fixed_endpoint_defaults_match_catalog_and_pricing() {
    let catalog = deskdive::models::Catalog::builtin();
    let ds = deskdive::config::ProviderConfig {
        kind: "deepseek-chat".into(),
        ..Default::default()
    };
    assert_eq!(catalog.effective_model(&ds), Some("deepseek-chat"));
    let ds_plain = deskdive::config::ProviderConfig {
        kind: "deepseek".into(),
        ..Default::default()
    };
    assert_eq!(catalog.effective_model(&ds_plain), Some("deepseek-chat"));
    let gemini = deskdive::config::ProviderConfig {
        kind: "gemini-live".into(),
        ..Default::default()
    };
    assert_eq!(catalog.effective_model(&gemini), Some("gemini-4-live"));
    let qwen = deskdive::config::ProviderConfig {
        kind: "qwen-omni-realtime".into(),
        workspace_id: Some("ws-1".into()),
        ..Default::default()
    };
    let qwen_model = catalog.effective_model(&qwen).unwrap();
    assert_eq!(qwen_model, "qwen3.8-omni-flash-realtime");
    let usage = deskdive::models::brain::Usage {
        input_tokens: 1000,
        output_tokens: 500,
        ..Default::default()
    };
    assert!(
        deskdive::telemetry::quote_micro_usd("qwen-omni-realtime", qwen_model, &usage).is_some()
    );
    assert!(deskdive::telemetry::quote_micro_usd("deepseek", "deepseek-chat", &usage).is_some());
    let profile = deskdive::models::ProfileConfig {
        adapter: "qwen-omni-realtime".into(),
        model: None,
        endpoint: Some("wss://example.invalid".into()),
        api_key_env: Some("CARGO_PKG_NAME".into()),
        thinking: None,
        reasoning_effort: None,
        cache: None,
    };
    assert!(
        deskdive::models::routing::build_models(&deskdive::models::RoutingConfig {
            routing: deskdive::models::Routes {
                speech: "passthrough".into(),
                brain: "qwen".into(),
                motor: "direct".into(),
                verify: "os".into(),
            },
            profiles: [("qwen".into(), profile)].into_iter().collect(),
            verify_roi: None,
        })
        .is_ok()
    );
    let qwen_ws = deskdive::models::routing::build_models_for_app(
        &deskdive::config::AppConfig::from_toml_str(
            "version=1\n[routing]\nspeech='passthrough'\nbrain='qwen'\n[providers.qwen]\nkind='qwen-omni-realtime'\nendpoint='wss://example.invalid'\napi_key_env='CARGO_PKG_NAME'\n",
        )
        .unwrap(),
        &deskdive::config::EnvFileStore::new(tempfile::tempdir().unwrap().path().join("env")),
    );
    assert!(qwen_ws.is_ok(), "{:?}", qwen_ws.err());
}
