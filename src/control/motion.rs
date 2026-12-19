//! Translate grounded targets into backend primitives on their source frame.
use crate::desktop::Primitive;
use crate::models::{
    Input, Output,
    motor::{self, telemetry},
};
use crate::models::{
    MotorEvent, MotorGoal, MotorStatus, RerankInput, RerankVerdict, TimedPointerState,
};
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
                && (*count == 1 || crate::desktop::SUPPORTS_SAMPLED_MULTI_CLICK)
                && !motor::is_explicit(query)
        }
        MotorGoal::Drag { from, to } => !motor::is_explicit(from) && !motor::is_explicit(to),
        _ => false,
    }
}

/// Keep verification in virtual desktop pixels, even on a reduced capture.
pub(super) fn target_roi(screen: Rect, start: HudTarget, end: Option<HudTarget>) -> Option<Rect> {
    let area = |target: HudTarget| {
        let (x, y) = target.point;
        if let Some(bounds) = target.bounds.filter(|r| r.contains(x, y)) {
            bounds
        } else if end.is_some() {
            Rect {
                x,
                y,
                width: 1,
                height: 1,
            }
        } else {
            Rect {
                x: x.saturating_sub(80),
                y: y.saturating_sub(60),
                width: 160,
                height: 120,
            }
        }
    };
    let a = area(start);
    let b = end.map_or(a, area);
    let left = a.x.min(b.x).max(screen.x);
    let top = a.y.min(b.y).max(screen.y);
    let right = |r: Rect| i64::from(r.x) + i64::from(r.width);
    let bottom = |r: Rect| i64::from(r.y) + i64::from(r.height);
    let width = right(a).max(right(b)).min(right(screen)) - i64::from(left);
    let height = bottom(a).max(bottom(b)).min(bottom(screen)) - i64::from(top);
    (width > 0 && height > 0).then_some(Rect {
        x: left,
        y: top,
        width: width as u32,
        height: height as u32,
    })
}

impl Work {
    pub async fn drive(
        &mut self,
        before: &Observation,
        goal: MotorGoal,
    ) -> Result<(Receipt, Option<Rect>), ControlError> {
        let started_at = Instant::now();
        let id = before.observation_id;
        let targets = if self.continuous && needs_continuous_samples(&goal) {
            match self.stream_motion(before, &goal).await? {
                StreamOutcome::Receipt(receipt, roi) => return Ok((receipt, roi)),
                StreamOutcome::Targets(targets) => targets,
            }
        } else if !self.continuous || matches!(goal, MotorGoal::Locate { .. }) {
            self.targets(before, goal.clone(), false).await?
        } else {
            let mut list = Vec::with_capacity(2);
            match &goal {
                MotorGoal::Drag { from, to } => {
                    list.push(self.endpoint(before, from).await?);
                    list.push(self.endpoint(before, to).await?);
                }
                MotorGoal::Move { query }
                | MotorGoal::Click { query, .. }
                | MotorGoal::Scroll { target: query, .. } => {
                    list.push(self.endpoint(before, query).await?);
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
                self.record_pointer(before, None, point)?;
                self.marker = Some(match bounds {
                    Some(bounds) => OverlayShape::Box { bounds },
                    None => OverlayShape::Circle {
                        center: point,
                        radius_px: 12.,
                    },
                });
                let receipt = Receipt {
                    observation_id: id,
                    started_at,
                    completed_at: Instant::now(),
                };
                return Ok((receipt, None));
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
        let target = |point: NormPoint, bounds| {
            point
                .to_pixel(before.bounds)
                .map(|point| HudTarget { point, bounds })
        };
        let roi = match primitive {
            Primitive::Click { .. } | Primitive::Scroll { .. } => {
                target_roi(before.bounds, target(point, bounds)?, None)
            }
            Primitive::Drag { from, to, .. } => {
                let (a, b) = targets.get(1).map_or((None, bounds), |t| (bounds, t.1));
                target_roi(before.bounds, target(from, a)?, Some(target(to, b)?))
            }
            _ => None,
        };
        let receipt = self.apply(before, primitive).await?;
        Ok((receipt, roi))
    }

    pub(super) async fn locate(
        &self,
        frame: &Observation,
        source: Rect,
        target: &Target,
    ) -> Result<HudTarget, ControlError> {
        let (point, bounds, screen) =
            if let Some((point, bounds)) = motor::resolve_explicit(target, source)? {
                (point, bounds, source)
            } else {
                let targets = self
                    .targets(
                        frame,
                        MotorGoal::Locate {
                            query: target.clone(),
                        },
                        true,
                    )
                    .await?;
                let [(point, bounds)] = targets.as_slice() else {
                    return Err(ModelError::Protocol("Expected one motor target".into()).into());
                };
                (*point, *bounds, frame.bounds)
            };
        let point = point.to_pixel(screen)?;
        if let Some(r) = bounds
            && (!r.contains(point.0, point.1)
                || !frame.bounds.contains(r.x, r.y)
                || r.width > frame.bounds.width - frame.bounds.x.abs_diff(r.x)
                || r.height > frame.bounds.height - frame.bounds.y.abs_diff(r.y))
        {
            return Err(ModelError::Protocol("Invalid target bounds".into()).into());
        }
        Ok(HudTarget { point, bounds })
    }

    async fn endpoint(
        &self,
        before: &Observation,
        target: &Target,
    ) -> Result<(NormPoint, Option<Rect>), ControlError> {
        if let Some(location) = motor::resolve_explicit(target, before.bounds)? {
            return Ok(location);
        }
        self.targets(
            before,
            MotorGoal::Locate {
                query: target.clone(),
            },
            false,
        )
        .await?
        .first()
        .copied()
        .ok_or_else(|| ModelError::Protocol("Missing motor target".into()).into())
    }

    async fn targets(
        &self,
        before: &Observation,
        goal: MotorGoal,
        for_preview: bool,
    ) -> Result<Vec<(NormPoint, Option<Rect>)>, ControlError> {
        let continuous_locate =
            for_preview && self.continuous && matches!(goal, MotorGoal::Locate { .. });
        let frames = stream::iter([before.clone()]).boxed();
        let mut events = self.motor.run(self.ctx.clone(), goal.clone(), frames);
        let mut targets = Vec::new();
        while let Some(event) = self
            .next_event(&mut events, before, &goal, targets.len())
            .await?
        {
            let (observation_id, point, bounds) = match event {
                MotorEvent::Target {
                    observation_id,
                    point,
                    bounds,
                } => (observation_id, point, bounds),
                // A continuous provider may encode one stationary target as
                // samples. Extract only its location. Never play these rows.
                MotorEvent::Samples {
                    observation_id,
                    timed_pointer_states: rows,
                } if continuous_locate => {
                    let Some(first) = rows.first() else {
                        return Err(ModelError::Protocol("Empty location".into()).into());
                    };
                    let point = first.state.point;
                    if rows.iter().any(|row| row.state.point != point) {
                        return Err(ModelError::Protocol("Ambiguous location".into()).into());
                    }
                    (observation_id, point, None)
                }
                _ => return Err(ModelError::Protocol("Locate cannot actuate input".into()).into()),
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
        frame: &Observation,
        goal: &MotorGoal,
        endpoint: usize,
    ) -> Result<Option<MotorEvent>, ControlError> {
        match self.wait(async { events.next().await.transpose() }).await? {
            Some(MotorEvent::Candidates {
                observation_id,
                candidates,
            }) => {
                if observation_id != frame.observation_id {
                    return Err(DesktopError::StaleObservation(observation_id).into());
                }
                let target = match goal {
                    MotorGoal::Move { query }
                    | MotorGoal::Click { query, .. }
                    | MotorGoal::Locate { query }
                    | MotorGoal::Scroll { target: query, .. } => query,
                    MotorGoal::Drag { from, to } => {
                        if endpoint == 0 {
                            from
                        } else {
                            to
                        }
                    }
                };
                let Target::Query(query) = target else {
                    return Err(
                        ModelError::Protocol("Candidates require a target query".into()).into(),
                    );
                };
                let index = match candidates.len() {
                    0 => return Err(ModelError::Protocol("Target not found".into()).into()),
                    1 => 0,
                    _ => {
                        let input = RerankInput {
                            query: query.clone(),
                            candidates: candidates.iter().map(|c| c.label.clone()).collect(),
                            frame: Some(frame.frame.clone()),
                        };
                        match self
                            .decide(|decider, ctx| decider.rerank_candidates(ctx, input))
                            .await?
                        {
                            RerankVerdict::Selected { index } => index,
                            RerankVerdict::Uncertain => {
                                return Err(
                                    ModelError::Protocol("Ambiguous motor target".into()).into()
                                );
                            }
                        }
                    }
                };
                let candidate = candidates
                    .get(index)
                    .ok_or_else(|| ModelError::Protocol("Invalid candidate index".into()))?;
                Ok(Some(MotorEvent::Target {
                    observation_id,
                    point: candidate.point,
                    bounds: candidate.bounds,
                }))
            }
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
            let playback = <dyn DesktopBackend>::with_sample_timing(
                self.play(before, goal, frames, &frames_at),
            );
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
        let receipt = trajectory
            .receipt
            .ok_or_else(|| ModelError::Protocol("Missing motor samples".into()))?;
        let target = |point: NormPoint| {
            point.to_pixel(before.bounds).ok().map(|point| HudTarget {
                point,
                bounds: None,
            })
        };
        let roi = trajectory.press_anchor.and_then(target).and_then(|start| {
            target_roi(
                before.bounds,
                start,
                trajectory.drag_release.and_then(target),
            )
        });
        if let Some(to) = trajectory.drag_release {
            self.record_pointer(before, trajectory.press_anchor, to)?;
        } else if let Some(point) = trajectory.press_anchor.or(trajectory.last_point) {
            self.record_pointer(before, None, point)?;
        }
        Ok(StreamOutcome::Receipt(receipt, roi))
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
        before: &Observation,
        goal: &MotorGoal,
        frames: Input<Observation>,
        times: &FrameTimes,
    ) -> (
        Result<Vec<(NormPoint, Option<Rect>)>, ControlError>,
        Trajectory,
    ) {
        let mut trajectory = Trajectory::default();
        let result = self
            .play_inner(before, goal, frames, times, &mut trajectory)
            .await;
        (result, trajectory)
    }

    async fn play_inner(
        &self,
        before: &Observation,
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
                    event = self.next_event(&mut events, before, goal, targets.len()) => event?,
                }
            } else {
                self.next_event(&mut events, before, goal, targets.len())
                    .await?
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
                    if id != before.observation_id {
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
                MotorEvent::Candidates { .. } | MotorEvent::Finished { .. } => unreachable!(),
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
            && (trajectory.buttons.contains(&true) || trajectory.drag_release.is_none())
        {
            return Err(ModelError::Protocol("Incomplete drag trajectory".into()).into());
        }
        Ok(Vec::new())
    }
}

enum StreamOutcome {
    Receipt(Receipt, Option<Rect>),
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
    press_anchor: Option<NormPoint>,
    last_point: Option<NormPoint>,
    last_press_at: Option<Instant>,
    saw_samples: bool,
    drag_release: Option<NormPoint>,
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
                self.press_anchor.unwrap_or(state.point)
            } else {
                state.point
            };
            let mut receipt = work.apply_now(id, Primitive::Move { point }).await?;
            self.last_point = Some(point);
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
                    self.press_anchor = Some(point);
                    if click {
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
                        self.drag_release = Some(point);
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
            if self.drag_release.is_some() {
                return Ok(ApplyOutcome::Complete);
            }
        }
        Ok(ApplyOutcome::Continue)
    }
}
