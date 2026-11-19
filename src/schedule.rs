//! Scheduler logic: the pure, clock-injected half of the `/schedule` subsystem.
//!
//! The storage (`schedules` table, [`crate::session::Schedule`]) and the firing
//! daemon (`berserker schedule run`) live elsewhere; this module owns the parts that
//! are worth unit-testing without a clock or a database:
//!
//! - [`parse_when`] turns an operator-supplied `--at` into an absolute instant —
//!   either a relative `+DURATION` (`+30m`, `+2h`, `+1d`) off the supplied `now`, or
//!   an absolute RFC3339 timestamp.
//! - [`next_run`] computes a recurring schedule's next fire from the kind + spec
//!   (one-shot has none; interval adds its seconds; cron lands in Slice 7c-iv).
//! - [`to_rfc3339_utc`] normalizes an instant to a **fixed-width, second-precision,
//!   UTC** RFC3339 string. Fixed width matters: the daemon selects due jobs with a
//!   lexicographic `run_at <= :now` comparison, which only equals chronological order
//!   when every stored timestamp has the same shape (no variable subseconds).
//! - [`ScheduleArgs`] is the per-job budget/interval blob stored as JSON in
//!   `schedules.args`; the global posture (redaction, slayer, model, telegram) is
//!   inherited from the `schedule run` invocation, not stored per job.

use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

use crate::session::{Schedule, ScheduleKind, ScheduleStatus};

/// The budget + inner-interval flags carried by a scheduled job, serialized as JSON
/// into `schedules.args`. `max_wall`/`deadline` are stored as the operator's raw
/// strings (validated at add-time) and re-parsed into a [`crate::autonomy::Budget`]
/// when the job fires, reusing the same code path as `loop`/`hunt`. A `run` job
/// ignores these (it is a one-shot agentic task, not an autonomy loop).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleArgs {
    /// Sleep this many seconds between iterations of a fired `loop`/`hunt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<u64>,
    /// Stop a fired `loop`/`hunt` after this many iterations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_iterations: Option<u64>,
    /// Stop a fired `loop`/`hunt` after this much wall-clock time (`30m`, `2h`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wall: Option<String>,
    /// Stop a fired `loop`/`hunt` at this absolute RFC3339 instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<String>,
}

/// Normalize an instant to a fixed-width, second-precision, UTC RFC3339 string
/// (`2026-11-01T18:00:00Z`). Truncates subseconds via the Unix timestamp and forces
/// the UTC offset, so every stored `run_at`/`created`/`last_run` has the identical
/// 20-character shape — which is what makes the daemon's lexicographic due-check
/// (`run_at <= :now`) agree with chronological order.
pub fn to_rfc3339_utc(dt: OffsetDateTime) -> String {
    OffsetDateTime::from_unix_timestamp(dt.unix_timestamp())
        .ok()
        .and_then(|d| d.format(&Rfc3339).ok())
        .unwrap_or_default()
}

/// Resolve an operator `--at` value against `now`:
/// - `+DURATION` (e.g. `+30m`, `+2h`, `+1h30m`, `+1d`) → `now + DURATION`, using the
///   same duration grammar as `--max-wall` ([`crate::autonomy::parse_duration`]).
/// - otherwise an absolute RFC3339 timestamp (`2026-11-01T18:00:00Z`).
///
/// An absolute time in the past is allowed (the daemon fires it on the next tick —
/// catch-up); the caller decides whether to warn.
pub fn parse_when(s: &str, now: OffsetDateTime) -> Result<OffsetDateTime, String> {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('+') {
        let d = crate::autonomy::parse_duration(rest)?;
        Ok(now + Duration::seconds(d.as_secs() as i64))
    } else {
        OffsetDateTime::parse(s, &Rfc3339).map_err(|e| {
            format!(
                "expected +DURATION (e.g. +30m, +2h) or RFC3339 \
                 (e.g. 2026-11-01T18:00:00Z): {e}"
            )
        })
    }
}

/// The next fire instant for a recurring schedule after it fired at `last`, or `None`
/// when the schedule does not recur (one-shot) or its spec is unusable (bad interval /
/// cron with no upcoming match). The caller treats `None` as "mark done".
pub fn next_run(
    kind: ScheduleKind,
    spec: Option<&str>,
    last: OffsetDateTime,
) -> Option<OffsetDateTime> {
    match kind {
        ScheduleKind::Once => None,
        ScheduleKind::Interval => {
            let secs: i64 = spec?.trim().parse().ok()?;
            if secs <= 0 {
                return None;
            }
            Some(last + Duration::seconds(secs))
        }
        // Cron: re-parse the stored expression and find the next UTC match after `last`.
        ScheduleKind::Cron => parse_cron(spec?).ok()?.next_after(last),
    }
}

/// The "when to fire" inputs for [`build_schedule`] — the `--at` / `--every` / `--cron`
/// trio. Bundled so the builder stays within clippy's argument-count bar (the
/// `HuntOpts`/`LoopOpts` convention). Construct with `..Default::default()`.
#[derive(Debug, Default, Clone)]
pub struct Trigger<'a> {
    /// First-fire time (`--at`): `+DURATION` or absolute RFC3339.
    pub at: Option<&'a str>,
    /// Recurrence interval in seconds (`--every`).
    pub every_secs: Option<u64>,
    /// 5-field cron expression or `@nickname` (`--cron`).
    pub cron: Option<&'a str>,
}

/// Build a [`Schedule`] row from operator input. The [`Trigger`] carries the optional
/// first-fire time (`at`), interval (`every_secs`), and cron expression. The caller
/// supplies the `id` (a UUID) and the per-job [`ScheduleArgs`].
///
/// - `at` only ⇒ one-shot ([`ScheduleKind::Once`]) at `at`.
/// - `every_secs` only ⇒ interval ([`ScheduleKind::Interval`]); first fire `now + every`.
/// - `at` + `every_secs` ⇒ interval whose first fire is `at`, repeating every interval.
/// - `cron` ⇒ cron ([`ScheduleKind::Cron`]); first fire is the next match after `now`
///   (cron is evaluated in **UTC**; `at`/`every` are ignored and rejected if combined).
/// - none ⇒ `Err` (nothing to schedule).
///
/// Returns a friendly error string on a malformed `at`, a zero interval, or a bad /
/// never-matching cron expression.
pub fn build_schedule(
    id: String,
    trigger: Trigger,
    command: &str,
    payload: String,
    args: &ScheduleArgs,
    now: OffsetDateTime,
) -> Result<Schedule, String> {
    let Trigger {
        at,
        every_secs,
        cron,
    } = trigger;
    let (kind, spec, first) = if let Some(expr) = cron {
        if every_secs.is_some() || at.is_some() {
            return Err("use --cron on its own (not with --at / --every)".to_string());
        }
        let sched = parse_cron(expr)?;
        let first = sched
            .next_after(now)
            .ok_or_else(|| "cron expression has no upcoming match".to_string())?;
        (ScheduleKind::Cron, Some(expr.trim().to_string()), first)
    } else {
        let (kind, spec) = match every_secs {
            Some(0) => {
                return Err("--every must be a positive duration (e.g. 1h, 30m)".to_string());
            }
            Some(secs) => (ScheduleKind::Interval, Some(secs.to_string())),
            None => (ScheduleKind::Once, None),
        };
        let first = match at {
            Some(s) => parse_when(s, now)?,
            None => match every_secs {
                // `--every` with no `--at`: first fire one interval from now.
                Some(secs) => now + Duration::seconds(secs as i64),
                None => {
                    return Err("provide --at <when>, --every <dur>, or --cron <expr>".to_string());
                }
            },
        };
        (kind, spec, first)
    };
    Ok(Schedule {
        id,
        kind,
        spec,
        command: command.to_string(),
        payload,
        args: serde_json::to_string(args).unwrap_or_else(|_| "{}".to_string()),
        run_at: to_rfc3339_utc(first),
        status: ScheduleStatus::Pending,
        created: to_rfc3339_utc(now),
        last_run: None,
        last_session_id: None,
    })
}

/// Build a one-shot [`Schedule`] at `at` — the TUI `/schedule add` path (one-shot only).
/// Thin wrapper over [`build_schedule`].
pub fn build_once(
    id: String,
    at: &str,
    command: &str,
    payload: String,
    args: &ScheduleArgs,
    now: OffsetDateTime,
) -> Result<Schedule, String> {
    build_schedule(
        id,
        Trigger {
            at: Some(at),
            ..Default::default()
        },
        command,
        payload,
        args,
        now,
    )
}

/// A parsed 5-field cron expression (minute hour day-of-month month day-of-week),
/// evaluated in **UTC**. Each field is an allow-set over its value range; `dom`/`dow`
/// carry a "restricted?" flag for the standard day-of-month / day-of-week OR rule.
/// Supported per field: `*`, `N`, `N-M`, `N,M,…`, `*/S`, `N-M/S`, `N/S` (= `N-max/S`).
/// Day-of-week is `0-6` (0 = Sunday; `7` also = Sunday). Plus the `@hourly`/`@daily`/
/// `@weekly`/`@monthly`/`@yearly` nicknames. Field names (JAN/MON) are not supported;
/// sub-minute scheduling is served by `--every`, not cron.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSchedule {
    minute: Vec<bool>, // len 60
    hour: Vec<bool>,   // len 24
    dom: Vec<bool>,    // len 32 (indices 1..=31)
    month: Vec<bool>,  // len 13 (indices 1..=12)
    dow: Vec<bool>,    // len 7  (indices 0..=6, 0 = Sunday)
    dom_restricted: bool,
    dow_restricted: bool,
}

/// Expand a cron field (one of the five comma-lists) into an allow-set over `min..=max`.
fn parse_field(spec: &str, min: u8, max: u8, name: &str) -> Result<Vec<bool>, String> {
    let mut allowed = vec![false; max as usize + 1];
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("{name}: empty term in '{spec}'"));
        }
        let (range_part, step) = match part.split_once('/') {
            Some((r, s)) => {
                let step: u8 = s.parse().map_err(|_| format!("{name}: bad step '{s}'"))?;
                if step == 0 {
                    return Err(format!("{name}: step must be >= 1"));
                }
                (r, step)
            }
            None => (part, 1u8),
        };
        let (lo, hi) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            (
                a.trim()
                    .parse::<u8>()
                    .map_err(|_| format!("{name}: bad range '{range_part}'"))?,
                b.trim()
                    .parse::<u8>()
                    .map_err(|_| format!("{name}: bad range '{range_part}'"))?,
            )
        } else {
            let v = range_part
                .parse::<u8>()
                .map_err(|_| format!("{name}: bad value '{range_part}'"))?;
            // `N/step` (no dash) means N..=max stepped — the common cron shorthand.
            if step > 1 { (v, max) } else { (v, v) }
        };
        if lo < min || hi > max || lo > hi {
            return Err(format!("{name}: {lo}-{hi} out of range {min}-{max}"));
        }
        let mut v = lo;
        while v <= hi {
            allowed[v as usize] = true;
            v = v.saturating_add(step);
        }
    }
    Ok(allowed)
}

/// Parse a 5-field cron expression (or a `@nickname`) into a [`CronSchedule`].
pub fn parse_cron(expr: &str) -> Result<CronSchedule, String> {
    let expr = expr.trim();
    let normalized = match expr {
        "@hourly" => "0 * * * *",
        "@daily" | "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        "@monthly" => "0 0 1 * *",
        "@yearly" | "@annually" => "0 0 1 1 *",
        other => other,
    };
    let f: Vec<&str> = normalized.split_whitespace().collect();
    if f.len() != 5 {
        return Err(
            "cron needs 5 fields: 'minute hour day-of-month month day-of-week' (or a @nickname)"
                .to_string(),
        );
    }
    let minute = parse_field(f[0], 0, 59, "minute")?;
    let hour = parse_field(f[1], 0, 23, "hour")?;
    let dom = parse_field(f[2], 1, 31, "day-of-month")?;
    let month = parse_field(f[3], 1, 12, "month")?;
    // Day-of-week allows 7 as a second Sunday; fold it into 0 and keep 0..=6.
    let mut dow = parse_field(f[4], 0, 7, "day-of-week")?;
    if dow[7] {
        dow[0] = true;
    }
    dow.truncate(7);
    Ok(CronSchedule {
        minute,
        hour,
        dom,
        month,
        dow,
        dom_restricted: f[2].trim() != "*",
        dow_restricted: f[4].trim() != "*",
    })
}

impl CronSchedule {
    /// Does an instant's day satisfy the fields, applying the standard day-of-month /
    /// day-of-week OR rule: if both are restricted, either matching is enough; if only
    /// one is restricted, it must match; if neither, any day.
    fn day_matches(&self, dom_val: u8, dow_val: u8) -> bool {
        let d = self.dom[dom_val as usize];
        let w = self.dow[dow_val as usize];
        match (self.dom_restricted, self.dow_restricted) {
            (false, false) => true,
            (true, false) => d,
            (false, true) => w,
            (true, true) => d || w,
        }
    }

    fn matches(&self, t: OffsetDateTime) -> bool {
        self.minute[t.minute() as usize]
            && self.hour[t.hour() as usize]
            && self.month[u8::from(t.month()) as usize]
            && self.day_matches(t.day(), t.weekday().number_days_from_sunday())
    }

    /// The first minute-aligned instant strictly after `after` that matches, or `None`
    /// if nothing matches within ~5 years (a never-matching expression like Feb 30).
    pub fn next_after(&self, after: OffsetDateTime) -> Option<OffsetDateTime> {
        // Start at the next whole minute after `after` (cron fires on minute boundaries).
        let mut t =
            after.replace_second(0).ok()?.replace_nanosecond(0).ok()? + Duration::minutes(1);
        // Cap the search so an impossible spec terminates; 5 years covers a Feb-29 yearly.
        const CAP: u64 = 5 * 366 * 24 * 60;
        for _ in 0..CAP {
            if self.matches(t) {
                return Some(t);
            }
            t += Duration::minutes(1);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> OffsetDateTime {
        OffsetDateTime::parse(s, &Rfc3339).unwrap()
    }

    #[test]
    fn to_rfc3339_utc_is_fixed_width_second_precision() {
        // A time with subseconds and a non-UTC offset normalizes to 20 chars ending Z.
        let dt = ts("2026-11-01T13:00:00.123456-05:00");
        let out = to_rfc3339_utc(dt);
        assert_eq!(out, "2026-11-01T18:00:00Z");
        assert_eq!(out.len(), 20);
        assert!(out.ends_with('Z'));
    }

    #[test]
    fn fixed_width_timestamps_sort_chronologically() {
        let a = to_rfc3339_utc(ts("2026-11-01T18:00:00Z"));
        let b = to_rfc3339_utc(ts("2026-11-01T18:00:30Z"));
        // Lexicographic comparison must agree with time order (the due-check relies on it).
        assert!(a < b);
    }

    #[test]
    fn parse_when_relative_adds_to_now() {
        let now = ts("2026-11-01T18:00:00Z");
        let when = parse_when("+30m", now).unwrap();
        assert_eq!(when.unix_timestamp(), now.unix_timestamp() + 30 * 60);
    }

    #[test]
    fn parse_when_relative_trims_and_handles_compound() {
        let now = ts("2026-11-01T18:00:00Z");
        let when = parse_when("  +1h30m ", now).unwrap();
        assert_eq!(when.unix_timestamp(), now.unix_timestamp() + 90 * 60);
    }

    #[test]
    fn parse_when_absolute_rfc3339() {
        let now = ts("2026-11-01T18:00:00Z");
        let when = parse_when("2026-12-25T09:00:00Z", now).unwrap();
        assert_eq!(to_rfc3339_utc(when), "2026-12-25T09:00:00Z");
    }

    #[test]
    fn parse_when_rejects_garbage() {
        let now = ts("2026-11-01T18:00:00Z");
        assert!(parse_when("tomorrow", now).is_err());
        assert!(parse_when("+0s", now).is_err()); // parse_duration rejects a zero duration
    }

    #[test]
    fn next_run_once_never_recurs() {
        let last = ts("2026-11-01T18:00:00Z");
        assert_eq!(next_run(ScheduleKind::Once, None, last), None);
    }

    #[test]
    fn next_run_interval_adds_seconds() {
        let last = ts("2026-11-01T18:00:00Z");
        let next = next_run(ScheduleKind::Interval, Some("3600"), last).unwrap();
        assert_eq!(next.unix_timestamp(), last.unix_timestamp() + 3600);
    }

    #[test]
    fn next_run_interval_bad_spec_is_none() {
        let last = ts("2026-11-01T18:00:00Z");
        assert_eq!(next_run(ScheduleKind::Interval, None, last), None);
        assert_eq!(next_run(ScheduleKind::Interval, Some("nope"), last), None);
        assert_eq!(next_run(ScheduleKind::Interval, Some("0"), last), None);
    }

    #[test]
    fn next_run_cron_every_minute_advances_by_a_minute() {
        // `* * * * *` matches every minute, so the next run is simply +1 minute.
        let last = ts("2026-11-01T18:00:00Z");
        let next = next_run(ScheduleKind::Cron, Some("* * * * *"), last).unwrap();
        assert_eq!(to_rfc3339_utc(next), "2026-11-01T18:01:00Z");
    }

    #[test]
    fn build_once_constructs_a_pending_one_shot() {
        let now = ts("2026-11-01T18:00:00Z");
        let sched = build_once(
            "id-1".into(),
            "+2h",
            "hunt",
            "find an IDOR".into(),
            &ScheduleArgs {
                max_iterations: Some(3),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        assert_eq!(sched.kind, ScheduleKind::Once);
        assert_eq!(sched.status, ScheduleStatus::Pending);
        assert_eq!(sched.command, "hunt");
        assert_eq!(sched.run_at, "2026-11-01T20:00:00Z");
        assert_eq!(sched.created, "2026-11-01T18:00:00Z");
        assert!(sched.spec.is_none());
        assert!(sched.last_run.is_none());
        // Args serialized into the blob.
        let args: ScheduleArgs = serde_json::from_str(&sched.args).unwrap();
        assert_eq!(args.max_iterations, Some(3));
        // A bad time is a friendly Err, not a panic.
        assert!(
            build_once(
                "id-2".into(),
                "whenever",
                "run",
                "x".into(),
                &ScheduleArgs::default(),
                now
            )
            .is_err()
        );
    }

    #[test]
    fn build_schedule_interval_and_anchored_and_errors() {
        let now = ts("2026-11-01T18:00:00Z");
        // --every only: interval, first fire now + interval, spec = seconds.
        let every = build_schedule(
            "i1".into(),
            Trigger {
                every_secs: Some(3600),
                ..Default::default()
            },
            "loop",
            "poll".into(),
            &ScheduleArgs::default(),
            now,
        )
        .unwrap();
        assert_eq!(every.kind, ScheduleKind::Interval);
        assert_eq!(every.spec.as_deref(), Some("3600"));
        assert_eq!(every.run_at, "2026-11-01T19:00:00Z");
        // next_run off that spec advances by the interval (what the daemon re-arms to).
        let next = next_run(every.kind, every.spec.as_deref(), ts(&every.run_at)).unwrap();
        assert_eq!(to_rfc3339_utc(next), "2026-11-01T20:00:00Z");

        // --at + --every: interval anchored at the given first-fire time.
        let anchored = build_schedule(
            "i2".into(),
            Trigger {
                at: Some("2026-12-01T09:00:00Z"),
                every_secs: Some(86400),
                ..Default::default()
            },
            "hunt",
            "daily".into(),
            &ScheduleArgs::default(),
            now,
        )
        .unwrap();
        assert_eq!(anchored.kind, ScheduleKind::Interval);
        assert_eq!(anchored.run_at, "2026-12-01T09:00:00Z");

        // Errors: no flag at all, and a zero interval.
        assert!(
            build_schedule(
                "i3".into(),
                Trigger::default(),
                "run",
                "x".into(),
                &ScheduleArgs::default(),
                now
            )
            .is_err()
        );
        assert!(
            build_schedule(
                "i4".into(),
                Trigger {
                    every_secs: Some(0),
                    ..Default::default()
                },
                "run",
                "x".into(),
                &ScheduleArgs::default(),
                now
            )
            .is_err()
        );
    }

    #[test]
    fn parse_cron_fields_and_errors() {
        // A fully-wildcard expression matches every minute.
        let c = parse_cron("* * * * *").unwrap();
        assert!(!c.dom_restricted && !c.dow_restricted);
        assert!(c.minute.iter().all(|&b| b) && c.hour.iter().all(|&b| b));

        // Ranges, lists, steps.
        let c = parse_cron("0,30 9-17 * * 1-5").unwrap();
        assert!(c.minute[0] && c.minute[30] && !c.minute[15]);
        assert!(c.hour[9] && c.hour[17] && !c.hour[8] && !c.hour[18]);
        assert!(c.dow[1] && c.dow[5] && !c.dow[0] && !c.dow[6]); // Mon..Fri
        assert!(!c.dom_restricted && c.dow_restricted);

        let c = parse_cron("*/15 * * * *").unwrap();
        assert!(c.minute[0] && c.minute[15] && c.minute[30] && c.minute[45] && !c.minute[10]);

        // `N/step` shorthand = N..=max stepped.
        let c = parse_cron("5/15 * * * *").unwrap();
        assert!(c.minute[5] && c.minute[20] && c.minute[35] && c.minute[50] && !c.minute[0]);

        // Day-of-week 7 folds into Sunday (0).
        let c = parse_cron("0 0 * * 7").unwrap();
        assert!(c.dow[0] && c.dow_restricted);

        // Nicknames.
        assert_eq!(
            parse_cron("@hourly").unwrap(),
            parse_cron("0 * * * *").unwrap()
        );
        assert_eq!(
            parse_cron("@daily").unwrap(),
            parse_cron("0 0 * * *").unwrap()
        );
        assert_eq!(
            parse_cron("@weekly").unwrap(),
            parse_cron("0 0 * * 0").unwrap()
        );

        // Errors: wrong field count + out-of-range + garbage.
        assert!(parse_cron("* * * *").is_err());
        assert!(parse_cron("60 * * * *").is_err()); // minute max 59
        assert!(parse_cron("* 24 * * *").is_err()); // hour max 23
        assert!(parse_cron("* * 0 * *").is_err()); // day-of-month min 1
        assert!(parse_cron("* * * 13 *").is_err()); // month max 12
        assert!(parse_cron("* * * * nope").is_err());
        assert!(parse_cron("*/0 * * * *").is_err()); // zero step
    }

    #[test]
    fn cron_next_after_finds_the_right_slot() {
        // Daily 09:00 UTC: from 18:00 on Nov 1 → 09:00 Nov 2.
        let daily = parse_cron("0 9 * * *").unwrap();
        let n = daily.next_after(ts("2026-11-01T18:00:00Z")).unwrap();
        assert_eq!(to_rfc3339_utc(n), "2026-11-02T09:00:00Z");
        // Strictly after: at exactly 09:00 it returns the *next* day's 09:00.
        let n2 = daily.next_after(ts("2026-11-02T09:00:00Z")).unwrap();
        assert_eq!(to_rfc3339_utc(n2), "2026-11-03T09:00:00Z");

        // Weekdays 09:00: from Fri 09:30 → Mon 09:00 (skips the weekend).
        let wd = parse_cron("0 9 * * 1-5").unwrap();
        let mon = wd.next_after(ts("2026-11-06T09:30:00Z")).unwrap(); // 2026-11-06 is a Friday
        assert_eq!(to_rfc3339_utc(mon), "2026-11-09T09:00:00Z"); // Monday

        // Every 15 min: from :07 → :15.
        let q = parse_cron("*/15 * * * *").unwrap();
        assert_eq!(
            to_rfc3339_utc(q.next_after(ts("2026-11-01T10:07:00Z")).unwrap()),
            "2026-11-01T10:15:00Z"
        );

        // dom/dow OR rule: "0 0 1 * 1" fires on the 1st OR any Monday.
        let or = parse_cron("0 0 1 * 1").unwrap();
        assert!(or.dom_restricted && or.dow_restricted);
        // From mid-day Nov 2 (a Monday) the next midnight is Nov 3? No — Nov 2 was Monday,
        // so the next match is the following Monday Nov 9 or the 1st, whichever is sooner.
        let hit = or.next_after(ts("2026-11-02T12:00:00Z")).unwrap();
        assert_eq!(to_rfc3339_utc(hit), "2026-11-09T00:00:00Z"); // next Monday 00:00

        // An impossible date terminates with None (does not loop forever).
        let never = parse_cron("0 0 30 2 *").unwrap(); // Feb 30
        assert!(never.next_after(ts("2026-11-01T00:00:00Z")).is_none());
    }

    #[test]
    fn next_run_cron_advances_to_next_match() {
        // Via the stored-spec path the daemon uses.
        let next = next_run(
            ScheduleKind::Cron,
            Some("0 9 * * *"),
            ts("2026-11-01T18:00:00Z"),
        );
        assert_eq!(to_rfc3339_utc(next.unwrap()), "2026-11-02T09:00:00Z");
        // A bad stored spec yields None (daemon marks it done rather than looping).
        assert_eq!(
            next_run(
                ScheduleKind::Cron,
                Some("nonsense"),
                ts("2026-11-01T18:00:00Z")
            ),
            None
        );
    }

    #[test]
    fn build_schedule_cron_and_exclusivity() {
        let now = ts("2026-11-01T18:00:00Z");
        let c = build_schedule(
            "c1".into(),
            Trigger {
                cron: Some("0 9 * * *"),
                ..Default::default()
            },
            "hunt",
            "daily sweep".into(),
            &ScheduleArgs::default(),
            now,
        )
        .unwrap();
        assert_eq!(c.kind, ScheduleKind::Cron);
        assert_eq!(c.spec.as_deref(), Some("0 9 * * *"));
        assert_eq!(c.run_at, "2026-11-02T09:00:00Z"); // next match, always future

        // --cron is exclusive with --at/--every, and a bad expr errors.
        assert!(
            build_schedule(
                "c2".into(),
                Trigger {
                    every_secs: Some(60),
                    cron: Some("@hourly"),
                    ..Default::default()
                },
                "run",
                "x".into(),
                &ScheduleArgs::default(),
                now
            )
            .is_err()
        );
        assert!(
            build_schedule(
                "c3".into(),
                Trigger {
                    cron: Some("bad expr"),
                    ..Default::default()
                },
                "run",
                "x".into(),
                &ScheduleArgs::default(),
                now
            )
            .is_err()
        );
    }

    #[test]
    fn schedule_args_json_round_trips_and_omits_empty() {
        let a = ScheduleArgs {
            interval: Some(60),
            max_iterations: Some(5),
            max_wall: None,
            deadline: None,
        };
        let json = serde_json::to_string(&a).unwrap();
        assert!(!json.contains("max_wall")); // skip_serializing_if keeps the blob tight
        let back: ScheduleArgs = serde_json::from_str(&json).unwrap();
        assert_eq!(a, back);
        // A missing/empty blob is the all-None default (fail-safe for an old row).
        assert_eq!(
            serde_json::from_str::<ScheduleArgs>("{}").unwrap(),
            ScheduleArgs::default()
        );
    }
}
