//! Translate grounded targets into backend primitives on their source frame.
use crate::desktop::Primitive;
use crate::models::{
    Input, Output,
    motor::{self, telemetry},
};
use crate::models::{MotorEvent, MotorGoal, MotorStatus, TimedPointerState};
use futures::{StreamExt, stream};
use std::{collections::VecDeque, sync::Mutex};
use tokio::sync::mpsc;
use tokio::time::sleep_until;
use tokio_util::sync::CancellationToken;

use super::{work::Work, *};

pub(super) fn goal(action: Action) -> Result<MotorGoal, ControlError> {
    let goal = match action {
        Action::Move { target } => MotorGoal::Move { query: target },
        Action::Click {
            target,
            button,
            count,
        } if count != 0 => MotorGoal::Click {
            query: target,
            button,
            count,
        },
        Action::Drag { from, to } => MotorGoal::Drag { from, to },
        Action::Scroll { target, delta } => MotorGoal::Scroll { target, delta },
        Action::Inspect {
            target: Some(query),
            region: None,
        } => MotorGoal::Locate { query },
        _ => {
            return Err(ControlError::InvalidRequest(
                "Invalid pointer action".into(),
            ));
        }
    };
    let valid = |target: &Target| match target {
        Target::Point(point) => canvas::point(*point),
        Target::Query(query) => !query.trim().is_empty(),
    };
    if !match &goal {
        MotorGoal::Drag { from, to } => valid(from) && valid(to),
        MotorGoal::Click { query, .. }
        | MotorGoal::Move { query }
        | MotorGoal::Locate { query }
        | MotorGoal::Scroll { target: query, .. } => valid(query),
    } {
        return Err(ControlError::InvalidRequest("Invalid target".into()));
    }
    Ok(goal)
}

pub(super) const FRAME_PERIOD: Duration = Duration::from_nanos(33_333_333);
const EXPIRE_TOLERANCE: Duration = Duration::from_millis(120);
type FrameTimes = Mutex<VecDeque<(u64, Instant)>>;

pub(super) fn needs_continuous_samples(goal: &MotorGoal) -> bool {
    match goal {
        MotorGoal::Move { query } => !motor::is_explicit(query),
        MotorGoal::Click {
            query,
            button,
            count,
        } => {
            *button != MouseButton::Middle
                && !(cfg!(target_os = "macos") && *count > 1)
                && !motor::is_explicit(query)
        }
        MotorGoal::Drag { from, to } => !motor::is_explicit(from) && !motor::is_explicit(to),
        _ => false,
    }
}

impl Work {
    pub async fn drive(
        &mut self,
        before: &Observation,
        goal: MotorGoal,
    ) -> Result<Receipt, ControlError> {
        let started_at = Instant::now();
        let id = before.observation_id;
        let targets = if self.continuous && needs_continuous_samples(&goal) {
            match self.stream_motion(before, &goal).await? {
                StreamOutcome::Receipt(receipt) => return Ok(receipt),
                StreamOutcome::Targets(targets) => targets,
            }
        } else if !self.continuous || matches!(goal, MotorGoal::Locate { .. }) {
            self.targets(before, goal.clone()).await?
        } else {
            let mut list = Vec::with_capacity(2);
            match &goal {
                MotorGoal::Drag { from, to } => {
                    list.push((self.endpoint(before, from).await?, None));
                    list.push((self.endpoint(before, to).await?, None));
                }
                MotorGoal::Move { query }
                | MotorGoal::Click { query, .. }
                | MotorGoal::Scroll { target: query, .. } => {
                    list.push((self.endpoint(before, query).await?, None));
                }
                MotorGoal::Locate { .. } => unreachable!(),
            }
            list
        };
        let &(point, bounds) = targets
            .first()
            .ok_or_else(|| ModelError::Protocol("Missing motor target".into()))?;
        let end = targets.get(1).map(|t| t.0);
        let primitive = match goal {
            MotorGoal::Locate { .. } => {
                self.marker = Some(match bounds {
                    Some(bounds) => OverlayShape::Box { bounds },
                    None => OverlayShape::Circle {
                        center: point,
                        radius_px: 12.,
                    },
                });
                return Ok(Receipt {
                    observation_id: id,
                    started_at,
                    completed_at: Instant::now(),
                });
            }
            MotorGoal::Move { .. } => Primitive::Move { point },
            MotorGoal::Click { button, count, .. } => Primitive::Click {
                point,
                button,
                count,
            },
            MotorGoal::Scroll { delta, .. } => Primitive::Scroll {
                target: point,
                delta,
            },
            MotorGoal::Drag { from, .. } => {
                let (from, to) = match (end, from) {
                    (Some(to), _) => (point, to),
                    (None, Target::Point(from)) => (from, point),
                    _ => {
                        return Err(ModelError::Protocol("Drag needs both endpoints".into()).into());
                    }
                };
                Primitive::Drag {
                    from,
                    to,
                    button: MouseButton::Left,
                }
            }
        };
        self.apply(id, primitive).await
    }

    async fn endpoint(
        &self,
        before: &Observation,
        target: &Target,
    ) -> Result<NormPoint, ControlError> {
        if let Some((point, _)) = motor::resolve_explicit(target, before.bounds)? {
            return Ok(point);
        }
        self.targets(
            before,
            MotorGoal::Locate {
                query: target.clone(),
            },
        )
        .await?
        .first()
        .map(|t| t.0)
        .ok_or_else(|| ModelError::Protocol("Missing motor target".into()).into())
    }

    async fn targets(
        &self,
        before: &Observation,
        goal: MotorGoal,
    ) -> Result<Vec<(NormPoint, Option<Rect>)>, ControlError> {
        let frames = stream::iter([before.clone()]).boxed();
        let mut events = self.motor.run(self.ctx.clone(), goal, frames);
        let mut targets = Vec::new();
        while let Some(event) = self.next_event(&mut events).await? {
            let MotorEvent::Target {
                observation_id,
                point,
                bounds,
            } = event
            else {
                return Err(ModelError::Protocol("Locate cannot actuate input".into()).into());
            };
            if observation_id != before.observation_id {
                return Err(DesktopError::StaleObservation(observation_id).into());
            }
            if !canvas::point(point) {
                return Err(ModelError::Protocol("Invalid motor point".into()).into());
            }
            targets.push((point, bounds));
        }
        Ok(targets)
    }

    async fn next_event(
        &self,
        events: &mut Output<MotorEvent>,
    ) -> Result<Option<MotorEvent>, ControlError> {
        match self.wait(async { events.next().await.transpose() }).await? {
            Some(MotorEvent::Finished { status }) => match status {
                MotorStatus::Completed => Ok(None),
                MotorStatus::TargetNotFound => {
                    Err(ModelError::Protocol("Target not found".into()).into())
                }
                MotorStatus::Cancelled => Err(ModelError::Cancelled.into()),
            },
            event => Ok(event),
        }
    }

    async fn stream_motion(
        &mut self,
        before: &Observation,
        goal: &MotorGoal,
    ) -> Result<StreamOutcome, ControlError> {
        let frames_at = Mutex::new(VecDeque::from([(
            before.observation_id,
            before.captured_at,
        )]));
        let latest = Mutex::new(None);
        let stop = CancellationToken::new();
        let (tx, mut rx) = mpsc::channel(1);
        let frames = stream::iter([before.clone()])
            .chain(stream::poll_fn(move |cx| rx.poll_recv(cx)))
            .boxed();
        let mut trajectory = Trajectory::default();
        let mut released = false;
        // Keep both futures in this block so an early capture error drops the
        // motor stream and any in-flight input before cleanup takes the backend lock.
        let result = {
            let producer = self.produce(before, &frames_at, &latest, tx, &stop);
            let playback = self.play(before.observation_id, goal, frames, &frames_at);
            tokio::pin!(producer, playback);
            tokio::select! {
                biased;
                result = &mut producer => match result {
                    Ok(()) => {
                        let (res, traj) = playback.await;
                        trajectory = traj;
                        res
                    }
                    Err(err) => Err(err),
                },
                (result, traj) = &mut playback => {
                    trajectory = traj;
                    if result.is_err() || trajectory.buttons.contains(&true) {
                        released = true;
                        if let Err(release_err) = self.release_all().await {
                            stop.cancel();
                            let _ = producer.await;
                            return Err(release_err);
                        }
                    }
                    stop.cancel();
                    match (result, producer.await) {
                        (Ok(targets), Ok(())) => Ok(targets),
                        (Err(err), _) | (Ok(_), Err(err)) => Err(err),
                    }
                }
            }
        };
        if !released && (result.is_err() || trajectory.buttons.contains(&true)) {
            self.release_all().await?;
        }
        if let Some(frame) = latest.into_inner().unwrap() {
            self.last = Some(frame);
        }
        let targets = result?;
        if !targets.is_empty() {
            return Ok(StreamOutcome::Targets(targets));
        }
        trajectory
            .receipt
            .map(StreamOutcome::Receipt)
            .ok_or_else(|| ModelError::Protocol("Missing motor samples".into()).into())
    }

    async fn produce(
        &self,
        before: &Observation,
        times: &FrameTimes,
        latest: &Mutex<Option<Observation>>,
        tx: mpsc::Sender<Observation>,
        stop: &CancellationToken,
    ) -> Result<(), ControlError> {
        let mut next = before.captured_at + FRAME_PERIOD;
        loop {
            let slot = tokio::select! {
                biased;
                _ = stop.cancelled() => return Ok(()),
                _ = self.ctx.cancellation_token.cancelled() => return Err(ModelError::Cancelled.into()),
                _ = sleep_until(self.ctx.deadline) => {
                    self.ctx.cancellation_token.cancel();
                    return Err(ModelError::DeadlineExceeded.into());
                }
                permit = async {
                    sleep_until(next).await;
                    tx.reserve().await
                } => match permit {
                    Ok(slot) => slot,
                    Err(_) => return Ok(()),
                },
            };
            let frame = match self
                .capture_raw(self.capture_request.clone(), Some(stop))
                .await
            {
                Err(ControlError::Model(ModelError::Cancelled))
                    if stop.is_cancelled() && !self.ctx.cancellation_token.is_cancelled() =>
                {
                    return Ok(());
                }
                result => result?,
            };
            if frame.bounds != before.bounds || frame.monitors != before.monitors {
                return Err(DesktopError::StaleObservation(before.observation_id).into());
            }
            next = frame.captured_at + FRAME_PERIOD;
            let now = Instant::now();
            if next < now {
                next = now + FRAME_PERIOD;
            }
            {
                let mut times = times.lock().unwrap();
                if times
                    .back()
                    .is_some_and(|&(id, at)| frame.observation_id <= id || frame.captured_at < at)
                {
                    return Err(DesktopError::StaleObservation(frame.observation_id).into());
                }
                if times.len() == 16 {
                    times.pop_front();
                }
                times.push_back((frame.observation_id, frame.captured_at));
            }
            *latest.lock().unwrap() = Some(frame.clone());
            slot.send(frame);
        }
    }

    async fn play(
        &self,
        initial_id: u64,
        goal: &MotorGoal,
        frames: Input<Observation>,
        times: &FrameTimes,
    ) -> (
        Result<Vec<(NormPoint, Option<Rect>)>, ControlError>,
        Trajectory,
    ) {
        let mut trajectory = Trajectory::default();
        let result = self
            .play_inner(initial_id, goal, frames, times, &mut trajectory)
            .await;
        (result, trajectory)
    }

    async fn play_inner(
        &self,
        initial_id: u64,
        goal: &MotorGoal,
        frames: Input<Observation>,
        times: &FrameTimes,
        trajectory: &mut Trajectory,
    ) -> Result<Vec<(NormPoint, Option<Rect>)>, ControlError> {
        let mut events = self.motor.run(self.ctx.clone(), goal.clone(), frames);
        let mut targets = Vec::new();
        loop {
            let next = if matches!(goal, MotorGoal::Click { .. })
                && trajectory.completed_clicks > 0
                && !trajectory.buttons.contains(&true)
                && let Some(press_at) = trajectory.last_press_at
            {
                let limit = press_at + Duration::from_millis(300);
                tokio::select! {
                    biased;
                    _ = sleep_until(limit) => {
                        return Err(ModelError::Protocol("Click interval exceeded".into()).into());
                    }
                    event = self.next_event(&mut events) => event?,
                }
            } else {
                self.next_event(&mut events).await?
            };
            let Some(event) = next else {
                break;
            };
            match event {
                MotorEvent::Target {
                    observation_id: id,
                    point,
                    bounds,
                } => {
                    if trajectory.saw_samples {
                        return Err(ModelError::Protocol("Expected motor samples".into()).into());
                    }
                    if id != initial_id {
                        return Err(DesktopError::StaleObservation(id).into());
                    }
                    if !canvas::point(point) {
                        return Err(ModelError::Protocol("Invalid motor point".into()).into());
                    }
                    targets.push((point, bounds));
                }
                MotorEvent::Samples {
                    observation_id: id,
                    timed_pointer_states,
                } => {
                    if !targets.is_empty() {
                        return Err(ModelError::Protocol("Expected motor samples".into()).into());
                    }
                    trajectory.saw_samples = true;
                    let captured = times
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|&&(source, _)| source == id && id >= trajectory.last_sample_obs_id)
                        .map(|&(_, at)| at)
                        .ok_or(DesktopError::StaleObservation(id))?;
                    trajectory.last_sample_obs_id = id;
                    if let ApplyOutcome::Complete = trajectory
                        .apply(self, goal, id, captured, timed_pointer_states)
                        .await?
                    {
                        return Ok(Vec::new());
                    }
                }
                MotorEvent::Finished { .. } => unreachable!(),
            }
        }
        if !targets.is_empty() {
            return Ok(targets);
        }
        if let MotorGoal::Click { count, .. } = goal
            && trajectory.completed_clicks < *count
        {
            return Err(ModelError::Protocol("Incomplete click trajectory".into()).into());
        }
        if matches!(goal, MotorGoal::Drag { .. })
            && (trajectory.buttons.contains(&true) || !trajectory.saw_drag_release)
        {
            return Err(ModelError::Protocol("Incomplete drag trajectory".into()).into());
        }
        Ok(Vec::new())
    }
}

enum StreamOutcome {
    Receipt(Receipt),
    Targets(Vec<(NormPoint, Option<Rect>)>),
}

enum ApplyOutcome {
    Continue,
    Complete,
}

#[derive(Default)]
struct Trajectory {
    buttons: [bool; 2],
    receipt: Option<Receipt>,
    last_sample_obs_id: u64,
    completed_clicks: u8,
    click_anchor: Option<NormPoint>,
    last_press_at: Option<Instant>,
    saw_samples: bool,
    saw_drag_release: bool,
}

fn is_pure_move(row: &TimedPointerState, buttons: &[bool; 2]) -> bool {
    let s = row.state;
    [s.left, s.right] == *buttons && s.scroll == 0
}

fn preflight(
    goal: &MotorGoal,
    captured: Instant,
    rows: &[TimedPointerState],
) -> Result<(), ModelError> {
    if rows.windows(2).any(|pair| pair[0].offset > pair[1].offset) {
        return Err(ModelError::Protocol("Invalid trajectory samples".into()));
    }
    for row in rows {
        let s = row.state;
        if !canvas::point(s.point) || captured.checked_add(row.offset).is_none() {
            return Err(ModelError::Protocol("Invalid trajectory samples".into()));
        }
        let allowed = match goal {
            MotorGoal::Locate { .. } => {
                return Err(ModelError::Protocol("Locate cannot actuate input".into()));
            }
            MotorGoal::Move { .. } => !s.left && !s.right && s.scroll == 0,
            MotorGoal::Click {
                button: MouseButton::Left,
                ..
            } => !s.right && s.scroll == 0,
            MotorGoal::Click {
                button: MouseButton::Right,
                ..
            } => !s.left && s.scroll == 0,
            MotorGoal::Drag { .. } => !s.right,
            _ => false,
        };
        if !allowed {
            return Err(ModelError::Protocol(
                "Disallowed motor sample for goal".into(),
            ));
        }
    }
    Ok(())
}

fn check_expiry(drift: Duration) -> Result<(), ModelError> {
    if drift > EXPIRE_TOLERANCE {
        telemetry::record_expired_edge();
        return Err(ModelError::Protocol("Expired trajectory input".into()));
    }
    Ok(())
}

fn superseded_move(
    rows: &[TimedPointerState],
    idx: usize,
    captured: Instant,
    buttons: &[bool; 2],
    now: Instant,
) -> bool {
    is_pure_move(&rows[idx], buttons)
        && rows
            .get(idx + 1)
            .is_some_and(|next| is_pure_move(next, buttons) && now >= captured + next.offset)
}

impl Trajectory {
    async fn apply(
        &mut self,
        work: &Work,
        goal: &MotorGoal,
        id: u64,
        captured: Instant,
        rows: Vec<TimedPointerState>,
    ) -> Result<ApplyOutcome, ControlError> {
        preflight(goal, captured, &rows)?;
        let click = matches!(goal, MotorGoal::Click { .. });
        let click_deadline = |completed_clicks: u8, last_press_at: Option<Instant>| {
            (click && completed_clicks > 0)
                .then(|| last_press_at.map(|t| t + Duration::from_millis(300)))
                .flatten()
        };
        for (idx, row) in rows.iter().enumerate() {
            let due = captured + row.offset;
            let mut now = Instant::now();
            if let Some(limit) = click_deadline(self.completed_clicks, self.last_press_at)
                && now > limit
                && !self.buttons.contains(&true)
            {
                return Err(ModelError::Protocol("Click interval exceeded".into()).into());
            }
            let edge = !is_pure_move(row, &self.buttons);
            if superseded_move(&rows, idx, captured, &self.buttons, now) {
                telemetry::record_coalesced();
                continue;
            }
            if now < due {
                if let Some(limit) = click_deadline(self.completed_clicks, self.last_press_at)
                    && due > limit
                    && !self.buttons.contains(&true)
                {
                    work.wait(async {
                        sleep_until(limit).await;
                        Ok::<_, ModelError>(())
                    })
                    .await?;
                    return Err(ModelError::Protocol("Click interval exceeded".into()).into());
                }
                work.wait(async {
                    sleep_until(due).await;
                    Ok::<_, ModelError>(())
                })
                .await?;
                now = Instant::now();
                if superseded_move(&rows, idx, captured, &self.buttons, now) {
                    telemetry::record_coalesced();
                    continue;
                }
            }
            tokio::task::yield_now().await;
            now = Instant::now();
            if superseded_move(&rows, idx, captured, &self.buttons, now) {
                telemetry::record_coalesced();
                continue;
            }
            if let Some(limit) = click_deadline(self.completed_clicks, self.last_press_at)
                && now > limit
                && !self.buttons.contains(&true)
            {
                return Err(ModelError::Protocol("Click interval exceeded".into()).into());
            }
            if edge || self.buttons.contains(&true) {
                check_expiry(now.saturating_duration_since(due))?;
            }
            let state = row.state;
            let point = if click && (state.left || state.right || self.buttons.contains(&true)) {
                self.click_anchor.unwrap_or(state.point)
            } else {
                state.point
            };
            let mut receipt = work.apply_now(id, Primitive::Move { point }).await?;
            let started_at = self.receipt.unwrap_or(receipt).started_at;
            telemetry::record_schedule_drift(
                receipt.started_at.saturating_duration_since(due),
                false,
            );
            for ((held, pressed), button) in self
                .buttons
                .iter_mut()
                .zip([state.left, state.right])
                .zip([MouseButton::Left, MouseButton::Right])
            {
                if *held == pressed {
                    continue;
                }
                tokio::task::yield_now().await;
                let now = Instant::now();
                check_expiry(now.saturating_duration_since(due))?;
                if pressed {
                    if click
                        && self.completed_clicks > 0
                        && self.last_press_at.is_none_or(|t| {
                            now.saturating_duration_since(t) > Duration::from_millis(300)
                        })
                    {
                        return Err(ModelError::Protocol("Click interval exceeded".into()).into());
                    }
                    receipt = work.apply_now(id, Primitive::Press { button }).await?;
                    *held = true;
                    telemetry::record_schedule_drift(
                        receipt.started_at.saturating_duration_since(due),
                        true,
                    );
                    if click {
                        self.click_anchor = Some(point);
                        self.last_press_at = Some(now);
                    }
                } else {
                    receipt = work.apply_now(id, Primitive::Release { button }).await?;
                    *held = false;
                    telemetry::record_schedule_drift(
                        receipt.started_at.saturating_duration_since(due),
                        true,
                    );
                    if matches!(goal, MotorGoal::Drag { .. }) && button == MouseButton::Left {
                        self.saw_drag_release = true;
                    }
                    if let MotorGoal::Click { count, .. } = goal {
                        self.completed_clicks += 1;
                        if self.completed_clicks >= *count {
                            self.receipt = Some(Receipt {
                                started_at,
                                ..receipt
                            });
                            return Ok(ApplyOutcome::Complete);
                        }
                    }
                }
            }
            if state.scroll != 0 {
                tokio::task::yield_now().await;
                check_expiry(Instant::now().saturating_duration_since(due))?;
                receipt = work
                    .apply_now(
                        id,
                        Primitive::Scroll {
                            target: point,
                            delta: state.scroll,
                        },
                    )
                    .await?;
                telemetry::record_schedule_drift(
                    receipt.started_at.saturating_duration_since(due),
                    true,
                );
            }
            self.receipt = Some(Receipt {
                started_at,
                ..receipt
            });
            if matches!(goal, MotorGoal::Drag { .. }) && self.saw_drag_release {
                return Ok(ApplyOutcome::Complete);
            }
        }
        Ok(ApplyOutcome::Continue)
    }
}
