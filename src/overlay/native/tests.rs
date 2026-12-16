use super::*;
use crate::overlay::layout::appkit_geometry;
use crate::ui_copy::*;
use futures::{FutureExt, StreamExt};

const SCREEN: Rect = Rect {
    x: -320,
    y: 0,
    width: 320,
    height: 480,
};

fn scene(pill: PillState) -> Scene {
    Scene {
        revision: 1,
        bounds: SCREEN,
        shapes: Vec::new(),
        pill,
    }
}

#[derive(Default)]
struct TestSurfaces {
    excluded: bool,
    visible: bool,
    editing: bool,
    lost_target: bool,
    fail_hide: bool,
    hide_leaves_hidden: bool,
    fail_show: bool,
    fail_show_commits: bool,
    unavailable: bool,
    full_redraw: bool,
    inputs: Vec<UiInput>,
    canvas_updates: usize,
    dock: Option<Rect>,
    pill_top_inset: u32,
    canvas: Option<Pixmap>,
    pill_bounds: Option<Rect>,
}

impl Surfaces for TestSurfaces {
    fn capture_excluded(&self) -> ResultOf<bool> {
        Ok(self.excluded)
    }
    fn workspace(&self) -> ResultOf<Rect> {
        Ok(SCREEN)
    }
    fn pill_dock(&self) -> ResultOf<Rect> {
        Ok(self.dock.unwrap_or(SCREEN))
    }
    fn pill_top_inset(&self) -> ResultOf<u32> {
        Ok(self.pill_top_inset)
    }
    fn ready(&self) -> bool {
        !self.unavailable
    }
    fn take_full_redraw(&mut self) -> bool {
        std::mem::take(&mut self.full_redraw)
    }
    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        _: Rect,
        b: Rect,
        _: u64,
    ) -> ResultOf<()> {
        assert_eq!((pill.width(), pill.height()), (b.width, b.height));
        self.pill_bounds = Some(b);
        if let Some(canvas) = canvas {
            self.canvas_updates += 1;
            self.canvas = Some(canvas.clone());
        }
        Ok(())
    }
    fn set_visible(&mut self, visible: bool) -> ResultOf<()> {
        if visible && self.fail_show {
            if self.fail_show_commits {
                self.visible = true;
                self.editing = false;
            }
            return Err(OverlayError::Backend("show failed".into()));
        }
        if !visible && self.fail_hide {
            if self.hide_leaves_hidden {
                self.visible = false;
                self.editing = false;
            }
            return Err(OverlayError::Backend("hide failed".into()));
        }
        self.visible = visible;
        Ok(())
    }
    fn is_visible(&self) -> bool {
        self.visible
    }
    fn set_editing(&mut self, editing: bool) -> ResultOf<()> {
        assert!(!editing || self.visible);
        if !editing && self.lost_target {
            return Err(OverlayError::Backend("BadWindow".into()));
        }
        self.editing = editing;
        Ok(())
    }
    fn poll(&mut self) -> ResultOf<Vec<UiInput>> {
        Ok(std::mem::take(&mut self.inputs))
    }
}

fn click(region: Option<Rect>) -> UiInput {
    let b = region.unwrap();
    UiInput::Click {
        x: b.x + b.width as i32 / 2,
        y: b.y + b.height as i32 / 2,
        revision: None,
    }
}

#[test]
fn narrow_pill_preserves_status_and_review_controls() {
    for (state, status) in [
        (PillState::Ready, STATUS_READY),
        (PillState::Listening, STATUS_LISTENING),
        (PillState::Running, STATUS_RUNNING),
        (PillState::Editing, STATUS_EDITING),
        (PillState::Paused, STATUS_PAUSED),
        (
            PillState::Reviewing(ReviewPrompt {
                review_id: 1,
                summary: String::new(),
                deadline: Instant::now(),
            }),
            STATUS_REVIEWING,
        ),
        (PillState::Terminated, STATUS_TERMINATED),
    ] {
        assert_eq!(state.status(), status);
        let s = scene(state);
        let layout = PillLayout::new(&s, SCREEN);
        assert!(layout.bounds.x >= SCREEN.x && layout.bounds.x + layout.bounds.width as i32 <= 0);
        for item in [
            layout.stop,
            layout.confirm,
            layout.cancel,
            layout.resume,
            layout.editor,
        ]
        .into_iter()
        .flatten()
        {
            assert!(item.x >= 0 && item.x + item.width as i32 <= layout.bounds.width as i32);
            assert!(item.y >= layout.status.height as i32);
        }
    }
}

#[test]
fn focus_requires_ack_and_unfocused_keystrokes_are_ignored() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Running)).unwrap();
    let edit = click(hud.layout.as_ref().unwrap().editor);
    hud.windows.inputs = vec![edit, UiInput::Text("x".into())];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::BeginEdit
    );
    assert!(!hud.windows.editing && hud.command.is_empty());
    hud.present(scene(PillState::Editing)).unwrap();
    assert!(hud.windows.editing);
    hud.windows.inputs = vec![
        UiInput::Text("界a".into()),
        UiInput::Backspace,
        UiInput::Enter,
    ];
    hud.poll().unwrap();
    assert!(!hud.windows.editing);
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::SubmitCommand("界".into())
    );
    assert_eq!(hud.windows.canvas_updates, 1);
}

#[test]
fn leaving_the_editor_notifies_control_without_submitting_a_draft() {
    for exit in [UiInput::FocusLost, UiInput::Escape] {
        let mut hud = Hud::new(TestSurfaces::default(), Events::default());
        let mut events = hud.events.stream();
        hud.present(scene(PillState::Editing)).unwrap();
        hud.windows.inputs = vec![UiInput::Text("draft".into()), exit, UiInput::Enter];
        hud.poll().unwrap();
        assert!(!hud.windows.editing);
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::CancelEdit
        );
        assert!(events.next().now_or_never().is_none());
    }
}

#[test]
fn capture_barrier_defers_mapping_until_the_outermost_restore() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    hud.request(Command::Hide).unwrap();
    hud.request(Command::Hide).unwrap();
    hud.present(scene(PillState::Editing)).unwrap();
    hud.request(Command::Restore).unwrap();
    assert!(!hud.windows.visible && !hud.windows.editing);
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible && hud.windows.editing);
    hud.request(Command::Hide).unwrap();
    assert!(!hud.windows.visible && !hud.windows.editing);
    hud.present(scene(PillState::Running)).unwrap();
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible && !hud.windows.editing);
}

#[test]
fn native_capture_exclusion_keeps_stop_live() {
    let mut hud = Hud::new(
        TestSurfaces {
            excluded: true,
            ..Default::default()
        },
        Events::default(),
    );
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Running)).unwrap();
    hud.request(Command::Hide).unwrap();
    assert!(hud.windows.visible);
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().stop));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible);
}

#[test]
fn stop_survives_a_capture_race_or_a_destroyed_focus_target() {
    for lost_target in [true, false] {
        let mut hud = Hud::new(
            TestSurfaces {
                lost_target,
                ..Default::default()
            },
            Events::default(),
        );
        let mut events = hud.events.stream();
        hud.present(scene(PillState::Editing)).unwrap();
        hud.windows
            .inputs
            .push(click(hud.layout.as_ref().unwrap().stop));
        if !lost_target {
            hud.request(Command::Hide).unwrap();
        }
        assert_eq!(hud.poll().is_err(), lost_target);
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::StopClicked
        );
    }
}

#[test]
fn scene_origin_is_independent_of_workspace_origin() {
    let mut s = scene(PillState::Ready);
    s.bounds = Rect {
        x: -200,
        y: 100,
        width: 100,
        height: 50,
    };
    s.shapes = vec![OverlayShape::Circle {
        center: NormPoint { x: 0.0, y: 0.0 },
        radius_px: 15.0,
    }];
    let mut renderer = Renderer::new();
    let image = renderer
        .render(&s, SCREEN, SCREEN, "", DEFAULT_TOP_OFFSET)
        .unwrap();
    assert!(image.canvas.pixel(135, 100).unwrap().alpha() > 0);
    assert_eq!(image.canvas.pixel(15, 0).unwrap().alpha(), 0);
    s.shapes.push(OverlayShape::Arrow {
        from: NormPoint { x: -1.0, y: 0.0 },
        to: NormPoint { x: 0.0, y: 0.0 },
    });
    assert!(
        renderer
            .render(&s, SCREEN, SCREEN, "", DEFAULT_TOP_OFFSET)
            .is_err()
    );
}

#[test]
fn safe_area_inset_shifts_only_the_pill_while_preserving_top_offset_and_canvas() {
    let mut s = scene(PillState::Running);
    let start = NormPoint { x: 0., y: 0. };
    let end = NormPoint { x: 1., y: 1. };
    s.shapes = vec![
        OverlayShape::Circle {
            center: start,
            radius_px: 15.,
        },
        OverlayShape::Box {
            bounds: Rect {
                x: -260,
                y: 22,
                width: 80,
                height: 30,
            },
        },
        OverlayShape::Arrow {
            from: start,
            to: end,
        },
        OverlayShape::Label {
            at: end,
            text: "Corner".into(),
        },
    ];
    let dock = Rect {
        x: -280,
        width: 280,
        height: 360,
        ..SCREEN
    };
    let reference = Renderer::new()
        .render(&s, SCREEN, dock, "", DEFAULT_TOP_OFFSET)
        .unwrap();

    let mut default_hud = Hud::new(
        TestSurfaces {
            dock: Some(dock),
            pill_top_inset: 76,
            ..Default::default()
        },
        Events::default(),
    );
    default_hud.present(s.clone()).unwrap();
    let shifted = default_hud.windows.pill_bounds.unwrap();
    assert_eq!((shifted.x, shifted.width), (dock.x, dock.width));
    assert_eq!(shifted.y, dock.y + DEFAULT_TOP_OFFSET as i32 + 76);

    let mut zero_gap_hud = Hud::with_top_offset(
        TestSurfaces {
            dock: Some(dock),
            pill_top_inset: 76,
            ..Default::default()
        },
        Events::default(),
        0,
    );
    zero_gap_hud.present(s.clone()).unwrap();
    let pill = zero_gap_hud.windows.pill_bounds.unwrap();
    assert_eq!((pill.x, pill.width), (dock.x, dock.width));
    assert_eq!(pill.y, dock.y + 76);
    assert!(pill.y + pill.height as i32 <= dock.y + dock.height as i32);
    assert_eq!(zero_gap_hud.workspace, SCREEN);
    let canvas = zero_gap_hud.windows.canvas.as_ref().unwrap();
    assert_eq!(
        (canvas.width(), canvas.height()),
        (SCREEN.width, SCREEN.height)
    );
    assert!(canvas.pixel(15, 0).unwrap().alpha() > 0);
    assert!(canvas.data() == reference.canvas.data());

    s.pill = PillState::Editing;
    zero_gap_hud.present(s).unwrap();
    assert_eq!(zero_gap_hud.windows.pill_bounds, Some(pill));
    zero_gap_hud.windows.pill_top_inset = u32::MAX;
    zero_gap_hud.windows.inputs.push(UiInput::Redraw);
    zero_gap_hud.poll().unwrap();
    let clamped = zero_gap_hud.windows.pill_bounds.unwrap();
    assert_eq!(
        clamped.y + clamped.height as i32,
        dock.y + dock.height as i32
    );
    assert_eq!(zero_gap_hud.windows.canvas_updates, 1);
}

#[test]
fn appkit_top_inset_handles_retina_notch_and_non_notched_displays() {
    use appkit_geometry::top_inset;
    // AppKit measures upward. A Dock at the bottom must not count toward the top.
    assert_eq!(top_inset((480., 400.), (530., 312.), 32., 2.), 76);
    assert_eq!(top_inset((-400., 400.), (-400., 400.), 38., 2.), 76);
    assert_eq!(top_inset((0., 900.), (40., 836.), 0., 1.), 24);
    assert_eq!(top_inset((0., 900.), (0., 910.), -4., 2.), 0);
}

#[test]
fn appkit_clicks_stay_local_to_the_shifted_pill() {
    use appkit_geometry::{flip_y, local_pixel};
    let now = Instant::now();
    let review = PillState::Reviewing(ReviewPrompt {
        review_id: 7,
        summary: String::new(),
        deadline: now + Duration::from_secs(5),
    });
    for state in [PillState::Running, review] {
        let s = scene(state);
        let layout = PillLayout::with_top_offset(&s, SCREEN, 94);
        for scale in [1., 2.] {
            let height = f64::from(layout.bounds.height) / scale;
            let top = f64::from(layout.bounds.y) / scale - 400.;
            let bottom = flip_y(900., top, height);
            assert_eq!(bottom + height, 900. - top);
            for (region, expected) in [
                (layout.stop, OverlayEvent::StopClicked),
                (layout.editor, OverlayEvent::BeginEdit),
                (layout.confirm, OverlayEvent::ConfirmClicked(7)),
                (layout.cancel, OverlayEvent::CancelClicked(7)),
            ] {
                let Some(r) = region else { continue };
                let x = (f64::from(r.x) + 0.5) / scale;
                let y = (f64::from(r.y) + 0.5) / scale;
                let (px, py) = local_pixel(x, 900. - top - y - bottom, height, scale);
                assert_eq!((px, py), (r.x, r.y));
                assert_eq!(layout.hit_test(&s.pill, px, py, now), Some(expected));
            }
        }
    }
}

#[test]
fn transition_clicks_use_the_previous_layout_and_only_preserve_stop() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Running)).unwrap();
    let running = hud.layout.clone().unwrap();
    let stop = running.stop.unwrap();
    hud.present(scene(PillState::Paused)).unwrap();
    hud.windows.inputs.push(UiInput::Click {
        x: stop.x + stop.width as i32 / 2,
        y: stop.y + stop.height as i32 / 2,
        revision: Some(1),
    });
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );

    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Running)).unwrap();
    let editor = hud.layout.clone().unwrap().editor.unwrap();
    hud.present(scene(PillState::Reviewing(ReviewPrompt {
        review_id: 7,
        summary: "confirm".into(),
        deadline: Instant::now() + Duration::from_secs(10),
    })))
    .unwrap();
    // This point was in the Running editor; in the new Reviewing layout it can
    // land on Confirm. It must not confirm.
    hud.windows.inputs.push(UiInput::Click {
        x: editor.x + editor.width as i32 / 2,
        y: editor.y + editor.height as i32 / 2,
        revision: Some(1),
    });
    hud.poll().unwrap();
    assert!(
        events.next().now_or_never().is_none(),
        "ambiguous transition click must not fire Confirm"
    );
}

#[test]
fn failed_capture_hide_restores_editing_focus_and_hidden_count() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    hud.present(scene(PillState::Editing)).unwrap();
    assert!(hud.windows.visible && hud.windows.editing);
    hud.windows.fail_hide = true;
    assert!(hud.request(Command::Hide).is_err());
    assert!(hud.windows.visible);
    assert!(
        hud.windows.editing,
        "editing focus must be restored after hide failure"
    );
    assert_eq!(hud.hidden, 0);
}

#[test]
fn redraw_and_click_in_the_same_poll_batch_preserve_transition_stop() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Running)).unwrap();
    let stop = hud.layout.as_ref().unwrap().stop.unwrap();
    hud.present(scene(PillState::Paused)).unwrap();
    let click = |revision: u64| UiInput::Click {
        x: stop.x + stop.width as i32 / 2,
        y: stop.y + stop.height as i32 / 2,
        revision: Some(revision),
    };
    hud.windows.inputs = vec![UiInput::Redraw, click(1)];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
}

#[test]
fn redraw_and_click_in_the_same_poll_batch_preserve_review_confirm() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Reviewing(ReviewPrompt {
        review_id: 9,
        summary: "confirm".into(),
        deadline: Instant::now() + Duration::from_secs(10),
    })))
    .unwrap();
    let confirm = hud.layout.as_ref().unwrap().confirm.unwrap();
    let revision = hud.layout_revision;
    hud.windows.inputs = vec![
        UiInput::Redraw,
        UiInput::Click {
            x: confirm.x + confirm.width as i32 / 2,
            y: confirm.y + confirm.height as i32 / 2,
            revision: Some(revision),
        },
    ];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::ConfirmClicked(9)
    );
}

#[test]
fn full_redraw_forces_canvas_rebuild_even_when_scene_is_unchanged() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    hud.present(scene(PillState::Running)).unwrap();
    assert_eq!(hud.windows.canvas_updates, 1);
    hud.present(scene(PillState::Running)).unwrap();
    assert_eq!(hud.windows.canvas_updates, 1);
    hud.windows.full_redraw = true;
    hud.present(scene(PillState::Running)).unwrap();
    assert_eq!(hud.windows.canvas_updates, 2);
}

#[test]
fn stop_click_history_survives_two_scene_transitions() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Running)).unwrap();
    let stop = hud.layout.as_ref().unwrap().stop.unwrap();
    hud.present(scene(PillState::Paused)).unwrap();
    hud.present(scene(PillState::Terminated)).unwrap();
    hud.windows.inputs.push(UiInput::Click {
        x: stop.x + stop.width as i32 / 2,
        y: stop.y + stop.height as i32 / 2,
        revision: Some(1),
    });
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
}

#[test]
fn failed_hide_rollback_does_not_restore_focus_until_restore_shows_the_hud() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    hud.present(scene(PillState::Editing)).unwrap();
    assert!(hud.windows.visible && hud.windows.editing);
    hud.windows.fail_hide = true;
    hud.windows.hide_leaves_hidden = true;
    assert!(hud.request(Command::Hide).is_err());
    assert!(!hud.windows.visible);
    assert!(!hud.windows.editing, "must not focus an invisible HUD");
    assert_eq!(hud.hidden, 0);
    assert!(hud.needs_show);
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible);
    assert!(hud.windows.editing);
    assert!(!hud.needs_show);
}

#[test]
fn failed_restore_keeps_nesting_and_visibility_recovery_separate() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    hud.present(scene(PillState::Editing)).unwrap();
    hud.request(Command::Hide).unwrap();
    assert_eq!(hud.hidden, 1);
    assert!(!hud.windows.visible && !hud.windows.editing);
    hud.windows.fail_show = true;
    hud.windows.fail_show_commits = true;
    assert!(hud.request(Command::Restore).is_err());
    assert_eq!(
        hud.hidden, 0,
        "the hide barrier ended even though show failed"
    );
    assert!(hud.needs_show);
    // A later hide must not assume the HUD is already hidden just because the
    // previous restore failed after committing visible buffers.
    hud.request(Command::Hide).unwrap();
    assert!(!hud.windows.visible);
    hud.windows.fail_show = false;
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible);
    assert!(hud.windows.editing);
}

#[test]
fn deferred_redraw_after_focus_loss_does_not_reacquire_editing() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Editing)).unwrap();
    assert!(hud.windows.editing);
    hud.windows.inputs = vec![UiInput::FocusLost, UiInput::Redraw];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::CancelEdit
    );
    assert!(!hud.editing);
    assert!(
        !hud.windows.editing,
        "deferred redraw must not re-enable exclusive editing"
    );
}

#[test]
fn present_defers_while_no_surface_is_ready() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    hud.windows.unavailable = true;
    hud.present(scene(PillState::Running)).unwrap();
    assert_eq!(hud.windows.canvas_updates, 0);
    assert!(!hud.windows.visible);
    hud.windows.unavailable = false;
    hud.windows.inputs.push(UiInput::Redraw);
    hud.poll().unwrap();
    assert_eq!(hud.windows.canvas_updates, 1);
    assert!(hud.windows.visible);
}
