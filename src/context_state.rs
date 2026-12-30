//! Diff-only dynamic world-state tracking (`<runtime_state_update>`, Slice C4).
//!
//! Injecting mutable session state (such as a mid-run `set_rate` change, context
//! window rotation, or guidance update) into the system prompt invalidates the
//! token-0 KV prefix cache on local `llama.cpp` / GDN servers and frontier APIs.
//! Instead, [`WorldStateSnapshot`] captures mutable runtime metadata and emits
//! a `<runtime_state_update>` user-context block ONLY on turn 1, after a window
//! rotation (full baseline), or when one or more fields actually changed (diff-only).
//! Steady-state turns emit `None` (zero extra tokens, 100% static prefix cache).

use std::sync::{Arc, Mutex};

use crate::tools::http::RateDial;

/// Snapshot of mutable session metadata at the start of a provider request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldStateSnapshot {
    pub cwd: String,
    pub window_id: String,
    pub rate_per_sec: String,
    pub read_only: bool,
    pub slayer: bool,
    pub compact_threshold: Option<u64>,
    pub guidance: Option<String>,
}

impl WorldStateSnapshot {
    pub fn new(
        cwd: impl Into<String>,
        window_id: impl Into<String>,
        rate_per_sec: f64,
        read_only: bool,
        slayer: bool,
        compact_threshold: Option<u64>,
        guidance: Option<String>,
    ) -> Self {
        Self {
            cwd: cwd.into(),
            window_id: window_id.into(),
            rate_per_sec: format_rate(rate_per_sec),
            read_only,
            slayer,
            compact_threshold,
            guidance: guidance
                .map(|g| g.trim().to_string())
                .filter(|g| !g.is_empty()),
        }
    }

    /// Compare `self` against `prev`:
    /// - `None` (turn 1) or `prev.window_id != self.window_id` (post-rotation)
    ///   emits a full baseline `<runtime_state_update>` block.
    /// - Identical consecutive snapshots return `None` (zero extra tokens).
    /// - Otherwise emits `<runtime_state_update>` containing ONLY changed fields.
    pub fn render_diff(&self, prev: Option<&Self>) -> Option<String> {
        let full_baseline = match prev {
            None => true,
            Some(old) if old.window_id != self.window_id => true,
            Some(old) if old == self => return None,
            Some(_) => false,
        };

        if full_baseline {
            return Some(self.render_baseline());
        }

        let old = prev.expect("checked Some above");
        let mut lines = Vec::new();
        if self.cwd != old.cwd {
            lines.push(format!("cwd: {}", self.cwd));
        }
        if self.window_id != old.window_id {
            lines.push(format!("window_id: {}", self.window_id));
        }
        if self.rate_per_sec != old.rate_per_sec {
            lines.push(format!("rate_per_sec: {}", self.rate_per_sec));
        }
        if self.read_only != old.read_only {
            lines.push(format!("read_only: {}", self.read_only));
        }
        if self.slayer != old.slayer {
            lines.push(format!("slayer: {}", self.slayer));
        }
        if self.compact_threshold != old.compact_threshold {
            lines.push(format!(
                "compact_threshold: {}",
                format_threshold(self.compact_threshold)
            ));
        }
        if self.guidance != old.guidance {
            lines.push(format!(
                "guidance: {}",
                self.guidance.as_deref().unwrap_or("none")
            ));
        }

        if lines.is_empty() {
            None
        } else {
            Some(format!(
                "<runtime_state_update>\n{}\n</runtime_state_update>",
                lines.join("\n")
            ))
        }
    }

    fn render_baseline(&self) -> String {
        let mut lines = vec![
            format!("cwd: {}", self.cwd),
            format!("window_id: {}", self.window_id),
            format!("rate_per_sec: {}", self.rate_per_sec),
            format!("read_only: {}", self.read_only),
            format!("slayer: {}", self.slayer),
            format!(
                "compact_threshold: {}",
                format_threshold(self.compact_threshold)
            ),
        ];
        if let Some(guidance) = self.guidance.as_deref() {
            lines.push(format!("guidance: {guidance}"));
        }
        format!(
            "<runtime_state_update>\n{}\n</runtime_state_update>",
            lines.join("\n")
        )
    }
}

/// Live sources sampled by [`crate::agent::Agent`] before each provider request.
#[derive(Clone, Default)]
pub struct WorldStateConfig {
    pub rate_dial: Option<RateDial>,
    pub fixed_rate: f64,
    pub read_only: bool,
    pub slayer: bool,
    pub guidance: Arc<Mutex<Option<String>>>,
}

impl WorldStateConfig {
    pub fn new(
        rate_dial: Option<RateDial>,
        fixed_rate: f64,
        read_only: bool,
        slayer: bool,
    ) -> Self {
        Self {
            rate_dial,
            fixed_rate,
            read_only,
            slayer,
            guidance: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_guidance_handle(mut self, guidance: Arc<Mutex<Option<String>>>) -> Self {
        self.guidance = guidance;
        self
    }

    pub fn current_rate(&self) -> f64 {
        match &self.rate_dial {
            Some(dial) => dial.rate(),
            None => self.fixed_rate,
        }
    }

    pub fn current_guidance(&self) -> Option<String> {
        self.guidance
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

pub fn format_rate(rate: f64) -> String {
    if !rate.is_finite() || rate <= 0.0 {
        return "unlimited".to_string();
    }
    let formatted = format!("{rate:.3}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    trimmed.to_string()
}

fn format_threshold(threshold: Option<u64>) -> String {
    match threshold {
        Some(tokens) => format!("{tokens}"),
        None => "none".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot() -> WorldStateSnapshot {
        WorldStateSnapshot::new(
            "/workspace/lab",
            "win-1",
            6.0,
            false,
            false,
            Some(800_000),
            None,
        )
    }

    #[test]
    fn turn_one_emits_full_baseline_and_identical_consecutive_snapshots_emit_none() {
        let s1 = sample_snapshot();
        let baseline = s1.render_diff(None).expect("turn 1 must emit baseline");
        assert!(baseline.starts_with("<runtime_state_update>\n"));
        assert!(baseline.ends_with("\n</runtime_state_update>"));
        assert!(baseline.contains("cwd: /workspace/lab"));
        assert!(baseline.contains("window_id: win-1"));
        assert!(baseline.contains("rate_per_sec: 6"));
        assert!(baseline.contains("read_only: false"));
        assert!(baseline.contains("slayer: false"));
        assert!(baseline.contains("compact_threshold: 800000"));

        let s2 = s1.clone();
        assert_eq!(s2.render_diff(Some(&s1)), None);
    }

    #[test]
    fn changing_one_field_emits_only_that_field() {
        let s1 = sample_snapshot();
        let mut s2 = s1.clone();
        s2.rate_per_sec = format_rate(2.5);

        let diff = s2.render_diff(Some(&s1)).expect("rate change emits diff");
        assert_eq!(
            diff,
            "<runtime_state_update>\nrate_per_sec: 2.5\n</runtime_state_update>"
        );
        assert!(!diff.contains("cwd:"));
        assert!(!diff.contains("window_id:"));
        assert!(!diff.contains("slayer:"));
    }

    #[test]
    fn window_id_transition_emits_full_baseline() {
        let s1 = sample_snapshot();
        let mut s2 = s1.clone();
        s2.window_id = "win-2".into();

        let rotated = s2
            .render_diff(Some(&s1))
            .expect("window rotation emits full baseline");
        assert!(rotated.contains("cwd: /workspace/lab"));
        assert!(rotated.contains("window_id: win-2"));
        assert!(rotated.contains("rate_per_sec: 6"));
        assert!(rotated.contains("compact_threshold: 800000"));
    }
}
