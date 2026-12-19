//! Destructive proposals are held before any desktop input or native launch.
use super::*;

impl ControlConfig {
    /// Apply a more restrictive override before handing the configuration to
    /// the owner. No model update or client envelope can change this floor.
    pub fn restrict_execution_mode(&mut self, proposed: ExecutionMode) {
        if proposed.is_stricter_than(self.execution_mode) {
            self.execution_mode = proposed;
        }
    }
}

pub(super) const INEFFECTIVE_REASON: &str =
    "Paused after three actions without screen or focus progress";

#[derive(Default)]
pub(super) struct ProgressGuard {
    ineffective: u8,
    pending: Option<Observation>,
}

pub(super) enum ActionProgress {
    Compared(bool),
    AwaitingCapture(Box<Observation>),
}

impl ProgressGuard {
    pub fn can_defer(&self) -> bool {
        self.ineffective < 2 && self.pending.is_none()
    }

    pub fn captured(&mut self, frame: &Observation) {
        if self
            .pending
            .as_ref()
            .is_some_and(|before| before.observation_id != frame.observation_id)
            && let Some(before) = self.pending.take()
        {
            // Only the first two samples may wait for the next capture.
            self.record(ActionProgress::Compared(progressed(&before, frame)));
        }
    }

    pub fn observe(&mut self, before: &Observation, after: &Observation) {
        if self.ineffective > 0 && progressed(before, after) {
            self.ineffective = 0;
        }
    }

    pub fn record(&mut self, sample: ActionProgress) -> bool {
        let progress = match sample {
            ActionProgress::Compared(value) => value,
            ActionProgress::AwaitingCapture(before) => {
                self.pending = Some(*before);
                return false;
            }
        };
        self.ineffective = if progress {
            0
        } else {
            self.ineffective.saturating_add(1)
        };
        self.ineffective >= 3
    }
}

pub(super) fn progressed_for(is_move: bool, before: &Observation, after: &Observation) -> bool {
    if is_move
        && let (Some(prev), Some(next)) = (before.pointer, after.pointer)
        && (prev.point.x - next.point.x).hypot(prev.point.y - next.point.y) > 1e-3
    {
        return true;
    }
    progressed(before, after)
}

pub(super) fn progressed(before: &Observation, after: &Observation) -> bool {
    use crate::frame::{FrameGate, OsDelta, RoiComparison};
    // FrameGate owns the 256x160 signatures. Check actual pixels as well:
    // a caret can change a bin, and a small edit can vanish in its average.
    let mut frames = FrameGate::default();
    frames.observe(before);
    frames.mark_sent(before.observation_id);
    let delta = frames.observe(after);
    delta.os_delta != OsDelta::default()
        || before.monitors != after.monitors
        || matches!(
            frames.compare_roi(before, after, delta.dirty_rect.unwrap_or(before.bounds)),
            RoiComparison::MeaningfulChange
        )
}

const REPEAT_ACTION_LIMIT: usize = 4;
const REPEAT_CLICK_TOLERANCE: f64 = 0.008 + 1e-9;

#[derive(Default)]
pub(super) struct RepeatGuard {
    last: Option<(Update, Option<Rect>)>,
    streak: usize,
}

impl RepeatGuard {
    pub(super) fn blocks(&mut self, update: &Update, bounds: Option<Rect>) -> bool {
        if self
            .last
            .as_ref()
            .is_some_and(|(last, last_bounds)| identical(last, update, *last_bounds, bounds))
        {
            self.streak = self.streak.saturating_add(1);
        } else {
            self.streak = 1;
        }
        self.last = Some((update.clone(), bounds));
        self.streak >= REPEAT_ACTION_LIMIT
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

fn identical(a: &Update, b: &Update, a_bounds: Option<Rect>, b_bounds: Option<Rect>) -> bool {
    match (a, b) {
        (
            Update::Ready(Action::Click {
                target: Target::Point(a),
                button: a_button,
                count: a_count,
            }),
            Update::Ready(Action::Click {
                target: Target::Point(b),
                button: b_button,
                count: b_count,
            }),
        ) => a_button == b_button && a_count == b_count && same_point(*a, *b, a_bounds, b_bounds),
        _ => a == b,
    }
}

fn same_point(a: NormPoint, b: NormPoint, a_bounds: Option<Rect>, b_bounds: Option<Rect>) -> bool {
    if let (Some(a_bounds), Some(b_bounds)) = (a_bounds, b_bounds)
        && a_bounds != b_bounds
    {
        let position = |point: NormPoint, bounds: Rect| {
            (
                f64::from(bounds.x) + point.x * f64::from(bounds.width.saturating_sub(1)),
                f64::from(bounds.y) + point.y * f64::from(bounds.height.saturating_sub(1)),
            )
        };
        let (ax, ay) = position(a, a_bounds);
        let (bx, by) = position(b, b_bounds);
        let extent = f64::from(
            a_bounds
                .width
                .max(b_bounds.width)
                .max(a_bounds.height)
                .max(b_bounds.height)
                .max(1),
        );
        let tolerance = REPEAT_CLICK_TOLERANCE * extent;
        return (ax - bx).abs() <= tolerance && (ay - by).abs() <= tolerance;
    }
    (a.x - b.x).abs() <= REPEAT_CLICK_TOLERANCE && (a.y - b.y).abs() <= REPEAT_CLICK_TOLERANCE
}

/// Local control verbs are never forwarded as remote prompts. Authority for
/// the memory store still comes exclusively from the stamped ingress origin.
pub(super) fn local_command(text: &str) -> bool {
    let mut words = text.split_whitespace();
    let Some(verb) = words.next() else {
        return false;
    };
    match verb
        .trim_start_matches('/')
        .trim_end_matches(':')
        .to_ascii_lowercase()
        .as_str()
    {
        "remember" | "reset_session" | "resetsession" | "reset-session" | "reset_safety" => true,
        "reset" => words
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("session") || s.eq_ignore_ascii_case("safety")),
        "write" | "append" => words
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("memory.md")),
        _ => false,
    }
}

fn shell(text: &str) -> bool {
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .any(|word| {
            matches!(
                word,
                "rm" | "rmdir"
                    | "del"
                    | "erase"
                    | "shred"
                    | "unlink"
                    | "mkfs"
                    | "dd"
                    | "wipefs"
                    | "truncate"
                    | "chmod"
                    | "chown"
                    | "chgrp"
                    | "setfacl"
                    | "remove-item"
                    | "diskpart"
                    | "icacls"
                    | "revoke"
                    | "grant"
            )
        })
}

pub(super) fn destructive(label: &str) -> bool {
    // These labels are often embedded in unsegmented button text.
    if [
        "删除", "刪除", "移除", "清空", "支付", "付款", "转账", "轉帳", "发送", "發送", "确认",
        "確認", "提交", "覆盖", "覆蓋", "购买", "購買", "授权", "授權", "削除", "送信", "支払",
        "購入", "삭제", "전송", "결제",
    ]
    .iter()
    .any(|word| label.contains(word))
    {
        return true;
    }
    label
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric() || matches!(c, '\u{3400}'..='\u{9fff}'))
        .any(|word| {
            matches!(
                word,
                "delete"
                    | "eliminar"
                    | "borrar"
                    | "enviar"
                    | "pagar"
                    | "comprar"
                    | "supprimer"
                    | "effacer"
                    | "envoyer"
                    | "payer"
                    | "acheter"
                    | "löschen"
                    | "senden"
                    | "bezahlen"
                    | "kaufen"
                    | "excluir"
                    | "apagar"
                    | "удалить"
                    | "отправить"
                    | "оплатить"
                    | "remove"
                    | "trash"
                    | "erase"
                    | "send"
                    | "submit"
                    | "purchase"
                    | "buy"
                    | "pay"
                    | "checkout"
                    | "publish"
                    | "grant"
                    | "revoke"
                    | "permissions"
                    | "permission"
                    | "approve"
                    | "allow"
                    | "filedelete"
                    | "externalsend"
                    | "terminalexec"
                    | "exec"
                    | "execute"
                    | "shell"
                    | "terminal"
            )
        })
}

/// Whether an update acts on the desktop (moves or clicks the pointer, presses
/// keys, types, opens or focuses things) as opposed to looking at it, drawing on
/// the HUD or stopping. Matched exhaustively, so a new kind of update has to be
/// placed on one side or the other.
pub(super) fn acts_on_desktop(update: &Update) -> bool {
    match update {
        Update::SemanticAction { .. } | Update::Block(_) => true,
        Update::Ready(action) => match action {
            Action::Move { .. }
            | Action::Click { .. }
            | Action::Drag { .. }
            | Action::Scroll { .. }
            | Action::Key { .. }
            | Action::Text(_) => true,
            Action::Inspect { .. }
            | Action::Wait(_)
            | Action::Stop
            | Action::Circle { .. }
            | Action::Box { .. }
            | Action::Arrow { .. }
            | Action::Label { .. }
            | Action::Clear => false,
        },
        Update::Begin(_) | Update::Delta(_) | Update::Cancelled(_) | Update::SceneDelta { .. } => {
            false
        }
    }
}

pub(super) fn single_backspace(update: &Update) -> bool {
    matches!(update, Update::Ready(Action::Key { chord }) if matches!(chord.as_slice(), [key] if key.eq_ignore_ascii_case("backspace")))
}

pub(super) fn editable(observation: &Observation) -> bool {
    observation
        .active_window
        .as_ref()
        .and_then(|window| window.editable)
        == Some(true)
}

fn has_control_key(text: &str) -> bool {
    text.contains(['\r', '\n', '\x08', '\x7f'])
}

pub(super) fn requires_review(update: &Update) -> bool {
    match update {
        Update::Ready(Action::Key { chord }) => {
            let chord = chord.join("+").to_ascii_lowercase();
            let keys = chord
                .split(['+', ' '])
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>();
            let command = keys.iter().any(|key| {
                matches!(
                    *key,
                    "ctrl" | "control" | "cmd" | "meta" | "command" | "super" | "win"
                )
            });
            keys.iter().any(|key| {
                matches!(
                    *key,
                    "delete" | "del" | "backspace" | "enter" | "return" | "kp_enter"
                ) || (command && matches!(*key, "w" | "q"))
                    || (keys.contains(&"alt") && *key == "f4")
            })
        }
        Update::Ready(Action::Text(text)) => shell(text) || has_control_key(text),
        Update::Ready(
            Action::Click {
                target: Target::Query(label),
                ..
            }
            | Action::Drag {
                to: Target::Query(label),
                ..
            },
        ) => destructive(label),
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => {
            destructive(intent)
                || shell(intent)
                || shell(target)
                || destructive(target)
                || destructive(expected_effect)
                || (intent.eq_ignore_ascii_case("clipboard_paste") && has_control_key(target))
        }
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| requires_review(&Update::Ready(step.clone().into()))),
        _ => false,
    }
}

pub(super) fn summary(update: &Update) -> String {
    let detail = match update {
        Update::Block(block) => format!("Run {} steps", block.steps().len()),
        Update::Ready(Action::Key { chord }) => chord.join("+"),
        Update::Ready(Action::Wait(delay)) => format!("Wait {} ms", delay.as_millis()),
        Update::Ready(Action::Text(text)) => format!("Type {text}"),
        Update::Ready(Action::Click {
            target: Target::Query(label),
            ..
        }) => format!("Click {label}"),
        Update::Ready(Action::Drag {
            to: Target::Query(label),
            ..
        }) => format!("Drag to {label}"),
        Update::SemanticAction {
            expected_effect, ..
        } if destructive(expected_effect) => expected_effect.clone(),
        Update::SemanticAction { intent, target, .. } => format!("{intent} {target}"),
        _ => crate::ui_copy::STATUS_REVIEWING.to_owned(),
    };
    detail.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn details(update: &Update) -> std::sync::Arc<crate::overlay::ReviewDetails> {
    use crate::overlay::{ReviewAction, ReviewDetails};
    let target_text = |t: &Target| match t {
        Target::Query(q) => Some(q.trim().to_owned()).filter(|s| !s.is_empty()),
        Target::Point(p) => Some(format!("{:.0}%, {:.0}%", p.x * 100., p.y * 100.)),
    };
    let d = match update {
        Update::Block(block) => ReviewDetails {
            action: ReviewAction::Block {
                steps: block.steps().len(),
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Move { target }) => ReviewDetails {
            action: ReviewAction::Move,
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Click {
            target,
            button,
            count,
        }) => ReviewDetails {
            action: ReviewAction::Click {
                button: *button,
                count: *count,
            },
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Drag { from, to }) => ReviewDetails {
            action: ReviewAction::Drag,
            target: target_text(from)
                .zip(target_text(to))
                .map(|(a, b)| format!("{a} -> {b}")),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Scroll { target, delta }) => ReviewDetails {
            action: ReviewAction::Scroll { delta: *delta },
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Key { chord }) => ReviewDetails {
            action: ReviewAction::Key {
                chord: chord.clone(),
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Text(text)) => ReviewDetails {
            action: ReviewAction::Text {
                characters: text.chars().count(),
            },
            target: Some(text.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|s| !s.is_empty()),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Wait(delay)) => ReviewDetails {
            action: ReviewAction::Wait {
                ms: delay.as_millis() as u64,
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => {
            let action = match intent.to_ascii_lowercase().as_str() {
                "clipboard_paste" | "paste" => ReviewAction::Paste { characters: None },
                "launch_app" | "launch" => ReviewAction::LaunchApp,
                "open_url" => ReviewAction::OpenUrl,
                "focus_window" | "focus" => ReviewAction::FocusWindow,
                _ => ReviewAction::Click {
                    button: crate::desktop::MouseButton::Left,
                    count: 1,
                },
            };
            ReviewDetails {
                action,
                target: Some(target.trim().to_owned()).filter(|s| !s.is_empty()),
                application: None,
                display: None,
                effect: Some(expected_effect.trim().to_owned()).filter(|s| !s.is_empty()),
            }
        }
        _ => ReviewDetails {
            action: ReviewAction::Click {
                button: crate::desktop::MouseButton::Left,
                count: 1,
            },
            target: Some(summary(update)),
            application: None,
            display: None,
            effect: None,
        },
    };
    std::sync::Arc::new(d)
}

// The frozen observation has no element identity. Require the same focus,
// display layout and image, allowing only small per-channel capture noise or
// a strictly isolated vertical blinking text caret.
// The human pointer can move independently of the target during confirmation.
pub(super) fn recheck(before: &Observation, after: &Observation) -> Gate {
    const MAX_CHANNEL_DRIFT: u8 = 8;
    if before.bounds != after.bounds
        || before.monitors != after.monitors
        || before.active_window != after.active_window
        || before.frame.dimensions() != after.frame.dimensions()
    {
        return Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into());
    }
    if before.frame == after.frame {
        return Gate::Allow;
    }
    let (w, h) = before.frame.dimensions();
    let (mut left, mut top, mut right, mut bottom) = (w, h, 0, 0);
    let mut changed = 0u32;
    for row in 0..h {
        for col in 0..w {
            let a = before.frame.get_pixel(col, row).0;
            let b = after.frame.get_pixel(col, row).0;
            if (0..4).all(|i| a[i].abs_diff(b[i]) <= MAX_CHANNEL_DRIFT) {
                continue;
            }
            changed += 1;
            left = left.min(col);
            right = right.max(col + 1);
            top = top.min(row);
            bottom = bottom.max(row + 1);
            if right - left > 2 || bottom - top > 48 {
                return Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into());
            }
        }
    }
    if changed == 0 || (bottom - top >= 4 && changed == (right - left) * (bottom - top)) {
        Gate::Allow
    } else {
        Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs_with(frame: image::RgbaImage) -> Observation {
        Observation {
            observation_id: 1,
            captured_at: Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: frame.width(),
                height: frame.height(),
            },
            frame: Arc::new(frame),
            monitors: vec![],
            active_window: None,
            pointer: None,
        }
    }

    #[test]
    fn recheck_ignores_isolated_vertical_caret_blink_but_blocks_other_edits() {
        let base = image::RgbaImage::from_pixel(64, 48, image::Rgba([10, 10, 10, 255]));
        let before = obs_with(base.clone());

        let mut caret = base.clone();
        for y in 10..26 {
            caret.put_pixel(20, y, image::Rgba([240, 240, 240, 255]));
        }
        assert_eq!(recheck(&before, &obs_with(caret)), Gate::Allow);

        let mut dot = base.clone();
        dot.put_pixel(20, 10, image::Rgba([240, 240, 240, 255]));
        assert!(matches!(
            recheck(&before, &obs_with(dot)),
            Gate::Block(reason) if reason == crate::ui_copy::ERR_DRIFT_CANCELLED
        ));

        let mut wide = base;
        for y in 10..26 {
            for x in 20..23 {
                wide.put_pixel(x, y, image::Rgba([240, 240, 240, 255]));
            }
        }
        assert!(matches!(
            recheck(&before, &obs_with(wide)),
            Gate::Block(reason) if reason == crate::ui_copy::ERR_DRIFT_CANCELLED
        ));
    }

    #[test]
    fn progress_counts_a_dot_edit_but_not_a_caret_blink() {
        // The progress guard trusts compare_roi: a 4x4 dot appearing is real
        // progress, a blinking caret is not, and a disconnected glyph edit
        // (dot over stem, like a typed i) is progress too.
        let base = image::RgbaImage::from_pixel(200, 200, image::Rgba([10, 10, 10, 255]));
        let before = obs_with(base.clone());
        let paint = |blocks: &[(u32, u32, u32, u32)]| {
            let mut frame = base.clone();
            for &(x, y, w, h) in blocks {
                for row in y..y + h {
                    for col in x..x + w {
                        frame.put_pixel(col, row, image::Rgba([240, 240, 240, 255]));
                    }
                }
            }
            obs_with(frame)
        };
        assert!(progressed(&before, &paint(&[(50, 40, 4, 4)])));
        assert!(progressed(
            &before,
            &paint(&[(50, 40, 2, 2), (50, 44, 2, 10)])
        ));
        assert!(!progressed(&before, &paint(&[(50, 40, 2, 16)])));
    }

    fn click(x: f64, y: f64, button: MouseButton, count: u8) -> Update {
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x, y }),
            button,
            count,
        })
    }

    #[test]
    fn neighboring_point_clicks_keep_the_streak_even_after_a_block() {
        let mut guard = RepeatGuard::default();
        for step in 0..5 {
            let offset = f64::from(step) * 0.004;
            let update = click(0.25 + offset, 0.5 - offset, MouseButton::Left, 1);
            assert_eq!(guard.blocks(&update, None), step >= 3);
        }

        let mut boundary = RepeatGuard::default();
        for step in 0..4 {
            let x = if step < 3 { 0.25 } else { 0.258 };
            assert_eq!(
                boundary.blocks(&click(x, 0.5, MouseButton::Left, 1), None),
                step == 3
            );
        }
    }

    #[test]
    fn either_axis_button_or_count_can_break_a_point_click_streak() {
        let original = click(0.25, 0.5, MouseButton::Left, 1);
        for different in [
            click(0.259, 0.5, MouseButton::Left, 1),
            click(0.25, 0.509, MouseButton::Left, 1),
            click(0.25, 0.5, MouseButton::Right, 1),
            click(0.25, 0.5, MouseButton::Left, 2),
        ] {
            let mut guard = RepeatGuard::default();
            for _ in 0..3 {
                assert!(!guard.blocks(&original, None));
            }
            assert!(!guard.blocks(&different, None));
            assert!(!guard.blocks(&original, None));
        }
    }
}
