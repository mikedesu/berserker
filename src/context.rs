//! Token budgeting against the model's context window.
//!
//! We never tokenize the whole transcript. The provider already reports real
//! token usage per turn (`StreamEvent::Usage`), so we **anchor** on the last
//! assistant turn's measured total and estimate only the text added since with a
//! cheap `len/4` heuristic. This mirrors opencode
//! (`packages/core/src/util/token.ts` is literally `len/4`;
//! `session/compaction.ts` anchors on measured usage + estimates the tail).
//!
//! The **ceiling** is the window minus a reply reserve; compaction (Slice 2b) is
//! **due** when the estimate reaches it. An unknown window (`0`) never triggers
//! auto-compaction — a fail-safe, since guessing a limit risks truncating real
//! context.

use crate::provider::{Message, Usage};

/// Strategy used when context reaches the compaction threshold or `/compact` is invoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContextMode {
    /// Summarize the settled prefix via an LLM call into a structured digest.
    #[default]
    Summarize,
    /// Losslessly close the current window in SQLite and open a fresh window
    /// retaining `seq == 0`, pinned messages (up to 16k tokens), and a window header.
    Rotate,
}

impl ContextMode {
    pub const ALL: [&'static str; 2] = ["summarize", "rotate"];

    pub fn as_str(self) -> &'static str {
        match self {
            ContextMode::Summarize => "summarize",
            ContextMode::Rotate => "rotate",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "summarize" => Some(ContextMode::Summarize),
            "rotate" => Some(ContextMode::Rotate),
            _ => None,
        }
    }
}

impl std::fmt::Display for ContextMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// opencode's heuristic: ~4 characters per token.
const CHARS_PER_TOKEN: u64 = 4;
/// Share of the window kept free for the reply before compaction (3% -> ~97% ceiling).
const RESERVE_SHARE: f64 = 0.03;
/// Floor on that reserve, unless the window is too small to give it up.
const RESERVE_MIN: u64 = 16_000;

/// Estimate a string's token count as `ceil(len / 4)` (conservative: a slight
/// over-estimate compacts marginally early rather than overflowing).
pub fn estimate(text: &str) -> u64 {
    (text.len() as u64).div_ceil(CHARS_PER_TOKEN)
}

/// Estimate one message's tokens across every field sent on the wire.
pub fn estimate_message(m: &Message) -> u64 {
    let mut n = estimate(&m.role);
    if let Some(c) = &m.content {
        n += estimate(c);
    }
    if let Some(calls) = &m.tool_calls {
        for c in calls {
            n += estimate(&c.function.name) + estimate(&c.function.arguments);
        }
    }
    if let Some(id) = &m.tool_call_id {
        n += estimate(id);
    }
    if let Some(r) = &m.reasoning_content {
        n += estimate(r);
    }
    n
}

/// The provider's measured total for a turn, tolerating providers that report
/// only the split (prompt + completion) without a `total`.
pub fn measured_total(u: Usage) -> u64 {
    if u.total_tokens > 0 {
        u.total_tokens
    } else {
        u.prompt_tokens + u.completion_tokens
    }
}

/// Estimated size of the next request. With an `anchor` (the last assistant
/// turn's measured usage, which already includes the system prompt and all
/// earlier history), it is that total plus a `len/4` estimate of `tail` — the
/// messages appended since. With no anchor yet (first request, or just after a
/// resume before any new response), nothing is measured, so the whole prompt is
/// estimated: `system_tokens` plus every message in `tail`.
pub fn estimate_used(system_tokens: u64, anchor: Option<Usage>, tail: &[Message]) -> u64 {
    let tail_tokens: u64 = tail.iter().map(estimate_message).sum();
    match anchor {
        Some(u) => measured_total(u) + tail_tokens,
        None => system_tokens + tail_tokens,
    }
}

/// Choose where to fold the transcript: the **oldest** boundary strictly after
/// `covers` whose verbatim tail (`messages[boundary..]`) still fits `keep` tokens
/// — i.e. keep as close to `keep` tokens of the newest conversation verbatim as
/// possible, fold everything older. If no tail fits (the final turn alone exceeds
/// `keep`), the newest boundary (keep only that turn). `None` when there is no
/// boundary after `covers`, so nothing can be folded safely.
///
/// A boundary may sit anywhere **except immediately before a `tool` result**: a
/// tool result must stay with the assistant tool-call it answers, and forbidding
/// a split there also guarantees the folded prefix never ends on an unanswered
/// tool-call (which the API would reject). This splits an agentic transcript —
/// one user task, then many assistant/tool turns — not just at user messages.
pub fn fold_split(messages: &[Message], covers: usize, keep: u64) -> Option<usize> {
    let boundaries: Vec<usize> = (covers + 1..messages.len())
        .filter(|&i| messages[i].role != "tool")
        .collect();
    let newest = *boundaries.last()?;
    for b in boundaries {
        let tail: u64 = messages[b..].iter().map(estimate_message).sum();
        if tail <= keep {
            return Some(b);
        }
    }
    Some(newest)
}

/// Tier-1 mechanical trim: drop the oldest messages after `head` (the kept lead —
/// the system message plus any digest) until the estimated total fits `target`,
/// never splitting a `tool` result from the assistant call it answers, and always
/// keeping at least the newest turn. Returns the number of messages dropped.
///
/// This is the fallback when a semantic fold is unavailable or the estimate lagged
/// the real size; it shapes only the request being sent, never the stored
/// transcript. Lossy by design — the dropped turns are in neither a digest nor the
/// request.
pub fn trim_to_fit(full: &mut Vec<Message>, head: usize, target: u64) -> usize {
    let mut dropped = 0;
    while full.iter().map(estimate_message).sum::<u64>() > target {
        if full.len() <= head + 1 {
            break; // keep the lead plus at least the newest turn
        }
        // Start of the second group after `head` (skip the first group's trailing
        // tool results); draining `[head..next]` removes the whole oldest group,
        // so a kept tool result never loses its assistant call.
        let mut next = head + 1;
        while next < full.len() && full[next].role == "tool" {
            next += 1;
        }
        if next >= full.len() {
            break; // only one group remains after the lead; keep it
        }
        dropped += next - head;
        full.drain(head..next);
    }
    dropped
}

/// A token budget derived from a model's context window and an optional operator
/// fold threshold.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    /// Context window in tokens; `0` means unknown (no window ceiling).
    pub window: u64,
    /// Operator fold threshold in tokens; `0` means unset (fold at the ceiling).
    pub compact_at: u64,
}

impl Budget {
    pub fn new(window: u64) -> Self {
        Budget {
            window,
            compact_at: 0,
        }
    }

    /// Set the fold threshold (capped by the ceiling; `0` = ceiling only).
    pub fn with_compact_at(mut self, compact_at: u64) -> Self {
        self.compact_at = compact_at;
        self
    }

    /// Whether the context window is known.
    pub fn is_known(&self) -> bool {
        self.window > 0
    }

    /// Whether budgeting applies at all: a known window, or an explicit threshold.
    pub fn is_active(&self) -> bool {
        self.window > 0 || self.compact_at > 0
    }

    /// The window-derived safety ceiling: the window minus a reply reserve of
    /// `max(3%, 16k)` (just 3% when the window is too small to give up 16k).
    /// `None` when the window is unknown. Gives ~97% on 1M+ windows while keeping
    /// a 16k reply floor on smaller windows.
    pub fn ceiling(&self) -> Option<u64> {
        if self.window == 0 {
            return None;
        }
        let share = (self.window as f64 * RESERVE_SHARE) as u64;
        let reserve = if self.window >= 2 * RESERVE_MIN {
            share.max(RESERVE_MIN)
        } else {
            share
        };
        Some(self.window.saturating_sub(reserve))
    }

    /// The effective compaction threshold: `min(ceiling, compact_at)`. The ceiling
    /// always caps an explicit `compact_at`; an explicit `compact_at` applies even
    /// when the window (hence the ceiling) is unknown; neither set ⇒ `None` (no
    /// automatic compaction — the fail-safe).
    pub fn threshold(&self) -> Option<u64> {
        let compact_at = (self.compact_at > 0).then_some(self.compact_at);
        match (self.ceiling(), compact_at) {
            (Some(c), Some(a)) => Some(c.min(a)),
            (Some(c), None) => Some(c),
            (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    /// Whether an estimated request size has reached the effective threshold (so
    /// compaction is due). Always `false` when no threshold is set.
    pub fn is_due(&self, used: u64) -> bool {
        self.threshold().is_some_and(|t| used >= t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{FunctionCall, ToolCall};

    fn usage(prompt: u64, completion: u64, total: u64) -> Usage {
        Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: total,
            ..Default::default()
        }
    }

    #[test]
    fn estimate_is_len_over_four_ceil() {
        assert_eq!(estimate(""), 0);
        assert_eq!(estimate("abcd"), 1);
        assert_eq!(estimate("abcde"), 2); // ceil(5/4)
    }

    #[test]
    fn estimate_message_covers_all_wire_fields() {
        let m = Message::assistant_tool_calls(
            Some("hi".into()),
            vec![ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "shell".into(),
                    arguments: r#"{"command":"ls"}"#.into(),
                },
            }],
        )
        .with_reasoning(Some("thinking".into()));
        // role+content+name+args+reasoning all contribute something.
        assert!(estimate_message(&m) >= estimate("assistant") + estimate("shell"));
    }

    #[test]
    fn ceiling_reserves_3pct_or_16k() {
        // 1M binary window: 3% = 31457 > 16k, so reserve 31457 -> ceiling 1_017_119 (~97%).
        assert_eq!(Budget::new(1_048_576).ceiling(), Some(1_017_119));
        // 1M decimal window: 3% = 30000 > 16k -> ceiling 970_000 (97%).
        assert_eq!(Budget::new(1_000_000).ceiling(), Some(970_000));
        // 128k window: 3% = 3840 < 16k, so reserve 16k -> ceiling 112_000.
        assert_eq!(Budget::new(128_000).ceiling(), Some(112_000));
        // 40k window: 3% = 1200 < 16k and window >= 32k, so reserve 16k -> 24_000.
        assert_eq!(Budget::new(40_000).ceiling(), Some(24_000));
        // 10k window: too small to give up 16k, so reserve 3% = 300 -> 9_700.
        assert_eq!(Budget::new(10_000).ceiling(), Some(9_700));
        // Unknown window: no ceiling.
        assert_eq!(Budget::new(0).ceiling(), None);
    }

    #[test]
    fn is_due_only_with_a_known_window() {
        let b = Budget::new(128_000); // ceiling 112_000
        assert!(!b.is_due(111_999));
        assert!(b.is_due(112_000));
        assert!(b.is_due(200_000));
        // Unknown window never compacts, however large the estimate.
        assert!(!Budget::new(0).is_due(10_000_000));
    }

    #[test]
    fn fold_split_splits_anywhere_but_before_a_tool_result() {
        // user, assistant, tool, assistant — index 2 (tool) is never a boundary.
        let m = vec![
            Message::user("the task"),
            Message::assistant("calling a tool"),
            Message::tool("c1", "tool output"),
            Message::assistant("final answer"),
        ];
        // Large keep: oldest safe boundary is the assistant at 1 (not 0, not 2).
        assert_eq!(fold_split(&m, 0, 10_000), Some(1));
        // Tiny keep: nothing fits → newest safe boundary (3); 2 is a tool result.
        assert_eq!(fold_split(&m, 0, 1), Some(3));
        // From covers=1 the only boundary is 3 (2 is a tool result).
        assert_eq!(fold_split(&m, 1, 10_000), Some(3));
        // Nothing after the last message → cannot fold.
        assert_eq!(fold_split(&m, 3, 10_000), None);
    }

    #[test]
    fn trim_to_fit_drops_oldest_groups_keeping_tool_pairs() {
        // lead=[system]; groups after it: (a1,tool), (a2,tool), (a3).
        let mut full = vec![
            Message::system("sys"),
            Message::assistant("a1 calling a tool now"),
            Message::tool("c1", "result one, padded ............................"),
            Message::assistant("a2 calling a tool now"),
            Message::tool("c2", "result two, padded ............................"),
            Message::assistant("a3 the final answer ............................"),
        ];
        // Target fits the lead + the newest turn (+1), forcing the two older groups out.
        let target = estimate_message(&full[0]) + estimate_message(&full[5]) + 1;
        let dropped = trim_to_fit(&mut full, 1, target);
        assert_eq!(dropped, 4); // (a1,tool) + (a2,tool)
        assert_eq!(full.len(), 2);
        assert_eq!(full[0].role, "system");
        assert_ne!(full[1].role, "tool"); // a tool result never leads the kept tail
        assert!(full[1].content.as_deref().unwrap().starts_with("a3"));
        assert!(full.iter().map(estimate_message).sum::<u64>() <= target);
    }

    #[test]
    fn trim_to_fit_keeps_the_last_turn_even_if_over_target() {
        let mut full = vec![
            Message::system("s"),
            Message::assistant("one big turn that cannot be dropped ............"),
        ];
        assert_eq!(trim_to_fit(&mut full, 1, 1), 0); // only one group after the lead
        assert_eq!(full.len(), 2);
    }

    #[test]
    fn threshold_is_min_of_ceiling_and_compact_at() {
        // 1M window (ceiling 1_017_119) + compact_at 800k -> fold at 800k.
        let b = Budget::new(1_048_576).with_compact_at(800_000);
        assert_eq!(b.ceiling(), Some(1_017_119));
        assert_eq!(b.threshold(), Some(800_000));
        assert!(b.is_due(800_000));
        assert!(!b.is_due(799_999));
        // A small window's ceiling still caps a large compact_at.
        let b = Budget::new(128_000).with_compact_at(800_000);
        assert_eq!(b.threshold(), Some(112_000));
        // Unknown window + explicit threshold → fold at that threshold.
        let b = Budget::new(0).with_compact_at(200_000);
        assert_eq!(b.ceiling(), None);
        assert_eq!(b.threshold(), Some(200_000));
        assert!(b.is_due(200_000));
        // Nothing set → never due, not active.
        assert_eq!(Budget::new(0).threshold(), None);
        assert!(!Budget::new(0).is_active());
        assert!(Budget::new(0).with_compact_at(100).is_active());
        assert!(Budget::new(128_000).is_active());
    }

    #[test]
    fn estimate_used_anchors_on_measured_total() {
        let tail = [Message::tool("c1", "some tool output here")];
        let tail_est = estimate_message(&tail[0]);
        // With an anchor, the measured total already covers system + history.
        assert_eq!(
            estimate_used(9999, Some(usage(1000, 50, 1050)), &tail),
            1050 + tail_est
        );
        // Provider reported no total → fall back to prompt + completion.
        assert_eq!(
            estimate_used(9999, Some(usage(1000, 50, 0)), &tail),
            1050 + tail_est
        );
        // No anchor yet → estimate the whole prompt, system included.
        assert_eq!(estimate_used(300, None, &tail), 300 + tail_est);
    }

    #[test]
    fn context_mode_parses_and_formats() {
        assert_eq!(ContextMode::default(), ContextMode::Summarize);
        assert_eq!(
            ContextMode::parse("summarize"),
            Some(ContextMode::Summarize)
        );
        assert_eq!(ContextMode::parse("ROTATE"), Some(ContextMode::Rotate));
        assert_eq!(ContextMode::parse("  rotate "), Some(ContextMode::Rotate));
        assert_eq!(ContextMode::parse("bogus"), None);
        assert_eq!(ContextMode::Summarize.as_str(), "summarize");
        assert_eq!(ContextMode::Rotate.as_str(), "rotate");
    }
}
