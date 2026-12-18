//! Desktop coordinates refer to the source display, even for downscaled captures.

use std::sync::Arc;

use futures::{future::BoxFuture, stream::BoxStream};
use image::RgbaImage;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

mod driver;
pub mod fake;
mod geometry;
#[cfg(all(target_os = "linux", feature = "wayland"))]
pub mod kwin;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(all(target_os = "linux", feature = "wayland"))]
pub mod wayland;
#[cfg(all(target_os = "linux", feature = "wayland"))]
mod wayland_input;
#[cfg(target_os = "windows")]
pub(crate) mod win32;
#[cfg(target_os = "linux")]
pub mod x11;

use driver::{DesktopCore, Driver};
pub use fake::FakeDesktop;
pub use geometry::{CoordinateMapper, LogicalPoint};
#[cfg(target_os = "macos")]
pub use macos::MacDesktop;
#[cfg(target_os = "windows")]
pub use win32::Win32Desktop;
#[cfg(target_os = "linux")]
pub use x11::X11Desktop;

/// The backend for an explicit session. Callers that already know the answer,
/// such as the CLI after asking the user, use this instead of detection.
#[cfg(target_os = "linux")]
pub fn desktop_for(
    session: crate::session::Session,
) -> Result<Arc<dyn DesktopBackend>, DesktopError> {
    use crate::session::Session;
    match session {
        Session::X11 => Ok(Arc::new(X11Desktop::new()?)),
        #[cfg(feature = "wayland")]
        Session::Wayland => wayland::connect(),
        #[cfg(not(feature = "wayland"))]
        Session::Wayland => Err(DesktopError::Unavailable(
            crate::session::NO_WAYLAND_BUILD.into(),
        )),
    }
}

/// A missing display is a real initialization error. Headless clients can opt
/// into FakeDesktop explicitly without mistaking simulated actions for real ones.
///
/// On Linux this follows [`crate::session::resolve`], the same decision `doctor`
/// and the overlay use.
pub fn platform_desktop() -> Result<Arc<dyn DesktopBackend>, DesktopError> {
    #[cfg(target_os = "linux")]
    {
        use crate::session::{Outcome, resolve};
        match resolve() {
            Outcome::Ready { control, .. } => {
                if let Some(note) = control.note {
                    tracing::info!("{note}");
                }
                let desktop = desktop_for(control.backend)?;
                if control.backend == crate::session::Session::Wayland {
                    if desktop.capabilities().input_injection {
                        if desktop.capabilities().physical_input_monitoring {
                            tracing::warn!(
                                "Wayland input injection is active with the physical input beacon \
                                 (physical takeover and double-Escape are monitored), but synthetic \
                                 input cannot be distinguished from physical clicks on the HUD \
                                 Confirm control yet; use the HUD Stop button or cancel the action \
                                 to release held inputs."
                            );
                        } else {
                            tracing::warn!(
                                "Wayland input injection is active, but physical input takeover and \
                                 double-Escape are not monitored on native Wayland yet; use the HUD \
                                 Stop button or cancel the action to release held inputs."
                            );
                        }
                    } else {
                        tracing::warn!(
                            "Wayland support is in development: screen capture works, \
                             but mouse and keyboard control are not available yet."
                        );
                    }
                }
                Ok(desktop)
            }
            Outcome::Unsupported { reason, .. } => Err(DesktopError::Unavailable(reason)),
            Outcome::NeedsChoice { reason, .. } => Err(DesktopError::Unavailable(format!(
                "{reason}. Choose one with --session wayland or --session x11"
            ))),
            Outcome::Unreachable { reason } => Err(DesktopError::Unavailable(reason)),
            Outcome::Headless => Err(DesktopError::Unavailable(
                "no display found. Run inside a graphical session".into(),
            )),
        }
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Arc::new(Win32Desktop::new()?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Arc::new(MacDesktop::new()?))
    }
}

pub trait DesktopBackend: Send + Sync {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>>;

    /// Resolve points against the named observation. Reject stale geometry and
    /// release held inputs on cancellation or failure.
    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>>;

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>>;
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>>;
    fn capabilities(&self) -> Capabilities;
    /// Name of the capture helper, when one is used, for diagnostics.
    fn capture_backend(&self) -> Option<&'static str> {
        None
    }
    /// Detailed pointer/keyboard readiness when a backend can report it.
    fn input_injection_status(&self) -> Option<InputInjectionStatus> {
        None
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CaptureRequest {
    /// None selects the virtual desktop.
    pub monitor_id: Option<String>,
    /// Maximum output (width, height) in pixels, preserving aspect ratio.
    pub max_size: Option<(u32, u32)>,
    /// Normalized crop within the selected monitor or virtual desktop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<NormRect>,
}

#[derive(Clone, Debug)]
pub struct Observation {
    pub observation_id: u64,
    pub captured_at: Instant,
    pub bounds: Rect,
    pub frame: Arc<RgbaImage>,
    pub monitors: Vec<MonitorInfo>,
    pub active_window: Option<WindowInfo>,
    /// None when the pointer is outside the captured region.
    pub pointer: Option<PointerState>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub id: String,
    pub bounds: Rect,
    /// Physical pixels per logical unit.
    pub scale_factor: f64,
    pub primary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: String,
    pub title: String,
    pub app: Option<String>,
    pub bounds: Option<Rect>,
}

/// Virtual desktop pixels. Monitors may extend left of or above the origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Each axis spans [0, 1] from the first to the last pixel of the observation.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct NormPoint {
    pub x: f64,
    pub y: f64,
}

/// Normalized rectangle in fractional screen coordinates [0, 1].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NormRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// A sampled pointer position, held buttons and wheel delta since the last sample.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PointerState {
    pub point: NormPoint,
    pub left: bool,
    pub right: bool,
    pub scroll: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Primitive {
    Move {
        point: NormPoint,
    },
    Click {
        point: NormPoint,
        button: MouseButton,
        count: u8,
    },
    Press {
        button: MouseButton,
    },
    Release {
        button: MouseButton,
    },
    Drag {
        from: NormPoint,
        to: NormPoint,
        button: MouseButton,
    },
    Scroll {
        target: NormPoint,
        delta: i32,
    },
    Key {
        chord: Vec<String>,
    },
    Text(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputSource {
    Physical,
    Synthetic,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InputEvent {
    pub source: InputSource,
    pub at: Instant,
    pub kind: InputKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum InputKind {
    /// Relative displacement in physical pixels.
    Motion {
        dx: f64,
        dy: f64,
    },
    Button {
        button: MouseButton,
        pressed: bool,
        /// The interactive overlay handles its own clicks during review.
        on_overlay: bool,
    },
    Scroll {
        delta: i32,
    },
    Key {
        key: String,
        pressed: bool,
    },
    /// Coarse physical input activity reported by the evdev safety beacon.
    /// It carries no keycode or coordinates, so it only triggers takeover.
    Activity,
}

/// Separate pointer and keyboard readiness for a backend that can report
/// partial input injection (for example KDE Wayland before a keymap arrives).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputInjectionStatus {
    pub pointer_ready: bool,
    pub pointer_detail: String,
    pub keyboard_ready: bool,
    pub keyboard_detail: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub capture: bool,
    pub capture_exclusion: bool,
    pub input_injection: bool,
    pub physical_input_monitoring: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub observation_id: u64,
    pub started_at: Instant,
    pub completed_at: Instant,
}

#[derive(Debug, Error)]
pub enum DesktopError {
    #[error("Desktop unavailable: {0}")]
    Unavailable(String),
    #[error("Observation {0} no longer matches the display geometry")]
    StaleObservation(u64),
    #[error("Invalid input: {0}")]
    InvalidInput(String),
    #[error("Desktop operation cancelled")]
    Cancelled,
    #[error("Desktop operation failed: {0}")]
    Backend(String),
}
