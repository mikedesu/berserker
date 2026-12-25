//! Session logging: a plain-text, redacted transcript teed to a file (Phase 4,
//! Slice 4e).
//!
//! [`LogSink`] is an [`EventSink`] that coalesces streaming reasoning/answer deltas
//! into blocks and **appends** a plain (no-ANSI) transcript to a file. Every string
//! is rendered through the shared [`RedactionChannel`] before it is written, so in
//! `--redacted` mode the file is fully masked — **fail-closed**: the log is a
//! redaction *sink* and never receives raw text (full fidelity stays only in the
//! model context + the local session DB). [`TeeSink`] fans each `EventSink` call out
//! to both the live display sink and the log, so one agent run drives both.
//!
//! The file is opened append-not-truncate (a session adds to any existing log).
//! Write failures mid-run are non-fatal (warned once, then logging goes quiet) so a
//! disk problem never breaks a hunt; an *open* failure is fatal, since `--log` is an
//! explicit request and fails fast before any model call.

use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};

use crate::agent::{ContinuationReason, EventSink};
use crate::provider::Usage;
use crate::redact::{REDACT_GLYPH, RedactionChannel};

/// Which kind of streamed block is currently accumulating (reasoning vs answer).
#[derive(PartialEq, Eq, Clone, Copy)]
enum Section {
    Reasoning,
    Answer,
}

/// An [`EventSink`] that writes a redacted plain-text transcript to a file.
pub struct LogSink {
    w: BufWriter<std::fs::File>,
    channel: Arc<RedactionChannel>,
    /// The block currently being coalesced from streaming deltas (flushed when the
    /// section changes or at a turn boundary).
    pending: Option<(Section, String)>,
    /// Set after the first write error, so we warn once and then stay quiet.
    errored: bool,
}

impl LogSink {
    /// Open `path` append-not-truncate and write a session header. Fails if the file
    /// can't be opened (an explicit `--log` request should fail fast, loudly).
    pub fn open(path: &Path, channel: Arc<RedactionChannel>, model: &str) -> Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("opening log file {}", path.display()))?;
        let mut s = LogSink {
            w: BufWriter::new(file),
            channel,
            pending: None,
            errored: false,
        };
        let redacted = s.channel.is_on();
        let stamp = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();
        s.raw_line(&format!(
            "# berserker session {stamp} · model={model} · redacted={redacted}"
        ));
        s.flush();
        Ok(s)
    }

    /// Append an operator turn. Masked **wholesale** when redacting (matching the
    /// on-screen input box / echo — not the entity detector), so the log can never
    /// contain operator free-text the screen hides.
    pub fn log_user(&mut self, text: &str) {
        self.flush_pending();
        let shown = if self.channel.is_on() {
            mask_all(text)
        } else {
            text.to_string()
        };
        for line in shown.lines() {
            self.raw_line(&format!("you> {line}"));
        }
    }

    /// Append the token/cost summary for a completed turn (mirrors the footer/CLI).
    pub fn log_tokens(&mut self, u: &Usage, model: &str) {
        self.flush_pending();
        let cost = crate::pricing::estimate_usd(model, u)
            .map(|c| format!(" · ~${c:.6}"))
            .unwrap_or_default();
        self.raw_line(&format!(
            "[tokens] prompt={} completion={} total={}{cost}",
            u.prompt_tokens, u.completion_tokens, u.total_tokens
        ));
    }

    /// Append a harness note line (e.g. a hunt assessment / verdict summary),
    /// rendered through the channel first (fail-closed, like every other write).
    /// Flushes any pending streamed block first so ordering is preserved.
    pub fn log_note(&mut self, text: &str) {
        self.flush_pending();
        let red = self.channel.render(text);
        for line in red.lines() {
            self.raw_line(line);
        }
    }

    /// Append an operator-visible harness note with the active diagnostic
    /// correlation tag. The text still passes through the transcript's normal
    /// redaction channel; the JSONL journal records only the tag and typed event.
    pub fn log_harness_note(&mut self, text: &str) {
        let tagged = crate::diagnostics::correlation_tag()
            .map(|tag| format!("[diag {tag}] {text}"))
            .unwrap_or_else(|| text.to_string());
        self.log_note(&tagged);
    }

    /// Flush any pending block and the underlying writer. Call at turn boundaries so
    /// a crash mid-session still leaves a complete transcript up to the last turn.
    pub fn flush_turn(&mut self) {
        self.flush_pending();
        self.flush();
    }

    // --- internals ------------------------------------------------------------

    /// Append `t` to the pending block, flushing first if the section changed.
    fn accumulate(&mut self, sec: Section, t: &str) {
        let same = matches!(&self.pending, Some((cur, _)) if *cur == sec);
        if same {
            if let Some((_, buf)) = &mut self.pending {
                buf.push_str(t);
            }
            return;
        }
        self.flush_pending();
        self.pending = Some((sec, t.to_string()));
    }

    /// Write the pending block (redacted) and clear it.
    fn flush_pending(&mut self) {
        let Some((sec, buf)) = self.pending.take() else {
            return;
        };
        let red = self.channel.render(&buf);
        let red = red.trim_end();
        if red.is_empty() {
            return;
        }
        match sec {
            Section::Reasoning => {
                self.raw_line("[thinking]");
                for line in red.lines() {
                    self.raw_line(line);
                }
                self.raw_line("[/thinking]");
            }
            Section::Answer => {
                for line in red.lines() {
                    self.raw_line(line);
                }
            }
        }
    }

    /// Write one line + newline. After the first failure, warn once and stay quiet
    /// (a disk problem must not take down a run).
    fn raw_line(&mut self, s: &str) {
        if self.errored {
            return;
        }
        if writeln!(self.w, "{s}").is_err() {
            self.errored = true;
            tracing::warn!("session log write failed; further logging disabled for this run");
        }
    }

    fn flush(&mut self) {
        let _ = self.w.flush();
    }
}

impl Drop for LogSink {
    fn drop(&mut self) {
        self.flush_pending();
        self.flush();
    }
}

impl EventSink for LogSink {
    fn on_reasoning(&mut self, text: &str) {
        self.accumulate(Section::Reasoning, text);
    }
    fn on_content(&mut self, text: &str) {
        self.accumulate(Section::Answer, text);
    }
    fn on_tool_call(&mut self, name: &str, args: &str) {
        self.flush_pending();
        let args = self.channel.render(args);
        self.raw_line(&format!("» {name} {}", one_line(&args, 100)));
    }
    fn on_tool_result(&mut self, name: &str, result: &str, ok: bool) {
        self.flush_pending();
        let r = self.channel.render(result);
        let line = if ok {
            format!("✓ {name}  {}", summarize(&r))
        } else {
            format!("✗ {name} failed  {}", one_line(r.trim(), 200))
        };
        self.raw_line(&line);
    }
    fn on_blocked(&mut self, name: &str, reason: &str) {
        self.flush_pending();
        let reason = self.channel.render(reason);
        self.raw_line(&format!("⚠ {name} blocked  {reason}"));
    }
    fn on_context(
        &mut self,
        used: u64,
        threshold: Option<u64>,
        window: u64,
        split: Option<crate::provider::ContextSplit>,
    ) {
        self.flush_pending();
        let fold = threshold
            .map(|t| format!(" · fold ≥ {}", fmt_tokens(t)))
            .unwrap_or_default();
        let occupancy = match split {
            Some(split) => format!(
                "{} ({} in / {} out)",
                fmt_tokens(used),
                fmt_tokens(split.input_tokens),
                fmt_tokens(split.output_tokens)
            ),
            None => fmt_tokens(used),
        };
        let body = if window > 0 {
            format!("[context] {occupancy} / {}{fold}", fmt_tokens(window))
        } else {
            format!("[context] {occupancy} tok{fold}")
        };
        self.raw_line(&body);
    }
    fn on_compaction(&mut self, folded: usize, summary_tokens: u64) {
        self.flush_pending();
        self.raw_line(&format!(
            "[compacted] folded {folded} msg(s) → ~{} tok",
            fmt_tokens(summary_tokens)
        ));
    }
    fn on_continuation(&mut self, reason: ContinuationReason, attempt: usize, limit: usize) {
        self.flush_pending();
        self.raw_line(&format!(
            "[continuing] {} ({attempt}/{limit})",
            reason.label()
        ));
    }
    fn on_trim(&mut self, dropped: usize) {
        self.flush_pending();
        self.raw_line(&format!("[trimmed] dropped {dropped} oldest msg(s)"));
    }
}

/// Fans each [`EventSink`] call out to the live display sink **and** the log, so a
/// single `agent.run` drives both. `agent::run` takes `&mut dyn EventSink`, so a
/// `&mut TeeSink` plugs straight in.
pub struct TeeSink<'a> {
    pub display: &'a mut dyn EventSink,
    pub log: &'a mut LogSink,
}

impl EventSink for TeeSink<'_> {
    fn on_reasoning(&mut self, text: &str) {
        self.display.on_reasoning(text);
        self.log.on_reasoning(text);
    }
    fn on_content(&mut self, text: &str) {
        self.display.on_content(text);
        self.log.on_content(text);
    }
    fn on_tool_call(&mut self, name: &str, args: &str) {
        self.display.on_tool_call(name, args);
        self.log.on_tool_call(name, args);
    }
    fn on_tool_result(&mut self, name: &str, result: &str, ok: bool) {
        self.display.on_tool_result(name, result, ok);
        self.log.on_tool_result(name, result, ok);
    }
    fn on_blocked(&mut self, name: &str, reason: &str) {
        self.display.on_blocked(name, reason);
        self.log.on_blocked(name, reason);
    }
    fn on_blocked_command(&mut self, name: &str, reason: &str, command: &str) {
        // The live operator surface gets the directly associated command preview.
        // The transcript already recorded the tool call through `on_tool_call`, so
        // retain its ordinary generic block line instead of duplicating arguments.
        self.display.on_blocked_command(name, reason, command);
        self.log.on_blocked(name, reason);
    }
    fn on_context(
        &mut self,
        used: u64,
        threshold: Option<u64>,
        window: u64,
        split: Option<crate::provider::ContextSplit>,
    ) {
        self.display.on_context(used, threshold, window, split);
        self.log.on_context(used, threshold, window, split);
    }
    fn on_response_usage(&mut self, usage: &crate::provider::ResponseUsage) {
        // Provisional usage is display state only; the transcript records the
        // authoritative turn total at its normal boundary.
        self.display.on_response_usage(usage);
    }
    fn on_internal_response_usage(&mut self, usage: &crate::provider::ResponseUsage) {
        // Hidden assessment/compaction traffic may advance live spend, but the
        // display keeps it out of the visible turn's I/O counters.
        self.display.on_internal_response_usage(usage);
    }
    fn on_compaction(&mut self, folded: usize, summary_tokens: u64) {
        self.display.on_compaction(folded, summary_tokens);
        self.log.on_compaction(folded, summary_tokens);
    }
    fn on_continuation(&mut self, reason: ContinuationReason, attempt: usize, limit: usize) {
        self.display.on_continuation(reason, attempt, limit);
        self.log.on_continuation(reason, attempt, limit);
    }
    fn on_trim(&mut self, dropped: usize) {
        self.display.on_trim(dropped);
        self.log.on_trim(dropped);
    }
    fn on_cost(&mut self, spent_usd: f64, cap_usd: Option<f64>) {
        // Spend is display state, not model-conversation content.
        self.display.on_cost(spent_usd, cap_usd);
    }
    fn on_cost_warning(&mut self, spent_usd: f64, cap_usd: f64, percent: u32) {
        // The display sink owns the line + Telegram notice; the transcript log
        // intentionally stays a model-conversation record.
        self.display.on_cost_warning(spent_usd, cap_usd, percent);
    }
    fn on_refusal(&mut self, category: &str) {
        self.display.on_refusal(category);
    }
}

// --- small display helpers (mirror main.rs's; kept local so the module stands
// alone — the log records the same summaries the operator sees) ----------------

/// Mask every character of each line (wholesale), preserving width — for operator
/// free-text in the log, matching the TUI input box / echo.
fn mask_all(text: &str) -> String {
    text.lines()
        .map(|l| REDACT_GLYPH.repeat(l.chars().count()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Collapse whitespace and truncate to `max` chars (with an ellipsis).
fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        let kept: String = flat.chars().take(max).collect();
        format!("{kept}…")
    } else {
        flat
    }
}

/// A one-line summary of a tool result: short single-line output inline, anything
/// larger collapsed to `(N lines)` (the log mirrors what the operator sees scroll).
fn summarize(result: &str) -> String {
    let trimmed = result.trim();
    if trimmed.is_empty() {
        return "(no output)".to_string();
    }
    let lines = trimmed.lines().count();
    if lines <= 1 && trimmed.len() <= 120 {
        one_line(trimmed, 120)
    } else {
        format!("({lines} lines)")
    }
}

/// Compact token count: `840`→"840", `128000`→"128.0k", `1048576`→"1.0M".
fn fmt_tokens(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 1_000_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::{RedactStyle, build_for};
    use std::io::Read;

    fn channel(on: bool, scope: &[&str]) -> Arc<RedactionChannel> {
        let scope: Vec<String> = scope.iter().map(|s| s.to_string()).collect();
        Arc::new(RedactionChannel::new(
            build_for(&scope, &[]),
            RedactStyle::Mask,
            on,
        ))
    }

    fn read(path: &Path) -> String {
        let mut s = String::new();
        std::fs::File::open(path)
            .unwrap()
            .read_to_string(&mut s)
            .unwrap();
        s
    }

    /// A unique temp path (no external crate); cleaned by the OS /tmp eventually.
    fn tmp(tag: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        p.push(format!("berserker-log-test-{tag}-{uniq}.txt"));
        p
    }

    #[test]
    fn coalesces_blocks_and_labels_events() {
        let path = tmp("coalesce");
        {
            let mut log = LogSink::open(&path, channel(false, &[]), "deepseek-flash").unwrap();
            log.log_user("do the thing");
            log.on_reasoning("think");
            log.on_reasoning("ing more"); // same section ⇒ one block
            log.on_tool_call("shell", "ls -la"); // flushes the thinking block
            log.on_tool_result("shell", "a\nb\nc", true);
            log.on_content("the ");
            log.on_content("answer"); // answer block, flushed on drop
        }
        let out = read(&path);
        assert!(out.contains("# berserker session"), "no header: {out}");
        assert!(out.contains("you> do the thing"), "{out}");
        assert!(
            out.contains("[thinking]\nthinking more\n[/thinking]"),
            "{out}"
        );
        assert!(out.contains("» shell ls -la"), "{out}");
        assert!(out.contains("✓ shell  (3 lines)"), "{out}");
        assert!(out.contains("the answer"), "{out}");
    }

    #[test]
    fn redacted_log_masks_sensitive_and_user_text() {
        let path = tmp("redacted");
        {
            let mut log =
                LogSink::open(&path, channel(true, &["acme.com"]), "deepseek-flash").unwrap();
            log.log_user("attack projectzeta portal"); // operator free-text ⇒ wholesale
            log.on_content("found admin@acme.com at https://acme.com/login");
            log.flush_turn();
        }
        let out = read(&path);
        assert!(
            out.contains("redacted=true"),
            "header should note redaction: {out}"
        );
        // Operator free-text masked wholesale (even non-entity words).
        assert!(
            !out.contains("projectzeta") && !out.contains("portal"),
            "user leaked: {out}"
        );
        // Agent output: entities masked, prose kept.
        assert!(
            !out.contains("acme") && !out.contains("http"),
            "entity leaked: {out}"
        );
        assert!(out.contains("found "), "prose should survive: {out}");
    }

    #[test]
    fn tee_keeps_blocked_command_on_live_surface_without_duplicating_it_in_log() {
        #[derive(Default)]
        struct Display(Vec<(String, String, String)>);
        impl EventSink for Display {
            fn on_blocked_command(&mut self, name: &str, reason: &str, command: &str) {
                self.0.push((name.into(), reason.into(), command.into()));
            }
        }

        let path = tmp("blocked-command");
        let mut display = Display::default();
        {
            let mut log = LogSink::open(&path, channel(false, &[]), "fixture").unwrap();
            let mut tee = TeeSink {
                display: &mut display,
                log: &mut log,
            };
            tee.on_blocked_command("shell", "catastrophic command", "PRIVATE_BLOCKED_COMMAND");
        }

        assert_eq!(
            display.0,
            [(
                "shell".into(),
                "catastrophic command".into(),
                "PRIVATE_BLOCKED_COMMAND".into(),
            )]
        );
        let out = read(&path);
        assert!(out.contains("shell blocked  catastrophic command"), "{out}");
        assert!(!out.contains("PRIVATE_BLOCKED_COMMAND"), "{out}");
    }

    #[test]
    fn off_channel_writes_full_fidelity() {
        let path = tmp("full");
        {
            let mut log =
                LogSink::open(&path, channel(false, &["acme.com"]), "deepseek-flash").unwrap();
            log.on_content("visit https://acme.com now");
            log.flush_turn();
        }
        assert!(read(&path).contains("https://acme.com"));
    }

    #[test]
    fn append_not_truncate() {
        let path = tmp("append");
        {
            let mut log = LogSink::open(&path, channel(false, &[]), "m").unwrap();
            log.on_content("first");
        }
        {
            let mut log = LogSink::open(&path, channel(false, &[]), "m").unwrap();
            log.on_content("second");
        }
        let out = read(&path);
        assert!(
            out.contains("first") && out.contains("second"),
            "second run truncated: {out}"
        );
        // Two headers ⇒ appended, not overwritten.
        assert_eq!(out.matches("# berserker session").count(), 2, "{out}");
    }

    struct Count {
        reasoning: usize,
        content: usize,
    }
    impl EventSink for Count {
        fn on_reasoning(&mut self, _t: &str) {
            self.reasoning += 1;
        }
        fn on_content(&mut self, _t: &str) {
            self.content += 1;
        }
    }

    #[test]
    fn tee_forwards_to_both() {
        let path = tmp("tee");
        let mut display = Count {
            reasoning: 0,
            content: 0,
        };
        {
            let mut log = LogSink::open(&path, channel(false, &[]), "m").unwrap();
            let mut tee = TeeSink {
                display: &mut display,
                log: &mut log,
            };
            tee.on_reasoning("r");
            tee.on_content("c");
            tee.on_content("c2");
        }
        assert_eq!(display.reasoning, 1);
        assert_eq!(display.content, 2);
        let out = read(&path);
        assert!(
            out.contains("[thinking]") && out.contains("cc2"),
            "log missing content: {out}"
        );
    }
}
