use futures::{future::BoxFuture, stream::BoxStream};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::time::Instant;

use crate::desktop::{NormPoint, Rect};

mod fake;
mod layout;
#[cfg(target_os = "macos")]
mod macos;
mod native;
mod render;
#[cfg(all(target_os = "linux", feature = "wayland"))]
mod wayland;
#[cfg(target_os = "windows")]
mod win32;
#[cfg(target_os = "linux")]
mod x11;

pub use fake::{FakeOverlay, NoopOverlay};
pub use layout::{DEFAULT_TOP_OFFSET, PillLayout};
#[cfg(target_os = "macos")]
pub use macos::run_with_appkit;
pub use native::NativeOverlay;
pub use render::RenderedScene;

/// The HUD for this machine. On Linux it follows the same session decision as
/// the desktop backend, so the two can never disagree about which display
/// server they are on.
pub fn platform_overlay() -> Result<std::sync::Arc<dyn Overlay>, OverlayError> {
    platform_overlay_with_top_offset(DEFAULT_TOP_OFFSET)
}

pub fn platform_overlay_with_top_offset(
    top_offset: u32,
) -> Result<std::sync::Arc<dyn Overlay>, OverlayError> {
    platform_overlay_with_options(HudOptions {
        top_offset,
        scale: None,
    })
}

pub fn platform_overlay_with_options(
    options: HudOptions,
) -> Result<std::sync::Arc<dyn Overlay>, OverlayError> {
    #[cfg(target_os = "linux")]
    {
        use crate::session::{Outcome, Session};
        if let Outcome::Ready { control, .. } = crate::session::resolve()
            && control.backend == Session::Wayland
        {
            #[cfg(feature = "wayland")]
            {
                match NativeOverlay::wayland_with_options(options) {
                    Ok(overlay) => Ok(std::sync::Arc::new(overlay)),
                    Err(error) => {
                        // A capture-only session still works, for example over MCP,
                        // so run without a HUD instead of failing.
                        tracing::warn!(
                            "No on-screen overlay on native Wayland ({error}). Continuing without one."
                        );
                        Ok(std::sync::Arc::new(NoopOverlay))
                    }
                }
            }
            #[cfg(not(feature = "wayland"))]
            {
                tracing::warn!(
                    "No on-screen overlay on native Wayland in a build without --features wayland. Continuing without one."
                );
                Ok(std::sync::Arc::new(NoopOverlay))
            }
        } else {
            Ok(std::sync::Arc::new(X11Overlay::with_options(options)?))
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(std::sync::Arc::new(NativeOverlay::with_options(options)?))
    }
}

/// True when DeskDive will drive native Wayland. A Wayland desktop driven
/// through XWayland uses the X11 HUD like any X11 session.
#[cfg(all(target_os = "linux", any(test, feature = "wayland")))]
fn uses_native_wayland(outcome: &crate::session::Outcome) -> bool {
    use crate::session::{Outcome, Session};
    matches!(outcome, Outcome::Ready { control, .. } if control.backend == Session::Wayland)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::session::{Control, How, Outcome, Session};

    fn ready(session: Session, backend: Session) -> Outcome {
        Outcome::Ready {
            session,
            how: How::Remembered,
            control: Control {
                backend,
                note: None,
            },
        }
    }

    #[test]
    fn only_native_wayland_selects_the_wayland_backend_for_the_hud() {
        assert!(uses_native_wayland(&ready(
            Session::Wayland,
            Session::Wayland
        )));
        assert!(!uses_native_wayland(&ready(Session::X11, Session::X11)));
        // Wayland detected, driven through XWayland: the X11 HUD applies.
        assert!(!uses_native_wayland(&ready(Session::Wayland, Session::X11)));
        // Nothing to drive means no decision here; the X11 overlay reports why.
        assert!(!uses_native_wayland(&Outcome::Headless));
        assert!(!uses_native_wayland(&Outcome::Unsupported {
            session: Session::Wayland,
            how: How::Remembered,
            reason: String::new(),
        }));
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HudOptions {
    /// Physical pixels, including on Retina displays.
    pub top_offset: u32,
    pub scale: Option<f32>,
}

impl Default for HudOptions {
    fn default() -> Self {
        Self {
            top_offset: DEFAULT_TOP_OFFSET,
            scale: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureStrategy {
    Native,
    Hide,
    Reconstruct,
}

#[derive(Clone, Debug, Default)]
pub struct HudContext {
    pub generation_id: u64,
    pub command: Option<std::sync::Arc<str>>,
    pub review_target: Option<HudTarget>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HudTarget {
    pub point: (i32, i32),
    pub bounds: Option<Rect>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudPhase {
    Thinking,
    Locating,
    Moving,
    Clicking,
    Dragging,
    Scrolling,
    Typing,
    Checking,
}

#[derive(Clone, Debug)]
pub struct HudCue {
    pub generation_id: u64,
    pub seq: u64,
    pub at: Instant,
    pub kind: HudCueKind,
}

#[derive(Clone, Debug)]
pub enum HudCueKind {
    Partial(String),
    Phase(HudPhase),
    Target(HudTarget),
    Drag { from: (i32, i32), to: (i32, i32) },
    Click { at: (i32, i32) },
    Shortcut(String),
    ActionFinished,
}

pub trait Overlay: Send + Sync {
    fn present_hud(
        &self,
        scene: Scene,
        _context: HudContext,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.present(scene)
    }
    /// Normal completion can leave a just-acknowledged click or shortcut
    /// visible until its deadline. Interruptions always use present_hud.
    fn finish_hud(
        &self,
        scene: Scene,
        context: HudContext,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.present_hud(scene, context)
    }
    /// Stop accepting cues from a cancelled turn before input cleanup awaits.
    fn invalidate_feedback(&self, _generation_id: u64) {}
    fn feedback(&self, _cue: HudCue) {}
    fn hud_diagnostics(&self) -> Option<(f32, CaptureStrategy)> {
        None
    }

    fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>>;
    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>>;
    /// Paired with restore_after_capture even if the capture itself fails.
    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>>;
    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct Scene {
    pub revision: u64,
    /// Reference rectangle for normalized points on the annotation canvas.
    pub bounds: Rect,
    pub shapes: Vec<OverlayShape>,
    pub pill: PillState,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayShape {
    Circle { center: NormPoint, radius_px: f64 },
    Box { bounds: Rect },
    Arrow { from: NormPoint, to: NormPoint },
    Label { at: NormPoint, text: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PillState {
    Ready,
    Listening,
    Running,
    Paused,
    Editing,
    Reviewing(ReviewPrompt),
    Terminated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewPrompt {
    pub review_id: u64,
    pub summary: String,
    pub deadline: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayEvent {
    StopClicked,
    ConfirmClicked(u64),
    CancelClicked(u64),
    BeginEdit,
    CancelEdit,
    SubmitCommand(String),
    ResumeClicked,
}

#[derive(Debug, Error)]
pub enum OverlayError {
    #[error("Overlay unavailable: {0}")]
    Unavailable(String),
    #[error("Overlay operation failed: {0}")]
    Backend(String),
}

/// Explicit X11 HUD, independent of the session resolver. Used by the X11
/// desktop tests and whenever the resolved backend is X11.
#[cfg(target_os = "linux")]
pub struct X11Overlay(native::NativeOverlay);

#[cfg(target_os = "linux")]
impl X11Overlay {
    pub fn new() -> Result<Self, OverlayError> {
        Self::with_options(HudOptions::default())
    }

    pub fn with_top_offset(top_offset: u32) -> Result<Self, OverlayError> {
        Self::with_options(HudOptions {
            top_offset,
            scale: None,
        })
    }

    pub fn with_options(options: HudOptions) -> Result<Self, OverlayError> {
        Ok(Self(native::NativeOverlay::x11_with_options(options)?))
    }
}

#[cfg(target_os = "linux")]
impl Overlay for X11Overlay {
    fn present_hud(
        &self,
        scene: Scene,
        context: HudContext,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.0.present_hud(scene, context)
    }
    fn finish_hud(
        &self,
        scene: Scene,
        context: HudContext,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.0.finish_hud(scene, context)
    }
    fn invalidate_feedback(&self, generation_id: u64) {
        self.0.invalidate_feedback(generation_id);
    }
    fn feedback(&self, cue: HudCue) {
        self.0.feedback(cue);
    }
    fn hud_diagnostics(&self) -> Option<(f32, CaptureStrategy)> {
        self.0.hud_diagnostics()
    }
    fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.0.present(scene)
    }
    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        self.0.events()
    }
    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.0.hide_for_capture()
    }
    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.0.restore_after_capture()
    }
}
