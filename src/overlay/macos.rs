//! AppKit objects stay on the process main thread. Only owned pixels, input
//! events and acknowledgements cross the native overlay worker boundary.
use super::native::{Surfaces, UiInput};
use super::*;
use crate::desktop::{CoordinateMapper, macos::screens};
use std::sync::{Mutex, mpsc};
use tiny_skia::Pixmap;

mod appkit;
use crate::desktop::macos::objc::Pool;
use appkit::{Application, Windows};

type Task = Box<dyn FnOnce(&mut Option<Windows>) + Send>;
static MAIN: Mutex<Option<mpsc::Sender<Task>>> = Mutex::new(None);

/// macOS CLI entry point for commands that need the HUD. Invoke on the process
/// main thread, constructing the async runtime inside the supplied closure.
pub fn run_with_appkit<T: Send + 'static>(
    run: impl FnOnce() -> T + Send + 'static,
) -> Result<T, OverlayError> {
    let _pool = Pool::new();
    let app = Application::launch()?;
    let (tx, rx) = mpsc::channel();
    *MAIN.lock().unwrap() = Some(tx);
    let worker = std::thread::spawn(run);
    let mut windows = None;
    while !worker.is_finished() {
        let _pool = Pool::new();
        while let Ok(task) = rx.try_recv() {
            task(&mut windows);
        }
        app.pump(windows.as_mut());
    }
    MAIN.lock().unwrap().take();
    drop(windows);
    worker
        .join()
        .map_err(|_| OverlayError::Backend("run_with_appkit worker".into()))
}

pub(super) struct Panels(mpsc::Sender<Task>);

fn disconnected() -> OverlayError {
    OverlayError::Unavailable("run_with_appkit".into())
}

impl Panels {
    pub(super) fn new() -> Result<Self, OverlayError> {
        let sender = MAIN.lock().unwrap().clone().ok_or_else(disconnected)?;
        Self::dispatch(&sender, |windows| {
            if windows.is_some() {
                return Err(OverlayError::Unavailable("NSPanel (duplicate)".into()));
            }
            *windows = Some(Windows::new()?);
            Ok(())
        })?;
        Ok(Self(sender))
    }

    fn dispatch<T: Send + 'static>(
        sender: &mpsc::Sender<Task>,
        task: impl FnOnce(&mut Option<Windows>) -> Result<T, OverlayError> + Send + 'static,
    ) -> Result<T, OverlayError> {
        let (tx, rx) = mpsc::channel();
        sender
            .send(Box::new(move |windows| {
                let _ = tx.send(task(windows));
            }))
            .map_err(|_| disconnected())?;
        rx.recv().map_err(|_| disconnected())?
    }

    fn call<T: Send + 'static>(
        &self,
        task: impl FnOnce(&mut Windows) -> Result<T, OverlayError> + Send + 'static,
    ) -> Result<T, OverlayError> {
        Self::dispatch(&self.0, move |state| {
            task(state.as_mut().ok_or_else(disconnected)?)
        })
    }
}

impl Drop for Panels {
    fn drop(&mut self) {
        let _ = self.0.send(Box::new(|windows| {
            windows.take();
        }));
    }
}

fn dock_screen() -> Result<crate::desktop::MonitorInfo, OverlayError> {
    let screens = screens().map_err(|e| OverlayError::Backend(e.to_string()))?;
    screens
        .iter()
        .find(|s| s.info().primary)
        .or_else(|| screens.first())
        .map(|s| s.info())
        .ok_or_else(|| OverlayError::Backend("no screens".into()))
}

impl Surfaces for Panels {
    fn capture_excluded(&self) -> Result<bool, OverlayError> {
        self.call(|windows| Ok(windows.excluded))
    }

    fn workspace(&self) -> Result<Rect, OverlayError> {
        screens()
            .and_then(|s| CoordinateMapper::new(s.iter().map(|s| s.info()).collect()))
            .and_then(|m| m.bounds(None))
            .map_err(|e| OverlayError::Backend(e.to_string()))
    }

    fn pill_dock(&self) -> Result<Rect, OverlayError> {
        Ok(dock_screen()?.bounds)
    }

    fn pill_top_inset(&self) -> Result<u32, OverlayError> {
        let display_id = dock_screen()?
            .id
            .parse::<u32>()
            .map_err(|e| OverlayError::Backend(e.to_string()))?;
        self.call(move |_| Ok(appkit::pill_top_inset(display_id)))
    }

    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        pill_bounds: Rect,
        _revision: u64,
    ) -> Result<(), OverlayError> {
        let (canvas, pill) = (canvas.cloned(), pill.clone());
        self.call(move |windows| windows.draw(canvas.as_ref(), &pill, workspace, pill_bounds))
    }

    fn set_visible(&mut self, visible: bool) -> Result<(), OverlayError> {
        self.call(move |windows| windows.set_visible(visible))
    }

    fn set_editing(&mut self, editing: bool) -> Result<(), OverlayError> {
        self.call(move |windows| windows.set_editing(editing))
    }

    fn poll(&mut self) -> Result<Vec<UiInput>, OverlayError> {
        self.call(|windows| Ok(std::mem::take(&mut windows.events)))
    }
}
