//! `edit_file` — replace a span of a file, tolerating whitespace drift.
//!
//! Matching tiers (after opencode), tried in order on an LF-normalized view:
//! exact substring; then line-trimmed (ignore each line's leading/trailing
//! whitespace); then block-anchor (match a 3+-line target by its first and last
//! lines, ignoring the middle). Exactly one match must result, or it is an error
//! (0 = not found, >1 = ambiguous) unless `replace_all`. A CRLF file is matched
//! on its LF view and rewritten preserving CRLF.

use async_trait::async_trait;
use serde::Deserialize;

use super::{Tool, ToolCtx, ToolError};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum EditError {
    #[error("old_string not found in the file")]
    NotFound,
    #[error("old_string is ambiguous: {0} matches — add surrounding context or pass replace_all")]
    Ambiguous(usize),
    #[error("old_string and new_string are identical")]
    NoChange,
}

/// Apply an edit to `content`, returning the new content. Pure and testable.
pub fn apply_edit(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<String, EditError> {
    if old == new {
        return Err(EditError::NoChange);
    }
    let is_crlf = content.contains("\r\n");
    let lf = content.replace("\r\n", "\n");
    let old_lf = old.replace("\r\n", "\n");
    let new_lf = new.replace("\r\n", "\n");

    // Try exact, then line-trimmed, then block-anchor; only a NotFound falls
    // through (Ambiguous / NoChange short-circuit).
    let replaced = match replace_exact(&lf, &old_lf, &new_lf, replace_all) {
        Err(EditError::NotFound) => {
            match replace_line_trimmed(&lf, &old_lf, &new_lf, replace_all) {
                Err(EditError::NotFound) => {
                    replace_block_anchor(&lf, &old_lf, &new_lf, replace_all)?
                }
                other => other?,
            }
        }
        other => other?,
    };

    Ok(if is_crlf {
        replaced.replace('\n', "\r\n")
    } else {
        replaced
    })
}

fn replace_exact(lf: &str, old: &str, new: &str, replace_all: bool) -> Result<String, EditError> {
    if old.is_empty() {
        return Err(EditError::NotFound);
    }
    match lf.matches(old).count() {
        0 => Err(EditError::NotFound),
        1 => Ok(lf.replacen(old, new, 1)),
        _ if replace_all => Ok(lf.replace(old, new)),
        n => Err(EditError::Ambiguous(n)),
    }
}

fn replace_line_trimmed(
    lf: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<String, EditError> {
    let file_lines: Vec<&str> = lf.split('\n').collect();
    let old_lines: Vec<&str> = old.split('\n').collect();
    let starts = window_matches(&file_lines, old_lines.len(), |window| {
        window
            .iter()
            .zip(&old_lines)
            .all(|(f, o)| f.trim() == o.trim())
    });
    resolve_matches(&file_lines, &old_lines, new, starts, replace_all)
}

fn replace_block_anchor(
    lf: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<String, EditError> {
    let old_lines: Vec<&str> = old.split('\n').collect();
    if old_lines.len() < 3 {
        return Err(EditError::NotFound);
    }
    let first = old_lines.first().unwrap().trim();
    let last = old_lines.last().unwrap().trim();
    let file_lines: Vec<&str> = lf.split('\n').collect();
    let starts = window_matches(&file_lines, old_lines.len(), |window| {
        window.first().unwrap().trim() == first && window.last().unwrap().trim() == last
    });
    resolve_matches(&file_lines, &old_lines, new, starts, replace_all)
}

/// Start indices of every `n`-line window satisfying `pred`.
fn window_matches(file_lines: &[&str], n: usize, pred: impl Fn(&[&str]) -> bool) -> Vec<usize> {
    if n == 0 || n > file_lines.len() {
        return Vec::new();
    }
    (0..=file_lines.len() - n)
        .filter(|&i| pred(&file_lines[i..i + n]))
        .collect()
}

/// Turn a set of line-window matches into the edited string (or an error).
fn resolve_matches(
    file_lines: &[&str],
    old_lines: &[&str],
    new: &str,
    starts: Vec<usize>,
    replace_all: bool,
) -> Result<String, EditError> {
    if starts.is_empty() {
        return Err(EditError::NotFound);
    }
    if !replace_all && starts.len() > 1 {
        return Err(EditError::Ambiguous(starts.len()));
    }
    let use_starts = if replace_all { starts } else { vec![starts[0]] };
    Ok(splice_lines(file_lines, &use_starts, old_lines.len(), new))
}

/// Replace each `n`-line block starting at a match with `new`'s lines, keeping
/// everything else (and the surrounding newlines) intact.
fn splice_lines(file_lines: &[&str], match_starts: &[usize], n: usize, new: &str) -> String {
    let new_lines: Vec<&str> = new.split('\n').collect();
    let starts: std::collections::BTreeSet<usize> = match_starts.iter().copied().collect();
    let mut out: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < file_lines.len() {
        if starts.contains(&i) {
            out.extend_from_slice(&new_lines);
            i += n;
        } else {
            out.push(file_lines[i]);
            i += 1;
        }
    }
    out.join("\n")
}

pub struct EditFileTool;

#[derive(Deserialize)]
struct EditArgs {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

#[async_trait]
impl Tool for EditFileTool {
    fn name(&self) -> &str {
        "edit_file"
    }
    fn description(&self) -> &str {
        "Replace old_string with new_string in a file. old_string must uniquely \
         identify the span (include surrounding context); whitespace differences \
         are tolerated. Set replace_all to replace every occurrence."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path (absolute, or relative to the workspace)."},
                "old_string": {"type": "string", "description": "Text to find, with enough context to be unique."},
                "new_string": {"type": "string", "description": "Replacement text."},
                "replace_all": {"type": "boolean", "description": "Replace all occurrences instead of requiring a unique match."}
            },
            "required": ["path", "old_string", "new_string"],
            "additionalProperties": false
        })
    }
    async fn execute(&self, args: serde_json::Value, ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: EditArgs =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let path = super::files::resolve(&ctx.workdir, &args.path);
        let content = tokio::fs::read_to_string(&path)
            .await
            .map_err(|e| ToolError::Exec(format!("read {}: {e}", path.display())))?;
        let updated = apply_edit(
            &content,
            &args.old_string,
            &args.new_string,
            args.replace_all,
        )
        .map_err(|e| ToolError::Exec(e.to_string()))?;
        tokio::fs::write(&path, &updated)
            .await
            .map_err(|e| ToolError::Exec(format!("write {}: {e}", path.display())))?;
        Ok(format!("edited {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::{EditError, apply_edit};

    #[test]
    fn exact_single_replace() {
        assert_eq!(
            apply_edit("let x = 1;", "1", "2", false).unwrap(),
            "let x = 2;"
        );
    }

    #[test]
    fn exact_ambiguous_without_replace_all() {
        assert_eq!(
            apply_edit("a a", "a", "b", false),
            Err(EditError::Ambiguous(2))
        );
    }

    #[test]
    fn exact_replace_all() {
        assert_eq!(apply_edit("a a a", "a", "b", true).unwrap(), "b b b");
    }

    #[test]
    fn not_found() {
        assert_eq!(
            apply_edit("hello", "zzz", "q", false),
            Err(EditError::NotFound)
        );
    }

    #[test]
    fn identical_is_no_change() {
        assert_eq!(apply_edit("x", "x", "x", false), Err(EditError::NoChange));
    }

    #[test]
    fn line_trimmed_tolerates_whitespace() {
        // old_string carries stray leading/trailing spaces that never appear
        // contiguously in the file, so only the line-trimmed tier can match.
        let got = apply_edit(
            "fn f() {\n    deep();\n}",
            "  deep();  ",
            "    shallow();",
            false,
        )
        .unwrap();
        assert_eq!(got, "fn f() {\n    shallow();\n}");
    }

    #[test]
    fn crlf_is_preserved() {
        let got = apply_edit("a\r\nb\r\nc", "b", "B", false).unwrap();
        assert_eq!(got, "a\r\nB\r\nc");
    }

    #[test]
    fn block_anchor_matches_by_first_and_last_line() {
        let file = "start\n  mid\nend\nkeep";
        let old = "start\nplaceholder\nend";
        let new = "start\nNEW\nend";
        let got = apply_edit(file, old, new, false).unwrap();
        assert_eq!(got, "start\nNEW\nend\nkeep");
    }
}
