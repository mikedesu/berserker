//! SKILL.md skill discovery + runbook loading (pure/testable, like [`crate::memory`]).
//!
//! A *skill* is a folder containing a `SKILL.md`: YAML frontmatter (`name` + a
//! trigger-rich `description`) followed by a markdown **runbook** body. The runbook
//! tells the agent how to carry out a repeatable workflow, typically by running the
//! skill's own helper scripts (`python3 <dir>/scripts/<x>.py`) via the ordinary
//! `shell` tool. berserker drives the operator's existing `../skills/` set and
//! ARTEX-format skills **unchanged** — they are *prompt runbooks*, not code we
//! execute, so this module only (a) parses the frontmatter to build the
//! always-visible catalog and (b) loads a runbook body on demand (reveal-on-invoke,
//! see [`crate::tools::skill`]). Running the scripts is the `shell` tool's job; a
//! forced isolated interpreter would break their `sys.path`/env assumptions.
//!
//! Same defensive posture as `memory.rs` (planted files are untrusted): capped
//! reads (no `/dev/zero` blow-up), `from_utf8_lossy` (never assume UTF-8),
//! control-char sanitization, deterministic ordering, and a **fail-safe skip** of
//! any malformed skill — one bad `SKILL.md` never aborts discovery.

use std::io::Read;
use std::path::{Path, PathBuf};

/// Max bytes read from a `SKILL.md` (frontmatter + runbook). The house budget caps
/// a `SKILL.md` at 16 KiB (see the `skill-creation` skill); we match it.
pub const MAX_SKILL_BYTES: usize = 16 * 1024;

/// A discovered skill: its advertised identity plus where it lives on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillMeta {
    /// The skill name (frontmatter `name`), the handle the model invokes it by.
    pub name: String,
    /// The frontmatter `description` (carries the trigger phrases); shown in the
    /// catalog so the model knows when to reach for the skill.
    pub description: String,
    /// The skill's folder — its `scripts/` live here (absolute when resolvable).
    pub dir: PathBuf,
    /// Path to the `SKILL.md` runbook, loaded lazily on reveal.
    pub skill_md: PathBuf,
}

/// Discover skills under each dir in `dirs` by scanning `*/SKILL.md` and parsing the
/// `name` + `description` frontmatter.
///
/// Deterministic: within one dir, skills are ordered by folder name; dirs are kept
/// in the given order; duplicate names are dropped (**first occurrence wins**, so an
/// earlier `--skills-dir` takes precedence). A skill whose `SKILL.md` is missing,
/// unreadable, empty, or lacks a parseable `name` is **skipped** (fail-safe) — one
/// bad skill never aborts discovery.
pub fn discover(dirs: &[PathBuf]) -> Vec<SkillMeta> {
    let mut out: Vec<SkillMeta> = Vec::new();
    for dir in dirs {
        let entries = match std::fs::read_dir(dir) {
            Ok(rd) => rd,
            // An absent/unreadable configured dir is not fatal: skip it.
            Err(_) => continue,
        };
        let mut subdirs: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        // Deterministic order (sort by path; same parent ⇒ by folder name).
        subdirs.sort();
        for sub in subdirs {
            if let Some(meta) = load_meta(&sub) {
                // Dedupe by name across all dirs, keeping the first occurrence.
                if !out.iter().any(|e| e.name == meta.name) {
                    out.push(meta);
                }
            }
        }
    }
    out
}

/// Load a skill's runbook body: read its `SKILL.md`, strip the YAML frontmatter,
/// cap + sanitize. `Ok(None)` only when the file is absent/unreadable/empty; an
/// otherwise frontmatter-only file yields `Ok(Some(""))`.
pub fn load_body(skill_md: &Path) -> std::io::Result<Option<String>> {
    let Some(text) = read_capped(skill_md, MAX_SKILL_BYTES)? else {
        return Ok(None);
    };
    Ok(Some(strip_frontmatter(&text).trim().to_string()))
}

/// Read + parse one skill folder's `SKILL.md` into a [`SkillMeta`]. `None` (skipped)
/// when the file is absent/unreadable/empty or has no parseable `name`.
fn load_meta(dir: &Path) -> Option<SkillMeta> {
    let skill_md = dir.join("SKILL.md");
    let text = read_capped(&skill_md, MAX_SKILL_BYTES).ok()??;
    let fm = parse_frontmatter(&text)?;
    // Absolute dir so the runbook's `python3 <dir>/scripts/x.py` resolves from any
    // working directory; fall back to the raw path if canonicalization fails.
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let skill_md = dir.join("SKILL.md");
    Some(SkillMeta {
        name: fm.name,
        description: fm.description,
        dir,
        skill_md,
    })
}

/// Read at most `max` bytes from `path`, decode lossily, strip control chars (but
/// keep `\n`/`\t`), and trim. `None` for an absent or (after cleaning) empty file.
fn read_capped(path: &Path, max: usize) -> std::io::Result<Option<String>> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut buf = Vec::new();
    file.take(max as u64).read_to_end(&mut buf)?;
    // Never assume valid UTF-8 (a planted file may not be); lossy-decode, then strip
    // control chars so a file cannot smuggle terminal/ANSI sequences into the prompt
    // (the same defense as ingested tool output). Newlines/tabs are preserved, so
    // the markdown body keeps its structure and the frontmatter stays line-parseable.
    let text = crate::prompt::sanitize_tool_output(&String::from_utf8_lossy(&buf));
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(text.to_string()))
}

/// Parsed frontmatter fields we care about.
struct Frontmatter {
    name: String,
    description: String,
}

/// Split a `SKILL.md` into `(yaml_frontmatter, body)`. `None` when there is no
/// well-formed `---` … `---` block at the top. Tolerates a leading BOM / blank lines.
fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let text = text.trim_start_matches(['\n', '\r', ' ', '\t']);
    let rest = after_opening_fence(text)?;
    // The first bare `---` line after the opening fence closes the block (a markdown
    // thematic-break `---` can only appear later, in the body).
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        if is_fence(line) {
            return Some((&rest[..offset], &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

/// If `s` begins with a line that is exactly `---`, return the remainder after it.
fn after_opening_fence(s: &str) -> Option<&str> {
    let (first, rest) = s.split_once('\n').unwrap_or((s, ""));
    if is_fence(first) { Some(rest) } else { None }
}

/// A YAML frontmatter fence line: `---` (tolerating surrounding whitespace / CRLF).
fn is_fence(line: &str) -> bool {
    line.trim() == "---"
}

/// Parse the `name` + `description` from a `SKILL.md`'s frontmatter. A tiny,
/// purpose-built YAML subset: top-level `key: value` lines, where a value may be an
/// inline scalar (optionally quoted) or a block scalar (`>`/`>-` folded, `|`/`|-`
/// literal) continued on more-indented lines. Unknown keys are skipped (their block
/// scalars consumed, so they can't corrupt the next key). `None` when there is no
/// frontmatter or no non-empty `name` (⇒ the skill is skipped).
fn parse_frontmatter(text: &str) -> Option<Frontmatter> {
    let (yaml, _body) = split_frontmatter(text)?;
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;

    let lines: Vec<&str> = yaml.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        // Only top-level keys: a non-blank line at column 0.
        if line.is_empty() || line.starts_with(' ') || line.starts_with('\t') {
            i += 1;
            continue;
        }
        let Some((key, raw)) = line.split_once(':') else {
            i += 1;
            continue;
        };
        let key = key.trim();
        let val = raw.trim();
        if is_block_scalar(val) {
            let fold = val.starts_with('>');
            let mut collected: Vec<String> = Vec::new();
            i += 1;
            while i < lines.len() {
                let l = lines[i];
                if l.trim().is_empty() {
                    collected.push(String::new());
                    i += 1;
                } else if l.starts_with(' ') || l.starts_with('\t') {
                    collected.push(l.trim().to_string());
                    i += 1;
                } else {
                    break; // dedent ⇒ end of this block scalar
                }
            }
            store_kv(
                key,
                join_block(&collected, fold),
                &mut name,
                &mut description,
            );
            // `i` already points past the block; don't advance again.
        } else {
            store_kv(key, unquote(val).to_string(), &mut name, &mut description);
            i += 1;
        }
    }

    let name = name.unwrap_or_default().trim().to_string();
    if name.is_empty() {
        return None;
    }
    Some(Frontmatter {
        name,
        description: description.unwrap_or_default().trim().to_string(),
    })
}

/// Is `val` a YAML block-scalar header (`>`, `>-`, `|`, `|-`, …)?
fn is_block_scalar(val: &str) -> bool {
    val.starts_with('>') || val.starts_with('|')
}

/// Join a block scalar's lines: folded (`>`) collapses non-blank lines with spaces
/// (blank lines dropped — our descriptions are one paragraph); literal (`|`) keeps
/// the line breaks.
fn join_block(lines: &[String], fold: bool) -> String {
    if fold {
        lines
            .iter()
            .filter(|l| !l.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        lines.join("\n").trim_end().to_string()
    }
}

/// Strip surrounding single/double quotes from an inline scalar.
fn unquote(s: &str) -> &str {
    let s = s.trim();
    let bytes = s.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn store_kv(key: &str, value: String, name: &mut Option<String>, description: &mut Option<String>) {
    match key {
        "name" => *name = Some(value),
        "description" => *description = Some(value),
        _ => {} // unknown keys ignored (their values already consumed above)
    }
}

/// Return the body of a `SKILL.md` (everything after the frontmatter). When there is
/// no well-formed frontmatter, the whole text is returned (defensive).
fn strip_frontmatter(text: &str) -> &str {
    match split_frontmatter(text) {
        Some((_, body)) => body,
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmproot() -> PathBuf {
        let p = std::env::temp_dir().join(format!("bsk-skills-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    /// Create `<root>/<folder>/SKILL.md` with `contents`; return the skill folder.
    fn write_skill(root: &Path, folder: &str, contents: &str) -> PathBuf {
        let dir = root.join(folder);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), contents).unwrap();
        dir
    }

    const FOLDED: &str = "---\nname: continuous-hunt\ndescription: >-\n  Hunt AUTONOMOUSLY until there\n  are reports. Use when the operator says \"hunt\", \"keep hunting\".\n---\n\n# continuous-hunt\n\nEntrypoint: `scripts/hunt_state.py resume`, then loop.\n";

    const INLINE: &str = "---\nname: go-deeper\ndescription: Go deeper on a lead before quitting it.\n---\n\n# go-deeper\n\nBody here.\n";

    #[test]
    fn parses_folded_block_description() {
        let fm = parse_frontmatter(FOLDED).unwrap();
        assert_eq!(fm.name, "continuous-hunt");
        // Folded ⇒ one line, no interior newlines.
        assert!(!fm.description.contains('\n'));
        assert!(
            fm.description
                .starts_with("Hunt AUTONOMOUSLY until there are reports.")
        );
        assert!(fm.description.contains("\"keep hunting\""));
    }

    #[test]
    fn parses_inline_scalar_description() {
        let fm = parse_frontmatter(INLINE).unwrap();
        assert_eq!(fm.name, "go-deeper");
        assert_eq!(fm.description, "Go deeper on a lead before quitting it.");
    }

    #[test]
    fn parses_quoted_and_literal_and_ignores_unknown_keys() {
        let md = "---\nname: \"quoted-name\"\nversion: 2\ndescription: |\n  line one\n  line two\n---\nbody\n";
        let fm = parse_frontmatter(md).unwrap();
        assert_eq!(fm.name, "quoted-name"); // quotes stripped
        assert_eq!(fm.description, "line one\nline two"); // literal keeps newline
    }

    #[test]
    fn no_frontmatter_is_none() {
        assert!(parse_frontmatter("# just a heading\n\nno frontmatter\n").is_none());
        assert!(parse_frontmatter("").is_none());
    }

    #[test]
    fn missing_name_is_none() {
        assert!(parse_frontmatter("---\ndescription: has no name\n---\nbody\n").is_none());
    }

    #[test]
    fn strip_frontmatter_returns_body_only() {
        let body = strip_frontmatter(FOLDED);
        assert!(body.contains("# continuous-hunt"));
        assert!(!body.contains("description:"));
        assert!(!body.contains("---"));
    }

    #[test]
    fn discover_lists_sorted_deduped_skills() {
        let root = tmproot();
        write_skill(&root, "z-hunt", FOLDED);
        write_skill(&root, "a-deeper", INLINE);
        // A second folder re-declaring an existing name is dropped (first wins).
        write_skill(
            &root,
            "dup",
            "---\nname: go-deeper\ndescription: a duplicate\n---\nbody\n",
        );
        // A malformed skill is skipped, not fatal.
        write_skill(&root, "broken", "no frontmatter here\n");
        // A folder with no SKILL.md is ignored.
        fs::create_dir_all(root.join("empty-folder")).unwrap();

        let found = discover(std::slice::from_ref(&root));
        let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
        // Sorted by folder name: a-deeper (go-deeper) before z-hunt (continuous-hunt);
        // the duplicate go-deeper and the broken skill are gone.
        assert_eq!(names, vec!["go-deeper", "continuous-hunt"]);
        assert_eq!(found.iter().filter(|s| s.name == "go-deeper").count(), 1);
    }

    #[test]
    fn discover_skips_absent_dir() {
        let root = tmproot();
        assert!(discover(&[root.join("does-not-exist")]).is_empty());
    }

    #[test]
    fn discover_canonicalizes_dir_and_points_at_skill_md() {
        let root = tmproot();
        let dir = write_skill(&root, "go-deeper", INLINE);
        let found = discover(std::slice::from_ref(&root));
        assert_eq!(found.len(), 1);
        let m = &found[0];
        assert!(m.dir.is_absolute());
        assert_eq!(m.dir, std::fs::canonicalize(&dir).unwrap());
        assert_eq!(m.skill_md, m.dir.join("SKILL.md"));
    }

    #[test]
    fn load_body_strips_frontmatter_and_sanitizes() {
        let root = tmproot();
        let dir = write_skill(
            &root,
            "x",
            "---\nname: x\ndescription: d\n---\n\n# Runbook\x07\n\nStep one.\n",
        );
        let body = load_body(&dir.join("SKILL.md")).unwrap().unwrap();
        assert!(body.starts_with("# Runbook"));
        assert!(body.contains("Step one."));
        assert!(!body.contains('\x07')); // control char stripped
        assert!(!body.contains("description:")); // frontmatter gone
    }

    #[test]
    fn load_body_absent_is_none() {
        let root = tmproot();
        assert!(load_body(&root.join("nope/SKILL.md")).unwrap().is_none());
    }

    #[test]
    fn read_capped_truncates_at_limit() {
        let root = tmproot();
        let path = root.join("big.md");
        fs::write(&path, "y".repeat(MAX_SKILL_BYTES + 5000)).unwrap();
        let text = read_capped(&path, MAX_SKILL_BYTES).unwrap().unwrap();
        assert!(text.len() <= MAX_SKILL_BYTES);
    }
}
