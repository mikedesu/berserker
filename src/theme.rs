//! Data-driven theme: the single source of truth for role glyphs + colors across the
//! CLI activity view and the TUI (Phase 6a). The hardcoded palette/glyphs in
//! [`crate::style`] become the built-in **evildojo** default; a `theme.toml` (or a
//! built-in palette like **colorblind**) swaps them in without touching any call site,
//! because [`crate::style`] resolves the active theme behind its existing API.
//!
//! **Shape-first stays the rule:** every role keeps a distinct glyph, so the output is
//! unambiguous in monochrome or to a red/green-colorblind operator — color is only a
//! redundant reinforcement. The colorblind palette is a one-line switch (`--theme
//! colorblind`) and is validated (by test) to keep all role glyphs distinct.
//!
//! Colors are written **named or hex** (operator decision 2026-10-28): `"cyan"`,
//! `"green"`, or `"#c40000"`. A named color maps to the 16-color ANSI set on the CLI and
//! the matching `ratatui` color in the TUI; a hex color is truecolor (`38;2;r;g;b`) on the
//! CLI and `Color::Rgb` in the TUI. Parsing is **fail-safe**: a malformed theme falls back
//! to the default rather than erroring (like the memory layer).

use std::path::Path;

use ratatui::style::{Color, Modifier, Style};
use serde::Deserialize;

use crate::style::Role;

/// Max bytes read from `theme.toml` — a theme is tiny; cap defends against a huge/`/dev`
/// path, matching the memory layer's posture.
const MAX_THEME_BYTES: u64 = 64 * 1024;

/// How one [`Role`] is drawn: its glyph (the color-independent primary signal), a color,
/// and text modifiers. Built once per theme for every role.
#[derive(Debug, Clone)]
pub struct RoleStyle {
    pub glyph: String,
    pub color: Color,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
}

impl RoleStyle {
    fn new(glyph: &str, color: Color) -> Self {
        RoleStyle {
            glyph: glyph.to_string(),
            color,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
        }
    }
    fn bold(mut self) -> Self {
        self.bold = true;
        self
    }
    fn dim(mut self) -> Self {
        self.dim = true;
        self
    }

    /// The modifiers-then-color SGR parameter string for the CLI (e.g. `"1;31"`), or an
    /// empty string when there is nothing to set (plain default).
    pub fn sgr(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.bold {
            parts.push("1".into());
        }
        if self.dim {
            parts.push("2".into());
        }
        if self.italic {
            parts.push("3".into());
        }
        if self.underline {
            parts.push("4".into());
        }
        if let Some(fg) = color_to_sgr(self.color) {
            parts.push(fg);
        }
        parts.join(";")
    }

    /// The equivalent `ratatui` [`Style`] for the TUI.
    pub fn ratatui(&self) -> Style {
        let mut s = Style::default();
        if self.color != Color::Reset {
            s = s.fg(self.color);
        }
        if self.bold {
            s = s.add_modifier(Modifier::BOLD);
        }
        if self.dim {
            s = s.add_modifier(Modifier::DIM);
        }
        if self.italic {
            s = s.add_modifier(Modifier::ITALIC);
        }
        if self.underline {
            s = s.add_modifier(Modifier::UNDERLINED);
        }
        s
    }
}

/// A resolved theme: one [`RoleStyle`] per role, plus the redaction mask glyph and the
/// startup banner. Built from a built-in palette, optionally overlaid with a `theme.toml`.
#[derive(Debug, Clone)]
pub struct Theme {
    pub name: String,
    roles: [RoleStyle; Role::COUNT],
    pub redacted_glyph: String,
    pub banner: String,
    /// Running-spinner frames, cycled while a turn is in flight. Never empty after
    /// resolve. Shape-first (color-independent); swappable via `[theme].spinner`.
    pub spinner: Vec<String>,
    /// The input prompt glyph.
    pub prompt_glyph: String,
    /// Optional berserk-flavored status line (operator-supplied text). `None` = off (the
    /// default — never noise); set `[theme].status_line` to show it.
    pub status_line: Option<String>,
}

impl Theme {
    /// Style for `role` (always present — every role is populated by the base palette).
    pub fn role(&self, role: Role) -> &RoleStyle {
        &self.roles[role.index()]
    }

    /// The glyph for `role` (shape-first primary signal).
    pub fn glyph(&self, role: Role) -> &str {
        &self.roles[role.index()].glyph
    }

    /// The built-in **evildojo** palette — identical to the hardcoded [`crate::style`]
    /// values, so an un-themed run looks exactly as before.
    pub fn evildojo() -> Self {
        let roles = [
            RoleStyle::new("↳", Color::Cyan),          // ToolCall
            RoleStyle::new("✓", Color::Green),         // Ok
            RoleStyle::new("💀", Color::Red),          // Error
            RoleStyle::new("-", Color::Red).bold(),    // Blocked
            RoleStyle::new("⚠", Color::Yellow).bold(), // Prompt
            RoleStyle::new("·", Color::Reset).dim(),   // Dim
            RoleStyle::new("Σ", Color::Magenta),       // Usage
        ];
        debug_assert_eq!(roles.len(), Role::COUNT);
        Theme {
            name: "evildojo".into(),
            roles,
            redacted_glyph: crate::redact::REDACT_GLYPH.to_string(),
            banner: EVILDOJO_BANNER.to_string(),
            spinner: DEFAULT_SPINNER.iter().map(|s| s.to_string()).collect(),
            prompt_glyph: DEFAULT_PROMPT_GLYPH.to_string(),
            status_line: None,
        }
    }

    /// The current spinner frame (wraps on `i`). Empty spinner ⇒ `""` (no spinner).
    pub fn spinner_frame(&self, i: usize) -> &str {
        if self.spinner.is_empty() {
            ""
        } else {
            &self.spinner[i % self.spinner.len()]
        }
    }

    /// A **colorblind-friendly** palette (Okabe–Ito, safe for red/green colorblindness).
    /// Glyphs are unchanged (they already carry the meaning); only the redundant colors
    /// differ, avoiding a red-vs-green distinction.
    pub fn colorblind() -> Self {
        // Okabe–Ito: blue, bluish-green, vermillion, orange, reddish-purple.
        let blue = Color::Rgb(0, 114, 178);
        let green = Color::Rgb(0, 158, 115);
        let vermillion = Color::Rgb(213, 94, 0);
        let orange = Color::Rgb(230, 159, 0);
        let purple = Color::Rgb(204, 121, 167);
        let roles = [
            RoleStyle::new("↳", blue),               // ToolCall
            RoleStyle::new("✓", green),              // Ok
            RoleStyle::new("💀", vermillion),        // Error
            RoleStyle::new("-", vermillion).bold(),  // Blocked
            RoleStyle::new("⚠", orange).bold(),      // Prompt
            RoleStyle::new("·", Color::Reset).dim(), // Dim
            RoleStyle::new("Σ", purple),             // Usage
        ];
        Theme {
            name: "colorblind".into(),
            roles,
            // Non-color fields (banner, spinner, glyphs) are shared with evildojo.
            ..Self::evildojo()
        }
    }

    /// The built-in palette named `name` (case-insensitive); unknown ⇒ evildojo.
    pub fn builtin(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "colorblind" | "cb" => Self::colorblind(),
            _ => Self::evildojo(),
        }
    }

    /// Resolve a theme from an optional parsed file and an optional palette override
    /// (e.g. `--theme`). Precedence: the palette name (CLI override → the file's `palette`
    /// → `evildojo`) selects the **base**; the file's `redacted_glyph`/`banner`/`roles`
    /// then overlay it. Pure — no I/O — so precedence is unit-testable. Fail-safe: an
    /// unparseable color on a role is ignored (that role keeps its base), never fatal.
    pub fn resolve(file: Option<ThemeFile>, palette_override: Option<&str>) -> Self {
        let file = file.unwrap_or_default();
        let palette = palette_override
            .map(str::to_string)
            .or_else(|| file.palette.clone());
        let mut theme = match palette.as_deref() {
            Some(p) => Self::builtin(p),
            None => Self::evildojo(),
        };
        if let Some(g) = file.redacted_glyph.as_deref()
            && !g.is_empty()
        {
            // Redaction masking assumes one glyph per char; keep only the first char.
            theme.redacted_glyph = g
                .chars()
                .next()
                .map(String::from)
                .unwrap_or(theme.redacted_glyph);
        }
        if let Some(b) = file.banner {
            theme.banner = b;
        }
        if let Some(sp) = file.spinner
            && !sp.is_empty()
        {
            theme.spinner = sp;
        }
        if let Some(pg) = file.prompt_glyph
            && !pg.is_empty()
        {
            theme.prompt_glyph = pg;
        }
        if let Some(sl) = file.status_line
            && !sl.trim().is_empty()
        {
            theme.status_line = Some(sl);
        }
        for (name, rs) in file.roles {
            let Some(role) = role_from_str(&name) else {
                continue; // unknown role name: ignore, don't fail the theme
            };
            let slot = &mut theme.roles[role.index()];
            if let Some(g) = rs.glyph
                && !g.is_empty()
            {
                slot.glyph = g;
            }
            if let Some(c) = rs.color.as_deref()
                && let Some(color) = parse_color(c)
            {
                slot.color = color;
            }
            if let Some(mods) = rs.modifiers {
                // An explicit (possibly empty) modifier list replaces the base's.
                slot.bold = mods.iter().any(|m| eqi(m, "bold"));
                slot.dim = mods.iter().any(|m| eqi(m, "dim"));
                slot.italic = mods.iter().any(|m| eqi(m, "italic"));
                slot.underline = mods
                    .iter()
                    .any(|m| eqi(m, "underline") || eqi(m, "underlined"));
            }
        }
        theme
    }

    /// Load `<dir>/theme.toml` (if present) and resolve with an optional palette override.
    /// A missing file ⇒ the palette default; a read or parse error ⇒ the default (logged,
    /// never fatal).
    pub fn load(dir: Option<&Path>, palette_override: Option<&str>) -> Self {
        let file = dir.and_then(|d| read_theme_file(&d.join("theme.toml")));
        Theme::resolve(file, palette_override)
    }
}

impl Default for Theme {
    fn default() -> Self {
        Theme::evildojo()
    }
}

/// Read + parse a `theme.toml`, byte-capped and fail-safe (any error ⇒ `None`, logged).
fn read_theme_file(path: &Path) -> Option<ThemeFile> {
    use std::io::Read;
    let f = std::fs::File::open(path).ok()?;
    let mut buf = String::new();
    f.take(MAX_THEME_BYTES).read_to_string(&mut buf).ok()?;
    match toml::from_str::<ThemeDoc>(&buf) {
        Ok(doc) => Some(doc.theme.unwrap_or_default()),
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "ignoring malformed theme.toml");
            None
        }
    }
}

/// `theme.toml` top level: a single `[theme]` table.
#[derive(Debug, Default, Deserialize)]
struct ThemeDoc {
    theme: Option<ThemeFile>,
}

/// The `[theme]` table. Everything optional so a partial file is fine.
#[derive(Debug, Default, Deserialize)]
pub struct ThemeFile {
    /// Base palette to start from (`evildojo` | `colorblind`); a CLI `--theme` overrides.
    pub palette: Option<String>,
    /// The redaction mask glyph (one char; the 4d `x` seam).
    pub redacted_glyph: Option<String>,
    /// The startup ASCII banner.
    pub banner: Option<String>,
    /// Running-spinner frames (replaces the default set).
    pub spinner: Option<Vec<String>>,
    /// The input prompt glyph.
    pub prompt_glyph: Option<String>,
    /// Berserk-flavored status line text (shown when set; off otherwise).
    pub status_line: Option<String>,
    /// Per-role overrides, keyed by role name (`ok`, `error`, `tool_call`, …).
    #[serde(default)]
    pub roles: std::collections::HashMap<String, RoleStyleFile>,
}

/// One role's override in `theme.toml`.
#[derive(Debug, Default, Deserialize)]
pub struct RoleStyleFile {
    pub glyph: Option<String>,
    pub color: Option<String>,
    pub modifiers: Option<Vec<String>>,
}

fn eqi(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b)
}

/// Map a `theme.toml` role key to a [`Role`]. Accepts snake_case and a couple of aliases.
fn role_from_str(s: &str) -> Option<Role> {
    match s.trim().to_ascii_lowercase().as_str() {
        "tool_call" | "toolcall" | "tool" => Some(Role::ToolCall),
        "ok" | "success" => Some(Role::Ok),
        "error" | "err" => Some(Role::Error),
        "blocked" | "block" => Some(Role::Blocked),
        "prompt" => Some(Role::Prompt),
        "dim" => Some(Role::Dim),
        "usage" | "tokens" => Some(Role::Usage),
        _ => None,
    }
}

/// Parse a named or `#rrggbb` color. Returns `None` on anything unrecognized (fail-safe).
pub fn parse_color(s: &str) -> Option<Color> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6
            && let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&hex[0..2], 16),
                u8::from_str_radix(&hex[2..4], 16),
                u8::from_str_radix(&hex[4..6], 16),
            )
        {
            return Some(Color::Rgb(r, g, b));
        }
        return None;
    }
    let c = match s.to_ascii_lowercase().as_str() {
        "default" | "reset" | "none" => Color::Reset,
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        "gray" | "grey" => Color::Gray,
        "darkgray" | "darkgrey" | "dark_gray" | "dark_grey" => Color::DarkGray,
        "lightred" | "light_red" => Color::LightRed,
        "lightgreen" | "light_green" => Color::LightGreen,
        "lightyellow" | "light_yellow" => Color::LightYellow,
        "lightblue" | "light_blue" => Color::LightBlue,
        "lightmagenta" | "light_magenta" => Color::LightMagenta,
        "lightcyan" | "light_cyan" => Color::LightCyan,
        "white" => Color::White,
        _ => return None,
    };
    Some(c)
}

/// The SGR foreground parameter for a `ratatui` [`Color`] on the CLI, or `None` for
/// `Reset`/`Indexed` (treated as "no explicit color"). Named colors use the 16-color set;
/// `Rgb` uses truecolor (`38;2;r;g;b`), widely supported by modern terminals.
fn color_to_sgr(c: Color) -> Option<String> {
    let code = match c {
        Color::Reset => return None,
        Color::Black => "30",
        Color::Red => "31",
        Color::Green => "32",
        Color::Yellow => "33",
        Color::Blue => "34",
        Color::Magenta => "35",
        Color::Cyan => "36",
        Color::Gray => "37",
        Color::DarkGray => "90",
        Color::LightRed => "91",
        Color::LightGreen => "92",
        Color::LightYellow => "93",
        Color::LightBlue => "94",
        Color::LightMagenta => "95",
        Color::LightCyan => "96",
        Color::White => "97",
        Color::Rgb(r, g, b) => return Some(format!("38;2;{r};{g};{b}")),
        Color::Indexed(i) => return Some(format!("38;5;{i}")),
    };
    Some(code.to_string())
}

/// The default evildojo startup banner (plain ASCII so it renders in any terminal and
/// copies cleanly). Overridable via `[theme].banner`.
/// Default Running-spinner frames — the classic braille "dots" spinner: a smooth
/// 10-frame cycle, monospace-safe (each glyph is one cell). Swappable via
/// `[theme].spinner` (e.g. `spinner = ["🗡", "⚔"]` or the old blade set
/// `["◢", "◣", "◤", "◥"]`).
const DEFAULT_SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Default input prompt glyph.
const DEFAULT_PROMPT_GLYPH: &str = "›";

const EVILDOJO_BANNER: &str = r#"
    __                             __
   / /_  ___  _____________  _____/ /_____  _____
  / __ \/ _ \/ ___/ ___/ _ \/ ___/ //_/ _ \/ ___/
 / /_/ /  __/ /  (__  )  __/ /  / ,< /  __/ /
/_.___/\___/_/  /____/\___/_/  /_/|_|\___/_/
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evildojo_matches_the_legacy_hardcoded_values() {
        let t = Theme::evildojo();
        assert_eq!(t.glyph(Role::Ok), "✓");
        assert_eq!(t.glyph(Role::Error), "💀");
        assert_eq!(t.glyph(Role::Blocked), "-");
        // Ok = plain green "32"; Blocked = bold red "1;31" (matches the old `sgr()`).
        assert_eq!(t.role(Role::Ok).sgr(), "32");
        assert_eq!(t.role(Role::Blocked).sgr(), "1;31");
        assert_eq!(t.role(Role::Prompt).sgr(), "1;33");
        assert_eq!(t.role(Role::Dim).sgr(), "2");
    }

    #[test]
    fn every_role_resolves_a_glyph_and_style() {
        for t in [Theme::evildojo(), Theme::colorblind()] {
            for role in Role::ALL {
                assert!(!t.glyph(role).is_empty(), "{role:?} glyph in {}", t.name);
                let _ = t.role(role).ratatui();
            }
        }
    }

    #[test]
    fn colorblind_keeps_glyphs_distinct() {
        let t = Theme::colorblind();
        let glyphs: std::collections::HashSet<&str> =
            Role::ALL.iter().map(|r| t.glyph(*r)).collect();
        assert_eq!(glyphs.len(), Role::ALL.len(), "glyphs must stay distinct");
    }

    #[test]
    fn parse_color_named_and_hex() {
        assert_eq!(parse_color("green"), Some(Color::Green));
        assert_eq!(parse_color("  Cyan "), Some(Color::Cyan));
        assert_eq!(parse_color("#c40000"), Some(Color::Rgb(0xc4, 0, 0)));
        assert_eq!(parse_color("bogus"), None);
        assert_eq!(parse_color("#xyz"), None);
        assert_eq!(parse_color("#12345"), None); // wrong length
    }

    #[test]
    fn color_to_sgr_named_and_truecolor() {
        assert_eq!(color_to_sgr(Color::Green), Some("32".to_string()));
        assert_eq!(
            color_to_sgr(Color::Rgb(0xc4, 0, 0)),
            Some("38;2;196;0;0".to_string())
        );
        assert_eq!(color_to_sgr(Color::Reset), None);
    }

    #[test]
    fn resolve_palette_override_beats_file_palette() {
        let file = ThemeFile {
            palette: Some("evildojo".into()),
            ..Default::default()
        };
        let t = Theme::resolve(Some(file), Some("colorblind"));
        assert_eq!(t.name, "colorblind");
    }

    #[test]
    fn resolve_overlays_role_and_glyph_and_redacted_glyph() {
        let mut roles = std::collections::HashMap::new();
        roles.insert(
            "error".to_string(),
            RoleStyleFile {
                glyph: Some("X".into()),
                color: Some("#00ff00".into()),
                modifiers: Some(vec!["bold".into(), "underline".into()]),
            },
        );
        let file = ThemeFile {
            redacted_glyph: Some("#".into()),
            roles,
            ..Default::default()
        };
        let t = Theme::resolve(Some(file), None);
        assert_eq!(t.glyph(Role::Error), "X");
        assert_eq!(t.role(Role::Error).color, Color::Rgb(0, 255, 0));
        assert_eq!(t.role(Role::Error).sgr(), "1;4;38;2;0;255;0");
        assert_eq!(t.redacted_glyph, "#"); // one char kept
        // Untouched role keeps the base.
        assert_eq!(t.glyph(Role::Ok), "✓");
    }

    #[test]
    fn resolve_is_fail_safe_on_bad_color() {
        let mut roles = std::collections::HashMap::new();
        roles.insert(
            "ok".to_string(),
            RoleStyleFile {
                glyph: None,
                color: Some("not-a-color".into()),
                modifiers: None,
            },
        );
        let file = ThemeFile {
            roles,
            ..Default::default()
        };
        let t = Theme::resolve(Some(file), None);
        // Bad color ignored → base green kept.
        assert_eq!(t.role(Role::Ok).color, Color::Green);
    }

    #[test]
    fn unknown_palette_falls_back_to_evildojo() {
        let t = Theme::resolve(None, Some("neon-dragon"));
        assert_eq!(t.name, "evildojo");
    }

    #[test]
    fn spinner_prompt_and_status_line_defaults_and_overrides() {
        let t = Theme::evildojo();
        assert!(!t.spinner.is_empty());
        assert_eq!(t.spinner_frame(0), t.spinner[0].as_str());
        assert_eq!(t.spinner_frame(t.spinner.len()), t.spinner[0].as_str()); // wraps
        assert_eq!(t.prompt_glyph, "›");
        assert!(t.status_line.is_none(), "status line off by default");

        // colorblind inherits the non-color fields (spinner, prompt glyph) from evildojo.
        assert_eq!(Theme::colorblind().prompt_glyph, "›");
        assert!(!Theme::colorblind().spinner.is_empty());

        // File overrides.
        let file = ThemeFile {
            spinner: Some(vec!["a".into(), "b".into()]),
            prompt_glyph: Some("»".into()),
            status_line: Some("⚔ consumed".into()),
            ..Default::default()
        };
        let t = Theme::resolve(Some(file), None);
        assert_eq!(t.spinner, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(t.prompt_glyph, "»");
        assert_eq!(t.status_line.as_deref(), Some("⚔ consumed"));
    }

    #[test]
    fn theme_toml_parses_the_documented_shape() {
        // The exact shape an operator writes in ~/.config/berserker/theme.toml.
        let src = r##"
[theme]
palette = "colorblind"
redacted_glyph = "#"

[theme.roles.ok]
glyph = "✓"
color = "green"

[theme.roles.error]
glyph = "💀"
color = "#c40000"
modifiers = ["bold"]
"##;
        let doc: ThemeDoc = toml::from_str(src).unwrap();
        let file = doc.theme.unwrap();
        assert_eq!(file.palette.as_deref(), Some("colorblind"));
        assert_eq!(file.redacted_glyph.as_deref(), Some("#"));
        assert_eq!(
            file.roles.get("error").unwrap().color.as_deref(),
            Some("#c40000")
        );
        // …and resolve applies it on top of the selected base palette.
        let t = Theme::resolve(Some(file), None);
        assert_eq!(t.name, "colorblind");
        assert_eq!(t.role(Role::Error).color, Color::Rgb(0xc4, 0, 0));
        assert!(t.role(Role::Error).bold);
        assert_eq!(t.redacted_glyph, "#");
    }
}
