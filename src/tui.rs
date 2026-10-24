//! Ratatui/crossterm TUI for the agentic loop (Phase 4, Slices 4c + 4c-ii).
//!
//! The TUI is **just another [`EventSink`]**: [`TuiSink`] forwards each loop event
//! over an `mpsc` channel. [`run`] is a **multi-turn** driver: it runs the initial
//! task, then cycles Idle ⇄ Running — type a follow-up, Enter sends it, the agent
//! runs another turn, repeat — until the operator quits. A [`TerminalGuard`] (RAII
//! + a panic hook) always restores the terminal.
//!
//! This renders **full fidelity**; redacted mode stays on the plain CLI sink until
//! Slice 4d adds whole-TUI masking + the `⚠ REDACTED` badge (the title bar
//! reserves the slot). Answer blocks render as formatted markdown
//! (`crate::markdown`, Slice 4c-iii) unless `--no-markdown` is set.

use std::io::{self, Stdout};
use std::sync::Arc;

use anyhow::Result;
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tui_textarea::TextArea;

use crate::agent::{Agent, EventSink, RunOutcome, StopReason};
use crate::provider::{Message, Provider, Usage};
use crate::session::Recorder;
use crate::style::Role;

/// Smallest terminal the panes render in; below this we show a notice instead.
const MIN_WIDTH: u16 = 40;
const MIN_HEIGHT: u16 = 15;
/// Heights of the fixed bottom panes (including borders).
const ACTIVITY_HEIGHT: u16 = 6;
const INPUT_HEIGHT: u16 = 4;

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
// App state (the editing/scroll/reducer logic is pure and unit-tested)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConvKind {
    User,
    Thinking,
    Answer,
}

#[derive(Debug, Clone)]
struct ConvBlock {
    kind: ConvKind,
    text: String,
}

/// Idle = awaiting typed input; Running = an agent turn is in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Idle,
    Running,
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

/// A key's meaning, resolved by [`classify`] from the key + mode + whether the
/// input is empty. Pure, so the (notable) key model is unit-tested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Quit,
    Cancel,
    Submit,
    ClearInput,
    ScrollUp(u16),
    ScrollDown(u16),
    FocusNext,
    /// Hand the raw key to the text editor (typing, backspace, cursor moves, …).
    Edit,
    None,
}

/// The render model. `apply` folds loop events in; the editor + scroll are driven
/// by [`Action`]s. The interesting logic is testable without a terminal.
pub struct App {
    conversation: Vec<ConvBlock>,
    activity: Vec<(Role, String)>,
    context: Option<(u64, Option<u64>, u64)>,
    mode: Mode,
    focus: Pane,
    conv_scroll: u16,
    act_scroll: u16,
    input: TextArea<'static>,
    error: Option<String>,
    /// Render answer blocks as formatted markdown (off ⇒ raw text; `--no-markdown`).
    markdown: bool,
}

/// A fresh, plainly-styled multi-line input with a placeholder.
fn fresh_input() -> TextArea<'static> {
    let mut ta = TextArea::default();
    ta.set_cursor_line_style(Style::default());
    ta.set_placeholder_text("type a follow-up — Enter sends");
    ta
}

impl Default for App {
    fn default() -> Self {
        App {
            conversation: Vec::new(),
            activity: Vec::new(),
            context: None,
            mode: Mode::Running, // the initial task runs first
            focus: Pane::Conversation,
            conv_scroll: 0,
            act_scroll: 0,
            input: fresh_input(),
            error: None,
            markdown: true,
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

    /// Record the operator's typed turn in the transcript view.
    fn push_user(&mut self, text: &str) {
        self.conversation.push(ConvBlock {
            kind: ConvKind::User,
            text: text.to_string(),
        });
        self.conv_scroll = 0; // jump to the bottom on a new turn
    }

    fn note(&mut self, role: Role, text: impl Into<String>) {
        self.activity.push((role, text.into()));
    }

    fn note_tokens(&mut self, u: &Usage) {
        self.activity.push((
            Role::Usage,
            format!(
                "tokens prompt={} completion={} total={}",
                u.prompt_tokens, u.completion_tokens, u.total_tokens
            ),
        ));
    }

    fn input_empty(&self) -> bool {
        self.input.lines().iter().all(|l| l.is_empty())
    }

    /// Take the typed text and reset the editor.
    fn take_input(&mut self) -> String {
        let text = self.input.lines().join("\n");
        self.input = fresh_input();
        text
    }

    fn clear_input(&mut self) {
        self.input = fresh_input();
    }

    /// Feed a raw key to the text editor.
    fn edit(&mut self, key: KeyEvent) {
        self.input.input(Event::Key(key));
    }

    /// Whether the character immediately before the cursor is a backslash — the
    /// line-continuation marker that turns Enter into a newline (Claude-Code style).
    fn backslash_before_cursor(&self) -> bool {
        let (row, col) = self.input.cursor();
        if col == 0 {
            return false;
        }
        self.input
            .lines()
            .get(row)
            .and_then(|line| line.chars().nth(col - 1))
            == Some('\\')
    }

    /// Consume the trailing continuation backslash and insert a newline, so
    /// `\`+Enter extends the input to a new line instead of submitting.
    fn newline_continuation(&mut self) {
        self.input.delete_char(); // removes the `\` immediately before the cursor
        self.input.insert_newline();
    }

    fn scroll(&mut self, delta: i32) {
        let target = match self.focus {
            Pane::Conversation => &mut self.conv_scroll,
            Pane::Activity => &mut self.act_scroll,
        };
        if delta >= 0 {
            *target = target.saturating_add(delta as u16);
        } else {
            *target = target.saturating_sub((-delta) as u16);
        }
    }

    /// The most recent answer, for echoing to stdout after the TUI exits.
    fn last_answer(&self) -> Option<String> {
        self.conversation
            .iter()
            .rev()
            .find(|b| b.kind == ConvKind::Answer)
            .map(|b| b.text.clone())
    }
}

/// Resolve a key to an [`Action`] given the mode and whether the input is empty.
/// Pure. Note the key model: once there is a text box, **`q` can't quit** — quit
/// is `Ctrl-C` (idle) and `Esc` on an empty input; during a turn those *cancel*.
pub fn classify(key: KeyEvent, mode: Mode, input_empty: bool) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    match mode {
        Mode::Running => match key.code {
            KeyCode::Char('c') if ctrl => Action::Cancel,
            KeyCode::Esc => Action::Cancel,
            KeyCode::PageUp => Action::ScrollUp(10),
            KeyCode::PageDown => Action::ScrollDown(10),
            KeyCode::Up => Action::ScrollUp(1),
            KeyCode::Down => Action::ScrollDown(1),
            KeyCode::Tab => Action::FocusNext,
            _ => Action::None, // typing is ignored while the agent works
        },
        Mode::Idle => {
            if ctrl && key.code == KeyCode::Char('c') {
                return Action::Quit;
            }
            match key.code {
                KeyCode::Esc => {
                    if input_empty {
                        Action::Quit
                    } else {
                        Action::ClearInput
                    }
                }
                // Plain Enter submits, UNLESS the input ends in a backslash
                // immediately before the cursor — then it's a line continuation
                // (the caller consumes the `\` and inserts a newline). That
                // content-dependent check lives in the run loop
                // (`App::backslash_before_cursor`); here Enter maps to Submit and
                // the loop may reinterpret it. Shift+Enter (and Alt+Enter) instead
                // fall through to the editor as a newline — Shift+Enter only arrives
                // as a distinct event on kitty-keyboard-protocol terminals; on
                // others it is indistinguishable from Enter and simply submits.
                KeyCode::Enter if !alt && !shift => {
                    if input_empty {
                        Action::None
                    } else {
                        Action::Submit
                    }
                }
                KeyCode::PageUp => Action::ScrollUp(10),
                KeyCode::PageDown => Action::ScrollDown(10),
                KeyCode::Tab => Action::FocusNext,
                // Everything else (printable, Backspace, ←→, Home/End, ↑↓, and
                // Shift/Alt+Enter→newline where the terminal delivers it) goes to
                // the editor.
                _ => Action::Edit,
            }
        }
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

/// Clamp a from-bottom scroll to `[0, max]` and convert to a top offset that keeps
/// the view pinned to the bottom by default (scroll 0 ⇒ show the tail).
fn scroll_offset(total: usize, viewport: u16, from_bottom: u16) -> u16 {
    let max = (total as u16).saturating_sub(viewport);
    let from_bottom = from_bottom.min(max);
    max.saturating_sub(from_bottom)
}

fn conversation_text(app: &App) -> Text<'static> {
    let mut lines: Vec<Line> = Vec::new();
    for block in &app.conversation {
        match block.kind {
            ConvKind::User => {
                lines.push(Line::styled(
                    "you ›",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
                for l in block.text.lines() {
                    lines.push(Line::raw(l.to_string()));
                }
                lines.push(Line::raw(""));
            }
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
                if app.markdown {
                    // Re-parse the full answer each frame; partial markdown mid-stream
                    // renders literally until a construct closes.
                    lines.extend(crate::markdown::to_lines(&block.text));
                } else {
                    for l in block.text.lines() {
                        lines.push(Line::raw(l.to_string()));
                    }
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
    let hint = match app.mode {
        Mode::Idle => " Enter send · Ctrl-C quit · Tab pane · PgUp/PgDn scroll ",
        Mode::Running => " working… · Ctrl-C cancel · Tab pane · PgUp/PgDn scroll ",
    };
    let mut spans = vec![Span::styled(hint, Style::default().fg(Color::DarkGray))];
    if let Some((used, _, window)) = app.context {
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
        spans.push(Span::styled(ctx, Style::default().fg(Color::DarkGray)));
    }
    Line::from(spans)
}

fn render(frame: &mut ratatui::Frame, app: &App) {
    let area = frame.area();
    if !fits(area) {
        let msg = Paragraph::new(format!(
            "terminal too small\nneed at least {MIN_WIDTH}×{MIN_HEIGHT}"
        ))
        .alignment(Alignment::Center);
        frame.render_widget(msg, area);
        return;
    }

    let [title, body, activity, input, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(ACTIVITY_HEIGHT),
        Constraint::Length(INPUT_HEIGHT),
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
    let conv_block = Block::default()
        .borders(Borders::ALL)
        .title(" conversation ")
        .border_style(pane_border(app.focus == Pane::Conversation));
    let conv_inner = conv_block.inner(body);
    let conv_para = Paragraph::new(conversation_text(app)).wrap(Wrap { trim: false });
    let offset = scroll_offset(
        conv_para.line_count(conv_inner.width),
        conv_inner.height,
        app.conv_scroll,
    );
    frame.render_widget(conv_block, body);
    frame.render_widget(conv_para.scroll((offset, 0)), conv_inner);

    // Tool-activity pane.
    let act_block = Block::default()
        .borders(Borders::ALL)
        .title(" activity ")
        .border_style(pane_border(app.focus == Pane::Activity));
    let act_inner = act_block.inner(activity);
    let act_para = Paragraph::new(activity_text(app)).wrap(Wrap { trim: false });
    let act_offset = scroll_offset(
        act_para.line_count(act_inner.width),
        act_inner.height,
        app.act_scroll,
    );
    frame.render_widget(act_block, activity);
    frame.render_widget(act_para.scroll((act_offset, 0)), act_inner);

    // Input pane: the editor when idle, a working notice while a turn runs.
    match app.mode {
        Mode::Idle => {
            let in_block = Block::default()
                .borders(Borders::ALL)
                .title(" message ")
                .border_style(Style::default().fg(Color::Cyan));
            let inner = in_block.inner(input);
            frame.render_widget(in_block, input);
            frame.render_widget(&app.input, inner);
        }
        Mode::Running => {
            let in_block = Block::default()
                .borders(Borders::ALL)
                .title(" running ")
                .border_style(Style::default().fg(Color::DarkGray));
            let inner = in_block.inner(input);
            frame.render_widget(in_block, input);
            frame.render_widget(
                Paragraph::new("⏳ working… (Ctrl-C cancels)")
                    .style(Style::default().fg(Color::DarkGray)),
                inner,
            );
        }
    }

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
/// it — on drop and via a panic hook (so a panic prints onto a sane terminal).
struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    /// Whether we pushed the kitty keyboard-enhancement flags (so we pop on exit).
    enhanced: bool,
}

impl TerminalGuard {
    fn new() -> Result<Self> {
        enable_raw_mode()?;
        // The kitty keyboard protocol lets supporting terminals disambiguate
        // Shift+Enter (and friends) from plain Enter; without it they are the same
        // bytes. Query support in raw mode, then push the flag and pop it on exit.
        let enhanced = supports_keyboard_enhancement().unwrap_or(false);
        let prior = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = restore_terminal(enhanced);
            prior(info);
        }));
        let mut out = io::stdout();
        crossterm::execute!(out, EnterAlternateScreen)?;
        if enhanced {
            crossterm::execute!(
                out,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
        }
        let terminal = Terminal::new(CrosstermBackend::new(out))?;
        Ok(TerminalGuard { terminal, enhanced })
    }

    fn draw(&mut self, app: &App) -> Result<()> {
        self.terminal.draw(|f| render(f, app))?;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = restore_terminal(self.enhanced);
    }
}

fn restore_terminal(enhanced: bool) -> io::Result<()> {
    // Pop the enhancement flags (on the alternate screen, where we pushed them)
    // before leaving it, so the operator's shell keyboard behaves normally.
    if enhanced {
        let _ = crossterm::execute!(io::stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = disable_raw_mode();
    crossterm::execute!(io::stdout(), LeaveAlternateScreen)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// The multi-turn run loop
// ---------------------------------------------------------------------------

/// Summary accumulated across all turns of a TUI session.
#[derive(Debug, Default)]
pub struct TurnsSummary {
    pub usage: Usage,
    pub turns: usize,
    pub last_stop: Option<StopReason>,
}

fn add_usage(acc: &mut Usage, u: &Usage) {
    acc.prompt_tokens += u.prompt_tokens;
    acc.completion_tokens += u.completion_tokens;
    acc.total_tokens += u.total_tokens;
    acc.prompt_cache_hit_tokens += u.prompt_cache_hit_tokens;
    acc.prompt_cache_miss_tokens += u.prompt_cache_miss_tokens;
}

/// How a single turn ended.
enum TurnEnd {
    Done(RunOutcome),
    Cancelled,
    Failed,
}

/// Run the agentic loop inside the TUI as a multi-turn conversation. The initial
/// task (already the last message) runs first; then the operator types follow-ups
/// until they quit. Returns a cross-turn summary. The terminal is always restored
/// before returning.
pub async fn run<P: Provider>(
    agent: &Agent<P>,
    messages: &mut Vec<Message>,
    recorder: Option<Arc<dyn Recorder>>,
    markdown: bool,
) -> Result<TurnsSummary> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut sink = TuiSink { tx };
    let mut app = App::new();
    app.markdown = markdown;
    // Show the operator's seed task in the transcript.
    if let Some(seed) = messages.last().and_then(|m| m.content.as_deref())
        && !seed.is_empty()
    {
        app.push_user(seed);
    }
    let mut guard = TerminalGuard::new()?;
    let mut input = EventStream::new();
    let mut summary = TurnsSummary::default();
    let mut pending_turn = true; // the seed task is an unanswered user message

    guard.draw(&app)?;

    'outer: loop {
        if pending_turn {
            pending_turn = false;
            app.mode = Mode::Running;
            guard.draw(&app)?;
            match run_turn(
                agent, messages, &mut sink, &mut app, &mut rx, &mut input, &mut guard,
            )
            .await?
            {
                TurnEnd::Done(o) => {
                    add_usage(&mut summary.usage, &o.usage);
                    summary.turns += 1;
                    summary.last_stop = Some(o.stop);
                    app.note_tokens(&o.usage);
                    if o.stop == StopReason::MaxSteps {
                        app.note(Role::Error, "turn hit the tool-step budget");
                    }
                }
                TurnEnd::Cancelled => {
                    app.note(Role::Blocked, "turn cancelled by operator");
                    // Keep roles alternating for the next request.
                    let m = Message::assistant("[interrupted by the operator]");
                    if let Some(r) = &recorder {
                        r.on_message(&m);
                    }
                    messages.push(m);
                }
                TurnEnd::Failed => { /* error already surfaced in the activity pane */ }
            }
            app.mode = Mode::Idle;
            guard.draw(&app)?;
        }

        // Idle: edit the input until the operator submits or quits.
        match input.next().await {
            Some(Ok(Event::Key(key)))
                if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
            {
                match classify(key, app.mode, app.input_empty()) {
                    Action::Quit => break 'outer,
                    Action::Submit => {
                        if app.backslash_before_cursor() {
                            // `\`+Enter is a line continuation, not a send.
                            app.newline_continuation();
                        } else {
                            let text = app.take_input();
                            if !text.trim().is_empty() {
                                app.push_user(&text);
                                let m = Message::user(text);
                                if let Some(r) = &recorder {
                                    r.on_message(&m);
                                }
                                messages.push(m);
                                pending_turn = true;
                            }
                        }
                    }
                    Action::ClearInput => app.clear_input(),
                    Action::ScrollUp(n) => app.scroll(n as i32),
                    Action::ScrollDown(n) => app.scroll(-(n as i32)),
                    Action::FocusNext => app.focus = app.focus.next(),
                    Action::Edit => app.edit(key),
                    Action::Cancel | Action::None => {}
                }
                guard.draw(&app)?;
            }
            Some(Ok(Event::Resize(_, _))) => guard.draw(&app)?,
            Some(Ok(_)) => {}
            Some(Err(_)) | None => break 'outer,
        }
    }

    drop(guard); // restore the terminal before printing to stdout
    if let Some(answer) = app.last_answer()
        && !answer.trim().is_empty()
    {
        println!("{answer}");
    }
    Ok(summary)
}

/// Run exactly one agent turn, redrawing on events and honoring scroll/cancel.
/// Returns when the turn completes, fails, or the operator cancels it.
async fn run_turn<P: Provider>(
    agent: &Agent<P>,
    messages: &mut Vec<Message>,
    sink: &mut TuiSink,
    app: &mut App,
    rx: &mut UnboundedReceiver<UiEvent>,
    input: &mut EventStream,
    guard: &mut TerminalGuard,
) -> Result<TurnEnd> {
    let fut = agent.run(messages, sink);
    tokio::pin!(fut);

    loop {
        tokio::select! {
            res = &mut fut => {
                while let Ok(ev) = rx.try_recv() { app.apply(ev); }
                let end = match res {
                    Ok(o) => TurnEnd::Done(o),
                    Err(e) => {
                        app.error = Some(e.to_string());
                        app.note(Role::Error, format!("turn failed: {e}"));
                        TurnEnd::Failed
                    }
                };
                guard.draw(app)?;
                return Ok(end);
            }
            maybe = rx.recv() => {
                if let Some(ev) = maybe {
                    app.apply(ev);
                    while let Ok(ev) = rx.try_recv() { app.apply(ev); }
                    guard.draw(app)?;
                }
            }
            maybe = input.next() => {
                match maybe {
                    Some(Ok(Event::Key(key)))
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                    {
                        match classify(key, Mode::Running, true) {
                            Action::Cancel => return Ok(TurnEnd::Cancelled),
                            Action::ScrollUp(n) => { app.scroll(n as i32); guard.draw(app)?; }
                            Action::ScrollDown(n) => { app.scroll(-(n as i32)); guard.draw(app)?; }
                            Action::FocusNext => { app.focus = app.focus.next(); guard.draw(app)?; }
                            _ => {}
                        }
                    }
                    Some(Ok(Event::Resize(_, _))) => guard.draw(app)?,
                    _ => {}
                }
            }
        }
    }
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
    fn user_reasoning_answer_blocks() {
        let mut app = App::new();
        app.push_user("do the thing");
        app.apply(UiEvent::Reasoning("hmm ".into()));
        app.apply(UiEvent::Reasoning("ok".into()));
        app.apply(UiEvent::Content("done".into()));
        assert_eq!(app.conversation.len(), 3);
        assert_eq!(app.conversation[0].kind, ConvKind::User);
        assert_eq!(app.conversation[1].kind, ConvKind::Thinking);
        assert_eq!(app.conversation[1].text, "hmm ok");
        assert_eq!(app.last_answer().as_deref(), Some("done"));
    }

    #[test]
    fn tool_activity_and_context() {
        let mut app = App::new();
        app.apply(UiEvent::ToolCall {
            name: "shell".into(),
            args: "ls".into(),
        });
        app.apply(UiEvent::ToolResult {
            name: "shell".into(),
            result: "a\nb".into(),
            ok: true,
        });
        app.apply(UiEvent::Context {
            used: 10,
            threshold: Some(800),
            window: 1000,
        });
        assert_eq!(app.activity.len(), 2);
        assert_eq!(app.activity[0].0, Role::ToolCall);
        assert_eq!(app.activity[1].0, Role::Ok);
        assert_eq!(app.context, Some((10, Some(800), 1000)));
    }

    #[test]
    fn key_model_idle() {
        // q is NOT quit — it types.
        assert_eq!(
            classify(key(KeyCode::Char('q')), Mode::Idle, true),
            Action::Edit
        );
        assert_eq!(
            classify(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                Mode::Idle,
                true
            ),
            Action::Quit
        );
        assert_eq!(classify(key(KeyCode::Esc), Mode::Idle, true), Action::Quit);
        assert_eq!(
            classify(key(KeyCode::Esc), Mode::Idle, false),
            Action::ClearInput
        );
        assert_eq!(
            classify(key(KeyCode::Enter), Mode::Idle, false),
            Action::Submit
        );
        assert_eq!(
            classify(key(KeyCode::Enter), Mode::Idle, true),
            Action::None
        );
        assert_eq!(
            classify(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
                Mode::Idle,
                false
            ),
            Action::Edit // Alt+Enter → newline in the editor (where delivered)
        );
        assert_eq!(
            classify(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
                Mode::Idle,
                false
            ),
            Action::Edit // Shift+Enter → newline (on kitty-protocol terminals)
        );
        assert_eq!(
            classify(key(KeyCode::PageUp), Mode::Idle, false),
            Action::ScrollUp(10)
        );
        assert_eq!(
            classify(key(KeyCode::Tab), Mode::Idle, true),
            Action::FocusNext
        );
        assert_eq!(
            classify(key(KeyCode::Char('x')), Mode::Idle, false),
            Action::Edit
        );
    }

    #[test]
    fn key_model_running() {
        assert_eq!(
            classify(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                Mode::Running,
                true
            ),
            Action::Cancel
        );
        assert_eq!(
            classify(key(KeyCode::Esc), Mode::Running, true),
            Action::Cancel
        );
        assert_eq!(
            classify(key(KeyCode::PageDown), Mode::Running, true),
            Action::ScrollDown(10)
        );
        // Typing is ignored while the agent works.
        assert_eq!(
            classify(key(KeyCode::Char('x')), Mode::Running, true),
            Action::None
        );
    }

    #[test]
    fn input_edit_and_take() {
        let mut app = App::new();
        assert!(app.input_empty());
        for c in "hi".chars() {
            app.edit(key(KeyCode::Char(c)));
        }
        assert!(!app.input_empty());
        assert_eq!(app.take_input(), "hi");
        assert!(app.input_empty()); // reset after take
    }

    #[test]
    fn backslash_enter_continues_to_newline() {
        let mut app = App::new();
        for c in "line1\\".chars() {
            app.edit(key(KeyCode::Char(c)));
        }
        // The cursor sits just after the backslash → Enter is a continuation.
        assert!(app.backslash_before_cursor());
        app.newline_continuation(); // consumes the `\`, inserts a newline
        for c in "line2".chars() {
            app.edit(key(KeyCode::Char(c)));
        }
        assert_eq!(app.take_input(), "line1\nline2");
    }

    #[test]
    fn plain_text_is_not_a_continuation() {
        let mut app = App::new();
        for c in "hello".chars() {
            app.edit(key(KeyCode::Char(c)));
        }
        // No trailing backslash → Enter submits (loop takes the Submit path).
        assert!(!app.backslash_before_cursor());
        assert_eq!(
            classify(key(KeyCode::Enter), Mode::Idle, app.input_empty()),
            Action::Submit
        );
    }

    #[test]
    fn scroll_offset_pins_bottom_and_clamps() {
        assert_eq!(scroll_offset(100, 10, 0), 90);
        assert_eq!(scroll_offset(100, 10, 5), 85);
        assert_eq!(scroll_offset(100, 10, u16::MAX), 0);
        assert_eq!(scroll_offset(4, 10, 0), 0);
    }

    #[test]
    fn min_size_guard() {
        assert!(fits(Rect::new(0, 0, MIN_WIDTH, MIN_HEIGHT)));
        assert!(!fits(Rect::new(0, 0, MIN_WIDTH - 1, MIN_HEIGHT)));
        assert!(!fits(Rect::new(0, 0, MIN_WIDTH, MIN_HEIGHT - 1)));
    }

    #[test]
    fn answer_markdown_toggle() {
        // With markdown on, `**x**` becomes bold text "x"; off, it stays literal.
        let mut on = App::new();
        on.apply(UiEvent::Content("**x**".into()));
        let rendered: String = conversation_text(&on)
            .lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains('x') && !rendered.contains("**x**"));

        let mut off = App::new();
        off.markdown = false;
        off.apply(UiEvent::Content("**x**".into()));
        let raw: String = conversation_text(&off)
            .lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(raw.contains("**x**"));
    }

    #[test]
    fn usage_accumulates() {
        let mut acc = Usage::default();
        let u = Usage {
            prompt_tokens: 3,
            completion_tokens: 4,
            total_tokens: 7,
            ..Default::default()
        };
        add_usage(&mut acc, &u);
        add_usage(&mut acc, &u);
        assert_eq!(acc.total_tokens, 14);
        assert_eq!(acc.prompt_tokens, 6);
    }
}
