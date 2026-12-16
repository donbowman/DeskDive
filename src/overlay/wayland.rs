//! Software-rendered HUD on Wayland, using a full-output layer-shell surface
//! per output. The canvas has no input region; only the Pill rectangle accepts
//! pointer input, and keyboard focus is requested exclusively while editing.
//!
//! Captures are mapped from the native per-output pixel grid (as reported by
//! the KDE ScreenShot2 backend) onto the compositor's logical output layout.
//! Output hotplug, removal and resizing rebuild the layer set and force a full
//! canvas redraw.

use std::ffi::CStr;
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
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

#[cfg(test)]
const INIT_TIMEOUT: Duration = Duration::from_millis(450);
#[cfg(not(test))]
const INIT_TIMEOUT: Duration = Duration::from_secs(3);
const SYNC_TIMEOUT: Duration = Duration::from_millis(500);
const HIDE_FRAME_TIMEOUT: Duration = Duration::from_millis(250);

fn backend(error: impl std::fmt::Display) -> OverlayError {
    OverlayError::Backend(error.to_string())
}

fn unavailable(error: impl std::fmt::Display) -> OverlayError {
    OverlayError::Unavailable(error.to_string())
}

struct Output {
    global_name: u32,
    output: wl_output::WlOutput,
    xdg: zxdg_output_v1::ZxdgOutputV1,
    name: String,
    position: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
    mode: Option<(u32, u32)>,
    quarter_turn: bool,
    integer_scale: i32,
    scale: f64,
    native_bounds: Option<Rect>,
}

impl Output {
    fn logical_rect(&self) -> Option<Rect> {
        let (x, y) = self.position?;
        let (width, height) = self.logical_size?;
        if width <= 0 || height <= 0 {
            return None;
        }
        Some(Rect {
            x,
            y,
            width: width as u32,
            height: height as u32,
        })
    }

    fn native_size(&self) -> Option<(u32, u32)> {
        match self.mode {
            Some((w, h)) if self.quarter_turn => Some((h, w)),
            Some((w, h)) => Some((w, h)),
            None => {
                let (width, height) = self.logical_size?;
                if width <= 0 || height <= 0 {
                    return None;
                }
                let scale = f64::from(self.integer_scale.max(1));
                Some((
                    (f64::from(width) * scale).round() as u32,
                    (f64::from(height) * scale).round() as u32,
                ))
            }
        }
        .filter(|(w, h)| *w > 0 && *h > 0)
    }
}

struct Layer {
    output: u32,
    surface: wl_surface::WlSurface,
    layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    size: (u32, u32),
    canvas: Vec<u8>,
    frame: Option<(u32, u32, Vec<u8>)>,
    input_rect: Option<(i32, i32, i32, i32)>,
    configured: bool,
    pill_drawn: bool,
}

struct ShmBuffer {
    buffer: wl_buffer::WlBuffer,
    id: wayland_client::backend::ObjectId,
}

#[derive(Clone)]
struct Displayed {
    host: wayland_client::backend::ObjectId,
    bounds: Rect,
    revision: u64,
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

    fn clear(&mut self) {
        if let Some(state) = self.state.take() {
            // SAFETY: state was returned by xkb_state_new and is owned by Self.
            unsafe { (self.handle.xkb_state_unref)(state) };
        }
        if let Some(keymap) = self.keymap.take() {
            // SAFETY: keymap was returned by xkb_keymap_new_from_string and is owned by Self.
            unsafe { (self.handle.xkb_keymap_unref)(keymap) };
        }
    }

    fn is_usable(&self) -> bool {
        self.keymap.is_some() && self.state.is_some()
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
        self.clear();
        // SAFETY: context was returned by xkb_context_new and is owned by Self.
        unsafe { (self.handle.xkb_context_unref)(self.context) };
    }
}

struct State {
    compositor: wl_compositor::WlCompositor,
    layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1,
    shm: wl_shm::WlShm,
    xdg_output_manager: zxdg_output_manager_v1::ZxdgOutputManagerV1,
    outputs: Vec<Output>,
    layers: Vec<Layer>,
    buffers: Vec<ShmBuffer>,
    _seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer_focus: Option<(wayland_client::backend::ObjectId, f64, f64)>,
    keyboard_focus: Option<wayland_client::backend::ObjectId>,
    host: Option<wayland_client::backend::ObjectId>,
    inputs: Vec<UiInput>,
    xkb: Option<Xkb>,
    editing: bool,
    editing_host: Option<wayland_client::backend::ObjectId>,
    pending_frames: Vec<(
        wayland_client::backend::ObjectId,
        wayland_client::backend::ObjectId,
    )>,
    pending_sync: Vec<wayland_client::backend::ObjectId>,
    displayed: Option<Displayed>,
    desired_display: Option<Displayed>,
    needs_redraw: bool,
    initialized: bool,
}

impl State {
    fn output_index(&self, global: u32) -> Option<usize> {
        self.outputs.iter().position(|o| o.global_name == global)
    }

    fn layer_index(&self, surface: &wayland_client::backend::ObjectId) -> Option<usize> {
        self.layers.iter().position(|l| &l.surface.id() == surface)
    }

    fn live_output_rects(&self) -> Vec<(u32, Rect)> {
        self.outputs
            .iter()
            .filter_map(|output| {
                let logical = output.logical_rect()?;
                self.layers
                    .iter()
                    .any(|layer| layer.output == output.global_name && layer.configured)
                    .then_some((output.global_name, logical))
            })
            .collect()
    }

    fn workspace(&self) -> Result<Rect, OverlayError> {
        let mut bounds: Option<Rect> = None;
        for (_, rect) in self.live_output_rects() {
            bounds = Some(match bounds {
                None => rect,
                Some(old) => union(old, rect),
            });
        }
        bounds.ok_or_else(|| unavailable("Wayland outputs have no usable logical bounds"))
    }

    fn anchor_output(&self) -> Option<&Output> {
        let mut active: Vec<&Output> = self
            .outputs
            .iter()
            .filter(|output| {
                output.logical_rect().is_some()
                    && self
                        .layers
                        .iter()
                        .any(|layer| layer.output == output.global_name && layer.configured)
            })
            .collect();
        active.sort_by(|a, b| {
            let (ra, rb) = (a.logical_rect().unwrap(), b.logical_rect().unwrap());
            (ra.x, ra.y, &a.name).cmp(&(rb.x, rb.y, &b.name))
        });
        active.into_iter().next()
    }

    fn pill_workspace(&self, fallback: Rect) -> Rect {
        let Some(output) = self.anchor_output() else {
            return fallback;
        };
        let Some(logical) = output.logical_rect() else {
            return fallback;
        };
        let (width, height) = self
            .layers
            .iter()
            .find(|layer| layer.output == output.global_name && layer.configured)
            .map(|layer| layer.size)
            .unwrap_or((logical.width, logical.height));
        Rect {
            x: logical.x,
            y: logical.y,
            width: width.min(fallback.width),
            height: height.min(fallback.height),
        }
    }

    fn mark_redraw(&mut self) {
        self.needs_redraw = true;
        if self.initialized
            && !self
                .inputs
                .iter()
                .any(|input| matches!(input, UiInput::Redraw))
        {
            self.inputs.push(UiInput::Redraw);
        }
    }

    fn xkb_usable(&self) -> bool {
        self.keyboard.is_some() && self.xkb.as_ref().is_some_and(Xkb::is_usable)
    }

    fn release_editing_host(&mut self) -> bool {
        let Some(host) = self.editing_host.take() else {
            return false;
        };
        if let Some(layer) = self.layers.iter().find(|layer| layer.surface.id() == host) {
            layer
                .layer
                .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            layer.surface.commit();
            return true;
        }
        false
    }

    fn cancel_editing(&mut self) {
        let was_editing = self.editing;
        self.release_editing_host();
        self.editing = false;
        if was_editing {
            self.inputs.push(UiInput::FocusLost);
        }
    }

    fn invalidate_keymap(&mut self) {
        if let Some(xkb) = self.xkb.as_mut() {
            xkb.clear();
        }
        self.cancel_editing();
    }

    fn update_editing_focus(&mut self) -> bool {
        if !self.editing {
            return false;
        }
        if !self.xkb_usable() || self.host.is_none() {
            self.cancel_editing();
            return false;
        }
        let target = self.host.clone().unwrap();
        if self.editing_host.as_ref() == Some(&target) {
            return false;
        }
        let mut changed = self.release_editing_host();
        if let Some(layer) = self
            .layers
            .iter()
            .find(|layer| layer.surface.id() == target)
        {
            layer.layer.set_keyboard_interactivity(
                zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
            );
            layer.surface.commit();
            self.editing_host = Some(target);
            changed = true;
        } else {
            self.editing = false;
            self.inputs.push(UiInput::FocusLost);
        }
        changed
    }

    fn remove_layer_at(&mut self, index: usize) -> bool {
        if index >= self.layers.len() {
            return false;
        }
        let layer = self.layers.remove(index);
        let id = layer.surface.id();
        let was_editing_host = self.editing_host.as_ref() == Some(&id);
        if was_editing_host {
            self.editing_host = None;
        }
        if self.host.as_ref() == Some(&id) {
            self.host = None;
        }
        if self
            .pointer_focus
            .as_ref()
            .is_some_and(|(surface, _, _)| surface == &id)
        {
            self.pointer_focus = None;
        }
        if self
            .keyboard_focus
            .as_ref()
            .is_some_and(|surface| surface == &id)
        {
            self.keyboard_focus = None;
        }
        if self
            .displayed
            .as_ref()
            .is_some_and(|displayed| displayed.host == id)
        {
            self.displayed = None;
        }
        if self
            .desired_display
            .as_ref()
            .is_some_and(|displayed| displayed.host == id)
        {
            self.desired_display = None;
        }
        self.pending_frames.retain(|(surface, _)| surface != &id);
        if self.editing && was_editing_host {
            self.editing = false;
            self.inputs.push(UiInput::FocusLost);
        }
        layer.layer.destroy();
        layer.surface.destroy();
        true
    }

    fn remove_output(&mut self, global: u32) -> bool {
        let Some(index) = self.output_index(global) else {
            return false;
        };
        while let Some(layer_index) = self.layers.iter().position(|layer| layer.output == global) {
            self.remove_layer_at(layer_index);
        }
        let output = self.outputs.remove(index);
        output.xdg.destroy();
        if output.output.version() >= 3 {
            output.output.release();
        }
        true
    }

    fn recompute_geometry(&mut self) -> bool {
        let mut changed = false;
        let mut facts = Vec::new();
        for (index, output) in self.outputs.iter_mut().enumerate() {
            let Some(logical) = output.logical_rect() else {
                if output.native_bounds.take().is_some() {
                    changed = true;
                }
                continue;
            };
            let Some(native) = output.native_size() else {
                if output.native_bounds.take().is_some() {
                    changed = true;
                }
                continue;
            };
            let sx = f64::from(native.0) / f64::from(logical.width);
            let sy = f64::from(native.1) / f64::from(logical.height);
            let scale = (sx + sy) / 2.0;
            if !scale.is_finite() || scale <= 0.0 || (sx - sy).abs() > 0.1 {
                if output.native_bounds.take().is_some() {
                    changed = true;
                }
                continue;
            }
            output.scale = scale;
            facts.push(Fact {
                index,
                name: output.name.clone(),
                logical,
                native,
                scale,
            });
        }
        let placed = place_native_bounds(&facts);
        for (index, output) in self.outputs.iter_mut().enumerate() {
            let next = placed
                .iter()
                .find(|(i, _)| *i == index)
                .map(|(_, rect)| *rect);
            if output.native_bounds != next {
                output.native_bounds = next;
                changed = true;
            }
        }
        changed
    }

    fn ensure_layers(&mut self, qh: &QueueHandle<Self>) -> bool {
        let pending: Vec<(usize, u32, wl_output::WlOutput)> = self
            .outputs
            .iter()
            .enumerate()
            .filter(|(_, output)| {
                output.logical_rect().is_some()
                    && !self
                        .layers
                        .iter()
                        .any(|layer| layer.output == output.global_name)
            })
            .map(|(index, output)| (index, output.global_name, output.output.clone()))
            .collect();
        let mut created = false;
        for (_, global_name, output) in pending {
            let surface = self.compositor.create_surface(qh, ());
            let layer = self.layer_shell.get_layer_surface(
                &surface,
                Some(&output),
                zwlr_layer_shell_v1::Layer::Overlay,
                "deskdive".into(),
                qh,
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
            let region = self.compositor.create_region(qh, ());
            surface.set_input_region(Some(&region));
            region.destroy();
            surface.commit();
            self.layers.push(Layer {
                output: global_name,
                surface,
                layer,
                size: (0, 0),
                canvas: Vec::new(),
                frame: None,
                input_rect: None,
                configured: false,
                pill_drawn: false,
            });
            created = true;
        }
        created
    }

    fn sync_outputs(&mut self, qh: &QueueHandle<Self>) {
        let geometry_changed = self.recompute_geometry();
        let layers_created = self.ensure_layers(qh);
        if geometry_changed || layers_created {
            if layers_created && !self.layers.iter().any(|layer| layer.configured) {
                self.needs_redraw = true;
            } else {
                self.mark_redraw();
            }
        }
    }
}

struct Fact {
    index: usize,
    name: String,
    logical: Rect,
    native: (u32, u32),
    scale: f64,
}

fn place_native_bounds(facts: &[Fact]) -> Vec<(usize, Rect)> {
    if facts.is_empty() {
        return Vec::new();
    }
    let left = facts.iter().map(|f| f.logical.x).min().unwrap();
    let top = facts.iter().map(|f| f.logical.y).min().unwrap();
    let mut peak_x = 0.0_f64;
    let mut peak_y = 0.0_f64;
    for fact in facts {
        peak_x = peak_x
            .max(fact.scale)
            .max(f64::from(fact.native.0) / f64::from(fact.logical.width));
        peak_y = peak_y
            .max(fact.scale)
            .max(f64::from(fact.native.1) / f64::from(fact.logical.height));
    }
    let mut ordered: Vec<&Fact> = facts.iter().collect();
    ordered.sort_by(|a, b| {
        (a.logical.x, a.logical.y, &a.name).cmp(&(b.logical.x, b.logical.y, &b.name))
    });
    ordered
        .into_iter()
        .map(|fact| {
            let x = ((i64::from(fact.logical.x) - i64::from(left)) as f64 * peak_x).ceil() as i32;
            let y = ((i64::from(fact.logical.y) - i64::from(top)) as f64 * peak_y).ceil() as i32;
            (
                fact.index,
                Rect {
                    x,
                    y,
                    width: fact.native.0,
                    height: fact.native.1,
                },
            )
        })
        .collect()
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_output" => {
                let output: wl_output::WlOutput = registry.bind(name, version.min(4), qh, ());
                let xdg = state.xdg_output_manager.get_xdg_output(&output, qh, ());
                state.outputs.push(Output {
                    global_name: name,
                    output,
                    xdg,
                    name: format!("output-{name}"),
                    position: None,
                    logical_size: None,
                    mode: None,
                    quarter_turn: false,
                    integer_scale: 1,
                    scale: 1.0,
                    native_bounds: None,
                });
            }
            wl_registry::Event::GlobalRemove { name } if state.remove_output(name) => {
                state.sync_outputs(qh);
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: wl_region::WlRegion);
delegate_noop!(State: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: zwlr_layer_shell_v1::ZwlrLayerShellV1);

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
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
                    && width > 0
                    && height > 0
                {
                    output.mode = Some((width as u32, height as u32));
                }
            }
            wl_output::Event::Scale { factor } => {
                output.integer_scale = factor.max(1);
            }
            wl_output::Event::Name { name } if !name.is_empty() => {
                output.name = name;
            }
            _ => {}
        }
        state.sync_outputs(qh);
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.iter_mut().find(|o| o.xdg.id() == proxy.id()) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => output.position = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.logical_size = Some((width, height))
            }
            zxdg_output_v1::Event::Name { name } if !name.is_empty() => output.name = name,
            _ => {}
        }
        state.sync_outputs(qh);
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
                let output_index = state
                    .outputs
                    .iter()
                    .position(|o| o.global_name == state.layers[index].output);
                let fallback = output_index
                    .and_then(|i| state.outputs[i].logical_rect())
                    .map(|rect| (rect.width, rect.height))
                    .unwrap_or((0, 0));
                let size = (
                    if width > 0 { width } else { fallback.0 },
                    if height > 0 { height } else { fallback.1 },
                );
                if size.0 == 0 || size.1 == 0 {
                    return;
                }
                let was_configured = state.layers[index].configured;
                let old_size = state.layers[index].size;
                state.layers[index].size = size;
                state.layers[index].configured = true;
                if !was_configured || old_size != size {
                    if was_configured {
                        state.layers[index].canvas.clear();
                    }
                    state.mark_redraw();
                    if !was_configured
                        && state.initialized
                        && !state
                            .inputs
                            .iter()
                            .any(|input| matches!(input, UiInput::Redraw))
                    {
                        state.inputs.push(UiInput::Redraw);
                    }
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                if let Some(index) = state.layers.iter().position(|l| l.layer.id() == proxy.id())
                    && state.remove_layer_at(index)
                {
                    state.mark_redraw();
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
        if matches!(event, wl_callback::Event::Done { .. }) {
            if let Some(index) = state
                .pending_frames
                .iter()
                .position(|(_, id)| *id == proxy.id())
            {
                state.pending_frames.remove(index);
            }
            if let Some(index) = state.pending_sync.iter().position(|id| *id == proxy.id()) {
                state.pending_sync.remove(index);
            }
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

fn release_keyboard(state: &mut State) {
    if let Some(keyboard) = state.keyboard.take()
        && keyboard.version() >= 3
    {
        keyboard.release();
    }
    state.keyboard_focus = None;
    if let Some(xkb) = state.xkb.as_mut() {
        xkb.clear();
    }
    state.cancel_editing();
}

fn release_pointer(state: &mut State) {
    if let Some(pointer) = state.pointer.take()
        && pointer.version() >= 3
    {
        pointer.release();
    }
    state.pointer_focus = None;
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
            if caps.contains(wl_seat::Capability::Pointer) {
                if state.pointer.is_none() {
                    state.pointer = Some(proxy.get_pointer(qh, ()));
                }
            } else {
                release_pointer(state);
            }
            if caps.contains(wl_seat::Capability::Keyboard) {
                if state.keyboard.is_none() {
                    state.keyboard = Some(proxy.get_keyboard(qh, ()));
                }
            } else {
                release_keyboard(state);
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
                let Some(displayed) = state.displayed.as_ref() else {
                    return;
                };
                if &displayed.host != surface {
                    return;
                }
                let Some(layer_index) = state.layer_index(surface) else {
                    return;
                };
                let Some(output) = state
                    .outputs
                    .iter()
                    .find(|o| o.global_name == state.layers[layer_index].output)
                else {
                    return;
                };
                let Some((ox, oy)) = output.position else {
                    return;
                };
                let (lx, ly) = pill_click_position((ox, oy), (x, y), displayed.bounds);
                state.inputs.push(UiInput::Click {
                    x: lx,
                    y: ly,
                    revision: Some(displayed.revision),
                });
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
                let mut usable = false;
                if matches!(format, WEnum::Value(wl_keyboard::KeymapFormat::XkbV1)) {
                    if let Some(size) = usize::try_from(size).ok().filter(|size| *size <= 1 << 22) {
                        let file = File::from(fd);
                        let mut bytes = vec![0u8; size];
                        if let Err(error) = file.read_exact_at(&mut bytes, 0) {
                            tracing::warn!("Wayland HUD: cannot read xkb keymap: {error}");
                        } else if let Some(xkb) = state.xkb.as_mut() {
                            xkb.clear();
                            match xkb.set_keymap(&bytes) {
                                Ok(()) => usable = xkb.is_usable(),
                                Err(error) => tracing::warn!("Wayland HUD: {error}"),
                            }
                        }
                    } else {
                        tracing::warn!("Wayland HUD: ignoring oversized xkb keymap");
                    }
                }
                if !usable {
                    state.invalidate_keymap();
                }
            }
            wl_keyboard::Event::Enter { surface, .. } => {
                state.keyboard_focus = Some(surface.id());
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                let surface = surface.id();
                if state.keyboard_focus.as_ref() == Some(&surface) {
                    state.keyboard_focus = None;
                }
                if state.editing && state.editing_host.as_ref() == Some(&surface) {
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
                if !state.xkb_usable() {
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

struct PreparedAttach {
    index: usize,
    buffer: wl_buffer::WlBuffer,
    region: wl_region::WlRegion,
    width: u32,
    height: u32,
}

pub(super) struct Windows {
    conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    visible: bool,
    #[cfg(test)]
    fail_buffer_after: Option<usize>,
}

impl Windows {
    pub(super) fn new() -> Result<Self, OverlayError> {
        let conn = Connection::connect_to_env()
            .map_err(|e| unavailable(format!("Wayland connection: {e}")))?;
        Self::with_connection(conn)
    }

    fn with_connection(conn: Connection) -> Result<Self, OverlayError> {
        let (globals, queue) = registry_queue_init::<State>(&conn)
            .map_err(|e| unavailable(format!("Wayland registry: {e}")))?;
        let qh = queue.handle();
        let compositor: wl_compositor::WlCompositor = globals
            .bind(&qh, 4..=4, ())
            .map_err(|e| unavailable(format!("wl_compositor v4: {e}")))?;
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
                global_name: global.name,
                output,
                xdg,
                name: format!("output-{}", global.name),
                position: None,
                logical_size: None,
                mode: None,
                quarter_turn: false,
                integer_scale: 1,
                scale: 1.0,
                native_bounds: None,
            });
        }
        if outputs.is_empty() {
            return Err(unavailable("no Wayland outputs"));
        }
        let seat = globals.bind(&qh, 3..=5, ()).ok();
        let xkb = Xkb::new();
        let state = State {
            compositor,
            layer_shell,
            shm,
            xdg_output_manager,
            outputs,
            layers: Vec::new(),
            buffers: Vec::new(),
            _seat: seat,
            pointer: None,
            keyboard: None,
            pointer_focus: None,
            keyboard_focus: None,
            host: None,
            inputs: Vec::new(),
            xkb,
            editing: false,
            editing_host: None,
            pending_frames: Vec::new(),
            pending_sync: Vec::new(),
            displayed: None,
            desired_display: None,
            needs_redraw: true,
            initialized: false,
        };
        let mut windows = Self {
            conn,
            queue,
            qh,
            state,
            visible: false,
            #[cfg(test)]
            fail_buffer_after: None,
        };
        windows.sync_within(INIT_TIMEOUT)?;
        windows.state.ensure_layers(&windows.qh);
        if windows.state.layers.is_empty() {
            return Err(unavailable("Wayland outputs have no usable logical bounds"));
        }
        windows.wait_configured(INIT_TIMEOUT)?;
        windows.state.sync_outputs(&windows.qh);
        windows.state.initialized = true;
        windows.state.inputs.clear();
        Ok(windows)
    }

    fn create_buffer(
        &mut self,
        pixels: Option<&[u8]>,
        width: u32,
        height: u32,
    ) -> Result<wl_buffer::WlBuffer, OverlayError> {
        #[cfg(test)]
        if let Some(remaining) = self.fail_buffer_after.as_mut() {
            if *remaining == 0 {
                return Err(backend("injected overlay buffer allocation failure"));
            }
            *remaining -= 1;
        }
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

    fn discard_buffer(&mut self, buffer: &wl_buffer::WlBuffer) {
        if let Some(index) = self.state.buffers.iter().position(|b| b.id == buffer.id()) {
            let held = self.state.buffers.remove(index);
            held.buffer.destroy();
        }
    }

    fn prepare_attach(
        &mut self,
        index: usize,
        pixels: Option<&[u8]>,
        width: u32,
        height: u32,
        input: Option<(i32, i32, i32, i32)>,
    ) -> Result<PreparedAttach, OverlayError> {
        let buffer = self.create_buffer(pixels, width, height)?;
        let region = self.state.compositor.create_region(&self.qh, ());
        if let Some((x, y, w, h)) = input
            && w > 0
            && h > 0
        {
            region.add(x, y, w, h);
        }
        Ok(PreparedAttach {
            index,
            buffer,
            region,
            width,
            height,
        })
    }

    fn discard_prepared(&mut self, prepared: Vec<PreparedAttach>) {
        for item in prepared {
            item.region.destroy();
            self.discard_buffer(&item.buffer);
        }
    }

    fn commit_prepared(&mut self, prepared: &PreparedAttach) {
        let layer = &mut self.state.layers[prepared.index];
        layer.surface.attach(Some(&prepared.buffer), 0, 0);
        layer.surface.set_buffer_scale(1);
        layer.surface.set_input_region(Some(&prepared.region));
        layer
            .surface
            .damage_buffer(0, 0, prepared.width as i32, prepared.height as i32);
        layer.surface.commit();
    }

    fn pump_for(
        &mut self,
        timeout: Duration,
        mut done: impl FnMut(&State) -> bool,
    ) -> Result<bool, OverlayError> {
        let deadline = Instant::now() + timeout;
        loop {
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(|e| backend(format!("Wayland overlay dispatch: {e}")))?;
            if done(&self.state) {
                return Ok(true);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            self.conn.flush().map_err(backend)?;
            if let Some(guard) = self.conn.prepare_read() {
                let fd = guard.connection_fd().as_raw_fd();
                let mut pollfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let millis = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
                // SAFETY: pollfd is a valid single-entry array for the call.
                let ready = unsafe { libc::poll(&mut pollfd, 1, millis) };
                if ready < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(backend(format!("Wayland overlay poll: {error}")));
                }
                if ready > 0 {
                    match guard.read() {
                        Ok(_) => {}
                        Err(wayland_client::backend::WaylandError::Io(error))
                            if error.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(error) => {
                            return Err(backend(format!("Wayland overlay read: {error}")));
                        }
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn sync_within(&mut self, timeout: Duration) -> Result<(), OverlayError> {
        let callback = self.conn.display().sync(&self.qh, ());
        let id = callback.id();
        self.state.pending_sync.push(id.clone());
        let synced = self.pump_for(timeout, |state| !state.pending_sync.contains(&id))?;
        if !synced {
            if let Some(index) = self.state.pending_sync.iter().position(|p| *p == id) {
                self.state.pending_sync.remove(index);
            }
            return Err(backend("Wayland sync timed out"));
        }
        Ok(())
    }

    fn wait_configured(&mut self, timeout: Duration) -> Result<(), OverlayError> {
        let configured = self.pump_for(timeout, |state| {
            !state.layers.is_empty() && state.layers.iter().all(|layer| layer.configured)
        })?;
        if !configured {
            return Err(unavailable(
                "Wayland layer surface did not receive an initial configure",
            ));
        }
        Ok(())
    }

    fn wait_for_frames(&mut self, timeout: Duration) -> Result<(), OverlayError> {
        let completed = self.pump_for(timeout, |state| state.pending_frames.is_empty())?;
        if !completed {
            self.state.pending_frames.clear();
            return Err(backend("Wayland capture-hide frame timed out"));
        }
        Ok(())
    }

    fn attach_cached_frames(&mut self) -> Result<(), OverlayError> {
        type CachedFrame = (usize, u32, u32, Vec<u8>, Option<(i32, i32, i32, i32)>);
        let frames: Vec<CachedFrame> = self
            .state
            .layers
            .iter()
            .enumerate()
            .filter_map(|(index, layer)| {
                layer.frame.as_ref().map(|(width, height, pixels)| {
                    (index, *width, *height, pixels.clone(), layer.input_rect)
                })
            })
            .collect();
        let mut prepared = Vec::with_capacity(frames.len());
        for (index, width, height, pixels, input) in frames {
            match self.prepare_attach(index, Some(&pixels), width, height, input) {
                Ok(item) => prepared.push(item),
                Err(error) => {
                    self.discard_prepared(prepared);
                    return Err(error);
                }
            }
        }
        for item in &prepared {
            self.commit_prepared(item);
        }
        for item in prepared {
            item.region.destroy();
        }
        Ok(())
    }

    fn roundtrip_or_sync(&mut self) -> Result<(), OverlayError> {
        self.sync_within(SYNC_TIMEOUT)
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
        (global_x - f64::from(pill.x)).floor() as i32,
        (global_y - f64::from(pill.y)).floor() as i32,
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

#[derive(Clone, Debug)]
struct OutputGeometry {
    logical: Rect,
    native_bounds: Rect,
    scale: f64,
}

impl State {
    fn geometries(&self) -> Vec<OutputGeometry> {
        self.outputs
            .iter()
            .filter_map(|output| {
                Some(OutputGeometry {
                    logical: output.logical_rect()?,
                    native_bounds: output.native_bounds?,
                    scale: output.scale,
                })
            })
            .collect()
    }
}

#[derive(Clone, Copy)]
struct MappedPoint {
    x: f64,
    y: f64,
    scale_x: f64,
    scale_y: f64,
}

fn map_native_pixel(
    x: f64,
    y: f64,
    outputs: &[OutputGeometry],
    fallback_scene: Rect,
    workspace: Rect,
) -> MappedPoint {
    for output in outputs {
        let native = output.native_bounds;
        if x >= f64::from(native.x)
            && x < f64::from(native.x + native.width as i32)
            && y >= f64::from(native.y)
            && y < f64::from(native.y + native.height as i32)
        {
            let sx = f64::from(native.width) / f64::from(output.logical.width);
            let sy = f64::from(native.height) / f64::from(output.logical.height);
            return MappedPoint {
                x: f64::from(output.logical.x) + (x - f64::from(native.x)) / sx,
                y: f64::from(output.logical.y) + (y - f64::from(native.y)) / sy,
                scale_x: sx,
                scale_y: sy,
            };
        }
    }
    let sx = f64::from(workspace.width) / f64::from(fallback_scene.width.max(1));
    let sy = f64::from(workspace.height) / f64::from(fallback_scene.height.max(1));
    MappedPoint {
        x: f64::from(workspace.x) + (x - f64::from(fallback_scene.x)) * sx,
        y: f64::from(workspace.y) + (y - f64::from(fallback_scene.y)) * sy,
        scale_x: sx,
        scale_y: sy,
    }
}

fn normalized_in(workspace: Rect, x: f64, y: f64) -> NormPoint {
    let x = (x - f64::from(workspace.x)) / f64::from(workspace.width.saturating_sub(1).max(1));
    let y = (y - f64::from(workspace.y)) / f64::from(workspace.height.saturating_sub(1).max(1));
    NormPoint {
        x: x.clamp(0.0, 1.0),
        y: y.clamp(0.0, 1.0),
    }
}

fn map_scene_to_logical(
    scene: &Scene,
    workspace: Rect,
    outputs: &[OutputGeometry],
) -> Result<Scene, OverlayError> {
    if workspace.width == 0 || workspace.height == 0 {
        return Err(backend("Wayland logical workspace is empty"));
    }
    let native_union = outputs.iter().map(|o| o.native_bounds).reduce(union);
    let use_native = scene.bounds.width > 0
        && scene.bounds.height > 0
        && native_union.is_some_and(|native| {
            scene.bounds == native
                || outputs
                    .iter()
                    .any(|output| output.native_bounds == scene.bounds)
        });
    if !use_native {
        let map_axis = |value: i32, start: i32, size: u32, to_start: i32, to_size: u32| {
            if size <= 1 || to_size <= 1 {
                to_start
            } else {
                to_start
                    + ((i64::from(value - start) * i64::from(to_size - 1)
                        + i64::from(size - 1) / 2)
                        / i64::from(size - 1)) as i32
            }
        };
        let shapes = scene
            .shapes
            .iter()
            .map(|shape| match shape {
                OverlayShape::Box { bounds } => {
                    let x0 = map_axis(
                        bounds.x,
                        scene.bounds.x,
                        scene.bounds.width,
                        workspace.x,
                        workspace.width,
                    );
                    let y0 = map_axis(
                        bounds.y,
                        scene.bounds.y,
                        scene.bounds.height,
                        workspace.y,
                        workspace.height,
                    );
                    let x1 = map_axis(
                        bounds.x + bounds.width as i32,
                        scene.bounds.x,
                        scene.bounds.width,
                        workspace.x,
                        workspace.width,
                    );
                    let y1 = map_axis(
                        bounds.y + bounds.height as i32,
                        scene.bounds.y,
                        scene.bounds.height,
                        workspace.y,
                        workspace.height,
                    );
                    OverlayShape::Box {
                        bounds: Rect {
                            x: x0,
                            y: y0,
                            width: (x1 - x0).max(1) as u32,
                            height: (y1 - y0).max(1) as u32,
                        },
                    }
                }
                other => other.clone(),
            })
            .collect();
        return Ok(Scene {
            bounds: workspace,
            shapes,
            ..scene.clone()
        });
    }
    let map_point = |p: NormPoint| -> Result<NormPoint, OverlayError> {
        p.to_pixel(scene.bounds)
            .map_err(|e| OverlayError::Backend(e.to_string()))
            .map(|(x, y)| {
                let mapped =
                    map_native_pixel(f64::from(x), f64::from(y), outputs, scene.bounds, workspace);
                normalized_in(workspace, mapped.x, mapped.y)
            })
    };
    let mut shapes = Vec::with_capacity(scene.shapes.len());
    for shape in &scene.shapes {
        shapes.push(match shape {
            OverlayShape::Circle { center, radius_px } => {
                let mapped = map_point(*center)?;
                let (x, y) = center
                    .to_pixel(scene.bounds)
                    .map_err(|e| OverlayError::Backend(e.to_string()))?;
                let scale = outputs
                    .iter()
                    .find(|o| {
                        let b = o.native_bounds;
                        x >= b.x
                            && y >= b.y
                            && x < b.x + b.width as i32
                            && y < b.y + b.height as i32
                    })
                    .map_or(1.0, |o| o.scale);
                OverlayShape::Circle {
                    center: mapped,
                    radius_px: (*radius_px / scale).max(1.0),
                }
            }
            OverlayShape::Box { bounds } => {
                let start = map_native_pixel(
                    f64::from(bounds.x),
                    f64::from(bounds.y),
                    outputs,
                    scene.bounds,
                    workspace,
                );
                let end = if bounds.width > 0 && bounds.height > 0 {
                    let last = map_native_pixel(
                        f64::from(bounds.x + bounds.width as i32 - 1),
                        f64::from(bounds.y + bounds.height as i32 - 1),
                        outputs,
                        scene.bounds,
                        workspace,
                    );
                    (last.x + 1.0 / last.scale_x, last.y + 1.0 / last.scale_y)
                } else {
                    (start.x, start.y)
                };
                OverlayShape::Box {
                    bounds: Rect {
                        x: start.x.round() as i32,
                        y: start.y.round() as i32,
                        width: ((end.0 - start.x).round() as i64)
                            .clamp(1, i64::from(workspace.width))
                            as u32,
                        height: ((end.1 - start.y).round() as i64)
                            .clamp(1, i64::from(workspace.height))
                            as u32,
                    },
                }
            }
            OverlayShape::Arrow { from, to } => OverlayShape::Arrow {
                from: map_point(*from)?,
                to: map_point(*to)?,
            },
            OverlayShape::Label { at, text } => OverlayShape::Label {
                at: map_point(*at)?,
                text: text.clone(),
            },
        });
    }
    Ok(Scene {
        bounds: workspace,
        shapes,
        ..scene.clone()
    })
}

impl Surfaces for Windows {
    fn workspace(&self) -> Result<Rect, OverlayError> {
        self.state.workspace()
    }

    fn pill_dock(&self) -> Result<Rect, OverlayError> {
        let workspace = self.state.workspace()?;
        Ok(self.state.pill_workspace(workspace))
    }

    fn take_full_redraw(&mut self) -> bool {
        let redraw = self.state.needs_redraw;
        self.state.needs_redraw = false;
        redraw
    }

    fn map_scene(&self, scene: &Scene) -> Result<Scene, OverlayError> {
        let workspace = self.state.workspace()?;
        map_scene_to_logical(scene, workspace, &self.state.geometries())
    }

    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        pill_bounds: Rect,
        revision: u64,
    ) -> Result<(), OverlayError> {
        let mut rects = Vec::new();
        for (index, layer) in self.state.layers.iter().enumerate() {
            if !layer.configured || layer.size.0 == 0 || layer.size.1 == 0 {
                continue;
            }
            let Some(output) = self
                .state
                .outputs
                .iter()
                .find(|output| output.global_name == layer.output)
            else {
                continue;
            };
            let Some(logical) = output.logical_rect() else {
                continue;
            };
            rects.push((
                index,
                Rect {
                    x: logical.x,
                    y: logical.y,
                    width: layer.size.0,
                    height: layer.size.1,
                },
            ));
        }
        let host = rects
            .iter()
            .max_by_key(|(_, rect)| intersection_area(*rect, pill_bounds))
            .map(|(index, _)| *index);
        let host_surface = host.map(|index| self.state.layers[index].surface.id());
        let previous_host = self.state.host.clone();
        let host_changed = previous_host != host_surface;
        let mut updates = Vec::new();
        for (index, rect) in rects {
            let (width, height) = (rect.width, rect.height);
            let is_host = host == Some(index);
            let layer = &self.state.layers[index];
            let len = width as usize * height as usize * 4;
            let frame = if let Some(canvas) = canvas {
                let cropped = crop_canvas_rgba(canvas, workspace, rect, width, height);
                let pill_offset = (pill_bounds.x - rect.x, pill_bounds.y - rect.y);
                let frame = compose_bgra(
                    &cropped,
                    width,
                    height,
                    is_host.then_some((pill, pill_offset.0, pill_offset.1)),
                );
                Some((cropped, frame))
            } else {
                if layer.canvas.len() != len {
                    self.state.needs_redraw = true;
                    if self.state.initialized
                        && !self
                            .state
                            .inputs
                            .iter()
                            .any(|input| matches!(input, UiInput::Redraw))
                    {
                        self.state.inputs.push(UiInput::Redraw);
                    }
                    continue;
                }
                if !is_host && layer.frame.is_some() && !layer.pill_drawn && !host_changed {
                    continue;
                }
                let pill_offset = (pill_bounds.x - rect.x, pill_bounds.y - rect.y);
                let frame = compose_bgra(
                    &layer.canvas,
                    width,
                    height,
                    is_host.then_some((pill, pill_offset.0, pill_offset.1)),
                );
                Some((Vec::new(), frame))
            };
            let Some((cropped, frame)) = frame else {
                continue;
            };
            let input = pill_input_rect(rect, (width, height), pill_bounds, is_host);
            updates.push((index, cropped, frame, width, height, input, is_host));
        }
        let mut prepared = Vec::with_capacity(updates.len());
        if self.visible {
            for (index, _, frame, width, height, input, _) in &updates {
                match self.prepare_attach(*index, Some(frame), *width, *height, *input) {
                    Ok(item) => prepared.push(item),
                    Err(error) => {
                        self.discard_prepared(prepared);
                        return Err(error);
                    }
                }
            }
            for item in &prepared {
                self.commit_prepared(item);
            }
        }
        let host_updated = updates.iter().any(|update| update.6);
        for (index, cropped, frame, width, height, input, is_host) in updates {
            let layer = &mut self.state.layers[index];
            if !cropped.is_empty() {
                layer.canvas = cropped;
            }
            layer.frame = Some((width, height, frame));
            layer.input_rect = input;
            layer.pill_drawn = is_host;
        }
        for item in prepared {
            item.region.destroy();
        }
        if let Some(host_surface) = host_surface.filter(|_| host_updated) {
            let desired = Displayed {
                host: host_surface.clone(),
                bounds: pill_bounds,
                revision,
            };
            self.state.desired_display = Some(desired);
            self.state.host = Some(host_surface);
            if self.visible && !self.state.layers.is_empty() {
                self.roundtrip_or_sync()?;
                self.state.displayed = self.state.desired_display.clone();
            }
        } else if host.is_none() {
            self.state.host = None;
            self.state.displayed = None;
            self.state.desired_display = None;
        } else {
            self.state.needs_redraw = true;
        }
        if self.state.update_editing_focus() {
            let _ = self.roundtrip_or_sync();
        }
        Ok(())
    }

    fn set_visible(&mut self, visible: bool) -> Result<(), OverlayError> {
        if self.visible == visible {
            return Ok(());
        }
        if visible {
            self.attach_cached_frames()?;
            if !self.state.layers.is_empty() {
                self.roundtrip_or_sync()?;
            }
            self.visible = true;
            self.state.displayed = self.state.desired_display.clone();
        } else {
            let active: Vec<(usize, u32, u32)> = self
                .state
                .layers
                .iter()
                .enumerate()
                .filter_map(|(index, layer)| {
                    (layer.configured && layer.size.0 > 0 && layer.size.1 > 0).then_some((
                        index,
                        layer.size.0,
                        layer.size.1,
                    ))
                })
                .collect();
            let mut prepared = Vec::with_capacity(active.len());
            for (index, width, height) in active {
                match self.prepare_attach(index, None, width, height, None) {
                    Ok(item) => prepared.push(item),
                    Err(error) => {
                        self.discard_prepared(prepared);
                        return Err(error);
                    }
                }
            }
            let mut callbacks = Vec::with_capacity(prepared.len());
            for item in &prepared {
                let surface = self.state.layers[item.index].surface.clone();
                let callback = surface.frame(&self.qh, ());
                callbacks.push((surface.id(), callback.id()));
                self.commit_prepared(item);
            }
            self.state.pending_frames.extend(callbacks);
            for item in prepared {
                item.region.destroy();
            }
            if let Err(error) = self.wait_for_frames(HIDE_FRAME_TIMEOUT) {
                if let Err(restore) = self.attach_cached_frames() {
                    self.visible = false;
                    self.state.displayed = None;
                    self.state.mark_redraw();
                    return Err(backend(format!(
                        "{error}; restoring the overlay failed: {restore}"
                    )));
                }
                let _ = self.roundtrip_or_sync();
                self.state.displayed = self.state.desired_display.clone();
                return Err(error);
            }
            self.visible = false;
            self.state.displayed = None;
        }
        Ok(())
    }

    fn set_editing(&mut self, editing: bool) -> Result<(), OverlayError> {
        if editing {
            if !self.state.xkb_usable()
                || self.state.keyboard.is_none()
                || self.state.host.is_none()
            {
                if self.state.editing || self.state.editing_host.is_some() {
                    self.state.cancel_editing();
                } else {
                    self.state.inputs.push(UiInput::FocusLost);
                }
                return Ok(());
            }
            if self.state.editing && self.state.editing_host == self.state.host {
                return Ok(());
            }
            self.state.editing = true;
            let changed = self.state.update_editing_focus();
            if changed {
                self.roundtrip_or_sync()?;
            }
        } else {
            if !self.state.editing && self.state.editing_host.is_none() {
                return Ok(());
            }
            self.state.editing = false;
            let changed = self.state.release_editing_host();
            if changed {
                self.roundtrip_or_sync()?;
            }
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
#[path = "wayland_tests.rs"]
mod tests;
