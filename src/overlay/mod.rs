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
#[cfg(target_os = "linux")]
pub fn platform_overlay() -> Result<std::sync::Arc<dyn Overlay>, OverlayError> {
    platform_overlay_with_top_offset(DEFAULT_TOP_OFFSET)
}

pub fn platform_overlay_with_top_offset(
    top_offset: u32,
) -> Result<std::sync::Arc<dyn Overlay>, OverlayError> {
    #[cfg(target_os = "linux")]
    {
        use crate::session::{Outcome, Session};
        if let Outcome::Ready { control, .. } = crate::session::resolve()
            && control.backend == Session::Wayland
        {
            #[cfg(feature = "wayland")]
            {
                match NativeOverlay::wayland_with_top_offset(top_offset) {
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
            Ok(std::sync::Arc::new(X11Overlay::with_top_offset(
                top_offset,
            )?))
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(std::sync::Arc::new(NativeOverlay::with_top_offset(
            top_offset,
        )?))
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

pub trait Overlay: Send + Sync {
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
        Self::with_top_offset(DEFAULT_TOP_OFFSET)
    }

    pub fn with_top_offset(top_offset: u32) -> Result<Self, OverlayError> {
        Ok(Self(native::NativeOverlay::x11_with_top_offset(top_offset)?))
    }
}

#[cfg(target_os = "linux")]
impl Overlay for X11Overlay {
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
