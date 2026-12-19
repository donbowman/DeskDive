//! KDE Plasma Wayland input injection through org_kde_kwin_fake_input.
//!
//! KWin only advertises this privileged global to executables named in a
//! desktop entry carrying X-KDE-Wayland-Interfaces=org_kde_kwin_fake_input.
//! The interface must be authenticated before pointer or keyboard events are
//! accepted. Pointer positions are absolute in the compositor's logical
//! workspace; keyboard input uses Linux keycodes translated from the active
//! XKB keymap advertised by the compositor's wl_seat.

use std::collections::HashMap;
use std::ffi::CStr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop,
    protocol::{wl_callback, wl_keyboard, wl_registry, wl_seat},
};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input::{
    self, OrgKdeKwinFakeInput,
};

use super::*;

const INTERFACE: &str = "org_kde_kwin_fake_input";
const IO_TIMEOUT: Duration = Duration::from_secs(1);
const KEYSYM_SHIFT_L: u32 = 0xffe1;
const KEYSYM_SHIFT_R: u32 = 0xffe2;
const KEYSYM_CONTROL_L: u32 = 0xffe3;
const KEYSYM_ISO_LEVEL3_SHIFT: u32 = 0xfe03;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ModifiersState {
    depressed: u32,
    latched: u32,
    locked: u32,
    group: u32,
}

struct XkbKeymap {
    handle: &'static xkbcommon_dl::XkbCommon,
    context: *mut xkbcommon_dl::xkb_context,
    keymap: *mut xkbcommon_dl::xkb_keymap,
    state: *mut xkbcommon_dl::xkb_state,
    query_state: *mut xkbcommon_dl::xkb_state,
    modifiers: ModifiersState,
    shift_mask: u32,
    altgr_mask: u32,
    shift_code: Option<u32>,
    altgr_code: Option<u32>,
}

// SAFETY: the keymap and its states are only accessed while KWinInput's Mutex
// is held, and xkb common query functions do not mutate the compiled keymap.
unsafe impl Send for XkbKeymap {}

impl XkbKeymap {
    fn parse(bytes: &[u8], modifiers: ModifiersState) -> Option<Self> {
        let handle = xkbcommon_dl::xkbcommon_option()?;
        let text = CStr::from_bytes_until_nul(bytes).ok()?;
        // SAFETY: the loaded library handle is process-global and these calls
        // allocate a context and compile the NUL-terminated keymap string.
        let context = unsafe {
            (handle.xkb_context_new)(xkbcommon_dl::xkb_context_flags::XKB_CONTEXT_NO_FLAGS)
        };
        if context.is_null() {
            return None;
        }
        // SAFETY: context is valid and text is a NUL-terminated keymap string.
        let keymap = unsafe {
            (handle.xkb_keymap_new_from_string)(
                context,
                text.as_ptr(),
                xkbcommon_dl::xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
                xkbcommon_dl::xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
            )
        };
        if keymap.is_null() {
            // SAFETY: context is valid and was not stored.
            unsafe { (handle.xkb_context_unref)(context) };
            return None;
        }
        // SAFETY: keymap is valid for the lifetime of the new states.
        let state = unsafe { (handle.xkb_state_new)(keymap) };
        let query_state = unsafe { (handle.xkb_state_new)(keymap) };
        if state.is_null() || query_state.is_null() {
            // SAFETY: each pointer was created above and is not used again.
            unsafe {
                if !state.is_null() {
                    (handle.xkb_state_unref)(state);
                }
                if !query_state.is_null() {
                    (handle.xkb_state_unref)(query_state);
                }
                (handle.xkb_keymap_unref)(keymap);
                (handle.xkb_context_unref)(context);
            }
            return None;
        }
        let mut keymap = Self {
            handle,
            context,
            keymap,
            state,
            query_state,
            modifiers,
            shift_mask: 0,
            altgr_mask: 0,
            shift_code: None,
            altgr_code: None,
        };
        keymap.shift_mask = keymap.mod_mask(b"Shift\0");
        keymap.altgr_mask = keymap.mod_mask(b"Mod5\0");
        keymap.shift_code = keymap
            .find_raw_keycode(&[KEYSYM_SHIFT_L])
            .or_else(|| keymap.find_raw_keycode(&[KEYSYM_SHIFT_R]));
        keymap.altgr_code = keymap.find_raw_keycode(&[KEYSYM_ISO_LEVEL3_SHIFT]);
        keymap.apply_modifiers();
        Some(keymap)
    }

    fn mod_mask(&self, name: &[u8]) -> u32 {
        // SAFETY: keymap and the NUL-terminated modifier name are valid.
        let index =
            unsafe { (self.handle.xkb_keymap_mod_get_index)(self.keymap, name.as_ptr().cast()) };
        if index == u32::MAX || index >= 32 {
            0
        } else {
            1 << index
        }
    }

    fn apply_modifiers(&self) {
        // SAFETY: both states and the keymap are valid.
        unsafe {
            (self.handle.xkb_state_update_mask)(
                self.state,
                self.modifiers.depressed,
                self.modifiers.latched,
                self.modifiers.locked,
                0,
                0,
                self.modifiers.group,
            );
        }
    }

    fn update_modifiers(&mut self, modifiers: ModifiersState) {
        self.modifiers = modifiers;
        self.apply_modifiers();
    }

    /// Find a keysym in this keymap that produces `ch`. Several common letters
    /// (Turkish ı ğ ş İ Ğ Ş, many Latin-2 letters) use legacy keysyms such as
    /// `idotless` (0x2b9) rather than the Unicode keysym `0x0100_0000 | ch`,
    /// so a direct lookup misses keys that exist on the active layout.
    fn keysym_for_char(&self, ch: char) -> Option<u32> {
        let wanted = ch as u32;
        // SAFETY: keymap is valid for the lifetime of Self.
        let min = unsafe { (self.handle.xkb_keymap_min_keycode)(self.keymap) };
        // SAFETY: keymap is valid.
        let max = unsafe { (self.handle.xkb_keymap_max_keycode)(self.keymap) };
        for keycode in min..=max {
            // SAFETY: keymap is valid.
            let layouts =
                unsafe { (self.handle.xkb_keymap_num_layouts_for_key)(self.keymap, keycode) };
            for layout in 0..layouts {
                // SAFETY: keymap is valid.
                let levels = unsafe {
                    (self.handle.xkb_keymap_num_levels_for_key)(self.keymap, keycode, layout)
                };
                for level in 0..levels {
                    let mut syms: *const xkbcommon_dl::xkb_keysym_t = std::ptr::null();
                    // SAFETY: keymap is valid and syms is a valid out pointer.
                    let count = unsafe {
                        (self.handle.xkb_keymap_key_get_syms_by_level)(
                            self.keymap,
                            keycode,
                            layout,
                            level,
                            &mut syms,
                        )
                    };
                    if count <= 0 || syms.is_null() {
                        continue;
                    }
                    // SAFETY: libxkbcommon returned count keysyms at syms.
                    let list = unsafe { std::slice::from_raw_parts(syms, count as usize) };
                    for &sym in list {
                        // SAFETY: pure conversion function from libxkbcommon.
                        if unsafe { (self.handle.xkb_keysym_to_utf32)(sym) } == wanted {
                            return Some(sym);
                        }
                    }
                }
            }
        }
        None
    }

    fn find_raw_keycode(&self, wanted: &[u32]) -> Option<u32> {
        // SAFETY: keymap is valid for the lifetime of Self.
        let min = unsafe { (self.handle.xkb_keymap_min_keycode)(self.keymap) };
        // SAFETY: keymap is valid.
        let max = unsafe { (self.handle.xkb_keymap_max_keycode)(self.keymap) };
        for keycode in min..=max {
            if keycode < 8 {
                continue;
            }
            // SAFETY: keymap is valid.
            let layouts =
                unsafe { (self.handle.xkb_keymap_num_layouts_for_key)(self.keymap, keycode) };
            for layout in 0..layouts {
                // SAFETY: keymap is valid.
                let levels = unsafe {
                    (self.handle.xkb_keymap_num_levels_for_key)(self.keymap, keycode, layout)
                };
                for level in 0..levels {
                    let mut syms: *const xkbcommon_dl::xkb_keysym_t = std::ptr::null();
                    // SAFETY: keymap is valid and syms is a valid out pointer.
                    let count = unsafe {
                        (self.handle.xkb_keymap_key_get_syms_by_level)(
                            self.keymap,
                            keycode,
                            layout,
                            level,
                            &mut syms,
                        )
                    };
                    if count <= 0 || syms.is_null() {
                        continue;
                    }
                    // SAFETY: libxkbcommon returned count keysyms at syms.
                    let list = unsafe { std::slice::from_raw_parts(syms, count as usize) };
                    if list.iter().any(|sym| wanted.contains(sym)) {
                        return Some(keycode - 8);
                    }
                }
            }
        }
        None
    }

    fn candidate_modifiers(&self) -> Vec<(u32, Vec<u32>)> {
        let mut candidates = vec![(0, Vec::new())];
        match (
            self.shift_mask,
            self.shift_code,
            self.altgr_mask,
            self.altgr_code,
        ) {
            (shift_mask, Some(shift), altgr_mask, Some(altgr))
                if shift_mask != 0 && altgr_mask != 0 =>
            {
                candidates.push((shift_mask, vec![shift]));
                candidates.push((altgr_mask, vec![altgr]));
                candidates.push((shift_mask | altgr_mask, vec![shift, altgr]));
            }
            (shift_mask, Some(shift), _, _) if shift_mask != 0 => {
                candidates.push((shift_mask, vec![shift]));
            }
            (_, _, altgr_mask, Some(altgr)) if altgr_mask != 0 => {
                candidates.push((altgr_mask, vec![altgr]));
            }
            _ => {}
        }
        candidates
    }

    /// Resolve a keysym against the active XKB layout and modifier state,
    /// returning the evdev keycode and any modifier keycodes needed to emit it.
    fn resolve(&self, keysym: u32) -> Option<KeyStroke> {
        // SAFETY: keymap is valid for the lifetime of Self.
        let min = unsafe { (self.handle.xkb_keymap_min_keycode)(self.keymap) };
        // SAFETY: keymap is valid.
        let max = unsafe { (self.handle.xkb_keymap_max_keycode)(self.keymap) };
        for (mask, modifiers) in self.candidate_modifiers() {
            // SAFETY: query_state is valid and the masks belong to this keymap.
            unsafe {
                // Resolve against the requested chord modifiers, not the
                // compositor's depressed mask: pressing Shift as part of a
                // chord makes KWin report shift depressed before the next key
                // is resolved, which would otherwise hide the unshifted keysym.
                (self.handle.xkb_state_update_mask)(
                    self.query_state,
                    mask,
                    self.modifiers.latched,
                    self.modifiers.locked,
                    0,
                    0,
                    self.modifiers.group,
                );
            }
            for keycode in min..=max {
                if keycode < 8 {
                    continue;
                }
                // SAFETY: query_state and keymap are valid.
                let sym =
                    unsafe { (self.handle.xkb_state_key_get_one_sym)(self.query_state, keycode) };
                if sym == keysym {
                    return Some(KeyStroke {
                        modifiers,
                        code: keycode - 8,
                    });
                }
            }
        }
        None
    }
}

impl Drop for XkbKeymap {
    fn drop(&mut self) {
        // SAFETY: states and keymap were created by this struct and are not
        // used again.
        unsafe {
            (self.handle.xkb_state_unref)(self.query_state);
            (self.handle.xkb_state_unref)(self.state);
            (self.handle.xkb_keymap_unref)(self.keymap);
            (self.handle.xkb_context_unref)(self.context);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct KeyStroke {
    modifiers: Vec<u32>,
    code: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Step {
    modifiers: Vec<u32>,
    key: u32,
}

#[derive(Clone, Debug, Default)]
pub(super) struct TextPlan {
    pub(super) chars: Vec<Vec<Step>>,
}

#[derive(Clone)]
struct Global {
    name: u32,
    interface: String,
    version: u32,
}

#[derive(Default)]
struct InputState {
    globals: Vec<Global>,
    xkb: Option<XkbKeymap>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    modifiers: ModifiersState,
    synced: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for InputState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => state.globals.push(Global {
                name,
                interface,
                version,
            }),
            wl_registry::Event::GlobalRemove { name } => {
                state.globals.retain(|global| global.name != name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for InputState {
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

delegate_noop!(InputState: ignore org_kde_kwin_fake_input::OrgKdeKwinFakeInput);

impl Dispatch<wl_seat::WlSeat, ()> for InputState {
    fn event(
        state: &mut Self,
        proxy: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            let caps = wl_seat::Capability::from_bits_truncate(capabilities.into());
            if caps.contains(wl_seat::Capability::Keyboard) {
                if state.keyboard.is_none() {
                    state.keyboard = Some(proxy.get_keyboard(qh, ()));
                }
            } else if let Some(keyboard) = state.keyboard.take() {
                keyboard.release();
            }
        }
    }
}

fn read_keymap(fd: OwnedFd, size: u32) -> Option<Vec<u8>> {
    let size = usize::try_from(size).ok().filter(|size| *size <= 1 << 22)?;
    let file = std::fs::File::from(fd);
    let mut bytes = vec![0u8; size];
    let result = file.read_exact_at(&mut bytes, 0).ok().map(|()| bytes);
    // Close the descriptor before compiling or replacing the keymap.
    drop(file);
    result
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for InputState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                let parsed = match format {
                    WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) => read_keymap(fd, size)
                        .and_then(|bytes| XkbKeymap::parse(&bytes, state.modifiers)),
                    _ => {
                        drop(fd);
                        None
                    }
                };
                state.xkb = parsed;
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                let modifiers = ModifiersState {
                    depressed: mods_depressed,
                    latched: mods_latched,
                    locked: mods_locked,
                    group,
                };
                state.modifiers = modifiers;
                if let Some(xkb) = state.xkb.as_mut() {
                    xkb.update_modifiers(modifiers);
                }
            }
            _ => {}
        }
    }
}

pub(super) struct KWinInput {
    conn: Connection,
    queue: EventQueue<InputState>,
    state: InputState,
    fake: OrgKdeKwinFakeInput,
    active_keys: HashMap<String, ActiveKey>,
    pressed_codes: HashMap<u32, usize>,
}

struct ActiveKey {
    code: u32,
    auto_modifiers: Vec<u32>,
}

#[derive(Debug)]
enum Attempt {
    NotAdvertised,
    Failed(DesktopError),
}

fn backend(error: impl std::fmt::Display) -> DesktopError {
    DesktopError::Backend(error.to_string())
}

fn unavailable(reason: impl Into<String>) -> DesktopError {
    DesktopError::Unavailable(reason.into())
}

fn is_kde() -> bool {
    super::wayland::CaptureTool::detect() == super::wayland::CaptureTool::KWin
}

fn roundtrip_within(
    conn: &Connection,
    queue: &mut EventQueue<InputState>,
    state: &mut InputState,
    deadline: Instant,
) -> Result<(), String> {
    state.synced = false;
    let qh = queue.handle();
    let _callback = conn.display().sync(&qh, ());
    conn.flush()
        .map_err(|error| format!("Wayland input flush: {error}"))?;
    loop {
        queue
            .dispatch_pending(state)
            .map_err(|error| format!("Wayland input dispatch: {error}"))?;
        if state.synced {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Wayland input did not answer before the deadline".into());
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
                return Err(format!("Wayland input poll: {error}"));
            }
            if ready == 0 {
                continue;
            }
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => {
                    return Err(format!("Wayland input read: {error}"));
                }
            }
        } else {
            std::thread::yield_now();
        }
    }
}

impl KWinInput {
    pub(super) fn connect() -> Result<Self, DesktopError> {
        if !is_kde() {
            return Err(unavailable(
                "Wayland input injection is currently available on KDE Plasma Wayland only",
            ));
        }
        match Self::try_bind() {
            Ok(input) => Ok(input),
            Err(Attempt::Failed(error)) => Err(error),
            Err(Attempt::NotAdvertised) => Err(unavailable(
                "KDE did not advertise org_kde_kwin_fake_input. Run \
                 `deskdive register --overwrite` so the desktop entry declares \
                 X-KDE-Wayland-Interfaces=org_kde_kwin_fake_input, then restart DeskDive",
            )),
        }
    }

    fn try_bind() -> Result<Self, Attempt> {
        let conn = Connection::connect_to_env().map_err(|error| {
            Attempt::Failed(unavailable(format!("Wayland input connection: {error}")))
        })?;
        Self::bind_from_connection(conn, Instant::now() + IO_TIMEOUT)
    }

    fn bind_from_connection(conn: Connection, deadline: Instant) -> Result<Self, Attempt> {
        let mut queue = conn.new_event_queue::<InputState>();
        let mut state = InputState::default();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        roundtrip_within(&conn, &mut queue, &mut state, deadline).map_err(|error| {
            Attempt::Failed(unavailable(format!("Wayland input registry: {error}")))
        })?;
        let Some(global) = state
            .globals
            .iter()
            .find(|global| global.interface == INTERFACE)
            .cloned()
        else {
            return Err(Attempt::NotAdvertised);
        };
        if global.version < 4 {
            return Err(Attempt::Failed(unavailable(format!(
                "KWin input requires org_kde_kwin_fake_input version 4 or newer; the compositor \
                 advertises version {}",
                global.version
            ))));
        }
        let fake: OrgKdeKwinFakeInput = registry.bind(global.name, global.version.min(5), &qh, ());
        let seat_global = state
            .globals
            .iter()
            .find(|global| global.interface == "wl_seat")
            .cloned();
        let seat = seat_global.map(|global| {
            registry.bind::<wl_seat::WlSeat, (), _>(global.name, global.version.min(5), &qh, ())
        });
        state.seat = seat.clone();
        fake.authenticate(
            "DeskDive".to_owned(),
            "User-requested desktop automation from the DeskDive agent".to_owned(),
        );
        roundtrip_within(&conn, &mut queue, &mut state, deadline).map_err(|error| {
            Attempt::Failed(unavailable(format!(
                "Wayland input authentication: {error}"
            )))
        })?;
        if seat.is_some() {
            roundtrip_within(&conn, &mut queue, &mut state, deadline).map_err(|error| {
                Attempt::Failed(unavailable(format!("Wayland keyboard keymap: {error}")))
            })?;
        }
        Ok(Self {
            conn,
            queue,
            state,
            fake,
            active_keys: HashMap::new(),
            pressed_codes: HashMap::new(),
        })
    }

    fn dispatch_pending_now(&mut self) -> Result<(), DesktopError> {
        loop {
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(|error| backend(format!("Wayland input dispatch: {error}")))?;
            let Some(guard) = self.queue.prepare_read() else {
                self.queue
                    .dispatch_pending(&mut self.state)
                    .map_err(|error| backend(format!("Wayland input dispatch: {error}")))?;
                return Ok(());
            };
            let mut pollfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: pollfd is a valid single-entry array for the duration of
            // the call; the fd belongs to the read guard and remains open.
            let ready = unsafe { libc::poll(&mut pollfd, 1, 0) };
            if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(backend(format!("Wayland input poll: {error}")));
            }
            if ready == 0 {
                return Ok(());
            }
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(backend(format!("Wayland input read: {error}"))),
            }
        }
    }

    fn sync(&mut self) -> Result<(), DesktopError> {
        self.sync_until(Instant::now() + IO_TIMEOUT)
    }

    fn sync_until(&mut self, deadline: Instant) -> Result<(), DesktopError> {
        roundtrip_within(&self.conn, &mut self.queue, &mut self.state, deadline)
            .map_err(|error| backend(format!("Wayland input sync: {error}")))
    }

    pub(super) fn keyboard_ready(&self) -> bool {
        self.state.xkb.is_some()
    }

    pub(super) fn move_to(&mut self, x: f64, y: f64) -> Result<(), DesktopError> {
        self.dispatch_pending_now()?;
        self.fake.pointer_motion_absolute(x, y);
        self.sync()
    }

    pub(super) fn button(
        &mut self,
        button: MouseButton,
        pressed: bool,
    ) -> Result<(), DesktopError> {
        self.dispatch_pending_now()?;
        // Linux input event codes: BTN_LEFT, BTN_RIGHT, BTN_MIDDLE.
        let code = match button {
            MouseButton::Left => 0x110,
            MouseButton::Right => 0x111,
            MouseButton::Middle => 0x112,
        };
        self.fake.button(code, u32::from(pressed));
        self.sync()
    }

    pub(super) fn wheel(&mut self, delta: i32) -> Result<(), DesktopError> {
        if delta == 0 {
            return Ok(());
        }
        self.dispatch_pending_now()?;
        // One Wayland wheel notch is conventionally 15.0 surface units; positive
        // vertical axis moves content down, while DeskDive's positive delta is up.
        self.fake.axis(0, -15.0 * f64::from(delta.signum()));
        self.sync()
    }

    fn send_key(&self, code: u32, pressed: bool) {
        self.fake.keyboard_key(code, u32::from(pressed));
    }

    fn xkb(&self) -> Result<&XkbKeymap, DesktopError> {
        self.state
            .xkb
            .as_ref()
            .ok_or_else(|| unavailable("Wayland keyboard input has no compositor keymap available"))
    }

    pub(super) fn key(&mut self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        self.dispatch_pending_now()?;
        let keysym = super::x11::keyboard::symbol(key)
            .ok_or_else(|| DesktopError::InvalidInput(format!("keysym {key}")))?;
        if pressed {
            if self.active_keys.contains_key(key) {
                return Err(DesktopError::InvalidInput(format!(
                    "key {key} is already pressed"
                )));
            }
            let stroke = self
                .xkb()?
                .resolve(keysym)
                .ok_or_else(|| DesktopError::InvalidInput(format!("keysym {key}")))?;
            let mut auto_modifiers = Vec::new();
            for code in &stroke.modifiers {
                if self.pressed_codes.get(code).copied().unwrap_or(0) == 0 {
                    self.send_key(*code, true);
                    *self.pressed_codes.entry(*code).or_default() += 1;
                    auto_modifiers.push(*code);
                }
            }
            self.send_key(stroke.code, true);
            *self.pressed_codes.entry(stroke.code).or_default() += 1;
            self.active_keys.insert(
                key.to_owned(),
                ActiveKey {
                    code: stroke.code,
                    auto_modifiers,
                },
            );
        } else if let Some(active) = self.active_keys.remove(key) {
            self.send_key(active.code, false);
            Self::decrement_code(&mut self.pressed_codes, active.code);
            for code in active.auto_modifiers.iter().rev() {
                if Self::decrement_code(&mut self.pressed_codes, *code) == 0 {
                    self.send_key(*code, false);
                }
            }
        } else {
            let stroke = self
                .xkb()?
                .resolve(keysym)
                .ok_or_else(|| DesktopError::InvalidInput(format!("keysym {key}")))?;
            self.send_key(stroke.code, false);
        }
        self.sync()
    }

    fn decrement_code(codes: &mut HashMap<u32, usize>, code: u32) -> usize {
        if let Some(count) = codes.get_mut(&code) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                codes.remove(&code);
                return 0;
            }
            *count
        } else {
            0
        }
    }

    pub(super) fn plan_text(&mut self, text: &str) -> Result<TextPlan, DesktopError> {
        self.dispatch_pending_now()?;
        let xkb = self.xkb()?;
        let mut cache: HashMap<u32, KeyStroke> = HashMap::new();
        let mut chars = Vec::new();
        for ch in text.chars() {
            let mut keysym = super::x11::keyboard::char_symbol(ch);
            if !ch.is_ascii()
                && !cache.contains_key(&keysym)
                && xkb.resolve(keysym).is_none()
                && let Some(legacy) = xkb.keysym_for_char(ch)
            {
                keysym = legacy;
            }
            if let Some(stroke) = cache.get(&keysym).cloned().or_else(|| {
                let found = xkb.resolve(keysym);
                if let Some(stroke) = &found {
                    cache.insert(keysym, stroke.clone());
                }
                found
            }) {
                chars.push(vec![Step {
                    modifiers: stroke.modifiers,
                    key: stroke.code,
                }]);
                continue;
            }
            if ch.is_ascii() {
                return Err(DesktopError::InvalidInput(format!(
                    "keymap cannot type {ch:?}"
                )));
            }
            let control = xkb
                .resolve(KEYSYM_CONTROL_L)
                .ok_or_else(|| DesktopError::InvalidInput(format!("keymap cannot type {ch:?}")))?;
            let shift = xkb
                .resolve(KEYSYM_SHIFT_L)
                .ok_or_else(|| DesktopError::InvalidInput(format!("keymap cannot type {ch:?}")))?;
            let u = xkb
                .resolve(super::x11::keyboard::char_symbol('u'))
                .ok_or_else(|| DesktopError::InvalidInput(format!("keymap cannot type {ch:?}")))?;
            let mut modifiers = vec![control.code, shift.code];
            for code in u.modifiers {
                if !modifiers.contains(&code) {
                    modifiers.push(code);
                }
            }
            let mut steps = vec![Step {
                modifiers,
                key: u.code,
            }];
            for digit in format!("{:x}", u32::from(ch)).chars() {
                let stroke = xkb
                    .resolve(super::x11::keyboard::char_symbol(digit))
                    .ok_or_else(|| {
                        DesktopError::InvalidInput(format!("keymap cannot type {ch:?}"))
                    })?;
                steps.push(Step {
                    modifiers: stroke.modifiers,
                    key: stroke.code,
                });
            }
            let enter = xkb
                .resolve(super::x11::keyboard::char_symbol('\n'))
                .ok_or_else(|| DesktopError::InvalidInput(format!("keymap cannot type {ch:?}")))?;
            steps.push(Step {
                modifiers: enter.modifiers,
                key: enter.code,
            });
            chars.push(steps);
        }
        Ok(TextPlan { chars })
    }

    fn queue_step(&self, step: &Step) {
        for code in &step.modifiers {
            self.send_key(*code, true);
        }
        self.send_key(step.key, true);
        self.send_key(step.key, false);
        for code in step.modifiers.iter().rev() {
            self.send_key(*code, false);
        }
    }

    pub(super) fn send_steps(&mut self, steps: &[Step]) -> Result<(), DesktopError> {
        for step in steps {
            self.queue_step(step);
        }
        self.sync()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::JoinHandle;

    use wayland_backend::{
        protocol::{Argument, Message},
        server::{Backend, ClientId, GlobalHandler, GlobalId, Handle, ObjectData, ObjectId},
    };
    use wayland_client::protocol::__interfaces::WL_SEAT_INTERFACE;
    use wayland_protocols_plasma::fake_input::client::__interfaces::ORG_KDE_KWIN_FAKE_INPUT_INTERFACE;

    use super::super::driver::Driver;
    use super::super::wayland::WaylandDesktop;

    #[derive(Clone, Debug, PartialEq)]
    enum FakeRequest {
        Authenticate { application: String, reason: String },
        PointerMotionAbsolute { x: f64, y: f64 },
        Button { button: u32, state: u32 },
        Axis { axis: u32, value: f64 },
        KeyboardKey { button: u32, state: u32 },
        Destroy,
    }

    #[derive(Default)]
    struct MockLog {
        requests: Vec<FakeRequest>,
    }

    #[derive(Clone)]
    struct MockOptions {
        advertise_fake: bool,
        fake_version: u32,
        seat: bool,
        keymap: Option<Vec<u8>>,
    }

    impl Default for MockOptions {
        fn default() -> Self {
            Self {
                advertise_fake: true,
                fake_version: 5,
                seat: true,
                keymap: Some(test_keymap("us")),
            }
        }
    }

    fn test_keymap(layouts: &str) -> Vec<u8> {
        format!(
            "xkb_keymap {{\n xkb_keycodes {{ include \"evdev+aliases(qwerty)\" }};\n xkb_types {{ include \"complete\" }};\n xkb_compat {{ include \"complete\" }};\n xkb_symbols {{ include \"pc+{layouts}+inet(evdev)\" }};\n}};\0"
        )
        .into_bytes()
    }

    #[derive(Clone)]
    enum GlobalKind {
        FakeInput,
        Seat,
    }

    struct MockGlobal {
        kind: GlobalKind,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ObjKind {
        FakeInput,
        Seat,
        Keyboard,
    }

    struct MockObj {
        kind: ObjKind,
    }

    struct MockData {
        shared: Arc<Mutex<MockLog>>,
        options: MockOptions,
        seat: Option<ObjectId>,
        keyboard: Option<ObjectId>,
        serial: u32,
    }

    fn send(handle: &Handle, sender: &ObjectId, opcode: u16, args: Vec<Argument<ObjectId, i32>>) {
        let msg = Message {
            sender_id: sender.clone(),
            opcode,
            args: args.into_iter().collect(),
        };
        let _ = handle.send_event(msg);
    }

    fn send_keymap(handle: &Handle, keyboard: &ObjectId, bytes: &[u8]) {
        let mut file = tempfile::Builder::new()
            .prefix("deskdive-test-keymap-")
            .tempfile()
            .unwrap();
        file.write_all(bytes).unwrap();
        send(
            handle,
            keyboard,
            0,
            vec![
                Argument::Uint(1),
                Argument::Fd(file.as_raw_fd()),
                Argument::Uint(bytes.len() as u32),
            ],
        );
    }

    fn arg_uint(args: &[Argument<ObjectId, OwnedFd>], index: usize) -> u32 {
        match &args[index] {
            Argument::Uint(value) => *value,
            other => panic!("expected uint at {index}, got {other:?}"),
        }
    }

    fn arg_fixed(args: &[Argument<ObjectId, OwnedFd>], index: usize) -> f64 {
        match &args[index] {
            Argument::Fixed(value) => f64::from(*value) / 256.0,
            other => panic!("expected fixed at {index}, got {other:?}"),
        }
    }

    fn arg_str(args: &[Argument<ObjectId, OwnedFd>], index: usize) -> String {
        match &args[index] {
            Argument::Str(Some(value)) => value.to_str().unwrap().to_owned(),
            other => panic!("expected string at {index}, got {other:?}"),
        }
    }

    fn arg_new_id(args: &[Argument<ObjectId, OwnedFd>], index: usize) -> ObjectId {
        match &args[index] {
            Argument::NewId(id) => id.clone(),
            other => panic!("expected new id at {index}, got {other:?}"),
        }
    }

    impl GlobalHandler<MockData> for MockGlobal {
        fn bind(
            self: Arc<Self>,
            handle: &Handle,
            data: &mut MockData,
            _: ClientId,
            _: GlobalId,
            object_id: ObjectId,
        ) -> Arc<dyn ObjectData<MockData>> {
            match self.kind {
                GlobalKind::FakeInput => Arc::new(MockObj {
                    kind: ObjKind::FakeInput,
                }),
                GlobalKind::Seat => {
                    data.seat = Some(object_id.clone());
                    send(handle, &object_id, 0, vec![Argument::Uint(2)]);
                    Arc::new(MockObj {
                        kind: ObjKind::Seat,
                    })
                }
            }
        }
    }

    impl ObjectData<MockData> for MockObj {
        fn request(
            self: Arc<Self>,
            handle: &Handle,
            data: &mut MockData,
            _: ClientId,
            msg: Message<ObjectId, OwnedFd>,
        ) -> Option<Arc<dyn ObjectData<MockData>>> {
            match (self.kind, msg.opcode) {
                (ObjKind::FakeInput, _) => {
                    let request = match msg.opcode {
                        0 => FakeRequest::Authenticate {
                            application: arg_str(&msg.args, 0),
                            reason: arg_str(&msg.args, 1),
                        },
                        1 => FakeRequest::PointerMotionAbsolute {
                            x: arg_fixed(&msg.args, 0),
                            y: arg_fixed(&msg.args, 1),
                        },
                        2 => FakeRequest::Button {
                            button: arg_uint(&msg.args, 0),
                            state: arg_uint(&msg.args, 1),
                        },
                        3 => FakeRequest::Axis {
                            axis: arg_uint(&msg.args, 0),
                            value: arg_fixed(&msg.args, 1),
                        },
                        9 => FakeRequest::PointerMotionAbsolute {
                            x: arg_fixed(&msg.args, 0),
                            y: arg_fixed(&msg.args, 1),
                        },
                        10 => FakeRequest::KeyboardKey {
                            button: arg_uint(&msg.args, 0),
                            state: arg_uint(&msg.args, 1),
                        },
                        11 => FakeRequest::Destroy,
                        _ => return None,
                    };
                    data.shared.lock().unwrap().requests.push(request);
                    None
                }
                (ObjKind::Seat, 1) => {
                    let id = arg_new_id(&msg.args, 0);
                    data.keyboard = Some(id.clone());
                    if let Some(keymap) = data.options.keymap.clone() {
                        send_keymap(handle, &id, &keymap);
                    }
                    Some(Arc::new(MockObj {
                        kind: ObjKind::Keyboard,
                    }))
                }
                (ObjKind::Seat, 0 | 2 | 3) => None,
                (ObjKind::Keyboard, 0) => {
                    data.keyboard = None;
                    None
                }
                (ObjKind::Keyboard, _) => None,
                (ObjKind::Seat, _) => None,
            }
        }

        fn destroyed(self: Arc<Self>, _: &Handle, _: &mut MockData, _: ClientId, _: ObjectId) {}
    }

    enum Command {
        SetKeymap(Vec<u8>),
        SendModifiers {
            depressed: u32,
            latched: u32,
            locked: u32,
            group: u32,
        },
        Pause(bool),
        Shutdown,
    }

    struct CommandMessage {
        command: Command,
        reply: Option<mpsc::Sender<()>>,
    }

    struct MockCompositor {
        stream: Option<UnixStream>,
        shared: Arc<Mutex<MockLog>>,
        paused: Arc<std::sync::atomic::AtomicBool>,
        tx: mpsc::Sender<CommandMessage>,
        thread: Option<JoinHandle<()>>,
    }

    impl MockCompositor {
        fn new(options: MockOptions) -> Self {
            let (client_stream, server_stream) = UnixStream::pair().unwrap();
            let backend = Backend::<MockData>::new().unwrap();
            let mut handle = backend.handle();
            let shared = Arc::new(Mutex::new(MockLog::default()));
            if options.advertise_fake {
                handle.create_global::<MockData>(
                    &ORG_KDE_KWIN_FAKE_INPUT_INTERFACE,
                    options.fake_version,
                    Arc::new(MockGlobal {
                        kind: GlobalKind::FakeInput,
                    }),
                );
            }
            if options.seat {
                handle.create_global::<MockData>(
                    &WL_SEAT_INTERFACE,
                    5,
                    Arc::new(MockGlobal {
                        kind: GlobalKind::Seat,
                    }),
                );
            }
            let _client = handle.insert_client(server_stream, Arc::new(())).unwrap();
            let data = MockData {
                shared: shared.clone(),
                options,
                seat: None,
                keyboard: None,
                serial: 1,
            };
            let paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread_paused = paused.clone();
            let (tx, rx) = mpsc::channel::<CommandMessage>();
            let thread = std::thread::Builder::new()
                .name("mock-kwin-input".into())
                .spawn(move || server_loop(backend, data, rx, thread_paused))
                .unwrap();
            Self {
                stream: Some(client_stream),
                shared,
                paused,
                tx,
                thread: Some(thread),
            }
        }

        fn bind(&mut self, timeout: Duration) -> Result<KWinInput, Attempt> {
            let conn = Connection::from_socket(self.stream.take().unwrap()).unwrap();
            KWinInput::bind_from_connection(conn, Instant::now() + timeout)
        }

        fn bind_ok(&mut self) -> KWinInput {
            match self.bind(Duration::from_secs(1)) {
                Ok(input) => input,
                Err(Attempt::Failed(error)) => panic!("bind failed: {error}"),
                Err(Attempt::NotAdvertised) => panic!("bind failed: not advertised"),
            }
        }

        fn requests(&self) -> Vec<FakeRequest> {
            self.shared.lock().unwrap().requests.clone()
        }

        fn clear(&self) {
            self.shared.lock().unwrap().requests.clear();
        }

        fn key_requests(&self) -> Vec<(u32, u32)> {
            self.requests()
                .into_iter()
                .filter_map(|request| match request {
                    FakeRequest::KeyboardKey { button, state } => Some((button, state)),
                    _ => None,
                })
                .collect()
        }

        fn command(&self, command: Command) {
            let (reply, done) = mpsc::channel();
            self.tx
                .send(CommandMessage {
                    command,
                    reply: Some(reply),
                })
                .unwrap();
            done.recv().unwrap();
        }
    }

    impl Drop for MockCompositor {
        fn drop(&mut self) {
            self.paused
                .store(false, std::sync::atomic::Ordering::SeqCst);
            let (reply, done) = mpsc::channel();
            let _ = self.tx.send(CommandMessage {
                command: Command::Shutdown,
                reply: Some(reply),
            });
            let _ = done.recv_timeout(Duration::from_secs(2));
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn server_loop(
        mut backend: Backend<MockData>,
        mut data: MockData,
        rx: mpsc::Receiver<CommandMessage>,
        paused: Arc<std::sync::atomic::AtomicBool>,
    ) {
        loop {
            if !paused.load(std::sync::atomic::Ordering::SeqCst)
                && backend.dispatch_all_clients(&mut data).is_err()
            {
                return;
            }
            let handle = backend.handle();
            let mut shutdown = false;
            let mut replies = Vec::new();
            loop {
                match rx.try_recv() {
                    Ok(message) => {
                        match message.command {
                            Command::SetKeymap(bytes) => {
                                if let Some(keyboard) = data.keyboard.clone() {
                                    send_keymap(&handle, &keyboard, &bytes);
                                }
                            }
                            Command::SendModifiers {
                                depressed,
                                latched,
                                locked,
                                group,
                            } => {
                                if let Some(keyboard) = data.keyboard.clone() {
                                    data.serial += 1;
                                    send(
                                        &handle,
                                        &keyboard,
                                        4,
                                        vec![
                                            Argument::Uint(data.serial),
                                            Argument::Uint(depressed),
                                            Argument::Uint(latched),
                                            Argument::Uint(locked),
                                            Argument::Uint(group),
                                        ],
                                    );
                                }
                            }
                            Command::Pause(value) => {
                                paused.store(value, std::sync::atomic::Ordering::SeqCst);
                            }
                            Command::Shutdown => shutdown = true,
                        }
                        if let Some(reply) = message.reply {
                            replies.push(reply);
                        }
                        if shutdown {
                            break;
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
            }
            if !shutdown && !paused.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = backend.flush(None);
            }
            for reply in replies {
                let _ = reply.send(());
            }
            if shutdown {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn missing_interface_is_reported_as_not_advertised() {
        let mut compositor = MockCompositor::new(MockOptions {
            advertise_fake: false,
            ..Default::default()
        });
        assert!(matches!(
            compositor.bind(Duration::from_secs(1)),
            Err(Attempt::NotAdvertised)
        ));
    }

    #[test]
    fn old_fake_input_versions_are_rejected() {
        let mut compositor = MockCompositor::new(MockOptions {
            fake_version: 3,
            ..Default::default()
        });
        match compositor.bind(Duration::from_secs(1)) {
            Err(Attempt::Failed(error)) => {
                assert!(matches!(error, DesktopError::Unavailable(_)));
                assert!(error.to_string().contains("version 4"), "{error}");
            }
            _ => panic!("expected version failure"),
        }
    }

    #[test]
    fn stalled_bind_is_bounded_and_does_not_leak_a_worker() {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let started = Instant::now();
        let result =
            KWinInput::bind_from_connection(connection, started + Duration::from_millis(120));
        assert!(started.elapsed() < Duration::from_secs(1));
        match result {
            Err(Attempt::Failed(error)) => {
                assert!(matches!(error, DesktopError::Unavailable(_)));
                assert!(error.to_string().contains("deadline"), "{error}");
            }
            _ => panic!("expected a bounded bind failure"),
        }
    }

    #[test]
    fn stalled_sync_is_bounded() {
        let mut compositor = MockCompositor::new(MockOptions::default());
        let mut input = compositor.bind_ok();
        compositor.command(Command::Pause(true));
        let started = Instant::now();
        let error = input
            .sync_until(started + Duration::from_millis(120))
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(matches!(error, DesktopError::Backend(_)), "{error:?}");
        assert!(error.to_string().contains("deadline"), "{error}");
        compositor.command(Command::Pause(false));
    }

    #[test]
    fn missing_seat_reports_keyboard_unavailable_without_claiming_caps() {
        let mut compositor = MockCompositor::new(MockOptions {
            seat: false,
            ..Default::default()
        });
        let mut input = compositor.bind_ok();
        assert!(!input.keyboard_ready());
        assert!(matches!(
            input.plan_text("a"),
            Err(DesktopError::Unavailable(_))
        ));
    }

    #[test]
    fn active_xkb_group_selects_the_layout_keycode() {
        let mut compositor = MockCompositor::new(MockOptions {
            keymap: Some(test_keymap("us+fr:2")),
            ..Default::default()
        });
        let mut input = compositor.bind_ok();
        assert_eq!(input.plan_text("a").unwrap().chars[0][0].key, 30);
        compositor.command(Command::SendModifiers {
            depressed: 0,
            latched: 0,
            locked: 0,
            group: 1,
        });
        input.sync().unwrap();
        assert_eq!(input.plan_text("a").unwrap().chars[0][0].key, 16);
        compositor.command(Command::SendModifiers {
            depressed: 0,
            latched: 0,
            locked: 0,
            group: 0,
        });
        input.sync().unwrap();
        assert_eq!(input.plan_text("a").unwrap().chars[0][0].key, 30);
    }

    #[test]
    fn pending_layout_events_are_dispatched_before_key_resolution() {
        let mut compositor = MockCompositor::new(MockOptions {
            keymap: Some(test_keymap("us+fr:2")),
            ..Default::default()
        });
        let mut input = compositor.bind_ok();
        compositor.clear();
        compositor.command(Command::SendModifiers {
            depressed: 0,
            latched: 0,
            locked: 0,
            group: 1,
        });
        // No explicit sync: the next key operation must drain pending events
        // before resolving the active layout.
        input.key("a", true).unwrap();
        let keys = compositor.key_requests();
        assert_eq!(keys.first().copied(), Some((16, 1)), "{keys:?}");
        input.key("a", false).unwrap();
    }

    #[test]
    fn replacement_keymap_takes_effect_and_closes_old_descriptors() {
        let mut compositor = MockCompositor::new(MockOptions::default());
        let mut input = compositor.bind_ok();
        assert_eq!(input.plan_text("a").unwrap().chars[0][0].key, 30);
        let open_keymap_fds = || -> usize {
            std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .flatten()
                .filter(|entry| {
                    std::fs::read_link(entry.path())
                        .is_ok_and(|path| path.to_string_lossy().contains("deskdive-test-keymap-"))
                })
                .count()
        };
        assert_eq!(open_keymap_fds(), 0);
        for layout in ["fr", "de", "us", "fr", "us", "de"] {
            compositor.command(Command::SetKeymap(test_keymap(layout)));
            input.sync().unwrap();
        }
        compositor.command(Command::SetKeymap(test_keymap("fr")));
        input.sync().unwrap();
        assert_eq!(input.plan_text("a").unwrap().chars[0][0].key, 16);
        assert_eq!(open_keymap_fds(), 0);
    }

    #[test]
    fn altgr_characters_are_resolved_and_typed_on_german_layout() {
        let mut compositor = MockCompositor::new(MockOptions {
            keymap: Some(test_keymap("de")),
            ..Default::default()
        });
        let mut input = compositor.bind_ok();
        compositor.clear();
        let plan = input.plan_text("a@").unwrap();
        assert_eq!(plan.chars.len(), 2);
        let at = &plan.chars[1][0];
        assert!(!at.modifiers.is_empty(), "{at:?}");
        assert_eq!(at.key, 16, "German @ uses the physical Q key");
        for steps in &plan.chars {
            input.send_steps(steps).unwrap();
        }
        let keys = compositor.key_requests();
        let at_start = keys
            .windows(4)
            .position(|window| {
                window
                    == [
                        (at.modifiers[0], 1),
                        (at.key, 1),
                        (at.key, 0),
                        (at.modifiers[0], 0),
                    ]
            })
            .unwrap_or_else(|| panic!("missing AltGr sequence in {keys:?}"));
        assert!(at_start >= 2, "{keys:?}");
    }

    #[test]
    fn failed_text_validation_queues_nothing() {
        let mut compositor = MockCompositor::new(MockOptions {
            keymap: Some(test_keymap("de")),
            ..Default::default()
        });
        let mut input = compositor.bind_ok();
        compositor.clear();
        let error = input.plan_text("a\u{01}").unwrap_err();
        assert!(matches!(error, DesktopError::InvalidInput(_)), "{error:?}");
        assert!(compositor.requests().is_empty());
        input.move_to(10.0, 20.0).unwrap();
        assert!(compositor.key_requests().is_empty());
        assert!(matches!(
            compositor.requests().as_slice(),
            [FakeRequest::PointerMotionAbsolute { .. }]
        ));
    }

    #[test]
    fn shifted_chords_hold_and_release_shift() {
        let mut compositor = MockCompositor::new(MockOptions::default());
        let mut input = compositor.bind_ok();
        compositor.clear();
        input.key("Ctrl", true).unwrap();
        input.key("+", true).unwrap();
        input.key("+", false).unwrap();
        input.key("Ctrl", false).unwrap();
        let keys = compositor.key_requests();
        assert_eq!(
            keys,
            vec![(29, 1), (42, 1), (13, 1), (13, 0), (42, 0), (29, 0),],
            "{keys:?}"
        );
    }

    #[test]
    fn shifted_chords_ignore_compositor_depressed_modifiers() {
        let mut compositor = MockCompositor::new(MockOptions::default());
        let mut input = compositor.bind_ok();
        input.key("Ctrl", true).unwrap();
        compositor.command(Command::SendModifiers {
            depressed: 4,
            latched: 0,
            locked: 0,
            group: 0,
        });
        input.sync().unwrap();
        input.key("Shift", true).unwrap();
        compositor.command(Command::SendModifiers {
            depressed: 5,
            latched: 0,
            locked: 0,
            group: 0,
        });
        input.sync().unwrap();
        input.key("t", true).unwrap();
        input.key("t", false).unwrap();
        input.key("Shift", false).unwrap();
        input.key("Ctrl", false).unwrap();

        input.key("Shift", true).unwrap();
        compositor.command(Command::SendModifiers {
            depressed: 1,
            latched: 0,
            locked: 0,
            group: 0,
        });
        input.sync().unwrap();
        input.key("Tab", true).unwrap();
        input.key("Tab", false).unwrap();
        input.key("Shift", false).unwrap();
    }

    #[test]
    fn locked_xkb_modifiers_change_resolution() {
        let mut compositor = MockCompositor::new(MockOptions::default());
        let mut input = compositor.bind_ok();
        compositor.command(Command::SendModifiers {
            depressed: 0,
            latched: 0,
            locked: 2,
            group: 0,
        });
        input.sync().unwrap();
        let lower = input.plan_text("a").unwrap();
        assert!(
            !lower.chars[0][0].modifiers.is_empty(),
            "Caps Lock needs Shift to type lowercase a: {lower:?}"
        );
        let upper = input.plan_text("A").unwrap();
        assert!(upper.chars[0][0].modifiers.is_empty(), "{upper:?}");
        compositor.command(Command::SendModifiers {
            depressed: 0,
            latched: 0,
            locked: 0,
            group: 0,
        });
        input.sync().unwrap();
        let lower = input.plan_text("a").unwrap();
        assert!(lower.chars[0][0].modifiers.is_empty(), "{lower:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn text_cancellation_is_serialized_with_release_all_inputs() {
        let mut compositor = MockCompositor::new(MockOptions::default());
        let input = compositor.bind_ok();
        compositor.clear();
        compositor.command(Command::Pause(true));
        let desktop = WaylandDesktop::with_input_for_test(Arc::new(Mutex::new(input)));
        let typing_desktop = desktop.clone();
        let typing = tokio::spawn(async move { Driver::type_text(&typing_desktop, "Hi!").await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let release_desktop = desktop.clone();
        let releasing = tokio::spawn(async move { release_desktop.release_all_inputs().await });
        let paused = compositor.paused.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            paused.store(false, std::sync::atomic::Ordering::SeqCst);
        });
        let released = tokio::time::timeout(Duration::from_secs(2), releasing)
            .await
            .expect("release timed out")
            .unwrap();
        assert!(released.is_ok(), "{released:?}");
        let result = tokio::time::timeout(Duration::from_secs(2), typing)
            .await
            .expect("type_text timed out")
            .unwrap();
        assert!(matches!(result, Err(DesktopError::Cancelled)), "{result:?}");
        let keys = compositor.key_requests();
        assert_eq!(keys.len(), 4, "only the in-flight H may be sent: {keys:?}");
        assert_eq!(keys, vec![(42, 1), (35, 1), (35, 0), (42, 0)]);
    }

    #[test]
    fn turkish_letters_use_legacy_keysyms_on_the_turkish_layout() {
        let mut compositor = MockCompositor::new(MockOptions {
            keymap: Some(test_keymap("tr")),
            ..Default::default()
        });
        let mut input = compositor.bind_ok();
        let plan = input.plan_text("ığşİĞŞ").unwrap();
        // Each letter is one key press on the Turkish layout, never the
        // six-step Ctrl+Shift+U hex fallback.
        assert_eq!(plan.chars.len(), 6);
        assert!(plan.chars.iter().all(|steps| steps.len() == 1), "{plan:?}");
    }

    #[test]
    fn unicode_fallback_uses_the_active_layout_for_hex_digits() {
        let mut compositor = MockCompositor::new(MockOptions {
            keymap: Some(test_keymap("fr")),
            ..Default::default()
        });
        let mut input = compositor.bind_ok();
        let plan = input.plan_text("\u{754c}").unwrap();
        // Ctrl+Shift+U, then 7 5 4 c, then Enter.
        assert_eq!(plan.chars[0].len(), 6);
        let seven = &plan.chars[0][1];
        assert!(
            !seven.modifiers.is_empty(),
            "French digits require Shift instead of unshifted US scancodes: {seven:?}"
        );
    }
}
