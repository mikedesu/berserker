//! Ratatui/crossterm TUI for the agentic loop (Phase 4, Slices 4c + 4c-ii).
//!
//! The TUI is **just another [`EventSink`]**: [`TuiSink`] forwards each loop event
//! over an `mpsc` channel. [`run`] is a **multi-turn** driver: it runs the initial
//! task, then cycles Idle ⇄ Running — type a follow-up, Enter sends it, the agent
//! runs another turn, repeat — until the operator quits. A [`TerminalGuard`] (RAII
//! + a panic hook) always restores the terminal.
//!
//! Answer blocks render as formatted markdown (`crate::markdown`, Slice 4c-iii)
//! unless `--no-markdown` is set.
//!
//! **Redacted mode (Slice 4d):** when the [`RedactionChannel`] is on, the *whole*
//! surface masks — every agent-sourced string passes through `channel.render()` on
//! its **full logical line** (never per span, so an entity split across styled
//! spans can't slip), markdown is bypassed to redacted-plain lines, the operator's
//! input box is masked wholesale (free-text is the likeliest place a novel,
//! unseeded target appears), and a `⚠ REDACTED` badge rides the title bar. The
//! model + session store keep full fidelity (redaction is render-only).

use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, Stdout};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEvent,
    KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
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
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use time::OffsetDateTime;
use tokio::sync::{
    mpsc::{self, UnboundedReceiver, UnboundedSender},
    oneshot,
};
use tui_textarea::TextArea;

use crate::agent::{
    Agent, AgentError, ContinuationReason, EventSink, FoldReport, RunOutcome, StopReason,
    TextOutcome,
};
use crate::authorize::Approver;
use crate::autonomy::{
    AssessStatus, Budget, BudgetHit, EngineInput, StopEngine, Terminal as LoopTerminal, Tracker,
    Verdict,
};
use crate::logging::LogSink;
use crate::mythos_chat::{MythosChat, ProjectAccess};
use crate::provider::{ContextSplit, Message, Provider, ResponseUsage, Usage};
use crate::redact::RedactionChannel;
use crate::schedule::{self, ScheduleArgs};
use crate::session::{Recorder, Store};
use crate::skills::SkillMeta;
use crate::slash::{
    self, PaletteAction, ScheduleAdd, ScheduleRequest, SlashCommand, SlashKind, SlashOutcome,
};
use crate::style::Role;

/// Smallest terminal the panes render in; below this we show a notice instead.
const MIN_WIDTH: u16 = 40;
const MIN_HEIGHT: u16 = 15;
/// Height of the fixed message/autonomy-status pane (including its border).
const INPUT_HEIGHT: u16 = 4;
const ESC_CANCEL_WINDOW: Duration = Duration::from_secs(2);
/// Bracketed pastes at or above this many Unicode scalar values stay out of the
/// visible editor and are represented by a short capsule label instead.
const PASTE_CAPSULE_MIN_CHARS: usize = 1_024;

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
    /// A shell policy denial with the exact command bound to that call. The raw
    /// command stays structured until render so redaction precedes truncation.
    BlockedCommand {
        name: String,
        reason: String,
        command: String,
    },
    /// Cheap Rust pre-request estimate. It is a fallback only: once a provider
    /// measurement arrives in this visible exchange, later estimates are ignored.
    ContextEstimate {
        used: u64,
        threshold: Option<u64>,
        window: u64,
    },
    /// Provider-measured occupancy for the active visible exchange.
    Context {
        used: u64,
        threshold: Option<u64>,
        window: u64,
        split: Option<ContextSplit>,
    },
    /// The current turn's running token usage (for the live footer cost).
    Usage(Usage),
    /// One SDK response's provisional pricing counters. These accumulate only
    /// into the in-flight cost estimate and visible turn-I/O preview, never
    /// authoritative session accounting.
    ResponseUsage(ResponseUsage),
    /// Hidden assessment/compaction response usage. It advances pending cost
    /// only and must not touch the visible turn's I/O counter.
    InternalResponseUsage(ResponseUsage),
    /// Provider-reported cumulative run spend. This is authoritative (Mythos),
    /// unlike the static token-rate estimate used for supported HTTP models.
    ProviderCost {
        spent_usd: f64,
    },
    Compaction {
        folded: usize,
        summary_tokens: u64,
    },
    /// The core loop rejected an unsettled provider boundary and is retrying it.
    Continuation {
        reason: ContinuationReason,
        attempt: usize,
        limit: usize,
    },
    Trim {
        dropped: usize,
    },
    /// A provider cost-cap warning crossed (50/80%).
    CostWarning {
        percent: u32,
        spent_usd: f64,
        cap_usd: f64,
    },
    /// The model refused the turn.
    Refusal {
        category: String,
    },
}

/// An [`EventSink`] that forwards loop events to the TUI over a channel. Sends are
/// non-blocking (unbounded) so the loop never stalls on the UI.
pub struct TuiSink {
    tx: UnboundedSender<UiEvent>,
    notifier: Option<crate::tools::telegram::Notifier>,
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
    fn on_blocked_command(&mut self, name: &str, reason: &str, command: &str) {
        self.send(UiEvent::BlockedCommand {
            name: name.to_string(),
            reason: reason.to_string(),
            command: command.to_string(),
        });
    }
    fn on_context_estimate(&mut self, used: u64, threshold: Option<u64>, window: u64) {
        self.send(UiEvent::ContextEstimate {
            used,
            threshold,
            window,
        });
    }
    fn on_context(
        &mut self,
        used: u64,
        threshold: Option<u64>,
        window: u64,
        split: Option<ContextSplit>,
    ) {
        self.send(UiEvent::Context {
            used,
            threshold,
            window,
            split,
        });
    }
    fn on_cost_warning(&mut self, spent_usd: f64, cap_usd: f64, percent: u32) {
        self.send(UiEvent::CostWarning {
            percent,
            spent_usd,
            cap_usd,
        });
        if let Some(notifier) = &self.notifier {
            let notifier = notifier.clone();
            tokio::spawn(async move {
                notifier
                    .send(crate::tools::telegram::NotifyEvent::CostWarning {
                        percent,
                        spent_usd,
                        cap_usd,
                    })
                    .await;
            });
        }
    }
    fn on_cost(&mut self, spent_usd: f64, _cap_usd: Option<f64>) {
        self.send(UiEvent::ProviderCost { spent_usd });
    }
    fn on_refusal(&mut self, category: &str) {
        self.send(UiEvent::Refusal {
            category: category.to_string(),
        });
    }
    fn on_usage(&mut self, usage: &Usage) {
        self.send(UiEvent::Usage(*usage));
    }
    fn on_response_usage(&mut self, usage: &ResponseUsage) {
        self.send(UiEvent::ResponseUsage(*usage));
    }
    fn on_internal_response_usage(&mut self, usage: &ResponseUsage) {
        self.send(UiEvent::InternalResponseUsage(*usage));
    }
    fn on_compaction(&mut self, folded: usize, summary_tokens: u64) {
        self.send(UiEvent::Compaction {
            folded,
            summary_tokens,
        });
    }
    fn on_continuation(&mut self, reason: ContinuationReason, attempt: usize, limit: usize) {
        self.send(UiEvent::Continuation {
            reason,
            attempt,
            limit,
        });
    }
    fn on_trim(&mut self, dropped: usize) {
        self.send(UiEvent::Trim { dropped });
    }
}

// ---------------------------------------------------------------------------
// App state (the editing/scroll/reducer logic is pure and unit-tested)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TurnMetadata {
    tool_calls: usize,
    /// Completed API traffic for this operator-visible assistant exchange.
    /// Input includes cache creation + cache reads when the provider reports them.
    tokens: Option<(u64, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConvKind {
    /// The startup ASCII banner, seeded once at the top (rendered verbatim).
    Banner,
    /// A dim system line in the conversation pane (e.g. the project-context load
    /// notice), redaction-routed at render time.
    Note,
    User,
    Thinking,
    /// One stable, live-updated metadata line between thinking and answer.
    TurnMetadata(TurnMetadata),
    /// A concise harness/provider event embedded in the chronological timeline.
    Activity(Role),
    Answer,
}

#[derive(Debug, Clone)]
struct ConvBlock {
    kind: ConvKind,
    text: String,
    /// Raw shell command associated with a blocked activity. It remains separate
    /// so every frame redacts the full value before making the visible preview.
    blocked_command: Option<String>,
    /// Generated paste-capsule labels that are safe to show in redacted mode. Only
    /// user blocks populated from [`InputSubmission`] carry these; authored text that
    /// merely resembles a capsule remains masked.
    safe_labels: Vec<String>,
}

/// One large bracketed paste held off-screen while its marker remains in the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PasteCapsule {
    marker: String,
    payload: String,
}

/// A submitted editor draft in its two deliberate forms: compact text for the local
/// conversation echo and exact full-fidelity text for every durable/model-facing sink.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InputSubmission {
    display: String,
    full: String,
    safe_labels: Vec<String>,
}

impl InputSubmission {
    fn plain(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            display: text.clone(),
            full: text,
            safe_labels: Vec::new(),
        }
    }

    /// Preserve only generated labels that survived a display-text transformation
    /// (for example `/xss-hunt <capsule>` becoming a skill-steering prompt).
    fn transformed(&self, display: String, full: String) -> Self {
        let safe_labels = self
            .safe_labels
            .iter()
            .filter(|label| display.contains(label.as_str()))
            .cloned()
            .collect();
        Self {
            display,
            full,
            safe_labels,
        }
    }
}

/// Idle = awaiting typed input; Running = an agent turn is in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Idle,
    Running,
}

/// A key's meaning, resolved by [`classify`] from the key + mode + whether the
/// input is empty. Pure, so the (notable) key model is unit-tested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// A quit *request* (idle Ctrl-C): the first arms a confirmation, a second
    /// consecutive one actually quits. See [`App::request_quit`]. This is the only
    /// quit path — there is no single-key immediate quit.
    RequestQuit,
    Cancel,
    Submit,
    ClearInput,
    ScrollUp(u16),
    ScrollDown(u16),
    /// Hand the raw key to the text editor (typing, backspace, cursor moves, …).
    Edit,
    None,
}

#[derive(Default)]
enum EscapeToCancel {
    #[default]
    Once,
    Twice {
        deadline: Option<Instant>,
    },
}

struct ApprovalRequest {
    prompt: String,
    reply: oneshot::Sender<bool>,
}

/// Agent-side handle for asking the operator a yes/no question inside the TUI.
/// The matching receiver is passed to [`run`] so raw-mode terminal ownership
/// stays entirely inside the UI driver.
pub struct TuiApprover {
    tx: mpsc::Sender<ApprovalRequest>,
}

/// UI-side half of [`TuiApprover`]. Its internals stay private so approval
/// requests can only be answered by Berserker's code-owned TUI surface.
pub struct TuiApprovalReceiver {
    rx: mpsc::Receiver<ApprovalRequest>,
}

pub fn approval_channel() -> (TuiApprover, TuiApprovalReceiver) {
    let (tx, rx) = mpsc::channel(1);
    (TuiApprover { tx }, TuiApprovalReceiver { rx })
}

#[async_trait::async_trait]
impl Approver for TuiApprover {
    async fn approve(&self, prompt: &str) -> bool {
        let (reply, answer) = oneshot::channel();
        let request = ApprovalRequest {
            prompt: prompt.to_string(),
            reply,
        };
        self.tx.send(request).await.is_ok() && answer.await.unwrap_or(false)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum PaletteScope {
    #[default]
    AllCommands,
    SkillsOnly,
}

/// The render model. `apply` folds loop events in; the editor + scroll are driven
/// by [`Action`]s. The interesting logic is testable without a terminal.
pub struct App {
    conversation: Vec<ConvBlock>,
    context: Option<(u64, Option<u64>, u64)>,
    /// Validated input/output composition of the latest provider context reading.
    /// Kept for typed reducer compatibility and validation; the footer deliberately
    /// uses cumulative `turn_io` instead of presenting this one-response split.
    context_split: Option<ContextSplit>,
    /// A provider measurement has won context precedence in the current visible
    /// assistant exchange. Reset at a new exchange or a real local fold.
    provider_context_for_turn: bool,
    mode: Mode,
    conv_scroll: u16,
    input: TextArea<'static>,
    /// Indices of the three live-updated assistant blocks for the current turn.
    /// Keeping them stable collapses many model/tool cycles into thinking → tool
    /// count → answer without losing the turn's chronological position.
    turn_thinking: Option<usize>,
    turn_metadata: Option<usize>,
    turn_answer: Option<usize>,
    /// True once a tool call/result occurred after streamed assistant answer text,
    /// so the next tool round's answer text starts on a fresh paragraph instead of
    /// gluing directly onto the previous round's last character.
    turn_answer_needs_break: bool,
    /// Render answer blocks as formatted markdown (off ⇒ raw text; `--no-markdown`).
    markdown: bool,
    /// Show `[thinking]` reasoning blocks. Off (`--no-thinking`, and the default under
    /// `--redacted`) hides them from the display — reasoning is the leakiest surface for a
    /// livestream — while the model + session store keep full fidelity.
    show_thinking: bool,
    /// Show the compact per-turn tool count. Failures follow this gate too, matching
    /// `--no-tools`; safety blocks remain visible regardless.
    show_tools: bool,
    /// Running-spinner frame index, advanced by a timer while a turn is in flight
    /// (see `run_turn`); indexes the active theme's `spinner` frames.
    spinner_frame: usize,
    /// Monotonic start of the operator-visible turn currently in flight. Internal
    /// assessment/compaction calls do not touch it.
    working_since: Option<Instant>,
    /// The redaction chokepoint. When on, every rendered agent-sourced line routes
    /// through it (whole-line, markdown bypassed) and the title gains the badge;
    /// off ⇒ pure pass-through. Shared (`Arc`) so it is the one sink for the TUI.
    channel: Arc<RedactionChannel>,
    /// Cumulative token usage across the session's turns, for the footer's running
    /// cost estimate. Summed as each turn completes (see the run loop).
    usage: Usage,
    /// The model id, used to price HTTP `usage` and provisional SDK responses.
    /// Empty in `App::default`/tests (⇒ no estimated cost); set by [`run`] from
    /// the config.
    model: String,
    /// Authoritative provider-reported cumulative run spend. `Some(0.0)` seeds a
    /// cost-reporting provider before its first completed turn; every later event
    /// replaces it rather than being added (the SDK value is already cumulative).
    provider_cost_usd: Option<f64>,
    /// A cost-reporting provider call is in flight. Before response counters
    /// arrive—or when their rate is unknown—the footer labels the exact increment
    /// pending; otherwise it renders the moving approximate total.
    provider_cost_pending: bool,
    /// Sum of individual SDK responses since the last exact cost settlement.
    /// Kept separate from `turn_usage` so provisional counters cannot enter
    /// token metadata or authoritative session accounting.
    pending_response_usage: ResponseUsage,
    /// API input/output traffic for the current (or most recently settled)
    /// operator-visible turn. Provisional unique SDK responses accumulate here
    /// while work is live; final provider [`Usage`] replaces them atomically.
    /// It survives the idle boundary and resets only when the next visible turn
    /// begins. Hidden assessment/compaction traffic never enters this field.
    turn_io: Usage,
    /// Optional session-log tee (`--log`). Every applied event is mirrored here
    /// (redacted inside the sink); typed turns + per-turn token totals are logged
    /// explicitly. `None` ⇒ no logging.
    log: Option<LogSink>,
    /// Autonomous loop mode (the `loop` subcommand): the orchestrator auto-advances
    /// iterations on a budget instead of waiting for typed input. Drives the
    /// input-pane status line, the footer hint, and the title label. `false` in
    /// interactive `run`/`resume`.
    auto: bool,
    /// Autonomous *hunt* mode (the `hunt` subcommand): auto mode driven by the
    /// code-owned stop engine (assess → verdict → pivot/act/continue/done) rather
    /// than a plain budget loop. Only changes labels (title/pane); the driver logic
    /// lives in [`run`]. `false` for `loop` and interactive runs.
    hunt: bool,
    /// A short status line for auto mode (e.g. "iteration 3 — running", "sleeping
    /// 300s — Ctrl-C stops"), shown in the input pane. `None` in interactive mode.
    status: Option<String>,
    /// The slash-command registry (built-ins + one per discovered skill). Empty ⇒ the
    /// palette never opens (e.g. `App::default`/tests). Set by [`run`] from the config.
    commands: Vec<SlashCommand>,
    /// `/` browses every command; `/skills` switches the same popup into a skills-only
    /// view until it is invoked or dismissed.
    palette_scope: PaletteScope,
    /// The highlighted row in the open palette (into the filtered matches).
    palette_sel: usize,
    /// The current turn's running token usage (updated live via `on_usage`), shown
    /// in the footer cost **on top of** `usage` (completed turns) so the estimate
    /// climbs during a long multi-step turn, not only when it ends. Reset at each
    /// turn boundary (the authoritative turn total is folded into `usage` there).
    turn_usage: Usage,
    /// Idle quit-confirmation state: `true` after a first Ctrl-C, so a second
    /// consecutive Ctrl-C exits and any other key cancels. See [`App::request_quit`].
    quit_armed: bool,
    escape_to_cancel: EscapeToCancel,
    approval: Option<ApprovalRequest>,
    /// A transient in-progress notice (e.g. a manual `/compact` fold) shown as an
    /// animated line at the bottom of the unified timeline. `None` = nothing in
    /// progress. Static label text only (no target data).
    busy_note: Option<String>,
    /// Sent-message history (oldest→newest), for shell-style Up/Down recall in the
    /// input box. Only the operator's typed submissions land here (not goal seeds or
    /// injected Telegram turns).
    history: Vec<String>,
    /// Position in `history` while cycling with Up/Down; `None` = editing the live
    /// draft (not browsing). Reset on submit / clear.
    history_pos: Option<usize>,
    /// The live draft stashed when cycling begins, restored when Down returns past the
    /// newest entry. This is the expanded full-fidelity form; restoration re-capsules
    /// it so a large draft never floods the editor.
    history_draft: String,
    /// Large bracketed-paste payloads currently referenced by generated markers in
    /// `input`. Payloads live only in memory until submission and never enter a frame.
    paste_capsules: Vec<PasteCapsule>,
    /// Monotonic per-App id used to make capsule markers unambiguous within a draft.
    next_paste_capsule_id: u64,
    /// Last diagnostic writer health shown in the alternate screen. A mid-run
    /// disk failure/cap transition is surfaced once instead of disappearing on
    /// stderr behind the TUI.
    diagnostic_availability: Option<crate::diagnostics::Availability>,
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
            context: None,
            context_split: None,
            provider_context_for_turn: false,
            mode: Mode::Running, // the initial task runs first
            conv_scroll: 0,
            input: fresh_input(),
            turn_thinking: None,
            turn_metadata: None,
            turn_answer: None,
            turn_answer_needs_break: false,
            markdown: true,
            show_thinking: true,
            show_tools: true,
            spinner_frame: 0,
            working_since: None,
            channel: Arc::new(RedactionChannel::disabled()),
            usage: Usage::default(),
            model: String::new(),
            provider_cost_usd: None,
            provider_cost_pending: false,
            pending_response_usage: ResponseUsage::default(),
            turn_io: Usage::default(),
            log: None,
            auto: false,
            hunt: false,
            status: None,
            commands: Vec::new(),
            palette_scope: PaletteScope::AllCommands,
            palette_sel: 0,
            turn_usage: Usage::default(),
            quit_armed: false,
            escape_to_cancel: EscapeToCancel::default(),
            approval: None,
            busy_note: None,
            history: Vec::new(),
            history_pos: None,
            history_draft: String::new(),
            paste_capsules: Vec::new(),
            next_paste_capsule_id: 1,
            diagnostic_availability: None,
        }
    }
}

fn discard_pending_approval(app: &mut App, approvals: &mut TuiApprovalReceiver) {
    app.approval = None;
    while approvals.rx.try_recv().is_ok() {}
}

impl App {
    pub fn new() -> Self {
        Self::default()
    }

    fn begin_provider_cost_pending(&mut self) {
        self.pending_response_usage = ResponseUsage::default();
        self.provider_cost_pending = self.provider_cost_usd.is_some();
    }

    fn end_provider_cost_pending(&mut self) {
        self.provider_cost_pending = false;
        self.pending_response_usage = ResponseUsage::default();
    }

    /// Advance the Running spinner one frame (driven by a timer while a turn runs).
    fn tick_spinner(&mut self) {
        self.spinner_frame = self.spinner_frame.wrapping_add(1);
    }

    fn start_working(&mut self, now: Instant) {
        self.working_since = Some(now);
    }

    fn stop_working(&mut self) {
        self.working_since = None;
    }

    /// The current spinner frame glyph, from the active theme.
    fn spinner(&self) -> &'static str {
        crate::style::active().spinner_frame(self.spinner_frame)
    }

    /// Handle an idle Ctrl-C. The first press arms a confirmation (the footer then
    /// reads "press Ctrl-C again to quit") and returns `false`; a second
    /// **consecutive** press returns `true`, telling the run loop to exit. Any other
    /// key calls [`App::disarm_quit`] first, so the two presses must be consecutive —
    /// a stray Ctrl-C can't later combine with another to kill the session.
    fn request_quit(&mut self) -> bool {
        if self.quit_armed {
            true
        } else {
            self.quit_armed = true;
            false
        }
    }

    /// Cancel a pending quit confirmation (invoked on any key other than a second
    /// consecutive Ctrl-C). A no-op when nothing is armed.
    fn disarm_quit(&mut self) {
        self.quit_armed = false;
    }

    fn running_action(&mut self, key: KeyEvent, now: Instant) -> Action {
        if let EscapeToCancel::Twice { deadline } = &mut self.escape_to_cancel {
            if key.code == KeyCode::Esc {
                if key.kind != KeyEventKind::Press {
                    return Action::None;
                }
                if deadline.take().is_some_and(|until| now < until) {
                    return Action::Cancel;
                }
                *deadline = Some(now + ESC_CANCEL_WINDOW);
                return Action::None;
            }
            *deadline = None;
        }
        classify(key, Mode::Running, true)
    }

    /// Fold one loop event into the state.
    pub fn apply(&mut self, ev: UiEvent) {
        // Mirror the event into the session log first (it redacts internally), so
        // the transcript retains full tool detail even though the live timeline only
        // shows a compact count. Borrow ends before the display state updates below.
        if let Some(l) = self.log.as_mut() {
            match &ev {
                UiEvent::Reasoning(t) => l.on_reasoning(t),
                UiEvent::Content(t) => l.on_content(t),
                UiEvent::ToolCall { name, args } => l.on_tool_call(name, args),
                UiEvent::ToolResult { name, result, ok } => l.on_tool_result(name, result, *ok),
                UiEvent::Blocked { name, reason } => l.on_blocked(name, reason),
                UiEvent::BlockedCommand { name, reason, .. } => l.on_blocked(name, reason),
                UiEvent::ContextEstimate {
                    used,
                    threshold,
                    window,
                } => l.on_context(*used, *threshold, *window, None),
                UiEvent::Context {
                    used,
                    threshold,
                    window,
                    split,
                } => l.on_context(*used, *threshold, *window, *split),
                UiEvent::Compaction {
                    folded,
                    summary_tokens,
                } => l.on_compaction(*folded, *summary_tokens),
                UiEvent::Continuation {
                    reason,
                    attempt,
                    limit,
                } => l.on_continuation(*reason, *attempt, *limit),
                UiEvent::Trim { dropped } => l.on_trim(*dropped),
                UiEvent::CostWarning { .. }
                | UiEvent::Refusal { .. }
                | UiEvent::ProviderCost { .. } => {}
                // Token totals are logged at the authoritative turn boundary;
                // provisional usage is display-only.
                UiEvent::Usage(_)
                | UiEvent::ResponseUsage(_)
                | UiEvent::InternalResponseUsage(_) => {}
            }
        }
        match ev {
            UiEvent::Reasoning(t) => self.append_turn_reasoning(&t),
            UiEvent::Content(t) => self.append_turn_answer(&t),
            UiEvent::ToolCall { .. } => {
                if self.turn_answer.is_some() {
                    self.turn_answer_needs_break = true;
                }
                if self.show_tools {
                    self.record_tool_call();
                }
            }
            UiEvent::ToolResult { name, result, ok } => {
                if self.turn_answer.is_some() {
                    self.turn_answer_needs_break = true;
                }
                // Routine successful output is already available to the model, session,
                // and optional transcript log. Only failures need a live timeline line.
                if !ok && self.show_tools {
                    // Timeout results may carry useful partial output for the model and
                    // transcript. Keep the live timeline to the typed summary line.
                    let summary = result.lines().next().unwrap_or(result.trim()).trim();
                    self.act(
                        Role::Error,
                        format!("{name} failed  {}", one_line(summary, 160)),
                    );
                }
            }
            UiEvent::Blocked { name, reason } => {
                self.act(Role::Blocked, format!("{name} blocked  {reason}"))
            }
            UiEvent::BlockedCommand {
                name,
                reason,
                command,
            } => self.blocked_command(name, reason, command),
            UiEvent::ContextEstimate {
                used,
                threshold,
                window,
            } => {
                if !self.provider_context_for_turn {
                    self.context = Some((used, threshold, window));
                    self.context_split = None;
                }
            }
            UiEvent::Context {
                used,
                threshold,
                window,
                split,
            } => {
                self.context = Some((used, threshold, window));
                self.context_split = split.and_then(|split| {
                    ContextSplit::checked(used, split.input_tokens, split.output_tokens)
                });
                self.provider_context_for_turn = true;
            }
            UiEvent::Compaction {
                folded,
                summary_tokens,
            } => {
                self.provider_context_for_turn = false;
                self.context_split = None;
                self.act(
                    Role::Dim,
                    format!(
                        "compacted {folded} msg(s) → ~{} tok",
                        fmt_tokens(summary_tokens)
                    ),
                );
            }
            UiEvent::Continuation {
                reason,
                attempt,
                limit,
            } => self.act(
                Role::Error,
                format!("{}; continuing ({attempt}/{limit})", reason.label()),
            ),
            UiEvent::Trim { dropped } => self.act(
                Role::Error,
                format!("trimmed {dropped} oldest msg(s) to fit"),
            ),
            UiEvent::CostWarning {
                percent,
                spent_usd,
                cap_usd,
            } => self.act(
                Role::Usage,
                format!("cost {percent}% of cap — ${spent_usd:.2} of ${cap_usd:.2}"),
            ),
            UiEvent::Refusal { category } => self.act(
                Role::Blocked,
                format!("model refusal (category: {category})"),
            ),
            // The turn's running usage drives both the live footer estimate and the
            // stable metadata line. Updating in place keeps it before an answer even
            // when final usage arrives after streamed content.
            UiEvent::Usage(u) => {
                self.turn_usage = u;
                self.turn_io = u;
                self.record_turn_usage(u);
            }
            UiEvent::ResponseUsage(u) => {
                add_response_usage(&mut self.pending_response_usage, &u);
                add_response_io(&mut self.turn_io, &u);
                self.provider_cost_pending = self.provider_cost_usd.is_some();
            }
            UiEvent::InternalResponseUsage(u) => {
                add_response_usage(&mut self.pending_response_usage, &u);
                self.provider_cost_pending = self.provider_cost_usd.is_some();
            }
            UiEvent::ProviderCost { spent_usd } => {
                self.provider_cost_usd = Some(spent_usd);
                self.provider_cost_pending = false;
                self.pending_response_usage = ResponseUsage::default();
            }
        }
        self.refresh_diagnostic_status();
    }

    /// Start a new assistant turn. Tool and text blocks are updated in place while
    /// the turn runs, so repeated model ↔ tool cycles render as one compact group.
    fn begin_assistant_turn(&mut self) {
        self.turn_thinking = None;
        self.turn_metadata = None;
        self.turn_answer = None;
        self.turn_answer_needs_break = false;
        self.provider_context_for_turn = false;
        self.turn_io = Usage::default();
        self.conv_scroll = 0;
    }

    fn append_turn_reasoning(&mut self, text: &str) {
        if let Some(index) = self.turn_thinking
            && let Some(block) = self.conversation.get_mut(index)
            && block.kind == ConvKind::Thinking
        {
            block.text.push_str(text);
            return;
        }
        // Providers normally emit reasoning before tools, but keep the grouped
        // layout deterministic even if events arrive in a different order.
        let index = self
            .turn_metadata
            .into_iter()
            .chain(self.turn_answer)
            .min()
            .unwrap_or(self.conversation.len())
            .min(self.conversation.len());
        self.insert_turn_block(index, ConvKind::Thinking, text.to_string());
        self.turn_thinking = Some(index);
    }

    fn insert_turn_block(&mut self, index: usize, kind: ConvKind, text: String) {
        for slot in [
            &mut self.turn_thinking,
            &mut self.turn_metadata,
            &mut self.turn_answer,
        ] {
            if let Some(existing) = slot.as_mut()
                && *existing >= index
            {
                *existing = existing.saturating_add(1);
            }
        }
        self.conversation.insert(
            index,
            ConvBlock {
                kind,
                text,
                blocked_command: None,
                safe_labels: Vec::new(),
            },
        );
    }

    fn append_turn_answer(&mut self, text: &str) {
        if let Some(index) = self.turn_answer
            && let Some(block) = self.conversation.get_mut(index)
            && block.kind == ConvKind::Answer
        {
            if self.turn_answer_needs_break && !text.is_empty() {
                self.turn_answer_needs_break = false;
                if !block.text.is_empty() && !block.text.ends_with('\n') && !text.starts_with('\n')
                {
                    block.text.push_str("\n\n");
                }
            }
            block.text.push_str(text);
            return;
        }
        self.turn_answer_needs_break = false;
        self.conversation.push(ConvBlock {
            kind: ConvKind::Answer,
            text: text.to_string(),
            blocked_command: None,
            safe_labels: Vec::new(),
        });
        self.turn_answer = Some(self.conversation.len() - 1);
    }

    fn record_tool_call(&mut self) {
        if let Some(index) = self.turn_metadata
            && let Some(block) = self.conversation.get_mut(index)
            && let ConvKind::TurnMetadata(metadata) = &mut block.kind
        {
            metadata.tool_calls = metadata.tool_calls.saturating_add(1);
            return;
        }
        let index = self
            .turn_answer
            .unwrap_or(self.conversation.len())
            .min(self.conversation.len());
        self.insert_turn_block(
            index,
            ConvKind::TurnMetadata(TurnMetadata {
                tool_calls: 1,
                tokens: None,
            }),
            String::new(),
        );
        self.turn_metadata = Some(index);
    }

    fn record_turn_usage(&mut self, usage: Usage) {
        let input = usage.prompt_tokens;
        let output = usage.completion_tokens;
        let has_usage = input > 0
            || output > 0
            || usage.total_tokens > 0
            || usage.prompt_cache_hit_tokens > 0
            || usage.prompt_cache_miss_tokens > 0;
        if !has_usage {
            return;
        }
        if let Some(index) = self.turn_metadata
            && let Some(block) = self.conversation.get_mut(index)
            && let ConvKind::TurnMetadata(metadata) = &mut block.kind
        {
            metadata.tokens = Some((input, output));
            return;
        }
        let index = self
            .turn_answer
            .unwrap_or(self.conversation.len())
            .min(self.conversation.len());
        self.insert_turn_block(
            index,
            ConvKind::TurnMetadata(TurnMetadata {
                tool_calls: 0,
                tokens: Some((input, output)),
            }),
            String::new(),
        );
        self.turn_metadata = Some(index);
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
            blocked_command: None,
            safe_labels: Vec::new(),
        });
    }

    /// Record the operator's typed turn in the transcript view.
    fn push_user(&mut self, text: &str) {
        self.push_user_display(text, Vec::new());
    }

    /// Record a compact operator turn, retaining only the generated labels that may
    /// remain visible when the rest of the user-authored echo is wholesale-masked.
    fn push_user_display(&mut self, text: &str, safe_labels: Vec<String>) {
        self.begin_assistant_turn();
        self.conversation.push(ConvBlock {
            kind: ConvKind::User,
            text: text.to_string(),
            blocked_command: None,
            safe_labels,
        });
        self.conv_scroll = 0; // jump to the bottom on a new turn
    }

    /// Seed the startup ASCII banner as the first conversation block. The pre-alt-screen
    /// stderr copy (see `main.rs`) is hidden by the alternate screen, so the operator
    /// never saw the art inside the TUI; render it here instead. No-op if `art` is blank.
    fn push_banner(&mut self, art: &str) {
        let art = art.trim_matches('\n');
        if art.is_empty() {
            return;
        }
        self.conversation.push(ConvBlock {
            kind: ConvKind::Banner,
            text: art.to_string(),
            blocked_command: None,
            safe_labels: Vec::new(),
        });
    }

    /// Push a dim system line into the conversation pane (e.g. the project-context load
    /// notice). No-op if blank.
    fn push_note_conv(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        self.conversation.push(ConvBlock {
            kind: ConvKind::Note,
            text: text.to_string(),
            blocked_command: None,
            safe_labels: Vec::new(),
        });
    }

    /// Push one concise operational event into the chronological conversation.
    fn act(&mut self, role: Role, body: String) {
        self.conversation.push(ConvBlock {
            kind: ConvKind::Activity(role),
            text: body,
            blocked_command: None,
            safe_labels: Vec::new(),
        });
    }

    fn blocked_command(&mut self, name: String, reason: String, command: String) {
        self.conversation.push(ConvBlock {
            kind: ConvKind::Activity(Role::Blocked),
            text: format!("{name} blocked  {reason}"),
            blocked_command: Some(command),
            safe_labels: Vec::new(),
        });
    }

    fn note(&mut self, role: Role, text: impl Into<String>) {
        let text = text.into();
        if let Some(log) = self.log.as_mut() {
            log.log_harness_note(&text);
        }
        crate::diagnostics::emit(
            crate::diagnostics::EventKind::HarnessNote,
            crate::diagnostics::Fields::new(),
        );
        self.act(role, text);
        self.refresh_diagnostic_status();
    }

    /// Surface the default diagnostic destination inside the alternate screen.
    /// The stderr startup line is hidden while the TUI owns the terminal.
    fn note_diagnostic_status(&mut self) {
        let Some(status) = crate::diagnostics::status() else {
            return;
        };
        self.note_diagnostic_status_value(status);
    }

    fn note_diagnostic_status_value(&mut self, status: crate::diagnostics::Status) {
        let role = match status.availability {
            crate::diagnostics::Availability::Active
            | crate::diagnostics::Availability::Disabled => Role::Dim,
            crate::diagnostics::Availability::Unavailable
            | crate::diagnostics::Availability::WriteFailed
            | crate::diagnostics::Availability::Capped => Role::Error,
        };
        self.diagnostic_availability = Some(status.availability);
        self.note(role, status.startup_line());
    }

    fn refresh_diagnostic_status(&mut self) {
        let Some(status) = crate::diagnostics::status() else {
            return;
        };
        if self.diagnostic_availability == Some(status.availability) {
            return;
        }
        self.diagnostic_availability = Some(status.availability);
        if !matches!(
            status.availability,
            crate::diagnostics::Availability::WriteFailed
                | crate::diagnostics::Availability::Capped
                | crate::diagnostics::Availability::Unavailable
        ) {
            return;
        }
        let line = status.startup_line();
        if let Some(log) = self.log.as_mut() {
            log.log_harness_note(&line);
            log.flush_turn();
        }
        self.act(Role::Error, line);
    }

    /// Log an operator turn to the session transcript (wholesale-masked in the sink
    /// when redacting), if logging.
    fn log_user_turn(&mut self, text: &str) {
        if let Some(l) = self.log.as_mut() {
            l.log_user(text);
        }
    }

    /// End-of-turn log flush: record the turn's token totals (when the turn
    /// produced usage), then flush the pending block + writer so a crash keeps the
    /// transcript up to here.
    fn log_turn_end(&mut self, usage: Option<&Usage>) {
        let model = self.model.clone();
        if let Some(l) = self.log.as_mut() {
            if let Some(u) = usage {
                l.log_tokens(u, &model);
            }
            l.flush_turn();
        }
    }

    fn input_empty(&self) -> bool {
        self.input.lines().iter().all(|l| l.is_empty())
    }

    /// The compact text currently visible in the editor.
    fn visible_input(&self) -> String {
        self.input.lines().join("\n")
    }

    /// Expand capsule markers found in `visible` exactly once. Scanning only the
    /// original visible string is intentional: marker-looking bytes inside a pasted
    /// payload are data and must never recursively expand another capsule.
    fn expand_paste_capsules(&self, visible: &str) -> String {
        let mut expanded = String::with_capacity(visible.len());
        let mut cursor = 0;
        while cursor < visible.len() {
            let next = self
                .paste_capsules
                .iter()
                .filter_map(|capsule| {
                    visible[cursor..]
                        .find(&capsule.marker)
                        .map(|offset| (cursor + offset, capsule))
                })
                .min_by_key(|(at, _)| *at);
            let Some((at, capsule)) = next else {
                expanded.push_str(&visible[cursor..]);
                break;
            };
            expanded.push_str(&visible[cursor..at]);
            expanded.push_str(&capsule.payload);
            cursor = at + capsule.marker.len();
        }
        expanded
    }

    /// Snapshot the editor without consuming it.
    fn input_submission(&self) -> InputSubmission {
        let display = self.visible_input();
        let full = self.expand_paste_capsules(&display);
        let safe_labels = self
            .paste_capsules
            .iter()
            .filter(|capsule| display.contains(&capsule.marker))
            .map(|capsule| capsule.marker.clone())
            .collect();
        InputSubmission {
            display,
            full,
            safe_labels,
        }
    }

    /// Take both forms of the typed draft and release every in-memory paste payload.
    fn take_input(&mut self) -> InputSubmission {
        let submission = self.input_submission();
        self.input = fresh_input();
        self.paste_capsules.clear();
        self.palette_scope = PaletteScope::AllCommands;
        submission
    }

    fn clear_input(&mut self) {
        self.input = fresh_input();
        self.paste_capsules.clear();
        self.palette_scope = PaletteScope::AllCommands;
        self.history_pos = None; // stop browsing history on a clear
        self.history_draft.clear();
    }

    /// Reset the conversation to a fresh context (`/clear`): drop the on-screen
    /// timeline, reset scroll and the context gauge, clear the input, and leave a
    /// marker. The model context (`messages`) is cleared by the run loop; the agent's
    /// system prompt is separate and survives, so the next turn starts clean.
    fn clear_conversation(&mut self) {
        self.conversation.clear();
        self.begin_assistant_turn();
        self.context = None;
        self.context_split = None;
        self.provider_context_for_turn = false;
        self.clear_input();
        self.push_note_conv("— context cleared —");
    }

    /// Feed a raw key to the text editor.
    fn edit(&mut self, key: KeyEvent) {
        self.input.input(Event::Key(key));
        self.prune_paste_capsules();
    }

    /// Insert one bracketed paste. Small blocks retain the ordinary inline behavior;
    /// large blocks become an editable marker backed by an off-screen payload.
    fn paste(&mut self, data: &str) {
        let char_count = data.chars().count();
        if char_count < PASTE_CAPSULE_MIN_CHARS {
            self.input.insert_str(data);
            return;
        }
        let id = self.next_paste_capsule_id;
        self.next_paste_capsule_id = self.next_paste_capsule_id.saturating_add(1);
        let marker = format!("[pasted-{id}-{char_count}-chars]");
        self.input.insert_str(&marker);
        self.paste_capsules.push(PasteCapsule {
            marker,
            payload: data.to_string(),
        });
    }

    /// Drop a payload as soon as its complete marker is no longer present. A partial
    /// marker left after Backspace becomes ordinary authored text and cannot expand.
    fn prune_paste_capsules(&mut self) {
        let visible = self.visible_input();
        self.paste_capsules
            .retain(|capsule| visible.contains(&capsule.marker));
    }

    /// Replace the input box with full-fidelity text, cursor at the end (history
    /// recall/draft restore). Long entries are immediately re-capsulated; a leading
    /// slash-command token stays visible so recalled commands retain palette behavior.
    fn set_input(&mut self, text: &str) {
        self.input = fresh_input();
        self.paste_capsules.clear();
        self.palette_scope = PaletteScope::AllCommands;
        if text.chars().count() < PASTE_CAPSULE_MIN_CHARS {
            self.input.insert_str(text);
            return;
        }

        if text.starts_with('/')
            && let Some(split) = text.find(char::is_whitespace)
        {
            let (prefix, payload) =
                text.split_at(split + text[split..].chars().next().unwrap().len_utf8());
            self.input.insert_str(prefix);
            self.insert_capsule(payload);
            return;
        }
        self.insert_capsule(text);
    }

    /// Insert a capsule regardless of size (history recall may preserve a short slash
    /// prefix, leaving a payload just below the live-paste threshold).
    fn insert_capsule(&mut self, payload: &str) {
        let char_count = payload.chars().count();
        let id = self.next_paste_capsule_id;
        self.next_paste_capsule_id = self.next_paste_capsule_id.saturating_add(1);
        let marker = format!("[pasted-{id}-{char_count}-chars]");
        self.input.insert_str(&marker);
        self.paste_capsules.push(PasteCapsule {
            marker,
            payload: payload.to_string(),
        });
    }

    /// Record a submitted operator turn for Up/Down recall, and end any cycling. Skips
    /// blanks and a consecutive duplicate (shell-style). Returns `true` when a new entry
    /// was added, so the caller can persist it to the on-disk history.
    fn push_history(&mut self, text: &str) -> bool {
        self.history_pos = None;
        self.history_draft.clear();
        if text.trim().is_empty() {
            return false;
        }
        if self.history.last().map(String::as_str) == Some(text) {
            return false;
        }
        self.history.push(text.to_string());
        true
    }

    /// Is the editor cursor on the first / last line? Up recalls older history only at
    /// the top edge, Down newer only at the bottom edge, so a multi-line draft still
    /// navigates by cursor in between.
    fn input_at_first_line(&self) -> bool {
        self.input.cursor().0 == 0
    }
    fn input_at_last_line(&self) -> bool {
        self.input.cursor().0 + 1 >= self.input.lines().len()
    }

    /// Up: recall an older sent message. Stashes the live draft on the first step so
    /// Down can restore it. No-op with no history.
    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let pos = match self.history_pos {
            None => {
                self.history_draft = self.input_submission().full;
                self.history.len() - 1
            }
            Some(0) => 0, // already at the oldest
            Some(p) => p - 1,
        };
        self.history_pos = Some(pos);
        let entry = self.history[pos].clone();
        self.set_input(&entry);
    }

    /// Down: recall a newer sent message, or restore the live draft past the newest.
    /// No-op when not currently browsing.
    fn history_next(&mut self) {
        match self.history_pos {
            None => {}
            Some(p) if p + 1 < self.history.len() => {
                self.history_pos = Some(p + 1);
                let entry = self.history[p + 1].clone();
                self.set_input(&entry);
            }
            Some(_) => {
                self.history_pos = None;
                let draft = std::mem::take(&mut self.history_draft);
                self.set_input(&draft);
            }
        }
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
        self.prune_paste_capsules();
    }

    fn scroll(&mut self, delta: i32) {
        if delta >= 0 {
            self.conv_scroll = self.conv_scroll.saturating_add(delta as u16);
        } else {
            self.conv_scroll = self.conv_scroll.saturating_sub((-delta) as u16);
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

    /// Is the slash-command palette open? Only in interactive idle, when there are
    /// commands, and the (single-line) input starts with `/`.
    fn palette_open(&self) -> bool {
        self.mode == Mode::Idle
            && !self.commands.is_empty()
            && self.input.lines().len() == 1
            && self
                .input
                .lines()
                .first()
                .is_some_and(|l| l.starts_with('/'))
    }

    /// The filter query — the text after `/`, up to the first space.
    fn palette_query(&self) -> String {
        let line = self.input.lines().first().cloned().unwrap_or_default();
        let after = line.strip_prefix('/').unwrap_or("");
        if self.palette_scope == PaletteScope::SkillsOnly {
            return after
                .strip_prefix("skills")
                .unwrap_or(after)
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string();
        }
        after.split_whitespace().next().unwrap_or("").to_string()
    }

    /// The commands matching the current query (prefix then substring).
    fn palette_matches(&self) -> Vec<&SlashCommand> {
        let mut matches = slash::filter_commands(&self.commands, &self.palette_query());
        if self.palette_scope == PaletteScope::SkillsOnly {
            matches.retain(|command| command.kind == SlashKind::Skill);
        }
        matches
    }

    /// Move the palette selection (wrapping), clamped to the match count.
    fn palette_move(&mut self, delta: i32) {
        let n = self.palette_matches().len();
        if n == 0 {
            self.palette_sel = 0;
            return;
        }
        let cur = self.palette_sel.min(n - 1) as i32;
        self.palette_sel = (cur + delta).rem_euclid(n as i32) as usize;
    }

    /// Reset the selection to the top (after the filter changes on an edit).
    fn palette_reset(&mut self) {
        self.palette_sel = 0;
        if !self
            .input
            .lines()
            .first()
            .is_some_and(|line| line.starts_with('/'))
        {
            self.palette_scope = PaletteScope::AllCommands;
        }
    }

    /// Replace `/skills` with the skills-only browser. With no discovered skills,
    /// retain the old local warning instead of opening an empty popup.
    fn open_skills_palette(&mut self) {
        self.clear_input();
        if !self
            .commands
            .iter()
            .any(|command| command.kind == SlashKind::Skill)
        {
            self.note(Role::Prompt, slash::NO_SKILLS_GUIDANCE.to_string());
            return;
        }
        self.input.insert_str("/skills ");
        self.palette_scope = PaletteScope::SkillsOnly;
        self.palette_sel = 0;
    }

    /// Tab-complete the input to the selected command name (+ a trailing space).
    fn palette_complete(&mut self) {
        let name = {
            let matches = self.palette_matches();
            if matches.is_empty() {
                return;
            }
            matches[self.palette_sel.min(matches.len() - 1)]
                .name
                .clone()
        };
        self.clear_input();
        self.input.insert_str(format!("/{name} "));
    }

    /// Run the selected command (Enter). Returns what the run loop should do.
    fn palette_run(&mut self) -> PaletteRun {
        let draft = self.input_submission();
        let line = draft.display.lines().next().unwrap_or_default();
        // Resolve the selected command + its args (text after the first token).
        let resolved = {
            let matches = self.palette_matches();
            if matches.is_empty() {
                None
            } else {
                let cmd = matches[self.palette_sel.min(matches.len() - 1)].clone();
                let (display_args, full_args) = if self.palette_scope == PaletteScope::SkillsOnly {
                    (String::new(), String::new())
                } else {
                    let after = line.strip_prefix('/').unwrap_or("");
                    let display_args = after
                        .split_once(char::is_whitespace)
                        .map(|x| x.1)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let full_after = draft.full.strip_prefix('/').unwrap_or("");
                    let full_args = full_after
                        .split_once(char::is_whitespace)
                        .map(|x| x.1)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    (display_args, full_args)
                };
                Some((cmd, display_args, full_args))
            }
        };
        let Some((cmd, display_args, full_args)) = resolved else {
            if self.palette_scope == PaletteScope::SkillsOnly {
                return PaletteRun::Handled;
            }
            // No match ⇒ the typed `/`-line is not a command; send it verbatim.
            return PaletteRun::Submit(self.take_input());
        };
        let display_outcome = slash::run_command(&cmd, &display_args, &self.commands);
        let full_outcome = slash::run_command(&cmd, &full_args, &self.commands);
        match full_outcome {
            SlashOutcome::Quit => PaletteRun::Quit,
            SlashOutcome::BrowseSkills => {
                self.open_skills_palette();
                PaletteRun::Handled
            }
            SlashOutcome::ClearContext => {
                // Input is cleared as part of the context reset (handled in the run loop,
                // which also owns `messages`).
                PaletteRun::Clear
            }
            SlashOutcome::Note(n) => {
                self.clear_input();
                for l in n.lines() {
                    self.note(Role::Prompt, l.to_string());
                }
                PaletteRun::Handled
            }
            SlashOutcome::Steer(full) => {
                let _ = self.take_input(); // drop the command line; send the steer prompt
                let display = match display_outcome {
                    SlashOutcome::Steer(display) => display,
                    _ => full.clone(),
                };
                PaletteRun::Submit(draft.transformed(display, full))
            }
            SlashOutcome::StartGoal(full) => {
                let _ = self.take_input(); // drop the `/goal …` command line
                let display = match display_outcome {
                    SlashOutcome::StartGoal(display) => display,
                    _ => full.clone(),
                };
                PaletteRun::StartGoal(draft.transformed(display, full))
            }
            SlashOutcome::StartLoop {
                task: full,
                max_wall,
            } => {
                let _ = self.take_input(); // drop the `/loop …` command line
                let display = match display_outcome {
                    SlashOutcome::StartLoop { task, .. } => task,
                    _ => full.clone(),
                };
                PaletteRun::StartLoop {
                    task: draft.transformed(display, full),
                    max_wall,
                }
            }
            SlashOutcome::Compact => {
                let _ = self.take_input(); // drop the `/compact` command line
                PaletteRun::Compact
            }
            SlashOutcome::Schedule(req) => {
                let _ = self.take_input(); // drop the `/schedule …` command line
                PaletteRun::Schedule(req)
            }
            SlashOutcome::SendLiteral => PaletteRun::Submit(self.take_input()),
        }
    }
}

/// What [`App::palette_run`] resolved to, for the run loop to act on.
enum PaletteRun {
    Quit,
    /// Send this text to the model as a user turn.
    Submit(InputSubmission),
    /// Start a goal-driven hunt in this session (`/goal <text>`): the run loop flips into
    /// hunt mode and seeds the goal.
    StartGoal(InputSubmission),
    /// Start a plain loop in this session (`/loop <duration> <task>`): the run loop flips
    /// into loop mode (no stop engine), seeds the task, and runs until `max_wall` elapses.
    StartLoop {
        task: InputSubmission,
        max_wall: Duration,
    },
    /// Compact the conversation now (`/compact`): fold the settled prefix into a digest
    /// at the turn boundary, below the auto threshold.
    Compact,
    /// Manage scheduled jobs (`/schedule …`): the run loop runs the request against the
    /// schedule store and notes the result in the unified timeline.
    Schedule(ScheduleRequest),
    /// Reset the conversation (`/clear`): the run loop clears `messages` and the timeline.
    Clear,
    /// Already applied in place (a note printed / the input cleared).
    Handled,
}

/// Resolve a key to an [`Action`] given the mode and whether the input is empty.
/// Pure. Note the key model: once there is a text box, **`q` can't quit** — the only
/// quit is a *double* `Ctrl-C` while idle (see [`App::request_quit`]). `Esc` clears a
/// non-empty input and otherwise does nothing (it never quits); during a turn
/// `Ctrl-C`/`Esc` request cancellation (the chat can require confirmation for `Esc`).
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
            // Up/Down belong exclusively to input-history recall while idle.
            // PgUp/PgDn remain available for conversation scrolling during work.
            _ => Action::None, // typing and editor navigation wait for the turn boundary
        },
        Mode::Idle => {
            if ctrl && key.code == KeyCode::Char('c') {
                // Guarded: the run loop requires a second consecutive Ctrl-C to
                // actually exit (so a reflexive Ctrl-C doesn't kill the session).
                return Action::RequestQuit;
            }
            match key.code {
                // Esc clears a non-empty input; on an empty input it does NOTHING.
                // It is deliberately NOT a quit path — a stray Esc must never kill
                // the session (quitting is a double Ctrl-C only).
                KeyCode::Esc => {
                    if input_empty {
                        Action::None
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
                // There is only one scrollable timeline; Tab no longer switches panes
                // or inserts a literal tab into the message editor.
                KeyCode::Tab => Action::None,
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

/// Divide the screen into title, unified conversation timeline, input, and footer.
fn pane_areas(area: Rect) -> [Rect; 4] {
    Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(INPUT_HEIGHT),
        Constraint::Length(1),
    ])
    .areas(area)
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Role styling for the TUI, from the active theme (Phase 6a) — the same source the CLI
/// sink uses, so one `theme.toml` recolors both. (Decorative chrome — borders, the footer
/// dim, markdown emphasis — stays hardcoded for now; theming it is a 6b follow-on.)
fn role_style(role: Role) -> Style {
    crate::style::active().role(role).ratatui()
}

/// Clamp a from-bottom scroll to `[0, max]` and convert to a top offset that keeps
/// the view pinned to the bottom by default (scroll 0 ⇒ show the tail).
fn scroll_offset(total: usize, viewport: u16, from_bottom: u16) -> u16 {
    let max = (total as u16).saturating_sub(viewport);
    let from_bottom = from_bottom.min(max);
    max.saturating_sub(from_bottom)
}

fn conversation_text(app: &App) -> Text<'static> {
    // Redacted mode masks the **full logical line** (never per span), so a
    // sensitive token split across styled spans can't leak — and markdown is
    // bypassed for the same reason (its inline spans would defeat a per-line pass).
    let redacted = app.channel.is_on();
    let line_of = |l: &str| -> String {
        if redacted {
            app.channel.render(l)
        } else {
            l.to_string()
        }
    };
    let dim = Style::default().fg(Color::DarkGray);
    let mut lines: Vec<Line> = Vec::new();
    for block in &app.conversation {
        match block.kind {
            ConvKind::Banner => {
                // Static brand art (the tool name, no target data): rendered verbatim —
                // no glyph, no markdown, and NOT routed through the redactor (the path
                // detector would otherwise chew the `/_.../` art in redacted mode).
                for l in block.text.lines() {
                    lines.push(Line::styled(l.to_string(), dim));
                }
                lines.push(Line::raw(""));
            }
            ConvKind::Note => {
                // A dim system line (e.g. "loaded project context: …"). Redaction-routed
                // (filenames/paths mask when the channel is on, fail-closed).
                for l in block.text.lines() {
                    lines.push(Line::styled(line_of(l), dim));
                }
                lines.push(Line::raw(""));
            }
            ConvKind::User => {
                lines.push(Line::styled(
                    format!("you {}", crate::style::active().prompt_glyph),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
                for l in block.text.lines() {
                    // Operator free-text is masked **wholesale** here too — the same
                    // as the input box — NOT via the entity detector. Routing the
                    // echo through `channel.render()` would let typed prose (and any
                    // novel/unseeded target) through in plaintext the moment Enter is
                    // pressed, defeating the masked input box. Agent-sourced blocks
                    // (thinking/answer) still use the entity detector, so they stay
                    // readable; only the operator's own turns get the full mask.
                    let shown = if redacted {
                        mask_except_labels(l, &block.safe_labels)
                    } else {
                        l.to_string()
                    };
                    lines.push(Line::raw(shown));
                }
                lines.push(Line::raw(""));
            }
            ConvKind::Thinking => {
                // Hidden when thinking display is off (default under `--redacted`): the
                // reasoning stream is the leakiest surface for a livestream. Full fidelity
                // is still in the session store / log.
                if app.show_thinking {
                    lines.push(Line::styled("[thinking]", dim));
                    for l in block.text.lines() {
                        lines.push(Line::styled(line_of(l), dim));
                    }
                }
            }
            ConvKind::TurnMetadata(metadata) => {
                let glyph_role = if metadata.tool_calls > 0 {
                    Role::ToolCall
                } else {
                    Role::Usage
                };
                let mut spans = vec![Span::styled(
                    format!("{} ", glyph_role.glyph()),
                    role_style(glyph_role),
                )];
                if metadata.tool_calls > 0 {
                    let noun = if metadata.tool_calls == 1 {
                        "tool"
                    } else {
                        "tools"
                    };
                    spans.push(Span::styled(
                        format!("{} {noun} called", metadata.tool_calls),
                        role_style(Role::ToolCall),
                    ));
                }
                if let Some((input, output)) = metadata.tokens {
                    if metadata.tool_calls > 0 {
                        spans.push(Span::styled(" · ", dim));
                    }
                    spans.push(Span::styled(
                        format!(
                            "{} input · {} output",
                            fmt_tokens(input),
                            fmt_tokens(output)
                        ),
                        role_style(Role::Usage),
                    ));
                }
                lines.push(Line::from(spans));
            }
            ConvKind::Activity(role) => {
                // Operational notices share the chronology but remain visually
                // distinct. Redact the complete body before styling it.
                lines.push(Line::from(vec![
                    Span::styled(format!("{} ", role.glyph()), role_style(role)),
                    Span::styled(line_of(&block.text), role_style(role)),
                ]));
                if let Some(command) = &block.blocked_command {
                    // Redact the complete command first, then flatten and elide it.
                    // This order prevents a secret clipped at the preview boundary
                    // from escaping the presentation chokepoint.
                    let command = app.channel.render(command);
                    let preview = one_line(&command, crate::agent::BLOCKED_COMMAND_PREVIEW_CHARS);
                    lines.push(Line::styled(
                        format!("  command: {preview}"),
                        role_style(role),
                    ));
                }
            }
            ConvKind::Answer => {
                if redacted {
                    // Whole-line redacted plain (markdown bypassed, fail-closed).
                    for l in block.text.lines() {
                        lines.push(Line::raw(line_of(l)));
                    }
                } else if app.markdown {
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
    // A transient operation (currently manual compaction) stays pinned after the
    // durable timeline while it runs, then disappears when the operation settles.
    if let Some(note) = &app.busy_note {
        lines.push(Line::styled(
            format!("{} {note}", app.spinner()),
            role_style(Role::Prompt),
        ));
    }
    Text::from(lines)
}

fn footer_line(app: &App) -> Line<'static> {
    footer_line_at(app, Instant::now())
}

fn footer_line_at(app: &App, now: Instant) -> Line<'static> {
    // A pending quit confirmation (first idle Ctrl-C) takes over the hint and is
    // highlighted, so the operator sees that one more Ctrl-C exits.
    let compacting = app.busy_note.is_some();
    let quit_armed = !app.auto && app.mode == Mode::Idle && app.quit_armed;
    let cancel_armed = app.mode == Mode::Running
        && matches!(app.escape_to_cancel, EscapeToCancel::Twice { deadline: Some(until) } if now < until);
    // The spinner animates in every "running" state (a turn, or an auto loop/hunt iteration).
    let spin = app.spinner();
    let hint: String = if compacting {
        format!(" {spin} compacting · Enter queue · Ctrl-C/Esc cancel · PgUp/PgDn scroll ")
    } else if quit_armed {
        " press Ctrl-C again to quit · any other key cancels ".to_string()
    } else if cancel_armed {
        " press Esc again to cancel · Ctrl-C cancels immediately ".to_string()
    } else if app.auto {
        let kind = if app.hunt { "hunt" } else { "auto-loop" };
        match app.working_since {
            Some(started) => format!(
                " {spin} {kind} · Working for {} · Ctrl-C stop · PgUp/PgDn scroll ",
                fmt_working_elapsed(now.saturating_duration_since(started))
            ),
            None => format!(" {spin} {kind} · Ctrl-C stop · PgUp/PgDn scroll "),
        }
    } else {
        match app.mode {
            Mode::Idle => {
                " ↑/↓ history · Enter send · Ctrl-C ×2 quit · PgUp/PgDn scroll ".to_string()
            }
            Mode::Running => {
                let cancel_keys = match app.escape_to_cancel {
                    EscapeToCancel::Once => "Ctrl-C cancel",
                    EscapeToCancel::Twice { .. } => "Esc ×2 or Ctrl-C cancel",
                };
                let working = match app.working_since {
                    Some(started) => format!(
                        "Working for {}",
                        fmt_working_elapsed(now.saturating_duration_since(started))
                    ),
                    None => "Working".to_string(),
                };
                format!(" {spin} {working} · {cancel_keys} · PgUp/PgDn scroll ")
            }
        }
    };
    let hint_style = if compacting || quit_armed || cancel_armed {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    // Put the high-value live metrics first. Ratatui clips a long footer at the
    // right edge, so keyboard hints must yield to context and cost rather than
    // hiding them on an ordinary-width terminal.
    let mut spans = Vec::new();
    let mut has_metric = false;
    if let Some((used, _, window)) = app.context {
        let mut ctx = format!(" ctx {}", fmt_context_tokens(used));
        if window > 0 {
            let pct = used as f64 * 100.0 / window as f64;
            ctx.push_str(&format!(" . {pct:.1}%"));
        }
        spans.push(Span::styled(ctx, Style::default().fg(Color::DarkGray)));
        has_metric = true;
    }
    if app.turn_io.prompt_tokens > 0 || app.turn_io.completion_tokens > 0 {
        spans.push(Span::styled(
            format!(
                "{}turn I/O {} in / {} out",
                if has_metric { " . " } else { " " },
                fmt_tokens(app.turn_io.prompt_tokens),
                fmt_tokens(app.turn_io.completion_tokens)
            ),
            Style::default().fg(Color::DarkGray),
        ));
        has_metric = true;
    }
    // Prefer real cumulative provider spend (Mythos) over a static token-rate
    // estimate. While the next exact SDK result is pending, add the separately
    // accumulated per-response list-rate estimate and mark the combined number
    // approximate. For HTTP models, price completed turns (`usage`) plus the
    // current turn's running usage (`turn_usage`) using the existing rate card.
    // No target data — safe to leave unmasked, like context usage.
    let cost = if let Some(cost) = app.provider_cost_usd {
        if !app.pending_response_usage.is_empty() {
            crate::pricing::estimate_response_usd(&app.model, &app.pending_response_usage)
                .map(|pending| (cost + pending, true, false))
                .or(Some((cost, false, app.provider_cost_pending)))
        } else {
            Some((cost, false, app.provider_cost_pending))
        }
    } else {
        let mut priced = app.usage;
        add_usage(&mut priced, &app.turn_usage);
        crate::pricing::estimate_usd(&app.model, &priced).map(|cost| (cost, true, false))
    };
    if let Some((cost, estimated, pending)) = cost {
        // Cost gets its own highlight (yellow/gold) so it stands out from the dim
        // footer chrome. `~` distinguishes a rate-card estimate from SDK spend;
        // `+pending` is retained only when no honest numeric estimate is available.
        spans.push(Span::styled(
            format!(
                "{}{}${cost:.2}{}",
                if has_metric { " . " } else { " " },
                if estimated { "~" } else { "" },
                if pending { " +pending" } else { "" }
            ),
            Style::default().fg(Color::Yellow),
        ));
        has_metric = true;
    }
    let hint = if !has_metric {
        hint
    } else {
        format!(" .{}", hint)
    };
    spans.push(Span::styled(hint, hint_style));
    // Optional berserk-flavored status line (off unless `[theme].status_line` is set).
    if let Some(flavor) = &crate::style::active().status_line {
        spans.push(Span::styled(
            format!(". {flavor} "),
            Style::default().fg(Color::DarkGray),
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
        .alignment(Alignment::Center);
        frame.render_widget(msg, area);
        return;
    }

    let [title, body, input, footer] = pane_areas(area);

    // Title bar: name on the left, and the redaction badge on the right whenever
    // the channel is on (no code path hides it while redacting — pinned by a test).
    let title_line = Line::from(vec![
        Span::styled(
            " berserker ",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            if app.auto {
                if app.hunt { "hunt" } else { "loop" }
            } else {
                "run"
            },
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    frame.render_widget(Paragraph::new(title_line), title);
    if app.channel.is_on() {
        // Right-aligned over the same row: a short badge only paints the rightmost
        // cells, so it never collides with the (left) name. `redacted_glyph` is a
        // Phase 6 theming seam; the `⚠` is the default.
        let badge =
            Paragraph::new(Line::styled(" ⚠ REDACTED ", badge_style())).alignment(Alignment::Right);
        frame.render_widget(badge, title);
    }

    // The unified copy-heavy timeline stays borderless (box-drawing chars snag a
    // terminal selection of commands/PoCs; see `2b5be41`). Only the input pane keeps
    // a border.
    let [conv_head, conv_body] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(body);
    frame.render_widget(Paragraph::new(pane_header("conversation")), conv_head);
    let conv_para = Paragraph::new(conversation_text(app)).wrap(Wrap { trim: false });
    let offset = scroll_offset(
        conv_para.line_count(conv_body.width),
        conv_body.height,
        app.conv_scroll,
    );
    frame.render_widget(conv_para.scroll((offset, 0)), conv_body);

    // Input pane (bordered). In autonomous loop mode there is no editor (the operator
    // doesn't type) — show the loop status line instead. Interactive: the editor is shown
    // **unchanged whether idle or while a turn runs** — the message pane is never taken
    // over by a working notice; the only "busy" cue is the footer spinner at the bottom.
    let (in_title, in_focused): (&str, bool) = if app.auto {
        (if app.hunt { "hunt" } else { "auto-loop" }, false)
    } else {
        ("message", true)
    };
    let in_block = bordered_pane(in_title, in_focused);
    let in_body = in_block.inner(input);
    frame.render_widget(in_block, input);
    if app.auto {
        let dim = Style::default().fg(Color::DarkGray);
        let body = match app.mode {
            // No spinner in the hunt/loop pane — the footer spinner is the only busy
            // cue (mirrors the interactive message pane). Show live per-iteration
            // status when set, else a static label.
            Mode::Running => app.status.clone().unwrap_or_else(|| {
                format!(
                    "working · Ctrl-C stops the {}",
                    if app.hunt { "hunt" } else { "loop" }
                )
            }),
            Mode::Idle => app.status.clone().unwrap_or_else(|| in_title.to_string()),
        };
        frame.render_widget(Paragraph::new(body).style(dim), in_body);
    } else if app.channel.is_on() && !app.input_empty() {
        // Redacted: mask the operator's free-text **wholesale** (every char), not via the
        // entity detector — a novel, unseeded target is likeliest to appear here, so fail
        // closed. Generated capsule labels are safe UI metadata and remain readable;
        // partial/authored marker-like text is masked with everything else.
        let safe_labels = app
            .paste_capsules
            .iter()
            .map(|capsule| capsule.marker.clone())
            .collect::<Vec<_>>();
        let masked = Text::from(
            app.input
                .lines()
                .iter()
                .map(|l| Line::raw(mask_except_labels(l, &safe_labels)))
                .collect::<Vec<_>>(),
        );
        frame.render_widget(Paragraph::new(masked).wrap(Wrap { trim: false }), in_body);
    } else {
        frame.render_widget(&app.input, in_body);
    }

    frame.render_widget(Paragraph::new(footer_line(app)), footer);

    if let Some(approval) = &app.approval {
        let width = area.width.saturating_sub(4).min(100);
        let content = app.channel.render(&approval.prompt);
        let block = bordered_pane("Operator approval", true);
        let prompt = Paragraph::new(format!(
            "{content}\n\ny allow this path for the session · n deny"
        ))
        .wrap(Wrap { trim: false })
        .block(block);
        let height = prompt
            .line_count(width - 2)
            .min(usize::from(area.height - 2)) as u16;
        let rect = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, rect);
        frame.render_widget(prompt, rect);
    } else if app.palette_open() {
        render_palette(frame, app, input);
    }
}

/// Render the slash-command palette popup, anchored directly above `input_area`.
fn render_palette(frame: &mut ratatui::Frame, app: &App, input_area: Rect) {
    let area = frame.area();
    let matches = app.palette_matches();
    const MAX_ROWS: usize = 8;

    let mut lines: Vec<Line> = Vec::new();
    if matches.is_empty() {
        let empty = if app.palette_scope == PaletteScope::SkillsOnly {
            "no matching skill — keep typing or Esc"
        } else {
            "no matching command — Enter sends as a message"
        };
        lines.push(Line::styled(empty, Style::default().fg(Color::DarkGray)));
    } else {
        let sel = app.palette_sel.min(matches.len() - 1);
        let start = sel
            .saturating_sub(MAX_ROWS - 1)
            .min(matches.len().saturating_sub(MAX_ROWS));
        let end = (start + MAX_ROWS).min(matches.len());
        for (offset, c) in matches[start..end].iter().enumerate() {
            let i = start + offset;
            let selected = i == sel;
            let marker = if selected { "▸ " } else { "  " };
            let name_style = if selected {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            let tag = if c.kind == SlashKind::Skill {
                " ·skill"
            } else {
                ""
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{marker}/{}", c.name), name_style),
                Span::styled(tag, Style::default().fg(Color::Magenta)),
                Span::styled(
                    format!("  {}", one_line(&c.summary, 44)),
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
        }
        let above = start;
        let below = matches.len().saturating_sub(end);
        if above > 0 || below > 0 {
            lines.push(Line::styled(
                format!("  ↑ {above} above · ↓ {below} below"),
                Style::default().fg(Color::DarkGray),
            ));
        }
    }

    let height = (lines.len() as u16 + 2).min(area.height); // +2 for the border
    let width = area.width.saturating_sub(2).clamp(24, 64);
    let x = area.x + 1;
    let y = input_area.y.saturating_sub(height);
    let rect = Rect {
        x,
        y,
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(if app.palette_scope == PaletteScope::SkillsOnly {
            " / skills "
        } else {
            " / commands "
        });
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

/// A borderless header for the single scrollable conversation timeline.
fn pane_header(title: &str) -> Line<'static> {
    Line::from(Span::styled(
        title.to_string(),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ))
}

/// A bordered input/status pane whose title doubles as its active-state cue.
fn bordered_pane(title: &str, focused: bool) -> Block<'static> {
    let color = if focused {
        Color::Cyan
    } else {
        Color::DarkGray
    };
    let style = Style::default().fg(color).add_modifier(Modifier::BOLD);
    Block::default()
        .borders(Borders::ALL)
        .border_style(style)
        .title(Span::styled(format!(" {title} "), style))
}

/// Style for the `⚠ REDACTED` title-bar badge: a high-contrast danger block so a
/// redacted livestream is unmistakable. (Phase 6 moves this into the theme.)
fn badge_style() -> Style {
    Style::default()
        .fg(Color::White)
        .bg(Color::Red)
        .add_modifier(Modifier::BOLD)
}

/// Mask a line wholesale — one equal-length run of [`redact::REDACT_GLYPH`],
/// preserving width. Used for the redacted input box (operator free-text is masked
/// in full, not entity-detected; see the input-pane render).
fn mask_fully(line: &str) -> String {
    crate::redact::REDACT_GLYPH.repeat(line.chars().count())
}

/// Mask authored text wholesale while preserving structurally generated capsule
/// labels. Like paste expansion, this scans only the original line once.
fn mask_except_labels(line: &str, safe_labels: &[String]) -> String {
    let mut masked = String::with_capacity(line.len());
    let mut cursor = 0;
    while cursor < line.len() {
        let next = safe_labels
            .iter()
            .filter_map(|label| {
                line[cursor..]
                    .find(label)
                    .map(|offset| (cursor + offset, label))
            })
            .min_by_key(|(at, _)| *at);
        let Some((at, label)) = next else {
            masked.push_str(&mask_fully(&line[cursor..]));
            break;
        };
        masked.push_str(&mask_fully(&line[cursor..at]));
        masked.push_str(label);
        cursor = at + label.len();
    }
    masked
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
    fn new(keyboard_flags: KeyboardEnhancementFlags) -> Result<Self> {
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
        // Bracketed paste: supporting terminals deliver a paste as one
        // `Event::Paste(String)` instead of a burst of keystrokes, so a multi-line
        // paste (e.g. composed in an external editor) keeps its newlines and never
        // submits early on the first one. Widely supported (VTE/xterm/kitty/…);
        // terminals that don't understand it ignore the sequence and fall back to
        // keystrokes. Disabled again on teardown.
        crossterm::execute!(out, EnableBracketedPaste)?;
        if enhanced {
            crossterm::execute!(out, PushKeyboardEnhancementFlags(keyboard_flags))?;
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
    let _ = crossterm::execute!(io::stdout(), DisableBracketedPaste);
    let _ = disable_raw_mode();
    crossterm::execute!(io::stdout(), LeaveAlternateScreen)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// The multi-turn run loop
// ---------------------------------------------------------------------------

/// Autonomous loop configuration (`loop` subcommand): the budget the code-owned
/// [`Tracker`] enforces + an optional inter-iteration sleep. `None` ⇒ interactive
/// `run`/`resume` (wait for typed input between turns).
pub struct AutoConfig {
    pub budget: Budget,
    pub interval: Option<u64>,
    /// `true` ⇒ goal-driven **hunt** mode: between iterations the code-owned stop
    /// engine assesses progress and decides continue / pivot / act / done / blocked
    /// (+ a settlement write-up before a budget cutoff). `false` ⇒ plain `loop`
    /// (just re-run on the budget with the continue-nudge).
    pub hunt: bool,
}

/// Everything [`run`] needs beyond the agent + transcript. Bundled so the TUI entry
/// point stays within clippy's argument-count bar, and so the interactive
/// (`run`/`resume`) and autonomous (`loop`) callers share one shape.
pub struct TuiConfig {
    pub recorder: Option<Arc<dyn Recorder>>,
    /// Operator-approval requests from the running agent. Interactive run/resume
    /// sessions supply this; unattended loop/hunt sessions leave it `None` and
    /// retain the fail-closed denying approver.
    pub approvals: Option<TuiApprovalReceiver>,
    pub markdown: bool,
    /// Show `[thinking]` blocks in the conversation pane. `false` (e.g. the `--redacted`
    /// default) hides them from the display; the model + store keep full fidelity.
    pub show_thinking: bool,
    /// Show the compact per-turn tool count and concise tool failures.
    pub show_tools: bool,
    pub channel: Arc<RedactionChannel>,
    pub model: String,
    /// Seed an authoritative `$0.00` footer that provider cost events replace.
    /// False keeps the static `~$…` rate-card estimate behavior.
    pub provider_reports_cost: bool,
    pub log: Option<LogSink>,
    /// `Some` ⇒ autonomous loop mode (auto-advance on the budget); `None` ⇒ interactive.
    pub auto: Option<AutoConfig>,
    /// Allow commands in the palette that start or schedule unattended runs.
    pub allow_automation: bool,
    /// Discovered skills, for the slash-command palette (one `/<skill-name>` each).
    /// Empty ⇒ only the built-in commands; the palette still works.
    pub skills: Vec<SkillMeta>,
    /// Operator-notification sink (Slice 5g-ii): fires on findings banked (hunt mode)
    /// from inside the driver; the terminal push is done by the caller's `finalize_*`.
    /// Inactive (Telegram off / relay down) ⇒ every send is a no-op.
    pub notifier: crate::tools::telegram::Notifier,
    /// Inbound operator messages from the background Telegram poller (Slice 5g-iii),
    /// injected as a user turn when the TUI is idle. `None` ⇒ inbound off (never fires).
    pub tg_inbound: Option<mpsc::UnboundedReceiver<String>>,
    /// One-line startup note for the opt-in inbound poller (Slice 5g-iv): names the
    /// channel + poll interval + any discarded stale count, shown in the timeline so the
    /// enabled poller is never silent. `None` ⇒ inbound off (nothing shown).
    pub tg_startup_note: Option<String>,
    /// Persistent input-history file (shell-style Up/Down recall across sessions). Loaded
    /// at startup and appended on each typed submit. `None` ⇒ in-memory only (this
    /// session), e.g. when the data dir can't be resolved.
    pub history_path: Option<PathBuf>,
    /// One-line "loaded project context: …" notice (Slice 7b), shown as a dim system line
    /// in the conversation pane under the banner. `None` ⇒ no project context loaded.
    pub project_context_note: Option<String>,
    /// The schedule store (Slice 7c-ii), so the `/schedule` slash command can
    /// add/list/rm jobs. Schedules are global (the shared session DB), so this is passed
    /// even for a non-persisted bare session. `None` ⇒ `/schedule` reports unavailable.
    pub schedule_store: Option<Store>,
}

/// Summary accumulated across all turns of a TUI session.
#[derive(Debug, Default)]
pub struct TurnsSummary {
    pub usage: Usage,
    pub turns: usize,
    pub last_stop: Option<StopReason>,
    /// Run-cumulative real spend when the provider reports it (Mythos).
    pub cost_usd: Option<f64>,
    /// Refusal category when the last stop was `Refused`.
    pub refusal: Option<String>,
    /// Why the autonomy loop stopped (loop mode only; `None` in interactive runs).
    pub terminal: Option<LoopTerminal>,
    /// Completed loop iterations (loop mode only; excludes interactive follow-ups
    /// the operator runs after the loop hands control back).
    pub loop_iterations: u64,
    /// Evidence-backed findings the hunt stop engine banked (hunt mode only; `0`
    /// for `loop` / interactive runs).
    pub findings: u64,
    /// The TUI sends the autonomy end event immediately when auto mode stops,
    /// before it remains open for interactive follow-ups.
    pub terminal_notified: bool,
}

fn add_usage(acc: &mut Usage, u: &Usage) {
    acc.prompt_tokens += u.prompt_tokens;
    acc.completion_tokens += u.completion_tokens;
    acc.total_tokens += u.total_tokens;
    acc.prompt_cache_hit_tokens += u.prompt_cache_hit_tokens;
    acc.prompt_cache_miss_tokens += u.prompt_cache_miss_tokens;
}

fn add_response_usage(acc: &mut ResponseUsage, u: &ResponseUsage) {
    acc.uncached_input_tokens = acc
        .uncached_input_tokens
        .saturating_add(u.uncached_input_tokens);
    acc.output_tokens = acc.output_tokens.saturating_add(u.output_tokens);
    acc.cache_read_input_tokens = acc
        .cache_read_input_tokens
        .saturating_add(u.cache_read_input_tokens);
    acc.cache_creation_input_tokens = acc
        .cache_creation_input_tokens
        .saturating_add(u.cache_creation_input_tokens);
    acc.cache_creation_5m_input_tokens = acc
        .cache_creation_5m_input_tokens
        .saturating_add(u.cache_creation_5m_input_tokens);
    acc.cache_creation_1h_input_tokens = acc
        .cache_creation_1h_input_tokens
        .saturating_add(u.cache_creation_1h_input_tokens);
}

fn add_response_io(acc: &mut Usage, u: &ResponseUsage) {
    let input = u
        .uncached_input_tokens
        .saturating_add(u.cache_read_input_tokens)
        .saturating_add(u.cache_creation_input_tokens);
    acc.prompt_tokens = acc.prompt_tokens.saturating_add(input);
    acc.completion_tokens = acc.completion_tokens.saturating_add(u.output_tokens);
    acc.total_tokens = acc.prompt_tokens.saturating_add(acc.completion_tokens);
}

/// Record a typed operator submission for Up/Down recall: add it to the in-memory ring
/// and, if a new entry, append it to the persistent history file (best-effort — a write
/// error warns, never breaks the session). Only genuinely *typed* turns flow here, not
/// goal seeds or injected Telegram messages.
fn record_input(app: &mut App, path: &Option<PathBuf>, text: &str) {
    if app.push_history(text)
        && let Some(p) = path
        && let Err(e) = crate::history::append(p, text)
    {
        tracing::warn!(error = %e, "failed to persist input history");
    }
}

/// Submit one operator turn: echo it in the transcript, register it with the
/// redaction channel (so the model quoting it back stays masked), log it, record it,
/// and append it to the request. Shared by the plain Enter path and the slash-command
/// palette (a skill steer / a literal `/`-line send both flow through here). The
/// caller sets `pending_turn = true` to run it.
fn submit_turn(
    app: &mut App,
    recorder: &Option<Arc<dyn Recorder>>,
    messages: &mut Vec<Message>,
    submission: InputSubmission,
) {
    let InputSubmission {
        display,
        full,
        safe_labels,
    } = submission;
    app.push_user_display(&display, safe_labels);
    app.channel.note_operator_input(&full);
    app.log_user_turn(&full);
    let m = Message::user(full);
    if let Some(r) = recorder {
        r.on_message(&m);
    }
    messages.push(m);
}

/// Promote the oldest follow-up captured during manual compaction into the normal
/// submission path. Returning `true` tells the driver to start exactly one turn;
/// the next queued item remains isolated until that turn settles.
fn submit_next_queued_turn(
    queued: &mut VecDeque<InputSubmission>,
    app: &mut App,
    recorder: &Option<Arc<dyn Recorder>>,
    messages: &mut Vec<Message>,
) -> bool {
    let Some(submission) = queued.pop_front() else {
        return false;
    };
    submit_turn(app, recorder, messages, submission);
    true
}

/// Execute a `/schedule` request (Slice 7c-ii) against the global schedule store and
/// return the lines to show in the unified timeline. Mirrors the `berserker schedule`
/// subcommand, but returns messages instead of printing (the TUI owns the screen).
/// Add is one-shot only here (budget/interval flags go through the subcommand).
fn run_schedule_request(store: &Store, req: ScheduleRequest) -> Vec<String> {
    match req {
        ScheduleRequest::List => match store.list_schedules() {
            Ok(jobs) if jobs.is_empty() => vec!["no scheduled jobs".to_string()],
            Ok(jobs) => {
                let mut out = vec![format!("{} scheduled job(s):", jobs.len())];
                for j in jobs {
                    let recur = match (j.kind.as_str(), j.spec.as_deref()) {
                        ("interval", Some(s)) => format!("every {s}s"),
                        ("cron", Some(s)) => format!("cron {s}"),
                        (k, _) => k.to_string(),
                    };
                    out.push(format!(
                        "{}  {}  {}  {}  {}  {}",
                        j.id,
                        j.status.as_str(),
                        j.command,
                        recur,
                        j.run_at,
                        clip(&j.payload, 50),
                    ));
                }
                out
            }
            Err(e) => vec![format!("schedule list failed: {e}")],
        },
        ScheduleRequest::Rm(id) => match store.get_schedule(&id) {
            Ok(Some(_)) => match store.delete_schedule(&id) {
                Ok(()) => vec![format!("removed schedule {id}")],
                Err(e) => vec![format!("remove failed: {e}")],
            },
            Ok(None) => vec![format!("no schedule with id '{id}'")],
            Err(e) => vec![format!("lookup failed: {e}")],
        },
        ScheduleRequest::Add(ScheduleAdd {
            at,
            command,
            payload,
        }) => {
            let now = OffsetDateTime::now_utc();
            let id = uuid::Uuid::new_v4().to_string();
            match schedule::build_once(
                id.clone(),
                &at,
                &command,
                payload,
                &ScheduleArgs::default(),
                now,
            ) {
                Ok(sched) => match store.add_schedule(&sched) {
                    Ok(()) => {
                        let mut out = vec![format!(
                            "scheduled {id} — {} at {} (UTC)",
                            sched.command, sched.run_at
                        )];
                        if sched.run_at <= schedule::to_rfc3339_utc(now) {
                            out.push(
                                "(not in the future — fires on the next daemon tick)".to_string(),
                            );
                        }
                        out.push(
                            "run the scheduler to fire it: berserker schedule run".to_string(),
                        );
                        out
                    }
                    Err(e) => vec![format!("schedule add failed: {e}")],
                },
                Err(e) => vec![format!("schedule add failed: {e}")],
            }
        }
    }
}

/// Collapse whitespace and cap a string to `max` chars (with an ellipsis), for a tidy
/// one-line schedule-list entry in the timeline.
fn clip(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        let mut t: String = flat.chars().take(max).collect();
        t.push('…');
        t
    } else {
        flat
    }
}

/// Await the next inbound Telegram message from the optional poller receiver. When the
/// receiver is `None` (Telegram off), this never resolves — so a `select!` arm using it
/// simply waits on the other branches.
async fn recv_opt(rx: &mut Option<mpsc::UnboundedReceiver<String>>) -> Option<String> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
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
///
/// `channel` is the redaction chokepoint (Slice 4d): when it is on, the whole
/// surface renders masked and the `⚠ REDACTED` badge shows. It is sticky-on from
/// process start under `--redacted`, so the very first frame is already redacted.
pub async fn run<P: Provider>(
    agent: &Agent<P>,
    messages: &mut Vec<Message>,
    cfg: TuiConfig,
) -> Result<TurnsSummary> {
    let TuiConfig {
        recorder,
        mut approvals,
        markdown,
        show_thinking,
        show_tools,
        channel,
        model,
        provider_reports_cost,
        log,
        mut auto,
        allow_automation,
        skills,
        notifier,
        mut tg_inbound,
        tg_startup_note,
        history_path,
        project_context_note,
        schedule_store,
    } = cfg;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut sink = TuiSink {
        tx,
        notifier: Some(notifier.clone()),
    };
    let mut app = App::new();
    app.markdown = markdown;
    app.show_thinking = show_thinking;
    app.show_tools = show_tools;
    app.channel = channel;
    app.model = model;
    if provider_reports_cost {
        app.provider_cost_usd = Some(0.0);
    }
    app.log = log;
    app.note_diagnostic_status();
    app.note(
        Role::Prompt,
        crate::agent::tool_round_budget_line(agent.max_tool_rounds()),
    );
    app.commands = slash::build_commands(&skills);
    if !allow_automation {
        app.commands
            .retain(|c| !matches!(c.name.as_str(), "goal" | "loop" | "schedule"));
    }
    // Seed Up/Down recall with prior sessions' typed submissions (shell-style). Appends
    // happen on submit (see `record_input`). Best-effort: no file ⇒ empty history.
    if let Some(p) = &history_path {
        app.history = crate::history::load(p);
    }
    app.auto = auto.is_some();
    app.hunt = auto.as_ref().is_some_and(|a| a.hunt);
    if app.auto {
        app.status = Some("iteration 1 — running".to_string());
    }
    // Autonomy budget tracker (loop/hunt mode). Constructed with a default budget in
    // interactive mode too, where the auto-advance block below is never entered.
    let mut tracker = Tracker::new(auto.as_ref().map(|a| a.budget).unwrap_or_default());
    // Hunt mode's code-owned stop engine + the deferred settlement hit (set when a
    // budget trips so the NEXT turn is the forced write-up, after which we stop).
    let mut engine = StopEngine::new();
    let mut hunt_settle_hit: Option<BudgetHit> = None;
    // Cumulative banked-findings count last pushed to the operator (5g-ii), so the
    // notifier fires once per newly-banked finding, not on every assessment.
    let mut prev_banked: u64 = 0;
    // Whether the loop is still auto-advancing. Starts on in loop mode; when the
    // loop ends (budget / Ctrl-C / failure) we flip it off and fall into interactive
    // mode — keeping the TUI up so the operator can keep typing — rather than exiting.
    let mut auto_active = auto.is_some();
    // Render the startup banner inside the TUI, above everything: its pre-alt-screen
    // stderr copy (main.rs) is swallowed by the alternate screen, so this is where the
    // operator actually sees the brand art during a session.
    app.push_banner(&crate::style::active().banner);
    // Project-context load notice (Slice 7b), under the banner — a dim system line so the
    // operator sees which working-dir files were picked up (pre-alt-screen eprintln aside).
    if let Some(note) = &project_context_note {
        app.push_note_conv(note);
    }
    // Show the operator's seed task in the transcript. A settled resumed
    // transcript ends in an assistant turn, so it opens idle instead of
    // mis-rendering that answer as a new user prompt and re-running it.
    if let Some(seed) = messages
        .last()
        .filter(|message| message.role == "user")
        .and_then(|message| message.content.as_deref())
        && !seed.is_empty()
    {
        app.push_user(seed);
    }
    // Surface the opt-in inbound poller (Slice 5g-iv) in the timeline before the
    // first frame, so an enabled poller is never silent (a pre-alt-screen stderr line
    // would be swallowed by the alternate screen).
    if let Some(note) = tg_startup_note {
        app.note(Role::Prompt, &note);
    }
    let mut guard = TerminalGuard::new(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)?;
    let mut input = EventStream::new();
    let mut summary = TurnsSummary::default();
    // The seed task (if any) is an unanswered user message; bare `berserker` starts with
    // an empty transcript, so it opens idle and waits for the first typed turn. The
    // default mode is Running (for the seed-task path, which runs a turn immediately);
    // with no seed we must flip to Idle up front, or the input editor stays hidden and
    // keys are classified as Running no-ops (a frozen-looking TUI).
    let mut pending_turn = transcript_needs_turn(messages);
    // Follow-ups typed during a manual `/compact` cannot enter `messages` until the
    // fold releases its immutable transcript borrow. Keep them full-fidelity and
    // drain one ordinary operator turn at a time afterward.
    let mut queued_turns: VecDeque<InputSubmission> = VecDeque::new();
    if !pending_turn {
        app.mode = Mode::Idle;
    }

    guard.draw(&app)?;

    'outer: loop {
        if !pending_turn
            && submit_next_queued_turn(&mut queued_turns, &mut app, &recorder, messages)
        {
            pending_turn = true;
        }
        if pending_turn {
            pending_turn = false;
            app.mode = Mode::Running;
            let phase = if hunt_settle_hit.is_some() {
                crate::diagnostics::Phase::Settlement
            } else {
                crate::diagnostics::Phase::Work
            };
            let iteration = auto_active.then_some(tracker.iterations() + 1);
            crate::diagnostics::begin_phase(phase, iteration);
            guard.draw(&app)?;
            let turn_end = wait_for_turn(
                agent.run(messages, &mut sink),
                &mut app,
                &mut rx,
                &mut input,
                &mut guard,
                approvals.as_mut(),
            )
            .await?;
            // Cancellation or a provider failure can drop the agent future while
            // it is awaiting a reply. Release the oneshot and discard requests
            // owned by that dead turn before accepting another message.
            if let Some(approvals) = approvals.as_mut() {
                discard_pending_approval(&mut app, approvals);
            } else {
                app.approval = None;
            }
            if matches!(&turn_end, TurnEnd::Cancelled) {
                settle_cancelled_agent(agent, &mut app, &mut summary).await;
            }
            match &turn_end {
                TurnEnd::Done(o) => {
                    add_usage(&mut summary.usage, &o.usage);
                    add_usage(&mut app.usage, &o.usage); // the authoritative turn total
                    // The running total is now folded into `usage`; clear it so the
                    // footer doesn't count this turn twice while idle.
                    app.turn_usage = Usage::default();
                    summary.turns += 1;
                    summary.last_stop = Some(o.stop);
                    summary.cost_usd = o.cost_usd;
                    summary.refusal = o.refusal.clone();
                    if o.stop == StopReason::MaxSteps {
                        app.note(Role::Error, "turn hit the tool-round budget");
                    }
                    if o.stop == StopReason::CostCap {
                        app.note(Role::Usage, "cost cap reached — stopping, no write-up");
                    }
                    if o.stop == StopReason::Refused {
                        app.note(
                            Role::Blocked,
                            format!(
                                "model refusal (category: {}) — stopping",
                                o.refusal.as_deref().unwrap_or("unspecified")
                            ),
                        );
                    }
                    if o.stop == StopReason::AuthRequired {
                        app.note(
                            Role::Error,
                            "Mythos authentication required — run `bsk-mythos-auth` for the isolated profile, or `claude auth login --console` for the same CLAUDE_CONFIG_DIR, then retry",
                        );
                    }
                    app.log_turn_end(Some(&o.usage));
                }
                TurnEnd::Cancelled => {
                    crate::diagnostics::emit(
                        crate::diagnostics::EventKind::Cancellation,
                        crate::diagnostics::Fields::new()
                            .with_stop(crate::diagnostics::StopKind::Cancelled),
                    );
                    app.turn_usage = Usage::default();
                    app.note(Role::Blocked, "turn cancelled by operator");
                    // Keep roles alternating for the next request.
                    let m = Message::assistant("[interrupted by the operator]");
                    if let Some(r) = &recorder {
                        r.on_message(&m);
                    }
                    messages.push(m);
                    app.log_turn_end(None);
                }
                TurnEnd::Failed => {
                    crate::diagnostics::emit_error(
                        crate::diagnostics::ErrorKind::Agent,
                        &[
                            crate::diagnostics::ErrorStage::Orchestrator,
                            crate::diagnostics::ErrorStage::Agent,
                            crate::diagnostics::ErrorStage::Provider,
                        ],
                    );
                    app.turn_usage = Usage::default();
                    // Error already surfaced in the timeline; flush the log.
                    app.log_turn_end(None);
                }
            }

            // Autonomous mode (loop / hunt): the orchestrator drives the next
            // iteration instead of waiting for typed input. Each branch either
            // `continue 'outer` (runs the next turn) or sets `summary.terminal` (the
            // auto loop is over) and falls through to the shared flip-to-interactive
            // tail below — which keeps the TUI up (does NOT exit) so the operator can
            // type follow-ups or quit (Ctrl-C/Esc).
            if auto_active && let Some(auto_cfg) = auto.as_ref() {
                if auto_cfg.hunt {
                    // ===== HUNT MODE: the code-owned stop engine decides =====
                    // If the previous turn was the forced settlement write-up, the
                    // budget already tripped — stop now with that hit.
                    if matches!(
                        &turn_end,
                        TurnEnd::Done(outcome) if outcome.stop == StopReason::AuthRequired
                    ) {
                        hunt_settle_hit = None;
                        summary.terminal = Some(LoopTerminal::AuthRequired);
                    } else if let Some(hit) = hunt_settle_hit.take() {
                        summary.terminal = Some(LoopTerminal::Exhausted(hit));
                    } else {
                        match &turn_end {
                            TurnEnd::Cancelled => {
                                summary.terminal = Some(LoopTerminal::Blocked(
                                    "interrupted by operator".to_string(),
                                ));
                            }
                            TurnEnd::Failed => {
                                summary.terminal =
                                    Some(LoopTerminal::Blocked("iteration failed".to_string()));
                            }
                            TurnEnd::Done(o) => {
                                let took_action = o.steps > 0;
                                tracker.complete_iteration();
                                app.note(
                                    Role::Prompt,
                                    format!("iteration {} finished", tracker.iterations()),
                                );
                                if let Some(terminal) =
                                    provider_stop_terminal(o.stop, o.refusal.as_deref())
                                {
                                    summary.terminal = Some(terminal);
                                } else {
                                    // Self-assessment: a dedicated text-only call, kept out
                                    // of the persisted transcript (pushed then popped), and
                                    // interruptible (Ctrl-C/Esc).
                                    app.mode = Mode::Idle;
                                    app.status =
                                        Some("assessing progress — Ctrl-C stops".to_string());
                                    guard.draw(&app)?;
                                    messages.push(Message::user(
                                        crate::autonomy::ASSESSMENT_REQUEST.to_string(),
                                    ));
                                    crate::diagnostics::begin_phase(
                                        crate::diagnostics::Phase::Assessment,
                                        Some(tracker.iterations()),
                                    );
                                    let assessed = assess_or_interrupt(
                                        agent,
                                        messages.as_slice(),
                                        &mut sink,
                                        &mut rx,
                                        &mut input,
                                        &mut app,
                                        &mut guard,
                                    )
                                    .await?;
                                    messages.pop();
                                    match assessed {
                                        None => {
                                            settle_cancelled_agent(agent, &mut app, &mut summary)
                                                .await;
                                            summary.terminal = Some(LoopTerminal::Blocked(
                                                "interrupted by operator".to_string(),
                                            ));
                                        }
                                        Some(Err(e)) => {
                                            crate::diagnostics::emit_error(
                                                crate::diagnostics::ErrorKind::Assessment,
                                                &[
                                                    crate::diagnostics::ErrorStage::Orchestrator,
                                                    crate::diagnostics::ErrorStage::Agent,
                                                    crate::diagnostics::ErrorStage::Provider,
                                                ],
                                            );
                                            app.note(
                                                Role::Error,
                                                format!("assessment call failed: {e}"),
                                            );
                                            summary.terminal = Some(LoopTerminal::Blocked(
                                                "assessment call failed".to_string(),
                                            ));
                                        }
                                        Some(Ok(outcome)) => {
                                            add_usage(&mut summary.usage, &outcome.usage);
                                            add_usage(&mut app.usage, &outcome.usage);
                                            summary.cost_usd =
                                                outcome.cost_usd.or(summary.cost_usd);
                                            summary.refusal = outcome
                                                .refusal
                                                .clone()
                                                .or_else(|| summary.refusal.clone());
                                            if let Some(terminal) = provider_stop_terminal(
                                                outcome.stop,
                                                outcome.refusal.as_deref(),
                                            ) {
                                                summary.last_stop = Some(outcome.stop);
                                                match outcome.stop {
                                                    StopReason::CostCap => app.note(
                                                        Role::Usage,
                                                        "assessment reached the cost cap — stopping, no write-up",
                                                    ),
                                                    StopReason::Refused => app.note(
                                                        Role::Blocked,
                                                        format!(
                                                            "assessment refused (category: {}) — stopping",
                                                            outcome
                                                                .refusal
                                                                .as_deref()
                                                                .unwrap_or("unspecified")
                                                        ),
                                                    ),
                                                    StopReason::AuthRequired => app.note(
                                                        Role::Error,
                                                        "assessment stopped: Mythos authentication required",
                                                    ),
                                                    StopReason::Done | StopReason::MaxSteps => {}
                                                }
                                                summary.terminal = Some(terminal);
                                            } else {
                                                let parsed = crate::autonomy::parse_assessment(
                                                    &outcome.content,
                                                );
                                                report_assessment_tui(parsed.as_ref(), &mut app);
                                                let verdict = engine.evaluate(match &parsed {
                                                    Some(a) => EngineInput {
                                                        status: a.status,
                                                        next_focus: &a.next_focus,
                                                        new_findings: a.evidenced_findings(),
                                                        took_action,
                                                    },
                                                    None => EngineInput {
                                                        status: AssessStatus::Unknown,
                                                        next_focus: "",
                                                        new_findings: 0,
                                                        took_action,
                                                    },
                                                });
                                                app.note(
                                                    Role::Dim,
                                                    format!(
                                                        "hunt: {}",
                                                        describe_verdict_tui(&verdict)
                                                    ),
                                                );
                                                // Push a notification when the engine banks new
                                                // evidence-backed finding(s) this iteration (5g-ii).
                                                let banked = engine.findings_banked();
                                                if banked > prev_banked {
                                                    let titles = parsed
                                                        .as_ref()
                                                        .map(|a| a.evidenced_titles())
                                                        .unwrap_or_default();
                                                    notifier
                                                .send(
                                                    crate::tools::telegram::NotifyEvent::Finding {
                                                        total: banked,
                                                        titles,
                                                    },
                                                )
                                                .await;
                                                    prev_banked = banked;
                                                }
                                                match verdict {
                                                    Verdict::Complete => {
                                                        summary.terminal = Some(LoopTerminal::Done)
                                                    }
                                                    Verdict::Blocked(r) => {
                                                        summary.terminal =
                                                            Some(LoopTerminal::Blocked(r))
                                                    }
                                                    other => {
                                                        // continue / pivot / act: settle if the
                                                        // budget tripped, else run the next one.
                                                        match tracker.hit() {
                                                            Some(hit) => {
                                                                app.note(
                                                            Role::Prompt,
                                                            "budget reached — forcing a final write-up",
                                                        );
                                                                let m = Message::user(
                                                            crate::autonomy::SETTLEMENT_NUDGE
                                                                .to_string(),
                                                        );
                                                                if let Some(r) = &recorder {
                                                                    r.on_message(&m);
                                                                }
                                                                messages.push(m);
                                                                hunt_settle_hit = Some(hit);
                                                                app.status = Some(
                                                                    "final write-up — running"
                                                                        .to_string(),
                                                                );
                                                                pending_turn = true;
                                                                continue 'outer;
                                                            }
                                                            None => {
                                                                let interrupted = if let Some(
                                                                    secs,
                                                                ) = auto_cfg
                                                                    .interval
                                                                    .filter(|s| *s > 0)
                                                                {
                                                                    app.status = Some(format!(
                                                                        "next iteration in {} — Ctrl-C stops",
                                                                        fmt_remaining(
                                                                            Duration::from_secs(
                                                                                secs
                                                                            )
                                                                        )
                                                                    ));
                                                                    guard.draw(&app)?;
                                                                    sleep_or_interrupt(
                                                                        secs, &mut input, &mut app,
                                                                        &mut guard,
                                                                    )
                                                                    .await?
                                                                } else {
                                                                    false
                                                                };
                                                                if interrupted {
                                                                    summary.terminal =
                                                                Some(LoopTerminal::Blocked(
                                                                    "interrupted by operator"
                                                                        .to_string(),
                                                                ));
                                                                } else {
                                                                    let nudge = match other {
                                                                Verdict::Pivot => {
                                                                    crate::autonomy::PIVOT_NUDGE
                                                                }
                                                                Verdict::Act => {
                                                                    crate::autonomy::ACT_NUDGE
                                                                }
                                                                _ => {
                                                                    crate::autonomy::CONTINUE_NUDGE
                                                                }
                                                            };
                                                                    let m = Message::user(
                                                                        nudge.to_string(),
                                                                    );
                                                                    if let Some(r) = &recorder {
                                                                        r.on_message(&m);
                                                                    }
                                                                    messages.push(m);
                                                                    app.status = Some(format!(
                                                                        "iteration {} — running",
                                                                        tracker.iterations() + 1
                                                                    ));
                                                                    pending_turn = true;
                                                                    continue 'outer;
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else {
                    // ===== LOOP MODE: re-run on the budget (no stop engine) =====
                    let keep_going = match turn_end {
                        TurnEnd::Cancelled => {
                            summary.terminal =
                                Some(LoopTerminal::Blocked("interrupted by operator".to_string()));
                            false
                        }
                        TurnEnd::Failed => {
                            summary.terminal =
                                Some(LoopTerminal::Blocked("iteration failed".to_string()));
                            false
                        }
                        TurnEnd::Done(o) => {
                            tracker.complete_iteration();
                            app.note(
                                Role::Prompt,
                                format!("iteration {} finished", tracker.iterations()),
                            );
                            if let Some(terminal) =
                                provider_stop_terminal(o.stop, o.refusal.as_deref())
                            {
                                summary.terminal = Some(terminal);
                                false
                            } else {
                                match tracker.hit() {
                                    Some(hit) => {
                                        summary.terminal = Some(LoopTerminal::Exhausted(hit));
                                        false
                                    }
                                    None => true,
                                }
                            }
                        }
                    };
                    if keep_going {
                        // Sleep between iterations, staying responsive; Ctrl-C/Esc stops.
                        let interrupted = if let Some(secs) = auto_cfg.interval.filter(|s| *s > 0) {
                            app.mode = Mode::Idle;
                            app.status = Some(format!(
                                "next iteration in {} — Ctrl-C stops",
                                fmt_remaining(Duration::from_secs(secs))
                            ));
                            guard.draw(&app)?;
                            sleep_or_interrupt(secs, &mut input, &mut app, &mut guard).await?
                        } else {
                            false
                        };
                        if interrupted {
                            summary.terminal =
                                Some(LoopTerminal::Blocked("interrupted by operator".to_string()));
                        } else {
                            // Inject the continue-nudge (recorded at the loop's sequence)
                            // and run the next iteration on the continued transcript.
                            let nudge =
                                Message::user(crate::autonomy::LOOP_CONTINUE_NUDGE.to_string());
                            if let Some(r) = &recorder {
                                r.on_message(&nudge);
                            }
                            messages.push(nudge);
                            app.status =
                                Some(format!("iteration {} — running", tracker.iterations() + 1));
                            pending_turn = true;
                            continue 'outer;
                        }
                    }
                }

                // The auto loop is over: flip to interactive mode (keep the TUI up)
                // instead of exiting. The operator can type follow-ups or quit.
                summary.loop_iterations = tracker.iterations();
                summary.findings = engine.findings_banked(); // 0 in loop mode
                auto_active = false;
                app.auto = false;
                let kind = if app.hunt { "hunt" } else { "loop" };
                let reason = match summary.terminal.as_ref() {
                    Some(LoopTerminal::Done) => "goal met".to_string(),
                    Some(LoopTerminal::Exhausted(hit)) => hit.describe().to_string(),
                    Some(LoopTerminal::AuthRequired) => {
                        "Mythos authentication required".to_string()
                    }
                    Some(LoopTerminal::Blocked(r)) => r.clone(),
                    _ => "finished".to_string(),
                };
                if let Some(terminal) = summary.terminal.as_ref() {
                    let stop = diagnostic_loop_stop(terminal);
                    if stop == crate::diagnostics::StopKind::Cancelled {
                        crate::diagnostics::emit(
                            crate::diagnostics::EventKind::Cancellation,
                            crate::diagnostics::Fields::new().with_stop(stop),
                        );
                    }
                    crate::diagnostics::emit(
                        crate::diagnostics::EventKind::Finish,
                        crate::diagnostics::Fields::new().with_stop(stop),
                    );
                }
                crate::diagnostics::transition_phase(crate::diagnostics::Phase::Idle);
                notifier
                    .send(crate::tools::telegram::NotifyEvent::Ended {
                        reason: reason.clone(),
                        findings: summary.findings,
                    })
                    .await;
                summary.terminal_notified = true;
                app.note(
                    Role::Prompt,
                    format!("{kind} ended ({reason}) — type to continue, Ctrl-C/Esc to quit"),
                );
                // Back to a plain interactive session (so a `/goal` hunt that ends, or a
                // launched hunt dropping to interactive, shows the normal title/footer).
                app.hunt = false;
            }

            app.mode = Mode::Idle;
            guard.draw(&app)?;
            if !queued_turns.is_empty() {
                continue 'outer;
            }
        }

        // Race operator keyboard input against an inbound Telegram message (5g-iii): a
        // message from the background poller is submitted as the next turn (we are idle
        // here, so "after current work completes" holds). `recv_opt` never resolves when
        // Telegram is off, so this reduces to the plain input wait.
        let input_ev = tokio::select! {
            ev = input.next() => ev,
            maybe_tg = recv_opt(&mut tg_inbound), if tg_inbound.is_some() => {
                match maybe_tg {
                    Some(text) => {
                        app.disarm_quit();
                        // Tag the provenance so the agent replies over Telegram (the
                        // operator is remote), not just in this local conversation.
                        let tagged = crate::autonomy::wrap_telegram_inbound(&text);
                        submit_turn(
                            &mut app,
                            &recorder,
                            messages,
                            InputSubmission::plain(tagged),
                        );
                        pending_turn = true;
                    }
                    None => tg_inbound = None, // poller ended; stop racing it
                }
                guard.draw(&app)?;
                continue;
            }
        };
        // Idle: edit the input until the operator submits or quits.
        match input_ev {
            Some(Ok(Event::Key(key)))
                if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
            {
                let ctrl_c =
                    key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
                // Any key other than a (second) Ctrl-C cancels a pending quit
                // confirmation, so the two Ctrl-C presses must be consecutive.
                if !ctrl_c {
                    app.disarm_quit();
                }
                if app.palette_open() && !ctrl_c {
                    // Slash-command palette is open: navigate / run / complete /
                    // dismiss instead of the ordinary editor bindings. (Ctrl-C falls
                    // through to the quit path below.) A run may quit, submit a turn,
                    // or just note.
                    match slash::palette_key(key.code) {
                        PaletteAction::Up => app.palette_move(-1),
                        PaletteAction::Down => app.palette_move(1),
                        PaletteAction::Dismiss => app.clear_input(),
                        PaletteAction::Complete => app.palette_complete(),
                        PaletteAction::Edit => {
                            app.edit(key);
                            app.palette_reset();
                        }
                        PaletteAction::Run => {
                            // Capture the typed command line before `palette_run` consumes
                            // it, so slash commands (/goal, /compact, /schedule) enter the
                            // Up/Down recall ring + persisted history like a plain turn.
                            let typed = app.input_submission();
                            match app.palette_run() {
                                PaletteRun::Quit => break 'outer,
                                PaletteRun::Clear => {
                                    // Reset context: drop the model transcript + timeline.
                                    messages.clear();
                                    app.clear_conversation();
                                }
                                PaletteRun::Submit(submission)
                                    if !submission.full.trim().is_empty() =>
                                {
                                    record_input(&mut app, &history_path, &typed.full);
                                    submit_turn(&mut app, &recorder, messages, submission);
                                    pending_turn = true;
                                }
                                PaletteRun::StartGoal(goal) => {
                                    // Record the `/goal …` line for Up/Down recall + history.
                                    record_input(&mut app, &history_path, &typed.full);
                                    // Flip this interactive session into a goal-driven hunt,
                                    // reusing the 5b StopEngine loop below. Unbounded budget —
                                    // Ctrl-C/Esc stops it; the 10k hard cap backstops a runaway.
                                    let budget = Budget::default();
                                    auto = Some(AutoConfig {
                                        budget,
                                        interval: None,
                                        hunt: true,
                                    });
                                    auto_active = true;
                                    app.auto = true;
                                    app.hunt = true;
                                    tracker = Tracker::new(budget);
                                    engine = StopEngine::new();
                                    prev_banked = 0;
                                    hunt_settle_hit = None;
                                    summary.terminal_notified = false;
                                    app.status = Some("hunt — iteration 1 running".to_string());
                                    // Seed the goal + doctrine as a normal user turn (no agent
                                    // rebuild); the stop engine governs the rest.
                                    let seed = goal.transformed(
                                        crate::autonomy::goal_seed(&goal.display),
                                        crate::autonomy::goal_seed(&goal.full),
                                    );
                                    submit_turn(&mut app, &recorder, messages, seed);
                                    pending_turn = true;
                                }
                                PaletteRun::StartLoop { task, max_wall } => {
                                    // Record the `/loop …` line for Up/Down recall + history.
                                    record_input(&mut app, &history_path, &typed.full);
                                    // Flip this interactive session into a plain loop (no stop
                                    // engine): the loop body below re-runs the transcript on the
                                    // budget with the continue-nudge. Bounded by `max_wall` (the
                                    // slash parser requires it); Ctrl-C/Esc stops early and the
                                    // 10k hard cap backstops a runaway.
                                    let budget = Budget {
                                        max_wall: Some(max_wall),
                                        ..Budget::default()
                                    };
                                    auto = Some(AutoConfig {
                                        budget,
                                        interval: None,
                                        hunt: false,
                                    });
                                    auto_active = true;
                                    app.auto = true;
                                    app.hunt = false;
                                    tracker = Tracker::new(budget);
                                    engine = StopEngine::new();
                                    prev_banked = 0;
                                    hunt_settle_hit = None;
                                    summary.terminal_notified = false;
                                    app.status = Some(format!(
                                        "loop — iteration 1 running (max wall {})",
                                        fmt_remaining(max_wall)
                                    ));
                                    // Seed the task as a normal user turn (no agent rebuild); the
                                    // harness supplies the repetition via LOOP_CONTINUE_NUDGE.
                                    submit_turn(&mut app, &recorder, messages, task);
                                    pending_turn = true;
                                }
                                PaletteRun::Compact => {
                                    record_input(&mut app, &history_path, &typed.full);
                                    // Fold the settled prefix into a digest now (below the
                                    // auto threshold), keeping the UI responsive. The message
                                    // editor remains live: Enter snapshots follow-ups for FIFO
                                    // delivery once the immutable fold releases the transcript.
                                    // Ctrl-C/Esc still cancels the fold without dropping anything
                                    // already queued or a partial draft left in the editor.
                                    app.mode = Mode::Running;
                                    app.busy_note = Some(compaction_busy_note(0));
                                    guard.draw(&app)?;
                                    let compacted = compact_or_interrupt(
                                        agent, messages, &mut sink, &mut rx, &mut input, &mut app,
                                        &mut guard,
                                    )
                                    .await?;
                                    app.busy_note = None;
                                    app.mode = Mode::Idle;
                                    for submission in compacted.queued {
                                        record_input(&mut app, &history_path, &submission.full);
                                        queued_turns.push_back(submission);
                                    }
                                    match compacted.report {
                                        Some(r) => {
                                            add_usage(&mut summary.usage, &r.usage);
                                            add_usage(&mut app.usage, &r.usage);
                                            if let Some(cost) = r.cost_usd {
                                                summary.cost_usd = Some(cost);
                                                app.provider_cost_usd = Some(cost);
                                                if let (Some(cap), Some(percent)) =
                                                    (r.cost_cap_usd, r.cost_warning_percent)
                                                {
                                                    app.apply(UiEvent::CostWarning {
                                                        percent,
                                                        spent_usd: cost,
                                                        cap_usd: cap,
                                                    });
                                                }
                                            }
                                            if r.auth_required {
                                                app.note(
                                                    Role::Error,
                                                    "Mythos authentication required — run `bsk-mythos-auth` for the isolated profile, or `claude auth login --console` for the same CLAUDE_CONFIG_DIR, then retry",
                                                );
                                            } else {
                                                report_compaction_tui(&r, &mut app);
                                            }
                                        }
                                        None => {
                                            app.note(Role::Dim, "compaction canceled".to_string())
                                        }
                                    }
                                }
                                PaletteRun::Schedule(req) => {
                                    record_input(&mut app, &history_path, &typed.full);
                                    let lines = match &schedule_store {
                                        Some(store) => run_schedule_request(store, req),
                                        None => {
                                            vec![
                                                "schedules unavailable (no data store)".to_string(),
                                            ]
                                        }
                                    };
                                    for l in lines {
                                        app.note(Role::Prompt, l);
                                    }
                                }
                                PaletteRun::Submit(_) | PaletteRun::Handled => {}
                            }
                        }
                    }
                    guard.draw(&app)?;
                    continue;
                }
                // Up/Down cycle sent-message history — but only at the input's top/bottom
                // edge, so they still move the cursor within a multi-line draft. Plain
                // arrows only, and only in interactive idle (auto mode has no editor; a
                // running turn's scroll is handled in `classify`).
                if !app.auto && app.mode == Mode::Idle && key.modifiers.is_empty() {
                    match key.code {
                        KeyCode::Up if app.input_at_first_line() => {
                            app.history_prev();
                            guard.draw(&app)?;
                            continue;
                        }
                        KeyCode::Down if app.input_at_last_line() => {
                            app.history_next();
                            guard.draw(&app)?;
                            continue;
                        }
                        _ => {}
                    }
                }
                match classify(key, app.mode, app.input_empty()) {
                    // First idle Ctrl-C arms a confirmation (footer shows "press
                    // Ctrl-C again to quit"); a second consecutive one exits. This
                    // is the only quit path (Esc never quits).
                    Action::RequestQuit => {
                        if app.request_quit() {
                            break 'outer;
                        }
                    }
                    Action::Submit => {
                        if app.backslash_before_cursor() {
                            // `\`+Enter is a line continuation, not a send.
                            app.newline_continuation();
                        } else {
                            let submission = app.take_input();
                            if !submission.full.trim().is_empty() {
                                record_input(&mut app, &history_path, &submission.full);
                                submit_turn(&mut app, &recorder, messages, submission);
                                pending_turn = true;
                            }
                        }
                    }
                    Action::ClearInput => app.clear_input(),
                    Action::ScrollUp(n) => app.scroll(n as i32),
                    Action::ScrollDown(n) => app.scroll(-(n as i32)),
                    Action::Edit => app.edit(key),
                    Action::Cancel | Action::None => {}
                }
                guard.draw(&app)?;
            }
            // Bracketed paste: keep small blocks inline; large blocks live behind a
            // compact marker while their exact bytes remain in memory for submit.
            Some(Ok(Event::Paste(data))) => {
                app.disarm_quit(); // pasting is activity — cancel a pending quit
                app.paste(&data);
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
        // stdout after the alt screen is a redaction sink too — mask when on.
        println!("{}", app.channel.render(&answer));
    }
    Ok(summary)
}

fn transcript_needs_turn(messages: &[Message]) -> bool {
    messages
        .last()
        .is_some_and(|message| message.role != "assistant")
}

pub struct ChatTuiConfig {
    pub markdown: bool,
    pub show_thinking: bool,
    pub channel: Arc<RedactionChannel>,
    pub model: String,
    pub log: Option<LogSink>,
    pub history_path: Option<PathBuf>,
}

/// Saved chat shares the display and editor. Each operator turn can inspect the
/// approved project, and the saved transcript is rendered before the first turn.
pub async fn run_mythos_chat(
    chat: &mut MythosChat,
    first_prompt: Option<String>,
    cfg: ChatTuiConfig,
) -> Result<Usage> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut sink = TuiSink { tx, notifier: None };
    let (approver, mut approvals) = approval_channel();
    let mut app = App::new();
    app.markdown = cfg.markdown;
    app.show_thinking = cfg.show_thinking;
    app.channel = cfg.channel;
    app.model = cfg.model;
    app.provider_cost_usd = Some(0.0);
    app.log = cfg.log;
    app.note_diagnostic_status();
    app.mode = Mode::Idle;
    app.commands = chat_commands();
    if let Some(path) = &cfg.history_path {
        app.history = crate::history::load(path);
    }
    app.push_banner(&crate::style::active().banner);
    app.note(
        Role::Dim,
        format!("Mythos chat {} · context managed by the SDK", chat.id()),
    );
    let mut project = match ProjectAccess::open(std::path::Path::new("."), &approver) {
        Ok(project) => Some(project),
        Err(error) => {
            app.note(
                Role::Error,
                format!("Project file access unavailable ({error})"),
            );
            None
        }
    };
    for message in chat.messages() {
        if let Some(content) = &message.content {
            if message.role == "user" {
                app.channel.note_operator_input(content);
                app.push_user(content);
            } else {
                app.append_conv(ConvKind::Answer, content);
            }
        }
    }
    let mut guard = TerminalGuard::new(
        KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            | KeyboardEnhancementFlags::REPORT_EVENT_TYPES,
    )?;
    let mut input = EventStream::new();
    let mut pending = first_prompt.map(InputSubmission::plain);
    let mut last_answer = None;
    loop {
        if let Some(submission) = pending
            .take()
            .filter(|submission| !submission.full.trim().is_empty())
        {
            let InputSubmission {
                display,
                full,
                safe_labels,
            } = submission;
            app.channel.note_operator_input(&full);
            app.push_user_display(&display, safe_labels);
            app.log_user_turn(&full);
            app.escape_to_cancel = EscapeToCancel::Twice { deadline: None };
            app.mode = Mode::Running;
            guard.draw(&app)?;
            let end = wait_for_turn(
                chat.turn_with_project(&full, &mut sink, project.as_mut()),
                &mut app,
                &mut rx,
                &mut input,
                &mut guard,
                Some(&mut approvals),
            )
            .await?;
            discard_pending_approval(&mut app, &mut approvals);
            match end {
                TurnEnd::Done(outcome) => {
                    add_usage(&mut app.usage, &outcome.usage);
                    app.log_turn_end(Some(&outcome.usage));
                    if outcome.stop == StopReason::CostCap {
                        app.note(Role::Usage, "cost cap reached");
                    }
                    if outcome.stop == StopReason::AuthRequired {
                        app.note(
                            Role::Error,
                            "Mythos authentication required — run `bsk-mythos-auth` for the isolated profile, or `claude auth login --console` for the same CLAUDE_CONFIG_DIR, then retry",
                        );
                    }
                    if outcome.stop == StopReason::Done {
                        last_answer = Some(outcome.final_text);
                    }
                }
                TurnEnd::Cancelled | TurnEnd::Failed => {
                    chat.cancel(&mut sink).await;
                    while let Ok(event) = rx.try_recv() {
                        app.apply(event);
                    }
                    if matches!(end, TurnEnd::Cancelled) {
                        app.push_note_conv("— response interrupted —");
                        app.note(Role::Blocked, "turn cancelled by operator");
                    }
                    app.log_turn_end(None);
                }
            }
            app.turn_usage = Usage::default();
            app.mode = Mode::Idle;
        }
        guard.draw(&app)?;
        let Some(Ok(event)) = input.next().await else {
            break;
        };
        match event {
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                let ctrl_c =
                    key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
                if !ctrl_c {
                    app.disarm_quit();
                }
                if app.palette_open() && !ctrl_c {
                    match slash::palette_key(key.code) {
                        PaletteAction::Up => app.palette_move(-1),
                        PaletteAction::Down => app.palette_move(1),
                        PaletteAction::Dismiss => app.clear_input(),
                        PaletteAction::Complete => app.palette_complete(),
                        PaletteAction::Edit => {
                            app.edit(key);
                            app.palette_reset();
                        }
                        PaletteAction::Run => {
                            let typed = app.input_submission();
                            match app.palette_run() {
                                PaletteRun::Quit => break,
                                PaletteRun::Clear => {
                                    chat.reset().await?;
                                    last_answer = None;
                                    app.clear_conversation();
                                    app.note(Role::Dim, format!("Mythos chat {}", chat.id()));
                                }
                                PaletteRun::Submit(submission) => {
                                    if !submission.full.trim().is_empty() {
                                        record_input(&mut app, &cfg.history_path, &typed.full);
                                    }
                                    pending = Some(submission);
                                }
                                PaletteRun::Compact => app.note(
                                    Role::Dim,
                                    "The Claude Agent SDK manages context for Mythos chat.",
                                ),
                                _ => {}
                            }
                        }
                    }
                } else if key.modifiers.is_empty()
                    && key.code == KeyCode::Up
                    && app.input_at_first_line()
                {
                    app.history_prev();
                } else if key.modifiers.is_empty()
                    && key.code == KeyCode::Down
                    && app.input_at_last_line()
                {
                    app.history_next();
                } else {
                    match classify(key, Mode::Idle, app.input_empty()) {
                        Action::RequestQuit if app.request_quit() => break,
                        Action::Submit if app.backslash_before_cursor() => {
                            app.newline_continuation()
                        }
                        Action::Submit => {
                            let submission = app.take_input();
                            if !submission.full.trim().is_empty() {
                                record_input(&mut app, &cfg.history_path, &submission.full);
                            }
                            pending = Some(submission);
                        }
                        Action::ClearInput => app.clear_input(),
                        Action::ScrollUp(n) => app.scroll(n as i32),
                        Action::ScrollDown(n) => app.scroll(-(n as i32)),
                        Action::Edit => app.edit(key),
                        _ => {}
                    }
                }
            }
            Event::Paste(data) => {
                app.disarm_quit();
                app.paste(&data);
            }
            _ => {}
        }
    }
    drop(guard);
    if let Some(answer) = last_answer.filter(|text| !text.trim().is_empty()) {
        println!("{}", app.channel.render(&answer));
    }
    Ok(app.usage)
}

fn chat_commands() -> Vec<SlashCommand> {
    slash::build_commands(&[])
        .into_iter()
        .filter_map(|mut cmd| match cmd.name.as_str() {
            "clear" | "help" | "login" | "quit" => Some(cmd),
            "compact" => {
                cmd.summary = "show how Mythos manages context".into();
                Some(cmd)
            }
            _ => None,
        })
        .collect()
}

#[test]
fn mythos_chat_palette_contains_only_text_session_commands() {
    let commands = chat_commands();
    assert_eq!(
        commands
            .iter()
            .map(|command| command.name.as_str())
            .collect::<Vec<_>>(),
        ["help", "login", "compact", "clear", "quit"]
    );
}

/// Redraw on turn events and honor scroll and cancellation for either UI.
async fn wait_for_turn<E: std::fmt::Display>(
    fut: impl Future<Output = Result<RunOutcome, E>>,
    app: &mut App,
    rx: &mut UnboundedReceiver<UiEvent>,
    input: &mut EventStream,
    guard: &mut TerminalGuard,
    mut approvals: Option<&mut TuiApprovalReceiver>,
) -> Result<TurnEnd> {
    app.begin_assistant_turn();
    app.begin_provider_cost_pending();
    app.start_working(Instant::now());
    tokio::pin!(fut);

    // Advance the Running spinner on a timer so it animates even when no agent event
    // arrives between steps. The first tick fires immediately (harmless — just a redraw).
    let mut spin = tokio::time::interval(Duration::from_millis(120));

    loop {
        tokio::select! {
            _ = spin.tick() => {
                app.tick_spinner();
                guard.draw(app)?;
            }
            res = &mut fut => {
                while let Ok(ev) = rx.try_recv() { app.apply(ev); }
                let end = match res {
                    Ok(o) => TurnEnd::Done(o),
                    Err(e) => {
                        app.note(Role::Error, format!("turn failed: {e}"));
                        TurnEnd::Failed
                    }
                };
                app.end_provider_cost_pending();
                app.stop_working();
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
            approval = async {
                match &mut approvals {
                    Some(rx) => rx.rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(approval) = approval {
                    app.approval = Some(approval);
                    guard.draw(app)?;
                } else {
                    approvals = None;
                }
            }
            maybe = input.next() => {
                match maybe {
                    Some(Ok(Event::Key(key)))
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                    {
                        match app.running_action(key, Instant::now()) {
                            Action::Cancel => {
                                app.end_provider_cost_pending();
                                app.stop_working();
                                return Ok(TurnEnd::Cancelled);
                            }
                            Action::ScrollUp(n) => app.scroll(n as i32),
                            Action::ScrollDown(n) => app.scroll(-(n as i32)),
                            _ if key.kind == KeyEventKind::Press && key.modifiers.is_empty()
                                && matches!(key.code, KeyCode::Char('y' | 'n')) =>
                            {
                                if let Some(approval) = app.approval.take() {
                                    let _ = approval.reply.send(key.code == KeyCode::Char('y'));
                                }
                            }
                            _ => {}
                        }
                        guard.draw(app)?;
                    }
                    Some(Ok(Event::Resize(_, _))) => guard.draw(app)?,
                    Some(Err(_)) | None => {
                        app.end_provider_cost_pending();
                        app.stop_working();
                        return Ok(TurnEnd::Cancelled);
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Sleep for `secs` in auto-loop mode while keeping the UI responsive — a 1-second
/// ticker updates a **live countdown** in the status line (`next iteration in 4:59`)
/// and PgUp/PgDn scrolling plus resize still redraw. Returns `true` if the operator asked to stop
/// (Ctrl-C / Esc, or the input stream closed), `false` if the sleep elapsed. The
/// countdown is measured against an absolute deadline, so tick drift can't make it
/// over- or under-sleep.
async fn sleep_or_interrupt(
    secs: u64,
    input: &mut EventStream,
    app: &mut App,
    guard: &mut TerminalGuard,
) -> Result<bool> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            // The first tick fires immediately (sets the initial countdown); then
            // once a second. We stop on the absolute deadline, not a tick count.
            _ = ticker.tick() => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(false);
                }
                app.status = Some(format!(
                    "next iteration in {} — Ctrl-C stops",
                    fmt_remaining(remaining)
                ));
                guard.draw(app)?;
            }
            maybe = input.next() => match maybe {
                Some(Ok(Event::Key(key)))
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    match key.code {
                        KeyCode::Char('c') if ctrl => return Ok(true),
                        KeyCode::Esc => return Ok(true),
                        KeyCode::PageUp => { app.scroll(10); guard.draw(app)?; }
                        KeyCode::PageDown => { app.scroll(-10); guard.draw(app)?; }
                        _ => {}
                    }
                }
                Some(Ok(Event::Resize(_, _))) => guard.draw(app)?,
                Some(Err(_)) | None => return Ok(true),
                _ => {}
            }
        }
    }
}

/// Convert provider-owned terminal control signals into the autonomy driver's
/// terminal state. This check runs before assessment, nudges, sleeps, or forced
/// settlement in both TUI loop modes.
fn provider_stop_terminal(stop: StopReason, refusal: Option<&str>) -> Option<LoopTerminal> {
    match stop {
        StopReason::CostCap => Some(LoopTerminal::Exhausted(BudgetHit::Cost)),
        StopReason::Refused => Some(LoopTerminal::Blocked(format!(
            "model refusal: {}",
            refusal.unwrap_or("unspecified")
        ))),
        StopReason::AuthRequired => Some(LoopTerminal::AuthRequired),
        StopReason::Done | StopReason::MaxSteps => None,
    }
}

/// A canceled future may leave a stateful provider paused inside custom-tool
/// handlers. Settle it before the TUI checkpoints the cancellation or accepts a
/// new instruction, and retain any usage/cost the provider reports on interrupt.
async fn settle_cancelled_agent<P: Provider>(
    agent: &Agent<P>,
    app: &mut App,
    summary: &mut TurnsSummary,
) {
    match agent.settle_provider_boundary().await {
        Ok(handoff) => {
            if handoff.usage.total_tokens > 0 {
                add_usage(&mut summary.usage, &handoff.usage);
                add_usage(&mut app.usage, &handoff.usage);
                app.apply(UiEvent::Usage(handoff.usage));
            }
            if let Some(cost) = handoff.cost_usd {
                summary.cost_usd = Some(cost);
                app.provider_cost_usd = Some(cost);
            }
            if let Some(category) = handoff.refusal {
                summary.refusal = Some(category);
            }
        }
        Err(error) => app.note(
            Role::Error,
            format!("provider cleanup after cancellation failed: {error}"),
        ),
    }
}

fn diagnostic_loop_stop(terminal: &LoopTerminal) -> crate::diagnostics::StopKind {
    match terminal {
        LoopTerminal::Done => crate::diagnostics::StopKind::Done,
        LoopTerminal::Exhausted(BudgetHit::Cost) => crate::diagnostics::StopKind::CostCap,
        LoopTerminal::Exhausted(_) => crate::diagnostics::StopKind::Budget,
        LoopTerminal::AuthRequired => crate::diagnostics::StopKind::AuthRequired,
        LoopTerminal::Blocked(reason) if reason.starts_with("model refusal:") => {
            crate::diagnostics::StopKind::Refused
        }
        LoopTerminal::Blocked(reason) if reason.contains("interrupted by operator") => {
            crate::diagnostics::StopKind::Cancelled
        }
        LoopTerminal::Blocked(_) => crate::diagnostics::StopKind::Blocked,
    }
}

/// Run the hunt self-assessment (a text-only [`Agent::complete_text`] call) while
/// keeping the TUI responsive: Ctrl-C/Esc interrupts (→ `None`), scroll/resize
/// still redraw. Returns the provider result, or `None` if the operator stopped.
async fn assess_or_interrupt<P: Provider>(
    agent: &Agent<P>,
    messages: &[Message],
    sink: &mut TuiSink,
    rx: &mut UnboundedReceiver<UiEvent>,
    input: &mut EventStream,
    app: &mut App,
    guard: &mut TerminalGuard,
) -> Result<Option<Result<TextOutcome, AgentError>>> {
    app.begin_provider_cost_pending();
    guard.draw(app)?;
    let fut = agent.complete_text_with_sink(messages, sink);
    tokio::pin!(fut);
    loop {
        tokio::select! {
            res = &mut fut => {
                while let Ok(event) = rx.try_recv() {
                    app.apply(event);
                }
                app.end_provider_cost_pending();
                guard.draw(app)?;
                return Ok(Some(res));
            }
            maybe = rx.recv() => {
                if let Some(event) = maybe {
                    app.apply(event);
                    while let Ok(event) = rx.try_recv() {
                        app.apply(event);
                    }
                    guard.draw(app)?;
                }
            }
            maybe = input.next() => match maybe {
                Some(Ok(Event::Key(key)))
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    match key.code {
                        KeyCode::Char('c') if ctrl => {
                            app.end_provider_cost_pending();
                            return Ok(None);
                        }
                        KeyCode::Esc => {
                            app.end_provider_cost_pending();
                            return Ok(None);
                        }
                        KeyCode::PageUp => { app.scroll(10); guard.draw(app)?; }
                        KeyCode::PageDown => { app.scroll(-10); guard.draw(app)?; }
                        _ => {}
                    }
                }
                Some(Ok(Event::Resize(_, _))) => guard.draw(app)?,
                Some(Err(_)) | None => {
                    app.end_provider_cost_pending();
                    return Ok(None);
                }
                _ => {}
            }
        }
    }
}

struct CompactWaitResult {
    report: Option<FoldReport>,
    queued: Vec<InputSubmission>,
}

enum CompactInputAction {
    Continue,
    Queue(InputSubmission),
    Cancel,
}

fn compaction_busy_note(queued: usize) -> String {
    if queued == 0 {
        "compacting… · type below; Enter queues".to_string()
    } else {
        format!(
            "compacting… · {queued} follow-up{} queued",
            if queued == 1 { "" } else { "s" }
        )
    }
}

/// Interpret one key while manual compaction owns the event loop. It deliberately
/// uses the idle editor map for text/navigation while retaining the compact wait's
/// stronger Ctrl-C/Esc cancellation contract.
fn compaction_input(app: &mut App, key: KeyEvent) -> CompactInputAction {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if (ctrl && key.code == KeyCode::Char('c')) || key.code == KeyCode::Esc {
        return CompactInputAction::Cancel;
    }
    match classify(key, Mode::Idle, app.input_empty()) {
        Action::Submit if app.backslash_before_cursor() => {
            app.newline_continuation();
            CompactInputAction::Continue
        }
        Action::Submit => {
            let submission = app.take_input();
            if submission.full.trim().is_empty() {
                CompactInputAction::Continue
            } else {
                CompactInputAction::Queue(submission)
            }
        }
        Action::ClearInput => {
            app.clear_input();
            CompactInputAction::Continue
        }
        Action::ScrollUp(n) => {
            app.scroll(n as i32);
            CompactInputAction::Continue
        }
        Action::ScrollDown(n) => {
            app.scroll(-(n as i32));
            CompactInputAction::Continue
        }
        Action::Edit => {
            app.edit(key);
            CompactInputAction::Continue
        }
        Action::RequestQuit | Action::Cancel | Action::None => CompactInputAction::Continue,
    }
}

/// Drive a manual `/compact` fold while keeping the TUI responsive: await the fold
/// (one summary LLM call), feeding the visible editor and collecting Enter-submitted
/// follow-ups while its immutable transcript borrow is active. Ctrl-C/Esc cancel the
/// fold, but both queued submissions and an unsubmitted draft survive.
async fn compact_or_interrupt<P: Provider>(
    agent: &Agent<P>,
    messages: &[Message],
    sink: &mut TuiSink,
    rx: &mut UnboundedReceiver<UiEvent>,
    input: &mut EventStream,
    app: &mut App,
    guard: &mut TerminalGuard,
) -> Result<CompactWaitResult> {
    app.begin_provider_cost_pending();
    let fut = agent.compact_now_with_sink(messages, sink);
    tokio::pin!(fut);
    let mut queued = Vec::new();
    // Animate the "compacting" spinner on a timer so it moves even though the fold emits
    // no events (one summary call); mirrors `run_turn`. First tick fires immediately.
    let mut spin = tokio::time::interval(Duration::from_millis(120));
    loop {
        tokio::select! {
            _ = spin.tick() => {
                app.tick_spinner();
                guard.draw(app)?;
            }
            report = &mut fut => {
                while let Ok(event) = rx.try_recv() {
                    app.apply(event);
                }
                app.end_provider_cost_pending();
                return Ok(CompactWaitResult {
                    report: Some(report),
                    queued,
                });
            },
            maybe = rx.recv() => {
                if let Some(event) = maybe {
                    app.apply(event);
                    while let Ok(event) = rx.try_recv() {
                        app.apply(event);
                    }
                    guard.draw(app)?;
                }
            }
            maybe = input.next() => match maybe {
                Some(Ok(Event::Key(key)))
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    match compaction_input(app, key) {
                        CompactInputAction::Cancel => {
                            app.end_provider_cost_pending();
                            return Ok(CompactWaitResult {
                                report: None,
                                queued,
                            });
                        }
                        CompactInputAction::Queue(submission) => {
                            queued.push(submission);
                            app.busy_note = Some(compaction_busy_note(queued.len()));
                        }
                        CompactInputAction::Continue => {}
                    }
                    guard.draw(app)?;
                }
                Some(Ok(Event::Paste(data))) => {
                    app.paste(&data);
                    guard.draw(app)?;
                }
                Some(Ok(Event::Resize(_, _))) => guard.draw(app)?,
                Some(Err(_)) | None => {
                    app.end_provider_cost_pending();
                    return Ok(CompactWaitResult {
                        report: None,
                        queued,
                    });
                }
                _ => {}
            }
        }
    }
}

/// Surface a manual-compaction result in the timeline. Token counts only (no
/// target data), so this is shown unredacted like the `[context]` footer.
fn report_compaction_tui(report: &FoldReport, app: &mut App) {
    if report.folded == 0 {
        app.note(Role::Dim, "nothing to compact yet".to_string());
    } else {
        let (_, threshold, window) = app.context.unwrap_or((0, None, 0));
        app.context = Some((report.after, threshold, window));
        app.context_split = None;
        app.provider_context_for_turn = false;
        app.note(
            Role::Prompt,
            format!(
                "compacted {} msg(s) → ~{} tok",
                report.folded,
                fmt_tokens(report.after)
            ),
        );
    }
}

/// Surface a parsed hunt self-assessment (status, progress, banked findings) in the
/// timeline. Raw text is redacted at render time when the channel is on, so entities
/// in model-reported progress/evidence stay masked.
fn report_assessment_tui(assessment: Option<&crate::autonomy::Assessment>, app: &mut App) {
    match assessment {
        None => app.note(Role::Dim, "assessment unparseable — treating as continue"),
        Some(a) => {
            let status = match a.status {
                AssessStatus::Complete => "complete",
                AssessStatus::Blocked => "blocked",
                AssessStatus::InProgress => "in progress",
                AssessStatus::Unknown => "unknown",
            };
            let progress = a.progress.trim();
            if progress.is_empty() {
                app.note(Role::Prompt, format!("assessment: {status}"));
            } else {
                app.note(
                    Role::Prompt,
                    format!("assessment: {status} — {}", one_line(progress, 160)),
                );
            }
            for f in &a.findings {
                let (title, evidence) = (f.title.trim(), f.evidence.trim());
                if evidence.is_empty() {
                    app.note(Role::Ok, format!("finding: {title}"));
                } else {
                    app.note(
                        Role::Ok,
                        format!("finding: {title} — {}", one_line(evidence, 160)),
                    );
                }
            }
        }
    }
}

/// A one-line operator-facing description of a hunt engine verdict.
fn describe_verdict_tui(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Complete => "goal met — evidence banked".to_string(),
        Verdict::Continue => "continuing".to_string(),
        Verdict::Pivot => "stagnation — forcing a different approach".to_string(),
        Verdict::Act => "no concrete progress — demanding an action".to_string(),
        Verdict::Blocked(r) => format!("blocked: {r}"),
    }
}

// ---------------------------------------------------------------------------
// Small display helpers (local; Phase 6 may consolidate with the CLI sink).
// ---------------------------------------------------------------------------

/// Collapse every run of whitespace (incl. newlines) to a single space — an uncapped,
/// one-line flattening so a value stays a single ratatui `Line` and soft-wraps cleanly
/// in a `Wrap { trim: false }` paragraph instead of being truncated.
fn flatten_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn one_line(text: &str, max: usize) -> String {
    let flat = flatten_ws(text);
    if flat.chars().count() > max {
        let kept: String = flat.chars().take(max).collect();
        format!("{kept}…")
    } else {
        flat
    }
}

fn fmt_tokens(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 1_000_000 {
        format_compact_number(n as f64 / 1_000.0, "k")
    } else {
        format_compact_number(n as f64 / 1_000_000.0, "m")
    }
}

/// Footer context occupancy keeps one decimal place (`47.6k`, not `47.6 k`).
fn fmt_context_tokens(n: u64) -> String {
    if n >= 999_950 {
        format!("{:.1}m", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn fmt_working_elapsed(elapsed: Duration) -> String {
    let total = elapsed.as_secs();
    let hours = total / 3_600;
    let minutes = (total % 3_600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

fn format_compact_number(value: f64, suffix: &str) -> String {
    let precision = if value < 10.0 {
        2
    } else if value < 100.0 {
        1
    } else {
        0
    };
    let mut number = format!("{value:.precision$}");
    if number.contains('.') {
        while number.ends_with('0') {
            number.pop();
        }
        if number.ends_with('.') {
            number.pop();
        }
    }
    format!("{number}{suffix}")
}

/// A countdown clock for the inter-iteration sleep: `m:ss`, or `h:mm:ss` past an
/// hour. Rounds the seconds **up** so the last visible value is `0:01`, never a
/// lingering `0:00` (the loop fires the instant the remainder reaches zero).
fn fmt_remaining(d: Duration) -> String {
    let total = d.as_secs() + u64::from(d.subsec_nanos() > 0);
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn large_paste(ch: char) -> String {
        ch.to_string().repeat(PASTE_CAPSULE_MIN_CHARS)
    }

    #[derive(Default)]
    struct CaptureRecorder(Mutex<Vec<Message>>);

    impl Recorder for CaptureRecorder {
        fn on_message(&self, msg: &Message) {
            self.0.lock().unwrap().push(msg.clone());
        }

        fn on_checkpoint(&self, _step: usize) {}
    }

    fn activity_entries(app: &App) -> Vec<(Role, &str)> {
        app.conversation
            .iter()
            .filter_map(|block| match block.kind {
                ConvKind::Activity(role) => Some((role, block.text.as_str())),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn tui_approval_channel_round_trips_yes_and_no() {
        let (approver, mut approvals) = approval_channel();
        let answers = tokio::spawn(async move {
            (
                approver.approve("first path").await,
                approver.approve("second path").await,
            )
        });

        let first = approvals.rx.recv().await.unwrap();
        assert_eq!(first.prompt, "first path");
        first.reply.send(true).unwrap();

        let second = approvals.rx.recv().await.unwrap();
        assert_eq!(second.prompt, "second path");
        second.reply.send(false).unwrap();

        assert_eq!(answers.await.unwrap(), (true, false));
    }

    #[tokio::test]
    async fn discarded_tui_approval_unblocks_the_waiter_as_denied() {
        let (approver, mut approvals) = approval_channel();
        let answer = tokio::spawn(async move { approver.approve("outside path").await });
        let mut app = App::new();
        app.approval = approvals.rx.recv().await;

        discard_pending_approval(&mut app, &mut approvals);

        assert!(app.approval.is_none());
        assert!(!answer.await.unwrap());
    }

    #[test]
    fn settled_resume_opens_idle_but_unanswered_boundary_runs() {
        assert!(!transcript_needs_turn(&[]));
        assert!(!transcript_needs_turn(&[
            Message::user("hello"),
            Message::assistant("done"),
        ]));
        assert!(transcript_needs_turn(&[Message::user("continue")]));
        assert!(transcript_needs_turn(&[Message::tool("call-1", "result")]));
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
    fn tool_calls_collapse_between_thinking_and_answer() {
        let mut app = App::new();
        app.apply(UiEvent::Reasoning("first ".into()));
        app.apply(UiEvent::ToolCall {
            name: "shell".into(),
            args: "ls".into(),
        });
        app.apply(UiEvent::ToolResult {
            name: "shell".into(),
            result: "a\nb".into(),
            ok: true,
        });
        app.apply(UiEvent::Reasoning("second".into()));
        app.apply(UiEvent::ToolCall {
            name: "read_file".into(),
            args: r#"{"path":"README.md"}"#.into(),
        });
        app.apply(UiEvent::ToolResult {
            name: "read_file".into(),
            result: "contents".into(),
            ok: true,
        });
        app.apply(UiEvent::Content("done".into()));
        app.apply(UiEvent::Context {
            used: 10,
            threshold: Some(800),
            window: 1000,
            split: None,
        });
        assert_eq!(app.conversation.len(), 3);
        assert_eq!(app.conversation[0].kind, ConvKind::Thinking);
        assert_eq!(app.conversation[0].text, "first second");
        assert_eq!(
            app.conversation[1].kind,
            ConvKind::TurnMetadata(TurnMetadata {
                tool_calls: 2,
                tokens: None,
            })
        );
        assert_eq!(app.conversation[2].kind, ConvKind::Answer);
        assert_eq!(app.conversation[2].text, "done");
        assert_eq!(app.context, Some((10, Some(800), 1000)));
    }

    #[test]
    fn twenty_calls_render_as_one_count_and_reset_next_turn() {
        let mut app = App::new();
        for n in 0..20 {
            app.apply(UiEvent::ToolCall {
                name: format!("tool-{n}"),
                args: "{}".into(),
            });
        }
        let shown = flatten(&conversation_text(&app));
        assert!(shown.contains("20 tools called"), "wrong summary: {shown}");
        assert_eq!(
            app.conversation
                .iter()
                .filter(|block| matches!(block.kind, ConvKind::TurnMetadata(_)))
                .count(),
            1
        );

        app.begin_assistant_turn();
        app.apply(UiEvent::ToolCall {
            name: "shell".into(),
            args: "true".into(),
        });
        assert_eq!(
            app.conversation.last().unwrap().kind,
            ConvKind::TurnMetadata(TurnMetadata {
                tool_calls: 1,
                tokens: None,
            })
        );
    }

    #[test]
    fn turn_group_order_is_stable_when_events_arrive_out_of_order() {
        let mut app = App::new();
        app.apply(UiEvent::Content("answer".into()));
        app.apply(UiEvent::ToolCall {
            name: "shell".into(),
            args: "true".into(),
        });
        app.apply(UiEvent::Reasoning("reasoning".into()));

        assert_eq!(app.conversation.len(), 3);
        assert_eq!(app.conversation[0].kind, ConvKind::Thinking);
        assert_eq!(
            app.conversation[1].kind,
            ConvKind::TurnMetadata(TurnMetadata {
                tool_calls: 1,
                tokens: None,
            })
        );
        assert_eq!(app.conversation[2].kind, ConvKind::Answer);
    }

    #[test]
    fn final_usage_joins_tool_metadata_before_an_already_streamed_answer() {
        let mut app = App::new();
        app.apply(UiEvent::Content("answer".into()));
        app.apply(UiEvent::ToolCall {
            name: "shell".into(),
            args: "true".into(),
        });
        app.apply(UiEvent::Usage(Usage {
            prompt_tokens: 1_170_000,
            completion_tokens: 20_100,
            total_tokens: 1_190_100,
            prompt_cache_hit_tokens: 1_000_000,
            prompt_cache_miss_tokens: 170_000,
        }));

        assert_eq!(app.conversation.len(), 2);
        assert_eq!(
            app.conversation[0].kind,
            ConvKind::TurnMetadata(TurnMetadata {
                tool_calls: 1,
                tokens: Some((1_170_000, 20_100)),
            })
        );
        assert_eq!(app.conversation[1].kind, ConvKind::Answer);
        let shown = flatten(&conversation_text(&app));
        assert!(
            shown.contains("1 tool called · 1.17m input · 20.1k output"),
            "wrong metadata: {shown}"
        );
    }

    #[test]
    fn no_tools_hides_counts_and_failures_but_not_safety_blocks() {
        let mut app = App::new();
        app.show_tools = false;
        app.apply(UiEvent::ToolCall {
            name: "shell".into(),
            args: "false".into(),
        });
        app.apply(UiEvent::ToolResult {
            name: "shell".into(),
            result: "exit 1".into(),
            ok: false,
        });
        app.apply(UiEvent::Blocked {
            name: "shell".into(),
            reason: "approval required".into(),
        });

        let shown = flatten(&conversation_text(&app));
        assert!(!shown.contains("tool called"), "tool count shown: {shown}");
        assert!(!shown.contains("exit 1"), "tool failure shown: {shown}");
        assert!(
            shown.contains("approval required"),
            "safety block hidden: {shown}"
        );
    }

    #[test]
    fn blocked_shell_command_stays_visible_redacted_and_bounded_under_no_tools() {
        let mut app = App::new();
        app.show_tools = false;
        app.channel = chan(false, &["private.example"]);
        let command = format!(
            "cd /tmp/work\n&& curl https://private.example/{}",
            "x".repeat(400)
        );
        app.apply(UiEvent::BlockedCommand {
            name: "shell".into(),
            reason: "catastrophic command".into(),
            command: command.clone(),
        });

        let plain = flatten(&conversation_text(&app));
        assert!(plain.contains("shell blocked"), "{plain}");
        assert!(plain.contains("command: cd /tmp/work && curl"), "{plain}");
        assert!(plain.contains('…'), "long preview was not elided: {plain}");
        let command_line = plain
            .lines()
            .find(|line| line.contains("command:"))
            .expect("command preview");
        assert!(
            command_line.chars().count()
                <= "  command: ".chars().count() + crate::agent::BLOCKED_COMMAND_PREVIEW_CHARS + 1,
            "preview exceeded cap: {command_line}"
        );

        // Activating redaction later must still process the full raw command before
        // truncation; the conversation block does not retain a pre-truncated leak.
        app.channel.activate();
        let redacted = flatten(&conversation_text(&app));
        assert!(!redacted.contains("private.example"), "{redacted}");
        assert!(redacted.contains("command:"), "{redacted}");
        assert_eq!(
            app.conversation[0].blocked_command.as_deref(),
            Some(command.as_str())
        );
    }

    #[test]
    fn shell_timeout_line_shows_limit_and_elapsed_without_partial_payload() {
        let mut app = App::new();
        app.apply(UiEvent::ToolCall {
            name: "shell".into(),
            args: r#"{"command":"private"}"#.into(),
        });
        app.apply(UiEvent::ToolResult {
            name: "shell".into(),
            result: "[tool error] timed out after 280.003s (limit 280s)\n\
                     [partial output before timeout]\nPRIVATE_PARTIAL_OUTPUT"
                .into(),
            ok: false,
        });

        let failure = app
            .conversation
            .iter()
            .find(|block| block.kind == ConvKind::Activity(Role::Error))
            .expect("timeout activity line");
        assert_eq!(
            failure.text,
            "shell failed  [tool error] timed out after 280.003s (limit 280s)"
        );
        assert!(!failure.text.contains("PRIVATE_PARTIAL_OUTPUT"));
    }

    #[test]
    fn no_tools_still_shows_token_traffic() {
        let mut app = App::new();
        app.show_tools = false;
        app.apply(UiEvent::ToolCall {
            name: "shell".into(),
            args: "true".into(),
        });
        app.apply(UiEvent::Usage(Usage {
            prompt_tokens: 52_600,
            completion_tokens: 900,
            total_tokens: 53_500,
            ..Default::default()
        }));

        let shown = flatten(&conversation_text(&app));
        assert!(!shown.contains("tool called"), "tool count shown: {shown}");
        assert!(
            shown.contains("52.6k input · 900 output"),
            "token traffic hidden: {shown}"
        );
    }

    #[test]
    fn tool_round_budget_startup_note_distinguishes_finite_and_unlimited() {
        let mut app = App::new();
        app.note(
            Role::Prompt,
            crate::agent::tool_round_budget_line(crate::agent::DEFAULT_MAX_TOOL_ROUNDS),
        );
        app.note(Role::Prompt, crate::agent::tool_round_budget_line(0));
        let entries = activity_entries(&app);
        assert!(entries[0].1.contains("max 400 per run"));
        assert!(entries[0].1.contains("batches count as one"));
        assert!(entries[1].1.contains("unlimited per run"));
    }

    #[test]
    fn diagnostic_path_survives_the_alternate_screen_and_reaches_human_log() {
        let transcript = std::env::temp_dir().join(format!(
            "bsk-diag-tui-transcript-{}.log",
            uuid::Uuid::new_v4()
        ));
        let journal = std::path::PathBuf::from("/tmp/bsk-fixture-debug.jsonl");
        let channel = Arc::new(RedactionChannel::disabled());
        let mut app = App::new();
        app.log = Some(LogSink::open(&transcript, channel, "fixture-model").unwrap());
        app.note_diagnostic_status_value(crate::diagnostics::Status {
            run_id: "00000000-0000-4000-8000-000000000001".into(),
            path: Some(journal.clone()),
            availability: crate::diagnostics::Availability::Active,
            error_kind: None,
        });
        assert!(
            activity_entries(&app)
                .iter()
                .any(|(_, line)| line.contains(journal.to_str().unwrap()))
        );
        app.note_diagnostic_status_value(crate::diagnostics::Status {
            run_id: "00000000-0000-4000-8000-000000000001".into(),
            path: Some(journal.clone()),
            availability: crate::diagnostics::Availability::Unavailable,
            error_kind: Some("permission_denied"),
        });
        assert!(activity_entries(&app).iter().any(|(role, line)| {
            *role == Role::Error
                && line.contains("unavailable")
                && line.contains("permission_denied")
        }));
        drop(app);
        let logged = std::fs::read_to_string(&transcript).unwrap();
        assert!(logged.contains(journal.to_str().unwrap()), "{logged}");
        assert!(logged.contains("permission_denied"), "{logged}");
        std::fs::remove_file(transcript).ok();
    }

    #[test]
    fn tool_summary_never_exposes_names_or_arguments() {
        let mut app = App::new();
        let long_path = "/home/alice/engagements/acme/poc/case-actions/count_items.py";
        let args = format!("{{\"path\":   \"{long_path}\",\n  \"mode\": \"w\"}}");
        app.apply(UiEvent::ToolCall {
            name: "write_file".into(),
            args,
        });
        let shown = flatten(&conversation_text(&app));
        assert!(shown.contains("1 tool called"), "summary missing: {shown}");
        assert!(!shown.contains("write_file"), "tool name leaked: {shown}");
        assert!(!shown.contains(long_path), "tool arguments leaked: {shown}");
    }

    #[test]
    fn compact_screen_keeps_existing_tool_records_in_transcript_log() {
        let path =
            std::env::temp_dir().join(format!("bsk-compact-tool-log-{}.log", uuid::Uuid::new_v4()));
        let mut app = App::new();
        app.log =
            Some(LogSink::open(&path, Arc::new(RedactionChannel::disabled()), "fixture").unwrap());
        app.apply(UiEvent::ToolCall {
            name: "shell".into(),
            args: r#"{"command":"printf fixture-detail"}"#.into(),
        });
        app.apply(UiEvent::ToolResult {
            name: "shell".into(),
            result: "fixture-result".into(),
            ok: true,
        });
        let shown = flatten(&conversation_text(&app));
        assert!(shown.contains("1 tool called"), "summary missing: {shown}");
        assert!(
            !shown.contains("fixture-detail"),
            "arguments leaked: {shown}"
        );
        assert!(!shown.contains("fixture-result"), "result leaked: {shown}");

        drop(app);
        let logged = std::fs::read_to_string(&path).unwrap();
        assert!(logged.contains("shell"), "tool record missing: {logged}");
        assert!(logged.contains("fixture-detail"), "args missing: {logged}");
        assert!(
            logged.contains("fixture-result"),
            "result missing: {logged}"
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn flatten_ws_collapses_without_truncating() {
        assert_eq!(flatten_ws("a   b\n\tc    d"), "a b c d");
        assert_eq!(flatten_ws(&"x".repeat(500)).chars().count(), 500); // no cap
    }

    #[test]
    fn idle_ctrl_c_requires_two_consecutive_presses() {
        let mut app = App::new();
        assert!(!app.request_quit(), "first Ctrl-C must not quit");
        assert!(app.quit_armed, "first Ctrl-C arms the confirmation");
        assert!(app.request_quit(), "second consecutive Ctrl-C quits");
    }

    #[test]
    fn any_other_key_cancels_the_pending_quit() {
        let mut app = App::new();
        assert!(!app.request_quit()); // arm
        app.disarm_quit(); // stands in for any non-Ctrl-C key / paste
        assert!(!app.quit_armed, "another key cancels the pending quit");
        // After cancelling, a lone Ctrl-C only re-arms (does not quit).
        assert!(!app.request_quit());
    }

    #[test]
    fn footer_shows_quit_confirmation_only_while_armed() {
        let mut app = App::new();
        app.mode = Mode::Idle;
        let plain: String = footer_line(&app)
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(plain.contains("quit"), "{plain}");
        assert!(!plain.contains("again to quit"), "{plain}");

        app.request_quit(); // arm
        let armed: String = footer_line(&app)
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(armed.contains("press Ctrl-C again to quit"), "{armed}");
    }

    #[test]
    fn key_model_idle() {
        // q is NOT quit — it types.
        assert_eq!(
            classify(key(KeyCode::Char('q')), Mode::Idle, true),
            Action::Edit
        );
        // Idle Ctrl-C is a *request* (guarded by the two-press confirm), not an
        // immediate quit; Esc never exits an idle session.
        assert_eq!(
            classify(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                Mode::Idle,
                true
            ),
            Action::RequestQuit
        );
        // Esc never quits: a no-op on an empty input, clear otherwise.
        assert_eq!(classify(key(KeyCode::Esc), Mode::Idle, true), Action::None);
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
        assert_eq!(classify(key(KeyCode::Tab), Mode::Idle, true), Action::None);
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
        assert_eq!(
            classify(key(KeyCode::Up), Mode::Running, true),
            Action::None,
            "Up must never change from history navigation into conversation scrolling"
        );
        assert_eq!(
            classify(key(KeyCode::Down), Mode::Running, true),
            Action::None,
            "Down must never change from history navigation into conversation scrolling"
        );
        // Typing is ignored while the agent works.
        assert_eq!(
            classify(key(KeyCode::Char('x')), Mode::Running, true),
            Action::None
        );
    }

    #[test]
    fn mythos_escape_confirms_on_a_second_press() {
        let mut app = App {
            escape_to_cancel: EscapeToCancel::Twice { deadline: None },
            ..App::default()
        };
        let now = Instant::now();
        let esc = key(KeyCode::Esc);
        assert!(footer_str(&app).contains("Esc ×2"));
        assert_eq!(app.running_action(esc, now), Action::None);
        assert!(footer_str(&app).contains("press Esc again to cancel"));

        let repeat = KeyEvent {
            kind: KeyEventKind::Repeat,
            ..esc
        };
        assert_eq!(app.running_action(repeat, now), Action::None);
        assert_eq!(
            app.running_action(esc, now + Duration::from_millis(200)),
            Action::Cancel
        );
        assert!(!footer_str(&app).contains("press Esc again"));
    }

    #[test]
    fn mythos_escape_confirmation_expires_or_clears_after_another_key() {
        let mut app = App {
            escape_to_cancel: EscapeToCancel::Twice { deadline: None },
            ..App::default()
        };
        let now = Instant::now();
        let esc = key(KeyCode::Esc);
        assert_eq!(app.running_action(esc, now), Action::None);
        let after_expiry = now + ESC_CANCEL_WINDOW;
        assert_eq!(app.running_action(esc, after_expiry), Action::None);
        assert_eq!(
            app.running_action(key(KeyCode::Tab), after_expiry),
            Action::None
        );
        assert_eq!(app.running_action(esc, after_expiry), Action::None);
    }

    #[test]
    fn mythos_ctrl_c_cancels_without_escape_confirmation() {
        let mut app = App {
            escape_to_cancel: EscapeToCancel::Twice { deadline: None },
            ..App::default()
        };
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.running_action(ctrl_c, Instant::now()), Action::Cancel);
    }

    #[test]
    fn input_edit_and_take() {
        let mut app = App::new();
        assert!(app.input_empty());
        for c in "hi".chars() {
            app.edit(key(KeyCode::Char(c)));
        }
        assert!(!app.input_empty());
        assert_eq!(app.take_input().full, "hi");
        assert!(app.input_empty()); // reset after take
    }

    #[test]
    fn paste_capsules_start_at_1024_unicode_characters() {
        let mut app = App::new();
        let below = "🦀".repeat(PASTE_CAPSULE_MIN_CHARS - 1);
        app.paste(&below);
        assert!(app.paste_capsules.is_empty());
        assert_eq!(app.visible_input(), below);

        app.clear_input();
        let boundary = "🦀".repeat(PASTE_CAPSULE_MIN_CHARS);
        app.paste(&boundary);
        assert_eq!(app.paste_capsules.len(), 1);
        assert_eq!(
            app.visible_input(),
            "[pasted-1-1024-chars]",
            "the label count must use Unicode characters, not UTF-8 bytes"
        );
        let submission = app.take_input();
        assert_eq!(submission.full, boundary);
        assert_eq!(submission.display, "[pasted-1-1024-chars]");
        assert!(app.paste_capsules.is_empty(), "submit releases payloads");
    }

    #[test]
    fn paste_capsules_preserve_mixed_text_newlines_and_multiple_payloads() {
        let mut app = App::new();
        let first = "α\n".repeat(PASTE_CAPSULE_MIN_CHARS / 2);
        let second = large_paste('b');
        app.input.insert_str("before:");
        app.paste(&first);
        app.input.insert_str(":between:");
        app.paste(&second);
        app.input.insert_str(":after");

        let visible = app.visible_input();
        assert!(visible.contains("[pasted-1-1024-chars]"));
        assert!(visible.contains("[pasted-2-1024-chars]"));
        assert!(!visible.contains('α') && !visible.contains(&second));
        let submission = app.take_input();
        assert_eq!(
            submission.full,
            format!("before:{first}:between:{second}:after")
        );
        assert_eq!(submission.safe_labels.len(), 2);
    }

    #[test]
    fn paste_expansion_is_one_pass_not_recursive() {
        let marker_two = "[pasted-2-1024-chars]";
        let first = format!(
            "{marker_two}{}",
            "a".repeat(PASTE_CAPSULE_MIN_CHARS - marker_two.chars().count())
        );
        let second = large_paste('b');
        let mut app = App::new();
        app.paste(&first);
        app.input.insert_str("|");
        app.paste(&second);

        let submission = app.take_input();
        assert_eq!(submission.full, format!("{first}|{second}"));
        assert_eq!(submission.full.matches(marker_two).count(), 1);
    }

    #[test]
    fn deleting_or_clearing_a_capsule_releases_its_payload() {
        let payload = large_paste('x');
        let mut app = App::new();
        app.paste(&payload);
        let marker = app.visible_input();
        app.edit(key(KeyCode::Backspace));
        assert!(
            app.paste_capsules.is_empty(),
            "a damaged marker must immediately drop its hidden payload"
        );
        let submission = app.take_input();
        assert_eq!(submission.full, &marker[..marker.len() - 1]);
        assert!(!submission.full.contains(&payload));

        app.paste(&payload);
        app.clear_input();
        assert!(app.input_empty());
        assert!(app.paste_capsules.is_empty());
    }

    #[test]
    fn compact_echo_but_full_model_history_and_recorder_submission() {
        let payload = large_paste('q');
        let mut app = App::new();
        app.input.insert_str("prefix ");
        app.paste(&payload);
        app.input.insert_str(" suffix");
        let submission = app.take_input();
        let expected = format!("prefix {payload} suffix");
        let display = submission.display.clone();

        let history_path =
            std::env::temp_dir().join(format!("bsk-tui-capsule-hist-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&history_path);
        record_input(&mut app, &Some(history_path.clone()), &submission.full);
        let capture = Arc::new(CaptureRecorder::default());
        let recorder: Option<Arc<dyn Recorder>> = Some(capture.clone());
        let mut messages = Vec::new();
        submit_turn(&mut app, &recorder, &mut messages, submission);

        assert_eq!(messages[0].content.as_deref(), Some(expected.as_str()));
        assert_eq!(app.history, vec![expected.clone()]);
        assert_eq!(crate::history::load(&history_path), vec![expected.clone()]);
        assert_eq!(
            capture.0.lock().unwrap()[0].content.as_deref(),
            Some(expected.as_str())
        );
        let echo = app.conversation.last().unwrap();
        assert_eq!(echo.text, display);
        assert!(!echo.text.contains(&payload));
        std::fs::remove_file(history_path).ok();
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
        assert_eq!(app.take_input().full, "line1\nline2");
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
    fn unified_conversation_uses_all_flexible_height() {
        let [title, conversation, input, footer] = pane_areas(Rect::new(0, 0, 80, 24));
        assert_eq!(title.height, 1);
        assert_eq!(conversation.height, 18);
        assert_eq!(input.height, INPUT_HEIGHT);
        assert_eq!(footer.height, 1);

        let [_, tall_conversation, _, _] = pane_areas(Rect::new(0, 0, 80, 48));
        assert_eq!(tall_conversation.height, 42);

        let [_, odd_conversation, _, _] = pane_areas(Rect::new(0, 0, 80, 25));
        assert_eq!(odd_conversation.height, 19);

        let [_, minimum_conversation, _, _] = pane_areas(Rect::new(0, 0, MIN_WIDTH, MIN_HEIGHT));
        assert_eq!(minimum_conversation.height, 9);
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

    fn footer_str(app: &App) -> String {
        footer_line(app)
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect()
    }

    fn footer_str_at(app: &App, now: Instant) -> String {
        footer_line_at(app, now)
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect()
    }

    #[test]
    fn footer_matches_context_turn_io_cost_and_working_contract() {
        let now = Instant::now();
        let mut app = App::new();
        app.mode = Mode::Running;
        app.model = "claude-mythos-5-2".to_string();
        app.provider_cost_usd = Some(1.0);
        app.begin_provider_cost_pending();
        app.apply(UiEvent::Context {
            used: 47_600,
            threshold: None,
            window: 1_000_000,
            split: ContextSplit::checked(47_600, 40_000, 7_600),
        });
        // Mythos cache reads are $0.40/M: 125k adds exactly five cents.
        app.apply(UiEvent::ResponseUsage(ResponseUsage {
            cache_read_input_tokens: 125_000,
            ..Default::default()
        }));
        app.start_working(now - Duration::from_secs(10 * 60 + 11));

        let footer = footer_str_at(&app, now);
        assert!(
            footer.contains(
                "ctx 47.6k . 4.8% . turn I/O 125k in / 0 out . ~$1.05 . ⠋ Working for 10m 11s"
            ),
            "{footer}"
        );
    }

    #[test]
    fn working_timer_formats_advances_and_resets_per_visible_turn() {
        let now = Instant::now();
        let mut app = App::new();
        app.mode = Mode::Running;
        app.start_working(now);
        assert!(footer_str_at(&app, now + Duration::from_secs(11)).contains("Working for 11s"));
        assert!(
            footer_str_at(&app, now + Duration::from_secs(10 * 60 + 11))
                .contains("Working for 10m 11s")
        );
        assert!(
            footer_str_at(&app, now + Duration::from_secs(2 * 3_600 + 3 * 60 + 11))
                .contains("Working for 2h 3m 11s")
        );

        app.stop_working();
        assert!(!footer_str_at(&app, now).contains("Working for"));
        app.start_working(now + Duration::from_secs(20));
        assert!(footer_str_at(&app, now + Duration::from_secs(23)).contains("Working for 3s"));

        app.auto = true;
        app.hunt = true;
        assert!(
            footer_str_at(&app, now + Duration::from_secs(143))
                .contains("hunt · Working for 2m 3s")
        );
    }

    #[test]
    fn footer_shows_running_cost_from_the_start() {
        let mut app = App::new();
        app.model = "deepseek-flash".to_string(); // a priced model
        // A priced model shows the running cost from the first frame (at
        // ~$0.00), before any usage — so a long autonomous iteration doesn't
        // look costless while it runs. (Regression: it used to be gated on usage.)
        let f0 = footer_str(&app);
        assert!(f0.contains("~$0.00"), "cost absent at zero usage: {f0}");
        // After a turn reports usage, the cumulative ~$ estimate grows.
        app.usage = Usage {
            prompt_tokens: 1_000_000,
            completion_tokens: 500_000,
            total_tokens: 1_500_000,
            ..Default::default()
        };
        let f = footer_str(&app);
        assert!(f.contains("~$"), "running cost estimate missing: {f}");
        assert!(!f.contains("~$0.00"), "cost did not grow with usage: {f}");
    }

    #[test]
    fn footer_omits_cost_for_unpriced_model() {
        let mut app = App::new();
        app.model = "some-unknown-model".to_string();
        app.usage = Usage {
            total_tokens: 100,
            completion_tokens: 100,
            ..Default::default()
        };
        assert!(
            !footer_str(&app).contains('$'),
            "priced an unknown model in the footer"
        );
    }

    #[test]
    fn authoritative_provider_spend_starts_at_zero_and_replaces_the_estimate() {
        let mut app = App::new();
        app.model = "deepseek-flash".to_string();
        app.usage = Usage {
            prompt_tokens: 1_000_000,
            completion_tokens: 1_000_000,
            total_tokens: 2_000_000,
            ..Default::default()
        };
        app.provider_cost_usd = Some(0.0);
        let initial = footer_str(&app);
        assert!(initial.contains(" $0.00"), "cost missing: {initial}");
        assert!(
            !initial.contains("~$"),
            "estimate won precedence: {initial}"
        );

        app.begin_provider_cost_pending();
        let pending = footer_str(&app);
        assert!(
            pending.contains("$0.00 +pending"),
            "unresolved SDK increment looks settled: {pending}"
        );

        app.apply(UiEvent::ProviderCost { spent_usd: 1.25 });
        app.end_provider_cost_pending();
        let updated = footer_str(&app);
        assert!(updated.contains(" $1.25"), "cost stale: {updated}");
        assert!(
            !updated.contains("~$"),
            "estimate won precedence: {updated}"
        );
        assert!(
            activity_entries(&app).is_empty(),
            "ordinary spend updates must not create warning lines"
        );

        app.apply(UiEvent::CostWarning {
            percent: 50,
            spent_usd: 5.0,
            cap_usd: 10.0,
        });
        let entries = activity_entries(&app);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].1.contains("50% of cap"));
    }

    #[test]
    fn mythos_cost_advances_with_each_response_then_reconciles_exactly() {
        let mut app = App::new();
        app.model = "claude-mythos-5-2".to_string();
        app.provider_cost_usd = Some(1.0);
        app.begin_provider_cost_pending();
        assert!(footer_str(&app).contains("$1.00 +pending"));

        // The same SDK response updates context, visible turn I/O, and
        // provisional pricing. It still must not enter authoritative session
        // accounting or the stable transcript metadata before settlement.
        app.apply(UiEvent::Context {
            used: 350_000,
            threshold: None,
            window: 1_000_000,
            split: ContextSplit::checked(350_000, 300_000, 50_000),
        });
        assert!(
            !footer_str(&app).contains("turn I/O"),
            "a one-response context split must not masquerade as cumulative turn traffic"
        );
        app.apply(UiEvent::ResponseUsage(ResponseUsage {
            uncached_input_tokens: 1_000_000,
            ..Default::default()
        }));
        let first = footer_str(&app);
        assert!(
            first.contains("ctx 350.0k . 35.0% . turn I/O 1m in / 0 out"),
            "{first}"
        );
        assert!(first.contains("~$17.00"), "{first}");
        assert!(!first.contains("+pending"), "{first}");
        assert_eq!(app.turn_usage.total_tokens, 0);

        // A later response after a tool pause accumulates rather than replacing
        // the first response's pricing counters or touching final token
        // accounting. Context occupancy replaces with the latest individual
        // response while turn I/O remains monotonic.
        app.apply(UiEvent::Context {
            used: 360_000,
            threshold: None,
            window: 1_000_000,
            split: ContextSplit::checked(360_000, 340_000, 20_000),
        });
        app.apply(UiEvent::ResponseUsage(ResponseUsage {
            output_tokens: 1_000_000,
            ..Default::default()
        }));
        let second = footer_str(&app);
        assert!(
            second.contains("ctx 360.0k . 36.0% . turn I/O 1m in / 1m out"),
            "{second}"
        );
        assert!(second.contains("~$97.00"), "{second}");
        assert_eq!(app.pending_response_usage.uncached_input_tokens, 1_000_000);
        assert_eq!(app.pending_response_usage.output_tokens, 1_000_000);
        assert_eq!(app.usage.total_tokens, 0);
        assert_eq!(app.turn_usage.total_tokens, 0);
        assert_eq!(app.turn_io.prompt_tokens, 1_000_000);
        assert_eq!(app.turn_io.completion_tokens, 1_000_000);

        // ResultMessage's SDK spend and usage are authoritative. Cost replaces
        // its estimate, and final aggregate usage atomically replaces the
        // provisional turn-I/O counters instead of being added to them.
        app.apply(UiEvent::ProviderCost { spent_usd: 94.25 });
        app.apply(UiEvent::Usage(Usage {
            prompt_tokens: 1_250_000,
            completion_tokens: 750_000,
            total_tokens: 2_000_000,
            ..Default::default()
        }));
        app.mode = Mode::Idle;
        let settled = footer_str(&app);
        assert!(
            settled.contains("turn I/O 1.25m in / 750k out"),
            "{settled}"
        );
        assert!(settled.contains("$94.25"), "{settled}");
        assert!(!settled.contains('~'), "{settled}");
        assert!(!settled.contains("+pending"), "{settled}");
        assert!(app.pending_response_usage.is_empty());
    }

    #[test]
    fn unpriceable_or_failed_provider_call_keeps_an_honest_fallback() {
        let mut app = App::new();
        app.model = "managed-mythos".to_string();
        app.provider_cost_usd = Some(2.0);
        app.begin_provider_cost_pending();
        app.apply(UiEvent::ResponseUsage(ResponseUsage {
            output_tokens: 100,
            ..Default::default()
        }));
        let pending = footer_str(&app);
        assert!(pending.contains("$2.00 +pending"), "{pending}");
        assert!(!pending.contains("~$"), "{pending}");

        // Failure/cancellation drops the unresolved cost estimate but retains
        // the actual response traffic for this now-idle visible turn.
        app.end_provider_cost_pending();
        let failed = footer_str(&app);
        assert!(failed.contains("$2.00"), "{failed}");
        assert!(!failed.contains("+pending"), "{failed}");
        assert!(failed.contains("turn I/O 0 in / 100 out"), "{failed}");
        assert!(app.pending_response_usage.is_empty());

        // The next visible turn, not the idle boundary, resets the display.
        app.begin_assistant_turn();
        assert!(!footer_str(&app).contains("turn I/O"));
    }

    #[test]
    fn internal_response_usage_advances_cost_without_touching_visible_turn_io() {
        let mut app = App::new();
        app.model = "claude-mythos-5-2".to_string();
        app.provider_cost_usd = Some(1.0);
        app.begin_provider_cost_pending();

        app.apply(UiEvent::InternalResponseUsage(ResponseUsage {
            uncached_input_tokens: 1_000_000,
            output_tokens: 10,
            ..Default::default()
        }));
        let internal = footer_str(&app);
        assert!(internal.contains("~$"), "{internal}");
        assert!(!internal.contains("turn I/O"), "{internal}");

        app.apply(UiEvent::ResponseUsage(ResponseUsage {
            cache_read_input_tokens: 125_000,
            output_tokens: 7,
            ..Default::default()
        }));
        assert_eq!(app.turn_io.prompt_tokens, 125_000);
        assert_eq!(app.turn_io.completion_tokens, 7);
        assert!(
            footer_str(&app).contains("turn I/O 125k in / 7 out"),
            "{}",
            footer_str(&app)
        );
    }

    #[test]
    fn sdk_context_replaces_estimate_and_stays_beside_cost_when_clipped() {
        let mut app = App::new();
        app.mode = Mode::Idle;
        app.provider_cost_usd = Some(1.25);

        // The agent may publish a pre-request estimate first; the later SDK
        // response is authoritative for the current model request.
        app.apply(UiEvent::ContextEstimate {
            used: 200_000,
            threshold: None,
            window: 1_000_000,
        });
        app.apply(UiEvent::Context {
            used: 350_000,
            threshold: None,
            window: 1_000_000,
            split: ContextSplit::checked(350_000, 300_000, 50_000),
        });
        app.apply(UiEvent::ContextEstimate {
            used: 100_000,
            threshold: None,
            window: 1_000_000,
        });
        app.apply(UiEvent::ResponseUsage(ResponseUsage {
            uncached_input_tokens: 300_000,
            output_tokens: 50_000,
            ..Default::default()
        }));
        assert_eq!(app.context, Some((350_000, None, 1_000_000)));

        let footer = footer_str(&app);
        let context_at = footer
            .find("ctx 350.0k . 35.0%")
            .expect("context calculation");
        let io_at = footer.find("turn I/O 300k in / 50k out");
        let io_at = io_at.expect("visible turn I/O");
        let cost_at = footer.find("$1.25").expect("provider cost");
        let hint_at = footer.find("Enter send").expect("keyboard hint");
        assert!(
            context_at < io_at && io_at < cost_at && cost_at < hint_at,
            "wrong order: {footer}"
        );

        // Forty columns is the supported minimum. Metrics render first, so the
        // context occupancy and turn-I/O label remain first; later values and
        // control text may clip.
        let screen = frame_string(&app, MIN_WIDTH, MIN_HEIGHT);
        assert!(
            screen.contains("ctx 350.0k . 35.0% . turn I/O"),
            "context clipped: {screen}"
        );

        // A new visible assistant exchange may fall back to its fresh estimate.
        app.begin_assistant_turn();
        app.apply(UiEvent::ContextEstimate {
            used: 125_000,
            threshold: None,
            window: 1_000_000,
        });
        assert_eq!(app.context, Some((125_000, None, 1_000_000)));
        assert_eq!(app.context_split, None);
        assert_eq!(app.turn_io.total_tokens, 0);
    }

    #[test]
    fn unknown_context_window_keeps_the_token_only_fallback() {
        let mut app = App::new();
        app.apply(UiEvent::ContextEstimate {
            used: 52_600,
            threshold: None,
            window: 0,
        });
        let footer = footer_str(&app);
        assert!(footer.contains("ctx 52.6k"), "missing fallback: {footer}");
        assert!(!footer.contains('%'), "fabricated percentage: {footer}");
    }

    #[test]
    fn fmt_context_tokens_avoids_1000k_rounding() {
        assert_eq!(fmt_context_tokens(999), "999");
        assert_eq!(fmt_context_tokens(47_600), "47.6k");
        assert_eq!(fmt_context_tokens(999_949), "999.9k");
        assert_eq!(fmt_context_tokens(999_950), "1.0m");
        assert_eq!(fmt_context_tokens(1_000_000), "1.0m");
    }

    #[test]
    fn malformed_or_missing_context_split_never_reaches_the_footer() {
        let mut app = App::new();
        app.apply(UiEvent::Context {
            used: 12,
            threshold: None,
            window: 1_000,
            split: Some(ContextSplit {
                input_tokens: 7,
                output_tokens: 4,
            }),
        });
        assert_eq!(app.context, Some((12, None, 1_000)));
        assert_eq!(app.context_split, None);
        let footer = footer_str(&app);
        assert!(footer.contains("ctx 12 . 1.2%"), "{footer}");
        assert!(!footer.contains(" in / "), "{footer}");
    }

    // -- Slice 4d: whole-TUI redaction + the badge --------------------------

    /// A redaction channel over `names` (scope seeds), on or off, mask style.
    fn chan(on: bool, names: &[&str]) -> Arc<RedactionChannel> {
        let scope: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        Arc::new(RedactionChannel::new(
            crate::redact::build_for(&scope, &[]),
            crate::redact::RedactStyle::Mask,
            on,
        ))
    }

    /// Flatten rendered `Text` to a plain string (all spans, lines `\n`-joined).
    fn flatten(text: &Text) -> String {
        text.lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Concatenate the whole rendered frame into one string (row-major) for
    /// substring assertions — the golden-frame check.
    fn frame_string(app: &App, w: u16, h: u16) -> String {
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| render(f, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn no_seed_start_renders_idle_not_running() {
        // Bare `berserker` opens with an empty transcript; `tui::run` flips to Idle up
        // front (the fix for the frozen Running-mode TUI). The footer must show the
        // interactive hint, not the "working…" turn-in-flight line.
        let mut app = App::new();
        app.mode = Mode::Idle; // what `tui::run` sets when there is no seed task
        let s = frame_string(&app, 80, 24);
        assert!(s.contains("Enter send"), "idle footer hint missing: {s}");
        assert!(
            !s.contains("Working"),
            "a no-seed start must not look like a running turn: {s}"
        );
    }

    #[test]
    fn operator_approval_popup_names_the_path_and_choices() {
        let mut app = App::new();
        app.mode = Mode::Running;
        let (reply, _answer) = oneshot::channel();
        app.approval = Some(ApprovalRequest {
            prompt: "the model wants to write OUTSIDE the writable area: /srv/dream/file.md".into(),
            reply,
        });

        let shown = frame_string(&app, 110, 30);

        assert!(shown.contains("Operator approval"), "{shown}");
        assert!(shown.contains("/srv/dream/file.md"), "{shown}");
        assert!(
            shown.contains("y allow this path for the session"),
            "{shown}"
        );
        assert!(shown.contains("n deny"), "{shown}");
    }

    #[test]
    fn running_footer_shows_a_spinner_frame() {
        let mut app = App::new();
        app.mode = Mode::Running;
        let s = frame_string(&app, 80, 24);
        // The default spinner's first frame is the braille "dots" head (evildojo theme).
        assert!(
            s.contains('⠋'),
            "spinner frame missing from running footer: {s}"
        );
    }

    #[test]
    fn message_pane_unchanged_while_running_spinner_only_in_footer() {
        // While a turn processes the message pane keeps showing the operator's draft —
        // no "working" takeover — and the spinner shows only in the footer.
        let mut app = App::new();
        app.set_input("my half-typed draft");
        app.mode = Mode::Running;
        let s = frame_string(&app, 80, 24);
        assert!(
            s.contains("my half-typed draft"),
            "the draft must stay visible while running: {s}"
        );
        assert!(s.contains('⠋'), "footer spinner missing while running: {s}");
    }

    #[test]
    fn input_history_cycles_up_then_restores_draft_on_down() {
        let mut app = App::new();
        app.push_history("first");
        app.push_history("second");
        app.set_input("draft"); // a live, unsent draft

        app.history_prev(); // newest sent
        assert_eq!(app.input.lines().join("\n"), "second");
        app.history_prev(); // older
        assert_eq!(app.input.lines().join("\n"), "first");
        app.history_prev(); // clamps at the oldest
        assert_eq!(app.input.lines().join("\n"), "first");

        app.history_next(); // back toward newer
        assert_eq!(app.input.lines().join("\n"), "second");
        app.history_next(); // past the newest ⇒ restore the draft
        assert_eq!(app.input.lines().join("\n"), "draft");
        assert_eq!(app.history_pos, None);
    }

    #[test]
    fn history_recapsules_long_entries_and_restores_full_draft() {
        let history_payload = large_paste('h');
        let history_entry = format!("/goal {history_payload}");
        let draft_payload = large_paste('d');
        let draft_full = format!("draft:{draft_payload}:tail");
        let mut app = App::new();
        app.commands = slash::build_commands(&[]);
        app.mode = Mode::Idle;
        app.push_history(&history_entry);
        app.input.insert_str("draft:");
        app.paste(&draft_payload);
        app.input.insert_str(":tail");

        app.history_prev();
        assert!(app.visible_input().starts_with("/goal "));
        assert!(app.visible_input().contains("[pasted-"));
        assert!(!app.visible_input().contains(&history_payload));
        assert_eq!(app.input_submission().full, history_entry);
        assert!(
            app.palette_open(),
            "a recalled slash command must retain palette behavior"
        );

        app.history_next();
        assert_eq!(app.input_submission().full, draft_full);
        assert!(app.visible_input().contains("[pasted-"));
        assert_eq!(app.history_pos, None);
    }

    #[test]
    fn input_history_skips_blanks_and_consecutive_dupes() {
        let mut app = App::new();
        app.push_history("a");
        app.push_history("a"); // consecutive dup ⇒ skipped
        app.push_history("   "); // blank ⇒ skipped
        app.push_history("b");
        assert_eq!(app.history, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn input_history_down_without_browsing_is_a_noop() {
        let mut app = App::new();
        app.push_history("x");
        app.set_input("typing");
        app.history_next(); // not browsing ⇒ unchanged
        assert_eq!(app.input.lines().join("\n"), "typing");
        assert_eq!(app.history_pos, None);
    }

    #[test]
    fn record_input_persists_typed_turns_across_sessions() {
        // record_input adds to the in-memory ring AND appends to the file, so a later
        // session's `history::load` recalls it; consecutive dupes are skipped in both.
        let mut app = App::new();
        let p = std::env::temp_dir().join(format!("bsk-tui-hist-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let path = Some(p.clone());
        record_input(&mut app, &path, "hello world");
        record_input(&mut app, &path, "hello world"); // consecutive dup ⇒ skipped
        record_input(&mut app, &path, "second");
        assert_eq!(
            app.history,
            vec!["hello world".to_string(), "second".to_string()]
        );
        assert_eq!(
            crate::history::load(&p),
            vec!["hello world".to_string(), "second".to_string()],
            "a fresh session would reload these"
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn history_edge_detection_gates_up_down_on_multiline() {
        let mut app = App::new();
        app.set_input("line1\nline2\nline3"); // cursor lands on the last line
        assert!(
            app.input_at_last_line(),
            "cursor should be on the last line"
        );
        assert!(
            !app.input_at_first_line(),
            "cursor is not on the first line, so Up moves the cursor (not history)"
        );
    }

    #[test]
    fn compacting_notice_shows_in_the_unified_timeline() {
        // A manual `/compact` shows an animated transient line at the bottom of the
        // conversation (`busy_note`) while the fold runs.
        let mut app = App::new();
        app.busy_note = Some(compaction_busy_note(0));
        let s = frame_string(&app, 80, 24);
        assert!(s.contains("compacting"), "no compacting notice shown: {s}");
        assert!(s.contains("Enter queues"), "queue hint missing: {s}");
        let footer = footer_str(&app);
        assert!(
            footer.contains("Enter queue"),
            "footer queue hint: {footer}"
        );
        assert!(
            footer.contains("Ctrl-C/Esc cancel"),
            "footer cancel hint: {footer}"
        );

        app.busy_note = Some(compaction_busy_note(2));
        let s = frame_string(&app, 80, 24);
        assert!(
            s.contains("2 follow-ups queued"),
            "queue count missing: {s}"
        );
    }

    #[test]
    fn compaction_input_edits_and_queues_followups_fifo() {
        let mut app = App::new();
        let mut queued = VecDeque::new();
        for ch in "first".chars() {
            assert!(matches!(
                compaction_input(&mut app, key(KeyCode::Char(ch))),
                CompactInputAction::Continue
            ));
        }
        match compaction_input(&mut app, key(KeyCode::Enter)) {
            CompactInputAction::Queue(submission) => queued.push_back(submission),
            _ => panic!("first follow-up was not queued"),
        }
        for ch in "second".chars() {
            let _ = compaction_input(&mut app, key(KeyCode::Char(ch)));
        }
        match compaction_input(&mut app, key(KeyCode::Enter)) {
            CompactInputAction::Queue(submission) => queued.push_back(submission),
            _ => panic!("second follow-up was not queued"),
        }
        assert!(app.input_empty(), "queueing should reset the editor");

        let recorder = None;
        let mut messages = Vec::new();
        assert!(submit_next_queued_turn(
            &mut queued,
            &mut app,
            &recorder,
            &mut messages,
        ));
        assert_eq!(messages[0].content.as_deref(), Some("first"));
        assert_eq!(queued.len(), 1, "only one queued turn may start at once");
        assert!(submit_next_queued_turn(
            &mut queued,
            &mut app,
            &recorder,
            &mut messages,
        ));
        assert_eq!(messages[1].content.as_deref(), Some("second"));
        assert!(queued.is_empty());
    }

    #[test]
    fn compaction_input_keeps_multiline_drafts_and_cancelled_text() {
        let mut app = App::new();
        app.set_input("line one\\");
        assert!(matches!(
            compaction_input(&mut app, key(KeyCode::Enter)),
            CompactInputAction::Continue
        ));
        assert_eq!(app.visible_input(), "line one\n");
        app.edit(key(KeyCode::Char('x')));
        match compaction_input(&mut app, key(KeyCode::Enter)) {
            CompactInputAction::Queue(submission) => {
                assert_eq!(submission.full, "line one\nx");
            }
            _ => panic!("multiline follow-up was not queued"),
        }

        app.set_input("surviving draft");
        assert!(matches!(
            compaction_input(
                &mut app,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            ),
            CompactInputAction::Cancel
        ));
        assert_eq!(app.visible_input(), "surviving draft");
        assert!(matches!(
            compaction_input(&mut app, key(KeyCode::Esc)),
            CompactInputAction::Cancel
        ));
        assert_eq!(app.visible_input(), "surviving draft");
    }

    #[test]
    fn compaction_input_queues_large_paste_at_full_fidelity() {
        let mut app = App::new();
        let payload = large_paste('q');
        app.paste(&payload);
        match compaction_input(&mut app, key(KeyCode::Enter)) {
            CompactInputAction::Queue(submission) => {
                assert_eq!(submission.full, payload);
                assert!(submission.display.starts_with("[pasted-"));
                assert_eq!(submission.safe_labels, vec![submission.display]);
            }
            _ => panic!("pasted follow-up was not queued"),
        }
    }

    #[test]
    fn automatic_continuation_is_visible_in_the_timeline() {
        let mut app = App::new();
        app.apply(UiEvent::Continuation {
            reason: ContinuationReason::EmptyResponse,
            attempt: 1,
            limit: 3,
        });
        let shown = frame_string(&app, 100, 24);
        assert!(shown.contains("model stopped without an answer"), "{shown}");
        assert!(shown.contains("continuing (1/3)"), "{shown}");
    }

    #[test]
    fn completed_manual_fold_updates_context_and_leaves_a_timeline_marker() {
        let mut app = App::new();
        app.apply(UiEvent::Context {
            used: 800_000,
            threshold: None,
            window: 1_000_000,
            split: ContextSplit::checked(800_000, 750_000, 50_000),
        });
        app.apply(UiEvent::Usage(Usage {
            prompt_tokens: 1_420_000,
            completion_tokens: 317,
            total_tokens: 1_420_317,
            ..Default::default()
        }));
        report_compaction_tui(
            &FoldReport {
                folded: 42,
                before: 800_000,
                after: 37_000,
                usage: Usage::default(),
                cost_usd: None,
                cost_cap_usd: None,
                cost_warning_percent: None,
                auth_required: false,
            },
            &mut app,
        );

        assert_eq!(app.context, Some((37_000, None, 1_000_000)));
        assert!(!app.provider_context_for_turn);
        assert!(
            footer_str(&app).contains("ctx 37.0k . 3.7% . turn I/O 1.42m in / 317 out"),
            "post-fold gauge was not updated: {}",
            footer_str(&app)
        );
        let shown = flatten(&conversation_text(&app));
        assert!(
            shown.contains("compacted 42 msg(s) → ~37k tok"),
            "fold marker missing: {shown}"
        );
    }

    #[test]
    fn conversation_and_activity_share_one_timeline() {
        let mut app = App::new();
        app.push_user("inspect it");
        app.apply(UiEvent::Reasoning("checking".into()));
        app.apply(UiEvent::ToolCall {
            name: "shell".into(),
            args: "true".into(),
        });
        app.note(Role::Prompt, "iteration finished");
        app.apply(UiEvent::Content("done".into()));

        let s = frame_string(&app, 80, 24);
        assert!(s.contains("checking"), "thinking missing: {s}");
        assert!(s.contains("1 tool called"), "tool summary missing: {s}");
        assert!(s.contains("iteration finished"), "activity missing: {s}");
        assert!(s.contains("done"), "answer missing: {s}");
    }

    #[test]
    fn activity_pane_is_gone_and_only_input_is_bordered() {
        let app = App::new();
        let s = frame_string(&app, 80, 24);
        assert!(s.contains("conversation"), "timeline header missing: {s}");
        assert!(!s.contains("activity"), "old activity pane remains: {s}");
        assert!(
            s.contains('┌') || s.contains('│'),
            "input pane border missing: {s}"
        );
    }

    #[test]
    fn startup_banner_renders_verbatim_and_survives_redaction() {
        // The art renders in the conversation pane, verbatim and not as a user block.
        let mut app = App::new();
        app.push_banner("\n /_.___/ berserker\n");
        let s = flatten(&conversation_text(&app));
        assert!(s.contains("/_.___/"), "banner art missing: {s}");
        assert!(!s.contains("you ›"), "banner must not be a user block: {s}");

        // And it is NOT routed through the redactor — otherwise the path detector would
        // chew the `/_.../` art into mask glyphs in redacted mode.
        let mut on = App::new();
        on.channel = chan(true, &[]);
        on.push_banner("\n /_.___/ berserker\n");
        let s2 = flatten(&conversation_text(&on));
        assert!(
            s2.contains("/_.___/"),
            "banner must survive redaction verbatim: {s2}"
        );
    }

    #[test]
    fn thinking_hidden_when_show_thinking_off() {
        // `--no-thinking` (and the `--redacted` default) hides reasoning from the display.
        let mut app = App::new();
        app.show_thinking = false;
        app.apply(UiEvent::Reasoning("secret reasoning".into()));
        let s = flatten(&conversation_text(&app));
        assert!(!s.contains("[thinking]"), "thinking label shown: {s}");
        assert!(
            !s.contains("secret reasoning"),
            "thinking content leaked: {s}"
        );

        // Shown by default.
        let mut on = App::new();
        on.apply(UiEvent::Reasoning("secret reasoning".into()));
        let s2 = flatten(&conversation_text(&on));
        assert!(
            s2.contains("[thinking]") && s2.contains("secret reasoning"),
            "thinking should show by default: {s2}"
        );
    }

    #[test]
    fn conversation_redacts_whole_lines_when_on() {
        let mut app = App::new();
        app.channel = chan(true, &["acme.com"]);
        app.push_user("target is acme.com");
        app.apply(UiEvent::Reasoning("probing acme.com".into()));
        app.apply(UiEvent::Content("found admin@acme.com".into()));
        let s = flatten(&conversation_text(&app));
        assert!(!s.contains("acme"), "sensitive host leaked: {s}");
        // Static labels + surrounding prose survive the whole-line pass.
        assert!(
            s.contains("you ›") && s.contains("[thinking]") && s.contains("found"),
            "labels/prose missing: {s}"
        );

        // Off ⇒ full fidelity (the dual channel).
        let mut off = App::new();
        off.push_user("target is acme.com");
        let s2 = flatten(&conversation_text(&off));
        assert!(
            s2.contains("acme.com"),
            "off channel must pass through: {s2}"
        );
    }

    #[test]
    fn markdown_bypassed_when_redacted() {
        // markdown ON + redaction ON ⇒ a heading is NOT parsed (the `#` survives)
        // and the host is masked: proof the markdown path yields to whole-line
        // redaction (fail-closed across inline spans).
        let mut app = App::new();
        app.channel = chan(true, &["acme.com"]);
        assert!(app.markdown, "markdown is on by default");
        app.apply(UiEvent::Content("# hello acme.com".into()));
        let s = flatten(&conversation_text(&app));
        assert!(
            s.contains("# hello"),
            "markdown not bypassed (heading parsed?): {s}"
        );
        assert!(!s.contains("acme"), "host leaked: {s}");
    }

    #[test]
    fn unified_activity_lines_redact_when_on() {
        let mut app = App::new();
        app.channel = chan(true, &[]);
        app.act(
            Role::Error,
            "request to https://evil.example.net/x failed".to_string(),
        );
        let s = flatten(&conversation_text(&app));
        assert!(
            !s.contains("example") && !s.contains("evil"),
            "activity body leaked: {s}"
        );
        // The glyph/role prefix is still present (only the body is redacted).
        assert!(s.contains(Role::Error.glyph()), "glyph dropped: {s}");
    }

    #[test]
    fn redacted_input_box_masks_free_text() {
        // The operator's free-text is masked wholesale — even a novel codename the
        // entity detector would NOT catch (scope is empty here). Routing it through
        // the entity detector instead would leak it; `mask_fully` does not.
        let mut app = App::new();
        app.channel = chan(true, &[]);
        app.mode = Mode::Idle;
        for c in "projectzeta".chars() {
            app.edit(key(KeyCode::Char(c)));
        }
        let screen = frame_string(&app, 80, 24);
        assert!(
            !screen.contains("projectzeta"),
            "input free-text leaked to the frame"
        );
    }

    #[test]
    fn golden_frame_is_redacted_and_badged() {
        let mut app = App::new();
        app.channel = chan(true, &["acme.com"]);
        app.mode = Mode::Idle;
        app.push_user("check acme.com");
        app.apply(UiEvent::Content("visit https://acme.com/login now".into()));
        app.apply(UiEvent::ToolCall {
            name: "http_fetch".into(),
            args: "https://acme.com/robots.txt".into(),
        });
        let screen = frame_string(&app, 80, 24);
        assert!(
            !screen.contains("acme"),
            "sensitive host leaked to the rendered frame"
        );
        assert!(
            !screen.contains("robots"),
            "url path leaked to the rendered frame"
        );
        assert!(
            screen.contains("REDACTED"),
            "badge missing from a redacted frame"
        );
    }

    #[test]
    fn badge_absent_when_redaction_off() {
        // App::new() carries a disabled channel: no badge, full-fidelity text.
        let mut app = App::new();
        app.mode = Mode::Idle;
        app.apply(UiEvent::Content("see acme.com".into()));
        let screen = frame_string(&app, 80, 24);
        assert!(
            !screen.contains("REDACTED"),
            "badge shown while redaction is off"
        );
        assert!(
            screen.contains("acme.com"),
            "off channel must render full fidelity: {screen}"
        );
    }

    #[test]
    fn pasted_multiline_input_is_full_fidelity_but_masked_on_screen() {
        // Simulates a small bracketed paste from an external editor: inline insertion keeps
        // the newlines (real multi-line input), the internal buffer stays full
        // fidelity (what the model gets on submit), and the rendered frame masks
        // every line wholesale while redacting — nothing leaks before Enter.
        let pasted = "curl https://secret.example.com/a\n  --header 'X: y'";
        let mut app = App::new();
        app.channel = chan(true, &[]);
        app.mode = Mode::Idle;
        app.paste(pasted);
        // Full-fidelity buffer: two real lines, newline preserved.
        assert_eq!(app.input.lines().len(), 2);
        assert_eq!(app.take_input().full, pasted);

        // Re-paste (take_input reset the editor) and assert the frame masks it.
        app.paste(pasted);
        let screen = frame_string(&app, 80, 24);
        assert!(
            !screen.contains("secret") && !screen.contains("example") && !screen.contains("header"),
            "pasted multi-line input leaked to the frame: {screen}"
        );
    }

    #[test]
    fn redacted_frames_show_only_generated_capsule_labels() {
        let payload = large_paste('z');
        let mut app = App::new();
        app.channel = chan(true, &[]);
        app.mode = Mode::Idle;
        app.input.insert_str("secret-prefix ");
        app.paste(&payload);
        app.input.insert_str(" secret-suffix");
        let marker = app.paste_capsules[0].marker.clone();

        let screen = frame_string(&app, 100, 24);
        assert!(
            screen.contains(&marker),
            "capsule metadata was masked: {screen}"
        );
        assert!(!screen.contains("secret-prefix"));
        assert!(!screen.contains("secret-suffix"));
        assert!(!screen.contains(&payload));

        let submission = app.take_input();
        let mut messages = Vec::new();
        submit_turn(&mut app, &None, &mut messages, submission);
        let echo = flatten(&conversation_text(&app));
        assert!(
            echo.contains(&marker),
            "compact echo lost its safe label: {echo}"
        );
        assert!(!echo.contains("secret-prefix"));
        assert!(!echo.contains("secret-suffix"));
        assert!(!echo.contains(&payload));

        // Marker-looking text authored without a live capsule is not trusted metadata.
        let mut authored = App::new();
        authored.channel = chan(true, &[]);
        authored.mode = Mode::Idle;
        authored.set_input("[pasted-99-1024-chars]");
        assert!(!frame_string(&authored, 80, 24).contains("[pasted-99-1024-chars]"));
    }

    #[test]
    fn user_turn_echo_is_masked_wholesale_when_redacted() {
        // Regression: the operator's submitted turn echoed in the conversation must
        // be masked the same as the input box (wholesale), NOT entity-detected —
        // otherwise ordinary prose (and novel/unseeded targets the detector misses)
        // appears in plaintext the moment Enter is pressed, defeating the point.
        let mut app = App::new();
        app.channel = chan(true, &[]); // empty scope: the detector catches nothing here
        app.push_user("attack projectzeta admin portal now");
        let s = flatten(&conversation_text(&app));
        assert!(s.contains("you ›"), "user label missing: {s}");
        assert!(
            !s.contains("attack") && !s.contains("projectzeta") && !s.contains("portal"),
            "user free-text leaked unredacted in the conversation echo: {s}"
        );

        // Off ⇒ the operator's turn shows in full (the dual channel).
        let mut off = App::new();
        off.push_user("attack projectzeta now");
        let s2 = flatten(&conversation_text(&off));
        assert!(
            s2.contains("projectzeta"),
            "off channel must pass through: {s2}"
        );
    }

    #[test]
    fn operator_input_quoted_in_thinking_is_masked() {
        // The reported leak: the model echoes the operator's prompt in its
        // `[thinking]`. Once the input is registered on the channel, that quote is
        // masked in the (agent-sourced) thinking block too, not just the user echo.
        let app_chan = chan(true, &[]);
        app_chan.note_operator_input("enumerate the staging dashboard");
        let mut app = App::new();
        app.channel = app_chan;
        app.apply(UiEvent::Reasoning(
            "The user asked me to enumerate the staging dashboard first".into(),
        ));
        let s = flatten(&conversation_text(&app));
        assert!(
            !s.contains("enumerate the staging dashboard"),
            "operator prompt leaked in the [thinking] block: {s}"
        );
    }

    // -- Slice 5a follow-on: autonomous loop display --------------------------

    #[test]
    fn provider_stops_are_terminal_before_auto_driver_follow_ups() {
        assert_eq!(
            provider_stop_terminal(StopReason::CostCap, None),
            Some(LoopTerminal::Exhausted(BudgetHit::Cost))
        );
        assert_eq!(
            provider_stop_terminal(StopReason::Refused, Some("cyber")),
            Some(LoopTerminal::Blocked("model refusal: cyber".to_string()))
        );
        assert_eq!(
            provider_stop_terminal(StopReason::AuthRequired, None),
            Some(LoopTerminal::AuthRequired)
        );
        assert_eq!(provider_stop_terminal(StopReason::Done, None), None);
        assert_eq!(provider_stop_terminal(StopReason::MaxSteps, None), None);
        assert_eq!(
            diagnostic_loop_stop(&LoopTerminal::Done),
            crate::diagnostics::StopKind::Done
        );
        assert_eq!(
            diagnostic_loop_stop(&LoopTerminal::Exhausted(BudgetHit::Cost)),
            crate::diagnostics::StopKind::CostCap
        );
        assert_eq!(
            diagnostic_loop_stop(&LoopTerminal::AuthRequired),
            crate::diagnostics::StopKind::AuthRequired
        );
        assert_eq!(
            diagnostic_loop_stop(&LoopTerminal::Blocked("interrupted by operator".into())),
            crate::diagnostics::StopKind::Cancelled
        );
    }

    #[test]
    fn auto_mode_shows_status_and_hint() {
        // In auto (loop) mode the input pane shows the loop status (no editor) and
        // the footer advertises the auto-loop controls.
        let mut app = App::new();
        app.auto = true;
        app.status = Some("iteration 2 — running".to_string());
        app.mode = Mode::Idle;
        let screen = frame_string(&app, 80, 24);
        assert!(
            screen.contains("iteration 2"),
            "auto status missing: {screen}"
        );
        assert!(
            screen.contains("auto-loop"),
            "auto footer/header missing: {screen}"
        );

        // Interactive mode instead offers the typing hint and no auto chrome.
        let mut interactive = App::new();
        interactive.mode = Mode::Idle;
        let s2 = frame_string(&interactive, 80, 24);
        assert!(s2.contains("Enter send"), "interactive hint missing: {s2}");
        assert!(
            !s2.contains("auto-loop"),
            "interactive must not show auto-loop chrome: {s2}"
        );
    }

    #[test]
    fn hunt_mode_labels_the_title_and_input_pane() {
        // Hunt mode reuses the auto driver but labels the title + input pane "hunt".
        let mut app = App::new();
        app.auto = true;
        app.hunt = true;
        app.status = Some("iteration 2 — running".to_string());
        app.mode = Mode::Idle;
        let screen = frame_string(&app, 80, 24);
        assert!(screen.contains("hunt"), "hunt label missing: {screen}");
        assert!(
            !screen.contains("auto-loop"),
            "hunt must not show the loop header: {screen}"
        );
        // A plain loop (auto but not hunt) still reads "loop", never "hunt".
        let mut loop_app = App::new();
        loop_app.auto = true;
        loop_app.mode = Mode::Idle;
        let s = frame_string(&loop_app, 80, 24);
        assert!(!s.contains("hunt"), "loop must not be labelled hunt: {s}");
    }

    #[test]
    fn footer_cost_shows_from_zero_usage_when_priceable() {
        // Regression: the running cost must be visible from the first frame (at
        // ~$0.00), not gated on a completed turn — otherwise a long hunt
        // iteration (minutes with no reported usage yet) looks like it has no cost.
        let mut app = App::new();
        app.auto = true;
        app.hunt = true;
        app.mode = Mode::Idle;
        app.model = "deepseek-flash".to_string();
        app.usage = Usage::default(); // zero usage, as during a long first iteration
        let s = frame_string(&app, 100, 24);
        assert!(
            s.contains("~$0.00"),
            "priceable cost missing at zero usage: {s}"
        );

        // An unknown / empty model is not priceable ⇒ no cost span (no fake number).
        let mut unknown = App::new();
        unknown.auto = true;
        unknown.model = "mystery-model".to_string();
        unknown.usage = Usage {
            prompt_tokens: 1000,
            completion_tokens: 200,
            total_tokens: 1200,
            ..Default::default()
        };
        let u = frame_string(&unknown, 100, 24);
        assert!(
            !u.contains("~$"),
            "unpriceable model must show no cost: {u}"
        );
    }

    #[test]
    fn footer_cost_climbs_with_live_turn_usage_before_turn_end() {
        // The operator's bug: during a long multi-step turn `usage` (completed turns)
        // is still zero, so the footer cost stayed ~$0.00 even as ctx% climbed.
        // The live `turn_usage` (per-step `on_usage`) must drive the estimate now.
        let mut app = App::new();
        app.model = "deepseek-flash".to_string();
        app.mode = Mode::Running;
        assert_eq!(app.usage.total_tokens, 0);
        assert!(frame_string(&app, 100, 24).contains("~$0.00")); // baseline

        // A step reports usage mid-turn (before the turn ends / RunOutcome arrives).
        app.apply(UiEvent::Usage(Usage {
            prompt_tokens: 500_000,
            completion_tokens: 50_000,
            total_tokens: 550_000,
            prompt_cache_miss_tokens: 500_000,
            ..Default::default()
        }));
        assert_eq!(app.turn_usage.total_tokens, 550_000);
        let s = frame_string(&app, 100, 24);
        assert!(s.contains("~$"), "cost span missing: {s}");
        assert!(
            !s.contains("~$0.00"),
            "cost did not climb with live turn usage: {s}"
        );

        // Turn boundary folds the authoritative total into `usage` and clears the
        // live running total, so idle doesn't double-count.
        app.usage = app.turn_usage;
        app.turn_usage = Usage::default();
        let idle = frame_string(&app, 100, 24);
        assert!(
            idle.contains("~$"),
            "cost should persist after the turn: {idle}"
        );
    }

    #[test]
    fn report_assessment_notes_status_and_findings() {
        let mut app = App::new();
        let a = crate::autonomy::parse_assessment(
            "{\"status\":\"in_progress\",\"progress\":\"mapped the API\",\
             \"next_focus\":\"test auth\",\"findings\":[{\"title\":\"open redirect\",\
             \"evidence\":\"/go?u= bounced offsite\"}]}",
        );
        report_assessment_tui(a.as_ref(), &mut app);
        let joined = activity_entries(&app)
            .iter()
            .map(|(_, text)| *text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("assessment: in progress"), "{joined}");
        assert!(joined.contains("mapped the API"), "{joined}");
        assert!(joined.contains("finding: open redirect"), "{joined}");
        // Unparseable input notes the fail-safe continue.
        let mut app2 = App::new();
        report_assessment_tui(None, &mut app2);
        assert!(
            activity_entries(&app2)
                .iter()
                .any(|(_, text)| text.contains("unparseable"))
        );
    }

    #[test]
    fn turns_summary_defaults_to_no_terminal() {
        // Interactive runs leave `terminal` unset; the loop fills it in.
        assert!(TurnsSummary::default().terminal.is_none());
        assert_eq!(TurnsSummary::default().loop_iterations, 0);
    }

    #[test]
    fn fmt_remaining_counts_down_and_rounds_up() {
        assert_eq!(fmt_remaining(Duration::from_secs(300)), "5:00");
        assert_eq!(fmt_remaining(Duration::from_secs(59)), "0:59");
        assert_eq!(fmt_remaining(Duration::from_secs(9)), "0:09");
        assert_eq!(fmt_remaining(Duration::from_secs(3661)), "1:01:01");
        // Sub-second remainder rounds up, so it reads 0:02 rather than 0:01/0:00.
        assert_eq!(fmt_remaining(Duration::from_millis(1500)), "0:02");
    }

    fn a_skill(name: &str, desc: &str) -> crate::skills::SkillMeta {
        crate::skills::SkillMeta {
            name: name.into(),
            description: desc.into(),
            dir: std::path::PathBuf::from("/s").join(name),
            skill_md: std::path::PathBuf::from("/s").join(name).join("SKILL.md"),
        }
    }

    fn with_commands(input: &str) -> App {
        let mut app = App::new();
        app.commands = slash::build_commands(&[a_skill("xss-hunt", "Find, prove XSS")]);
        app.mode = Mode::Idle;
        if !input.is_empty() {
            app.input.insert_str(input);
        }
        app
    }

    fn with_many_skills(input: &str, count: usize) -> App {
        let skills: Vec<_> = (0..count)
            .map(|index| {
                a_skill(
                    &format!("skill-{index:02}"),
                    &format!("Exercise skill number {index:02}"),
                )
            })
            .collect();
        let mut app = App::new();
        app.commands = slash::build_commands(&skills);
        app.mode = Mode::Idle;
        if !input.is_empty() {
            app.input.insert_str(input);
        }
        app
    }

    #[test]
    fn palette_open_requires_slash_single_line_and_idle() {
        assert!(!with_commands("").palette_open()); // empty input
        assert!(with_commands("/he").palette_open()); // slash + idle
        assert!(!with_commands("hello").palette_open()); // no leading slash
        let mut running = with_commands("/he");
        running.mode = Mode::Running;
        assert!(!running.palette_open()); // not while a turn runs
        let mut no_cmds = with_commands("/he");
        no_cmds.commands.clear();
        assert!(!no_cmds.palette_open()); // nothing to offer
    }

    #[test]
    fn palette_matches_filter_and_move_wraps() {
        let mut app = with_commands("/s"); // prefix of "skills"
        assert!(app.palette_matches().iter().any(|c| c.name == "skills"));
        // Selection wraps within the match set.
        let n = app.palette_matches().len();
        app.palette_sel = 0;
        app.palette_move(-1);
        assert_eq!(app.palette_sel, n - 1);
        app.palette_move(1);
        assert_eq!(app.palette_sel, 0);
    }

    #[test]
    fn palette_run_steers_a_skill_with_args() {
        let mut app = with_commands("/xss-hunt acme.com");
        match app.palette_run() {
            PaletteRun::Submit(t) => {
                assert_eq!(t.full, "Use the \"xss-hunt\" skill now. acme.com");
            }
            _ => panic!("expected a steering submit"),
        }
    }

    #[test]
    fn palette_skills_opens_browser_then_invokes_without_a_timeline_dump() {
        let mut app = with_commands("/skills");
        let conversation_before = app.conversation.len();

        assert!(matches!(app.palette_run(), PaletteRun::Handled));
        assert_eq!(app.conversation.len(), conversation_before);
        assert_eq!(app.visible_input(), "/skills ");
        assert_eq!(app.palette_scope, PaletteScope::SkillsOnly);
        assert!(app.palette_open());
        assert_eq!(
            app.palette_matches()
                .iter()
                .map(|command| command.name.as_str())
                .collect::<Vec<_>>(),
            vec!["xss-hunt"]
        );

        match app.palette_run() {
            PaletteRun::Submit(submission) => {
                assert_eq!(submission.full, "Use the \"xss-hunt\" skill now.");
            }
            _ => panic!("expected the selected skill to submit a steering turn"),
        }
        assert_eq!(app.palette_scope, PaletteScope::AllCommands);
    }

    #[test]
    fn palette_skills_without_loaded_skills_keeps_local_warning() {
        let mut app = App::new();
        app.commands = slash::build_commands(&[]);
        app.mode = Mode::Idle;
        app.input.insert_str("/skills");
        let conversation_before = app.conversation.len();

        assert!(matches!(app.palette_run(), PaletteRun::Handled));
        assert!(app.input_empty());
        assert_eq!(app.palette_scope, PaletteScope::AllCommands);
        assert_eq!(app.conversation.len(), conversation_before + 1);
        assert_eq!(
            app.conversation.last().unwrap().text,
            slash::NO_SKILLS_GUIDANCE
        );
    }

    #[test]
    fn skills_palette_filters_dismisses_and_keeps_no_match_local() {
        let mut app = with_many_skills("/skills", 12);
        assert!(matches!(app.palette_run(), PaletteRun::Handled));

        app.input.insert_str("09");
        assert_eq!(app.palette_matches().len(), 1);
        assert_eq!(app.palette_matches()[0].name, "skill-09");

        app.input = fresh_input();
        app.input.insert_str("/skills does-not-exist");
        let conversation_before = app.conversation.len();
        assert!(matches!(app.palette_run(), PaletteRun::Handled));
        assert_eq!(app.conversation.len(), conversation_before);
        assert_eq!(app.palette_scope, PaletteScope::SkillsOnly);

        app.clear_input();
        assert!(app.input_empty());
        assert_eq!(app.palette_scope, PaletteScope::AllCommands);
    }

    #[test]
    fn palette_skill_and_literal_expand_capsules_only_for_full_submission() {
        let payload = large_paste('s');
        let mut skill = with_commands("/xss-hunt ");
        skill.paste(&payload);
        let marker = skill.visible_input().split_once(' ').unwrap().1.to_string();
        match skill.palette_run() {
            PaletteRun::Submit(submission) => {
                assert_eq!(
                    submission.full,
                    format!("Use the \"xss-hunt\" skill now. {payload}")
                );
                assert_eq!(
                    submission.display,
                    format!("Use the \"xss-hunt\" skill now. {marker}")
                );
                assert_eq!(submission.safe_labels, vec![marker]);
            }
            _ => panic!("expected a steering submit"),
        }

        let mut literal = with_commands("/not-a-command ");
        literal.paste(&payload);
        match literal.palette_run() {
            PaletteRun::Submit(submission) => {
                assert_eq!(submission.full, format!("/not-a-command {payload}"));
                assert!(submission.display.contains("[pasted-"));
                assert!(!submission.display.contains(&payload));
            }
            _ => panic!("expected a literal submit"),
        }
    }

    #[test]
    fn palette_completion_releases_replaced_capsules() {
        let mut app = with_commands("/x ");
        app.paste(&large_paste('p'));
        assert_eq!(app.paste_capsules.len(), 1);
        app.palette_complete();
        assert!(app.paste_capsules.is_empty());
        assert_eq!(app.visible_input(), "/xss-hunt ");
    }

    #[test]
    fn palette_run_starts_a_goal() {
        match with_commands("/goal find an IDOR in the API").palette_run() {
            PaletteRun::StartGoal(g) => assert_eq!(g.full, "find an IDOR in the API"),
            _ => panic!("expected StartGoal"),
        }
        // Bare /goal shows usage (handled in place), does not start an empty-goal hunt.
        assert!(matches!(
            with_commands("/goal").palette_run(),
            PaletteRun::Handled
        ));
    }

    #[test]
    fn palette_login_is_local_guidance_and_clears_input() {
        let mut app = with_commands("/login");
        let before = app.conversation.len();
        assert!(matches!(app.palette_run(), PaletteRun::Handled));
        assert!(app.input_empty());
        assert_eq!(app.conversation.len(), before + 1);
        let note = app.conversation.last().unwrap();
        assert!(matches!(note.kind, ConvKind::Activity(Role::Prompt)));
        assert!(note.text.contains("claude auth login --console"));
        assert!(note.text.contains("bsk-mythos-auth"));
        assert!(
            !app.conversation
                .iter()
                .any(|block| matches!(block.kind, ConvKind::User))
        );
    }

    #[test]
    fn palette_run_starts_a_loop() {
        match with_commands("/loop 10m keep scanning the API").palette_run() {
            PaletteRun::StartLoop { task, max_wall } => {
                assert_eq!(task.full, "keep scanning the API");
                assert_eq!(max_wall, Duration::from_secs(600));
            }
            _ => panic!("expected StartLoop"),
        }
        // Bare /loop shows usage (handled in place) — the duration is required.
        assert!(matches!(
            with_commands("/loop").palette_run(),
            PaletteRun::Handled
        ));
    }

    #[test]
    fn palette_run_quit_and_clear_builtins() {
        assert!(matches!(
            with_commands("/quit").palette_run(),
            PaletteRun::Quit
        ));
        let mut clear = with_commands("/clear");
        // `/clear` asks the run loop to reset context; palette_run itself just signals it.
        assert!(matches!(clear.palette_run(), PaletteRun::Clear));
    }

    #[test]
    fn clear_conversation_empties_timeline_and_context() {
        let mut app = App::new();
        app.apply(UiEvent::ToolCall {
            name: "shell".into(),
            args: "ls".into(),
        });
        app.push_user("hello");
        app.apply(UiEvent::Context {
            used: 10,
            threshold: Some(800),
            window: 1000,
            split: None,
        });
        app.paste(&large_paste('c'));
        app.clear_conversation();
        assert_eq!(app.context, None);
        // The transcript is reset to just the "cleared" marker.
        assert_eq!(app.conversation.len(), 1);
        assert_eq!(app.conversation[0].kind, ConvKind::Note);
        assert!(app.conversation[0].text.contains("context cleared"));
        assert!(app.input_empty());
        assert!(app.paste_capsules.is_empty());
    }

    #[test]
    fn palette_run_schedule_returns_request() {
        match with_commands("/schedule list").palette_run() {
            PaletteRun::Schedule(ScheduleRequest::List) => {}
            _ => panic!("expected Schedule(List)"),
        }
    }

    #[test]
    fn run_schedule_request_add_list_rm_against_store() {
        let store = Store::open_memory().unwrap();
        // Add a one-shot hunt.
        let added = run_schedule_request(
            &store,
            ScheduleRequest::Add(ScheduleAdd {
                at: "+1h".to_string(),
                command: "hunt".to_string(),
                payload: "find an IDOR".to_string(),
            }),
        );
        assert!(added[0].starts_with("scheduled "), "{added:?}");
        // It is listed.
        let listed = run_schedule_request(&store, ScheduleRequest::List);
        assert!(listed[0].contains("1 scheduled job(s)"), "{listed:?}");
        // Remove it by its real id.
        let id = store.list_schedules().unwrap()[0].id.clone();
        let removed = run_schedule_request(&store, ScheduleRequest::Rm(id.clone()));
        assert_eq!(removed, vec![format!("removed schedule {id}")]);
        // Now empty; an unknown rm is reported, never a panic.
        assert_eq!(
            run_schedule_request(&store, ScheduleRequest::List),
            vec!["no scheduled jobs".to_string()]
        );
        let miss = run_schedule_request(&store, ScheduleRequest::Rm("nope".to_string()));
        assert!(miss[0].contains("no schedule with id"), "{miss:?}");
    }

    #[test]
    fn palette_popup_renders_matches_only_on_slash() {
        // Slash input ⇒ the floating palette shows (its border title + a command).
        let on = frame_string(&with_commands("/"), 80, 24);
        assert!(on.contains("commands"), "palette title missing");
        assert!(on.contains("/help"), "a command row missing");
        // Filtering surfaces a skill row: bare `/` fills the first MAX_ROWS with
        // built-ins, so a skill shows once the query narrows the list.
        let skill = frame_string(&with_commands("/xss"), 80, 24);
        assert!(skill.contains("xss-hunt"), "the skill command missing");
        // Ordinary text ⇒ no popup.
        let off = frame_string(&with_commands("hello"), 80, 24);
        assert!(!off.contains("commands"), "palette showed without a slash");
    }

    #[test]
    fn skills_palette_viewport_follows_selection_beyond_eight_rows() {
        let mut app = with_many_skills("/skills", 12);
        assert!(matches!(app.palette_run(), PaletteRun::Handled));
        for _ in 0..9 {
            app.palette_move(1);
        }
        assert_eq!(app.palette_sel, 9);

        let frame = frame_string(&app, 100, 24);
        assert!(frame.contains("/ skills"), "skills title missing: {frame}");
        assert!(
            frame.contains("skill-09"),
            "selected off-screen skill missing: {frame}"
        );
        assert!(
            frame.contains("↑ 2 above · ↓ 2 below"),
            "viewport counts missing: {frame}"
        );
    }

    #[test]
    fn tool_rounds_insert_paragraph_break_between_answer_chunks() {
        let mut app = App::new();
        app.apply(UiEvent::Content("First probe~ (~_^)".into()));
        app.apply(UiEvent::ToolCall {
            name: "shell".into(),
            args: r#"{"command":"true"}"#.into(),
        });
        app.apply(UiEvent::ToolResult {
            name: "shell".into(),
            result: "ok".into(),
            ok: true,
        });
        app.apply(UiEvent::Content("Second probe~ (~.^)".into()));

        let shown = flatten(&conversation_text(&app));
        assert!(
            !shown.contains("(~_^)Second"),
            "tool rounds must not glue together: {shown}"
        );
        assert!(shown.contains("First probe~ (~_^)"), "{shown}");
        assert!(shown.contains("Second probe~ (~.^)"), "{shown}");
    }
}
