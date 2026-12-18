//! Physical input safety beacon for Linux desktops.
//!
//! The small privileged helper `deskdive-input-beacon` watches physical
//! `evdev` devices and publishes FREE/BUSY state plus physical Escape presses
//! (for the double-Escape emergency stop) over a Unix socket. It never reads
//! pointer coordinates or any keycode other than KEY_ESC; every other event is
//! drained into a scratch buffer and discarded. Synthetic compositor input
//! (org_kde_kwin_fake_input, xdg-desktop-portal/LibEI, wlroots virtual
//! devices) never appears on evdev, and kernel uinput devices are excluded by
//! their sysfs path.
//!
//! The desktop side probes the beacon socket read-only and maps FREE -> BUSY
//! transitions to coarse physical takeover events. Installation is explicit
//! through `deskdive register --input-beacon` (systemd system service in the
//! input group with no capabilities) or `deskdive register --input-beacon --no-root` (systemd
//! user service, using permissions the user already has or arranged out of
//! band).

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::desktop::DesktopError;

pub const PROTOCOL_VERSION: u8 = 1;
pub const FRAME_MAGIC: [u8; 4] = *b"DDB1";
/// Frame layout (protocol v1): magic[4], version u8, event u8, state u8,
/// monitored devices u8, monotonic timestamp u64 LE. Unknown event bytes are
/// preserved as BeaconEvent::Other so future event types need no layout change.
pub const FRAME_LEN: usize = 16;
pub const DEFAULT_HOLDOFF_MS: u64 = 1500;
pub const DEFAULT_SCAN_INTERVAL: Duration = Duration::from_secs(1);
pub const ACTIVITY_REPORT_INTERVAL: Duration = Duration::from_millis(100);
pub const DEFAULT_SOCKET_MODE: u32 = 0o600;
pub const ENV_SOCKET: &str = "DESKDIVE_INPUT_BEACON_SOCKET";
pub const SYSTEM_SOCKET_PATH: &str = "/run/deskdive/beacon.sock";
pub const SYSTEM_BINARY_PATH: &str = "/usr/local/libexec/deskdive-input-beacon";
pub const SYSTEM_UNIT_PATH: &str = "/etc/systemd/system/deskdive-input-beacon.service";
pub const SYSTEM_UNIT_NAME: &str = "deskdive-input-beacon.service";
pub const USER_UNIT_NAME: &str = "deskdive-input-beacon.service";
pub const USER_BINARY_REL: &str = ".local/libexec/deskdive-input-beacon";
pub const USER_UNIT_REL: &str = ".config/systemd/user/deskdive-input-beacon.service";
pub const BEACON_BINARY_NAME: &str = "deskdive-input-beacon";

fn unavailable(message: impl Into<String>) -> DesktopError {
    DesktopError::Unavailable(message.into())
}

pub fn user_socket_path(runtime: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let runtime = runtime.filter(|value| !value.is_empty())?;
    Some(PathBuf::from(runtime).join("deskdive/beacon.sock"))
}

/// Socket paths searched by the client, in priority order.
pub fn candidate_socket_paths() -> Vec<PathBuf> {
    if let Some(explicit) = std::env::var_os(ENV_SOCKET).filter(|value| !value.is_empty()) {
        return vec![PathBuf::from(explicit)];
    }
    let mut paths = Vec::new();
    if let Some(user) = user_socket_path(std::env::var_os("XDG_RUNTIME_DIR").as_deref()) {
        paths.push(user);
    }
    let system = PathBuf::from(SYSTEM_SOCKET_PATH);
    if !paths.contains(&system) {
        paths.push(system);
    }
    paths
}

pub fn default_socket_path() -> PathBuf {
    if let Some(explicit) = std::env::var_os(ENV_SOCKET).filter(|value| !value.is_empty()) {
        return PathBuf::from(explicit);
    }
    user_socket_path(std::env::var_os("XDG_RUNTIME_DIR").as_deref())
        .unwrap_or_else(|| PathBuf::from(SYSTEM_SOCKET_PATH))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BeaconEvent {
    /// Snapshot or state transition; carries the current free/busy state.
    State,
    /// A physical Escape key press (value 1, not repeat/release).
    EscapePress,
    /// A future/unknown event type preserved for forward compatibility.
    Other(u8),
}

impl BeaconEvent {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::State,
            1 => Self::EscapePress,
            other => Self::Other(other),
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            Self::State => 0,
            Self::EscapePress => 1,
            Self::Other(other) => other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BeaconFrame {
    pub event: BeaconEvent,
    pub busy: bool,
    pub monitored: u8,
    pub timestamp_ns: u64,
}

impl BeaconFrame {
    pub fn encode(self) -> [u8; FRAME_LEN] {
        let mut bytes = [0u8; FRAME_LEN];
        bytes[..4].copy_from_slice(&FRAME_MAGIC);
        bytes[4] = PROTOCOL_VERSION;
        bytes[5] = self.event.as_u8();
        bytes[6] = u8::from(self.busy);
        bytes[7] = self.monitored;
        bytes[8..16].copy_from_slice(&self.timestamp_ns.to_le_bytes());
        bytes
    }

    pub fn decode(bytes: &[u8; FRAME_LEN]) -> Result<Self, String> {
        if bytes[..4] != FRAME_MAGIC {
            return Err("invalid input beacon frame magic".into());
        }
        if bytes[4] != PROTOCOL_VERSION {
            return Err(format!(
                "unsupported input beacon protocol version {} (expected {PROTOCOL_VERSION})",
                bytes[4]
            ));
        }
        if bytes[6] > 1 {
            return Err(format!("invalid input beacon state {}", bytes[6]));
        }
        let timestamp_ns = u64::from_le_bytes(bytes[8..16].try_into().expect("eight bytes"));
        Ok(Self {
            event: BeaconEvent::from_u8(bytes[5]),
            busy: bytes[6] == 1,
            monitored: bytes[7],
            timestamp_ns,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BeaconSnapshot {
    pub busy: bool,
    pub monitored: u8,
    pub timestamp_ns: u64,
    pub path: PathBuf,
}

pub fn probe_at(path: &Path, timeout: Duration) -> Result<BeaconSnapshot, String> {
    let mut stream =
        UnixStream::connect(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let mut bytes = [0u8; FRAME_LEN];
    stream
        .read_exact(&mut bytes)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let frame =
        BeaconFrame::decode(&bytes).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(BeaconSnapshot {
        busy: frame.busy,
        monitored: frame.monitored,
        timestamp_ns: frame.timestamp_ns,
        path: path.to_path_buf(),
    })
}

pub fn probe() -> Result<BeaconSnapshot, String> {
    let paths = candidate_socket_paths();
    let mut errors = Vec::new();
    for path in &paths {
        match probe_at(path, Duration::from_millis(250)) {
            Ok(snapshot) => return Ok(snapshot),
            Err(error) => errors.push(error),
        }
    }
    Err(format!(
        "no input beacon answered ({}); install it with `deskdive register --input-beacon` or `--no-root`",
        errors.join("; ")
    ))
}

/// Probe the beacon and require it to be monitoring at least one physical device.
pub fn probe_healthy() -> Result<BeaconSnapshot, String> {
    let snapshot = probe()?;
    if snapshot.monitored == 0 {
        return Err(format!(
            "input beacon at {} is running but monitors 0 physical input devices",
            snapshot.path.display()
        ));
    }
    Ok(snapshot)
}

fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: libc::clock_gettime writes into a valid timespec on Linux.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if result != 0 {
        return 0;
    }
    (ts.tv_sec.max(0) as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec.max(0) as u64)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActivityState {
    Free,
    Busy,
}

struct Tracker {
    state: ActivityState,
    last_activity: Option<Instant>,
    holdoff: Duration,
}

impl Tracker {
    fn new(holdoff: Duration) -> Self {
        Self {
            state: ActivityState::Free,
            last_activity: None,
            holdoff,
        }
    }

    fn busy(&self) -> bool {
        self.state == ActivityState::Busy
    }

    /// Record physical input activity. Returns true when the state changed.
    fn activity(&mut self, now: Instant) -> bool {
        self.last_activity = Some(now);
        if self.state == ActivityState::Free {
            self.state = ActivityState::Busy;
            true
        } else {
            false
        }
    }

    /// Expire BUSY after the quiet holdoff. Returns true when the state changed.
    fn tick(&mut self, now: Instant) -> bool {
        if self.state == ActivityState::Busy
            && self
                .last_activity
                .is_some_and(|at| now.saturating_duration_since(at) >= self.holdoff)
        {
            self.state = ActivityState::Free;
            self.last_activity = None;
            true
        } else {
            false
        }
    }

    fn deadline(&self) -> Option<Instant> {
        (self.state == ActivityState::Busy)
            .then_some(self.last_activity.map(|at| at + self.holdoff))
            .flatten()
    }
}

const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const KEY_ESC: u16 = 1;

/// Size of Linux struct input_event on this target: timeval + type + code + value.
const INPUT_EVENT_LEN: usize = std::mem::size_of::<libc::timeval>()
    + std::mem::size_of::<u16>() * 2
    + std::mem::size_of::<i32>();
const INPUT_EVENT_TYPE_OFFSET: usize = std::mem::size_of::<libc::timeval>();
const INPUT_EVENT_CODE_OFFSET: usize = INPUT_EVENT_TYPE_OFFSET + std::mem::size_of::<u16>();
const INPUT_EVENT_VALUE_OFFSET: usize = INPUT_EVENT_CODE_OFFSET + std::mem::size_of::<u16>();

/// Consume complete evdev events from pending + chunk. Returns whether any
/// complete event was seen and how many physical Escape key presses occurred.
/// No keycode other than KEY_ESC is inspected or retained.
fn analyze_evdev_chunk(pending: &mut Vec<u8>, chunk: &[u8]) -> (bool, usize) {
    pending.extend_from_slice(chunk);
    let mut activity = false;
    let mut escapes = 0usize;
    let mut offset = 0usize;
    while offset + INPUT_EVENT_LEN <= pending.len() {
        let event = &pending[offset..offset + INPUT_EVENT_LEN];
        let kind = u16::from_ne_bytes([
            event[INPUT_EVENT_TYPE_OFFSET],
            event[INPUT_EVENT_TYPE_OFFSET + 1],
        ]);
        let code = u16::from_ne_bytes([
            event[INPUT_EVENT_CODE_OFFSET],
            event[INPUT_EVENT_CODE_OFFSET + 1],
        ]);
        let value = i32::from_ne_bytes([
            event[INPUT_EVENT_VALUE_OFFSET],
            event[INPUT_EVENT_VALUE_OFFSET + 1],
            event[INPUT_EVENT_VALUE_OFFSET + 2],
            event[INPUT_EVENT_VALUE_OFFSET + 3],
        ]);
        match kind {
            // Ignore key/button releases and repeats so the key-up that ends
            // a user's start/resume/confirm gesture cannot self-trigger a pause.
            EV_KEY if value == 1 => {
                activity = true;
                if code == KEY_ESC {
                    escapes += 1;
                }
            }
            EV_REL | EV_ABS => activity = true,
            // EV_SYN, EV_MSC, EV_LED, EV_SW and other non-interactive classes
            // are not physical user activity by themselves.
            _ => {}
        }
        offset += INPUT_EVENT_LEN;
    }
    if offset > 0 {
        pending.drain(..offset);
    }
    (activity, escapes)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DeviceInfo {
    event: String,
    sysfs: PathBuf,
    name: String,
}

struct SysfsLayout {
    class_input: PathBuf,
    dev_input: PathBuf,
    scan_interval: Duration,
}

impl SysfsLayout {
    fn system() -> Self {
        Self {
            class_input: PathBuf::from("/sys/class/input"),
            dev_input: PathBuf::from("/dev/input"),
            scan_interval: DEFAULT_SCAN_INTERVAL,
        }
    }
}

fn parse_bitmask(text: &str) -> Result<Vec<u64>, String> {
    let mut words = Vec::new();
    for word in text.split_whitespace() {
        let word = word.trim_start_matches("0x");
        let value = u64::from_str_radix(word, 16)
            .map_err(|error| format!("invalid bitmask {word:?}: {error}"))?;
        words.push(value);
    }
    // Kernel sysfs capability masks print high words first.
    words.reverse();
    Ok(words)
}

fn bit_is_set(words: &[u64], bit: u32) -> bool {
    let word = (bit / 64) as usize;
    let offset = bit % 64;
    words
        .get(word)
        .is_some_and(|value| (value >> offset) & 1 == 1)
}

const EXCLUDED_DEVICE_NAMES: &[&str] = &[
    "power button",
    "sleep button",
    "lid switch",
    "video bus",
    "hda ",
    "hdmi/dp",
    "accelerometer",
    "gyroscope",
    "magnetometer",
    "als ",
];

fn excluded_device_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    EXCLUDED_DEVICE_NAMES
        .iter()
        .any(|excluded| lower.contains(excluded))
}

fn inspect_device(layout: &SysfsLayout, event: &str) -> Result<Option<DeviceInfo>, String> {
    let class_path = layout.class_input.join(event);
    let sysfs = fs::canonicalize(&class_path)
        .map_err(|error| format!("{}: {error}", class_path.display()))?;
    let components: Vec<&std::ffi::OsStr> = sysfs.iter().collect();
    let is_virtual_input = components
        .windows(2)
        .any(|pair| pair[0] == "virtual" && pair[1] == "input");
    let is_uhid = components
        .windows(3)
        .any(|triple| triple[0] == "virtual" && triple[1] == "misc" && triple[2] == "uhid");
    if is_virtual_input || (components.iter().any(|component| *component == "virtual") && !is_uhid)
    {
        return Ok(None);
    }
    let device = class_path.join("device");
    let ev_path = device.join("capabilities/ev");
    let ev_text =
        fs::read_to_string(&ev_path).map_err(|error| format!("{}: {error}", ev_path.display()))?;
    let ev = parse_bitmask(&ev_text)?;
    // EV_KEY=1, EV_REL=2, EV_ABS=3. Ignore devices exposing only switches,
    // LEDs, sound or other non-interactive event classes.
    if !(bit_is_set(&ev, 1) || bit_is_set(&ev, 2) || bit_is_set(&ev, 3)) {
        return Ok(None);
    }
    let name_path = device.join("name");
    let name = fs::read_to_string(&name_path)
        .map_err(|error| format!("{}: {error}", name_path.display()))?
        .trim()
        .to_owned();
    if excluded_device_name(&name) {
        return Ok(None);
    }
    let bustype = fs::read_to_string(device.join("id/bustype"))
        .ok()
        .map(|value| value.trim().to_ascii_lowercase());
    if bustype.as_deref() == Some("0006") {
        // BUS_VIRTUAL: uinput and other kernel virtual devices.
        return Ok(None);
    }
    if is_uhid {
        let phys = fs::read_to_string(device.join("phys")).unwrap_or_default();
        if bustype.as_deref() != Some("0005") || phys.trim().is_empty() {
            return Ok(None);
        }
    }
    Ok(Some(DeviceInfo {
        event: event.to_owned(),
        sysfs,
        name,
    }))
}

fn scan_candidates(
    layout: &SysfsLayout,
    reported_failures: &mut HashSet<String>,
) -> Vec<DeviceInfo> {
    let Ok(entries) = fs::read_dir(&layout.class_input) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            name.strip_prefix("event")
                .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|ch| ch.is_ascii_digit()))
        })
        .collect();
    names.sort_by_key(|name| {
        name.strip_prefix("event")
            .and_then(|rest| rest.parse::<u32>().ok())
            .unwrap_or(u32::MAX)
    });
    names
        .into_iter()
        .filter_map(|event| match inspect_device(layout, &event) {
            Ok(info) => {
                if info.is_some() {
                    reported_failures.remove(&event);
                }
                info
            }
            Err(error) => {
                if reported_failures.insert(event.clone()) {
                    eprintln!("deskdive-input-beacon: skipping {event}: {error}");
                }
                None
            }
        })
        .collect()
}

struct Watch {
    info: DeviceInfo,
    file: File,
    pending: Vec<u8>,
}

struct BeaconServer {
    listener: UnixListener,
    layout: SysfsLayout,
    devices: BTreeMap<String, Watch>,
    clients: Vec<UnixStream>,
    tracker: Tracker,
    last_activity_report: Option<Instant>,
    activity_pending: bool,
    reported_failures: HashSet<String>,
    socket_path: PathBuf,
}

impl BeaconServer {
    fn new(
        listener: UnixListener,
        layout: SysfsLayout,
        holdoff: Duration,
        socket_path: PathBuf,
    ) -> Self {
        Self {
            listener,
            layout,
            devices: BTreeMap::new(),
            clients: Vec::new(),
            tracker: Tracker::new(holdoff),
            last_activity_report: None,
            activity_pending: false,
            reported_failures: HashSet::new(),
            socket_path,
        }
    }

    fn monitored(&self) -> u8 {
        u8::try_from(self.devices.len()).unwrap_or(u8::MAX)
    }

    fn frame(&self, event: BeaconEvent) -> [u8; FRAME_LEN] {
        BeaconFrame {
            event,
            busy: self.tracker.busy(),
            monitored: self.monitored(),
            timestamp_ns: monotonic_ns(),
        }
        .encode()
    }

    fn sync_devices(&mut self) {
        let candidates = scan_candidates(&self.layout, &mut self.reported_failures);
        let keep: BTreeMap<String, PathBuf> = candidates
            .iter()
            .map(|info| (info.event.clone(), info.sysfs.clone()))
            .collect();
        self.devices.retain(|event, watch| {
            keep.get(event)
                .is_some_and(|path| *path == watch.info.sysfs)
        });
        for info in candidates {
            if self.devices.contains_key(&info.event) {
                continue;
            }
            let path = self.layout.dev_input.join(&info.event);
            match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(&path)
            {
                Ok(file) => {
                    self.reported_failures.remove(&info.event);
                    self.devices.insert(
                        info.event.clone(),
                        Watch {
                            info,
                            file,
                            pending: Vec::new(),
                        },
                    );
                }
                Err(error) => {
                    if self.reported_failures.insert(info.event.clone()) {
                        eprintln!(
                            "deskdive-input-beacon: cannot read {} ({}): {error}",
                            path.display(),
                            info.name
                        );
                    }
                }
            }
        }
    }

    fn send_frame(stream: &mut UnixStream, frame: &[u8; FRAME_LEN]) -> io::Result<()> {
        let mut offset = 0;
        while offset < FRAME_LEN {
            match stream.write(&frame[offset..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "input beacon client closed",
                    ));
                }
                Ok(written) => offset += written,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn broadcast(&mut self, frame: [u8; FRAME_LEN]) {
        let clients = std::mem::take(&mut self.clients);
        let mut alive = Vec::with_capacity(clients.len());
        for mut client in clients {
            if Self::send_frame(&mut client, &frame).is_ok() {
                alive.push(client);
            }
        }
        self.clients = alive;
    }

    const MAX_CLIENTS: usize = 64;

    fn accept_clients(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    if self.clients.len() >= Self::MAX_CLIENTS
                        || stream.set_nonblocking(true).is_err()
                    {
                        continue;
                    }
                    let frame = self.frame(BeaconEvent::State);
                    if Self::send_frame(&mut stream, &frame).is_ok() {
                        self.clients.push(stream);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    eprintln!("deskdive-input-beacon: accept failed: {error}");
                    break;
                }
            }
        }
    }

    fn serve(&mut self, stop: &AtomicBool) -> Result<(), DesktopError> {
        let mut next_scan = Instant::now() + self.layout.scan_interval;
        loop {
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            let now = Instant::now();
            let mut timeout = next_scan
                .saturating_duration_since(now)
                .min(Duration::from_millis(100));
            if let Some(deadline) = self.tracker.deadline() {
                timeout = timeout.min(deadline.saturating_duration_since(now));
            }
            if self.activity_pending
                && let Some(at) = self.last_activity_report
            {
                timeout =
                    timeout.min((at + ACTIVITY_REPORT_INTERVAL).saturating_duration_since(now));
            }
            let timeout_ms = u32::try_from(timeout.as_millis())
                .unwrap_or(u32::MAX)
                .min(i32::MAX as u32);
            let mut pollfds = Vec::with_capacity(1 + self.devices.len() + self.clients.len());
            pollfds.push(libc::pollfd {
                fd: self.listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            let mut order: Vec<String> = Vec::with_capacity(self.devices.len());
            for (event, watch) in &self.devices {
                order.push(event.clone());
                pollfds.push(libc::pollfd {
                    fd: watch.file.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            let client_start = pollfds.len();
            let client_count = self.clients.len();
            for client in &self.clients {
                pollfds.push(libc::pollfd {
                    fd: client.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            // SAFETY: pollfds is a valid mutable slice of pollfd values.
            let result = unsafe {
                libc::poll(
                    pollfds.as_mut_ptr(),
                    pollfds.len() as libc::nfds_t,
                    timeout_ms as libc::c_int,
                )
            };
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(DesktopError::Backend(format!(
                    "input beacon poll failed: {error}"
                )));
            }
            let now = Instant::now();
            if pollfds[0].revents & libc::POLLIN != 0 {
                self.accept_clients();
            }
            let mut dead_clients = vec![false; client_count];
            for (index, dead) in dead_clients.iter_mut().enumerate() {
                let revents = pollfds[client_start + index].revents;
                if revents == 0 {
                    continue;
                }
                if revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    *dead = true;
                    continue;
                }
                if revents & libc::POLLIN != 0 {
                    let mut sink = [0u8; 64];
                    match self.clients[index].read(&mut sink) {
                        Ok(0) => *dead = true,
                        Ok(_) => {}
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Err(_) => *dead = true,
                    }
                }
            }
            if dead_clients.iter().any(|dead| *dead) {
                let mut index = 0;
                self.clients.retain(|_| {
                    let keep = index >= client_count || !dead_clients[index];
                    index += 1;
                    keep
                });
            }
            let mut any_activity = false;
            let mut escape_presses = 0usize;
            let mut dead = Vec::new();
            for (index, event) in order.iter().enumerate() {
                let revents = pollfds[index + 1].revents;
                if revents == 0 {
                    continue;
                }
                let mut remove = false;
                if let Some(watch) = self.devices.get_mut(event) {
                    if revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)
                        != 0
                    {
                        for _ in 0..64 {
                            let mut sink = [0u8; 512];
                            match watch.file.read(&mut sink) {
                                Ok(0) => break,
                                Ok(bytes) => {
                                    let (activity, escapes) =
                                        analyze_evdev_chunk(&mut watch.pending, &sink[..bytes]);
                                    any_activity |= activity;
                                    escape_presses += escapes;
                                }
                                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                                Err(error) if error.raw_os_error() == Some(libc::ENODEV) => {
                                    remove = true;
                                    break;
                                }
                                Err(_) => {
                                    remove = true;
                                    break;
                                }
                            }
                        }
                    }
                    if revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                        remove = true;
                    }
                }
                if remove {
                    dead.push(event.clone());
                }
            }
            let removed_device = !dead.is_empty();
            for event in &dead {
                self.devices.remove(event);
            }
            let mut changed = false;
            if any_activity {
                let state_changed = self.tracker.activity(now);
                let report_due = state_changed
                    || self.last_activity_report.is_none_or(|at| {
                        now.saturating_duration_since(at) >= ACTIVITY_REPORT_INTERVAL
                    });
                if report_due {
                    self.last_activity_report = Some(now);
                    self.activity_pending = false;
                    changed = true;
                } else {
                    self.activity_pending = true;
                }
            } else if self.activity_pending
                && self
                    .last_activity_report
                    .is_some_and(|at| now.saturating_duration_since(at) >= ACTIVITY_REPORT_INTERVAL)
            {
                self.last_activity_report = Some(now);
                self.activity_pending = false;
                changed = true;
            }
            if self.tracker.tick(now) {
                self.last_activity_report = None;
                self.activity_pending = false;
                changed = true;
            }
            if removed_device || now >= next_scan {
                let before = self.monitored();
                self.sync_devices();
                next_scan = now + self.layout.scan_interval;
                if removed_device || self.monitored() != before {
                    changed = true;
                }
            }
            if changed {
                let frame = self.frame(BeaconEvent::State);
                self.broadcast(frame);
            }
            for _ in 0..escape_presses.min(64) {
                let frame = self.frame(BeaconEvent::EscapePress);
                self.broadcast(frame);
            }
        }
    }
}

impl Drop for BeaconServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
    }
}

pub fn run_daemon(socket: &Path, holdoff: Duration, socket_mode: u32) -> Result<(), DesktopError> {
    if let Some(parent) = socket
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        && !parent.exists()
    {
        fs::DirBuilder::new()
            .mode(0o755)
            .recursive(true)
            .create(parent)
            .map_err(|error| {
                unavailable(format!(
                    "cannot create input beacon directory {}: {error}",
                    parent.display()
                ))
            })?;
    }
    if socket.exists() {
        match UnixStream::connect(socket) {
            Ok(_) => {
                return Err(unavailable(format!(
                    "an input beacon is already running at {}",
                    socket.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                let _ = fs::remove_file(socket);
            }
            Err(error) => {
                return Err(unavailable(format!(
                    "cannot check existing input beacon socket {}: {error}",
                    socket.display()
                )));
            }
        }
    }
    let listener = UnixListener::bind(socket).map_err(|error| {
        unavailable(format!(
            "cannot bind input beacon socket {}: {error}",
            socket.display()
        ))
    })?;
    listener.set_nonblocking(true).map_err(|error| {
        unavailable(format!(
            "cannot configure input beacon socket {}: {error}",
            socket.display()
        ))
    })?;
    fs::set_permissions(socket, fs::Permissions::from_mode(socket_mode)).map_err(|error| {
        unavailable(format!(
            "cannot set permissions on input beacon socket {}: {error}",
            socket.display()
        ))
    })?;
    let layout = SysfsLayout::system();
    let mut server = BeaconServer::new(listener, layout, holdoff, socket.to_path_buf());
    server.sync_devices();
    STOP.store(false, Ordering::SeqCst);
    install_stop_handlers()?;
    if server.devices.is_empty() {
        eprintln!(
            "deskdive-input-beacon: no physical input devices are readable; check permission to /dev/input/event*"
        );
    }
    server.serve(&STOP)
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn signal_stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_stop_handlers() -> Result<(), DesktopError> {
    // SAFETY: signal_stop only stores to an atomic, which is async-signal-safe.
    unsafe {
        if libc::signal(
            libc::SIGTERM,
            signal_stop as *const () as libc::sighandler_t,
        ) == libc::SIG_ERR
            || libc::signal(libc::SIGINT, signal_stop as *const () as libc::sighandler_t)
                == libc::SIG_ERR
        {
            return Err(unavailable(format!(
                "cannot install input beacon signal handler: {}",
                io::Error::last_os_error()
            )));
        }
    }
    Ok(())
}

fn usage() -> &'static str {
    "Usage: deskdive-input-beacon [OPTIONS]\n\n\
     Options:\n\
       --socket <PATH>         Unix socket path (default: $XDG_RUNTIME_DIR/deskdive/beacon.sock or /run/deskdive/beacon.sock)\n\
       --holdoff-ms <MS>       Busy holdoff in milliseconds (default: 1500)\n\
       --socket-mode <OCTAL>   Socket permissions mode (default: 0600)\n\
       --version               Print version\n\
       --help                  Print this help\n"
}

pub fn run_daemon_cli(args: impl IntoIterator<Item = String>) -> Result<(), String> {
    let mut args = args.into_iter();
    let mut socket: Option<PathBuf> = None;
    let mut holdoff_ms = DEFAULT_HOLDOFF_MS;
    let mut socket_mode = DEFAULT_SOCKET_MODE;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                print!("{}", usage());
                return Ok(());
            }
            "--version" => {
                println!("deskdive-input-beacon {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--socket" => {
                socket = Some(PathBuf::from(
                    args.next().ok_or("--socket requires a path")?,
                ));
            }
            "--holdoff-ms" => {
                holdoff_ms = args
                    .next()
                    .ok_or("--holdoff-ms requires a value")?
                    .parse()
                    .map_err(|_| "--holdoff-ms must be a non-negative integer")?;
            }
            "--socket-mode" => {
                let value = args.next().ok_or("--socket-mode requires a value")?;
                socket_mode = u32::from_str_radix(value.trim_start_matches("0o"), 8)
                    .map_err(|_| "--socket-mode must be an octal mode such as 0600")?;
                if socket_mode > 0o777 {
                    return Err("--socket-mode must be within 0000..0777".into());
                }
            }
            other => return Err(format!("unknown argument {other:?}\n\n{}", usage())),
        }
    }
    let socket = socket.unwrap_or_else(default_socket_path);
    run_daemon(&socket, Duration::from_millis(holdoff_ms), socket_mode)
        .map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------
// Installation helpers used by `deskdive register --input-beacon`.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallMode {
    System,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallReport {
    pub mode: InstallMode,
    pub binary_path: PathBuf,
    pub unit_path: PathBuf,
    pub socket_path: PathBuf,
    pub warning: Option<String>,
}

pub fn system_unit_content(binary_path: &str, socket_path: &str, holdoff_ms: u64) -> String {
    format!(
        "[Unit]\n\
Description=DeskDive physical input safety beacon\n\
Documentation=https://github.com/lymvista/DeskDive\n\
After=local-fs.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={binary_path} --socket {socket_path} --holdoff-ms {holdoff_ms} --socket-mode 0666\n\
DynamicUser=yes\n\
RuntimeDirectory=deskdive\n\
RuntimeDirectoryMode=0755\n\
SupplementaryGroups=input\n\
CapabilityBoundingSet=\n\
NoNewPrivileges=yes\n\
PrivateNetwork=yes\n\
PrivateTmp=yes\n\
ProtectSystem=strict\n\
ProtectHome=yes\n\
ProtectKernelTunables=yes\n\
ProtectKernelModules=yes\n\
ProtectControlGroups=yes\n\
DevicePolicy=closed\n\
DeviceAllow=char-input r\n\
LockPersonality=yes\n\
MemoryDenyWriteExecute=yes\n\
RestrictNamespaces=yes\n\
RestrictAddressFamilies=AF_UNIX\n\
SystemCallFilter=@system-service\n\
SystemCallErrorNumber=EPERM\n\
Restart=on-failure\n\
RestartSec=2\n\
\n\
[Install]\n\
WantedBy=multi-user.target\n"
    )
}

pub fn user_unit_content(holdoff_ms: u64) -> String {
    format!(
        "[Unit]\n\
Description=DeskDive physical input safety beacon (user)\n\
After=default.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart=%h/{USER_BINARY_REL} --socket %t/deskdive/beacon.sock --holdoff-ms {holdoff_ms} --socket-mode 0600\n\
RuntimeDirectory=deskdive\n\
RuntimeDirectoryMode=0700\n\
Restart=on-failure\n\
RestartSec=2\n\
NoNewPrivileges=yes\n\
RestrictAddressFamilies=AF_UNIX\n\
SystemCallFilter=@system-service\n\
SystemCallErrorNumber=EPERM\n\
\n\
[Install]\n\
WantedBy=default.target\n"
    )
}

fn current_beacon_source() -> Result<PathBuf, DesktopError> {
    let exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|error| unavailable(format!("cannot locate the DeskDive executable: {error}")))?;
    let dir = exe
        .parent()
        .ok_or_else(|| unavailable("DeskDive executable has no parent directory"))?;
    let source = dir.join(format!(
        "{BEACON_BINARY_NAME}{}",
        std::env::consts::EXE_SUFFIX
    ));
    if !source.is_file() {
        return Err(unavailable(format!(
            "{} not found next to {}; build/install deskdive-input-beacon alongside deskdive",
            source.display(),
            exe.display()
        )));
    }
    Ok(source)
}

fn fixed_tool(name: &str) -> Result<OsString, DesktopError> {
    for dir in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        let path = Path::new(dir).join(name);
        if path.is_file() {
            return Ok(path.into_os_string());
        }
    }
    Err(unavailable(format!(
        "required system command {name} was not found in /usr/bin or /bin"
    )))
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

fn run_privileged(args: &[OsString], stdin: Option<&[u8]>) -> Result<(), DesktopError> {
    let Some((program, rest)) = args.split_first() else {
        return Err(unavailable("empty privileged command"));
    };
    let mut command = if is_root() {
        let mut command = Command::new(program);
        command.args(rest);
        command
    } else {
        let sudo = fixed_tool("sudo").or_else(|_| {
            find_in_path("sudo")
                .map(PathBuf::into_os_string)
                .ok_or_else(|| unavailable("installing the input beacon needs sudo or root"))
        })?;
        let mut command = Command::new(sudo);
        command.arg("--").arg(program).args(rest);
        command
    };
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    command.stdout(Stdio::null());
    command.stderr(Stdio::inherit());
    let mut child = command.spawn().map_err(|error| {
        unavailable(format!(
            "cannot run privileged installer command {}: {error}",
            program.to_string_lossy()
        ))
    })?;
    if let Some(bytes) = stdin
        && let Some(mut pipe) = child.stdin.take()
        && let Err(error) = pipe.write_all(bytes)
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err(unavailable(format!(
            "cannot send unit file to privileged installer: {error}"
        )));
    }
    let status = child
        .wait()
        .map_err(|error| unavailable(format!("privileged installer failed: {error}")))?;
    if !status.success() {
        return Err(unavailable(format!(
            "privileged installer command failed with {status}"
        )));
    }
    Ok(())
}

fn install_system(source: &Path) -> Result<InstallReport, DesktopError> {
    let install = fixed_tool("install")?;
    let tee = fixed_tool("tee")?;
    let chmod = fixed_tool("chmod")?;
    let systemctl = fixed_tool("systemctl")?;
    let source_str = source
        .to_str()
        .ok_or_else(|| unavailable("deskdive-input-beacon path is not valid UTF-8"))?
        .to_owned();
    let unit = system_unit_content(SYSTEM_BINARY_PATH, SYSTEM_SOCKET_PATH, DEFAULT_HOLDOFF_MS);
    println!("Installing input beacon system service (sudo may ask for your password)...");
    run_privileged(
        &[
            install,
            OsString::from("-D"),
            OsString::from("-m"),
            OsString::from("0755"),
            OsString::from(source_str),
            OsString::from(SYSTEM_BINARY_PATH),
        ],
        None,
    )?;
    run_privileged(
        &[tee, OsString::from(SYSTEM_UNIT_PATH)],
        Some(unit.as_bytes()),
    )?;
    run_privileged(
        &[
            chmod,
            OsString::from("0644"),
            OsString::from(SYSTEM_UNIT_PATH),
        ],
        None,
    )?;
    run_privileged(&[systemctl.clone(), OsString::from("daemon-reload")], None)?;
    run_privileged(
        &[
            systemctl.clone(),
            OsString::from("enable"),
            OsString::from(SYSTEM_UNIT_NAME),
        ],
        None,
    )?;
    run_privileged(
        &[
            systemctl,
            OsString::from("restart"),
            OsString::from(SYSTEM_UNIT_NAME),
        ],
        None,
    )?;
    Ok(InstallReport {
        mode: InstallMode::System,
        binary_path: PathBuf::from(SYSTEM_BINARY_PATH),
        unit_path: PathBuf::from(SYSTEM_UNIT_PATH),
        socket_path: PathBuf::from(SYSTEM_SOCKET_PATH),
        warning: None,
    })
}

fn install_user(source: &Path) -> Result<InstallReport, DesktopError> {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| unavailable("HOME is unset; cannot install the user input beacon"))?;
    let binary_path = home.join(USER_BINARY_REL);
    if let Some(parent) = binary_path.parent() {
        fs::DirBuilder::new()
            .mode(0o755)
            .recursive(true)
            .create(parent)
            .map_err(|error| {
                unavailable(format!(
                    "cannot create input beacon directory {}: {error}",
                    parent.display()
                ))
            })?;
    }
    let temp_path =
        binary_path.with_file_name(format!(".{BEACON_BINARY_NAME}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&temp_path);
    let install_error = |error: io::Error| {
        let _ = fs::remove_file(&temp_path);
        unavailable(format!(
            "cannot install {} at {}: {error}",
            source.display(),
            binary_path.display()
        ))
    };
    fs::copy(source, &temp_path).map_err(install_error)?;
    fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o755)).map_err(install_error)?;
    fs::rename(&temp_path, &binary_path).map_err(install_error)?;
    let unit_path = home.join(USER_UNIT_REL);
    if let Some(parent) = unit_path.parent() {
        fs::DirBuilder::new()
            .mode(0o755)
            .recursive(true)
            .create(parent)
            .map_err(|error| {
                unavailable(format!(
                    "cannot create user systemd directory {}: {error}",
                    parent.display()
                ))
            })?;
    }
    fs::write(&unit_path, user_unit_content(DEFAULT_HOLDOFF_MS)).map_err(|error| {
        unavailable(format!(
            "cannot write user service unit {}: {error}",
            unit_path.display()
        ))
    })?;
    let _ = fs::set_permissions(&unit_path, fs::Permissions::from_mode(0o644));
    let socket_path = user_socket_path(std::env::var_os("XDG_RUNTIME_DIR").as_deref())
        .unwrap_or_else(|| PathBuf::from("$XDG_RUNTIME_DIR/deskdive/beacon.sock"));
    let warning = match find_in_path("systemctl") {
        Some(systemctl) => {
            let mut failure = None;
            for args in [
                vec!["--user", "daemon-reload"],
                vec!["--user", "enable", "deskdive-input-beacon.service"],
                vec!["--user", "restart", "deskdive-input-beacon.service"],
            ] {
                match Command::new(&systemctl)
                    .args(&args)
                    .stdin(Stdio::null())
                    .output()
                {
                    Ok(output) if output.status.success() => {}
                    Ok(output) => {
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        failure = Some(format!(
                            "systemctl {} failed: {}",
                            args.join(" "),
                            if stderr.trim().is_empty() {
                                output.status.to_string()
                            } else {
                                stderr.trim().to_owned()
                            }
                        ));
                        break;
                    }
                    Err(error) => {
                        failure = Some(format!("cannot run systemctl {}: {error}", args.join(" ")));
                        break;
                    }
                }
            }
            failure.map(|error| {
                format!(
                    "user service files installed, but starting the service failed ({error}); run `systemctl --user daemon-reload && systemctl --user enable {USER_UNIT_NAME} && systemctl --user restart {USER_UNIT_NAME}`"
                )
            })
        }
        None => Some(format!(
            "user service files installed, but systemctl was not found; run `systemctl --user daemon-reload && systemctl --user enable {USER_UNIT_NAME} && systemctl --user restart {USER_UNIT_NAME}`"
        )),
    };
    Ok(InstallReport {
        mode: InstallMode::User,
        binary_path,
        unit_path,
        socket_path,
        warning,
    })
}

pub fn install(mode: InstallMode) -> Result<InstallReport, DesktopError> {
    let source = current_beacon_source()?;
    match mode {
        InstallMode::System => install_system(&source),
        InstallMode::User => install_user(&source),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    fn fake_layout() -> (TempDir, SysfsLayout) {
        let dir = tempfile::tempdir().unwrap();
        let class_input = dir.path().join("class/input");
        let dev_input = dir.path().join("dev/input");
        fs::create_dir_all(&class_input).unwrap();
        fs::create_dir_all(&dev_input).unwrap();
        (
            dir,
            SysfsLayout {
                class_input,
                dev_input,
                scan_interval: Duration::from_millis(50),
            },
        )
    }

    fn add_event(layout: &SysfsLayout, event: &str, virtual_path: bool, ev: &str, name: &str) {
        let base = if virtual_path {
            layout
                .class_input
                .parent()
                .unwrap()
                .join(format!("devices/virtual/input/input{}", &event[5..]))
        } else {
            layout
                .class_input
                .parent()
                .unwrap()
                .join(format!("devices/pci0000:00/usb/input/input{}", &event[5..]))
        };
        let event_dir = base.join(event);
        fs::create_dir_all(event_dir.join("device/capabilities")).unwrap();
        fs::write(event_dir.join("device/capabilities/ev"), ev).unwrap();
        fs::write(event_dir.join("device/name"), format!("{name}\n")).unwrap();
        symlink(&event_dir, layout.class_input.join(event)).unwrap();
    }

    fn add_uhid_event(
        layout: &SysfsLayout,
        event: &str,
        bustype: &str,
        phys: &str,
        ev: &str,
        name: &str,
    ) {
        let base = layout.class_input.parent().unwrap().join(format!(
            "devices/virtual/misc/uhid/0005:0001:0002/input/input{}",
            &event[5..]
        ));
        let event_dir = base.join(event);
        fs::create_dir_all(event_dir.join("device/capabilities")).unwrap();
        fs::create_dir_all(event_dir.join("device/id")).unwrap();
        fs::write(event_dir.join("device/capabilities/ev"), ev).unwrap();
        fs::write(
            event_dir.join("device/name"),
            format!(
                "{name}
"
            ),
        )
        .unwrap();
        fs::write(
            event_dir.join("device/id/bustype"),
            format!(
                "{bustype}
"
            ),
        )
        .unwrap();
        fs::write(
            event_dir.join("device/phys"),
            format!(
                "{phys}
"
            ),
        )
        .unwrap();
        symlink(&event_dir, layout.class_input.join(event)).unwrap();
    }

    #[test]
    fn frame_round_trip_and_validation() {
        let frame = BeaconFrame {
            event: BeaconEvent::State,
            busy: true,
            monitored: 3,
            timestamp_ns: 0x0102030405060708,
        };
        let bytes = frame.encode();
        assert_eq!(BeaconFrame::decode(&bytes).unwrap(), frame);
        let mut bad = bytes;
        bad[0] = b'X';
        assert!(BeaconFrame::decode(&bad).is_err());
        let mut bad = bytes;
        bad[4] = 99;
        assert!(BeaconFrame::decode(&bad).is_err());
        let mut bad = bytes;
        bad[6] = 2;
        assert!(BeaconFrame::decode(&bad).is_err());
        let future = BeaconFrame {
            event: BeaconEvent::Other(42),
            busy: false,
            monitored: 1,
            timestamp_ns: 9,
        };
        assert_eq!(BeaconFrame::decode(&future.encode()).unwrap(), future);
    }

    #[test]
    fn bitmask_words_and_bit_testing() {
        // High word first, as sysfs prints multi-word capabilities.
        let words = parse_bitmask("1 2").unwrap();
        assert_eq!(words, vec![2, 1]);
        assert!(bit_is_set(&words, 1));
        assert!(bit_is_set(&words, 64));
        assert!(!bit_is_set(&words, 2));
    }

    #[test]
    fn physical_filter_excludes_virtual_and_non_interactive_devices() {
        let (_dir, layout) = fake_layout();
        add_event(&layout, "event0", false, "4", "Logitech Mouse");
        add_event(&layout, "event1", false, "2", "AT Keyboard");
        add_event(&layout, "event2", true, "2", "uinput Keyboard");
        add_event(&layout, "event3", false, "2", "Power Button");
        add_event(&layout, "event4", false, "20", "Lid Switch");
        add_event(&layout, "event5", false, "8", "Wacom Touchpad");
        add_event(&layout, "event6", false, "8", "Accelerometer");
        add_uhid_event(
            &layout,
            "event7",
            "0005",
            "usb-0000:00:14.0-1/input0",
            "2",
            "MX Keyboard",
        );
        add_uhid_event(&layout, "event8", "0005", "", "2", "Broken Bluetooth");
        add_uhid_event(&layout, "event9", "0006", "usb-x", "2", "Virtual uhid");
        let events: Vec<String> = scan_candidates(&layout, &mut HashSet::new())
            .into_iter()
            .map(|info| info.event)
            .collect();
        assert_eq!(events, vec!["event0", "event1", "event5", "event7"]);
    }

    #[test]
    fn tracker_edges_and_holdoff() {
        let base = Instant::now();
        let mut tracker = Tracker::new(Duration::from_millis(1500));
        assert!(!tracker.busy());
        assert!(tracker.activity(base));
        assert!(tracker.busy());
        assert!(!tracker.activity(base + Duration::from_millis(500)));
        assert!(!tracker.tick(base + Duration::from_millis(1499)));
        assert!(tracker.tick(base + Duration::from_millis(2000)));
        assert!(!tracker.busy());
        assert!(tracker.activity(base + Duration::from_secs(3)));
        assert!(tracker.tick(base + Duration::from_secs(5)));
        assert!(!tracker.busy());
    }

    fn evdev_event(kind: u16, code: u16, value: i32) -> Vec<u8> {
        let mut bytes = vec![0u8; INPUT_EVENT_LEN];
        bytes[INPUT_EVENT_TYPE_OFFSET..INPUT_EVENT_CODE_OFFSET]
            .copy_from_slice(&kind.to_ne_bytes());
        bytes[INPUT_EVENT_CODE_OFFSET..INPUT_EVENT_VALUE_OFFSET]
            .copy_from_slice(&code.to_ne_bytes());
        bytes[INPUT_EVENT_VALUE_OFFSET..INPUT_EVENT_VALUE_OFFSET + 4]
            .copy_from_slice(&value.to_ne_bytes());
        bytes
    }

    #[test]
    fn evdev_parser_detects_only_escape_presses_across_chunks() {
        let a_down = evdev_event(EV_KEY, 30, 1);
        let esc_down = evdev_event(EV_KEY, KEY_ESC, 1);
        let esc_repeat = evdev_event(EV_KEY, KEY_ESC, 2);
        let esc_up = evdev_event(EV_KEY, KEY_ESC, 0);
        let mut pending = Vec::new();
        let (activity, escapes) = analyze_evdev_chunk(&mut pending, &a_down);
        assert!(activity);
        assert_eq!(escapes, 0);

        let mut bytes = Vec::new();
        bytes.extend_from_slice(&esc_down);
        bytes.extend_from_slice(&esc_repeat);
        bytes.extend_from_slice(&esc_up);
        let (activity, escapes) = analyze_evdev_chunk(&mut pending, &bytes[..INPUT_EVENT_LEN / 2]);
        assert!(!activity);
        assert_eq!(escapes, 0);
        let (activity, escapes) = analyze_evdev_chunk(&mut pending, &bytes[INPUT_EVENT_LEN / 2..]);
        assert!(activity);
        assert_eq!(escapes, 1);
        assert!(pending.is_empty());

        let two = [esc_down.clone(), esc_down].concat();
        let (activity, escapes) = analyze_evdev_chunk(&mut pending, &two);
        assert!(activity);
        assert_eq!(escapes, 2);
    }

    #[test]
    fn probe_reads_a_snapshot_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("beacon.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let frame = BeaconFrame {
            event: BeaconEvent::State,
            busy: false,
            monitored: 2,
            timestamp_ns: 42,
        };
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let bytes = frame.encode();
            stream.write_all(&bytes).unwrap();
        });
        let snapshot = probe_at(&path, Duration::from_millis(500)).unwrap();
        thread.join().unwrap();
        assert!(!snapshot.busy);
        assert_eq!(snapshot.monitored, 2);
        assert_eq!(snapshot.timestamp_ns, 42);
        assert_eq!(snapshot.path, path);
    }

    #[test]
    fn unit_files_request_least_privilege() {
        let system = system_unit_content(SYSTEM_BINARY_PATH, SYSTEM_SOCKET_PATH, 1500);
        assert!(system.contains("DynamicUser=yes\n"));
        assert!(system.contains("SupplementaryGroups=input\n"));
        assert!(system.contains("CapabilityBoundingSet=\n"));
        assert!(!system.contains("CAP_DAC_READ_SEARCH"));
        assert!(!system.contains("AmbientCapabilities"));
        assert!(system.contains("DevicePolicy=closed\n"));
        assert!(system.contains("DeviceAllow=char-input r\n"));
        assert!(system.contains("NoNewPrivileges=yes\n"));
        assert!(system.contains("ExecStart=/usr/local/libexec/deskdive-input-beacon --socket /run/deskdive/beacon.sock --holdoff-ms 1500 --socket-mode 0666\n"));
        let user = user_unit_content(1500);
        assert!(user.contains("ExecStart=%h/.local/libexec/deskdive-input-beacon --socket %t/deskdive/beacon.sock --holdoff-ms 1500 --socket-mode 0600\n"));
        assert!(!user.contains("DynamicUser"));
        assert!(!user.contains("AmbientCapabilities"));
    }

    #[test]
    fn daemon_serve_sends_a_snapshot_and_cleans_up_on_stop() {
        let dir = tempfile::tempdir().unwrap();
        let class_input = dir.path().join("class/input");
        fs::create_dir_all(&class_input).unwrap();
        let socket_path = dir.path().join("beacon.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let layout = SysfsLayout {
            class_input,
            dev_input: dir.path().join("dev/input"),
            scan_interval: Duration::from_millis(20),
        };
        let mut server = BeaconServer::new(
            listener,
            layout,
            Duration::from_millis(100),
            socket_path.clone(),
        );
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let handle = std::thread::spawn(move || server.serve(&thread_stop));
        let snapshot = probe_at(&socket_path, Duration::from_millis(500)).unwrap();
        assert!(!snapshot.busy);
        assert_eq!(snapshot.monitored, 0);
        stop.store(true, Ordering::SeqCst);
        handle.join().unwrap().unwrap();
        assert!(
            !socket_path.exists(),
            "beacon socket must be removed on stop"
        );
    }

    #[test]
    fn daemon_serve_reports_busy_on_physical_activity() {
        let dir = tempfile::tempdir().unwrap();
        let class_input = dir.path().join("class/input");
        fs::create_dir_all(&class_input).unwrap();
        let socket_path = dir.path().join("beacon.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let layout = SysfsLayout {
            class_input,
            dev_input: dir.path().join("dev/input"),
            scan_interval: Duration::from_secs(60),
        };
        let mut server = BeaconServer::new(
            listener,
            layout,
            Duration::from_secs(2),
            socket_path.clone(),
        );
        let (mut writer, reader) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let fd: std::os::fd::OwnedFd = reader.into();
        let file = File::from(fd);
        server.devices.insert(
            "event0".into(),
            Watch {
                info: DeviceInfo {
                    event: "event0".into(),
                    sysfs: dir.path().join("fake-sysfs"),
                    name: "Test Keyboard".into(),
                },
                file,
                pending: Vec::new(),
            },
        );
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let handle = std::thread::spawn(move || server.serve(&thread_stop));
        let mut client = UnixStream::connect(&socket_path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut read_frame = || {
            let mut bytes = [0u8; FRAME_LEN];
            client.read_exact(&mut bytes).unwrap();
            BeaconFrame::decode(&bytes).unwrap()
        };
        let snapshot = read_frame();
        assert_eq!(snapshot.event, BeaconEvent::State);
        assert!(!snapshot.busy);
        assert_eq!(snapshot.monitored, 1);

        writer.write_all(&evdev_event(EV_KEY, 30, 1)).unwrap();
        let busy = read_frame();
        assert_eq!(busy.event, BeaconEvent::State);
        assert!(busy.busy);

        // A release does not count, but another press while BUSY produces a
        // fresh rate-limited state frame instead of being swallowed.
        writer.write_all(&evdev_event(EV_KEY, 30, 0)).unwrap();
        writer.write_all(&evdev_event(EV_KEY, 31, 1)).unwrap();
        let busy_again = read_frame();
        assert_eq!(busy_again.event, BeaconEvent::State);
        assert!(busy_again.busy);

        stop.store(true, Ordering::SeqCst);
        handle.join().unwrap().unwrap();
        assert!(!socket_path.exists());
    }

    #[test]
    fn candidate_paths_prefer_the_user_runtime_socket() {
        let user = user_socket_path(Some(std::ffi::OsStr::new("/run/user/1000"))).unwrap();
        assert_eq!(user, PathBuf::from("/run/user/1000/deskdive/beacon.sock"));
        assert!(user_socket_path(None).is_none());
        assert!(user_socket_path(Some(std::ffi::OsStr::new(""))).is_none());
    }
}
