//! `remember` — persist a fact to the memory layer (on by default; `--no-remember`
//! or `--read-only` disables it).
//!
//! Writes a short note to a `*.md` file in the persistent-memory directory, so it
//! is injected into the system prompt on later runs (see [`crate::memory`]). The
//! filename is derived from a sanitized `topic`, hardened against path traversal
//! so the write is **confined to the memory dir**; content is appended, so notes
//! under a topic accumulate. The tool is opt-in precisely because a fact the agent
//! persists here lands in a higher-privilege prompt layer that outlives the run —
//! the same reason the Codex/Goose study flagged snapshot-to-prompt as sensitive.

use std::path::PathBuf;

use async_trait::async_trait;
use serde::Deserialize;

use super::{Tool, ToolCtx, ToolError};

/// Filename stem used when no usable `topic` is given.
const DEFAULT_STEM: &str = "notes";
/// Cap on the derived filename stem length.
const MAX_STEM_LEN: usize = 48;

pub struct RememberTool {
    dir: PathBuf,
}

#[derive(Deserialize)]
struct RememberArgs {
    fact: String,
    #[serde(default)]
    topic: Option<String>,
}

impl RememberTool {
    pub fn new(dir: PathBuf) -> Self {
        RememberTool { dir }
    }
}

/// Derive a safe `<stem>.md` filename from an optional topic: lowercase, keep only
/// `[a-z0-9]` (any other run collapses to a single `-`), trim `-`, cap the length,
/// fall back to a default. The result is always a single path component — no `/`,
/// `\`, `.`, `..`, `:` or NUL can survive — so the write cannot escape the dir.
fn topic_filename(topic: Option<&str>) -> String {
    let lower = topic.unwrap_or("").to_ascii_lowercase();
    let mut stem = String::new();
    let mut prev_dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() {
            stem.push(ch);
            prev_dash = false;
        } else if !stem.is_empty() && !prev_dash {
            stem.push('-');
            prev_dash = true;
        }
        if stem.len() >= MAX_STEM_LEN {
            break;
        }
    }
    let stem = stem.trim_matches('-');
    if stem.is_empty() {
        format!("{DEFAULT_STEM}.md")
    } else {
        format!("{stem}.md")
    }
}

#[async_trait]
impl Tool for RememberTool {
    fn name(&self) -> &str {
        "remember"
    }
    fn description(&self) -> &str {
        "Persist a short fact to long-term memory so it is available in future \
         sessions. Provide `fact` (the note) and an optional `topic` to group \
         related notes into one file. Use this for durable, operator-relevant \
         facts — not transient task state."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "fact": {"type": "string", "description": "The fact to remember (one or a few sentences)."},
                "topic": {"type": "string", "description": "Optional short topic grouping related notes, e.g. 'scope' or 'targets'."}
            },
            "required": ["fact"],
            "additionalProperties": false
        })
    }
    async fn execute(&self, args: serde_json::Value, _ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: RememberArgs =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let fact = args.fact.trim();
        if fact.is_empty() {
            return Err(ToolError::BadArgs("`fact` must not be empty".into()));
        }
        let filename = topic_filename(args.topic.as_deref());
        let path = self.dir.join(&filename);

        tokio::fs::create_dir_all(&self.dir).await.map_err(|e| {
            ToolError::Exec(format!("creating memory dir {}: {e}", self.dir.display()))
        })?;

        // Append so notes under a topic accumulate, separated by a blank line.
        let mut out = match tokio::fs::read(&path).await {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => String::new(),
        };
        if !out.trim_end().is_empty() {
            while !out.ends_with('\n') {
                out.push('\n');
            }
            out.push('\n'); // blank line between entries
        } else {
            out.clear();
        }
        out.push_str(fact);
        out.push('\n');

        tokio::fs::write(&path, out.as_bytes())
            .await
            .map_err(|e| ToolError::Exec(format!("writing {}: {e}", path.display())))?;

        Ok(format!(
            "Remembered under '{filename}'. It will load into memory on future runs."
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn ctx() -> ToolCtx {
        ToolCtx {
            workdir: std::env::temp_dir(),
            shell: "zsh".into(),
            default_timeout: Duration::from_secs(5),
        }
    }

    fn tmpdir() -> PathBuf {
        std::env::temp_dir().join(format!("bsk-remember-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn topic_filename_sanitizes() {
        assert_eq!(topic_filename(Some("Scope Notes!")), "scope-notes.md");
        assert_eq!(topic_filename(Some("targets")), "targets.md");
        assert_eq!(topic_filename(None), "notes.md");
        assert_eq!(topic_filename(Some("")), "notes.md");
        assert_eq!(topic_filename(Some("...")), "notes.md");
    }

    #[test]
    fn topic_filename_blocks_traversal_and_separators() {
        let dir = PathBuf::from("/work/mem");
        for bad in [
            "../../etc/passwd",
            "a/b",
            "..",
            ".",
            "/abs",
            "C:\\win",
            "x\0y",
        ] {
            let f = topic_filename(Some(bad));
            assert!(!f.contains('/') && !f.contains('\\'), "{bad} -> {f}");
            assert!(!f.contains(':') && !f.contains('\0'), "{bad} -> {f}");
            assert!(!f.contains(".."), "{bad} -> {f}");
            assert!(f.ends_with(".md"), "{bad} -> {f}");
            // Single component: joining keeps the parent equal to the memory dir.
            assert_eq!(dir.join(&f).parent(), Some(dir.as_path()), "{bad} -> {f}");
        }
    }

    #[test]
    fn topic_filename_caps_length() {
        let f = topic_filename(Some(&"a".repeat(200)));
        assert!(f.len() <= MAX_STEM_LEN + 3, "{f}"); // + ".md"
    }

    #[tokio::test]
    async fn remember_writes_and_appends_within_dir() {
        let dir = tmpdir();
        let tool = RememberTool::new(dir.clone());
        let r1 = tool
            .execute(
                serde_json::json!({"fact": "scope is *.example.com", "topic": "scope"}),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(r1.contains("scope.md"), "{r1}");
        tool.execute(
            serde_json::json!({"fact": "handle is evildojo", "topic": "scope"}),
            &ctx(),
        )
        .await
        .unwrap();

        // Both facts land in the one topic file, reachable through the loader.
        let loaded = crate::memory::load_memory(&dir).unwrap().unwrap();
        assert!(loaded.text.contains("scope is *.example.com"));
        assert!(loaded.text.contains("handle is evildojo"));

        // Only scope.md was created, inside the dir.
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, vec!["scope.md".to_string()]);
    }

    #[tokio::test]
    async fn empty_fact_is_bad_args() {
        let tool = RememberTool::new(tmpdir());
        let err = tool
            .execute(serde_json::json!({"fact": "   "}), &ctx())
            .await;
        assert!(matches!(err, Err(ToolError::BadArgs(_))));
    }

    #[tokio::test]
    async fn traversal_topic_stays_in_dir() {
        let dir = tmpdir();
        let tool = RememberTool::new(dir.clone());
        tool.execute(
            serde_json::json!({"fact": "x", "topic": "../escape"}),
            &ctx(),
        )
        .await
        .unwrap();
        // Sanitized to 'escape.md' inside the dir; nothing written to the parent.
        assert!(dir.join("escape.md").exists());
        assert!(!dir.parent().unwrap().join("escape.md").exists());
    }
}
