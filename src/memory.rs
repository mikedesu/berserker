//! File-based prompt layers: the editable body (`BERSERKER.md`) and the
//! persistent memory notes (`memory/*.md`).
//!
//! Both are plain files under the operator's config dir, read **fresh each run**
//! and injected into the system prompt between the editable body and the
//! code-owned safety tails (see [`crate::prompt::SystemPrompt`]). Reading per-run
//! (not per-turn) picks up edits between runs while keeping the request's cached
//! prefix stable within a run (DeepSeek context cache). This follows the
//! CLAUDE.md / AGENTS.md convention other agents use (studied in Codex and Goose:
//! Goose re-reads hints live, Codex caches with invalidation — we take the simpler
//! per-run granularity), with their shared defensive lessons baked in: capped
//! reads (no `/dev/zero` blow-up), `from_utf8_lossy` (never assume UTF-8),
//! control-char sanitization, and byte budgets so a huge file cannot crowd the
//! safety tails or waste the window.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Max bytes read from `BERSERKER.md` (the editable body). Beyond this it is
/// truncated and a warning is surfaced. (Codex caps discovered docs at 32 KiB.)
pub const MAX_BODY_BYTES: usize = 32 * 1024;
/// Max bytes read from a single `memory/*.md` file.
pub const MAX_MEMORY_FILE_BYTES: usize = 16 * 1024;
/// Max total bytes of the concatenated memory layer.
pub const MAX_MEMORY_TOTAL_BYTES: usize = 64 * 1024;

/// A loaded prompt layer and whether it was truncated to fit its byte budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    pub text: String,
    pub truncated: bool,
}

/// berserker's config directory: `$BERSERKER_CONFIG_DIR` if set, else the XDG
/// config dir (`~/.config/berserker`). Matches [`crate::config`]'s base dir.
pub fn config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("BERSERKER_CONFIG_DIR") {
        return Some(PathBuf::from(dir));
    }
    directories::ProjectDirs::from("", "evildojo", "berserker")
        .map(|d| d.config_dir().to_path_buf())
}

/// Path to the editable system-prompt body file (`<config>/BERSERKER.md`).
pub fn body_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("BERSERKER.md"))
}

/// The persistent-memory directory: `$BERSERKER_MEMORY_DIR` if set, else
/// `<config>/memory`.
pub fn memory_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("BERSERKER_MEMORY_DIR") {
        return Some(PathBuf::from(dir));
    }
    config_dir().map(|d| d.join("memory"))
}

/// Load the editable body from `path`, capped at [`MAX_BODY_BYTES`]. `None` when
/// the file is absent or empty (the caller falls back to the default body).
pub fn load_body(path: &Path) -> std::io::Result<Option<Loaded>> {
    read_capped(path, MAX_BODY_BYTES)
}

/// Load and concatenate the persistent-memory layer from `dir`: every `*.md`
/// file, sorted by name, each labelled with its filename, each capped at
/// [`MAX_MEMORY_FILE_BYTES`] and the whole capped at [`MAX_MEMORY_TOTAL_BYTES`].
/// `None` when the directory is absent or holds no non-empty memory.
pub fn load_memory(dir: &Path) -> std::io::Result<Option<Loaded>> {
    let mut files: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|x| x.to_str()) == Some("md"))
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    // Deterministic order so the cached prefix is stable across runs.
    files.sort();

    let mut sections: Vec<String> = Vec::new();
    let mut total = 0usize;
    let mut truncated = false;
    for path in files {
        if total >= MAX_MEMORY_TOTAL_BYTES {
            truncated = true;
            break;
        }
        let cap = MAX_MEMORY_FILE_BYTES.min(MAX_MEMORY_TOTAL_BYTES - total);
        if let Some(loaded) = read_capped(&path, cap)? {
            truncated |= loaded.truncated;
            total += loaded.text.len();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("memory");
            sections.push(format!("### {name}\n{}", loaded.text));
        }
    }
    if sections.is_empty() {
        return Ok(None);
    }
    Ok(Some(Loaded {
        text: sections.join("\n\n"),
        truncated,
    }))
}

/// Standard project-context filenames, read from the working directory in this order:
/// `BERSERKER.md` is ours, `AGENTS.md` the cross-tool convention, `CLAUDE.md` Claude
/// Code's.
pub const PROJECT_FILES: &[&str] = &["BERSERKER.md", "AGENTS.md", "CLAUDE.md"];

/// Byte budget for the whole combined project-context layer.
pub const MAX_PROJECT_TOTAL_BYTES: usize = 64 * 1024;

/// A loaded project-context layer: the concatenated, filename-labeled bodies, the names
/// actually read (for the operator surface), and whether anything was truncated.
#[derive(Debug, Clone)]
pub struct ProjectContext {
    pub text: String,
    pub files: Vec<String>,
    pub truncated: bool,
}

/// Load project-context files from `dir` **only** — no ancestor/git-root walk, so there
/// is never a traversal above the working directory. Reads each of [`PROJECT_FILES`]
/// that is present and non-empty, in that order, through the same hardened path as the
/// memory layer (byte cap, `from_utf8_lossy`, control-char strip): per file
/// [`MAX_MEMORY_FILE_BYTES`], whole layer [`MAX_PROJECT_TOTAL_BYTES`]. `None` when none
/// are present. These files may be **attacker-authored** (a target's cloned repo), so
/// the caller frames them as DATA (see `prompt::PROJECT_CONTEXT_HEADER`).
///
/// `exclude` lists paths already injected elsewhere (the config-folder body); a cwd file
/// that resolves (canonicalized) to one of them is skipped, so running berserker from
/// its own config dir doesn't inject `BERSERKER.md` twice. Project filenames that
/// resolve to the same canonical target are also loaded only once; the first name in
/// [`PROJECT_FILES`] wins (for example, `AGENTS.md -> CLAUDE.md` is labelled and loaded
/// only as `AGENTS.md`).
pub fn load_project_context(
    dir: &Path,
    exclude: &[PathBuf],
) -> std::io::Result<Option<ProjectContext>> {
    let mut seen: HashSet<PathBuf> = exclude
        .iter()
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    let mut sections: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut total = 0usize;
    let mut truncated = false;
    for name in PROJECT_FILES {
        if total >= MAX_PROJECT_TOTAL_BYTES {
            truncated = true;
            break;
        }
        let path = dir.join(name);
        // Canonical targets already injected as the body or reached through an
        // earlier project filename are the same prompt source, even when one name
        // is a symlink. First name wins in PROJECT_FILES order.
        if path
            .canonicalize()
            .is_ok_and(|canonical| !seen.insert(canonical))
        {
            continue;
        }
        let cap = MAX_MEMORY_FILE_BYTES.min(MAX_PROJECT_TOTAL_BYTES - total);
        if let Some(loaded) = read_capped(&path, cap)? {
            truncated |= loaded.truncated;
            total += loaded.text.len();
            sections.push(format!("### {name}\n{}", loaded.text));
            files.push((*name).to_string());
        }
    }
    if sections.is_empty() {
        return Ok(None);
    }
    Ok(Some(ProjectContext {
        text: sections.join("\n\n"),
        files,
        truncated,
    }))
}

/// Read at most `max` bytes from `path`, decode lossily, strip control chars, and
/// trim. `None` for an absent or (after cleaning) empty file. `truncated` is true
/// when the file held more than `max` bytes.
fn read_capped(path: &Path, max: usize) -> std::io::Result<Option<Loaded>> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    // Read one extra byte so we can tell "exactly at the cap" from "over it".
    let mut buf = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut buf)?;
    let truncated = buf.len() > max;
    if truncated {
        buf.truncate(max);
    }
    // Never assume valid UTF-8 (a planted file may not be); lossy-decode, then
    // strip control chars so a file cannot smuggle terminal/ANSI sequences into
    // the prompt (same defense as ingested tool output).
    let text = crate::prompt::sanitize_tool_output(&String::from_utf8_lossy(&buf));
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(Loaded {
        text: text.to_string(),
        truncated,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmpdir() -> PathBuf {
        let p = std::env::temp_dir().join(format!("bsk-mem-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn load_body_absent_is_none() {
        let dir = tmpdir();
        assert!(load_body(&dir.join("BERSERKER.md")).unwrap().is_none());
    }

    #[test]
    fn load_body_reads_and_sanitizes() {
        let dir = tmpdir();
        let path = dir.join("BERSERKER.md");
        fs::write(&path, "  be terse\x07 and verify\n").unwrap();
        let loaded = load_body(&path).unwrap().unwrap();
        assert_eq!(loaded.text, "be terse and verify");
        assert!(!loaded.truncated);
    }

    #[test]
    fn load_body_truncates_over_cap() {
        let dir = tmpdir();
        let path = dir.join("BERSERKER.md");
        fs::write(&path, "x".repeat(MAX_BODY_BYTES + 100)).unwrap();
        let loaded = load_body(&path).unwrap().unwrap();
        assert!(loaded.truncated);
        assert!(loaded.text.len() <= MAX_BODY_BYTES);
    }

    #[test]
    fn load_memory_absent_dir_is_none() {
        let dir = tmpdir();
        assert!(load_memory(&dir.join("nope")).unwrap().is_none());
    }

    #[test]
    fn load_memory_empty_dir_is_none() {
        let dir = tmpdir();
        assert!(load_memory(&dir).unwrap().is_none());
    }

    #[test]
    fn load_memory_concatenates_sorted_md_only() {
        let dir = tmpdir();
        fs::write(dir.join("b-scope.md"), "scope is *.example.com").unwrap();
        fs::write(dir.join("a-handle.md"), "handle is evildojo").unwrap();
        fs::write(dir.join("ignore.txt"), "not markdown").unwrap();
        let loaded = load_memory(&dir).unwrap().unwrap();
        // Sorted by filename: a-handle before b-scope; the .txt is excluded.
        let a = loaded.text.find("handle is evildojo").unwrap();
        let b = loaded.text.find("scope is *.example.com").unwrap();
        assert!(a < b);
        assert!(!loaded.text.contains("not markdown"));
        // Each file is labelled with its name for provenance.
        assert!(loaded.text.contains("### a-handle.md"));
        assert!(loaded.text.contains("### b-scope.md"));
    }

    #[test]
    fn load_memory_respects_total_cap() {
        let dir = tmpdir();
        // Three files each near the per-file cap exceed the total cap.
        for i in 0..6 {
            fs::write(
                dir.join(format!("f{i}.md")),
                "y".repeat(MAX_MEMORY_FILE_BYTES),
            )
            .unwrap();
        }
        let loaded = load_memory(&dir).unwrap().unwrap();
        assert!(loaded.truncated);
        assert!(loaded.text.len() <= MAX_MEMORY_TOTAL_BYTES + 256); // + section headers
    }

    #[test]
    fn project_context_reads_known_files_in_order_and_skips_others() {
        let dir = tmpdir();
        // Filesystem order is CLAUDE then BERSERKER; PROJECT_FILES order must win.
        fs::write(dir.join("CLAUDE.md"), "claude says hi").unwrap();
        fs::write(dir.join("BERSERKER.md"), "berserker says hi").unwrap();
        fs::write(dir.join("README.md"), "not a context file").unwrap();
        let pc = load_project_context(&dir, &[]).unwrap().unwrap();
        // BERSERKER.md first, CLAUDE.md second; AGENTS.md absent (skipped); README ignored.
        assert_eq!(
            pc.files,
            vec!["BERSERKER.md".to_string(), "CLAUDE.md".to_string()]
        );
        let b = pc.text.find("### BERSERKER.md").unwrap();
        let c = pc.text.find("### CLAUDE.md").unwrap();
        assert!(b < c, "PROJECT_FILES order, not filesystem order");
        assert!(pc.text.contains("berserker says hi") && pc.text.contains("claude says hi"));
        assert!(!pc.text.contains("not a context file"));
        assert!(!pc.truncated);
    }

    #[test]
    fn project_context_none_when_no_known_files() {
        let dir = tmpdir();
        fs::write(dir.join("README.md"), "ignored").unwrap();
        assert!(load_project_context(&dir, &[]).unwrap().is_none());
    }

    #[test]
    fn project_context_truncates_an_oversized_file() {
        let dir = tmpdir();
        fs::write(
            dir.join("AGENTS.md"),
            "x".repeat(MAX_MEMORY_FILE_BYTES + 100),
        )
        .unwrap();
        let pc = load_project_context(&dir, &[]).unwrap().unwrap();
        assert!(pc.truncated);
        assert_eq!(pc.files, vec!["AGENTS.md".to_string()]);
    }

    #[test]
    fn project_context_skips_an_excluded_body_file() {
        let dir = tmpdir();
        let body = dir.join("BERSERKER.md");
        fs::write(&body, "i am the body").unwrap();
        fs::write(dir.join("AGENTS.md"), "i am agents").unwrap();
        // Excluding the BERSERKER.md path (the config-folder body, when cwd == config
        // dir) skips it here so it isn't injected twice; AGENTS.md still loads.
        let pc = load_project_context(&dir, &[body]).unwrap().unwrap();
        assert_eq!(pc.files, vec!["AGENTS.md".to_string()]);
        assert!(!pc.text.contains("i am the body"));
        assert!(pc.text.contains("i am agents"));
    }

    #[cfg(unix)]
    #[test]
    fn project_context_loads_a_symlinked_alias_only_once() {
        use std::os::unix::fs::symlink;

        let dir = tmpdir();
        fs::write(dir.join("CLAUDE.md"), "one shared instruction file").unwrap();
        symlink("CLAUDE.md", dir.join("AGENTS.md")).unwrap();

        let pc = load_project_context(&dir, &[]).unwrap().unwrap();
        // AGENTS.md precedes CLAUDE.md in PROJECT_FILES, so that label wins while
        // the canonical target's bytes enter the prompt exactly once.
        assert_eq!(pc.files, vec!["AGENTS.md".to_string()]);
        assert!(pc.text.contains("### AGENTS.md"));
        assert!(!pc.text.contains("### CLAUDE.md"));
        assert_eq!(pc.text.matches("one shared instruction file").count(), 1);
    }

    #[test]
    fn project_context_keeps_distinct_files_with_identical_contents() {
        let dir = tmpdir();
        fs::write(dir.join("AGENTS.md"), "same bytes, separate sources").unwrap();
        fs::write(dir.join("CLAUDE.md"), "same bytes, separate sources").unwrap();

        let pc = load_project_context(&dir, &[]).unwrap().unwrap();
        assert_eq!(
            pc.files,
            vec!["AGENTS.md".to_string(), "CLAUDE.md".to_string()]
        );
        assert_eq!(pc.text.matches("same bytes, separate sources").count(), 2);
    }
}
