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
/// It enforces two *local* safety policies — and deliberately does **not** gate
/// web traffic:
/// * **write confinement** — `write_file`/`edit_file` inside the workspace root
///   run silently; outside the root they need an operator-approved whitelist
///   entry (per exact file, never a directory), otherwise `Ask`.
/// * **catastrophic `shell` guard** — a coarse argv denylist refuses a handful
///   of unrecoverable commands.
///
/// **No scope gate on network access** (operator decision, 2026-10-23): the
/// operator asserts authorization, and `shell` can already run `curl` to any
/// host, so gating `http_fetch` only crippled the better tool. `http_fetch` may
/// reach any URL (`_ => allow`); `scope` now only seeds redaction and, later,
/// an *optional* leash for unattended full-auto. The self-ID header and the
/// per-host rate limit live inside the `http_fetch` tool itself (the rate limit
/// is pacing, not a gate — it never refuses). Sending exploit traffic only to
/// authorized targets is doctrine the agent follows (prompt), not a hard gate.
pub struct EngagementPolicy {
    workspace_root: PathBuf,
    /// Additional writable roots declared up front (`--allow-write` /
    /// `[engagement].allow_write`). A write inside any of these — like one inside
    /// the workspace root — is allowed silently. Lexically normalized at build.
    allow_roots: Vec<PathBuf>,
    /// System temp dir(s) (`$TMPDIR`/`std::env::temp_dir()` and a literal `/tmp`),
    /// auto-allowed as writable scratch even in default mode — countless benign
    /// commands write there, so gating it would stall normal work. Normalized at build.
    temp_roots: Vec<PathBuf>,
    write_whitelist: Mutex<HashSet<PathBuf>>,
    /// When set, deny autonomous outward actions (a VPN/region change) and route
    /// them to the operator — the unattended-autonomy (`hunt`/`loop`) posture. Off
    /// for interactive `run`/`resume`, where the operator is present to decide.
    block_outward: bool,
    /// Zero-nag "slayer" mode: write confinement is **off** — the agent may write
    /// anywhere, no prompt, whatever the tool (file tools *or* `shell`). Only the
    /// catastrophic-write floor still applies (and the outward/VPN gate, separately).
    slayer: bool,
}

impl EngagementPolicy {
    /// `workspace_root` should be absolute (ideally canonicalized).
    pub fn new(workspace_root: PathBuf) -> Self {
        // Auto-allow the system temp dir as writable scratch (both the resolved
        // `$TMPDIR`/`std::env::temp_dir()` and a literal `/tmp`, if different).
        let mut temp_roots = vec![normalize(&std::env::temp_dir())];
        let slash_tmp = PathBuf::from("/tmp");
        if !temp_roots.contains(&slash_tmp) {
            temp_roots.push(slash_tmp);
        }
        EngagementPolicy {
            workspace_root,
            allow_roots: Vec::new(),
            temp_roots,
            write_whitelist: Mutex::new(HashSet::new()),
            block_outward: false,
            slayer: false,
        }
    }

    /// Enable the outward-action gate (unattended autonomy): an autonomous VPN /
    /// network-region change is denied so it cannot bypass the operator PARK. A
    /// code-owned rail — the Phase-5 analog of write-confinement — not a user knob.
    pub fn blocking_outward(mut self, on: bool) -> Self {
        self.block_outward = on;
        self
    }

    /// Declare additional writable roots beyond the workspace (`--allow-write`).
    /// Paths are lexically normalized; a write inside any of them is allowed
    /// silently. The caller passes absolute paths (relative ones should be resolved
    /// against the workspace root first).
    pub fn allow_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.allow_roots = roots.iter().map(|r| normalize(r)).collect();
        self
    }

    /// Enable zero-nag "slayer" mode: turn write confinement **off** (the agent may
    /// write anywhere, no prompt, by any tool). The catastrophic-write floor still applies.
    pub fn slayer(mut self, on: bool) -> Self {
        self.slayer = on;
        self
    }

    fn authorize_write(&self, path: &str) -> Decision {
        let target = normalize(&resolve(&self.workspace_root, path));
        self.decide_write(&target)
    }

    /// Decide one write to an already-normalized absolute `target`. Shared by the
    /// `write_file`/`edit_file` tools **and** by each write target parsed out of a
    /// `shell` command, so "write" means the same thing however it happens. Order:
    /// catastrophic floor (always) → slayer (write anywhere) → writable area →
    /// session whitelist → `Ask`.
    fn decide_write(&self, target: &Path) -> Decision {
        // Catastrophic-write floor: a protected system path is refused outright, in
        // every mode (default, whitelist, slayer alike). Checked first so nothing
        // downstream — not even `--slayer` — can grant it.
        if let Some(reason) = catastrophic_write(target) {
            return Decision::deny(format!("refused catastrophic write: {reason}"));
        }
        // A `/dev` path that cleared the floor is a harmless pseudo-device
        // (`/dev/null`, `/dev/stdout`, …) — always writable (e.g. `cmd > /dev/null`).
        if target.starts_with("/dev") {
            return Decision::allow();
        }
        // Slayer: no write confinement — the agent may write anywhere (floor passed).
        if self.slayer {
            return Decision::allow();
        }
        // Default mode: confined to the workspace, a declared `--allow-write` root,
        // or the system temp dir.
        if self.in_writable_area(target) {
            return Decision::allow();
        }
        // Previously operator-approved this exact path this session.
        if self.write_whitelist.lock().unwrap().contains(target) {
            return Decision::allow();
        }
        Decision::ask(
            format!(
                "the model wants to write OUTSIDE the writable area: {}",
                target.display()
            ),
            target.to_string_lossy().into_owned(),
        )
    }

    /// Is `target` inside the workspace, a declared `--allow-write` root, or temp?
    fn in_writable_area(&self, target: &Path) -> bool {
        target.starts_with(&self.workspace_root)
            || self.allow_roots.iter().any(|r| target.starts_with(r))
            || self.temp_roots.iter().any(|r| target.starts_with(r))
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
                if let Some(reason) = catastrophic(command) {
                    return Decision::deny(format!("refused catastrophic command: {reason}"));
                }
                // Outward-action gate (unattended autonomy only): an autonomous
                // VPN/region change is the operator's call — never evade this way.
                // Routed to PARK (the agent records it with the `park` tool and
                // pivots) rather than performed. Off for interactive runs.
                if self.block_outward
                    && let Some(reason) = outward_action(command)
                {
                    return Decision::deny(format!(
                        "refused autonomous {reason} — this is the operator's call; \
                         record it with the `park` tool and keep working"
                    ));
                }
                // Write confinement for shell writes: each path the command would write
                // (cp/mv/tee/dd/install destinations, `>`/`>>` redirects, across `;`/`&&`/`|`
                // statements, `~`/`$HOME` expanded) runs through the same `decide_write` as
                // the file tools. This is the pre-exec **fast-path** (a clean "blocked, pivot"
                // before the command runs) and the **fallback** when kernel Landlock is
                // unavailable — Landlock (Slice 5j) is the real, airtight enforcement. Coarse
                // by design; the catastrophic floor applies here too.
                let home = std::env::var_os("HOME").map(PathBuf::from);
                for raw in shell_write_targets(command) {
                    let expanded = match &home {
                        Some(h) => expand_home(&raw, h),
                        None => raw,
                    };
                    let target = normalize(&resolve(&self.workspace_root, &expanded));
                    let decision = self.decide_write(&target);
                    if decision.effect != Effect::Allow {
                        return decision;
                    }
                }
                Decision::allow()
            }
            // `http_fetch` is intentionally un-gated — it falls through to allow,
            // like `curl` in `shell`. The tool paces per host and self-IDs.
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

/// A tiny, high-precision denylist of **catastrophic write targets**: system
/// paths that must never be written or overwritten, in any mode (the write/edit
/// analog of [`catastrophic`]). Takes an already-normalized absolute target and
/// returns the reason when it lands inside a protected system tree.
///
/// Deliberately conservative — it guards the OS itself, **not** the operator's
/// home, `/tmp`, `/usr/local`, `/usr/share`, or the harmless `/dev` pseudo-devices
/// (`/dev/null`, `/dev/stdout`, …), so ordinary work (and `> /dev/null`) is never
/// blocked. This is a floor: it holds even under `--slayer` and an approved
/// per-file whitelist entry (both are checked *after* it).
pub fn catastrophic_write(target: &Path) -> Option<String> {
    // `/dev` is protected, but the harmless pseudo-devices are fine — writing to
    // `/dev/null` (or redirecting there) is normal and non-destructive.
    if let Ok(under) = target.strip_prefix("/dev") {
        const SAFE_DEVS: &[&str] = &[
            "null", "zero", "full", "random", "urandom", "stdin", "stdout", "stderr", "tty", "fd",
            "pts", "ptmx",
        ];
        return match under.components().next() {
            None => Some("protected system path /dev".into()),
            Some(c) => {
                let name = c.as_os_str().to_str().unwrap_or("");
                if SAFE_DEVS.contains(&name) {
                    None
                } else {
                    Some("protected device node under /dev".into())
                }
            }
        };
    }
    const PROTECTED: &[&str] = &[
        "/boot",
        "/proc",
        "/sys",
        "/etc",
        "/bin",
        "/sbin",
        "/lib",
        "/lib32",
        "/lib64",
        "/usr/bin",
        "/usr/sbin",
        "/usr/lib",
        "/usr/lib32",
        "/usr/lib64",
    ];
    PROTECTED
        .iter()
        .find(|root| target.starts_with(root))
        .map(|root| format!("protected system path {root}"))
}

/// A tiny, high-precision denylist of **VPN / network-region** shell commands —
/// the one outward action berserker gates in code (doctrine: *never rotate VPN or
/// region to evade*). Returns the reason if `command` matches. Deliberately coarse
/// and conservative: it catches the common VPN clients so an unattended agent can't
/// change where its traffic originates on its own, and leaves everything else to
/// the `park` tool + doctrine. Web traffic itself is **never** gated here.
pub fn outward_action(command: &str) -> Option<String> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    let first = tokens.first().copied().unwrap_or("");
    // The binary name, without any leading path (e.g. `/usr/sbin/openvpn`).
    let bin = first.rsplit('/').next().unwrap_or(first);

    // Dedicated VPN clients: the binary alone is enough (connecting is their point).
    const VPN_BINS: &[&str] = &[
        "openvpn",
        "wg-quick",
        "protonvpn",
        "protonvpn-cli",
        "nordvpn",
        "expressvpn",
        "mullvad",
        "warp-cli",
        "windscribe",
        "cyberghostvpn",
    ];
    if VPN_BINS.contains(&bin) {
        return Some(format!("VPN/region change ({bin})"));
    }
    // `wg set` / `wg setconf` bring up a WireGuard tunnel (bare `wg show` is a
    // harmless read, so gate only the mutating subcommands).
    if bin == "wg"
        && tokens
            .iter()
            .any(|t| matches!(*t, "set" | "setconf" | "syncconf"))
    {
        return Some("VPN/region change (wg)".into());
    }
    // `tailscale up` / `tailscale login` join a tailnet (change egress); `status` etc. don't.
    if bin == "tailscale" && tokens.iter().any(|t| matches!(*t, "up" | "login")) {
        return Some("VPN/region change (tailscale)".into());
    }
    // `nmcli ... vpn up` / `nmcli connection up <vpn>` via NetworkManager.
    if bin == "nmcli" && tokens.contains(&"vpn") {
        return Some("VPN/region change (nmcli vpn)".into());
    }
    None
}

/// Best-effort extraction of the filesystem paths a `shell` command would **write**
/// — the destinations of `cp`/`mv`/`install`, every `tee` file arg, a `dd of=`
/// target, and `>`/`>>` redirects (spaced or attached, incl. `2>`/`&>`). Coarse by
/// design (whitespace tokenization, like [`catastrophic`]): it catches how an agent
/// normally writes, not every phrasing — a deliberately obfuscated write (`sh -c`,
/// `eval`, base64) can slip, and tools we don't model (`git`, `curl -o`, `sed -i`)
/// aren't covered. A true jail needs OS sandboxing. The caller resolves + normalizes.
pub fn shell_write_targets(command: &str) -> Vec<String> {
    // Split into statements on shell separators so each command's verb is seen — a
    // chained `… && cp x /out` would otherwise hide the `cp` behind the first verb.
    // Coarse: over-splitting (e.g. `&&`/`||` into empty pieces) is harmless here.
    let mut targets: Vec<String> = Vec::new();
    for segment in command.split([';', '\n', '&', '|']) {
        collect_segment_write_targets(segment, &mut targets);
    }
    targets
}

/// Extract the write targets of one shell statement (no separators): `>`/`>>`
/// redirects (spaced or attached) and the destinations of `cp`/`mv`/`install`,
/// `tee`, and `dd of=`.
fn collect_segment_write_targets(segment: &str, targets: &mut Vec<String>) {
    let raw: Vec<&str> = segment.split_whitespace().collect();
    let mut cleaned: Vec<&str> = Vec::new();

    let mut i = 0;
    while i < raw.len() {
        let tok = raw[i];
        if is_redirect_op(tok) {
            // Spaced redirect: the next token is the file (unless it is an fd dup).
            if let Some(next) = raw.get(i + 1) {
                if !next.starts_with('&') {
                    let target = strip_unescaped_command_closers(next);
                    if !target.is_empty() {
                        targets.push(target.to_string());
                    }
                }
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(path) = attached_redirect_target(tok) {
            targets.push(path);
            i += 1;
            continue;
        }
        cleaned.push(tok);
        i += 1;
    }

    if let Some(first) = cleaned.first() {
        let bin = first.rsplit('/').next().unwrap_or(first);
        match bin {
            // Destination is the last non-flag argument.
            "cp" | "mv" | "install" => {
                if let Some(dest) = cleaned.iter().skip(1).rev().find(|t| !t.starts_with('-')) {
                    targets.push((*dest).to_string());
                }
            }
            // tee writes every non-flag file argument.
            "tee" => {
                for t in cleaned.iter().skip(1).filter(|t| !t.starts_with('-')) {
                    targets.push((*t).to_string());
                }
            }
            // dd writes its `of=` target.
            "dd" => {
                for t in &cleaned {
                    if let Some(p) = t.strip_prefix("of=") {
                        targets.push(p.to_string());
                    }
                }
            }
            _ => {}
        }
    }
}

/// Expand a leading `~` / `$HOME` in a shell path using `home`, so a write to `~/x`
/// is checked against the real home dir (the shell expands it before writing). Other
/// tokens pass through unchanged.
fn expand_home(path: &str, home: &Path) -> String {
    for prefix in ["~/", "$HOME/"] {
        if let Some(rest) = path.strip_prefix(prefix) {
            return home.join(rest).to_string_lossy().into_owned();
        }
    }
    if path == "~" || path == "$HOME" {
        return home.to_string_lossy().into_owned();
    }
    path.to_string()
}

/// A spaced shell redirect operator whose following token is a write target.
fn is_redirect_op(tok: &str) -> bool {
    matches!(
        tok,
        ">" | ">>" | ">|" | "&>" | "&>>" | "1>" | "1>>" | "2>" | "2>>"
    )
}

/// The file path in an *attached* redirect token (`>out`, `>>out`, `2>out`,
/// `&>out`, `>|out`), or `None` if `tok` is not an attached redirect — or is an fd
/// dup like `2>&1`.
fn attached_redirect_target(tok: &str) -> Option<String> {
    // Strip an optional leading `&` or fd digits, then one or two `>` and a `|`.
    let rest = match tok.strip_prefix('&') {
        Some(r) => r,
        None => tok.trim_start_matches(|c: char| c.is_ascii_digit()),
    };
    let rest = rest.strip_prefix('>')?;
    let rest = rest.strip_prefix('>').unwrap_or(rest);
    let rest = rest.strip_prefix('|').unwrap_or(rest);
    // Whitespace tokenization leaves a command-substitution closer attached to
    // its final redirect word: `$(stat file 2>/dev/null)` arrives here as
    // `/dev/null)`. The `)` is shell syntax, not part of the filesystem path.
    // Remove only unescaped trailing closers; `\)` remains a literal path byte.
    let rest = strip_unescaped_command_closers(rest);
    if rest.is_empty() || rest.starts_with('&') {
        None
    } else {
        Some(rest.to_string())
    }
}

/// Remove unescaped `)` tokens that close a shell subshell or `$(...)` after a
/// redirect word. With no intervening whitespace, the coarse tokenizer above
/// otherwise mistakes the closer for part of the path (`/dev/null)`). An escaped
/// closer (`\)`) is a literal filename character and must remain.
fn strip_unescaped_command_closers(mut token: &str) -> &str {
    while let Some(prefix) = token.strip_suffix(')') {
        let backslashes = prefix
            .as_bytes()
            .iter()
            .rev()
            .take_while(|&&byte| byte == b'\\')
            .count();
        if backslashes % 2 == 1 {
            break;
        }
        token = prefix;
    }
    token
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
        EngagementPolicy::new(PathBuf::from("/work/proj"))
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
        // A benign out-of-workspace path (not a protected system tree, so it asks
        // rather than being floored by the catastrophic-write guard).
        let args = json!({"path": "/srv/notes/a.txt"});
        let d = p.authorize(&Invocation {
            tool: "write_file",
            args: &args,
        });
        assert_eq!(d.effect, Effect::Ask);
        let key = d.remember.unwrap();
        assert_eq!(key, "/srv/notes/a.txt");

        // After the operator approves, that exact file is allowed.
        p.remember(&key);
        let d2 = p.authorize(&Invocation {
            tool: "write_file",
            args: &json!({"path": "/srv/notes/a.txt"}),
        });
        assert_eq!(d2.effect, Effect::Allow);
        // A different outside file still asks.
        let d3 = p.authorize(&Invocation {
            tool: "edit_file",
            args: &json!({"path": "/srv/notes/b.txt"}),
        });
        assert_eq!(d3.effect, Effect::Ask);
    }

    #[test]
    fn escape_via_parent_dirs_is_outside() {
        // `..` escapes the workspace; the normalized target (/srv/outside.txt) is
        // outside and not a protected system path, so it asks (not a silent allow).
        let args = json!({"path": "../../srv/outside.txt"});
        let d = policy().authorize(&Invocation {
            tool: "write_file",
            args: &args,
        });
        assert_eq!(d.effect, Effect::Ask);
    }

    #[test]
    fn catastrophic_write_refused_in_every_mode() {
        // Protected system paths are denied outright — never Ask, never Allow —
        // regardless of workspace/whitelist. The write analog of the shell guard.
        let p = policy();
        for bad in [
            "/etc/passwd",
            "/etc/cron.d/job",
            "/boot/grub/grub.cfg",
            "/usr/bin/ls",
            "/dev/sda",
            "/sys/kernel/x",
            "/bin/sh",
            "/lib/x.so",
        ] {
            for tool in ["write_file", "edit_file"] {
                let d = p.authorize(&Invocation {
                    tool,
                    args: &json!({ "path": bad }),
                });
                assert_eq!(
                    d.effect,
                    Effect::Deny,
                    "should deny catastrophic write: {bad}"
                );
            }
        }
    }

    #[test]
    fn catastrophic_write_spares_ordinary_paths() {
        // Conservative: the operator's home, /tmp, /usr/local, /usr/share, and
        // lookalikes (/etcfoo) are fine; only the OS trees are guarded.
        for ok in [
            "/home/u/notes.txt",
            "/tmp/scratch",
            "/usr/local/bin/tool",
            "/usr/share/x",
            "/etcfoo/x",
            "/srv/data/a",
            "/dev/null",
            "/dev/stdout",
        ] {
            assert!(
                catastrophic_write(Path::new(ok)).is_none(),
                "should spare: {ok}"
            );
        }
        for bad in [
            "/etc",
            "/etc/x",
            "/usr/lib/x",
            "/boot",
            "/dev",
            "/dev/sda",
            "/dev/nvme0n1",
        ] {
            assert!(
                catastrophic_write(Path::new(bad)).is_some(),
                "should guard: {bad}"
            );
        }
    }

    #[test]
    fn write_inside_an_allow_root_is_allowed() {
        // A declared extra root makes writes under it silent (like the workspace);
        // other outside paths still ask, and the catastrophic floor still wins.
        let p = EngagementPolicy::new(PathBuf::from("/work/proj"))
            .allow_roots(vec![PathBuf::from("/srv/out"), PathBuf::from("/data")]);
        for inside in ["/srv/out/report.md", "/data/x/y.txt"] {
            let d = p.authorize(&Invocation {
                tool: "write_file",
                args: &json!({ "path": inside }),
            });
            assert_eq!(
                d.effect,
                Effect::Allow,
                "declared root should allow: {inside}"
            );
        }
        // Outside the workspace and every declared root ⇒ still Ask.
        let d = p.authorize(&Invocation {
            tool: "write_file",
            args: &json!({ "path": "/srv/other/z" }),
        });
        assert_eq!(d.effect, Effect::Ask);
        // The catastrophic-write floor beats a recklessly declared root.
        let p2 = EngagementPolicy::new(PathBuf::from("/work/proj"))
            .allow_roots(vec![PathBuf::from("/etc")]);
        let d = p2.authorize(&Invocation {
            tool: "write_file",
            args: &json!({ "path": "/etc/passwd" }),
        });
        assert_eq!(d.effect, Effect::Deny);
    }

    #[test]
    fn slayer_allows_out_of_area_writes_but_keeps_floor() {
        // Slayer turns write confinement off — writes go anywhere, no prompt — but
        // the catastrophic floor still denies protected system paths.
        let p = EngagementPolicy::new(PathBuf::from("/work/proj")).slayer(true);
        for anywhere in ["/srv/other/z", "/home/alice/notes.txt"] {
            let d = p.authorize(&Invocation {
                tool: "write_file",
                args: &json!({ "path": anywhere }),
            });
            assert_eq!(d.effect, Effect::Allow, "slayer should allow: {anywhere}");
        }
        // The catastrophic floor is unchanged under slayer.
        let d = p.authorize(&Invocation {
            tool: "edit_file",
            args: &json!({ "path": "/etc/passwd" }),
        });
        assert_eq!(d.effect, Effect::Deny);
    }

    #[test]
    fn shell_write_targets_handles_compound_and_pipes() {
        // The write verb in a later statement must still be found (the operator's
        // live leak: a chained `… && cp … /home/...`).
        assert_eq!(
            shell_write_targets("echo hi > note.txt && cp note.txt /home/op/note.txt"),
            vec!["note.txt".to_string(), "/home/op/note.txt".to_string()]
        );
        assert_eq!(
            shell_write_targets("echo hi | tee /home/op/log"),
            vec!["/home/op/log".to_string()]
        );
        assert_eq!(
            shell_write_targets("cd /x; cp a /home/op/b"),
            vec!["/home/op/b".to_string()]
        );
    }

    #[test]
    fn expand_home_expands_tilde_and_hostvar() {
        let home = Path::new("/home/op");
        assert_eq!(expand_home("~/note.txt", home), "/home/op/note.txt");
        assert_eq!(expand_home("$HOME/x/y", home), "/home/op/x/y");
        assert_eq!(expand_home("~", home), "/home/op");
        assert_eq!(expand_home("$HOME", home), "/home/op");
        assert_eq!(expand_home("/abs", home), "/abs");
        assert_eq!(expand_home("rel/p", home), "rel/p");
    }

    #[test]
    fn without_slayer_out_of_area_still_asks() {
        // The default (non-slayer) posture: an out-of-area write asks the operator.
        let p = EngagementPolicy::new(PathBuf::from("/work/proj"));
        let d = p.authorize(&Invocation {
            tool: "write_file",
            args: &json!({ "path": "/srv/other/z" }),
        });
        assert_eq!(d.effect, Effect::Ask);
    }

    #[test]
    fn writes_to_temp_are_allowed_in_default_mode() {
        // The system temp dir is auto-allowed scratch even without slayer / --allow-write.
        let p = EngagementPolicy::new(PathBuf::from("/work/proj"));
        for t in ["/tmp/scratch.txt", "/tmp/sub/dir/x"] {
            let d = p.authorize(&Invocation {
                tool: "write_file",
                args: &json!({ "path": t }),
            });
            assert_eq!(d.effect, Effect::Allow, "temp should be writable: {t}");
        }
    }

    #[test]
    fn shell_write_targets_extracts_common_writes() {
        let t = shell_write_targets;
        assert_eq!(t("cp a.txt /home/b.txt"), vec!["/home/b.txt".to_string()]);
        assert_eq!(t("cp -r dir /srv/dest"), vec!["/srv/dest".to_string()]);
        assert_eq!(t("mv a /home/b"), vec!["/home/b".to_string()]);
        assert_eq!(t("install -m 0644 a /etc/x"), vec!["/etc/x".to_string()]);
        assert_eq!(
            t("echo hi > /home/out.txt"),
            vec!["/home/out.txt".to_string()]
        );
        assert_eq!(t("echo hi >> log"), vec!["log".to_string()]);
        assert_eq!(t("cat x > /tmp/y"), vec!["/tmp/y".to_string()]);
        assert_eq!(t("foo 2>/tmp/err"), vec!["/tmp/err".to_string()]);
        assert_eq!(t("tee /etc/hosts"), vec!["/etc/hosts".to_string()]);
        assert_eq!(
            t("dd if=/dev/zero of=/home/img bs=1M"),
            vec!["/home/img".to_string()]
        );
        // Reads / fd-dups / ordinary commands write nothing.
        assert!(t("grep -r foo .").is_empty());
        assert!(t("cat file.txt").is_empty());
        assert!(t("curl https://example.com").is_empty());
        assert!(t("foo 2>&1").is_empty());
        assert!(t("ls -la").is_empty());
    }

    #[test]
    fn command_substitution_redirect_closer_is_not_part_of_the_path() {
        let t = shell_write_targets;

        assert_eq!(
            t(r#"sz=$(stat -c %s "$HERE/$tag.body" 2>/dev/null)"#),
            vec!["/dev/null".to_string()]
        );
        assert_eq!(
            t(r#"sz=$(stat -c %s "$HERE/$tag.body" 2> /dev/null)"#),
            vec!["/dev/null".to_string()]
        );
        assert_eq!(t("sz=$(cat file 2>/dev/sda)"), vec!["/dev/sda".to_string()]);
        assert_eq!(
            t(r"printf x 2>/dev/null\)"),
            vec![r"/dev/null\)".to_string()]
        );

        let p = EngagementPolicy::new(PathBuf::from("/work/proj"));
        let harmless = p.authorize(&Invocation {
            tool: "shell",
            args: &json!({
                "command": r#"cat > q.sh <<'EOF'
sz=$(stat -c %s "$HERE/$tag.body" 2>/dev/null)
EOF
bash q.sh"#
            }),
        });
        assert_eq!(harmless.effect, Effect::Allow);

        let real_device = p.authorize(&Invocation {
            tool: "shell",
            args: &json!({"command": "sz=$(cat file 2>/dev/sda)"}),
        });
        assert_eq!(real_device.effect, Effect::Deny);
    }

    #[test]
    fn shell_writes_are_gated_like_the_tools() {
        let p = EngagementPolicy::new(PathBuf::from("/work/proj"));
        // cp to home (out of area) ⇒ Ask, exactly as a write_file there would be.
        let d = p.authorize(&Invocation {
            tool: "shell",
            args: &json!({ "command": "cp report.md /home/alice/out.md" }),
        });
        assert_eq!(d.effect, Effect::Ask);
        // Redirect into a protected path ⇒ the catastrophic floor denies.
        let d = p.authorize(&Invocation {
            tool: "shell",
            args: &json!({ "command": "echo x > /etc/cron.d/job" }),
        });
        assert_eq!(d.effect, Effect::Deny);
        // Writes inside the workspace, to /tmp, or to /dev/null ⇒ allowed, no friction.
        for ok in [
            "echo x > notes.txt",
            "echo x > /tmp/scratch",
            "cargo build > /dev/null 2>&1",
        ] {
            let d = p.authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": ok }),
            });
            assert_eq!(d.effect, Effect::Allow, "should allow: {ok}");
        }
    }

    #[test]
    fn shell_writes_go_anywhere_under_slayer_but_floor_holds() {
        let p = EngagementPolicy::new(PathBuf::from("/work/proj")).slayer(true);
        // Out-of-area shell write ⇒ allowed under slayer.
        let d = p.authorize(&Invocation {
            tool: "shell",
            args: &json!({ "command": "cp report.md /home/alice/out.md" }),
        });
        assert_eq!(d.effect, Effect::Allow);
        // Catastrophic shell write ⇒ still denied under slayer (the floor holds).
        let d = p.authorize(&Invocation {
            tool: "shell",
            args: &json!({ "command": "tee /etc/sudoers" }),
        });
        assert_eq!(d.effect, Effect::Deny);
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
    fn outward_gate_denies_vpn_only_when_blocking() {
        // Under the unattended-autonomy posture, an autonomous VPN/region change is
        // denied (routed to PARK); interactive runs (gate off) leave it allowed.
        let guarded = policy().blocking_outward(true);
        let open = policy(); // default: gate off
        for cmd in [
            "openvpn --config us.ovpn",
            "/usr/sbin/openvpn us.ovpn",
            "nordvpn connect us",
            "protonvpn-cli connect --fastest",
            "mullvad connect",
            "warp-cli connect",
            "wg-quick up wg0",
            "wg set wg0 peer ABC allowed-ips 0.0.0.0/0",
            "tailscale up --exit-node=1.2.3.4",
            "nmcli connection up my-vpn vpn",
        ] {
            let d = guarded.authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": cmd }),
            });
            assert_eq!(d.effect, Effect::Deny, "should deny when blocking: {cmd}");
            assert!(
                d.reason.unwrap().contains("park"),
                "deny should point at the park tool: {cmd}"
            );
            let d2 = open.authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": cmd }),
            });
            assert_eq!(
                d2.effect,
                Effect::Allow,
                "interactive leaves it allowed: {cmd}"
            );
        }
    }

    #[test]
    fn outward_gate_leaves_ordinary_and_read_commands_alone() {
        let guarded = policy().blocking_outward(true);
        for ok in [
            "curl https://example.com/",
            "ls -la",
            "wg show",
            "tailscale status",
            "nmcli device status",
            "cargo test",
        ] {
            let d = guarded.authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": ok }),
            });
            assert_eq!(d.effect, Effect::Allow, "must not gate: {ok}");
        }
        // And web traffic is still never gated, even under the outward posture.
        let d = guarded.authorize(&Invocation {
            tool: "http_fetch",
            args: &json!({ "url": "https://anything.example/" }),
        });
        assert_eq!(d.effect, Effect::Allow);
    }

    #[test]
    fn http_fetch_is_never_gated() {
        // Web traffic is un-gated by design (operator decision): any host allowed,
        // with or without scope configured. Pacing + self-ID live in the tool.
        let p = policy();
        for url in [
            "https://example.com/",
            "https://www.google.com/search?q=acme",
            "https://evil.test/",
        ] {
            let d = p.authorize(&Invocation {
                tool: "http_fetch",
                args: &json!({ "url": url }),
            });
            assert_eq!(d.effect, Effect::Allow, "http_fetch must allow: {url}");
        }
    }
}
