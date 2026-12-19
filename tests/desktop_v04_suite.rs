use deskdive::desktop::*;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn primary() -> MonitorInfo {
    MonitorInfo {
        id: "4K".into(),
        bounds: Rect {
            x: -3840,
            y: -240,
            width: 3840,
            height: 2160,
        },
        scale_factor: 1.5,
        primary: true,
        work_area: None,
    }
}

#[tokio::test]
async fn retained_4k_ids_resolve_after_pixel_eviction() {
    let display = primary();
    let d = FakeDesktop::with_monitors(vec![display.clone()]).unwrap();
    let mut buffers = Vec::new();
    for _ in 0..17 {
        let obs = d
            .observe(CaptureRequest {
                monitor_id: Some(display.id.clone()),
                max_size: None,
                region: None,
            })
            .await
            .unwrap();
        buffers.push(Arc::downgrade(&obs.frame));
        drop(obs);
        let bytes: usize = buffers
            .iter()
            .filter_map(|f| f.upgrade())
            .map(|f| f.as_raw().capacity())
            .sum();
        assert!(bytes <= FRAME_HISTORY_BYTES);
    }
    let history = d.observation_metadata();
    assert_eq!(history.len(), 16);
    assert_eq!(history[0].observation_id, 2);
    assert_eq!(history[15].observation_id, 17);
    assert!(buffers[1].upgrade().is_none());
    assert_eq!(d.observations().len(), 2);
    for meta in history {
        assert_eq!(meta.monitor_id.as_deref(), Some("4K"));
        assert_eq!(meta.bounds, display.bounds);
        assert_eq!(meta.frame_size, (3840, 2160));
        assert_eq!(meta.monitors, std::slice::from_ref(&display));
        d.apply(
            meta.observation_id,
            Primitive::Move {
                point: NormPoint { x: 1., y: 1. },
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    }
    let obs = d.observe(Default::default()).await.unwrap();
    assert_eq!(obs.pointer.unwrap().point, NormPoint { x: 1., y: 1. });
}

#[tokio::test]
async fn oversized_single_frame_is_returned_but_never_cached() {
    let mut display = primary();
    display.bounds.width = 8192;
    let d = FakeDesktop::with_monitors(vec![display]).unwrap();
    let obs = d.observe(Default::default()).await.unwrap();
    assert!(obs.frame.as_raw().len() > FRAME_HISTORY_BYTES);
    assert_eq!(Arc::strong_count(&obs.frame), 1);
    assert_eq!(
        d.observation_metadata()[0].observation_id,
        obs.observation_id
    );
}

#[test]
fn mixed_scale_physical_input_round_trips_on_each_display() {
    let left = primary();
    assert_eq!(left.logical_bounds().width, 2560);
    assert_eq!(left.virtual_origin(), (-3840, -240));
    let right = MonitorInfo {
        id: "HD".into(),
        bounds: Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        scale_factor: 1.,
        primary: false,
        work_area: None,
    };
    let map = CoordinateMapper::new(vec![left, right]).unwrap();
    let desktop = map.bounds(None).unwrap();
    for (id, x, expected) in [("4K", 1001., -2338), ("HD", 1001., 1001)] {
        let point = map
            .from_logical(
                Some(id),
                &LogicalPoint {
                    monitor_id: id.into(),
                    x,
                    y: 400.,
                },
            )
            .unwrap();
        let (pixel, _) = map.to_physical(Some(id), point).unwrap();
        let absolute = win32_plan::absolute(pixel, desktop.x, desktop.width).unwrap();
        let landed = desktop.x + (absolute * desktop.width as i32 / 65536);
        assert!(landed.abs_diff(expected) <= 1);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn gnome_xwayland_blank_diagnostic_ignores_alpha_and_normal_x11() {
    let mut image = image::RgbaImage::from_pixel(64, 32, image::Rgba([0, 0, 0, 255]));
    let hint = X11Desktop::blank_capture_diagnostic(&image, true).unwrap();
    assert!(hint.contains("--session wayland") && hint.contains("portal") && hint.contains("Xorg"));
    assert!(X11Desktop::blank_capture_diagnostic(&image, false).is_none());
    image.put_pixel(63, 31, image::Rgba([0, 0, 1, 255]));
    assert!(X11Desktop::blank_capture_diagnostic(&image, true).is_none());
}

#[test]
fn windows_layout_keys_and_shell_destinations() {
    use win32_plan::*;
    for vk in [0x27, 0x25, 0x26, 0x28, 0x24, 0x23, 0x2d, 0x2e, 0x21, 0x22] {
        assert!(is_extended_key(vk, 0));
    }
    assert!(!is_extended_key(0x62, 0x50)); // Keypad 2
    assert_eq!(symbol_keys(0x0131, |_| false).unwrap(), [0x10, 0x31]);
    assert_eq!(symbol_keys(0x0645, |_| false).unwrap(), [0x11, 0xa5, 0x45]);
    assert_eq!(symbol_keys(0x0645, |vk| vk == 0x11).unwrap(), [0xa5, 0x45]);
    assert!(symbol_keys(-1, |_| false).is_none());
    assert_eq!(
        app_target(r#""C:\Program Files\Tools\Editor.exe""#).unwrap(),
        AppTarget::Executable(r"C:\Program Files\Tools\Editor.exe")
    );
    let apps = [StartApp {
        name: "Photos".into(),
        id: "Example.Photos_abc!App".into(),
    }];
    let id = start_app("Photos", &apps).unwrap();
    assert_eq!(start_path(id), r"shell:AppsFolder\Example.Photos_abc!App");
}
