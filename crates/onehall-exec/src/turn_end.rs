//! When does a run count as finished? (design 7.3 "何时算结束")
//!
//! The agent's `session/prompt` answer is not the end. A turn can end while
//! work it started is still going: background shells, sub-agents, a pending
//! permission card; and Claude Code can start turns of its own afterwards
//! (a background task finishing, a scheduled wake-up) that carry no prompt.
//! A run that closed at the first answer would kill that work and lose its
//! result. The rule, in order:
//!
//! 1. A cancelled turn, or a turn that stopped for a reason other than
//!    `end_turn`, is over at once. Cancel means stop, not wait.
//! 2. After an `end_turn` the run is held while there is pending work: an
//!    open permission or question card, a non-terminal async task or
//!    sub-agent, or an unfinished tool call of a turn the agent began itself.
//! 3. With nothing pending, the run still waits for a quiet period with no
//!    session update at all (a late update restarts the quiet period).
//! 4. The whole hold has a ceiling, counted from the answer. When it is
//!    reached the run is finished anyway, and what was still pending is
//!    reported so the owner can see it; the process group is then killed.
//!
//! Environment overrides: `ONEHALL_TURN_QUIET_MS` (default 3000) and
//! `ONEHALL_TURN_HOLD_MAX_MS` (default 120000).
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldConfig {
    pub quiet: Duration,
    pub max: Duration,
}

impl Default for HoldConfig {
    fn default() -> Self {
        Self { quiet: Duration::from_millis(3000), max: Duration::from_millis(120_000) }
    }
}

impl HoldConfig {
    pub fn from_env() -> Self {
        let read = |key: &str, default: Duration| {
            std::env::var(key)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(Duration::from_millis)
                .unwrap_or(default)
        };
        let d = Self::default();
        Self { quiet: read("ONEHALL_TURN_QUIET_MS", d.quiet), max: read("ONEHALL_TURN_HOLD_MAX_MS", d.max) }
    }
}

/// Work that is still going when the prompt answered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pending {
    pub permissions: usize,
    pub questions: usize,
    pub tasks: usize,
    pub subagents: usize,
    /// Unfinished tool calls of a turn the agent started itself.
    pub own_turn_tools: usize,
}

impl Pending {
    pub fn any(&self) -> bool {
        self.permissions + self.questions + self.tasks + self.subagents + self.own_turn_tools > 0
    }
    pub fn describe(&self) -> String {
        format!(
            "permissions={} questions={} background_tasks={} subagents={} own_turn_tools={}",
            self.permissions, self.questions, self.tasks, self.subagents, self.own_turn_tools
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishReason {
    /// Cancelled, refused, out of tokens: no hold.
    NoHold,
    /// Nothing pending and quiet for the quiet period.
    Quiet,
    /// The ceiling was reached with work still pending.
    CeilingReached(Pending),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldDecision {
    /// Look again after this long.
    Wait(Duration),
    Finish(FinishReason),
}

#[derive(Debug, Clone, Copy)]
pub struct TurnEndHold {
    cfg: HoldConfig,
    answered_at: Instant,
    /// Hold applies only to a normal end.
    holds: bool,
}

impl TurnEndHold {
    /// `holds` is false unless the turn ended with `end_turn`.
    pub fn new(cfg: HoldConfig, answered_at: Instant, holds: bool) -> Self {
        Self { cfg, answered_at, holds }
    }

    /// `last_activity`: the latest session update (or the answer itself).
    pub fn decide(&self, now: Instant, last_activity: Instant, pending: Pending) -> HoldDecision {
        if !self.holds {
            return HoldDecision::Finish(FinishReason::NoHold);
        }
        let ceiling = self.answered_at + self.cfg.max;
        if now >= ceiling {
            return HoldDecision::Finish(if pending.any() {
                FinishReason::CeilingReached(pending)
            } else {
                FinishReason::Quiet
            });
        }
        let to_ceiling = ceiling - now;
        if pending.any() {
            return HoldDecision::Wait(to_ceiling.min(Duration::from_millis(200)));
        }
        let quiet_since = last_activity.max(self.answered_at);
        let quiet_for = now.saturating_duration_since(quiet_since);
        if quiet_for >= self.cfg.quiet {
            HoldDecision::Finish(FinishReason::Quiet)
        } else {
            HoldDecision::Wait((self.cfg.quiet - quiet_for).min(to_ceiling))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> HoldConfig {
        HoldConfig { quiet: Duration::from_secs(3), max: Duration::from_secs(60) }
    }
    fn secs(t0: Instant, s: u64) -> Instant {
        t0 + Duration::from_secs(s)
    }

    #[test]
    fn turn_end_cancel_and_non_normal_stops_finish_at_once() {
        let t0 = Instant::now();
        let hold = TurnEndHold::new(cfg(), t0, false);
        let busy = Pending { tasks: 2, ..Default::default() };
        assert_eq!(hold.decide(t0, t0, busy), HoldDecision::Finish(FinishReason::NoHold));
    }

    #[test]
    fn turn_end_waits_a_quiet_period_with_nothing_pending() {
        let t0 = Instant::now();
        let hold = TurnEndHold::new(cfg(), t0, true);
        assert_eq!(hold.decide(secs(t0, 1), t0, Pending::default()), HoldDecision::Wait(Duration::from_secs(2)));
        assert_eq!(hold.decide(secs(t0, 3), t0, Pending::default()), HoldDecision::Finish(FinishReason::Quiet));
    }

    #[test]
    fn turn_end_a_late_update_restarts_the_quiet_period() {
        let t0 = Instant::now();
        let hold = TurnEndHold::new(cfg(), t0, true);
        // An update at t=2 (e.g. Claude began a turn of its own).
        assert_eq!(hold.decide(secs(t0, 4), secs(t0, 2), Pending::default()), HoldDecision::Wait(Duration::from_secs(1)));
        assert_eq!(hold.decide(secs(t0, 5), secs(t0, 2), Pending::default()), HoldDecision::Finish(FinishReason::Quiet));
    }

    #[test]
    fn turn_end_pending_background_work_holds_the_run() {
        let t0 = Instant::now();
        let hold = TurnEndHold::new(cfg(), t0, true);
        for pending in [
            Pending { tasks: 1, ..Default::default() },
            Pending { subagents: 1, ..Default::default() },
            Pending { permissions: 1, ..Default::default() },
            Pending { questions: 1, ..Default::default() },
            Pending { own_turn_tools: 1, ..Default::default() },
        ] {
            // Far past the quiet period, still held.
            assert!(matches!(hold.decide(secs(t0, 30), t0, pending), HoldDecision::Wait(_)), "{pending:?}");
        }
    }

    #[test]
    fn turn_end_the_ceiling_ends_the_hold_and_reports_what_was_pending() {
        let t0 = Instant::now();
        let hold = TurnEndHold::new(cfg(), t0, true);
        let pending = Pending { tasks: 1, subagents: 1, ..Default::default() };
        assert_eq!(hold.decide(secs(t0, 60), secs(t0, 59), pending), HoldDecision::Finish(FinishReason::CeilingReached(pending)));
        assert!(pending.describe().contains("background_tasks=1"));
        // Nothing pending at the ceiling is just quiet.
        assert_eq!(hold.decide(secs(t0, 61), secs(t0, 60), Pending::default()), HoldDecision::Finish(FinishReason::Quiet));
    }

    #[test]
    fn turn_end_a_busy_agent_never_extends_past_the_ceiling() {
        let t0 = Instant::now();
        let hold = TurnEndHold::new(cfg(), t0, true);
        // Updates keep coming every second; the ceiling still wins.
        let d = hold.decide(secs(t0, 60), secs(t0, 60), Pending::default());
        assert_eq!(d, HoldDecision::Finish(FinishReason::Quiet));
        let d = hold.decide(secs(t0, 59), secs(t0, 59), Pending::default());
        assert_eq!(d, HoldDecision::Wait(Duration::from_secs(1)), "wait is clipped to the ceiling");
    }
}
