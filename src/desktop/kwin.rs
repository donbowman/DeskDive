//! KDE KWin integration shared by capture and input: non-destructive desktop
//! entry registration and logical Wayland output discovery.
//!
//! KWin gates privileged Wayland globals and D-Bus interfaces behind desktop
//! entries. Registration is an explicit command rather than an import side
//! effect, and updates preserve unrelated keys, comments and symlinks.

use std::collections::BTreeMap;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_callback, wl_output, wl_registry},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

use super::{DesktopError, Rect};

pub const KWIN_DESKTOP_FILE: &str = "deskdive.desktop";
pub const DBUS_RESTRICTED_FIELD: &str = "X-KDE-DBUS-Restricted-Interfaces";
pub const WAYLAND_INTERFACES_FIELD: &str = "X-KDE-Wayland-Interfaces";
pub const SCREENSHOT2_INTERFACE: &str = "org.kde.KWin.ScreenShot2";
pub const FAKE_INPUT_INTERFACE: &str = "org_kde_kwin_fake_input";

/// Permissions this branch needs KWin to grant. Later KDE branches append
/// their own (field, interface) pair here instead of writing a second file.
fn requirements() -> Vec<(&'static str, &'static str)> {
    vec![(DBUS_RESTRICTED_FIELD, SCREENSHOT2_INTERFACE)]
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistrationCheck {
    pub ok: bool,
    pub detail: String,
    pub fix: Option<String>,
}

fn unavailable(message: impl Into<String>) -> DesktopError {
    DesktopError::Unavailable(message.into())
}

fn preservation(path: &Path, error: impl std::fmt::Display) -> DesktopError {
    unavailable(format!("{}: {error}", path.display()))
}

/// Escape an executable path into the Exec= value of a desktop entry.
/// The file stores the string-value layer (backslashes are escaped once more)
/// on top of the Exec quoting layer, so KService hands KWin the original path.
fn desktop_exec_quote(path: &Path) -> Result<String, DesktopError> {
    let text = path
        .to_str()
        .ok_or_else(|| unavailable("DeskDive executable path is not valid UTF-8"))?;
    if text.chars().any(|ch| ch.is_control()) {
        return Err(unavailable(
            "DeskDive executable path contains a control character",
        ));
    }
    let mut exec = String::from("\"");
    for ch in text.chars() {
        match ch {
            '"' | '\x60' | '$' | '\\' => {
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

fn current_exe() -> Result<PathBuf, DesktopError> {
    std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|e| unavailable(format!("cannot locate the DeskDive executable: {e}")))
}

fn desktop_entry_paths_from(data_home: &Path, data_dirs: Option<&str>) -> Vec<PathBuf> {
    let mut paths = vec![data_home.join("applications").join(KWIN_DESKTOP_FILE)];
    let data_dirs = data_dirs
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("/usr/local/share:/usr/share");
    for dir in data_dirs.split(':') {
        let dir = dir.trim();
        if dir.is_empty() {
            continue;
        }
        let path = PathBuf::from(dir)
            .join("applications")
            .join(KWIN_DESKTOP_FILE);
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

pub fn desktop_entry_path() -> Result<PathBuf, DesktopError> {
    let data_home = match std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            let home = std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .ok_or_else(|| unavailable("HOME is unset; cannot locate desktop entries"))?;
            PathBuf::from(home).join(".local/share")
        }
    };
    Ok(data_home.join("applications").join(KWIN_DESKTOP_FILE))
}

fn desktop_entry_paths() -> Result<Vec<PathBuf>, DesktopError> {
    let data_home = match std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            let home = std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .ok_or_else(|| unavailable("HOME is unset; cannot locate desktop entries"))?;
            PathBuf::from(home).join(".local/share")
        }
    };
    let data_dirs = std::env::var("XDG_DATA_DIRS").ok();
    Ok(desktop_entry_paths_from(&data_home, data_dirs.as_deref()))
}

fn merge_interfaces(existing: Option<&str>, required: &[&str]) -> String {
    let mut values: Vec<String> = Vec::new();
    if let Some(existing) = existing {
        for value in existing.split(',') {
            let value = value.trim();
            if !value.is_empty() && !values.iter().any(|seen| seen == value) {
                values.push(value.to_owned());
            }
        }
    }
    for value in required {
        if !values.iter().any(|seen| seen == value) {
            values.push((*value).to_owned());
        }
    }
    values.join(",")
}

fn unescape_desktop_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn first_exec_token(raw: &str) -> Option<String> {
    let value = unescape_desktop_string(raw);
    let mut chars = value.trim().chars().peekable();
    let mut token = String::new();
    if matches!(chars.peek(), Some('"')) {
        chars.next();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => break,
                '\\' => token.push(chars.next()?),
                '%' if matches!(chars.peek(), Some('%')) => {
                    chars.next();
                    token.push('%');
                }
                _ => token.push(ch),
            }
        }
    } else {
        while let Some(&ch) = chars.peek() {
            if ch.is_whitespace() {
                break;
            }
            chars.next();
            match ch {
                '\\' => token.push(chars.next()?),
                '%' if matches!(chars.peek(), Some('%')) => {
                    chars.next();
                    token.push('%');
                }
                _ => token.push(ch),
            }
        }
    }
    (!token.is_empty()).then_some(token)
}

fn exec_matches(raw: &str, exe: &Path) -> bool {
    let Some(token) = first_exec_token(raw) else {
        return false;
    };
    let token = Path::new(&token);
    token == exe || std::fs::canonicalize(token).is_ok_and(|path| path == exe)
}

fn parse_desktop_entry_section(content: &str) -> Option<BTreeMap<String, String>> {
    let mut in_desktop = false;
    let mut saw_desktop = false;
    let mut values = BTreeMap::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_desktop = trimmed == "[Desktop Entry]";
            if in_desktop {
                saw_desktop = true;
            }
            continue;
        }
        if !in_desktop || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            values
                .entry(key.trim().to_owned())
                .or_insert_with(|| value.trim().to_owned());
        }
    }
    saw_desktop.then_some(values)
}

fn merge_desktop_entry(
    existing: Option<&str>,
    exe: &Path,
    requirements: &[(&'static str, &'static str)],
) -> Result<String, DesktopError> {
    let quote = desktop_exec_quote(exe)?;
    let existing_values = existing.and_then(parse_desktop_entry_section);

    let mut fields: Vec<(&'static str, Vec<&'static str>)> = Vec::new();
    for (field, interface) in requirements {
        if let Some((_, values)) = fields.iter_mut().find(|(name, _)| *name == *field) {
            values.push(interface);
        } else {
            fields.push((field, vec![interface]));
        }
    }

    let mut managed: BTreeMap<String, String> = BTreeMap::new();
    managed.insert(
        "Type".into(),
        existing_values
            .as_ref()
            .and_then(|v| v.get("Type").cloned())
            .unwrap_or_else(|| "Application".into()),
    );
    managed.insert(
        "Name".into(),
        existing_values
            .as_ref()
            .and_then(|v| v.get("Name").cloned())
            .unwrap_or_else(|| "DeskDive".into()),
    );
    managed.insert(
        "NoDisplay".into(),
        existing_values
            .as_ref()
            .and_then(|v| v.get("NoDisplay").cloned())
            .unwrap_or_else(|| "true".into()),
    );
    let exec = existing_values
        .as_ref()
        .and_then(|v| v.get("Exec"))
        .filter(|value| exec_matches(value, exe))
        .cloned()
        .unwrap_or(quote);
    managed.insert("Exec".into(), exec);
    for (field, required) in &fields {
        let existing_value = existing_values
            .as_ref()
            .and_then(|v| v.get(*field))
            .map(String::as_str);
        managed.insert(
            (*field).to_owned(),
            merge_interfaces(existing_value, required),
        );
    }

    let Some(content) = existing else {
        let mut lines = vec![
            "[Desktop Entry]".to_owned(),
            format!("Type={}", managed["Type"]),
            format!("Name={}", managed["Name"]),
            format!("NoDisplay={}", managed["NoDisplay"]),
            format!("Exec={}", managed["Exec"]),
        ];
        for (field, _) in &fields {
            lines.push(format!("{field}={}", managed[*field]));
        }
        return Ok(format!("{}\n", lines.join("\n")));
    };

    if existing_values.is_none() {
        return Err(unavailable(format!(
            "existing {} has no [Desktop Entry] section",
            KWIN_DESKTOP_FILE
        )));
    }

    let lines: Vec<String> = content.lines().map(str::to_owned).collect();
    let mut output = Vec::with_capacity(lines.len() + managed.len());
    let mut in_desktop = false;
    let mut saw_desktop = false;
    let mut written: BTreeMap<String, bool> = managed.keys().map(|k| (k.clone(), false)).collect();
    let append_missing = |output: &mut Vec<String>, written: &mut BTreeMap<String, bool>| {
        for key in ["Type", "Name", "NoDisplay", "Exec"] {
            if let Some(done) = written.get_mut(key)
                && !*done
            {
                output.push(format!("{key}={}", managed[key]));
                *done = true;
            }
        }
        for (field, _) in &fields {
            if let Some(done) = written.get_mut(*field)
                && !*done
            {
                output.push(format!("{field}={}", managed[*field]));
                *done = true;
            }
        }
    };

    for line in &lines {
        let trimmed = line.trim();
        let is_section = trimmed.starts_with('[') && trimmed.ends_with(']');
        if is_section {
            if in_desktop {
                append_missing(&mut output, &mut written);
            }
            in_desktop = trimmed == "[Desktop Entry]";
            if in_desktop {
                saw_desktop = true;
            }
            output.push(line.clone());
            continue;
        }
        if in_desktop
            && !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && let Some((key, _)) = trimmed.split_once('=')
        {
            let key = key.trim();
            if let Some(value) = managed.get(key) {
                if let Some(done) = written.get_mut(key)
                    && !*done
                {
                    output.push(format!("{key}={value}"));
                    *done = true;
                }
                continue;
            }
        }
        output.push(line.clone());
    }
    if in_desktop {
        append_missing(&mut output, &mut written);
    }
    if !saw_desktop {
        return Err(unavailable(format!(
            "existing {} has no [Desktop Entry] section",
            KWIN_DESKTOP_FILE
        )));
    }
    Ok(format!("{}\n", output.join("\n")))
}

fn write_preserving_symlink(path: &Path, content: &[u8]) -> Result<(), DesktopError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| preservation(parent, e))?;
    }
    let symlink = std::fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false);
    if symlink {
        return std::fs::write(path, content).map_err(|e| preservation(path, e));
    }
    let temporary = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(KWIN_DESKTOP_FILE),
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&temporary, content)
        .and_then(|()| std::fs::rename(&temporary, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&temporary);
            preservation(path, e)
        })
}

fn refresh_kbuildsycoca() -> Result<(), DesktopError> {
    let output = super::wayland::output_within(
        std::process::Command::new("kbuildsycoca6").arg("--noincremental"),
        Duration::from_secs(15),
    )
    .map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => unavailable(
            "building the KDE desktop entry cache needs kbuildsycoca6. \
             Install kservice (pacman -S kservice, apt install kservice, dnf install kf6-kservice)",
        ),
        std::io::ErrorKind::TimedOut => unavailable(
            "kbuildsycoca6 did not answer within 15s while refreshing KDE's desktop entry cache",
        ),
        _ => unavailable(format!("kbuildsycoca6: {e}")),
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(unavailable(if detail.is_empty() {
            format!("kbuildsycoca6 exited with {}", output.status)
        } else {
            format!("kbuildsycoca6 failed: {detail}")
        }));
    }
    Ok(())
}

/// Register or update this executable's KDE desktop entry. An existing entry
/// is only changed when overwrite is true, and unrelated keys are kept.
pub fn register_current(overwrite: bool) -> Result<PathBuf, DesktopError> {
    let exe = current_exe()?;
    let path = desktop_entry_path()?;
    let existing = match std::fs::symlink_metadata(&path) {
        Ok(_) => Some(std::fs::read_to_string(&path).map_err(|e| preservation(&path, e))?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(preservation(&path, error)),
    };
    if existing.is_some() && !overwrite {
        return Err(unavailable(format!(
            "{} already exists; pass --overwrite to update it",
            path.display()
        )));
    }
    let requirements = requirements();
    let content = merge_desktop_entry(existing.as_deref(), &exe, &requirements)?;
    write_preserving_symlink(&path, content.as_bytes())?;
    refresh_kbuildsycoca()?;
    Ok(path)
}

/// Read-only diagnostic used by doctor: never writes or refreshes anything.
fn inspect_paths(
    paths: &[PathBuf],
    exe: &Path,
    requirements: &[(&'static str, &'static str)],
) -> RegistrationCheck {
    let Some(user_path) = paths.first() else {
        return RegistrationCheck {
            ok: false,
            detail: "no desktop entry search path".into(),
            fix: Some("deskdive register".into()),
        };
    };
    let mut first_issue: Option<(PathBuf, Vec<String>)> = None;
    for path in paths {
        let existing = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                if first_issue.is_none() {
                    first_issue = Some((path.clone(), vec![error.to_string()]));
                }
                continue;
            }
        };
        let Some(values) = parse_desktop_entry_section(&existing) else {
            if first_issue.is_none() {
                first_issue = Some((path.clone(), vec!["has no [Desktop Entry] section".into()]));
            }
            continue;
        };
        let mut reasons = Vec::new();
        for (field, interface) in requirements {
            let present = values
                .get(*field)
                .is_some_and(|value| value.split(',').any(|part| part.trim() == *interface));
            if !present {
                reasons.push(format!("missing {field}={interface}"));
            }
        }
        let exec_ok = values
            .get("Exec")
            .is_some_and(|value| exec_matches(value, exe));
        if !exec_ok {
            reasons.push(format!("Exec does not point at {}", exe.display()));
        }
        if reasons.is_empty() {
            return RegistrationCheck {
                ok: true,
                detail: format!("registered at {}", path.display()),
                fix: None,
            };
        }
        if first_issue.is_none() {
            first_issue = Some((path.clone(), reasons));
        }
    }
    match first_issue {
        Some((path, reasons)) => RegistrationCheck {
            ok: false,
            detail: format!("{}: {}", path.display(), reasons.join("; ")),
            fix: Some(if &path == user_path {
                "deskdive register --overwrite".into()
            } else {
                "deskdive register".into()
            }),
        },
        None => RegistrationCheck {
            ok: false,
            detail: format!("{} does not exist", user_path.display()),
            fix: Some("deskdive register".into()),
        },
    }
}

/// Read-only diagnostic used by doctor: never writes or refreshes anything.
pub fn inspect_current() -> RegistrationCheck {
    let exe = match current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            return RegistrationCheck {
                ok: false,
                detail: error.to_string(),
                fix: Some("deskdive register".into()),
            };
        }
    };
    let paths = match desktop_entry_paths() {
        Ok(paths) => paths,
        Err(error) => {
            return RegistrationCheck {
                ok: false,
                detail: error.to_string(),
                fix: Some("deskdive register".into()),
            };
        }
    };
    inspect_paths(&paths, &exe, &requirements())
}

/// One enabled Wayland output with its logical layout rectangle and native
/// pixel size. KWin ScreenShot2 captures each output natively; the driver
/// places those captures in a common pixel grid using these facts.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct LogicalOutput {
    pub name: String,
    pub logical: Rect,
    pub native: (u32, u32),
    pub scale: f64,
}

#[derive(Clone, Debug)]
struct DiscoveryOutput {
    output: wl_output::WlOutput,
    xdg: zxdg_output_v1::ZxdgOutputV1,
    name: Option<String>,
    position: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
    mode: Option<(i32, i32)>,
    quarter_turn: bool,
    integer_scale: i32,
}

struct Discovery {
    outputs: Vec<DiscoveryOutput>,
    synced: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Discovery {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Discovery: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);

impl Dispatch<wl_callback::WlCallback, ()> for Discovery {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.synced = true;
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Discovery {
    fn event(
        state: &mut Self,
        proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state
            .outputs
            .iter_mut()
            .find(|o| o.output.id() == proxy.id())
        else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                transform: WEnum::Value(transform),
                ..
            } => {
                output.quarter_turn = matches!(
                    transform,
                    wl_output::Transform::_90
                        | wl_output::Transform::_270
                        | wl_output::Transform::Flipped90
                        | wl_output::Transform::Flipped270
                );
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                if let WEnum::Value(flags) = flags
                    && flags.contains(wl_output::Mode::Current)
                {
                    output.mode = Some((width, height));
                }
            }
            wl_output::Event::Scale { factor } => output.integer_scale = factor,
            wl_output::Event::Name { name } => {
                output.name.get_or_insert(name);
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, ()> for Discovery {
    fn event(
        state: &mut Self,
        proxy: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.iter_mut().find(|o| o.xdg.id() == proxy.id()) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => output.position = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.size = Some((width, height));
            }
            zxdg_output_v1::Event::Name { name } => output.name = Some(name),
            _ => {}
        }
    }
}

fn roundtrip_within(
    connection: &Connection,
    queue: &mut EventQueue<Discovery>,
    state: &mut Discovery,
    deadline: Instant,
) -> Result<(), DesktopError> {
    state.synced = false;
    let qh = queue.handle();
    let _callback = connection.display().sync(&qh, ());
    connection
        .flush()
        .map_err(|e| unavailable(format!("Wayland output discovery: {e}")))?;
    loop {
        queue
            .dispatch_pending(state)
            .map_err(|e| unavailable(format!("Wayland output discovery: {e}")))?;
        if state.synced {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(unavailable(
                "KWin output discovery did not answer within 3s",
            ));
        }
        if let Some(guard) = queue.prepare_read() {
            let mut pollfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let millis = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
            // SAFETY: pollfd is a valid single-entry array for the duration of
            // the call; the fd belongs to the read guard and remains open.
            let ready = unsafe { libc::poll(&mut pollfd, 1, millis) };
            if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(unavailable(format!("Wayland output discovery: {error}")));
            }
            if ready == 0 {
                continue;
            }
            guard
                .read()
                .map_err(|e| unavailable(format!("Wayland output discovery: {e}")))?;
        } else {
            std::thread::yield_now();
        }
    }
}

fn logical_outputs_inner(deadline: Instant) -> Result<Vec<LogicalOutput>, DesktopError> {
    let connection = Connection::connect_to_env()
        .map_err(|e| unavailable(format!("Wayland connection: {e}")))?;
    let (globals, mut queue) = registry_queue_init::<Discovery>(&connection)
        .map_err(|e| unavailable(format!("Wayland registry: {e}")))?;
    let qh = queue.handle();
    let manager: zxdg_output_manager_v1::ZxdgOutputManagerV1 = globals
        .bind(&qh, 1..=3, ())
        .map_err(|e| unavailable(format!("zxdg_output_manager_v1: {e}")))?;
    let mut outputs = Vec::new();
    for global in globals.contents().clone_list() {
        if global.interface != "wl_output" {
            continue;
        }
        let output: wl_output::WlOutput =
            globals
                .registry()
                .bind(global.name, global.version.min(4), &qh, ());
        let xdg = manager.get_xdg_output(&output, &qh, ());
        outputs.push(DiscoveryOutput {
            output,
            xdg,
            name: None,
            position: None,
            size: None,
            mode: None,
            quarter_turn: false,
            integer_scale: 1,
        });
    }
    if outputs.is_empty() {
        return Err(unavailable("KWin Wayland session reports no outputs"));
    }
    let mut state = Discovery {
        outputs,
        synced: false,
    };
    roundtrip_within(&connection, &mut queue, &mut state, deadline)?;
    roundtrip_within(&connection, &mut queue, &mut state, deadline)?;
    let mut live = Vec::new();
    for output in state.outputs {
        let Some(name) = output.name.filter(|name| !name.is_empty()) else {
            continue;
        };
        let Some((x, y)) = output.position else {
            continue;
        };
        let Some((width, height)) = output.size.filter(|(w, h)| *w > 0 && *h > 0) else {
            continue;
        };
        let (native_width, native_height) = match output.mode {
            Some((w, h)) if output.quarter_turn => (h.max(0) as u32, w.max(0) as u32),
            Some((w, h)) => (w.max(0) as u32, h.max(0) as u32),
            None => {
                let scale = f64::from(output.integer_scale.max(1));
                (
                    (f64::from(width) * scale).round() as u32,
                    (f64::from(height) * scale).round() as u32,
                )
            }
        };
        if native_width == 0 || native_height == 0 {
            return Err(unavailable(format!(
                "KWin output {name} reports an invalid native size {native_width}x{native_height}"
            )));
        }
        let sx = f64::from(native_width) / f64::from(width);
        let sy = f64::from(native_height) / f64::from(height);
        let scale = (sx + sy) / 2.0;
        if !scale.is_finite() || scale <= 0.0 || (sx - sy).abs() > 0.1 {
            return Err(unavailable(format!(
                "KWin output {name} has inconsistent logical and native geometry"
            )));
        }
        live.push(LogicalOutput {
            name,
            logical: Rect {
                x,
                y,
                width: width as u32,
                height: height as u32,
            },
            native: (native_width, native_height),
            scale,
        });
    }
    if live.is_empty() {
        return Err(unavailable(
            "KWin Wayland session reports no usable outputs; zxdg_output_manager_v1 is required",
        ));
    }
    live.sort_by(|a, b| {
        (a.logical.x, a.logical.y, &a.name).cmp(&(b.logical.x, b.logical.y, &b.name))
    });
    Ok(live)
}

/// Discover outputs on its own thread with a bounded wait, so an unresponsive
/// or test Wayland socket cannot wedge startup or diagnostics.
pub(super) fn logical_outputs() -> Result<Vec<LogicalOutput>, DesktopError> {
    const TIMEOUT: Duration = Duration::from_secs(3);
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("deskdive-kwin-outputs".into())
        .spawn(move || {
            let deadline = Instant::now() + TIMEOUT;
            let _ = sender.send(logical_outputs_inner(deadline));
        })
        .map_err(|e| DesktopError::Backend(format!("cannot start KWin output probe: {e}")))?;
    match receiver.recv_timeout(TIMEOUT + Duration::from_millis(250)) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(unavailable(
            "KWin output discovery did not answer within 3s",
        )),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(DesktopError::Backend(
            "KWin output probe stopped unexpectedly".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_exec_quote_matches_desktop_file_layers() {
        let quote = desktop_exec_quote;
        assert_eq!(
            quote(Path::new("/home/me/My Apps/desk dive")).unwrap(),
            "\"/home/me/My Apps/desk dive\""
        );
        assert_eq!(
            quote(Path::new("/tmp/a$b\"d\\e")).unwrap(),
            r#""/tmp/a\\$b\\"d\\\\e""#
        );
        assert_eq!(quote(Path::new("/tmp/100%")).unwrap(), "\"/tmp/100%%\"");
        assert!(quote(Path::new("/tmp/a\nb")).is_err());
    }

    #[test]
    fn merge_preserves_existing_keys_comments_and_other_interfaces() {
        let existing = "# keep me\n[Desktop Entry]\nType=Application\nName=Custom DeskDive\nIcon=deskdive-custom\nExec=\"/opt/deskdive/deskdive\" --profile work\nX-KDE-Wayland-Interfaces=org_kde_kwin_fake_input\nX-KDE-DBUS-Restricted-Interfaces=org.kde.kwin.Screenshot\n\n[Desktop Action New]\nName=New\n";
        let merged = merge_desktop_entry(
            Some(existing),
            Path::new("/opt/deskdive/deskdive"),
            &requirements(),
        )
        .unwrap();
        assert!(merged.contains("# keep me\n"), "{merged}");
        assert!(merged.contains("Name=Custom DeskDive\n"), "{merged}");
        assert!(merged.contains("Icon=deskdive-custom\n"), "{merged}");
        assert!(
            merged.contains("Exec=\"/opt/deskdive/deskdive\" --profile work\n"),
            "{merged}"
        );
        assert!(
            merged.contains(
                "X-KDE-DBUS-Restricted-Interfaces=org.kde.kwin.Screenshot,org.kde.KWin.ScreenShot2\n"
            ),
            "{merged}"
        );
        assert!(
            merged.contains("X-KDE-Wayland-Interfaces=org_kde_kwin_fake_input\n"),
            "{merged}"
        );
        assert!(
            merged.contains("[Desktop Action New]\nName=New\n"),
            "{merged}"
        );
    }

    #[test]
    fn merge_updates_exec_when_it_points_elsewhere() {
        let existing = "[Desktop Entry]\nType=Application\nName=DeskDive\nExec=/usr/bin/old-deskdive --flag\nX-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2\n";
        let merged = merge_desktop_entry(
            Some(existing),
            Path::new("/home/me/bin/deskdive"),
            &requirements(),
        )
        .unwrap();
        assert!(
            merged.contains("Exec=\"/home/me/bin/deskdive\"\n"),
            "{merged}"
        );
        assert!(!merged.contains("old-deskdive"), "{merged}");
        assert_eq!(
            merged.matches("X-KDE-DBUS-Restricted-Interfaces=").count(),
            1
        );
    }

    #[test]
    fn new_entries_have_the_required_fields_without_duplicates() {
        let merged =
            merge_desktop_entry(None, Path::new("/usr/bin/deskdive"), &requirements()).unwrap();
        assert!(merged.starts_with("[Desktop Entry]\n"), "{merged}");
        assert!(merged.contains("Type=Application\n"), "{merged}");
        assert!(merged.contains("Name=DeskDive\n"), "{merged}");
        assert!(merged.contains("NoDisplay=true\n"), "{merged}");
        assert!(
            merged.contains("X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2\n"),
            "{merged}"
        );
    }

    #[test]
    fn merging_a_second_interface_does_not_drop_the_first() {
        let existing = "[Desktop Entry]\nType=Application\nName=DeskDive\nNoDisplay=true\nExec=\"/usr/bin/deskdive\"\nX-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2\nX-KDE-Wayland-Interfaces=org_kde_kwin_fake_input\n";
        let merged = merge_desktop_entry(
            Some(existing),
            Path::new("/usr/bin/deskdive"),
            &[
                (DBUS_RESTRICTED_FIELD, SCREENSHOT2_INTERFACE),
                (WAYLAND_INTERFACES_FIELD, FAKE_INPUT_INTERFACE),
            ],
        )
        .unwrap();
        assert!(
            merged.contains("X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2\n"),
            "{merged}"
        );
        assert!(
            merged.contains("X-KDE-Wayland-Interfaces=org_kde_kwin_fake_input\n"),
            "{merged}"
        );
    }

    #[test]
    fn exec_matches_roundtrips_quoted_special_paths_and_arguments() {
        for raw in [
            "/home/me/My Apps/desk dive",
            "/tmp/a$b\x60c\"d\\e",
            "/tmp/100%",
        ] {
            let path = Path::new(raw);
            let quoted = desktop_exec_quote(path).unwrap();
            assert!(exec_matches(&quoted, path), "{raw:?} -> {quoted}");
            let with_args = format!("{quoted} --profile work");
            assert!(exec_matches(&with_args, path), "{raw:?} -> {with_args}");
        }
        assert!(!exec_matches(
            "\"/usr/bin/other\" --profile work",
            Path::new("/tmp/deskdive")
        ));
    }

    #[test]
    fn inspect_paths_searches_user_then_system_entries() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user/deskdive.desktop");
        let system = dir.path().join("system/deskdive.desktop");
        let exe = Path::new("/tmp/a$b/deskdive");
        let valid = merge_desktop_entry(None, exe, &requirements()).unwrap();
        std::fs::create_dir_all(system.parent().unwrap()).unwrap();
        std::fs::write(&system, &valid).unwrap();
        let check = inspect_paths(&[user.clone(), system.clone()], exe, &requirements());
        assert!(check.ok, "{check:?}");
        assert!(check.detail.contains(&system.display().to_string()));

        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        std::fs::write(&user, &valid).unwrap();
        let check = inspect_paths(std::slice::from_ref(&user), exe, &requirements());
        assert!(check.ok, "{check:?}");
        assert!(check.detail.contains(&user.display().to_string()));

        let wrong_exec =
            merge_desktop_entry(None, Path::new("/usr/bin/other"), &requirements()).unwrap();
        std::fs::write(&user, wrong_exec).unwrap();
        let check = inspect_paths(std::slice::from_ref(&user), exe, &requirements());
        assert!(!check.ok);
        assert_eq!(check.fix.as_deref(), Some("deskdive register --overwrite"));

        let missing_field =
            "[Desktop Entry]\nType=Application\nName=DeskDive\nExec=\"/tmp/a$b/deskdive\"\n";
        std::fs::write(&user, missing_field).unwrap();
        let check = inspect_paths(&[user], exe, &requirements());
        assert!(!check.ok);
        assert!(
            check
                .detail
                .contains("missing X-KDE-DBUS-Restricted-Interfaces")
        );
    }

    #[test]
    fn desktop_entry_paths_include_xdg_data_dirs_once() {
        let paths = desktop_entry_paths_from(
            Path::new("/home/me/.local/share"),
            Some("/usr/local/share:/usr/share:/usr/share:"),
        );
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/home/me/.local/share/applications/deskdive.desktop"),
                PathBuf::from("/usr/local/share/applications/deskdive.desktop"),
                PathBuf::from("/usr/share/applications/deskdive.desktop"),
            ]
        );
        let paths = desktop_entry_paths_from(Path::new("/home/me/.local/share"), None);
        assert!(paths.contains(&PathBuf::from("/usr/share/applications/deskdive.desktop")));
    }

    #[cfg(unix)]
    #[test]
    fn writing_through_a_symlink_keeps_the_link() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.desktop");
        let link = dir.path().join("deskdive.desktop");
        std::fs::write(&target, "old\n").unwrap();
        symlink(&target, &link).unwrap();
        write_preserving_symlink(&link, b"new\n").unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new\n");
    }
}
