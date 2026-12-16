//! The application, both panels and their views stay on the main run loop.
use super::*;
use crate::desktop::macos::{
    HUD, Hud, capture_capabilities,
    objc::{Id, class, msg, sel_registerName},
};
use crate::overlay::layout::appkit_geometry;
use core_graphics::{
    display::{
        CGDisplayRegisterReconfigurationCallback, CGDisplayRemoveReconfigurationCallback, CGPoint,
        CGRect, CGSize,
    },
    event::KeyCode,
};
use std::{
    ffi::{CStr, c_char, c_void},
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, Ordering},
};

// Objective-C BOOL is C bool on Apple Silicon and signed char on Intel Macs.
#[cfg(target_arch = "aarch64")]
type ObjcBool = bool;
#[cfg(target_arch = "aarch64")]
const YES: ObjcBool = true;
#[cfg(target_arch = "aarch64")]
const NO: ObjcBool = false;
#[cfg(not(target_arch = "aarch64"))]
type ObjcBool = i8;
#[cfg(not(target_arch = "aarch64"))]
const YES: ObjcBool = 1;
#[cfg(not(target_arch = "aarch64"))]
const NO: ObjcBool = 0;

#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {
    static NSDefaultRunLoopMode: Id;
}
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSDeviceRGBColorSpace: Id;
}
unsafe extern "C" {
    fn pthread_main_np() -> i32;
    fn objc_allocateClassPair(parent: Id, name: *const c_char, extra: usize) -> Id;
    fn objc_registerClassPair(class: Id);
    fn class_addMethod(
        class: Id,
        selector: Id,
        implementation: extern "C" fn(Id, Id) -> ObjcBool,
        types: *const c_char,
    ) -> ObjcBool;
}

#[repr(C)]
#[allow(dead_code)]
struct NSEdgeInsets {
    top: f64,
    left: f64,
    bottom: f64,
    right: f64,
}

// Call the typed implementation directly. A 32-byte struct result would need
// objc_msgSend_stret on x86_64, but ordinary objc_msgSend on arm64.
// The caller must check availability and supply the getter's exact return type.
unsafe fn screen_property<T>(screen: Id, selector: Id) -> T {
    unsafe {
        let get =
            msg!(screen, c"methodForSelector:", unsafe extern "C" fn(Id, Id) -> T, Id => selector);
        get(screen, selector)
    }
}

pub(super) fn pill_top_inset(display_id: u32) -> u32 {
    unsafe {
        // mainScreen follows keyboard focus, which may be on a different display.
        let list = msg!(class(c"NSScreen"), c"screens", Id);
        let key = msg!(class(c"NSString"), c"stringWithUTF8String:", Id,
            *const c_char => c"NSScreenNumber".as_ptr());
        if list.is_null() || key.is_null() {
            return 0;
        }
        for i in 0..msg!(list, c"count", usize) {
            let screen = msg!(list, c"objectAtIndex:", Id, usize => i);
            if screen.is_null() {
                continue;
            }
            let devices = msg!(screen, c"deviceDescription", Id);
            if devices.is_null() {
                continue;
            }
            let number = msg!(devices, c"objectForKey:", Id, Id => key);
            if number.is_null() || msg!(number, c"unsignedIntValue", u32) != display_id {
                continue;
            }
            let frame: CGRect = screen_property(screen, sel_registerName(c"frame".as_ptr()));
            let visible: CGRect =
                screen_property(screen, sel_registerName(c"visibleFrame".as_ptr()));
            let insets = sel_registerName(c"safeAreaInsets".as_ptr());
            let safe_top = if msg!(screen, c"respondsToSelector:", ObjcBool, Id => insets) != NO {
                screen_property::<NSEdgeInsets>(screen, insets).top
            } else {
                0.
            };
            return appkit_geometry::top_inset(
                (frame.origin.y, frame.size.height),
                (visible.origin.y, visible.size.height),
                safe_top,
                msg!(screen, c"backingScaleFactor", f64),
            );
        }
    }
    0
}

static REDRAW: AtomicBool = AtomicBool::new(false);
unsafe extern "C" fn display_changed(_: u32, flags: u32, _: *const c_void) {
    if flags & 1 == 0 {
        REDRAW.store(true, Ordering::Release);
    }
}

pub(super) struct Application(Id);
impl Application {
    pub(super) fn launch() -> Result<Self, OverlayError> {
        unsafe {
            if pthread_main_np() == 0 {
                return Err(disconnected());
            }
            let app = msg!(class(c"NSApplication"), c"sharedApplication", Id);
            if app.is_null() {
                return Err(OverlayError::Unavailable("NSApplication".into()));
            }
            msg!(app, c"setActivationPolicy:", ObjcBool, isize => 1); // Accessory
            msg!(app, c"finishLaunching", ());
            CGDisplayRegisterReconfigurationCallback(display_changed, null());
            Ok(Self(app))
        }
    }

    pub(super) fn pump(&self, mut windows: Option<&mut Windows>) {
        unsafe {
            let until = msg!(class(c"NSDate"), c"dateWithTimeIntervalSinceNow:", Id, f64 => 0.004);
            let e = msg!(self.0, c"nextEventMatchingMask:untilDate:inMode:dequeue:", Id,
                u64 => u64::MAX, Id => until, Id => NSDefaultRunLoopMode, ObjcBool => YES);
            if !e.is_null() && !windows.as_mut().is_some_and(|w| w.handle(e)) {
                msg!(self.0, c"sendEvent:", (), Id => e);
            }
            if let Some(w) = windows {
                if w.visible && w.editing && msg!(w.pill.0, c"isKeyWindow", ObjcBool) == NO {
                    w.editing = false;
                    w.events.push(UiInput::FocusLost);
                }
                if REDRAW.swap(false, Ordering::AcqRel) {
                    w.events.push(UiInput::Redraw);
                }
            }
            msg!(self.0, c"updateWindows", ());
        }
    }
}

impl Drop for Application {
    fn drop(&mut self) {
        unsafe {
            CGDisplayRemoveReconfigurationCallback(display_changed, null());
        }
    }
}

// A borderless panel normally cannot become key. Permit it for the command
// panel alone. Passive mouse clicks are consumed before AppKit can focus it.
fn command_class() -> Result<Id, OverlayError> {
    extern "C" fn can_key(_: Id, _: Id) -> ObjcBool {
        YES
    }
    let name = c"DeskDiveCommandPanel";
    let existing = class(name);
    if !existing.is_null() {
        return Ok(existing);
    }
    unsafe {
        let cls = objc_allocateClassPair(class(c"NSPanel"), name.as_ptr(), 0);
        let encoding = if cfg!(target_arch = "aarch64") {
            c"B@:"
        } else {
            c"c@:"
        };
        if cls.is_null()
            || class_addMethod(
                cls,
                sel_registerName(c"canBecomeKeyWindow".as_ptr()),
                can_key,
                encoding.as_ptr(),
            ) == NO
        {
            return Err(OverlayError::Unavailable(
                "objc_allocateClassPair (NSPanel)".into(),
            ));
        }
        objc_registerClassPair(cls);
        Ok(cls)
    }
}

struct Panel(Id);

impl Panel {
    fn new(canvas: bool) -> Result<Self, OverlayError> {
        let cls = if canvas {
            class(c"NSPanel")
        } else {
            command_class()?
        };
        unsafe {
            let p = msg!(cls, c"alloc", Id);
            let p = msg!(p, c"initWithContentRect:styleMask:backing:defer:", Id,
                CGRect => rect(0., 0., 1., 1.), usize => 1 << 7, usize => 2, ObjcBool => NO); // nonactivating, buffered
            if p.is_null() {
                return Err(OverlayError::Unavailable("NSPanel".into()));
            }
            msg!(p, c"setReleasedWhenClosed:", (), ObjcBool => NO);
            msg!(p, c"setOpaque:", (), ObjcBool => NO);
            msg!(p, c"setBackgroundColor:", (), Id => msg!(class(c"NSColor"), c"clearColor", Id));
            msg!(p, c"setHasShadow:", (), ObjcBool => NO);
            msg!(p, c"setHidesOnDeactivate:", (), ObjcBool => NO);
            msg!(p, c"setLevel:", (), isize => 25); // NSStatusWindowLevel
            msg!(p, c"setCollectionBehavior:", (), usize => 1 | (1 << 8)); // all Spaces, full-screen auxiliary
            msg!(p, c"setBecomesKeyOnlyIfNeeded:", (), ObjcBool => YES);
            msg!(p, c"setIgnoresMouseEvents:", (), ObjcBool => if canvas { YES } else { NO });
            Ok(Self(p))
        }
    }

    fn place(&self, frame: CGRect, content: Id) {
        unsafe {
            msg!(self.0, c"setFrame:display:", (), CGRect => frame, ObjcBool => NO);
            msg!(self.0, c"setContentView:", (), Id => content);
            msg!(self.0, c"display", ());
        }
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        unsafe {
            msg!(self.0, c"close", ());
            msg!(self.0, c"release", ());
        }
    }
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
    CGRect::new(&CGPoint::new(x, y), &CGSize::new(width, height))
}

// NSBitmapImageRep's default layout is premultiplied RGBA, as in tiny-skia.
// AppKit retains the image. No view borrows bytes from the renderer.
fn image_view(bitmap: &Pixmap, crop: Rect, frame: CGRect) -> Result<Id, OverlayError> {
    let row = crop.width as usize * 4;
    let stride = bitmap.width() as usize * 4;
    if crop.x < 0
        || crop.y < 0
        || crop.x as u32 + crop.width > bitmap.width()
        || crop.y as u32 + crop.height > bitmap.height()
    {
        return Err(OverlayError::Backend("NSBitmapImageRep bounds".into()));
    }
    unsafe {
        let rep = msg!(class(c"NSBitmapImageRep"), c"alloc", Id);
        let rep = msg!(rep, c"initWithBitmapDataPlanes:pixelsWide:pixelsHigh:bitsPerSample:samplesPerPixel:hasAlpha:isPlanar:colorSpaceName:bytesPerRow:bitsPerPixel:", Id,
            *mut *mut u8 => null_mut(), isize => crop.width as isize, isize => crop.height as isize,
            isize => 8, isize => 4, ObjcBool => YES, ObjcBool => NO, Id => NSDeviceRGBColorSpace, isize => row as isize, isize => 32);
        msg!(rep, c"autorelease", Id);
        let dst = msg!(rep, c"bitmapData", *mut u8);
        if dst.is_null() {
            return Err(OverlayError::Backend("NSBitmapImageRep".into()));
        }
        for y in 0..crop.height as usize {
            let start = (crop.y as usize + y) * stride + crop.x as usize * 4;
            std::ptr::copy_nonoverlapping(bitmap.data().as_ptr().add(start), dst.add(y * row), row);
        }
        let image =
            msg!(msg!(class(c"NSImage"), c"alloc", Id), c"initWithSize:", Id, CGSize => frame.size);
        msg!(image, c"autorelease", Id);
        msg!(image, c"addRepresentation:", (), Id => rep);
        let view =
            msg!(msg!(class(c"NSImageView"), c"alloc", Id), c"initWithFrame:", Id, CGRect => frame);
        msg!(view, c"autorelease", Id);
        msg!(view, c"setImageScaling:", (), usize => 1); // NSImageScaleAxesIndependently
        msg!(view, c"setImage:", (), Id => image);
        Ok(view)
    }
}

pub(super) struct Windows {
    canvas: Panel,
    pill: Panel,
    bounds: CGRect,
    scale: f64,
    visible: bool,
    pub(super) excluded: bool,
    editing: bool,
    pub(super) events: Vec<UiInput>,
}

impl Windows {
    pub(super) fn new() -> Result<Self, OverlayError> {
        Ok(Self {
            canvas: Panel::new(true)?,
            pill: Panel::new(false)?,
            bounds: CGRect::default(),
            scale: 1.,
            visible: false,
            excluded: capture_capabilities().1,
            editing: false,
            events: vec![],
        })
    }

    pub(super) fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        b: Rect,
    ) -> Result<(), OverlayError> {
        let screens = screens().map_err(|e| OverlayError::Backend(e.to_string()))?;
        // Quartz starts at the top left, AppKit at the bottom left of screen 0.
        let flip = |r: CGRect| {
            rect(
                r.origin.x,
                appkit_geometry::flip_y(screens[0].points.size.height, r.origin.y, r.size.height),
                r.size.width,
                r.size.height,
            )
        };
        if let Some(canvas) = canvas {
            let (mut x, mut y, mut right, mut bottom) = (0f64, 0f64, 0f64, 0f64);
            for s in &screens {
                let r = s.points;
                x = x.min(r.origin.x);
                y = y.min(r.origin.y);
                right = right.max(r.origin.x + r.size.width);
                bottom = bottom.max(r.origin.y + r.size.height);
            }
            let frame = flip(rect(x, y, right - x, bottom - y));
            unsafe {
                let content = msg!(msg!(class(c"NSView"), c"alloc", Id), c"initWithFrame:", Id, CGRect => frame);
                msg!(content, c"autorelease", Id);
                for s in &screens {
                    let mut crop = s.pixels;
                    crop.x -= workspace.x;
                    crop.y -= workspace.y;
                    let mut local = flip(s.points);
                    local.origin.x -= frame.origin.x;
                    local.origin.y -= frame.origin.y;
                    let view = image_view(canvas, crop, local)?;
                    msg!(content, c"addSubview:", (), Id => view);
                }
                self.canvas.place(frame, content);
            }
        }
        let s = screens
            .iter()
            .find(|s| s.pixels.contains(b.x, b.y))
            .unwrap_or(&screens[0]);
        let x = b.x.clamp(
            s.pixels.x,
            s.pixels.x + s.pixels.width.saturating_sub(b.width) as i32,
        );
        let y = b.y.clamp(
            s.pixels.y,
            s.pixels.y + s.pixels.height.saturating_sub(b.height) as i32,
        );
        self.scale = s.scale;
        self.bounds = CGRect::new(
            &s.to_point(x, y),
            &CGSize::new(f64::from(b.width) / s.scale, f64::from(b.height) / s.scale),
        );
        let frame = flip(self.bounds);
        let view = image_view(pill, Rect { x: 0, y: 0, ..b }, frame)?;
        self.pill.place(frame, view);
        if self.visible {
            self.publish();
        }
        Ok(())
    }

    fn publish(&self) {
        let ids =
            [&self.canvas, &self.pill].map(|p| unsafe { msg!(p.0, c"windowNumber", isize) as u32 });
        *HUD.lock().unwrap() = Some(Hud {
            ids,
            pill: self.bounds,
        });
    }

    pub(super) fn set_visible(&mut self, visible: bool) -> Result<(), OverlayError> {
        // Quartz can composite a window list with both panel IDs removed. Only
        // order out the panels on hosts where that capture path is unavailable.
        if self.visible == visible {
            return Ok(());
        }
        self.visible = visible;
        unsafe {
            if visible {
                msg!(self.canvas.0, c"orderFrontRegardless", ());
                msg!(self.pill.0, c"orderFrontRegardless", ());
                self.publish();
                if self.editing {
                    msg!(self.pill.0, c"makeKeyWindow", ());
                }
            } else {
                msg!(self.pill.0, c"orderOut:", (), Id => null_mut());
                msg!(self.canvas.0, c"orderOut:", (), Id => null_mut());
                HUD.lock().unwrap().take();
            }
        }
        Ok(())
    }

    pub(super) fn set_editing(&mut self, editing: bool) -> Result<(), OverlayError> {
        if self.visible && editing != self.editing {
            unsafe {
                if editing {
                    msg!(self.pill.0, c"makeKeyWindow", ());
                    if msg!(self.pill.0, c"isKeyWindow", ObjcBool) == NO {
                        return Err(OverlayError::Backend("NSPanel.makeKeyWindow".into()));
                    }
                } else {
                    msg!(self.pill.0, c"orderOut:", (), Id => null_mut());
                    msg!(self.pill.0, c"orderFrontRegardless", ());
                }
            }
        }
        self.editing = editing;
        Ok(())
    }

    fn handle(&mut self, event: Id) -> bool {
        unsafe {
            if !self.visible || msg!(event, c"window", Id) != self.pill.0 {
                return false;
            }
            let input = match msg!(event, c"type", usize) {
                1 => {
                    // leftMouseDown
                    let p = msg!(event, c"locationInWindow", CGPoint);
                    let (x, y) =
                        appkit_geometry::local_pixel(p.x, p.y, self.bounds.size.height, self.scale);
                    UiInput::Click {
                        x,
                        y,
                        revision: None,
                    }
                }
                10 if self.editing => match msg!(event, c"keyCode", u16) {
                    KeyCode::DELETE => UiInput::Backspace,
                    KeyCode::ESCAPE => UiInput::Escape,
                    KeyCode::RETURN | KeyCode::ANSI_KEYPAD_ENTER => UiInput::Enter,
                    _ => {
                        let chars = msg!(event, c"characters", Id);
                        let text = msg!(chars, c"UTF8String", *const c_char);
                        if text.is_null() {
                            return true;
                        }
                        let text = CStr::from_ptr(text).to_string_lossy();
                        if text.is_empty()
                            || text
                                .chars()
                                .any(|c| c.is_control() || ('\u{f700}'..='\u{f8ff}').contains(&c))
                        {
                            return true;
                        }
                        UiInput::Text(text.into_owned())
                    }
                },
                _ => return false,
            };
            self.events.push(input);
            true
        }
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        let _ = self.set_visible(false);
    }
}
