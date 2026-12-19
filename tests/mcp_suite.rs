#[path = "control_support.rs"]
pub mod support;

use std::sync::Arc;

use base64::{Engine, engine::general_purpose::STANDARD};
use deskdive::{
    control::{ControlHandle, ExecutionMode, GrantOwner, SessionState},
    desktop::{FakeDesktop, InputKind, MonitorInfo, Primitive, Rect},
    mcp::{serve_rw, serve_rw_attached},
    overlay::{NoopOverlay, PillState},
    ui_copy::{ERR_MCP_BLOCKED, ERR_REVIEW_UNAVAILABLE},
};
use serde_json::{Value, json};
use support::*;

async fn exchange(control: &ControlHandle, requests: &[Value]) -> Vec<Value> {
    let mut bytes = Vec::new();
    for request in requests {
        serde_json::to_writer(&mut bytes, request).unwrap();
        bytes.push(b'\n');
    }
    frames(control, &bytes).await
}

async fn frames(control: &ControlHandle, bytes: &[u8]) -> Vec<Value> {
    let mut output = Vec::new();
    serve_rw(control.clone(), bytes, &mut output).await.unwrap();
    assert!(output.is_empty() || output.ends_with(b"\n"));
    std::str::from_utf8(&output)
        .unwrap()
        .lines()
        .map(|line| {
            let frame: Value =
                serde_json::from_str(line).expect("stdout must contain only JSON-RPC");
            assert_eq!(frame["jsonrpc"], "2.0");
            assert!(frame.get("id").is_some());
            assert_ne!(frame.get("result").is_some(), frame.get("error").is_some());
            frame
        })
        .collect()
}

#[tokio::test]
async fn handshake_and_tool_discovery_are_one_frame_per_request_and_silent_for_notifications() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = exchange(&control, &[
        json!({"jsonrpc":"2.0","method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"local","version":"1"},"capabilities":{}},"id":"hello"}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","method":"tools/list","id":42}),
    ]).await;
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["id"], "hello");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    assert!(replies[0]["result"]["capabilities"]["tools"].is_object());
    assert_eq!(replies[1]["id"], 42);
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 6);
    for name in [
        "desktop_observe",
        "desktop_act",
        "overlay_annotate",
        "session_status",
        "session_resume",
        "session_stop",
    ] {
        let tool = tools.iter().find(|item| item["name"] == name).unwrap();
        assert_eq!(tool["inputSchema"]["type"], "object");
    }
}

fn call(id: i64, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}})
}

async fn attached(control: &ControlHandle, request: Value) -> Value {
    let line = format!("{request}\n");
    let mut output = Vec::new();
    serve_rw_attached(control.clone(), line.as_bytes(), &mut output)
        .await
        .unwrap();
    serde_json::from_slice(&output).unwrap()
}

#[tokio::test]
async fn attached_mcp_declines_conflicting_actions_but_keeps_status_and_stop_available() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let _voice = control
        .acquire_grant(GrantOwner::Voice, None)
        .await
        .unwrap()
        .unwrap();
    for request in [
        call(1, "desktop_act", json!({"action":{"text":"busy"}})),
        call(
            2,
            "desktop_act",
            json!({"update":{"ready":{"text":"busy"}}}),
        ),
        call(3, "overlay_annotate", json!({"shapes":[]})),
    ] {
        let reply = attached(&control, request).await;
        assert_eq!(reply["error"]["code"], -32002);
        assert_eq!(
            reply["error"]["data"],
            json!({"state":"busy","owner":"voice"})
        );
    }
    let status = attached(&control, call(4, "session_status", json!({}))).await;
    assert!(status["result"]["structuredContent"]["state"].is_string());
    assert_eq!(
        control.status().await.unwrap().grant_owner,
        Some(GrantOwner::Voice)
    );
    assert!(io.applied.lock().unwrap().is_empty());
    let stop = attached(&control, call(5, "session_stop", json!({}))).await;
    assert_eq!(stop["result"]["structuredContent"]["state"], "terminated");
    assert_eq!(control.status().await.unwrap().grant_owner, None);
    let reply = attached(&control, call(6, "session_resume", json!({}))).await;
    assert_blocked(&reply, "terminated");
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Terminated
    );
}

#[tokio::test]
async fn attached_resume_cannot_end_editing_or_reverse_physical_takeover_during_review() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.begin_edit().await.unwrap();
    let resume = call(1, "session_resume", json!({}));
    assert_blocked(&attached(&control, resume.clone()).await, "editing");
    assert_eq!(control.status().await.unwrap().state, SessionState::Editing);
    control.resume().await.unwrap();
    let review = attached(
        &control,
        call(
            2,
            "desktop_act",
            json!({"action":{"key":{"chord":["Delete"]}}}),
        ),
    )
    .await;
    assert_eq!(review["result"]["structuredContent"]["status"], "reviewing");
    io.physical(InputKind::Key {
        key: "Escape".into(),
        pressed: true,
    });
    assert_blocked(&attached(&control, resume).await, "paused");
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(io.applied.lock().unwrap().is_empty());
    assert_eq!(control.status().await.unwrap().grant_owner, None);
}

#[tokio::test]
async fn attached_mcp_keeps_the_grant_through_local_review_and_execution_after_disconnect() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let review = attached(
        &control,
        call(
            1,
            "desktop_act",
            json!({"action":{"key":{"chord":["Delete"]}}}),
        ),
    )
    .await;
    let data = &review["result"]["structuredContent"];
    assert_eq!(data["status"], "reviewing");
    let id = data["review_id"].as_u64().unwrap();
    assert_eq!(
        control.status().await.unwrap().grant_owner,
        Some(GrantOwner::Mcp)
    );
    let resume = attached(&control, call(2, "session_resume", json!({}))).await;
    assert_blocked(&resume, "reviewing");
    assert_eq!(control.status().await.unwrap().review_id, Some(id));

    let hold = io.actuator.lock().await;
    let mut outcomes = control.review_outcomes();
    io.confirm(id);
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while control.status().await.unwrap().state != SessionState::Running {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        control
            .acquire_grant(GrantOwner::Cli, None)
            .await
            .unwrap()
            .err(),
        Some(GrantOwner::Mcp)
    );
    drop(hold);
    let (review_id, outcome) = outcomes.recv().await.unwrap();
    assert_eq!(review_id, id);
    outcome.unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while control.status().await.unwrap().grant_owner.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn implicit_mcp_actions_use_the_client_capture_during_model_dialogue() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("inspect".into()).await.unwrap();
    let model_id = control.status().await.unwrap().observation_id.unwrap();
    let messages = exchange(
        &control,
        &[
            call(1, "desktop_observe", json!({})),
            call(2, "desktop_act", json!({"action":{"text":"manual"}})),
        ],
    )
    .await;
    let meta: Value = serde_json::from_str(
        messages[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let client_id = meta["observation_id"].as_u64().unwrap();
    assert_ne!(model_id, client_id);
    assert_eq!(
        messages[1]["result"]["structuredContent"]["status"],
        "executed"
    );
    assert_eq!(
        io.applied.lock().unwrap().as_slice(),
        &[(client_id, Primitive::Text("manual".into()))]
    );
    control.stop().await.unwrap();
}

#[tokio::test]
async fn observe_returns_a_jpeg_and_an_envelope_that_fences_act_and_annotate() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = exchange(&control, &[call(1, "desktop_observe", json!({}))]).await;
    let result = &replies[0]["result"];
    assert!(result.get("structuredContent").is_none());
    assert_eq!(result["content"][1]["mimeType"], "image/jpeg");
    let jpeg = STANDARD
        .decode(result["content"][1]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
            .unwrap()
            .to_rgba8()
            .dimensions(),
        (64, 48)
    );
    let meta: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(meta["bounds"]["x"], -20);
    let header = &meta["envelope"];
    assert_eq!(header["observation_id"], 1);
    let replies = exchange(&control, &[
        call(2,"overlay_annotate",json!({"envelope":header,"shapes":[{"circle":{"center":{"x":0.2,"y":0.4},"radius_px":12.}}]})),
        call(3,"desktop_act",json!({"envelope":header,"action":{"text":"old"}})),
        call(4,"desktop_act",json!({"action":{"text":"new"}})),
        call(5,"session_status",json!({})),
    ]).await;
    assert_eq!(
        replies[0]["result"]["structuredContent"]["status"],
        "executed"
    );
    assert_eq!(replies[1]["result"]["structuredContent"]["status"], "nack");
    assert_eq!(
        replies[2]["result"]["structuredContent"]["status"],
        "executed"
    );
    assert_eq!(
        replies[3]["result"]["structuredContent"]["scene_revision"],
        1
    );
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(1, Primitive::Text("new".into()))]
    );
    assert_eq!(io.scenes.lock().unwrap().last().unwrap().shapes.len(), 1);
}

fn assert_blocked(response: &Value, state: &str) {
    let error = &response["error"];
    assert_eq!(error["code"], -32001);
    assert_eq!(error["data"]["state"], state);
    assert_eq!(error["message"], ERR_MCP_BLOCKED.replace("{}", state));
}

#[tokio::test]
async fn unchanged_observations_refresh_the_envelope_without_resending_pixels() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = exchange(
        &control,
        &[
            call(1, "desktop_observe", json!({})),
            call(2, "desktop_observe", json!({"since_observation_id":1})),
            call(3, "desktop_observe", json!({"since_observation_id":2})),
            call(4, "desktop_observe", json!({"since_observation_id":1})),
        ],
    )
    .await;
    for (id, reply) in [(2, &replies[1]), (3, &replies[2])] {
        let result = &reply["result"];
        let meta = &result["structuredContent"];
        assert_eq!(meta["status"], "unchanged");
        assert_eq!(meta["observation_id"], id);
        assert_eq!(meta["envelope"]["observation_id"], id);
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
        assert_eq!(result["content"][0]["type"], "text");
    }
    assert_eq!(replies[3]["result"]["content"][1]["mimeType"], "image/jpeg");
    // A new transport has not seen this capture, even when it shares the owner.
    let next = exchange(
        &control,
        &[call(
            5,
            "desktop_observe",
            json!({"since_observation_id":4}),
        )],
    )
    .await;
    assert_eq!(next[0]["result"]["content"][1]["mimeType"], "image/jpeg");
}

#[tokio::test]
async fn observe_crops_virtual_pixels_before_resizing_and_preserves_action_bounds() {
    let bounds = Rect {
        x: -80,
        y: 10,
        width: 80,
        height: 40,
    };
    let desktop = Arc::new(
        FakeDesktop::with_monitors(vec![MonitorInfo {
            id: "left".into(),
            bounds,
            scale_factor: 2.0,
            primary: true,
            work_area: None,
        }])
        .unwrap(),
    );
    let frame = image::RgbaImage::from_fn(80, 40, |x, _| {
        if x < 40 {
            image::Rgba([255, 0, 0, 255])
        } else {
            image::Rgba([0, 255, 0, 255])
        }
    });
    desktop.set_frame(frame).unwrap();
    let io = Arc::new(Recorder::default());
    let control = io.start_with(desktop, io.io.clone()).await;
    let roi = json!({"x":-40,"y":10,"width":40,"height":20});
    let replies = exchange(&control, &[
        call(1, "desktop_observe", json!({"monitor_id":"left","roi":roi,"max_size":[20,20]})),
        call(2, "desktop_observe", json!({"monitor_id":"left","roi":roi,"max_size":[20,20],"since_observation_id":1})),
        call(3, "desktop_observe", json!({"monitor_id":"left","roi":{"x":-40,"y":30,"width":40,"height":20},"max_size":[20,20],"since_observation_id":2})),
    ]).await;
    let content = &replies[0]["result"]["content"];
    assert_eq!(content[1]["mimeType"], "image/jpeg");
    let jpeg = STANDARD
        .decode(content[1]["data"].as_str().unwrap())
        .unwrap();
    let pixels = image::load_from_memory(&jpeg).unwrap().to_rgb8();
    assert_eq!(pixels.dimensions(), (20, 10));
    assert!(pixels.pixels().all(|pixel| pixel[1] > 245));
    let meta: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(meta["bounds"], json!(bounds));
    assert_eq!(meta["roi"], roi);
    assert_eq!(meta["width"], 20);
    assert_eq!(meta["height"], 10);
    assert_eq!(
        replies[1]["result"]["structuredContent"]["status"],
        "unchanged"
    );
    assert_eq!(replies[2]["result"]["content"][1]["mimeType"], "image/jpeg");
}

#[tokio::test]
async fn remote_resume_cannot_clear_physical_pause_or_stop() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let act = json!({"action":{"text":"example"}});
    exchange(&control, &[call(1, "desktop_act", act.clone())]).await;
    io.physical(InputKind::Key {
        key: "Escape".into(),
        pressed: true,
    });
    let resume = exchange(&control, &[call(2, "session_resume", json!({}))]).await;
    assert_blocked(&resume[0], "paused");
    let replies = exchange(
        &control,
        &[
            call(2, "desktop_act", act.clone()),
            call(3, "overlay_annotate", json!({"shapes":[]})),
            call(4, "session_status", json!({})),
            call(5, "session_stop", json!({})),
            call(6, "desktop_act", act.clone()),
            call(7, "desktop_observe", json!({})),
            call(8, "session_resume", json!({})),
            call(9, "desktop_act", act.clone()),
        ],
    )
    .await;
    assert_eq!(replies.len(), 8);
    assert_blocked(&replies[0], "paused");
    assert_blocked(&replies[1], "paused");
    assert_eq!(replies[2]["result"]["structuredContent"]["state"], "paused");
    assert_eq!(
        replies[3]["result"]["structuredContent"]["state"],
        "terminated"
    );
    assert_blocked(&replies[4], "terminated");
    assert_blocked(&replies[5], "terminated");
    assert_blocked(&replies[6], "terminated");
    assert_blocked(&replies[7], "terminated");
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    control.resume().await.unwrap();
    let resumed = exchange(&control, &[call(10, "desktop_act", act)]).await;
    assert_eq!(
        resumed[0]["result"]["structuredContent"]["status"],
        "executed"
    );
    assert_eq!(io.applied.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn stale_action_and_update_schemas_always_obey_the_local_execution_mode() {
    let requests = [
        call(1, "desktop_act", json!({"action":{"text":"old client"}})),
        call(
            2,
            "desktop_act",
            json!({"update":{"ready":{"key":{"chord":["A"]}}}}),
        ),
        call(
            3,
            "desktop_act",
            json!({"update":{"semantic_action":{"intent":"focus_window","target":"Draft","expected_effect":"Draft is focused"}}}),
        ),
        call(
            4,
            "desktop_act",
            json!({"action":{"text":"bypass"},"execution_mode":"standard"}),
        ),
        call(5, "overlay_annotate", json!({"shapes":[]})),
    ];
    for mode in [ExecutionMode::Guide, ExecutionMode::DryRun] {
        let io = Arc::new(Harness::default());
        let mut config = config();
        config.execution_mode = mode;
        let control = io.start_with_config(config).await;
        let replies = exchange(&control, &requests).await;
        for reply in &replies[..3] {
            let result = &reply["result"];
            let data = &result["structuredContent"];
            if mode == ExecutionMode::Guide {
                assert_eq!(result["isError"], true);
                assert_eq!(data["status"], "failed");
                assert!(data["reason"].as_str().unwrap().contains("Guide"));
            } else {
                assert_eq!(result["isError"], false);
                assert_eq!(data["status"], "planned");
                assert_eq!(data["executed"], false);
            }
        }
        assert_eq!(replies[3]["error"]["code"], -32602);
        assert_eq!(
            replies[4]["result"]["structuredContent"]["status"],
            "executed"
        );
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn mcp_delete_requires_local_review_no_tool_can_confirm_or_bypass_it() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = exchange(
        &control,
        &[
            call(
                1,
                "desktop_act",
                json!({"action":{"key":{"chord":["Delete"]}}}),
            ),
            call(2, "session_resume", json!({})),
            call(3, "desktop_act", json!({"action":{"text":"oops"}})),
            call(4, "confirm_review", json!({"review_id":1})),
        ],
    )
    .await;
    let result = &replies[0]["result"]["structuredContent"];
    assert_eq!(result["status"], "reviewing");
    let review_id = result["review_id"].as_u64().unwrap();
    assert!(matches!(&io.scenes.lock().unwrap().last().unwrap().pill,
        PillState::Reviewing(prompt) if prompt.review_id == review_id));
    assert_blocked(&replies[1], "reviewing");
    assert_blocked(&replies[2], "reviewing");
    assert_eq!(replies[3]["error"]["code"], -32602);
    assert!(io.applied.lock().unwrap().is_empty());
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Reviewing
    );
    for key in ["Ctrl", "Enter"] {
        io.input.push(deskdive::desktop::InputEvent {
            server_time_ms: None,
            source: deskdive::desktop::InputSource::Synthetic,
            at: tokio::time::Instant::now(),
            kind: InputKind::Key {
                key: key.into(),
                pressed: true,
            },
        });
    }
    assert_eq!(control.status().await.unwrap().review_id, Some(review_id));
    assert!(io.applied.lock().unwrap().is_empty());
    let mut outcomes = control.review_outcomes();
    io.confirm(review_id);
    let (attempt, result) = outcomes.recv().await.unwrap();
    assert_eq!(attempt, review_id);
    result.unwrap();
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(
            2,
            Primitive::Key {
                chord: vec!["Delete".into()]
            }
        )]
    );
}

#[tokio::test]
async fn malformed_lines_do_not_corrupt_the_following_frame_or_execute_notifications() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = frames(&control, br#"{
{"jsonrpc":"2.0","id":true,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"unknown"}
{"jsonrpc":"2.0","method":"tools/call","params":{"name":"desktop_act","arguments":{"action":{"text":"silent"}}}}
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"desktop_act","arguments":{"action":{"key":false}}}}
{"jsonrpc":"2.0","id":5,"method":"ping"}
"#).await;
    assert_eq!(replies.len(), 5);
    for (frame, code) in replies.iter().zip([-32700, -32600, -32601, -32602]) {
        assert_eq!(frame["error"]["code"], code);
    }
    assert!(replies[0]["id"].is_null());
    assert_eq!(replies[4]["id"], 5);
    assert!(replies[4]["result"].is_object());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn session_stop_on_the_same_pipe_preempts_an_unfinished_action() {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};
    use tokio::time::timeout;

    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let (mut client, server) = duplex(4096);
    let (reader, writer) = tokio::io::split(server);
    let task = tokio::spawn(serve_rw(control.clone(), BufReader::new(reader), writer));
    let action = call(1, "desktop_act", json!({"action":{"text":"slow"}}));
    client
        .write_all(format!("{action}\n").as_bytes())
        .await
        .unwrap();
    timeout(Duration::from_secs(1), async {
        while !io.trace.lock().unwrap().contains(&"holding") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let stop = call(2, "session_stop", json!({}));
    client
        .write_all(format!("{stop}\n").as_bytes())
        .await
        .unwrap();
    let mut lines = BufReader::new(client).lines();
    let mut responses = Vec::new();
    for _ in 0..2 {
        let line = timeout(Duration::from_secs(1), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        responses.push(serde_json::from_str::<Value>(&line).unwrap());
    }
    responses.sort_by_key(|r| r["id"].as_u64().unwrap());
    assert_blocked(&responses[0], "terminated");
    assert_eq!(
        responses[1]["result"]["structuredContent"]["state"],
        "terminated"
    );
    assert!(io.applied.lock().unwrap().is_empty());
    drop(lines);
    task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn pipelined_stop_does_not_wait_for_a_long_action_or_unblock_queued_input() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        exchange(
            &control,
            &[
                call(
                    1,
                    "desktop_act",
                    json!({"action":{"wait":{"secs":60,"nanos":0}}}),
                ),
                call(2, "desktop_act", json!({"action":{"text":"queued"}})),
                call(3, "session_stop", json!({})),
            ],
        ),
    )
    .await
    .unwrap();
    assert_eq!(replies.len(), 3);
    assert_blocked(&replies[0], "terminated");
    assert_blocked(&replies[1], "terminated");
    assert_eq!(
        replies[2]["result"]["structuredContent"]["state"],
        "terminated"
    );
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn observe_rejects_out_of_range_crops_with_display_bounds() {
    let io = Arc::new(Recorder::default());
    let desktop = Arc::new(FakeDesktop::new());
    let control = io.start_with(desktop, io.io.clone()).await;
    let replies = exchange(
        &control,
        &[
            call(
                1,
                "desktop_observe",
                json!({"monitor_id":"primary","roi":{"x":1279,"y":0,"width":2,"height":1}}),
            ),
            call(
                2,
                "desktop_observe",
                json!({"monitor_id":"primary","roi":{"x":-1,"y":0,"width":1,"height":1}}),
            ),
            call(
                3,
                "desktop_observe",
                json!({"monitor_id":"primary","roi":{"x":1,"y":0,"width":u32::MAX,"height":1}}),
            ),
            call(4, "desktop_observe", json!({"monitor_id":"absent"})),
        ],
    )
    .await;
    for reply in &replies[..3] {
        let error = &reply["error"];
        assert_eq!(error["code"], -32602);
        assert_eq!(
            error["data"]["bounds"],
            json!({"x":0,"y":0,"width":1280,"height":720})
        );
        assert_eq!(error["data"]["monitor_id"], "primary");
        assert!(error["message"].as_str().unwrap().contains("roi"));
    }
    assert_eq!(replies[3]["error"]["code"], -32602);
    assert!(
        replies[3]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("absent")
    );
}

#[tokio::test]
async fn invalid_capture_constraints_never_default_to_an_unscoped_screenshot() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = exchange(
        &control,
        &[
            call(1, "desktop_observe", json!({"monitor":"secondary"})),
            call(2, "desktop_observe", json!({"max_size":[0,100]})),
            call(3, "desktop_observe", json!({"monitor_id":""})),
            call(
                4,
                "desktop_observe",
                json!({"roi":{"x":0,"y":1,"width":0,"height":2}}),
            ),
            call(5, "desktop_observe", json!({"roi":null})),
            call(6, "desktop_observe", json!({"since_observation_id":-1})),
            call(
                7,
                "desktop_observe",
                json!({"region":{"x":0.9,"y":0,"width":2.0,"height":0.1}}),
            ),
            call(
                8,
                "desktop_observe",
                json!({"roi":{"x":0,"y":0,"width":1,"height":1},"region":{"x":0,"y":0,"width":0.5,"height":0.5}}),
            ),
        ],
    )
    .await;
    for reply in replies {
        assert_eq!(reply["error"]["code"], -32602);
    }
    assert!(!io.trace.lock().unwrap().contains(&"observe"));
}

#[tokio::test]
async fn invalid_roi_on_another_monitor_keeps_the_last_visible_action_frame() {
    let display = |id: &str, x| MonitorInfo {
        id: id.into(),
        bounds: Rect {
            x,
            y: 0,
            width: 160,
            height: 120,
        },
        scale_factor: 1.0,
        primary: x == 0,
        work_area: None,
    };
    let a = display("A", 0);
    let b = display("B", 160);
    let desktop = Arc::new(FakeDesktop::with_monitors(vec![a, b.clone()]).unwrap());
    let io = Arc::new(Recorder::default());
    let handle = io.start_with(desktop.clone(), io.io.clone()).await;
    let replies = exchange(
        &handle,
        &[
            call(1, "desktop_observe", json!({"monitor_id":"A"})),
            call(
                2,
                "desktop_observe",
                json!({"monitor_id":"B","roi":{"x":159,"y":0,"width":10,"height":10}}),
            ),
            call(3, "session_status", json!({})),
            call(4, "desktop_act", json!({"action":{"text":"seen"}})),
        ],
    )
    .await;
    let shown: Value =
        serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let id = &shown["observation_id"];
    assert_eq!(
        replies[1]["error"],
        json!({
            "code":-32602, "message":"roi must fit inside the display bounds in virtual desktop pixels",
            "data":{"monitor_id":"B", "bounds":b.bounds}
        })
    );
    assert_eq!(
        &replies[2]["result"]["structuredContent"]["observation_id"],
        id
    );
    let receipt = &replies[3]["result"]["structuredContent"];
    assert_eq!(receipt["status"], "executed");
    assert_eq!(&receipt["observation_id"], id);
    assert_eq!(desktop.recorded(), vec![Primitive::Text("seen".into())]);
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_observation_preserves_monitor_window_and_pointer_geometry() {
    use deskdive::{
        config::AppConfig,
        daemon::{DaemonServer, LocalIpcClient, spawn_ipc_server},
        desktop::WindowInfo,
        mcp::serve_rw_over_ipc,
        telemetry::JsonlLedger,
    };
    let display = |id: &str, x| MonitorInfo {
        id: id.into(),
        bounds: Rect {
            x,
            y: 0,
            width: 100,
            height: 100,
        },
        scale_factor: 1.5,
        primary: x == 0,
        work_area: None,
    };
    let monitors = vec![display("left", -100), display("main", 0)];
    let desktop = Arc::new(FakeDesktop::with_monitors(monitors.clone()).unwrap());
    let window = WindowInfo {
        id: "w1".into(),
        title: "Notes".into(),
        app: Some("Editor".into()),
        editable: Some(true),
        bounds: Some(monitors[0].bounds),
    };
    desktop.set_active_window(Some(window.clone()));
    desktop.inject_physical(InputKind::Motion { dx: 199., dy: 99. });
    let io = Arc::new(Recorder::default());
    let control = io.start_with(desktop, io.io.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let server = DaemonServer::new(
        control,
        Arc::new(deskdive::overlay::FakeOverlay::new()),
        dir.path().join("app.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("logs")).unwrap(),
    )
    .unwrap();
    let socket = dir.path().join("run/mcp.sock");
    let task = spawn_ipc_server(&socket, server.clone()).unwrap();
    let line = format!("{}\n", call(1, "desktop_observe", json!({})));
    let mut out = vec![];
    serve_rw_over_ipc(
        Arc::new(LocalIpcClient::new(socket)),
        line.as_bytes(),
        &mut out,
    )
    .await
    .unwrap();
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
    let reply: Value = serde_json::from_slice(&out).unwrap();
    let geometry: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(geometry["monitors"], json!(monitors));
    assert_eq!(geometry["active_window"], json!(window));
    assert_eq!(
        geometry["pointer"],
        json!({"point":{"x":1.0,"y":1.0},"left":false,"right":false,"scroll":0})
    );
}

#[cfg(unix)]
#[tokio::test]
async fn guide_can_draw_but_review_rejects_canvas_changes_on_both_transports() {
    use deskdive::{
        config::AppConfig,
        daemon::{DaemonServer, LocalIpcClient, spawn_ipc_server},
        mcp::serve_rw_over_ipc,
        overlay::FakeOverlay,
        telemetry::JsonlLedger,
    };
    for remote in [false, true] {
        let io = Arc::new(Harness::default());
        let mut app = AppConfig::default();
        app.control.execution_mode = ExecutionMode::Guide;
        app.control.action_block_enabled = true;
        let control = io.start_with_config((&app).into()).await;
        let dir = tempfile::tempdir().unwrap();
        let server = DaemonServer::new(
            control.clone(),
            Arc::new(FakeOverlay::new()),
            dir.path().join("app.toml"),
            &app,
            JsonlLedger::new(dir.path().join("logs")).unwrap(),
        )
        .unwrap();
        let socket = dir.path().join("run/mcp.sock");
        let task = remote.then(|| spawn_ipc_server(&socket, server.clone()).unwrap());
        let request = |rpc: Value| {
            let control = control.clone();
            let client = Arc::new(LocalIpcClient::new(&socket));
            async move {
                if !remote {
                    return exchange(&control, &[rpc]).await.remove(0);
                }
                let line = format!("{rpc}\n");
                let mut out = vec![];
                serve_rw_over_ipc(client, line.as_bytes(), &mut out)
                    .await
                    .unwrap();
                serde_json::from_slice(&out).unwrap()
            }
        };
        let annotation = call(
            1,
            "overlay_annotate",
            json!({"shapes":[{"circle":{"center":{"x":0.2,"y":0.4},"radius_px":8.0}}]}),
        );
        let draw = request(annotation.clone()).await;
        assert_eq!(draw["result"]["structuredContent"]["status"], "executed");
        assert_eq!(io.scenes.lock().unwrap().last().unwrap().shapes.len(), 1);
        control
            .set_execution_mode(ExecutionMode::DryRun)
            .await
            .unwrap();
        let plan=request(call(2,"desktop_act",json!({"update":{"block":[{"type_text":{"text":"first"}},{"type_text":{"text":"next"}}]}}))).await;
        assert_eq!(
            plan["result"]["structuredContent"]["outcome"],
            json!({"status":"planned","planned_steps":2})
        );
        assert_eq!(plan["result"]["structuredContent"]["executed"], false);
        control
            .set_execution_mode(ExecutionMode::StepConfirm)
            .await
            .unwrap();
        let held = request(call(3, "desktop_act", json!({"action":{"text":"review"}}))).await;
        assert_eq!(held["result"]["structuredContent"]["status"], "reviewing");
        let id = io.last_review().review_id;
        assert_blocked(&request(annotation).await, "reviewing");
        assert_eq!(io.last_review().review_id, id);
        assert!(io.applied.lock().unwrap().is_empty());
        if let Some(task) = task {
            server.cancellation_token().cancel();
            task.await.unwrap().unwrap();
        } else {
            control.stop().await.unwrap();
        }
    }
}

#[tokio::test]
async fn headless_overlay_refuses_confirmation_gated_actions_without_entering_reviewing() {
    use deskdive::{
        config::AppConfig,
        daemon::{DaemonServer, LocalIpcClient, spawn_ipc_server},
        mcp::serve_rw_over_ipc,
        overlay::Overlay,
        telemetry::JsonlLedger,
    };
    for remote in [false, true] {
        let io = Arc::new(Harness::default());
        let overlay: Arc<dyn Overlay> = Arc::new(NoopOverlay::new());
        let control = io.start_with_overlay(config(), overlay.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let server = DaemonServer::new(
            control.clone(),
            overlay,
            dir.path().join("app.toml"),
            &AppConfig::default(),
            JsonlLedger::new(dir.path().join("logs")).unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        let endpoint = dir.path().join("run/mcp.sock");
        #[cfg(windows)]
        let endpoint =
            std::path::PathBuf::from(format!(r"\\.\pipe\deskdive-test-{}", uuid::Uuid::new_v4()));
        let task = remote.then(|| spawn_ipc_server(&endpoint, server.clone()).unwrap());
        let request = |rpc: Value| {
            let control = control.clone();
            let client = Arc::new(LocalIpcClient::new(&endpoint));
            async move {
                if !remote {
                    return exchange(&control, &[rpc]).await.remove(0);
                }
                let line = format!("{rpc}\n");
                let mut out = vec![];
                serve_rw_over_ipc(client, line.as_bytes(), &mut out)
                    .await
                    .unwrap();
                serde_json::from_slice(&out).unwrap()
            }
        };
        let refused = request(call(
            1,
            "desktop_act",
            json!({"action":{"key":{"chord":["Delete"]}}}),
        ))
        .await;
        let refused = &refused["result"];
        assert_eq!(refused["isError"], true);
        assert_eq!(refused["structuredContent"]["status"], "failed");
        assert_eq!(
            refused["structuredContent"]["reason"],
            ERR_REVIEW_UNAVAILABLE
        );
        let status = request(call(2, "session_status", json!({}))).await;
        let status = &status["result"]["structuredContent"];
        assert_eq!(status["state"], "ready");
        assert!(status["review_id"].is_null());
        let safe = request(call(3, "desktop_act", json!({"action":{"text":"safe"}}))).await;
        assert_eq!(safe["result"]["structuredContent"]["status"], "executed");
        assert_eq!(
            *io.applied.lock().unwrap(),
            [(1, Primitive::Text("safe".into()))]
        );
        if let Some(task) = task {
            server.cancellation_token().cancel();
            task.await.unwrap().unwrap();
        } else {
            control.stop().await.unwrap();
        }
    }
}

#[tokio::test]
async fn pointer_actions_map_a_point_in_the_observed_monitor_frame() {
    use deskdive::desktop::{CaptureRequest, DesktopBackend};
    // Issue #106: a primary monitor narrower than the virtual desktop.
    let display = |id: &str, x, width| MonitorInfo {
        id: id.into(),
        bounds: Rect {
            x,
            y: 0,
            width,
            height: 100,
        },
        scale_factor: 1.0,
        primary: x == 0,
        work_area: None,
    };
    let desktop = Arc::new(
        FakeDesktop::with_monitors(vec![display("A", 0, 200), display("B", 200, 300)]).unwrap(),
    );
    let io = Arc::new(Recorder::default());
    let control = io.start_with(desktop.clone(), io.io.clone()).await;
    let pointer = || async {
        let whole = desktop.observe(CaptureRequest::default()).await.unwrap();
        let point = whole.pointer.expect("pointer on the desktop").point;
        point.to_pixel(whole.bounds).unwrap()
    };
    let target = json!({"point":{"x":0.5,"y":0.5}});
    let observed = exchange(
        &control,
        &[call(1, "desktop_observe", json!({"monitor_id":"A"}))],
    )
    .await;
    assert!(observed[0]["result"].is_object(), "{observed:?}");
    let moved = exchange(
        &control,
        &[call(
            2,
            "desktop_act",
            json!({"action":{"move":{"target":target}}}),
        )],
    )
    .await;
    assert_eq!(
        moved[0]["result"]["structuredContent"]["status"], "executed",
        "{moved:?}"
    );
    let after_move = pointer().await;
    exchange(
        &control,
        &[call(3, "desktop_observe", json!({"monitor_id":"A"}))],
    )
    .await;
    let clicked = exchange(
        &control,
        &[call(
            4,
            "desktop_act",
            json!({"action":{"click":{"target":target,"button":"left","count":1}}}),
        )],
    )
    .await;
    let status = &clicked[0]["result"]["structuredContent"]["status"];
    assert!(status == "executed" || status == "verified", "{clicked:?}");
    let after_click = pointer().await;
    assert_eq!(after_click, (100, 50), "click maps on monitor A");
    assert_eq!(after_move, after_click, "move and click map the same point");
}

#[tokio::test]
async fn desktop_act_rejects_an_invalid_inspect_region_before_capturing() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = exchange(
        &control,
        &[call(
            1,
            "desktop_act",
            json!({"action":{"inspect":{"region":{"x":0,"y":0,"width":1920,"height":1080}}}}),
        )],
    )
    .await;
    assert_eq!(replies[0]["error"]["code"], -32602);
    {
        let trace = io.trace.lock().unwrap();
        assert!(
            !trace.contains(&"hide") && !trace.contains(&"observe"),
            "{trace:?}"
        );
    }
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
}

#[tokio::test]
async fn desktop_observe_region_is_forwarded_to_the_desktop_backend() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = exchange(
        &control,
        &[call(
            1,
            "desktop_observe",
            json!({"monitor_id":"right","region":{"x":0.25,"y":0.5,"width":0.5,"height":0.25}}),
        )],
    )
    .await;
    let meta: Value =
        serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(meta["envelope"]["observation_id"], 1);
    assert_eq!(meta["bounds"]["x"], 140);
    assert_eq!(meta["bounds"]["y"], 250);
    assert_eq!(meta["bounds"]["width"], 320);
    assert_eq!(meta["bounds"]["height"], 120);
    let requests = io.requests.lock().unwrap();
    let request = requests.last().unwrap();
    assert_eq!(request.monitor_id.as_deref(), Some("right"));
    assert_eq!(
        request.region,
        Some(deskdive::desktop::NormRect {
            x: 0.25,
            y: 0.5,
            width: 0.5,
            height: 0.25,
        })
    );
}

#[tokio::test]
async fn desktop_act_inspect_region_clamps_minor_overshoot() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = exchange(
        &control,
        &[call(
            1,
            "desktop_act",
            json!({"action":{"inspect":{"region":{"x":0.9,"y":0.0,"width":0.2,"height":0.2}}}}),
        )],
    )
    .await;
    assert_eq!(
        replies[0]["result"]["structuredContent"]["status"],
        "executed"
    );
    let request = io.requests.lock().unwrap().last().unwrap().clone();
    let region = request.region.unwrap();
    assert_eq!((region.x, region.y, region.height), (0.9, 0.0, 0.2));
    assert!((region.width - 0.1).abs() < 1e-12, "{region:?}");
}

#[tokio::test]
async fn desktop_observe_region_cache_keeps_bounds_and_clamps_minor_overshoot() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let region = json!({"x":0.25,"y":0.5,"width":0.5,"height":0.25});
    let replies = exchange(
        &control,
        &[
            call(1, "desktop_observe", json!({"region":region})),
            call(2, "desktop_observe", json!({"region":region,"since_observation_id":1})),
            call(
                3,
                "desktop_observe",
                json!({"region":{"x":0.25,"y":0.0,"width":0.5,"height":0.25},"since_observation_id":2}),
            ),
            call(
                4,
                "desktop_observe",
                json!({"region":{"x":0.9,"y":0.0,"width":0.2,"height":0.2}}),
            ),
        ],
    )
    .await;
    let first: Value =
        serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(first["bounds"]["x"], 140);
    assert_eq!(first["bounds"]["y"], 250);
    assert_eq!(
        replies[1]["result"]["structuredContent"]["status"],
        "unchanged"
    );
    assert_eq!(replies[2]["result"]["content"][1]["mimeType"], "image/jpeg");
    let clamped: Value =
        serde_json::from_str(replies[3]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(clamped["bounds"]["x"], 556);
    assert_eq!(clamped["bounds"]["width"], 64);
    assert!((clamped["region"]["width"].as_f64().unwrap() - 0.1).abs() < 1e-12);
}

#[tokio::test]
async fn desktop_observe_region_click_dispatches_inside_the_cropped_frame() {
    use deskdive::desktop::DesktopBackend;
    let display = |id: &str, x, width| MonitorInfo {
        id: id.into(),
        bounds: Rect {
            x,
            y: 0,
            width,
            height: 100,
        },
        scale_factor: 1.0,
        primary: x == 0,
        work_area: None,
    };
    let desktop = Arc::new(
        FakeDesktop::with_monitors(vec![display("A", 0, 200), display("B", 200, 300)]).unwrap(),
    );
    let io = Arc::new(Recorder::default());
    let control = io.start_with(desktop.clone(), io.io.clone()).await;
    let replies = exchange(
        &control,
        &[
            call(
                1,
                "desktop_observe",
                json!({"monitor_id":"A","region":{"x":0.25,"y":0.25,"width":0.5,"height":0.5}}),
            ),
            call(
                2,
                "desktop_act",
                json!({"action":{"click":{"target":{"point":{"x":0.5,"y":0.5}},"button":"left","count":1}}}),
            ),
        ],
    )
    .await;
    let meta: Value =
        serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let bounds: Rect = serde_json::from_value(meta["bounds"].clone()).unwrap();
    assert_eq!(
        bounds,
        Rect {
            x: 50,
            y: 25,
            width: 100,
            height: 50
        }
    );
    let status = replies[1]["result"]["structuredContent"]["status"]
        .as_str()
        .unwrap();
    assert!(status == "executed" || status == "verified", "{replies:?}");
    let whole = desktop.observe(Default::default()).await.unwrap();
    let actual = whole
        .pointer
        .expect("pointer on the desktop")
        .point
        .to_pixel(whole.bounds)
        .unwrap();
    let expected = deskdive::desktop::NormPoint { x: 0.5, y: 0.5 }
        .to_pixel(bounds)
        .unwrap();
    assert_eq!(actual, expected, "MCP click maps inside the region crop");
}
