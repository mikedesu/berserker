//! Kernel-enforced filesystem **write** confinement for the `shell` subprocess
//! (ROADMAP Slice 5j). Uses **Landlock** on Linux and **Seatbelt**
//! (`/usr/bin/sandbox-exec`) on macOS: the agent may run any command, but a write
//! outside the allowed set fails at the kernel syscall boundary — there is nothing
//! to route around (unlike the best-effort [`crate::authorize::shell_write_targets`]
//! parser, which an adaptive agent escapes via `~`, an interpreter, `sh -c`, …).
//!
//! Reads stay unrestricted (the whole filesystem is readable/executable) — berserker's
//! stance is "read anything, write locally". Only the `shell` child is confined;
//! berserker's own writes (session DB, config, logs) happen in the main process and
//! are untouched.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
#[cfg(target_os = "macos")]
use std::sync::OnceLock;

#[cfg(target_os = "linux")]
use landlock::{
    ABI, Access, AccessFs, Ruleset, RulesetAttr, RulesetCreated, RulesetCreatedAttr, RulesetError,
    RulesetStatus, path_beneath_rules,
};

/// Placeholder handle on platforms without Linux Landlock.
#[cfg(not(target_os = "linux"))]
pub struct RulesetCreated(());

/// Placeholder error type on platforms without Linux Landlock.
#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
pub struct RulesetError(());

#[cfg(not(target_os = "linux"))]
impl std::fmt::Display for RulesetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "landlock is only supported on Linux")
    }
}

#[cfg(not(target_os = "linux"))]
impl std::error::Error for RulesetError {}

/// Request the newest ABI the crate knows; best-effort compatibility (the default)
/// degrades it to whatever the running kernel actually supports, so newer kernels
/// automatically gain newer protections (e.g. truncate-confinement on ≥ 6.2) while
/// an older kernel still enforces the core write rules.
#[cfg(target_os = "linux")]
const REQUESTED_ABI: ABI = ABI::V9;

/// Device / tty paths a normal shell needs to *write* to even when confined
/// (`> /dev/null`, interacting with the terminal, …). Missing ones are skipped at
/// build time, so this list is safe on any layout. Read-only device nodes
/// (`/dev/urandom`, …) need no entry — reads are already unrestricted.
#[cfg(not(target_os = "macos"))]
const DEV_WRITABLE: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/tty",
    "/dev/pts",
    "/dev/ptmx",
];

#[cfg(target_os = "macos")]
const DEV_WRITABLE: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/tty",
    "/dev/ptmx",
    "/dev/dtracehelper",
    "/dev/autofs_nowait",
];

/// Path to macOS Seatbelt's `sandbox-exec` launcher.
#[cfg(target_os = "macos")]
pub const SEATBELT_EXEC: &str = "/usr/bin/sandbox-exec";

/// Is kernel Landlock usable on the running system? Checks the active LSM list in
/// securityfs (`landlock` present ⇒ `landlock_restrict_self` will enforce). Fail-safe:
/// if securityfs is unreadable (or on non-Linux) we report `false`.
pub fn landlock_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/sys/kernel/security/lsm")
            .map(|lsm| lsm.split(',').any(|m| m.trim() == "landlock"))
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Is macOS Seatbelt (`/usr/bin/sandbox-exec`) usable in the current process context?
/// Probes once and caches the result: catches both a missing binary and nested
/// sandboxes where `sandbox_apply` fails with `EPERM`.
pub fn seatbelt_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        static AVAILABLE: OnceLock<bool> = OnceLock::new();
        *AVAILABLE.get_or_init(|| {
            if !Path::new(SEATBELT_EXEC).is_file() {
                return false;
            }
            std::process::Command::new(SEATBELT_EXEC)
                .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Is a platform-native kernel write sandbox usable on this host?
pub fn kernel_sandbox_available() -> bool {
    landlock_available() || seatbelt_available()
}

/// Human-readable name of the active kernel write-sandbox backend, if available.
pub fn kernel_sandbox_backend() -> Option<&'static str> {
    if landlock_available() {
        Some("Landlock")
    } else if seatbelt_available() {
        Some("Seatbelt (sandbox-exec)")
    } else {
        None
    }
}

/// Maximum symlink hops followed by [`resolve_real_path`] before failing closed
/// on a symlink loop (matching POSIX `SYMLOOP_MAX` / Linux `MAXSYMLINKS`).
const MAX_SYMLINK_HOPS: usize = 40;

/// Resolve an absolute path component-by-component following every symlink on disk
/// (including intermediate symlinks before `..` and dangling final symlinks),
/// matching POSIX `path_resolution(7)` semantics without requiring the final
/// target to exist.
///
/// Returns `None` if symlink resolution exceeds [`MAX_SYMLINK_HOPS`] (loop).
/// Handles macOS `/tmp` → `/private/tmp`, `/etc` → `/private/etc`, dangling links
/// such as `ws/link -> ~/Library/LaunchAgents/evil.plist`, and traversal tricks
/// such as `ws/link/../.ssh/authorized_keys`.
pub fn resolve_real_path(path: &Path) -> Option<PathBuf> {
    let mut queue: VecDeque<OsString> = VecDeque::new();
    let mut cur = PathBuf::new();

    for comp in path.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => queue.push_back(OsString::from("..")),
            Component::Normal(seg) => queue.push_back(seg.to_os_string()),
        }
    }

    let mut hops = 0usize;
    while let Some(seg) = queue.pop_front() {
        if seg == "." {
            continue;
        }
        if seg == ".." {
            cur.pop();
            continue;
        }
        let next = cur.join(&seg);
        match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > MAX_SYMLINK_HOPS {
                    return None;
                }
                let Ok(target) = std::fs::read_link(&next) else {
                    return None;
                };
                if target.is_absolute() {
                    cur.clear();
                }
                let mut prepend: Vec<OsString> = Vec::new();
                for tc in target.components() {
                    match tc {
                        Component::Prefix(p) => cur.push(p.as_os_str()),
                        Component::RootDir => cur.push(tc.as_os_str()),
                        Component::CurDir => {}
                        Component::ParentDir => prepend.push(OsString::from("..")),
                        Component::Normal(s) => prepend.push(s.to_os_string()),
                    }
                }
                for item in prepend.into_iter().rev() {
                    queue.push_front(item);
                }
            }
            _ => {
                cur = next;
            }
        }
    }

    Some(cur)
}

/// Canonicalize `path` by resolving symlinks component-by-component on disk
/// (including dangling symlinks and intermediate symlinks before `..`). Falls
/// back to the original path only if a symlink loop is encountered.
pub fn canonicalize_existing(path: &Path) -> PathBuf {
    resolve_real_path(path).unwrap_or_else(|| path.to_path_buf())
}

/// Trim trailing path separators (except root `/`) and push both the lexical
/// path and its canonicalized form (when different) without duplicates.
fn push_root_with_canonical(acc: &mut Vec<PathBuf>, root: PathBuf) {
    let cleaned = trim_trailing_sep(&root);
    if !acc.contains(&cleaned) {
        acc.push(cleaned.clone());
    }
    let canon = trim_trailing_sep(&canonicalize_existing(&cleaned));
    if !acc.contains(&canon) {
        acc.push(canon);
    }
}

fn trim_trailing_sep(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        if matches!(comp, Component::CurDir) {
            continue;
        }
        out.push(comp.as_os_str());
    }
    if out.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        out
    }
}

/// The system temp dir(s) auto-allowed as writable scratch: the resolved
/// `$TMPDIR`/[`std::env::temp_dir`], plus literal `/tmp` and `/mnt/tmp` roots,
/// together with their canonicalized targets (e.g. `/private/tmp` and
/// `/private/var/folders/...` on macOS). Missing roots are harmless.
pub fn default_temp_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    push_root_with_canonical(&mut roots, std::env::temp_dir());
    for literal in ["/tmp", "/mnt/tmp"] {
        push_root_with_canonical(&mut roots, PathBuf::from(literal));
    }
    roots
}

/// Absolutize operator-declared `--allow-write` dirs against the workspace (relative
/// ones join the workspace; absolute ones pass through), including canonicalized
/// targets so symlinked roots (like `/tmp/...` on macOS) match consistently.
pub fn resolve_allow_roots(workspace: &Path, allow_write: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for p in allow_write {
        let abs = if p.is_absolute() {
            p.clone()
        } else {
            workspace.join(p)
        };
        push_root_with_canonical(&mut roots, abs);
    }
    roots
}

/// The write-confinement config for the `shell` subprocess: reads are unrestricted
/// (whole FS), writes limited to [`writable_paths`](Self::writable_paths). Pure to
/// construct and inspect; [`build`](Self::build) / [`seatbelt_profile`](Self::seatbelt_profile)
/// turns it into a kernel ruleset.
#[derive(Debug, Clone)]
pub struct WriteSandbox {
    writable: Vec<PathBuf>,
}

impl WriteSandbox {
    /// Assemble the writable set: the workspace, any (already-resolved) `--allow-write`
    /// roots, the temp dirs, and the device/tty nodes a shell needs. Deduped,
    /// order-preserving.
    pub fn new(workspace: &Path, allow_roots: &[PathBuf], temp_roots: &[PathBuf]) -> Self {
        let mut writable: Vec<PathBuf> = Vec::new();
        let mut push = |p: PathBuf| {
            let cleaned = trim_trailing_sep(&p);
            if !writable.contains(&cleaned) {
                writable.push(cleaned);
            }
        };
        push(workspace.to_path_buf());
        for r in allow_roots {
            push(r.clone());
        }
        for r in temp_roots {
            push(r.clone());
        }
        for d in DEV_WRITABLE {
            push(PathBuf::from(d));
        }
        WriteSandbox { writable }
    }

    /// The writable roots (for the `berserker sandbox` diagnostic + tests).
    pub fn writable_paths(&self) -> &[PathBuf] {
        &self.writable
    }

    /// Build a Landlock ruleset — read+execute on the whole FS, read/write on the
    /// writable set — ready to enforce via `restrict_self()`. `Ok(None)` when
    /// Landlock is unavailable (caller falls back). Missing writable paths are
    /// silently skipped (so a not-yet-created `--allow-write` dir is harmless).
    /// Does **not** restrict the current process.
    #[cfg(target_os = "linux")]
    pub fn build(&self) -> Result<Option<RulesetCreated>, RulesetError> {
        if !landlock_available() {
            return Ok(None);
        }
        let created = Ruleset::default()
            .handle_access(AccessFs::from_all(REQUESTED_ABI))?
            .create()?
            // Read + execute everywhere (recon/OSINT + running binaries).
            .add_rules(path_beneath_rules(
                ["/"],
                AccessFs::from_read(REQUESTED_ABI),
            ))?
            // Read + write within the writable set only.
            .add_rules(path_beneath_rules(
                &self.writable,
                AccessFs::from_all(REQUESTED_ABI),
            ))?;
        Ok(Some(created))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn build(&self) -> Result<Option<RulesetCreated>, RulesetError> {
        Ok(None)
    }

    /// Build the ruleset **in the parent** (allocating here, not in the child) and
    /// return a [`Restrictor`] to enforce inside the shell child's `pre_exec` — where
    /// only the alloc-free `restrict_self` syscall runs, which is fork-safe in a
    /// multithreaded process. `Ok(None)` when Landlock is unavailable.
    pub fn restrictor(&self) -> Result<Option<Restrictor>, RulesetError> {
        Ok(self.build()?.map(Restrictor))
    }

    /// Generate a macOS Seatbelt (SBPL) profile matching Landlock's posture:
    /// unrestricted reads/exec/network, `file-write*` denied everywhere except
    /// the canonicalized writable roots and safe device nodes.
    ///
    /// Seatbelt evaluates `(subpath ...)` against canonical vnode paths, so every
    /// root is canonicalized via [`canonicalize_existing`] (e.g. `/tmp` →
    /// `/private/tmp`). Fails closed if any path contains invalid UTF-8 or NUL.
    #[cfg(target_os = "macos")]
    pub fn seatbelt_profile(&self) -> std::io::Result<String> {
        let mut subpaths: Vec<String> = Vec::new();
        for p in &self.writable {
            if p.starts_with("/dev") {
                continue;
            }
            let canon = trim_trailing_sep(&canonicalize_existing(p));
            let s = canon.to_str().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("non-UTF-8 sandbox path: {}", canon.display()),
                )
            })?;
            if s.is_empty() || s.contains('\0') {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "sandbox path contains NUL or is empty",
                ));
            }
            let escaped = escape_sbpl_string(s);
            if !subpaths.contains(&escaped) {
                subpaths.push(escaped);
            }
        }

        let mut profile = String::from("(version 1)\n(allow default)\n(deny file-write*)\n");
        profile.push_str("(allow file-write*\n");
        for sp in &subpaths {
            profile.push_str("  (subpath \"");
            profile.push_str(sp);
            profile.push_str("\")\n");
        }
        for dev in DEV_WRITABLE {
            profile.push_str("  (literal \"");
            profile.push_str(dev);
            profile.push_str("\")\n");
        }
        // Allow `/dev/fd/*` so `/dev/stdout`, `/dev/stderr`, and `>(...)` process
        // substitution work on Darwin `fdesc` (only exposes fds already held).
        profile.push_str("  (subpath \"/dev/fd\")\n");
        // Allow PTY slave device writes (`ttys000`, `ttys001`, …).
        profile.push_str("  (regex #\"^/dev/ttys[0-9]+$\")\n");
        profile.push_str(")\n");
        Ok(profile)
    }
}

#[cfg(target_os = "macos")]
fn escape_sbpl_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

/// A built Landlock ruleset ready to enforce on the current thread. Produced by
/// [`WriteSandbox::restrictor`] in the parent and consumed inside a child `pre_exec`.
pub struct Restrictor(RulesetCreated);

impl Restrictor {
    /// Enforce the write confinement on the current thread (call inside the child's
    /// `pre_exec`, after fork, before exec). **Fail-closed:** a restrict error or a
    /// `NotEnforced` status returns an `io::Error` so the command never runs
    /// unconfined. `PartiallyEnforced` is accepted — best-effort ABI degradation on an
    /// older kernel still enforces the core write rules.
    pub fn restrict(self) -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            match self.0.restrict_self() {
                Ok(status) if !matches!(status.ruleset, RulesetStatus::NotEnforced) => Ok(()),
                Ok(_) => Err(std::io::Error::other(
                    "landlock ruleset not enforced (kernel reported NotEnforced)",
                )),
                Err(e) => Err(std::io::Error::other(format!(
                    "landlock restrict_self failed: {e}"
                ))),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = self.0;
            Err(std::io::Error::other("landlock is only supported on Linux"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writable_set_includes_workspace_allow_temp_and_devices() {
        let sb = WriteSandbox::new(
            Path::new("/work/proj"),
            &[PathBuf::from("/srv/out")],
            &[PathBuf::from("/tmp")],
        );
        let paths = sb.writable_paths();
        assert!(paths.contains(&PathBuf::from("/work/proj")));
        assert!(paths.contains(&PathBuf::from("/srv/out")));
        assert!(paths.contains(&PathBuf::from("/tmp")));
        assert!(paths.contains(&PathBuf::from("/dev/null")));
        #[cfg(target_os = "linux")]
        assert!(paths.contains(&PathBuf::from("/dev/pts")));
        #[cfg(target_os = "macos")]
        assert!(paths.contains(&PathBuf::from("/dev/dtracehelper")));
        // Not writable: arbitrary system paths and the operator's home.
        assert!(!paths.contains(&PathBuf::from("/etc")));
        assert!(!paths.contains(&PathBuf::from("/home/alice")));
    }

    #[test]
    fn writable_set_dedups() {
        // /tmp given both as a temp root and (say) a declared root ⇒ appears once.
        let sb = WriteSandbox::new(
            Path::new("/tmp"),
            &[PathBuf::from("/tmp")],
            &[PathBuf::from("/tmp")],
        );
        let n = sb
            .writable_paths()
            .iter()
            .filter(|p| p.as_path() == Path::new("/tmp"))
            .count();
        assert_eq!(n, 1);
    }

    #[test]
    fn resolve_allow_roots_absolutizes_relative() {
        let roots = resolve_allow_roots(
            Path::new("/work/proj"),
            &[PathBuf::from("out"), PathBuf::from("/abs/dir")],
        );
        assert!(roots.contains(&PathBuf::from("/work/proj/out")));
        assert!(roots.contains(&PathBuf::from("/abs/dir")));
    }

    #[test]
    fn default_temp_roots_include_local_scratch_mounts() {
        let roots = default_temp_roots();
        assert!(roots.contains(&PathBuf::from("/tmp")));
        assert!(roots.contains(&PathBuf::from("/mnt/tmp")));
        #[cfg(target_os = "macos")]
        assert!(roots.contains(&PathBuf::from("/private/tmp")));
    }

    #[test]
    fn build_produces_a_ruleset_on_a_supported_kernel() {
        // Only meaningful where Landlock is actually available; elsewhere it must
        // report None, not panic. Either way this never restricts the test process.
        let sb = WriteSandbox::new(Path::new("/tmp"), &[], &default_temp_roots());
        match sb.build() {
            Ok(Some(_)) => assert!(landlock_available(), "built a ruleset but probe said no"),
            Ok(None) => assert!(!landlock_available(), "probe said yes but build was None"),
            Err(e) => panic!("ruleset build errored: {e}"),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_profile_canonicalizes_tmp_and_escapes_special_chars() {
        let sb = WriteSandbox::new(
            Path::new("/tmp/bsk-\"quoted\"\\dir"),
            &[],
            &[PathBuf::from("/tmp")],
        );
        let profile = sb.seatbelt_profile().unwrap();
        assert!(profile.contains("(deny file-write*)"));
        assert!(profile.contains("(subpath \"/private/tmp\")"));
        assert!(profile.contains("(subpath \"/private/tmp/bsk-\\\"quoted\\\"\\\\dir\")"));
        assert!(profile.contains("(literal \"/dev/null\")"));
        assert!(profile.contains("(subpath \"/dev/fd\")"));
        assert!(profile.contains("(regex #\"^/dev/ttys[0-9]+$\")"));
    }
}
