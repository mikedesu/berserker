//! Central output bounding for tool results.
//!
//! A single tool call (especially `shell`) can emit far more than the model
//! should ingest. The loop bounds every tool result here — not per tool — so one
//! policy covers all of them: cap by lines and bytes, and when output overflows,
//! spill the full text to a file and leave a marker pointing at it, so the model
//! can `read_file` the rest if it needs to.

use std::path::{Path, PathBuf};

/// Caps for a single tool result.
#[derive(Debug, Clone, Copy)]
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

/// Bound `full` to the limits. If it fits, returns it unchanged. Otherwise
/// returns a truncated view with a trailing marker; the complete output is
/// written to a uniquely-named file under `spill_dir` and referenced in the
/// marker. A spill-write failure degrades to an in-place marker (never errors).
pub fn bound_output(full: &str, limits: &OutputLimits, spill_dir: &Path) -> String {
    let total_lines = full.lines().count();
    if total_lines <= limits.max_lines && full.len() <= limits.max_bytes {
        return full.to_string();
    }

    // Truncate to the line cap first, then the byte cap (on a char boundary).
    let mut kept = String::new();
    for line in full.lines().take(limits.max_lines) {
        kept.push_str(line);
        kept.push('\n');
    }
    if kept.len() > limits.max_bytes {
        let mut end = limits.max_bytes;
        while end > 0 && !kept.is_char_boundary(end) {
            end -= 1;
        }
        kept.truncate(end);
    }

    let shown_lines = kept.lines().count();
    let marker = match write_spill(full, spill_dir) {
        Some(path) => format!(
            "\n[output truncated: showing {shown_lines} of {total_lines} lines \
             ({} bytes total); full output at {}]",
            full.len(),
            path.display()
        ),
        None => format!(
            "\n[output truncated: showing {shown_lines} of {total_lines} lines \
             ({} bytes total)]",
            full.len()
        ),
    };
    kept.push_str(&marker);
    kept
}

fn write_spill(full: &str, spill_dir: &Path) -> Option<PathBuf> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    std::fs::create_dir_all(spill_dir).ok()?;
    let path = spill_dir.join(format!("berserker-spill-{nanos}.txt"));
    std::fs::write(&path, full).ok()?;
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_output_is_unchanged() {
        let limits = OutputLimits {
            max_lines: 10,
            max_bytes: 1000,
        };
        assert_eq!(
            bound_output("hello\nworld", &limits, &std::env::temp_dir()),
            "hello\nworld"
        );
    }

    #[test]
    fn long_output_is_truncated_and_spilled() {
        let limits = OutputLimits {
            max_lines: 3,
            max_bytes: 10_000,
        };
        let full = (0..100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let bounded = bound_output(&full, &limits, &std::env::temp_dir());
        assert!(bounded.contains("line 0"));
        assert!(bounded.contains("line 2"));
        assert!(!bounded.contains("line 50"));
        assert!(bounded.contains("[output truncated"));

        // The marker's spill path holds the complete output.
        let marker = bounded.lines().next_back().unwrap();
        let path = marker
            .rsplit("full output at ")
            .next()
            .unwrap()
            .trim_end_matches(']');
        assert_eq!(std::fs::read_to_string(path).unwrap(), full);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn byte_cap_truncates_on_char_boundary() {
        let limits = OutputLimits {
            max_lines: 10_000,
            max_bytes: 8,
        };
        let bounded = bound_output("abcdefghijklmnop", &limits, &std::env::temp_dir());
        assert!(bounded.starts_with("abcdefgh"));
        assert!(bounded.contains("[output truncated"));
    }
}
