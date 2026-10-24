//! Ratatui/crossterm TUI shell for the agentic loop (Phase 4, Slice 4c).
//!
//! The TUI is **just another [`EventSink`]**: [`TuiSink`] forwards each loop
//! event over an `mpsc` channel, and [`run`] drives one async `select!` loop over
//! {the agent future, crossterm key input, the event channel}, redrawing on each.
//! No extra threads. A [`TerminalGuard`] (RAII + a panic hook) always restores the
//! terminal — raw mode and the alternate screen are never left dangling.
//!
//! This slice renders **full fidelity**. Redacted mode stays on the plain
//! (buffering, masking) CLI sink until Slice 4d adds whole-TUI masking + the
//! `⚠ REDACTED` badge — the title bar already reserves the slot.

use std::io::{self, Stdout};

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use tokio::sync::mpsc::{self, UnboundedSender};

use crate::agent::{Agent, EventSink, RunOutcome};
use crate::provider::{Message, Provider};
use crate::style::Role;

/// Smallest terminal the panes render in; below this we show a notice instead.
const MIN_WIDTH: u16 = 40;
const MIN_HEIGHT: u16 = 12;
/// Height of the bottom tool-activity pane (plus its border).
const ACTIVITY_HEIGHT: u16 = 8;

// ---------------------------------------------------------------------------
// Events + sink
// ---------------------------------------------------------------------------

/// One piece of loop activity, forwarded from [`TuiSink`] to the render loop.
#[derive(Debug, Clone)]
pub enum UiEvent {
    Reasoning(String),
    Content(String),
    ToolCall {
        name: String,
        args: String,
    },
    ToolResult {
        name: String,
        result: String,
        ok: bool,
    },
    Blocked {
        name: String,
        reason: String,
    },
    Context {
        used: u64,
        threshold: Option<u64>,
        window: u64,
    },
    Compaction {
        folded: usize,
        summary_tokens: u64,
    },
    Trim {
        dropped: usize,
    },
}

/// An [`EventSink`] that forwards loop events to the TUI over a channel. Sends are
/// non-blocking (unbounded) so the loop never stalls on the UI.
pub struct TuiSink {
    tx: UnboundedSender<UiEvent>,
}

impl TuiSink {
    fn send(&self, ev: UiEvent) {
        let _ = self.tx.send(ev); // receiver gone ⇒ UI is tearing down; drop quietly
    }
}

impl EventSink for TuiSink {
    fn on_reasoning(&mut self, text: &str) {
        self.send(UiEvent::Reasoning(text.to_string()));
    }
    fn on_content(&mut self, text: &str) {
        self.send(UiEvent::Content(text.to_string()));
    }
    fn on_tool_call(&mut self, name: &str, args: &str) {
        self.send(UiEvent::ToolCall {
            name: name.to_string(),
            args: args.to_string(),
        });
    }
    fn on_tool_result(&mut self, name: &str, result: &str, ok: bool) {
        self.send(UiEvent::ToolResult {
            name: name.to_string(),
            result: result.to_string(),
            ok,
        });
    }
    fn on_blocked(&mut self, name: &str, reason: &str) {
        self.send(UiEvent::Blocked {
            name: name.to_string(),
            reason: reason.to_string(),
        });
    }
    fn on_context(&mut self, used: u64, threshold: Option<u64>, window: u64) {
        self.send(UiEvent::Context {
            used,
            threshold,
            window,
        });
    }
    fn on_compaction(&mut self, folded: usize, summary_tokens: u64) {
        self.send(UiEvent::Compaction {
            folded,
            summary_tokens,
        });
    }
    fn on_trim(&mut self, dropped: usize) {
        self.send(UiEvent::Trim { dropped });
    }
}

// ---------------------------------------------------------------------------
// App state (pure; unit-tested)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConvKind {
    Thinking,
    Answer,
}

#[derive(Debug, Clone)]
struct ConvBlock {
    kind: ConvKind,
    text: String,
}

/// Which pane the scroll keys drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Conversation,
    Activity,
}

impl Pane {
    fn next(self) -> Pane {
        match self {
            Pane::Conversation => Pane::Activity,
            Pane::Activity => Pane::Conversation,
        }
    }
}

/// A scroll action derived from a key (pure; unit-tested).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Quit,
    ScrollUp(u16),
    ScrollDown(u16),
    Top,
    Bottom,
    FocusNext,
    None,
}

/// The render model. `apply` folds loop events in; `handle` folds key actions in.
/// Both are pure over the struct, so the interesting logic is testable without a
/// terminal.
pub struct App {
    conversation: Vec<ConvBlock>,
    activity: Vec<(Role, String)>,
    context: Option<(u64, Option<u64>, u64)>,
    focus: Pane,
    /// Lines scrolled up from the bottom, per pane (clamped at render time).
    conv_scroll: u16,
    act_scroll: u16,
    finished: bool,
    error: Option<String>,
}

impl Default for App {
    fn default() -> Self {
        App {
            conversation: Vec::new(),
            activity: Vec::new(),
            context: None,
            focus: Pane::Conversation,
            conv_scroll: 0,
            act_scroll: 0,
            finished: false,
            error: None,
        }
    }
}

impl App {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one loop event into the state.
    pub fn apply(&mut self, ev: UiEvent) {
        match ev {
            UiEvent::Reasoning(t) => self.append_conv(ConvKind::Thinking, &t),
            UiEvent::Content(t) => self.append_conv(ConvKind::Answer, &t),
            UiEvent::ToolCall { name, args } => self
                .activity
                .push((Role::ToolCall, format!("{name} {}", one_line(&args, 80)))),
            UiEvent::ToolResult { name, result, ok } => {
                let line = if ok {
                    (Role::Ok, format!("{name}  {}", summarize(&result)))
                } else {
                    (
                        Role::Error,
                        format!("{name} failed  {}", one_line(result.trim(), 120)),
                    )
                };
                self.activity.push(line);
            }
            UiEvent::Blocked { name, reason } => self
                .activity
                .push((Role::Blocked, format!("{name} blocked  {reason}"))),
            UiEvent::Context {
                used,
                threshold,
                window,
            } => self.context = Some((used, threshold, window)),
            UiEvent::Compaction {
                folded,
                summary_tokens,
            } => self.activity.push((
                Role::Dim,
                format!(
                    "compacted {folded} msg(s) → ~{} tok",
                    fmt_tokens(summary_tokens)
                ),
            )),
            UiEvent::Trim { dropped } => self.activity.push((
                Role::Error,
                format!("trimmed {dropped} oldest msg(s) to fit"),
            )),
        }
    }

    fn append_conv(&mut self, kind: ConvKind, text: &str) {
        if let Some(last) = self.conversation.last_mut()
            && last.kind == kind
        {
            last.text.push_str(text);
            return;
        }
        self.conversation.push(ConvBlock {
            kind,
            text: text.to_string(),
        });
    }

    /// Fold one key action into the state. Returns `true` if the app should quit.
    pub fn handle(&mut self, action: Action) -> bool {
        let scroll = match self.focus {
            Pane::Conversation => &mut self.conv_scroll,
            Pane::Activity => &mut self.act_scroll,
        };
        match action {
            Action::Quit => return true,
            Action::ScrollUp(n) => *scroll = scroll.saturating_add(n),
            Action::ScrollDown(n) => *scroll = scroll.saturating_sub(n),
            Action::Top => *scroll = u16::MAX, // clamped to max at render
            Action::Bottom => *scroll = 0,
            Action::FocusNext => self.focus = self.focus.next(),
            Action::None => {}
        }
        false
    }

    /// The final answer, for echoing to stdout after the TUI exits.
    fn answer(&self) -> String {
        self.conversation
            .iter()
            .filter(|b| b.kind == ConvKind::Answer)
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Map a key event to a scroll/quit action. Pure, so it is unit-tested.
pub fn key_action(key: KeyEvent) -> Action {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Action::Quit;
    }
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => Action::Quit,
        KeyCode::Up | KeyCode::Char('k') => Action::ScrollUp(1),
        KeyCode::Down | KeyCode::Char('j') => Action::ScrollDown(1),
        KeyCode::PageUp => Action::ScrollUp(10),
        KeyCode::PageDown => Action::ScrollDown(10),
        KeyCode::Home => Action::Top,
        KeyCode::End => Action::Bottom,
        KeyCode::Tab => Action::FocusNext,
        _ => Action::None,
    }
}

/// Whether the panes fit; below this the UI shows a "too small" notice instead.
fn fits(area: Rect) -> bool {
    area.width >= MIN_WIDTH && area.height >= MIN_HEIGHT
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn role_style(role: Role) -> Style {
    let color = match role {
        Role::ToolCall => Color::Cyan,
        Role::Ok => Color::Green,
        Role::Error | Role::Blocked => Color::Red,
        Role::Prompt => Color::Yellow,
        Role::Dim => Color::DarkGray,
        Role::Usage => Color::Magenta,
    };
    let style = Style::default().fg(color);
    if role == Role::Blocked {
        style.add_modifier(Modifier::BOLD)
    } else {
        style
    }
}

/// Clamp a from-bottom scroll request to `[0, max]` and convert to a top offset
/// that keeps the view pinned to the bottom by default (scroll 0 ⇒ show the tail).
fn scroll_offset(total: usize, viewport: u16, from_bottom: u16) -> u16 {
    let max = (total as u16).saturating_sub(viewport);
    let from_bottom = from_bottom.min(max);
    max.saturating_sub(from_bottom)
}

fn conversation_text(app: &App) -> Text<'static> {
    let mut lines: Vec<Line> = Vec::new();
    for block in &app.conversation {
        match block.kind {
            ConvKind::Thinking => {
                lines.push(Line::styled(
                    "[thinking]",
                    Style::default().fg(Color::DarkGray),
                ));
                for l in block.text.lines() {
                    lines.push(Line::styled(
                        l.to_string(),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
            }
            ConvKind::Answer => {
                for l in block.text.lines() {
                    lines.push(Line::raw(l.to_string()));
                }
            }
        }
    }
    if let Some(err) = &app.error {
        lines.push(Line::styled(
            format!("error: {err}"),
            role_style(Role::Error),
        ));
    }
    Text::from(lines)
}

fn activity_text(app: &App) -> Text<'static> {
    let lines: Vec<Line> = app
        .activity
        .iter()
        .map(|(role, body)| {
            Line::from(vec![
                Span::styled(format!("{} ", role.glyph()), role_style(*role)),
                Span::styled(body.clone(), role_style(*role)),
            ])
        })
        .collect();
    Text::from(lines)
}

fn footer_line(app: &App) -> Line<'static> {
    let mut spans = vec![Span::styled(
        " q quit · ↑/↓ scroll · Tab pane ",
        Style::default().fg(Color::DarkGray),
    )];
    if let Some((used, threshold, window)) = app.context {
        let ctx = if window > 0 {
            let pct = used
                .saturating_mul(100)
                .checked_div(window)
                .unwrap_or(0)
                .min(100);
            format!(
                "· ctx {}/{} ({pct}%) ",
                fmt_tokens(used),
                fmt_tokens(window)
            )
        } else {
            format!("· ctx {} tok ", fmt_tokens(used))
        };
        let _ = threshold;
        spans.push(Span::styled(ctx, Style::default().fg(Color::DarkGray)));
    }
    if app.finished {
        spans.push(Span::styled(
            "· done ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ));
    }
    Line::from(spans)
}

fn render(frame: &mut ratatui::Frame, app: &App) {
    let area = frame.area();
    if !fits(area) {
        let msg = Paragraph::new(format!(
            "terminal too small\nneed at least {MIN_WIDTH}×{MIN_HEIGHT}"
        ))
        .alignment(ratatui::layout::Alignment::Center);
        frame.render_widget(msg, area);
        return;
    }

    let [title, body, activity, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(ACTIVITY_HEIGHT),
        Constraint::Length(1),
    ])
    .areas(area);

    // Title bar (badge slot reserved on the right for Slice 4d).
    let title_line = Line::from(vec![
        Span::styled(
            " berserker ",
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("run", Style::default().fg(Color::DarkGray)),
    ]);
    frame.render_widget(Paragraph::new(title_line), title);

    // Conversation pane.
    let conv_focused = app.focus == Pane::Conversation;
    let conv_block = Block::default()
        .borders(Borders::ALL)
        .title(" conversation ")
        .border_style(pane_border(conv_focused));
    let conv_inner = conv_block.inner(body);
    let conv_text = conversation_text(app);
    let conv_para = Paragraph::new(conv_text).wrap(Wrap { trim: false });
    let total = conv_para.line_count(conv_inner.width);
    let offset = scroll_offset(total, conv_inner.height, app.conv_scroll);
    frame.render_widget(conv_block, body);
    frame.render_widget(conv_para.scroll((offset, 0)), conv_inner);

    // Tool-activity pane.
    let act_focused = app.focus == Pane::Activity;
    let act_block = Block::default()
        .borders(Borders::ALL)
        .title(" activity ")
        .border_style(pane_border(act_focused));
    let act_inner = act_block.inner(activity);
    let act_text = activity_text(app);
    let act_para = Paragraph::new(act_text).wrap(Wrap { trim: false });
    let act_total = act_para.line_count(act_inner.width);
    let act_offset = scroll_offset(act_total, act_inner.height, app.act_scroll);
    frame.render_widget(act_block, activity);
    frame.render_widget(act_para.scroll((act_offset, 0)), act_inner);

    // Footer.
    frame.render_widget(Paragraph::new(footer_line(app)), footer);
}

fn pane_border(focused: bool) -> Style {
    if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

// ---------------------------------------------------------------------------
// Terminal guard (RAII + panic hook)
// ---------------------------------------------------------------------------

/// Owns the terminal in raw mode + the alternate screen, and **always** restores
/// it — on drop (normal exit, cancel, or `?`) and via a panic hook (so a panic
/// prints onto a sane terminal, not a raw-mode mess).
struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn new() -> Result<Self> {
        // Restore the terminal before the default panic handler runs.
        let prior = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = restore_terminal();
            prior(info);
        }));
        enable_raw_mode()?;
        let mut out = io::stdout();
        crossterm::execute!(out, EnterAlternateScreen)?;
        let terminal = Terminal::new(CrosstermBackend::new(out))?;
        Ok(TerminalGuard { terminal })
    }

    fn draw(&mut self, app: &App) -> Result<()> {
        self.terminal.draw(|f| render(f, app))?;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = restore_terminal();
    }
}

/// Leave the alternate screen and raw mode. Idempotent enough to call twice.
fn restore_terminal() -> io::Result<()> {
    let _ = disable_raw_mode();
    crossterm::execute!(io::stdout(), LeaveAlternateScreen)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// The run loop
// ---------------------------------------------------------------------------

/// Run the agentic loop inside the TUI. Returns `Some(outcome)` when the loop
/// finished (the user then quits to exit), or `None` if the operator quit before
/// it completed (the agent future is cancelled). The terminal is always restored
/// before this returns.
pub async fn run<P: Provider>(
    agent: &Agent<P>,
    messages: &mut Vec<Message>,
) -> Result<Option<RunOutcome>> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut sink = TuiSink { tx };
    let mut app = App::new();
    let mut guard = TerminalGuard::new()?;
    let mut input = EventStream::new();

    let run_fut = agent.run(messages, &mut sink);
    tokio::pin!(run_fut);

    guard.draw(&app)?;

    let mut outcome: Option<RunOutcome> = None;
    let mut done = false;
    loop {
        tokio::select! {
            // Agent completion — polled only until it finishes (then disabled).
            res = &mut run_fut, if !done => {
                done = true;
                while let Ok(ev) = rx.try_recv() { app.apply(ev); }
                match res {
                    Ok(o) => { app.finished = true; outcome = Some(o); }
                    Err(e) => { app.error = Some(e.to_string()); app.finished = true; }
                }
                guard.draw(&app)?;
            }
            // Loop activity: apply, drain any burst, then redraw once.
            maybe = rx.recv() => {
                if let Some(ev) = maybe {
                    app.apply(ev);
                    while let Ok(ev) = rx.try_recv() { app.apply(ev); }
                    guard.draw(&app)?;
                }
            }
            // Keyboard input (ignore key-release events).
            maybe = input.next() => {
                match maybe {
                    Some(Ok(Event::Key(key)))
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                    {
                        if app.handle(key_action(key)) {
                            break; // quit
                        }
                        guard.draw(&app)?;
                    }
                    Some(Ok(Event::Resize(_, _))) => guard.draw(&app)?,
                    _ => {}
                }
            }
        }
    }

    drop(guard); // restore the terminal before we print anything to stdout
    if outcome.is_some() {
        let answer = app.answer();
        if !answer.trim().is_empty() {
            println!("{answer}");
        }
    }
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// Small display helpers (local; Phase 6 may consolidate with the CLI sink).
// ---------------------------------------------------------------------------

fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        let kept: String = flat.chars().take(max).collect();
        format!("{kept}…")
    } else {
        flat
    }
}

fn summarize(result: &str) -> String {
    let trimmed = result.trim();
    if trimmed.is_empty() {
        return "(no output)".to_string();
    }
    let lines = trimmed.lines().count();
    if lines <= 1 && trimmed.len() <= 120 {
        one_line(trimmed, 120)
    } else {
        format!("({lines} lines)")
    }
}

fn fmt_tokens(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 1_000_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn reasoning_and_content_accumulate_into_blocks() {
        let mut app = App::new();
        app.apply(UiEvent::Reasoning("let me ".into()));
        app.apply(UiEvent::Reasoning("think".into()));
        app.apply(UiEvent::Content("the ".into()));
        app.apply(UiEvent::Content("answer".into()));
        assert_eq!(app.conversation.len(), 2);
        assert_eq!(app.conversation[0].kind, ConvKind::Thinking);
        assert_eq!(app.conversation[0].text, "let me think");
        assert_eq!(app.conversation[1].kind, ConvKind::Answer);
        assert_eq!(app.answer(), "the answer");
    }

    #[test]
    fn tool_calls_and_results_land_in_activity() {
        let mut app = App::new();
        app.apply(UiEvent::ToolCall {
            name: "shell".into(),
            args: "ls -la".into(),
        });
        app.apply(UiEvent::ToolResult {
            name: "shell".into(),
            result: "a\nb\nc".into(),
            ok: true,
        });
        app.apply(UiEvent::Blocked {
            name: "write_file".into(),
            reason: "outside workspace".into(),
        });
        assert_eq!(app.activity.len(), 3);
        assert_eq!(app.activity[0].0, Role::ToolCall);
        assert_eq!(app.activity[1].0, Role::Ok);
        assert_eq!(app.activity[2].0, Role::Blocked);
        assert!(app.conversation.is_empty());
    }

    #[test]
    fn context_updates_the_latest_not_the_log() {
        let mut app = App::new();
        app.apply(UiEvent::Context {
            used: 10,
            threshold: Some(800),
            window: 1000,
        });
        app.apply(UiEvent::Context {
            used: 20,
            threshold: Some(800),
            window: 1000,
        });
        assert_eq!(app.context, Some((20, Some(800), 1000)));
        assert!(app.activity.is_empty());
    }

    #[test]
    fn key_actions_map_as_expected() {
        assert_eq!(key_action(key(KeyCode::Char('q'))), Action::Quit);
        assert_eq!(key_action(key(KeyCode::Esc)), Action::Quit);
        assert_eq!(
            key_action(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::Quit
        );
        assert_eq!(key_action(key(KeyCode::Up)), Action::ScrollUp(1));
        assert_eq!(key_action(key(KeyCode::PageDown)), Action::ScrollDown(10));
        assert_eq!(key_action(key(KeyCode::Tab)), Action::FocusNext);
        assert_eq!(key_action(key(KeyCode::Char('z'))), Action::None);
    }

    #[test]
    fn quit_action_signals_quit_and_focus_toggles() {
        let mut app = App::new();
        assert!(app.handle(Action::Quit));
        assert_eq!(app.focus, Pane::Conversation);
        assert!(!app.handle(Action::FocusNext));
        assert_eq!(app.focus, Pane::Activity);
    }

    #[test]
    fn scroll_offset_pins_bottom_and_clamps() {
        // 100 lines, 10-row viewport, no scrollback ⇒ show the last 10 (offset 90).
        assert_eq!(scroll_offset(100, 10, 0), 90);
        // Scrolled up 5 ⇒ offset 85.
        assert_eq!(scroll_offset(100, 10, 5), 85);
        // Over-scroll clamps to the top (offset 0).
        assert_eq!(scroll_offset(100, 10, u16::MAX), 0);
        // Content shorter than the viewport ⇒ no scroll.
        assert_eq!(scroll_offset(4, 10, 0), 0);
    }

    #[test]
    fn min_size_guard() {
        assert!(fits(Rect::new(0, 0, MIN_WIDTH, MIN_HEIGHT)));
        assert!(!fits(Rect::new(0, 0, MIN_WIDTH - 1, MIN_HEIGHT)));
        assert!(!fits(Rect::new(0, 0, MIN_WIDTH, MIN_HEIGHT - 1)));
    }
}
