//! `shell` — run a command in the workspace and return its combined output.
//!
//! Runs the operator's shell (zsh by default, `$SHELL`-configurable) with
//! `AGENT=1` in the environment, a wall-clock timeout, and `kill_on_drop` so a
//! timed-out process is reaped rather than orphaned. Slice 2 adds gating on the
//! *parsed* command (binary + args) at the authorization chokepoint; here the
//! command is executed as given, since the default posture is allow.

use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use tokio::process::Command;

use super::{Tool, ToolCtx, ToolError};
use crate::sandbox::WriteSandbox;

pub struct ShellTool {
    /// When `Some`, confine the shell child's writes to this set via Landlock
    /// (default mode + Landlock available). `None` ⇒ unconfined: `--slayer`, or a
    /// kernel without Landlock (then the authorization parser is the fallback).
    sandbox: Option<WriteSandbox>,
}

impl ShellTool {
    pub fn new(sandbox: Option<WriteSandbox>) -> Self {
        ShellTool { sandbox }
    }
}

#[derive(Deserialize)]
struct Args {
    command: String,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Run a command in the workspace shell and return its combined stdout/stderr \
         and exit status. Use for listing files, searching, running tests, git, and \
         build tools."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The command line to execute, interpreted by the shell."
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Optional wall-clock timeout in seconds; defaults to the harness setting."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: Args =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let timeout = args
            .timeout_secs
            .map(Duration::from_secs)
            .unwrap_or(ctx.default_timeout);

        let mut command = Command::new(&ctx.shell);
        command
            .arg("-c")
            .arg(&args.command)
            .current_dir(&ctx.workdir)
            .env("AGENT", "1")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // Default-mode write confinement: enforce the Landlock ruleset on the shell
        // child via pre_exec (child-only — berserker's own process writes are
        // untouched). The ruleset is built here in the parent; the child's pre_exec
        // only runs the alloc-free restrict syscall, which is fork-safe. Fail-closed:
        // if confinement was requested but can't be enforced, the spawn fails rather
        // than running unconfined.
        if let Some(sandbox) = &self.sandbox {
            match sandbox.restrictor() {
                Ok(Some(restrictor)) => {
                    let mut restrictor = Some(restrictor);
                    // SAFETY: the pre_exec closure only performs the Landlock restrict
                    // syscall (+ prctl) — async-signal-safe, no allocation.
                    unsafe {
                        command.pre_exec(move || match restrictor.take() {
                            Some(r) => r.restrict(),
                            None => Err(std::io::Error::other("landlock ruleset already consumed")),
                        });
                    }
                }
                // Landlock vanished since the startup probe (rare): proceed unconfined;
                // the authorization parser remains the fallback.
                Ok(None) => {}
                Err(e) => {
                    return Err(ToolError::Exec(format!("shell sandbox setup failed: {e}")));
                }
            }
        }

        let child = command
            .spawn()
            .map_err(|e| ToolError::Exec(format!("could not start {}: {e}", ctx.shell)))?;

        let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(result) => result.map_err(|e| ToolError::Exec(e.to_string()))?,
            Err(_) => return Err(ToolError::Timeout(timeout)),
        };

        Ok(render(&output))
    }
}

/// Render combined stdout/stderr plus an exit marker, for feeding to the model.
fn render(output: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    let mut rendered = String::new();
    if !stdout.is_empty() {
        rendered.push_str(&stdout);
    }
    if !stderr.is_empty() {
        if !rendered.is_empty() && !rendered.ends_with('\n') {
            rendered.push('\n');
        }
        rendered.push_str(&stderr);
    }
    if rendered.is_empty() {
        rendered.push_str("(no output)");
    }
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }

    let marker = match output.status.code() {
        Some(code) => format!("[exit {code}]"),
        None => "[terminated by signal]".to_string(),
    };
    rendered.push_str(&marker);
    rendered
}

#[cfg(test)]
mod tests {
    use super::ShellTool;
    use crate::tools::{Tool, ToolCtx, ToolError};
    use std::time::Duration;

    fn ctx_with(shell: &str, timeout: Duration) -> ToolCtx {
        ToolCtx {
            workdir: std::env::temp_dir(),
            shell: shell.into(),
            default_timeout: timeout,
        }
    }

    #[tokio::test]
    async fn runs_a_command_and_reports_exit() {
        let out = ShellTool::new(None)
            .execute(
                serde_json::json!({"command": "printf hello"}),
                &ctx_with("sh", Duration::from_secs(5)),
            )
            .await
            .unwrap();
        assert!(out.contains("hello"), "output was: {out}");
        assert!(out.contains("[exit 0]"), "output was: {out}");
    }

    #[tokio::test]
    async fn nonzero_exit_is_reported() {
        let out = ShellTool::new(None)
            .execute(
                serde_json::json!({"command": "exit 3"}),
                &ctx_with("sh", Duration::from_secs(5)),
            )
            .await
            .unwrap();
        assert!(out.contains("[exit 3]"), "output was: {out}");
    }

    #[tokio::test]
    async fn missing_command_is_bad_args() {
        let err = ShellTool::new(None)
            .execute(
                serde_json::json!({"nope": 1}),
                &ctx_with("sh", Duration::from_secs(5)),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::BadArgs(_)));
    }

    #[tokio::test]
    async fn slow_command_times_out() {
        let err = ShellTool::new(None)
            .execute(
                serde_json::json!({"command": "sleep 2"}),
                &ctx_with("sh", Duration::from_millis(50)),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Timeout(_)));
    }

    #[tokio::test]
    async fn sandbox_blocks_out_of_area_writes() {
        // End-to-end Landlock enforcement: a confined shell child may write inside its
        // workspace but not outside it. Only meaningful where Landlock is available;
        // skipped otherwise. Confines the child only — never the test process.
        if !crate::sandbox::landlock_available() {
            return;
        }
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let ws = base.join(format!("bsk_sb_ws_{pid}"));
        let outside = base.join(format!("bsk_sb_out_{pid}"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        // Only `ws` is writable (no temp roots passed), plus the dev nodes.
        let sb = crate::sandbox::WriteSandbox::new(&ws, &[], &[]);
        let ctx = ToolCtx {
            workdir: ws.clone(),
            shell: "sh".into(),
            default_timeout: Duration::from_secs(5),
        };
        let ok = ws.join("ok.txt");
        let denied = outside.join("denied.txt");
        let cmd = format!(
            "echo hi > {} ; echo hi > {} 2>/dev/null ; true",
            ok.display(),
            denied.display()
        );
        ShellTool::new(Some(sb))
            .execute(serde_json::json!({ "command": cmd }), &ctx)
            .await
            .unwrap();
        assert!(ok.exists(), "in-sandbox write should succeed");
        assert!(
            !denied.exists(),
            "out-of-sandbox write must be blocked by Landlock"
        );
        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
