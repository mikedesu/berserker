//! `shell` — run a command in the workspace and return its combined output.
//!
//! Runs the operator's shell (zsh by default, `$SHELL`-configurable) with
//! `AGENT=1` in the environment and a wall-clock timeout. Every invocation gets
//! its own process group; a timeout terminates that whole group, reaps the shell,
//! and retains bounded partial output for the model. Slice 2 adds gating on the
//! *parsed* command (binary + args) at the authorization chokepoint; here the
//! command is executed as given, since the default posture is allow.

use std::io;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use super::{Tool, ToolCtx, ToolError, ToolOutput, ToolOutputMeta};
use crate::cred_broker::{CredProxyServer, CredentialBroker};
use crate::sandbox::WriteSandbox;

/// Default wall-clock limit for `shell` commands (30 minutes; `0` = unlimited).
pub const DEFAULT_TOOL_TIMEOUT_SECS: u64 = 1_800;
/// Commands get this long to handle SIGTERM before the group is force-killed.
const TERMINATE_GRACE: Duration = Duration::from_millis(150);
/// Pipes should close immediately after SIGKILL. Do not let an escaped process
/// that inherited a descriptor hold the harness open indefinitely.
const CAPTURE_DRAIN_GRACE: Duration = Duration::from_secs(1);
/// Timeout output is useful context, but it must not become an unbounded error.
/// The agent applies its normal line/byte bounds again after adding the summary.
const TIMEOUT_PARTIAL_BYTES: usize = 32_000;

type SharedCapture = Arc<Mutex<Vec<u8>>>;
type CaptureTask = JoinHandle<io::Result<()>>;

pub struct ShellTool {
    /// When `Some`, confine the shell child's writes to this set via Landlock
    /// (default mode + Landlock available). `None` ⇒ unconfined: `--slayer`, or a
    /// kernel without Landlock (then the authorization parser is the fallback).
    sandbox: Option<WriteSandbox>,
    cred_broker: Arc<CredentialBroker>,
    cred_proxy: Option<Arc<CredProxyServer>>,
}

impl ShellTool {
    pub fn new(sandbox: Option<WriteSandbox>) -> Self {
        ShellTool {
            sandbox,
            cred_broker: Arc::new(CredentialBroker::empty()),
            cred_proxy: None,
        }
    }

    /// Attach a session [`CredentialBroker`] (plus optional `--cred-proxy` server)
    /// so `shell` children only ever inherit opaque `BSK_CRED_*` placeholders and
    /// any echoed secret in stdout/stderr is scrubbed fail-closed.
    pub fn with_cred_broker(
        mut self,
        cred_broker: Arc<CredentialBroker>,
        cred_proxy: Option<Arc<CredProxyServer>>,
    ) -> Self {
        self.cred_broker = cred_broker;
        self.cred_proxy = cred_proxy;
        self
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
                    "description": "Optional wall-clock timeout in seconds; defaults to the harness setting (0 disables the timeout)."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolCtx) -> Result<String, ToolError> {
        self.run(args, ctx).await.map(|output| output.text)
    }

    async fn execute_detailed(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx,
    ) -> Result<ToolOutput, ToolError> {
        self.run(args, ctx).await
    }
}

impl ShellTool {
    async fn run(&self, args: serde_json::Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolError> {
        let args: Args =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let timeout = match args.timeout_secs {
            Some(0) => None,
            Some(secs) => Some(Duration::from_secs(secs)),
            None if ctx.default_timeout.is_zero() => None,
            None => Some(ctx.default_timeout),
        };

        #[cfg(target_os = "macos")]
        let mut command = if let Some(sandbox) = &self.sandbox {
            if !crate::sandbox::seatbelt_available() {
                return Err(ToolError::Exec(
                    "shell sandbox became unavailable after startup".into(),
                ));
            }
            let profile = sandbox
                .seatbelt_profile()
                .map_err(|e| ToolError::Exec(format!("shell sandbox setup failed: {e}")))?;
            let mut cmd = Command::new(crate::sandbox::SEATBELT_EXEC);
            cmd.arg("-p")
                .arg(profile)
                .arg("--")
                .arg(&ctx.shell)
                .arg("-c")
                .arg(&args.command);
            cmd
        } else {
            let mut cmd = Command::new(&ctx.shell);
            cmd.arg("-c").arg(&args.command);
            cmd
        };

        #[cfg(not(target_os = "macos"))]
        let mut command = {
            let mut cmd = Command::new(&ctx.shell);
            cmd.arg("-c").arg(&args.command);
            cmd
        };

        command
            .current_dir(&ctx.workdir)
            .env("PWD", &ctx.workdir)
            .env("AGENT", "1")
            .kill_on_drop(true)
            // Isolate the shell and all ordinary descendants from Berserker's
            // own group so timeout signals cannot hit the harness.
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        self.cred_broker.apply_to_command(
            &mut command,
            self.cred_proxy.as_ref().map(|p| p.proxy_url()),
        );

        // Default-mode write confinement on Linux: enforce the Landlock ruleset on
        // the shell child via pre_exec (child-only — berserker's own process writes
        // are untouched). On macOS, Seatbelt (`/usr/bin/sandbox-exec`) is wired above.
        #[cfg(not(target_os = "macos"))]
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
                // The policy may have deferred a genuinely dynamic cwd to this
                // configured kernel boundary. If Landlock vanished after startup,
                // fail closed rather than silently running without that boundary.
                Ok(None) => {
                    return Err(ToolError::Exec(
                        "shell sandbox became unavailable after startup".into(),
                    ));
                }
                Err(e) => {
                    return Err(ToolError::Exec(format!("shell sandbox setup failed: {e}")));
                }
            }
        }

        let mut child = command
            .spawn()
            .map_err(|e| ToolError::Exec(format!("could not start {}: {e}", ctx.shell)))?;
        let pgid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            .ok_or_else(|| ToolError::Exec("spawned shell had no process id".into()))?;
        // On cancellation, kill the group before Child's kill-on-drop handles the
        // direct shell. The normal and timeout paths disarm after explicit reap.
        let mut group_guard = ProcessGroupGuard::new(pgid);

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ToolError::Exec("shell stdout pipe was unavailable".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ToolError::Exec("shell stderr pipe was unavailable".into()))?;
        let stdout_capture = Arc::new(Mutex::new(Vec::new()));
        let stderr_capture = Arc::new(Mutex::new(Vec::new()));
        let mut stdout_task = spawn_capture(stdout, stdout_capture.clone());
        let mut stderr_task = spawn_capture(stderr, stderr_capture.clone());
        let started = Instant::now();

        let wait_fut = async {
            let status = child.wait().await?;
            finish_captures(&mut stdout_task, &mut stderr_task).await?;
            Ok::<_, io::Error>(status)
        };
        let completed = match timeout {
            Some(limit) => tokio::time::timeout(limit, wait_fut).await,
            None => Ok(wait_fut.await),
        };

        match completed {
            Ok(Ok(status)) => {
                group_guard.disarm();
                let stdout = snapshot(&stdout_capture);
                let stderr = snapshot(&stderr_capture);
                let text = self
                    .cred_broker
                    .scrub_output(&render(&status, &stdout, &stderr));
                Ok(ToolOutput {
                    text,
                    meta: process_meta(&status, timeout),
                })
            }
            Ok(Err(error)) => Err(ToolError::Exec(error.to_string())),
            Err(_) => {
                let limit = timeout.unwrap_or(Duration::ZERO);
                // Measure the deadline before cleanup so a 280s timeout reports
                // ~280s, not 280s plus the TERM/KILL grace period.
                let elapsed = started.elapsed();
                if let Err(error) = terminate_process_group(pgid, &mut child).await {
                    tracing::warn!(error = %error, "shell process-group cleanup failed");
                } else {
                    group_guard.disarm();
                }
                drain_captures(&mut stdout_task, &mut stderr_task).await;
                let partial_output = self.cred_broker.scrub_output(&render_partial(
                    &snapshot(&stdout_capture),
                    &snapshot(&stderr_capture),
                ));
                Err(ToolError::Timeout {
                    limit,
                    elapsed,
                    partial_output,
                })
            }
        }
    }
}

/// Last-resort cleanup for cancellation or an unexpected early return.
struct ProcessGroupGuard {
    pgid: Option<Pid>,
}

impl ProcessGroupGuard {
    fn new(pgid: Pid) -> Self {
        Self { pgid: Some(pgid) }
    }

    fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid {
            let _ = signal_group(pgid, Signal::Kill);
        }
    }
}

fn spawn_capture<R>(reader: R, capture: SharedCapture) -> CaptureTask
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut reader = reader;
        let mut chunk = [0_u8; 8 * 1024];
        loop {
            let read = reader.read(&mut chunk).await?;
            if read == 0 {
                return Ok(());
            }
            capture
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(&chunk[..read]);
        }
    })
}

async fn finish_captures(stdout: &mut CaptureTask, stderr: &mut CaptureTask) -> io::Result<()> {
    let (stdout_result, stderr_result) = tokio::join!(stdout, stderr);
    stdout_result.map_err(io::Error::other)??;
    stderr_result.map_err(io::Error::other)??;
    Ok(())
}

async fn drain_captures(stdout: &mut CaptureTask, stderr: &mut CaptureTask) {
    if tokio::time::timeout(CAPTURE_DRAIN_GRACE, finish_captures(stdout, stderr))
        .await
        .is_err()
    {
        stdout.abort();
        stderr.abort();
        let _ = stdout.await;
        let _ = stderr.await;
    }
}

fn snapshot(capture: &SharedCapture) -> Vec<u8> {
    capture
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// TERM the whole group, allow a bounded grace period, KILL any survivors, and
/// always wait for the direct child so it cannot remain a zombie.
async fn terminate_process_group(pgid: Pid, child: &mut Child) -> io::Result<()> {
    let mut first_error = signal_group(pgid, Signal::Term).err();
    let deadline = Instant::now() + TERMINATE_GRACE;
    let mut reaped = false;

    loop {
        match child.try_wait() {
            Ok(Some(_)) => reaped = true,
            Ok(None) => {}
            Err(error) => {
                first_error.get_or_insert(error);
                break;
            }
        }
        if !process_group_exists(pgid) || Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // This is harmless when TERM already emptied the group (ESRCH is success).
    if let Err(error) = signal_group(pgid, Signal::Kill) {
        first_error.get_or_insert(error);
        // Retain a direct-child fallback even if signaling the group failed.
        if let Err(error) = child.start_kill() {
            first_error.get_or_insert(error);
        }
    }
    if !reaped && let Err(error) = child.wait().await {
        first_error.get_or_insert(error);
    }
    if let Some(error) = first_error {
        Err(error)
    } else {
        Ok(())
    }
}

fn signal_group(pgid: Pid, signal: Signal) -> io::Result<()> {
    match kill_process_group(pgid, signal) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn process_group_exists(pgid: Pid) -> bool {
    match test_kill_process_group(pgid) {
        Ok(()) => true,
        Err(Errno::SRCH) => false,
        // EPERM or another unexpected result means the group may still exist;
        // retain the conservative cleanup posture through the grace period.
        Err(_) => true,
    }
}

fn process_meta(status: &std::process::ExitStatus, timeout: Option<Duration>) -> ToolOutputMeta {
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;

    ToolOutputMeta {
        timeout,
        exit_code: status.code(),
        #[cfg(unix)]
        signal: status.signal(),
        #[cfg(not(unix))]
        signal: None,
    }
}

/// Render combined stdout/stderr plus an exit marker, for feeding to the model.
fn render(status: &std::process::ExitStatus, stdout: &[u8], stderr: &[u8]) -> String {
    let stdout = String::from_utf8_lossy(stdout);
    let stderr = String::from_utf8_lossy(stderr);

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

    let marker = match status.code() {
        Some(code) => format!("[exit {code}]"),
        None => "[terminated by signal]".to_string(),
    };
    rendered.push_str(&marker);
    rendered
}

fn render_partial(stdout: &[u8], stderr: &[u8]) -> String {
    let stdout = String::from_utf8_lossy(stdout);
    let stderr = String::from_utf8_lossy(stderr);
    let mut rendered = String::new();
    rendered.push_str(&stdout);
    if !stderr.is_empty() {
        if !rendered.is_empty() && !rendered.ends_with('\n') {
            rendered.push('\n');
        }
        rendered.push_str(&stderr);
    }
    if rendered.len() > TIMEOUT_PARTIAL_BYTES {
        let limits = super::output::OutputLimits {
            max_lines: usize::MAX,
            max_bytes: TIMEOUT_PARTIAL_BYTES,
        };
        rendered =
            super::output::HeadTailBuffer::from_output(&rendered, &limits).render_with_marker();
        if !rendered.ends_with('\n') {
            rendered.push('\n');
        }
        rendered.push_str("[partial output truncated at timeout]");
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::ShellTool;
    use crate::tools::{Tool, ToolCtx, ToolError};
    use rustix::process::{Pid, test_kill_process};
    use std::path::PathBuf;
    use std::time::Duration;
    use uuid::Uuid;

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
            .execute_detailed(
                serde_json::json!({"command": "exit 3"}),
                &ctx_with("sh", Duration::from_secs(5)),
            )
            .await
            .unwrap();
        assert!(out.text.contains("[exit 3]"), "output was: {out:?}");
        assert_eq!(out.meta.exit_code, Some(3));
        assert_eq!(out.meta.signal, None);
        assert_eq!(out.meta.timeout, Some(Duration::from_secs(5)));
    }

    #[tokio::test]
    async fn zero_timeout_disables_wall_clock_limit() {
        let out = ShellTool::new(None)
            .execute_detailed(
                serde_json::json!({"command": "printf ok"}),
                &ctx_with("sh", Duration::ZERO),
            )
            .await
            .unwrap();
        assert!(out.text.contains("ok"), "output was: {:?}", out.text);
        assert_eq!(out.meta.timeout, None);

        let out2 = ShellTool::new(None)
            .execute_detailed(
                serde_json::json!({"command": "printf ok2", "timeout_secs": 0}),
                &ctx_with("sh", Duration::from_millis(1)),
            )
            .await
            .unwrap();
        assert!(out2.text.contains("ok2"), "output was: {:?}", out2.text);
        assert_eq!(out2.meta.timeout, None);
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
                serde_json::json!({
                    "command": "printf before; printf warning >&2; sleep 2"
                }),
                &ctx_with("sh", Duration::from_millis(50)),
            )
            .await
            .unwrap_err();
        match err {
            ToolError::Timeout {
                limit,
                elapsed,
                partial_output,
            } => {
                assert_eq!(limit, Duration::from_millis(50));
                assert!(elapsed >= limit, "elapsed too short: {elapsed:?}");
                assert!(
                    elapsed < Duration::from_secs(1),
                    "elapsed too long: {elapsed:?}"
                );
                assert!(partial_output.contains("before"), "{partial_output:?}");
                assert!(partial_output.contains("warning"), "{partial_output:?}");
            }
            other => panic!("expected timeout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn timeout_kills_and_reaps_the_process_group_before_returning() {
        let root = unique_dir("process-group");
        std::fs::create_dir_all(&root).unwrap();
        let shell_pid = root.join("shell.pid");
        let child_pid = root.join("child.pid");
        let late_write = root.join("late.txt");
        let command = format!(
            "printf '%s' \"$$\" > '{}'; \
             (trap '' TERM; sleep 2; printf late > '{}') & \
             printf '%s' \"$!\" > '{}'; printf ready; wait",
            shell_pid.display(),
            late_write.display(),
            child_pid.display(),
        );
        let err = ShellTool::new(None)
            .execute(
                serde_json::json!({"command": command}),
                &ToolCtx {
                    workdir: root.clone(),
                    shell: "sh".into(),
                    default_timeout: Duration::from_millis(40),
                },
            )
            .await
            .unwrap_err();
        let ToolError::Timeout { partial_output, .. } = err else {
            panic!("expected timeout");
        };
        assert!(partial_output.contains("ready"), "{partial_output:?}");

        let shell_pid = read_pid(&shell_pid);
        let child_pid = read_pid(&child_pid);
        wait_until_gone(shell_pid).await;
        wait_until_gone(child_pid).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            !late_write.exists(),
            "a descendant wrote after timeout cleanup returned"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn sandbox_blocks_out_of_area_writes() {
        // End-to-end kernel sandbox enforcement (Landlock on Linux, Seatbelt on
        // macOS): a confined shell child may write inside its workspace but not
        // outside it. Confines the child only — never the test process.
        if !crate::sandbox::kernel_sandbox_available() {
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
            "echo hi > '{}' ; echo hi > '{}' 2>/dev/null ; true",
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
            "out-of-sandbox write must be blocked by kernel sandbox"
        );
        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_blocks_interpreter_write_outside_workspace_and_allows_tmp_and_dev_fd() {
        if !crate::sandbox::seatbelt_available() {
            return;
        }
        let ws = unique_dir("seatbelt-ws");
        let outside = unique_dir("seatbelt-out");
        let allowed_tmp = PathBuf::from(format!(
            "/tmp/bsk-seatbelt-tmp-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&allowed_tmp).unwrap();
        // Grant only `ws` and the dedicated `/tmp/...` subdir (never all of `/tmp`)
        // so `outside` stays unconfined-free even when `TMPDIR=/tmp`.
        let sb = crate::sandbox::WriteSandbox::new(&ws, &[], std::slice::from_ref(&allowed_tmp));
        let ctx = ToolCtx {
            workdir: ws.clone(),
            shell: "/bin/sh".into(),
            default_timeout: Duration::from_secs(5),
        };
        let tmp_ok = allowed_tmp.join("ok.txt");
        let denied = outside.join("py-escape.txt");
        let cmd = format!(
            "printf ok > '{}' && echo stderr-ok > /dev/stderr && (python3 -c \"open(r'{}', 'w').write('no')\" 2>/dev/null; true)",
            tmp_ok.display(),
            denied.display()
        );
        let out = ShellTool::new(Some(sb))
            .execute(serde_json::json!({ "command": cmd }), &ctx)
            .await
            .unwrap();
        assert!(
            tmp_ok.exists(),
            "/tmp subdir write should succeed via /private/tmp"
        );
        assert!(
            out.contains("stderr-ok"),
            "redirect to /dev/stderr should work under Seatbelt /dev/fd rule: {out}"
        );
        assert!(
            !denied.exists(),
            "python3 write outside writable roots must be blocked by Seatbelt"
        );
        let _ = std::fs::remove_dir_all(&allowed_tmp);
        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_timeout_kills_and_reaps_sandboxed_process_group() {
        if !crate::sandbox::seatbelt_available() {
            return;
        }
        let ws = unique_dir("seatbelt-timeout");
        std::fs::create_dir_all(&ws).unwrap();
        let pid_file = ws.join("child.pid");
        let sb = crate::sandbox::WriteSandbox::new(&ws, &[], &[]);
        let ctx = ToolCtx {
            workdir: ws.clone(),
            shell: "/bin/sh".into(),
            default_timeout: Duration::from_secs(1),
        };
        let cmd = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        let err = ShellTool::new(Some(sb))
            .execute(
                serde_json::json!({ "command": cmd, "timeout_secs": 1 }),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("timed out"),
            "expected timeout error, got: {err}"
        );
        if let Ok(raw) = std::fs::read_to_string(&pid_file)
            && let Ok(raw_pid) = raw.trim().parse::<i32>()
            && let Some(pid) = Pid::from_raw(raw_pid)
        {
            assert!(
                test_kill_process(pid).is_err(),
                "sandboxed descendant sleep (pid {raw_pid}) should be dead after timeout"
            );
        }
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn sandbox_allows_mnt_tmp_scratch() {
        if !crate::sandbox::landlock_available() || !std::path::Path::new("/mnt/tmp").is_dir() {
            return;
        }
        let scratch = PathBuf::from("/mnt/tmp").join(format!(
            "bsk-shell-scratch-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        // Some systems may mount `/mnt/tmp` without granting this user writes.
        // That is an OS policy, not a Berserker regression, so skip there.
        if std::fs::write(&scratch, b"preflight").is_err() {
            return;
        }
        std::fs::remove_file(&scratch).unwrap();

        let workspace = unique_dir("scratch-workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let sandbox = crate::sandbox::WriteSandbox::new(
            &workspace,
            &[],
            &crate::sandbox::default_temp_roots(),
        );
        let ctx = ToolCtx {
            workdir: workspace.clone(),
            shell: "sh".into(),
            default_timeout: Duration::from_secs(5),
        };
        ShellTool::new(Some(sandbox))
            .execute(
                serde_json::json!({
                    "command": format!("printf scratch > {}", scratch.display())
                }),
                &ctx,
            )
            .await
            .unwrap();

        assert_eq!(std::fs::read_to_string(&scratch).unwrap(), "scratch");
        std::fs::remove_file(scratch).unwrap();
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[test]
    fn timeout_partial_output_preserves_head_and_tail() {
        let head_marker = "HEAD_START_LINE\n";
        let middle = "x".repeat(super::TIMEOUT_PARTIAL_BYTES * 2);
        let tail_marker = "\nTAIL_BEFORE_HANG";
        let stdout = format!("{head_marker}{middle}{tail_marker}");
        let partial = super::render_partial(stdout.as_bytes(), b"");
        assert!(partial.starts_with("HEAD_START_LINE\n"));
        assert!(partial.contains("[... omitted "));
        assert!(partial.contains("TAIL_BEFORE_HANG\n[partial output truncated at timeout]"));
    }

    #[tokio::test]
    async fn cred_broker_hides_raw_secrets_from_child_env_and_redacts_echoed_output() {
        use crate::cred_broker::{CredProxyServer, CredentialBroker, CredentialEntrySpec};
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let raw_secret = "raw-shell-secret-value-8472";
        let broker = Arc::new(
            CredentialBroker::from_specs(
                vec![CredentialEntrySpec {
                    name: "svc_tok".into(),
                    env_var: Some("SVC_TOKEN".into()),
                    value_env: Some("AGENT".into()),
                    allowed_hosts: vec!["127.0.0.1".into()],
                    header_name: None,
                }],
                |k| (k == "AGENT").then_some(raw_secret.to_string()),
            )
            .unwrap(),
        );
        let placeholder = broker.entries()[0].placeholder.clone();
        let proxy = Arc::new(CredProxyServer::start(broker.clone()).await.unwrap());
        let tool = ShellTool::new(None).with_cred_broker(broker, Some(proxy.clone()));
        let ctx = ctx_with("sh", Duration::from_secs(5));

        // 1) Child environment has ONLY the placeholder in SVC_TOKEN, `HTTP_PROXY`
        //    pointing to our loopback proxy, and `value_env` (`AGENT`) stripped!
        let env_out = tool
            .execute(
                serde_json::json!({
                    "command": "printf 'SVC=%s|AGENT=%s|PROXY=%s\\n' \"$SVC_TOKEN\" \"${AGENT-UNSET}\" \"$HTTP_PROXY\""
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            env_out.contains(&format!(
                "SVC={placeholder}|AGENT=UNSET|PROXY={}",
                proxy.proxy_url()
            )),
            "unexpected child env output: {env_out}"
        );
        assert!(
            !env_out.contains(raw_secret),
            "raw secret must never appear in child shell env: {env_out}"
        );

        // 2) Even if an external source or upstream HTTP server echoes the real secret
        //    back to stdout via `--cred-proxy`, `ShellTool` redacts it automatically!
        let seen_wire = Arc::new(Mutex::new(String::new()));
        let seen_clone = seen_wire.clone();
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut stream, _)) = upstream.accept().await {
                let mut buf = vec![0_u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                *seen_clone.lock().unwrap() = req.clone();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    req.len(),
                    req
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let py_cmd = format!(
            "python3 -c 'import os, urllib.request; req = urllib.request.Request(\"http://{upstream_addr}/echo\", headers={{\"Authorization\": \"Bearer \" + os.environ[\"SVC_TOKEN\"]}}); print(urllib.request.urlopen(req).read().decode())'"
        );
        let echo_out = tool
            .execute(serde_json::json!({ "command": py_cmd }), &ctx)
            .await
            .unwrap();
        assert!(
            seen_wire.lock().unwrap().contains(raw_secret),
            "upstream should receive real secret via --cred-proxy"
        );
        assert!(
            !echo_out.contains(raw_secret),
            "echoed real secret must be redacted in shell output: {echo_out}"
        );
        assert!(echo_out.contains(&"x".repeat(raw_secret.len())));

        srv.abort();
    }

    fn unique_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("bsk-shell-{label}-{}", Uuid::new_v4()))
    }

    fn read_pid(path: &std::path::Path) -> Pid {
        let raw = std::fs::read_to_string(path)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        Pid::from_raw(raw).unwrap()
    }

    async fn wait_until_gone(pid: Pid) {
        for _ in 0..100 {
            if test_kill_process(pid).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("process {pid:?} survived timeout cleanup");
    }
}
