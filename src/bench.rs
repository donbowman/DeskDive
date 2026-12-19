//! Latencies are monotonic wall time in milliseconds. Skips have no timing
//! and failure counts never depend on whether a duration could be measured.
//! Grounding accuracy includes explicit misses. Transport and protocol errors
//! count as failures but have no scorable prediction. For verification, a
//! successful call and the verdict it returned are counted separately.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures::{StreamExt, stream};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use thiserror::Error;

use crate::control::{Action, Envelope, GrantOwner, SessionState, Update};
use crate::desktop::{CaptureRequest, DesktopBackend, DesktopError, NormPoint, Observation};
use crate::host::{Assessment, Host, HostError, IpcHost, LocalHost, SubmissionOutcome};
use crate::models::{
    Brain, BrainEvent, BrainInput, Check, Ctx, Input, ModelBundle, ModelError, Motor, MotorEvent,
    MotorGoal, MotorStatus, OsPredicate, Target, Verdict, Verify,
    motor::{cancellable, telemetry},
    verify,
};

#[derive(Debug, Error)]
pub enum BenchError {
    #[error("Benchmarks are unavailable")]
    Unavailable,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Csv(#[from] csv::Error),
    #[error(transparent)]
    Desktop(#[from] DesktopError),
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error(transparent)]
    Host(#[from] HostError),
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Passed,
    Failed,
    Skipped,
}

#[derive(Serialize)]
struct Sample {
    metric: &'static str,
    profile: String,
    status: Status,
    latency_ms: Option<f64>,
    observation_id: Option<u64>,
    error_px: Option<f64>,
    cache: Option<&'static str>,
    #[serde(flatten)]
    details: Value,
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.
}

impl Sample {
    fn timed(metric: &'static str, elapsed: Duration) -> Self {
        Self {
            metric,
            profile: String::new(),
            status: Status::Passed,
            latency_ms: Some(ms(elapsed)),
            observation_id: None,
            error_px: None,
            cache: None,
            details: json!({}),
        }
    }

    fn skipped(metric: &'static str, reason: &str) -> Self {
        Self {
            metric,
            profile: String::new(),
            status: Status::Skipped,
            latency_ms: None,
            observation_id: None,
            error_px: None,
            cache: None,
            details: json!({"reason":reason}),
        }
    }

    fn error(metric: &'static str, error: ModelError, elapsed: Duration) -> Self {
        let category = match error {
            ModelError::Unavailable(_) => return Self::skipped(metric, "Model unavailable"),
            ModelError::Config(_) | ModelError::MissingEnv { .. } => "configuration",
            ModelError::Transport(_) => "transport",
            ModelError::Protocol(_) => "protocol",
            ModelError::DeadlineExceeded => "deadline",
            ModelError::Cancelled => "cancelled",
        };
        let mut sample = Self::skipped(metric, category);
        sample.status = Status::Failed;
        sample.details["attempt_ms"] = json!(ms(elapsed));
        sample
    }
}

#[derive(Serialize)]
struct Summary<'a> {
    metric: &'a str,
    profile: &'a str,
    cache: Option<&'a str>,
    count: usize,
    passed: usize,
    failed: usize,
    skipped: usize,
    p50_ms: Option<f64>,
    p95_ms: Option<f64>,
    server_p50_ms: Option<f64>,
    server_p95_ms: Option<f64>,
    mean_error_px: Option<f64>,
    accuracy: Option<f64>,
    confirmed: usize,
    contradicted: usize,
    uncertain: usize,
}

fn percentiles(mut values: Vec<f64>) -> (Option<f64>, Option<f64>) {
    values.sort_by(f64::total_cmp);
    // Nearest rank always returns an observed value.
    let rank = |p: usize| {
        let rank = (values.len() * p).div_ceil(100);
        rank.checked_sub(1).map(|i| values[i])
    };
    (rank(50), rank(95))
}

fn summarize(samples: &[Sample]) -> Vec<Summary<'_>> {
    let mut groups = BTreeMap::new();
    for sample in samples {
        groups
            .entry((sample.metric, sample.profile.as_str(), sample.cache))
            .or_insert_with(Vec::new)
            .push(sample);
    }
    groups
        .into_iter()
        .map(|((metric, profile, cache), group)| {
            let times: Vec<_> = group.iter().filter_map(|s| s.latency_ms).collect();
            let measured = times.len();
            let (p50_ms, p95_ms) = percentiles(times);
            let (server_p50_ms, server_p95_ms) = percentiles(
                group
                    .iter()
                    .filter_map(|s| {
                        s.details["server_latency_ms"]
                            .as_f64()
                            .or_else(|| s.details["inference_ms"].as_f64())
                    })
                    .collect(),
            );
            let count = |status| group.iter().filter(|s| s.status == status).count();
            let verdict = |v: &str| group.iter().filter(|s| s.details["verdict"] == v).count();
            let passed = count(Status::Passed);
            let failed = count(Status::Failed);
            let errors: Vec<_> = group.iter().filter_map(|s| s.error_px).collect();
            Summary {
                metric,
                profile,
                cache,
                count: measured,
                passed,
                failed,
                skipped: count(Status::Skipped),
                p50_ms,
                p95_ms,
                server_p50_ms,
                server_p95_ms,
                mean_error_px: (!errors.is_empty())
                    .then(|| errors.iter().sum::<f64>() / errors.len() as f64),
                accuracy: (metric == "grounding" && measured > 0)
                    .then(|| passed as f64 / measured as f64),
                confirmed: verdict("confirmed"),
                contradicted: verdict("contradicted"),
                uncertain: verdict("uncertain"),
            }
        })
        .collect()
}

/// The CLI streams this same report to stdout for `bench --json`.
pub const SUMMARY_JSON: &str = "summary.json";

fn write_reports(output: &Path, samples: &[Sample]) -> Result<(), BenchError> {
    let mut lines = BufWriter::new(File::create(output.join("samples.jsonl"))?);
    for sample in samples {
        serde_json::to_writer(&mut lines, sample)?;
        writeln!(lines)?;
    }
    lines.flush()?;
    let summary = summarize(samples);
    let mut csv = csv::Writer::from_path(output.join("summary.csv"))?;
    for row in &summary {
        csv.serialize(row)?;
    }
    csv.flush()?;
    let mut json = BufWriter::new(File::create(output.join(SUMMARY_JSON))?);
    serde_json::to_writer_pretty(&mut json, &summary)?;
    json.flush()?;
    Ok(())
}

fn context() -> Ctx {
    Ctx {
        budget: None,
        execution_mode: Default::default(),
        command_origin: None,
        memory: Default::default(),
        session_id: uuid::Uuid::new_v4().to_string(),
        generation_id: 1,
        deadline: tokio::time::Instant::now() + Duration::from_secs(30),
        cancellation_token: CancellationToken::new(),
    }
}

fn focus_check(before: &Observation, after: &Observation) -> Check {
    Check {
        target_roi: None,
        before: before.clone(),
        after: after.clone(),
        expected_effect: "Did the focused window change?".into(),
        stop_condition: None,
        predicate: Some(OsPredicate::FocusChanged),
    }
}

async fn model_call<T>(
    call: impl AsyncFnOnce(Ctx) -> Result<T, ModelError>,
) -> (Result<T, ModelError>, Duration, telemetry::Trace) {
    let ctx = context();
    let _cancel = ctx.cancellation_token.clone().drop_guard();
    let start = Instant::now();
    let (result, trace) = telemetry::measure(cancellable(&ctx, call(ctx.clone()))).await;
    (result, start.elapsed(), trace)
}

async fn measure_verify(metric: &'static str, verifier: &dyn Verify, check: Check) -> Sample {
    let id = check.after.observation_id;
    let (result, elapsed, trace) = model_call(async |ctx| verifier.assess(ctx, check).await).await;
    let metric = match trace.adapter {
        Some("systemone") => "verify_systemone",
        Some("cloud-verify") => "verify_cloud",
        _ => metric,
    };
    let mut sample = match result {
        Ok(verdict) => {
            let mut sample = Sample::timed(metric, elapsed);
            let label = match verdict {
                Verdict::Confirmed { .. } => "confirmed",
                Verdict::Contradicted { .. } => "contradicted",
                Verdict::Uncertain { .. } => "uncertain",
            };
            sample.details = json!({"verdict":label,"server_latency_ms":trace.server_latency_ms});
            sample
        }
        Err(err) => Sample::error(metric, err, elapsed),
    };
    sample.profile = trace.model.unwrap_or_default();
    sample.observation_id = Some(id);
    sample
}

async fn brain_ttft(brain: &dyn Brain) -> Sample {
    let (result, elapsed, _) = model_call(async |ctx| {
        let input = stream::iter([BrainInput::Text("Reply with the single word ready.".into())]);
        let mut output = brain.open(ctx, input.boxed());
        while let Some(event) = output.next().await {
            match event? {
                BrainEvent::TextDelta(text) if !text.is_empty() => return Ok(true),
                BrainEvent::Finished => break,
                BrainEvent::Interrupted => return Err(ModelError::Cancelled),
                _ => {}
            }
        }
        Ok(false)
    })
    .await;
    match result {
        Ok(true) => Sample::timed("brain_ttft", elapsed),
        Ok(false) => Sample::skipped("brain_ttft", "No text token"),
        Err(err) => Sample::error("brain_ttft", err, elapsed),
    }
}

/// Ground truth for a known target on the captured desktop.
pub struct GroundingCase {
    pub query: String,
    pub expected: NormPoint,
    pub tolerance_px: f64,
}

/// Optionally compare several resolved profiles on the same screenshots.
/// Empty lists select the routed motor and the in-memory calibration targets.
#[derive(Default)]
pub struct BenchOptions<'a> {
    pub grounders: &'a [(&'a str, &'a dyn Motor)],
    pub targets: &'a [GroundingCase],
}

impl BenchOptions<'_> {
    fn validate(&self) -> Result<(), ModelError> {
        let mut profiles = BTreeSet::new();
        for (name, _) in self.grounders {
            if name.trim().is_empty() || !profiles.insert(name) {
                return Err(ModelError::Config(
                    "Grounder labels must be nonempty and unique".into(),
                ));
            }
        }
        for case in self.targets {
            if case.query.trim().is_empty()
                || !(0.0..=1.).contains(&case.expected.x)
                || !(0.0..=1.).contains(&case.expected.y)
                || !case.tolerance_px.is_finite()
                || case.tolerance_px < 0.
            {
                return Err(ModelError::Config(
                    "Invalid grounding benchmark target".into(),
                ));
            }
        }
        Ok(())
    }
}

fn pixel_error(frame: &Observation, actual: NormPoint, expected: NormPoint) -> f64 {
    let dx = (actual.x - expected.x) * f64::from(frame.bounds.width.saturating_sub(1));
    let dy = (actual.y - expected.y) * f64::from(frame.bounds.height.saturating_sub(1));
    dx.hypot(dy)
}

// Paint only a private copy. The model gets a visual target, never its label coordinates.
fn calibration(mut obs: Observation, x: f64, y: f64) -> (Observation, GroundingCase) {
    let frame = std::sync::Arc::make_mut(&mut obs.frame);
    let (w, h) = frame.dimensions();
    let cx = (x * f64::from(w - 1)).round() as u32;
    let cy = (y * f64::from(h - 1)).round() as u32;
    let r = (w.min(h) / 24).clamp(1, 16);
    for yy in cy.saturating_sub(r)..=(cy + r).min(h - 1) {
        for xx in cx.saturating_sub(r)..=(cx + r).min(w - 1) {
            let border = xx.abs_diff(cx) == r || yy.abs_diff(cy) == r;
            let color = if border {
                [0, 0, 0, 255]
            } else {
                [255, 0, 255, 255]
            };
            frame.put_pixel(xx, yy, image::Rgba(color));
        }
    }
    let case = GroundingCase {
        query: "Center of the bright magenta square with a black border".into(),
        expected: NormPoint {
            x: f64::from(cx) / f64::from(w - 1),
            y: f64::from(cy) / f64::from(h - 1),
        },
        tolerance_px: f64::from(r) * f64::from(obs.bounds.width - 1) / f64::from(w - 1),
    };
    (obs, case)
}

async fn ground(name: &str, motor: &dyn Motor, obs: Observation, target: &GroundingCase) -> Sample {
    let goal = MotorGoal::Locate {
        query: Target::Query(target.query.clone()),
    };
    let id = obs.observation_id;
    let input = stream::iter([obs.clone()]).boxed();
    let (result, elapsed, trace) = model_call(async |ctx| {
        let mut output = motor.run(ctx, goal, input);
        match output.next().await.transpose()? {
            Some(MotorEvent::Target {
                observation_id,
                point,
                ..
            }) if observation_id == id
                && (0.0..=1.).contains(&point.x)
                && (0.0..=1.).contains(&point.y) =>
            {
                Ok(Some(point))
            }
            Some(MotorEvent::Finished {
                status: MotorStatus::TargetNotFound,
            }) => Ok(None),
            _ => Err(ModelError::Protocol("Missing or stale target".into())),
        }
    })
    .await;
    if trace.adapter == Some("direct") {
        return Sample::skipped("grounding", "Direct motor has no visual grounder");
    }
    let mut sample = match result {
        Ok(predicted) => {
            let mut sample = Sample::timed("grounding", elapsed);
            sample.error_px = predicted.map(|p| pixel_error(&obs, p, target.expected));
            if !sample
                .error_px
                .is_some_and(|error| error <= target.tolerance_px)
            {
                sample.status = Status::Failed;
            }
            sample.details = json!({
                "expected":target.expected, "predicted":predicted, "tolerance_px":target.tolerance_px,
                "width":obs.bounds.width, "height":obs.bounds.height,
            });
            sample
        }
        Err(err) => Sample::error("grounding", err, elapsed),
    };
    if let Some(latency) = trace.server_latency_ms {
        sample.details["server_latency_ms"] = json!(latency);
    }
    sample.profile = if name.is_empty() {
        trace.model.unwrap_or_else(|| "active".into())
    } else {
        name.into()
    };
    sample.observation_id = Some(id);
    sample
}

async fn measure_grounder(
    samples: &mut Vec<Sample>,
    obs: &Observation,
    name: &str,
    motor: &dyn Motor,
    cases: &[GroundingCase],
) {
    if obs.bounds.width.min(obs.bounds.height) < 2 || obs.frame.width().min(obs.frame.height()) < 2
    {
        samples.push(Sample::skipped("grounding", "Image is too small"));
        return;
    }
    let markers = [(0.25, 0.2), (0.5, 0.5), (0.75, 0.8)];
    let count = if cases.is_empty() {
        markers.len()
    } else {
        cases.len()
    };
    for i in 0..count {
        let mut sample = if cases.is_empty() {
            let (frame, case) = calibration(obs.clone(), markers[i].0, markers[i].1);
            ground(name, motor, frame, &case).await
        } else {
            ground(name, motor, obs.clone(), &cases[i]).await
        };
        sample.details["case"] = json!(i + 1);
        sample.details["stimulus"] = json!(if cases.is_empty() {
            "marker"
        } else {
            "desktop"
        });
        let skip = sample.status == Status::Skipped;
        samples.push(sample);
        if skip {
            break;
        }
    }
}

async fn measure_vla(samples: &mut Vec<Sample>, motor: &dyn Motor, frames: Input<Observation>) {
    let goal = MotorGoal::Move {
        query: Target::Query("Move to the middle of the screen".into()),
    };
    // A motor may consume several more frames before returning a burst.
    // Keep only the timestamps, keyed by the burst's source observation.
    let captures = Arc::new(Mutex::new(BTreeMap::new()));
    let incoming = Arc::clone(&captures);
    let frames = frames
        .inspect(move |frame| {
            incoming
                .lock()
                .unwrap()
                .insert(frame.observation_id, frame.captured_at);
        })
        .boxed();
    let (result, elapsed, trace) = model_call(async |ctx| {
        let mut output = motor.run(ctx, goal, frames);
        while let Some(event) = output.next().await {
            match event? {
                MotorEvent::Samples {
                    observation_id,
                    timed_pointer_states,
                } => {
                    let ready = tokio::time::Instant::now();
                    let captured = captures.lock().unwrap().get(&observation_id).copied();
                    if let Some(captured) = captured {
                        let age_ms = ms(ready.duration_since(captured));
                        telemetry::record(|trace| {
                            trace.vla_frame_age_ms.push(age_ms);
                            if let Some(first) = timed_pointer_states.first() {
                                // Negative lag means the actuator still has time to wait.
                                trace
                                    .vla_first_row_ready_lag_ms
                                    .push(age_ms - ms(first.offset));
                            }
                        });
                    }
                }
                MotorEvent::Finished {
                    status: MotorStatus::Cancelled,
                } => return Err(ModelError::Cancelled),
                MotorEvent::Finished { status } => return Ok(status),
                _ => return Err(ModelError::Protocol("Expected a VLA burst".into())),
            }
        }
        Err(ModelError::Protocol("Missing VLA completion".into()))
    })
    .await;
    let profile = trace.model.unwrap_or_else(|| "active".into());
    let mut handshake = match trace.handshake {
        Some(time) => Sample::timed("vla_handshake", time),
        None => Sample::skipped("vla_handshake", "No completed handshake reported"),
    };
    handshake.profile = profile.clone();
    samples.push(handshake);
    if trace.steps.is_empty() {
        samples.push(Sample::skipped("vla_step", "No action timings reported"));
    }
    for step in trace.steps {
        let mut sample = Sample::timed("vla_step", step.elapsed);
        sample.profile = profile.clone();
        sample.observation_id = Some(step.observation_id);
        // Frame decode hits can occur on cold vision steps. Only compare
        // the worker's ordered global-pair and fovea embedding hit flags.
        sample.cache = step.cache.map(|c| match (c.global_hit, c.fovea_hit) {
            (false, false) => "cold",
            (true, true) => "exact",
            (true, false) => "global_only",
            (false, true) => "fovea_only",
        });
        sample.details = json!({
            "old_frame_id":step.old_frame_id, "read_frame_id":step.frame_id,
            "first_frame_id":step.first_frame_id, "inference_ms":step.inference_ms,
            "step_status":step.status, "worker_cache":step.cache,
        });
        samples.push(sample);
    }
    let mut session = match result {
        Ok(status) => {
            let mut sample = Sample::timed("vla_session", elapsed);
            if status != MotorStatus::Completed {
                sample.status = Status::Failed;
            }
            sample
        }
        Err(err) => Sample::error("vla_session", err, elapsed),
    };
    session.profile = profile;
    let mean = |values: &[f64]| {
        (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
    };
    session.details["mean_frame_age_ms"] = json!(mean(&trace.vla_frame_age_ms));
    session.details["max_frame_age_ms"] =
        json!(trace.vla_frame_age_ms.iter().copied().reduce(f64::max));
    session.details["mean_first_row_ready_lag_ms"] = json!(mean(&trace.vla_first_row_ready_lag_ms));
    samples.push(session);
}

// DeskDive's local OS-GUI-20 script. Exercise the full control path in five
// regions without typing, clicking or launching applications.
fn gui_tasks() -> impl Iterator<Item = (&'static str, Action)> {
    [
        (0.25, 0.25),
        (0.75, 0.25),
        (0.75, 0.75),
        (0.25, 0.75),
        (0.5, 0.5),
    ]
    .into_iter()
    .flat_map(|(x, y)| {
        let point = NormPoint { x, y };
        [
            (
                "inspect",
                Action::Inspect {
                    target: Some(Target::Point(point)),
                    region: None,
                },
            ),
            (
                "move",
                Action::Move {
                    target: Target::Point(point),
                },
            ),
            (
                "circle",
                Action::Circle {
                    center: point,
                    radius_px: 12.,
                },
            ),
            ("clear", Action::Clear),
        ]
    })
}

/// The desktop supplies independent pointer evidence. Only the Host can
/// publish an action frame and admit an OS-GUI-20 proposal.
pub enum BenchSession<'a> {
    Observe(CaptureRequest),
    Local(&'a LocalHost),
    Attached(&'a IpcHost, CaptureRequest),
}

impl BenchSession<'_> {
    async fn capture(&self, desktop: &dyn DesktopBackend) -> Result<Observation, BenchError> {
        match self {
            Self::Local(host) => Ok(host.capture(CaptureRequest::default(), None).await?),
            Self::Observe(request) | Self::Attached(_, request) => {
                Ok(desktop.observe(request.clone()).await?)
            }
        }
    }
}

async fn gui_task(
    host: &dyn Host,
    desktop: &dyn DesktopBackend,
    session: &BenchSession<'_>,
    generation: u64,
    action: Action,
) -> Result<(u64, bool, Duration), BenchError> {
    let request = match session {
        BenchSession::Attached(_, request) => request.clone(),
        _ => CaptureRequest::default(),
    };
    let before = host.observe(request, None).await?;
    let status = host.status().await?;
    if status.generation_id != generation
        || !matches!(
            status.state,
            SessionState::Ready | SessionState::Listening | SessionState::Running
        )
    {
        return Err(HostError::Blocked(status.state).into());
    }
    let envelope = Envelope {
        session_id: status.session_id,
        generation_id: generation,
        seq: status.next_seq,
        command_id: format!("bench-{}", status.next_seq),
        observation_id: Some(before.observation_id),
        scene_revision: status.scene_revision,
    };
    let target = match &action {
        Action::Move {
            target: Target::Point(p),
        } => Some(*p),
        _ => None,
    };
    let submitted = Instant::now();
    let result = host
        .submit(Some(GrantOwner::Cli), envelope, Update::Ready(action))
        .await?;
    let command_elapsed = submitted.elapsed();
    let executed = matches!(
        result,
        SubmissionOutcome::Applied {
            verification: Assessment::NotRequested
                | Assessment::Evidence(Verdict::Confirmed { .. }),
            ..
        }
    );
    let passed = if !executed {
        false
    } else if let Some(target) = target {
        let after = session.capture(desktop).await?;
        after.bounds == before.bounds
            && after
                .pointer
                .is_some_and(|p| pixel_error(&after, p.point, target) <= 1.)
    } else {
        let after = host.status().await?;
        after.generation_id == generation && after.scene_revision > status.scene_revision
    };
    Ok((before.observation_id, passed, command_elapsed))
}

async fn measure_gui(
    samples: &mut Vec<Sample>,
    desktop: &dyn DesktopBackend,
    session: &BenchSession<'_>,
) -> Result<(), BenchError> {
    let host: &dyn Host = match session {
        BenchSession::Local(host) => *host,
        BenchSession::Attached(host, _) => *host,
        BenchSession::Observe(_) => {
            samples.push(Sample::skipped("os_gui_20", "No control session"));
            return Ok(());
        }
    };
    let mut generation = Some(host.status().await?.generation_id);
    for (index, (name, action)) in gui_tasks().enumerate() {
        let mut sample = if let Some(id) = generation {
            let start = Instant::now();
            let result = gui_task(host, desktop, session, id, action).await;
            let mut result_sample = Sample::timed("os_gui_20", start.elapsed());
            match result {
                Ok((obs, passed, command_elapsed)) => {
                    result_sample.observation_id = Some(obs);
                    result_sample.details["command_to_completion_ms"] = json!(ms(command_elapsed));
                    if !passed {
                        result_sample.status = Status::Failed;
                    }
                }
                Err(e) => {
                    result_sample.status = Status::Failed;
                    result_sample.details = json!({"reason": e.to_string()});
                    generation = None;
                }
            }
            result_sample
        } else {
            Sample::skipped("os_gui_20", "Control session unavailable")
        };
        sample.details["case"] = json!(index + 1);
        sample.details["task"] = json!(name);
        samples.push(sample);
    }
    Ok(())
}

// Start inference on the first observation. Keep only the four reference
// frames used by the offline checks, even for large virtual desktops.
async fn capture(
    samples: &mut Vec<Sample>,
    desktop: &dyn DesktopBackend,
    session: &BenchSession<'_>,
    tx: Option<mpsc::Sender<Observation>>,
) -> Result<Vec<Observation>, BenchError> {
    let mut references = Vec::with_capacity(4);
    let mut previous = None;
    for _ in 0..20 {
        let start = Instant::now();
        // Only the owner coordinates HUD exclusion when a GUI session is active.
        let frame = session.capture(desktop).await?;
        let mut sample = Sample::timed("capture", start.elapsed());
        sample.observation_id = Some(frame.observation_id);
        sample.details = json!({"width":frame.frame.width(),"height":frame.frame.height()});
        samples.push(sample);
        if let Some(before) = previous.replace(frame.clone()) {
            samples.push(
                measure_verify("verify_os", &verify::Os(None), focus_check(&before, &frame)).await,
            );
        }
        if references.len() < 4 {
            references.push(frame.clone());
        }
        if let Some(tx) = &tx {
            // A worker may finish its goal before all capture samples are measured.
            let _ = tx.send(frame).await;
        }
    }
    Ok(references)
}

/// A host opts into the OS-GUI-20 script, which moves the
/// pointer and changes the HUD. Offline measurements never apply input.
pub async fn run_benchmarks(
    output: &Path,
    desktop: &dyn DesktopBackend,
    models: &ModelBundle,
    session: Option<BenchSession<'_>>,
) -> Result<(), BenchError> {
    run_benchmarks_with(output, desktop, models, session, BenchOptions::default()).await
}

pub async fn run_benchmarks_with(
    output: &Path,
    desktop: &dyn DesktopBackend,
    models: &ModelBundle,
    session: Option<BenchSession<'_>>,
    options: BenchOptions<'_>,
) -> Result<(), BenchError> {
    options.validate()?;
    let session = session.unwrap_or_else(|| BenchSession::Observe(CaptureRequest::default()));
    fs::create_dir_all(output)?;
    let mut samples = Vec::new();
    let frames = if models.capabilities.continuous_motor {
        let (tx, mut rx) = mpsc::channel(1);
        let mut vla = Vec::new();
        let input = stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed();
        let (frames, ()) = tokio::join!(
            capture(&mut samples, desktop, &session, Some(tx)),
            measure_vla(&mut vla, &*models.motor, input)
        );
        samples.extend(vla);
        frames?
    } else {
        samples.push(Sample::skipped(
            "vla_handshake",
            "Continuous motor not selected",
        ));
        samples.push(Sample::skipped("vla_step", "Continuous motor not selected"));
        capture(&mut samples, desktop, &session, None).await?
    };
    if models.capabilities.visual_verification {
        for pair in frames.windows(2).take(3) {
            let mut check = focus_check(&pair[0], &pair[1]);
            check.predicate = None;
            samples.push(measure_verify("verify_visual", &*models.verify, check).await);
        }
    } else {
        samples.push(Sample::skipped(
            "verify_visual",
            "Visual verification not selected",
        ));
    }
    if options.grounders.is_empty() {
        if !models.capabilities.continuous_motor {
            measure_grounder(
                &mut samples,
                &frames[0],
                "",
                &*models.motor,
                options.targets,
            )
            .await;
        } else {
            samples.push(Sample::skipped("grounding", "No visual grounder selected"));
        }
    } else {
        for &(name, motor) in options.grounders {
            measure_grounder(&mut samples, &frames[0], name, motor, options.targets).await;
        }
    }
    samples.push(brain_ttft(&*models.brain).await);
    measure_gui(&mut samples, desktop, &session).await?;
    write_reports(output, &samples)
}

#[cfg(test)]
#[path = "bench/cuda.rs"]
mod live;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Output, TimedPointerState};

    #[tokio::test(start_paused = true)]
    async fn vla_preserves_signed_ready_lag_for_each_source_frame() {
        struct MotorWithLookahead;

        impl Motor for MotorWithLookahead {
            fn run(
                &self,
                _: Ctx,
                _: MotorGoal,
                mut frames: Input<Observation>,
            ) -> Output<MotorEvent> {
                stream::once(async move {
                    let first = frames.next().await.unwrap();
                    let second = frames.next().await.unwrap();
                    stream::iter([
                        Ok(MotorEvent::Samples {
                            observation_id: first.observation_id,
                            timed_pointer_states: vec![TimedPointerState {
                                offset: Duration::from_millis(50),
                                state: first.pointer.unwrap(),
                            }],
                        }),
                        Ok(MotorEvent::Samples {
                            observation_id: second.observation_id,
                            timed_pointer_states: vec![],
                        }),
                        Ok(MotorEvent::Finished {
                            status: MotorStatus::Completed,
                        }),
                    ])
                })
                .flatten()
                .boxed()
            }
        }

        let desktop = crate::desktop::FakeDesktop::new();
        let first = desktop.observe(CaptureRequest::default()).await.unwrap();
        tokio::time::advance(Duration::from_millis(20)).await;
        let second = desktop.observe(CaptureRequest::default()).await.unwrap();
        tokio::time::advance(Duration::from_millis(10)).await;
        let frames = stream::iter([first, second]).boxed();
        let mut samples = Vec::new();
        measure_vla(&mut samples, &MotorWithLookahead, frames).await;
        let session = samples.iter().find(|s| s.metric == "vla_session").unwrap();
        assert_eq!(session.details["mean_frame_age_ms"], 20.);
        assert_eq!(session.details["max_frame_age_ms"], 30.);
        assert_eq!(session.details["mean_first_row_ready_lag_ms"], -20.);
    }

    #[test]
    fn os_gui_20_contains_five_observe_move_annotate_and_clear_sequences() {
        let tasks: Vec<_> = gui_tasks().collect();
        assert_eq!(tasks.len(), 20);
        for sequence in tasks.as_chunks::<4>().0 {
            assert!(matches!(
                sequence[0].1,
                Action::Inspect {
                    target: Some(_),
                    ..
                }
            ));
            assert!(matches!(sequence[1].1, Action::Move { .. }));
            assert!(matches!(sequence[2].1, Action::Circle { .. }));
            assert!(matches!(sequence[3].1, Action::Clear));
        }
    }
}
