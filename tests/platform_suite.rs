use std::time::Duration;

use deskdive::{
    audio::{AudioBackend, MockAudio},
    desktop::*,
    overlay::*,
    ui_copy::*,
};
use futures::{StreamExt, poll};
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

const LEFT: Rect = Rect {
    x: -150,
    y: -25,
    width: 150,
    height: 100,
};
const RIGHT: Rect = Rect {
    x: 0,
    y: 0,
    width: 200,
    height: 150,
};
const START: NormPoint = NormPoint { x: 0.0, y: 0.0 };
const END: NormPoint = NormPoint { x: 1.0, y: 1.0 };

fn displays() -> Vec<MonitorInfo> {
    vec![
        MonitorInfo {
            id: "left".into(),
            bounds: LEFT,
            scale_factor: 1.25,
            primary: false,
            work_area: None,
        },
        MonitorInfo {
            id: "right".into(),
            bounds: RIGHT,
            scale_factor: 2.0,
            primary: true,
            work_area: None,
        },
    ]
}

#[test]
fn mixed_dpi_offsets_round_trip_every_pixel() {
    let map = CoordinateMapper::new(displays()).unwrap();
    assert_eq!(
        map.bounds(None).unwrap(),
        Rect {
            x: -150,
            y: -25,
            width: 350,
            height: 175
        }
    );
    assert_eq!(map.to_physical(Some("left"), END).unwrap(), (-1, 74));
    assert_eq!(map.to_physical(Some("right"), END).unwrap(), (199, 149));
    assert_eq!(map.to_physical(None, START).unwrap(), (-150, -25));
    for monitor in displays() {
        let b = monitor.bounds;
        for y in b.y..b.y + b.height as i32 {
            for x in b.x..b.x + b.width as i32 {
                let point = map.to_normalized(None, x, y).unwrap();
                let logical = map.to_logical(None, point).unwrap();
                assert_eq!(logical.monitor_id, monitor.id);
                assert_eq!(logical.x, f64::from(x - b.x) / monitor.scale_factor);
                assert_eq!(logical.y, f64::from(y - b.y) / monitor.scale_factor);
                let normalized = map.from_logical(None, &logical).unwrap();
                assert_eq!(map.to_physical(None, normalized).unwrap(), (x, y));
            }
        }
    }
    assert!(map.to_logical(None, NormPoint { x: 0.1, y: 1.0 }).is_err());
    assert!(map.to_physical(Some("missing"), END).is_err());
    assert!(
        map.to_physical(
            None,
            NormPoint {
                x: f64::NAN,
                y: 0.2
            }
        )
        .is_err()
    );
    assert!(map.to_normalized(Some("left"), 0, 1).is_err());
}

async fn apply(
    d: &dyn DesktopBackend,
    id: u64,
    primitive: Primitive,
) -> Result<Receipt, DesktopError> {
    d.apply(id, primitive, CancellationToken::new()).await
}

#[tokio::test]
async fn region_observation_crops_native_pixels_and_resolves_crop_relative_points() {
    let d = FakeDesktop::with_monitors(displays()).unwrap();
    let mut frame = image::RgbaImage::new(350, 175);
    frame.put_pixel(200, 62, image::Rgba([10, 20, 30, 255]));
    d.set_frame(frame).unwrap();
    let region = NormRect {
        x: 0.25,
        y: 0.25,
        width: 0.5,
        height: 0.5,
    };
    let obs = d
        .observe(CaptureRequest {
            monitor_id: Some("right".into()),
            max_size: None,
            region: Some(region),
        })
        .await
        .unwrap();
    let expected = Rect {
        x: 50,
        y: 37,
        width: 100,
        height: 76,
    };
    assert_eq!(obs.bounds, expected);
    assert_eq!(obs.frame.dimensions(), (100, 76));
    assert_eq!(obs.frame.get_pixel(0, 0).0, [10, 20, 30, 255]);
    assert!(obs.pointer.is_none());
    apply(&d, obs.observation_id, Primitive::Move { point: START })
        .await
        .unwrap();
    let full = d.observe(Default::default()).await.unwrap();
    assert_eq!(
        full.bounds,
        Rect {
            x: -150,
            y: -25,
            width: 350,
            height: 175
        }
    );
    assert_eq!(
        full.pointer.unwrap().point.to_pixel(full.bounds).unwrap(),
        (50, 37)
    );
    let scaled = d
        .observe(CaptureRequest {
            monitor_id: Some("right".into()),
            max_size: Some((50, 50)),
            region: Some(region),
        })
        .await
        .unwrap();
    assert_eq!(scaled.bounds, expected);
    assert_eq!(scaled.frame.dimensions(), (50, 38));
    assert!(matches!(
        d.observe(CaptureRequest {
            monitor_id: Some("right".into()),
            max_size: None,
            region: Some(NormRect {
                x: 0.8,
                y: 0.0,
                width: 0.5,
                height: 0.5,
            }),
        })
        .await,
        Err(DesktopError::InvalidInput(_))
    ));
}

#[tokio::test]
async fn cropped_observation_keeps_original_bounds_and_expires_on_dpi_change() {
    let d = FakeDesktop::with_monitors(displays()).unwrap();
    let mut frame = image::RgbaImage::new(350, 175);
    frame.put_pixel(150, 25, image::Rgba([40, 80, 120, 255]));
    d.set_frame(frame).unwrap();
    let mut req = CaptureRequest {
        monitor_id: Some("right".into()),
        max_size: None,
        region: None,
    };
    let full = d.observe(req.clone()).await.unwrap();
    assert_eq!(full.frame.get_pixel(0, 0).0, [40, 80, 120, 255]);
    assert!(full.pointer.is_none());
    req.max_size = Some((40, 40));
    let scaled = d.observe(req.clone()).await.unwrap();
    assert_eq!(scaled.frame.dimensions(), (40, 30));
    assert_eq!(scaled.bounds, RIGHT);
    let id = scaled.observation_id;
    apply(&d, id, Primitive::Move { point: END }).await.unwrap();
    let obs = d.observe(Default::default()).await.unwrap();
    assert_eq!(
        obs.pointer.unwrap().point.to_pixel(obs.bounds).unwrap(),
        (199, 149)
    );
    let mut changed = displays();
    changed[0].scale_factor = 1.5;
    d.set_monitors(changed).unwrap();
    assert!(
        matches!(apply(&d,id,Primitive::Move {point:START}).await,Err(DesktopError::StaleObservation(n)) if n == id)
    );
    req.max_size = Some((0, 32));
    assert!(matches!(
        d.observe(req).await,
        Err(DesktopError::InvalidInput(_))
    ));
}

#[tokio::test]
async fn observation_ring_is_bounded_and_rejects_evicted_actions() {
    let d = FakeDesktop::with_monitors(displays()).unwrap();
    let first = d.observe(Default::default()).await.unwrap();
    for _ in 0..32 {
        d.observe(Default::default()).await.unwrap();
    }
    let ring = d.observations();
    assert_eq!(ring.len(), 16);
    assert!(
        ring.windows(2)
            .all(|pair| pair[0].observation_id + 1 == pair[1].observation_id
                && pair[0].captured_at <= pair[1].captured_at)
    );
    assert!(matches!(
        apply(
            &d,
            first.observation_id,
            Primitive::Press {
                button: MouseButton::Left
            }
        )
        .await,
        Err(DesktopError::StaleObservation(_))
    ));
    assert!(d.recorded().is_empty());
}

fn drag() -> Primitive {
    Primitive::Drag {
        from: START,
        to: END,
        button: MouseButton::Left,
    }
}

#[tokio::test]
async fn click_and_scroll_in_a_virtual_desktop_gap_do_not_move_or_press() {
    let desktop = FakeDesktop::with_monitors(displays()).unwrap();
    let obs = desktop.observe(Default::default()).await.unwrap();
    let point = NormPoint::from_pixel(obs.bounds, -50, 120).unwrap();
    let mut events = desktop.events();
    for action in [
        Primitive::Click {
            point,
            button: MouseButton::Left,
            count: 1,
        },
        Primitive::Scroll {
            target: point,
            delta: 1,
        },
    ] {
        assert!(matches!(
            apply(&desktop, obs.observation_id, action).await,
            Err(DesktopError::InvalidInput(_))
        ));
    }
    assert!(futures::poll!(events.next()).is_pending());
    assert!(desktop.recorded().is_empty());
}

#[tokio::test(start_paused = true)]
async fn drag_has_ordered_intermediate_motion_and_a_receipt() {
    let d = FakeDesktop::with_monitors(displays()).unwrap();
    let obs = d.observe(Default::default()).await.unwrap();
    let mut events = d.events();
    let receipt = apply(&d, obs.observation_id, drag()).await.unwrap();
    assert!(receipt.started_at < receipt.completed_at);
    assert_eq!(receipt.observation_id, obs.observation_id);
    assert_eq!(d.recorded(), [drag()]);
    assert!(d.held_buttons().is_empty());
    let mut down = false;
    let mut path = vec![];
    loop {
        let event = events.next().await.unwrap().unwrap();
        assert_eq!(event.source, InputSource::Synthetic);
        match event.kind {
            InputKind::Button { pressed: true, .. } => down = true,
            InputKind::Motion { dx, dy } if down => path.push((dx, dy)),
            InputKind::Button { pressed: false, .. } => break,
            _ => {}
        }
    }
    assert!(path.len() > 1 && path.iter().all(|&(dx, dy)| dx > 0.0 && dy > 0.0));
    assert_eq!(path.iter().map(|p| p.0).sum::<f64>(), 349.0);
    assert_eq!(path.iter().map(|p| p.1).sum::<f64>(), 174.0);
}

#[tokio::test]
async fn cancellation_drop_and_failure_release_all_inputs() {
    let d = FakeDesktop::with_monitors(displays()).unwrap();
    let id = d.observe(Default::default()).await.unwrap().observation_id;
    let token = CancellationToken::new();
    let mut pending = d.apply(id, drag(), token.clone());
    assert!(poll!(&mut pending).is_pending());
    assert_eq!(d.held_buttons(), [MouseButton::Left]);
    token.cancel();
    assert!(matches!(pending.await, Err(DesktopError::Cancelled)));
    assert!(d.held_buttons().is_empty());
    let mut chord = d.apply(
        id,
        Primitive::Key {
            chord: vec!["Ctrl".into(), "a".into()],
        },
        CancellationToken::new(),
    );
    assert!(poll!(&mut chord).is_pending());
    assert_eq!(d.held_keys(), ["Ctrl"]);
    drop(chord);
    assert!(d.held_keys().is_empty());
    assert!(d.recorded().is_empty());
    apply(
        &d,
        id,
        Primitive::Press {
            button: MouseButton::Right,
        },
    )
    .await
    .unwrap();
    assert!(
        apply(
            &d,
            id,
            Primitive::Drag {
                from: START,
                to: NormPoint { x: 1.2, y: 0.5 },
                button: MouseButton::Left
            }
        )
        .await
        .is_err()
    );
    assert!(d.held_buttons().is_empty());
    let mut drag = d.apply(id, drag(), CancellationToken::new());
    assert!(poll!(&mut drag).is_pending());
    d.release_all_inputs().await.unwrap();
    assert!(d.held_buttons().is_empty());
    assert!(matches!(drag.await, Err(DesktopError::Cancelled)));
}

#[tokio::test]
async fn physical_and_synthetic_injection_do_not_share_held_state() {
    let d = FakeDesktop::new();
    let mut stream = d.events();
    let kind = InputKind::Button {
        button: MouseButton::Right,
        pressed: true,
        on_overlay: false,
    };
    d.inject_physical(kind.clone());
    d.inject_synthetic(kind.clone());
    for expected in [InputSource::Physical, InputSource::Synthetic] {
        let event = stream.next().await.unwrap().unwrap();
        assert_eq!(event.source, expected);
        assert_eq!(event.kind, kind);
    }
    assert!(d.held_buttons().is_empty());
}

#[tokio::test]
async fn pointer_reports_scroll_once_per_sample() {
    let d = FakeDesktop::with_monitors(displays()).unwrap();
    let id = d.observe(Default::default()).await.unwrap().observation_id;
    apply(
        &d,
        id,
        Primitive::Scroll {
            target: END,
            delta: -3,
        },
    )
    .await
    .unwrap();
    d.inject_physical(InputKind::Scroll { delta: 1 });
    let sample = d
        .observe(Default::default())
        .await
        .unwrap()
        .pointer
        .unwrap();
    assert_eq!(sample.point, END);
    assert_eq!(sample.scroll, -2);
    assert_eq!(
        d.observe(Default::default())
            .await
            .unwrap()
            .pointer
            .unwrap()
            .scroll,
        0
    );
}

#[tokio::test]
async fn mock_audio_flush_preserves_microphone_frames() {
    let audio = MockAudio::new();
    let mut input = audio.capture_16k();
    audio.push_capture(vec![i16::MIN, 7, i16::MAX]).unwrap();
    audio.play_24k(vec![11; 480]).await.unwrap();
    assert!(audio.is_playing());
    audio.flush_playback().await.unwrap();
    assert!(!audio.is_playing());
    assert!(audio.playback().is_empty());
    assert_eq!(
        input.next().await.unwrap().unwrap(),
        [i16::MIN, 7, i16::MAX]
    );
}

const WORKSPACE: Rect = Rect {
    x: 0,
    y: 0,
    width: 960,
    height: 540,
};

fn scene(pill: PillState) -> Scene {
    let at = |x, y| NormPoint::from_pixel(WORKSPACE, x, y).unwrap();
    Scene {
        revision: 9,
        bounds: WORKSPACE,
        pill,
        shapes: vec![
            OverlayShape::Circle {
                center: at(160, 210),
                radius_px: 42.0,
            },
            OverlayShape::Box {
                bounds: Rect {
                    x: 320,
                    y: 140,
                    width: 180,
                    height: 96,
                },
            },
            OverlayShape::Arrow {
                from: at(200, 350),
                to: at(430, 350),
            },
            OverlayShape::Label {
                at: at(550, 170),
                text: STATUS_LISTENING.into(),
            },
        ],
    }
}

fn center(r: Rect) -> (i32, i32) {
    (r.x + (r.width / 2) as i32, r.y + (r.height / 2) as i32)
}

fn review(id: u64, deadline: Instant) -> PillState {
    PillState::Reviewing(ReviewPrompt {
        review_id: id,
        presentation_id: id + 100,
        details: ReviewDetails::from_summary(STATUS_REVIEWING),
        deadline,
    })
}

#[tokio::test]
async fn overlay_rasterizes_four_shapes_and_hides_nested_captures() {
    let overlay = FakeOverlay::new();
    let mut events = overlay.events();
    let mut s = scene(PillState::Running);
    overlay.present(s.clone()).await.unwrap();
    let frame = overlay.render().unwrap().unwrap();
    for (x, y) in [(202, 210), (400, 140), (300, 350), (555, 182)] {
        assert!(
            frame.canvas.pixel(x, y).unwrap().alpha() > 0,
            "missing pixels at ({x},{y})"
        );
    }
    assert_eq!(frame.canvas.pixel(160, 210).unwrap().alpha(), 0);
    assert_eq!(frame.pill.pixel(0, 0).unwrap().alpha(), 0);
    let orb = frame.pill.pixel(21, frame.pill.height() / 2 - 3).unwrap();
    assert_eq!(
        [orb.red(), orb.green(), orb.blue(), orb.alpha()],
        [217, 78, 40, 255]
    );
    let outline = frame.canvas.pixel(300, 350).unwrap();
    assert_eq!(
        [outline.red(), outline.green(), outline.blue()],
        [244, 241, 234]
    );
    assert!(frame.layout.confirm.is_none());
    let (x, y) = center(frame.layout.editor.unwrap());
    overlay.click(x, y);
    assert_eq!(
        events.next().await.unwrap().unwrap(),
        OverlayEvent::BeginEdit
    );
    overlay.hide_for_capture().await.unwrap();
    overlay.hide_for_capture().await.unwrap();
    overlay.click(x, y);
    s.revision += 1;
    s.pill = PillState::Paused;
    overlay.present(s.clone()).await.unwrap();
    overlay.restore_after_capture().await.unwrap();
    assert!(overlay.is_hidden() && overlay.render().unwrap().is_none());
    overlay.restore_after_capture().await.unwrap();
    assert!(!overlay.is_hidden());
    assert_eq!(overlay.scene(), Some(s.clone()));
    let (x, y) = center(PillLayout::new(&s, WORKSPACE).resume.unwrap());
    overlay.click(x, y);
    assert_eq!(
        events.next().await.unwrap().unwrap(),
        OverlayEvent::ResumeClicked
    );
    s.pill = review(23, Instant::now() + Duration::from_secs(5));
    overlay.present(s.clone()).await.unwrap();
    let (x, y) = center(PillLayout::new(&s, WORKSPACE).confirm.unwrap());
    overlay.click(x, y);
    assert_eq!(
        events.next().await.unwrap().unwrap(),
        OverlayEvent::ConfirmClicked(ReviewActivation {
            review_id: 23,
            presentation_id: 123,
            verified_origin: true,
        })
    );
    let noop = NoopOverlay::new();
    assert!(!noop.supports_confirmation());
    noop.present(s).await.unwrap();
    assert!(
        timeout(Duration::from_millis(5), noop.events().next())
            .await
            .is_err()
    );
}

#[test]
fn review_countdown_and_buttons_never_confirm_a_timeout() {
    let now = Instant::now();
    let deadline = now + Duration::from_millis(2001);
    let s = scene(review(23, deadline));
    let layout = PillLayout::new(&s, WORKSPACE);
    assert!(layout.editor.is_none() && layout.resume.is_none());
    assert_eq!(
        s.pill.countdown(now),
        Some(FMT_AUTO_CANCEL.replace("{}", "3"))
    );
    assert_eq!(
        s.pill.countdown(deadline),
        Some(FMT_AUTO_CANCEL.replace("{}", "0"))
    );
    let (x, y) = center(layout.cancel.unwrap());
    assert_eq!(
        layout.hit_test(&s.pill, x, y, now, InputSource::Synthetic),
        None
    );
    let hit = |rect: Rect, when| {
        let (x, y) = center(rect);
        layout.hit_test(&s.pill, x, y, when, InputSource::Physical)
    };
    assert_eq!(
        hit(layout.confirm.unwrap(), now),
        Some(OverlayEvent::ConfirmClicked(ReviewActivation {
            review_id: 23,
            presentation_id: 123,
            verified_origin: true
        }))
    );
    assert_eq!(
        hit(layout.cancel.unwrap(), now),
        Some(OverlayEvent::CancelClicked(23))
    );
    assert_eq!(
        hit(layout.confirm.unwrap(), deadline),
        Some(OverlayEvent::CancelClicked(23))
    );
    assert_eq!(
        hit(layout.stop.unwrap(), deadline),
        Some(OverlayEvent::StopClicked)
    );
    assert_eq!(
        layout.hit_test(&s.pill, -1, 30, now, InputSource::Physical),
        None
    );
}

#[cfg(target_os = "linux")]
fn audio_tool(dir: &tempfile::TempDir, name: &str, script: &str) -> std::path::PathBuf {
    use std::{fs, os::unix::fs::symlink, path::Path};
    let path = dir.path().join(name);
    fs::write(path.with_extension("sh"), script).unwrap();
    symlink(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/audio/test_tool.sh"),
        &path,
    )
    .unwrap();
    path
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn alsa_utils_stream_via_null_devices() {
    use deskdive::audio::LinuxAudio;
    if ["arecord", "aplay"].iter().any(|name| {
        std::process::Command::new(name)
            .arg("--version")
            .output()
            .is_err()
    }) {
        eprintln!("Skipping ALSA null-device smoke because arecord or aplay is missing.");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let recorder = audio_tool(
        &dir,
        "recorder",
        r#"exec arecord -D null --samples=640 "$@""#,
    );
    let player = audio_tool(&dir, "player", r#"exec aplay -D null "$@""#);
    let audio = LinuxAudio::with_programs(recorder, player);
    timeout(Duration::from_secs(3), async {
        let mut capture = audio.capture_16k();
        for _ in 0..2 {
            assert_eq!(capture.next().await.unwrap().unwrap().len(), 320);
        }
        assert!(capture.next().await.is_none());
        audio.play_24k(vec![0; 480]).await.unwrap();
        while audio.is_playing() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        audio.flush_playback().await.unwrap();
    })
    .await
    .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_pcm_frames_and_flush_interrupt_a_live_subprocess() {
    use deskdive::audio::LinuxAudio;
    use std::{fs, path::Path};
    let dir = tempfile::tempdir().unwrap();
    let recorder = audio_tool(
        &dir,
        "record",
        r#"head -c 640 /dev/zero
printf '\001\200\377\177'"#,
    );
    let player = audio_tool(&dir, "play", "echo $$ > child\nexec sleep 10");
    let audio = LinuxAudio::with_programs(recorder, player);
    let mut capture = audio.capture_16k();
    assert_eq!(capture.next().await.unwrap().unwrap(), vec![0; 320]);
    assert_eq!(
        capture.next().await.unwrap().unwrap(),
        [i16::MIN + 1, i16::MAX]
    );
    assert!(capture.next().await.is_none());
    audio.play_24k(vec![1; 240_000]).await.unwrap();
    audio.play_24k(vec![2; 480]).await.unwrap();
    let child = dir.path().join("child");
    let pid = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(id) = fs::read_to_string(&child)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
            {
                break id;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert!(audio.is_playing());
    timeout(Duration::from_secs(1), audio.flush_playback())
        .await
        .unwrap()
        .unwrap();
    assert!(!audio.is_playing());
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
}

/// Runs only inside a live Wayland session that has its capture tool installed.
/// Everywhere else it skips itself, as the X11 smoke test does on Wayland-only
/// machines.
#[cfg(all(target_os = "linux", feature = "wayland"))]
mod wayland_tests {
    use super::*;

    #[tokio::test]
    async fn live_wayland_read_only_smoke() {
        if !deskdive::session::wayland_reachable() {
            eprintln!("Skipping Wayland smoke: no compositor answers on WAYLAND_DISPLAY.");
            return;
        }
        let tool = deskdive::desktop::wayland::CaptureTool::detect();
        let mut commands: Vec<&str> = tool.command().into_iter().collect();
        if tool == deskdive::desktop::wayland::CaptureTool::KWin {
            // The test binary is not named deskdive, so KWin ScreenShot2
            // refuses it and the backend falls back to spectacle.
            commands.push("spectacle");
        }
        for command in commands {
            if std::process::Command::new(command)
                .arg("-h")
                .output()
                .is_err()
            {
                eprintln!("Skipping Wayland smoke: `{command}` is not installed.");
                return;
            }
        }
        let d = desktop_for(deskdive::session::Session::Wayland).unwrap();
        let o = d
            .observe(CaptureRequest {
                monitor_id: None,
                max_size: Some((480, 270)),
                region: None,
            })
            .await
            .unwrap();
        let caps = d.capabilities();
        assert!(caps.capture && !o.monitors.is_empty());
        assert!(o.frame.width() <= 480 && o.frame.height() <= 270);
        // Input is not implemented yet. This pins that honesty: nothing may
        // claim a capability the backend cannot deliver.
        assert!(!caps.input_injection && !caps.physical_input_monitoring);
        eprintln!("Wayland {caps:?}, {} monitor(s)", o.monitors.len());
    }
}

#[cfg(target_os = "linux")]
mod x11_tests {
    use super::*;
    use deskdive::desktop::x11::XInputSources;
    use x11rb::{
        connection::Connection,
        protocol::{
            Event,
            shape::{ConnectionExt as _, SK},
            xinput::{DeviceType, XIDeviceInfo},
            xproto::{
                AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, InputFocus, KeyButMask,
                MapState, PropMode, Window, WindowClass,
            },
        },
        rust_connection::RustConnection,
        wrapper::ConnectionExt as _,
    };

    #[test]
    fn xi2_classification_uses_slave_sourceid_and_refreshes_on_hotplug() {
        let device = |id, type_, name: &str| XIDeviceInfo {
            deviceid: id,
            type_,
            attachment: 2,
            enabled: true,
            name: name.as_bytes().to_vec(),
            classes: vec![],
        };
        let mut devices = vec![
            device(2, DeviceType::MASTER_POINTER, "Virtual core pointer"),
            device(15, DeviceType::SLAVE_POINTER, "Virtual core XTEST pointer"),
            device(
                27,
                DeviceType::SLAVE_KEYBOARD,
                "Virtual core XTEST keyboard",
            ),
            device(21, DeviceType::SLAVE_POINTER, "USB mouse"),
            device(
                32,
                DeviceType::MASTER_KEYBOARD,
                "Virtual core XTEST keyboard",
            ),
        ];
        let ids = XInputSources::from_devices(&devices);
        for source in [2, 4, 5, 21, 32, 255] {
            assert_eq!(ids.classify(source), InputSource::Physical);
        }
        assert!(ids.physical_pointer(21));
        for source in [2, 15, 27, 32, 255] {
            assert!(!ids.physical_pointer(source));
        }
        for source in [15, 27] {
            assert_eq!(ids.classify(source), InputSource::Synthetic);
        }
        devices[1].name = b"USB mouse".to_vec();
        assert_eq!(
            XInputSources::from_devices(&devices).classify(15),
            InputSource::Physical
        );
    }

    #[tokio::test]
    async fn live_display_read_only_smoke() {
        // Reachable, not merely set: XWayland exports DISPLAY, and a stale one
        // outlives its server. Wayland desktops are covered by their own test.
        if !deskdive::session::x11_reachable() {
            eprintln!("Skipping X11 display smoke: no X server answers on DISPLAY.");
            return;
        }
        let d = desktop_for(deskdive::session::Session::X11).unwrap();
        let o = d
            .observe(CaptureRequest {
                monitor_id: None,
                max_size: Some((480, 270)),
                region: None,
            })
            .await
            .unwrap();
        assert!(d.capabilities().capture && !o.monitors.is_empty());
        assert!(o.frame.width() <= 480 && o.frame.height() <= 270);
        assert!(o.frame.pixels().all(|px| px[3] == 255));
        eprintln!(
            "X11 {:?}, {} monitor(s)",
            d.capabilities(),
            o.monitors.len()
        );
    }

    // Never actuate on the user's active display, even when DISPLAY is set.
    #[test]
    fn isolated_xvfb() {
        const CHILD: &str = "DESKDIVE_XVFB_TEST_CHILD";
        if let Ok(mode) = std::env::var(CHILD) {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(isolated_session(mode == "shm"));
            return;
        }
        for (mode, flag) in [("shm", "+extension"), ("fallback", "-extension")] {
            let result = std::process::Command::new("xvfb-run")
                .args(["-a", "-s", &format!("-screen 0 960x540x24 {flag} MIT-SHM")])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "x11_tests::isolated_xvfb", "--nocapture"])
                .env("XDG_SESSION_TYPE", "x11")
                .env(CHILD, mode)
                .env("DESKDIVE_X11_REPEAT_KEY_GAP_MS", "18")
                .output();
            if matches!(&result,Err(e) if e.kind()==std::io::ErrorKind::NotFound) {
                eprintln!("Skipping isolated X11 interaction because xvfb-run is unavailable.");
                return;
            }
            let output = result.unwrap();
            assert!(
                output.status.success(),
                "{mode}\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            eprintln!("Isolated Xvfb {mode} passed");
        }
    }

    async fn isolated_session(shm: bool) {
        use x11rb::protocol::xinput::{ConnectionExt as _, Device};
        let (conn, screen) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen].root;
        conn.xinput_xi_query_version(2, 1).unwrap().reply().unwrap();
        let devices = conn
            .xinput_xi_query_device(Device::ALL)
            .unwrap()
            .reply()
            .unwrap();
        assert!(devices.infos.iter().any(|d| d.name == b"Xvfb mouse"));
        let d = X11Desktop::new().unwrap();
        let mut events = d.events();
        let obs = d.observe(Default::default()).await.unwrap();
        assert_eq!(d.uses_shm(), shm);
        assert_eq!(obs.frame.dimensions(), (960, 540));
        assert!(d.capabilities().physical_input_monitoring && d.capabilities().input_injection);
        let id = obs.observation_id;
        apply(
            &d,
            id,
            Primitive::Click {
                point: END,
                button: MouseButton::Left,
                count: 2,
            },
        )
        .await
        .unwrap();
        let mut clicks = 0;
        while clicks < 2 {
            let event = timeout(Duration::from_secs(2), events.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(event.source, InputSource::Synthetic, "{:?}", event.kind);
            if matches!(event.kind, InputKind::Button { pressed: true, .. }) {
                clicks += 1;
            }
        }
        let p = conn.query_pointer(root).unwrap().reply().unwrap();
        assert_eq!((p.root_x, p.root_y), (959, 539));
        let cancel = CancellationToken::new();
        let mut action = d.apply(id, drag(), cancel.clone());
        tokio::select! {
            result = &mut action => panic!("drag ended before press: {result:?}"),
            result = timeout(Duration::from_secs(2), async {
                while !matches!(events.next().await.unwrap().unwrap().kind, InputKind::Button { pressed: true, .. }) {}
            }) => result.unwrap(),
        }
        assert!(
            conn.query_pointer(root)
                .unwrap()
                .reply()
                .unwrap()
                .mask
                .contains(KeyButMask::BUTTON1)
        );
        cancel.cancel();
        assert!(matches!(action.await, Err(DesktopError::Cancelled)));
        assert!(
            !conn
                .query_pointer(root)
                .unwrap()
                .reply()
                .unwrap()
                .mask
                .contains(KeyButMask::BUTTON1)
        );
        let bad_chord = Primitive::Key {
            chord: vec!["Ctrl".into(), "no-such-keysym".into()],
        };
        assert!(matches!(
            apply(&d, id, bad_chord).await,
            Err(DesktopError::InvalidInput(_))
        ));
        assert!(
            !conn
                .query_pointer(root)
                .unwrap()
                .reply()
                .unwrap()
                .mask
                .contains(KeyButMask::CONTROL)
        );
        let mut raw = d.events();
        apply(
            &d,
            id,
            Primitive::Scroll {
                target: END,
                delta: -2,
            },
        )
        .await
        .unwrap();
        apply(
            &d,
            id,
            Primitive::Key {
                chord: vec!["Escape".into()],
            },
        )
        .await
        .unwrap();
        let mut scroll = 0;
        loop {
            let event = timeout(Duration::from_secs(2), raw.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(event.source, InputSource::Synthetic);
            match event.kind {
                InputKind::Scroll { delta } => scroll += delta,
                InputKind::Key { key, pressed: true } if key == "Escape" => break,
                _ => {}
            }
        }
        assert_eq!(scroll, -2);
        isolated_hud(&conn, root, &d).await;
        split_displays(&conn, root, &d).await;
    }

    async fn split_displays(conn: &RustConnection, root: Window, d: &X11Desktop) {
        use x11rb::protocol::randr::{self, ConnectionExt as _};
        let old = d.observe(Default::default()).await.unwrap();
        let outputs = conn
            .randr_get_screen_resources_current(root)
            .unwrap()
            .reply()
            .unwrap()
            .outputs;
        // Present two actual RandR monitors at approximately 96 and 192 DPI.
        for (name, x, width, mm, outputs) in [
            ("left", 0, 400, 106, vec![]),
            ("right", 400, 560, 74, outputs),
        ] {
            let atom = conn
                .intern_atom(false, name.as_bytes())
                .unwrap()
                .reply()
                .unwrap()
                .atom;
            let info = randr::MonitorInfo {
                name: atom,
                primary: x != 0,
                automatic: false,
                x,
                y: 0,
                width,
                height: 540,
                width_in_millimeters: mm,
                height_in_millimeters: if x == 0 { 143 } else { 71 },
                outputs,
            };
            conn.randr_set_monitor(root, info).unwrap().check().unwrap();
        }
        assert!(matches!(
            apply(d, old.observation_id, Primitive::Move { point: END }).await,
            Err(DesktopError::StaleObservation(_))
        ));
        let right = d
            .observe(CaptureRequest {
                monitor_id: Some("right".into()),
                max_size: Some((280, 300)),
                region: None,
            })
            .await
            .unwrap();
        assert_eq!(right.monitors.len(), 2);
        assert_eq!(right.frame.dimensions(), (280, 270));
        assert_eq!(
            right.bounds,
            Rect {
                x: 400,
                y: 0,
                width: 560,
                height: 540
            }
        );
        let by_id = |id: &str| right.monitors.iter().find(|m| m.id == id).unwrap();
        assert!((by_id("left").scale_factor - 1.0).abs() < 0.01);
        assert!((by_id("right").scale_factor - 2.0).abs() < 0.01);
        apply(d, right.observation_id, Primitive::Move { point: START })
            .await
            .unwrap();
        let p = conn.query_pointer(root).unwrap().reply().unwrap();
        assert_eq!((p.root_x, p.root_y), (400, 0));
        apply(d, right.observation_id, Primitive::Move { point: END })
            .await
            .unwrap();
        let p = conn.query_pointer(root).unwrap().reply().unwrap();
        assert_eq!((p.root_x, p.root_y), (959, 539));
    }

    fn test_window(conn: &RustConnection, root: Window) -> Window {
        let window = conn.generate_id().unwrap();
        let attrs = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(0x204161)
            .event_mask(EventMask::BUTTON_PRESS | EventMask::KEY_PRESS);
        conn.create_window(
            0,
            window,
            root,
            0,
            0,
            960,
            540,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &attrs,
        )
        .unwrap()
        .check()
        .unwrap();
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            STATUS_READY.as_bytes(),
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(window).unwrap().check().unwrap();
        conn.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        window
    }

    fn inspect_surfaces(conn: &RustConnection, root: Window) -> (Window, Window) {
        let atom = |name: &[u8]| conn.intern_atom(true, name).unwrap().reply().unwrap().atom;
        let windows = conn.query_tree(root).unwrap().reply().unwrap().children;
        let property = |id: Window, name: u32| {
            conn.get_property(false, id, name, AtomEnum::ANY, 0, 12)
                .unwrap()
                .reply()
                .unwrap()
        };
        let find = |name: &[u8]| {
            let tag = atom(name);
            *windows
                .iter()
                .find(|&&id| {
                    property(id, tag)
                        .value32()
                        .is_some_and(|mut v| v.next() == Some(1))
                })
                .unwrap()
        };
        let canvas = find(b"_DESKDIVE_CANVAS");
        let pill = find(b"_DESKDIVE_PILL");
        assert_ne!(canvas, pill);
        for w in [canvas, pill] {
            let attrs = conn.get_window_attributes(w).unwrap().reply().unwrap();
            assert!(attrs.override_redirect);
            assert_eq!(attrs.map_state, MapState::VIEWABLE);
            assert_eq!(conn.get_geometry(w).unwrap().reply().unwrap().depth, 32);
            let hints = property(w, AtomEnum::WM_HINTS.into());
            assert_eq!(hints.value32().unwrap().nth(1), Some(0));
            assert!(property(w, atom(b"WM_PROTOCOLS")).value.is_empty());
            let states = property(w, atom(b"_NET_WM_STATE"));
            assert!(
                states
                    .value32()
                    .unwrap()
                    .any(|v| v == atom(b"_NET_WM_STATE_ABOVE"))
            );
        }
        assert!(
            conn.shape_get_rectangles(canvas, SK::INPUT)
                .unwrap()
                .reply()
                .unwrap()
                .rectangles
                .is_empty()
        );
        let geom = conn.get_geometry(canvas).unwrap().reply().unwrap();
        assert_eq!((geom.width, geom.height), (960, 540));
        let geom = conn.get_geometry(pill).unwrap().reply().unwrap();
        assert!(geom.width < 960 && geom.height < 100);
        (canvas, pill)
    }

    async fn click(d: &X11Desktop, id: u64, x: i32, y: i32) {
        apply(
            d,
            id,
            Primitive::Click {
                point: NormPoint::from_pixel(WORKSPACE, x, y).unwrap(),
                button: MouseButton::Left,
                count: 1,
            },
        )
        .await
        .unwrap();
    }

    // Metacity rebuilds _NET_WM_STATE on MapNotify, even for override-redirect
    // windows. Reproduce the rewrite without requiring a particular WM in CI.
    async fn wm_state_rewrite(conn: &RustConnection, window: Window) {
        let atom = |name: &[u8]| conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
        let state = atom(b"_NET_WM_STATE");
        let sticky = atom(b"_NET_WM_STATE_STICKY");
        let above = atom(b"_NET_WM_STATE_ABOVE");
        conn.change_property32(PropMode::REPLACE, window, state, AtomEnum::ATOM, &[sticky])
            .unwrap()
            .check()
            .unwrap();
        timeout(Duration::from_secs(1), async {
            loop {
                let properties = conn
                    .get_property(false, window, state, AtomEnum::ATOM, 0, 32)
                    .unwrap()
                    .reply()
                    .unwrap();
                let atoms = properties.value32().unwrap().collect::<Vec<_>>();
                if atoms.contains(&above) && atoms.contains(&sticky) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("restore ABOVE while retaining the WM's atoms");
    }

    async fn new_client_below_hud(
        conn: &RustConnection,
        root: Window,
        canvas: Window,
        pill: Window,
    ) {
        let client = conn.generate_id().unwrap();
        conn.create_window(
            0,
            client,
            root,
            0,
            0,
            960,
            540,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(client).unwrap().check().unwrap();
        timeout(Duration::from_secs(1), async {
            loop {
                let order = conn.query_tree(root).unwrap().reply().unwrap().children;
                let index = |window| order.iter().position(|w| *w == window).unwrap();
                if index(client) < index(canvas) && index(canvas) < index(pill) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("HUD covered by new application");
        conn.destroy_window(client).unwrap().check().unwrap();
    }

    async fn isolated_hud(conn: &RustConnection, root: Window, d: &X11Desktop) {
        let cm = conn
            .intern_atom(false, b"_NET_WM_CM_S0")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        let composited =
            conn.get_selection_owner(cm).unwrap().reply().unwrap().owner != x11rb::NONE;
        let painted = || async {
            if composited {
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        };
        let target = test_window(conn, root);
        painted().await;
        let focus = || conn.get_input_focus().unwrap().reply().unwrap().focus;
        let before = d.observe(Default::default()).await.unwrap();
        assert_eq!(before.active_window.unwrap().title, STATUS_READY);
        assert_eq!(before.frame.get_pixel(202, 210).0, [32, 65, 97, 255]);
        let id = before.observation_id;
        let overlay = X11Overlay::new().unwrap();
        let mut events = overlay.events();
        // The owner starts without an observation, and discards it on pause or stop.
        let empty = Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let mut initial = scene(PillState::Ready);
        initial.bounds = empty;
        initial.shapes.clear();
        overlay.present(initial.clone()).await.unwrap();
        let (canvas, pill) = inspect_surfaces(conn, root);
        let assert_centered = |state: &PillState| {
            let g = conn.get_geometry(pill).unwrap().reply().unwrap();
            let width = conn.get_geometry(root).unwrap().reply().unwrap().width;
            assert_eq!(
                (g.x, g.y),
                (((width - g.width) / 2) as i16, 18),
                "{state:?}"
            );
        };
        assert_centered(&initial.pill);
        for (state, bounds) in [
            (PillState::Running, WORKSPACE),
            (
                review(40, Instant::now() + Duration::from_secs(5)),
                WORKSPACE,
            ),
            (PillState::Paused, empty),
            (PillState::Terminated, empty),
        ] {
            initial.pill = state;
            initial.bounds = bounds;
            overlay.present(initial.clone()).await.unwrap();
            assert_centered(&initial.pill);
        }
        let mut s = scene(PillState::Running);
        overlay.present(s.clone()).await.unwrap();
        painted().await;
        assert_centered(&s.pill);
        if !composited {
            new_client_below_hud(conn, root, canvas, pill).await;
        }
        wm_state_rewrite(conn, canvas).await;
        wm_state_rewrite(conn, pill).await;
        let on_screen = |id| {
            conn.get_window_attributes(id)
                .unwrap()
                .reply()
                .unwrap()
                .map_state
                == MapState::VIEWABLE
        };
        assert_eq!(focus(), target);
        // A real XTest click on an opaque annotation must reach the client.
        click(d, id, 202, 210).await;
        assert_eq!(
            conn.query_pointer(root).unwrap().reply().unwrap().child,
            target
        );
        let delivered: Vec<_> = std::iter::from_fn(|| conn.poll_for_event().unwrap()).collect();
        assert!(delivered.iter().any(|event| {
            matches!(event, Event::ButtonPress(e) if e.event == target && (e.event_x,e.event_y) == (202,210))
        }), "{delivered:?}");
        let visible = d.observe(Default::default()).await.unwrap();
        assert_ne!(
            visible.frame.get_pixel(202, 210),
            before.frame.get_pixel(202, 210)
        );
        let layout = PillLayout::new(&s, WORKSPACE);
        let (x, y) = center(layout.bounds);
        assert_ne!(
            visible.frame.get_pixel(x as u32, y as u32),
            before.frame.get_pixel(x as u32, y as u32)
        );
        overlay.hide_for_capture().await.unwrap();
        let pill_accepts_input = || {
            !conn
                .shape_get_rectangles(pill, SK::INPUT)
                .unwrap()
                .reply()
                .unwrap()
                .rectangles
                .is_empty()
        };
        assert!(!on_screen(canvas) && !on_screen(pill));
        assert!(!pill_accepts_input());
        let clean = d.observe(Default::default()).await.unwrap();
        assert!(clean.frame == before.frame, "capture included HUD pixels");
        overlay.restore_after_capture().await.unwrap();
        assert!(on_screen(canvas) && on_screen(pill));
        assert!(pill_accepts_input());
        assert_centered(&s.pill);
        painted().await;
        let restored = d.observe(Default::default()).await.unwrap();
        assert!(restored.frame == visible.frame, "remapping lost pixels");
        let check = |layout: &PillLayout, region: Rect| {
            let (x, y) = center(region);
            click(d, id, layout.bounds.x + x, layout.bounds.y + y)
        };
        let mut raw = d.events();
        check(&layout, layout.editor.unwrap()).await;
        assert_eq!(next_overlay(&mut events).await, OverlayEvent::BeginEdit);
        assert_eq!(focus(), target, "must wait until Editing");
        loop {
            let input = timeout(Duration::from_secs(2), raw.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(input.source, InputSource::Synthetic);
            if let InputKind::Button {
                pressed: true,
                on_overlay,
                ..
            } = input.kind
            {
                assert!(on_overlay);
                break;
            }
        }
        s.pill = PillState::Editing;
        overlay.present(s.clone()).await.unwrap();
        assert_eq!(focus(), pill);
        let map = || {
            conn.get_keyboard_mapping(8, 248)
                .unwrap()
                .reply()
                .unwrap()
                .keysyms
        };
        let initial_map = map();
        X11Desktop::set_repeat_key_gap_ms(25);
        let started = Instant::now();
        let message = "hello bookkeeper Ab界界面操作测试😀字Ω";
        apply(d, id, Primitive::Text(format!("{message}!")))
            .await
            .unwrap();
        // ll, oo, kk, ee and the temporary Unicode keycode for 界.
        assert!(started.elapsed() >= Duration::from_millis(5 * 25));
        for key in ["Backspace", "Enter"] {
            apply(
                d,
                id,
                Primitive::Key {
                    chord: vec![key.into()],
                },
            )
            .await
            .unwrap();
        }
        assert_eq!(
            next_overlay(&mut events).await,
            OverlayEvent::SubmitCommand(message.into())
        );
        assert_eq!(focus(), target);
        assert!(
            map() == initial_map,
            "temporary Unicode mapping not restored"
        );
        for cancelled in [true, false] {
            let token = CancellationToken::new();
            let mut text = d.apply(id, Primitive::Text("中断".into()), token.clone());
            assert!(poll!(&mut text).is_pending());
            assert!(map() != initial_map);
            if cancelled {
                token.cancel();
                assert!(matches!(text.await, Err(DesktopError::Cancelled)));
            } else {
                drop(text);
            }
            assert!(map() == initial_map, "aborted Unicode mapping not restored");
        }
        s.pill = PillState::Paused;
        overlay.present(s.clone()).await.unwrap();
        let paused = PillLayout::new(&s, WORKSPACE);
        check(&paused, paused.resume.unwrap()).await;
        assert_eq!(next_overlay(&mut events).await, OverlayEvent::ResumeClicked);
        assert_eq!(focus(), target);
        // XTest cannot dismiss a review. The next event still refers to the
        // same presentation and carries no physical evidence.
        s.pill = review(41, Instant::now() + Duration::from_secs(4));
        overlay.present(s.clone()).await.unwrap();
        let controls = PillLayout::new(&s, WORKSPACE);
        check(&controls, controls.cancel.unwrap()).await;
        check(&controls, controls.confirm.unwrap()).await;
        assert_eq!(
            next_overlay(&mut events).await,
            OverlayEvent::ConfirmClicked(ReviewActivation {
                review_id: 41,
                presentation_id: 141,
                verified_origin: false
            })
        );
        assert_eq!(focus(), target);
        s.pill = review(43, Instant::now() + Duration::from_millis(40));
        overlay.present(s.clone()).await.unwrap();
        assert_eq!(
            next_overlay(&mut events).await,
            OverlayEvent::CancelClicked(43)
        );
        let controls = PillLayout::new(&s, WORKSPACE);
        check(&controls, controls.stop.unwrap()).await;
        assert_eq!(next_overlay(&mut events).await, OverlayEvent::StopClicked);
        assert_eq!(focus(), target);
    }

    async fn next_overlay(
        events: &mut futures::stream::BoxStream<'static, Result<OverlayEvent, OverlayError>>,
    ) -> OverlayEvent {
        timeout(Duration::from_secs(2), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }
}
