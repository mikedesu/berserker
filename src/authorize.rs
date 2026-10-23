//! The structural authorization chokepoint every tool call passes through
//! before it executes, plus the operator-approval seam.
//!
//! **Low friction is the thesis** (see `CLAUDE.md`): the default posture is
//! *allow*. berserker does not nag for permission on ordinary local tool use.
//! The chokepoint exists so a few deterministic, code-owned policies can block
//! (or, for the one case the operator asked for, prompt) without the loop ever
//! having a per-tool "may I?" convention a prompt injection could flip. A denial
//! is returned to the model as a defect (a tool error), never as a human prompt.
//!
//! Decisions carry three effects: `Allow`, `Deny` (block + tell the model to
//! pivot), and `Ask` (hand off to the operator for yes/no). `Ask` is reserved
//! for genuinely irreversible or out-of-bounds actions — in Slice 2b, a write
//! outside the workspace root — and is the seam the Phase 5 PARK will reuse.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::Value;

use crate::tools::files::resolve;

/// What the authorizer decided for one tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Allow,
    Deny,
    /// Hand off to the operator for a yes/no decision.
    Ask,
}

/// An authorization decision.
#[derive(Debug, Clone)]
pub struct Decision {
    pub effect: Effect,
    /// Shown to the model on `Deny`, or to the operator on `Ask`.
    pub reason: Option<String>,
    /// For `Ask`: the key to [`Authorizer::remember`] if the operator approves.
    pub remember: Option<String>,
}

impl Decision {
    pub fn allow() -> Self {
        Decision {
            effect: Effect::Allow,
            reason: None,
            remember: None,
        }
    }
    pub fn deny(reason: impl Into<String>) -> Self {
        Decision {
            effect: Effect::Deny,
            reason: Some(reason.into()),
            remember: None,
        }
    }
    pub fn ask(reason: impl Into<String>, remember: impl Into<String>) -> Self {
        Decision {
            effect: Effect::Ask,
            reason: Some(reason.into()),
            remember: Some(remember.into()),
        }
    }
}

/// The tool call being authorized: its name and parsed arguments (so policies
/// can gate on a `write_file` path or a `shell` command, not just the name).
#[derive(Debug, Clone, Copy)]
pub struct Invocation<'a> {
    pub tool: &'a str,
    pub args: &'a Value,
}

/// Decides whether a tool call may run. A code-owned safety surface — cheap and
/// deterministic, never a model prompt.
pub trait Authorizer: Send + Sync {
    fn authorize(&self, call: &Invocation) -> Decision;
    /// Record an operator approval (e.g. whitelist a path). Default: no-op.
    fn remember(&self, _key: &str) {}
}

/// Asks the operator to approve an `Ask` decision. The CLI implements this with
/// a terminal prompt; full-auto modes will auto-deny or PARK.
#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, prompt: &str) -> bool;
}

/// Allow everything (used in tests and as a trivial baseline).
pub struct AllowAll;

impl Authorizer for AllowAll {
    fn authorize(&self, _call: &Invocation) -> Decision {
        Decision::allow()
    }
}

/// Deny every `Ask` without prompting — the safe default when no interactive
/// operator is wired in.
pub struct DenyingApprover;

#[async_trait]
impl Approver for DenyingApprover {
    async fn approve(&self, _prompt: &str) -> bool {
        false
    }
}

/// The engagement policy: the real authorizer `berserker run` uses.
///
/// Slice 2b-i enforces two local policies:
/// * **write confinement** — `write_file`/`edit_file` inside the workspace root
///   run silently; outside the root they need an operator-approved whitelist
///   entry (per exact file, never a directory), otherwise `Ask`.
/// * **catastrophic `shell` guard** — a coarse argv denylist refuses a handful
///   of unrecoverable commands.
/// * **scope gate** — `http_fetch` to a host not in `scope` is denied (and an
///   empty scope denies everything: fail-closed). The self-ID header and
///   per-host rate limit are enforced inside the `http_fetch` tool itself.
pub struct EngagementPolicy {
    workspace_root: PathBuf,
    write_whitelist: Mutex<HashSet<PathBuf>>,
    scope: Vec<String>,
}

impl EngagementPolicy {
    /// `workspace_root` should be absolute (ideally canonicalized). `scope` is
    /// the in-scope host list (exact or `*.domain`); empty = fail-closed.
    pub fn new(workspace_root: PathBuf, scope: Vec<String>) -> Self {
        EngagementPolicy {
            workspace_root,
            write_whitelist: Mutex::new(HashSet::new()),
            scope,
        }
    }

    fn authorize_write(&self, path: &str) -> Decision {
        let target = normalize(&resolve(&self.workspace_root, path));
        if target.starts_with(&self.workspace_root) {
            return Decision::allow();
        }
        if self.write_whitelist.lock().unwrap().contains(&target) {
            return Decision::allow();
        }
        Decision::ask(
            format!(
                "the model wants to write OUTSIDE the workspace: {}",
                target.display()
            ),
            target.to_string_lossy().into_owned(),
        )
    }
}

impl Authorizer for EngagementPolicy {
    fn authorize(&self, call: &Invocation) -> Decision {
        match call.tool {
            "write_file" | "edit_file" => match call.args.get("path").and_then(Value::as_str) {
                // No path → let the tool surface the argument error itself.
                None => Decision::allow(),
                Some(path) => self.authorize_write(path),
            },
            "shell" => {
                let command = call
                    .args
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match catastrophic(command) {
                    Some(reason) => {
                        Decision::deny(format!("refused catastrophic command: {reason}"))
                    }
                    None => Decision::allow(),
                }
            }
            "http_fetch" => {
                let url = call.args.get("url").and_then(Value::as_str).unwrap_or("");
                match host_of(url) {
                    None => Decision::deny("http_fetch needs a valid absolute URL with a host"),
                    Some(host) if self.scope.is_empty() => Decision::deny(format!(
                        "out of scope: {host} — no scope configured; set engagement.scope or --scope"
                    )),
                    Some(host) if host_in_scope(&host, &self.scope) => Decision::allow(),
                    Some(host) => Decision::deny(format!(
                        "out of scope: {host} (in scope: {})",
                        self.scope.join(", ")
                    )),
                }
            }
            _ => Decision::allow(),
        }
    }

    fn remember(&self, key: &str) {
        self.write_whitelist
            .lock()
            .unwrap()
            .insert(PathBuf::from(key));
    }
}

/// Lexically normalize a path (resolve `.` and `..` without touching the disk),
/// so containment checks work on files that do not exist yet.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The host of an absolute URL, if it parses and has one.
fn host_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
}

/// Whether `host` matches any scope pattern. Patterns are exact (`example.com`)
/// or wildcard (`*.example.com`, which also matches the apex `example.com`).
fn host_in_scope(host: &str, scope: &[String]) -> bool {
    let host = host.to_ascii_lowercase();
    scope.iter().any(|pattern| {
        let pattern = pattern.trim().to_ascii_lowercase();
        match pattern.strip_prefix("*.") {
            Some(suffix) => host == suffix || host.ends_with(&format!(".{suffix}")),
            None => host == pattern,
        }
    })
}

/// A tiny, high-precision denylist of unrecoverable shell commands. Returns the
/// reason if `command` matches. Coarse by design — it catches the classic
/// footguns, not every possible phrasing.
pub fn catastrophic(command: &str) -> Option<String> {
    // Fork bomb, whitespace-insensitive.
    if command.replace([' ', '\t'], "").contains(":(){:|:&};:") {
        return Some("fork bomb".into());
    }

    let tokens: Vec<&str> = command.split_whitespace().collect();
    let first = tokens.first().copied().unwrap_or("");

    // rm -rf of a root/home path.
    if tokens.contains(&"rm") {
        let flags: Vec<&str> = tokens
            .iter()
            .copied()
            .filter(|t| t.starts_with('-'))
            .collect();
        let recursive = flags.iter().any(|t| t.contains('r') || *t == "--recursive");
        let force = flags.iter().any(|t| t.contains('f') || *t == "--force");
        const DANGER: &[&str] = &["/", "/*", "~", "~/", "$HOME", "$HOME/", "/root", "/home"];
        if recursive && force && tokens.iter().any(|t| DANGER.contains(t)) {
            return Some("recursive force-remove of a root/home path".into());
        }
    }

    if first.starts_with("mkfs") {
        return Some("filesystem format (mkfs)".into());
    }
    // dd writing to a real device node — the harmless pseudo-devices are fine.
    if first == "dd" {
        const SAFE_DEVS: &[&str] = &[
            "null", "zero", "full", "random", "urandom", "stdin", "stdout", "stderr", "tty", "fd",
            "pts", "ptmx",
        ];
        let to_real_device = tokens
            .iter()
            .filter_map(|t| t.strip_prefix("of=/dev/"))
            .any(|dev| {
                let name = dev.split('/').next().unwrap_or(dev);
                !SAFE_DEVS.contains(&name)
            });
        if to_real_device {
            return Some("dd to a device".into());
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn allow_all_allows() {
        let args = json!({});
        let d = AllowAll.authorize(&Invocation {
            tool: "shell",
            args: &args,
        });
        assert_eq!(d.effect, Effect::Allow);
    }

    fn policy() -> EngagementPolicy {
        EngagementPolicy::new(PathBuf::from("/work/proj"), vec![])
    }

    #[test]
    fn write_inside_workspace_is_allowed() {
        let args = json!({"path": "src/main.rs"});
        let d = policy().authorize(&Invocation {
            tool: "write_file",
            args: &args,
        });
        assert_eq!(d.effect, Effect::Allow);
    }

    #[test]
    fn write_outside_workspace_asks_then_remembers() {
        let p = policy();
        let args = json!({"path": "/etc/hosts"});
        let d = p.authorize(&Invocation {
            tool: "write_file",
            args: &args,
        });
        assert_eq!(d.effect, Effect::Ask);
        let key = d.remember.unwrap();
        assert_eq!(key, "/etc/hosts");

        // After the operator approves, that exact file is allowed.
        p.remember(&key);
        let d2 = p.authorize(&Invocation {
            tool: "write_file",
            args: &json!({"path": "/etc/hosts"}),
        });
        assert_eq!(d2.effect, Effect::Allow);
        // A different outside file still asks.
        let d3 = p.authorize(&Invocation {
            tool: "edit_file",
            args: &json!({"path": "/etc/passwd"}),
        });
        assert_eq!(d3.effect, Effect::Ask);
    }

    #[test]
    fn escape_via_parent_dirs_is_outside() {
        let args = json!({"path": "../../etc/hosts"});
        let d = policy().authorize(&Invocation {
            tool: "write_file",
            args: &args,
        });
        assert_eq!(d.effect, Effect::Ask);
    }

    #[test]
    fn shell_catastrophic_is_denied_else_allowed() {
        let p = policy();
        for bad in [
            "rm -rf /",
            "rm -fr ~",
            "rm -r -f /home",
            "mkfs.ext4 /dev/sda",
            "dd if=x of=/dev/sda",
        ] {
            let d = p.authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": bad }),
            });
            assert_eq!(d.effect, Effect::Deny, "should deny: {bad}");
        }
        let ok = p.authorize(&Invocation {
            tool: "shell",
            args: &json!({"command": "rm -rf target/debug"}),
        });
        assert_eq!(ok.effect, Effect::Allow);
    }

    #[test]
    fn fork_bomb_is_caught() {
        assert!(catastrophic(":(){ :|:& };:").is_some());
    }

    #[test]
    fn dd_distinguishes_real_devices_from_pseudo() {
        // Harmless pseudo-devices are allowed; real/unknown device nodes are not.
        assert!(catastrophic("dd if=/dev/zero of=/dev/null bs=1M count=1").is_none());
        assert!(catastrophic("dd if=/dev/zero of=/dev/stdout").is_none());
        assert!(catastrophic("dd if=x of=/dev/sda").is_some());
        assert!(catastrophic("dd if=x of=/dev/nvme0n1").is_some());
        assert!(catastrophic("dd if=x of=/dev/disk/by-id/wwn-0x5").is_some());
    }

    #[test]
    fn http_fetch_scope_gate() {
        let p = EngagementPolicy::new(PathBuf::from("/work/proj"), vec!["*.example.com".into()]);
        let allow = p.authorize(&Invocation {
            tool: "http_fetch",
            args: &json!({"url": "https://api.example.com/x"}),
        });
        assert_eq!(allow.effect, Effect::Allow);
        let apex = p.authorize(&Invocation {
            tool: "http_fetch",
            args: &json!({"url": "https://example.com/"}),
        });
        assert_eq!(apex.effect, Effect::Allow);
        let deny = p.authorize(&Invocation {
            tool: "http_fetch",
            args: &json!({"url": "https://evil.test/"}),
        });
        assert_eq!(deny.effect, Effect::Deny);
    }

    #[test]
    fn http_fetch_empty_scope_is_fail_closed() {
        let d = policy().authorize(&Invocation {
            tool: "http_fetch",
            args: &json!({"url": "https://example.com/"}),
        });
        assert_eq!(d.effect, Effect::Deny);
    }

    #[test]
    fn host_in_scope_matching() {
        assert!(host_in_scope("example.com", &["example.com".into()]));
        assert!(host_in_scope("a.example.com", &["*.example.com".into()]));
        assert!(host_in_scope("example.com", &["*.example.com".into()]));
        assert!(!host_in_scope("notexample.com", &["example.com".into()]));
        assert!(!host_in_scope(
            "example.com.evil.test",
            &["*.example.com".into()]
        ));
    }
}
