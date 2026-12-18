use super::*;
use crate::ui_copy::*;

// Keep AppKit's bottom-left point coordinates out of the pixel layout.
#[cfg(any(target_os = "macos", test))]
pub(super) mod appkit_geometry {
    pub fn top_inset(
        (y, height): (f64, f64),
        (visible_y, visible_height): (f64, f64),
        safe_top: f64,
        scale: f64,
    ) -> u32 {
        let menu = (y + height) - (visible_y + visible_height);
        (menu.max(safe_top).max(0.0) * scale.max(0.0)).ceil() as u32
    }

    pub fn flip_y(primary_height: f64, top: f64, height: f64) -> f64 {
        primary_height - top - height
    }

    pub fn local_pixel(x: f64, y: f64, height: f64, scale: f64) -> (i32, i32) {
        (
            (x * scale).floor() as i32,
            ((height - y) * scale).floor() as i32,
        )
    }
}

#[cfg(feature = "wayland")]
pub(super) const MAX_PILL_WIDTH: u32 = 672;

impl PillState {
    pub fn status(&self) -> &'static str {
        match self {
            Self::Ready => STATUS_READY,
            Self::Listening => STATUS_LISTENING,
            Self::Running => STATUS_RUNNING,
            Self::Paused => STATUS_PAUSED,
            Self::Editing => STATUS_EDITING,
            Self::Reviewing(_) => STATUS_REVIEWING,
            Self::Terminated => STATUS_TERMINATED,
        }
    }

    pub fn countdown(&self, now: Instant) -> Option<String> {
        self.review_timer(now, false)
    }

    pub(super) fn review_timer(&self, now: Instant, compact: bool) -> Option<String> {
        let Self::Reviewing(prompt) = self else {
            return None;
        };
        let remaining = prompt.deadline.saturating_duration_since(now);
        let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
        Some(if compact {
            format!("{seconds}s")
        } else {
            FMT_AUTO_CANCEL.replace("{}", &seconds.to_string())
        })
    }
}

/// The surface bounds are global. Hit regions are local to the Pill, in pixels.
/// Painting and interaction use the same layout, including on narrow displays.
#[derive(Debug, Clone)]
pub struct PillLayout {
    pub bounds: Rect,
    pub scale: f32,
    pub orb: Rect,
    pub editor: Option<Rect>,
    pub stop: Option<Rect>,
    pub resume: Option<Rect>,
    pub confirm: Option<Rect>,
    pub cancel: Option<Rect>,
    pub(super) status: Rect,
    pub(super) host: Rect,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OrbAction {
    None,
    Edit,
    Resume,
}

/// Geometry and actions that determine the meaning of a queued click.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct InteractiveLayout {
    bounds: Rect,
    editor: Option<Rect>,
    resume: Option<Rect>,
    orb: Rect,
    orb_action: OrbAction,
    pub stop: Option<(Rect, Rect)>,
    pub confirm: Option<(Rect, Rect)>,
    cancel: Option<Rect>,
    pub review_id: Option<u64>,
}

/// Default distance from the top of the workspace to the Pill, in pixels.
pub const DEFAULT_TOP_OFFSET: u32 = 18;

impl PillLayout {
    pub fn new(scene: &Scene, workspace: Rect) -> Self {
        Self::with_top_offset(scene, workspace, DEFAULT_TOP_OFFSET)
    }

    /// Dock the Pill `top_offset` pixels below the top of its host display.
    /// `host` is the physical display hosting the Pill, not the combined
    /// virtual desktop: on asymmetric multi-monitor layouts the union has
    /// dead space where no display exists. The offset is clamped so the
    /// Pill stays fully inside `host`, which lets notched displays move it
    /// below the camera housing.
    pub fn with_top_offset(scene: &Scene, host: Rect, top_offset: u32) -> Self {
        Self::with_options(
            scene,
            host,
            HudOptions {
                top_offset,
                scale: None,
            },
        )
    }

    pub fn with_options(scene: &Scene, host: Rect, options: HudOptions) -> Self {
        let requested = options
            .scale
            .filter(|s| s.is_finite())
            .unwrap_or(1.)
            .clamp(0.5, 3.);
        // Preserve the two-row layout on narrow monitors. Below its minimum
        // width shrink the entire drawing, including hit regions, together.
        let scale = requested.min(host.width as f32 / 280.);
        let available = ((host.width as f32 / scale).floor() as u32).max(280);
        let paused = scene.pill == PillState::Paused;
        let review = matches!(scene.pill, PillState::Reviewing(_));
        let stopped = scene.pill == PillState::Terminated;
        let width = match &scene.pill {
            PillState::Reviewing(_) => 656,
            PillState::Paused => 672,
            PillState::Terminated => 148,
            _ => 512,
        }
        .min(available);
        // Keep the countdown and review summary on their own rows if the
        // controls would crowd them out. Paused has the longest status label.
        let stacked = !stopped && (width < 460 || ((review || paused) && width < 600));
        let height = match (review, stacked) {
            (true, true) => 120,
            (true, false) => 76,
            (false, true) => 98,
            (false, false) => 56,
        };
        let scale = scale.min(host.height as f32 / height as f32);
        let px = |v: u32| (v as f32 * scale).round() as u32;
        let w = px(width).min(host.width);
        let h = px(height).min(host.height);
        let bounds = Rect {
            x: host.x.saturating_add_unsigned((host.width - w) / 2),
            y: host
                .y
                .saturating_add_unsigned(options.top_offset.min(host.height - h)),
            width: w,
            height: h,
        };
        Self::logical(&scene.pill, width, height, stacked).physical(host, bounds, scale)
    }

    /// Uniformly scale the constant live frame around the center of the host.
    /// Stop stays on the same physical rectangle across active states at a
    /// fixed scale, while a DPI change rescales the whole frame together.
    pub(super) fn live(scene: &Scene, host: Rect, options: HudOptions) -> Self {
        if scene.pill == PillState::Terminated {
            return Self::with_options(scene, host, options);
        }
        let requested = options
            .scale
            .filter(|s| s.is_finite())
            .unwrap_or(1.)
            .clamp(0.5, 3.);
        let scale = requested
            .min(host.width as f32 / 280.)
            .min(host.height as f32 / 120.);
        let available = ((host.width as f32 / scale).floor() as u32).max(280);
        let width = available.min(672);
        let stacked = width < 600;
        let height = if stacked { 120 } else { 76 };
        let scale = scale.min(host.height as f32 / height as f32);
        let px = |n: u32| (n as f32 * scale).round() as u32;
        let w = px(width).min(host.width);
        let h = px(height).min(host.height);
        let bounds = Rect {
            x: host
                .x
                .saturating_add_unsigned((host.width.saturating_sub(w)) / 2),
            y: host
                .y
                .saturating_add_unsigned(options.top_offset.min(host.height.saturating_sub(h))),
            width: w,
            height: h,
        };
        let mut logical = Self::logical(&scene.pill, width, height, stacked);
        // Reserve the entire Stop column, including above stacked controls.
        if stacked {
            logical.status.width = width.saturating_sub(140);
        }
        if let Some(editor) = &mut logical.editor
            && !stacked
        {
            editor.y = 20;
        }
        logical.physical(host, bounds, scale)
    }

    fn physical(self, host: Rect, bounds: Rect, scale: f32) -> Self {
        let px = |n: u32| (n as f32 * scale).round() as u32;
        // Round edges, so adjacent rectangles never overlap at fractional DPI.
        let physical = |r: Rect| {
            let x = px(r.x as u32);
            let y = px(r.y as u32);
            Rect {
                x: x as i32,
                y: y as i32,
                width: px(r.x as u32 + r.width) - x,
                height: px(r.y as u32 + r.height) - y,
            }
        };
        let regions = self;
        Self {
            bounds,
            host,
            scale,
            orb: physical(regions.orb),
            status: physical(regions.status),
            editor: regions.editor.map(physical),
            stop: regions.stop.map(physical),
            resume: regions.resume.map(physical),
            confirm: regions.confirm.map(physical),
            cancel: regions.cancel.map(physical),
        }
    }

    fn logical(state: &PillState, width: u32, height: u32, stacked: bool) -> Self {
        let paused = *state == PillState::Paused;
        let stopped = *state == PillState::Terminated;
        let review = matches!(state, PillState::Reviewing(_));
        let mut edge = width as i32 - 10;
        let mut control = |w: i32| {
            edge -= w;
            let rect = Rect {
                x: edge,
                y: if stacked {
                    height as i32 - 46
                } else {
                    (height as i32 - 36) / 2
                },
                width: w as u32,
                height: 36,
            };
            edge -= 8;
            rect
        };
        let stop = (!stopped).then(|| control(76));
        let cancel = review.then(|| control(74));
        let confirm = review.then(|| control(88));
        let resume = paused.then(|| control(84));
        let orb = Rect {
            x: 8,
            y: if stacked {
                if review { 19 } else { 8 }
            } else {
                (height as i32 - 36) / 2
            },
            width: 32,
            height: 36,
        };
        let mut status = Rect {
            x: 44,
            y: 0,
            width: if stacked {
                width.saturating_sub(54)
            } else {
                (edge - 44).max(0) as u32
            },
            height: if stacked { 52 } else { height },
        };
        let editor = if review || stopped {
            None
        } else if stacked {
            Some(Rect {
                x: 10,
                y: height as i32 - 46,
                width: (edge - 10).max(0) as u32,
                height: 36,
            })
        } else {
            let label = if paused {
                194
            } else if *state == PillState::Editing {
                148
            } else {
                92
            };
            status.width = label.min(status.width.saturating_sub(104));
            let x = status.x + status.width as i32 + 8;
            Some(Rect {
                x,
                y: 10,
                width: (edge - x).max(0) as u32,
                height: 36,
            })
        };
        Self {
            bounds: Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            host: Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            scale: 1.,
            orb,
            status,
            editor,
            stop,
            resume,
            confirm,
            cancel,
        }
    }

    pub(super) fn badge(&self, text: &str) -> Rect {
        let scale = self.scale;
        let gap = (10. * scale).round() as i32;
        let width = (((text.chars().count().min(32) as f32 * 10. + 28.) * scale).round() as u32)
            .min(self.host.width);
        let height = ((32. * scale).round() as u32).min(self.host.height);
        let b = self.bounds;
        let max_x = self.host.x.saturating_add_unsigned(self.host.width - width);
        let max_y = self
            .host
            .y
            .saturating_add_unsigned(self.host.height - height);
        let x =
            b.x.saturating_add((b.width as i32 - width as i32) / 2)
                .clamp(self.host.x, max_x);
        let below_edge = b.y.saturating_add_unsigned(b.height);
        let above = b.y.saturating_sub_unsigned(height).saturating_sub(gap);
        let y = if below_edge.saturating_add(gap) <= max_y {
            below_edge.saturating_add(gap)
        } else if below_edge <= max_y {
            max_y
        } else if above >= self.host.y {
            above
        } else if b.y.saturating_sub_unsigned(height) >= self.host.y {
            self.host.y
        } else {
            above.max(self.host.y)
        };
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    pub(super) fn interactive(&self, state: &PillState) -> InteractiveLayout {
        let local_and_screen = |r: Rect| {
            (
                r,
                Rect {
                    x: self.bounds.x.saturating_add(r.x),
                    y: self.bounds.y.saturating_add(r.y),
                    ..r
                },
            )
        };
        InteractiveLayout {
            bounds: self.bounds,
            editor: self.editor,
            resume: self.resume,
            orb: self.orb,
            orb_action: match state {
                PillState::Reviewing(_) | PillState::Terminated => OrbAction::None,
                PillState::Paused => OrbAction::Resume,
                _ => OrbAction::Edit,
            },
            stop: self.stop.map(local_and_screen),
            confirm: self.confirm.map(local_and_screen),
            cancel: self.cancel,
            review_id: match state {
                PillState::Reviewing(p) => Some(p.review_id),
                _ => None,
            },
        }
    }

    pub fn hit_test(
        &self,
        state: &PillState,
        x: i32,
        y: i32,
        now: Instant,
    ) -> Option<OverlayEvent> {
        use OverlayEvent::*;
        if x < 0 || y < 0 || x as u32 >= self.bounds.width || y as u32 >= self.bounds.height {
            return None;
        }
        let hit = |r: Option<Rect>| r.is_some_and(|rect| rect.contains(x, y));
        if hit(self.stop) {
            return Some(StopClicked);
        }
        if let PillState::Reviewing(p) = state {
            if hit(self.cancel) || (hit(self.confirm) && p.deadline <= now) {
                return Some(CancelClicked(p.review_id));
            }
            if hit(self.confirm) {
                return Some(ConfirmClicked(p.review_id));
            }
            return None;
        }
        if hit(self.resume) || (self.orb.contains(x, y) && *state == PillState::Paused) {
            return Some(ResumeClicked);
        }
        if *state != PillState::Terminated && (hit(self.editor) || self.orb.contains(x, y)) {
            return Some(BeginEdit);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene() -> Scene {
        Scene {
            revision: 0,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1512,
                height: 982,
            },
            shapes: vec![],
            pill: PillState::Ready,
        }
    }

    #[test]
    fn top_offset_moves_the_pill_below_a_notch() {
        let workspace = Rect {
            x: 0,
            y: 0,
            width: 1512,
            height: 982,
        };
        assert_eq!(PillLayout::new(&scene(), workspace).bounds.y, 18);
        // ~32pt notch at 2x plus a small gap.
        assert_eq!(
            PillLayout::with_top_offset(&scene(), workspace, 72)
                .bounds
                .y,
            72
        );
    }

    #[test]
    fn pill_docks_on_the_host_display_not_the_virtual_desktop() {
        // A 1920x1080 primary beside a taller portrait display: the union
        // is 3000x1920, but the Pill must stay on the primary even with a
        // large offset, never in the dead space below it.
        let host = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let layout = PillLayout::with_top_offset(&scene(), host, 10_000);
        assert_eq!(layout.bounds.y + layout.bounds.height as i32, 1080);
        assert!(layout.bounds.x >= host.x);
        assert!(layout.bounds.x + layout.bounds.width as i32 <= host.x + host.width as i32);
    }

    #[test]
    fn top_offset_is_clamped_inside_the_workspace() {
        let workspace = Rect {
            x: 10,
            y: 20,
            width: 800,
            height: 100,
        };
        let layout = PillLayout::with_top_offset(&scene(), workspace, 10_000);
        assert_eq!(layout.bounds.y + layout.bounds.height as i32, 120);
    }

    #[test]
    fn fractional_edges_and_safe_area_stay_in_backing_pixels() {
        let now = Instant::now();
        for scale in [0.5, 0.75, 1., 1.25, 1.5, 2., 2.5, 3.] {
            for width in [160, 280, 320, 511, 2560] {
                let host = Rect {
                    x: -2800,
                    y: 430,
                    width,
                    height: 1440,
                };
                let options = HudOptions {
                    top_offset: 76 + 18,
                    scale: Some(scale),
                };
                for pill in [
                    PillState::Running,
                    PillState::Editing,
                    PillState::Paused,
                    PillState::Reviewing(ReviewPrompt {
                        review_id: 1,
                        summary: String::new(),
                        deadline: now,
                    }),
                ] {
                    let s = Scene { pill, ..scene() };
                    let l = PillLayout::with_options(&s, host, options);
                    assert_eq!(l.bounds.y, 524);
                    assert!(
                        l.bounds.x >= host.x
                            && l.bounds.x + l.bounds.width as i32 <= host.x + width as i32
                    );
                    let mut edge = 0;
                    for r in [l.editor, l.resume, l.confirm, l.cancel, l.stop]
                        .into_iter()
                        .flatten()
                    {
                        assert!(r.x >= edge && r.width > 0);
                        edge = r.x + r.width as i32;
                        assert!(edge <= l.bounds.width as i32);
                    }
                    let r = l.stop.unwrap();
                    assert_eq!(
                        l.hit_test(&s.pill, edge - 1, r.y, now),
                        Some(OverlayEvent::StopClicked)
                    );
                    assert_eq!(l.hit_test(&s.pill, edge, r.y, now), None);
                }
            }
        }
    }

    #[test]
    fn unit_scale_keeps_original_modes_and_browser_click() {
        for (pill, w, h) in [
            (PillState::Ready, 512, 56),
            (PillState::Editing, 512, 56),
            (PillState::Paused, 672, 56),
            (PillState::Terminated, 148, 56),
            (
                PillState::Reviewing(ReviewPrompt {
                    review_id: 1,
                    summary: String::new(),
                    deadline: Instant::now(),
                }),
                656,
                76,
            ),
        ] {
            let s = Scene { pill, ..scene() };
            let l = PillLayout::new(&s, s.bounds);
            let unit = PillLayout::with_options(
                &s,
                s.bounds,
                HudOptions {
                    scale: Some(1.),
                    ..Default::default()
                },
            );
            assert_eq!((l.bounds.width, l.bounds.height), (w, h));
            assert_eq!(
                (l.bounds, l.stop, l.editor),
                (unit.bounds, unit.stop, unit.editor)
            );
            if w == 512 {
                assert!(l.editor.unwrap().contains(240, 28));
            }
        }
    }

    #[test]
    fn narrow_review_uses_seconds_and_badge_moves_above_bottom_dock() {
        let now = Instant::now();
        let pill = PillState::Reviewing(ReviewPrompt {
            review_id: 1,
            summary: String::new(),
            deadline: now + std::time::Duration::from_millis(4200),
        });
        let host = Rect {
            x: -470,
            y: 200,
            width: 280,
            height: 460,
        };
        let s = Scene { pill, ..scene() };
        let layout = PillLayout::live(
            &s,
            host,
            HudOptions {
                top_offset: u32::MAX,
                scale: Some(1.),
            },
        );
        assert_eq!(layout.bounds.width, 280);
        assert_eq!(s.pill.review_timer(now, true).as_deref(), Some("5s"));
        let b = layout.badge("Ctrl+Alt+Shift+VeryLongShortcut");
        assert!(b.x >= host.x && b.x + b.width as i32 <= host.x + host.width as i32);
        assert!(b.y >= host.y && b.y + (b.height as i32) < layout.bounds.y);
    }

    #[test]
    fn high_scale_badge_shrinks_gap_instead_of_overlapping_pill_when_space_remains_below() {
        let host = Rect {
            x: 0,
            y: 0,
            width: 840,
            height: 480,
        };
        let s = Scene {
            pill: PillState::Running,
            bounds: host,
            ..scene()
        };
        let layout = PillLayout::live(
            &s,
            host,
            HudOptions {
                top_offset: 0,
                scale: Some(3.),
            },
        );
        let b = layout.badge("Ctrl+A");
        assert!(b.x >= host.x && b.x + b.width as i32 <= host.x + host.width as i32);
        assert!(b.y >= layout.bounds.y + layout.bounds.height as i32);
        assert!(b.y + b.height as i32 <= host.y + host.height as i32);
    }
}
