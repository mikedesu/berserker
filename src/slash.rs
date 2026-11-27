//! Pure logic for the interactive TUI slash-command palette (Slice 5h).
//!
//! When the operator's input starts with `/`, the TUI shows an autocomplete palette
//! instead of sending the text to the model. The command registry is **general**:
//! built-ins (`/help`, `/clear`, `/skills`, `/quit`) plus one `/<skill-name>` per
//! discovered skill. A skill command **steers the agent** — it injects a user turn so
//! the model calls the existing 5d `skill` tool (it does not force-load the runbook).
//!
//! Everything here is pure + testable; the TUI ([`crate::tui`]) owns the rendering
//! and the key event loop and calls into this module. A `/`-line whose first token
//! matches no command is **not** captured — it is sent to the model verbatim
//! ([`SlashOutcome::SendLiteral`]), so `/etc/…` paths and `/`-leading prose still work.

use std::time::Duration;

use crossterm::event::KeyCode;

use crate::skills::SkillMeta;

/// Whether a command is a built-in or a discovered skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashKind {
    Builtin,
    Skill,
}

/// One entry in the palette. `name` is **without** the leading `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: String,
    pub summary: String,
    pub kind: SlashKind,
}

/// The always-present built-in commands (name, one-line summary).
pub const BUILTINS: &[(&str, &str)] = &[
    ("help", "list the available slash commands"),
    (
        "login",
        "show the external Claude Code Console login command for Mythos",
    ),
    (
        "goal",
        "pursue a goal: run a goal-driven hunt in this session",
    ),
    (
        "loop",
        "loop a task for a duration: /loop <duration> <task> — e.g. /loop 10m keep scanning",
    ),
    (
        "compact",
        "compact now: fold the conversation into a digest to free context",
    ),
    (
        "schedule",
        "schedule jobs: /schedule list | add <when> <hunt|loop|run> <text> | rm <id>",
    ),
    ("clear", "clear the conversation (reset context)"),
    ("skills", "list the loaded hunt-skills"),
    ("quit", "exit berserker"),
];

pub const LOGIN_GUIDANCE: &str = concat!(
    "Berserker cannot perform Claude Code authentication. Leave this TUI open and run ",
    "`claude auth login --console` in another terminal. Select the Anthropic Console ",
    "account/workspace with Mythos access, then retry your turn here."
);

/// Build the command registry: the built-ins, then one `/<skill-name>` per discovered
/// skill (its summary condensed from the skill description).
pub fn build_commands(skills: &[SkillMeta]) -> Vec<SlashCommand> {
    let mut cmds: Vec<SlashCommand> = BUILTINS
        .iter()
        .map(|(n, s)| SlashCommand {
            name: (*n).to_string(),
            summary: (*s).to_string(),
            kind: SlashKind::Builtin,
        })
        .collect();
    for sk in skills {
        cmds.push(SlashCommand {
            name: sk.name.clone(),
            summary: summarize(&sk.description),
            kind: SlashKind::Skill,
        });
    }
    cmds
}

/// Condense a (possibly long, multi-sentence) skill description to a one-line summary:
/// collapse whitespace, take the first sentence, cap the length.
fn summarize(desc: &str) -> String {
    let flat = desc.split_whitespace().collect::<Vec<_>>().join(" ");
    let first = flat.split(". ").next().unwrap_or(&flat);
    let cap = 80;
    if first.chars().count() > cap {
        let mut s: String = first.chars().take(cap).collect();
        s.push('…');
        s
    } else {
        first.to_string()
    }
}

/// The commands matching `query` (the text after `/`, before any space),
/// case-insensitive: prefix matches first, then substring matches. An empty query
/// (just `/`) returns every command in registry order.
pub fn filter_commands<'a>(cmds: &'a [SlashCommand], query: &str) -> Vec<&'a SlashCommand> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return cmds.iter().collect();
    }
    let mut prefix = Vec::new();
    let mut substr = Vec::new();
    for c in cmds {
        let name = c.name.to_ascii_lowercase();
        if name.starts_with(&q) {
            prefix.push(c);
        } else if name.contains(&q) {
            substr.push(c);
        }
    }
    prefix.extend(substr);
    prefix
}

/// A parsed `/schedule` request (Slice 7c-ii). The TUI executes it against the
/// schedule store; parsing stays here (pure + tested).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleRequest {
    /// `/schedule` or `/schedule list` — show the scheduled jobs.
    List,
    /// `/schedule rm <id>` — remove a job by id.
    Rm(String),
    /// `/schedule add <when> <hunt|loop|run> <text>` — arm a one-shot job.
    Add(ScheduleAdd),
}

/// The fields of a `/schedule add` — one-shot only from the TUI (use the
/// `berserker schedule add` subcommand for budget/interval flags).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleAdd {
    pub at: String,
    pub command: String,
    pub payload: String,
}

/// What running a slash command does. The TUI maps these to effects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashOutcome {
    /// Print an informational note (no model turn). May contain `\n`.
    Note(String),
    /// Reset the conversation (`/clear`): the TUI clears the model context + the
    /// on-screen transcript and activity. The agent's system prompt survives.
    ClearContext,
    /// Quit the TUI.
    Quit,
    /// Submit this text to the model as a user turn (a skill's steering prompt).
    Steer(String),
    /// Start a goal-driven hunt in the current session (`/goal <text>`). The string is
    /// the goal. The TUI flips into hunt mode (the code-owned stop engine).
    StartGoal(String),
    /// Start a plain loop in the current session (`/loop <duration> <task>`): re-run the
    /// task each iteration until `max_wall` elapses (no stop engine). The duration is
    /// required and parsed here (same grammar as `--max-wall`).
    StartLoop { task: String, max_wall: Duration },
    /// Compact the conversation now (`/compact`): the TUI folds the settled prefix into
    /// a digest at the turn boundary, below the auto threshold, to free context.
    Compact,
    /// Manage scheduled jobs from the TUI (`/schedule list|add|rm`). The TUI runs the
    /// request against the schedule store and notes the result.
    Schedule(ScheduleRequest),
    /// Not a recognized command — send the raw input to the model verbatim.
    SendLiteral,
}

/// Parse + run a submitted `/`-line against the registry. The first whitespace token
/// after `/` is the command name; the remainder is its args. An unknown command ⇒
/// [`SlashOutcome::SendLiteral`].
pub fn dispatch(input: &str, cmds: &[SlashCommand]) -> SlashOutcome {
    let Some(rest) = input.trim_start().strip_prefix('/') else {
        return SlashOutcome::SendLiteral;
    };
    let mut parts = rest.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or("").trim();
    let args = parts.next().unwrap_or("").trim();
    if name.is_empty() {
        return SlashOutcome::SendLiteral;
    }
    match find(cmds, name) {
        Some(cmd) => run_command(cmd, args, cmds),
        None => SlashOutcome::SendLiteral,
    }
}

/// Run a resolved command with its args. Skills steer the agent; built-ins act.
pub fn run_command(cmd: &SlashCommand, args: &str, cmds: &[SlashCommand]) -> SlashOutcome {
    match cmd.kind {
        SlashKind::Skill => {
            let steer = if args.trim().is_empty() {
                format!("Use the \"{}\" skill now.", cmd.name)
            } else {
                format!("Use the \"{}\" skill now. {}", cmd.name, args.trim())
            };
            SlashOutcome::Steer(steer)
        }
        SlashKind::Builtin => match cmd.name.as_str() {
            "clear" => SlashOutcome::ClearContext,
            "quit" => SlashOutcome::Quit,
            "help" => SlashOutcome::Note(help_text(cmds)),
            "login" => SlashOutcome::Note(LOGIN_GUIDANCE.to_string()),
            "skills" => SlashOutcome::Note(skills_text(cmds)),
            "compact" => SlashOutcome::Compact,
            "goal" => {
                let goal = args.trim();
                if goal.is_empty() {
                    SlashOutcome::Note(
                        "usage: /goal <what to pursue> — e.g. /goal find an IDOR in the orders API"
                            .to_string(),
                    )
                } else {
                    SlashOutcome::StartGoal(goal.to_string())
                }
            }
            "loop" => match parse_loop(args) {
                Ok((max_wall, task)) => SlashOutcome::StartLoop { task, max_wall },
                Err(usage) => SlashOutcome::Note(usage),
            },
            "schedule" => match parse_schedule(args) {
                Ok(req) => SlashOutcome::Schedule(req),
                Err(usage) => SlashOutcome::Note(usage),
            },
            other => SlashOutcome::Note(format!("unknown built-in '/{other}'")),
        },
    }
}

/// Parse a `/schedule` args line into a [`ScheduleRequest`], or an `Err(usage)` string
/// the caller shows as a note. Grammar:
///   (empty) | `list`                         → list jobs
///   `add <when> <hunt|loop|run> <text…>`     → arm a one-shot
///   `rm <id>`                                → remove a job
pub fn parse_schedule(args: &str) -> Result<ScheduleRequest, String> {
    const USAGE: &str =
        "usage: /schedule [list] | /schedule add <when> <hunt|loop|run> <text> | /schedule rm <id>";
    let mut it = args.split_whitespace();
    match it.next() {
        None | Some("list") => Ok(ScheduleRequest::List),
        Some("rm") => {
            let id = it
                .next()
                .ok_or_else(|| "usage: /schedule rm <id>".to_string())?;
            if it.next().is_some() {
                return Err("usage: /schedule rm <id> (one id)".to_string());
            }
            Ok(ScheduleRequest::Rm(id.to_string()))
        }
        Some("add") => {
            let at = it.next().ok_or_else(|| USAGE.to_string())?;
            let command = it.next().ok_or_else(|| USAGE.to_string())?;
            if !matches!(command, "hunt" | "loop" | "run") {
                return Err(format!("mode must be hunt | loop | run (got '{command}')"));
            }
            let payload = it.collect::<Vec<_>>().join(" ");
            if payload.trim().is_empty() {
                return Err(USAGE.to_string());
            }
            Ok(ScheduleRequest::Add(ScheduleAdd {
                at: at.to_string(),
                command: command.to_string(),
                payload,
            }))
        }
        Some(other) => Err(format!("unknown /schedule action '{other}' — {USAGE}")),
    }
}

/// Parse a `/loop <duration> <task>` args line into a `(max_wall, task)` pair, or an
/// `Err(usage)` string the caller shows as a note. The duration is **required** (a plain
/// loop has no stop engine, so an unbounded one would run until Ctrl-C) and uses the same
/// grammar as `--max-wall` ([`crate::autonomy::parse_duration`]: `10m`, `180s`, `1h30m`).
pub fn parse_loop(args: &str) -> Result<(Duration, String), String> {
    const USAGE: &str = "usage: /loop <duration> <task> — e.g. /loop 10m keep scanning the API";
    let mut parts = args.trim().splitn(2, char::is_whitespace);
    let dur = parts.next().unwrap_or("").trim();
    let task = parts.next().unwrap_or("").trim();
    if dur.is_empty() || task.is_empty() {
        return Err(USAGE.to_string());
    }
    let max_wall = crate::autonomy::parse_duration(dur)
        .map_err(|e| format!("/loop duration '{dur}': {e} — {USAGE}"))?;
    Ok((max_wall, task.to_string()))
}

/// Exact (case-insensitive) command lookup by name.
pub fn find<'a>(cmds: &'a [SlashCommand], name: &str) -> Option<&'a SlashCommand> {
    let n = name.trim();
    cmds.iter().find(|c| c.name.eq_ignore_ascii_case(n))
}

fn help_text(cmds: &[SlashCommand]) -> String {
    let mut s = String::from("slash commands:");
    for c in cmds {
        s.push_str(&format!("\n  /{}  —  {}", c.name, c.summary));
    }
    s
}

fn skills_text(cmds: &[SlashCommand]) -> String {
    let skills: Vec<&SlashCommand> = cmds.iter().filter(|c| c.kind == SlashKind::Skill).collect();
    if skills.is_empty() {
        return "no hunt-skills loaded (configure --skills-dir / [skills].dirs / $BERSERKER_SKILLS_DIR)".to_string();
    }
    let mut s = format!("{} skill(s):", skills.len());
    for c in skills {
        s.push_str(&format!("\n  /{}  —  {}", c.name, c.summary));
    }
    s
}

/// What a key does while the palette is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteAction {
    Up,
    Down,
    /// Enter — run the selected command.
    Run,
    /// Tab — complete the input to the selected command name.
    Complete,
    /// Esc — close the palette (clear the input).
    Dismiss,
    /// Any other key — hand it to the editor (typing filters the list).
    Edit,
}

/// Map a key to a [`PaletteAction`] while the palette is open. (Ctrl-C is handled by
/// the caller before this — it always quits.)
pub fn palette_key(code: KeyCode) -> PaletteAction {
    match code {
        KeyCode::Up => PaletteAction::Up,
        KeyCode::Down => PaletteAction::Down,
        KeyCode::Enter => PaletteAction::Run,
        KeyCode::Tab => PaletteAction::Complete,
        KeyCode::Esc => PaletteAction::Dismiss,
        _ => PaletteAction::Edit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn skill(name: &str, desc: &str) -> SkillMeta {
        SkillMeta {
            name: name.to_string(),
            description: desc.to_string(),
            dir: PathBuf::from("/skills").join(name),
            skill_md: PathBuf::from("/skills").join(name).join("SKILL.md"),
        }
    }

    fn registry() -> Vec<SlashCommand> {
        build_commands(&[
            skill(
                "xss-hunt",
                "Find, prove, and escalate XSS. Use when the operator says test for XSS.",
            ),
            skill("write-report", "Turn a confirmed finding into a report."),
        ])
    }

    #[test]
    fn build_has_builtins_then_skills() {
        let cmds = registry();
        assert_eq!(cmds.len(), BUILTINS.len() + 2);
        assert_eq!(cmds[0].name, "help");
        assert_eq!(cmds[0].kind, SlashKind::Builtin);
        assert!(
            cmds.iter()
                .any(|c| c.name == "xss-hunt" && c.kind == SlashKind::Skill)
        );
        // Long multi-sentence descriptions condense to the first sentence.
        let xss = cmds.iter().find(|c| c.name == "xss-hunt").unwrap();
        assert_eq!(xss.summary, "Find, prove, and escalate XSS");
    }

    #[test]
    fn filter_prefix_then_substring_and_empty_lists_all() {
        let cmds = registry();
        assert_eq!(filter_commands(&cmds, "").len(), cmds.len());
        // Prefix: "s" → skills (prefix) before write-report (no "s" prefix but...).
        let s = filter_commands(&cmds, "xss");
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].name, "xss-hunt");
        // Case-insensitive + substring ("report" is a substring of write-report).
        let r = filter_commands(&cmds, "REPORT");
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].name, "write-report");
        assert!(filter_commands(&cmds, "zzz").is_empty());
    }

    #[test]
    fn dispatch_builtins() {
        let cmds = registry();
        assert_eq!(dispatch("/clear", &cmds), SlashOutcome::ClearContext);
        assert_eq!(dispatch("/quit", &cmds), SlashOutcome::Quit);
        assert_eq!(dispatch("/compact", &cmds), SlashOutcome::Compact);
        match dispatch("/login", &cmds) {
            SlashOutcome::Note(n) => {
                assert_eq!(n, LOGIN_GUIDANCE);
                assert!(n.contains("claude auth login --console"));
                assert!(n.contains("Leave this TUI open"));
            }
            other => panic!("expected login Note, got {other:?}"),
        }
        match dispatch("/help", &cmds) {
            SlashOutcome::Note(n) => {
                assert!(n.contains("/help"));
                assert!(n.contains("/login"));
                assert!(n.contains("/xss-hunt"));
            }
            other => panic!("expected Note, got {other:?}"),
        }
        match dispatch("/skills", &cmds) {
            SlashOutcome::Note(n) => {
                assert!(n.contains("/xss-hunt"));
                assert!(!n.contains("/help")); // only skills listed
            }
            other => panic!("expected Note, got {other:?}"),
        }
    }

    #[test]
    fn dispatch_skill_steers_the_agent_with_args() {
        let cmds = registry();
        assert_eq!(
            dispatch("/xss-hunt acme.com", &cmds),
            SlashOutcome::Steer("Use the \"xss-hunt\" skill now. acme.com".to_string())
        );
        assert_eq!(
            dispatch("/xss-hunt", &cmds),
            SlashOutcome::Steer("Use the \"xss-hunt\" skill now.".to_string())
        );
    }

    #[test]
    fn dispatch_goal_starts_or_shows_usage() {
        let cmds = registry();
        assert_eq!(
            dispatch("/goal find an IDOR in the orders API", &cmds),
            SlashOutcome::StartGoal("find an IDOR in the orders API".to_string())
        );
        // Bare /goal → a usage note, not a hunt with an empty goal.
        match dispatch("/goal", &cmds) {
            SlashOutcome::Note(n) => assert!(n.contains("usage"), "{n}"),
            other => panic!("expected usage Note, got {other:?}"),
        }
    }

    #[test]
    fn dispatch_loop_parses_duration_or_shows_usage() {
        let cmds = registry();
        // Duration (required) + task; the task keeps its spaces.
        match dispatch("/loop 10m keep scanning the API", &cmds) {
            SlashOutcome::StartLoop { task, max_wall } => {
                assert_eq!(task, "keep scanning the API");
                assert_eq!(max_wall, Duration::from_secs(600));
            }
            other => panic!("expected StartLoop, got {other:?}"),
        }
        // Compound duration grammar (reuses --max-wall parsing).
        match dispatch("/loop 1h30m do a thing", &cmds) {
            SlashOutcome::StartLoop { max_wall, .. } => {
                assert_eq!(max_wall, Duration::from_secs(5400));
            }
            other => panic!("expected StartLoop, got {other:?}"),
        }
        // Bare /loop → usage (duration required).
        match dispatch("/loop", &cmds) {
            SlashOutcome::Note(n) => assert!(n.contains("usage"), "{n}"),
            other => panic!("expected usage Note, got {other:?}"),
        }
        // Duration but no task → usage.
        match dispatch("/loop 10m", &cmds) {
            SlashOutcome::Note(n) => assert!(n.contains("usage"), "{n}"),
            other => panic!("expected usage Note, got {other:?}"),
        }
        // Unparseable duration → a note mentioning the duration, not a loop.
        match dispatch("/loop banana do a thing", &cmds) {
            SlashOutcome::Note(n) => assert!(n.contains("duration"), "{n}"),
            other => panic!("expected usage Note, got {other:?}"),
        }
    }

    #[test]
    fn parse_schedule_list_add_rm() {
        // List: bare, explicit, and trailing whitespace all mean list.
        assert_eq!(parse_schedule(""), Ok(ScheduleRequest::List));
        assert_eq!(parse_schedule("list"), Ok(ScheduleRequest::List));

        // Add: when + mode + payload (payload keeps its spaces).
        assert_eq!(
            parse_schedule("add +2h hunt find an IDOR in the orders API"),
            Ok(ScheduleRequest::Add(ScheduleAdd {
                at: "+2h".to_string(),
                command: "hunt".to_string(),
                payload: "find an IDOR in the orders API".to_string(),
            }))
        );

        // Rm: exactly one id.
        assert_eq!(
            parse_schedule("rm abc-123"),
            Ok(ScheduleRequest::Rm("abc-123".to_string()))
        );

        // Errors are usage strings, not panics.
        assert!(parse_schedule("add +2h bogus do a thing").is_err()); // bad mode
        assert!(parse_schedule("add +2h hunt").is_err()); // no payload
        assert!(parse_schedule("add +2h").is_err()); // no mode/payload
        assert!(parse_schedule("rm").is_err()); // no id
        assert!(parse_schedule("rm a b").is_err()); // too many
        assert!(parse_schedule("frobnicate").is_err()); // unknown action
    }

    #[test]
    fn dispatch_schedule_routes_to_outcome() {
        let cmds = registry();
        assert_eq!(
            dispatch("/schedule list", &cmds),
            SlashOutcome::Schedule(ScheduleRequest::List)
        );
        // A bad add surfaces as a usage Note (not captured as a Schedule request).
        match dispatch("/schedule add +2h bogus x", &cmds) {
            SlashOutcome::Note(n) => assert!(n.contains("hunt | loop | run"), "{n}"),
            other => panic!("expected usage Note, got {other:?}"),
        }
    }

    #[test]
    fn dispatch_unknown_or_bare_slash_sends_literal() {
        let cmds = registry();
        assert_eq!(
            dispatch("/etc/passwd is a path", &cmds),
            SlashOutcome::SendLiteral
        );
        assert_eq!(dispatch("/", &cmds), SlashOutcome::SendLiteral);
        assert_eq!(dispatch("not a command", &cmds), SlashOutcome::SendLiteral);
    }

    #[test]
    fn palette_key_mapping() {
        assert_eq!(palette_key(KeyCode::Up), PaletteAction::Up);
        assert_eq!(palette_key(KeyCode::Down), PaletteAction::Down);
        assert_eq!(palette_key(KeyCode::Enter), PaletteAction::Run);
        assert_eq!(palette_key(KeyCode::Tab), PaletteAction::Complete);
        assert_eq!(palette_key(KeyCode::Esc), PaletteAction::Dismiss);
        assert_eq!(palette_key(KeyCode::Char('x')), PaletteAction::Edit);
        assert_eq!(palette_key(KeyCode::Backspace), PaletteAction::Edit);
    }
}
