//! Single owner for native windows. Present/hide/restore acknowledgements are
//! sent only after the platform call completes, including server round trips.

use std::{collections::VecDeque, sync::mpsc, thread, time::Duration};
use tiny_skia::Pixmap;
use tokio::sync::{broadcast, oneshot};

use super::{render::Renderer, *};

#[cfg(test)]
mod tests;

type ResultOf<T> = Result<T, OverlayError>;

pub(super) trait Surfaces {
    fn capture_excluded(&self) -> ResultOf<bool> {
        Ok(false)
    }
    fn workspace(&self) -> ResultOf<Rect>;
    /// The physical display hosting the Pill. Defaults to the whole
    /// workspace; platforms with several displays report the primary one
    /// so docking never lands in dead space between displays.
    fn pill_dock(&self) -> ResultOf<Rect> {
        self.workspace()
    }
    /// Extra backing pixels reserved below display cutouts or the menu bar
    /// above `pill_dock()`.
    fn pill_top_inset(&self) -> ResultOf<u32> {
        Ok(0)
    }
    /// True when output geometry or configure state changed and the next
    /// present must rebuild the full annotation canvas.
    fn take_full_redraw(&mut self) -> bool {
        false
    }
    /// Map the capture coordinate space in Scene onto the surface workspace.
    fn map_scene(&self, scene: &Scene) -> ResultOf<Scene> {
        Ok(scene.clone())
    }
    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        pill_bounds: Rect,
        revision: u64,
    ) -> ResultOf<()>;
    fn set_visible(&mut self, visible: bool) -> ResultOf<()>;
    /// Whether the surfaces are confirmed visible rather than hidden or
    /// uncertain after a failed visibility rollback.
    fn is_visible(&self) -> bool {
        true
    }
    /// Whether the surfaces have a usable workspace. Native Wayland can
    /// temporarily have no configured outputs during hotplug.
    fn ready(&self) -> bool {
        true
    }
    fn set_editing(&mut self, editing: bool) -> ResultOf<()>;
    fn poll(&mut self) -> ResultOf<Vec<UiInput>>;
}

pub(super) enum UiInput {
    Click {
        x: i32,
        y: i32,
        revision: Option<u64>,
    },
    Text(String),
    Backspace,
    Enter,
    Escape,
    FocusLost,
    Redraw,
}

#[derive(Clone)]
pub(super) struct Events(broadcast::Sender<Result<OverlayEvent, String>>);

impl Default for Events {
    fn default() -> Self {
        Self(broadcast::channel(64).0)
    }
}

impl Events {
    pub(super) fn send(&self, event: OverlayEvent) {
        let _ = self.0.send(Ok(event));
    }

    pub(super) fn stream(&self) -> BoxStream<'static, ResultOf<OverlayEvent>> {
        Box::pin(futures::stream::unfold(
            self.0.subscribe(),
            |mut rx| async move {
                let item = match rx.recv().await {
                    Ok(value) => value.map_err(OverlayError::Backend),
                    Err(broadcast::error::RecvError::Closed) => return None,
                    Err(error) => Err(OverlayError::Backend(error.to_string())),
                };
                Some((item, rx))
            },
        ))
    }
}

enum Command {
    Present(Scene),
    Hide,
    Restore,
}

type Request = (Command, oneshot::Sender<ResultOf<()>>);

pub struct NativeOverlay {
    requests: Option<mpsc::Sender<Request>>,
    events: Events,
    worker: Option<thread::JoinHandle<()>>,
}

fn closed() -> OverlayError {
    OverlayError::Unavailable("overlay thread".into())
}

impl NativeOverlay {
    pub fn new() -> ResultOf<Self> {
        Self::with_top_offset(DEFAULT_TOP_OFFSET)
    }

    pub fn with_top_offset(top_offset: u32) -> ResultOf<Self> {
        #[cfg(all(target_os = "linux", feature = "wayland"))]
        if crate::overlay::uses_native_wayland(&crate::session::resolve()) {
            return Self::wayland_with_top_offset(top_offset);
        }
        #[cfg(target_os = "linux")]
        return Self::x11_with_top_offset(top_offset);
        #[cfg(target_os = "windows")]
        return Self::start(win32::Windows::new, top_offset);
        #[cfg(target_os = "macos")]
        return Self::start(macos::Panels::new, top_offset);
    }

    #[cfg(target_os = "linux")]
    pub(super) fn x11() -> ResultOf<Self> {
        Self::x11_with_top_offset(DEFAULT_TOP_OFFSET)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn x11_with_top_offset(top_offset: u32) -> ResultOf<Self> {
        Self::start(super::x11::Windows::new, top_offset)
    }

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    pub fn wayland() -> ResultOf<Self> {
        Self::wayland_with_top_offset(DEFAULT_TOP_OFFSET)
    }

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    pub fn wayland_with_top_offset(top_offset: u32) -> ResultOf<Self> {
        Self::start(super::wayland::Windows::new, top_offset)
    }

    fn start<S: Surfaces + 'static>(
        create: fn() -> ResultOf<S>,
        top_offset: u32,
    ) -> ResultOf<Self> {
        let (ready, started) = mpsc::sync_channel(1);
        let (tx, rx) = mpsc::channel::<Request>();
        let events = Events::default();
        let sink = events.clone();
        let worker = thread::Builder::new()
            .name("deskdive-overlay".into())
            .spawn(move || {
                let windows = match create() {
                    Ok(w) => w,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                let mut hud = Hud::with_top_offset(windows, sink.clone(), top_offset);
                if ready.send(Ok(())).is_err() {
                    return;
                }
                loop {
                    let request = rx.recv_timeout(Duration::from_millis(8));
                    if matches!(request, Err(mpsc::RecvTimeoutError::Disconnected)) {
                        break;
                    }
                    // Resolve pending clicks against the scene the person saw,
                    // before swapping review IDs or hiding the surfaces.
                    if let Err(e) = hud.poll() {
                        let _ = sink.0.send(Err(e.to_string()));
                        break;
                    }
                    if let Ok((command, done)) = request {
                        let _ = done.send(hud.request(command));
                    }
                }
                let _ = hud.windows.set_editing(false);
            })
            .map_err(|e| OverlayError::Unavailable(e.to_string()))?;
        started.recv().map_err(|_| closed())??;
        Ok(Self {
            requests: Some(tx),
            events,
            worker: Some(worker),
        })
    }

    fn request(&self, command: Command) -> BoxFuture<'_, ResultOf<()>> {
        Box::pin(async move {
            let (done, ack) = oneshot::channel();
            self.requests
                .as_ref()
                .ok_or_else(closed)?
                .send((command, done))
                .map_err(|_| closed())?;
            ack.await.map_err(|_| closed())?
        })
    }
}

impl Drop for NativeOverlay {
    fn drop(&mut self) {
        self.requests.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Overlay for NativeOverlay {
    fn present(&self, scene: Scene) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Present(scene))
    }
    fn events(&self) -> BoxStream<'static, ResultOf<OverlayEvent>> {
        self.events.stream()
    }
    fn hide_for_capture(&self) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Hide)
    }
    fn restore_after_capture(&self) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Restore)
    }
}

const SNAPSHOT_HISTORY: usize = 4;

struct LayoutSnapshot {
    revision: u64,
    layout: PillLayout,
    state: PillState,
}

struct Hud<S> {
    windows: S,
    events: Events,
    renderer: Renderer,
    scene: Option<Scene>,
    workspace: Rect,
    layout_workspace: Rect,
    layout: Option<PillLayout>,
    layout_revision: u64,
    previous: VecDeque<LayoutSnapshot>,
    hidden: usize,
    shown: bool,
    needs_show: bool,
    editing: bool,
    command: String,
    countdown: Option<String>,
    answered: Option<u64>,
    top_offset: u32,
}

impl<S: Surfaces> Hud<S> {
    #[cfg(test)]
    fn new(windows: S, events: Events) -> Self {
        Self::with_top_offset(windows, events, DEFAULT_TOP_OFFSET)
    }

    fn with_top_offset(windows: S, events: Events, top_offset: u32) -> Self {
        Self {
            windows,
            events,
            renderer: Renderer::new(),
            scene: None,
            workspace: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            layout_workspace: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            layout: None,
            layout_revision: 0,
            previous: VecDeque::new(),
            hidden: 0,
            shown: false,
            needs_show: false,
            editing: false,
            command: String::new(),
            countdown: None,
            answered: None,
            top_offset,
        }
    }

    fn request(&mut self, command: Command) -> ResultOf<()> {
        match command {
            Command::Present(scene) => self.present(scene),
            Command::Hide => {
                // Native exclusion keeps the HUD interactive during capture.
                if self.windows.capture_excluded()? {
                    return Ok(());
                }
                if self.hidden == 0 && self.scene.is_some() {
                    let was_editing = self.editing;
                    if was_editing {
                        self.windows.set_editing(false)?;
                    }
                    if let Err(error) = self.windows.set_visible(false) {
                        if self.windows.is_visible() {
                            if was_editing {
                                let _ = self.windows.set_editing(true);
                            }
                            self.shown = true;
                        } else {
                            // Rollback failed: the HUD is hidden or uncertain.
                            // Never re-enable exclusive focus on it here; the
                            // paired Restore (or the next Present) must show it
                            // again before editing can resume.
                            self.shown = false;
                            self.needs_show = true;
                        }
                        return Err(error);
                    }
                    self.shown = false;
                    self.needs_show = false;
                }
                self.hidden += 1;
                Ok(())
            }
            Command::Restore => {
                let was_hidden = self.hidden > 0;
                self.hidden = self.hidden.saturating_sub(1);
                if self.hidden == 0 && self.scene.is_some() {
                    let restore_focus = was_hidden || self.needs_show;
                    let need_show = restore_focus || !self.shown || !self.windows.is_visible();
                    if need_show {
                        if let Err(error) = self.windows.set_visible(true) {
                            self.shown = false;
                            self.needs_show = true;
                            return Err(error);
                        }
                        self.shown = true;
                        self.needs_show = false;
                    }
                    if restore_focus && self.editing && self.shown && self.windows.is_visible() {
                        self.windows.set_editing(true)?;
                    }
                }
                Ok(())
            }
        }
    }

    fn present(&mut self, scene: Scene) -> ResultOf<()> {
        self.present_scene(scene, true)
    }

    fn present_scene(&mut self, scene: Scene, allow_editing: bool) -> ResultOf<()> {
        if !self.windows.ready() {
            // No configured outputs remain (for example during a display
            // switch). Keep the latest scene and wait for a layer to return.
            if !matches!(scene.pill, PillState::Editing) {
                self.command.clear();
            }
            if !matches!(scene.pill, PillState::Reviewing(_)) {
                self.answered = None;
            }
            self.countdown = scene.pill.countdown(Instant::now());
            self.editing = false;
            self.shown = false;
            self.needs_show = true;
            self.scene = Some(scene);
            return Ok(());
        }
        let workspace = self.windows.workspace()?;
        let dock = self.windows.pill_dock()?;
        let top_offset = self
            .top_offset
            .saturating_add(self.windows.pill_top_inset()?);
        let layout_workspace = dock;
        let full_redraw = self.windows.take_full_redraw();
        let render_scene = self.windows.map_scene(&scene)?;
        let editing = allow_editing && scene.pill == PillState::Editing;
        if scene.pill != PillState::Editing {
            self.command.clear();
        }
        let old_revision = self.layout_revision;
        let candidate = PillLayout::with_top_offset(&render_scene, layout_workspace, top_offset);
        let same_layout = self
            .scene
            .as_ref()
            .is_some_and(|old| old.pill == scene.pill)
            && self.layout.as_ref().is_some_and(|old| *old == candidate);
        let old_snapshot = self.layout.clone().and_then(|layout| {
            self.scene.as_ref().map(|scene| LayoutSnapshot {
                revision: old_revision,
                layout,
                state: scene.pill.clone(),
            })
        });
        let revision = if same_layout {
            old_revision
        } else {
            old_revision.wrapping_add(1).max(1)
        };
        let layout = if !full_redraw
            && workspace == self.workspace
            && layout_workspace == self.layout_workspace
            && self
                .scene
                .as_ref()
                .is_some_and(|old| old.bounds == scene.bounds && old.shapes == scene.shapes)
        {
            let layout = candidate;
            let pill = self
                .renderer
                .pill(&render_scene.pill, &layout, &self.command)?;
            self.windows
                .draw(None, &pill, workspace, layout.bounds, revision)?;
            layout
        } else {
            let frame = self
                .renderer
                .render(&render_scene, workspace, dock, &self.command, top_offset)?;
            self.windows.draw(
                Some(&frame.canvas),
                &frame.pill,
                workspace,
                frame.layout.bounds,
                revision,
            )?;
            frame.layout
        };
        if self.hidden == 0 {
            let need_show = !self.shown || self.needs_show || !self.windows.is_visible();
            let did_show = need_show;
            if need_show {
                if let Err(error) = self.windows.set_visible(true) {
                    self.shown = false;
                    self.needs_show = true;
                    return Err(error);
                }
                self.shown = true;
                self.needs_show = false;
            }
            if (editing != self.editing || (did_show && editing))
                && self.shown
                && self.windows.is_visible()
            {
                // Only the controller's Editing scene acknowledges that automation
                // has paused. BeginEdit itself never takes keyboard focus.
                self.windows.set_editing(editing)?;
            }
        }
        if !matches!(scene.pill, PillState::Reviewing(_)) {
            self.answered = None;
        }
        self.countdown = scene.pill.countdown(Instant::now());
        self.editing = editing;
        self.workspace = workspace;
        self.layout_workspace = layout_workspace;
        self.layout_revision = revision;
        if let Some(snapshot) = old_snapshot
            && snapshot.revision != revision
        {
            self.previous.push_back(snapshot);
            while self.previous.len() > SNAPSHOT_HISTORY {
                self.previous.pop_front();
            }
        }
        self.layout = Some(layout);
        self.scene = Some(scene);
        Ok(())
    }

    fn finish_edit(&mut self) -> ResultOf<String> {
        if self.editing {
            if self.hidden == 0 && self.shown && self.windows.is_visible() {
                self.windows.set_editing(false)?;
            }
            self.editing = false;
        }
        Ok(std::mem::take(&mut self.command))
    }

    fn emit(&mut self, event: OverlayEvent) -> ResultOf<()> {
        match event {
            OverlayEvent::ConfirmClicked(id) | OverlayEvent::CancelClicked(id) => {
                if self.answered == Some(id) {
                    return Ok(());
                }
                self.answered = Some(id);
            }
            OverlayEvent::StopClicked => {
                // A disappearing focus target must never swallow Stop.
                let result = self.finish_edit();
                self.events.send(event);
                return result.map(drop);
            }
            OverlayEvent::BeginEdit if self.editing => return Ok(()),
            _ => {}
        }
        self.events.send(event);
        Ok(())
    }

    fn poll(&mut self) -> ResultOf<()> {
        let inputs = self.windows.poll()?;
        let Some(scene) = &self.scene else {
            return Ok(());
        };
        let state = scene.pill.clone();
        let now = Instant::now();
        let countdown = state.countdown(now);
        let mut repaint = self.countdown != countdown;
        if let PillState::Reviewing(prompt) = &state
            && now >= prompt.deadline
        {
            self.emit(OverlayEvent::CancelClicked(prompt.review_id))?;
        }
        let mut needs_redraw = false;
        let mut canceled_editing = false;
        for input in inputs {
            match input {
                UiInput::Redraw => {
                    needs_redraw = true;
                }
                UiInput::Click { x, y, revision } => {
                    let now = Instant::now();
                    let event = match revision {
                        None => self
                            .layout
                            .as_ref()
                            .and_then(|layout| layout.hit_test(&state, x, y, now)),
                        Some(revision) if revision == self.layout_revision => self
                            .layout
                            .as_ref()
                            .and_then(|layout| layout.hit_test(&state, x, y, now)),
                        Some(revision) => self
                            .previous
                            .iter()
                            .rev()
                            .find(|old| old.revision == revision)
                            .and_then(|old| old.layout.hit_test(&old.state, x, y, now))
                            .filter(|event| *event == OverlayEvent::StopClicked),
                    };
                    if let Some(event) = event
                        && (self.hidden == 0 || event == OverlayEvent::StopClicked)
                    {
                        self.emit(event)?;
                    }
                }
                _ if self.hidden != 0 => {}
                UiInput::Text(s) if self.editing => {
                    self.command.extend(s.chars().filter(|c| !c.is_control()));
                    repaint = true;
                }
                UiInput::Backspace if self.editing => {
                    self.command.pop();
                    repaint = true;
                }
                UiInput::Enter if self.editing && !self.command.trim().is_empty() => {
                    let command = self.finish_edit()?;
                    canceled_editing = true;
                    self.emit(OverlayEvent::SubmitCommand(command))?;
                    repaint = true;
                }
                UiInput::Escape | UiInput::FocusLost if self.editing => {
                    self.finish_edit()?;
                    canceled_editing = true;
                    self.emit(OverlayEvent::CancelEdit)?;
                    repaint = true;
                }
                UiInput::Escape => {
                    if let PillState::Reviewing(p) = &state {
                        self.emit(OverlayEvent::CancelClicked(p.review_id))?;
                    }
                }
                _ => {}
            }
        }
        if needs_redraw {
            let scene = self.scene.clone().unwrap();
            self.present_scene(scene, !canceled_editing)?;
            repaint = false;
        }
        if repaint && let Some(layout) = &self.layout {
            let pill = self.renderer.pill(&state, layout, &self.command)?;
            self.windows.draw(
                None,
                &pill,
                self.workspace,
                layout.bounds,
                self.layout_revision,
            )?;
            self.countdown = countdown;
        }
        Ok(())
    }
}
