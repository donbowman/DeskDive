#[path = "control_support.rs"]
pub mod support;

use std::sync::Arc;
use support::{Harness, envelope};

use deskdive::{
    config::{AppConfig, ProviderConfig, RoleRoute, SecretValue},
    control::{Action, ActionBlock, ActionBlockStep, ControlValidation, Update},
    daemon::IpcRequest,
    desktop::{Capabilities, MouseButton, NormPoint},
    models::{BrainEvent, RoutingConfig, Target, brain::PromptEpoch},
    overlay::OverlayShape,
    telemetry::HistoryRecord,
};
use futures::channel::mpsc::UnboundedSender;
use serde_json::json;

#[test]
fn shared_providers_keep_secrets_out_of_toml_and_debug() {
    let config: AppConfig = toml::from_str(
        r#"
        version = 1
        [providers.shared]
        kind = "openai"
        api_key_env = "DESKDIVE_KEY"
        [routing]
        brain = "shared"
        verify = { provider = "shared", model = "small" }
        "#,
    )
    .unwrap();
    assert_eq!(config.routing.brain, RoleRoute::Named("shared".into()));
    assert_eq!(
        config.routing.verify,
        RoleRoute::WithModel {
            provider: "shared".into(),
            model: "small".into(),
        }
    );
    assert!(!config.control.action_block_enabled);
    assert!(toml::from_str::<ProviderConfig>("kind='openai'\napi_key='private'").is_err());
    assert_eq!(format!("{:?}", SecretValue::new("private")), "[REDACTED]");
}

#[test]
fn typed_actions_and_blocks_share_argument_limits() {
    let target = Target::Point(NormPoint { x: 0., y: 1. });
    for delta in [-21, -20, 0, 20, 21] {
        let step = ActionBlockStep::Scroll {
            target: target.clone(),
            delta,
        };
        let valid = matches!(delta, -20 | 20);
        assert_eq!(
            ControlValidation::action(&step.clone().into()).is_ok(),
            valid
        );
        assert_eq!(ActionBlock::new(vec![step]).is_ok(), valid);
    }
    for count in [0, 1, 255] {
        let click = Action::Click {
            target: target.clone(),
            button: MouseButton::Left,
            count,
        };
        assert_eq!(
            ControlValidation::update(&Update::Ready(click)).is_ok(),
            count > 0
        );
    }
    for invalid in [
        Target::Query(" ".into()),
        Target::Point(NormPoint { x: f64::NAN, y: 0. }),
    ] {
        let drag = Action::Drag {
            from: target.clone(),
            to: invalid,
        };
        assert!(ControlValidation::action(&drag).is_err());
    }
    assert!(ControlValidation::model_timeout_secs(None).is_ok());
    assert!(ControlValidation::model_timeout_secs(Some(1)).is_ok());
    assert!(ControlValidation::model_timeout_secs(Some(0)).is_err());
}

#[test]
fn block_and_annotation_sizes_are_bounded() {
    for n in [0, 1, 3, 4] {
        let steps = vec![ActionBlockStep::Wait { ms: 1 }; n];
        let wire = serde_json::to_value(&steps).unwrap();
        assert_eq!(
            serde_json::from_value::<ActionBlock>(wire).is_ok(),
            (1..=3).contains(&n)
        );
    }
    let shape = OverlayShape::Label {
        at: NormPoint { x: 0.5, y: 0.5 },
        text: "ok".into(),
    };
    for n in [0, 1, 16, 17] {
        let update = Update::SceneDelta {
            base_revision: 0,
            changes: vec![shape.clone(); n],
        };
        assert_eq!(ControlValidation::update(&update).is_ok(), n <= 16);
    }
}

#[test]
fn legacy_capabilities_and_daemon_requests_cannot_grant_confirmation() {
    let caps: Capabilities = serde_json::from_value(json!({
        "capture": true, "capture_exclusion": true,
        "input_injection": true, "physical_input_monitoring": true
    }))
    .unwrap();
    assert!(!caps.keyboard_confirmation);
    assert_eq!(
        serde_json::from_value::<IpcRequest>(json!("status")).unwrap(),
        IpcRequest::Status
    );
    for request in [
        json!({"confirm_review": {"review_id": 1}}),
        json!({"get_credentials": {"name": "shared"}}),
        json!({"prompt": {"text": "ok", "approval": true}}),
    ] {
        assert!(serde_json::from_value::<IpcRequest>(request).is_err());
    }
}

#[test]
fn history_rejects_extra_payload_fields() {
    let mut record = json!({
        "session_id": "00000000-0000-0000-0000-000000000001",
        "generation_id": 1, "turn_id": 2, "timestamp_ms": 3,
        "state": "ready", "elapsed_ms": 4
    });
    assert!(serde_json::from_value::<HistoryRecord>(record.clone()).is_ok());
    record["transcript"] = json!("private");
    assert!(serde_json::from_value::<HistoryRecord>(record).is_err());
}

#[test]
fn v1_settings_default_safely_and_round_trip_named_routes() {
    use deskdive::config::{QwenRegion, UplinkKind};
    use deskdive::control::{ActionPacing, ExecutionMode};

    let base = AppConfig::from_toml_str("version = 1\n[routing]\n").unwrap();
    assert_eq!(base.control.execution_mode, ExecutionMode::Standard);
    assert_eq!(base.control.pacing, ActionPacing::Standard);
    assert_eq!(
        (
            base.control.early_asr_ms,
            base.control.min_silence_ms,
            base.control.min_speech_ms
        ),
        (250, 600, 100)
    );
    assert!(!base.control.wake_enabled && base.control.wake_words.is_empty());
    assert_eq!(base.control.max_session_micro_usd, None);
    assert_eq!(base.ui.skin.as_str(), "default");
    assert!(!base.ui.onboarding_completed);
    assert!(!base.memory.enabled && base.uplinks.is_empty());
    assert_eq!(base.memory.profile.as_str(), "default");

    let config = AppConfig::from_toml_str(
        r#"
        version = 1
        [routing]
        brain = "omni"
        [providers.omni]
        kind = "qwen-omni-realtime"
        model = "qwen3.8-omni-realtime"
        region = "singapore"
        workspace_id = "ws-test"
        cache = { prompt_cache_key = "static-prefix", cache_prompt = true, id_slot = 7 }
        [ui]
        skin = "reef_2"
        hud_anchor = "bottom-right"
        hud_style = "tray-only"
        motion_trail = true
        onboarding_completed = true
        [memory]
        enabled = true
        profile = "project-1"
        [control]
        execution_mode = "dry_run"
        pacing = "calm"
        wake_enabled = true
        wake_words = ["DeskDive"]
        early_asr_ms = 200
        min_silence_ms = 550
        min_speech_ms = 120
        max_session_micro_usd = 10000000
        monitor_id = "left"
        [uplinks.editor]
        kind = "acp"
        executable = "editor"
        argv = ["--acp"]
    "#,
    )
    .unwrap();
    let omni = &config.providers["omni"];
    assert_eq!(omni.region, Some(QwenRegion::Singapore));
    assert_eq!(omni.workspace_id.as_deref(), Some("ws-test"));
    assert!(omni.endpoint.is_none());
    let resolved = config
        .active_provider("brain", &config.routing.brain)
        .unwrap()
        .unwrap();
    assert_eq!(
        resolved.endpoint.as_deref(),
        Some("wss://ws-test.ap-southeast-1.maas.aliyuncs.com")
    );
    assert_eq!(config.control.execution_mode, ExecutionMode::DryRun);
    assert_eq!(config.control.pacing, ActionPacing::Calm);
    assert_eq!(config.control.max_session_micro_usd, Some(10_000_000));
    assert_eq!(config.memory.profile.as_str(), "project-1");
    assert!(config.ui.motion_trail && config.ui.onboarding_completed);
    assert_eq!(config.uplinks["editor"].kind, UplinkKind::Acp);
    assert!(!config.uplinks["editor"].enabled);
    let runtime = deskdive::control::ControlConfig::from(&config.control);
    assert_eq!(runtime.execution_mode, ExecutionMode::DryRun);
    assert_eq!(runtime.pacing, ActionPacing::Calm);
    assert!(runtime.wake_enabled);
    assert_eq!(runtime.wake_words, ["DeskDive"]);
    assert_eq!(
        (
            runtime.early_asr_ms,
            runtime.min_silence_ms,
            runtime.min_speech_ms
        ),
        (200, 550, 120)
    );
    assert_eq!(runtime.max_session_micro_usd, Some(10_000_000));
    assert_eq!(runtime.capture.monitor_id.as_deref(), Some("left"));
    let saved = toml::to_string(&config).unwrap();
    assert_eq!(AppConfig::from_toml_str(&saved).unwrap(), config);
    let projected = RoutingConfig::from_toml_str(&saved).unwrap();
    let profile = &projected.profiles[&projected.routing.brain];
    assert_eq!(profile.endpoint, resolved.endpoint);
    assert_eq!(profile.cache.as_ref().unwrap().id_slot, Some(7));
    assert_eq!(profile.cache, resolved.profile().cache);
    assert_eq!(
        deskdive::config::legacy::normalize_v03(&projected)
            .unwrap()
            .providers["omni"]
            .cache,
        omni.cache
    );
    for bad in [
        "",
        "..",
        "../escape",
        "a/b",
        "a\\b",
        "潜水",
        &"a".repeat(49),
    ] {
        for field in ["[ui]\nskin", "[memory]\nprofile"] {
            assert!(AppConfig::from_toml_str(&format!("[routing]\n{field} = '{bad}'")).is_err());
        }
    }
    let mut edited = config;
    edited
        .uplinks
        .get_mut("editor")
        .unwrap()
        .argv
        .push("sk-secret".into());
    assert!(toml::to_string(&edited).is_err());
}

#[test]
fn both_config_readers_recognize_unversioned_v1_sections() {
    for section in [
        "[memory]\nprofile='team'",
        "[uplinks.editor]\nkind='acp'\nexecutable='editor'",
        "[ui]\nskin='reef'",
        "[control]\nexecution_mode='guide'",
        "[providers.chat]\nkind='openai'",
    ] {
        let source = format!("[routing]\n{section}");
        let app = AppConfig::from_toml_str(&source).unwrap();
        let routes = RoutingConfig::from_toml_str(&source).unwrap();
        assert_eq!(app.version, Some(1));
        assert_eq!(routes.routing.brain, "disabled");
    }
}

#[test]
fn a_qwen_workspace_or_explicit_endpoint_is_required_for_38() {
    let source = r#"
        [routing]
        brain = "voice"
        [providers.voice]
        kind = "qwen-omni-realtime"
        region = "beijing"
        model = "qwen3.8-omni-realtime"
    "#;
    assert!(AppConfig::from_toml_str(source).is_err());
    assert!(AppConfig::from_toml_str(&format!("{source}workspace_id = 'user@fake'")).is_err());
    let workspace = format!("{source}workspace_id = 'ws-team'\n");
    for (toml, expected) in [
        (
            workspace.clone(),
            "wss://ws-team.cn-beijing.maas.aliyuncs.com",
        ),
        (
            format!("{workspace}endpoint = 'wss://example.org'"),
            "wss://example.org",
        ),
        (
            source.replace("qwen3.8", "qwen3"),
            "wss://dashscope.aliyuncs.com",
        ),
    ] {
        let app = AppConfig::from_toml_str(&toml).unwrap();
        let active = app
            .active_provider("brain", &app.routing.brain)
            .unwrap()
            .unwrap();
        assert_eq!(active.endpoint.as_deref(), Some(expected));
        let routes = RoutingConfig::from_toml_str(&toml).unwrap();
        assert_eq!(
            routes.profiles[&routes.routing.brain].endpoint.as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn stricter_modes_never_relax_the_current_floor() {
    use deskdive::control::ExecutionMode::*;
    let modes = [Standard, StepConfirm, DryRun, Guide];
    for (i, current) in modes.into_iter().enumerate() {
        for (j, proposed) in modes.into_iter().enumerate() {
            assert_eq!(proposed.is_stricter_than(current), j > i);
            assert_eq!(current.max(proposed), modes[i.max(j)]);
        }
    }
}

#[test]
fn memory_is_profile_scoped_and_pinned_constraints_require_explicit_replacement() {
    use deskdive::config::{MemoryRevision, MemorySnapshot, MemoryStore};
    use deskdive::models::brain::history::{
        AnchorKind, EpochRotationReason, PinnedAnchors, SessionMemory,
    };

    let root = tempfile::tempdir().unwrap();
    let profile = "work".parse().unwrap();
    let store = MemoryStore::new(root.path(), &profile).unwrap();
    assert_eq!(store.path(), root.path().join("memory/work.md"));
    assert!(MemoryStore::new(".", &profile).is_err());
    let snapshot = MemorySnapshot {
        profile,
        revision: MemoryRevision(42),
        text: "reference".into(),
    };
    assert_eq!(snapshot.profile.as_str(), "work");
    let mut anchors = PinnedAnchors::default();
    anchors
        .pin(AnchorKind::Objective, "找".repeat(593))
        .unwrap();
    for _ in 0..7 {
        anchors.pin(AnchorKind::Constraint, "留").unwrap();
    }
    let full = anchors.clone();
    assert!(anchors.pin(AnchorKind::Fact, "x").is_err());
    assert!(anchors.replace(1, AnchorKind::Fact, "too long").is_err());
    assert_eq!(anchors, full);
    anchors.replace(0, AnchorKind::Objective, "read").unwrap();
    assert!(anchors.pin(AnchorKind::Fact, "x").is_err());
    assert_eq!(anchors.entries().len(), 8);
    assert_eq!(anchors.entries()[1].1, "留");
    let mut too_long = PinnedAnchors::default();
    assert!(too_long.pin(AnchorKind::Fact, "字".repeat(601)).is_err());
    assert!(too_long.entries().is_empty());

    let mut session = SessionMemory::default();
    session.append("first".into());
    session.append("second".into());
    assert_eq!(session.recent_lines(), ["first", "second"]);
    assert_eq!(
        session.append("文".repeat(2000)),
        Some(EpochRotationReason::Compaction)
    );
    assert_eq!(session.recent_lines().len(), 1);
    assert_eq!(anchors.entries().len(), 8);
}

#[test]
fn realtime_calls_playback_and_recognition_cannot_alias_across_boundaries() {
    use deskdive::models::brain::history::EpochId;
    use deskdive::models::{
        CallKey, ConnectionId, OutputId, PlaybackKey, PlaybackPrecision, SpeechRevision,
        TurnAuthority, UtteranceId,
    };
    let call = CallKey {
        connection_id: ConnectionId(1),
        turn: TurnAuthority {
            session_id: "local".into(),
            generation_id: 1,
            turn_id: 2,
        },
        call_id: "tool".into(),
    };
    assert_ne!(
        call,
        CallKey {
            connection_id: ConnectionId(2),
            ..call.clone()
        }
    );
    let output_id = OutputId(7);
    assert_ne!(
        PlaybackKey {
            epoch: EpochId(1),
            output_id
        },
        PlaybackKey {
            epoch: EpochId(2),
            output_id
        }
    );
    assert_eq!(PlaybackPrecision::default(), PlaybackPrecision::Unknown);
    let mut revisions = std::collections::HashMap::new();
    revisions.insert((1, UtteranceId(1)), SpeechRevision(1));
    revisions.insert((1, UtteranceId(1)), SpeechRevision(2));
    assert!(revisions[&(1, UtteranceId(1))] > SpeechRevision(1));
    assert!(!revisions.contains_key(&(2, UtteranceId(1))));
}

#[test]
fn cached_tokens_are_a_subset_and_unknown_pricing_stays_unknown() {
    use deskdive::models::brain::Usage;
    let usage = Usage {
        input_tokens: 100,
        text_input_tokens: 60,
        image_input_tokens: 30,
        audio_input_tokens: 10,
        cached_input_tokens: 25,
        cached_text_input_tokens: 20,
        cached_image_input_tokens: 4,
        cached_audio_input_tokens: 1,
        output_tokens: 9,
        text_output_tokens: 7,
        audio_output_tokens: 2,
        retries: 1,
        images_sent: 3,
        frames_skipped: 42,
        rotations: 2,
    };
    assert_eq!(usage.uncached_input_tokens(), 75);
    assert_eq!(
        serde_json::to_value(usage).unwrap()["audio_output_tokens"],
        2
    );
    assert_eq!(deskdive::telemetry::UsageRecord::default().micro_usd, None);
}

#[test]
fn a_plan_exposes_only_the_pinned_physical_preview() {
    use deskdive::{
        control::{AdmissionDecision, ResolvedAction, ResolvedStep, ResultMsg},
        desktop::{Receipt, Rect},
        overlay::{ConfirmPreview, HudTarget},
    };
    let from = (-500, 30);
    let to = (-320, 100);
    let mut action = ResolvedAction {
        observation_id: 12,
        bounds: Rect {
            x: -640,
            y: 0,
            width: 640,
            height: 480,
        },
        step: ResolvedStep::Drag {
            from: HudTarget {
                point: from,
                bounds: None,
            },
            to: HudTarget {
                point: to,
                bounds: None,
            },
        },
    };
    let plan = AdmissionDecision::Plan(action.clone());
    let AdmissionDecision::Plan(pinned) = plan else {
        panic!()
    };
    assert_eq!(
        pinned.planned(),
        ResultMsg::Planned {
            observation_id: 12,
            preview: Some(ConfirmPreview::drag(from, to))
        }
    );
    let target = HudTarget {
        point: to,
        bounds: Some(action.bounds),
    };
    action.step = ResolvedStep::Click {
        target,
        button: MouseButton::Left,
        count: 1,
    };
    assert_eq!(action.preview(), Some(ConfirmPreview::target(target)));
    action.step = ResolvedStep::Text("private".into());
    assert_eq!(
        action.planned(),
        ResultMsg::Planned {
            observation_id: 12,
            preview: None
        }
    );
    let now = tokio::time::Instant::now();
    let applied = ResultMsg::AppliedUnverified {
        receipt: Receipt {
            observation_id: 12,
            started_at: now,
            completed_at: now,
        },
        reason: "capture failed".into(),
    };
    assert_eq!(
        applied.wire_payload(),
        json!({
            "status":"applied_unverified","observation_id":12,"reason":"capture failed","retryable":false
        })
    );
    assert_eq!(
        action.planned().wire_payload(),
        json!({"status":"planned","observation_id":12})
    );
}

#[test]
fn only_committed_local_origins_are_eligible_to_remember() {
    use deskdive::control::{CommandOrigin, CommandOutcome};
    for remote in [
        CommandOrigin::Model,
        CommandOrigin::Mcp,
        CommandOrigin::Acp,
        CommandOrigin::ProvisionalSpeech,
    ] {
        assert!(!remote.can_remember());
    }
    for local in [
        CommandOrigin::Cli,
        CommandOrigin::Tui,
        CommandOrigin::LocalText,
        CommandOrigin::CommittedSpeech,
    ] {
        assert!(local.can_remember());
    }
    assert!(!CommandOutcome::AppliedUnverified.is_success());
    assert!(!CommandOutcome::Planned.is_success());
    assert!(CommandOutcome::Completed.is_success());
}

#[test]
fn agent_permissions_are_scoped_to_the_offered_job_and_options() {
    use deskdive::{
        daemon::{
            AgentPermissionDecision as Decision, AgentPermissionRequest, InstanceMetadata, JobRef,
            PromptReceipt, UplinkAdaptor, UplinkCapabilities,
        },
        overlay::{ReviewDetails, ReviewPrompt, TrustedPresentation},
    };
    let _: Option<&dyn UplinkAdaptor> = None;
    assert!(!UplinkCapabilities::default().permissions);
    let job_ref = JobRef(uuid::Uuid::new_v4());
    let receipt = PromptReceipt { job_ref };
    let request = AgentPermissionRequest {
        job_ref: receipt.job_ref,
        request_id: "req".into(),
        title: "Build".into(),
        allow_once: Some("run-once".into()),
        reject_once: Some("no".into()),
    };
    let allow = Decision::AllowOnce {
        option_id: "run-once".into(),
    };
    assert!(request.accepts(job_ref, "req", &allow));
    assert!(!request.accepts(JobRef(uuid::Uuid::new_v4()), "req", &allow));
    assert!(!request.accepts(job_ref, "stale", &allow));
    assert!(request.accepts(
        job_ref,
        "req",
        &Decision::RejectOnce {
            option_id: "no".into()
        }
    ));
    assert!(request.accepts(job_ref, "req", &Decision::Cancelled));
    for id in ["no", "allow_always", "expired", ""] {
        assert!(!request.accepts(
            job_ref,
            "req",
            &Decision::AllowOnce {
                option_id: id.into()
            }
        ));
    }
    let agent = TrustedPresentation::AgentPermission {
        presentation_id: 10,
        uplink_name: "codex".into(),
        request,
    };
    let desktop = TrustedPresentation::DesktopReview {
        prompt: ReviewPrompt {
            review_id: 5,
            presentation_id: 11,
            details: ReviewDetails::from_summary("Click"),
            deadline: tokio::time::Instant::now(),
        },
        preview: None,
    };
    assert_eq!(agent.presentation_id(), 10);
    assert_eq!(desktop.presentation_id(), 11);
    let meta = InstanceMetadata {
        pid: 42,
        nonce: uuid::Uuid::new_v4(),
        protocol_version: deskdive::host::IPC_PROTOCOL_VERSION,
    };
    assert_eq!(serde_json::to_value(&meta).unwrap()["protocol_version"], 2);
    assert_eq!(
        serde_json::to_value(receipt).unwrap()["job_ref"],
        job_ref.0.to_string()
    );
    for forged in [
        json!({"allow_once":{"option_id":"run-once"}}),
        json!({"prompt":{"text":"ok","origin":"cli"}}),
    ] {
        assert!(serde_json::from_value::<IpcRequest>(forged).is_err());
    }
}

#[test]
fn replay_is_versioned_normalized_geometry_with_a_closed_schema() {
    use deskdive::telemetry::HistoryStep;
    let step = json!({
        "version": 1, "action": "drag", "display_ref": 2, "offset_ms": 42,
        "descriptor": {"vector": {"from":[0.0, 0.2], "to":[1.0, 0.75]}},
        "disposition": "planned", "confirmed": false, "dry_run": true
    });
    let parsed: HistoryStep = serde_json::from_value(step.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), step);
    for (field, value) in [
        ("version", json!(2)),
        ("descriptor", json!({"point":[-0.01,0.0]})),
        ("descriptor", json!({"point":[0.0,1.01]})),
        ("descriptor", json!({"point":[0.0,0.0,"secret"]})),
        (
            "descriptor",
            json!({"vector":{"from":[0.1,0.1],"to":[0.3,0.3],"title":"private"}}),
        ),
        ("action", json!("private")),
        ("disposition", json!("private")),
        ("display_ref", json!("window title")),
        ("offset_ms", json!(-1)),
        ("summary", json!("secret")),
        ("url", json!("https://example.org")),
        ("screenshot", json!([0, 0])),
        ("audio", json!([1, 2])),
        ("text", json!("secret")),
    ] {
        let mut bad = step.clone();
        bad[field] = value;
        assert!(
            serde_json::from_value::<HistoryStep>(bad).is_err(),
            "{field}"
        );
    }
    let mut record = json!({
        "session_id": "00000000-0000-0000-0000-000000000001",
        "generation_id": 1, "turn_id": 2, "timestamp_ms": 3,
        "state": "ready", "elapsed_ms": 60, "steps": [step, step]
    });
    record["steps"][1]["offset_ms"] = json!(50);
    assert!(serde_json::from_value::<HistoryRecord>(record.clone()).is_ok());
    record["steps"][1]["offset_ms"] = json!(40);
    assert!(serde_json::from_value::<HistoryRecord>(record).is_err());
}

#[test]
fn the_panel_can_request_a_card_but_cannot_answer_it() {
    use deskdive::{
        config::{HudStyle, SkinId},
        desktop::Rect,
        overlay::{
            companion::{
                CompanionGeometry, CompanionState, CompanionSurface, SkinCatalog, SkinManifest,
            },
            panel::{PanelAction, QuickPanel},
        },
        tray::{TrayAvailability, TrayHost},
    };
    let _: Option<&dyn TrayHost> = None;
    assert!(TrayAvailability::Unavailable.is_hud_visible(HudStyle::TrayOnly, HudStyle::Pill));
    assert!(!TrayAvailability::Available.is_hud_visible(HudStyle::TrayOnly, HudStyle::Pill));
    assert_eq!(
        TrayAvailability::Unavailable.resolved_style(HudStyle::TrayOnly, HudStyle::Companion),
        HudStyle::Companion
    );
    assert!(TrayAvailability::Available.is_hud_visible(HudStyle::Companion, HudStyle::Pill));
    let skin: SkinId = "reef".parse().unwrap();
    assert!(!QuickPanel::default().permission_pending);
    let _local_requests = [
        PanelAction::ResetSession,
        PanelAction::ShowAgentPermission,
        PanelAction::SelectSkin(skin.clone()),
    ];
    let root = tempfile::tempdir().unwrap();
    let catalog = SkinCatalog::new(root.path()).unwrap();
    assert_eq!(
        catalog.manifest_path(&skin),
        root.path().join("skins/reef/skin.toml")
    );
    let manifest: SkinManifest = toml::from_str(
        r#"
        fps = 12
        [states]
        idle = "idle.png"
        listening = ["one.png", "two.png"]
        thinking = "think.png"
        acting = "go.png"
        confirm = "avatar.png"
        done = "done.png"
    "#,
    )
    .unwrap();
    use CompanionState::*;
    for state in [Idle, Listening, Thinking, Acting, Confirm, Done] {
        assert!(manifest.states.contains_key(&state));
    }
    assert!(
        toml::from_str::<SkinManifest>("fps=12\n[states]\nconfirm_button='approve.png'").is_err()
    );
    let geometry = CompanionGeometry {
        surface_bounds: Rect {
            x: 0,
            y: 0,
            width: 96,
            height: 96,
        },
        sprite_bounds: Rect {
            x: 20,
            y: 20,
            width: 56,
            height: 56,
        },
        interactive_region: Rect {
            x: 20,
            y: 20,
            width: 18,
            height: 56,
        },
    };
    let surface = CompanionSurface::new(geometry, skin).unwrap();
    assert_eq!(surface.state(), Idle);
    assert!(surface.hit_test(30, 30));
    assert!(!surface.hit_test(45, 30));
    let mut oversized = geometry;
    oversized.surface_bounds.width = 97;
    assert!(CompanionSurface::new(oversized, SkinId::default()).is_err());
}

#[tokio::test]
async fn the_console_orders_all_four_tabs_and_self_check_requires_no_key() {
    use deskdive::{
        i18n::{I18nCatalog, Locale, MsgKey},
        tui::Tab::{self, *},
    };
    assert_eq!(Tab::ALL, [Live, Models, Activity, System]);
    for locale in Locale::ALL {
        let catalog = I18nCatalog::new(locale);
        let expected = [
            (MsgKey::TabLive, MsgKey::TabLiveCompact),
            (MsgKey::TabModels, MsgKey::TabModelsCompact),
            (MsgKey::TabActivity, MsgKey::TabActivityCompact),
            (MsgKey::TabSystem, MsgKey::TabSystemCompact),
        ];
        for (tab, (full, compact)) in Tab::ALL.into_iter().zip(expected) {
            assert_eq!(tab.title(catalog, false), catalog.text(full));
            assert_eq!(tab.title(catalog, true), catalog.text(compact));
        }
    }
    let desktop = deskdive::desktop::FakeDesktop::new();
    let overlay = deskdive::overlay::NoopOverlay::new();
    let check = deskdive::diagnostics::hud_self_check(&desktop, &overlay)
        .await
        .unwrap();
    assert!(check.captured && check.monitor_healthy);
}

#[tokio::test]
async fn runtime_modes_guard_instant_model_and_submitted_actions() {
    use deskdive::control::{
        CommandOrigin, CommandOutcome, ExecutionMode, ResultMsg, SessionResetOutcome,
        SessionResetReason,
    };
    for mode in [
        ExecutionMode::Guide,
        ExecutionMode::DryRun,
        ExecutionMode::StepConfirm,
    ] {
        let io = Arc::new(Harness::default());
        let mut cfg = support::config();
        cfg.execution_mode = mode;
        let handle = io.start_with_config(cfg).await;
        let action = Update::Ready(Action::Text("draft".into()));
        let result = handle
            .submit(envelope(&handle.status().await.unwrap()), action)
            .await
            .unwrap();
        match mode {
            ExecutionMode::Guide => {
                assert!(matches!(result, ResultMsg::Failed(_)));
                assert!(
                    handle
                        .command("open https://example.org".into())
                        .await
                        .is_err()
                );
            }
            ExecutionMode::DryRun => {
                assert!(matches!(result, ResultMsg::Planned { .. }));
                assert_eq!(
                    handle
                        .command_with_origin(CommandOrigin::Tui, "scroll down".into())
                        .await
                        .unwrap(),
                    CommandOutcome::Planned
                );
            }
            ExecutionMode::StepConfirm => {
                assert!(matches!(result, ResultMsg::Nack { .. }));
                assert_eq!(
                    handle
                        .reset_session(SessionResetReason::UserRequested)
                        .await
                        .unwrap(),
                    SessionResetOutcome::ReviewActive
                );
                handle
                    .cancel_review(io.last_review().review_id)
                    .await
                    .unwrap();
            }
            ExecutionMode::Standard => unreachable!(),
        }
        assert!(io.applied.lock().unwrap().is_empty());
        handle.stop().await.unwrap();
    }
}

#[tokio::test]
async fn typed_command_waits_for_the_turn_and_reset_retires_only_the_old_session() {
    use deskdive::control::{
        CommandOrigin, CommandOutcome, ExecutionMode, SessionResetOutcome, SessionResetReason,
        SessionState,
    };
    use deskdive::models::BrainEvent;
    let io = Arc::new(Harness::default());
    let mut cfg = support::config();
    cfg.execution_mode = ExecutionMode::DryRun;
    let control = io.start_with_config(cfg).await;
    let handle = control.clone();
    let terminal = tokio::spawn(async move {
        handle
            .command_with_origin(CommandOrigin::Acp, "draft".into())
            .await
    });
    let (ctx, brain) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if let Some(pair) = io.brains.lock().unwrap().first().cloned() {
                break pair;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(ctx.execution_mode, ExecutionMode::DryRun);
    assert_eq!(ctx.command_origin, Some(CommandOrigin::Acp));
    assert!(!terminal.is_finished());
    let old = envelope(&control.status().await.unwrap());
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: old.clone(),
            update: Update::Ready(Action::Text("draft".into())),
        })
        .unwrap();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    assert_eq!(terminal.await.unwrap().unwrap(), CommandOutcome::Planned);
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.retired.lock().unwrap().is_empty());
    control.stop().await.unwrap();
    let reason = SessionResetReason::ProfileChanged;
    let reset = control.reset_session(reason).await.unwrap();
    let current = control.status().await.unwrap();
    assert_eq!(current.state, SessionState::Terminated);
    assert_ne!(current.session_id, old.session_id);
    assert_eq!(
        reset,
        SessionResetOutcome::Reset {
            session_id: current.session_id,
            reason
        }
    );
    assert_eq!(*io.retired.lock().unwrap(), [old.session_id]);
}

#[test]
fn doctor_auth_is_explicit_and_does_not_claim_a_successful_probe() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("deskdive.toml");
    std::fs::write(&config, "version = 1\n[routing]\n").unwrap();
    let run = |auth| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_deskdive"));
        command
            .env_clear()
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .current_dir(home.path())
            .args(["doctor", "--json", "--config"])
            .arg(&config);
        if auth {
            command.arg("--auth");
        }
        let output = command.output().unwrap();
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        (output.status, report)
    };
    let (_, auth) = run(true);
    assert_eq!(auth["status"], "issues");
    let (status, public) = run(false);
    assert!(status.success());
    assert!(
        public["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["name"] != "realtime_auth")
    );
}

async fn wait_for_inputs(io: &Harness, count: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while io.brain_inputs.lock().unwrap().len() < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

fn start_epoch(brain: &UnboundedSender<BrainEvent>, connection: u64, prompt: u64) -> PromptEpoch {
    use deskdive::models::{ConnectionId, brain::history::EpochId};
    let epoch = PromptEpoch {
        connection_id: ConnectionId(connection),
        prompt_epoch: EpochId(prompt),
    };
    brain
        .unbounded_send(BrainEvent::EpochStarted {
            connection_id: epoch.connection_id,
            prompt_epoch: epoch.prompt_epoch,
        })
        .unwrap();
    epoch
}

// Each model update in these tests has a local capture and must receive
// exactly its own result followed by an observation.
async fn frame_update(
    io: &Harness,
    brain: &UnboundedSender<BrainEvent>,
    mut envelope: deskdive::control::Envelope,
    update: Update,
) -> deskdive::control::ResultMsg {
    use deskdive::models::BrainInput;
    let offset = io.brain_inputs.lock().unwrap().len();
    let id = format!("frame-{offset}");
    envelope.command_id = id.clone();
    brain
        .unbounded_send(BrainEvent::Update { envelope, update })
        .unwrap();
    wait_for_inputs(io, offset + 2).await;
    let inputs = io.brain_inputs.lock().unwrap();
    let [
        BrainInput::ToolResult { command_id, result },
        BrainInput::Observation { .. },
    ] = &inputs[offset..]
    else {
        panic!("expected result and observation for {id}")
    };
    assert_eq!(command_id, &id);
    result.clone()
}

fn point_move() -> Update {
    Update::Ready(Action::Move {
        target: Target::Point(NormPoint { x: 0.25, y: 0.75 }),
    })
}

#[tokio::test]
async fn frame_capture_does_not_commit_a_model_observation() {
    use deskdive::{
        desktop::{CaptureRequest, DesktopBackend},
        frame::{FrameGate, FrameReason},
    };
    let desktop = Harness::default();
    let a = desktop.observe(CaptureRequest::default()).await.unwrap();
    let b = desktop.observe(CaptureRequest::default()).await.unwrap();
    let mut gate = FrameGate::default();
    assert_eq!(gate.observe(&a).reason, FrameReason::Initial);
    assert_eq!(gate.last_sent_observation_id(), None);
    gate.mark_sent(a.observation_id);
    gate.observe(&b);
    assert_eq!(gate.last_sent_observation_id(), Some(a.observation_id));
    gate.mark_sent(b.observation_id);
    assert_eq!(gate.last_sent_observation_id(), Some(b.observation_id));
}

#[tokio::test]
async fn unchanged_frame_only_preserves_the_upload_id_for_its_model_stream() {
    use deskdive::{control::ResultMsg, frame::FrameDelivery};
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("write".into()).await.unwrap();
    wait_for_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let first = envelope(&control.status().await.unwrap());
    let id = first.observation_id.unwrap();
    let epoch = start_epoch(&brain, 1, 1);
    brain
        .unbounded_send(BrainEvent::FrameDelivery {
            epoch,
            delivery: FrameDelivery::Sent(id),
        })
        .unwrap();
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: first.clone(),
            update: Update::Ready(Action::Text("first".into())),
        })
        .unwrap();
    wait_for_inputs(&io, 4).await;
    let latest = control.status().await.unwrap();
    let skipped = latest.observation_id.unwrap();
    assert_ne!(skipped, id);
    // A local capture is not a new model authority, even before the skip
    // notification arrives. A caller guessing this ID must not actuate.
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&latest),
            update: Update::Ready(Action::Text("unseen".into())),
        })
        .unwrap();
    wait_for_inputs(&io, 6).await;
    assert!(matches!(
        &io.brain_inputs.lock().unwrap()[4],
        deskdive::models::BrainInput::ToolResult {
            result: ResultMsg::Nack { .. },
            ..
        }
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    brain
        .unbounded_send(BrainEvent::FrameDelivery {
            epoch,
            delivery: FrameDelivery::Unchanged {
                observation_id: skipped,
                last_sent_observation_id: id,
            },
        })
        .unwrap();
    let mut next = envelope(&latest);
    next.observation_id = Some(id);
    let action = Update::Ready(Action::Text("second".into()));
    let rejected = control.submit(next.clone(), action.clone()).await.unwrap();
    assert!(matches!(rejected, ResultMsg::Nack { .. }));
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: next,
            update: action,
        })
        .unwrap();
    wait_for_inputs(&io, 8).await;
    assert_eq!(io.applied.lock().unwrap().len(), 2);
    control.stop().await.unwrap();
}

#[tokio::test]
async fn model_coordinates_need_an_explicit_visible_frame_but_queries_can_start_cold() {
    use deskdive::{control::ResultMsg, frame::FrameDelivery};
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("inspect".into()).await.unwrap();
    wait_for_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let epoch = start_epoch(&brain, 1, 1);
    let status = control.status().await.unwrap();
    let mut header = envelope(&status);
    let point = NormPoint { x: 0.25, y: 0.75 };
    let target = Target::Point(point);
    let query = Target::Query("inbox".into());
    // Knowing the local ID is insufficient. After rotation even a delivery
    // on the previous connection cannot authorize input on the new one.
    brain
        .unbounded_send(BrainEvent::FrameDelivery {
            epoch,
            delivery: FrameDelivery::Sent(header.observation_id.unwrap()),
        })
        .unwrap();
    start_epoch(&brain, 2, 2);
    let result = frame_update(&io, &brain, header.clone(), point_move()).await;
    assert!(matches!(result, ResultMsg::Nack { reason, .. } if reason == "Stale observation"));
    header.observation_id = None;
    for update in [
        Update::Ready(Action::Click {
            target: target.clone(),
            button: MouseButton::Left,
            count: 1,
        }),
        Update::Ready(Action::Move {
            target: target.clone(),
        }),
        Update::Ready(Action::Scroll {
            target: target.clone(),
            delta: 1,
        }),
        Update::Ready(Action::Drag {
            from: target.clone(),
            to: query.clone(),
        }),
        Update::Ready(Action::Drag {
            from: query.clone(),
            to: target.clone(),
        }),
        Update::Ready(Action::Inspect {
            target: Some(target),
            region: None,
        }),
        Update::Ready(Action::Circle {
            center: point,
            radius_px: 8.,
        }),
        Update::SceneDelta {
            base_revision: status.scene_revision,
            changes: vec![OverlayShape::Circle {
                center: point,
                radius_px: 8.,
            }],
        },
    ] {
        let result = frame_update(&io, &brain, header.clone(), update).await;
        assert!(matches!(result, ResultMsg::Nack { reason, .. } if reason == "Stale observation"));
    }
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(io.applied.lock().unwrap().is_empty());
    let result = frame_update(
        &io,
        &brain,
        header,
        Update::Ready(Action::Move { target: query }),
    )
    .await;
    assert!(matches!(result, ResultMsg::Executed { .. }));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    control.stop().await.unwrap();
}

#[tokio::test]
async fn explicit_bounds_queries_without_an_observation_are_stale() {
    use deskdive::control::ResultMsg;
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("inspect".into()).await.unwrap();
    wait_for_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    start_epoch(&brain, 1, 1);
    let mut header = envelope(&control.status().await.unwrap());
    header.observation_id = None;
    let bounds = Target::Query(r#"{"bounds":{"x":20,"y":35,"width":60,"height":24}}"#.into());
    let query = Target::Query("inbox".into());
    for action in [
        Action::Move {
            target: bounds.clone(),
        },
        Action::Drag {
            from: bounds.clone(),
            to: query.clone(),
        },
        Action::Drag {
            from: query,
            to: bounds,
        },
    ] {
        let result = frame_update(&io, &brain, header.clone(), Update::Ready(action)).await;
        assert!(matches!(result, ResultMsg::Nack { reason, .. } if reason == "Stale observation"));
    }
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(io.applied.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

#[tokio::test]
async fn semantic_click_with_pixel_bounds_requires_a_transmitted_observation() {
    use deskdive::{control::ResultMsg, frame::FrameDelivery};
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("inspect".into()).await.unwrap();
    wait_for_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let epoch = start_epoch(&brain, 1, 1);
    let mut header = envelope(&control.status().await.unwrap());
    let id = header.observation_id.take().unwrap();
    let click = |intent: &str| Update::SemanticAction {
        intent: intent.into(),
        target: r#"{"bounds":{"x":20,"y":35,"width":60,"height":24}}"#.into(),
        expected_effect: "Inbox opened".into(),
    };
    for intent in ["click", "Click"] {
        let result = frame_update(&io, &brain, header.clone(), click(intent)).await;
        assert!(matches!(result, ResultMsg::Nack { reason, .. } if reason == "Stale observation"));
    }
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(io.applied.lock().unwrap().is_empty());

    brain
        .unbounded_send(BrainEvent::FrameDelivery {
            epoch,
            delivery: FrameDelivery::Sent(id),
        })
        .unwrap();
    header.observation_id = Some(id);
    let result = frame_update(&io, &brain, header, click("click")).await;
    assert!(matches!(result, ResultMsg::Verified(_)));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    control.stop().await.unwrap();
}

#[tokio::test]
async fn duplex_barge_in_requires_delivery_of_the_next_capture_on_the_retained_epoch() {
    use deskdive::{control::ResultMsg, frame::FrameDelivery, models::ModelCapabilities};
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            brain_audio_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    control.command("inspect".into()).await.unwrap();
    wait_for_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let before = control.status().await.unwrap();
    let epoch = start_epoch(&brain, 6, 3);
    brain
        .unbounded_send(BrainEvent::FrameDelivery {
            epoch,
            delivery: FrameDelivery::Sent(before.observation_id.unwrap()),
        })
        .unwrap();
    brain.unbounded_send(BrainEvent::Interrupted).unwrap();
    let resumed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let status = control.status().await.unwrap();
            if status.generation_id != before.generation_id {
                break status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(resumed.observation_id, None);
    let result = frame_update(
        &io,
        &brain,
        envelope(&resumed),
        Update::Ready(Action::Inspect {
            target: None,
            region: None,
        }),
    )
    .await;
    assert!(matches!(result, ResultMsg::Executed { .. }));
    let captured = control.status().await.unwrap();
    let id = captured.observation_id.unwrap();
    assert_ne!(Some(id), before.observation_id);
    let result = frame_update(&io, &brain, envelope(&captured), point_move()).await;
    assert!(matches!(result, ResultMsg::Nack { reason, .. } if reason == "Stale observation"));
    assert!(io.applied.lock().unwrap().is_empty());
    brain
        .unbounded_send(BrainEvent::FrameDelivery {
            epoch,
            delivery: FrameDelivery::Sent(id),
        })
        .unwrap();
    let result = frame_update(&io, &brain, envelope(&captured), point_move()).await;
    assert!(matches!(result, ResultMsg::Executed { receipt, .. } if receipt.observation_id == id));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    control.stop().await.unwrap();
}

#[tokio::test]
async fn a_delayed_frame_receipt_cannot_authorize_input_on_a_replacement_connection() {
    use deskdive::{control::ResultMsg, frame::FrameDelivery};
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("inspect".into()).await.unwrap();
    wait_for_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let header = envelope(&control.status().await.unwrap());
    let id = header.observation_id.unwrap();
    let old = start_epoch(&brain, 1, 1);
    let current = start_epoch(&brain, 2, 2);
    // Neither number alone is sufficient, even when the image ID is identical.
    for epoch in [
        old,
        PromptEpoch {
            connection_id: current.connection_id,
            ..old
        },
        PromptEpoch {
            prompt_epoch: current.prompt_epoch,
            ..old
        },
        current,
    ] {
        brain
            .unbounded_send(BrainEvent::FrameDelivery {
                epoch,
                delivery: FrameDelivery::Sent(id),
            })
            .unwrap();
        let result = frame_update(&io, &brain, header.clone(), point_move()).await;
        if epoch == current {
            assert!(
                matches!(result, ResultMsg::Executed { receipt, .. } if receipt.observation_id == id)
            );
        } else {
            assert!(
                matches!(&result, ResultMsg::Nack { reason, .. } if reason == "Stale observation"),
                "{epoch:?}: {result:?}"
            );
            assert!(io.applied.lock().unwrap().is_empty());
        }
    }
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    control.stop().await.unwrap();
}

#[tokio::test]
async fn new_epoch_accepts_a_reupload_of_the_last_offered_frame() {
    use deskdive::{control::ResultMsg, frame::FrameDelivery};
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("inspect".into()).await.unwrap();
    wait_for_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let header = envelope(&control.status().await.unwrap());
    let id = header.observation_id.unwrap();
    for n in [1, 2] {
        let epoch = start_epoch(&brain, n, n);
        brain
            .unbounded_send(BrainEvent::FrameDelivery {
                epoch,
                delivery: FrameDelivery::Sent(id),
            })
            .unwrap();
    }
    let result = frame_update(&io, &brain, header, point_move()).await;
    assert!(matches!(result, ResultMsg::Executed { receipt, .. } if receipt.observation_id == id));
    assert_eq!(io.applied.lock().unwrap()[0].0, id);
    control.stop().await.unwrap();
}

#[tokio::test]
async fn rotation_grant_requires_the_current_connection_and_epoch() {
    use deskdive::models::{
        BrainEvent, BrainInput, ConnectionId,
        brain::{
            EpochRotation,
            history::{EpochId, EpochRotationReason},
        },
    };
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("inspect".into()).await.unwrap();
    wait_for_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let current = EpochRotation {
        connection_id: ConnectionId(8),
        prompt_epoch: EpochId(2),
        reason: EpochRotationReason::ImageBudget,
    };
    brain
        .unbounded_send(BrainEvent::EpochStarted {
            connection_id: current.connection_id,
            prompt_epoch: current.prompt_epoch,
        })
        .unwrap();
    let visible = control.status().await.unwrap().observation_id.unwrap();
    brain
        .unbounded_send(BrainEvent::FrameDelivery {
            epoch: current.epoch(),
            delivery: deskdive::frame::FrameDelivery::Sent(visible),
        })
        .unwrap();
    for request in [
        EpochRotation {
            connection_id: ConnectionId(7),
            ..current
        },
        EpochRotation {
            prompt_epoch: EpochId(1),
            ..current
        },
        current,
    ] {
        brain
            .unbounded_send(BrainEvent::BarrierReady(request))
            .unwrap();
    }
    wait_for_inputs(&io, 3).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[2], BrainInput::RotateEpoch(accepted) if accepted == &current)
    );
    // A late receipt cannot change the current epoch. Once the first grant
    // was consumed, an idle adapter can request it again on the same epoch.
    brain
        .unbounded_send(BrainEvent::FrameDelivery {
            epoch: PromptEpoch {
                connection_id: ConnectionId(7),
                ..current.epoch()
            },
            delivery: deskdive::frame::FrameDelivery::Sent(visible),
        })
        .unwrap();
    brain
        .unbounded_send(BrainEvent::BarrierReady(current))
        .unwrap();
    wait_for_inputs(&io, 4).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[3], BrainInput::RotateEpoch(accepted) if accepted == &current)
    );
    // New work can still revoke readiness after the adapter has read the grant.
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("resume".into())),
        })
        .unwrap();
    wait_for_inputs(&io, 6).await;
    assert!(matches!(
        &io.brain_inputs.lock().unwrap()[4],
        BrainInput::ToolResult {
            result: deskdive::control::ResultMsg::Executed { .. },
            ..
        }
    ));
    brain
        .unbounded_send(BrainEvent::BarrierReady(current))
        .unwrap();
    wait_for_inputs(&io, 7).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[6], BrainInput::RotateEpoch(accepted) if accepted == &current)
    );
    control.stop().await.unwrap();
}

#[tokio::test]
async fn client_observe_cannot_change_or_supply_the_dialogue_frame() {
    use deskdive::{
        control::ResultMsg,
        desktop::CaptureRequest,
        frame::FrameDelivery,
        models::{BrainEvent, BrainInput},
    };
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("inspect".into()).await.unwrap();
    wait_for_inputs(&io, 2).await;
    let model = control.status().await.unwrap();
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let epoch = start_epoch(&brain, 4, 3);
    brain
        .unbounded_send(BrainEvent::FrameDelivery {
            epoch,
            delivery: FrameDelivery::Sent(model.observation_id.unwrap()),
        })
        .unwrap();
    let client = control
        .observe(CaptureRequest {
            monitor_id: Some("remote".into()),
            max_size: Some((100, 100)),
            region: None,
        })
        .await
        .unwrap();
    assert_ne!(Some(client.observation_id), model.observation_id);
    assert_eq!(
        control.status().await.unwrap().observation_id,
        model.observation_id
    );
    let mut forged = envelope(&model);
    forged.observation_id = Some(client.observation_id);
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: forged,
            update: Update::Ready(Action::Text("unseen".into())),
        })
        .unwrap();
    wait_for_inputs(&io, 4).await;
    assert!(matches!(
        &io.brain_inputs.lock().unwrap()[2],
        BrainInput::ToolResult {
            result: ResultMsg::Nack { .. },
            ..
        }
    ));
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[3], BrainInput::Observation{observation,..} if Some(observation.observation_id)==model.observation_id)
    );
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&model),
            update: Update::Ready(Action::Text("actual".into())),
        })
        .unwrap();
    wait_for_inputs(&io, 6).await;
    assert_eq!(
        io.applied.lock().unwrap().as_slice(),
        &[(
            model.observation_id.unwrap(),
            deskdive::desktop::Primitive::Text("actual".into())
        )]
    );
    assert!(!io.brain_inputs.lock().unwrap().iter().any(|item| matches!(item,BrainInput::Observation {observation,..} if observation.observation_id == client.observation_id)));
    control.stop().await.unwrap();
}

#[tokio::test]
async fn overlay_transports_numbered_vectors_and_one_exclusive_trusted_card() {
    use deskdive::{
        daemon::{AgentPermissionDecision, AgentPermissionRequest, JobRef},
        desktop::Rect,
        overlay::{
            ConfirmPreview, FakeOverlay, HudContext, HudPresentation, HudTarget, Overlay,
            OverlayEvent, PillState, ReviewPrompt, Scene, TrustedPresentation,
        },
    };
    use futures::StreamExt;
    let overlay = FakeOverlay::new();
    let scene = Scene {
        revision: 1,
        bounds: Rect {
            x: 0,
            y: 0,
            width: 600,
            height: 500,
        },
        pill: PillState::Running,
        shapes: vec![OverlayShape::Label {
            at: NormPoint { x: 0.5, y: 0.4 },
            text: "model".into(),
        }],
    };
    let mut target = ConfirmPreview::target(HudTarget {
        point: (5, 8),
        bounds: Some(scene.bounds),
    });
    target.label = Some("Save".into());
    let drag = ConfirmPreview::drag((5, 8), (200, 300));
    overlay
        .present_dry_run(
            scene.clone(),
            HudContext::default(),
            vec![target.clone(), drag.clone()],
        )
        .await
        .unwrap();
    let HudPresentation::DryRun(steps) = overlay.presentation() else {
        panic!()
    };
    assert_eq!(steps[0].step_index.unwrap().get(), 1);
    assert_eq!(steps[1].step_index.unwrap().get(), 2);
    assert_eq!(steps[1].geometry, drag.geometry);
    let review = TrustedPresentation::DesktopReview {
        prompt: ReviewPrompt {
            review_id: 4,
            presentation_id: 7,
            details: deskdive::overlay::ReviewDetails::from_summary("click"),
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(5),
        },
        preview: Some(target),
    };
    overlay
        .present_trusted(scene.clone(), HudContext::default(), review.clone())
        .await
        .unwrap();
    assert!(overlay.scene().unwrap().shapes.is_empty());
    assert_eq!(overlay.presentation(), HudPresentation::Trusted(review));
    let agent = TrustedPresentation::AgentPermission {
        presentation_id: 8,
        uplink_name: "codex".into(),
        request: AgentPermissionRequest {
            job_ref: JobRef(uuid::Uuid::new_v4()),
            request_id: "one".into(),
            title: "Run".into(),
            allow_once: Some("once".into()),
            reject_once: None,
        },
    };
    assert!(
        overlay
            .present_trusted(scene.clone(), HudContext::default(), agent.clone())
            .await
            .is_err()
    );
    overlay.present(scene.clone()).await.unwrap();
    overlay
        .present_trusted(scene.clone(), HudContext::default(), agent.clone())
        .await
        .unwrap();
    assert_eq!(
        overlay.presentation(),
        HudPresentation::Trusted(agent.clone())
    );
    assert!(
        overlay
            .present_dry_run(scene.clone(), HudContext::default(), vec![drag])
            .await
            .is_err()
    );
    let mut events = overlay.events();
    let allow = AgentPermissionDecision::AllowOnce {
        option_id: "once".into(),
    };
    overlay.emit(OverlayEvent::AgentPermissionDecided {
        presentation_id: 8,
        decision: allow.clone(),
    });
    let old = events.next().await.unwrap().unwrap();
    assert_eq!(agent.agent_decision(&old), Some(&allow));
    overlay.present(scene.clone()).await.unwrap();
    let TrustedPresentation::AgentPermission { mut request, .. } = agent else {
        unreachable!()
    };
    request.request_id = "two".into();
    let next = TrustedPresentation::AgentPermission {
        presentation_id: 9,
        uplink_name: "codex".into(),
        request,
    };
    overlay
        .present_trusted(scene.clone(), HudContext::default(), next.clone())
        .await
        .unwrap();
    assert!(next.agent_decision(&old).is_none());
    overlay.emit(OverlayEvent::AgentPermissionDecided {
        presentation_id: 9,
        decision: allow.clone(),
    });
    let fresh = events.next().await.unwrap().unwrap();
    assert_eq!(next.agent_decision(&fresh), Some(&allow));

    let noop = deskdive::overlay::NoopOverlay::new();
    assert!(
        noop.present_trusted(scene.clone(), HudContext::default(), next)
            .await
            .is_err()
    );
    noop.present_dry_run(scene, HudContext::default(), vec![])
        .await
        .unwrap();
}

#[test]
fn catalog_discovers_local_packs_and_falls_back_per_state() {
    use deskdive::overlay::companion::{
        CompanionState, SkinCatalog, SkinFrame, SkinId, SkinLoadOutcome,
    };
    let root = tempfile::tempdir().unwrap();
    let mut catalog = SkinCatalog::new(root.path()).unwrap();
    let builtin = SkinId::default();
    assert_eq!(
        catalog.list_skins().unwrap(),
        std::slice::from_ref(&builtin)
    );
    let custom: SkinId = "reef".parse().unwrap();
    let path = catalog.manifest_path(&custom);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "fps=12\n[states]\nidle='idle.png'\nlistening=['a.png','b.png']",
    )
    .unwrap();
    assert_eq!(
        catalog.list_skins().unwrap(),
        [builtin.clone(), custom.clone()]
    );
    assert_eq!(catalog.select(&custom), SkinLoadOutcome::Selected);
    assert_eq!(catalog.active(), &custom);
    assert_eq!(
        catalog.frame(CompanionState::Listening, 3),
        SkinFrame::Png("b.png")
    );
    assert_eq!(
        catalog.frame(CompanionState::Confirm, 0),
        SkinFrame::BuiltIn
    );
    std::fs::write(path, "[states]\nidle='../escape.png'").unwrap();
    assert_eq!(catalog.select(&custom), SkinLoadOutcome::Fallback);
    assert_eq!(catalog.active(), &builtin);
    assert_eq!(catalog.frame(CompanionState::Idle, 0), SkinFrame::BuiltIn);
    assert_eq!(catalog.select(&builtin), SkinLoadOutcome::BuiltIn);
}

#[tokio::test]
async fn terminal_command_retains_unverified_input_through_stream_finish() {
    use deskdive::{
        control::{CommandOrigin, CommandOutcome, ResultMsg},
        models::{BrainEvent, BrainInput},
    };
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let handle = control.clone();
    let outcome = tokio::spawn(async move {
        handle
            .command_with_origin(CommandOrigin::Cli, "write".into())
            .await
    });
    wait_for_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    io.fail_capture
        .store(true, std::sync::atomic::Ordering::Relaxed);
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("once".into())),
        })
        .unwrap();
    wait_for_inputs(&io, 3).await;
    assert!(matches!(
        &io.brain_inputs.lock().unwrap()[2],
        BrainInput::ToolResult {
            result: ResultMsg::AppliedUnverified { .. },
            ..
        }
    ));
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    assert_eq!(
        outcome.await.unwrap().unwrap(),
        CommandOutcome::AppliedUnverified
    );
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    control.stop().await.unwrap();
}

#[tokio::test]
async fn presentation_slot_is_claimed_before_poll_and_released_on_drop() {
    use deskdive::{
        desktop::Rect,
        overlay::{
            ConfirmPreview, FakeOverlay, HudContext, Overlay, PillState, ReviewPrompt, Scene,
            TrustedPresentation,
        },
    };
    let overlay = FakeOverlay::new();
    let other = overlay.clone();
    let scene = Scene {
        revision: 0,
        bounds: Rect {
            x: 0,
            y: 0,
            width: 64,
            height: 64,
        },
        shapes: vec![],
        pill: PillState::Running,
    };
    let review = |id| TrustedPresentation::DesktopReview {
        prompt: ReviewPrompt {
            review_id: id,
            presentation_id: id,
            details: deskdive::overlay::ReviewDetails::from_summary("Click"),
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(5),
        },
        preview: None,
    };
    let dry = || {
        other.present_dry_run(
            scene.clone(),
            HudContext::default(),
            vec![ConfirmPreview::drag((0, 0), (1, 1))],
        )
    };
    let trusted = |id| overlay.present_trusted(scene.clone(), HudContext::default(), review(id));
    let first = trusted(1);
    let second = trusted(2);
    let preview = dry();
    first.await.unwrap();
    assert!(second.await.is_err());
    assert!(preview.await.is_err());
    assert_eq!(overlay.active_trusted().unwrap().presentation_id(), 1);

    overlay.present(scene.clone()).await.unwrap();
    let held = dry();
    assert!(trusted(3).await.is_err());
    assert!(dry().await.is_err());
    drop(held);
    let abandoned = trusted(4);
    assert!(dry().await.is_err());
    drop(abandoned);
    dry().await.unwrap();
}

#[tokio::test]
async fn brain_context_and_epoch_replacement_keep_the_selected_memory_profile() {
    use deskdive::{
        config::{EpochSnapshot, MemoryRevision, MemorySnapshot},
        control::{ControlConfig, ExecutionMode},
        models::{
            BrainInput, ConnectionId,
            brain::{
                EpochRotation,
                history::{AnchorKind, EpochId, EpochRotationReason, PinnedAnchors},
            },
        },
    };
    for (enabled, profile) in [(true, "work"), (false, "personal")] {
        let app = AppConfig::from_toml_str(&format!(
            "[routing]\n[memory]\nenabled={enabled}\nprofile='{profile}'"
        ))
        .unwrap();
        let io = Arc::new(Harness::default());
        let control = io.start_with_config(ControlConfig::from(&app)).await;
        control.command("inspect".into()).await.unwrap();
        wait_for_inputs(&io, 2).await;
        let ctx = io.brains.lock().unwrap()[0].0.clone();
        assert_eq!(ctx.memory.enabled, enabled);
        assert_eq!(ctx.memory.profile.as_str(), profile);
        let mut anchors = PinnedAnchors::default();
        anchors.pin(AnchorKind::Constraint, "local-only").unwrap();
        let snapshot = EpochSnapshot {
            execution_mode: ExecutionMode::Guide,
            anchors,
            summary: "session-only".into(),
            memory: enabled.then(|| MemorySnapshot {
                profile: ctx.memory.profile,
                revision: MemoryRevision(8),
                text: "profile-only".into(),
            }),
        };
        let flush = BrainInput::FlushEpoch {
            rotation: EpochRotation {
                connection_id: ConnectionId(4),
                prompt_epoch: EpochId(2),
                reason: EpochRotationReason::MemoryReloaded,
            },
            replacement: Arc::new(snapshot),
        };
        let debug = format!("{flush:?}");
        for text in ["local-only", "session-only", "profile-only"] {
            assert!(!debug.contains(text));
        }
        let BrainInput::FlushEpoch { replacement, .. } = flush else {
            unreachable!()
        };
        assert_eq!(replacement.anchors.entries()[0].1, "local-only");
        assert_eq!(
            replacement.memory.as_ref().map(|m| m.profile.as_str()),
            enabled.then_some(profile)
        );
        control.stop().await.unwrap();
    }
}

#[test]
fn block_feedback_round_trips_exact_progress_and_abort_state() {
    use deskdive::{
        control::{BlockOutcome, ResultMsg, SessionState},
        models::BrainInput,
    };
    for (outcome, expected) in [
        (
            BlockOutcome::Completed { completed_steps: 3 },
            json!({"status":"completed","completed_steps":3}),
        ),
        (
            BlockOutcome::Planned { planned_steps: 2 },
            json!({"status":"planned","planned_steps":2}),
        ),
        (
            BlockOutcome::Aborted {
                completed_steps: 1,
                planned_steps: 0,
                state: SessionState::Paused,
                reason: "cancelled".into(),
            },
            json!({"status":"aborted","completed_steps":1,"planned_steps":0,"state":"paused","reason":"cancelled"}),
        ),
    ] {
        let feedback = BrainInput::ToolResult {
            command_id: "block-1".into(),
            result: ResultMsg::Block(outcome.clone()),
        };
        let BrainInput::ToolResult { result, .. } = feedback else {
            unreachable!()
        };
        let payload = result.wire_payload();
        assert_eq!(payload, json!({"status":"block","outcome":expected}));
        assert_eq!(
            serde_json::from_value::<BlockOutcome>(payload["outcome"].clone()).unwrap(),
            outcome
        );
    }
}

#[test]
fn spatial_history_record_round_trips_and_misses_unknown_timestamps() {
    use deskdive::control::SessionState;
    use deskdive::telemetry::{
        HistoryRecord, HistoryStep, JsonlLedger, TelemetryEvent, TelemetrySink,
        history::{
            HistoryAction, HistoryDescriptor, HistoryDisposition, HistoryPoint, HistorySteps,
            HistoryVersion,
        },
    };

    let dir = tempfile::tempdir().unwrap();
    let ledger = JsonlLedger::new(dir.path().to_path_buf()).unwrap();
    let session_id = uuid::Uuid::new_v4();
    let timestamp_ms = 1_700_000_000_123_u64;
    let step = HistoryStep {
        version: HistoryVersion::V1,
        action: HistoryAction::Click,
        descriptor: HistoryDescriptor::Point(HistoryPoint::try_from([0.25, 0.75]).unwrap()),
        display_ref: 0,
        offset_ms: 15,
        disposition: HistoryDisposition::Verified,
        confirmed: false,
        dry_run: false,
    };
    let steps = HistorySteps::try_from(vec![step]).unwrap();
    ledger
        .record(TelemetryEvent::History(HistoryRecord {
            timestamp_ms,
            session_id,
            generation_id: 2,
            turn_id: 7,
            state: SessionState::Listening,
            elapsed_ms: 250,
            steps: steps.clone(),
        }))
        .unwrap();

    assert_eq!(
        ledger
            .find_history_steps_at(session_id, Some(timestamp_ms))
            .unwrap(),
        Some(steps)
    );
    assert_eq!(
        ledger
            .find_history_steps_at(session_id, Some(timestamp_ms + 1))
            .unwrap(),
        None
    );
}

#[test]
fn catalog_and_route_plan_preserve_legacy_compatibility_and_session_meter() {
    use deskdive::config::{AppConfig, ProviderConfig};
    use deskdive::models::{
        CapabilityRole, Catalog, DecisionPlan, DisclosureTier, ModelError, RoutePlan, SessionMeter,
        WireProtocol, brain::Usage,
    };

    let catalog = Catalog::builtin();
    assert!(catalog.is_operational(WireProtocol::GeminiHttp));
    let default_plan = RoutePlan::resolve(&AppConfig::default(), &catalog).unwrap();
    assert_eq!(default_plan.decide, DecisionPlan::Local);

    for legacy_kind in ["vlx", "os_then_vlx", "systemone"] {
        let provider = ProviderConfig {
            kind: legacy_kind.into(),
            ..Default::default()
        };
        assert_eq!(
            catalog.resolve_protocol(&provider).unwrap(),
            WireProtocol::LegacyVlx
        );
    }

    let sys1 = ProviderConfig {
        kind: "systemone".into(),
        protocol: Some("systemone".into()),
        ..Default::default()
    };
    assert_eq!(
        catalog.resolve_protocol(&sys1).unwrap(),
        WireProtocol::SystemOne
    );

    let opencode = ProviderConfig {
        kind: "opencode".into(),
        ..Default::default()
    };
    assert_eq!(
        catalog.resolve_protocol(&opencode).unwrap(),
        WireProtocol::SystemOne
    );

    let decisions = ProviderConfig {
        kind: "openai-decisions".into(),
        ..Default::default()
    };
    assert_eq!(
        catalog.resolve_protocol(&decisions).unwrap(),
        WireProtocol::OpenAiDecisions
    );

    let ollama = ProviderConfig {
        kind: "ollama".into(),
        model: Some("local-model".into()),
        ..Default::default()
    };
    let local_route = catalog
        .resolve_provider("local-ollama", &ollama, CapabilityRole::Brain)
        .unwrap();
    assert_eq!(local_route.disclosure, DisclosureTier::Local);
    let capped = SessionMeter::new(Some(100));
    capped.reserve(&local_route).unwrap();
    assert_eq!(
        capped.settle(
            &local_route,
            &Usage {
                input_tokens: 500,
                output_tokens: 200,
                ..Usage::default()
            }
        ),
        Some(0)
    );
    assert_eq!(capped.known_micro_usd(), 0);

    let unpriced_cloud = ProviderConfig {
        kind: "openai-compat".into(),
        endpoint: Some("https://example.invalid/v1".into()),
        model: Some("custom-model".into()),
        ..Default::default()
    };
    let cloud_route = catalog
        .resolve_provider("custom-cloud", &unpriced_cloud, CapabilityRole::Brain)
        .unwrap();
    assert_eq!(cloud_route.disclosure, DisclosureTier::Cloud);
    assert!(matches!(
        capped.reserve(&cloud_route),
        Err(ModelError::Unavailable(_))
    ));

    let uncapped = SessionMeter::new(None);
    uncapped.reserve(&cloud_route).unwrap();
    assert!(uncapped.has_unknown());
}

#[test]
fn authority_epoch_and_desktop_claim_contracts() {
    use deskdive::control::{
        Authority, ClaimError, DesktopClaim, ExecutionEpoch, GrantOwner, ProposalOrigin,
    };
    use std::time::Instant;

    let mut auth = Authority::new();
    for _ in 0..11 {
        auth.revoke();
        auth.reactivate();
    }
    assert_eq!(auth.epoch(), ExecutionEpoch(12));
    let now = Instant::now();
    let lease = auth.acquire(GrantOwner::Mcp, None, now).unwrap();
    let stale_origin = ProposalOrigin {
        session_id: "s1".into(),
        epoch: ExecutionEpoch(12),
        generation_id: 1,
        turn_id: 1,
    };
    assert!(auth.permits(&stale_origin));
    assert_eq!(auth.revoke(), ExecutionEpoch(13));
    assert!(!auth.permits(&stale_origin));
    auth.reactivate();
    assert!(!auth.permits(&stale_origin));
    assert!(!auth.release(lease.id));

    let dir = tempfile::tempdir().unwrap();
    let claim = DesktopClaim::try_acquire(dir.path()).unwrap();
    assert!(matches!(
        DesktopClaim::try_acquire(dir.path()),
        Err(ClaimError::Busy(_))
    ));
    let lock_path = claim.path().to_path_buf();
    assert!(lock_path.exists());
    drop(claim);
    assert!(lock_path.exists());
    let _reacquired = DesktopClaim::try_acquire(dir.path()).unwrap();
}

#[test]
fn submission_outcome_round_trips_over_json_and_msgpack() {
    use deskdive::control::{BlockOutcome, GrantOwner, SessionState};
    use deskdive::host::{
        Assessment, ExecutionReceipt, Plan, Rejection, ReviewId, SubmissionOutcome,
    };
    use deskdive::models::Verdict;

    let receipt = ExecutionReceipt {
        observation_id: 9,
        queued_ms: 4,
        grounding_ms: Some(12),
        execution_ms: 30,
    };
    for outcome in [
        SubmissionOutcome::Rejected(Rejection::Busy(GrantOwner::Cli)),
        SubmissionOutcome::Rejected(Rejection::Blocked(SessionState::Paused)),
        SubmissionOutcome::Reviewing(ReviewId(7)),
        SubmissionOutcome::Planned(Plan {
            observation_id: Some(5),
            planned_steps: Some(2),
            label: Some("Click OK".into()),
        }),
        SubmissionOutcome::Applied {
            receipt: receipt.clone(),
            verification: Assessment::Evidence(Verdict::Confirmed {
                reason: "ok".into(),
            }),
        },
        SubmissionOutcome::Applied {
            receipt,
            verification: Assessment::Unavailable("capture skipped".into()),
        },
        SubmissionOutcome::Block(BlockOutcome::Completed { completed_steps: 2 }),
    ] {
        let json = serde_json::to_value(&outcome).unwrap();
        assert_eq!(
            serde_json::from_value::<SubmissionOutcome>(json).unwrap(),
            outcome
        );
        let msgpack = rmp_serde::to_vec_named(&outcome).unwrap();
        assert_eq!(
            rmp_serde::from_slice::<SubmissionOutcome>(&msgpack).unwrap(),
            outcome
        );
    }
}
