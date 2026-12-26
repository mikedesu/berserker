//! Manual, model-callable compaction surfaces (Slice 7a-ii): the `compact` tool
//! (schedule a fold at the next turn boundary) and the read-only `context_usage`
//! tool (report how much of the context window is in use). Both are thin shims over
//! the shared [`CompactSignals`](crate::agent::CompactSignals) that the run loop
//! owns — a tool cannot mutate the conversation, so `compact` only *sets a flag* the
//! loop honors between turns (never mid-turn), and `context_usage` only *reads* the
//! loop's last published estimate. See `ROADMAP.md` Slice 7a.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;

use super::{Tool, ToolCtx, ToolError};

/// Minimum percentage of a known context window that must be occupied before
/// the model-callable `compact` tool schedules a fold. Prevents hallucinated
/// premature self-compaction (for example at 9% of a 1M window) while keeping
/// operator-initiated `/compact` unrestricted.
pub const DEFAULT_MIN_COMPACT_FILL_PERCENT: u64 = 50;

/// `compact` — fold the settled prefix into a digest at the next turn boundary.
/// Sets the shared request flag the run loop checks each iteration, subject to
/// an optional fill floor when the context window is known.
pub struct CompactTool {
    requested: Arc<AtomicBool>,
    last_used: Option<Arc<AtomicU64>>,
    window: u64,
    min_fill_percent: u64,
}

impl CompactTool {
    pub fn new(requested: Arc<AtomicBool>) -> Self {
        CompactTool {
            requested,
            last_used: None,
            window: 0,
            min_fill_percent: 0,
        }
    }

    /// Construct `compact` with a code-enforced fill floor against the active
    /// context window (`window == 0` disables the floor for unknown windows).
    pub fn with_guard(requested: Arc<AtomicBool>, last_used: Arc<AtomicU64>, window: u64) -> Self {
        CompactTool {
            requested,
            last_used: Some(last_used),
            window,
            min_fill_percent: DEFAULT_MIN_COMPACT_FILL_PERCENT,
        }
    }
}

#[async_trait]
impl Tool for CompactTool {
    fn name(&self) -> &str {
        "compact"
    }
    fn description(&self) -> &str {
        "Compact this conversation: fold the older, settled messages into a short \
         summary digest to free up context space, keeping the recent turns verbatim. \
         Call `context_usage` first and only self-compact when context is genuinely \
         near capacity (for example >75% of the active window) or when the operator \
         explicitly asks you to compact. The fold happens at the next turn boundary \
         (not instantly), so this returns right away; the raw history is preserved \
         and summarized, and nothing is lost. Takes no arguments."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }
    async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<String, ToolError> {
        if self.window > 0 && self.min_fill_percent > 0 {
            let used = self
                .last_used
                .as_ref()
                .map(|u| u.load(Ordering::Relaxed))
                .unwrap_or(0);
            if used.saturating_mul(100) < self.window.saturating_mul(self.min_fill_percent) {
                let pct = (used as f64 / self.window as f64) * 100.0;
                return Ok(format!(
                    "Compaction skipped: context is only {pct:.1}% full (~{used} of {} \
                     tokens), below the {}% self-compaction floor. Continue working without \
                     compacting; automatic compaction will trigger near capacity.",
                    self.window, self.min_fill_percent
                ));
            }
        }
        self.requested.store(true, Ordering::Relaxed);
        Ok(
            "Compaction scheduled: the conversation will be folded into a digest at the \
            next turn boundary. Older messages are summarized and the recent turns kept; \
            nothing is lost."
                .to_string(),
        )
    }
}

/// `context_usage` — read-only report of how much of the context window is in use.
/// Reads the estimate the run loop publishes each iteration (the model cannot see the
/// display-only `[context]` line otherwise).
pub struct ContextUsageTool {
    last_used: Arc<AtomicU64>,
    window: u64,
}

impl ContextUsageTool {
    pub fn new(last_used: Arc<AtomicU64>, window: u64) -> Self {
        ContextUsageTool { last_used, window }
    }
}

#[async_trait]
impl Tool for ContextUsageTool {
    fn name(&self) -> &str {
        "context_usage"
    }
    fn description(&self) -> &str {
        "Report how much of your context window is currently in use: the estimated \
         tokens used, the window size, and the percentage. Use it to decide whether to \
         `compact`, or to tell the operator how full the context is. Read-only; takes \
         no arguments."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }
    async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<String, ToolError> {
        Ok(format_usage(
            self.last_used.load(Ordering::Relaxed),
            self.window,
        ))
    }
}

/// Human-readable context-usage line. `window == 0` ⇒ unknown window (no percentage).
/// Pure, so it is unit-tested directly.
fn format_usage(used: u64, window: u64) -> String {
    if window == 0 {
        format!(
            "Context in use: ~{used} tokens (estimated). The context window size is not \
             configured, so no percentage is available."
        )
    } else {
        let pct = (used as f64 / window as f64) * 100.0;
        format!("Context in use: ~{used} of {window} tokens ({pct:.1}% of the window).")
    }
}

#[cfg(test)]
mod tests {
    use super::{CompactTool, ContextUsageTool, format_usage};
    use crate::tools::{Tool, ToolCtx};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::Duration;

    fn ctx() -> ToolCtx {
        ToolCtx {
            workdir: std::env::temp_dir(),
            shell: "sh".into(),
            default_timeout: Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn compact_sets_the_flag_and_returns_scheduled() {
        let flag = Arc::new(AtomicBool::new(false));
        let tool = CompactTool::new(flag.clone());
        let out = tool.execute(serde_json::json!({}), &ctx()).await.unwrap();
        assert!(flag.load(Ordering::Relaxed), "the request flag is set");
        assert!(out.to_lowercase().contains("scheduled"));
    }

    #[tokio::test]
    async fn compact_guard_blocks_premature_self_compaction() {
        let flag = Arc::new(AtomicBool::new(false));
        let used = Arc::new(AtomicU64::new(94_700));
        let tool = CompactTool::with_guard(flag.clone(), used, 1_048_576);
        let out = tool.execute(serde_json::json!({}), &ctx()).await.unwrap();
        assert!(
            !flag.load(Ordering::Relaxed),
            "guard must reject premature self-compaction at 9%"
        );
        assert!(out.contains("skipped"), "unexpected output: {out}");
        assert!(out.contains("9.0%"), "should report real fill: {out}");
    }

    #[tokio::test]
    async fn compact_guard_allows_above_floor_and_unknown_window() {
        let flag = Arc::new(AtomicBool::new(false));
        let used = Arc::new(AtomicU64::new(600_000));
        let tool = CompactTool::with_guard(flag.clone(), used, 1_048_576);
        let out = tool.execute(serde_json::json!({}), &ctx()).await.unwrap();
        assert!(
            flag.load(Ordering::Relaxed),
            "57% >= 50% floor must schedule"
        );
        assert!(out.to_lowercase().contains("scheduled"));

        let flag2 = Arc::new(AtomicBool::new(false));
        let used2 = Arc::new(AtomicU64::new(100));
        let tool2 = CompactTool::with_guard(flag2.clone(), used2, 0);
        tool2.execute(serde_json::json!({}), &ctx()).await.unwrap();
        assert!(
            flag2.load(Ordering::Relaxed),
            "unknown window (0) keeps compact enabled"
        );
    }

    #[tokio::test]
    async fn context_usage_reports_used_window_and_percent() {
        let tool = ContextUsageTool::new(Arc::new(AtomicU64::new(250_000)), 1_000_000);
        let out = tool.execute(serde_json::json!({}), &ctx()).await.unwrap();
        assert!(out.contains("250000"));
        assert!(out.contains("1000000"));
        assert!(out.contains("25.0%"));
    }

    #[test]
    fn format_usage_unknown_window_has_no_percent() {
        let s = format_usage(1234, 0);
        assert!(s.contains("1234"));
        assert!(!s.contains('%'), "no percentage without a known window");
    }
}
