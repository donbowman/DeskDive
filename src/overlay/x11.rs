//! ARGB surfaces with server-side backing pixmaps. The Canvas never has an
//! input region. The Pill is only explicitly focused while editing.

use tiny_skia::Pixmap;
use x11rb::{
    connection::Connection,
    image::{Image, ImageOrder},
    protocol::{
        Event,
        randr::ConnectionExt as _,
        render::ConnectionExt as _,
        shape::{ConnectionExt as _, SK, SO},
        xproto::{
            AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ColormapAlloc, ConfigureWindowAux,
            ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
            GetInputFocusReply, InputFocus, KeyButMask, NotifyMode, PixmapWrapper, PropMode,
            Rectangle, StackMode, Visualid, Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use super::{
    native::{Surfaces, UiInput},
    *,
};
use crate::desktop::x11::{PILL_ATOM, keyboard};

type XResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn backend(error: impl std::fmt::Display) -> OverlayError {
    OverlayError::Backend(error.to_string())
}

pub(super) struct Windows {
    conn: RustConnection,
    root: Window,
    canvas: Window,
    pill: Window,
    gc: Gcontext,
    state: u32,
    above: u32,
    compositor: bool,
    target: Option<GetInputFocusReply>,
}

fn argb_visual(conn: &RustConnection, screen: usize) -> XResult<Visualid> {
    let formats = conn.render_query_pict_formats()?.reply()?;
    for visual in formats.screens[screen]
        .depths
        .iter()
        .filter(|d| d.depth == 32)
        .flat_map(|d| &d.visuals)
    {
        if formats.formats.iter().any(|f| {
            let d = &f.direct;
            f.id == visual.format
                && (d.red_shift, d.green_shift, d.blue_shift, d.alpha_shift) == (16, 8, 0, 24)
                && (d.red_mask, d.green_mask, d.blue_mask, d.alpha_mask) == (255, 255, 255, 255)
        }) {
            return Ok(visual.visual);
        }
    }
    Err("XRender ARGB32".into())
}

impl Windows {
    pub(super) fn new() -> Result<Self, OverlayError> {
        Self::connect().map_err(|e| OverlayError::Unavailable(e.to_string()))
    }

    fn connect() -> XResult<Self> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen].root;
        let version = conn.shape_query_version()?.reply()?;
        if (version.major_version, version.minor_version) < (1, 1) {
            return Err("ShapeInput 1.1".into());
        }
        let visual = argb_visual(&conn, screen)?;
        let cmap = conn.generate_id()?;
        conn.create_colormap(ColormapAlloc::NONE, cmap, root, visual)?
            .check()?;
        let atom =
            |name: &[u8]| -> XResult<u32> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
        let cm = atom(format!("_NET_WM_CM_S{screen}").as_bytes())?;
        let compositor = conn.get_selection_owner(cm)?.reply()?.owner != x11rb::NONE;
        let state = atom(b"_NET_WM_STATE")?;
        let above = atom(b"_NET_WM_STATE_ABOVE")?;
        let protocols = atom(b"WM_PROTOCOLS")?;
        let make = |tag: &[u8], events: EventMask| -> XResult<Window> {
            let id = conn.generate_id()?;
            let attrs = CreateWindowAux::new()
                .background_pixel(0)
                .border_pixel(0)
                .override_redirect(1)
                .colormap(cmap)
                .event_mask(events | EventMask::PROPERTY_CHANGE);
            conn.create_window(
                32,
                id,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &attrs,
            )?
            .check()?;
            conn.change_property32(PropMode::REPLACE, id, atom(tag)?, AtomEnum::CARDINAL, &[1])?
                .check()?;
            conn.change_property32(PropMode::REPLACE, id, state, AtomEnum::ATOM, &[above])?
                .check()?;
            // ICCCM InputHint=false. Do not advertise WM_TAKE_FOCUS.
            conn.change_property32(
                PropMode::REPLACE,
                id,
                AtomEnum::WM_HINTS,
                AtomEnum::WM_HINTS,
                &[1, 0, 0, 0, 0, 0, 0, 0, 0],
            )?
            .check()?;
            conn.change_property32(PropMode::REPLACE, id, protocols, AtomEnum::ATOM, &[])?
                .check()?;
            Ok(id)
        };
        let canvas = make(b"_DESKDIVE_CANVAS", EventMask::NO_EVENT)?;
        conn.shape_rectangles(
            SO::SET,
            SK::INPUT,
            ClipOrdering::UNSORTED,
            canvas,
            0,
            0,
            &[],
        )?
        .check()?;
        let pill = make(
            PILL_ATOM,
            EventMask::BUTTON_PRESS | EventMask::KEY_PRESS | EventMask::FOCUS_CHANGE,
        )?;
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_NOTIFY),
        )?
        .check()?;
        let gc = conn.generate_id()?;
        conn.create_gc(gc, canvas, &CreateGCAux::new().graphics_exposures(0))?
            .check()?;
        Ok(Self {
            conn,
            root,
            canvas,
            pill,
            gc,
            state,
            above,
            compositor,
            target: None,
        })
    }

    fn upload(&self, window: Window, pixels: &Pixmap, b: Rect) -> XResult<()> {
        let c = &self.conn;
        let (width, height) = (b.width.try_into()?, b.height.try_into()?);
        let mut image = Image::allocate_native(width, height, 32, c.setup())?;
        let little = image.byte_order() == ImageOrder::LsbFirst;
        for (rgba, dest) in pixels
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .zip(image.data_mut().as_chunks_mut::<4>().0.iter_mut())
        {
            if little {
                dest.copy_from_slice(&[rgba[2], rgba[1], rgba[0], rgba[3]]);
            } else {
                dest.copy_from_slice(&[rgba[3], rgba[0], rgba[1], rgba[2]]);
            }
        }
        let (backing, created) =
            PixmapWrapper::create_pixmap_and_get_cookie(c, 32, window, width, height)?;
        created.check()?;
        for request in image.put(c, backing.pixmap(), self.gc, 0, 0)? {
            request.check()?;
        }
        c.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().background_pixmap(backing.pixmap()),
        )?
        .check()?;
        c.configure_window(
            window,
            &ConfigureWindowAux::new()
                .x(b.x)
                .y(b.y)
                .width(b.width)
                .height(b.height),
        )?
        .check()?;
        // An uncomposited server (including Xvfb) otherwise displays a solid
        // black rectangle wherever the ARGB pixels have zero alpha.
        if !self.compositor || window == self.pill {
            let regions = opaque_regions(pixels);
            c.shape_rectangles(
                SO::SET,
                SK::BOUNDING,
                ClipOrdering::UNSORTED,
                window,
                0,
                0,
                &regions,
            )?
            .check()?;
        }
        c.clear_area(false, window, 0, 0, 0, 0)?.check()?;
        // Window backgrounds retain their pixmap even after FreePixmap, so
        // remapping and Expose never need a race-prone asynchronous repaint.
        Ok(())
    }

    // Some WMs (including Metacity) rebuild _NET_WM_STATE on MapNotify.
    // Append only the missing atom so WM-owned flags survive the update.
    fn ensure_above(&self, id: Window) -> XResult<()> {
        let flags = self
            .conn
            .get_property(false, id, self.state, AtomEnum::ATOM, 0, 128)?
            .reply()?;
        if !flags
            .value32()
            .is_some_and(|mut flags| flags.any(|atom| atom == self.above))
        {
            self.conn
                .change_property32(
                    PropMode::APPEND,
                    id,
                    self.state,
                    AtomEnum::ATOM,
                    &[self.above],
                )?
                .check()?;
        }
        Ok(())
    }

    fn raise(&self) -> XResult<()> {
        for id in [self.canvas, self.pill] {
            self.conn
                .configure_window(id, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?
                .check()?;
        }
        Ok(())
    }

    fn show(&self, visible: bool) -> XResult<()> {
        let c = &self.conn;
        if visible {
            for id in [self.canvas, self.pill] {
                c.map_window(id)?.check()?;
                self.ensure_above(id)?;
            }
            self.raise()?;
        } else {
            c.unmap_window(self.pill)?.check()?;
            c.unmap_window(self.canvas)?.check()?;
        }
        c.sync()?;
        if !visible && self.compositor {
            // The composite manager repaints asynchronously after UnmapNotify.
            // Wait two 60 Hz frames before acknowledging the capture barrier.
            std::thread::sleep(std::time::Duration::from_millis(34));
            c.sync()?;
        }
        Ok(())
    }

    fn editing(&mut self, active: bool) -> XResult<()> {
        let c = &self.conn;
        if active && self.target.is_none() {
            let target = c.get_input_focus()?.reply()?;
            c.set_input_focus(InputFocus::POINTER_ROOT, self.pill, x11rb::CURRENT_TIME)?
                .check()?;
            self.target = Some(target);
        } else if !active
            && let Some(target) = self.target.take()
            && c.get_input_focus()?.reply()?.focus == self.pill
        {
            // Do not steal focus back if the user switched applications.
            c.set_input_focus(target.revert_to, target.focus, x11rb::CURRENT_TIME)?
                .check()?;
        }
        Ok(())
    }

    fn inputs(&mut self) -> XResult<Vec<UiInput>> {
        let mut inputs = Vec::new();
        let mut restack = false;
        while let Some(event) = self.conn.poll_for_event()? {
            match event {
                Event::PropertyNotify(e)
                    if e.atom == self.state
                        && e.state == x11rb::protocol::xproto::Property::NEW_VALUE =>
                {
                    self.ensure_above(e.window)?;
                }
                Event::ButtonPress(e) if e.event == self.pill && e.detail == 1 => {
                    inputs.push(UiInput::Click {
                        x: e.event_x.into(),
                        y: e.event_y.into(),
                        revision: None,
                    });
                }
                Event::KeyPress(e) if e.event == self.pill && self.target.is_some() => {
                    if e.state
                        .intersects(KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::MOD4)
                    {
                        continue;
                    }
                    let sym = keyboard::editor_symbol(&self.conn, e.detail, e.state)?;
                    match sym {
                        keyboard::RETURN | 0xff8d => inputs.push(UiInput::Enter),
                        keyboard::BACKSPACE => inputs.push(UiInput::Backspace),
                        keyboard::ESCAPE => inputs.push(UiInput::Escape),
                        0x20..=0x7e | 0xa0..=0xff | 0x01000000..=0x0110ffff => {
                            if let Some(ch) = char::from_u32(sym & 0x00ffffff) {
                                inputs.push(UiInput::Text(ch.to_string()));
                            }
                        }
                        _ => {}
                    }
                }
                Event::FocusOut(e)
                    if e.event == self.pill
                        && e.mode == NotifyMode::NORMAL
                        && self.target.is_some()
                        && self.conn.get_input_focus()?.reply()?.focus != self.pill =>
                {
                    self.target = None;
                    inputs.push(UiInput::FocusLost);
                }
                Event::ConfigureNotify(e) if e.window == self.root => inputs.push(UiInput::Redraw),
                // override_redirect surfaces bypass WM stacking policy. Only
                // respond to regular clients, never to our own ConfigureNotify.
                Event::MapNotify(e) if !e.override_redirect => restack = true,
                Event::ConfigureNotify(e) if !e.override_redirect => restack = true,
                Event::Error(e) => return Err(format!("{e:?}").into()),
                _ => {}
            }
        }
        if restack {
            self.raise()?;
        }
        Ok(inputs)
    }
}

fn opaque_regions(pixels: &Pixmap) -> Vec<Rectangle> {
    let mut regions = Vec::new();
    let width = pixels.width() as usize;
    for (y, row) in pixels.data().chunks_exact(width * 4).enumerate() {
        let mut x = 0;
        while x < width {
            if row[x * 4 + 3] < 32 {
                x += 1;
                continue;
            }
            let start = x;
            while x < width && row[x * 4 + 3] >= 32 {
                x += 1;
            }
            regions.push(Rectangle {
                x: start as i16,
                y: y as i16,
                width: (x - start) as u16,
                height: 1,
            });
        }
    }
    regions
}

impl Surfaces for Windows {
    fn workspace(&self) -> Result<Rect, OverlayError> {
        let geom = self
            .conn
            .get_geometry(self.root)
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        Ok(Rect {
            x: 0,
            y: 0,
            width: geom.width.into(),
            height: geom.height.into(),
        })
    }
    fn pill_dock(&self) -> Result<Rect, OverlayError> {
        // The primary RandR monitor hosts the Pill; the root window is the
        // union of every display, including dead space between them.
        if let Ok(cookie) = self.conn.randr_get_monitors(self.root, true)
            && let Ok(reply) = cookie.reply()
            && let Some(m) = reply
                .monitors
                .iter()
                .find(|m| m.primary)
                .or_else(|| reply.monitors.first())
        {
            return Ok(Rect {
                x: m.x.into(),
                y: m.y.into(),
                width: m.width.into(),
                height: m.height.into(),
            });
        }
        self.workspace()
    }
    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        pill_bounds: Rect,
        _revision: u64,
    ) -> Result<(), OverlayError> {
        if let Some(canvas) = canvas {
            self.upload(self.canvas, canvas, workspace)
                .map_err(backend)?;
        }
        self.upload(self.pill, pill, pill_bounds).map_err(backend)
    }
    fn set_visible(&mut self, visible: bool) -> Result<(), OverlayError> {
        self.show(visible).map_err(backend)
    }
    fn set_editing(&mut self, editing: bool) -> Result<(), OverlayError> {
        self.editing(editing).map_err(backend)
    }
    fn poll(&mut self) -> Result<Vec<UiInput>, OverlayError> {
        self.inputs().map_err(backend)
    }
}
