//! `read_file` and `write_file` — direct filesystem access for the agent.
//!
//! These are mechanisms: they read/write whatever path they are given. Policy —
//! where writes are allowed (the workspace jail / irreversible-damage denylist)
//! — lives on the `authorize()` chokepoint, not here.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::Deserialize;

use super::{Tool, ToolCtx, ToolError};

pub struct ReadFileTool;

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Read a UTF-8 text file and return its contents. Optionally start at a \
         1-based line `offset` and return at most `limit` lines."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path (absolute, or relative to the workspace)."},
                "offset": {"type": "integer", "description": "1-based line to start from."},
                "limit": {"type": "integer", "description": "Max number of lines to return."}
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }
    async fn execute(&self, args: serde_json::Value, ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: ReadArgs =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let path = resolve(&ctx.workdir, &args.path);
        let content = tokio::fs::read_to_string(&path)
            .await
            .map_err(|e| ToolError::Exec(format!("read {}: {e}", path.display())))?;
        if args.offset.is_none() && args.limit.is_none() {
            return Ok(content);
        }
        let start = args.offset.unwrap_or(1).max(1) - 1;
        let selected = content
            .lines()
            .skip(start)
            .take(args.limit.unwrap_or(usize::MAX))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(selected)
    }
}

pub struct WriteFileTool;

#[derive(Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

#[async_trait]
impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }
    fn description(&self) -> &str {
        "Create or overwrite a file with the given UTF-8 content, creating parent \
         directories as needed. Returns the number of bytes written."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path (absolute, or relative to the workspace)."},
                "content": {"type": "string", "description": "Full file contents."}
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })
    }
    async fn execute(&self, args: serde_json::Value, ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: WriteArgs =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let path = resolve(&ctx.workdir, &args.path);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| ToolError::Exec(format!("create {}: {e}", parent.display())))?;
        }
        tokio::fs::write(&path, &args.content)
            .await
            .map_err(|e| ToolError::Exec(format!("write {}: {e}", path.display())))?;
        Ok(format!(
            "wrote {} bytes to {}",
            args.content.len(),
            path.display()
        ))
    }
}

/// Resolve `path` against the workspace root when it is relative.
pub(crate) fn resolve(workdir: &Path, path: &str) -> PathBuf {
    let p = PathBuf::from(path);
    if p.is_absolute() { p } else { workdir.join(p) }
}

#[cfg(test)]
mod tests {
    use super::{ReadFileTool, WriteFileTool};
    use crate::tools::{Tool, ToolCtx, ToolError};
    use std::path::Path;
    use std::time::Duration;

    fn ctx(dir: &Path) -> ToolCtx {
        ToolCtx {
            workdir: dir.to_path_buf(),
            shell: "sh".into(),
            default_timeout: Duration::from_secs(5),
        }
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("bsk-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn write_then_read_roundtrip() {
        let dir = scratch("files");
        let c = ctx(&dir);
        let w = WriteFileTool
            .execute(
                serde_json::json!({"path": "sub/a.txt", "content": "hello\nworld"}),
                &c,
            )
            .await
            .unwrap();
        assert!(w.contains("wrote"));
        let r = ReadFileTool
            .execute(serde_json::json!({"path": "sub/a.txt"}), &c)
            .await
            .unwrap();
        assert_eq!(r, "hello\nworld");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn read_offset_and_limit() {
        let dir = scratch("files-ol");
        let c = ctx(&dir);
        WriteFileTool
            .execute(
                serde_json::json!({"path": "n.txt", "content": "l1\nl2\nl3\nl4"}),
                &c,
            )
            .await
            .unwrap();
        let r = ReadFileTool
            .execute(
                serde_json::json!({"path": "n.txt", "offset": 2, "limit": 2}),
                &c,
            )
            .await
            .unwrap();
        assert_eq!(r, "l2\nl3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn read_missing_is_exec_error() {
        let err = ReadFileTool
            .execute(
                serde_json::json!({"path": "definitely-not-here-xyz.txt"}),
                &ctx(&std::env::temp_dir()),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Exec(_)));
    }
}
