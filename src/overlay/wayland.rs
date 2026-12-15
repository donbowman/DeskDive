//! Software-rendered HUD on Wayland, using a full-output layer-shell surface
//! per output. The canvas has no input region; only the Pill rectangle accepts
//! pointer input, and keyboard focus is requested exclusively while editing.
//!
//! Coordinates follow the logical workspace reported by `zxdg_output_v1`.
//! Wayland capture backends that report physical pixels at `(0, 0)` (such as
//! stitched `grim` output on scaled displays) are not mapped to this space yet.

use std::ffi::CStr;
use std::fs::File;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use memmap2::MmapMut;
use tiny_skia::Pixmap;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region,
        wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use super::{
    native::{Surfaces, UiInput},
    *,
};

fn backend(error: impl std::fmt::Display) -> OverlayError {
    OverlayError::Backend(error.to_string())
}

fn unavailable(error: impl std::fmt::Display) -> OverlayError {
    OverlayError::Unavailable(error.to_string())
}

struct Output {
    output: wl_output::WlOutput,
    xdg: zxdg_output_v1::ZxdgOutputV1,
    name: String,
    position: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
}

struct Layer {
    output: usize,
    surface: wl_surface::WlSurface,
    layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    size: (u32, u32),
    canvas: Vec<u8>,
    frame: Option<(u32, u32, Vec<u8>)>,
    input_rect: Option<(i32, i32, i32, i32)>,
    configured: bool,
    closed: bool,
}

struct ShmBuffer {
    buffer: wl_buffer::WlBuffer,
    id: wayland_client::backend::ObjectId,
}

struct Xkb {
    handle: &'static xkbcommon_dl::XkbCommon,
    context: *mut xkbcommon_dl::xkb_context,
    keymap: Option<*mut xkbcommon_dl::xkb_keymap>,
    state: Option<*mut xkbcommon_dl::xkb_state>,
}

impl Xkb {
    fn new() -> Option<Self> {
        let handle = xkbcommon_dl::xkbcommon_option()?;
        // SAFETY: the library handle is loaded for the process lifetime and the
        // resulting context is owned by Self until Drop unrefs it.
        let context = unsafe {
            (handle.xkb_context_new)(xkbcommon_dl::xkb_context_flags::XKB_CONTEXT_NO_FLAGS)
        };
        if context.is_null() {
            return None;
        }
        Some(Self {
            handle,
            context,
            keymap: None,
            state: None,
        })
    }

    fn set_keymap(&mut self, bytes: &[u8]) -> Result<(), &'static str> {
        let text =
            CStr::from_bytes_until_nul(bytes).map_err(|_| "xkb keymap is not NUL-terminated")?;
        // SAFETY: the context and NUL-terminated string are valid for the call.
        let keymap = unsafe {
            (self.handle.xkb_keymap_new_from_string)(
                self.context,
                text.as_ptr(),
                xkbcommon_dl::xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
                xkbcommon_dl::xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
            )
        };
        if keymap.is_null() {
            return Err("xkb failed to compile the compositor keymap");
        }
        // SAFETY: keymap is a newly created valid xkb_keymap.
        let state = unsafe { (self.handle.xkb_state_new)(keymap) };
        if state.is_null() {
            // SAFETY: keymap is valid and was not stored.
            unsafe { (self.handle.xkb_keymap_unref)(keymap) };
            return Err("xkb failed to create a keyboard state");
        }
        if let Some(old) = self.state.take() {
            // SAFETY: old was returned by xkb_state_new and is not used again.
            unsafe { (self.handle.xkb_state_unref)(old) };
        }
        if let Some(old) = self.keymap.take() {
            // SAFETY: old was returned by xkb_keymap_new_from_string and is not used again.
            unsafe { (self.handle.xkb_keymap_unref)(old) };
        }
        self.keymap = Some(keymap);
        self.state = Some(state);
        Ok(())
    }

    fn update_mask(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        if let Some(state) = self.state {
            // SAFETY: state was returned by xkb_state_new and is live.
            unsafe {
                (self.handle.xkb_state_update_mask)(state, depressed, latched, locked, 0, 0, group)
            };
        }
    }

    fn one_sym(&self, key: u32) -> u32 {
        let Some(code) = key.checked_add(8) else {
            return 0;
        };
        match self.state {
            // SAFETY: state is live and code is a valid XKB keycode value.
            Some(state) => unsafe { (self.handle.xkb_state_key_get_one_sym)(state, code) },
            None => 0,
        }
    }

    fn text(&self, key: u32) -> String {
        let Some(code) = key.checked_add(8) else {
            return String::new();
        };
        let Some(state) = self.state else {
            return String::new();
        };
        let mut buffer = [0u8; 32];
        // SAFETY: state is live, code is valid, and the buffer is writable.
        let len = unsafe {
            (self.handle.xkb_state_key_get_utf8)(
                state,
                code,
                buffer.as_mut_ptr() as *mut std::os::raw::c_char,
                buffer.len(),
            )
        };
        if len <= 0 {
            return String::new();
        }
        let needed = len as usize;
        let bytes = if needed < buffer.len() {
            buffer[..needed].to_vec()
        } else {
            let mut full = vec![0u8; needed + 1];
            // SAFETY: state is live, code is valid, and the output vector has
            // needed + 1 bytes, enough for the string plus its NUL terminator.
            let written = unsafe {
                (self.handle.xkb_state_key_get_utf8)(
                    state,
                    code,
                    full.as_mut_ptr() as *mut std::os::raw::c_char,
                    full.len(),
                )
            };
            if written <= 0 {
                return String::new();
            }
            let written = (written as usize).min(full.len().saturating_sub(1));
            full[..written].to_vec()
        };
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn has_modifier(&self, name: &CStr) -> bool {
        let Some(state) = self.state else {
            return false;
        };
        // SAFETY: state is live and name is a NUL-terminated C string.
        let active = unsafe {
            (self.handle.xkb_state_mod_name_is_active)(
                state,
                name.as_ptr(),
                xkbcommon_dl::xkb_state_component::XKB_STATE_MODS_EFFECTIVE,
            )
        };
        active > 0
    }
}

impl Drop for Xkb {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            // SAFETY: state was returned by xkb_state_new and is owned by Self.
            unsafe { (self.handle.xkb_state_unref)(state) };
        }
        if let Some(keymap) = self.keymap.take() {
            // SAFETY: keymap was returned by xkb_keymap_new_from_string and is owned by Self.
            unsafe { (self.handle.xkb_keymap_unref)(keymap) };
        }
        // SAFETY: context was returned by xkb_context_new and is owned by Self.
        unsafe { (self.handle.xkb_context_unref)(self.context) };
    }
}

struct State {
    compositor: wl_compositor::WlCompositor,
    layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1,
    shm: wl_shm::WlShm,
    outputs: Vec<Output>,
    layers: Vec<Layer>,
    buffers: Vec<ShmBuffer>,
    _seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer_focus: Option<(wayland_client::backend::ObjectId, f64, f64)>,
    keyboard_focus: Option<wayland_client::backend::ObjectId>,
    pill_bounds: Rect,
    host: Option<wayland_client::backend::ObjectId>,
    inputs: Vec<UiInput>,
    xkb: Option<Xkb>,
    editing: bool,
    pending_frames: Vec<wayland_client::backend::ObjectId>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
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

delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: wl_region::WlRegion);
delegate_noop!(State: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_output::WlOutput);
delegate_noop!(State: zwlr_layer_shell_v1::ZwlrLayerShellV1);

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, ()> for State {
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
                output.size = Some((width, height))
            }
            zxdg_output_v1::Event::Name { name } => output.name = name,
            _ => {}
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                proxy.ack_configure(serial);
                let Some(index) = state.layers.iter().position(|l| l.layer.id() == proxy.id())
                else {
                    return;
                };
                let output_index = state.layers[index].output;
                let fallback = output_size(&state.outputs[output_index]);
                let layer = &mut state.layers[index];
                if layer.closed {
                    return;
                }
                let size = (
                    if width > 0 { width } else { fallback.0 },
                    if height > 0 { height } else { fallback.1 },
                );
                let redraw = layer.configured && layer.size != size;
                layer.size = size;
                layer.configured = true;
                if redraw {
                    state.inputs.push(UiInput::Redraw);
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                if let Some(layer) = state.layers.iter_mut().find(|l| l.layer.id() == proxy.id()) {
                    layer.closed = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. })
            && let Some(index) = state.pending_frames.iter().position(|id| *id == proxy.id())
        {
            state.pending_frames.remove(index);
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release)
            && let Some(index) = state.buffers.iter().position(|b| b.id == proxy.id())
        {
            let held = state.buffers.remove(index);
            held.buffer.destroy();
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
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
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(proxy.get_pointer(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(proxy.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => state.pointer_focus = Some((surface.id(), surface_x, surface_y)),
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                if let Some((_, x, y)) = &mut state.pointer_focus {
                    *x = surface_x;
                    *y = surface_y;
                }
            }
            wl_pointer::Event::Leave { .. } => state.pointer_focus = None,
            wl_pointer::Event::Button {
                button,
                state: button_state,
                ..
            } if button == 0x110
                && matches!(button_state, WEnum::Value(wl_pointer::ButtonState::Pressed)) =>
            {
                let Some((ref surface, x, y)) = state.pointer_focus else {
                    return;
                };
                let Some(layer) = state.layers.iter().find(|l| &l.surface.id() == surface) else {
                    return;
                };
                if state.host.as_ref() != Some(surface) {
                    return;
                }
                let Some((ox, oy)) = state.outputs[layer.output].position else {
                    return;
                };
                let (lx, ly) = pill_click_position((ox, oy), (x, y), state.pill_bounds);
                state.inputs.push(UiInput::Click(lx, ly));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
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
                if matches!(format, WEnum::Value(wl_keyboard::KeymapFormat::XkbV1)) {
                    let Some(size) = usize::try_from(size).ok().filter(|size| *size <= 1 << 22)
                    else {
                        tracing::warn!("Wayland HUD: ignoring oversized xkb keymap");
                        return;
                    };
                    let file = File::from(fd);
                    let mut bytes = vec![0u8; size];
                    if let Err(error) = file.read_exact_at(&mut bytes, 0) {
                        tracing::warn!("Wayland HUD: cannot read xkb keymap: {error}");
                        return;
                    }
                    if let Some(xkb) = state.xkb.as_mut()
                        && let Err(error) = xkb.set_keymap(&bytes)
                    {
                        tracing::warn!("Wayland HUD: {error}");
                    }
                }
            }
            wl_keyboard::Event::Enter { surface, .. } => {
                state.keyboard_focus = Some(surface.id());
            }
            wl_keyboard::Event::Leave { .. } => {
                state.keyboard_focus = None;
                if state.editing {
                    state.inputs.push(UiInput::FocusLost);
                }
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(wl_keyboard::KeyState::Pressed),
                ..
            } => {
                if state.keyboard_focus.is_none() {
                    return;
                }
                let Some(xkb) = state.xkb.as_ref() else {
                    return;
                };
                if xkb.has_modifier(c"Control")
                    || xkb.has_modifier(c"Mod1")
                    || xkb.has_modifier(c"Mod4")
                {
                    return;
                }
                let sym = xkb.one_sym(key);
                match sym {
                    0xff0d | 0xff8d => state.inputs.push(UiInput::Enter),
                    0xff08 => state.inputs.push(UiInput::Backspace),
                    0xff1b => state.inputs.push(UiInput::Escape),
                    _ => {
                        let text = xkb.text(key);
                        if !text.is_empty() && text.chars().all(|ch| !ch.is_control()) {
                            state.inputs.push(UiInput::Text(text));
                        }
                    }
                }
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(xkb) = state.xkb.as_mut() {
                    xkb.update_mask(mods_depressed, mods_latched, mods_locked, group);
                }
            }
            _ => {}
        }
    }
}

pub(super) struct Windows {
    conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    visible: bool,
    editing_host: Option<usize>,
}

impl Windows {
    pub(super) fn new() -> Result<Self, OverlayError> {
        let conn = Connection::connect_to_env()
            .map_err(|e| unavailable(format!("Wayland connection: {e}")))?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)
            .map_err(|e| unavailable(format!("Wayland registry: {e}")))?;
        let qh = queue.handle();
        let compositor: wl_compositor::WlCompositor = globals
            .bind(&qh, 1..=4, ())
            .map_err(|e| unavailable(format!("wl_compositor: {e}")))?;
        let layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 = globals
            .bind(&qh, 1..=4, ())
            .map_err(|e| unavailable(format!("wlr-layer-shell: {e}")))?;
        let shm: wl_shm::WlShm = globals
            .bind(&qh, 1..=1, ())
            .map_err(|e| unavailable(format!("wl_shm: {e}")))?;
        let xdg_output_manager: zxdg_output_manager_v1::ZxdgOutputManagerV1 = globals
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
            let xdg = xdg_output_manager.get_xdg_output(&output, &qh, ());
            outputs.push(Output {
                output,
                xdg,
                name: format!("output-{}", global.name),
                position: None,
                size: None,
            });
        }
        if outputs.is_empty() {
            return Err(unavailable("no Wayland outputs"));
        }
        let seat = globals.bind(&qh, 1..=5, ()).ok();
        let xkb = Xkb::new();
        let mut state = State {
            compositor: compositor.clone(),
            layer_shell: layer_shell.clone(),
            shm: shm.clone(),
            outputs,
            layers: Vec::new(),
            buffers: Vec::new(),
            _seat: seat,
            pointer: None,
            keyboard: None,
            pointer_focus: None,
            keyboard_focus: None,
            pill_bounds: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            host: None,
            inputs: Vec::new(),
            xkb,
            editing: false,
            pending_frames: Vec::new(),
        };
        queue
            .roundtrip(&mut state)
            .map_err(|e| backend(format!("Wayland output setup: {e}")))?;
        let output_count = state.outputs.len();
        for index in 0..output_count {
            let output = state.outputs[index].output.clone();
            let surface = state.compositor.create_surface(&qh, ());
            let layer = state.layer_shell.get_layer_surface(
                &surface,
                Some(&output),
                zwlr_layer_shell_v1::Layer::Overlay,
                "deskdive".into(),
                &qh,
                (),
            );
            layer.set_anchor(
                zwlr_layer_surface_v1::Anchor::Top
                    | zwlr_layer_surface_v1::Anchor::Bottom
                    | zwlr_layer_surface_v1::Anchor::Left
                    | zwlr_layer_surface_v1::Anchor::Right,
            );
            layer.set_size(0, 0);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            let region = state.compositor.create_region(&qh, ());
            surface.set_input_region(Some(&region));
            region.destroy();
            surface.commit();
            state.layers.push(Layer {
                output: index,
                surface,
                layer,
                size: (0, 0),
                canvas: Vec::new(),
                frame: None,
                input_rect: None,
                configured: false,
                closed: false,
            });
        }
        queue
            .roundtrip(&mut state)
            .map_err(|e| backend(format!("Wayland layer setup: {e}")))?;
        compute_workspace(&state.outputs)?;
        Ok(Self {
            conn,
            queue,
            qh,
            state,
            visible: false,
            editing_host: None,
        })
    }

    fn create_buffer(
        &mut self,
        pixels: Option<&[u8]>,
        width: u32,
        height: u32,
    ) -> Result<wl_buffer::WlBuffer, OverlayError> {
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| backend("overlay buffer size overflow"))?;
        if len > (i32::MAX as usize) || pixels.is_some_and(|pixels| pixels.len() != len) {
            return Err(backend("overlay buffer size mismatch"));
        }
        // SAFETY: memfd_create only reads the static NUL-terminated name and
        // returns a new fd or -1.
        let fd = unsafe { libc::memfd_create(c"deskdive-overlay".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(backend(format!(
                "memfd_create: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: fd is a fresh memfd owned by this function.
        let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        file.set_len(len as u64).map_err(backend)?;
        {
            // SAFETY: the memfd is sized to len and not otherwise mapped.
            let mut map = unsafe { MmapMut::map_mut(&file) }.map_err(backend)?;
            if let Some(pixels) = pixels {
                map[..len].copy_from_slice(pixels);
            }
        }
        let pool = self
            .state
            .shm
            .create_pool(file.as_fd(), len as i32, &self.qh, ());
        let stride = (width * 4) as i32;
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride,
            wl_shm::Format::Argb8888,
            &self.qh,
            (),
        );
        pool.destroy();
        self.state.buffers.push(ShmBuffer {
            buffer: buffer.clone(),
            id: buffer.id(),
        });
        Ok(buffer)
    }

    fn attach(
        &mut self,
        index: usize,
        pixels: &[u8],
        width: u32,
        height: u32,
        input: Option<(i32, i32, i32, i32)>,
    ) -> Result<(), OverlayError> {
        let buffer = self.create_buffer(Some(pixels), width, height)?;
        let region = self.state.compositor.create_region(&self.qh, ());
        if let Some((x, y, w, h)) = input
            && w > 0
            && h > 0
        {
            region.add(x, y, w, h);
        }
        {
            let layer = &mut self.state.layers[index];
            layer.surface.attach(Some(&buffer), 0, 0);
            layer.surface.set_buffer_scale(1);
            layer.surface.set_input_region(Some(&region));
            layer
                .surface
                .damage_buffer(0, 0, width as i32, height as i32);
            layer.surface.commit();
            layer.input_rect = input;
        }
        region.destroy();
        Ok(())
    }

    fn roundtrip(&mut self) -> Result<(), OverlayError> {
        self.queue
            .roundtrip(&mut self.state)
            .map_err(|e| backend(format!("Wayland overlay roundtrip: {e}")))?;
        Ok(())
    }

    fn wait_for_frames(&mut self, timeout: Duration) -> Result<(), OverlayError> {
        let deadline = Instant::now() + timeout;
        let result = (|| -> Result<(), OverlayError> {
            while !self.state.pending_frames.is_empty() && Instant::now() < deadline {
                self.conn.flush().map_err(backend)?;
                if let Some(guard) = self.conn.prepare_read() {
                    match guard.read() {
                        Ok(_) => {}
                        Err(wayland_client::backend::WaylandError::Io(error))
                            if error.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(error) => {
                            return Err(backend(format!("Wayland overlay frame wait: {error}")));
                        }
                    }
                }
                self.queue
                    .dispatch_pending(&mut self.state)
                    .map_err(|e| backend(format!("Wayland overlay frame dispatch: {e}")))?;
                if !self.state.pending_frames.is_empty() {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            Ok(())
        })();
        self.state.pending_frames.clear();
        result
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        for layer in &self.state.layers {
            layer.layer.destroy();
            layer.surface.destroy();
        }
        let _ = self.conn.flush();
    }
}

fn output_size(output: &Output) -> (u32, u32) {
    output
        .size
        .map(|(width, height)| (width.max(0) as u32, height.max(0) as u32))
        .unwrap_or((0, 0))
}

fn layer_size(layer: &Layer, output: &Output) -> (u32, u32) {
    if layer.size.0 > 0 && layer.size.1 > 0 {
        layer.size
    } else {
        output_size(output)
    }
}

fn compute_workspace(outputs: &[Output]) -> Result<Rect, OverlayError> {
    let mut bounds: Option<Rect> = None;
    for output in outputs {
        let (x, y) = output.position.ok_or_else(|| {
            unavailable(format!("output {} has no logical position", output.name))
        })?;
        let (width, height) = output
            .size
            .ok_or_else(|| unavailable(format!("output {} has no logical size", output.name)))?;
        if width <= 0 || height <= 0 {
            continue;
        }
        let rect = Rect {
            x,
            y,
            width: width as u32,
            height: height as u32,
        };
        bounds = Some(match bounds {
            None => rect,
            Some(old) => union(old, rect),
        });
    }
    bounds.ok_or_else(|| unavailable("Wayland outputs have no usable logical bounds"))
}

fn union(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = (a.x + a.width as i32).max(b.x + b.width as i32);
    let bottom = (a.y + a.height as i32).max(b.y + b.height as i32);
    Rect {
        x,
        y,
        width: (right - x) as u32,
        height: (bottom - y) as u32,
    }
}

fn intersection_area(a: Rect, b: Rect) -> i64 {
    let left = i64::from(a.x).max(i64::from(b.x));
    let top = i64::from(a.y).max(i64::from(b.y));
    let right = (i64::from(a.x) + i64::from(a.width)).min(i64::from(b.x) + i64::from(b.width));
    let bottom = (i64::from(a.y) + i64::from(a.height)).min(i64::from(b.y) + i64::from(b.height));
    if right <= left || bottom <= top {
        0
    } else {
        (right - left) * (bottom - top)
    }
}

fn crop_canvas_rgba(
    canvas: &Pixmap,
    workspace: Rect,
    out: Rect,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    let cw = canvas.width() as i32;
    let ch = canvas.height() as i32;
    let src = canvas.data();
    let x0 = 0.max(workspace.x - out.x);
    let y0 = 0.max(workspace.y - out.y);
    let x1 = (width as i32).min(workspace.x + workspace.width as i32 - out.x);
    let y1 = (height as i32).min(workspace.y + workspace.height as i32 - out.y);
    if x1 <= x0 || y1 <= y0 {
        return pixels;
    }
    let row_bytes = (x1 - x0) as usize * 4;
    for y in y0..y1 {
        let gy = out.y + y - workspace.y;
        if gy < 0 || gy >= ch {
            continue;
        }
        let sx = out.x + x0 - workspace.x;
        if sx < 0 || sx >= cw {
            continue;
        }
        let copy = row_bytes.min((cw - sx) as usize * 4);
        let src_start = (gy as usize * cw as usize + sx as usize) * 4;
        let dst_start = ((y as usize) * width as usize + x0 as usize) * 4;
        pixels[dst_start..dst_start + copy].copy_from_slice(&src[src_start..src_start + copy]);
    }
    pixels
}

fn compose_bgra(
    canvas_rgba: &[u8],
    width: u32,
    height: u32,
    pill: Option<(&Pixmap, i32, i32)>,
) -> Vec<u8> {
    let len = width as usize * height as usize * 4;
    let mut out = vec![0u8; len];
    for (dst, src) in out.chunks_exact_mut(4).zip(canvas_rgba.chunks_exact(4)) {
        dst.copy_from_slice(&[src[2], src[1], src[0], src[3]]);
    }
    if let Some((pill, offset_x, offset_y)) = pill {
        let pill_data = pill.data();
        let pw = pill.width() as i32;
        let ph = pill.height() as i32;
        for py in 0..ph {
            let y = offset_y + py;
            if y < 0 || y >= height as i32 {
                continue;
            }
            for px in 0..pw {
                let x = offset_x + px;
                if x < 0 || x >= width as i32 {
                    continue;
                }
                let si = (py as usize * pw as usize + px as usize) * 4;
                let src = &pill_data[si..si + 4];
                let alpha = u16::from(src[3]);
                if alpha == 0 {
                    continue;
                }
                let di = (y as usize * width as usize + x as usize) * 4;
                let dst = &mut out[di..di + 4];
                let inv = 255 - alpha;
                let source = [src[2], src[1], src[0], src[3]];
                for k in 0..4 {
                    dst[k] = (u16::from(source[k]) + (u16::from(dst[k]) * inv + 127) / 255).min(255)
                        as u8;
                }
            }
        }
    }
    out
}

fn pill_click_position(output: (i32, i32), pointer: (f64, f64), pill: Rect) -> (i32, i32) {
    let global_x = f64::from(output.0) + pointer.0;
    let global_y = f64::from(output.1) + pointer.1;
    (
        (global_x - f64::from(pill.x)).round() as i32,
        (global_y - f64::from(pill.y)).round() as i32,
    )
}

fn pill_input_rect(
    out: Rect,
    surface: (u32, u32),
    pill: Rect,
    host: bool,
) -> Option<(i32, i32, i32, i32)> {
    if !host {
        return None;
    }
    let left = pill.x.max(out.x);
    let top = pill.y.max(out.y);
    let right = (pill.x + pill.width as i32)
        .min(out.x + surface.0 as i32)
        .min(out.x + out.width as i32);
    let bottom = (pill.y + pill.height as i32)
        .min(out.y + surface.1 as i32)
        .min(out.y + out.height as i32);
    if right <= left || bottom <= top {
        return None;
    }
    Some((left - out.x, top - out.y, right - left, bottom - top))
}

impl Surfaces for Windows {
    fn workspace(&self) -> Result<Rect, OverlayError> {
        compute_workspace(&self.state.outputs)
    }

    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        pill_bounds: Rect,
    ) -> Result<(), OverlayError> {
        self.state.pill_bounds = pill_bounds;
        let rects: Vec<Rect> = self
            .state
            .layers
            .iter()
            .map(|layer| {
                let output = &self.state.outputs[layer.output];
                let (x, y) = output.position.unwrap_or((0, 0));
                let (width, height) = layer_size(layer, output);
                Rect {
                    x,
                    y,
                    width,
                    height,
                }
            })
            .collect();
        let host = rects
            .iter()
            .enumerate()
            .filter(|(index, _)| !self.state.layers[*index].closed)
            .max_by_key(|(_, rect)| intersection_area(**rect, pill_bounds))
            .map(|(index, _)| index);
        self.state.host = host
            .and_then(|index| self.state.layers.get(index))
            .map(|l| l.surface.id());

        let count = self.state.layers.len();
        let mut updates = Vec::with_capacity(count);
        for (index, rect) in rects.iter().enumerate().take(count) {
            let rect = *rect;
            let (width, height) = (rect.width, rect.height);
            if width == 0 || height == 0 || self.state.layers[index].closed {
                continue;
            }
            let is_host = host == Some(index);
            if canvas.is_none() && !is_host && self.state.layers[index].frame.is_some() {
                continue;
            }
            let layer = &mut self.state.layers[index];
            let len = width as usize * height as usize * 4;
            if let Some(canvas) = canvas {
                layer.canvas = crop_canvas_rgba(canvas, workspace, rect, width, height);
            } else if layer.canvas.len() != len {
                layer.canvas = vec![0u8; len];
            }
            let pill_offset = (pill_bounds.x - rect.x, pill_bounds.y - rect.y);
            let frame = compose_bgra(
                &layer.canvas,
                width,
                height,
                is_host.then_some((pill, pill_offset.0, pill_offset.1)),
            );
            let input = pill_input_rect(rect, (width, height), pill_bounds, is_host);
            updates.push((index, frame, width, height, input));
        }
        let mut attached = false;
        for (index, frame, width, height, input) in updates {
            if self.visible {
                self.attach(index, &frame, width, height, input)?;
                attached = true;
            }
            self.state.layers[index].frame = Some((width, height, frame));
            self.state.layers[index].input_rect = input;
        }
        if attached {
            self.roundtrip()?;
        }
        Ok(())
    }

    fn set_visible(&mut self, visible: bool) -> Result<(), OverlayError> {
        if self.visible == visible {
            return Ok(());
        }
        if visible {
            let count = self.state.layers.len();
            for index in 0..count {
                if self.state.layers[index].closed {
                    continue;
                }
                let input = self.state.layers[index].input_rect;
                let frame = self.state.layers[index].frame.take();
                if let Some((width, height, pixels)) = frame {
                    let result = self.attach(index, &pixels, width, height, input);
                    self.state.layers[index].frame = Some((width, height, pixels));
                    result?;
                }
            }
            self.roundtrip()?;
            self.visible = true;
        } else {
            // Keep the layer surfaces mapped so their layer and configure
            // state survive, but paint fully transparent pixels and drop the
            // input region so capture sees the desktop underneath.
            let result = (|| -> Result<(), OverlayError> {
                let count = self.state.layers.len();
                for index in 0..count {
                    if self.state.layers[index].closed {
                        continue;
                    }
                    let layer = &self.state.layers[index];
                    let (width, height) = layer_size(layer, &self.state.outputs[layer.output]);
                    if width == 0 || height == 0 {
                        continue;
                    }
                    let buffer = self.create_buffer(None, width, height)?;
                    let region = self.state.compositor.create_region(&self.qh, ());
                    let callback = self.state.layers[index].surface.frame(&self.qh, ());
                    self.state.pending_frames.push(callback.id());
                    let layer = &mut self.state.layers[index];
                    layer.surface.attach(Some(&buffer), 0, 0);
                    layer.surface.set_input_region(Some(&region));
                    layer
                        .surface
                        .damage_buffer(0, 0, width as i32, height as i32);
                    layer.surface.commit();
                    region.destroy();
                }
                Ok(())
            })();
            if let Err(error) = result {
                self.state.pending_frames.clear();
                return Err(error);
            }
            self.wait_for_frames(Duration::from_millis(250))?;
            self.visible = false;
        }
        Ok(())
    }

    fn set_editing(&mut self, editing: bool) -> Result<(), OverlayError> {
        self.state.editing = editing;
        if editing {
            let host = self
                .state
                .host
                .as_ref()
                .and_then(|id| self.state.layers.iter().position(|l| &l.surface.id() == id));
            if let Some(previous) = self.editing_host
                && Some(previous) != host
                && let Some(layer) = self.state.layers.get(previous)
            {
                layer
                    .layer
                    .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
                layer.surface.commit();
            }
            if let Some(index) = host {
                let layer = &self.state.layers[index];
                layer.layer.set_keyboard_interactivity(
                    zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
                );
                layer.surface.commit();
                self.editing_host = Some(index);
            } else {
                self.editing_host = None;
            }
            self.roundtrip()?;
        } else {
            if let Some(index) = self.editing_host.take()
                && let Some(layer) = self.state.layers.get(index)
            {
                layer
                    .layer
                    .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
                layer.surface.commit();
            }
            self.roundtrip()?;
        }
        Ok(())
    }

    fn poll(&mut self) -> Result<Vec<UiInput>, OverlayError> {
        self.conn.flush().map_err(backend)?;
        if let Some(guard) = self.conn.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(error))
                    if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(backend(format!("Wayland overlay read: {error}"))),
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| backend(format!("Wayland overlay dispatch: {e}")))?;
        Ok(std::mem::take(&mut self.state.inputs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_bounds_union_and_intersection_cover_negative_offsets() {
        let a = Rect {
            x: -100,
            y: 0,
            width: 100,
            height: 50,
        };
        let b = Rect {
            x: 0,
            y: -20,
            width: 80,
            height: 70,
        };
        let all = union(a, b);
        assert_eq!(
            all,
            Rect {
                x: -100,
                y: -20,
                width: 180,
                height: 70
            }
        );
        assert_eq!(intersection_area(a, b), 0);
        assert_eq!(intersection_area(a, all), 5000);
    }

    #[test]
    fn canvas_crop_maps_workspace_origin_to_each_output() {
        let mut canvas = Pixmap::new(8, 6).unwrap();
        canvas.data_mut().fill(0);
        // Mark one pixel at workspace (2, 1) in premultiplied RGBA.
        let stride = canvas.width() as usize * 4;
        let offset = stride + 2 * 4;
        canvas.data_mut()[offset..offset + 4].copy_from_slice(&[10, 20, 30, 40]);
        let workspace = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 6,
        };
        let out = Rect {
            x: -2,
            y: -1,
            width: 5,
            height: 3,
        };
        let crop = crop_canvas_rgba(&canvas, workspace, out, 5, 3);
        // Workspace (2,1) lands on output-local (4,2).
        let di = (2 * 5 + 4) * 4;
        assert_eq!(&crop[di..di + 4], &[10, 20, 30, 40]);
        let outside = (0..4).map(|_| 0).collect::<Vec<_>>();
        assert_eq!(&crop[0..4], outside.as_slice());
    }

    #[test]
    fn compose_swizzles_to_argb8888_and_blends_pill_over_canvas() {
        let canvas = [10, 20, 30, 255, 40, 50, 60, 128];
        let mut pill = Pixmap::new(1, 1).unwrap();
        pill.data_mut().copy_from_slice(&[100, 50, 25, 128]);
        let out = compose_bgra(&canvas, 2, 1, Some((&pill, 1, 0)));
        // Pixel 0 stays straight RGBA -> BGRA.
        assert_eq!(&out[0..4], &[30, 20, 10, 255]);
        // Pixel 1 is premultiplied source-over: src + dst * (1 - alpha).
        let blend =
            |src: u8, dst: u8| (u16::from(src) + (u16::from(dst) * 127 + 127) / 255).min(255) as u8;
        assert_eq!(out[4], blend(25, 60));
        assert_eq!(out[5], blend(50, 50));
        assert_eq!(out[6], blend(100, 40));
        assert_eq!(out[7], blend(128, 128));
    }

    #[test]
    fn pointer_coordinates_become_pill_local_clicks() {
        let output = (1434, 1600);
        let pill = Rect {
            x: 1500,
            y: 1618,
            width: 512,
            height: 56,
        };
        assert_eq!(pill_click_position(output, (100.0, 40.0), pill), (34, 22));
        assert_eq!(pill_click_position(output, (50.4, 18.2), pill), (-16, 0));
    }

    #[test]
    fn input_region_is_only_the_pill_on_its_host_output() {
        let output = Rect {
            x: 100,
            y: 50,
            width: 200,
            height: 100,
        };
        let pill = Rect {
            x: 150,
            y: 40,
            width: 80,
            height: 30,
        };
        assert_eq!(
            pill_input_rect(output, (200, 100), pill, true),
            Some((50, 0, 80, 20))
        );
        assert_eq!(pill_input_rect(output, (200, 100), pill, false), None);
    }
}
