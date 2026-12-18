//! Reuse the capture backend's physical placement. The compositor only accepts
//! output-local logical sizes and margins, including on fractional displays.
use super::{
    Rect, ResultOf, TIMEOUT, backend,
    display::{Display, State},
};
use crate::desktop::{
    DesktopError, inferred_display_scale, kwin::LogicalOutput, wayland::overlay_monitors,
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    protocol::wl_output::{self, WlOutput},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};

#[derive(Clone, PartialEq)]
pub(super) struct Screen {
    pub id: String,
    pub output: WlOutput,
    pub bounds: Rect,
    pub scale: f64,
    pub size: (u32, u32),
}

pub(super) struct Output {
    global: u32,
    wl: WlOutput,
    xdg: Option<ZxdgOutputV1>,
    name: String,
    position: (i32, i32),
    size: Option<(u32, u32)>,
    mode: (u32, u32),
    rotated: bool,
    scale: u32,
}

impl Output {
    fn facts(&self) -> Result<LogicalOutput, DesktopError> {
        let (w, h) = self.mode;
        let (w, h) = if self.rotated { (h, w) } else { (w, h) };
        let (width, height) = self.size.unwrap_or((w / self.scale, h / self.scale));
        let logical = Rect {
            x: self.position.0,
            y: self.position.1,
            width,
            height,
        };
        let scale = inferred_display_scale(logical, (w, h))?;
        Ok(LogicalOutput {
            name: self.name.clone(),
            logical,
            native: (w, h),
            scale,
        })
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Some(xdg) = &self.xdg {
            xdg.destroy();
        }
        if self.wl.version() >= 3 {
            self.wl.release();
        }
    }
}

impl Display {
    pub fn screens(&mut self, manager: Option<&ZxdgOutputManagerV1>) -> ResultOf<Vec<Screen>> {
        let qh = self.queue.handle();
        let State {
            globals, outputs, ..
        } = &mut self.state;
        outputs.retain(|o| globals.iter().any(|g| g.name == o.global));
        let mut added = false;
        for g in globals.iter().filter(|g| g.interface == "wl_output") {
            if outputs.iter().any(|o| o.global == g.name) {
                continue;
            }
            let wl = self.registry.bind(g.name, g.version.min(4), &qh, g.name);
            let xdg = manager.map(|m| m.get_xdg_output(&wl, &qh, g.name));
            outputs.push(Output {
                global: g.name,
                wl,
                xdg,
                name: g.name.to_string(),
                position: (0, 0),
                size: None,
                mode: (0, 0),
                rotated: false,
                scale: 1,
            });
            added = true;
        }
        self.state.outputs_changed = false;
        if added {
            self.sync(TIMEOUT)?;
        }
        let outputs = &self.state.outputs;
        let facts: Vec<_> = outputs
            .iter()
            .map(Output::facts)
            .collect::<Result<_, _>>()
            .map_err(backend)?;
        let monitors = overlay_monitors(&facts).map_err(backend)?;
        Ok(monitors
            .into_iter()
            .map(|m| {
                let index = facts.iter().position(|f| f.name == m.id).unwrap();
                let logical = facts[index].logical;
                Screen {
                    id: m.id,
                    output: outputs[index].wl.clone(),
                    bounds: m.bounds,
                    scale: m.scale_factor,
                    size: (logical.width, logical.height),
                }
            })
            .collect())
    }
}

delegate_noop!(State: ignore ZxdgOutputManagerV1);

impl Dispatch<WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = state.outputs.iter_mut().find(|o| o.global == *global) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                x,
                y,
                transform: WEnum::Value(transform),
                ..
            } => {
                use wl_output::Transform;
                o.rotated = matches!(
                    transform,
                    Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270
                );
                if o.xdg.is_none() {
                    o.position = (x, y);
                }
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => {
                o.mode = (width.max(0) as u32, height.max(0) as u32);
            }
            wl_output::Event::Name { name } => o.name = name,
            wl_output::Event::Scale { factor } => o.scale = factor.max(1) as u32,
            _ => return,
        }
        state.outputs_changed = true;
    }
}

impl Dispatch<ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = state.outputs.iter_mut().find(|o| o.global == *global) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => o.position = (x, y),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                o.size = Some((width.max(0) as u32, height.max(0) as u32))
            }
            zxdg_output_v1::Event::Name { name } => o.name = name,
            _ => return,
        }
        state.outputs_changed = true;
    }
}
