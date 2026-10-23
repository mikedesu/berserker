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

/// opencode's heuristic: ~4 characters per token.
const CHARS_PER_TOKEN: u64 = 4;
/// Share of the window kept free for the reply before compaction.
const RESERVE_SHARE: f64 = 0.15;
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
fn measured_total(u: Usage) -> u64 {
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

/// A token budget derived from a model's context window.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    /// Context window in tokens; `0` means unknown (budgeting disabled).
    pub window: u64,
}

impl Budget {
    pub fn new(window: u64) -> Self {
        Budget { window }
    }

    /// Whether a window is known (and therefore budgeting applies).
    pub fn is_known(&self) -> bool {
        self.window > 0
    }

    /// The largest request we allow before compacting: the window minus a reply
    /// reserve of `max(15%, 16k)` (just 15% when the window is too small to give
    /// up 16k). `None` when the window is unknown. Matches opencode's
    /// `calculateCeiling`.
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

    /// Whether an estimated request size has reached the ceiling (so compaction
    /// is due). Always `false` for an unknown window.
    pub fn is_due(&self, used: u64) -> bool {
        self.ceiling().is_some_and(|c| used >= c)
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
    fn ceiling_reserves_15pct_or_16k() {
        // 128k window: 15% = 19200 > 16k, so reserve 19200 → ceiling 108800.
        assert_eq!(Budget::new(128_000).ceiling(), Some(108_800));
        // 40k window: 15% = 6000 < 16k but window ≥ 32k, so reserve 16k → 24000.
        assert_eq!(Budget::new(40_000).ceiling(), Some(24_000));
        // 10k window: too small to give up 16k, so reserve 15% = 1500 → 8500.
        assert_eq!(Budget::new(10_000).ceiling(), Some(8_500));
        // Unknown window: no ceiling.
        assert_eq!(Budget::new(0).ceiling(), None);
    }

    #[test]
    fn is_due_only_with_a_known_window() {
        let b = Budget::new(128_000); // ceiling 108_800
        assert!(!b.is_due(108_799));
        assert!(b.is_due(108_800));
        assert!(b.is_due(200_000));
        // Unknown window never compacts, however large the estimate.
        assert!(!Budget::new(0).is_due(10_000_000));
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
}
