//! Landlock-based filesystem **write** confinement for the `shell` subprocess
//! (ROADMAP Slice 5j). Kernel-enforced: the agent may run any command, but a write
//! outside the allowed set fails at the `open()`/`write()` syscall — there is
//! nothing to route around (unlike the best-effort [`crate::authorize::shell_write_targets`]
//! parser, which an adaptive agent escapes via `~`, an interpreter, `sh -c`, …).
//!
//! Reads stay unrestricted (the whole filesystem is readable/executable) — berserker's
//! stance is "read anything, write locally". Only the `shell` child is confined (via a
//! `pre_exec` hook in Slice 5j-2); berserker's own writes (session DB, config, logs)
//! happen in the main process and are untouched.
//!
//! This module (Slice 5j-1) owns the availability probe and the ruleset *builder*;
//! the actual `restrict_self()` enforcement is wired into the shell tool in 5j-2.

use std::path::{Path, PathBuf};

use landlock::{
    ABI, Access, AccessFs, Ruleset, RulesetAttr, RulesetCreated, RulesetCreatedAttr, RulesetError,
    RulesetStatus, path_beneath_rules,
};

/// Request the newest ABI the crate knows; best-effort compatibility (the default)
/// degrades it to whatever the running kernel actually supports, so newer kernels
/// automatically gain newer protections (e.g. truncate-confinement on ≥ 6.2) while
/// an older kernel still enforces the core write rules.
const REQUESTED_ABI: ABI = ABI::V9;

/// Device / tty paths a normal shell needs to *write* to even when confined
/// (`> /dev/null`, interacting with the terminal, …). Missing ones are skipped at
/// build time, so this list is safe on any layout. Read-only device nodes
/// (`/dev/urandom`, …) need no entry — reads are already unrestricted.
const DEV_WRITABLE: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/tty",
    "/dev/pts",
    "/dev/ptmx",
];

/// Is kernel Landlock usable on the running system? Checks the active LSM list in
/// securityfs (`landlock` present ⇒ `landlock_restrict_self` will enforce). Fail-safe:
/// if securityfs is unreadable we report `false`, so callers fall back rather than
/// assume protection that isn't there.
pub fn landlock_available() -> bool {
    std::fs::read_to_string("/sys/kernel/security/lsm")
        .map(|lsm| lsm.split(',').any(|m| m.trim() == "landlock"))
        .unwrap_or(false)
}

/// The system temp dir(s) auto-allowed as writable scratch: the resolved
/// `$TMPDIR`/[`std::env::temp_dir`], plus literal `/tmp` and `/mnt/tmp` roots.
/// Missing roots are harmless: Landlock skips them while building the ruleset.
pub fn default_temp_roots() -> Vec<PathBuf> {
    let mut roots = vec![std::env::temp_dir()];
    for literal in ["/tmp", "/mnt/tmp"] {
        let root = PathBuf::from(literal);
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

/// Absolutize operator-declared `--allow-write` dirs against the workspace (relative
/// ones join the workspace; absolute ones pass through), so they are comparable to
/// the confinement roots.
pub fn resolve_allow_roots(workspace: &Path, allow_write: &[PathBuf]) -> Vec<PathBuf> {
    allow_write
        .iter()
        .map(|p| {
            if p.is_absolute() {
                p.clone()
            } else {
                workspace.join(p)
            }
        })
        .collect()
}

/// The write-confinement config for the `shell` subprocess: reads are unrestricted
/// (whole FS), writes limited to [`writable_paths`](Self::writable_paths). Pure to
/// construct and inspect; [`build`](Self::build) turns it into a kernel ruleset.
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
            if !writable.contains(&p) {
                writable.push(p);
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
    /// writable set — ready to enforce via `restrict_self()` (done in the shell
    /// subprocess in Slice 5j-2). `Ok(None)` when Landlock is unavailable (caller
    /// falls back). Missing writable paths are silently skipped (so a not-yet-created
    /// `--allow-write` dir is harmless). Does **not** restrict the current process.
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

    /// Build the ruleset **in the parent** (allocating here, not in the child) and
    /// return a [`Restrictor`] to enforce inside the shell child's `pre_exec` — where
    /// only the alloc-free `restrict_self` syscall runs, which is fork-safe in a
    /// multithreaded process. `Ok(None)` when Landlock is unavailable.
    pub fn restrictor(&self) -> Result<Option<Restrictor>, RulesetError> {
        Ok(self.build()?.map(Restrictor))
    }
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
        assert!(paths.contains(&PathBuf::from("/dev/pts")));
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
        assert_eq!(roots[0], PathBuf::from("/work/proj/out"));
        assert_eq!(roots[1], PathBuf::from("/abs/dir"));
    }

    #[test]
    fn default_temp_roots_include_local_scratch_mounts() {
        let roots = default_temp_roots();
        assert!(roots.contains(&PathBuf::from("/tmp")));
        assert!(roots.contains(&PathBuf::from("/mnt/tmp")));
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
}
