//! Persistent operator input history for the TUI — shell-style, cross-session recall.
//!
//! Each typed submission is appended as one **JSON-encoded line** (so multi-line
//! entries and special characters survive a round-trip); at startup the newest
//! [`CAP`] entries are loaded for Up/Down cycling in the message pane. The file lives
//! in the data dir beside `sessions.db` and holds full fidelity, like the session
//! store (redaction is display-only). History is **best-effort**: a missing file, a
//! garbled line, or a write error is never fatal to a session.

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

/// How many past entries to keep in memory (and load at startup). The on-disk file may
/// grow longer; only the tail is loaded.
pub const CAP: usize = 1000;

/// Load up to the last [`CAP`] history entries, oldest→newest. A missing or unreadable
/// file yields an empty history; individual garbled lines are skipped.
pub fn load(path: &Path) -> Vec<String> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut entries: Vec<String> = BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str::<String>(&l).ok())
        .collect();
    if entries.len() > CAP {
        entries.drain(0..entries.len() - CAP);
    }
    entries
}

/// Append one entry as a JSON line, creating the parent dir if needed. Errors are
/// returned for the caller to log (never fatal).
pub fn append(path: &Path, entry: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let line = serde_json::to_string(entry).unwrap_or_default();
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{line}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("bsk-hist-{}-{n}.jsonl", std::process::id()))
    }

    #[test]
    fn append_then_load_round_trips_including_multiline() {
        let p = tmp();
        append(&p, "first").unwrap();
        append(&p, "line one\nline two").unwrap(); // multi-line survives
        append(&p, "third").unwrap();
        let loaded = load(&p);
        assert_eq!(loaded, vec!["first", "line one\nline two", "third"]);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn load_missing_file_is_empty() {
        assert!(load(&tmp()).is_empty());
    }

    #[test]
    fn load_keeps_only_the_newest_cap_entries() {
        let p = tmp();
        for i in 0..(CAP + 5) {
            append(&p, &format!("entry {i}")).unwrap();
        }
        let loaded = load(&p);
        assert_eq!(loaded.len(), CAP);
        assert_eq!(loaded.first().unwrap(), "entry 5"); // oldest 5 dropped
        assert_eq!(loaded.last().unwrap(), &format!("entry {}", CAP + 4));
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn load_skips_garbled_lines() {
        let p = tmp();
        append(&p, "good").unwrap();
        // A non-JSON line (e.g. a hand-edit) is skipped, not fatal.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"{not json\n")
            .unwrap();
        append(&p, "also good").unwrap();
        assert_eq!(load(&p), vec!["good", "also good"]);
        std::fs::remove_file(&p).ok();
    }
}
