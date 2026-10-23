//! Terminal styling for the CLI activity view — a seed of the Phase 6 theme.
//!
//! **Shape-first:** every status carries a distinct glyph (and, for failures, a
//! word), so the output is unambiguous in monochrome — or to a colorblind
//! operator — with color only a redundant reinforcement. Render code names a
//! [`Role`], never a raw escape code, so Phase 6 can swap the palette (including
//! colorblind-friendly ones) in from `theme.toml` without touching call sites.

/// A semantic style role for one piece of activity output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    ToolCall,
    Ok,
    Error,
    Blocked,
    Prompt,
    Dim,
    /// Token-usage / cost accounting line (`[tokens] …`).
    Usage,
}

impl Role {
    /// The color-independent primary signal.
    pub fn glyph(self) -> &'static str {
        match self {
            Role::ToolCall => "↳",
            Role::Ok => "✓",
            Role::Error => "💀",
            Role::Blocked => "⛔",
            Role::Prompt => "⚠",
            Role::Dim => "·",
            // Not rendered (the usage line uses `paint`, which omits the glyph);
            // defined so the role is complete and its glyph stays distinct.
            Role::Usage => "Σ",
        }
    }

    /// Default evildojo palette as SGR parameters. Swappable in Phase 6; the
    /// glyph above carries the meaning when color is off or indistinguishable.
    fn sgr(self) -> &'static str {
        match self {
            Role::ToolCall => "36",  // cyan
            Role::Ok => "32",        // green
            Role::Error => "31",     // red
            Role::Blocked => "1;31", // bold red
            Role::Prompt => "1;33",  // bold yellow
            Role::Dim => "2",        // dim
            Role::Usage => "35",     // magenta
        }
    }
}

/// Color `text` for `role` when `color` is true; otherwise return it unchanged.
/// No glyph is added (use for inline labels).
pub fn paint(role: Role, text: &str, color: bool) -> String {
    if color {
        format!("\x1b[{}m{text}\x1b[0m", role.sgr())
    } else {
        text.to_string()
    }
}

/// A full activity line: the role's glyph, a space, then `body`, colored as a
/// whole when `color` is true. The glyph is always present (shape-first).
pub fn line(role: Role, body: &str, color: bool) -> String {
    let glyph = role.glyph();
    if color {
        format!("\x1b[{}m{glyph} {body}\x1b[0m", role.sgr())
    } else {
        format!("{glyph} {body}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monochrome_keeps_glyph_and_adds_no_escapes() {
        let s = line(Role::Error, "shell failed", false);
        assert!(s.starts_with('💀'));
        assert!(!s.contains('\x1b'));
    }

    #[test]
    fn color_wraps_body_in_escapes() {
        let s = line(Role::Ok, "done", true);
        assert!(s.contains("\x1b[32m"));
        assert!(s.ends_with("\x1b[0m"));
        assert!(s.contains('✓'));
    }

    #[test]
    fn every_role_has_a_distinct_glyph() {
        let roles = [
            Role::ToolCall,
            Role::Ok,
            Role::Error,
            Role::Blocked,
            Role::Prompt,
            Role::Dim,
            Role::Usage,
        ];
        let glyphs: std::collections::HashSet<_> = roles.iter().map(|r| r.glyph()).collect();
        assert_eq!(glyphs.len(), roles.len());
    }

    #[test]
    fn paint_is_noop_without_color() {
        assert_eq!(paint(Role::Dim, "x", false), "x");
    }
}
