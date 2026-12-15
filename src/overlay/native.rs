//! Single owner for native windows. Present/hide/restore acknowledgements are
//! sent only after the platform call completes, including server round trips.

use std::{sync::mpsc, thread, time::Duration};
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
    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        pill_bounds: Rect,
    ) -> ResultOf<()>;
    fn set_visible(&mut self, visible: bool) -> ResultOf<()>;
    fn set_editing(&mut self, editing: bool) -> ResultOf<()>;
    fn poll(&mut self) -> ResultOf<Vec<UiInput>>;
}

pub(super) enum UiInput {
    Click(i32, i32),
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

struct Hud<S> {
    windows: S,
    events: Events,
    renderer: Renderer,
    scene: Option<Scene>,
    workspace: Rect,
    layout: Option<PillLayout>,
    hidden: usize,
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
            layout: None,
            hidden: 0,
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
                    if self.editing {
                        self.windows.set_editing(false)?;
                    }
                    self.windows.set_visible(false)?;
                }
                self.hidden += 1;
                Ok(())
            }
            Command::Restore => {
                if self.hidden == 1 && self.scene.is_some() {
                    self.windows.set_visible(true)?;
                    if self.editing {
                        self.windows.set_editing(true)?;
                    }
                }
                self.hidden = self.hidden.saturating_sub(1);
                Ok(())
            }
        }
    }

    fn present(&mut self, scene: Scene) -> ResultOf<()> {
        let workspace = self.windows.workspace()?;
        let dock = self.windows.pill_dock()?;
        let top_offset = self
            .top_offset
            .saturating_add(self.windows.pill_top_inset()?);
        let editing = scene.pill == PillState::Editing;
        if !editing {
            self.command.clear();
        }
        let layout = if workspace == self.workspace
            && self
                .scene
                .as_ref()
                .is_some_and(|old| old.bounds == scene.bounds && old.shapes == scene.shapes)
        {
            let layout = PillLayout::with_top_offset(&scene, dock, top_offset);
            let pill = self.renderer.pill(&scene.pill, &layout, &self.command)?;
            self.windows.draw(None, &pill, workspace, layout.bounds)?;
            layout
        } else {
            let frame = self
                .renderer
                .render(&scene, workspace, dock, &self.command, top_offset)?;
            self.windows.draw(
                Some(&frame.canvas),
                &frame.pill,
                workspace,
                frame.layout.bounds,
            )?;
            frame.layout
        };
        if self.hidden == 0 {
            if self.scene.is_none() {
                self.windows.set_visible(true)?;
            }
            if editing != self.editing {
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
        self.layout = Some(layout);
        self.scene = Some(scene);
        Ok(())
    }

    fn finish_edit(&mut self) -> ResultOf<String> {
        if self.editing {
            if self.hidden == 0 {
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
        for input in inputs {
            match input {
                UiInput::Redraw => {
                    let scene = self.scene.clone().unwrap();
                    self.present(scene)?;
                }
                UiInput::Click(x, y) => {
                    if let Some(event) = self
                        .layout
                        .as_ref()
                        .and_then(|layout| layout.hit_test(&state, x, y, Instant::now()))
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
                    self.emit(OverlayEvent::SubmitCommand(command))?;
                    repaint = true;
                }
                UiInput::Escape | UiInput::FocusLost if self.editing => {
                    self.finish_edit()?;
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
        if repaint && let Some(layout) = &self.layout {
            let pill = self.renderer.pill(&state, layout, &self.command)?;
            self.windows
                .draw(None, &pill, self.workspace, layout.bounds)?;
            self.countdown = countdown;
        }
        Ok(())
    }
}
