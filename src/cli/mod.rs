//! Terminal command contracts. The current executable remains in `main.rs`.

use crate::{
    config::{AppConfig, HudAnchor, HudStyle, MemoryStore, SkinId},
    connect::{self, ConnectOutcome, HostKind},
    daemon::{DaemonIpc, IpcRequest, IpcResponse, JobRef},
    desktop::DesktopBackend,
    diagnostics::{self, HudSelfCheck},
    i18n::Locale,
    overlay::{self, Overlay, OverlayError},
    telemetry::{HistoryRecord, JsonlLedger, UsageSummary},
};
use clap::{Parser, Subcommand};
use serde::Serialize;
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};
fn parse_locale(s: &str) -> Result<Locale, &'static str> {
    Locale::from_tag(s).ok_or("unsupported locale")
}
fn parse_enum<T: serde::de::DeserializeOwned>(s: &str) -> Result<T, String> {
    serde_json::from_value(s.into()).map_err(|e| e.to_string())
}
macro_rules! examples {
    ($($command:literal),+ $(,)?) => {
        concat!("EXAMPLES", $("\n  deskdive ", $command,)+ "\n\nDocumentation  ", env!("CARGO_PKG_HOMEPAGE"))
    };
}

#[derive(Parser)]
#[command(name="deskdive", version, color=clap::ColorChoice::Never, about = "Control your desktop with text or voice.",
    after_help = examples!("doctor", "run --text-only", "mcp --print-config"))]
pub struct Cli {
    #[arg(long, global = true)]
    /// Emit one machine-readable JSON result.
    pub json: bool,
    #[arg(long,global=true,value_parser=parse_locale)]
    pub locale: Option<Locale>,
    #[arg(long,global=true,value_parser=parse_enum::<HudAnchor>)]
    pub hud_anchor: Option<HudAnchor>,
    #[arg(long,global=true,value_parser=parse_enum::<HudStyle>)]
    pub hud_style: Option<HudStyle>,
    #[arg(long, global = true)]
    pub skin: Option<SkinId>,
    /// Load model routes and profiles from a TOML file.
    #[arg(long, global = true, value_name = "TOML")]
    pub config: Option<PathBuf>,

    /// Distance in pixels from the top of the display to the HUD pill.
    /// Raise it on notched displays so the pill clears the camera housing
    /// (for example 72 on a 2x MacBook Pro). Clamped inside the display.
    #[arg(long, global = true, value_name = "PX", default_value_t = overlay::DEFAULT_TOP_OFFSET)]
    pub hud_top_offset: u32,

    /// Override automatic HUD scaling (0.5 to 3.0).
    #[arg(long, global = true, value_name = "FACTOR", value_parser = hud_scale)]
    pub hud_scale: Option<f32>,

    /// Directory where the model may save screenshots (default: XDG_DOWNLOAD_DIR).
    #[arg(long, global = true, value_name = "DIR")]
    pub screenshot_dir: Option<PathBuf>,

    /// Display server to use. Normally detected automatically.
    #[cfg(target_os = "linux")]
    #[arg(long, global = true, value_name = "wayland|x11")]
    pub session: Option<crate::session::Session>,

    /// Forget a display server choice saved at the prompt, then continue.
    #[cfg(target_os = "linux")]
    #[arg(long, global = true)]
    pub forget_session: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Inspect or explicitly migrate the settings file.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Manage named inference providers and role assignments.
    #[command(subcommand)]
    Provider(ProviderCommand),
    /// Manage the private credentials file.
    #[command(subcommand)]
    Credential(CredentialCommand),
    /// Open the terminal console.
    Ui,
    #[command(subcommand)]
    /// Manage the resident daemon.
    Daemon(DaemonCommand),
    /// Manage persistent profile memory.
    Memory {
        #[command(subcommand)]
        action: Option<MemoryCommand>,
    },
    #[command(subcommand)]
    /// Inspect or control the active session.
    Session(SessionCommand),
    /// List agents, submit prompts or cancel a job.
    Uplink {
        #[command(subcommand)]
        action: Option<UplinkCommand>,
    },
    /// Register DeskDive with a host.
    Connect {
        host: HostKind,
        #[arg(long)]
        host_config: Option<PathBuf>,
    },
    /// Remove the DeskDive registration.
    Disconnect {
        host: HostKind,
        #[arg(long)]
        host_config: Option<PathBuf>,
    },
    /// Summarize token usage and cost.
    Usage {
        #[arg(long, default_value_t = 1)]
        days: usize,
    },
    /// List recorded sessions.
    History {
        #[arg(long, default_value_t = 1)]
        days: usize,
    },
    /// Check capture, HUD and input monitoring locally.
    SelfCheck,
    /// Start an interactive session. Type quit or press Escape twice to stop.
    ///
    /// With no configuration file, voice uses Gemini Live when available.
    /// Typed sessions prefer DeepSeek. Set GEMINI_API_KEY or DEEPSEEK_API_KEY
    /// in your environment or ~/.config/deskdive/env. The selected model
    /// receives your commands and screen captures when a display is connected.
    #[command(after_help = examples!("run", "run --text-only --prompt \"Describe the active window.\""))]
    Run {
        /// Start with this command.
        #[arg(long, value_name = "TEXT")]
        prompt: Option<String>,
        /// Disable microphone input and audio playback.
        #[arg(long)]
        text_only: bool,
        /// Hide the HUD. With no display, only conversation is available.
        #[arg(long)]
        headless: bool,
    },
    /// Check the desktop, audio tools, local workers and model configuration.
    #[command(after_help = examples!("doctor --all-routes", "doctor --json | jq .", "doctor --config deskdive.example.toml"))]
    Doctor {
        /// Request an authenticated realtime handshake instead of the public probe.
        #[arg(long)]
        auth: bool,
        /// Check inactive providers, audio tools, and local GPU workers in addition to active routes.
        #[arg(long)]
        all_routes: bool,
    },
    /// Measure capture and selected models. Writes JSONL, JSON and CSV reports.
    #[command(after_help = examples!("bench --output runs/local", "bench --output runs/local --json | jq ."))]
    Bench {
        /// Directory for the benchmark reports.
        #[arg(long, value_name = "DIR")]
        output: PathBuf,
        /// Include OS-GUI-20. This moves the pointer and draws on the desktop.
        #[arg(long)]
        gui: bool,
    },
    /// Serve desktop tools over line-delimited JSON-RPC on standard I/O.
    #[command(after_help = examples!("mcp --print-config", "mcp --headless", "mcp --config deskdive.example.toml"))]
    Mcp {
        /// Print an OpenCode stdio server configuration and exit.
        #[arg(long)]
        print_config: bool,
        /// Hide the HUD while keeping desktop tools available on a connected display.
        #[arg(long)]
        headless: bool,
    },
    /// Register this executable's KDE desktop entry for KWin Wayland permissions.
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    #[command(after_help = examples!("register", "register --overwrite"))]
    Register {
        /// Update an existing deskdive.desktop entry instead of refusing.
        #[arg(long)]
        overwrite: bool,
    },
}

fn hud_scale(value: &str) -> Result<f32, &'static str> {
    value
        .parse::<f32>()
        .ok()
        .filter(|v| (0.5..=3.0).contains(v))
        .ok_or("expected a finite HUD scale from 0.5 to 3.0")
}

impl Cli {
    pub fn hud_options(&self, config: &AppConfig) -> overlay::HudOptions {
        let ui = &config.ui;
        overlay::HudOptions {
            top_offset: self.hud_top_offset,
            scale: self.hud_scale.or(ui.hud_scale),
            anchor: self.hud_anchor.unwrap_or(ui.hud_anchor),
            style: self.hud_style.unwrap_or(ui.hud_style),
            skin: self.skin.clone().unwrap_or_else(|| ui.skin.clone()),
            locale: self
                .locale
                .or_else(|| ui.locale.as_deref().and_then(Locale::from_tag))
                .unwrap_or_else(Locale::detect_system),
            monitor_id: config.control.monitor_id.clone(),
        }
    }
}
#[derive(Subcommand)]
pub enum ConfigCommand {
    Show,
    /// Preview the unified diff or apply it after saving a private backup.
    #[command(group(clap::ArgGroup::new("operation").required(true).args(["preview", "apply"])))]
    Migrate {
        #[arg(long)]
        preview: bool,
        #[arg(long)]
        apply: bool,
    },
}

#[derive(clap::Args)]
pub struct ProviderFields {
    #[arg(long)]
    kind: Option<String>,
    #[arg(long)]
    protocol: Option<String>,
    #[arg(long)]
    endpoint: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    api_key_env: Option<String>,
    #[arg(long)]
    credential_name: Option<String>,
    #[arg(long, action = clap::ArgAction::Set)]
    thinking: Option<bool>,
}

#[derive(Subcommand)]
pub enum ProviderCommand {
    List,
    Add {
        name: String,
        #[command(flatten)]
        fields: ProviderFields,
    },
    Edit {
        name: String,
        #[arg(long)]
        rename: Option<String>,
        #[command(flatten)]
        fields: ProviderFields,
    },
    Remove {
        name: String,
    },
    Route {
        #[arg(value_parser = ["speech", "brain", "decide", "motor", "verify"])]
        role: String,
        provider: String,
        #[arg(long)]
        model: Option<String>,
    },
    /// Check connectivity without sending credentials.
    Test {
        name: String,
        #[arg(long, value_parser = ["speech", "brain", "decide", "motor", "verify"])]
        role: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum CredentialCommand {
    List,
    /// Read a single secret from standard input, never from process arguments.
    Set {
        name: String,
        #[arg(long)]
        stdin: bool,
    },
    Remove {
        name: String,
    },
}

#[derive(Subcommand)]
pub enum DaemonCommand {
    Run,
    Start,
    Stop,
    Status,
    Logs,
}
#[derive(Subcommand, Default)]
pub enum MemoryCommand {
    #[default]
    List,
    Add {
        entry: String,
    },
    Forget {
        index: usize,
    },
    Edit {
        #[arg(long)]
        editor: Option<String>,
    },
    Reload,
}
#[derive(Subcommand)]
pub enum SessionCommand {
    Status,
    Reset,
    Pause,
    Resume,
    Stop,
}
#[derive(Subcommand, Default)]
pub enum UplinkCommand {
    #[default]
    List,
    Prompt {
        name: String,
        text: String,
    },
    Cancel {
        job_ref: uuid::Uuid,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum BareLaunchAction {
    Ui,
    Usage,
}
pub fn decide_bare_launch(stdin_tty: bool, stdout_tty: bool) -> BareLaunchAction {
    if stdin_tty && stdout_tty {
        BareLaunchAction::Ui
    } else {
        BareLaunchAction::Usage
    }
}
pub fn bare_command() -> Result<Command, ExitStatusCode> {
    use std::io::IsTerminal;
    match decide_bare_launch(io::stdin().is_terminal(), io::stdout().is_terminal()) {
        BareLaunchAction::Ui => Ok(Command::Ui),
        BareLaunchAction::Usage => {
            eprintln!("usage: deskdive <command> [options] (see --help)");
            Err(ExitStatusCode::Usage)
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ExitStatusCode {
    Ok = 0,
    Runtime = 1,
    Usage = 2,
    Config = 3,
    Unavailable = 4,
    Blocked = 5,
    SigInt = 130,
    SigTerm = 143,
}
impl From<ExitStatusCode> for std::process::ExitCode {
    fn from(code: ExitStatusCode) -> Self {
        Self::from(code as u8)
    }
}
impl ExitStatusCode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Runtime => "runtime",
            Self::Usage => "usage",
            Self::Config => "config",
            Self::Unavailable => "unavailable",
            Self::Blocked => "blocked",
            Self::SigInt => "interrupted",
            Self::SigTerm => "terminated",
        }
    }
}

pub fn machine_error(code: ExitStatusCode) -> String {
    format!("error: {}", code.name())
}
pub fn write_json(mut writer: impl Write, data: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut writer, data)?;
    writeln!(writer)
}
pub fn print_result(data: &impl Serialize, json: bool) -> io::Result<()> {
    let mut out = io::stdout().lock();
    if json {
        return write_json(out, data);
    }
    let value = serde_json::to_value(data)?;
    fn fields(out: &mut impl Write, v: &serde_json::Value) -> io::Result<()> {
        match v {
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    write!(out, "{k:<24} ")?;
                    fields(out, v)?;
                }
            }
            serde_json::Value::Array(rows) => {
                writeln!(out)?;
                for row in rows {
                    fields(out, row)?;
                }
            }
            serde_json::Value::String(s) => writeln!(out, "{}", s.replace(char::is_control, " "))?,
            _ => writeln!(out, "{v}")?,
        }
        Ok(())
    }
    fields(&mut out, &value)
}
pub fn report_error(code: ExitStatusCode) -> std::process::ExitCode {
    eprintln!("{}", machine_error(code));
    code.into()
}

pub async fn dispatch_session(
    ipc: &dyn DaemonIpc,
    action: SessionCommand,
) -> io::Result<IpcResponse> {
    ipc.request(match action {
        SessionCommand::Status => IpcRequest::Status,
        SessionCommand::Pause => IpcRequest::Pause,
        SessionCommand::Resume => IpcRequest::Resume,
        SessionCommand::Stop => IpcRequest::Stop,
        SessionCommand::Reset => IpcRequest::ResetSession,
    })
    .await
}
pub async fn dispatch_uplink(
    ipc: &dyn DaemonIpc,
    action: UplinkCommand,
) -> io::Result<IpcResponse> {
    ipc.request(match action {
        UplinkCommand::List => IpcRequest::UplinkList,
        UplinkCommand::Prompt { name, text } => IpcRequest::UplinkPrompt { name, text },
        UplinkCommand::Cancel { job_ref } => IpcRequest::UplinkCancel {
            job_ref: JobRef(job_ref),
        },
    })
    .await
}
pub async fn dispatch_memory(
    ipc: &dyn DaemonIpc,
    store: &MemoryStore,
    action: MemoryCommand,
) -> io::Result<IpcResponse> {
    let snapshot = store.load()?;
    let profile = Some(snapshot.profile);
    let request = match action {
        MemoryCommand::List => IpcRequest::MemoryRead { profile },
        MemoryCommand::Add { entry } => IpcRequest::MemoryAppend { profile, entry },
        MemoryCommand::Forget { index } => IpcRequest::MemoryForget {
            profile,
            revision: Some(snapshot.revision),
            index,
        },
        MemoryCommand::Edit { editor } => {
            let editor = editor
                .or_else(|| std::env::var("EDITOR").ok())
                .ok_or_else(|| io::Error::other("set EDITOR or --editor"))?;
            store.edit_in_editor(&editor)?;
            IpcRequest::MemoryReload
        }
        MemoryCommand::Reload => IpcRequest::MemoryReload,
    };
    match ipc.request(request.clone()).await {
        // No listener means no mutation could have been sent. Never replay
        // a request after an ambiguous timeout or transport failure.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            let saved = match request {
                IpcRequest::MemoryAppend { entry, .. } => store.append(&entry)?,
                IpcRequest::MemoryForget {
                    revision, index, ..
                } => store.forget(revision, index)?,
                IpcRequest::MemoryRead { .. } | IpcRequest::MemoryReload => store.load()?,
                _ => unreachable!(),
            };
            Ok(IpcResponse::Memory {
                profile: saved.profile,
                revision: saved.revision,
                entries: saved.text.lines().map(str::to_owned).collect(),
            })
        }
        result => result,
    }
}
pub fn dispatch_usage(ledger: &JsonlLedger, days: usize) -> io::Result<UsageSummary> {
    ledger.usage_summary(days)
}
pub fn dispatch_history(ledger: &JsonlLedger, days: usize) -> io::Result<Vec<HistoryRecord>> {
    ledger.history_records(days)
}
pub fn dispatch_connect(
    host: HostKind,
    binary: Option<&Path>,
    path: Option<&Path>,
) -> io::Result<ConnectOutcome> {
    match binary {
        Some(bin) => connect::connect(host, bin, path),
        None => connect::disconnect(host, path),
    }
}
pub async fn dispatch_self_check(
    desktop: &dyn DesktopBackend,
    overlay: &dyn Overlay,
) -> Result<HudSelfCheck, OverlayError> {
    diagnostics::hud_self_check(desktop, overlay).await
}

mod management;
pub use management::{
    DaemonProcess, ManagementError, dispatch_config, dispatch_credentials, dispatch_daemon,
    dispatch_management, dispatch_provider, ipc_output,
};
