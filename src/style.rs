//! Terminal styling for the CLI activity view — now **theme-driven** (Phase 6a).
//!
//! **Shape-first:** every status carries a distinct glyph (and, for failures, a word),
//! so the output is unambiguous in monochrome — or to a colorblind operator — with color
//! only a redundant reinforcement. Render code names a [`Role`], never a raw escape code;
//! the glyph and color come from the **active [`crate::theme::Theme`]**, so `theme.toml`
//! (or `--theme colorblind`) swaps the palette in with no call-site change. Until
//! [`init`] is called the active theme is the built-in evildojo default (so tests and any
//! pre-init path render exactly as before).

use std::sync::OnceLock;

use crate::theme::Theme;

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
    /// Every role, in [`Role::index`] order (also the theme's per-role array order).
    pub const ALL: [Role; 7] = [
        Role::ToolCall,
        Role::Ok,
        Role::Error,
        Role::Blocked,
        Role::Prompt,
        Role::Dim,
        Role::Usage,
    ];

    /// Number of roles — the length of a theme's per-role array.
    pub const COUNT: usize = Role::ALL.len();

    /// Stable index into a per-role array. Must match [`Role::ALL`] order and the theme's
    /// `roles` array.
    pub fn index(self) -> usize {
        match self {
            Role::ToolCall => 0,
            Role::Ok => 1,
            Role::Error => 2,
            Role::Blocked => 3,
            Role::Prompt => 4,
            Role::Dim => 5,
            Role::Usage => 6,
        }
    }

    /// The color-independent primary signal, from the active theme.
    pub fn glyph(self) -> &'static str {
        active().glyph(self)
    }
}

/// The process-wide active theme. Set once at startup via [`init`]; read everywhere via
/// [`active`]. A `OnceLock` so the common "render code names a `Role`" path needs no theme
/// threaded through it (the ROADMAP 6a goal: no call-site churn).
static ACTIVE: OnceLock<Theme> = OnceLock::new();

/// Install the resolved theme once, at startup, before any rendering. First call wins;
/// later calls are ignored (set-once, like the sticky surfaces).
pub fn init(theme: Theme) {
    let _ = ACTIVE.set(theme);
}

/// The active theme, defaulting to the built-in evildojo palette when [`init`] was never
/// called (unit tests, early errors).
pub fn active() -> &'static Theme {
    ACTIVE.get_or_init(Theme::evildojo)
}

/// Color `text` for `role` when `color` is true; otherwise return it unchanged. No glyph
/// is added (use for inline labels). The SGR comes from the active theme.
pub fn paint(role: Role, text: &str, color: bool) -> String {
    if !color {
        return text.to_string();
    }
    let sgr = active().role(role).sgr();
    if sgr.is_empty() {
        text.to_string()
    } else {
        format!("\x1b[{sgr}m{text}\x1b[0m")
    }
}

/// A full activity line: the role's glyph, a space, then `body`, colored as a whole when
/// `color` is true. The glyph is always present (shape-first). Glyph + color come from the
/// active theme.
pub fn line(role: Role, body: &str, color: bool) -> String {
    let glyph = active().glyph(role);
    if !color {
        return format!("{glyph} {body}");
    }
    let sgr = active().role(role).sgr();
    if sgr.is_empty() {
        format!("{glyph} {body}")
    } else {
        format!("\x1b[{sgr}m{glyph} {body}\x1b[0m")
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
        let glyphs: std::collections::HashSet<_> = Role::ALL.iter().map(|r| r.glyph()).collect();
        assert_eq!(glyphs.len(), Role::ALL.len());
    }

    #[test]
    fn paint_is_noop_without_color() {
        assert_eq!(paint(Role::Dim, "x", false), "x");
    }

    #[test]
    fn index_is_dense_and_matches_all() {
        for (i, role) in Role::ALL.iter().enumerate() {
            assert_eq!(role.index(), i);
        }
    }
}
