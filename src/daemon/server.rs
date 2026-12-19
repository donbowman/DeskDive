use super::*;
use crate::{
    config::{
        AppConfig, MemoryProfileId, MemoryStore, UplinkKind, default_config_dir,
        persist::save_runtime_settings_patch,
    },
    control::{
        CommandOrigin, ControlError, ControlHandle, DesktopClaim, ExecutionMode,
        SessionResetOutcome, SessionResetReason, SessionState,
    },
    desktop::DesktopBackend,
    host::{Host, HostError, LocalHost},
    models::{BrainPlan, Catalog, RoutePlan},
    overlay::{
        HudOptions, Overlay,
        companion::SkinCatalog,
        panel::{PanelAction, QuickPanel},
    },
    telemetry::JsonlLedger,
};
use futures::StreamExt;
use std::{collections::BTreeMap, io, path::PathBuf, sync::Arc};
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod jobs;
use jobs::Job;

#[derive(Clone)]
pub struct DaemonServer(Arc<Resident>);

struct Resident {
    host: LocalHost,
    root: PathBuf,
    active_route: Option<String>,
    overlay: Arc<dyn Overlay>,
    ledger: Arc<JsonlLedger>,
    config: PathBuf,
    profile: MemoryProfileId,
    settings: watch::Sender<RuntimeSettings>,
    updates: Mutex<Option<DesktopClaim>>,
    cancel: CancellationToken,
    instance: InstanceMetadata,
    routes: BTreeMap<String, (UplinkKind, Arc<dyn UplinkAdaptor>)>,
    job: Mutex<Option<Job>>,
    desktop: Option<Arc<dyn DesktopBackend>>,
    tray: Arc<dyn crate::tray::TrayHost>,
}

struct GrantGuard {
    id: crate::control::GrantId,
    control: ControlHandle,
}

impl Drop for GrantGuard {
    fn drop(&mut self) {
        self.control.try_release_grant(self.id);
    }
}

impl From<HostError> for Failure {
    fn from(error: HostError) -> Self {
        match error {
            HostError::Control(e) => e.into(),
            HostError::Busy(owner) => Self::Busy(owner),
            HostError::Blocked(_) => Self::Invalid("blocked"),
            HostError::Invalid(_) => Self::Invalid("invalid_request"),
            _ => Self::Invalid("control_unavailable"),
        }
    }
}

type Response = Result<IpcResponse, Failure>;
#[derive(Debug)]
enum Failure {
    Busy(GrantOwner),
    Invalid(&'static str),
}
impl From<ControlError> for Failure {
    fn from(error: ControlError) -> Self {
        match error {
            ControlError::Busy(owner) => Self::Busy(owner),
            ControlError::Blocked(_) => Self::Invalid("blocked"),
            ControlError::InvalidRequest(_) | ControlError::InvalidRoi { .. } => {
                Self::Invalid("invalid_request")
            }
            _ => Self::Invalid("control_unavailable"),
        }
    }
}
impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Self::Invalid(match e.kind() {
            io::ErrorKind::NotFound => "not_found",
            io::ErrorKind::AlreadyExists => "revision_conflict",
            io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => "invalid_data",
            _ => "io_error",
        })
    }
}
impl From<Failure> for IpcResponse {
    fn from(error: Failure) -> Self {
        match error {
            Failure::Busy(owner) => Self::Busy { owner },
            Failure::Invalid(code) => Self::Error {
                code: code.into(),
                message: code.replace('_', " "),
            },
        }
    }
}

impl DaemonServer {
    /// Supply the absolute path of DeskDive's settings file, never a workspace path.
    pub fn new(
        control: ControlHandle,
        overlay: Arc<dyn Overlay>,
        config: impl Into<PathBuf>,
        app: &AppConfig,
        ledger: JsonlLedger,
    ) -> io::Result<Self> {
        Self::new_with_options(
            control,
            overlay,
            config,
            app,
            Arc::new(ledger),
            None,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_options(
        control: ControlHandle,
        overlay: Arc<dyn Overlay>,
        config: impl Into<PathBuf>,
        app: &AppConfig,
        ledger: Arc<JsonlLedger>,
        hud_override: Option<&HudOptions>,
        tray: Option<Arc<dyn crate::tray::TrayHost>>,
        claim: Option<DesktopClaim>,
        desktop: Option<Arc<dyn DesktopBackend>>,
    ) -> io::Result<Self> {
        let config = config.into();
        if !config.is_absolute() || config.file_name().is_none() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        app.validate().map_err(|_| io::ErrorKind::InvalidData)?;
        let root = default_config_dir().ok_or(io::ErrorKind::NotFound)?;
        let active_route = match RoutePlan::resolve(app, &Catalog::builtin())
            .map_err(io::Error::other)?
            .brain
        {
            BrainPlan::Disabled => None,
            BrainPlan::Remote(route) => Some(match route.model {
                Some(model) => format!("{}/{model}", route.provider_name),
                None => route.provider_name,
            }),
        };
        let mut routes = BTreeMap::new();
        for (name, cfg) in &app.uplinks {
            if cfg.enabled {
                routes.insert(name.clone(), (cfg.kind, uplink::from_config(cfg)?));
            }
        }
        let default_locale = app
            .ui
            .locale
            .as_deref()
            .and_then(crate::i18n::Locale::from_tag)
            .unwrap_or_else(crate::i18n::Locale::detect_system);
        let initial = RuntimeSettings {
            mode: app.control.execution_mode,
            pacing: app.control.pacing,
            motion_trail: app.ui.motion_trail,
            skin: hud_override.map_or_else(|| app.ui.skin.clone(), |h| h.skin.clone()),
            locale: hud_override.map_or(default_locale, |h| h.locale),
            hud_anchor: hud_override.map_or(app.ui.hud_anchor, |h| h.anchor),
            hud_style: hud_override.map_or(app.ui.hud_style, |h| h.style),
            ..Default::default()
        };
        Ok(Self(Arc::new(Resident {
            host: LocalHost::new(control).with_monitor(app.control.monitor_id.clone()),
            root,
            active_route,
            overlay,
            config,
            ledger,
            profile: app.memory.profile.clone(),
            settings: watch::channel(initial).0,
            updates: Mutex::new(claim),
            cancel: CancellationToken::new(),
            instance: InstanceMetadata {
                pid: std::process::id(),
                nonce: Uuid::new_v4(),
                protocol_version: crate::host::IPC_PROTOCOL_VERSION,
            },
            routes,
            job: Mutex::new(None),
            desktop,
            tray: tray.unwrap_or_else(|| Arc::new(crate::tray::NoopTrayHost)),
        })))
    }
    pub fn instance(&self) -> &InstanceMetadata {
        &self.0.instance
    }
    pub fn cancellation_token(&self) -> CancellationToken {
        self.0.cancel.clone()
    }
    pub fn settings(&self) -> watch::Receiver<RuntimeSettings> {
        self.0.settings.subscribe()
    }
    pub fn host(&self) -> &LocalHost {
        &self.0.host
    }
    pub fn control(&self) -> &ControlHandle {
        self.0.host.control()
    }

    async fn acquire_grant(&self, owner: GrantOwner) -> Result<GrantGuard, Failure> {
        match self.control().acquire_grant(owner, None).await? {
            Ok(lease) => Ok(GrantGuard {
                id: lease.id,
                control: self.control().clone(),
            }),
            Err(holder) => Err(Failure::Busy(holder)),
        }
    }

    pub fn run_background(&self) -> tokio::task::JoinHandle<()> {
        let server = self.clone();
        let mut actions =
            futures::stream::select(self.0.overlay.panel_actions(), self.0.tray.actions());
        let mut tray_avail = self.0.tray.availability();
        let mut watch_tray = true;
        let mut events = self.0.overlay.events();
        tokio::spawn(async move {
            let Ok(mut changes) = server.control().events().await else {
                server.0.cancel.cancel();
                return;
            };
            server
                .0
                .overlay
                .set_tray_availability(*tray_avail.borrow_and_update());
            server.refresh_panel().await;
            loop {
                tokio::select! {
                    biased;
                    _ = server.0.cancel.cancelled() => {
                        if let Err(e) = server.stop().await { tracing::error!(?e, "Host shutdown failed"); }
                        break;
                    }
                    Some(action) = actions.next() => {
                        let urgent = matches!(action, PanelAction::Stop | PanelAction::Pause | PanelAction::Quit | PanelAction::TogglePanel);
                        let target = server.clone();
                        let dispatch = async move {
                            if let IpcResponse::Error {code, ..} = target.panel_action(action).await {
                                tracing::warn!(%code, "Panel action failed");
                            }
                        };
                        if urgent {
                            dispatch.await;
                        } else {
                            tokio::spawn(dispatch);
                        }
                    }
                    res = tray_avail.changed(), if watch_tray => match res {
                        Ok(()) => {
                            server
                                .0
                                .overlay
                                .set_tray_availability(*tray_avail.borrow_and_update());
                        }
                        Err(_) => watch_tray = false,
                    },
                    Some(Ok(event)) = events.next() => server.permission_event(event).await,
                    change = changes.recv() => match change {
                        Ok(crate::control::SessionEvent::State(state)) => {
                            if matches!(state, SessionState::Paused | SessionState::Terminated)
                                && let Err(e) = server.cancel_active(None).await {
                                tracing::error!(?e, "Failed to cancel active uplink");
                            }
                            server.refresh_panel().await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => server.0.cancel.cancel(),
                        _ => {}
                    }
                }
            }
        })
    }

    async fn status(&self) -> Result<DaemonStatus, Failure> {
        // A job releases its grant before unlocking the job slot.
        let job = self.0.job.lock().await;
        let session = self.0.host.status().await?;
        let grant_owner = session.grant_owner;
        Ok(DaemonStatus {
            session,
            grant_owner,
            settings: self.0.settings.borrow().clone(),
            active_route: self.0.active_route.clone(),
            active_jobs: usize::from(job.is_some()),
            permission_pending: job.as_ref().is_some_and(|j| j.pending.is_some()),
            capture_regions: true,
            instance: Some(self.instance().clone()),
        })
    }
    async fn refresh_panel(&self) {
        if let Ok(s) = self.status().await {
            let ledger = self.0.ledger.clone();
            let root = self.0.root.clone();
            let (last_trace, available_skins) = tokio::task::spawn_blocking(move || {
                let last = ledger.latest_spatial_trace(7).unwrap_or_else(|e| {
                    tracing::warn!(%e, "Cannot read replay history");
                    None
                });
                let skins = SkinCatalog::new(&root)
                    .and_then(|cat| cat.list_skins())
                    .unwrap_or_else(|e| {
                        tracing::warn!(%e, "Cannot list skins");
                        Vec::new()
                    });
                (last, skins)
            })
            .await
            .unwrap_or_else(|e| {
                tracing::error!(%e, "Panel refresh aborted");
                Default::default()
            });
            let panel = QuickPanel {
                active_route: s.active_route,
                active_jobs: s.active_jobs,
                permission_pending: s.permission_pending,
                session_state: Some(s.session.state),
                available_skins,
                last_trace,
                settings: s.settings,
            };
            if let Err(e) = self.0.tray.update(panel.clone()) {
                tracing::warn!(%e, "Tray update failed");
            }
            self.0.overlay.set_quick_panel(panel);
        }
    }

    async fn stop(&self) -> Result<(), Failure> {
        let stopped = self.control().stop().await;
        self.cancel_active(None).await?;
        self.0.overlay.cancel_visual_replay();
        stopped.map_err(Into::into)
    }

    /// Origin is chosen by an in-process caller. Wire prompts are always CLI.
    pub async fn prompt(&self, owner: GrantOwner, text: String) -> IpcResponse {
        self.run_prompt(owner, text)
            .await
            .unwrap_or_else(Into::into)
    }
    async fn run_prompt(&self, owner: GrantOwner, text: String) -> Response {
        let origin = match owner {
            GrantOwner::Cli => CommandOrigin::Cli,
            GrantOwner::Tui => CommandOrigin::Tui,
            GrantOwner::Voice if self.0.settings.borrow().muted => {
                return Err(Failure::Invalid("muted"));
            }
            GrantOwner::Voice => CommandOrigin::CommittedSpeech,
            _ => return Err(Failure::Invalid("invalid_origin")),
        };
        if text.trim().is_empty() {
            return Err(Failure::Invalid("empty_prompt"));
        }
        let grant = self.acquire_grant(owner).await?;
        let control = self.control().clone();
        match control.status().await?.state {
            SessionState::Paused | SessionState::Terminated => {
                return Err(Failure::Invalid("blocked"));
            }
            SessionState::Running | SessionState::Reviewing | SessionState::Editing => {
                return Err(Failure::Invalid("session_busy"));
            }
            _ => {}
        }
        // Disconnecting a client must not release ownership of an executing turn.
        let outcome = tokio::spawn(async move {
            let _grant = grant;
            control.command_with_origin(origin, text).await
        })
        .await
        .map_err(|_| Failure::Invalid("command_aborted"))??;
        self.0.overlay.set_companion_outcome(outcome);
        Ok(IpcResponse::CommandOutcome(outcome))
    }

    pub async fn request(&self, request: IpcRequest) -> IpcResponse {
        self.dispatch(request).await.unwrap_or_else(Into::into)
    }
    async fn dispatch(&self, request: IpcRequest) -> Response {
        use IpcRequest::*;
        let control = self.control();
        match request {
            Status => return Ok(IpcResponse::Status(self.status().await?)),
            Prompt { text } => return self.run_prompt(GrantOwner::Cli, text).await,
            Observe(ref capture)
            | ObserveRoi {
                request: ref capture,
                ..
            } => {
                let roi = match request {
                    ObserveRoi { roi, .. } => Some(roi),
                    _ => None,
                };
                let obs = self.0.host.observe(capture.clone(), roi).await?;
                return Ok(IpcResponse::Observation {
                    observation_id: obs.observation_id,
                    bounds: obs.bounds,
                    image: obs.image,
                    monitors: obs.monitors,
                    active_window: obs.active_window,
                    pointer: obs.pointer,
                });
            }
            Submit {
                envelope,
                update,
                owner,
            } => {
                let outcome = self.0.host.submit(owner, envelope, update).await?;
                return Ok(IpcResponse::Submitted(outcome));
            }
            Pause => {
                control.pause().await?;
                self.cancel_active(None).await?;
            }
            Resume => control.resume().await?,
            Stop => self.stop().await?,
            Shutdown => return Ok(IpcResponse::Accepted),
            ResetSession => {
                let job = self.0.job.lock().await;
                if job.as_ref().is_some_and(|j| j.pending.is_some()) {
                    return Ok(IpcResponse::Reset(
                        SessionResetOutcome::AgentPermissionActive,
                    ));
                }
                let outcome = control
                    .reset_session(SessionResetReason::UserRequested)
                    .await?;
                let active = job.as_ref().map(|j| j.id);
                drop(job);
                if matches!(outcome, SessionResetOutcome::Reset { .. })
                    && let Some(id) = active
                {
                    self.cancel_active(Some(id)).await?;
                }
                self.refresh_panel().await;
                return Ok(IpcResponse::Reset(outcome));
            }
            UpdateSettings(patch) => return self.update_settings(patch, false, false).await,
            ReplayHistory {
                session_id,
                timestamp_ms,
            } => {
                let ledger = self.0.ledger.clone();
                let steps = tokio::task::spawn_blocking(move || {
                    ledger.find_history_steps_at(session_id, timestamp_ms)
                })
                .await
                .map_err(|_| Failure::Invalid("history_unavailable"))??
                .ok_or(Failure::Invalid("history_not_found"))?;
                if !matches!(
                    control.status().await?.state,
                    SessionState::Ready | SessionState::Listening | SessionState::Paused
                ) {
                    return Err(Failure::Invalid("session_busy"));
                }
                self.0
                    .overlay
                    .start_visual_replay(steps)
                    .await
                    .map_err(|_| Failure::Invalid("replay_unavailable"))?;
            }
            MemoryRead { .. } | MemoryAppend { .. } | MemoryForget { .. } | MemoryReload => {
                return self.memory(request).await;
            }
            UplinkList => return Ok(IpcResponse::Uplinks(self.uplink_list().await)),
            UplinkPrompt { name, text } => return self.start_job(name, text).await,
            UplinkCancel { job_ref } => self.cancel_active(Some(job_ref)).await?,
        }
        self.refresh_panel().await;
        Ok(IpcResponse::Accepted)
    }

    async fn memory(&self, request: IpcRequest) -> Response {
        use IpcRequest::*;
        let profile = match &request {
            MemoryRead { profile }
            | MemoryAppend { profile, .. }
            | MemoryForget { profile, .. } => profile.as_ref(),
            _ => None,
        }
        .unwrap_or(&self.0.profile);
        let store = MemoryStore::new(&self.0.root, profile)?;
        let reload = !matches!(request, MemoryRead { .. });
        let explicit_reload = matches!(request, MemoryReload);
        let snapshot = tokio::task::spawn_blocking(move || match request {
            MemoryAppend { entry, .. } => store.append(&entry),
            MemoryForget {
                revision, index, ..
            } => store.forget(revision, index),
            MemoryRead { .. } | MemoryReload => store.load(),
            _ => unreachable!(),
        })
        .await
        .map_err(|_| Failure::Invalid("memory_unavailable"))??;
        if reload && self.control().reload_memory().await.is_err() {
            return Err(Failure::Invalid(if explicit_reload {
                "memory_reload_failed"
            } else {
                "memory_saved_reload_failed"
            }));
        }
        Ok(IpcResponse::Memory {
            profile: snapshot.profile,
            revision: snapshot.revision,
            entries: snapshot.text.lines().map(String::from).collect(),
        })
    }
}

impl DaemonServer {
    pub async fn panel_action(&self, action: PanelAction) -> IpcResponse {
        use PanelAction::*;
        let mut patch = RuntimeSettingsPatch::default();
        match action {
            TogglePanel => {
                self.0.overlay.toggle_quick_panel();
                return IpcResponse::Accepted;
            }
            Pause => return self.request(IpcRequest::Pause).await,
            Resume => return self.request(IpcRequest::Resume).await,
            Stop => return self.request(IpcRequest::Stop).await,
            ResetSession => return self.request(IpcRequest::ResetSession).await,
            ReplayHistory {
                session_id,
                timestamp_ms,
            } => {
                return self
                    .request(IpcRequest::ReplayHistory {
                        session_id,
                        timestamp_ms: Some(timestamp_ms),
                    })
                    .await;
            }
            ShowAgentPermission => return self.show_permission().await.unwrap_or_else(Into::into),
            Quit => {
                self.0.cancel.cancel();
                return IpcResponse::Accepted;
            }
            OpenConsole => {
                let exe = std::env::current_exe().ok();
                let config_path = self.0.config.clone();
                let spawned = exe.is_some_and(|exe| spawn_console(&exe, &config_path));
                return if spawned {
                    IpcResponse::Accepted
                } else {
                    Failure::Invalid("console_unavailable").into()
                };
            }
            SetMode(v) => patch.mode = Some(v),
            SetPacing(v) => patch.pacing = Some(v),
            SelectSkin(v) => patch.skin = Some(v),
            SetLocale(v) => patch.locale = Some(v),
            SetHudStyle(v) => patch.hud_style = Some(v),
            SetHudAnchor(v) => patch.hud_anchor = Some(v),
            ToggleMute => {
                return self
                    .update_settings(patch, true, true)
                    .await
                    .unwrap_or_else(Into::into);
            }
        }
        self.update_settings(patch, true, false)
            .await
            .unwrap_or_else(Into::into)
    }

    async fn update_settings(
        &self,
        p: RuntimeSettingsPatch,
        local: bool,
        toggle: bool,
    ) -> Response {
        let mut claim = self.0.updates.lock().await;
        let old = self.0.settings.borrow().clone();
        let mut s = RuntimeSettings {
            revision: old.revision,
            mode: p.mode.unwrap_or(old.mode),
            pacing: p.pacing.unwrap_or(old.pacing),
            motion_trail: p.motion_trail.unwrap_or(old.motion_trail),
            skin: p.skin.unwrap_or_else(|| old.skin.clone()),
            locale: p.locale.unwrap_or(old.locale),
            hud_anchor: p.hud_anchor.unwrap_or(old.hud_anchor),
            hud_style: p.hud_style.unwrap_or(old.hud_style),
            muted: old.muted,
        };
        if !local && s.mode < old.mode {
            return Err(Failure::Invalid("local_mode_change_required"));
        }
        // Acquire before persisting or exposing a more permissive mode. A
        // failed settings write drops this provisional claim.
        let entering = if old.mode >= ExecutionMode::DryRun && s.mode < ExecutionMode::DryRun {
            Some(
                DesktopClaim::try_acquire(&self.0.root.join("run")).map_err(|e| match e {
                    crate::control::ClaimError::Busy(_) => Failure::Invalid("busy"),
                    crate::control::ClaimError::Io { source, .. } => source.into(),
                })?,
            )
        } else {
            None
        };
        let control = self.control();
        // A config writer may hold the file lock. Suspend incompatible work
        // before waiting on it, even if persistence ultimately fails.
        if s.mode.is_stricter_than(old.mode) {
            if matches!(
                control.status().await?.state,
                SessionState::Running | SessionState::Reviewing
            ) {
                control.pause().await?;
            }
            if matches!(s.mode, ExecutionMode::Guide | ExecutionMode::DryRun) {
                self.cancel_active(None).await?;
            }
        }
        s.muted = if toggle {
            !old.muted
        } else {
            p.muted.unwrap_or(old.muted)
        };
        if s == old {
            return Ok(IpcResponse::Settings(s));
        }
        let persisted_changed = s.mode != old.mode
            || s.pacing != old.pacing
            || s.motion_trail != old.motion_trail
            || s.skin != old.skin
            || s.locale != old.locale
            || s.hud_anchor != old.hud_anchor
            || s.hud_style != old.hud_style;
        if persisted_changed {
            let path = self.0.config.clone();
            let patch = RuntimeSettingsPatch {
                mode: (s.mode != old.mode).then_some(s.mode),
                pacing: (s.pacing != old.pacing).then_some(s.pacing),
                motion_trail: (s.motion_trail != old.motion_trail).then_some(s.motion_trail),
                skin: (s.skin != old.skin).then(|| s.skin.clone()),
                locale: (s.locale != old.locale).then_some(s.locale),
                hud_anchor: (s.hud_anchor != old.hud_anchor).then_some(s.hud_anchor),
                hud_style: (s.hud_style != old.hud_style).then_some(s.hud_style),
                muted: None,
            };
            tokio::task::spawn_blocking(move || save_runtime_settings_patch(&path, &patch))
                .await
                .map_err(|_| Failure::Invalid("settings_unavailable"))??;
        }
        if old.mode != s.mode {
            control.set_execution_mode(s.mode).await?;
            if s.mode >= ExecutionMode::DryRun || entering.is_some() {
                *claim = entering;
            }
        }
        if old.pacing != s.pacing {
            control.set_pacing(s.pacing).await?;
        }
        if old.motion_trail != s.motion_trail {
            control.set_motion_trail(s.motion_trail).await?;
        }
        if old.muted != s.muted {
            control.set_muted(s.muted).await?;
        }
        let overlay = &self.0.overlay;
        overlay.set_locale(s.locale);
        overlay.set_skin(s.skin.clone());
        overlay.set_hud_anchor(s.hud_anchor);
        overlay.set_hud_style(s.hud_style);
        s.revision += 1;
        self.0.settings.send_replace(s.clone());
        self.refresh_panel().await;
        Ok(IpcResponse::Settings(s))
    }
}

fn spawn_console(exe: &std::path::Path, config_path: &std::path::Path) -> bool {
    use std::process::{Command, Stdio};
    let mut ui_args: Vec<std::ffi::OsString> = Vec::new();
    if config_path.exists() {
        ui_args.push("--config".into());
        ui_args.push(config_path.as_os_str().to_os_string());
    }
    ui_args.push("ui".into());
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(exe)
            .args(&ui_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .args(["-a", "Terminal"])
            .arg(exe)
            .arg("--args")
            .args(&ui_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let launchers: &[(&str, &[&str])] = &[
            ("x-terminal-emulator", &["-e"]),
            ("kitty", &["-e"]),
            ("alacritty", &["-e"]),
            ("wezterm", &["start", "--"]),
            ("gnome-terminal", &["--"]),
            ("konsole", &["-e"]),
            ("xterm", &["-e"]),
        ];
        for (term, prefix) in launchers {
            if Command::new(term)
                .args(*prefix)
                .arg(exe)
                .args(&ui_args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .is_ok()
            {
                return true;
            }
        }
        false
    }
}
