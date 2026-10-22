//! `grep` — search file contents with ripgrep (`rg`).
//!
//! A thin, structured wrapper: consistent flags, `file:line` output, and the
//! central loop bounding caps the result size. Requires `rg` on PATH; absence
//! is reported as a tool error the model can route around (e.g. via `shell`).

use std::process::Stdio;

use async_trait::async_trait;
use serde::Deserialize;
use tokio::process::Command;

use super::{Tool, ToolCtx, ToolError};

pub struct GrepTool;

#[derive(Deserialize)]
struct Args {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    glob: Option<String>,
    #[serde(default)]
    ignore_case: bool,
}

/// Build the ripgrep argument vector (pure, so it is unit-testable).
fn build_args(a: &Args) -> Vec<String> {
    let mut v = vec![
        "--line-number".to_string(),
        "--no-heading".to_string(),
        "--color=never".to_string(),
    ];
    if a.ignore_case {
        v.push("--ignore-case".into());
    }
    if let Some(glob) = &a.glob {
        v.push("--glob".into());
        v.push(glob.clone());
    }
    v.push("--regexp".into());
    v.push(a.pattern.clone());
    if let Some(path) = &a.path {
        v.push(path.clone());
    }
    v
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }
    fn description(&self) -> &str {
        "Search file contents with ripgrep and return matching lines prefixed \
         with file:line. Requires `rg` on PATH."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Regular expression to search for."},
                "path": {"type": "string", "description": "File or directory to search (default: workspace)."},
                "glob": {"type": "string", "description": "Only search files matching this glob, e.g. \"*.rs\"."},
                "ignore_case": {"type": "boolean", "description": "Case-insensitive search."}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }
    async fn execute(&self, args: serde_json::Value, ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: Args =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let output = Command::new("rg")
            .args(build_args(&args))
            .current_dir(&ctx.workdir)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|e| {
                ToolError::Exec(format!("could not run rg (is ripgrep installed?): {e}"))
            })?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        match output.status.code() {
            // rg: 0 = matches, 1 = no matches, 2 = error.
            Some(0) if !stdout.is_empty() => Ok(stdout.into_owned()),
            Some(0) | Some(1) => Ok("(no matches)".into()),
            _ => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(ToolError::Exec(format!("rg: {}", stderr.trim())))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_args_includes_flags_in_order() {
        let a = Args {
            pattern: "foo".into(),
            path: Some("src".into()),
            glob: Some("*.rs".into()),
            ignore_case: true,
        };
        let v = build_args(&a);
        assert!(v.contains(&"--ignore-case".to_string()));
        assert!(v.windows(2).any(|w| w[0] == "--glob" && w[1] == "*.rs"));
        assert!(v.windows(2).any(|w| w[0] == "--regexp" && w[1] == "foo"));
        assert_eq!(v.last().unwrap(), "src");
    }

    #[tokio::test]
    async fn greps_when_rg_available() {
        // Skip gracefully if ripgrep isn't installed (portability).
        if Command::new("rg").arg("--version").output().await.is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("bsk-grep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "needle here\nhaystack").unwrap();
        let ctx = ToolCtx {
            workdir: dir.clone(),
            shell: "sh".into(),
            default_timeout: std::time::Duration::from_secs(5),
        };
        let out = GrepTool
            .execute(serde_json::json!({"pattern": "needle"}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("needle"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
