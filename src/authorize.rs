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

use crate::sandbox::{canonicalize_existing, default_temp_roots, resolve_real_path};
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

    /// Whether a human/operator decision can actually be requested in this mode.
    /// The unattended/TUI fallback overrides this so a fail-closed automatic
    /// decline is not misreported as a human rejection.
    fn is_available(&self) -> bool {
        true
    }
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

    fn is_available(&self) -> bool {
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
/// * **catastrophic `shell` guard** — a command-scoped lexical denylist refuses a
///   handful of unrecoverable commands without borrowing argv from inert data or
///   another command in the script.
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
    /// System scratch roots (`$TMPDIR`/`std::env::temp_dir()`, `/tmp`, and
    /// `/mnt/tmp`), auto-allowed even in default mode. Normalized at build.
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
    /// The shell child has an active kernel write boundary. When true, an ordinary
    /// relative write whose cwd is genuinely dynamic may defer to Landlock; when
    /// false, the lexical policy is the only boundary and must ask instead.
    shell_sandbox_active: bool,
}

impl EngagementPolicy {
    /// `workspace_root` should be absolute (ideally canonicalized).
    pub fn new(workspace_root: PathBuf) -> Self {
        // Keep lexical authorization and the child Landlock ruleset on the exact
        // same scratch roots. A policy-only approval would otherwise still lose
        // to the kernel boundary when the shell opens the file.
        let temp_roots = default_temp_roots()
            .iter()
            .map(|root| normalize(root))
            .collect();
        EngagementPolicy {
            workspace_root,
            allow_roots: Vec::new(),
            temp_roots,
            write_whitelist: Mutex::new(HashSet::new()),
            block_outward: false,
            slayer: false,
            shell_sandbox_active: false,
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
        let mut out = Vec::new();
        for r in roots {
            let norm = normalize(&r);
            if !out.contains(&norm) {
                out.push(norm);
            }
            let canon = normalize(&canonicalize_existing(&r));
            if !out.contains(&canon) {
                out.push(canon);
            }
        }
        self.allow_roots = out;
        self
    }

    /// Enable zero-nag "slayer" mode: turn write confinement **off** (the agent may
    /// write anywhere, no prompt, by any tool). The catastrophic-write floor still applies.
    pub fn slayer(mut self, on: bool) -> Self {
        self.slayer = on;
        self
    }

    /// Tell the authorizer that this agent's shell child is actually confined by
    /// the kernel write sandbox. Kept explicit rather than probing globally so the
    /// policy and the exact `ShellTool` instance cannot disagree (notably in tests
    /// and under `--slayer`).
    pub fn shell_sandbox_active(mut self, active: bool) -> Self {
        self.shell_sandbox_active = active;
        self
    }

    fn authorize_write(&self, path: &str) -> Decision {
        let raw = resolve(&self.workspace_root, path);
        self.decide_write_raw(&raw)
    }

    /// Decide one write from a raw absolute `raw` path (before lexical `normalize`),
    /// resolving symlinks component-by-component so `link/..` and dangling symlinks
    /// cannot bypass write confinement or the catastrophic-write floor.
    fn decide_write_raw(&self, raw: &Path) -> Decision {
        let lexical = normalize(raw);
        let has_parent_dir = raw.components().any(|c| matches!(c, Component::ParentDir));

        // Lexical catastrophic-write floor first.
        if let Some(reason) = catastrophic_write_single(&lexical) {
            return Decision::deny(format!("refused catastrophic write: {reason}"));
        }

        // Safe `/dev` pseudo-devices (`/dev/null`, `/dev/fd/3`, `/dev/stdout`, …)
        // with no `..` traversal are always allowed without chasing OS-internal
        // symlink targets such as Linux `/dev/fd -> /proc/self/fd`.
        if !has_parent_dir && lexical.starts_with("/dev") {
            return Decision::allow();
        }

        // Component-by-component real path resolution (follows intermediate symlinks
        // before `..` AND dangling final symlinks; fails closed on symlink loops).
        let Some(real) = resolve_real_path(raw) else {
            return Decision::deny("refused write: symlink loop in target path");
        };
        if let Some(reason) = catastrophic_write_single(&real) {
            return Decision::deny(format!("refused catastrophic write: {reason}"));
        }
        if real.starts_with("/dev") {
            return Decision::allow();
        }
        // Slayer: no write confinement — the agent may write anywhere (floor passed).
        if self.slayer {
            return Decision::allow();
        }
        // Default mode: confined to the workspace, a declared `--allow-write` root,
        // or the system temp dir (checked against the resolved real path).
        if self.in_writable_area(&real) {
            return Decision::allow();
        }
        // Previously operator-approved this exact path this session.
        let whitelist = self.write_whitelist.lock().unwrap();
        if whitelist.contains(&real) || (real == lexical && whitelist.contains(&lexical)) {
            return Decision::allow();
        }
        drop(whitelist);
        Decision::ask(
            format!(
                "the model wants to write OUTSIDE the writable area: {}",
                real.display()
            ),
            real.to_string_lossy().into_owned(),
        )
    }

    /// Is resolved `target` inside the workspace, a declared `--allow-write` root, or temp?
    fn in_writable_area(&self, target: &Path) -> bool {
        let ws_canon = normalize(&canonicalize_existing(&self.workspace_root));
        target.starts_with(&self.workspace_root)
            || target.starts_with(&ws_canon)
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
                let home = std::env::var_os("HOME").map(PathBuf::from);
                let shell = analyze_shell_at(command, &self.workspace_root, home.as_deref());
                if let Some(reason) = shell.catastrophic {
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
                // (cp/mv/tee/dd/install destinations and redirects) carries the possible
                // cwd states at that command through `cd` and shell control flow, then runs
                // through the same `decide_write` as the file tools. This is the pre-exec
                // **fast-path** (a clean "blocked, pivot"
                // before the command runs) and the **fallback** when kernel Landlock is
                // unavailable — Landlock (Slice 5j) is the real, airtight enforcement. Coarse
                // by design; the catastrophic floor applies here too.
                let mut strongest = Decision::allow();
                let tmpdir = env_tmpdir();
                for write in shell.write_targets {
                    let raw = write.path;
                    let expanded = expand_known_vars(&raw, home.as_deref(), tmpdir.as_deref());
                    let expanded_path = Path::new(&expanded);
                    if expanded_path.is_absolute() {
                        strongest =
                            stronger_decision(strongest, self.decide_write_raw(expanded_path));
                        continue;
                    }

                    for cwd in write.cwds {
                        let decision = match cwd {
                            ShellCwd::Known(cwd) => {
                                self.decide_write_raw(&resolve(&cwd, &expanded))
                            }
                            ShellCwd::Conditional(cwd) => {
                                let decision = self.decide_write_raw(&resolve(&cwd, &expanded));
                                if decision.effect == Effect::Ask && self.shell_sandbox_active {
                                    // This resolution exists only if an earlier
                                    // literal `cd` failed. Keep the branch for the
                                    // catastrophic floor and fallback, but let the
                                    // active kernel boundary arbitrate an ordinary
                                    // out-of-area write rather than false-positive.
                                    Decision::allow()
                                } else {
                                    decision
                                }
                            }
                            ShellCwd::Unknown if self.slayer || self.shell_sandbox_active => {
                                // In default mode Landlock/Seatbelt owns this genuinely dynamic
                                // case. Slayer intentionally has no area boundary; its
                                // catastrophic floor remains best-effort for dynamic paths.
                                Decision::allow()
                            }
                            ShellCwd::Unknown => Decision {
                                effect: Effect::Ask,
                                reason: Some(format!(
                                    "the model wants to write a relative path ({expanded}) but the shell current directory cannot be determined safely"
                                )),
                                // There is no honest exact path to remember.
                                remember: None,
                            },
                        };
                        strongest = stronger_decision(strongest, decision);
                    }
                }
                strongest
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

/// Keep evaluating every reachable cwd/target pair so an early `Ask` cannot mask
/// a later catastrophic `Deny`. For equal effects the first reason/key remains
/// stable, which keeps operator output deterministic.
fn stronger_decision(current: Decision, candidate: Decision) -> Decision {
    fn rank(effect: Effect) -> u8 {
        match effect {
            Effect::Allow => 0,
            Effect::Ask => 1,
            Effect::Deny => 2,
        }
    }
    if rank(candidate.effect) > rank(current.effect) {
        candidate
    } else {
        current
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
/// reason if `command` matches. Destructive programs are inspected one lexical
/// command at a time by the quote/heredoc/substitution-aware shell scanner below,
/// so flags or protected operands in unrelated commands and inert data cannot be
/// combined into an invented denial.
pub fn catastrophic(command: &str) -> Option<String> {
    analyze_shell(command).catastrophic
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
    let lexical = normalize(target);
    if let Some(reason) = catastrophic_write_single(&lexical) {
        return Some(reason);
    }
    let has_parent_dir = target
        .components()
        .any(|c| matches!(c, Component::ParentDir));
    // Safe `/dev` pseudo-devices (`/dev/null`, `/dev/fd/3`, `/dev/stdout`, …)
    // cleared the check above; do not chase Linux `/dev/fd -> /proc/self/fd`.
    if !has_parent_dir && lexical.starts_with("/dev") {
        return None;
    }
    let Some(real) = resolve_real_path(target) else {
        return Some("symlink loop in target path".into());
    };
    if real != lexical {
        return catastrophic_write_single(&real);
    }
    None
}

fn path_starts_with_protected(target: &Path, root: &str) -> bool {
    let matches = |p: &Path, r: &str| {
        #[cfg(target_os = "macos")]
        {
            if p.starts_with(r) {
                return true;
            }
            // APFS is case-insensitive by default, so `/Etc/hosts` and `/SYSTEM/...`
            // resolve to the same protected OS paths as `/etc/hosts` and `/System/...`.
            let t = p.to_string_lossy().to_ascii_lowercase();
            let r_low = r.to_ascii_lowercase();
            t == r_low || t.starts_with(&format!("{r_low}/"))
        }
        #[cfg(not(target_os = "macos"))]
        {
            p.starts_with(r)
        }
    };

    // On macOS APFS, `/System/Volumes/Data/...` is the writable Data volume
    // (where `/home`, `/Users`, etc. live via firmlinks), not the sealed OS
    // `/System` tree. Strip the Data-volume mount prefix so `/System` never
    // false-positives on `/home`, while `/System/Volumes/Data/private/etc/...`
    // is still caught by the `/private/etc` rule.
    #[cfg(target_os = "macos")]
    if matches(target, "/System/Volumes/Data") {
        let stripped: PathBuf = std::iter::once(Component::RootDir)
            .chain(target.components().skip(4))
            .collect();
        return matches(&stripped, root);
    }

    matches(target, root)
}

fn catastrophic_write_single(target: &Path) -> Option<String> {
    // `/dev` is protected, but the harmless pseudo-devices are fine — writing to
    // `/dev/null` (or redirecting there) is normal and non-destructive.
    if let Ok(under) = target.strip_prefix("/dev") {
        const SAFE_DEVS: &[&str] = &[
            "null",
            "zero",
            "full",
            "random",
            "urandom",
            "stdin",
            "stdout",
            "stderr",
            "tty",
            "fd",
            "pts",
            "ptmx",
            "dtracehelper",
            "autofs_nowait",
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
        "/private/etc",
        "/System",
        "/Library/LaunchDaemons",
        "/Library/LaunchAgents",
        "/private/var/db",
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
        .find(|root| path_starts_with_protected(target, root))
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
    // macOS SystemConfiguration VPN control (`scutil --nc start|stop <service>`).
    if bin == "scutil"
        && tokens.contains(&"--nc")
        && tokens.iter().any(|t| matches!(*t, "start" | "stop"))
    {
        return Some("VPN/region change (scutil --nc)".into());
    }
    None
}

/// Best-effort extraction of the filesystem paths a `shell` command would **write**
/// — the destinations of `cp`/`mv`/`install`, every `tee` file arg, a `dd of=`
/// target, and output redirects. The lexer understands shell quoting, separators,
/// command/process substitutions, and heredocs. Redirect-looking bytes inside a
/// quoted argument or a data heredoc are inert; heredocs used as a shell
/// interpreter's program are scanned recursively. It is still not a full shell
/// parser: dynamically constructed targets and unmodelled tools remain the kernel
/// sandbox's job. This compatibility helper returns only the raw extracted paths;
/// authorization uses the richer internal analysis that also carries cwd states.
pub fn shell_write_targets(command: &str) -> Vec<String> {
    analyze_shell(command)
        .write_targets
        .into_iter()
        .map(|target| target.path)
        .collect()
}

/// Recursion and body-size limits keep adversarial nesting from turning the policy
/// pass into unbounded work. Normal tool calls are far below these ceilings.
const MAX_SHELL_LEX_DEPTH: usize = 16;
const MAX_NESTED_SHELL_BYTES: usize = 4 * 1024 * 1024;
const MAX_SHELL_CWD_STATES: usize = 32;

#[derive(Debug, Default)]
struct ShellAnalysis {
    write_targets: Vec<ShellWriteTarget>,
    catastrophic: Option<String>,
}

#[derive(Debug)]
struct ShellWriteTarget {
    path: String,
    cwds: Vec<ShellCwd>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ShellCwd {
    Known(PathBuf),
    /// The path is statically known but reachable only if a preceding `cd`
    /// failed. Landlock may arbitrate ordinary writes on this uncertain branch;
    /// the parser still resolves it for fallback and catastrophic enforcement.
    Conditional(PathBuf),
    Unknown,
}

fn analyze_shell(script: &str) -> ShellAnalysis {
    analyze_shell_from(script, vec![ShellCwd::Unknown], None)
}

fn analyze_shell_at(script: &str, cwd: &Path, home: Option<&Path>) -> ShellAnalysis {
    analyze_shell_from(script, vec![ShellCwd::Known(normalize(cwd))], home)
}

fn analyze_shell_from(
    script: &str,
    initial_cwds: Vec<ShellCwd>,
    home: Option<&Path>,
) -> ShellAnalysis {
    let mut analysis = ShellAnalysis::default();
    // Fork bomb, whitespace-insensitive. Keep this legacy floor independent of
    // ordinary command words; the scoped scanner below owns program/argv checks.
    if script.replace([' ', '\t'], "").contains(":(){:|:&};:") {
        analysis.catastrophic = Some("fork bomb".into());
    }
    scan_shell(script, 0, initial_cwds, home, &mut analysis);
    analysis
}

#[derive(Debug, Default)]
struct LexicalCommand {
    words: Vec<String>,
    write_targets: Vec<String>,
    heredocs: Vec<HeredocSpec>,
    /// A parenthesized compound command. Its body is scanned in an isolated cwd
    /// scope as soon as it is parsed; this marker keeps the compound command's
    /// redirects and exit status attached to the surrounding control flow.
    isolated: bool,
}

impl LexicalCommand {
    fn is_empty(&self) -> bool {
        self.words.is_empty()
            && self.write_targets.is_empty()
            && self.heredocs.is_empty()
            && !self.isolated
    }
}

#[derive(Debug)]
struct HeredocSpec {
    delimiter: String,
    strip_tabs: bool,
    quoted: bool,
    stdin: bool,
}

#[derive(Debug)]
struct QueuedHeredoc {
    spec: HeredocSpec,
    shell_program: bool,
    cwds: Vec<ShellCwd>,
}

#[derive(Debug)]
struct ParsedShellWord {
    text: String,
    /// Quotes and backslashes quote a heredoc delimiter and prevent body expansion.
    quoted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedirectKind {
    Output,
    OutputOrDup,
    Input,
    ReadWrite,
    Heredoc { strip_tabs: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellStatus {
    Success,
    Failure,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FlowPath {
    cwd: ShellCwd,
    status: ShellStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Connector {
    Always,
    And,
    Or,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Terminator {
    End,
    Sequence,
    And,
    Or,
    Pipe,
    Background,
}

#[derive(Debug)]
struct PipelineState {
    /// Every pipeline member starts in the parent cwd at pipeline entry. A `cd`
    /// in any member is process-local and never changes these states.
    active_cwds: Vec<ShellCwd>,
    /// Conditional paths on which the pipeline was skipped.
    skipped: Vec<FlowPath>,
}

fn scan_shell(
    script: &str,
    depth: usize,
    initial_cwds: Vec<ShellCwd>,
    home: Option<&Path>,
    analysis: &mut ShellAnalysis,
) {
    if depth > MAX_SHELL_LEX_DEPTH || (depth > 0 && script.len() > MAX_NESTED_SHELL_BYTES) {
        return;
    }

    let mut index = 0;
    let mut command = LexicalCommand::default();
    let mut line_heredocs: Vec<QueuedHeredoc> = Vec::new();
    let mut flow = dedup_flow_paths(
        initial_cwds
            .into_iter()
            .map(|cwd| FlowPath {
                cwd,
                status: ShellStatus::Success,
            })
            .collect(),
    );
    let mut connector = Connector::Always;
    let mut pipeline = None;

    while index < script.len() {
        match script.as_bytes()[index] {
            b' ' | b'\t' | b'\r' => index += 1,
            b'\n' => {
                finish_lexical_command(
                    &mut command,
                    &mut line_heredocs,
                    analysis,
                    &mut flow,
                    &mut connector,
                    &mut pipeline,
                    Terminator::Sequence,
                    home,
                );
                index += 1;
                consume_heredocs(
                    script,
                    &mut index,
                    &mut line_heredocs,
                    depth,
                    home,
                    analysis,
                );
            }
            // At a word boundary `#` starts a shell comment. A `#` inside a word is
            // consumed by `parse_shell_word` and remains ordinary data.
            b'#' => {
                index = script[index..]
                    .find('\n')
                    .map_or(script.len(), |offset| index + offset);
            }
            // Process substitutions are words, not redirects, and their bodies are
            // active shell programs.
            b'<' | b'>' if script[index + 1..].starts_with('(') => {
                let cwds = current_command_cwds(&flow, connector, pipeline.as_ref());
                let word = parse_shell_word(script, &mut index, depth, &cwds, home, analysis);
                if !word.text.is_empty() {
                    command.words.push(word.text);
                }
            }
            b'<' | b'>' | b'&' if redirect_operator(script, index).is_some() => {
                let cwds = current_command_cwds(&flow, connector, pipeline.as_ref());
                parse_redirection(
                    script,
                    &mut index,
                    depth,
                    &cwds,
                    home,
                    &mut command,
                    analysis,
                    None,
                );
            }
            b'(' if command.is_empty() => {
                if let Some(close) = matching_paren(script, index) {
                    let cwds = current_command_cwds(&flow, connector, pipeline.as_ref());
                    scan_shell(&script[index + 1..close], depth + 1, cwds, home, analysis);
                    command.isolated = true;
                    index = close + 1;
                } else {
                    // Malformed input: retain the old bounded/progress behavior.
                    index += 1;
                }
            }
            b'&' | b'|' | b';' | b')' | b'{' | b'}' => {
                let (terminator, length) = match script.as_bytes()[index] {
                    b'&' if script[index..].starts_with("&&") => (Terminator::And, 2),
                    b'&' => (Terminator::Background, 1),
                    b'|' if script[index..].starts_with("||") => (Terminator::Or, 2),
                    b'|' if script[index..].starts_with("|&") => (Terminator::Pipe, 2),
                    b'|' => (Terminator::Pipe, 1),
                    b';' => (Terminator::Sequence, separator_len(script, index)),
                    _ => (Terminator::Sequence, 1),
                };
                finish_lexical_command(
                    &mut command,
                    &mut line_heredocs,
                    analysis,
                    &mut flow,
                    &mut connector,
                    &mut pipeline,
                    terminator,
                    home,
                );
                index += length;
            }
            _ => {
                let cwds = current_command_cwds(&flow, connector, pipeline.as_ref());
                let word = parse_shell_word(script, &mut index, depth, &cwds, home, analysis);
                if word.text.is_empty() && !word.quoted {
                    // Defensive progress for malformed input.
                    index += char_len_at(script, index);
                    continue;
                }

                // An unquoted IO number immediately followed by a redirect is shell
                // syntax (`2>err`), not an argument to cp/mv/install.
                if word.text.bytes().all(|byte| byte.is_ascii_digit())
                    && !word.quoted
                    && redirect_operator(script, index).is_some()
                {
                    parse_redirection(
                        script,
                        &mut index,
                        depth,
                        &cwds,
                        home,
                        &mut command,
                        analysis,
                        Some(&word.text),
                    );
                } else {
                    command.words.push(word.text);
                }
            }
        }
    }

    finish_lexical_command(
        &mut command,
        &mut line_heredocs,
        analysis,
        &mut flow,
        &mut connector,
        &mut pipeline,
        Terminator::End,
        home,
    );
}

#[allow(clippy::too_many_arguments)]
fn finish_lexical_command(
    command: &mut LexicalCommand,
    line_heredocs: &mut Vec<QueuedHeredoc>,
    analysis: &mut ShellAnalysis,
    flow: &mut Vec<FlowPath>,
    connector: &mut Connector,
    pipeline: &mut Option<PipelineState>,
    terminator: Terminator,
    home: Option<&Path>,
) {
    if command.is_empty() {
        *connector = connector_after(terminator);
        return;
    }

    let command = std::mem::take(command);
    let (incoming, skipped) = if let Some(active) = pipeline.as_ref() {
        (
            active
                .active_cwds
                .iter()
                .cloned()
                .map(|cwd| FlowPath {
                    cwd,
                    status: ShellStatus::Success,
                })
                .collect(),
            Vec::new(),
        )
    } else {
        select_flow_paths(flow, *connector)
    };
    let incoming_cwds = dedup_cwds(incoming.iter().map(|path| path.cwd.clone()).collect());

    let mut write_targets = command.write_targets;
    collect_command_write_targets(&command.words, &mut write_targets);
    analysis
        .write_targets
        .extend(write_targets.into_iter().map(|path| ShellWriteTarget {
            path,
            cwds: incoming_cwds.clone(),
        }));
    if analysis.catastrophic.is_none() {
        analysis.catastrophic = catastrophic_lexical_command(&command.words);
    }
    let shell_program = shell_interpreter_reads_stdin(&command.words);
    // Shells execute only the final heredoc redirected to stdin as their program.
    // Earlier stdin heredocs and heredocs for other fds are still read/expanded by
    // the outer shell, but their bare contents are data.
    let program_heredoc = shell_program
        .then(|| command.heredocs.iter().rposition(|spec| spec.stdin))
        .flatten();
    line_heredocs.extend(
        command
            .heredocs
            .into_iter()
            .enumerate()
            .map(|(index, spec)| QueuedHeredoc {
                spec,
                shell_program: program_heredoc == Some(index),
                cwds: incoming_cwds.clone(),
            }),
    );

    let outcomes = command_flow_outcomes(&command.words, &incoming, command.isolated, home);
    match terminator {
        Terminator::Pipe => {
            if pipeline.is_none() {
                *pipeline = Some(PipelineState {
                    active_cwds: incoming_cwds,
                    skipped,
                });
            }
            // An existing pipeline retains the cwd captured at its entry.
        }
        Terminator::Background => {
            if let Some(active) = pipeline.take() {
                *flow = pipeline_parent_outcomes(active);
            } else {
                let mut paths = skipped;
                paths.extend(parent_cwd_outcomes(&incoming_cwds));
                *flow = dedup_flow_paths(paths);
            }
        }
        Terminator::End | Terminator::Sequence | Terminator::And | Terminator::Or => {
            if let Some(active) = pipeline.take() {
                *flow = pipeline_parent_outcomes(active);
            } else {
                let mut paths = skipped;
                paths.extend(outcomes);
                *flow = dedup_flow_paths(paths);
            }
        }
    }
    *connector = connector_after(terminator);
}

fn connector_after(terminator: Terminator) -> Connector {
    match terminator {
        Terminator::And => Connector::And,
        Terminator::Or => Connector::Or,
        _ => Connector::Always,
    }
}

fn select_flow_paths(flow: &[FlowPath], connector: Connector) -> (Vec<FlowPath>, Vec<FlowPath>) {
    let mut selected = Vec::new();
    let mut skipped = Vec::new();
    for path in flow {
        let runs = match connector {
            Connector::Always => true,
            Connector::And => path.status == ShellStatus::Success,
            Connector::Or => path.status == ShellStatus::Failure,
        };
        if runs {
            selected.push(path.clone());
        } else {
            skipped.push(path.clone());
        }
    }
    (selected, skipped)
}

fn current_command_cwds(
    flow: &[FlowPath],
    connector: Connector,
    pipeline: Option<&PipelineState>,
) -> Vec<ShellCwd> {
    if let Some(active) = pipeline {
        return active.active_cwds.clone();
    }
    let (selected, _) = select_flow_paths(flow, connector);
    dedup_cwds(selected.into_iter().map(|path| path.cwd).collect())
}

fn parent_cwd_outcomes(cwds: &[ShellCwd]) -> Vec<FlowPath> {
    cwds.iter()
        .flat_map(|cwd| {
            [ShellStatus::Success, ShellStatus::Failure]
                .into_iter()
                .map(move |status| FlowPath {
                    cwd: cwd.clone(),
                    status,
                })
        })
        .collect()
}

fn pipeline_parent_outcomes(pipeline: PipelineState) -> Vec<FlowPath> {
    let mut paths = pipeline.skipped;
    paths.extend(parent_cwd_outcomes(&pipeline.active_cwds));
    dedup_flow_paths(paths)
}

fn command_flow_outcomes(
    words: &[String],
    incoming: &[FlowPath],
    isolated: bool,
    home: Option<&Path>,
) -> Vec<FlowPath> {
    if isolated {
        return dedup_flow_paths(parent_cwd_outcomes(
            &incoming
                .iter()
                .map(|path| path.cwd.clone())
                .collect::<Vec<_>>(),
        ));
    }

    let Some(cd) = cd_operand(words) else {
        return dedup_flow_paths(parent_cwd_outcomes(
            &incoming
                .iter()
                .map(|path| path.cwd.clone())
                .collect::<Vec<_>>(),
        ));
    };

    let mut outcomes = Vec::new();
    for path in incoming {
        outcomes.push(FlowPath {
            cwd: resolve_cd(&path.cwd, &cd, home),
            status: ShellStatus::Success,
        });
        // A literal `cd` can fail (missing path, permissions, etc.); retain the
        // unchanged cwd for `;`/`||` and other reachable failure paths.
        outcomes.push(FlowPath {
            cwd: conditional_cwd(&path.cwd),
            status: ShellStatus::Failure,
        });
    }
    dedup_flow_paths(outcomes)
}

#[derive(Debug)]
enum CdOperand {
    Home,
    Path(String),
    Dynamic,
}

fn cd_operand(words: &[String]) -> Option<CdOperand> {
    let mut index = executable_word_index(words)?;
    let mut bin = words[index].rsplit('/').next().unwrap_or(&words[index]);
    if matches!(bin, "command" | "builtin") {
        index += 1;
        while let Some(word) = words.get(index) {
            if word == "--" {
                index += 1;
                break;
            }
            if word.starts_with('-') {
                index += 1;
            } else {
                break;
            }
        }
        bin = words
            .get(index)?
            .rsplit('/')
            .next()
            .unwrap_or(&words[index]);
    }
    if bin != "cd" {
        return None;
    }

    let mut args = words[index + 1..].iter();
    let mut operand = None;
    for word in args.by_ref() {
        if word == "--" || matches!(word.as_str(), "-L" | "-P" | "-e") {
            continue;
        }
        operand = Some(word.clone());
        break;
    }
    if args.next().is_some() {
        return Some(CdOperand::Dynamic);
    }
    match operand {
        None => Some(CdOperand::Home),
        Some(path) if path == "-" || shell_path_is_dynamic(&path) => Some(CdOperand::Dynamic),
        Some(path) => Some(CdOperand::Path(path)),
    }
}

fn env_tmpdir() -> Option<PathBuf> {
    std::env::var_os("TMPDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn shell_path_is_dynamic(path: &str) -> bool {
    let rest = if path == "$HOME" || path == "$TMPDIR" {
        ""
    } else if let Some(r) = path.strip_prefix("$HOME/") {
        r
    } else if let Some(r) = path.strip_prefix("$TMPDIR/") {
        r
    } else {
        path
    };
    rest.contains('$')
        || path.contains('`')
        || path.contains("$()")
        || path.contains(['*', '?', '['])
        || (path.starts_with('~') && path != "~" && !path.starts_with("~/"))
}

fn resolve_cd(cwd: &ShellCwd, operand: &CdOperand, home: Option<&Path>) -> ShellCwd {
    let path = match operand {
        CdOperand::Dynamic => return ShellCwd::Unknown,
        CdOperand::Home => {
            return home.map_or(ShellCwd::Unknown, |path| ShellCwd::Known(normalize(path)));
        }
        CdOperand::Path(path) => {
            if path == "$TMPDIR" || path.starts_with("$TMPDIR/") {
                let Some(tmp) = env_tmpdir() else {
                    return ShellCwd::Unknown;
                };
                if let Some(rest) = path.strip_prefix("$TMPDIR/") {
                    tmp.join(rest).to_string_lossy().into_owned()
                } else {
                    tmp.to_string_lossy().into_owned()
                }
            } else {
                match home {
                    Some(home) => expand_home(path, home),
                    None if path == "~"
                        || path == "$HOME"
                        || path.starts_with("~/")
                        || path.starts_with("$HOME/") =>
                    {
                        return ShellCwd::Unknown;
                    }
                    None => path.clone(),
                }
            }
        }
    };
    let path = Path::new(&path);
    if path.is_absolute() {
        ShellCwd::Known(normalize(path))
    } else {
        match cwd {
            ShellCwd::Known(cwd) => ShellCwd::Known(normalize(&cwd.join(path))),
            ShellCwd::Conditional(cwd) => ShellCwd::Conditional(normalize(&cwd.join(path))),
            ShellCwd::Unknown => ShellCwd::Unknown,
        }
    }
}

fn conditional_cwd(cwd: &ShellCwd) -> ShellCwd {
    match cwd {
        ShellCwd::Known(path) | ShellCwd::Conditional(path) => ShellCwd::Conditional(path.clone()),
        ShellCwd::Unknown => ShellCwd::Unknown,
    }
}

fn dedup_cwds(cwds: Vec<ShellCwd>) -> Vec<ShellCwd> {
    let mut unique = Vec::new();
    for cwd in cwds {
        if !unique.contains(&cwd) {
            unique.push(cwd);
        }
        if unique.len() > MAX_SHELL_CWD_STATES {
            return vec![ShellCwd::Unknown];
        }
    }
    unique
}

fn dedup_flow_paths(paths: Vec<FlowPath>) -> Vec<FlowPath> {
    let mut unique = Vec::new();
    for path in paths {
        if !unique.contains(&path) {
            unique.push(path);
        }
        if unique.len() > MAX_SHELL_CWD_STATES * 2 {
            return vec![
                FlowPath {
                    cwd: ShellCwd::Unknown,
                    status: ShellStatus::Success,
                },
                FlowPath {
                    cwd: ShellCwd::Unknown,
                    status: ShellStatus::Failure,
                },
            ];
        }
    }
    unique
}

fn collect_command_write_targets(words: &[String], targets: &mut Vec<String>) {
    let Some(command_index) = executable_word_index(words) else {
        return;
    };
    let bin = words[command_index]
        .rsplit('/')
        .next()
        .unwrap_or(&words[command_index]);
    let args = &words[command_index + 1..];

    match bin {
        // Destination is the last non-flag argument, matching the original
        // high-precision model (rather than pretending to implement every option).
        "cp" | "mv" | "install" => {
            if let Some(dest) = args.iter().rev().find(|word| !word.starts_with('-')) {
                targets.push((*dest).clone());
            }
        }
        "tee" => {
            targets.extend(args.iter().filter(|word| !word.starts_with('-')).cloned());
        }
        "dd" => {
            targets.extend(
                args.iter()
                    .filter_map(|word| word.strip_prefix("of="))
                    .map(str::to_owned),
            );
        }
        _ => {}
    }
}

fn executable_word_index(words: &[String]) -> Option<usize> {
    words
        .iter()
        .position(|word| !is_assignment_word(word.as_str()))
}

/// Find the program a lexical command will execute after the transparent wrappers
/// the guard supports. Wrapper parsing is deliberately small and deterministic:
/// unfamiliar/dynamic forms are left to the kernel sandbox rather than guessed.
fn guarded_program_index(words: &[String]) -> Option<usize> {
    let mut index = executable_word_index(words)?;
    loop {
        let bin = words[index].rsplit('/').next().unwrap_or(&words[index]);
        match bin {
            "command" => {
                index += 1;
                while let Some(word) = words.get(index) {
                    if word == "--" {
                        index += 1;
                        break;
                    }
                    if matches!(word.as_str(), "-v" | "-V") {
                        // `command -v/-V name` queries a name; it does not run it.
                        return None;
                    }
                    if word.starts_with('-') {
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            "env" => {
                index += 1;
                while let Some(word) = words.get(index) {
                    if word == "--" {
                        index += 1;
                        break;
                    }
                    if is_assignment_word(word) {
                        index += 1;
                        continue;
                    }
                    if matches!(
                        word.as_str(),
                        "-u" | "--unset"
                            | "-C"
                            | "--chdir"
                            | "--block-signal"
                            | "--default-signal"
                            | "--ignore-signal"
                    ) {
                        index = index.saturating_add(2);
                        continue;
                    }
                    if word == "-S" || word == "--split-string" {
                        // This option constructs argv from a string. Do not pretend
                        // the static wrapper parser can safely interpret it.
                        return None;
                    }
                    if word.starts_with('-') || word.starts_with("--") {
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            "sudo" => {
                index += 1;
                while let Some(word) = words.get(index) {
                    if word == "--" {
                        index += 1;
                        break;
                    }
                    if is_assignment_word(word) {
                        index += 1;
                        continue;
                    }
                    if matches!(
                        word.as_str(),
                        "-u" | "--user"
                            | "-g"
                            | "--group"
                            | "-h"
                            | "--host"
                            | "-p"
                            | "--prompt"
                            | "-r"
                            | "--role"
                            | "-t"
                            | "--type"
                            | "-C"
                            | "--chdir"
                    ) {
                        index = index.saturating_add(2);
                        continue;
                    }
                    if word.starts_with('-') {
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            _ => return Some(index),
        }
        if index >= words.len() {
            return None;
        }
    }
}

fn catastrophic_lexical_command(words: &[String]) -> Option<String> {
    let command_index = guarded_program_index(words)?;
    let bin = words[command_index]
        .rsplit('/')
        .next()
        .unwrap_or(&words[command_index]);
    let args = &words[command_index + 1..];

    if bin == "rm" {
        let mut options = true;
        let mut recursive = false;
        let mut force = false;
        let mut dangerous_operand = false;

        for word in args {
            if options && word == "--" {
                options = false;
                continue;
            }
            if options && word == "--recursive" {
                recursive = true;
                continue;
            }
            if options && word == "--force" {
                force = true;
                continue;
            }
            if options
                && let Some(flags) = word.strip_prefix('-')
                && !flags.is_empty()
                && !flags.starts_with('-')
            {
                recursive |= flags.contains('r');
                force |= flags.contains('f');
                continue;
            }
            dangerous_operand |= matches!(
                word.as_str(),
                "/" | "/*"
                    | "~"
                    | "~/"
                    | "$HOME"
                    | "$HOME/"
                    | "/root"
                    | "/root/"
                    | "/home"
                    | "/home/"
                    | "/Users"
                    | "/Users/"
                    | "/var/root"
                    | "/var/root/"
                    | "/private/var/root"
                    | "/private/var/root/"
                    | "/System"
                    | "/System/"
                    | "/System/Volumes/Data"
                    | "/System/Volumes/Data/"
            );
        }

        if recursive && force && dangerous_operand {
            return Some("recursive force-remove of a root/home path".into());
        }
    }

    if bin.starts_with("mkfs") || bin == "newfs" || bin.starts_with("newfs_") {
        return Some("filesystem format (mkfs/newfs)".into());
    }

    if bin == "diskutil" {
        let sub = args
            .first()
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let sub2 = args
            .get(1)
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(
            sub.as_str(),
            "erasedisk"
                | "erasevolume"
                | "partitiondisk"
                | "zerodisk"
                | "randomdisk"
                | "secureerase"
                | "reformat"
        ) || (sub == "apfs" && matches!(sub2.as_str(), "deletecontainer" | "deletevolume"))
        {
            return Some(format!("destructive diskutil operation ({sub})"));
        }
    }

    // dd writing to a real device node — the harmless pseudo-devices are fine.
    if bin == "dd" {
        const SAFE_DEVS: &[&str] = &[
            "null", "zero", "full", "random", "urandom", "stdin", "stdout", "stderr", "tty", "fd",
            "pts", "ptmx",
        ];
        let to_real_device = args
            .iter()
            .filter_map(|word| word.strip_prefix("of=/dev/"))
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

fn is_assignment_word(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name.bytes().enumerate().all(|(index, byte)| {
            byte == b'_'
                || if index == 0 {
                    byte.is_ascii_alphabetic()
                } else {
                    byte.is_ascii_alphanumeric()
                }
        })
}

#[allow(clippy::too_many_arguments)]
fn parse_redirection(
    script: &str,
    index: &mut usize,
    depth: usize,
    cwds: &[ShellCwd],
    home: Option<&Path>,
    command: &mut LexicalCommand,
    analysis: &mut ShellAnalysis,
    explicit_fd: Option<&str>,
) {
    let Some((kind, length)) = redirect_operator(script, *index) else {
        return;
    };
    *index += length;
    skip_horizontal_space(script, index);

    if *index >= script.len() || script.as_bytes()[*index] == b'\n' {
        return;
    }
    let word = parse_shell_word(script, index, depth, cwds, home, analysis);
    if word.text.is_empty() {
        return;
    }

    match kind {
        RedirectKind::Output | RedirectKind::ReadWrite => command.write_targets.push(word.text),
        RedirectKind::OutputOrDup => {
            if word.text != "-" && !word.text.bytes().all(|byte| byte.is_ascii_digit()) {
                command.write_targets.push(word.text);
            }
        }
        RedirectKind::Input => {}
        RedirectKind::Heredoc { strip_tabs } => command.heredocs.push(HeredocSpec {
            delimiter: word.text,
            strip_tabs,
            quoted: word.quoted,
            stdin: explicit_fd.is_none_or(|fd| fd == "0"),
        }),
    }
}

fn redirect_operator(script: &str, index: usize) -> Option<(RedirectKind, usize)> {
    let rest = script.get(index..)?;
    if rest.starts_with("&>>") {
        Some((RedirectKind::Output, 3))
    } else if rest.starts_with("&>") {
        Some((RedirectKind::Output, 2))
    } else if rest.starts_with("<<<") {
        Some((RedirectKind::Input, 3))
    } else if rest.starts_with("<<-") {
        Some((RedirectKind::Heredoc { strip_tabs: true }, 3))
    } else if rest.starts_with("<<") {
        Some((RedirectKind::Heredoc { strip_tabs: false }, 2))
    } else if rest.starts_with("<>") {
        Some((RedirectKind::ReadWrite, 2))
    } else if rest.starts_with("<&") {
        Some((RedirectKind::Input, 2))
    } else if rest.starts_with('<') {
        Some((RedirectKind::Input, 1))
    } else if rest.starts_with(">>") || rest.starts_with(">|") {
        Some((RedirectKind::Output, 2))
    } else if rest.starts_with(">&") {
        Some((RedirectKind::OutputOrDup, 2))
    } else if rest.starts_with('>') {
        Some((RedirectKind::Output, 1))
    } else {
        None
    }
}

fn separator_len(script: &str, index: usize) -> usize {
    let rest = &script[index..];
    if rest.starts_with("&&")
        || rest.starts_with("||")
        || rest.starts_with(";;")
        || rest.starts_with(";&")
        || rest.starts_with("|&")
    {
        2
    } else {
        1
    }
}

fn parse_shell_word(
    script: &str,
    index: &mut usize,
    depth: usize,
    cwds: &[ShellCwd],
    home: Option<&Path>,
    analysis: &mut ShellAnalysis,
) -> ParsedShellWord {
    let mut text = String::new();
    let mut quoted = false;

    while *index < script.len() {
        let byte = script.as_bytes()[*index];
        if matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|') {
            break;
        }
        if matches!(byte, b'<' | b'>') && !script[*index + 1..].starts_with('(') {
            break;
        }
        if matches!(byte, b'(' | b')' | b'{' | b'}') {
            break;
        }

        match byte {
            b'\\' => {
                quoted = true;
                *index += 1;
                if *index >= script.len() {
                    text.push('\\');
                } else if script.as_bytes()[*index] == b'\n' {
                    *index += 1;
                } else {
                    push_char_at(script, index, &mut text);
                }
            }
            b'\'' => {
                quoted = true;
                *index += 1;
                while *index < script.len() && script.as_bytes()[*index] != b'\'' {
                    push_char_at(script, index, &mut text);
                }
                if *index < script.len() {
                    *index += 1;
                }
            }
            b'"' => {
                quoted = true;
                *index += 1;
                parse_double_quoted(script, index, depth, cwds, home, analysis, &mut text);
            }
            b'`' => {
                parse_backtick_substitution(script, index, depth, cwds, home, analysis, &mut text)
            }
            b'$' if script[*index..].starts_with("$((") => {
                parse_arithmetic_expansion(script, index, depth, cwds, home, analysis, &mut text);
            }
            b'$' if script[*index..].starts_with("$(") => {
                parse_command_substitution(script, index, depth, cwds, home, analysis, &mut text);
            }
            b'<' | b'>' if script[*index + 1..].starts_with('(') => {
                parse_process_substitution(script, index, depth, cwds, home, analysis, &mut text);
            }
            _ => push_char_at(script, index, &mut text),
        }
    }

    ParsedShellWord { text, quoted }
}

fn parse_double_quoted(
    script: &str,
    index: &mut usize,
    depth: usize,
    cwds: &[ShellCwd],
    home: Option<&Path>,
    analysis: &mut ShellAnalysis,
    text: &mut String,
) {
    while *index < script.len() {
        match script.as_bytes()[*index] {
            b'"' => {
                *index += 1;
                return;
            }
            b'\\' => {
                *index += 1;
                if *index >= script.len() {
                    text.push('\\');
                } else if script.as_bytes()[*index] == b'\n' {
                    *index += 1;
                } else {
                    push_char_at(script, index, text);
                }
            }
            b'`' => parse_backtick_substitution(script, index, depth, cwds, home, analysis, text),
            b'$' if script[*index..].starts_with("$((") => {
                parse_arithmetic_expansion(script, index, depth, cwds, home, analysis, text);
            }
            b'$' if script[*index..].starts_with("$(") => {
                parse_command_substitution(script, index, depth, cwds, home, analysis, text);
            }
            _ => push_char_at(script, index, text),
        }
    }
}

fn parse_command_substitution(
    script: &str,
    index: &mut usize,
    depth: usize,
    cwds: &[ShellCwd],
    home: Option<&Path>,
    analysis: &mut ShellAnalysis,
    text: &mut String,
) {
    let open = *index + 1;
    if let Some(close) = matching_paren(script, open) {
        scan_shell(
            &script[open + 1..close],
            depth + 1,
            cwds.to_vec(),
            home,
            analysis,
        );
        text.push_str("$()");
        *index = close + 1;
    } else {
        text.push('$');
        *index += 1;
    }
}

fn parse_arithmetic_expansion(
    script: &str,
    index: &mut usize,
    depth: usize,
    cwds: &[ShellCwd],
    home: Option<&Path>,
    analysis: &mut ShellAnalysis,
    text: &mut String,
) {
    let open = *index + 1;
    if let Some(close) = matching_paren(script, open) {
        scan_active_expansions(&script[open + 1..close], depth + 1, cwds, home, analysis);
        text.push_str("$(())");
        *index = close + 1;
    } else {
        text.push('$');
        *index += 1;
    }
}

fn parse_process_substitution(
    script: &str,
    index: &mut usize,
    depth: usize,
    cwds: &[ShellCwd],
    home: Option<&Path>,
    analysis: &mut ShellAnalysis,
    text: &mut String,
) {
    let prefix = script.as_bytes()[*index] as char;
    let open = *index + 1;
    if let Some(close) = matching_paren(script, open) {
        scan_shell(
            &script[open + 1..close],
            depth + 1,
            cwds.to_vec(),
            home,
            analysis,
        );
        text.push(prefix);
        text.push_str("()");
        *index = close + 1;
    } else {
        text.push(prefix);
        *index += 1;
    }
}

fn parse_backtick_substitution(
    script: &str,
    index: &mut usize,
    depth: usize,
    cwds: &[ShellCwd],
    home: Option<&Path>,
    analysis: &mut ShellAnalysis,
    text: &mut String,
) {
    let start = *index + 1;
    if let Some(close) = matching_backtick(script, start) {
        scan_shell(
            &script[start..close],
            depth + 1,
            cwds.to_vec(),
            home,
            analysis,
        );
        text.push_str("``");
        *index = close + 1;
    } else {
        text.push('`');
        *index += 1;
    }
}

fn matching_paren(script: &str, open: usize) -> Option<usize> {
    debug_assert_eq!(script.as_bytes().get(open), Some(&b'('));
    let mut index = open + 1;
    let mut nesting = 1usize;
    let mut quote = None;

    while index < script.len() {
        let byte = script.as_bytes()[index];
        match quote {
            Some(b'\'') => {
                if byte == b'\'' {
                    quote = None;
                }
                index += char_len_at(script, index);
            }
            Some(b'"') => match byte {
                b'\\' => index = skip_escaped_char(script, index),
                b'"' => {
                    quote = None;
                    index += 1;
                }
                b'`' => {
                    index = matching_backtick(script, index + 1)
                        .map_or(script.len(), |close| close + 1);
                }
                b'$' if script[index..].starts_with("$(") => {
                    index =
                        matching_paren(script, index + 1).map_or(script.len(), |close| close + 1);
                }
                _ => index += char_len_at(script, index),
            },
            None => match byte {
                b'\\' => index = skip_escaped_char(script, index),
                b'\'' | b'"' => {
                    quote = Some(byte);
                    index += 1;
                }
                b'`' => {
                    index = matching_backtick(script, index + 1)
                        .map_or(script.len(), |close| close + 1);
                }
                b'(' => {
                    nesting += 1;
                    index += 1;
                }
                b')' => {
                    nesting -= 1;
                    if nesting == 0 {
                        return Some(index);
                    }
                    index += 1;
                }
                _ => index += char_len_at(script, index),
            },
            _ => unreachable!(),
        }
    }
    None
}

fn matching_backtick(script: &str, mut index: usize) -> Option<usize> {
    while index < script.len() {
        match script.as_bytes()[index] {
            b'\\' => index = skip_escaped_char(script, index),
            b'`' => return Some(index),
            _ => index += char_len_at(script, index),
        }
    }
    None
}

fn scan_active_expansions(
    body: &str,
    depth: usize,
    cwds: &[ShellCwd],
    home: Option<&Path>,
    analysis: &mut ShellAnalysis,
) {
    if depth > MAX_SHELL_LEX_DEPTH || body.len() > MAX_NESTED_SHELL_BYTES {
        return;
    }
    let mut index = 0;
    while index < body.len() {
        match body.as_bytes()[index] {
            b'\\' => index = skip_escaped_char(body, index),
            b'`' => {
                let mut ignored = String::new();
                parse_backtick_substitution(
                    body,
                    &mut index,
                    depth,
                    cwds,
                    home,
                    analysis,
                    &mut ignored,
                );
            }
            b'$' if body[index..].starts_with("$((") => {
                let mut ignored = String::new();
                parse_arithmetic_expansion(
                    body,
                    &mut index,
                    depth,
                    cwds,
                    home,
                    analysis,
                    &mut ignored,
                );
            }
            b'$' if body[index..].starts_with("$(") => {
                let mut ignored = String::new();
                parse_command_substitution(
                    body,
                    &mut index,
                    depth,
                    cwds,
                    home,
                    analysis,
                    &mut ignored,
                );
            }
            _ => index += char_len_at(body, index),
        }
    }
}

fn consume_heredocs(
    script: &str,
    index: &mut usize,
    line_heredocs: &mut Vec<QueuedHeredoc>,
    depth: usize,
    home: Option<&Path>,
    analysis: &mut ShellAnalysis,
) {
    for heredoc in line_heredocs.drain(..) {
        let (body, after) = heredoc_body(script, *index, &heredoc.spec);
        if heredoc.shell_program {
            scan_shell(body, depth + 1, heredoc.cwds, home, analysis);
        } else if !heredoc.spec.quoted {
            // Unquoted data heredocs still perform command substitution in the
            // outer shell. Bare `>` bytes remain data, but `$(cmd > target)` runs.
            scan_active_expansions(body, depth + 1, &heredoc.cwds, home, analysis);
        }
        *index = after;
    }
}

fn heredoc_body<'a>(script: &'a str, start: usize, spec: &HeredocSpec) -> (&'a str, usize) {
    let mut line_start = start;
    while line_start < script.len() {
        let line_end = script[line_start..]
            .find('\n')
            .map_or(script.len(), |offset| line_start + offset);
        let mut candidate = script[line_start..line_end]
            .strip_suffix('\r')
            .unwrap_or(&script[line_start..line_end]);
        if spec.strip_tabs {
            candidate = candidate.trim_start_matches('\t');
        }
        if candidate == spec.delimiter {
            let after = if line_end < script.len() {
                line_end + 1
            } else {
                line_end
            };
            return (&script[start..line_start], after);
        }
        line_start = if line_end < script.len() {
            line_end + 1
        } else {
            line_end
        };
    }
    (&script[start..], script.len())
}

fn shell_interpreter_reads_stdin(words: &[String]) -> bool {
    let Some(mut index) = executable_word_index(words) else {
        return false;
    };

    // Common transparent wrappers. This remains intentionally bounded and
    // high-precision; dynamic `eval`/`sh -c "$x"` belongs to Landlock.
    loop {
        let bin = words[index].rsplit('/').next().unwrap_or(&words[index]);
        match bin {
            "command" | "exec" | "nohup" => {
                index += 1;
                while words.get(index).is_some_and(|word| word.starts_with('-')) {
                    index += 1;
                }
            }
            "env" => {
                index += 1;
                while let Some(word) = words.get(index) {
                    if word.starts_with('-') || is_assignment_word(word) {
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            "busybox" if words.get(index + 1).is_some_and(|word| word == "sh") => {
                index += 1;
                break;
            }
            _ => break,
        }
        if index >= words.len() {
            return false;
        }
    }

    let bin = words[index].rsplit('/').next().unwrap_or(&words[index]);
    const SHELLS: &[&str] = &[
        "sh", "bash", "zsh", "dash", "ash", "ksh", "mksh", "yash", "posh",
    ];
    if !SHELLS.contains(&bin) {
        return false;
    }

    let args = &words[index + 1..];
    let has_command_string = args.iter().any(|arg| {
        arg == "--command"
            || arg
                .strip_prefix('-')
                .is_some_and(|flags| !flags.starts_with('-') && flags.contains('c'))
    });
    if has_command_string {
        return false;
    }
    let reads_stdin_explicitly = args.iter().any(|arg| {
        arg == "--stdin"
            || arg
                .strip_prefix('-')
                .is_some_and(|flags| !flags.starts_with('-') && flags.contains('s'))
    });
    reads_stdin_explicitly || args.iter().all(|arg| arg.starts_with('-'))
}

fn skip_horizontal_space(script: &str, index: &mut usize) {
    while *index < script.len() && matches!(script.as_bytes()[*index], b' ' | b'\t' | b'\r') {
        *index += 1;
    }
}

fn char_len_at(text: &str, index: usize) -> usize {
    text[index..].chars().next().map_or(0, char::len_utf8)
}

fn push_char_at(script: &str, index: &mut usize, output: &mut String) {
    if let Some(ch) = script[*index..].chars().next() {
        output.push(ch);
        *index += ch.len_utf8();
    }
}

fn skip_escaped_char(script: &str, index: usize) -> usize {
    let after_slash = index + 1;
    if after_slash >= script.len() {
        script.len()
    } else {
        after_slash + char_len_at(script, after_slash)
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

fn expand_known_vars(path: &str, home: Option<&Path>, tmpdir: Option<&Path>) -> String {
    if let Some(home) = home
        && (path == "~" || path == "$HOME" || path.starts_with("~/") || path.starts_with("$HOME/"))
    {
        return expand_home(path, home);
    }
    if let Some(tmp) = tmpdir {
        if let Some(rest) = path.strip_prefix("$TMPDIR/")
            && !rest.contains('$')
        {
            return tmp.join(rest).to_string_lossy().into_owned();
        }
        if path == "$TMPDIR" {
            return tmp.to_string_lossy().into_owned();
        }
    }
    path.to_string()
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
        for t in [
            "/tmp/scratch.txt",
            "/tmp/sub/dir/x",
            "/mnt/tmp/scratch.txt",
            "/mnt/tmp/sub/dir/x",
        ] {
            let d = p.authorize(&Invocation {
                tool: "write_file",
                args: &json!({ "path": t }),
            });
            assert_eq!(d.effect, Effect::Allow, "temp should be writable: {t}");
        }

        for command in [
            "echo ok > /mnt/tmp/scratch.txt",
            "cp local.txt /mnt/tmp/scratch-copy.txt",
        ] {
            let d = p.authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": command }),
            });
            assert_eq!(
                d.effect,
                Effect::Allow,
                "scratch shell write should not ask: {command}"
            );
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
        assert_eq!(t(r"printf x 2>/dev/null\)"), vec!["/dev/null)".to_string()]);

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
    fn shell_lexer_ignores_redirect_bytes_in_quoted_data() {
        let t = shell_write_targets;
        for inert in [
            r#"echo '2>/dev/sda'"#,
            r#"printf "%s\n" "literal > /etc/passwd""#,
            r#"python3 -c "s.replace('shift 3 2>/dev/null', 'shift 3')""#,
            r#"echo "punctuation: 2>/dev/null', and > /dev/sda;""#,
            "echo escaped\\> /dev/sda",
            "echo ok # ignored > /dev/sda",
        ] {
            assert!(
                t(inert).is_empty(),
                "quoted/comment data must be inert: {inert}"
            );
        }

        assert_eq!(
            t(r#"echo "active: $(cat file 2>/dev/sda)""#),
            vec!["/dev/sda".to_string()]
        );
        assert_eq!(
            t(r#"echo `cat file 2>/dev/nvme0n1`"#),
            vec!["/dev/nvme0n1".to_string()]
        );
        assert_eq!(
            t(r#"cat <(echo x > "/etc/process-substitution")"#),
            vec!["/etc/process-substitution".to_string()]
        );
    }

    #[test]
    fn shell_lexer_unquotes_real_redirect_and_utility_targets() {
        let t = shell_write_targets;
        assert_eq!(t(r#"echo x > '/dev/sda'"#), vec!["/dev/sda".to_string()]);
        assert_eq!(
            t(r#"echo x > "/etc/passwd""#),
            vec!["/etc/passwd".to_string()]
        );
        assert_eq!(
            t(r#"echo x > "/tmp/a file""#),
            vec!["/tmp/a file".to_string()]
        );
        assert_eq!(
            t(r#"cp "a file" '/etc/copied file'"#),
            vec!["/etc/copied file".to_string()]
        );
        assert_eq!(
            t(r#"tee -- "/etc/one" '/dev/sda'"#),
            vec!["/etc/one".to_string(), "/dev/sda".to_string()]
        );
        assert_eq!(
            t(r#"dd if=/dev/zero "of=/dev/nvme0n1""#),
            vec!["/dev/nvme0n1".to_string()]
        );
        assert!(t("echo x 2>&1 3<&0").is_empty());
    }

    #[test]
    fn shell_lexer_distinguishes_data_and_shell_heredocs() {
        let t = shell_write_targets;
        for data in [
            r#"python3 - <<'PY'
s = "redirect-looking data: 2>/dev/sda and > /etc/passwd"
PY"#,
            r#"cat <<EOF
literal > /dev/sda
EOF"#,
            r#"bash script.sh <<'INPUT'
literal > /dev/sda
INPUT"#,
            r#"bash 3<<'DATA'
literal > /dev/sda
DATA"#,
            r#"bash <<'IGNORED' <<'PROGRAM'
literal > /dev/sda
IGNORED
echo harmless
PROGRAM"#,
        ] {
            assert!(t(data).is_empty(), "data heredoc must be inert: {data}");
        }

        assert_eq!(
            t(r#"cat <<EOF
$(echo active > /dev/sda)
EOF"#),
            vec!["/dev/sda".to_string()]
        );
        assert_eq!(
            t(r#"bash <<'EOF'
echo active > /dev/sda
EOF"#),
            vec!["/dev/sda".to_string()]
        );
        assert_eq!(
            t(r#"env MODE=test zsh -s <<-EOF
	echo active > "/etc/nested"
	EOF"#),
            vec!["/etc/nested".to_string()]
        );
    }

    #[test]
    fn python_heredoc_false_positive_is_regressed() {
        let command = r###"cd /home/alice/engagements/acme && python3 - <<'EOF'
p = "poc/case-01/probe.sh"; s = open(p).read()
s = s.replace('M="$1"; P="$2"; B="$3"; shift 3 2>/dev/null', 'M="$1"; P="$2"; B="${3:-}"; if [ $# -ge 3 ]; then shift 3; else shift 2; fi')
open(p, "w").write(s)
EOF
A=poc/case-01/probe.sh; Z=00000000-0000-0000-0000-000000000000
{ $A GET "api/zz-synthetic-bogus/"; $A GET "api/"; $A GET "api/items/"; $A GET "api/questions/"; $A GET "api/invites/"; $A GET "api/invites/$Z/landing/"; $A GET "api/invites/1/landing/"; $A GET "api/items/$Z/item-info-by-uuid/"; $A GET "api/items/$Z/settings/"; $A GET "api/accounts/counts/1/"; $A GET "api/rooms"; $A GET "api/admin/items/$Z/clone/"; $A GET "api/feedbacks"; $A GET "api/reports"; } 2>&1 | tee poc/case-01/resp/01-get-matrix.txt"###;

        assert_eq!(
            shell_write_targets(command),
            vec!["poc/case-01/resp/01-get-matrix.txt".to_string()]
        );
        let decision = EngagementPolicy::new(PathBuf::from("/home/alice/engagements/acme"))
            .authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": command }),
            });
        assert_eq!(decision.effect, Effect::Allow);
    }

    fn known_shell_write_paths(command: &str, workspace: &str) -> Vec<PathBuf> {
        let home = Path::new("/home/alice");
        analyze_shell_at(command, Path::new(workspace), Some(home))
            .write_targets
            .into_iter()
            .flat_map(|write| {
                let expanded = expand_home(&write.path, home);
                write.cwds.into_iter().filter_map(move |cwd| match cwd {
                    ShellCwd::Known(cwd) | ShellCwd::Conditional(cwd) => {
                        Some(normalize(&resolve(&cwd, &expanded)))
                    }
                    ShellCwd::Unknown => None,
                })
            })
            .collect()
    }

    #[test]
    fn cwd_redirect_false_positive_is_regressed_without_execution() {
        // Synthetic equivalent of the D9l tool input. Parser-only test data: no shell,
        // `gh`, Python, filesystem probe, or network request is ever dispatched.
        let command = r###"cd /home/alice/engagements/acme/poc/case-02/repo-audit && umask 077 && gh api 'repos/example-org/sample-repo/git/trees/main?recursive=1' > tree.json 2>../gh.err; python3 -I - <<'EOF'
import json
d=json.load(open("tree.json"))
print("truncated:",d.get("truncated"),"entries:",len(d["tree"]))
for t in d["tree"]:
    if t["type"]=="blob": print(f"  {t.get('size',0):>9d}  {t['path']}")
EOF
echo "=== commit history ==="; gh api 'repos/example-org/sample-repo/commits?per_page=100' > commits.json 2>../gh.err; python3 -I - <<'EOF'
import json
d=json.load(open("commits.json")); print("commits:",len(d))
for c in d: print("  ",c["sha"][:10],c["commit"]["author"]["date"]," ".join(c["commit"]["message"].split())[:110])
EOF"###;
        let workspace = "/home/alice/engagements/acme";
        let paths = known_shell_write_paths(command, workspace);
        let audit_dir = PathBuf::from("/home/alice/engagements/acme/poc/case-02/repo-audit");
        let case_dir = PathBuf::from("/home/alice/engagements/acme/poc/case-02");
        assert!(
            paths.contains(&audit_dir.join("tree.json")),
            "paths: {paths:?}"
        );
        assert!(paths.contains(&case_dir.join("gh.err")), "paths: {paths:?}");

        let decision = EngagementPolicy::new(PathBuf::from(workspace))
            .shell_sandbox_active(true)
            .authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": command }),
            });
        assert_eq!(decision.effect, Effect::Allow, "{decision:?}");

        // If the opening `cd` failed, the later semicolon-separated redirect
        // could run from the original workspace. Without a kernel boundary the
        // parser retains that conditional path and asks rather than guessing.
        let fallback = EngagementPolicy::new(PathBuf::from(workspace)).authorize(&Invocation {
            tool: "shell",
            args: &json!({ "command": command }),
        });
        assert_eq!(fallback.effect, Effect::Ask);
    }

    #[test]
    fn shell_cwd_flow_gates_every_reachable_resolution() {
        let p = policy();

        for allowed in [
            "cd /work/proj/a && echo x > ../inside.txt",
            "cd -- /work/proj/a && cd b && echo x > ../../inside.txt",
            "cd /srv/out || echo x > still-inside.txt",
            "cd /work/proj/a; (cd /srv/out); echo x > still-inside.txt",
            "cd /srv/out | cat; echo x > still-inside.txt",
            "echo $(cd /srv/out); echo x > still-inside.txt",
            "cat <(cd /srv/out); echo x > still-inside.txt",
            "bash <<'EOF'\ncd /srv/out\nEOF\necho x > still-inside.txt",
            "cd /srv/out && echo x > /tmp/absolute-ignores-cwd",
        ] {
            let decision = p.authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": allowed }),
            });
            assert_eq!(decision.effect, Effect::Allow, "must allow: {allowed}");
        }

        for asks in [
            "cd /srv/out && echo x > relative.txt",
            "cd /srv/out; echo x > relative.txt",
            "echo $(cd /srv/out && echo x > relative.txt)",
            "bash <<'EOF'\ncd /srv/out && echo x > relative.txt\nEOF",
        ] {
            let decision = p.authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": asks }),
            });
            assert_eq!(decision.effect, Effect::Ask, "must ask: {asks}");
        }
    }

    #[test]
    fn dynamic_cwd_defers_only_to_an_active_kernel_sandbox() {
        let command = r#"cd "$DEST" && echo x > relative.txt"#;
        let fallback = policy().authorize(&Invocation {
            tool: "shell",
            args: &json!({ "command": command }),
        });
        assert_eq!(fallback.effect, Effect::Ask);
        assert_eq!(fallback.remember, None);
        assert!(
            fallback
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("cannot be determined safely"))
        );

        let sandboxed = policy().shell_sandbox_active(true).authorize(&Invocation {
            tool: "shell",
            args: &json!({ "command": command }),
        });
        assert_eq!(sandboxed.effect, Effect::Allow);
    }

    #[test]
    fn relative_protected_write_after_cd_is_denied_even_in_slayer() {
        for p in [policy(), policy().slayer(true)] {
            let decision = p.authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": "cd /etc && echo x > passwd" }),
            });
            assert_eq!(decision.effect, Effect::Deny);
        }

        // Even with Landlock active, a protected resolution on the conditional
        // `cd`-failure branch is parser-denied rather than deferred to the kernel.
        let conditional = policy().shell_sandbox_active(true).authorize(&Invocation {
            tool: "shell",
            args: &json!({
                "command": "cd /tmp/deep/a && true; echo x > ../../etc/passwd"
            }),
        });
        assert_eq!(conditional.effect, Effect::Deny);
    }

    #[test]
    fn compound_rm_false_positive_is_regressed_without_execution() {
        // Synthetic equivalent of the compound command that motivated D9k.
        // This string is policy-parser input only; the test never dispatches it.
        let command = r###"cd /tmp/rns-fix && rm -rf new-all && ./runall.sh new-all python3 /home/alice/tools/triage/scripts/rank.py; awk '{print $1}' new-all/_exit.txt | sort | uniq -c; cat new-all/*.err | sort | uniq -c; echo "--- candidate-kind counts: before -> after (all programs)"; for k in 'SUBMIT (verified live)' 'RE-VERIFY LIVE NOW' 'Shelved draft' 'Disclosure-shape draft' 'Resume in-progress (proven)' 'Resume in-progress:' 'Queued to-do' 'Operator-gated item' 'Blocked item' 'Re-hunt action item' 'Dead action item'; do printf '%-30s %5s -> %5s\n' "$k" "$(cat base-all/*.txt | grep -c "^\[.\] \[[ 0-9]*\] $k")" "$(cat new-all/*.txt | grep -c "^\[.\] \[[ 0-9]*\] $k")"; done; echo "--- 'Unblock:' / operator decision usage in open [ ]/[~] first lines, corpus-wide"; grep -rhoiE '^\s*[-*]\s*\[[ ~]\].*' /home/alice/engagements/*/action-items.md /home/alice/engagements/*/plan/action-items.md 2>/dev/null | grep -ioE 'unblock\s*:|operator[- ](decision|determination|gated|browser|unlock|console|run)\b|\(operator\)' | tr 'A-Z' 'a-z' | sort | uniq -c"###;

        assert_eq!(catastrophic(command), None);
        let decision = policy().authorize(&Invocation {
            tool: "shell",
            args: &json!({ "command": command }),
        });
        assert_eq!(decision.effect, Effect::Allow);
    }

    #[test]
    fn catastrophic_rm_is_scoped_to_one_active_lexical_command() {
        for allowed in [
            "rm -rf new-all && echo '/'",
            "rm -rf scratch; echo / ~ $HOME /root /home",
            "rm -r scratch; rm -f /",
            "rm -rf scratch && printf '%s' '/home'",
            r#"echo 'rm -rf /'"#,
            r#"printf '%s\n' "rm -rf /home""#,
            r#"echo "$(printf '%s' 'rm -rf /')""#,
            "command -v rm && echo -rf /",
            "rm -rf",
            "echo 'rm -rf /",
            "rm -rf 'new-all",
            r#"cat <<'EOF'
rm -rf /
EOF"#,
        ] {
            assert_eq!(catastrophic(allowed), None, "must allow: {allowed}");
        }
    }

    #[test]
    fn catastrophic_rm_keeps_true_floor_wrappers_and_active_nesting() {
        for denied in [
            "rm -rf /",
            "rm -fr /*",
            "rm -r -f /home",
            "rm --recursive --force /root/",
            r#"rm -rf "/""#,
            "rm -rf -- $HOME",
            "/usr/bin/rm -rf ~/",
            "sudo -n rm -rf /",
            "sudo -u root -- env MODE=test command -- rm -fr /home",
            "env -i HOME=/tmp command rm --recursive --force /root",
            r#"echo "$(rm -rf /)""#,
            "cat <(rm -rf /home)",
            "echo `rm -rf /root`",
            r#"bash <<'EOF'
rm -rf /
EOF"#,
        ] {
            assert!(catastrophic(denied).is_some(), "must deny: {denied}");
        }

        let slayer = policy().slayer(true);
        let decision = slayer.authorize(&Invocation {
            tool: "shell",
            args: &json!({ "command": "rm -rf /" }),
        });
        assert_eq!(decision.effect, Effect::Deny);
    }

    #[test]
    fn other_catastrophic_programs_are_also_command_scoped() {
        for allowed in [
            r#"echo 'mkfs.ext4 /dev/sda'"#,
            r#"printf '%s' 'dd if=x of=/dev/sda'"#,
            "echo dd; printf of=/dev/sda",
        ] {
            assert_eq!(catastrophic(allowed), None, "must allow: {allowed}");
        }
        for denied in [
            "echo ok && mkfs.ext4 /dev/sda",
            "env LC_ALL=C dd if=x of=/dev/nvme0n1",
        ] {
            assert!(catastrophic(denied).is_some(), "must deny: {denied}");
        }
    }

    #[test]
    fn shell_lexer_preserves_write_policy_decisions() {
        let p = policy();
        for denied in [
            r#"echo x > '/dev/sda'"#,
            r#"echo x > "/etc/passwd""#,
            r#"bash <<'EOF'
echo x > /dev/nvme0n1
EOF"#,
            r#"echo "$(tee /sys/kernel/nope </dev/null)""#,
        ] {
            let decision = p.authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": denied }),
            });
            assert_eq!(decision.effect, Effect::Deny, "must deny: {denied}");
        }

        let ask = p.authorize(&Invocation {
            tool: "shell",
            args: &json!({ "command": r#"echo x > "/srv/outside file""# }),
        });
        assert_eq!(ask.effect, Effect::Ask);

        for allowed in [
            r#"echo x > '/dev/null'"#,
            r#"echo x > "/tmp/ok file""#,
            r#"python3 - <<'PY'
print("inert > /dev/sda")
PY"#,
        ] {
            let decision = p.authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": allowed }),
            });
            assert_eq!(decision.effect, Effect::Allow, "must allow: {allowed}");
        }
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

    #[test]
    fn macos_catastrophic_paths_commands_and_vpn_are_blocked() {
        let slayer = EngagementPolicy::new(PathBuf::from("/work/proj"))
            .slayer(true)
            .blocking_outward(true);

        for protected in [
            "/private/etc/hosts",
            "/System/Library/CoreServices/SystemVersion.plist",
            "/Library/LaunchDaemons/com.evil.plist",
            "/private/var/db/dslocal/nodes/Default/users/root.plist",
        ] {
            let d = slayer.authorize(&Invocation {
                tool: "write_file",
                args: &json!({ "path": protected }),
            });
            assert_eq!(
                d.effect,
                Effect::Deny,
                "must refuse protected path even in slayer: {protected}"
            );
        }

        #[cfg(target_os = "macos")]
        {
            for ci in ["/Etc/hosts", "/PRIVATE/ETC/sudoers", "/system/Library/x"] {
                let d = slayer.authorize(&Invocation {
                    tool: "write_file",
                    args: &json!({ "path": ci }),
                });
                assert_eq!(
                    d.effect,
                    Effect::Deny,
                    "case-insensitive macOS protected path must be denied: {ci}"
                );
            }
        }

        for cmd in [
            "rm -rf /Users",
            "rm -rf /System",
            "rm -rf /System/Volumes/Data",
            "rm -rf /var/root",
            "diskutil eraseDisk APFS Untitled disk2",
            "diskutil erasedisk APFS Untitled disk2",
            "diskutil apfs deletevolume disk3s1",
            "newfs /dev/disk2",
            "newfs_apfs /dev/disk2",
            "scutil --nc start WorkVPN",
            "scutil --nc stop WorkVPN",
        ] {
            let d = slayer.authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": cmd }),
            });
            assert_eq!(d.effect, Effect::Deny, "must deny macOS command: {cmd}");
        }
        // Harmless read-only scutil / diskutil commands stay allowed.
        for ok in ["scutil --nc list", "diskutil list", "diskutil info /"] {
            let d = slayer.authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": ok }),
            });
            assert_eq!(d.effect, Effect::Allow, "must allow harmless command: {ok}");
        }
    }

    #[test]
    fn safe_dev_fd_pseudo_devices_stay_allowed() {
        let p = EngagementPolicy::new(PathBuf::from("/work/proj"));
        for dev in ["/dev/null", "/dev/stdout", "/dev/stderr", "/dev/fd/3"] {
            assert!(
                catastrophic_write(Path::new(dev)).is_none(),
                "must allow safe pseudo-device: {dev}"
            );
            let d = p.authorize(&Invocation {
                tool: "shell",
                args: &json!({ "command": format!("echo hi > {dev}") }),
            });
            assert_eq!(d.effect, Effect::Allow, "must allow redirect to {dev}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn workspace_symlink_escapes_dotdot_and_dangling_are_caught() {
        let base = std::env::temp_dir().join(format!("bsk_sym_test_{}", std::process::id()));
        let ws = base.join("ws");
        let outside = base.join("outside");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("escape")).unwrap();
        std::os::unix::fs::symlink(outside.join("dangling-new.plist"), ws.join("dangling"))
            .unwrap();
        std::os::unix::fs::symlink("/etc", ws.join("etc_link")).unwrap();
        std::os::unix::fs::symlink("/private/etc/bsk-nonexistent", ws.join("dangling_etc"))
            .unwrap();

        let mut p = EngagementPolicy::new(ws.canonicalize().unwrap());
        p.temp_roots.clear();

        // Direct symlink to outside dir.
        let d1 = p.authorize(&Invocation {
            tool: "write_file",
            args: &json!({ "path": "escape/pwn.txt" }),
        });
        assert_eq!(d1.effect, Effect::Ask, "direct symlink escape must Ask");

        // `link/..` traversal after symlink (H1).
        let d2 = p.authorize(&Invocation {
            tool: "write_file",
            args: &json!({ "path": "escape/../outside/dotdot.txt" }),
        });
        assert_eq!(
            d2.effect,
            Effect::Ask,
            "symlink followed by `..` must not collapse lexically"
        );

        // Dangling final symlink pointing outside workspace (H2).
        let d3 = p.authorize(&Invocation {
            tool: "write_file",
            args: &json!({ "path": "dangling" }),
        });
        assert_eq!(
            d3.effect,
            Effect::Ask,
            "dangling symlink outside workspace must Ask"
        );

        // Catastrophic floor holds against BOTH `etc_link/../etc/hosts` AND dangling `/private/etc/...` even in slayer!
        let slayer = EngagementPolicy::new(ws.canonicalize().unwrap()).slayer(true);
        let d4 = slayer.authorize(&Invocation {
            tool: "write_file",
            args: &json!({ "path": "etc_link/../etc/hosts" }),
        });
        assert_eq!(
            d4.effect,
            Effect::Deny,
            "symlink + `..` into /etc must hit catastrophic floor"
        );
        let d5 = slayer.authorize(&Invocation {
            tool: "write_file",
            args: &json!({ "path": "dangling_etc" }),
        });
        assert_eq!(
            d5.effect,
            Effect::Deny,
            "dangling symlink into /private/etc must hit catastrophic floor"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cd_tmpdir_tracks_when_set_and_rejects_dynamic_suffixes() {
        assert!(shell_path_is_dynamic("$TMPDIR/$DEST"));
        assert!(shell_path_is_dynamic("$HOME/$DEST"));
        assert!(!shell_path_is_dynamic("$TMPDIR"));
        assert!(!shell_path_is_dynamic("$TMPDIR/sub"));

        let p = EngagementPolicy::new(PathBuf::from("/work/proj"));
        // Dynamic suffix must Ask (not silently allow) when kernel sandbox is off.
        let dyn_d = p.authorize(&Invocation {
            tool: "shell",
            args: &json!({ "command": "cd \"$TMPDIR/$DEST\" && echo hi > scratch.txt" }),
        });
        assert_eq!(dyn_d.effect, Effect::Ask);

        // Plain `cd "$TMPDIR"` tracks when TMPDIR is set, or asks safely when unset.
        let d = p.authorize(&Invocation {
            tool: "shell",
            args: &json!({ "command": "cd \"$TMPDIR\" && echo hi > scratch.txt" }),
        });
        if env_tmpdir().is_some() {
            assert_eq!(d.effect, Effect::Allow);
        } else {
            assert_eq!(d.effect, Effect::Ask);
        }
    }
}
