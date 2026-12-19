//! One gateway with `/speech`, `/brain`, `/motor` and `/verify` under the profile
//! endpoint. Each HTTP POST or WebSocket message carries
//! `{session_id, generation_id, model, input}`. Brain requests include the
//! active `tools` on each POST or the first message of a WebSocket stream.
//! Responses are typed JSON events. HTTP streams text and audio as they
//! arrive. Tool updates are staged until a turn boundary or response end.
//! A WebSocket frame holds one event or an atomic array of calls.
//! WS clients half-close with input.type = "end", servers send "end" or close.
//! Verify returns a single serialized Verdict. PCM arrays use signed mono i16,
//! 16 kHz up and 24 kHz down. Images are base64 JPEGs with source geometry.

use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
};

use futures::{StreamExt, TryStreamExt, future::BoxFuture, stream};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{
    Brain, BrainEvent, BrainInput, Check, Ctx, Input, ModelBundle, ModelCapabilities, ModelError,
    Motor, MotorEvent, MotorGoal, MotorStatus, NoopDecider, OsPredicate, Output, Pcm,
    ProfileConfig, Speech, SpeechEvent, Verdict, Verify,
    brain::{
        MotorMode, Usage, UsageMeter,
        history::{declarations_for_mode, guide_tool},
        media::{jpeg, tool_result},
        tools::{feedback, gateway_update, valid_point},
        transport::{Recovery, Transport, invalid_response, output, receive, send},
    },
    exchange::{
        bounded::{BoundedWire, Reports},
        usage::Billing,
    },
};
use crate::{
    control::{Action, Envelope, ExecutionMode, Update},
    desktop::{Observation, Rect},
};

#[derive(Default)]
struct Corrections {
    pending: VecDeque<Value>,
    recovery: Recovery,
    pending_retry: Option<Result<(), ModelError>>,
    suppress_next_finished: bool,
}

impl Corrections {
    fn before_send(&mut self, ctx: &Ctx, usage: &UsageMeter) -> Result<(), ModelError> {
        // Report exhaustion after delivering controls, before sending any feedback.
        let retry = self.pending_retry.take().transpose()?;
        ctx.check_budget()?;
        // A rejected batch can have several results, but only one retry.
        if retry.is_some() {
            usage.record_retry();
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct Gateway {
    motor: MotorMode,
    blocks: bool,
    billing: Billing,
    verify_roi: Option<Rect>,
    transport: Transport,
    model: Option<String>,
    image_limit: Option<u32>,
    usage: UsageMeter,
}

/// All four trait objects share one authenticated client.
pub fn build(profile: &ProfileConfig, api_key: Option<&str>) -> Result<ModelBundle, ModelError> {
    let gateway = Gateway::new(profile, api_key, Billing::default(), None)?;
    Ok(ModelBundle {
        speech: gateway.clone(),
        brain: gateway.clone(),
        decider: Arc::new(NoopDecider),
        motor: gateway.clone(),
        verify: gateway,
        capabilities: ModelCapabilities {
            speech_input: true,
            brain_audio_input: true,
            brain_audio_output: true,
            brain_video: true,
            continuous_motor: true,
            visual_verification: true,
        },
    })
}

impl Gateway {
    pub(super) fn new(
        profile: &ProfileConfig,
        api_key: Option<&str>,
        billing: Billing,
        image_limit: Option<u32>,
    ) -> Result<Arc<Self>, ModelError> {
        let endpoint = profile
            .endpoint
            .as_deref()
            .ok_or_else(|| ModelError::Config("The aggregate profile needs an endpoint".into()))?;
        let key = api_key
            .filter(|k| !k.trim().is_empty())
            .ok_or_else(|| ModelError::Config("The aggregate profile needs an API key".into()))?;
        Ok(Arc::new(Gateway {
            motor: MotorMode::Unspecified,
            blocks: false,
            billing,
            verify_roi: None,
            transport: Transport::new(endpoint, Some(key), "authorization")?,
            model: profile.model.clone(),
            image_limit,
            usage: UsageMeter::default(),
        }))
    }

    pub(super) fn brain(&self, motor: MotorMode, blocks: bool) -> Arc<dyn Brain> {
        Arc::new(Self {
            motor,
            blocks,
            ..self.clone()
        })
    }

    pub(super) fn with_verify_roi(&self, verify_roi: Option<Rect>) -> Arc<Self> {
        Arc::new(Self {
            verify_roi,
            ..self.clone()
        })
    }

    fn exchange<T: Send + 'static, Batch>(
        &self,
        ctx: Ctx,
        path: &'static str,
        mut inputs: Input<Result<Value, ModelError>>,
        decode: impl Fn(&Ctx, Value, &mut Corrections) -> Result<Batch, ModelError>
        + Send
        + Sync
        + 'static,
    ) -> Output<T>
    where
        Batch: IntoIterator<Item = T>,
        Batch::IntoIter: Send,
    {
        let client = self.clone();
        output(ctx.clone(), move |events| async move {
            let mut declarations = (path == "/brain").then(|| {
                Value::Array(declarations_for_mode(
                    client.motor,
                    ctx.execution_mode,
                    client.blocks,
                ))
            });
            let mut request = |input: Value| {
                if path == "/brain" && input["type"] == "observation" {
                    client.usage.record_image();
                }
                let mut message = json!({
                    "session_id": ctx.session_id, "generation_id":ctx.generation_id,
                    "model":client.model, "input":input
                });
                let tools = if client.transport.websocket() {
                    declarations.take()
                } else {
                    declarations.clone()
                };
                if let Some(tools) = tools {
                    message["tools"] = tools;
                }
                message
            };
            // A brain "finished" closes one turn. The gateway can still have
            // more turns queued after the client has finished sending input.
            let mut corrections = Corrections::default();
            let meter = (path == "/brain").then_some(&client.usage);
            let deliver =
                async |value: Value, corrections: &mut Corrections| -> Result<bool, ModelError> {
                    if value["type"] == "end" {
                        return Ok(true);
                    }
                    let finished = path == "/motor" && value["type"] == "finished";
                    // Decode the complete response before handing off even the first call.
                    let batch = decode(&ctx, value, corrections)?;
                    for event in batch {
                        events.emit(event).await?;
                    }
                    Ok(finished)
                };
            if !client.transport.websocket() {
                loop {
                    let input = match corrections.pending.pop_front() {
                        Some(feedback) => feedback,
                        None => match inputs.try_next().await? {
                            Some(input) => input,
                            None => return Ok(()),
                        },
                    };
                    if path == "/brain" {
                        corrections.before_send(&ctx, &client.usage)?;
                    }
                    let mut records =
                        BoundedWire::start(&ctx, &client.billing, Reports::Gateway(meter), || {
                            client.transport.post(path).json(&request(input))
                        })
                        .await
                        .map_err(|e| e.error)?;
                    let mut updates = Vec::new();
                    let mut rejected = false;
                    'records: while let Some(mut value) =
                        records.next().await.map_err(|e| e.error)?
                    {
                        if rejected {
                            // The rest of this turn can still stop or withdraw earlier work.
                            let items = match value {
                                Value::Array(items) => items,
                                item => vec![item],
                            };
                            for item in items {
                                match item["type"].as_str() {
                                    Some("finished" | "end") => break 'records,
                                    Some("interrupted" | "tool_withdrawn") => {}
                                    Some("update") if emergency(&item["update"]) => {}
                                    _ => continue,
                                }
                                deliver(item, &mut corrections).await?;
                            }
                            continue;
                        }
                        if path == "/brain" {
                            if let Value::Array(items) = &mut value
                                && !updates.is_empty()
                            {
                                if items.is_empty() {
                                    return Err(invalid_response());
                                }
                                // The explicit batch closes the preceding run of single calls.
                                updates.append(items);
                                *items = std::mem::take(&mut updates);
                            }
                            match value["type"].as_str() {
                                Some("update") if !emergency(&value["update"]) => {
                                    updates.push(value);
                                    continue;
                                }
                                Some("interrupted") => updates.clear(),
                                // Flush earlier calls before a control, even on an open stream.
                                Some("update" | "tool_withdrawn" | "finished" | "end")
                                    if !updates.is_empty() =>
                                {
                                    deliver(
                                        Value::Array(std::mem::take(&mut updates)),
                                        &mut corrections,
                                    )
                                    .await?;
                                    // Never suppress a stop, cancellation or withdrawal.
                                    if !corrections.pending.is_empty()
                                        && matches!(
                                            value["type"].as_str(),
                                            Some("finished" | "end")
                                        )
                                    {
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                        if deliver(value, &mut corrections).await? {
                            return Ok(());
                        }
                        if !corrections.pending.is_empty() {
                            rejected = true;
                            updates.clear();
                        }
                    }
                    if !updates.is_empty() {
                        deliver(Value::Array(updates), &mut corrections).await?;
                    }
                }
            }

            let mut socket = client.transport.connect(path).await?;
            let mut sending = true;
            loop {
                tokio::select! {
                    input = inputs.try_next(), if sending => {
                        let input = input?.unwrap_or_else(|| {
                            sending = false;
                            json!({"type":"end"})
                        });
                        if input["type"] != "end" {
                            client.billing.reserve()?;
                            ctx.check_budget()?;
                        }
                        send(&mut socket, request(input)).await?;
                    }
                    message = receive(&mut socket) => {
                        let Some(value) = message? else {return Ok(())};
                        client.billing.gateway_usage(meter,&value);
                        if deliver(value, &mut corrections).await? { return Ok(()); }
                        // A rejected Live batch can have a separate turn marker.
                        if !corrections.pending.is_empty() {
                            corrections.suppress_next_finished = true;
                        }
                        while let Some(feedback) = corrections.pending.pop_front() {
                            corrections.before_send(&ctx, &client.usage)?;
                            client.billing.reserve()?;
                            send(&mut socket, request(feedback)).await?;
                        }
                    }
                }
            }
        })
    }
}

// Only decide when to flush here. The decoder still validates the full update.
fn emergency(update: &Value) -> bool {
    update.get("cancelled").is_some() || update["ready"] == "stop"
}

fn read<T: DeserializeOwned>(value: Value) -> Result<T, ModelError> {
    serde_json::from_value(value).map_err(|_| invalid_response())
}

async fn observation(o: Observation, image_limit: Option<u32>) -> Result<Value, ModelError> {
    let image = jpeg(o.frame, image_limit.unwrap_or(u32::MAX)).await?;
    Ok(json!({
        "observation_id":o.observation_id, "bounds":o.bounds, "monitors":o.monitors,
        "active_window":o.active_window, "pointer":o.pointer, "jpeg":image
    }))
}

impl Speech for Gateway {
    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        let inputs = pcm.map(|pcm| Ok(json!({"type":"audio","pcm":pcm}))).boxed();
        self.exchange(ctx, "/speech", inputs, |_, mut value, _| {
            Ok([match value["type"].as_str() {
                Some("partial") => SpeechEvent::Partial(read(value["text"].take())?),
                Some("final") => SpeechEvent::Final(read(value["text"].take())?),
                Some("audio") => SpeechEvent::Audio(read(value["pcm"].take())?),
                Some("speech_started") => SpeechEvent::SpeechStarted,
                Some("speech_ended") => SpeechEvent::SpeechEnded,
                _ => return Err(invalid_response()),
            }])
        })
    }
}

impl Brain for Gateway {
    fn usage(&self) -> Usage {
        self.usage.snapshot()
    }

    fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        let image_limit = self.image_limit;
        let inputs = input.then(move |input| async move {
            Ok(match input {
                BrainInput::FlushEpoch { .. } | BrainInput::RotateEpoch(_) => return Err(invalid_response()),
                BrainInput::Text(text) => json!({"type":"text","text":text}),
                BrainInput::Audio(pcm) => json!({"type":"audio","pcm":pcm}),
                BrainInput::Observation {observation:o, scene_revision} => json!({
                    "type":"observation","observation":observation(o, image_limit).await?,"scene_revision":scene_revision
                }),
                BrainInput::ToolResult{command_id,result} => response(command_id, tool_result(result)),
            })
        }).boxed();
        let motor = self.motor;
        let blocks = self.blocks;
        self.exchange(ctx, "/brain", inputs, move |ctx, value, corrections| {
            brain_batch(ctx, motor, blocks, value, corrections)
        })
    }
}

fn response(command_id: String, result: Value) -> Value {
    json!({"type":"tool_result","command_id":command_id,"result":result})
}

// A gateway wraps tools in externally tagged actions. Stop remains an
// emergency control, even when it is absent from the declared tools.
fn guide_allows(update: &Value) -> bool {
    match &update["ready"] {
        Value::Object(action) => action.keys().all(|name| guide_tool(name)),
        Value::String(name) => name == "stop" || guide_tool(name),
        _ => update.get("semantic_action").is_none() && update.get("block").is_none(),
    }
}

fn brain_batch(
    ctx: &Ctx,
    motor: MotorMode,
    blocks: bool,
    value: Value,
    corrections: &mut Corrections,
) -> Result<Vec<BrainEvent>, ModelError> {
    let batch = match value {
        Value::Array(events) if events.is_empty() => return Err(invalid_response()),
        Value::Array(events) => events,
        event => vec![event],
    };
    let mut commands = HashSet::new();
    let mut staged = Vec::with_capacity(batch.len());
    let mut calls = Vec::new();
    for mut value in batch {
        if corrections.suppress_next_finished {
            if value["type"] == "finished" {
                corrections.suppress_next_finished = false;
                continue;
            }
            if value["type"] != "tool_withdrawn" {
                corrections.suppress_next_finished = false;
            }
        }
        let event = match value["type"].as_str() {
            Some("text_delta") => BrainEvent::TextDelta(read(value["text"].take())?),
            Some("audio") => BrainEvent::Audio(read(value["pcm"].take())?),
            Some("interrupted") => BrainEvent::Interrupted,
            Some("tool_withdrawn") => BrainEvent::ToolWithdrawn {
                command_id: read(value["command_id"].take())?,
                turn_id: read(value["turn_id"].take())?,
            },
            Some("finished") => BrainEvent::Finished,
            Some("update") => {
                let envelope: Envelope = read(value["envelope"].take())?;
                if envelope.session_id != ctx.session_id
                    || envelope.generation_id != ctx.generation_id
                {
                    return Err(ModelError::Protocol("Mismatched gateway generation".into()));
                }
                let update = value["update"].take();
                let guide = ctx.execution_mode == ExecutionMode::Guide && !guide_allows(&update);
                let restricted = guide || (!blocks && update.get("block").is_some());
                let result = if restricted {
                    let reason = if guide {
                        "Guide permits inspection and annotations only"
                    } else {
                        "Action blocks are disabled"
                    };
                    Err(ModelError::Protocol(reason.into()).into())
                } else {
                    gateway_update(motor, update)
                };
                if !matches!(
                    result,
                    Ok(Update::Begin(_) | Update::Delta(_) | Update::Cancelled(_))
                ) {
                    let id = &envelope.command_id;
                    if id.trim().is_empty() || !commands.insert(id.clone()) {
                        return Err(ModelError::Protocol(
                            "Missing or duplicate gateway tool id".into(),
                        ));
                    }
                    if let Err(failure) = result {
                        if !restricted && !failure.is_target_mismatch() {
                            return Err(failure.error);
                        }
                        calls.push((envelope.command_id, Err(failure)));
                        continue;
                    }
                    if !matches!(result, Ok(Update::Ready(Action::Stop))) {
                        calls.push((id.clone(), Ok(())));
                    }
                }
                BrainEvent::Update {
                    envelope,
                    update: result.map_err(|failure| failure.error)?,
                }
            }
            _ => return Err(invalid_response()),
        };
        staged.push(event);
    }
    if calls.iter().any(|(_, result)| result.is_err()) {
        // Only ordinary calls are rejected as a batch.
        let mut rejection = None;
        for (id, result) in calls {
            corrections
                .pending
                .push_back(response(id, feedback(&result)));
            if let Err(failure) = result {
                rejection = Some(failure.error);
            }
        }
        corrections.pending_retry = Some(corrections.recovery.retry(rejection.unwrap()));
        // Validated controls may still need to stop work from an earlier turn.
        staged.retain(|event| {
            matches!(
                event,
                BrainEvent::ToolWithdrawn { .. }
                    | BrainEvent::Interrupted
                    | BrainEvent::Update {
                        update: Update::Ready(Action::Stop) | Update::Cancelled(_),
                        ..
                    }
            )
        });
        return Ok(staged);
    }
    // A corrected turn can end with a text answer instead of a tool call.
    if !calls.is_empty()
        || staged
            .iter()
            .any(|event| matches!(event, BrainEvent::Finished | BrainEvent::Interrupted))
    {
        corrections.recovery = Recovery::default();
    }
    Ok(staged)
}

impl Motor for Gateway {
    fn run(
        &self,
        ctx: Ctx,
        goal: MotorGoal,
        observations: Input<Observation>,
    ) -> Output<MotorEvent> {
        let image_limit = self.image_limit;
        let inputs =
            observations
                .then(move |o| {
                    let goal = goal.clone();
                    async move {
                        Ok(json!({"goal":goal,"observation":observation(o, image_limit).await?}))
                    }
                })
                .boxed();
        self.exchange(ctx, "/motor", inputs, |_, mut value, _| {
            let event = match value["type"].as_str() {
                Some("target") => MotorEvent::Target {
                    observation_id: read(value["observation_id"].take())?,
                    point: read(value["point"].take())?,
                    bounds: read(value["bounds"].take())?,
                },
                Some("samples") => MotorEvent::Samples {
                    observation_id: read(value["observation_id"].take())?,
                    timed_pointer_states: read(value["timed_pointer_states"].take())?,
                },
                Some("finished") => MotorEvent::Finished {
                    status: match value["status"].as_str() {
                        Some("completed") => MotorStatus::Completed,
                        Some("cancelled") => MotorStatus::Cancelled,
                        Some("target_not_found") => MotorStatus::TargetNotFound,
                        _ => return Err(invalid_response()),
                    },
                },
                _ => return Err(invalid_response()),
            };
            match &event {
                MotorEvent::Target { point, .. } if !valid_point(*point) => {
                    return Err(invalid_response());
                }
                MotorEvent::Samples {
                    timed_pointer_states,
                    ..
                } if timed_pointer_states
                    .iter()
                    .any(|s| !valid_point(s.state.point)) =>
                {
                    return Err(invalid_response());
                }
                _ => {}
            }
            Ok([event])
        })
    }
}

impl Verify for Gateway {
    fn assess(&self, ctx: Ctx, check: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
        let client = self.clone();
        let roi = self.verify_roi;
        let image_limit = self.image_limit;
        Box::pin(async move {
            if roi.is_some() || check.target_roi.is_some() {
                let local = super::motor::cancellable(&ctx, async {
                    Ok(super::verify::evaluate(&check, roi))
                })
                .await?;
                if !matches!(local, Verdict::Uncertain { .. }) {
                    return Ok(local);
                }
            }
            let inputs = stream::once(async move {
                let mut input = json!({
                    "before": observation(check.before, image_limit).await?,
                    "after": observation(check.after, image_limit).await?,
                    "expected_effect": check.expected_effect,
                    "stop_condition": check.stop_condition
                });
                if let Some(roi) = roi.or(check.target_roi) {
                    input["target_roi"] = json!(roi);
                }
                match check.predicate {
                    Some(OsPredicate::FocusChanged) => {
                        input["predicate"] = json!({"type":"focus_changed"})
                    }
                    Some(OsPredicate::WindowTitleContains(text)) => {
                        input["predicate"] = json!({"type":"window_title_contains", "text":text});
                    }
                    Some(OsPredicate::ClipboardMatches { .. }) | None => {}
                }
                Ok(input)
            })
            .boxed();
            let mut responses = client.exchange(ctx, "/verify", inputs, |_, v, _| Ok([read(v)?]));
            responses.try_next().await?.ok_or_else(invalid_response)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::SinkExt;
    use std::time::Duration;
    use tokio::{net::TcpListener, time::Instant};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    async fn grounded_gateway(mode: ExecutionMode) -> (TcpListener, Ctx, Arc<dyn Brain>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut profile: ProfileConfig = toml::from_str("adapter='aggregate'").unwrap();
        profile.endpoint = Some(format!("ws://{}", listener.local_addr().unwrap()));
        let brain = Gateway::new(&profile, Some("test"), Billing::default(), None)
            .unwrap()
            .brain(MotorMode::Grounded, false);
        let ctx = Ctx {
            budget: None,
            execution_mode: mode,
            command_origin: None,
            memory: Default::default(),
            session_id: "test".into(),
            generation_id: 7,
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation_token: Default::default(),
        };
        (listener, ctx, brain)
    }

    async fn grounded_stream(
        mode: ExecutionMode,
    ) -> (TcpListener, Output<BrainEvent>, Arc<dyn Brain>) {
        let (listener, ctx, brain) = grounded_gateway(mode).await;
        let input = stream::iter([BrainInput::Text("find save".into())])
            .chain(stream::pending())
            .boxed();
        (listener, brain.open(ctx, input), brain)
    }

    #[tokio::test]
    async fn websocket_budget_blocks_new_brain_input_but_allows_end() {
        for end in [false, true] {
            let (listener, mut ctx, brain) = grounded_gateway(ExecutionMode::Standard).await;
            ctx.budget = Some(crate::models::BudgetGuard::new(|| true));
            let input = (!end).then(|| BrainInput::Text("paid".into()));
            let events = brain.open(ctx, stream::iter(input).boxed());
            let server = async {
                let mut ws = accept_async(listener.accept().await.unwrap().0)
                    .await
                    .unwrap();
                if end {
                    let frame = ws.next().await.unwrap().unwrap();
                    let request: Value = serde_json::from_slice(&frame.into_data()).unwrap();
                    assert_eq!(request["input"]["type"], "end");
                    ws.send(Message::text(r#"{"type":"end"}"#)).await.unwrap();
                } else {
                    assert!(!matches!(ws.next().await, Some(Ok(frame)) if frame.is_text()));
                }
            };
            let (result, ()) = tokio::join!(events.try_collect::<Vec<_>>(), server);
            if end {
                assert!(result.unwrap().is_empty());
            } else {
                assert!(
                    matches!(result, Err(ModelError::Unavailable(reason)) if reason == "Session spending limit reached")
                );
            }
        }
    }

    #[tokio::test]
    async fn grounded_gateway_declares_only_inspection_and_canvas_in_guide() {
        for mode in [ExecutionMode::Guide, ExecutionMode::Standard] {
            let (listener, events, _) = grounded_stream(mode).await;
            let server = async {
                let mut ws = accept_async(listener.accept().await.unwrap().0)
                    .await
                    .unwrap();
                let frame = ws.next().await.unwrap().unwrap();
                let request: Value = serde_json::from_slice(&frame.into_data()).unwrap();
                ws.send(Message::text(r#"{"type":"end"}"#)).await.unwrap();
                request
            };
            let (result, request) = tokio::join!(events.try_collect::<Vec<_>>(), server);
            assert!(result.unwrap().is_empty());
            let tools = request["tools"]
                .as_array()
                .expect("gateway tool declarations");
            let names: HashSet<_> = tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect();
            if mode == ExecutionMode::Guide {
                assert_eq!(
                    names,
                    HashSet::from([
                        "inspect", "circle", "box", "arrow", "label", "annotate", "clear"
                    ])
                );
            } else {
                assert!(names.contains("click") && names.contains("drag"));
            }
            let inspect = tools.iter().find(|tool| tool["name"] == "inspect").unwrap();
            let target = &inspect["parameters"]["properties"]["target"];
            assert_eq!(target["required"], json!(["query"]));
            assert!(target["properties"].get("point").is_none());
            assert_eq!(target["additionalProperties"], false);
        }
    }

    fn update(id: u64, body: Value) -> Value {
        json!({
            "type":"update",
            "envelope":{"session_id":"test", "generation_id":7, "seq":id,
                "command_id": format!("tool-{id}"), "scene_revision":0},
            "update":body
        })
    }

    #[tokio::test]
    async fn guide_rejects_mutating_batches_and_accepts_a_corrected_annotation() {
        let (listener, mut events, _) = grounded_stream(ExecutionMode::Guide).await;
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            ws.next().await.unwrap().unwrap();
            let inspect = update(1, json!({"ready":{"inspect":{"target":{"query":"Save"}}}}));
            let click = update(
                2,
                json!({"ready":{"click":{"target":{"query":"Save"},"button":"left","count":1}}}),
            );
            let launch = update(
                3,
                json!({"semantic_action":{"intent":"launch_app","target":"Notes","expected_effect":"opened"}}),
            );
            let annotation = update(4, json!({"ready":"clear"}));
            for (batch, statuses) in [
                (json!([inspect, click]), &["skipped", "failed"][..]),
                (launch, &["failed"][..]),
            ] {
                ws.send(Message::text(batch.to_string())).await.unwrap();
                for &status in statuses {
                    let frame = ws.next().await.unwrap().unwrap();
                    let feedback: Value = serde_json::from_slice(&frame.into_data()).unwrap();
                    let result = &feedback["input"]["result"];
                    assert_eq!(result["status"], status);
                    if status == "failed" {
                        assert!(result["error"].as_str().unwrap().contains("Guide"));
                    }
                }
            }
            ws.send(Message::text(annotation.to_string()))
                .await
                .unwrap();
            ws.send(Message::text(r#"{"type":"end"}"#)).await.unwrap();
        };
        let client = async {
            let event = events.try_next().await.unwrap().unwrap();
            assert!(
                matches!(&event, BrainEvent::Update {envelope, ..} if envelope.command_id == "tool-4"),
                "{event:?}"
            );
            assert!(events.try_next().await.unwrap().is_none());
        };
        tokio::join!(client, server);
    }

    #[tokio::test]
    async fn rejected_call_keeps_interruption_and_emergency_controls_without_skipping_stop() {
        let (listener, events, _) = grounded_stream(ExecutionMode::Standard).await;
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            ws.next().await.unwrap().unwrap();
            let stop = update(1, json!({"ready":"stop"}));
            let bad = update(
                2,
                json!({"ready":{"move":{"target":{"point":{"x":0.5,"y":0.5}}}}}),
            );
            let cancel = update(3, json!({"cancelled":"abort"}));
            let batch = json!([stop, bad, {"type":"interrupted"}, cancel, {"type":"finished"}]);
            ws.send(Message::text(batch.to_string())).await.unwrap();
            let frame = ws.next().await.unwrap().unwrap();
            let feedback: Value = serde_json::from_slice(&frame.into_data()).unwrap();
            assert_eq!(feedback["input"]["command_id"], "tool-2");
            assert_eq!(feedback["input"]["result"]["code"], "TARGET_MODE_MISMATCH");
            ws.send(Message::text(r#"{"type":"end"}"#)).await.unwrap();
        };
        let (events, ()) = tokio::join!(events.try_collect::<Vec<_>>(), server);
        let events = events.unwrap();
        assert!(
            matches!(events.as_slice(), [
                BrainEvent::Update { update: Update::Ready(Action::Stop), .. },
                BrainEvent::Interrupted,
                BrainEvent::Update { update: Update::Cancelled(reason), .. }
            ] if reason == "abort"),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn grounded_rejection_does_not_swallow_a_prior_turn_withdrawal() {
        let (listener, events, _) = grounded_stream(ExecutionMode::Standard).await;
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            ws.next().await.unwrap().unwrap();
            let bad = update(
                1,
                json!({"ready":{"inspect":{"target":{"query":"Save","point":{"x":0.5,"y":0.5}}}}}),
            );
            let withdrawal = json!({"type":"tool_withdrawn","command_id":"prior","turn_id":3});
            ws.send(Message::text(json!([bad, withdrawal]).to_string()))
                .await
                .unwrap();
            let frame = ws.next().await.unwrap().unwrap();
            let feedback: Value = serde_json::from_slice(&frame.into_data()).unwrap();
            assert_eq!(feedback["input"]["result"]["code"], "TARGET_MODE_MISMATCH");
            ws.send(Message::text(r#"{"type":"finished"}"#))
                .await
                .unwrap();
            ws.send(Message::text(r#"{"type":"end"}"#)).await.unwrap();
        };
        let (events, ()) = tokio::join!(events.try_collect::<Vec<_>>(), server);
        assert_eq!(
            events.unwrap(),
            [BrainEvent::ToolWithdrawn {
                command_id: "prior".into(),
                turn_id: 3
            }]
        );
    }

    #[tokio::test]
    async fn gateway_counts_usage_and_one_retry_per_rejected_batch() {
        let (listener, events, brain) = grounded_stream(ExecutionMode::Standard).await;
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            ws.next().await.unwrap().unwrap();
            let skipped = update(1, json!({"ready":"clear"}));
            let mut bad = update(
                2,
                json!({"ready":{"move":{"target":{"point":{"x":0.5,"y":0.5}}}}}),
            );
            bad["usage"] = json!({"input_tokens":18,"cached_input_tokens":4});
            ws.send(Message::text(json!([skipped, bad]).to_string()))
                .await
                .unwrap();
            for _ in 0..2 {
                ws.next().await.unwrap().unwrap();
            }
            for event in [
                json!({"type":"finished","usage":{"output_tokens":3}}),
                json!({"type":"text_delta","text":"Done","usage":{"input_tokens":12}}),
                json!({"type":"end","usage":{"output_tokens":2}}),
            ] {
                ws.send(Message::text(event.to_string())).await.unwrap();
            }
        };
        let (events, ()) = tokio::join!(events.try_collect::<Vec<_>>(), server);
        assert_eq!(events.unwrap(), [BrainEvent::TextDelta("Done".into())]);
        let usage = brain.usage();
        assert_eq!(usage.input_tokens, 30);
        assert_eq!(usage.cached_input_tokens, 4);
        assert_eq!(usage.output_tokens, 5);
        assert_eq!(usage.retries, 1);
    }

    #[tokio::test]
    async fn a_text_only_correction_renews_grounded_retries_for_the_next_turn() {
        let (listener, events, _) = grounded_stream(ExecutionMode::Standard).await;
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            ws.next().await.unwrap().unwrap();
            let bad = |id| {
                update(
                    id,
                    json!({"ready":{"move":{"target":{"point":{"x":0.5,"y":0.5}}}}}),
                )
            };
            for event in [
                bad(1),
                bad(2),
                json!({"type":"text_delta","text":"Save is hidden"}),
                json!({"type":"finished"}),
                bad(3),
                update(4, json!({"ready":{"move":{"target":{"query":"Save"}}}})),
                json!({"type":"end"}),
            ] {
                ws.send(Message::text(event.to_string())).await.unwrap();
            }
            ws
        };
        let (events, _socket) = tokio::join!(events.try_collect::<Vec<_>>(), server);
        assert!(matches!(events.unwrap().as_slice(), [
            BrainEvent::TextDelta(_),
            BrainEvent::Finished,
            BrainEvent::Update {envelope, ..}
        ] if envelope.command_id == "tool-4"));
    }

    #[test]
    fn gateway_requires_an_endpoint_and_an_external_credential() {
        let mut profile: ProfileConfig = toml::from_str("adapter='aggregate'").unwrap();
        assert!(matches!(
            build(&profile, Some("test")),
            Err(ModelError::Config(_))
        ));
        profile.endpoint = Some("https://gateway.example.test/v1".into());
        assert!(matches!(build(&profile, None), Err(ModelError::Config(_))));
        let error = build(&profile, Some("invalid\nprivate-value"))
            .err()
            .unwrap();
        assert!(!format!("{error:?}").contains("private-value"));
    }
}
