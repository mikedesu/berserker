//! Autonomy: the outer loop that sits **above** [`Agent::run`](crate::agent::Agent),
//! and the budget primitives the whole of Phase 5 reuses.
//!
//! The orchestrator repeatedly invokes the agent while a **code-owned** budget
//! engine enforces the stop conditions — this is the Phase-5 analog of the
//! redactor: safety-critical, deterministic, the most-tested code in the phase.
//! The model self-selects steps *within* each iteration; code is the rail
//! (`CLAUDE.md` §4 immutable-surfaces principle), never the reverse.
//!
//! Slice 5a ships the simplest autonomy — `berserker loop`, which re-runs a task
//! on a continued transcript until a [`Budget`] is hit — plus the primitives the
//! later slices build on: [`Budget`]/[`Tracker`]/[`BudgetHit`] and the outer-loop
//! [`Terminal`] taxonomy (`Done`/`Exhausted`/`Blocked`, after ARTEX). The stop
//! engine (5b) and operator PARK (5c) layer on top; in 5a the loop reaches
//! `Exhausted` (a budget) or `Blocked` (operator Ctrl-C).

use std::time::{Duration, Instant};

use time::OffsetDateTime;

/// An always-on safety backstop: no matter the configured budget (or lack of
/// one), the loop can never run more than this many iterations. Guards an
/// otherwise-unbounded loop (e.g. no budget set and an instantly-returning task)
/// from spinning forever — a code-owned rail, not a user knob. An explicit
/// `--max-iterations` below this still wins; a larger one is clamped to it.
pub const HARD_ITERATION_CAP: u64 = 10_000;

/// A short continuation nudge injected as a user turn on every iteration after the
/// first (the transcript is *continued*, so the task and the loop framing already
/// sit above). It steers the agent to re-observe / take the next incremental step
/// and report what changed — not to rebuild or persist tooling — the dumb precursor
/// to 5b's self-assessment-driven reframing.
pub const LOOP_CONTINUE_NUDGE: &str = "Next loop iteration. Using the conversation above as your \
memory of previous iterations, take one fresh reading or the next incremental step now and report \
concisely what changed since the last iteration. Do not repeat work already done, and do not write \
files or build tooling unless the task explicitly requires producing a file.";

/// The loop-mode framing injected into the system prompt so the agent knows it is
/// running under `berserker loop`: the harness provides the repetition, and the
/// conversation is its own record of previous iterations. This steers observation /
/// monitoring tasks away from building persistent scripts or writing files. In a
/// `read_only` loop it also states that no file-writing tools are available.
pub fn loop_system_note(read_only: bool) -> String {
    let mut s = String::from(
        "--- LOOP MODE (berserker loop) ---\n\
         You are running in a repeating loop: after each iteration the harness \
         re-invokes you automatically — you do NOT need to build anything to repeat \
         the work or to persist state across runs. The conversation above is your \
         own record of previous iterations; treat it as your memory of earlier runs \
         and compare against it (earlier readings, values, findings). Each iteration, \
         take one fresh observation or incremental step and report concisely what \
         changed since the last iteration. Do not create scripts, persistent tooling, \
         or write files unless the task explicitly asks for a file as its deliverable.",
    );
    if read_only {
        s.push_str(
            "\nThis is a READ-ONLY loop: you have no file-writing tools. Observe, \
             analyze, and report only — do not attempt to create or modify files.",
        );
    }
    s
}

/// Stop conditions for an autonomy loop. Any combination may be set; the loop
/// stops when the **first** one trips. [`Default`] is "none set" — in which case
/// only [`HARD_ITERATION_CAP`] bounds the loop.
#[derive(Debug, Clone, Copy, Default)]
pub struct Budget {
    /// Stop after this many completed iterations.
    pub max_iterations: Option<u64>,
    /// Stop after this much wall-clock time since the loop started.
    pub max_wall: Option<Duration>,
    /// Stop at this absolute instant (UTC).
    pub deadline: Option<OffsetDateTime>,
}

impl Budget {
    /// Whether the operator set any explicit limit (vs. relying on the hard cap).
    pub fn is_bounded(&self) -> bool {
        self.max_iterations.is_some() || self.max_wall.is_some() || self.deadline.is_some()
    }
}

/// Which budget limit stopped the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetHit {
    /// `max_iterations` reached.
    Iterations,
    /// `max_wall` elapsed.
    Wall,
    /// `deadline` passed.
    Deadline,
    /// The always-on [`HARD_ITERATION_CAP`] backstop tripped.
    HardCap,
}

impl BudgetHit {
    /// A human-readable reason, for the operator-facing stop line.
    pub fn describe(self) -> &'static str {
        match self {
            BudgetHit::Iterations => "max iterations reached",
            BudgetHit::Wall => "max wall-clock time reached",
            BudgetHit::Deadline => "deadline reached",
            BudgetHit::HardCap => "hard iteration cap reached",
        }
    }
}

/// Why the outer autonomy loop stopped. Distinct from [`agent::StopReason`](crate::agent::StopReason)
/// (why a *single* agent run stopped) and [`context::Budget`](crate::context::Budget)
/// (the token window). Modelled on ARTEX's taxonomy; 5a reaches `Exhausted` and
/// `Blocked`, while `Done` (goal met) is wired for 5b's stop engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Terminal {
    /// The goal was met / the loop self-reported completion (5b+).
    Done,
    /// A budget limit was hit.
    Exhausted(BudgetHit),
    /// The loop handed control back to the operator (Ctrl-C in 5a; PARK in 5c).
    Blocked(String),
}

/// Tracks a loop's progress against its [`Budget`]. Wall-clock is measured from
/// construction; the deadline is checked against the system clock.
pub struct Tracker {
    budget: Budget,
    start: Instant,
    iterations: u64,
}

impl Tracker {
    /// Start tracking from now.
    pub fn new(budget: Budget) -> Self {
        Tracker {
            budget,
            start: Instant::now(),
            iterations: 0,
        }
    }

    /// Record that one iteration finished.
    pub fn complete_iteration(&mut self) {
        self.iterations = self.iterations.saturating_add(1);
    }

    /// How many iterations have completed.
    pub fn iterations(&self) -> u64 {
        self.iterations
    }

    /// Check whether any budget limit is now hit, reading the real clock.
    pub fn hit(&self) -> Option<BudgetHit> {
        self.hit_at(self.start.elapsed(), OffsetDateTime::now_utc())
    }

    /// The pure core of [`hit`](Self::hit): decide against caller-supplied clock
    /// values, so the budget math is unit-testable without sleeping. The hard cap
    /// is checked first (it can never be exceeded), then the explicit limits in a
    /// fixed order.
    pub fn hit_at(&self, elapsed: Duration, now: OffsetDateTime) -> Option<BudgetHit> {
        if self.iterations >= HARD_ITERATION_CAP {
            return Some(BudgetHit::HardCap);
        }
        if let Some(max) = self.budget.max_iterations
            && self.iterations >= max
        {
            return Some(BudgetHit::Iterations);
        }
        if let Some(max) = self.budget.max_wall
            && elapsed >= max
        {
            return Some(BudgetHit::Wall);
        }
        if let Some(deadline) = self.budget.deadline
            && now >= deadline
        {
            return Some(BudgetHit::Deadline);
        }
        None
    }
}

/// Whether the loop should run another iteration — the pure predicate the outer
/// loop checks at the top of each pass (continue iff no budget is hit).
pub fn should_continue(tracker: &Tracker) -> bool {
    tracker.hit().is_none()
}

/// Parse a human duration for `--max-wall`: a sequence of `<number><unit>` parts
/// where unit is `s`/`m`/`h`/`d` (e.g. `90s`, `30m`, `2h`, `1h30m`, `1d12h`). A
/// trailing bare number is read as seconds (`300` == `300s`), matching the
/// `--interval <secs>` ergonomics. Rejects an empty, zero, or malformed value.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err("empty duration (try 30m, 2h, 1h30m)".into());
    }
    let mut total: u64 = 0;
    let mut num: Option<u64> = None;
    for c in trimmed.chars() {
        if let Some(d) = c.to_digit(10) {
            let next = num
                .unwrap_or(0)
                .checked_mul(10)
                .and_then(|x| x.checked_add(u64::from(d)))
                .ok_or_else(|| format!("number too large in '{trimmed}'"))?;
            num = Some(next);
        } else {
            let unit = match c {
                's' | 'S' => 1u64,
                'm' | 'M' => 60,
                'h' | 'H' => 3_600,
                'd' | 'D' => 86_400,
                _ => {
                    return Err(format!(
                        "invalid character '{c}' in duration '{trimmed}' (use digits + s/m/h/d)"
                    ));
                }
            };
            let n = num
                .take()
                .ok_or_else(|| format!("unit '{c}' has no number in '{trimmed}'"))?;
            let part = n
                .checked_mul(unit)
                .ok_or_else(|| format!("duration too large: '{trimmed}'"))?;
            total = total
                .checked_add(part)
                .ok_or_else(|| format!("duration too large: '{trimmed}'"))?;
        }
    }
    if let Some(n) = num {
        total = total
            .checked_add(n)
            .ok_or_else(|| format!("duration too large: '{trimmed}'"))?;
    }
    if total == 0 {
        return Err(format!("duration is zero: '{trimmed}'"));
    }
    Ok(Duration::from_secs(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixed clock instant so deadline math is deterministic in tests.
    fn t(unix: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(unix).unwrap()
    }

    #[test]
    fn no_budget_is_bounded_only_by_the_hard_cap() {
        let mut tracker = Tracker::new(Budget::default());
        assert!(!tracker.budget.is_bounded());
        // Nothing stops it below the cap, regardless of elapsed time / clock.
        assert_eq!(tracker.hit_at(Duration::from_secs(1), t(0)), None);
        for _ in 0..HARD_ITERATION_CAP {
            tracker.complete_iteration();
        }
        assert_eq!(
            tracker.hit_at(Duration::ZERO, t(0)),
            Some(BudgetHit::HardCap)
        );
    }

    #[test]
    fn max_iterations_hits_exactly_after_n() {
        let budget = Budget {
            max_iterations: Some(3),
            ..Budget::default()
        };
        let mut tracker = Tracker::new(budget);
        tracker.complete_iteration();
        tracker.complete_iteration();
        // Two done, one to go — still continue.
        assert_eq!(tracker.hit_at(Duration::ZERO, t(0)), None);
        tracker.complete_iteration();
        assert_eq!(
            tracker.hit_at(Duration::ZERO, t(0)),
            Some(BudgetHit::Iterations)
        );
    }

    #[test]
    fn wall_clock_hits_at_the_limit() {
        let budget = Budget {
            max_wall: Some(Duration::from_secs(60)),
            ..Budget::default()
        };
        let tracker = Tracker::new(budget);
        assert_eq!(tracker.hit_at(Duration::from_secs(59), t(0)), None);
        assert_eq!(
            tracker.hit_at(Duration::from_secs(60), t(0)),
            Some(BudgetHit::Wall)
        );
    }

    #[test]
    fn deadline_hits_once_passed() {
        let budget = Budget {
            deadline: Some(t(1_000)),
            ..Budget::default()
        };
        let tracker = Tracker::new(budget);
        assert_eq!(tracker.hit_at(Duration::ZERO, t(999)), None);
        assert_eq!(
            tracker.hit_at(Duration::ZERO, t(1_000)),
            Some(BudgetHit::Deadline)
        );
        assert_eq!(
            tracker.hit_at(Duration::ZERO, t(1_001)),
            Some(BudgetHit::Deadline)
        );
    }

    #[test]
    fn iteration_limit_is_clamped_to_the_hard_cap() {
        // An over-large explicit limit cannot defeat the backstop.
        let budget = Budget {
            max_iterations: Some(HARD_ITERATION_CAP + 500),
            ..Budget::default()
        };
        let mut tracker = Tracker::new(budget);
        for _ in 0..HARD_ITERATION_CAP {
            tracker.complete_iteration();
        }
        assert_eq!(
            tracker.hit_at(Duration::ZERO, t(0)),
            Some(BudgetHit::HardCap)
        );
    }

    #[test]
    fn first_limit_wins_in_order() {
        // Both iterations and wall are exceeded; iterations is checked first.
        let budget = Budget {
            max_iterations: Some(1),
            max_wall: Some(Duration::from_secs(1)),
            deadline: Some(t(0)),
        };
        let mut tracker = Tracker::new(budget);
        tracker.complete_iteration();
        assert_eq!(
            tracker.hit_at(Duration::from_secs(999), t(999)),
            Some(BudgetHit::Iterations)
        );
    }

    #[test]
    fn should_continue_wraps_hit() {
        // Iteration-only budget ⇒ independent of the real clock `hit()` reads.
        let budget = Budget {
            max_iterations: Some(1),
            ..Budget::default()
        };
        let mut tracker = Tracker::new(budget);
        assert!(should_continue(&tracker));
        tracker.complete_iteration();
        assert!(!should_continue(&tracker));
    }

    #[test]
    fn parse_duration_units_and_compounds() {
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("30m").unwrap(), Duration::from_secs(1_800));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7_200));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5_400));
        assert_eq!(parse_duration("1d").unwrap(), Duration::from_secs(86_400));
        assert_eq!(
            parse_duration("1d12h").unwrap(),
            Duration::from_secs(86_400 + 12 * 3_600)
        );
        // A bare number is seconds; whitespace is tolerated.
        assert_eq!(parse_duration("  300 ").unwrap(), Duration::from_secs(300));
    }

    #[test]
    fn parse_duration_rejects_bad_input() {
        for bad in ["", "   ", "5x", "x", "m", "0", "0s"] {
            assert!(parse_duration(bad).is_err(), "'{bad}' should be rejected");
        }
    }

    #[test]
    fn terminal_variants_are_distinct() {
        assert_ne!(Terminal::Done, Terminal::Exhausted(BudgetHit::Wall));
        assert_ne!(
            Terminal::Exhausted(BudgetHit::Wall),
            Terminal::Exhausted(BudgetHit::HardCap)
        );
        assert_ne!(Terminal::Blocked("a".into()), Terminal::Blocked("b".into()));
    }
}
