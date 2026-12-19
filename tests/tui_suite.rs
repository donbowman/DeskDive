use crossterm::event::KeyCode::{self, Backspace, Char, Down, End, Enter, Esc, Home, Up};
use deskdive::{
    config::{AppConfig, EnvFileStore, PROVIDER_KINDS, QwenRegion, RoleRoute},
    control::{ActionPacing, ControlStatus, ExecutionMode, SessionState},
    daemon::{DaemonIpc, DaemonStatus, InstanceMetadata, IpcRequest, IpcResponse, RuntimeSettings},
    desktop::FakeDesktop,
    i18n::{I18nCatalog, Locale, MsgKey},
    overlay::{FakeOverlay, HudOptions, OverlayShape, PillState},
    telemetry::{HistoryRecord, UsageSummary, history::*},
    tui::*,
};
use ratatui::{Terminal, backend::TestBackend};
use std::{fs, io};
use unicode_width::UnicodeWidthStr;
fn screen(term: &Terminal<TestBackend>) -> String {
    let b = term.backend().buffer();
    (0..b.area.height)
        .map(|y| {
            let mut x = 0;
            let mut text = String::new();
            while x < b.area.width {
                let symbol = b[(x, y)].symbol();
                text.push_str(symbol);
                x += symbol.width().max(1) as u16;
            }
            text
        })
        .collect::<Vec<_>>()
        .join("\n")
}
#[tokio::test(start_paused = true)]
async fn probe_draws_then_clears() {
    let desktop = FakeDesktop::new();
    let overlay = FakeOverlay::new();
    let check = deskdive::cli::dispatch_self_check(&desktop, &overlay);
    let inspect = async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let s = overlay.scene().unwrap();
        assert_eq!(s.pill, PillState::Ready);
        assert!(matches!(
            s.shapes.as_slice(),
            [OverlayShape::Arrow { .. }, OverlayShape::Label { .. }]
        ));
    };
    let (result, _) = tokio::join!(check, inspect);
    let report = result.unwrap();
    assert!(report.hud_visible && report.captured);
    assert_eq!(desktop.observations().len(), 1);
    assert!(overlay.scene().unwrap().shapes.is_empty());
    assert!(desktop.recorded().is_empty());
}
#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_display_check() {
    if std::env::var_os("DISPLAY").is_some() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        let result =
            deskdive::diagnostics::run_local_self_check(&AppConfig::default(), Default::default())
                .await
                .unwrap();
        assert!(result.captured && result.hud_visible);
    }
}
struct Accepted;
impl DaemonIpc for Accepted {
    fn request(&self, _: IpcRequest) -> futures::future::BoxFuture<'_, io::Result<IpcResponse>> {
        Box::pin(async { Ok(IpcResponse::Accepted) })
    }
}

fn draw(app: &Console, w: u16, h: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| app.render(f)).unwrap();
    for cell in term.backend().buffer().content() {
        use ratatui::style::Color;
        assert_eq!(cell.bg, Color::Reset);
        if app.display.no_color || app.display.ascii {
            assert_eq!(cell.fg, Color::Reset)
        }
    }
    let rendered = screen(&term);
    assert!(rendered.lines().all(|l| l.width() == w as usize));
    assert!(!rendered.contains(['□', '�', '┐', '└', '`']));
    for banned in [
        "--",
        "os error",
        "workspace_id",
        "text_input_tokens",
        "Some(",
        "MissingEnv",
        "{count}",
        "{ms}",
    ] {
        assert!(!rendered.contains(banned), "{rendered}")
    }
    if app.display.ascii {
        assert!(rendered.is_ascii())
    }
    rendered
}
fn fixture(cfg: &str) -> (tempfile::TempDir, std::path::PathBuf, Console) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("separate");
    fs::create_dir(&path).unwrap();
    let path = path.join("settings.toml");
    fs::write(&path, format!("# keep this\nversion = 1\n[routing]\n{cfg}")).unwrap();
    let mut app = Console::open(
        &path,
        root.path(),
        AppConfig::from_file(&path).unwrap(),
        &HudOptions::default(),
    );
    app.display = Display::default();
    app.receive(&IpcRequest::Status, Err(io::Error::from_raw_os_error(2)));
    (root, path, app)
}
fn keys(a: &mut Console, sequence: &[KeyCode]) {
    for &k in sequence {
        assert_eq!(a.handle(k), Action::None, "{k:?}")
    }
}
fn type_text(a: &mut Console, s: &str) {
    for ch in s.chars() {
        assert_eq!(a.handle(Char(ch)), Action::None)
    }
}
fn erase(a: &mut Console) {
    a.handle(End);
    for _ in 0..128 {
        a.handle(Backspace);
    }
}
fn history_record(id: uuid::Uuid, ms: u64) -> HistoryRecord {
    HistoryRecord {
        timestamp_ms: ms,
        session_id: id,
        generation_id: 0,
        turn_id: 1,
        state: SessionState::Ready,
        elapsed_ms: 12,
        steps: vec![HistoryStep {
            version: HistoryVersion::V1,
            action: HistoryAction::Click,
            descriptor: HistoryDescriptor::Point([0.1, 0.2].try_into().unwrap()),
            display_ref: 0,
            offset_ms: 1,
            disposition: HistoryDisposition::Verified,
            confirmed: true,
            dry_run: false,
        }]
        .try_into()
        .unwrap(),
    }
}
fn connected(app: &mut Console, nonce: uuid::Uuid, revision: u64, locale: Locale) {
    let status = DaemonStatus {
        session: ControlStatus {
            state: SessionState::Ready,
            session_id: String::new(),
            generation_id: 0,
            scene_revision: 0,
            observation_id: None,
            next_seq: 0,
            review_id: None,
            execution_epoch: Default::default(),
            grant_owner: None,
        },
        grant_owner: None,
        settings: RuntimeSettings {
            revision,
            locale,
            ..Default::default()
        },
        active_route: Some("Studio / model".into()),
        active_jobs: 0,
        permission_pending: false,
        capture_regions: true,
        instance: Some(InstanceMetadata {
            pid: 42,
            nonce,
            protocol_version: 2,
        }),
    };
    app.receive(&IpcRequest::Status, Ok(IpcResponse::Status(status)))
}
#[test]
fn terminal_matrix() {
    let mut counts = [0; 3];
    let (_dir, _path, mut app) =
        fixture("brain='studio'\n[providers.studio]\nkind='ollama'\nmodel='测试値'\n");
    app.history = vec![history_record(uuid::Uuid::new_v4(), 12345)];
    for (style, count) in counts.iter_mut().enumerate() {
        app.display = Display {
            ascii: style == 2,
            no_color: style == 1,
            palette: Palette::Dark,
        };
        for locale in Locale::ALL {
            app.settings.locale = locale;
            let c = I18nCatalog::new(locale);
            let t = |k| {
                if style == 2 {
                    c.ascii_text(k)
                } else {
                    c.text(k)
                }
            };
            for (tab, body) in Tab::ALL.into_iter().zip([
                MsgKey::LiveStopped,
                MsgKey::ModelsRoles,
                MsgKey::ActivityVerified,
                MsgKey::TabSettings,
            ]) {
                app.tab = tab;
                for (w, h) in [(120, 32), (80, 24), (60, 24), (79, 24), (119, 24)] {
                    let text = draw(&app, w, h);
                    let mut lines = text.lines();
                    let header = lines.next().unwrap();
                    assert!(lines.next().unwrap().trim().is_empty());
                    let titles = if w < 80 {
                        [
                            MsgKey::TabLiveCompact,
                            MsgKey::TabModelsCompact,
                            MsgKey::TabActivityCompact,
                            MsgKey::TabSystemCompact,
                        ]
                    } else {
                        [
                            MsgKey::TabLive,
                            MsgKey::TabModels,
                            MsgKey::TabActivity,
                            MsgKey::TabSystem,
                        ]
                    };
                    for (i, title) in titles.into_iter().enumerate() {
                        let item = format!("{} {}", i + 1, t(title));
                        assert!(header.contains(&item), "{text}");
                        if i == tab as usize {
                            assert!(header.contains(&format!("[{item}]")), "{text}")
                        }
                    }
                    assert!(text.contains(t(body)), "{text}");
                    assert!(!lines.next_back().unwrap().trim().is_empty());
                    if !matches!(w, 79 | 119) {
                        *count += 1
                    }
                }
            }
        }
    }
    assert_eq!(counts, [72; 3]);
}
#[test]
fn wizard_non_destructive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let store = EnvFileStore::new(dir.path().join("env"));
    assert!(detect_config(&path).unwrap().is_none());
    let mut wizard = Wizard::new(dir.path());
    assert_eq!(wizard.handle(Char('h')), WizardAction::SelfCheck);
    wizard.handle(Enter);
    wizard.handle(End);
    assert_eq!(wizard.handle(Enter), WizardAction::Continue);
    assert_eq!(wizard.step, Step::Mode);
    wizard.handle(Esc);
    assert_eq!(wizard.step, Step::Model);
    wizard.handle(Esc);
    assert_eq!(wizard.step, Step::Language);
    wizard.handle(Enter);
    wizard.handle(End);
    wizard.handle(Enter);
    fs::write(&path, "[invalid").unwrap();
    assert_eq!(
        detect_config(&path).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(wizard.save(&path, &store).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "[invalid");
    assert!(!store.path.exists());
}
#[test]
fn wizard_presets_and_custom_round_trip_without_secrets() {
    for preset in [
        Preset::SglangOmni,
        Preset::Ollama,
        Preset::DashScope(QwenRegion::Beijing),
        Preset::DashScope(QwenRegion::Singapore),
        Preset::DeepSeek,
        Preset::OpenAI,
        Preset::Anthropic,
        Preset::Gemini,
        Preset::GeminiHttp,
        Preset::Custom,
        Preset::Acp("codex-acp".into()),
        Preset::Skip,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let env = EnvFileStore::new(dir.path().join("env"));
        let mut w = Wizard::new(dir.path());
        assert_eq!(w.locale, Locale::detect_system());
        w.locale = Locale::En;
        w.presets = vec![preset.clone()];
        w.handle(Enter);
        w.handle(Enter);
        let secret = "test-private-value";
        if w.step == Step::Model {
            if preset == Preset::Custom {
                w.handle(Enter);
            }
            for k in [Home, Down, Down] {
                w.handle(k);
            }
            if preset == Preset::Custom {
                w.handle(Enter);
                for _ in 0..50 {
                    w.handle(Backspace);
                }
                for c in "http://localhost:1234/v1".chars() {
                    w.handle(Char(c));
                }
                w.handle(Enter);
            }
            w.handle(Down);
            w.handle(Enter);
            for _ in 0..70 {
                w.handle(Backspace);
            }
            for c in "Model42".chars() {
                w.handle(Char(c));
            }
            w.handle(Enter);
            if preset == Preset::DashScope(QwenRegion::Singapore) {
                for k in [End, Up, Up, Enter, Char('w'), Char('s'), Char('1'), Enter] {
                    w.handle(k);
                }
            }
            if !matches!(preset, Preset::Ollama | Preset::SglangOmni | Preset::Custom) {
                w.handle(End);
                w.handle(Up);
                w.handle(Enter);
                for c in secret.chars() {
                    w.handle(Char(c));
                }
                let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
                term.draw(|f| w.render(f, "")).unwrap();
                assert!(screen(&term).contains("****") || screen(&term).contains("••••"));
                assert!(!screen(&term).contains(secret));
                w.handle(Enter);
            }
            w.handle(End);
            w.handle(Enter);
        }
        assert_eq!(w.step, Step::Mode, "{preset:?} {:?}", w.notice);
        assert_eq!(w.mode, ExecutionMode::Standard);
        w.handle(Char('c'));
        w.handle(Char('c'));
        assert_eq!(w.handle(Enter), WizardAction::Save);
        let cfg = w.save(&path, &env).unwrap();
        assert_eq!(cfg, AppConfig::from_file(&path).unwrap());
        assert!(cfg.ui.onboarding_completed);
        assert_eq!(cfg.control.pacing, ActionPacing::Calm);
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains(secret) && !raw.contains("qwen3:8b") && !raw.contains("gpt-4o-mini"));
        match preset {
            Preset::Skip => assert!(cfg.providers.is_empty()),
            Preset::Acp(_) => assert!(cfg.uplinks["codex-acp"].enabled),
            _ => {
                let p = &cfg.providers[cfg.routing.brain.provider()];
                assert_eq!(p.model.as_deref(), Some("Model42"));
                if let Preset::DashScope(r) = preset {
                    assert_eq!(p.region, Some(r));
                    assert_eq!(cfg.routing.speech.provider(), "passthrough");
                    assert_eq!(
                        p.workspace_id.as_deref(),
                        (r == QwenRegion::Singapore).then_some("ws1")
                    );
                }
                if preset == Preset::Custom {
                    assert_eq!(p.endpoint.as_deref(), Some("http://localhost:1234/v1"))
                }
                if preset == Preset::Anthropic {
                    assert_eq!(p.kind, "anthropic");
                    assert!(env.lookup("ANTHROPIC_API_KEY").unwrap().is_some())
                }
            }
        }
    }
}
#[test]
fn add_edit_delete_every_protocol() {
    for (i, kind) in PROVIDER_KINDS
        .into_iter()
        .chain(["openai-realtime"])
        .enumerate()
    {
        let (_root, path, mut a) = fixture("");
        keys(&mut a, &[Char('2'), Enter]);
        for _ in 0..i {
            a.handle(Down);
        }
        keys(&mut a, &[Enter, Down, Down, Enter]);
        erase(&mut a);
        let ws = matches!(
            kind,
            "gemini-live" | "qwen-omni-realtime" | "vla-msgpack" | "openai-realtime"
        );
        let endpoint = if ws {
            "ws://localhost:1234/api"
        } else {
            "http://localhost:1234/v1"
        };
        type_text(&mut a, endpoint);
        keys(&mut a, &[Enter, Down, Enter]);
        erase(&mut a);
        type_text(&mut a, "model-1");
        keys(&mut a, &[Enter, End, Enter]);
        assert_eq!(
            a.notice,
            Some(MsgKey::TuiSaved),
            "{kind}\n{}",
            draw(&a, 60, 24)
        );
        let cfg = AppConfig::from_file(&path).unwrap();
        let p = &cfg.providers[kind];
        assert_eq!(p.endpoint.as_deref(), Some(endpoint));
        assert_eq!(p.model.as_deref(), Some("model-1"));
        if kind == "sglang-omni" {
            assert_eq!(p.thinking, Some(false))
        }
        if kind == "systemone" {
            assert_eq!(p.protocol.as_deref(), Some("systemone"))
        }
        keys(&mut a, &[Esc, Char('e'), Enter]);
        erase(&mut a);
        type_text(&mut a, "studio");
        keys(&mut a, &[Enter, End, Enter]);
        assert!(
            AppConfig::from_file(&path)
                .unwrap()
                .providers
                .contains_key("studio")
        );
        keys(&mut a, &[Char('d'), Enter]);
        assert!(
            AppConfig::from_file(&path)
                .unwrap()
                .providers
                .contains_key("studio")
        );
        keys(&mut a, &[Char('d'), Down, Enter]);
        assert!(AppConfig::from_file(&path).unwrap().providers.is_empty());
        assert!(fs::read_to_string(path).unwrap().contains("# keep this"));
    }
}
#[test]
fn role_overrides_survive_rename_and_block_referenced_delete() {
    let (_root, path, mut a) = fixture("[providers.studio]\nkind='sglang-omni'\nmodel='a'\n");
    a.handle(Char('2'));
    for (i, role) in ["brain", "decide", "motor", "verify", "speech"]
        .iter()
        .enumerate()
    {
        keys(&mut a, &[Home, Char('b')]);
        for _ in 0..i {
            a.handle(Down);
        }
        keys(&mut a, &[Enter, End, Enter, Enter]);
        type_text(&mut a, role);
        keys(&mut a, &[Enter, Enter]);
        assert_eq!(
            a.notice,
            Some(MsgKey::TuiSaved),
            "{role}\n{}",
            draw(&a, 80, 24)
        );
        assert_eq!(
            a.handle(Char('t')),
            Action::Probe {
                name: "studio".into(),
                role: Some(role.to_string())
            }
        );
    }
    keys(
        &mut a,
        &[Home, Char('e'), Enter, Char('2'), Enter, End, Enter],
    );
    let cfg = AppConfig::from_file(&path).unwrap();
    for (role, route) in cfg.routing.iter() {
        assert_eq!(
            route,
            &RoleRoute::WithModel {
                provider: "studio2".into(),
                model: role.into()
            }
        )
    }
    keys(&mut a, &[Char('d'), Down, Enter, Home, Enter, Enter]);
    let cfg = AppConfig::from_file(path).unwrap();
    assert!(cfg.providers.contains_key("studio2"));
    assert_eq!(cfg.routing.brain.provider(), "disabled")
}
#[test]
fn credentials_never_leave_the_private_store() {
    let (root, path, mut a) =
        fixture("[providers.studio]\nkind='openai-compat'\nendpoint='http://localhost:30000/v1'\n");
    keys(&mut a, &[Char('2')]);
    let store = EnvFileStore::new(root.path().join("env"));
    for secret in ["secret-one", "secret-two"] {
        keys(&mut a, &[Char('k'), Enter]);
        type_text(&mut a, secret);
        let text = draw(&a, 60, 24);
        assert!(!text.contains(secret));
        a.handle(Enter);
        assert_eq!(a.notice, Some(MsgKey::TuiSaved));
        let p = AppConfig::from_file(&path).unwrap().providers["studio"].clone();
        let reference = p.credential_name.unwrap();
        assert_ne!(reference, "OPENAI_API_KEY");
        assert_eq!(store.lookup(&reference).unwrap().unwrap().expose(), secret);
        assert!(!fs::read_to_string(&path).unwrap().contains(secret));
        assert!(!path.parent().unwrap().join("env").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                store.path.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    keys(&mut a, &[Char('k'), Down, Enter, Down, Enter]);
    assert_eq!(a.notice, Some(MsgKey::ModelsKeyRemoved));
    assert!(!fs::read_to_string(store.path).unwrap().contains("secret-"));
}
#[test]
fn status_refresh_keeps_the_draft_and_rebases_after_restart() {
    let (_root, path, mut a) = fixture("[providers.local1]\nkind='ollama'\nmodel='abc'\n");
    assert_eq!(a.connection, Connection::Stopped);
    assert_eq!(a.handle(Char('s')), Action::StartDaemon);
    assert_eq!(a.handle(Char('s')), Action::None);
    let nonce = uuid::Uuid::new_v4();
    connected(&mut a, nonce, 8, Locale::En);
    keys(&mut a, &[Char('2'), Char('e'), Down, Down, Down, Enter]);
    erase(&mut a);
    a.paste("invalid\ninput");
    a.paste("台e\u{301}");
    keys(&mut a, &[Backspace, Char('q'), Char('2')]);
    connected(&mut a, nonce, 10, Locale::Ja);
    connected(&mut a, nonce, 9, Locale::Es);
    assert_eq!(a.settings.locale, Locale::Ja);
    for w in [60, 120, 79, 119, 80, 60] {
        assert!(draw(&a, w, 24).contains("台q2_"))
    }
    connected(&mut a, uuid::Uuid::new_v4(), 1, Locale::Ko);
    assert_eq!(a.settings.locale, Locale::Ko);
    keys(&mut a, &[Enter, End, Enter]);
    assert_eq!(a.notice, Some(MsgKey::ModelsNextStart));
    assert_eq!(
        AppConfig::from_file(&path).unwrap().providers["local1"]
            .model
            .as_deref(),
        Some("台q2")
    );
    for kind in [
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::TimedOut,
        io::ErrorKind::WouldBlock,
    ] {
        a.receive(&IpcRequest::Status, Err(kind.into()));
        a.handle(Char('1'));
        assert_eq!(a.handle(Char('s')), Action::None);
        assert_eq!(a.handle(Char('r')), Action::Request(IpcRequest::Status));
    }
}
#[tokio::test]
async fn controls_and_replay() {
    let mut a = Console::default();
    connected(&mut a, uuid::Uuid::new_v4(), 2, Locale::En);
    assert_eq!(a.handle(Char('p')), Action::Request(IpcRequest::Pause));
    assert_eq!(a.handle(Char('x')), Action::Request(IpcRequest::Stop));
    keys(&mut a, &[Char('4'), Char('l'), Down]);
    assert!(
        matches!(a.handle(Enter),Action::Request(IpcRequest::UpdateSettings(p)) if p.locale==Some(Locale::ZhCn)&&p.mode.is_none())
    );
    assert_eq!(
        a.handle(Char('x')),
        Action::Request(IpcRequest::ResetSession)
    );
    assert!(matches!(
        a.handle(Char('g')),
        Action::Request(IpcRequest::MemoryRead { .. })
    ));
    keys(&mut a, &[Char('+'), Char('q'), Char('4')]);
    assert!(
        matches!(a.handle(Enter),Action::Request(IpcRequest::MemoryAppend{entry,..}) if entry=="q4")
    );
    keys(&mut a, &[Esc, Esc, Char('3')]);
    let id = uuid::Uuid::new_v4();
    a.history = vec![history_record(id, 123), history_record(id, 99)];
    keys(&mut a, &[End, Enter]);
    assert!(draw(&a, 60, 24).contains("00:00:00.099"));
    let Action::Request(req) = a.handle(Char('r')) else {
        panic!()
    };
    assert_eq!(
        req,
        IpcRequest::ReplayHistory {
            session_id: id,
            timestamp_ms: Some(99)
        }
    );
    assert_ne!(a.notice, Some(MsgKey::ReplayHint));
    for state in [SessionState::Listening, SessionState::Paused] {
        a.status.as_mut().unwrap().session.state = state;
        assert_eq!(a.handle(Char('r')), Action::Request(req.clone()));
    }
    a.status.as_mut().unwrap().permission_pending = true;
    assert_eq!(a.handle(Char('r')), Action::None);
    assert_eq!(a.notice, Some(MsgKey::PanelReplayBusy));
    a.status.as_mut().unwrap().permission_pending = false;
    a.send(&Accepted, req).await.unwrap();
    assert_eq!(a.notice, Some(MsgKey::ReplayHint));
    keys(
        &mut a,
        &[Esc, Esc, KeyCode::Tab, KeyCode::Tab, KeyCode::BackTab],
    );
    assert_eq!(a.tab, Tab::System)
}
#[test]
fn cost_never_masks_unknown() {
    let mut app = Console::default();
    keys(&mut app, &[Char('3'), Char('u')]);
    assert!(draw(&app, 60, 24).contains("No token usage"));
    app.usage = UsageSummary {
        records: 1,
        has_unknown_pricing: true,
        ..Default::default()
    };
    assert!(draw(&app, 60, 24).contains("Unknown"));
    app.usage.known_micro_usd = 1_123_400;
    assert_eq!(cost(&app.usage), "1.1234 USD plus unknown");
    assert_eq!(cost(&UsageSummary::default()), "0 USD");
}
#[test]
fn wizard_title_fits_60x24_across_all_locales() {
    for locale in Locale::ALL {
        for ascii in [false, true] {
            let c = I18nCatalog::new(locale);
            let title = if ascii {
                c.ascii_text(MsgKey::SetupTitle)
            } else {
                c.text(MsgKey::SetupTitle)
            };
            for step in [Step::Language, Step::Model, Step::Mode] {
                let mut w = Wizard::default();
                w.step = step;
                w.locale = locale;
                w.display.ascii = ascii;
                let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
                term.draw(|f| w.render(f, "")).unwrap();
                assert!(
                    screen(&term).contains(title),
                    "{locale:?} {step:?} truncated title"
                );
                if ascii {
                    assert!(screen(&term).is_ascii())
                }
            }
        }
    }
}

#[test]
fn new_provider_form_requires_explicit_model_for_generic_protocols() {
    for kind in [
        "openai-compat",
        "openai-responses",
        "anthropic",
        "gemini-http",
        "ollama",
        "openai-transcribe",
        "openai-decisions",
    ] {
        let i = PROVIDER_KINDS.iter().position(|k| *k == kind).unwrap();
        let (_root, _path, mut a) = fixture("");
        keys(&mut a, &[Char('2'), Enter]);
        for _ in 0..i {
            a.handle(Down);
        }
        keys(&mut a, &[Enter, End, Enter]);
        assert_eq!(a.notice, Some(MsgKey::ModelsRequired), "{kind}");
    }
}

#[test]
fn shared_provider_details_show_override_without_fabricating_default_model() {
    let (_root, _path, mut a) = fixture(
        r#"
brain = { provider = "shared", model = "role-brain-model" }
verify = { provider = "shared", model = "role-verify-model" }
[providers.shared]
kind = "deepseek-chat"
endpoint = "https://api.deepseek.com"
api_key_env = "DEEPSEEK_API_KEY"
"#,
    );
    a.handle(Char('2'));
    let rendered = draw(&a, 100, 28);
    let model_row = rendered
        .lines()
        .find(|line| line.contains("Model ID"))
        .unwrap_or_else(|| panic!("missing Model ID row:\n{rendered}"));
    assert!(model_row.contains("Model override"), "{model_row}");
    assert!(!model_row.contains("deepseek-chat"), "{model_row}");
    assert!(!model_row.contains("gpt-4o-mini"), "{model_row}");
}
