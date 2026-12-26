//! Markdown → ratatui `Line`s for the TUI conversation pane (Phase 4, Slice 4c-iii).
//!
//! [`to_lines`] walks a `pulldown-cmark` event stream and builds styled
//! [`Line`]s. Styling is **modifier-first** (BOLD / ITALIC / UNDERLINED /
//! CROSSED_OUT) so it reads for a red/green-colorblind operator; color is a
//! redundant second signal. Code — inline and fenced — is **verbatim**: markdown
//! inside a code span is never re-interpreted. Tables render as **aligned ASCII**
//! columns: cells padded to each column's width, joined with ` | `, under a bold
//! header and a `---+---` rule. ASCII (not box-drawing) so a table copies/pastes
//! cleanly out of the terminal.
//!
//! It is pure and owns all its text (`Line<'static>`), so it is unit-tested
//! without a terminal and re-parsed per frame by the renderer. Only **answer**
//! blocks are rendered through here; thinking stays dim-plain and tool activity
//! literal (see `tui::conversation_text`).

use std::borrow::Cow;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Escape isolated single tildes (`~`) outside fenced and inline code so
/// conversational tildes (for example `working~ (~_^)`) stay literal instead of
/// triggering GFM single-tilde strikethrough, while preserving `~~strike~~`.
fn escape_single_tildes(src: &str) -> Cow<'_, str> {
    if !src.contains('~') {
        return Cow::Borrowed(src);
    }
    let mut out = String::with_capacity(src.len() + 8);
    let mut in_fence: Option<(char, usize)> = None;
    let mut inline_ticks: usize = 0;

    for chunk in src.split_inclusive('\n') {
        let trimmed = chunk.trim_start_matches(' ');
        let leading_spaces = chunk.len() - trimmed.len();

        if let Some((fence_ch, fence_len)) = in_fence {
            out.push_str(chunk);
            if leading_spaces <= 3 {
                let run = trimmed.chars().take_while(|&c| c == fence_ch).count();
                if run >= fence_len && trimmed[run..].trim().is_empty() {
                    in_fence = None;
                }
            }
            continue;
        }

        if inline_ticks == 0 && leading_spaces <= 3 {
            let first = trimmed.chars().next();
            if matches!(first, Some('`' | '~')) {
                let fc = first.unwrap();
                let run = trimmed.chars().take_while(|&c| c == fc).count();
                if run >= 3 && (fc == '~' || !trimmed[run..].contains('`')) {
                    in_fence = Some((fc, run));
                    out.push_str(chunk);
                    continue;
                }
            }
        }

        let bytes = chunk.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                let start = i;
                while i < bytes.len() && bytes[i] == b'`' {
                    i += 1;
                }
                let run = i - start;
                if inline_ticks == 0 {
                    inline_ticks = run;
                } else if inline_ticks == run {
                    inline_ticks = 0;
                }
                out.push_str(&chunk[start..i]);
                continue;
            }
            if inline_ticks > 0 {
                let ch = chunk[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
                continue;
            }
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                let next = chunk[i + 1..].chars().next().unwrap();
                out.push('\\');
                out.push(next);
                i += 1 + next.len_utf8();
                continue;
            }
            if bytes[i] == b'~' {
                let start = i;
                while i < bytes.len() && bytes[i] == b'~' {
                    i += 1;
                }
                let run = i - start;
                if run == 1 {
                    out.push_str("\\~");
                } else {
                    out.push_str(&chunk[start..i]);
                }
                continue;
            }
            let ch = chunk[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Cow::Owned(out)
}

/// Render markdown source to styled lines for the conversation pane.
pub fn to_lines(src: &str) -> Vec<Line<'static>> {
    let normalized = escape_single_tildes(src);
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TABLES);
    let mut r = Renderer::default();
    for ev in Parser::new_ext(normalized.as_ref(), opts) {
        r.event(ev);
    }
    r.finish()
}

// --- styles (modifier-first; color is the redundant second signal) -----------

fn heading_style() -> Style {
    Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
}
fn code_style() -> Style {
    Style::default().fg(Color::Yellow)
}
fn link_text_style() -> Style {
    Style::default()
        .fg(Color::Blue)
        .add_modifier(Modifier::UNDERLINED)
}
fn dim_style() -> Style {
    Style::default().fg(Color::DarkGray)
}

/// Accumulates spans into lines while tracking inline style and block context.
#[derive(Default)]
struct Renderer {
    lines: Vec<Line<'static>>,
    /// Spans for the line currently being built (after any prefix).
    spans: Vec<Span<'static>>,
    /// Current inline style; pushed/popped around emphasis/strong/link/… spans.
    style: Style,
    style_stack: Vec<Style>,

    /// Nested list state: `Some(n)` = ordered (next item number), `None` = bullet.
    list_stack: Vec<Option<u64>>,
    /// A pending list-item marker, emitted once on the item's first flushed line.
    marker: Option<String>,
    /// Suppresses a block gap before an item's first paragraph (loose lists).
    item_fresh: bool,
    /// Blockquote nesting depth (each level adds a `▌ ` prefix).
    quote_depth: usize,

    /// Fenced/indented code block: text is buffered verbatim, then split to lines.
    in_code: bool,
    code_buf: String,

    /// Image alt text is captured between Start/End(Image) and emitted as `[image: …]`.
    in_image: bool,
    image_alt: String,

    /// A pending link URL, appended dim after the link text closes.
    link_url: Option<String>,

    /// Active table, if any (cells are captured as plain text).
    table: Option<Table>,
}

#[derive(Default)]
struct Table {
    head: Vec<String>,
    body: Vec<Vec<String>>,
    row: Vec<String>,
    cell: String,
    in_head: bool,
    in_cell: bool,
}

impl Renderer {
    fn finish(mut self) -> Vec<Line<'static>> {
        self.flush();
        // Drop a single trailing blank line, if any.
        if self.lines.last().is_some_and(line_is_blank) {
            self.lines.pop();
        }
        self.lines
    }

    fn event(&mut self, ev: Event<'_>) {
        match ev {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => self.text(&t),
            Event::Code(c) => self.inline_code(&c),
            Event::SoftBreak => self.soft_break(),
            Event::HardBreak => self.flush(),
            Event::Rule => self.rule(),
            // Math/HTML/footnotes/task markers: render their text literally if any
            // reaches us; otherwise ignore. Target output is data, never markup we
            // execute — HTML is shown as-is, never parsed.
            Event::Html(h) | Event::InlineHtml(h) => self.text(&h),
            Event::InlineMath(m) | Event::DisplayMath(m) => self.text(&m),
            Event::TaskListMarker(done) => {
                let box_ = if done { "[x] " } else { "[ ] " };
                self.spans.push(Span::styled(box_.to_string(), self.style));
            }
            Event::FootnoteReference(name) => {
                self.spans
                    .push(Span::styled(format!("[^{name}]"), dim_style()));
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                if self.item_fresh {
                    self.item_fresh = false; // first para of a list item: no gap
                } else {
                    self.flush();
                    self.gap();
                }
            }
            Tag::Heading { .. } => {
                self.flush();
                self.gap();
                self.push_style(heading_style());
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.gap();
                self.quote_depth += 1;
            }
            Tag::CodeBlock(_) => {
                self.flush();
                self.gap();
                self.in_code = true;
                self.code_buf.clear();
            }
            Tag::List(start) => {
                self.flush();
                if self.list_stack.is_empty() {
                    self.gap(); // gap before a top-level list, not between nested items
                }
                self.list_stack.push(start);
            }
            Tag::Item => {
                self.flush();
                // Bullet or the next ordered number; indent (nesting) is applied in
                // `prefix` from the list-stack depth.
                self.marker = Some(match self.list_stack.last_mut() {
                    Some(Some(n)) => {
                        let m = format!("{n}. ");
                        *n += 1;
                        m
                    }
                    _ => "• ".to_string(),
                });
                self.item_fresh = true;
            }
            Tag::Emphasis => self.push_style(self.style.add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.push_style(self.style.add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self.push_style(self.style.add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                self.push_style(link_text_style());
                self.link_url = Some(dest_url.to_string());
            }
            Tag::Image { dest_url, .. } => {
                self.in_image = true;
                self.image_alt.clear();
                self.link_url = Some(dest_url.to_string());
            }
            Tag::Table(_) => {
                self.flush();
                self.gap();
                self.table = Some(Table::default());
            }
            Tag::TableHead => {
                if let Some(t) = self.table.as_mut() {
                    t.in_head = true;
                    t.row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(t) = self.table.as_mut() {
                    t.row.clear();
                }
            }
            Tag::TableCell => {
                if let Some(t) = self.table.as_mut() {
                    t.in_cell = true;
                    t.cell.clear();
                }
            }
            // Not emitted without their features, or rendered as plain content.
            Tag::HtmlBlock
            | Tag::FootnoteDefinition(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::MetadataBlock(_) => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.flush(),
            TagEnd::Heading(_) => {
                self.flush();
                self.pop_style();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote_depth = self.quote_depth.saturating_sub(1);
            }
            TagEnd::CodeBlock => self.flush_code(),
            TagEnd::List(_) => {
                self.list_stack.pop();
            }
            TagEnd::Item => self.flush(),
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link => {
                if matches!(tag, TagEnd::Link)
                    && let Some(url) = self.link_url.take()
                {
                    self.pop_style();
                    self.spans
                        .push(Span::styled(format!(" ({url})"), dim_style()));
                } else {
                    self.pop_style();
                }
            }
            TagEnd::Image => {
                self.in_image = false;
                let alt = std::mem::take(&mut self.image_alt);
                let url = self.link_url.take().unwrap_or_default();
                let label = if alt.is_empty() {
                    format!("[image: {url}]")
                } else {
                    format!("[image: {alt}]")
                };
                self.spans.push(Span::styled(label, dim_style()));
            }
            TagEnd::TableCell => {
                if let Some(t) = self.table.as_mut() {
                    t.in_cell = false;
                    let cell = std::mem::take(&mut t.cell);
                    t.row.push(cell);
                }
            }
            TagEnd::TableHead => {
                if let Some(t) = self.table.as_mut() {
                    t.in_head = false;
                    t.head = std::mem::take(&mut t.row);
                }
            }
            TagEnd::TableRow => {
                if let Some(t) = self.table.as_mut()
                    && !t.in_head
                {
                    let row = std::mem::take(&mut t.row);
                    t.body.push(row);
                }
            }
            TagEnd::Table => self.flush_table(),
            TagEnd::HtmlBlock
            | TagEnd::FootnoteDefinition
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
            | TagEnd::MetadataBlock(_) => {}
        }
    }

    fn text(&mut self, t: &str) {
        if self.in_code {
            self.code_buf.push_str(t);
        } else if self.in_image {
            self.image_alt.push_str(t);
        } else if let Some(tbl) = self.table.as_mut() {
            if tbl.in_cell {
                tbl.cell.push_str(t);
            }
        } else {
            self.spans.push(Span::styled(t.to_string(), self.style));
        }
    }

    fn inline_code(&mut self, c: &str) {
        if let Some(tbl) = self.table.as_mut() {
            if tbl.in_cell {
                tbl.cell.push_str(c);
            }
            return;
        }
        // Verbatim: never re-interpret markdown inside a code span.
        self.spans.push(Span::styled(c.to_string(), code_style()));
    }

    fn soft_break(&mut self) {
        if let Some(tbl) = self.table.as_mut() {
            if tbl.in_cell {
                tbl.cell.push(' ');
            }
        } else if !self.in_code {
            self.spans.push(Span::raw(" "));
        }
    }

    fn rule(&mut self) {
        self.flush();
        self.gap();
        let mut line = self.prefix();
        line.push(Span::styled("────────", dim_style()));
        self.lines.push(Line::from(line));
    }

    // --- line building --------------------------------------------------------

    /// Prefix spans for the current line: blockquote bars, list indent, and a
    /// one-shot list marker (consumed here so only the item's first line shows it).
    fn prefix(&mut self) -> Vec<Span<'static>> {
        let mut p: Vec<Span<'static>> = Vec::new();
        for _ in 0..self.quote_depth {
            p.push(Span::styled("▌ ", dim_style()));
        }
        let indent = self.list_stack.len().saturating_sub(1) * 2;
        if indent > 0 {
            p.push(Span::raw(" ".repeat(indent)));
        }
        if let Some(m) = self.marker.take() {
            p.push(Span::raw(m));
        }
        p
    }

    /// Push the accumulated inline spans as a finished line (if non-empty).
    fn flush(&mut self) {
        if self.spans.is_empty() {
            return;
        }
        let mut line = self.prefix();
        line.append(&mut self.spans);
        self.lines.push(Line::from(line));
    }

    /// Emit a blank separator line unless the last line is already blank / absent.
    fn gap(&mut self) {
        if self.lines.last().is_some_and(|l| !line_is_blank(l)) {
            self.lines.push(Line::default());
        }
    }

    fn flush_code(&mut self) {
        self.in_code = false;
        let buf = std::mem::take(&mut self.code_buf);
        // Trailing newline from the fence is not a real line.
        let body = buf.strip_suffix('\n').unwrap_or(&buf);
        if body.is_empty() {
            return;
        }
        for raw in body.split('\n') {
            let mut line = self.prefix();
            line.push(Span::styled(raw.to_string(), code_style()));
            self.lines.push(Line::from(line));
        }
    }

    fn flush_table(&mut self) {
        let Some(t) = self.table.take() else { return };
        // Column count = the widest row (header or any body row).
        let cols = t
            .head
            .len()
            .max(t.body.iter().map(|r| r.len()).max().unwrap_or(0));
        if cols == 0 {
            return;
        }
        // Each column's width = the widest cell in it (header + body), by char count.
        let mut widths = vec![0usize; cols];
        for row in std::iter::once(&t.head).chain(t.body.iter()) {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
        // Left-justify each cell to its column width (missing cells → padding), then
        // join with " | " so columns line up. ASCII, so the table copies cleanly.
        let render_row = |row: &[String]| -> String {
            (0..cols)
                .map(|i| {
                    let cell = row.get(i).map(String::as_str).unwrap_or("");
                    let pad = widths[i].saturating_sub(cell.chars().count());
                    format!("{cell}{}", " ".repeat(pad))
                })
                .collect::<Vec<_>>()
                .join(" | ")
        };
        if !t.head.is_empty() {
            let mut line = self.prefix();
            line.push(Span::styled(
                render_row(&t.head),
                Style::default().add_modifier(Modifier::BOLD),
            ));
            self.lines.push(Line::from(line));
            // Rule aligned to the header: dashes per column, joined with `-+-` so the
            // `+` sits under each ` | `.
            let rule = widths
                .iter()
                .map(|w| "-".repeat(*w))
                .collect::<Vec<_>>()
                .join("-+-");
            let mut line = self.prefix();
            line.push(Span::styled(rule, dim_style()));
            self.lines.push(Line::from(line));
        }
        for row in &t.body {
            let mut line = self.prefix();
            line.push(Span::raw(render_row(row)));
            self.lines.push(Line::from(line));
        }
    }

    fn push_style(&mut self, s: Style) {
        self.style_stack.push(self.style);
        self.style = s;
    }

    fn pop_style(&mut self) {
        if let Some(s) = self.style_stack.pop() {
            self.style = s;
        }
    }
}

fn line_is_blank(l: &Line<'_>) -> bool {
    l.spans.iter().all(|s| s.content.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Flatten a line to its plain text (span contents concatenated).
    fn text_of(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// Find the first span whose text equals `needle`, across all lines.
    fn span_with<'a>(lines: &'a [Line], needle: &str) -> &'a Span<'a> {
        lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .find(|s| s.content == needle)
            .unwrap_or_else(|| panic!("no span {needle:?} in {lines:?}"))
    }

    fn has(style: Style, m: Modifier) -> bool {
        style.add_modifier.contains(m)
    }

    #[test]
    fn plain_paragraph() {
        let lines = to_lines("hello world");
        assert_eq!(lines.len(), 1);
        assert_eq!(text_of(&lines[0]), "hello world");
    }

    #[test]
    fn heading_is_bold() {
        let lines = to_lines("# Title");
        assert_eq!(text_of(&lines[0]), "Title");
        assert!(has(span_with(&lines, "Title").style, Modifier::BOLD));
    }

    #[test]
    fn strong_em_strikethrough_modifiers() {
        let lines = to_lines("**b** *i* ~~s~~");
        assert!(has(span_with(&lines, "b").style, Modifier::BOLD));
        assert!(has(span_with(&lines, "i").style, Modifier::ITALIC));
        assert!(has(span_with(&lines, "s").style, Modifier::CROSSED_OUT));
    }

    #[test]
    fn single_tilde_prose_does_not_strikethrough() {
        let lines = to_lines("flag from RCE~ let me read the env (~_^) and `~user`");
        let full: String = lines.iter().map(text_of).collect();
        assert!(full.contains("RCE~ let me read the env (~_^)"), "{full}");
        assert!(full.contains("~user"), "{full}");
        assert!(
            !full.contains("\\~"),
            "backslash leaked into output: {full}"
        );
        for line in &lines {
            for span in &line.spans {
                assert!(
                    !has(span.style, Modifier::CROSSED_OUT),
                    "single tilde should not cross out span: {:?}",
                    span
                );
            }
        }
    }

    #[test]
    fn fenced_tilde_code_keeps_single_tildes_verbatim() {
        let lines = to_lines("```\nfoo~bar~baz\n```");
        let full: String = lines.iter().map(text_of).collect();
        assert!(full.contains("foo~bar~baz"), "{full}");
        assert!(!full.contains("\\~"), "{full}");
    }

    #[test]
    fn inline_code_is_verbatim() {
        // The `**x**` inside a code span must NOT become bold text.
        let lines = to_lines("use `**x**` here");
        let code = span_with(&lines, "**x**");
        assert_eq!(code.style.fg, Some(Color::Yellow));
        assert!(!has(code.style, Modifier::BOLD));
    }

    #[test]
    fn fenced_code_not_interpreted() {
        let lines = to_lines("```\n**x**\nsecond\n```");
        let texts: Vec<String> = lines.iter().map(text_of).collect();
        assert!(texts.contains(&"**x**".to_string()), "{texts:?}");
        assert!(texts.contains(&"second".to_string()), "{texts:?}");
        // No line should have been bolded (markdown inside the fence stays literal).
        assert!(span_with(&lines, "**x**").style.fg == Some(Color::Yellow));
    }

    #[test]
    fn bullet_list_markers_and_nesting() {
        let lines = to_lines("- a\n- b\n  - c");
        let texts: Vec<String> = lines.iter().map(text_of).collect();
        assert_eq!(texts[0], "• a");
        assert_eq!(texts[1], "• b");
        assert_eq!(texts[2], "  • c", "nested item indented two spaces");
    }

    #[test]
    fn ordered_list_numbers() {
        let lines = to_lines("1. one\n2. two");
        let texts: Vec<String> = lines.iter().map(text_of).collect();
        assert_eq!(texts[0], "1. one");
        assert_eq!(texts[1], "2. two");
    }

    #[test]
    fn link_shows_text_and_url() {
        let lines = to_lines("see [docs](https://example.com/x)");
        let joined = text_of(&lines[0]);
        assert!(joined.contains("docs"), "{joined}");
        assert!(joined.contains("https://example.com/x"), "{joined}");
        assert!(has(span_with(&lines, "docs").style, Modifier::UNDERLINED));
    }

    #[test]
    fn blockquote_prefix() {
        let lines = to_lines("> quoted text");
        assert_eq!(text_of(&lines[0]), "▌ quoted text");
    }

    #[test]
    fn table_renders_aligned_ascii() {
        // Varying-width columns line up; a `-+-` rule sits under the bold header;
        // all ASCII (no box-drawing) so the table copies/pastes cleanly.
        let md = "| Name | Port |\n|------|------|\n| web | 443 |\n| database | 5432 |";
        let lines = to_lines(md);
        let texts: Vec<String> = lines.iter().map(text_of).collect();

        let bar = |s: &str| s.find('|');
        let header = texts
            .iter()
            .find(|t| t.contains("Name"))
            .expect("header row");
        let col = bar(header).expect("header separator");
        let web = texts.iter().find(|t| t.contains("web")).expect("web row");
        let db = texts
            .iter()
            .find(|t| t.contains("database"))
            .expect("db row");
        assert_eq!(bar(web), Some(col), "web row misaligned: {texts:?}");
        assert_eq!(bar(db), Some(col), "database row misaligned: {texts:?}");

        let rule = texts
            .iter()
            .find(|t| t.starts_with("---"))
            .expect("rule row");
        assert_eq!(
            rule.find('+'),
            Some(col),
            "rule '+' not under header '|': {rule}"
        );

        let header_line = lines.iter().find(|l| text_of(l).contains("Name")).unwrap();
        assert!(
            header_line
                .spans
                .iter()
                .any(|s| has(s.style, Modifier::BOLD)),
            "header row not bold"
        );
        assert!(
            texts
                .iter()
                .all(|t| !t.chars().any(|c| "│─┼┐┘┌└".contains(c))),
            "box-drawing chars leaked into a table: {texts:?}"
        );
    }

    #[test]
    fn paragraphs_separated_by_blank() {
        let lines = to_lines("one\n\ntwo");
        let texts: Vec<String> = lines.iter().map(text_of).collect();
        assert_eq!(texts, vec!["one", "", "two"]);
    }

    #[test]
    fn empty_input_is_empty() {
        assert!(to_lines("").is_empty());
        assert!(to_lines("   \n  ").is_empty());
    }

    #[test]
    fn no_trailing_blank_line() {
        let lines = to_lines("# H\n\npara");
        assert!(!line_is_blank(lines.last().unwrap()));
    }
}
