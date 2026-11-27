//! Privacy-safe, structured diagnostics for model-facing runs.
//!
//! This journal is deliberately separate from `tracing` and the human `--log`
//! transcript.  Its public event surface accepts only enums, counters, booleans,
//! bounded tool names, and one-way fingerprints.  It has no field capable of
//! carrying prompts, reasoning, response text, tool arguments/results, target
//! traffic, environment values, workspace selectors, or raw SDK stderr.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

#[cfg(test)]
use std::cell::RefCell;

use serde::Serialize;
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

/// JSONL schema version. Readers must reject versions they do not understand.
pub const SCHEMA_VERSION: u32 = 2;
/// One file part is capped at eight MiB.
pub const DEFAULT_SEGMENT_BYTES: u64 = 8 * 1024 * 1024;
/// A run may use the base file plus three rotated parts (32 MiB total).
pub const DEFAULT_MAX_PARTS: u16 = 4;
/// Keep at most this many automatically named journal files.
pub const DEFAULT_RETAIN_FILES: usize = 64;
/// Automatically named journals older than this are eligible for removal.
pub const DEFAULT_RETAIN_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const MAX_BATCH_ENTRIES: usize = 128;

static GLOBAL: OnceLock<GlobalDiagnostics> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_EVENTS: RefCell<Option<Vec<(EventKind, serde_json::Value)>>> =
        const { RefCell::new(None) };
}

#[derive(Debug, Clone)]
pub enum Destination {
    Automatic,
    Explicit(PathBuf),
    Disabled,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    Interactive,
    Chat,
    Repl,
    Run,
    Loop,
    Hunt,
    Resume,
    ScheduleDaemon,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Startup,
    Work,
    WrapUp,
    Assessment,
    Settlement,
    Idle,
    Shutdown,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    OpenAiCompatible,
    Mythos,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderState {
    Requesting,
    Streaming,
    PausedForTools,
    Settled,
    Interrupted,
    Restarting,
    Stopped,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BridgeEventKind {
    Spawned,
    Initialized,
    Ready,
    TurnStarted,
    TextDelta,
    ThinkingDelta,
    Context,
    ResponseUsage,
    ToolBatch,
    ToolCall,
    ToolsPending,
    ToolResultReceived,
    Refusal,
    TurnResult,
    TurnDone,
    InterruptRequested,
    Interrupted,
    Closing,
    Closed,
    Error,
    Eof,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FinishKind {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    CostCap,
    Other,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StopKind {
    Done,
    MaxToolRounds,
    CostCap,
    Refused,
    AuthRequired,
    Budget,
    Blocked,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Configuration,
    Io,
    Transport,
    HttpStatus,
    RateLimited,
    QuotaExhausted,
    Decode,
    AuthRequired,
    ProviderStream,
    BridgeProtocol,
    BridgeLifecycle,
    Agent,
    Assessment,
    Persistence,
    JournalOpen,
    JournalWrite,
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorStage {
    Process,
    Orchestrator,
    Agent,
    Provider,
    BridgeRust,
    BridgePython,
    Sdk,
    Tool,
    SessionStore,
    Journal,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcomeKind {
    Ok,
    Error,
    Blocked,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolErrorKind {
    Timeout,
    BadArgs,
    Execution,
    Policy,
    UnknownTool,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    ProcessStarted,
    ProcessFinished,
    SessionAttached,
    PhaseChanged,
    AgentRunStarted,
    AgentRequest,
    ProviderLifecycle,
    BridgeEvent,
    ToolBatch,
    ToolResult,
    ToolResultsSettled,
    Usage,
    Context,
    Finish,
    Compaction,
    Cancellation,
    Restart,
    HarnessNote,
    Error,
    JournalRotated,
    JournalLimitReached,
}

impl EventKind {
    fn flushes(self) -> bool {
        matches!(
            self,
            Self::ProcessStarted
                | Self::ProcessFinished
                | Self::SessionAttached
                | Self::PhaseChanged
                | Self::ProviderLifecycle
                | Self::ToolBatch
                | Self::ToolResult
                | Self::ToolResultsSettled
                | Self::Finish
                | Self::Compaction
                | Self::Cancellation
                | Self::Restart
                | Self::Error
                | Self::JournalRotated
                | Self::JournalLimitReached
        )
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Active,
    Disabled,
    Unavailable,
    WriteFailed,
    Capped,
}

/// Safe event fields. Every textual value is produced inside this module from
/// an enum, a strict tool-name sanitizer, or a one-way SHA-256 fingerprint.
#[derive(Debug, Default, Clone, Serialize)]
pub struct Fields {
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<CommandKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    redacted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<ProviderKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_state: Option<ProviderState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bridge_event: Option<BridgeEventKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tool_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    call_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_outcome: Option<ToolOutcomeKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_error_kind: Option<ToolErrorKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signal: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result_count: Option<u64>,
    /// Effective per-`Agent::run` cap; `0` means unlimited.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tool_rounds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finish_reason: Option<FinishKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_reason: Option<StopKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage_present: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    completion_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_hit_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_miss_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_creation_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_creation_5m_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_creation_1h_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_present: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_cap_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    folded_messages: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resumed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fatal: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_kind: Option<ErrorKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    error_chain: Vec<ErrorStage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    segment: Option<u16>,
}

impl Fields {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn process(command: CommandKind, redacted: bool) -> Self {
        Self {
            command: Some(command),
            redacted: Some(redacted),
            ..Self::default()
        }
    }

    pub fn provider(provider: ProviderKind, state: ProviderState) -> Self {
        Self {
            provider: Some(provider),
            provider_state: Some(state),
            ..Self::default()
        }
    }

    pub fn bridge(event: BridgeEventKind) -> Self {
        Self {
            provider: Some(ProviderKind::Mythos),
            bridge_event: Some(event),
            ..Self::default()
        }
    }

    pub fn with_counts(
        mut self,
        messages: Option<usize>,
        tools: Option<usize>,
        pending: Option<usize>,
    ) -> Self {
        self.message_count = messages.map(|n| n as u64);
        self.tool_count = tools.map(|n| n as u64);
        self.pending_count = pending.map(|n| n as u64);
        self
    }

    pub fn with_result_count(mut self, count: usize) -> Self {
        self.result_count = Some(count as u64);
        self
    }

    pub fn with_tool_round_budget(mut self, max_tool_rounds: usize) -> Self {
        self.max_tool_rounds = Some(max_tool_rounds as u64);
        self
    }

    pub fn with_fingerprints(mut self, system: &[u8], tools: &[u8]) -> Self {
        self.system_fingerprint = Some(fingerprint(system));
        self.tools_fingerprint = Some(fingerprint(tools));
        self
    }

    pub fn with_tool_batch<'a>(
        mut self,
        names: impl IntoIterator<Item = &'a str>,
        call_ids: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        self.tool_names = names
            .into_iter()
            .take(MAX_BATCH_ENTRIES)
            .map(safe_tool_name)
            .collect();
        self.call_ids = call_ids
            .into_iter()
            .take(MAX_BATCH_ENTRIES)
            .map(opaque_id)
            .collect();
        self
    }

    pub fn tool_result(name: &str, call_id: &str, outcome: ToolOutcomeKind) -> Self {
        Self {
            tool_name: Some(safe_tool_name(name)),
            call_id: Some(opaque_id(call_id)),
            tool_outcome: Some(outcome),
            ..Self::default()
        }
    }

    pub fn with_tool_error(mut self, kind: ToolErrorKind) -> Self {
        self.tool_error_kind = Some(kind);
        self
    }

    pub fn with_elapsed(mut self, elapsed: Duration) -> Self {
        self.elapsed_ms = Some(duration_millis(elapsed));
        self
    }

    pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout_ms = timeout.map(duration_millis);
        self
    }

    pub fn with_process_status(mut self, exit_code: Option<i32>, signal: Option<i32>) -> Self {
        self.exit_code = exit_code;
        self.signal = signal;
        self
    }

    pub fn with_finish(mut self, finish: FinishKind, stop: Option<StopKind>) -> Self {
        self.finish_reason = Some(finish);
        self.stop_reason = stop;
        self
    }

    pub fn with_stop(mut self, stop: StopKind) -> Self {
        self.stop_reason = Some(stop);
        self
    }

    pub fn with_usage(mut self, usage: Option<&crate::provider::Usage>) -> Self {
        self.usage_present = Some(usage.is_some());
        if let Some(usage) = usage {
            self.prompt_tokens = Some(usage.prompt_tokens);
            self.completion_tokens = Some(usage.completion_tokens);
            self.total_tokens = Some(usage.total_tokens);
            self.cache_hit_tokens = Some(usage.prompt_cache_hit_tokens);
            self.cache_miss_tokens = Some(usage.prompt_cache_miss_tokens);
        }
        self
    }

    pub fn with_response_usage(mut self, usage: &crate::provider::ResponseUsage) -> Self {
        let prompt = usage
            .uncached_input_tokens
            .saturating_add(usage.cache_read_input_tokens)
            .saturating_add(usage.cache_creation_input_tokens);
        self.usage_present = Some(true);
        self.prompt_tokens = Some(prompt);
        self.completion_tokens = Some(usage.output_tokens);
        self.total_tokens = Some(prompt.saturating_add(usage.output_tokens));
        self.cache_hit_tokens = Some(usage.cache_read_input_tokens);
        self.cache_miss_tokens = Some(
            usage
                .uncached_input_tokens
                .saturating_add(usage.cache_creation_input_tokens),
        );
        self.cache_creation_tokens = Some(usage.cache_creation_input_tokens);
        self.cache_creation_5m_tokens = Some(usage.cache_creation_5m_input_tokens);
        self.cache_creation_1h_tokens = Some(usage.cache_creation_1h_input_tokens);
        self
    }

    pub fn with_cost(mut self, cost: Option<f64>, cap: Option<f64>) -> Self {
        self.cost_present = Some(cost.is_some());
        self.cost_usd = cost.filter(|v| v.is_finite() && *v >= 0.0);
        self.cost_cap_usd = cap.filter(|v| v.is_finite() && *v >= 0.0);
        self
    }

    pub fn with_context(mut self, used: u64, window: u64) -> Self {
        self.context_used = Some(used);
        self.context_window = Some(window);
        self
    }

    pub fn with_context_split(mut self, split: Option<&crate::provider::ContextSplit>) -> Self {
        if let Some(split) = split {
            self.context_input_tokens = Some(split.input_tokens);
            self.context_output_tokens = Some(split.output_tokens);
        }
        self
    }

    pub fn with_compaction(mut self, folded: usize, summary_tokens: u64) -> Self {
        self.folded_messages = Some(folded as u64);
        self.summary_tokens = Some(summary_tokens);
        self
    }

    pub fn with_resumed(mut self, resumed: bool) -> Self {
        self.resumed = Some(resumed);
        self
    }

    pub fn with_fatal(mut self, fatal: bool) -> Self {
        self.fatal = Some(fatal);
        self
    }

    pub fn error(kind: ErrorKind, chain: &[ErrorStage]) -> Self {
        Self {
            error_kind: Some(kind),
            error_chain: chain.to_vec(),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone)]
pub struct Status {
    pub run_id: String,
    pub path: Option<PathBuf>,
    pub availability: Availability,
    /// Safe, coarse failure category; never the OS/provider error string.
    pub error_kind: Option<&'static str>,
}

impl Status {
    pub fn startup_line(&self) -> String {
        match (self.availability, self.path.as_deref()) {
            (Availability::Active, Some(path)) => {
                format!("diagnostic journal: {}", path.display())
            }
            (Availability::Disabled, _) => "diagnostic journal disabled (--no-debug-log)".into(),
            (Availability::Unavailable, Some(path)) => format!(
                "diagnostic journal unavailable at {} ({})",
                path.display(),
                self.error_kind.unwrap_or("io")
            ),
            (Availability::WriteFailed, Some(path)) => {
                format!("diagnostic journal write failed: {}", path.display())
            }
            (Availability::Capped, Some(path)) => {
                format!(
                    "diagnostic journal reached its size cap: {}",
                    path.display()
                )
            }
            (_, _) => "diagnostic journal unavailable".into(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("opening explicit diagnostic journal {path}: {source}")]
    ExplicitOpen {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("diagnostics were already initialized for this process")]
    AlreadyInitialized,
}

#[derive(Debug, Clone, Copy)]
struct Limits {
    segment_bytes: u64,
    max_parts: u16,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            segment_bytes: DEFAULT_SEGMENT_BYTES,
            max_parts: DEFAULT_MAX_PARTS,
        }
    }
}

#[derive(Clone)]
struct Journal {
    inner: Arc<JournalInner>,
}

struct JournalInner {
    run_id: String,
    base_path: PathBuf,
    limits: Limits,
    state: Mutex<JournalState>,
}

struct JournalState {
    writer: BufWriter<File>,
    bytes: u64,
    part: u16,
    sequence: u64,
    session_id: Option<String>,
    correlation_id: Option<String>,
    phase: Phase,
    iteration: Option<u64>,
    tool_round: Option<u64>,
    availability: Availability,
}

struct GlobalDiagnostics {
    journal: Option<Journal>,
    status: Status,
}

#[derive(Serialize)]
struct JournalLine<'a> {
    schema_version: u32,
    timestamp: String,
    sequence: u64,
    run_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    correlation_id: Option<&'a str>,
    phase: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    iteration: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_round: Option<u64>,
    event: EventKind,
    #[serde(flatten)]
    fields: &'a Fields,
}

/// Initialize process diagnostics. Call once, immediately after CLI parsing and
/// only for a model-facing command. Explicit-path failures are returned; an
/// automatic-path failure yields an `Unavailable` status so the hunt can proceed.
pub fn initialize(
    destination: Destination,
    command: CommandKind,
    redacted: bool,
) -> Result<Status, StartError> {
    let run_id = Uuid::new_v4().to_string();
    let global = match destination {
        Destination::Disabled => GlobalDiagnostics {
            journal: None,
            status: Status {
                run_id,
                path: None,
                availability: Availability::Disabled,
                error_kind: None,
            },
        },
        Destination::Explicit(path) => {
            let journal = Journal::open(path.clone(), run_id.clone(), false, Limits::default())
                .map_err(|source| StartError::ExplicitOpen {
                    path: path.clone(),
                    source,
                })?;
            GlobalDiagnostics {
                journal: Some(journal),
                status: Status {
                    run_id,
                    path: Some(path),
                    availability: Availability::Active,
                    error_kind: None,
                },
            }
        }
        Destination::Automatic => {
            let directory = default_debug_dir();
            let path = automatic_path(&directory, &run_id);
            match open_automatic(&directory, &path, run_id.clone(), Limits::default()) {
                Ok(journal) => GlobalDiagnostics {
                    journal: Some(journal),
                    status: Status {
                        run_id,
                        path: Some(path),
                        availability: Availability::Active,
                        error_kind: None,
                    },
                },
                Err(error) => GlobalDiagnostics {
                    journal: None,
                    status: Status {
                        run_id,
                        path: Some(path),
                        availability: Availability::Unavailable,
                        error_kind: Some(io_kind(error.kind())),
                    },
                },
            }
        }
    };
    let status = global.status.clone();
    GLOBAL
        .set(global)
        .map_err(|_| StartError::AlreadyInitialized)?;
    emit(
        EventKind::ProcessStarted,
        Fields::process(command, redacted),
    );
    // `ProcessStarted` is the first flushed write. A destination such as
    // `/dev/full` can open successfully and fail here, so report the current
    // writer health rather than the optimistic pre-write snapshot.
    Ok(self::status().unwrap_or(status))
}

/// Current status, including a mid-run write failure or exhausted size cap.
pub fn status() -> Option<Status> {
    let global = GLOBAL.get()?;
    let mut status = global.status.clone();
    if let Some(journal) = &global.journal {
        let state = journal
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        status.availability = state.availability;
        status.error_kind = match state.availability {
            Availability::WriteFailed => Some("write"),
            Availability::Capped => Some("size_cap"),
            _ => status.error_kind,
        };
    }
    Some(status)
}

pub fn path() -> Option<PathBuf> {
    status().and_then(|status| status.path)
}

pub fn attach_session(session_id: &str) {
    let Some(journal) = global_journal() else {
        return;
    };
    let safe = safe_session_id(session_id);
    {
        let mut state = journal
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.session_id = Some(safe);
        // A schedule daemon can attach several persisted sessions over its
        // lifetime. Never let a new session inherit the prior job's causal
        // counters or correlation id.
        state.correlation_id = None;
        state.iteration = None;
        state.tool_round = None;
        state.phase = Phase::Idle;
    }
    journal.record(EventKind::SessionAttached, &Fields::new());
}

/// Start a new correlated command phase. The correlation id is intentionally
/// opaque and independent from provider/tool ids.
pub fn begin_phase(phase: Phase, iteration: Option<u64>) -> Option<String> {
    let journal = global_journal()?;
    let correlation = Uuid::new_v4().to_string();
    {
        let mut state = journal
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.phase = phase;
        state.iteration = iteration;
        state.tool_round = None;
        state.correlation_id = Some(correlation.clone());
    }
    journal.record(EventKind::PhaseChanged, &Fields::new());
    Some(correlation)
}

/// Change phase at the same causal boundary (for example work -> wrap-up)
/// without losing the iteration or correlation id.
pub fn transition_phase(phase: Phase) {
    let Some(journal) = global_journal() else {
        return;
    };
    {
        let mut state = journal
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.phase = phase;
        state.tool_round = None;
    }
    journal.record(EventKind::PhaseChanged, &Fields::new());
}

/// Give a distinct turn/request a correlation id without changing its phase.
pub fn begin_correlation() -> Option<String> {
    let journal = global_journal()?;
    let correlation = Uuid::new_v4().to_string();
    {
        let mut state = journal
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.correlation_id = Some(correlation.clone());
        state.tool_round = None;
    }
    Some(correlation)
}

/// Reuse the phase correlation established by the orchestrator, creating one
/// only for callers that entered the agent directly.
pub fn ensure_correlation() -> Option<String> {
    let journal = global_journal()?;
    let mut state = journal
        .inner
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(correlation) = &state.correlation_id {
        return Some(correlation.clone());
    }
    let correlation = Uuid::new_v4().to_string();
    state.correlation_id = Some(correlation.clone());
    Some(correlation)
}

pub fn set_tool_round(round: usize) {
    let Some(journal) = global_journal() else {
        return;
    };
    journal
        .inner
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .tool_round = Some(round as u64);
}

/// Exact correlation id for joining a human-transcript note to the JSONL row.
/// Before a phase begins, the process run id is the safe join key.
pub fn correlation_tag() -> Option<String> {
    let journal = global_journal()?;
    let state = journal
        .inner
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let id = state
        .correlation_id
        .as_deref()
        .unwrap_or(journal.inner.run_id.as_str());
    Some(id.to_string())
}

pub fn emit(kind: EventKind, fields: Fields) {
    #[cfg(test)]
    TEST_EVENTS.with(|captured| {
        if let Some(events) = captured.borrow_mut().as_mut() {
            events.push((kind, serde_json::to_value(&fields).unwrap()));
        }
    });
    if let Some(journal) = global_journal() {
        journal.record(kind, &fields);
    }
}

#[cfg(test)]
pub(crate) fn begin_test_capture() {
    TEST_EVENTS.with(|captured| *captured.borrow_mut() = Some(Vec::new()));
}

#[cfg(test)]
pub(crate) fn take_test_events() -> Vec<(EventKind, serde_json::Value)> {
    TEST_EVENTS.with(|captured| captured.borrow_mut().take().unwrap_or_default())
}

pub fn emit_error(kind: ErrorKind, chain: &[ErrorStage]) {
    emit(EventKind::Error, Fields::error(kind, chain));
}

/// Classify a provider error without ever serializing its message/body.
pub fn emit_provider_error(provider: ProviderKind, error: &crate::provider::ProviderError) {
    use crate::provider::ProviderError;
    let kind = match error {
        ProviderError::Transport(_) => ErrorKind::Transport,
        ProviderError::Status { .. } => ErrorKind::HttpStatus,
        ProviderError::RateLimited => ErrorKind::RateLimited,
        ProviderError::QuotaExhausted { .. } => ErrorKind::QuotaExhausted,
        ProviderError::Decode(_) => ErrorKind::Decode,
        ProviderError::AuthRequired => ErrorKind::AuthRequired,
        ProviderError::Stream(_) if provider == ProviderKind::Mythos => ErrorKind::BridgeLifecycle,
        ProviderError::Stream(_) => ErrorKind::ProviderStream,
    };
    let chain: &[ErrorStage] = if provider == ProviderKind::Mythos {
        &[
            ErrorStage::Agent,
            ErrorStage::Provider,
            ErrorStage::BridgeRust,
            ErrorStage::BridgePython,
            ErrorStage::Sdk,
        ]
    } else {
        &[ErrorStage::Agent, ErrorStage::Provider]
    };
    emit_error(kind, chain);
}

pub fn finish(stop: StopKind) {
    let _ = begin_phase(Phase::Shutdown, None);
    emit(EventKind::ProcessFinished, Fields::new().with_stop(stop));
    flush();
}

pub fn flush() {
    let Some(journal) = global_journal() else {
        return;
    };
    let mut state = journal
        .inner
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if state.writer.flush().is_err() {
        mark_unavailable(
            &mut state,
            Availability::WriteFailed,
            &journal.inner.base_path,
        );
    }
}

pub fn fingerprint(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    format!("sha256:{}", hex_prefix(&digest, 16))
}

pub fn opaque_id(value: &str) -> String {
    fingerprint(value.as_bytes())
}

fn safe_tool_name(value: &str) -> String {
    let suspicious = ["secret", "token", "bearer", "password", "api_key", "auth"]
        .iter()
        .any(|needle| value.to_ascii_lowercase().contains(needle));
    let valid = !value.is_empty()
        && value.len() <= 64
        && value.chars().enumerate().all(|(index, ch)| {
            ch == '_'
                || ch == '-'
                || ch.is_ascii_alphanumeric() && (index > 0 || !ch.is_ascii_digit())
        });
    if valid && !suspicious {
        value.to_string()
    } else {
        format!("unknown-{}", opaque_id(value).trim_start_matches("sha256:"))
    }
}

fn safe_session_id(value: &str) -> String {
    Uuid::try_parse(value)
        .map(|id| id.to_string())
        .unwrap_or_else(|_| format!("session-{}", opaque_id(value).trim_start_matches("sha256:")))
}

fn hex_prefix(bytes: &[u8], count: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(count);
    for byte in bytes {
        if out.len() >= count {
            break;
        }
        out.push(HEX[(byte >> 4) as usize] as char);
        if out.len() < count {
            out.push(HEX[(byte & 0xf) as usize] as char);
        }
    }
    out
}

fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn global_journal() -> Option<Journal> {
    GLOBAL.get().and_then(|global| global.journal.clone())
}

impl Journal {
    fn open(
        base_path: PathBuf,
        run_id: String,
        create_new: bool,
        limits: Limits,
    ) -> std::io::Result<Self> {
        let file = open_file(&base_path, create_new)?;
        let bytes = file.metadata()?.len();
        Ok(Self {
            inner: Arc::new(JournalInner {
                run_id,
                base_path,
                limits,
                state: Mutex::new(JournalState {
                    writer: BufWriter::new(file),
                    bytes,
                    part: 0,
                    sequence: 0,
                    session_id: None,
                    correlation_id: None,
                    phase: Phase::Startup,
                    iteration: None,
                    tool_round: None,
                    availability: Availability::Active,
                }),
            }),
        })
    }

    fn record(&self, event: EventKind, fields: &Fields) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.availability != Availability::Active {
            return;
        }
        let mut line = encode_line(&self.inner.run_id, &state, event, fields);
        if state.bytes > 0
            && state.bytes.saturating_add(line.len() as u64) > self.inner.limits.segment_bytes
        {
            if state.part + 1 >= self.inner.limits.max_parts {
                let limit_fields = Fields {
                    segment: Some(state.part),
                    ..Fields::default()
                };
                let marker = encode_line(
                    &self.inner.run_id,
                    &state,
                    EventKind::JournalLimitReached,
                    &limit_fields,
                );
                if state.bytes.saturating_add(marker.len() as u64)
                    <= self.inner.limits.segment_bytes
                {
                    let _ = write_line(&mut state, &marker, true);
                }
                mark_unavailable(&mut state, Availability::Capped, &self.inner.base_path);
                let _ = state.writer.flush();
                return;
            }
            if state.writer.flush().is_err() {
                mark_unavailable(&mut state, Availability::WriteFailed, &self.inner.base_path);
                return;
            }
            let next = state.part + 1;
            let next_path = part_path(&self.inner.base_path, &self.inner.run_id, next);
            let file = match open_file(&next_path, true) {
                Ok(file) => file,
                Err(_) => {
                    mark_unavailable(&mut state, Availability::WriteFailed, &self.inner.base_path);
                    return;
                }
            };
            state.writer = BufWriter::new(file);
            state.bytes = 0;
            state.part = next;
            let rotated = Fields {
                segment: Some(next),
                ..Fields::default()
            };
            let marker = encode_line(
                &self.inner.run_id,
                &state,
                EventKind::JournalRotated,
                &rotated,
            );
            if write_line(&mut state, &marker, true).is_err() {
                mark_unavailable(&mut state, Availability::WriteFailed, &self.inner.base_path);
                return;
            }
            line = encode_line(&self.inner.run_id, &state, event, fields);
        }
        if write_line(&mut state, &line, event.flushes()).is_err() {
            mark_unavailable(&mut state, Availability::WriteFailed, &self.inner.base_path);
        }
    }
}

fn mark_unavailable(state: &mut JournalState, availability: Availability, path: &Path) {
    if state.availability != Availability::Active {
        return;
    }
    state.availability = availability;
    let reason = match availability {
        Availability::Capped => "reached its size cap",
        _ => "write failed",
    };
    eprintln!("[debug] diagnostic journal {reason}: {}", path.display());
}

fn encode_line(run_id: &str, state: &JournalState, event: EventKind, fields: &Fields) -> Vec<u8> {
    let line = JournalLine {
        schema_version: SCHEMA_VERSION,
        timestamp: now_rfc3339(),
        sequence: state.sequence + 1,
        run_id,
        session_id: state.session_id.as_deref(),
        correlation_id: state.correlation_id.as_deref(),
        phase: state.phase,
        iteration: state.iteration,
        tool_round: state.tool_round,
        event,
        fields,
    };
    let mut encoded = serde_json::to_vec(&line).unwrap_or_else(|_| {
        br#"{"schema_version":2,"event":"error","error_kind":"journal_write"}"#.to_vec()
    });
    encoded.push(b'\n');
    encoded
}

fn write_line(state: &mut JournalState, line: &[u8], flush: bool) -> std::io::Result<()> {
    state.writer.write_all(line)?;
    state.bytes = state.bytes.saturating_add(line.len() as u64);
    state.sequence = state.sequence.saturating_add(1);
    if flush {
        state.writer.flush()?;
    }
    Ok(())
}

fn open_automatic(
    directory: &Path,
    path: &Path,
    run_id: String,
    limits: Limits,
) -> std::io::Result<Journal> {
    fs::create_dir_all(directory)?;
    harden_directory(directory)?;
    cleanup_retention(
        directory,
        SystemTime::now(),
        // Reserve enough slots for this run's base file and all possible
        // rotated parts, keeping the documented directory ceiling honest.
        DEFAULT_RETAIN_FILES.saturating_sub(DEFAULT_MAX_PARTS as usize),
        DEFAULT_RETAIN_AGE,
    );
    Journal::open(path.to_path_buf(), run_id, true, limits)
}

fn default_debug_dir() -> PathBuf {
    if let Some(project) = directories::ProjectDirs::from("", "evildojo", "berserker") {
        if let Some(state) = project.state_dir() {
            return state.join("debug");
        }
        return project.data_local_dir().join("state").join("debug");
    }
    std::env::temp_dir().join("berserker-state").join("debug")
}

fn automatic_path(directory: &Path, run_id: &str) -> PathBuf {
    let stamp = now_rfc3339().replace(['-', ':'], "").replace('.', "-");
    directory.join(format!("berserker-{stamp}-{run_id}.jsonl"))
}

fn part_path(base: &Path, run_id: &str, part: u16) -> PathBuf {
    let stem = base
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("berserker");
    let ext = base.extension().and_then(|s| s.to_str()).unwrap_or("jsonl");
    let run = run_id.chars().take(8).collect::<String>();
    base.with_file_name(format!("{stem}.{run}.part-{part:04}.{ext}"))
}

fn open_file(path: &Path, create_new: bool) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).append(true);
    if create_new {
        options.create_new(true);
    } else {
        options.create(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn harden_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Retention applies only to our exact automatic directory and filename prefix.
/// Failures are intentionally best-effort: inability to prune must not kill a hunt.
fn cleanup_retention(directory: &Path, now: SystemTime, max_files: usize, max_age: Duration) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut files = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            if !entry.file_type().ok()?.is_file()
                || !name.starts_with("berserker-")
                || path.extension().and_then(|ext| ext.to_str()) != Some("jsonl")
            {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect::<Vec<_>>();
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let excess = files.len().saturating_sub(max_files);
    for (index, (modified, path)) in files.into_iter().enumerate() {
        let expired = now.duration_since(modified).is_ok_and(|age| age > max_age);
        if expired || index < excess {
            let _ = fs::remove_file(path);
        }
    }
}

fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

fn io_kind(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::NotFound => "not_found",
        std::io::ErrorKind::PermissionDenied => "permission_denied",
        std::io::ErrorKind::AlreadyExists => "already_exists",
        std::io::ErrorKind::StorageFull => "storage_full",
        std::io::ErrorKind::ReadOnlyFilesystem => "read_only_filesystem",
        _ => "io",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("bsk-diag-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn read_parts(base: &Path, run_id: &str) -> Vec<serde_json::Value> {
        let mut paths = vec![base.to_path_buf()];
        for part in 1..16 {
            let path = part_path(base, run_id, part);
            if path.exists() {
                paths.push(path);
            }
        }
        paths
            .into_iter()
            .flat_map(|path| {
                fs::read_to_string(path)
                    .unwrap_or_default()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn schema_ordering_correlation_and_boundary_flush_are_stable() {
        let dir = temp_dir("schema");
        let path = dir.join("journal.jsonl");
        let journal = Journal::open(
            path.clone(),
            "00000000-0000-4000-8000-000000000001".into(),
            true,
            Limits::default(),
        )
        .unwrap();
        {
            let mut state = journal.inner.state.lock().unwrap();
            state.correlation_id = Some("00000000-0000-4000-8000-000000000002".into());
            state.phase = Phase::Work;
            state.iteration = Some(3);
        }
        journal.record(EventKind::PhaseChanged, &Fields::new());
        // PhaseChanged is a boundary, so it is visible before Journal drops.
        assert!(!fs::read_to_string(&path).unwrap().is_empty());
        journal.record(
            EventKind::AgentRequest,
            &Fields::new().with_counts(Some(4), Some(2), None),
        );
        journal.record(
            EventKind::Finish,
            &Fields::new().with_finish(FinishKind::Stop, Some(StopKind::Done)),
        );
        let rows = read_parts(&path, "00000000-0000-4000-8000-000000000001");
        assert_eq!(rows.len(), 3);
        assert!(
            rows.iter()
                .all(|row| row["schema_version"] == SCHEMA_VERSION)
        );
        assert_eq!(rows[0]["sequence"], 1);
        assert_eq!(rows[1]["sequence"], 2);
        assert_eq!(rows[2]["sequence"], 3);
        assert_eq!(rows[0]["phase"], "work");
        assert_eq!(rows[0]["iteration"], 3);
        assert_eq!(
            rows[0]["correlation_id"],
            "00000000-0000-4000-8000-000000000002"
        );
    }

    #[test]
    fn journal_has_no_payload_field_and_hashes_suspicious_names_and_ids() {
        let dir = temp_dir("secrets");
        let path = dir.join("journal.jsonl");
        let journal = Journal::open(path.clone(), "run".into(), true, Limits::default()).unwrap();
        let secret = "TOP_SECRET_TOKEN_SENTINEL";
        journal.record(
            EventKind::ToolBatch,
            &Fields::new().with_tool_batch([secret], [secret]),
        );
        let raw = fs::read_to_string(path).unwrap();
        assert!(!raw.contains(secret), "{raw}");
        assert!(!raw.contains("prompt"), "{raw}");
        assert!(!raw.contains("arguments"), "{raw}");
        assert!(!raw.contains("result_text"), "{raw}");
        assert!(raw.contains("unknown-"));
        assert!(raw.contains("sha256:"));
    }

    #[test]
    fn per_call_result_contains_only_typed_metadata() {
        let secret = "TOP_SECRET_TIMEOUT_PAYLOAD";
        let fields = Fields::tool_result("shell", secret, ToolOutcomeKind::Error)
            .with_tool_error(ToolErrorKind::Timeout)
            .with_elapsed(Duration::from_millis(280_003))
            .with_timeout(Some(Duration::from_secs(280)))
            .with_process_status(None, Some(9));
        let encoded = serde_json::to_string(&fields).unwrap();
        assert!(!encoded.contains(secret), "{encoded}");
        assert!(!encoded.contains("command"), "{encoded}");
        assert!(!encoded.contains("arguments"), "{encoded}");
        assert!(!encoded.contains("stdout"), "{encoded}");
        assert!(!encoded.contains("stderr"), "{encoded}");
        assert!(!encoded.contains("result_text"), "{encoded}");

        let value = serde_json::to_value(fields).unwrap();
        assert_eq!(value["tool_name"], "shell");
        assert_eq!(value["call_id"], opaque_id(secret));
        assert_eq!(value["tool_outcome"], "error");
        assert_eq!(value["tool_error_kind"], "timeout");
        assert_eq!(value["elapsed_ms"], 280_003);
        assert_eq!(value["timeout_ms"], 280_000);
        assert_eq!(value["signal"], 9);
    }

    #[test]
    fn response_usage_journal_fields_are_numeric_and_privacy_safe() {
        let fields = Fields::bridge(BridgeEventKind::ResponseUsage).with_response_usage(
            &crate::provider::ResponseUsage {
                uncached_input_tokens: 10,
                output_tokens: 7,
                cache_read_input_tokens: 100,
                cache_creation_input_tokens: 50,
                cache_creation_5m_input_tokens: 30,
                cache_creation_1h_input_tokens: 20,
            },
        );
        let value = serde_json::to_value(&fields).unwrap();
        assert_eq!(value["bridge_event"], "response_usage");
        assert_eq!(value["prompt_tokens"], 160);
        assert_eq!(value["completion_tokens"], 7);
        assert_eq!(value["cache_creation_tokens"], 50);
        assert_eq!(value["cache_creation_5m_tokens"], 30);
        assert_eq!(value["cache_creation_1h_tokens"], 20);
        let encoded = serde_json::to_string(&fields).unwrap();
        for forbidden in ["prompt_text", "message", "arguments", "result_text"] {
            assert!(!encoded.contains(forbidden), "{encoded}");
        }
    }

    #[test]
    fn context_split_journal_fields_are_numeric_and_privacy_safe() {
        let split = crate::provider::ContextSplit::checked(47_600, 40_000, 7_600);
        let fields = Fields::bridge(BridgeEventKind::Context)
            .with_context(47_600, 1_000_000)
            .with_context_split(split.as_ref());
        let value = serde_json::to_value(fields).unwrap();
        assert_eq!(value["bridge_event"], "context");
        assert_eq!(value["context_used"], 47_600);
        assert_eq!(value["context_window"], 1_000_000);
        assert_eq!(value["context_input_tokens"], 40_000);
        assert_eq!(value["context_output_tokens"], 7_600);
        let encoded = value.to_string();
        for forbidden in ["prompt_text", "message", "arguments", "result_text"] {
            assert!(!encoded.contains(forbidden), "{encoded}");
        }
    }

    #[test]
    fn tool_round_budget_is_recorded_including_unlimited_zero() {
        let finite = serde_json::to_value(Fields::new().with_tool_round_budget(25)).unwrap();
        assert_eq!(finite["max_tool_rounds"], 25);
        let unlimited = serde_json::to_value(Fields::new().with_tool_round_budget(0)).unwrap();
        assert_eq!(unlimited["max_tool_rounds"], 0);
    }

    #[test]
    fn rotation_is_bounded_and_sequences_span_parts() {
        let dir = temp_dir("rotate");
        let path = dir.join("journal.jsonl");
        let journal = Journal::open(
            path.clone(),
            "run".into(),
            true,
            Limits {
                segment_bytes: 700,
                max_parts: 2,
            },
        )
        .unwrap();
        for _ in 0..50 {
            journal.record(
                EventKind::AgentRequest,
                &Fields::new().with_counts(Some(10), Some(12), Some(2)),
            );
        }
        let state = journal.inner.state.lock().unwrap();
        assert_eq!(state.availability, Availability::Capped);
        drop(state);
        assert!(path.exists());
        assert!(part_path(&path, "run", 1).exists());
        assert!(!part_path(&path, "run", 2).exists());
        let rows = read_parts(&path, "run");
        for pair in rows.windows(2) {
            assert!(pair[0]["sequence"].as_u64() < pair[1]["sequence"].as_u64());
        }
    }

    #[test]
    fn retention_only_removes_our_automatic_journals() {
        let dir = temp_dir("retain");
        for name in [
            "berserker-a.jsonl",
            "berserker-b.jsonl",
            "berserker-c.jsonl",
            "keep-me.jsonl",
            "berserker-note.txt",
        ] {
            fs::write(dir.join(name), "x").unwrap();
        }
        cleanup_retention(&dir, SystemTime::now(), 1, Duration::from_secs(u64::MAX));
        let ours = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("berserker-")
                    && entry.path().extension().and_then(|x| x.to_str()) == Some("jsonl")
            })
            .count();
        assert_eq!(ours, 1);
        assert!(dir.join("keep-me.jsonl").exists());
        assert!(dir.join("berserker-note.txt").exists());
    }

    #[test]
    fn automatic_open_reserves_room_for_every_rotated_part() {
        let dir = temp_dir("retain-rotation-room");
        for index in 0..DEFAULT_RETAIN_FILES {
            fs::write(dir.join(format!("berserker-old-{index:03}.jsonl")), "x").unwrap();
        }
        let run = Uuid::new_v4().to_string();
        let path = automatic_path(&dir, &run);
        let journal = open_automatic(
            &dir,
            &path,
            run,
            Limits {
                segment_bytes: 700,
                max_parts: DEFAULT_MAX_PARTS,
            },
        )
        .unwrap();
        for _ in 0..100 {
            journal.record(
                EventKind::AgentRequest,
                &Fields::new().with_counts(Some(10), Some(12), Some(2)),
            );
        }
        let retained = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("berserker-")
                    && entry.path().extension().and_then(|ext| ext.to_str()) == Some("jsonl")
            })
            .count();
        assert!(retained <= DEFAULT_RETAIN_FILES, "retained {retained}");
    }

    #[test]
    fn automatic_path_is_unique_and_has_timestamp_and_run_id() {
        let dir = temp_dir("auto");
        let run = Uuid::new_v4().to_string();
        let path = automatic_path(&dir, &run);
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("berserker-20"), "{name}");
        assert!(name.contains(&run), "{name}");
        assert!(name.ends_with(".jsonl"), "{name}");
    }

    #[test]
    fn automatic_destination_creates_a_private_journal() {
        let root = temp_dir("automatic-open");
        let directory = root.join("debug");
        let run = Uuid::new_v4().to_string();
        let path = automatic_path(&directory, &run);
        let journal = open_automatic(&directory, &path, run, Limits::default()).unwrap();
        journal.record(
            EventKind::ProcessStarted,
            &Fields::process(CommandKind::Hunt, true),
        );
        let row: serde_json::Value =
            serde_json::from_str(fs::read_to_string(&path).unwrap().trim()).unwrap();
        assert_eq!(row["command"], "hunt");
        assert_eq!(row["redacted"], true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn explicit_open_failure_is_reportable() {
        let dir = temp_dir("open-fail");
        let error = Journal::open(dir, "run".into(), false, Limits::default())
            .err()
            .expect("directory is not a writable file");
        assert_ne!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn automatic_open_failure_is_available_to_the_nonfatal_startup_path() {
        let root = temp_dir("auto-fail");
        let not_a_directory = root.join("blocked");
        fs::write(&not_a_directory, "file").unwrap();
        let path = not_a_directory.join("journal.jsonl");
        let error = open_automatic(&not_a_directory, &path, "run".into(), Limits::default())
            .err()
            .expect("a file cannot become the automatic journal directory");
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotADirectory
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mid_run_write_failure_disables_the_journal_without_panicking() {
        let journal = Journal::open(
            PathBuf::from("/dev/full"),
            "run".into(),
            false,
            Limits::default(),
        )
        .unwrap();
        journal.record(
            EventKind::Error,
            &Fields::error(ErrorKind::Io, &[ErrorStage::Journal]),
        );
        let state = journal.inner.state.lock().unwrap();
        assert_eq!(state.availability, Availability::WriteFailed);
    }

    #[test]
    fn session_ids_that_are_not_our_uuid_shape_are_one_way() {
        assert_eq!(
            safe_session_id("00000000-0000-4000-8000-000000000001"),
            "00000000-0000-4000-8000-000000000001"
        );
        let safe = safe_session_id("workspace-or-secret");
        assert!(safe.starts_with("session-"));
        assert!(!safe.contains("workspace"));
    }
}
