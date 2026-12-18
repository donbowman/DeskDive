#[path = "control_support.rs"]
pub mod support;

use std::sync::Arc;

use base64::{Engine, engine::general_purpose::STANDARD};
use deskdive::{
    control::{ControlHandle, SessionState},
    desktop::{InputKind, Primitive},
    mcp::serve_rw,
    overlay::PillState,
    ui_copy::ERR_MCP_BLOCKED,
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

#[tokio::test]
async fn observe_returns_a_png_and_an_envelope_that_fences_act_and_annotate() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = exchange(&control, &[call(1, "desktop_observe", json!({}))]).await;
    let result = &replies[0]["result"];
    assert!(result.get("structuredContent").is_none());
    assert_eq!(result["content"][1]["mimeType"], "image/png");
    let png = STANDARD
        .decode(result["content"][1]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        image::load_from_memory(&png)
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
async fn physical_pause_and_emergency_lock_reject_desktop_tools_until_explicit_resume() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let act = json!({"action":{"text":"example"}});
    exchange(&control, &[call(1, "desktop_act", act.clone())]).await;
    io.physical(InputKind::Motion { dx: 8., dy: 0. });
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
            call(9, "desktop_act", act),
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
    assert_eq!(replies[6]["result"]["structuredContent"]["state"], "ready");
    assert_eq!(
        replies[7]["result"]["structuredContent"]["status"],
        "executed"
    );
    assert_eq!(io.applied.lock().unwrap().len(), 2);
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
    control.confirm_review(review_id).await.unwrap();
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
                json!({"region":{"x":0.9,"y":0,"width":0.2,"height":0.1}}),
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
async fn desktop_act_save_screenshot_writes_to_configured_directory() {
    let dir = tempfile::tempdir().unwrap();
    let io = Arc::new(Harness::default());
    let mut cfg = support::config();
    cfg.screenshot_dir = Some(dir.path().to_path_buf());
    let control = io.start_with_config(cfg).await;
    let replies = exchange(
        &control,
        &[call(
            1,
            "desktop_act",
            json!({"action":{"save_screenshot":{"filename":"guide.png","region":{"x":0.25,"y":0.25,"width":0.5,"height":0.5}}}}),
        )],
    )
    .await;
    let structured = &replies[0]["result"]["structuredContent"];
    assert_eq!(structured["status"], "executed");
    assert!(
        structured["message"]
            .as_str()
            .unwrap()
            .contains("guide.png")
    );
    let saved = image::open(dir.path().join("guide.png")).unwrap();
    assert_eq!((saved.width(), saved.height()), (32, 24));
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
            json!({"action":{"inspect":{"region":{"x":0.9,"y":0,"width":0.2,"height":0.1}}}}),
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
