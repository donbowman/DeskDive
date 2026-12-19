use deskdive::daemon::*;
#[tokio::test]
async fn a_late_release_cannot_displace_the_controller_after_pause_and_resume() {
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let control = server.control();
    let first = control
        .acquire_grant(GrantOwner::Voice, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        server.request(IpcRequest::Pause).await,
        IpcResponse::Accepted
    );
    assert_eq!(
        server.request(IpcRequest::Resume).await,
        IpcResponse::Accepted
    );
    let second = control
        .acquire_grant(GrantOwner::Tui, None)
        .await
        .unwrap()
        .unwrap();
    control.release_grant(first.id).await.unwrap();
    let action = IpcRequest::Submit {
        envelope: support::envelope(&control.status().await.unwrap()),
        owner: Some(GrantOwner::Mcp),
        update: deskdive::control::Update::Ready(deskdive::control::Action::Text("draft".into())),
    };
    assert_eq!(
        server.request(action.clone()).await,
        IpcResponse::Busy {
            owner: GrantOwner::Tui
        }
    );
    control.release_grant(second.id).await.unwrap();
    assert!(matches!(
        server.request(action).await,
        IpcResponse::Submitted(deskdive::host::SubmissionOutcome::Applied { .. })
    ));
}

// Keep process-global home changes out of the test runner and its other tests.
fn isolated_home(name: &str) -> bool {
    if std::env::var("DESKDIVE_HOME_TEST").as_deref() == Ok(name) {
        return true;
    }
    let home = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--test-threads=1", "-q"])
        .env("DESKDIVE_HOME_TEST", name)
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    false
}

mod uplink_tests {
    #[cfg(unix)]
    pub(super) mod wire {
        use super::*;
        use deskdive::{
            control::CommandOutcome,
            daemon::{AgentPermissionDecision as Decision, JobRef, UplinkAdaptor, UplinkEvent},
        };
        use std::{sync::Arc, time::Duration};

        pub(crate) fn agent(
            kind: UplinkKind,
            script: &str,
        ) -> (tempfile::TempDir, Arc<dyn UplinkAdaptor>) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("stdio fixture.py");
            let prelude = r#"
import json
def read(): return json.loads(input())
def send(**frame): print(json.dumps(frame), flush=True)
def rpc(**frame): send(jsonrpc="2.0", **frame)
"#;
            std::fs::write(&path, format!("{prelude}{script}")).unwrap();
            let agent = from_config(&UplinkConfig {
                enabled: true,
                kind,
                executable: "python3".into(),
                argv: vec![path.to_str().unwrap().into()],
            })
            .unwrap();
            (dir, agent)
        }

        async fn next(agent: &Arc<dyn UplinkAdaptor>) -> UplinkEvent {
            tokio::time::timeout(Duration::from_secs(3), agent.next_event())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        }

        #[tokio::test]
        async fn local_task_stream_filters_jobs_and_fails_on_eof() {
            let (_dir, agent) = agent(
                UplinkKind::LocalStream,
                r#"
req=read()
assert req["type"]=="prompt"
job=req["job_ref"]
if req["text"]=="crash": raise SystemExit
send(type="finished",job_ref="other",outcome="completed")
send(type="progress",job_ref=job,message=req["text"])
assert read()=={"type":"steer","job_ref":job,"text":"more"}
send(type="finished",job_ref=job,outcome="planned")
"#,
            );
            assert!(!agent.capabilities().permissions);
            let job = agent.prompt("go".into()).await.unwrap().job_ref;
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Progress {
                    job_ref: job,
                    message: "go".into()
                }
            );
            agent.steer(job, "more".into()).await.unwrap();
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: job,
                    outcome: CommandOutcome::Planned
                }
            );
            let another = agent.prompt("crash".into()).await.unwrap().job_ref;
            assert_ne!(another, job);
            assert!(agent.cancel_job(job).await.is_err());
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: another,
                    outcome: CommandOutcome::Failed
                }
            );
        }

        #[tokio::test]
        async fn codex_steers_the_active_turn_and_ignores_other_turns() {
            let preset = deskdive::daemon::local_stream::codex_app_server();
            assert_eq!(preset.argv, ["app-server"]);
            assert!(!preset.enabled);
            let (_dir, agent) = agent(
                preset.kind,
                r#"
def accept(method, result):
    req=read()
    assert req["method"]==method
    send(id=req["id"],result=result)
    return req["params"]
accept("initialize",{})
assert read()["method"]=="initialized"
accept("thread/start",{"thread":{"id":"thread"}})
start=accept("turn/start",{"turn":{"id":"current"}})
assert start["threadId"]=="thread" and start["input"][0]["text"]=="go"
send(method="turn/completed",params={"threadId":"thread","turn":{"id":"other","status":"failed"}})
send(method="item/agentMessage/delta",params={"threadId":"thread","turnId":"current","delta":"hello"})
params=accept("turn/steer",{"turnId":"current"})
assert params["expectedTurnId"]=="current" and params["input"][0]["text"]=="more"
send(method="turn/completed",params={"threadId":"thread","turn":{"id":"current","status":"completed"}})
"#,
            );
            let job = agent.prompt("go".into()).await.unwrap().job_ref;
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Progress {
                    job_ref: job,
                    message: "hello".into()
                }
            );
            agent.steer(job, "more".into()).await.unwrap();
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: job,
                    outcome: CommandOutcome::Completed
                }
            );
        }

        #[tokio::test]
        async fn cancellation_is_scoped_and_closes_the_pending_permission() {
            let (dir, agent) = agent(
                UplinkKind::Acp,
                &format!(
                    "{ACP}{}",
                    r#"
import pathlib
assert read()=={"method":"session/cancel","jsonrpc":"2.0","params":{"sessionId":"s"}}
assert read()=={"jsonrpc":"2.0","id":82,"result":{"outcome":{"outcome":"cancelled"}}}
pathlib.Path(__file__).with_name("cancelled").touch()
"#
                ),
            );
            let job = agent.prompt("go".into()).await.unwrap().job_ref;
            assert!(matches!(next(&agent).await, UplinkEvent::Progress { .. }));
            let UplinkEvent::Permission(req) = next(&agent).await else {
                panic!("expected permission")
            };
            assert!(
                agent
                    .cancel_job(JobRef(uuid::Uuid::new_v4()))
                    .await
                    .is_err()
            );
            agent.cancel_job(job).await.unwrap();
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: job,
                    outcome: CommandOutcome::Cancelled
                }
            );
            assert!(dir.path().join("cancelled").exists());
            assert!(
                agent
                    .decide_permission(job, req.request_id, Decision::Cancelled)
                    .await
                    .is_err()
            );
        }

        pub(crate) const ACP: &str = r#"
req=read()
assert req["method"]=="initialize" and req["params"]["protocolVersion"]==1
rpc(id=req["id"],result={"protocolVersion":1,"agentCapabilities":{}})
req=read()
assert req["method"]=="session/new" and req["params"]["mcpServers"]==[]
rpc(id=req["id"],result={"sessionId":"s"})
req=read()
assert req["method"]=="session/prompt" and req["params"]["sessionId"]=="s"
rpc(method="session/update",params={"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"working"}}})
def ask():
    rpc(id=82,method="session/request_permission",params={"sessionId":"s","toolCall":{"title":"Build","toolCallId":"t"},"options":[{"kind":"allow_always","optionId":"all"},{"kind":"allow_once","optionId":"once"},{"kind":"reject_once","optionId":"deny"}]})
ask()
"#;

        #[tokio::test]
        async fn acp_serializes_steering_and_only_replies_to_current_offers() {
            let (_dir, agent) = agent(
                UplinkKind::Acp,
                &format!(
                    "{ACP}{}",
                    r#"
assert read()=={"jsonrpc":"2.0","id":82,"result":{"outcome":{"outcome":"selected","optionId":"once"}}}
rpc(id=req["id"],result={"stopReason":"end_turn"})
again=read()
assert again["id"]!=req["id"] and again["method"]=="session/prompt" and again["params"]["prompt"][0]["text"]=="more"
ask()
assert read()["result"]["outcome"]=={"outcome":"selected","optionId":"deny"}
rpc(id=again["id"],result={"stopReason":"end_turn"})
"#
                ),
            );
            let job = agent.prompt("go".into()).await.unwrap().job_ref;
            assert!(agent.prompt("busy".into()).await.is_err());
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Progress {
                    job_ref: job,
                    message: "working".into()
                }
            );
            let UplinkEvent::Permission(req) = next(&agent).await else {
                panic!("expected permission")
            };
            assert_eq!(req.job_ref, job);
            assert_eq!(req.title, "Build");
            agent.steer(job, "more".into()).await.unwrap();
            let allow = Decision::AllowOnce {
                option_id: "once".into(),
            };
            assert!(
                agent
                    .decide_permission(
                        job,
                        req.request_id.clone(),
                        Decision::AllowOnce {
                            option_id: "all".into()
                        }
                    )
                    .await
                    .is_err()
            );
            assert!(
                agent
                    .decide_permission(
                        JobRef(uuid::Uuid::new_v4()),
                        req.request_id.clone(),
                        allow.clone()
                    )
                    .await
                    .is_err()
            );
            agent
                .decide_permission(job, req.request_id.clone(), allow.clone())
                .await
                .unwrap();
            let UplinkEvent::Permission(new) = next(&agent).await else {
                panic!("expected second permission")
            };
            assert!(
                agent
                    .decide_permission(job, req.request_id, allow)
                    .await
                    .is_err()
            );
            agent
                .decide_permission(
                    job,
                    new.request_id,
                    Decision::RejectOnce {
                        option_id: "deny".into(),
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: job,
                    outcome: CommandOutcome::Completed
                }
            );
        }
    }

    use deskdive::{
        config::{UplinkConfig, UplinkKind},
        daemon::{acp::AcpPreset, uplink::from_config},
    };

    #[test]
    fn presets_are_opt_in_and_commands_are_validated_before_launch() {
        for (preset, executable, argv) in [
            (AcpPreset::Codex, "codex-acp", vec![]),
            (AcpPreset::ClaudeCode, "claude-agent-acp", vec![]),
            (AcpPreset::QwenCode, "qwen", vec!["--acp"]),
            (AcpPreset::GeminiCli, "gemini", vec!["--acp"]),
            (AcpPreset::QoderCli, "qodercli", vec!["--acp"]),
        ] {
            let mut config = preset.config();
            assert_eq!(config.kind, UplinkKind::Acp);
            assert_eq!(config.executable, executable);
            assert_eq!(config.argv, argv);
            assert!(from_config(&config).is_err());
            config.enabled = true;
            assert!(from_config(&config).unwrap().capabilities().permissions);
        }
        for (executable, arg) in [
            ("", ""),
            ("bad\rname", ""),
            ("qwen", "bad\0arg"),
            ("gemini", "bad\narg"),
            ("tool", "--key=sk-test"),
            ("tool", "--api-key=private"),
            ("/bin/sh", "-c"),
            ("npx", "agent"),
            ("cmd.exe", "/C"),
        ] {
            assert!(
                from_config(&UplinkConfig {
                    enabled: true,
                    kind: UplinkKind::Acp,
                    executable: executable.into(),
                    argv: vec![arg.into()],
                })
                .is_err()
            );
        }
    }
}

use deskdive::{
    config::{AppConfig, persist::save_runtime_settings},
    control::{ActionPacing, ExecutionMode},
};
#[test]
fn save_preserves_comments_and_provider_references_and_refuses_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let source = "version=1\n[routing]\n[providers.shared]\nkind='openai'\napi_key_env='MY_KEY'\n# retained\n[control]\npacing='fast' # keep me\n";
    std::fs::write(&path, source).unwrap();
    let settings = RuntimeSettings {
        mode: ExecutionMode::Guide,
        pacing: ActionPacing::Calm,
        motion_trail: false,
        ..Default::default()
    };
    save_runtime_settings(&path, &settings).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("api_key_env='MY_KEY'\n# retained") && text.contains("# keep me"));
    let loaded = AppConfig::from_file(&path).unwrap();
    assert_eq!(loaded.control.execution_mode, ExecutionMode::Guide);
    assert_eq!(loaded.control.pacing, ActionPacing::Calm);
    assert!(!loaded.ui.motion_trail);
    let invalid = source.replace("MY_KEY", "sk-abcdefghijklmnopqrstuvwxyz123456");
    std::fs::write(&path, &invalid).unwrap();
    assert!(save_runtime_settings(&path, &settings).is_err());
    assert_eq!(std::fs::read_to_string(path).unwrap(), invalid);
}

#[path = "control_support.rs"]
pub mod support;
use deskdive::{
    overlay::{FakeOverlay, panel::PanelAction},
    telemetry::JsonlLedger,
};
use std::sync::Arc;
async fn resident(dir: &std::path::Path) -> DaemonServer {
    let control = Arc::new(support::Harness::default()).start().await;
    DaemonServer::new(
        control,
        Arc::new(FakeOverlay::new()),
        dir.join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.join("ledger")).unwrap(),
    )
    .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn default_ipc_socket_serves_short_and_long_homes() {
    use std::{
        env, fs,
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
        path::PathBuf,
    };

    if let Some(expected) = env::var_os("DESKDIVE_TEST_SOCKET") {
        let endpoint = default_ipc_endpoint();
        assert_eq!(endpoint, PathBuf::from(expected));
        let server = resident(&env::home_dir().unwrap()).await;
        let task = spawn_ipc_server(&endpoint, server.clone()).unwrap();
        let dir = endpoint.parent().unwrap();
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        assert!(matches!(
            LocalIpcClient::connect_default()
                .request(IpcRequest::Status)
                .await
                .unwrap(),
            IpcResponse::Status(_)
        ));
        server.cancellation_token().cancel();
        task.await.unwrap().unwrap();
        return;
    }

    let root = tempfile::tempdir_in("/tmp").unwrap();
    let short = root.path();
    fs::set_permissions(short, fs::Permissions::from_mode(0o700)).unwrap();
    let long = short.join("家".repeat(41));
    fs::create_dir(&long).unwrap();
    let link = short.join("link");
    symlink(short, &link).unwrap();
    let public = short.join("public");
    fs::create_dir(&public).unwrap();
    fs::set_permissions(&public, fs::Permissions::from_mode(0o777)).unwrap();

    let preferred = long.join(".config/deskdive/run/deskdive.sock");
    let hash = xxhash_rust::xxh3::xxh3_64(preferred.as_os_str().as_encoded_bytes());
    let uid = short.metadata().unwrap().uid();
    let original = short.join(".config/deskdive/run/deskdive.sock");
    let xdg = short.join(format!("deskdive-{hash:016x}/daemon.sock"));
    let fallback = PathBuf::from(format!("/tmp/deskdive-{uid}-{hash:016x}/daemon.sock"));
    let name = "default_ipc_socket_serves_short_and_long_homes";
    for (home, runtime, expected) in [
        (short, Some(short), &original),
        (&long, Some(short), &xdg),
        (&long, None, &fallback),
        (&long, Some(&link), &fallback),
        (&long, Some(&public), &fallback),
        (&long, Some(&long), &fallback),
    ] {
        let mut child = std::process::Command::new(env::current_exe().unwrap());
        child
            .args(["--exact", name, "--test-threads=1", "-q"])
            .env("HOME", home)
            .env("DESKDIVE_TEST_SOCKET", expected)
            .env_remove("XDG_RUNTIME_DIR");
        if let Some(runtime) = runtime {
            child.env("XDG_RUNTIME_DIR", runtime);
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
    }
    fs::remove_dir_all(fallback.parent().unwrap()).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn private_socket_recovers_dead_instance_and_shuts_down() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let endpoint = dir.path().join("run/local.sock");
    std::fs::create_dir(endpoint.parent().unwrap()).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&endpoint).unwrap());
    let server = resident(dir.path()).await;
    let task = spawn_ipc_server(&endpoint, server.clone()).unwrap();
    assert!(spawn_ipc_server(&endpoint, server.clone()).is_err());
    assert_eq!(
        endpoint.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        endpoint
            .parent()
            .unwrap()
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let client = LocalIpcClient::new(&endpoint);
    let IpcResponse::Status(status) = client.request(IpcRequest::Status).await.unwrap() else {
        panic!()
    };
    assert!(status.capture_regions);
    let instance = status.instance.unwrap();
    assert_eq!(&instance, server.instance());
    assert_eq!(instance.pid, std::process::id());
    assert_eq!(
        instance.protocol_version,
        deskdive::host::IPC_PROTOCOL_VERSION
    );
    assert_eq!(
        client.request(IpcRequest::Shutdown).await.unwrap(),
        IpcResponse::Accepted
    );
    task.await.unwrap().unwrap();
    assert!(!endpoint.exists());
}
#[tokio::test]
async fn settings_are_versioned_and_only_panel_can_relax_mode() {
    if !isolated_home("settings_are_versioned_and_only_panel_can_relax_mode") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let mut changes = server.settings();
    let patch = |mode| {
        IpcRequest::UpdateSettings(RuntimeSettingsPatch {
            mode: Some(mode),
            ..Default::default()
        })
    };
    assert!(matches!(
        server.request(patch(ExecutionMode::Guide)).await,
        IpcResponse::Settings(_)
    ));
    changes.changed().await.unwrap();
    assert_eq!(changes.borrow().mode, ExecutionMode::Guide);
    assert!(matches!(
        server.request(patch(ExecutionMode::Standard)).await,
        IpcResponse::Error { .. }
    ));
    let runtime = deskdive::config::default_config_dir().unwrap().join("run");
    let other = deskdive::control::DesktopClaim::try_acquire(&runtime).unwrap();
    assert!(
        matches!(server.panel_action(PanelAction::SetMode(ExecutionMode::Standard)).await,
        IpcResponse::Error { code, .. } if code == "busy")
    );
    assert_eq!(changes.borrow().mode, ExecutionMode::Guide);
    drop(other);
    assert!(matches!(
        server
            .panel_action(PanelAction::SetMode(ExecutionMode::Standard))
            .await,
        IpcResponse::Settings(_)
    ));
    assert!(deskdive::control::DesktopClaim::try_acquire(&runtime).is_err());
    assert_eq!(changes.borrow().revision, 2);
    assert_eq!(
        AppConfig::from_file(dir.path().join("config.toml"))
            .unwrap()
            .control
            .execution_mode,
        ExecutionMode::Standard
    );
}

#[tokio::test]
async fn memory_is_scoped_private_and_rejects_sensitive_lines() {
    if !isolated_home("memory_is_scoped_private_and_rejects_sensitive_lines") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let append = |text: &str| IpcRequest::MemoryAppend {
        profile: None,
        entry: text.into(),
    };
    assert!(matches!(
        server.request(append("token=private")).await,
        IpcResponse::Error { .. }
    ));
    let IpcResponse::Memory { entries, .. } = server.request(append("Use large text")).await else {
        panic!()
    };
    assert_eq!(entries, ["Use large text"]);
    let path = deskdive::config::default_config_dir()
        .unwrap()
        .join("memory/default.md");
    assert!(!dir.path().join("memory").exists());
    assert!(!dir.path().join("skins").exists());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "Use large text");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert!(
        matches!(server.request(IpcRequest::MemoryRead{profile:Some("second".parse().unwrap())}).await,IpcResponse::Memory{entries,..} if entries.is_empty())
    );
    assert!(
        matches!(server.request(IpcRequest::MemoryForget{profile:None,revision:None,index:0}).await,IpcResponse::Memory{entries,..} if entries.is_empty())
    );
    assert!(
        matches!(server.request(IpcRequest::MemoryReload).await,IpcResponse::Memory{entries,..} if entries.is_empty())
    );
    let IpcResponse::Memory { revision, .. } = server
        .request(IpcRequest::MemoryAppend {
            profile: None,
            entry: "keep line".into(),
        })
        .await
    else {
        panic!()
    };
    assert!(matches!(
        server
            .request(IpcRequest::MemoryForget {
                profile: None,
                revision: Some(deskdive::config::MemoryRevision(revision.0 + 1)),
                index: 0,
            })
            .await,
        IpcResponse::Error { code, .. } if code == "revision_conflict"
    ));
    assert!(matches!(
        server
            .request(IpcRequest::MemoryForget {
                profile: None,
                revision: Some(revision),
                index: 0,
            })
            .await,
        IpcResponse::Memory { entries, .. } if entries.is_empty()
    ));
}

#[tokio::test]
async fn stricter_mode_interrupts_a_turn_even_after_client_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let io = Arc::new(support::Harness::default());
    let control = io.start().await;
    let server = DaemonServer::new(
        control.clone(),
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    let caller = server.clone();
    let task = tokio::spawn(async move { caller.prompt(GrantOwner::Voice, "draft".into()).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while io.brains.lock().unwrap().is_empty() {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    task.abort();
    assert_eq!(
        server
            .request(IpcRequest::Prompt {
                text: "other".into()
            })
            .await,
        IpcResponse::Busy {
            owner: GrantOwner::Voice
        }
    );
    server
        .panel_action(PanelAction::SetMode(ExecutionMode::Guide))
        .await;
    assert_eq!(
        control.status().await.unwrap().state,
        deskdive::control::SessionState::Paused
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while server
            .control()
            .status()
            .await
            .unwrap()
            .grant_owner
            .is_some()
        {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    assert_eq!(
        server.request(IpcRequest::Resume).await,
        IpcResponse::Accepted
    );
    assert!(
        matches!(server.request(IpcRequest::ReplayHistory{session_id:uuid::Uuid::new_v4(),timestamp_ms:None}).await,IpcResponse::Error{code,..} if code=="history_not_found")
    );
    assert!(matches!(
        server.request(IpcRequest::ResetSession).await,
        IpcResponse::Reset(_)
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn only_the_active_agent_card_can_authorize_a_job() {
    use deskdive::{
        config::{UplinkConfig, UplinkKind},
        control::SessionResetOutcome,
        overlay::{Overlay, OverlayEvent, TrustedPresentation},
    };
    use uplink_tests::wire::{ACP, agent};
    let (dir, _) = agent(
        UplinkKind::Acp,
        &format!(
            r#"{ACP}
assert read()["result"]["outcome"]=={{"outcome":"selected","optionId":"once"}}
open(__file__+".approved","w").close()
rpc(id=req["id"],result={{"stopReason":"end_turn"}})
"#
        ),
    );
    let script = dir.path().join("stdio fixture.py");
    let mut config = AppConfig::from_toml_str(
        "version=1\n[routing]\nbrain='primary'\n[providers.primary]\nkind='ollama'\nmodel='qwen-local'\n",
    )
    .unwrap();
    config.uplinks.insert(
        "agent".into(),
        UplinkConfig {
            enabled: true,
            kind: UplinkKind::Acp,
            executable: "python3".into(),
            argv: vec![script.display().to_string()],
        },
    );
    let overlay = Arc::new(FakeOverlay::new());
    let desktop = Arc::new(deskdive::desktop::FakeDesktop::new());
    let control = deskdive::control::start_control(
        support::config(),
        desktop.clone(),
        overlay.clone(),
        None,
        deskdive::models::routing::build_models(&Default::default()).unwrap(),
    )
    .await
    .unwrap();
    let server = DaemonServer::new(
        control,
        overlay.clone(),
        dir.path().join("config.toml"),
        &config,
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    let task = spawn_ipc_server(dir.path().join("run/daemon.sock"), server.clone()).unwrap();
    let IpcResponse::Prompted(receipt) = server
        .request(IpcRequest::UplinkPrompt {
            name: "agent".into(),
            text: "go".into(),
        })
        .await
    else {
        panic!()
    };
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        while overlay.active_trusted().is_none() {
            tokio::task::yield_now().await
        }
        let Some(TrustedPresentation::AgentPermission {
            presentation_id,
            request,
            ..
        }) = overlay.active_trusted()
        else {
            panic!()
        };
        assert_eq!(request.job_ref, receipt.job_ref);
        desktop.inject_physical(deskdive::desktop::InputKind::Motion { dx: 90., dy: 30. });
        assert_eq!(
            server.control().status().await.unwrap().grant_owner,
            Some(GrantOwner::Uplink)
        );
        let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
            panic!()
        };
        assert_eq!(status.active_route.as_deref(), Some("primary/qwen-local"));
        assert_eq!(status.active_jobs, 1);
        assert!(status.permission_pending);
        assert_eq!(
            server.request(IpcRequest::ResetSession).await,
            IpcResponse::Reset(SessionResetOutcome::AgentPermissionActive)
        );
        assert_eq!(
            server
                .request(IpcRequest::Prompt {
                    text: "other".into()
                })
                .await,
            IpcResponse::Busy {
                owner: GrantOwner::Uplink
            }
        );
        assert_eq!(
            server.panel_action(PanelAction::ShowAgentPermission).await,
            IpcResponse::Accepted
        );
        assert!(matches!(
            server
                .request(IpcRequest::UplinkCancel {
                    job_ref: JobRef(uuid::Uuid::new_v4())
                })
                .await,
            IpcResponse::Error { .. }
        ));
        let choose = |presentation_id, option: &str| OverlayEvent::AgentPermissionDecided {
            presentation_id,
            decision: AgentPermissionDecision::AllowOnce {
                option_id: option.into(),
            },
        };
        overlay.emit(choose(presentation_id + 1, "once"));
        overlay.emit(choose(presentation_id, "all"));
        overlay.emit(choose(presentation_id, "once"));
        while server
            .control()
            .status()
            .await
            .unwrap()
            .grant_owner
            .is_some()
        {
            tokio::task::yield_now().await
        }
        assert!(script.with_extension("py.approved").exists());
        assert!(overlay.active_trusted().is_none());
    })
    .await
    .unwrap();
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn toggle_mute_silences_and_restores_microphone_state() {
    use deskdive::control::SessionState;
    let dir = tempfile::tempdir().unwrap();
    let mut harness = support::Harness::default();
    harness.capabilities.speech_input = true;
    let harness = Arc::new(harness);
    let control = harness.start().await;
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    let server = DaemonServer::new(
        control.clone(),
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    server.panel_action(PanelAction::ToggleMute).await;
    assert!(server.settings().borrow().muted);
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    server.panel_action(PanelAction::ToggleMute).await;
    assert!(!server.settings().borrow().muted);
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
}

#[tokio::test]
async fn mcp_over_ipc_respects_shared_grant_and_readonly_resume() {
    use deskdive::control::SessionState;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    struct ServerIpc(DaemonServer);
    impl DaemonIpc for ServerIpc {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            let server = self.0.clone();
            Box::pin(async move { Ok(server.request(request).await) })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let ipc: Arc<dyn DaemonIpc> = Arc::new(ServerIpc(server.clone()));
    let mcp_task = tokio::spawn(deskdive::mcp::serve_rw_over_ipc(
        ipc,
        BufReader::new(srv_r),
        srv_w,
    ));
    let mut reader = BufReader::new(cli_r);
    let mut line = String::new();
    let rpc = |id: u64, method: &str, params: serde_json::Value| {
        serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string()
    };

    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    1,
                    "initialize",
                    serde_json::json!({"protocolVersion":"2025-11-25"})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.contains("\"serverInfo\""));

    let grant = server
        .control()
        .acquire_grant(GrantOwner::Voice, None)
        .await
        .unwrap()
        .unwrap();
    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    2,
                    "tools/call",
                    serde_json::json!({"name":"desktop_act","arguments":{"action":{"wait":{"secs":0,"nanos":1000000}}}})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let busy: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(busy["error"]["code"], -32002);
    server.control().release_grant(grant.id).await.unwrap();

    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    3,
                    "tools/call",
                    serde_json::json!({"name":"desktop_act","arguments":{"action":{"wait":{"secs":0,"nanos":1000000}}}})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let ok: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(ok["result"]["structuredContent"]["status"], "executed");

    assert_eq!(
        server.request(IpcRequest::Pause).await,
        IpcResponse::Accepted
    );
    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    4,
                    "tools/call",
                    serde_json::json!({"name":"session_resume","arguments":{}})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let blocked: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(blocked["error"]["code"], -32001);
    assert_eq!(blocked["error"]["data"]["state"], "paused");
    let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
        panic!()
    };
    assert_eq!(status.session.state, SessionState::Paused);
    cli_w.shutdown().await.unwrap();
    drop(cli_w);
    drop(reader);
    mcp_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn priced_turns_persist_individual_costs_and_replayable_click_history() {
    use deskdive::control::{Action, CommandOrigin, ControlHandle, ControlRuntime, Update};
    use deskdive::desktop::{MouseButton, NormPoint};
    use deskdive::models::brain::Usage;
    use deskdive::models::{
        Brain, BrainEvent, BrainInput, Ctx, Input, Output, Target,
        routing::{RoutingConfig, build_models},
    };
    use deskdive::telemetry::{
        TelemetrySink,
        history::{HistoryAction, HistoryDescriptor},
        quote_micro_usd,
    };
    use std::sync::Mutex;

    let dir = tempfile::tempdir().unwrap();
    struct MeteredBrain {
        inner: Arc<support::Harness>,
        usage: Mutex<Usage>,
    }
    impl Brain for MeteredBrain {
        fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
            self.inner.open(ctx, input)
        }
        fn usage(&self) -> Usage {
            *self.usage.lock().unwrap()
        }
    }

    let harness = Arc::new(support::Harness::default());
    let metered = Arc::new(MeteredBrain {
        inner: harness.clone(),
        usage: Mutex::new(Usage::default()),
    });
    let ledger = Arc::new(JsonlLedger::new(dir.path().join("telemetry")).unwrap());
    let runtime = ControlRuntime {
        pricing: Some(Arc::new(|u| quote_micro_usd("openai", "gpt-4o", &u))),
        telemetry: Some((
            ledger.clone() as Arc<dyn TelemetrySink>,
            "openai".into(),
            "gpt-4o".into(),
        )),
        session_meter: None,
        tray: None,
        handle_panel_locally: false,
    };
    let mut default_models = build_models(&RoutingConfig::default()).unwrap();
    default_models.brain = metered.clone();
    default_models.speech = harness.clone();
    default_models.motor = harness.clone();
    default_models.verify = harness.clone();
    let control = ControlHandle::start_with_runtime(
        support::config(),
        harness.clone(),
        harness.clone(),
        None,
        default_models,
        runtime,
    )
    .await
    .unwrap();

    for (turn_idx, cum_in) in [(1usize, 1_000_u64), (2, 1_500)] {
        let cmd = control.command_with_origin(CommandOrigin::Cli, format!("click {turn_idx}"));
        tokio::pin!(cmd);
        let obs_id = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                {
                    let inputs = harness.brain_inputs.lock().unwrap();
                    if inputs
                        .iter()
                        .filter(|i| matches!(i, BrainInput::Observation { .. }))
                        .count()
                        >= turn_idx
                        && harness.brains.lock().unwrap().len() >= turn_idx
                    {
                        let last_obs = inputs.iter().rev().find_map(|i| match i {
                            BrainInput::Observation { observation, .. } => {
                                Some(observation.observation_id)
                            }
                            _ => None,
                        });
                        if let Some(id) = last_obs {
                            return id;
                        }
                    }
                }
                tokio::select! {
                    _ = tokio::task::yield_now() => {}
                    r = &mut cmd => panic!("command ended early: {r:?}"),
                }
            }
        })
        .await
        .unwrap();
        let (ctx, tx) = {
            let brains = harness.brains.lock().unwrap();
            let last = brains.last().unwrap();
            (last.0.clone(), last.1.clone())
        };
        let status = control.status().await.unwrap();
        *metered.usage.lock().unwrap() = Usage {
            input_tokens: cum_in,
            text_input_tokens: cum_in,
            output_tokens: 200 * turn_idx as u64,
            text_output_tokens: 200 * turn_idx as u64,
            ..Default::default()
        };
        tx.unbounded_send(BrainEvent::Update {
            envelope: deskdive::control::Envelope {
                session_id: ctx.session_id,
                generation_id: ctx.generation_id,
                scene_revision: status.scene_revision,
                observation_id: Some(obs_id),
                seq: status.next_seq,
                command_id: format!("cmd-{turn_idx}"),
            },
            update: Update::Ready(Action::Click {
                target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
                button: MouseButton::Left,
                count: 1,
            }),
        })
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if harness
                    .brain_inputs
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|i| matches!(i, BrainInput::ToolResult { command_id, .. } if command_id == &format!("cmd-{turn_idx}")))
                {
                    break;
                }
                tokio::select! {
                    _ = tokio::task::yield_now() => {}
                    r = &mut cmd => panic!("command ended before tool result: {r:?}"),
                }
            }
        })
        .await
        .unwrap();
        tx.unbounded_send(BrainEvent::Finished).unwrap();
        assert!(cmd.await.unwrap().is_success());
    }

    let (usage_rows, history_rows) =
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let u = ledger.usage_records(1).unwrap();
                let h = ledger.history_records(1).unwrap();
                if u.len() == 2 && h.len() == 2 {
                    return (u, h);
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    assert_eq!(usage_rows[0].input_tokens, 1_000);
    assert_eq!(usage_rows[0].micro_usd, Some(4500));
    assert_eq!(usage_rows[1].input_tokens, 500);
    assert_eq!(ledger.usage_summary(1).unwrap().known_micro_usd, 7750);
    for row in &history_rows {
        assert_eq!(
            ledger
                .find_history_steps_at(row.session_id, Some(row.timestamp_ms))
                .unwrap()
                .as_ref(),
            Some(&row.steps)
        );
        assert_eq!(
            ledger
                .find_history_steps_at(row.session_id, Some(0))
                .unwrap(),
            None
        );
    }
    assert_eq!(history_rows.len(), harness.checks.lock().unwrap().len());
    assert_eq!(
        history_rows[0].steps.steps()[0].action,
        HistoryAction::Click
    );
    assert!(matches!(
        history_rows[0].steps.steps()[0].descriptor,
        HistoryDescriptor::Point(_)
    ));
}

#[tokio::test]
async fn observe_and_submit_share_the_daemon_session() {
    use deskdive::control::{Action, Update};
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let IpcResponse::Observation {
        image,
        observation_id,
        ..
    } = server
        .request(IpcRequest::Observe(Default::default()))
        .await
    else {
        panic!()
    };
    assert!(image::load_from_memory(&image).is_ok());
    let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
        panic!()
    };
    assert_eq!(status.session.observation_id, Some(observation_id));
    let action = IpcRequest::Submit {
        envelope: support::envelope(&status.session),
        update: Update::Ready(Action::Wait(std::time::Duration::from_millis(1))),
        owner: None,
    };
    let grant = server
        .control()
        .acquire_grant(GrantOwner::Mcp, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        server.request(action.clone()).await,
        IpcResponse::Busy {
            owner: GrantOwner::Mcp
        }
    );
    server.control().release_grant(grant.id).await.unwrap();
    assert!(matches!(
        server.request(action).await,
        IpcResponse::Submitted(deskdive::host::SubmissionOutcome::Applied {
            verification: deskdive::host::Assessment::NotRequested,
            ..
        })
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_drains_active_agent_before_returning() {
    use deskdive::config::{UplinkConfig, UplinkKind};
    let (dir, _) = uplink_tests::wire::agent(
        UplinkKind::LocalStream,
        r#"
job=read()
assert read()=={"type":"cancel","job_ref":job["job_ref"]}
open(__file__+".cancelled","w").close()
"#,
    );
    let script = dir.path().join("stdio fixture.py");
    let mut config = AppConfig::default();
    config.uplinks.insert(
        "agent".into(),
        UplinkConfig {
            enabled: true,
            kind: UplinkKind::LocalStream,
            executable: "python3".into(),
            argv: vec![script.display().to_string()],
        },
    );
    let server = DaemonServer::new(
        Arc::new(support::Harness::default()).start().await,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &config,
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    let task = spawn_ipc_server(dir.path().join("run/daemon.sock"), server.clone()).unwrap();
    assert!(matches!(
        server
            .request(IpcRequest::UplinkPrompt {
                name: "agent".into(),
                text: "go".into()
            })
            .await,
        IpcResponse::Prompted(_)
    ));
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
    assert!(script.with_extension("py.cancelled").exists());
    assert!(
        matches!(server.request(IpcRequest::UplinkList).await,IpcResponse::Uplinks(list) if list[0].active_job.is_none())
    );
}

#[tokio::test]
async fn panel_mute_blocks_voice_without_persisting_it() {
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    server.panel_action(PanelAction::ToggleMute).await;
    assert!(server.settings().borrow().muted);
    assert!(!dir.path().join("config.toml").exists());
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        server.prompt(GrantOwner::Voice, "scroll down".into()),
    )
    .await
    .unwrap();
    assert!(matches!(reply,IpcResponse::Error{code,..} if code=="muted"));
    assert_eq!(server.control().status().await.unwrap().grant_owner, None);
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_rejects_forged_requests_and_oversized_frames_before_dispatch() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let endpoint = dir.path().join("run/daemon.sock");
    let server = resident(dir.path()).await;
    let task = spawn_ipc_server(&endpoint, server.clone()).unwrap();
    for value in [
        serde_json::json!({"allow_once":{"option_id":"allow"}}),
        serde_json::json!({"replay_history":{"session_id":uuid::Uuid::new_v4(),"steps":[]}}),
        serde_json::json!({"get_credentials":{"name":"agent"}}),
        serde_json::Value::Null,
    ] {
        let mut stream = tokio::net::UnixStream::connect(&endpoint).await.unwrap();
        if value.is_null() {
            stream.write_u32(u32::MAX).await.unwrap();
        } else {
            let bytes = rmp_serde::to_vec_named(&value).unwrap();
            stream.write_u32(bytes.len() as u32).await.unwrap();
            stream.write_all(&bytes).await.unwrap();
        }
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), stream.read_u8())
                .await
                .unwrap()
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    }
    assert!(matches!(
        LocalIpcClient::new(endpoint)
            .request(IpcRequest::Status)
            .await
            .unwrap(),
        IpcResponse::Status(_)
    ));
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn dry_run_submit_over_daemon_ipc_preserves_planned_outcome_for_mcp() {
    use deskdive::control::ExecutionMode;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    struct ServerIpc(DaemonServer);
    impl DaemonIpc for ServerIpc {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            let server = self.0.clone();
            Box::pin(async move { Ok(server.request(request).await) })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let io = Arc::new(support::Harness::default());
    let mut cfg = support::config();
    cfg.execution_mode = ExecutionMode::DryRun;
    let control = io.start_with_config(cfg).await;
    let mut app = AppConfig::default();
    app.control.execution_mode = ExecutionMode::DryRun;
    let server = DaemonServer::new(
        control,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &app,
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let ipc: Arc<dyn DaemonIpc> = Arc::new(ServerIpc(server));
    let mcp_task = tokio::spawn(deskdive::mcp::serve_rw_over_ipc(
        ipc,
        BufReader::new(srv_r),
        srv_w,
    ));
    let mut reader = BufReader::new(cli_r);
    let mut line = String::new();
    let rpc = |id: u64, method: &str, params: serde_json::Value| {
        serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string()
    };

    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    1,
                    "initialize",
                    serde_json::json!({"protocolVersion":"2025-11-25"})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();

    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    2,
                    "tools/call",
                    serde_json::json!({"name":"desktop_act","arguments":{"action":{"text":"dry-run remote"}}})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
    let content = &reply["result"]["structuredContent"];
    assert_eq!(reply["result"]["isError"], false);
    assert_eq!(content["status"], "planned");
    assert_eq!(content["executed"], false);
    assert!(content["observation_id"].as_u64().is_some());
    assert!(io.applied.lock().unwrap().is_empty());

    cli_w.shutdown().await.unwrap();
    drop(cli_w);
    drop(reader);
    mcp_task.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_v2_rejects_v1_mutations_and_keeps_status_compatible() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let endpoint = dir.path().join("run/daemon.sock");
    let server = resident(dir.path()).await;
    let task = spawn_ipc_server(&endpoint, server.clone()).unwrap();

    // Unversioned v1 IpcRequest::Status still succeeds.
    let mut stream = tokio::net::UnixStream::connect(&endpoint).await.unwrap();
    let status_bytes = rmp_serde::to_vec_named(&IpcRequest::Status).unwrap();
    stream.write_u32(status_bytes.len() as u32).await.unwrap();
    stream.write_all(&status_bytes).await.unwrap();
    stream.flush().await.unwrap();
    let len = stream.read_u32().await.unwrap() as usize;
    let mut buf = vec![0; len];
    stream.read_exact(&mut buf).await.unwrap();
    let status_resp: IpcResponse = rmp_serde::from_slice(&buf).unwrap();
    assert!(matches!(status_resp, IpcResponse::Status(_)));

    // Unversioned v1 IpcRequest::Pause mutation is cleanly rejected with protocol_mismatch.
    let mut stream = tokio::net::UnixStream::connect(&endpoint).await.unwrap();
    let pause_bytes = rmp_serde::to_vec_named(&IpcRequest::Pause).unwrap();
    stream.write_u32(pause_bytes.len() as u32).await.unwrap();
    stream.write_all(&pause_bytes).await.unwrap();
    stream.flush().await.unwrap();
    let len = stream.read_u32().await.unwrap() as usize;
    let mut buf = vec![0; len];
    stream.read_exact(&mut buf).await.unwrap();
    let pause_resp: IpcResponse = rmp_serde::from_slice(&buf).unwrap();
    assert!(matches!(
        pause_resp,
        IpcResponse::Error { ref code, .. } if code == "protocol_mismatch"
    ));

    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn ipc_prompt_does_not_auto_resume_paused_or_terminated_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    assert_eq!(
        server.request(IpcRequest::Pause).await,
        IpcResponse::Accepted
    );
    let reply = server.prompt(GrantOwner::Cli, "click start".into()).await;
    assert!(matches!(reply, IpcResponse::Error { ref code, .. } if code == "blocked"));
    assert_eq!(
        server.control().status().await.unwrap().state,
        deskdive::control::SessionState::Paused
    );
}

#[cfg(unix)]
#[tokio::test]
async fn acp_denies_without_a_surface_and_cancels_on_pause_and_escape() {
    use deskdive::{
        config::{UplinkConfig, UplinkKind},
        desktop::InputKind,
        overlay::{NoopOverlay, Overlay},
    };
    use uplink_tests::wire::{ACP, agent};
    for scenario in ["headless", "pause", "escape"] {
        let check = if scenario == "headless" {
            ""
        } else {
            "assert read()['method']=='session/cancel'"
        };
        let (dir, _) = agent(
            UplinkKind::Acp,
            &format!(
                r#"{ACP}
{check}
assert read()=={{"jsonrpc":"2.0","id":82,"result":{{"outcome":{{"outcome":"cancelled"}}}}}}
open(__file__+".denied","w").close()
rpc(id=req["id"],result={{"stopReason":"cancelled"}})
"#
            ),
        );
        let script = dir.path().join("stdio fixture.py");
        let mut app = AppConfig::default();
        app.uplinks.insert(
            "agent".into(),
            UplinkConfig {
                enabled: true,
                kind: UplinkKind::Acp,
                executable: "python3".into(),
                argv: vec![script.display().to_string()],
            },
        );
        let desktop = Arc::new(deskdive::desktop::FakeDesktop::new());
        let control = deskdive::control::start_control(
            support::config(),
            desktop.clone(),
            Arc::new(FakeOverlay::new()),
            None,
            deskdive::models::routing::build_models(&Default::default()).unwrap(),
        )
        .await
        .unwrap();
        let overlay: Arc<dyn Overlay> = if scenario == "headless" {
            Arc::new(NoopOverlay::new())
        } else {
            Arc::new(FakeOverlay::new())
        };
        let server = DaemonServer::new_with_options(
            control,
            overlay.clone(),
            dir.path().join("app.toml"),
            &app,
            Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap()),
            None,
            None,
            None,
            Some(desktop.clone()),
        )
        .unwrap();
        let task = spawn_ipc_server(dir.path().join("run/a.sock"), server.clone()).unwrap();
        assert!(matches!(
            server
                .request(IpcRequest::UplinkPrompt {
                    name: "agent".into(),
                    text: "go".into()
                })
                .await,
            IpcResponse::Prompted(_)
        ));
        tokio::time::timeout(std::time::Duration::from_secs(6), async {
            if scenario != "headless" {
                while overlay.active_trusted().is_none() {
                    tokio::task::yield_now().await;
                }
                if scenario == "pause" {
                    assert_eq!(
                        server.request(IpcRequest::Pause).await,
                        IpcResponse::Accepted
                    );
                } else {
                    desktop.inject_physical(InputKind::Key {
                        key: "Escape".into(),
                        pressed: true,
                    });
                }
            }
            loop {
                let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
                    panic!()
                };
                if status.active_jobs == 0 {
                    assert!(!status.permission_pending);
                    assert_eq!(status.grant_owner, None);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("uplink did not cancel on {scenario}"));
        assert!(script.with_extension("py.denied").exists(), "{scenario}");
        assert!(overlay.active_trusted().is_none());
        server.cancellation_token().cancel();
        task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn listening_replays_only_the_requested_timestamp_on_the_canvas() {
    use deskdive::{
        control::SessionState,
        overlay::{Overlay, OverlayError, OverlayEvent, PresentationSlot, Scene},
        telemetry::{
            HistoryRecord, HistoryStep, TelemetryEvent, TelemetrySink,
            history::{
                HistoryAction, HistoryDescriptor, HistoryDisposition, HistorySteps, HistoryVersion,
            },
        },
    };
    use futures::{future::BoxFuture, stream::BoxStream};
    use std::sync::Mutex;
    #[derive(Default)]
    struct Canvas {
        slot: PresentationSlot,
        shown: Mutex<Vec<HistorySteps>>,
    }
    impl Overlay for Canvas {
        fn presentation_slot(&self) -> &PresentationSlot {
            &self.slot
        }
        fn present(&self, _: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
            unreachable!()
        }
        fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
            unreachable!()
        }
        fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            unreachable!()
        }
        fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            unreachable!()
        }
        fn start_visual_replay(
            &self,
            steps: HistorySteps,
        ) -> BoxFuture<'_, Result<(), OverlayError>> {
            self.shown.lock().unwrap().push(steps);
            Box::pin(async { Ok(()) })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut harness = support::Harness::default();
    harness.capabilities.speech_input = true;
    let io = Arc::new(harness);
    let overlay = Arc::new(Canvas::default());
    let ledger = JsonlLedger::new(dir.path().join("ledger")).unwrap();
    let session_id = uuid::Uuid::new_v4();
    for (timestamp_ms, x) in [(1234, 0.25), (5678, 0.75)] {
        let step = HistoryStep {
            version: HistoryVersion::V1,
            action: HistoryAction::Click,
            descriptor: HistoryDescriptor::Point([x, 0.5].try_into().unwrap()),
            display_ref: 1,
            offset_ms: 0,
            disposition: HistoryDisposition::Executed,
            confirmed: false,
            dry_run: false,
        };
        ledger
            .record(TelemetryEvent::History(HistoryRecord {
                timestamp_ms,
                session_id,
                generation_id: 1,
                turn_id: timestamp_ms,
                state: SessionState::Listening,
                elapsed_ms: 10,
                steps: vec![step].try_into().unwrap(),
            }))
            .unwrap();
    }
    let server = DaemonServer::new(
        io.start().await,
        overlay.clone(),
        dir.path().join("custom.toml"),
        &AppConfig::default(),
        ledger,
    )
    .unwrap();
    assert_eq!(
        server.control().status().await.unwrap().state,
        SessionState::Listening
    );
    let replay = |timestamp_ms| IpcRequest::ReplayHistory {
        session_id,
        timestamp_ms: Some(timestamp_ms),
    };
    assert!(
        matches!(server.request(replay(1235)).await,IpcResponse::Error{code,..} if code=="history_not_found")
    );
    assert_eq!(server.request(replay(1234)).await, IpcResponse::Accepted);
    let shown = overlay.shown.lock().unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(
        shown[0].steps()[0].descriptor,
        HistoryDescriptor::Point([0.25, 0.5].try_into().unwrap())
    );
    assert!(io.applied.lock().unwrap().is_empty());
}
