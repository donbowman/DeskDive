//! Optional, capture-only Wayland path. Compositors differ in how they expose
//! screenshots: wlroots compositors work with `grim`, while KDE Plasma's KWin
//! serves screenshots over `org.kde.KWin.ScreenShot2` (with Spectacle as a
//! fallback). No global input capabilities are assumed in a Wayland session.

use std::collections::HashMap;
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use zbus::{Fd, OwnedVariant, Variant};

use super::*;

#[derive(Clone)]
pub struct WaylandDesktop {
    core: Arc<DesktopCore>,
    bounds: Arc<Mutex<Rect>>,
    capture: CaptureTool,
}

pub fn connect() -> Result<Arc<dyn DesktopBackend>, DesktopError> {
    Ok(Arc::new(WaylandDesktop::new()?))
}

/// Which capture mechanism this desktop session uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureTool {
    Grim,
    KWin,
    Spectacle,
}

impl CaptureTool {
    /// KWin does not implement wlr-screencopy, so KDE sessions call KWin's
    /// ScreenShot2 D-Bus interface directly (falling back to Spectacle).
    /// Everything else uses grim, the wlroots screencopy client.
    pub fn detect() -> Self {
        Self::from_session(
            std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
            std::env::var("DESKTOP_SESSION").ok().as_deref(),
            std::env::var("KDE_FULL_SESSION").ok().as_deref(),
        )
    }

    fn from_session(
        current_desktop: Option<&str>,
        desktop_session: Option<&str>,
        kde_full_session: Option<&str>,
    ) -> Self {
        let mentions_kde = |value: &str| {
            value.split(':').any(|part| {
                let part = part.trim().to_ascii_lowercase();
                part == "kde" || part.contains("plasma")
            })
        };
        if kde_full_session.is_some_and(|value| value.eq_ignore_ascii_case("true"))
            || current_desktop.is_some_and(mentions_kde)
            || desktop_session.is_some_and(mentions_kde)
        {
            Self::KWin
        } else {
            Self::Grim
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Grim => "grim",
            Self::KWin => "KWin ScreenShot2",
            Self::Spectacle => "spectacle",
        }
    }

    /// External binary needed by this mechanism, if any.
    pub fn command(self) -> Option<&'static str> {
        match self {
            Self::Grim => Some("grim"),
            Self::KWin => None,
            Self::Spectacle => Some("spectacle"),
        }
    }

    fn install_hint(self) -> &'static str {
        match self {
            Self::Grim => {
                "screen capture on Wayland needs `grim`. Install it with your package manager \
                 (pacman -S grim, apt install grim, dnf install grim)"
            }
            Self::KWin => "KWin ScreenShot2 is not available",
            Self::Spectacle => {
                "screen capture on KDE Wayland needs `spectacle`. Install it with your package manager \
                 (pacman -S spectacle, apt install spectacle, dnf install spectacle)"
            }
        }
    }

    fn timeout(self) -> Duration {
        match self {
            // A healthy grim capture takes well under a second. Anything this
            // slow means a wedged compositor, and waiting longer would hang
            // `doctor` and the session.
            Self::Grim => Duration::from_secs(10),
            Self::KWin => KWIN_TIMEOUT,
            // Spectacle starts a Qt process and PNG-encodes the whole desktop,
            // which takes a few seconds on a large multi-monitor setup.
            Self::Spectacle => Duration::from_secs(30),
        }
    }
}

const KWIN_SERVICE: &str = "org.kde.KWin";
const KWIN_PATH: &str = "/org/kde/KWin/ScreenShot2";
const KWIN_INTERFACE: &str = "org.kde.KWin.ScreenShot2";
const KWIN_NO_AUTHORIZED: &str = "org.kde.KWin.ScreenShot2.Error.NoAuthorized";
const KWIN_DESKTOP_FILE: &str = "deskdive.desktop";
const KWIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs `command` to completion, but never longer than `timeout`. On timeout
/// the child is killed and reaped, so nothing is left running or defunct.
fn output_within(
    command: &mut std::process::Command,
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::process::Stdio;

    // Drain both pipes on their own threads. A PNG is megabytes, and a full
    // pipe would block the child forever.
    fn drain(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    }

    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = drain(child.stdout.take().expect("stdout is piped"));
    let stderr = drain(child.stderr.take().expect("stderr is piped"));

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(std::process::Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

fn frame(tool: CaptureTool) -> Result<RgbaImage, DesktopError> {
    match tool {
        CaptureTool::Grim => grim_frame(),
        CaptureTool::KWin => kwin_frame(),
        CaptureTool::Spectacle => spectacle_frame(),
    }
}

fn launch_error(tool: CaptureTool, error: std::io::Error) -> DesktopError {
    match error.kind() {
        std::io::ErrorKind::NotFound => DesktopError::Unavailable(tool.install_hint().into()),
        std::io::ErrorKind::TimedOut => DesktopError::Unavailable(format!(
            "{} did not answer within {}s. The compositor may be unresponsive",
            tool.name(),
            tool.timeout().as_secs()
        )),
        _ => DesktopError::Unavailable(format!("{}: {error}", tool.name())),
    }
}

fn exit_error(tool: CaptureTool, status: &std::process::ExitStatus, stderr: &[u8]) -> DesktopError {
    let stderr = String::from_utf8_lossy(stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        DesktopError::Unavailable(format!("{} exited with {status}", tool.name()))
    } else {
        DesktopError::Unavailable(detail.to_owned())
    }
}

fn decode_png(bytes: &[u8]) -> Result<RgbaImage, DesktopError> {
    image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .map(|img| img.into_rgba8())
        .map_err(|e| DesktopError::Backend(e.to_string()))
}

fn grim_frame() -> Result<RgbaImage, DesktopError> {
    let tool = CaptureTool::Grim;
    let output = output_within(
        std::process::Command::new("grim").args(["-t", "png", "-"]),
        tool.timeout(),
    )
    .map_err(|e| launch_error(tool, e))?;
    if !output.status.success() {
        return Err(grim_exit_error(&output.status, &output.stderr));
    }
    decode_png(&output.stdout)
}

fn grim_exit_error(status: &std::process::ExitStatus, stderr: &[u8]) -> DesktopError {
    let stderr = String::from_utf8_lossy(stderr);
    let detail = stderr.trim();
    if detail.contains("wlr-screencopy") {
        DesktopError::Unavailable(format!(
            "this compositor does not support wlr-screencopy, which grim requires; \
             DeskDive's Wayland capture currently needs a wlroots compositor or KDE Plasma: {detail}"
        ))
    } else {
        exit_error(CaptureTool::Grim, status, stderr.as_bytes())
    }
}

/// A temporary directory created with mode 0700, so the screenshot inside is
/// never readable by other users and is removed after decoding or on error.
struct TempShot {
    dir: PathBuf,
    path: PathBuf,
}

impl TempShot {
    fn new() -> Result<Self, DesktopError> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("deskdive-shot-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| {
                DesktopError::Unavailable(format!(
                    "cannot create a screenshot directory in {}: {e}",
                    base.display()
                ))
            })?;
        let path = dir.join("screen.png");
        Ok(Self { dir, path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempShot {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

fn spectacle_frame() -> Result<RgbaImage, DesktopError> {
    let tool = CaptureTool::Spectacle;
    let shot = TempShot::new()?;
    let output = output_within(
        std::process::Command::new("spectacle")
            .args(["--background", "--nonotify", "--fullscreen", "--output"])
            .arg(shot.path()),
        tool.timeout(),
    )
    .map_err(|e| launch_error(tool, e))?;
    if !output.status.success() {
        return Err(exit_error(tool, &output.status, &output.stderr));
    }
    let bytes = std::fs::read(shot.path()).map_err(|e| {
        DesktopError::Unavailable(format!("spectacle did not write a screenshot: {e}"))
    })?;
    decode_png(&bytes)
}

/// Escape an executable path into the Exec= value of a desktop entry.
/// The file stores the string-value layer (backslashes are escaped once more)
/// on top of the Exec quoting layer, so KService hands KWin the original path.
fn desktop_exec_quote(path: &Path) -> Result<String, DesktopError> {
    let text = path.to_str().ok_or_else(|| {
        DesktopError::Unavailable("DeskDive executable path is not valid UTF-8".into())
    })?;
    if text.chars().any(|ch| ch.is_control()) {
        return Err(DesktopError::Unavailable(
            "DeskDive executable path contains a control character".into(),
        ));
    }
    let mut exec = String::from("\"");
    for ch in text.chars() {
        match ch {
            '"' | '`' | '$' | '\\' => {
                exec.push('\\');
                exec.push(ch);
            }
            '%' => exec.push_str("%%"),
            _ => exec.push(ch),
        }
    }
    exec.push('"');
    Ok(exec.replace('\\', "\\\\"))
}

fn kwin_desktop_entry(exe: &Path) -> Result<String, DesktopError> {
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName=DeskDive\nNoDisplay=true\nExec={}\nX-KDE-DBUS-Restricted-Interfaces={}\n",
        desktop_exec_quote(exe)?,
        KWIN_INTERFACE
    ))
}

/// KWin only lets a process call ScreenShot2 when its executable is named in
/// an installed desktop entry that declares the restricted D-Bus interface.
/// Register the installed binary under the user's applications directory and
/// refresh KService's cache. Returns false when this executable must not
/// register itself (test harnesses and renamed copies).
fn register_kwin_desktop_entry() -> Result<bool, DesktopError> {
    let exe = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|e| {
            DesktopError::Unavailable(format!("cannot locate the DeskDive executable: {e}"))
        })?;
    // Test harnesses and renamed copies must not register themselves in the
    // user's application menu or gain screenshot permission silently.
    if exe.file_name().and_then(|name| name.to_str()) != Some("deskdive") {
        return Ok(false);
    }
    let data_home = match std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            let home = std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    DesktopError::Unavailable(
                        "HOME is unset; cannot register DeskDive with KWin".into(),
                    )
                })?;
            PathBuf::from(home).join(".local/share")
        }
    };
    let applications = data_home.join("applications");
    let path = applications.join(KWIN_DESKTOP_FILE);
    let content = kwin_desktop_entry(&exe)?;
    if !std::fs::read_to_string(&path).is_ok_and(|current| current == content) {
        std::fs::create_dir_all(&applications).map_err(|e| {
            DesktopError::Unavailable(format!("cannot create {}: {e}", applications.display()))
        })?;
        let temporary =
            applications.join(format!(".{KWIN_DESKTOP_FILE}.{}.tmp", uuid::Uuid::new_v4()));
        std::fs::write(&temporary, content)
            .and_then(|()| std::fs::rename(&temporary, &path))
            .map_err(|e| {
                let _ = std::fs::remove_file(&temporary);
                DesktopError::Unavailable(format!("cannot write {}: {e}", path.display()))
            })?;
    }
    // Refresh even when the file already matches: an earlier attempt may
    // have written it before kbuildsycoca6 was installed or succeeded, and
    // KWin cannot authorize us until its KService cache contains the entry.
    let output = output_within(
        std::process::Command::new("kbuildsycoca6").arg("--noincremental"),
        Duration::from_secs(15),
    )
    .map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => DesktopError::Unavailable(
            "KDE Wayland capture needs `kbuildsycoca6` to register the screenshot permission. \
             Install kservice (pacman -S kservice, apt install kservice, dnf install kf6-kservice)"
                .into(),
        ),
        std::io::ErrorKind::TimedOut => DesktopError::Unavailable(
            "kbuildsycoca6 did not answer within 15s while registering KWin screenshot permission"
                .into(),
        ),
        _ => DesktopError::Unavailable(format!("kbuildsycoca6: {e}")),
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(DesktopError::Unavailable(if detail.is_empty() {
            format!("kbuildsycoca6 exited with {}", output.status)
        } else {
            format!("kbuildsycoca6 failed: {detail}")
        }));
    }
    Ok(true)
}

#[derive(Clone, Copy, Debug)]
struct KWinMeta {
    format: u32,
    width: u32,
    height: u32,
    stride: u32,
}

#[derive(Clone, Copy, Debug)]
struct KWinLayout {
    height: usize,
    stride: usize,
    row: usize,
    length: usize,
}

impl KWinMeta {
    fn from_results(results: &HashMap<String, OwnedVariant>) -> Result<Self, DesktopError> {
        if let Some(kind) = results.get("type") {
            let kind: &str = kind.try_into().map_err(|_| {
                DesktopError::Backend("KWin ScreenShot2 reply has an invalid type".into())
            })?;
            if kind != "raw" {
                return Err(DesktopError::Backend(format!(
                    "KWin ScreenShot2 returned unsupported image type {kind}"
                )));
            }
        }
        let get = |key: &str| -> Result<u32, DesktopError> {
            let value = results.get(key).ok_or_else(|| {
                DesktopError::Backend(format!("KWin ScreenShot2 reply is missing {key}"))
            })?;
            u32::try_from(value).map_err(|_| {
                DesktopError::Backend(format!("KWin ScreenShot2 reply has an invalid {key}"))
            })
        };
        let meta = Self {
            format: get("format")?,
            width: get("width")?,
            height: get("height")?,
            stride: get("stride")?,
        };
        meta.layout()?;
        Ok(meta)
    }

    fn layout(&self) -> Result<KWinLayout, DesktopError> {
        let width =
            usize::try_from(self.width).map_err(|_| DesktopError::Backend("width".into()))?;
        let height =
            usize::try_from(self.height).map_err(|_| DesktopError::Backend("height".into()))?;
        let stride =
            usize::try_from(self.stride).map_err(|_| DesktopError::Backend("stride".into()))?;
        if width == 0 || height == 0 {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned invalid geometry {}x{} stride {}",
                self.width, self.height, self.stride
            )));
        }
        let row = width
            .checked_mul(4)
            .ok_or_else(|| DesktopError::Backend("width overflow".into()))?;
        if stride < row {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned invalid geometry {}x{} stride {}",
                self.width, self.height, self.stride
            )));
        }
        let length = stride
            .checked_mul(height)
            .ok_or_else(|| DesktopError::Backend("KWin ScreenShot2 frame size overflow".into()))?;
        Ok(KWinLayout {
            height,
            stride,
            row,
            length,
        })
    }
}

fn kwin_not_authorized(error: &zbus::Error) -> bool {
    matches!(error, zbus::Error::MethodError(name, _, _) if name.as_str() == KWIN_NO_AUTHORIZED)
}

fn kwin_dbus_error(error: zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(name, message, _) => match message {
            Some(message) if !message.is_empty() => format!("{name}: {message}"),
            _ => name.to_string(),
        },
        other => other.to_string(),
    }
}

fn kwin_timeout() -> DesktopError {
    DesktopError::Unavailable(format!(
        "KWin ScreenShot2 did not answer within {}s. The compositor may be unresponsive",
        KWIN_TIMEOUT.as_secs()
    ))
}

fn kwin_unauthorized_error(error: zbus::Error) -> DesktopError {
    DesktopError::Unavailable(format!(
        "KWin ScreenShot2 did not authorize DeskDive ({}); expected \
         an applications/deskdive.desktop entry with X-KDE-DBUS-Restricted-Interfaces={KWIN_INTERFACE}",
        kwin_dbus_error(error)
    ))
}

enum KWinCallError {
    NotAuthorized(zbus::Error),
    Failed(DesktopError),
}

async fn kwin_call_once(
    connection: &zbus::Connection,
) -> Result<(UnixStream, KWinMeta), KWinCallError> {
    let (read_stream, write_stream) = UnixStream::pair().map_err(|e| {
        KWinCallError::Failed(DesktopError::Backend(format!(
            "cannot create KWin screenshot socket: {e}"
        )))
    })?;
    // native-resolution is intentionally omitted: KWin returns logical
    // pixels (half the width and height at 2x scale), which matches this
    // backend's coordinate grid and costs a quarter of the raw bytes.
    let options = HashMap::from([("include-cursor", Variant::from(false))]);
    let body = (options, Fd::from(write_stream.as_fd()));
    let reply = connection
        .call_method(
            Some(KWIN_SERVICE),
            KWIN_PATH,
            Some(KWIN_INTERFACE),
            "CaptureWorkspace",
            &body,
        )
        .await
        .map_err(|error| {
            if kwin_not_authorized(&error) {
                KWinCallError::NotAuthorized(error)
            } else {
                KWinCallError::Failed(DesktopError::Unavailable(format!(
                    "KWin ScreenShot2 failed: {}",
                    kwin_dbus_error(error)
                )))
            }
        })?;
    drop(write_stream);
    let results: HashMap<String, OwnedVariant> = reply.body().deserialize().map_err(|e| {
        KWinCallError::Failed(DesktopError::Backend(format!(
            "KWin ScreenShot2 returned an invalid reply: {e}"
        )))
    })?;
    let meta = KWinMeta::from_results(&results).map_err(KWinCallError::Failed)?;
    Ok((read_stream, meta))
}

async fn kwin_connect_and_call() -> Result<(UnixStream, KWinMeta), KWinCallError> {
    let connection = zbus::Connection::session().await.map_err(|e| {
        KWinCallError::Failed(DesktopError::Unavailable(format!(
            "KWin ScreenShot2 cannot connect to the session bus: {e}"
        )))
    })?;
    kwin_call_once(&connection).await
}

async fn kwin_retry(
    first_error: zbus::Error,
    expiry: Instant,
) -> Result<(UnixStream, KWinMeta), DesktopError> {
    let connection = zbus::Connection::session().await.map_err(|e| {
        DesktopError::Unavailable(format!(
            "KWin ScreenShot2 cannot connect to the session bus: {e}"
        ))
    })?;
    let mut last_error = first_error;
    let mut first = true;
    while first || Instant::now() < expiry {
        if !first {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if Instant::now() >= expiry {
                break;
            }
        }
        first = false;
        match kwin_call_once(&connection).await {
            Ok(result) => return Ok(result),
            Err(KWinCallError::NotAuthorized(error)) => last_error = error,
            Err(KWinCallError::Failed(error)) => return Err(error),
        }
    }
    Err(kwin_unauthorized_error(last_error))
}

fn kwin_runtime() -> Result<tokio::runtime::Runtime, DesktopError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| DesktopError::Backend(format!("cannot start KWin capture runtime: {e}")))
}

fn kwin_capture_raw() -> Result<(KWinMeta, Vec<u8>), DesktopError> {
    let deadline = Instant::now() + KWIN_TIMEOUT;
    let runtime = kwin_runtime()?;
    let first = runtime.block_on(async {
        match tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline),
            kwin_connect_and_call(),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(KWinCallError::Failed(kwin_timeout())),
        }
    });
    drop(runtime);
    match first {
        Ok((stream, meta)) => {
            let data = read_kwin_stream(stream, &meta, deadline)?;
            Ok((meta, data))
        }
        Err(KWinCallError::Failed(error)) => Err(error),
        Err(KWinCallError::NotAuthorized(error)) => {
            if !register_kwin_desktop_entry()? {
                return Err(kwin_unauthorized_error(error));
            }
            let retry_deadline = Instant::now() + KWIN_TIMEOUT;
            let auth_expiry = retry_deadline.min(Instant::now() + Duration::from_secs(5));
            let runtime = kwin_runtime()?;
            let retried = runtime.block_on(async {
                match tokio::time::timeout_at(
                    tokio::time::Instant::from_std(retry_deadline),
                    kwin_retry(error, auth_expiry),
                )
                .await
                {
                    Ok(result) => result,
                    Err(_) => Err(kwin_timeout()),
                }
            });
            drop(runtime);
            let (stream, meta) = retried?;
            let data = read_kwin_stream(stream, &meta, retry_deadline)?;
            Ok((meta, data))
        }
    }
}

fn read_kwin_stream(
    mut stream: UnixStream,
    meta: &KWinMeta,
    deadline: Instant,
) -> Result<Vec<u8>, DesktopError> {
    let layout = meta.layout()?;
    if layout.length > 1 << 30 {
        return Err(DesktopError::Backend(format!(
            "KWin ScreenShot2 image is too large ({} bytes)",
            layout.length
        )));
    }
    let mut data = vec![0u8; layout.length];
    let mut filled = 0;
    while filled < layout.length {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(kwin_timeout());
        }
        stream.set_read_timeout(Some(remaining)).map_err(|e| {
            DesktopError::Backend(format!("cannot set KWin screenshot read timeout: {e}"))
        })?;
        match stream.read(&mut data[filled..]) {
            Ok(0) => {
                return Err(DesktopError::Backend(
                    "KWin ScreenShot2 sent a truncated frame".into(),
                ));
            }
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(kwin_timeout());
            }
            Err(error) => {
                return Err(DesktopError::Backend(format!(
                    "KWin ScreenShot2 frame read failed: {error}"
                )));
            }
        }
    }
    Ok(data)
}

fn unpremultiply(pixel: &mut [u8]) {
    let alpha = u16::from(pixel[3]);
    if alpha == 0 {
        pixel[..3].fill(0);
    } else if alpha != 255 {
        for channel in &mut pixel[..3] {
            *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
        }
    }
}

fn decode_kwin_frame(meta: KWinMeta, mut data: Vec<u8>) -> Result<RgbaImage, DesktopError> {
    let layout = meta.layout()?;
    if data.len() != layout.length {
        return Err(DesktopError::Backend(format!(
            "KWin ScreenShot2 frame size does not match {}x{} stride {}",
            meta.width, meta.height, meta.stride
        )));
    }
    if layout.stride != layout.row {
        let mut packed = Vec::with_capacity(layout.row.saturating_mul(layout.height));
        for y in 0..layout.height {
            let start = y * layout.stride;
            packed.extend_from_slice(&data[start..start + layout.row]);
        }
        data = packed;
    }
    match meta.format {
        // QImage::Format_RGB32: B,G,R,0xff
        4 => {
            for pixel in data.chunks_exact_mut(4) {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
        }
        // QImage::Format_ARGB32: B,G,R,A
        5 => {
            for pixel in data.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
        }
        // QImage::Format_ARGB32_Premultiplied: B,G,R,A (premultiplied)
        6 => {
            for pixel in data.chunks_exact_mut(4) {
                pixel.swap(0, 2);
                unpremultiply(pixel);
            }
        }
        // QImage::Format_RGBX8888: R,G,B,X
        16 => {
            for pixel in data.chunks_exact_mut(4) {
                pixel[3] = 255;
            }
        }
        // QImage::Format_RGBA8888: R,G,B,A
        17 => {}
        // QImage::Format_RGBA8888_Premultiplied: R,G,B,A (premultiplied)
        18 => {
            for pixel in data.chunks_exact_mut(4) {
                unpremultiply(pixel);
            }
        }
        format => {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned unsupported QImage format {format}"
            )));
        }
    }
    RgbaImage::from_raw(meta.width, meta.height, data).ok_or_else(|| {
        DesktopError::Backend(format!(
            "KWin ScreenShot2 returned a {}x{} frame with the wrong byte length",
            meta.width, meta.height
        ))
    })
}

fn kwin_frame() -> Result<RgbaImage, DesktopError> {
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("kwin-screenshot".into())
        .spawn(move || {
            let result = kwin_capture_raw().and_then(|(meta, data)| decode_kwin_frame(meta, data));
            let _ = sender.send(result);
        })
        .map_err(|e| DesktopError::Backend(format!("cannot start KWin capture thread: {e}")))?;
    receiver
        .recv()
        .map_err(|_| DesktopError::Backend("KWin ScreenShot2 worker stopped unexpectedly".into()))?
}

fn extent(frame: &RgbaImage) -> Rect {
    Rect {
        x: 0,
        y: 0,
        width: frame.width(),
        height: frame.height(),
    }
}

fn unavailable() -> DesktopError {
    DesktopError::Unavailable("Wayland input".into())
}

impl WaylandDesktop {
    pub fn new() -> Result<Self, DesktopError> {
        let detected = CaptureTool::detect();
        let (capture, first) = match frame(detected) {
            Ok(first) => (detected, first),
            Err(primary) if detected == CaptureTool::KWin => match frame(CaptureTool::Spectacle) {
                Ok(first) => {
                    tracing::warn!(
                        "KWin ScreenShot2 capture failed ({primary}); falling back to spectacle"
                    );
                    (CaptureTool::Spectacle, first)
                }
                Err(fallback) => {
                    return Err(DesktopError::Unavailable(format!(
                        "{primary}; spectacle fallback also failed: {fallback}"
                    )));
                }
            },
            Err(error) => return Err(error),
        };
        Ok(Self {
            core: Arc::default(),
            bounds: Arc::new(Mutex::new(extent(&first))),
            capture,
        })
    }
}

impl Driver for WaylandDesktop {
    fn core(&self) -> &DesktopCore {
        &self.core
    }

    fn capture_backend(&self) -> Option<&'static str> {
        Some(self.capture.name())
    }

    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        Ok(vec![MonitorInfo {
            id: "wayland".into(),
            bounds: *self.bounds.lock().unwrap(),
            scale_factor: 1.0,
            primary: true,
        }])
    }
    fn capture(&self, _: Rect) -> Result<RgbaImage, DesktopError> {
        let image = frame(self.capture)?;
        *self.bounds.lock().unwrap() = extent(&image);
        Ok(image)
    }
    fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
        Ok(None)
    }
    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        Ok(None)
    }
    fn move_to(&self, _: i32, _: i32) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    fn button(&self, _: MouseButton, _: bool) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    fn wheel(&self, _: i32) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    fn key(&self, _: &str, _: bool) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    async fn type_text(&self, _: &str) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        // No physical input monitoring is claimed, so there is nothing to report.
        // An error here would end the whole session, including observation.
        Box::pin(futures::stream::pending())
    }
    fn caps(&self) -> Capabilities {
        Capabilities {
            capture: true,
            ..Capabilities::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::{FutureExt, StreamExt};

    use super::*;

    /// Built directly, so no capture helper or compositor is needed.
    fn desktop() -> WaylandDesktop {
        WaylandDesktop {
            core: Arc::default(),
            bounds: Arc::new(Mutex::new(Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            })),
            capture: CaptureTool::Grim,
        }
    }

    #[test]
    fn kde_sessions_use_kwin_and_others_use_grim() {
        use CaptureTool::{Grim, KWin};
        for (current, session, full) in [
            (Some("KDE"), None, None),
            (Some("KDE:GNOME"), None, None),
            (Some("plasma"), None, None),
            (None, Some("plasma"), None),
            (
                None,
                Some("/usr/share/wayland-sessions/plasma.desktop"),
                None,
            ),
            (None, None, Some("true")),
        ] {
            assert_eq!(
                CaptureTool::from_session(current, session, full),
                KWin,
                "{current:?}/{session:?}/{full:?}"
            );
        }
        for (current, session, full) in [
            (Some("Hyprland"), None, None),
            (Some("sway"), None, None),
            (Some("GNOME"), Some("gnome"), Some("false")),
            (None, None, None),
        ] {
            assert_eq!(
                CaptureTool::from_session(current, session, full),
                Grim,
                "{current:?}/{session:?}/{full:?}"
            );
        }
    }

    #[test]
    fn a_spectacle_scratch_directory_is_private_and_removed_on_drop() {
        let shot = TempShot::new().unwrap();
        let dir = shot.dir.clone();
        let path = shot.path().to_owned();
        assert!(dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        std::fs::write(&path, b"not really a png").unwrap();
        drop(shot);
        assert!(!path.exists());
        assert!(!dir.exists());
    }

    #[test]
    fn a_failing_grim_explains_when_the_compositor_lacks_wlr_screencopy() {
        let status = std::process::Command::new("sh")
            .args(["-c", "exit 1"])
            .status()
            .unwrap();
        let error = grim_exit_error(
            &status,
            b"compositor doesn't support wlr-screencopy-unstable-v1\n",
        );
        let message = error.to_string();
        assert!(
            message.contains("wlr-screencopy") && message.contains("wlroots"),
            "{message}"
        );
    }

    #[test]
    fn the_kwin_desktop_entry_declares_the_interface_and_quotes_exec() {
        let entry = kwin_desktop_entry(Path::new("/home/me/My Apps/desk dive")).unwrap();
        assert!(entry.contains("Type=Application\n"));
        assert!(entry.contains("X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2\n"));
        assert!(
            entry.contains("Exec=\"/home/me/My Apps/desk dive\"\n"),
            "{entry}"
        );
        assert_eq!(
            desktop_exec_quote(Path::new("/tmp/a$b`c\"d\\e")).unwrap(),
            r#""/tmp/a\\$b\\`c\\"d\\\\e""#
        );
        assert_eq!(
            desktop_exec_quote(Path::new("/tmp/100%")).unwrap(),
            r#""/tmp/100%%""#
        );
        assert!(desktop_exec_quote(Path::new("/tmp/a\nb")).is_err());
    }

    #[test]
    fn kwin_raw_frames_convert_common_qimage_formats_and_stride() {
        let pixel = |format: u32, bytes: [u8; 4]| -> RgbaImage {
            let meta = KWinMeta {
                format,
                width: 2,
                height: 1,
                stride: 12,
            };
            // Two pixels per row, with four bytes of row padding.
            let data = vec![
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[0], bytes[1], bytes[2], bytes[3], 0,
                0, 0, 0,
            ];
            decode_kwin_frame(meta, data).unwrap()
        };
        // Format 4 (RGB32): B,G,R,X -> R,G,B,255.
        assert_eq!(pixel(4, [1, 2, 3, 0])[(0, 0)], image::Rgba([3, 2, 1, 255]));
        // Format 5 (ARGB32): B,G,R,A -> R,G,B,A.
        assert_eq!(pixel(5, [1, 2, 3, 4])[(0, 0)], image::Rgba([3, 2, 1, 4]));
        // Format 6 (ARGB32_Premultiplied): B,G,R,A -> unpremultiplied RGBA.
        assert_eq!(
            pixel(6, [128, 64, 32, 255])[(0, 0)],
            image::Rgba([32, 64, 128, 255])
        );
        // Format 16 (RGBX8888): R,G,B,X -> R,G,B,255.
        assert_eq!(pixel(16, [1, 2, 3, 0])[(0, 0)], image::Rgba([1, 2, 3, 255]));
        // Format 17 (RGBA8888): already RGBA.
        assert_eq!(pixel(17, [1, 2, 3, 4])[(0, 0)], image::Rgba([1, 2, 3, 4]));
        // Format 18 (RGBA8888_Premultiplied): unpremultiplied in place.
        assert_eq!(
            pixel(18, [32, 64, 128, 255])[(0, 0)],
            image::Rgba([32, 64, 128, 255])
        );
        let meta = KWinMeta {
            format: 99,
            width: 1,
            height: 1,
            stride: 4,
        };
        assert!(decode_kwin_frame(meta, vec![0; 4]).is_err());
    }

    #[test]
    fn kwin_raw_frames_skip_padding_rows_and_unpremultiply() {
        let meta = KWinMeta {
            format: 16,
            width: 2,
            height: 2,
            stride: 12,
        };
        let data = vec![
            10, 20, 30, 0, 40, 50, 60, 0, 99, 99, 99, 99, 70, 80, 90, 0, 11, 22, 33, 0, 88, 88, 88,
            88,
        ];
        let image = decode_kwin_frame(meta, data).unwrap();
        assert_eq!(image[(0, 0)], image::Rgba([10, 20, 30, 255]));
        assert_eq!(image[(1, 0)], image::Rgba([40, 50, 60, 255]));
        assert_eq!(image[(0, 1)], image::Rgba([70, 80, 90, 255]));
        assert_eq!(image[(1, 1)], image::Rgba([11, 22, 33, 255]));

        // RGBA8888_Premultiplied with alpha 0, partial alpha, and an
        // out-of-range premultiplied channel that must clamp to 255.
        let meta = KWinMeta {
            format: 18,
            width: 3,
            height: 1,
            stride: 12,
        };
        let image = decode_kwin_frame(meta, vec![0, 0, 0, 0, 128, 64, 32, 128, 200, 200, 200, 100])
            .unwrap();
        assert_eq!(image[(0, 0)], image::Rgba([0, 0, 0, 0]));
        assert_eq!(image[(1, 0)], image::Rgba([255, 128, 64, 128]));
        assert_eq!(image[(2, 0)], image::Rgba([255, 255, 255, 100]));

        // ARGB32_Premultiplied: B,G,R,A bytes are swapped before un-premultiplying.
        let meta = KWinMeta {
            format: 6,
            width: 1,
            height: 1,
            stride: 4,
        };
        let image = decode_kwin_frame(meta, vec![128, 64, 32, 128]).unwrap();
        assert_eq!(image[(0, 0)], image::Rgba([64, 128, 255, 128]));
    }

    #[test]
    fn an_observation_only_session_reports_no_input_events_instead_of_failing() {
        // The control owner ends the session on any error from this stream.
        assert!(desktop().input_events().next().now_or_never().is_none());
    }

    #[test]
    fn a_command_that_never_answers_is_stopped_instead_of_waited_out() {
        let mut command = std::process::Command::new("sleep");
        command.arg("60");
        let started = Instant::now();
        let error = output_within(&mut command, Duration::from_millis(200)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// Children of this process that are dead but not yet waited for.
    fn zombie_children() -> usize {
        let me = std::process::id().to_string();
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|entry| std::fs::read_to_string(entry.path().join("stat")).ok())
            .filter(|stat| {
                // Format: "pid (name) state ppid ...". The name may contain
                // spaces, so split after its closing parenthesis.
                let mut rest = stat.rsplit_once(')').unwrap().1.split_whitespace();
                let (state, ppid) = (rest.next(), rest.next());
                state == Some("Z") && ppid == Some(me.as_str())
            })
            .count()
    }

    #[test]
    fn a_timed_out_child_is_killed_and_reaped() {
        let mut command = std::process::Command::new("sleep");
        command.arg("61.375");
        let _ = output_within(&mut command, Duration::from_millis(200));
        // Other tests briefly leave zombies before they reap them. Only one
        // that never goes away is a leak.
        let deadline = Instant::now() + Duration::from_secs(3);
        while zombie_children() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(zombie_children(), 0, "the timed-out child must be reaped");
    }

    #[test]
    fn a_finished_command_returns_all_of_its_output() {
        // Larger than a pipe buffer (64 KiB), so undrained pipes would deadlock.
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "head -c 300000 /dev/zero; echo oops >&2; exit 3"]);
        let output = output_within(&mut command, Duration::from_secs(10)).unwrap();
        assert_eq!(output.stdout.len(), 300_000);
        assert_eq!(output.stderr, b"oops\n");
        assert_eq!(output.status.code(), Some(3));
    }

    #[test]
    fn a_missing_command_is_reported_as_not_found() {
        let mut command = std::process::Command::new("deskdive-no-such-tool");
        let error = output_within(&mut command, Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn only_capture_is_claimed() {
        let caps = desktop().caps();
        assert!(caps.capture);
        assert!(!caps.input_injection && !caps.physical_input_monitoring);
        assert!(!caps.capture_exclusion);
    }
}
