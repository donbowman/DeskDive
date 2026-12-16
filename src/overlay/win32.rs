//! Both layered windows and the message pump live on the HUD thread.

use std::{
    cell::RefCell,
    io,
    ptr::{null, null_mut},
};
use tiny_skia::Pixmap;
use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM,
        },
        Graphics::{
            Dwm::DwmFlush,
            Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION},
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{GetFocus, SetFocus},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

use super::native::{Surfaces, UiInput};
use super::*;
use crate::desktop::win32::{
    PILL_PROPERTY, exclude_from_capture,
    gdi::{self, Dib, PhysicalPixels},
    is_own_input,
};

const CLASS: PCWSTR = w!("DeskDive.Layer");

fn backend(error: io::Error) -> OverlayError {
    OverlayError::Backend(error.to_string())
}

#[derive(Default)]
struct Pending {
    inputs: Vec<UiInput>,
    high_surrogate: Option<u16>,
}

impl Pending {
    fn character(&mut self, unit: u16) {
        if (0xd800..=0xdbff).contains(&unit) {
            self.high_surrogate = Some(unit);
            return;
        }
        let character = char::decode_utf16(self.high_surrogate.take().into_iter().chain([unit]))
            .find_map(Result::ok);
        match character {
            Some('\r') => self.inputs.push(UiInput::Enter),
            Some('\u{8}') => self.inputs.push(UiInput::Backspace),
            Some('\u{1b}') => self.inputs.push(UiInput::Escape),
            Some(ch) if !ch.is_control() => self.inputs.push(UiInput::Text(ch.into())),
            _ => {}
        }
    }
}

// The window procedure also receives synchronous messages (e.g. IME output)
// outside DispatchMessageW. Buffer them without retaining a pointer to Windows.
thread_local! {
    static PENDING: RefCell<Pending> = RefCell::default();
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as LRESULT,
        WM_NCHITTEST
            if unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TRANSPARENT != 0 =>
        {
            return HTTRANSPARENT as LRESULT;
        }
        WM_LBUTTONDOWN if !is_own_input() => {
            let x = i32::from(lp as i16);
            let y = i32::from((lp >> 16) as i16);
            PENDING.with_borrow_mut(|state| {
                state.inputs.push(UiInput::Click {
                    x,
                    y,
                    revision: None,
                })
            });
        }
        WM_CHAR if unsafe { GetFocus() } == hwnd => {
            PENDING.with_borrow_mut(|state| state.character(wp as u16));
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            PENDING.with_borrow_mut(|state| state.inputs.push(UiInput::Redraw));
        }
        WM_CLOSE => PENDING.with_borrow_mut(|state| state.inputs.push(UiInput::Escape)),
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    0
}

struct Layer(HWND);

impl Layer {
    fn new(extra: WINDOW_EX_STYLE) -> Result<Self, OverlayError> {
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | extra,
                CLASS,
                null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            )
        };
        if hwnd.is_null() {
            return Err(OverlayError::Unavailable(
                io::Error::last_os_error().to_string(),
            ));
        }
        Ok(Self(hwnd))
    }

    fn draw(&self, image: &Pixmap, bounds: Rect) -> Result<(), OverlayError> {
        let mut bitmap = Dib::new(bounds.width, bounds.height).map_err(backend)?;
        let dc = bitmap.upload(image.data()).map_err(backend)?;
        let location = POINT {
            x: bounds.x,
            y: bounds.y,
        };
        let size = SIZE {
            cx: bounds.width as i32,
            cy: bounds.height as i32,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let ok = unsafe {
            UpdateLayeredWindow(
                self.0,
                null_mut(),
                &location,
                &size,
                dc,
                &POINT::default(),
                0,
                &blend,
                ULW_ALPHA,
            )
        };
        if ok == 0 {
            return Err(backend(io::Error::last_os_error()));
        }
        Ok(())
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        unsafe {
            RemovePropW(self.0, PILL_PROPERTY);
            DestroyWindow(self.0);
        }
    }
}

pub(super) struct Windows {
    canvas: Layer,
    pill: Layer,
    excluded: bool,
    visible: bool,
    target: Option<HWND>,
    _pixels: PhysicalPixels,
}

impl Windows {
    pub(super) fn new() -> Result<Self, OverlayError> {
        let pixels = PhysicalPixels::enter().map_err(backend)?;
        unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: GetModuleHandleW(null()),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: CLASS,
                ..Default::default()
            };
            // One process-local class is shared by all HUD instances.
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(OverlayError::Unavailable(
                    io::Error::last_os_error().to_string(),
                ));
            }
        }
        let canvas = Layer::new(WS_EX_TRANSPARENT)?;
        let pill = Layer::new(0)?;
        if unsafe { SetPropW(pill.0, PILL_PROPERTY, pill.0) } == 0 {
            return Err(backend(io::Error::last_os_error()));
        }
        let excluded = exclude_from_capture(canvas.0) & exclude_from_capture(pill.0);
        Ok(Self {
            canvas,
            pill,
            excluded,
            visible: false,
            target: None,
            _pixels: pixels,
        })
    }

    fn focus_editor(&self) -> Result<(), OverlayError> {
        unsafe {
            if GetForegroundWindow() != self.pill.0 && SetForegroundWindow(self.pill.0) == 0 {
                return Err(OverlayError::Backend("SetForegroundWindow".into()));
            }
            SetFocus(self.pill.0);
            if GetFocus() != self.pill.0 {
                return Err(backend(io::Error::last_os_error()));
            }
        }
        Ok(())
    }
}

impl Surfaces for Windows {
    fn capture_excluded(&self) -> Result<bool, OverlayError> {
        Ok(self.excluded)
    }

    fn workspace(&self) -> Result<Rect, OverlayError> {
        gdi::workspace().map_err(backend)
    }

    fn pill_dock(&self) -> Result<Rect, OverlayError> {
        gdi::primary().map_err(backend)
    }

    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        pill_bounds: Rect,
        _revision: u64,
    ) -> Result<(), OverlayError> {
        if let Some(image) = canvas {
            self.canvas.draw(image, workspace)?;
        }
        self.pill.draw(pill, pill_bounds)
    }

    fn set_visible(&mut self, visible: bool) -> Result<(), OverlayError> {
        if self.visible == visible {
            return Ok(());
        }
        let command = if visible { SW_SHOWNOACTIVATE } else { SW_HIDE };
        unsafe {
            ShowWindow(self.canvas.0, command);
            ShowWindow(self.pill.0, command);
        }
        self.visible = visible;
        if !visible {
            // Without native exclusion, wait for the compositor before the
            // caller acquires the desktop DC for capture.
            let result = unsafe { DwmFlush() };
            if result < 0 {
                // A failed hide must not strand the HUD off screen.
                let _ = self.set_visible(true);
                return Err(OverlayError::Backend(format!("DwmFlush: {result:#x}")));
            }
        } else if self.target.is_some() {
            self.focus_editor()?;
        }
        Ok(())
    }

    fn set_editing(&mut self, editing: bool) -> Result<(), OverlayError> {
        if editing && self.target.is_none() {
            // The controller has now acknowledged BeginEdit by presenting
            // Editing. Earlier passive clicks never activate this window.
            self.target = Some(unsafe { GetForegroundWindow() });
            if self.visible
                && let Err(error) = self.focus_editor()
            {
                let _ = self.set_editing(false);
                return Err(error);
            }
        } else if !editing && let Some(target) = self.target.take() {
            PENDING.with_borrow_mut(|state| state.high_surrogate = None);
            unsafe {
                // If the user switched apps, honor that choice.
                if GetForegroundWindow() == self.pill.0
                    && IsWindow(target) != 0
                    && SetForegroundWindow(target) == 0
                {
                    return Err(OverlayError::Backend("SetForegroundWindow".into()));
                }
            }
        }
        Ok(())
    }

    fn poll(&mut self) -> Result<Vec<UiInput>, OverlayError> {
        let mut msg = MSG::default();
        unsafe {
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    return Err(OverlayError::Unavailable("WM_QUIT".into()));
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let mut inputs = PENDING.with_borrow_mut(|state| std::mem::take(&mut state.inputs));
        if self.visible && self.target.is_some() && unsafe { GetFocus() } != self.pill.0 {
            self.set_editing(false)?;
            inputs.push(UiInput::FocusLost);
        }
        Ok(inputs)
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        let _ = self.set_editing(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_decodes_surrogate_pairs_and_control_characters() {
        let mut state = Pending::default();
        for unit in "字🌊\u{8}\r\u{1b}".encode_utf16() {
            state.character(unit);
        }
        assert!(matches!(state.inputs.as_slice(), [
            UiInput::Text(a), UiInput::Text(b), UiInput::Backspace, UiInput::Enter, UiInput::Escape
        ] if a == "字" && b == "🌊"));
    }
}
