//! Central output bounding for tool results.
//!
//! A single tool call (especially `shell`) can emit far more than the model
//! should ingest. The loop bounds every tool result here with a symmetric
//! 50/50 head+tail policy so both leading setup context and trailing tracebacks,
//! test summaries, and exit statuses survive truncation. When output overflows,
//! the full text is spilled to disk and referenced at the end so the model can
//! `read_file` the middle if needed.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Caps for a single tool result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputLimits {
    pub max_lines: usize,
    pub max_bytes: usize,
}

impl Default for OutputLimits {
    fn default() -> Self {
        OutputLimits {
            max_lines: 400,
            max_bytes: 32_000,
        }
    }
}

/// Symmetric 50/50 head+tail view over a UTF-8 output buffer.
///
/// Splits both `max_lines` and `max_bytes` evenly between the leading prefix
/// (`head`) and trailing suffix (`tail`), clamping at valid UTF-8 character
/// boundaries without overlapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadTailBuffer<'a> {
    full: &'a str,
    pub head: &'a str,
    pub tail: &'a str,
    pub total_lines: usize,
    pub kept_lines: usize,
    pub omitted_lines: usize,
    pub omitted_bytes: usize,
}

impl<'a> HeadTailBuffer<'a> {
    pub fn from_output(full: &'a str, limits: &OutputLimits) -> Self {
        let line_spans = collect_line_spans(full);
        let total_lines = line_spans.len();
        if total_lines <= limits.max_lines && full.len() <= limits.max_bytes {
            return Self {
                full,
                head: full,
                tail: "",
                total_lines,
                kept_lines: total_lines,
                omitted_lines: 0,
                omitted_bytes: 0,
            };
        }

        let (mut head_end, mut tail_start) = if total_lines > limits.max_lines {
            let head_lines = limits.max_lines / 2;
            let tail_lines = limits.max_lines - head_lines;
            let h_end = if head_lines == 0 {
                0
            } else {
                line_spans[head_lines - 1].1
            };
            let t_start = if tail_lines == 0 {
                full.len()
            } else {
                line_spans[total_lines - tail_lines].0
            };
            (h_end, t_start.max(h_end))
        } else {
            let head_bytes = limits.max_bytes / 2;
            let tail_bytes = limits.max_bytes - head_bytes;
            let h_end = floor_char_boundary(full, head_bytes);
            let t_start = ceil_char_boundary(full, full.len().saturating_sub(tail_bytes));
            (h_end, t_start.max(h_end))
        };

        if head_end.saturating_add(full.len().saturating_sub(tail_start)) > limits.max_bytes {
            let head_bytes = limits.max_bytes / 2;
            let tail_bytes = limits.max_bytes - head_bytes;
            head_end = head_end.min(floor_char_boundary(full, head_bytes));
            tail_start = tail_start
                .max(ceil_char_boundary(
                    full,
                    full.len().saturating_sub(tail_bytes),
                ))
                .max(head_end);
        }

        let omitted_bytes = tail_start.saturating_sub(head_end);
        let omitted_lines = line_spans
            .iter()
            .filter(|&&(start, end)| start >= head_end && end <= tail_start)
            .count();
        let kept_lines = total_lines.saturating_sub(omitted_lines);

        Self {
            full,
            head: &full[..head_end],
            tail: &full[tail_start..],
            total_lines,
            kept_lines,
            omitted_lines,
            omitted_bytes,
        }
    }

    pub fn is_truncated(&self) -> bool {
        self.omitted_bytes > 0 || self.omitted_lines > 0
    }

    pub fn omission_marker(&self) -> String {
        format!(
            "[... omitted {} lines / {} bytes ...]",
            self.omitted_lines, self.omitted_bytes
        )
    }

    /// Render retained head and tail with the middle omission marker when truncated,
    /// or return the original string verbatim when nothing was omitted.
    pub fn render_with_marker(&self) -> String {
        if !self.is_truncated() {
            return self.full.to_string();
        }

        let marker = self.omission_marker();
        let mut out = String::with_capacity(self.head.len() + marker.len() + self.tail.len() + 2);
        out.push_str(self.head);
        if !self.head.is_empty() && !self.head.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&marker);
        if !self.tail.is_empty() {
            out.push('\n');
            out.push_str(self.tail);
        }
        out
    }
}

/// Bounds verbose tool or provider error details injected into context.
///
/// Caps each individual error detail at [`Self::MAX_DETAIL_BYTES`] (256 bytes)
/// and total accumulated error details at [`Self::MAX_TOTAL_BYTES`] (512 bytes),
/// always slicing on a UTF-8 character boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorContextBudget {
    remaining_bytes: usize,
}

impl ErrorContextBudget {
    pub const MAX_DETAIL_BYTES: usize = 256;
    pub const MAX_TOTAL_BYTES: usize = 512;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn remaining_bytes(&self) -> usize {
        self.remaining_bytes
    }

    /// Return a UTF-8-safe prefix of `error` up to `min(256, remaining_bytes)`
    /// and charge only the returned bytes so subsequent errors can use any leftover budget.
    pub fn take<'a>(&mut self, error: &'a str) -> &'a str {
        let cap = self.remaining_bytes.min(Self::MAX_DETAIL_BYTES);
        let end = floor_char_boundary(error, cap);
        let prefix = &error[..end];
        self.remaining_bytes -= prefix.len();
        prefix
    }
}

impl Default for ErrorContextBudget {
    fn default() -> Self {
        Self {
            remaining_bytes: Self::MAX_TOTAL_BYTES,
        }
    }
}

/// Bound `full` to the limits. If it fits, returns it unchanged without creating
/// a spill file. Otherwise returns a symmetric 50/50 head+tail view with an
/// inline middle omission marker and a trailing spill-file marker; the complete
/// output is written to `berserker-spill-<nanos>.txt` under `spill_dir`. A
/// spill-write failure degrades cleanly to an in-place marker (never errors).
pub fn bound_output(full: &str, limits: &OutputLimits, spill_dir: &Path) -> String {
    let buffer = HeadTailBuffer::from_output(full, limits);
    if !buffer.is_truncated() {
        return full.to_string();
    }

    let mut kept = buffer.render_with_marker();
    let shown_lines = buffer.kept_lines;
    let total_lines = buffer.total_lines;
    let prefix_nl = if kept.is_empty() || kept.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let marker = match write_spill(full, spill_dir) {
        Some(path) => format!(
            "{prefix_nl}[output truncated: showing {shown_lines} of {total_lines} lines \
             ({} bytes total); full output at {}]",
            full.len(),
            path.display()
        ),
        None => format!(
            "{prefix_nl}[output truncated: showing {shown_lines} of {total_lines} lines \
             ({} bytes total)]",
            full.len()
        ),
    };
    kept.push_str(&marker);
    kept
}

fn collect_line_spans(s: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut offset = 0;
    for chunk in s.split_inclusive('\n') {
        let next = offset + chunk.len();
        spans.push((offset, next));
        offset = next;
    }
    spans
}

pub(crate) fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut pos = index;
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

pub(crate) fn ceil_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut pos = index;
    while pos < s.len() && !s.is_char_boundary(pos) {
        pos += 1;
    }
    pos
}

fn write_spill(full: &str, spill_dir: &Path) -> Option<PathBuf> {
    static LAST_SPILL_NANOS: AtomicU64 = AtomicU64::new(0);
    use std::time::{SystemTime, UNIX_EPOCH};
    let raw_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let raw_u64 = u64::try_from(raw_nanos).unwrap_or(u64::MAX);
    let mut prev = LAST_SPILL_NANOS.load(Ordering::Relaxed);
    let nanos = loop {
        let next = raw_u64.max(prev.saturating_add(1));
        match LAST_SPILL_NANOS.compare_exchange_weak(
            prev,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break next,
            Err(actual) => prev = actual,
        }
    };
    std::fs::create_dir_all(spill_dir).ok()?;
    let path = spill_dir.join(format!("berserker-spill-{nanos}.txt"));
    std::fs::write(&path, full).ok()?;
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn unique_spill_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("bsk-output-{label}-{}", Uuid::new_v4()))
    }

    #[test]
    fn short_output_is_unchanged_and_creates_no_spill_file() {
        let spill_dir = unique_spill_dir("short");
        let limits = OutputLimits {
            max_lines: 10,
            max_bytes: 1000,
        };
        assert_eq!(
            bound_output("hello\nworld", &limits, &spill_dir),
            "hello\nworld"
        );
        assert!(
            !spill_dir.exists(),
            "short output must not create spill_dir or spill files"
        );
    }

    #[test]
    fn thousand_lines_preserves_head_and_tail_with_middle_marker_and_intact_spill() {
        let spill_dir = unique_spill_dir("1000-lines");
        let limits = OutputLimits {
            max_lines: 20,
            max_bytes: 32_000,
        };
        let full = (0..1_000)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let bounded = bound_output(&full, &limits, &spill_dir);

        for i in 0..10 {
            assert!(
                bounded.contains(&format!("line {i}\n")),
                "missing head line {i} in:\n{bounded}"
            );
        }
        for i in 990..999 {
            assert!(
                bounded.contains(&format!("line {i}\n")),
                "missing tail line {i} in:\n{bounded}"
            );
        }
        assert!(
            bounded.contains("line 999\n[output truncated:"),
            "missing final tail line 999 before spill marker in:\n{bounded}"
        );
        assert!(!bounded.contains("line 10\n"));
        assert!(!bounded.contains("line 500\n"));
        assert!(!bounded.contains("line 989\n"));
        assert!(
            bounded.contains("[... omitted 980 lines / "),
            "missing middle omission marker in:\n{bounded}"
        );
        assert!(bounded.contains("showing 20 of 1000 lines"));

        let marker = bounded.lines().next_back().unwrap();
        let spill_path = marker
            .rsplit("full output at ")
            .next()
            .unwrap()
            .trim_end_matches(']');
        assert!(spill_path.contains("berserker-spill-"));
        assert_eq!(std::fs::read_to_string(spill_path).unwrap(), full);
        let _ = std::fs::remove_dir_all(&spill_dir);
    }

    #[test]
    fn byte_cap_splits_head_and_tail_symmetrically() {
        let spill_dir = unique_spill_dir("ascii-bytes");
        let limits = OutputLimits {
            max_lines: 10_000,
            max_bytes: 8,
        };
        let bounded = bound_output("abcdefghijklmnop", &limits, &spill_dir);
        assert!(bounded.starts_with("abcd\n[... omitted 0 lines / 8 bytes ...]\nmnop\n"));
        assert!(bounded.contains("[output truncated:"));
        let _ = std::fs::remove_dir_all(&spill_dir);
    }

    #[test]
    fn multibyte_utf8_on_tight_byte_budget_never_panics_and_stays_valid_utf8() {
        let spill_dir = unique_spill_dir("utf8");
        let full = "🦀🚀🔥✨🎉💡🧠⚡🦀🚀🔥✨";
        for max_bytes in 0..=full.len() {
            let limits = OutputLimits {
                max_lines: 100,
                max_bytes,
            };
            let buf = HeadTailBuffer::from_output(full, &limits);
            assert!(buf.head.len() + buf.tail.len() <= max_bytes);
            assert_eq!(
                buf.head.len() + buf.omitted_bytes + buf.tail.len(),
                full.len()
            );
            let bounded = bound_output(full, &limits, &spill_dir);
            if max_bytes == full.len() {
                assert_eq!(bounded, full);
            } else {
                assert!(bounded.contains("[... omitted "));
                assert!(bounded.contains("[output truncated:"));
            }
        }
        let _ = std::fs::remove_dir_all(&spill_dir);
    }

    #[test]
    fn error_context_budget_caps_single_at_256_and_cumulative_at_512() {
        let mut budget = ErrorContextBudget::new();
        assert_eq!(budget.remaining_bytes(), 512);

        let long_a = "a".repeat(400);
        let taken_a = budget.take(&long_a);
        assert_eq!(taken_a.len(), 256);
        assert_eq!(budget.remaining_bytes(), 256);

        let short_b = "b".repeat(100);
        let taken_b = budget.take(&short_b);
        assert_eq!(taken_b.len(), 100);
        assert_eq!(budget.remaining_bytes(), 156);

        let multibyte_c = "🦀".repeat(100); // 400 bytes, 4 bytes per char
        let taken_c = budget.take(&multibyte_c);
        assert_eq!(taken_c.len(), 156); // 39 * 4 = 156
        assert_eq!(budget.remaining_bytes(), 0);

        assert_eq!(budget.take("anything else"), "");
    }
}
