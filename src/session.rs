//! Session persistence: a crash-safe, resumable transcript store.
//!
//! The agent loop appends messages and checkpoints after every step; this module
//! writes them to SQLite so a run killed mid-task (a cyber-block mid-hunt) resumes
//! with full state. One store, keyed by session id — the shape ARTEX reaches for
//! (`mainagent.go`'s session-keyed resume), collapsed into a single SQLite file.
//!
//! The SQLite idiom (`init` → PRAGMA batch → `SCHEMA` → additive `migrate`,
//! `open`/`open_memory`, `PRAGMA user_version`) mirrors the sibling agent-bbs
//! store. Each [`Message`] is stored as its serde JSON, so the assistant
//! `tool_calls` ↔ `tool` result pairing round-trips exactly.
//!
//! [`Recorder`] is the loop's write hook: a [`NullRecorder`] default persists
//! nothing (chat/one-shot runs and every existing test), while [`SqliteRecorder`]
//! writes each appended message and advances the checkpoint — so nothing is lost
//! between the last step and a crash.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

use rusqlite::{Connection, OptionalExtension, params};
use std::sync::Arc;
use uuid::Uuid;

use crate::provider::{Message, Profile};

/// Schema. `messages.tokens` and a `digests` table are added by Phase 3 Slice 2
/// via [`migrate`]; `CREATE TABLE IF NOT EXISTS` never alters an existing table.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
  id         TEXT PRIMARY KEY NOT NULL,
  task       TEXT NOT NULL,
  model      TEXT NOT NULL,
  profile    TEXT NOT NULL,
  status     TEXT NOT NULL DEFAULT 'running',
  created    TEXT NOT NULL,
  updated    TEXT NOT NULL,
  last_step  INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS messages (
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  seq        INTEGER NOT NULL,
  role       TEXT NOT NULL,
  json       TEXT NOT NULL,
  PRIMARY KEY (session_id, seq)
);
CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id, seq);
CREATE TABLE IF NOT EXISTS mythos_chats (
  session_id  TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  revision    INTEGER NOT NULL DEFAULT 0,
  sdk_id      TEXT,
  sdk_cost_usd REAL,
  promoted    INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS digests (
  session_id     TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  covers_through INTEGER NOT NULL,
  text           TEXT NOT NULL,
  tokens         INTEGER NOT NULL DEFAULT 0,
  created        TEXT NOT NULL,
  PRIMARY KEY (session_id, covers_through)
);
CREATE TABLE IF NOT EXISTS windows (
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  window_num INTEGER NOT NULL,
  window_id  TEXT NOT NULL,
  start_seq  INTEGER NOT NULL,
  end_seq    INTEGER NOT NULL,
  created    TEXT NOT NULL,
  PRIMARY KEY (session_id, window_num)
);
CREATE TABLE IF NOT EXISTS session_notes (
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  key        TEXT NOT NULL,
  content    TEXT NOT NULL,
  updated    TEXT NOT NULL,
  PRIMARY KEY (session_id, key)
);
CREATE TABLE IF NOT EXISTS prompt_versions (
  version INTEGER PRIMARY KEY AUTOINCREMENT,
  body    TEXT NOT NULL,
  note    TEXT,
  created TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS parked (
  id         TEXT PRIMARY KEY NOT NULL,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  action     TEXT NOT NULL,
  detail     TEXT NOT NULL,
  status     TEXT NOT NULL DEFAULT 'parked',
  created    TEXT NOT NULL,
  resolved   TEXT
);
CREATE INDEX IF NOT EXISTS idx_parked_session ON parked(session_id, created);
CREATE TABLE IF NOT EXISTS findings (
  id         TEXT PRIMARY KEY NOT NULL,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  created    TEXT NOT NULL,
  json       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_findings_session ON findings(session_id, created);
CREATE TABLE IF NOT EXISTS schedules (
  id              TEXT PRIMARY KEY NOT NULL,
  kind            TEXT NOT NULL DEFAULT 'once',
  spec            TEXT,
  command         TEXT NOT NULL,
  payload         TEXT NOT NULL,
  args            TEXT NOT NULL DEFAULT '{}',
  run_at          TEXT NOT NULL,
  status          TEXT NOT NULL DEFAULT 'pending',
  created         TEXT NOT NULL,
  last_run        TEXT,
  last_session_id TEXT
);
CREATE INDEX IF NOT EXISTS idx_schedules_due ON schedules(status, run_at);
CREATE TABLE IF NOT EXISTS spend (
  id                INTEGER PRIMARY KEY AUTOINCREMENT,
  created           TEXT NOT NULL,
  session_id        TEXT,
  profile           TEXT NOT NULL,
  model             TEXT NOT NULL,
  prompt_tokens     INTEGER NOT NULL DEFAULT 0,
  cache_read_tokens INTEGER NOT NULL DEFAULT 0,
  completion_tokens INTEGER NOT NULL DEFAULT 0,
  total_tokens      INTEGER NOT NULL DEFAULT 0,
  cost_usd          REAL NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_spend_created ON spend(created);
CREATE INDEX IF NOT EXISTS idx_spend_profile ON spend(profile, created);
CREATE INDEX IF NOT EXISTS idx_spend_session ON spend(session_id, created);
";

/// Lifecycle of a persisted session. A session stays `Running` while in flight,
/// so a reload can tell an interrupted run (resume it) from a finished one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    /// In flight (or interrupted mid-run) — resumable.
    Running,
    /// The loop reached a plain-text answer.
    Done,
    /// The loop stopped at the tool-round budget. The serialized value remains
    /// `max_steps` for compatibility with existing session rows.
    MaxSteps,
    /// The provider's cost cap stopped the run — resumable.
    CostCap,
    /// The model refused the request — surfaced, never rerouted.
    Refused,
    /// The stored Mythos Console credential was rejected. Resumable after the
    /// operator authenticates externally with Claude Code.
    AuthRequired,
}

impl SessionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionStatus::Running => "running",
            SessionStatus::Done => "done",
            SessionStatus::MaxSteps => "max_steps",
            SessionStatus::CostCap => "cost_cap",
            SessionStatus::Refused => "refused",
            SessionStatus::AuthRequired => "auth_required",
        }
    }
    /// Parse a stored status; anything unrecognized is treated as `Running`
    /// (fail-safe: an unknown state is still offered for resume, never dropped).
    pub fn parse(s: &str) -> SessionStatus {
        match s {
            "done" => SessionStatus::Done,
            "max_steps" => SessionStatus::MaxSteps,
            "cost_cap" => SessionStatus::CostCap,
            "refused" => SessionStatus::Refused,
            "auth_required" => SessionStatus::AuthRequired,
            _ => SessionStatus::Running,
        }
    }
}

/// Metadata for one session row (no transcript).
#[derive(Debug, Clone)]
pub struct SessionMeta {
    pub id: String,
    pub task: String,
    pub model: String,
    pub profile: String,
    pub status: SessionStatus,
    pub created: String,
    pub updated: String,
    pub last_step: i64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ChatCheckpoint {
    pub sdk_id: Uuid,
    /// The SDK restores its cumulative cost when this conversation is resumed.
    pub sdk_cost_usd: f64,
}

pub(crate) struct SavedMythosChat {
    pub messages: Vec<Message>,
    pub revision: i64,
    pub checkpoint: Option<ChatCheckpoint>,
}

/// A compaction digest: a summary that stands in for raw messages `0..=covers_through`.
/// The raw messages are never deleted; the digest only replaces them in what is
/// *sent* to the model (and on resume).
#[derive(Debug, Clone)]
pub struct Digest {
    pub covers_through: i64,
    pub text: String,
    pub tokens: i64,
}

/// One lossless context-window span recorded by `ContextMode::Rotate`.
/// `end_seq` is the inclusive ending message `seq` for a closed window, or `-1`
/// for the currently open active window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowRecord {
    pub session_id: String,
    pub window_num: i64,
    pub window_id: String,
    pub start_seq: i64,
    pub end_seq: i64,
    pub created: String,
}

/// Hard per-call character cap on [`Store::read_session_message`] (`history_read_item`).
pub const MAX_HISTORY_READ_CHARS: usize = 12_000;
/// Companion byte guard so multi-byte UTF-8 pages stay comfortably under the
/// agent loop's 32 KB `OutputLimits` spill threshold.
const MAX_HISTORY_READ_BYTES: usize = 24_000;

/// One match returned by [`Store::search_session_messages`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageSearchHit {
    pub seq: i64,
    pub window_num: i64,
    pub role: String,
    pub snippet: String,
}

/// Paged verbatim read of one stored session message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PagedMessageRead {
    pub seq: i64,
    pub window_num: i64,
    pub role: String,
    pub tool_call_id: Option<String>,
    pub content: String,
    pub offset: usize,
    pub returned_chars: usize,
    pub total_chars: usize,
    pub next_offset: Option<usize>,
}

/// One persistent session-scoped scratchpad note (`session_notes`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionNote {
    pub key: String,
    pub content: String,
    pub updated: String,
}

/// One saved revision of the editable system-prompt body (`BERSERKER.md`).
/// Append-only history: `revert` records a new version rather than deleting, so
/// nothing is ever lost (the gap both Codex and Goose have).
#[derive(Debug, Clone)]
pub struct PromptVersion {
    pub version: i64,
    pub body: String,
    pub note: Option<String>,
    pub created: String,
}

/// The lifecycle of a parked item — an action only the operator can settle
/// (recorded by the `park` tool during an unattended hunt/loop). Fail-safe parse:
/// an unknown stored status reads back as `Parked` (still shown, never dropped).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkedStatus {
    /// Awaiting an operator decision.
    Parked,
    /// The operator approved it on resume (recorded; berserker never acts for them).
    Approved,
    /// The operator declined it on resume.
    Dismissed,
}

impl ParkedStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ParkedStatus::Parked => "parked",
            ParkedStatus::Approved => "approved",
            ParkedStatus::Dismissed => "dismissed",
        }
    }
    pub fn parse(s: &str) -> ParkedStatus {
        match s {
            "approved" => ParkedStatus::Approved,
            "dismissed" => ParkedStatus::Dismissed,
            _ => ParkedStatus::Parked,
        }
    }
}

/// One parked item: an outward / operator-only action the agent recorded via the
/// `park` tool instead of performing it (submitting a finding, notifying someone,
/// a VPN/region change, ambiguous authorization). The operator reviews these with
/// `berserker parked` and settles them on `resume`. The Phase-5 outward-action
/// analog of the write-confinement whitelist: the agent proposes, the operator
/// disposes.
#[derive(Debug, Clone)]
pub struct ParkedItem {
    pub id: String,
    pub session_id: String,
    pub action: String,
    pub detail: String,
    pub status: ParkedStatus,
    pub created: String,
    pub resolved: Option<String>,
}

/// How a scheduled job recurs. Fail-safe parse → `Once`: an unrecognized kind fires
/// **at most once** and never re-arms, so a corrupt row can't become a runaway
/// recurring (paid, autonomous) run. One-shot is all Slice 7c-i's CLI can create;
/// `Interval`/`Cron` arrive in 7c-iii/7c-iv.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleKind {
    /// Fire once at `run_at`, then `Done`.
    Once,
    /// Re-arm `spec` seconds after each fire.
    Interval,
    /// Re-arm from a cron expression in `spec`.
    Cron,
}

impl ScheduleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ScheduleKind::Once => "once",
            ScheduleKind::Interval => "interval",
            ScheduleKind::Cron => "cron",
        }
    }
    pub fn parse(s: &str) -> ScheduleKind {
        match s.trim().to_ascii_lowercase().as_str() {
            "interval" => ScheduleKind::Interval,
            "cron" => ScheduleKind::Cron,
            _ => ScheduleKind::Once,
        }
    }
}

/// The lifecycle of a scheduled job. Fail-safe parse → `Canceled` (inert): an
/// unrecognized status is treated as settled, so it is never auto-fired. A job is
/// `Pending` until due, briefly `Running` while its spawned run is in flight, then a
/// terminal `Done`/`Failed` (one-shot) or back to `Pending` (recurring).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleStatus {
    /// Armed; fires when `run_at <= now`.
    Pending,
    /// Its spawned run is executing now.
    Running,
    /// Fired successfully and does not recur.
    Done,
    /// Its spawned run returned an error.
    Failed,
    /// Removed/settled; never fires.
    Canceled,
}

impl ScheduleStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ScheduleStatus::Pending => "pending",
            ScheduleStatus::Running => "running",
            ScheduleStatus::Done => "done",
            ScheduleStatus::Failed => "failed",
            ScheduleStatus::Canceled => "canceled",
        }
    }
    pub fn parse(s: &str) -> ScheduleStatus {
        match s.trim().to_ascii_lowercase().as_str() {
            "pending" => ScheduleStatus::Pending,
            "running" => ScheduleStatus::Running,
            "done" => ScheduleStatus::Done,
            "failed" => ScheduleStatus::Failed,
            _ => ScheduleStatus::Canceled,
        }
    }
}

/// One scheduled job: a future `hunt`/`loop`/`run` the operator armed with
/// `berserker schedule add`, fired by the foreground `berserker schedule run`
/// daemon. `args` is an opaque JSON blob ([`crate::schedule::ScheduleArgs`] —
/// budget + inner interval); the global posture (redaction, slayer, model, telegram)
/// is inherited from the daemon's own invocation, not stored here. `run_at` is a
/// fixed-width UTC RFC3339 instant so the due-check can compare it lexicographically.
#[derive(Debug, Clone)]
pub struct Schedule {
    pub id: String,
    pub kind: ScheduleKind,
    /// Interval seconds or cron expression; `None` for a one-shot.
    pub spec: Option<String>,
    /// What to launch: `hunt` | `loop` | `run`.
    pub command: String,
    /// The goal (`hunt`) or task (`loop`/`run`) text.
    pub payload: String,
    /// JSON [`crate::schedule::ScheduleArgs`] (budget + inner interval).
    pub args: String,
    /// Next fire time, fixed-width UTC RFC3339.
    pub run_at: String,
    pub status: ScheduleStatus,
    pub created: String,
    /// When it last fired, or `None` if it never has.
    pub last_run: Option<String>,
    /// The session id of the last spawned run, or `None`.
    pub last_session_id: Option<String>,
}

/// Serialize/deserialize a string-backed enum through its `as_str`/`parse`, so an
/// unknown stored value is **fail-safe** (it reads back as the type's safe default
/// and never errors the whole `Finding`). The enum owns the vocabulary.
macro_rules! str_enum_serde {
    ($t:ty) => {
        impl serde::Serialize for $t {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }
        impl<'de> serde::Deserialize<'de> for $t {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                Ok(<$t>::parse(&String::deserialize(d)?))
            }
        }
    };
}

/// BugCrowd Priority (P1 highest … P5 lowest). `Tbd` (the default) = the triager's
/// to assign: in the house model VRT is a **mechanical lookup**, never a self-rated
/// severity dial, so berserker never stamps a priority it hasn't earned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Priority {
    P1,
    P2,
    P3,
    P4,
    P5,
    #[default]
    Tbd,
}

impl Priority {
    pub fn as_str(self) -> &'static str {
        match self {
            Priority::P1 => "P1",
            Priority::P2 => "P2",
            Priority::P3 => "P3",
            Priority::P4 => "P4",
            Priority::P5 => "P5",
            Priority::Tbd => "TBD",
        }
    }
    /// Fail-safe parse: anything not `P1`..`P5` (case-insensitive) is `Tbd`.
    pub fn parse(s: &str) -> Priority {
        match s.trim().to_ascii_uppercase().as_str() {
            "P1" => Priority::P1,
            "P2" => Priority::P2,
            "P3" => Priority::P3,
            "P4" => Priority::P4,
            "P5" => Priority::P5,
            _ => Priority::Tbd,
        }
    }
}
str_enum_serde!(Priority);

/// How far a finding has progressed through the submission pipeline. Fail-safe
/// parse: an unknown stored value reads back as `Unknown` (still kept, never lost).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FindingStatus {
    #[default]
    NotSubmitted,
    Submitted,
    Triaged,
    Duplicate,
    Invalid,
    Accepted,
    Paid,
    Informational,
    Unknown,
}

impl FindingStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            FindingStatus::NotSubmitted => "not_submitted",
            FindingStatus::Submitted => "submitted",
            FindingStatus::Triaged => "triaged",
            FindingStatus::Duplicate => "duplicate",
            FindingStatus::Invalid => "invalid",
            FindingStatus::Accepted => "accepted",
            FindingStatus::Paid => "paid",
            FindingStatus::Informational => "informational",
            FindingStatus::Unknown => "unknown",
        }
    }
    pub fn parse(s: &str) -> FindingStatus {
        match s.trim().to_ascii_lowercase().as_str() {
            "not_submitted" => FindingStatus::NotSubmitted,
            "submitted" => FindingStatus::Submitted,
            "triaged" => FindingStatus::Triaged,
            "duplicate" => FindingStatus::Duplicate,
            "invalid" => FindingStatus::Invalid,
            "accepted" => FindingStatus::Accepted,
            "paid" => FindingStatus::Paid,
            "informational" => FindingStatus::Informational,
            _ => FindingStatus::Unknown,
        }
    }
    /// Advancement rank for the house "most-advanced-status wins" ordering (higher =
    /// further along). Indeterminate states rank low; terminal outcomes rank high.
    pub fn rank(self) -> u8 {
        match self {
            FindingStatus::NotSubmitted => 0,
            FindingStatus::Unknown => 1,
            FindingStatus::Submitted => 2,
            FindingStatus::Triaged => 3,
            FindingStatus::Duplicate => 4,
            FindingStatus::Invalid => 4,
            FindingStatus::Informational => 4,
            FindingStatus::Accepted => 5,
            FindingStatus::Paid => 6,
        }
    }
}
str_enum_serde!(FindingStatus);

/// The binary house verdict baked into the record: a live-reproducible PoC makes a
/// finding `Proven` (⇒ a report); without one it is a `ChainElement` (a lead/sub-step
/// that may compose into a chain); `Killed` = disproven. No hybrid. Fail-safe parse →
/// `ChainElement` (the conservative default — never assume proven).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FindingKind {
    Proven,
    #[default]
    ChainElement,
    Killed,
}

impl FindingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FindingKind::Proven => "proven",
            FindingKind::ChainElement => "chain_element",
            FindingKind::Killed => "killed",
        }
    }
    pub fn parse(s: &str) -> FindingKind {
        match s.trim().to_ascii_lowercase().as_str() {
            "proven" => FindingKind::Proven,
            "killed" => FindingKind::Killed,
            _ => FindingKind::ChainElement,
        }
    }
}
str_enum_serde!(FindingKind);

/// berserker's **native, platform-neutral** finding strength — the quality gate
/// reasons about THIS, never a platform's own scale (BugCrowd P1..P5 and the like are
/// thin label mappings on top; see [`crate::triage`]). A standard qualitative scale so
/// it generalizes across platforms. Fail-safe parse → `Unknown` (never assume strong).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Severity {
    Critical,
    High,
    Medium,
    Low,
    Info,
    #[default]
    Unknown,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Critical => "critical",
            Severity::High => "high",
            Severity::Medium => "medium",
            Severity::Low => "low",
            Severity::Info => "info",
            Severity::Unknown => "unknown",
        }
    }
    pub fn parse(s: &str) -> Severity {
        match s.trim().to_ascii_lowercase().as_str() {
            "critical" => Severity::Critical,
            "high" => Severity::High,
            "medium" => Severity::Medium,
            "low" => Severity::Low,
            "info" | "informational" => Severity::Info,
            _ => Severity::Unknown,
        }
    }
    /// Strength order (higher = stronger); `Unknown` ranks lowest (0).
    pub fn rank(self) -> u8 {
        match self {
            Severity::Unknown => 0,
            Severity::Info => 1,
            Severity::Low => 2,
            Severity::Medium => 3,
            Severity::High => 4,
            Severity::Critical => 5,
        }
    }
    /// Reportable-strength = `Medium` and above (a non-self reflected XSS and up);
    /// `Low`/`Info` are weak/informational.
    pub fn is_significant(self) -> bool {
        self.rank() >= Severity::Medium.rank()
    }
}
str_enum_serde!(Severity);

/// The house impact model: data must ACTUALLY FLOW. A measured impact is a number
/// **with its denominator** (e.g. 50 of 12,000 accounts), plus a blast-radius
/// **restraint** line (what you deliberately did *not* do). Counts are `None` until
/// demonstrated — a chain element has no measured impact yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Impact {
    #[serde(default)]
    pub demonstrated_count: Option<u64>,
    #[serde(default)]
    pub denominator: Option<u64>,
    #[serde(default)]
    pub restraint: String,
}

/// A liveness fingerprint of captured evidence — enough to tell a real artifact from
/// a stale/empty one, without a content-addressed store: the md5, the byte length,
/// and when it was taken.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Liveness {
    pub md5: String,
    pub bytes: u64,
    pub when: String,
}

/// Evidence for a finding: the path to a re-runnable PoC script, the recovered value
/// it pasted back (proof the data flowed), and an optional liveness fingerprint. Raw
/// evidence is kept full-fidelity **locally**; display routes through the redactor.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Evidence {
    #[serde(default)]
    pub poc_path: String,
    #[serde(default)]
    pub recovered_value: String,
    #[serde(default)]
    pub liveness: Option<Liveness>,
}

/// A security finding recorded during a hunt — the Phase-5 upgrade of 5b's
/// lightweight assess-finding into a real, session-scoped record with the house
/// adversarial-triage model: a binary [`FindingKind`], a structured [`Impact`] and
/// [`Evidence`], and a VRT path / [`Priority`] that berserker never stamps above the
/// evidence. The code-owned quality gate (Slice 5e-ii) reads this to decide
/// Reportable / ChainElement / Reject. Persisted as its serde JSON (like a message),
/// so nested fields round-trip exactly and new fields are additive.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Finding {
    pub id: String,
    pub session_id: String,
    pub title: String,
    /// Platform-neutral vulnerability class id (dotted convention, e.g.
    /// `xss.reflected.non-self`, `sqli`, `idor`). Keys the native baseline-severity
    /// map in [`crate::triage`]; empty until classified.
    #[serde(default)]
    pub vuln_class: String,
    /// berserker's **native** strength judgment (the gate reasons about this).
    #[serde(default)]
    pub severity: Severity,
    /// BugCrowd VRT path `A > B > C` — a platform **label** layer on top of
    /// `severity` (optional; a seam for other platforms later), empty until classified.
    #[serde(default)]
    pub vrt_path: String,
    /// BugCrowd priority — a platform label derived from `severity`; never stamped
    /// above the evidence. `Tbd` by default (the triager's to assign).
    #[serde(default)]
    pub priority: Priority,
    #[serde(default)]
    pub status: FindingStatus,
    #[serde(default)]
    pub kind: FindingKind,
    #[serde(default)]
    pub impact: Impact,
    /// The end-to-end attacker goal the finding demonstrates.
    #[serde(default)]
    pub attacker_goal: String,
    #[serde(default)]
    pub evidence: Evidence,
    /// Who found it (agent + model lineage, e.g. `berserker/deepseek-flash`).
    #[serde(default)]
    pub discovery_credit: String,
    pub created: String,
}

/// The session store: a cheap, clonable handle to one SQLite database.
///
/// The connection sits behind an `Arc<Mutex<..>>` so the store is `Send + Sync`
/// and can be shared between the CLI (create/list/finalize) and the loop's
/// [`SqliteRecorder`] (per-message writes) — the same connection, which also lets
/// an in-memory test DB be observed through both handles.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

impl Store {
    /// Open (or create) the database file and ensure the schema exists.
    pub fn open<P: AsRef<Path>>(path: P) -> rusqlite::Result<Self> {
        Self::init(Connection::open(path)?)
    }

    /// Open an in-memory database (tests).
    pub fn open_memory() -> rusqlite::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> rusqlite::Result<Self> {
        // WAL + foreign keys (for the messages→sessions cascade) + a busy timeout,
        // with `synchronous=NORMAL` (crash-safe under WAL: only a final checkpoint
        // can be lost, never the DB). Per-connection; harmless on :memory: (tests).
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA foreign_keys=ON;
             PRAGMA busy_timeout=5000;
             PRAGMA synchronous=NORMAL;",
        )?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(Store {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        // Poisoning only happens if a holder panicked mid-write; recover the guard
        // rather than cascade the panic — a persistence layer should not take the
        // process down.
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Create a new session row (status `running`, step 0, timestamps = now).
    pub fn create_session(
        &self,
        id: &str,
        task: &str,
        model: &str,
        profile: &str,
    ) -> rusqlite::Result<()> {
        insert_session(&self.lock(), id, task, model, profile)
    }

    pub(crate) fn create_mythos_chat(&self, id: &str, model: &str) -> rusqlite::Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        insert_session(&tx, id, "Mythos chat", model, Profile::Mythos.as_str())?;
        tx.execute("INSERT INTO mythos_chats (session_id) VALUES (?1)", [id])?;
        tx.commit()
    }

    /// Whether this is a legacy saved Mythos chat that has not yet been moved to
    /// the ordinary full-tool transcript path.
    pub fn mythos_chat_needs_promotion(&self, id: &str) -> rusqlite::Result<bool> {
        self.lock().query_row(
            "SELECT EXISTS (
                SELECT 1 FROM mythos_chats WHERE session_id = ?1 AND promoted = 0
             )",
            [id],
            |row| row.get(0),
        )
    }

    /// Permanently move a legacy saved Mythos chat onto the generic agent path.
    /// The committed transcript stays in `messages`; only the SDK checkpoint is
    /// discarded. Bumping the revision makes any concurrent legacy driver stale.
    pub fn promote_mythos_chat(&self, id: &str) -> rusqlite::Result<bool> {
        let changed = self.lock().execute(
            "UPDATE mythos_chats
             SET promoted = 1, revision = revision + 1, sdk_id = NULL, sdk_cost_usd = NULL
             WHERE session_id = ?1 AND promoted = 0",
            [id],
        )?;
        Ok(changed == 1)
    }

    pub(crate) fn load_mythos_chat(&self, id: &str) -> rusqlite::Result<Option<SavedMythosChat>> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let saved = tx
            .query_row(
                "SELECT revision, sdk_id, sdk_cost_usd FROM mythos_chats
                 WHERE session_id = ?1 AND promoted = 0",
                [id],
                |row| {
                    let sdk_id: Option<String> = row.get(1)?;
                    let sdk_id = sdk_id.and_then(|id| Uuid::try_parse(&id).ok());
                    let cost: Option<f64> = row.get(2)?;
                    let cost = cost.filter(|cost| cost.is_finite() && *cost >= 0.0);
                    Ok((row.get(0)?, sdk_id.zip(cost)))
                },
            )
            .optional()?;
        let Some((revision, checkpoint)) = saved else {
            return Ok(None);
        };
        Ok(Some(SavedMythosChat {
            messages: read_transcript(&tx, id)?,
            revision,
            checkpoint: checkpoint.map(|(sdk_id, sdk_cost_usd)| ChatCheckpoint {
                sdk_id,
                sdk_cost_usd,
            }),
        }))
    }

    /// Invalidate the SDK checkpoint before sending a turn. If the process dies
    /// or the turn is cancelled, the committed local transcript is still intact.
    pub(crate) fn begin_mythos_chat_turn(&self, id: &str, revision: i64) -> rusqlite::Result<bool> {
        let changed = self.lock().execute(
            "UPDATE mythos_chats SET revision = revision + 1, sdk_id = NULL, sdk_cost_usd = NULL
             WHERE session_id = ?1 AND revision = ?2 AND promoted = 0",
            params![id, revision],
        )?;
        Ok(changed == 1)
    }

    /// Commit the exchange and its SDK checkpoint together. A competing writer
    /// with a stale revision cannot replace a completed turn.
    pub(crate) fn finish_mythos_chat_turn(
        &self,
        id: &str,
        revision: i64,
        status: SessionStatus,
        exchange: Option<(&[Message; 2], Option<ChatCheckpoint>)>,
    ) -> rusqlite::Result<bool> {
        let checkpoint = exchange.and_then(|(_, checkpoint)| checkpoint);
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE mythos_chats SET revision = revision + 1, sdk_id = ?3, sdk_cost_usd = ?4
             WHERE session_id = ?1 AND revision = ?2 AND promoted = 0",
            params![
                id,
                revision,
                checkpoint.map(|saved| saved.sdk_id.to_string()),
                checkpoint.map(|saved| saved.sdk_cost_usd),
            ],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        let settled = if let Some((messages, _)) = exchange {
            let seq: i64 = tx.query_row(
                "SELECT COALESCE(MAX(seq) + 1, 0) FROM messages WHERE session_id = ?1",
                [id],
                |row| row.get(0),
            )?;
            for (offset, msg) in messages.iter().enumerate() {
                let json = serde_json::to_string(msg).map_err(to_sqlite_err)?;
                tx.execute(
                    "INSERT INTO messages (session_id, seq, role, json) VALUES (?1, ?2, ?3, ?4)",
                    params![id, seq + offset as i64, msg.role, json],
                )?;
            }
            1
        } else {
            0
        };
        tx.execute(
            "UPDATE sessions SET status = ?2, updated = ?3, last_step = last_step + ?4 WHERE id = ?1",
            params![id, status.as_str(), now_rfc3339(), settled],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Load one session's metadata, if it exists.
    pub fn load_meta(&self, id: &str) -> rusqlite::Result<Option<SessionMeta>> {
        self.lock()
            .query_row(
                "SELECT id, task, model, profile, status, created, updated, last_step
                 FROM sessions WHERE id = ?1",
                params![id],
                meta_from_row,
            )
            .optional()
    }

    /// All sessions, most-recently-updated first.
    pub fn list_sessions(&self) -> rusqlite::Result<Vec<SessionMeta>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, task, model, profile, status, created, updated, last_step
             FROM sessions ORDER BY updated DESC",
        )?;
        let rows = stmt.query_map([], meta_from_row)?;
        rows.collect()
    }

    /// Append one message at `seq` and bump the session's `updated` timestamp.
    pub fn append_message(&self, id: &str, seq: i64, msg: &Message) -> rusqlite::Result<()> {
        let json = serde_json::to_string(msg).map_err(to_sqlite_err)?;
        let conn = self.lock();
        conn.execute(
            "INSERT OR REPLACE INTO messages (session_id, seq, role, json)
             VALUES (?1, ?2, ?3, ?4)",
            params![id, seq, msg.role, json],
        )?;
        conn.execute(
            "UPDATE sessions SET updated = ?2 WHERE id = ?1",
            params![id, now_rfc3339()],
        )?;
        Ok(())
    }

    /// Append a settled group of messages atomically. Native assistant tool calls
    /// and their result messages use this path so a crash can leave either the
    /// whole exchange or none of it, never a reusable pending tool id.
    pub fn append_messages(
        &self,
        id: &str,
        start_seq: i64,
        messages: &[Message],
    ) -> rusqlite::Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        let encoded = messages
            .iter()
            .map(|message| {
                serde_json::to_string(message)
                    .map(|json| (message.role.as_str(), json))
                    .map_err(to_sqlite_err)
            })
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        for (offset, (role, json)) in encoded.iter().enumerate() {
            tx.execute(
                "INSERT OR REPLACE INTO messages (session_id, seq, role, json)
                 VALUES (?1, ?2, ?3, ?4)",
                params![id, start_seq + offset as i64, role, json],
            )?;
        }
        tx.execute(
            "UPDATE sessions SET updated = ?2 WHERE id = ?1",
            params![id, now_rfc3339()],
        )?;
        tx.commit()
    }

    /// The full transcript for a session, in order.
    pub fn load_messages(&self, id: &str) -> rusqlite::Result<Vec<Message>> {
        read_transcript(&self.lock(), id)
    }

    /// How many messages are stored for a session (the next free `seq`).
    pub fn message_count(&self, id: &str) -> rusqlite::Result<i64> {
        self.lock().query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
            params![id],
            |row| row.get(0),
        )
    }

    /// Record the latest completed step and bump `updated`.
    pub fn set_last_step(&self, id: &str, step: i64) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE sessions SET last_step = ?2, updated = ?3 WHERE id = ?1",
            params![id, step, now_rfc3339()],
        )?;
        Ok(())
    }

    /// Set a session's lifecycle status and bump `updated`.
    pub fn set_status(&self, id: &str, status: SessionStatus) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE sessions SET status = ?2, updated = ?3 WHERE id = ?1",
            params![id, status.as_str(), now_rfc3339()],
        )?;
        Ok(())
    }

    /// Append one provider-spend row. Best-effort by design: the caller logs a
    /// failure rather than killing a run over the ledger.
    pub fn record_spend(&self, row: &SpendRow) -> rusqlite::Result<()> {
        self.lock().execute(
            "INSERT INTO spend \
             (created, session_id, profile, model, prompt_tokens, cache_read_tokens, completion_tokens, total_tokens, cost_usd) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                row.created,
                row.session_id,
                row.profile,
                row.model,
                row.prompt_tokens as i64,
                row.cache_read_tokens as i64,
                row.completion_tokens as i64,
                row.total_tokens as i64,
                row.cost_usd,
            ],
        )?;
        Ok(())
    }

    /// Sum spend for one profile in one UTC month (`YYYY-MM`).
    pub fn spend_month_total(&self, profile: &str, month: &str) -> rusqlite::Result<f64> {
        self.lock().query_row(
            "SELECT COALESCE(SUM(cost_usd), 0) FROM spend \
             WHERE profile = ?1 AND substr(created, 1, 7) = ?2",
            params![profile, month],
            |row| row.get(0),
        )
    }

    /// Per-profile totals and row counts for one UTC month.
    pub fn spend_month_by_profile(&self, month: &str) -> rusqlite::Result<Vec<(String, f64, u64)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT profile, COALESCE(SUM(cost_usd), 0), COUNT(*) FROM spend \
             WHERE substr(created, 1, 7) = ?1 GROUP BY profile ORDER BY profile",
        )?;
        let rows = stmt.query_map(params![month], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)? as u64))
        })?;
        rows.collect()
    }

    /// Per-session totals for one UTC month (null = an unpersisted run).
    pub fn spend_month_by_session(
        &self,
        month: &str,
    ) -> rusqlite::Result<Vec<(Option<String>, f64)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT session_id, COALESCE(SUM(cost_usd), 0) FROM spend \
             WHERE substr(created, 1, 7) = ?1 GROUP BY session_id \
             ORDER BY SUM(cost_usd) DESC",
        )?;
        let rows = stmt.query_map(params![month], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    /// Ledger rows, optionally narrowed to one session and/or one UTC month.
    pub fn spend_rows(
        &self,
        session: Option<&str>,
        month: Option<&str>,
    ) -> rusqlite::Result<Vec<SpendRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT created, session_id, profile, model, prompt_tokens, cache_read_tokens, \
                    completion_tokens, total_tokens, cost_usd FROM spend \
             WHERE (?1 IS NULL OR session_id = ?1) AND (?2 IS NULL OR substr(created, 1, 7) = ?2) \
             ORDER BY id",
        )?;
        let rows = stmt.query_map(params![session, month], |row| {
            Ok(SpendRow {
                created: row.get(0)?,
                session_id: row.get(1)?,
                profile: row.get(2)?,
                model: row.get(3)?,
                prompt_tokens: row.get::<_, i64>(4)? as u64,
                cache_read_tokens: row.get::<_, i64>(5)? as u64,
                completion_tokens: row.get::<_, i64>(6)? as u64,
                total_tokens: row.get::<_, i64>(7)? as u64,
                cost_usd: row.get(8)?,
            })
        })?;
        rows.collect()
    }

    /// Record a compaction digest covering raw messages `0..=covers_through`.
    /// Keyed by `covers_through`, so re-folding to the same point replaces it.
    pub fn add_digest(
        &self,
        id: &str,
        covers_through: i64,
        text: &str,
        tokens: i64,
    ) -> rusqlite::Result<()> {
        self.lock().execute(
            "INSERT OR REPLACE INTO digests (session_id, covers_through, text, tokens, created)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, covers_through, text, tokens, now_rfc3339()],
        )?;
        Ok(())
    }

    /// The newest digest for a session (the one covering the most messages).
    pub fn latest_digest(&self, id: &str) -> rusqlite::Result<Option<Digest>> {
        self.lock()
            .query_row(
                "SELECT covers_through, text, tokens FROM digests
                 WHERE session_id = ?1 ORDER BY covers_through DESC LIMIT 1",
                params![id],
                |row| {
                    Ok(Digest {
                        covers_through: row.get(0)?,
                        text: row.get(1)?,
                        tokens: row.get(2)?,
                    })
                },
            )
            .optional()
    }

    /// Record or update a context window boundary (`end_seq = -1` while open,
    /// replaced with the inclusive final `seq` when rotated closed).
    pub fn record_window(
        &self,
        session_id: &str,
        window_num: i64,
        window_id: &str,
        start_seq: i64,
        end_seq: i64,
    ) -> rusqlite::Result<()> {
        self.lock().execute(
            "INSERT OR REPLACE INTO windows
             (session_id, window_num, window_id, start_seq, end_seq, created)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                session_id,
                window_num,
                window_id,
                start_seq,
                end_seq,
                now_rfc3339()
            ],
        )?;
        Ok(())
    }

    /// All recorded context windows for a session, ordered by `window_num` ascending.
    pub fn list_windows(&self, session_id: &str) -> rusqlite::Result<Vec<WindowRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT session_id, window_num, window_id, start_seq, end_seq, created
             FROM windows WHERE session_id = ?1 ORDER BY window_num ASC",
        )?;
        let rows = stmt.query_map(params![session_id], window_from_row)?;
        rows.collect()
    }

    /// The highest-numbered context window recorded for a session, if any.
    pub fn latest_window(&self, session_id: &str) -> rusqlite::Result<Option<WindowRecord>> {
        self.lock()
            .query_row(
                "SELECT session_id, window_num, window_id, start_seq, end_seq, created
                 FROM windows WHERE session_id = ?1 ORDER BY window_num DESC LIMIT 1",
                params![session_id],
                window_from_row,
            )
            .optional()
    }

    /// Alias for [`Self::list_windows`] used by `history_list_windows`.
    pub fn list_session_windows(&self, session_id: &str) -> rusqlite::Result<Vec<WindowRecord>> {
        self.list_windows(session_id)
    }

    /// Case-insensitive substring/token search across persisted messages in
    /// `session_id`, optionally narrowed to `window_num`, returning up to `limit`
    /// `(seq, window_num, role, snippet)` matches.
    pub fn search_session_messages(
        &self,
        session_id: &str,
        query: &str,
        window_num: Option<i64>,
        limit: usize,
    ) -> rusqlite::Result<Vec<MessageSearchHit>> {
        let q = query.trim().to_lowercase();
        if q.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let tokens: Vec<&str> = q.split_whitespace().collect();
        let windows = self.list_windows(session_id)?;

        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT seq, role, json FROM messages WHERE session_id = ?1 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;

        let mut hits = Vec::new();
        for row in rows {
            let (seq, role, json) = row?;
            let wn = window_num_for_seq(&windows, seq);
            if window_num.is_some_and(|want| want != wn) {
                continue;
            }
            let text = render_searchable_message(&json);
            let lower = text.to_lowercase();
            let matched = lower.contains(&q)
                || (!tokens.is_empty() && tokens.iter().all(|tok| lower.contains(tok)));
            if matched {
                let needle = if lower.contains(&q) {
                    q.as_str()
                } else {
                    tokens[0]
                };
                hits.push(MessageSearchHit {
                    seq,
                    window_num: wn,
                    role,
                    snippet: make_search_snippet(&text, needle),
                });
                if hits.len() >= limit {
                    break;
                }
            }
        }
        Ok(hits)
    }

    /// Paged verbatim read of `messages(session_id, seq)`, bounded to
    /// [`MAX_HISTORY_READ_CHARS`] (12,000 chars) and UTF-8 safe at any `offset`.
    pub fn read_session_message(
        &self,
        session_id: &str,
        seq: i64,
        offset: usize,
        max_chars: usize,
    ) -> rusqlite::Result<Option<PagedMessageRead>> {
        let windows = self.list_windows(session_id)?;
        let row: Option<(String, String)> = self
            .lock()
            .query_row(
                "SELECT role, json FROM messages WHERE session_id = ?1 AND seq = ?2",
                params![session_id, seq],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((role, json)) = row else {
            return Ok(None);
        };
        let (full_body, tool_call_id) = render_verbatim_message(&json);
        let total_chars = full_body.chars().count();
        let cap_chars = if max_chars == 0 {
            MAX_HISTORY_READ_CHARS
        } else {
            max_chars.min(MAX_HISTORY_READ_CHARS)
        };

        let mut page = String::new();
        let mut returned_chars = 0usize;
        for ch in full_body.chars().skip(offset) {
            if returned_chars >= cap_chars {
                break;
            }
            if returned_chars > 0 && page.len() + ch.len_utf8() > MAX_HISTORY_READ_BYTES {
                break;
            }
            page.push(ch);
            returned_chars += 1;
        }
        let clamped_offset = offset.min(total_chars);
        let next_offset = (clamped_offset + returned_chars < total_chars)
            .then_some(clamped_offset + returned_chars);

        Ok(Some(PagedMessageRead {
            seq,
            window_num: window_num_for_seq(&windows, seq),
            role,
            tool_call_id,
            content: page,
            offset: clamped_offset,
            returned_chars,
            total_chars,
            next_offset,
        }))
    }

    /// List persistent scratchpad notes for `session_id`, optionally filtered by `prefix`.
    pub fn note_list(
        &self,
        session_id: &str,
        prefix: Option<&str>,
    ) -> rusqlite::Result<Vec<SessionNote>> {
        let prefix = prefix.map(str::trim).unwrap_or("");
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT key, content, updated FROM session_notes
             WHERE session_id = ?1 ORDER BY key ASC",
        )?;
        let rows = stmt.query_map(params![session_id], note_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            let note = row?;
            if prefix.is_empty() || note.key.starts_with(prefix) {
                out.push(note);
            }
        }
        Ok(out)
    }

    /// Read one persistent scratchpad note by exact `(session_id, key)`.
    pub fn note_read(&self, session_id: &str, key: &str) -> rusqlite::Result<Option<SessionNote>> {
        self.lock()
            .query_row(
                "SELECT key, content, updated FROM session_notes
                 WHERE session_id = ?1 AND key = ?2",
                params![session_id, key],
                note_from_row,
            )
            .optional()
    }

    /// Create or overwrite a persistent scratchpad note `(session_id, key)`.
    pub fn note_write(&self, session_id: &str, key: &str, content: &str) -> rusqlite::Result<()> {
        self.lock().execute(
            "INSERT OR REPLACE INTO session_notes (session_id, key, content, updated)
             VALUES (?1, ?2, ?3, ?4)",
            params![session_id, key, content, now_rfc3339()],
        )?;
        Ok(())
    }

    /// Append `content` to a persistent scratchpad note `(session_id, key)` (creating
    /// it when absent), returning the new character count.
    pub fn note_append(
        &self,
        session_id: &str,
        key: &str,
        content: &str,
    ) -> rusqlite::Result<usize> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT content FROM session_notes WHERE session_id = ?1 AND key = ?2",
                params![session_id, key],
                |r| r.get(0),
            )
            .optional()?;
        let combined = match existing {
            Some(prev) if !prev.is_empty() => {
                if prev.ends_with('\n') || content.starts_with('\n') || content.is_empty() {
                    format!("{prev}{content}")
                } else {
                    format!("{prev}\n{content}")
                }
            }
            _ => content.to_string(),
        };
        let char_count = combined.chars().count();
        tx.execute(
            "INSERT OR REPLACE INTO session_notes (session_id, key, content, updated)
             VALUES (?1, ?2, ?3, ?4)",
            params![session_id, key, combined, now_rfc3339()],
        )?;
        tx.commit()?;
        Ok(char_count)
    }

    /// Case-insensitive substring/token search across scratchpad notes in `session_id`.
    pub fn note_search(&self, session_id: &str, query: &str) -> rusqlite::Result<Vec<SessionNote>> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let tokens: Vec<&str> = q.split_whitespace().collect();
        let all = self.note_list(session_id, None)?;
        Ok(all
            .into_iter()
            .filter(|n| {
                let hay = format!("{}\n{}", n.key, n.content).to_lowercase();
                hay.contains(&q)
                    || (!tokens.is_empty() && tokens.iter().all(|tok| hay.contains(tok)))
            })
            .collect())
    }

    /// Record a new prompt-body version, unless it is identical to the latest
    /// one (dedup). Returns the new version number, or `None` if unchanged.
    pub fn snapshot_body(&self, body: &str, note: Option<&str>) -> rusqlite::Result<Option<i64>> {
        let conn = self.lock();
        let latest: Option<String> = conn
            .query_row(
                "SELECT body FROM prompt_versions ORDER BY version DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if latest.as_deref() == Some(body) {
            return Ok(None);
        }
        conn.execute(
            "INSERT INTO prompt_versions (body, note, created) VALUES (?1, ?2, ?3)",
            params![body, note, now_rfc3339()],
        )?;
        Ok(Some(conn.last_insert_rowid()))
    }

    /// All prompt-body versions, oldest first.
    pub fn list_prompt_versions(&self) -> rusqlite::Result<Vec<PromptVersion>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT version, body, note, created FROM prompt_versions ORDER BY version ASC",
        )?;
        let rows = stmt.query_map([], prompt_version_from_row)?;
        rows.collect()
    }

    /// One prompt-body version by number, if it exists.
    pub fn get_prompt_version(&self, version: i64) -> rusqlite::Result<Option<PromptVersion>> {
        self.lock()
            .query_row(
                "SELECT version, body, note, created FROM prompt_versions WHERE version = ?1",
                params![version],
                prompt_version_from_row,
            )
            .optional()
    }

    /// The newest prompt-body version, if any.
    pub fn latest_prompt_version(&self) -> rusqlite::Result<Option<PromptVersion>> {
        self.lock()
            .query_row(
                "SELECT version, body, note, created FROM prompt_versions
                 ORDER BY version DESC LIMIT 1",
                [],
                prompt_version_from_row,
            )
            .optional()
    }

    /// Record a parked item (status `parked`, `resolved` NULL, `created` = now).
    /// The caller supplies a unique `id` (a UUID). Written by the `park` tool.
    pub fn add_parked(
        &self,
        id: &str,
        session_id: &str,
        action: &str,
        detail: &str,
    ) -> rusqlite::Result<()> {
        self.lock().execute(
            "INSERT INTO parked (id, session_id, action, detail, status, created, resolved)
             VALUES (?1, ?2, ?3, ?4, 'parked', ?5, NULL)",
            params![id, session_id, action, detail, now_rfc3339()],
        )?;
        Ok(())
    }

    /// All still-open parked items across every session, newest first
    /// (what `berserker parked` lists).
    pub fn list_parked_open(&self) -> rusqlite::Result<Vec<ParkedItem>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, action, detail, status, created, resolved
             FROM parked WHERE status = 'parked' ORDER BY created DESC",
        )?;
        let rows = stmt.query_map([], parked_from_row)?;
        rows.collect()
    }

    /// Still-open parked items for one session, oldest first (so `resume` offers
    /// them in the order they were recorded).
    pub fn list_parked_for_session(&self, session_id: &str) -> rusqlite::Result<Vec<ParkedItem>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, action, detail, status, created, resolved
             FROM parked WHERE session_id = ?1 AND status = 'parked' ORDER BY created ASC",
        )?;
        let rows = stmt.query_map(params![session_id], parked_from_row)?;
        rows.collect()
    }

    /// Settle a parked item: set its status (`Approved`/`Dismissed`) and stamp
    /// `resolved` = now. Approval only records the operator's decision — berserker
    /// never performs the outward action itself (REPORT before NOTIFY).
    pub fn resolve_parked(&self, id: &str, status: ParkedStatus) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE parked SET status = ?2, resolved = ?3 WHERE id = ?1",
            params![id, status.as_str(), now_rfc3339()],
        )?;
        Ok(())
    }

    /// Record a finding (persisted as its serde JSON, like a message). The caller
    /// supplies a unique `id` (a UUID) and sets `created`.
    pub fn add_finding(&self, finding: &Finding) -> rusqlite::Result<()> {
        let json = serde_json::to_string(finding).map_err(to_sqlite_err)?;
        self.lock().execute(
            "INSERT INTO findings (id, session_id, created, json) VALUES (?1, ?2, ?3, ?4)",
            params![finding.id, finding.session_id, finding.created, json],
        )?;
        Ok(())
    }

    /// One finding by id, or `None` if there is no such finding.
    pub fn get_finding(&self, id: &str) -> rusqlite::Result<Option<Finding>> {
        let conn = self.lock();
        let json: Option<String> = conn
            .query_row(
                "SELECT json FROM findings WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        match json {
            Some(j) => Ok(Some(serde_json::from_str(&j).map_err(to_sqlite_err)?)),
            None => Ok(None),
        }
    }

    /// All findings for one session, oldest first (discovery order).
    pub fn list_findings(&self, session_id: &str) -> rusqlite::Result<Vec<Finding>> {
        let conn = self.lock();
        let mut stmt =
            conn.prepare("SELECT json FROM findings WHERE session_id = ?1 ORDER BY created ASC")?;
        let rows = stmt.query_map(params![session_id], finding_from_row)?;
        rows.collect()
    }

    /// All findings across every session, newest first (what `berserker findings`
    /// lists when no session id is given).
    pub fn list_all_findings(&self) -> rusqlite::Result<Vec<Finding>> {
        let conn = self.lock();
        let mut stmt = conn.prepare("SELECT json FROM findings ORDER BY created DESC")?;
        let rows = stmt.query_map([], finding_from_row)?;
        rows.collect()
    }

    /// Update a finding's lifecycle status (load → mutate → save, atomic under the
    /// store lock). A no-op if the id is unknown. Distinct from the session-level
    /// [`Store::set_status`].
    pub fn set_finding_status(&self, id: &str, status: FindingStatus) -> rusqlite::Result<()> {
        let conn = self.lock();
        let json: Option<String> = conn
            .query_row(
                "SELECT json FROM findings WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(json) = json else {
            return Ok(());
        };
        let mut finding: Finding = serde_json::from_str(&json).map_err(to_sqlite_err)?;
        finding.status = status;
        let json = serde_json::to_string(&finding).map_err(to_sqlite_err)?;
        conn.execute(
            "UPDATE findings SET json = ?2 WHERE id = ?1",
            params![id, json],
        )?;
        Ok(())
    }

    /// Arm a scheduled job. The caller supplies a unique `id` (a UUID) and a
    /// fixed-width UTC `run_at` (see [`crate::schedule::to_rfc3339_utc`]).
    pub fn add_schedule(&self, s: &Schedule) -> rusqlite::Result<()> {
        self.lock().execute(
            "INSERT INTO schedules
               (id, kind, spec, command, payload, args, run_at, status, created, last_run, last_session_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                s.id,
                s.kind.as_str(),
                s.spec,
                s.command,
                s.payload,
                s.args,
                s.run_at,
                s.status.as_str(),
                s.created,
                s.last_run,
                s.last_session_id,
            ],
        )?;
        Ok(())
    }

    /// All scheduled jobs, soonest `run_at` first (what `berserker schedule list` shows).
    pub fn list_schedules(&self) -> rusqlite::Result<Vec<Schedule>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, kind, spec, command, payload, args, run_at, status, created, last_run, last_session_id
             FROM schedules ORDER BY run_at ASC",
        )?;
        let rows = stmt.query_map([], schedule_from_row)?;
        rows.collect()
    }

    /// Jobs that are due to fire now: still `pending` and `run_at <= now`, soonest
    /// first. `now` must be a fixed-width UTC RFC3339 string so the `<=` is a correct
    /// chronological comparison (see [`crate::schedule::to_rfc3339_utc`]).
    pub fn list_due_schedules(&self, now: &str) -> rusqlite::Result<Vec<Schedule>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, kind, spec, command, payload, args, run_at, status, created, last_run, last_session_id
             FROM schedules WHERE status = 'pending' AND run_at <= ?1 ORDER BY run_at ASC",
        )?;
        let rows = stmt.query_map(params![now], schedule_from_row)?;
        rows.collect()
    }

    /// One scheduled job by id, or `None`.
    pub fn get_schedule(&self, id: &str) -> rusqlite::Result<Option<Schedule>> {
        self.lock()
            .query_row(
                "SELECT id, kind, spec, command, payload, args, run_at, status, created, last_run, last_session_id
                 FROM schedules WHERE id = ?1",
                params![id],
                schedule_from_row,
            )
            .optional()
    }

    /// Set a job's status (e.g. `Running` while its spawned run is in flight).
    pub fn set_schedule_status(&self, id: &str, status: ScheduleStatus) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE schedules SET status = ?2 WHERE id = ?1",
            params![id, status.as_str()],
        )?;
        Ok(())
    }

    /// Record that a job fired: stamp `last_run` + `last_session_id`, set the next
    /// `status`, and — for a recurring job — the next `run_at` (one-shot passes
    /// `None`, leaving `run_at` as the historical fire time).
    pub fn mark_schedule_fired(
        &self,
        id: &str,
        last_run: &str,
        last_session_id: Option<&str>,
        next_status: ScheduleStatus,
        next_run_at: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE schedules
             SET status = ?2, run_at = COALESCE(?3, run_at), last_run = ?4, last_session_id = ?5
             WHERE id = ?1",
            params![
                id,
                next_status.as_str(),
                next_run_at,
                last_run,
                last_session_id,
            ],
        )?;
        Ok(())
    }

    /// Remove a scheduled job (`berserker schedule rm`). A no-op if the id is unknown.
    pub fn delete_schedule(&self, id: &str) -> rusqlite::Result<()> {
        self.lock()
            .execute("DELETE FROM schedules WHERE id = ?1", params![id])?;
        Ok(())
    }
}

/// One append-only spend-ledger row (a completed provider turn).
#[derive(Debug, Clone, PartialEq)]
pub struct SpendRow {
    pub created: String,
    /// `None` for chat/repl and other runs without a persisted session.
    pub session_id: Option<String>,
    pub profile: String,
    pub model: String,
    pub prompt_tokens: u64,
    pub cache_read_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cost_usd: f64,
}

/// Best-effort ledger writer the provider can hold without knowing about
/// sessions. Failures are logged by the caller, never fatal to a run.
#[derive(Clone)]
pub struct SpendLedger {
    store: Store,
}

impl SpendLedger {
    pub fn new(store: Store) -> Self {
        SpendLedger { store }
    }

    /// Record one completed turn. `session_id` is `None` for unpersisted runs.
    pub fn record(
        &self,
        profile: &str,
        model: &str,
        session_id: Option<&str>,
        usage: &crate::provider::Usage,
        cost_usd: f64,
    ) -> rusqlite::Result<()> {
        self.store.record_spend(&SpendRow {
            created: now_rfc3339(),
            session_id: session_id.map(str::to_string),
            profile: profile.to_string(),
            model: model.to_string(),
            prompt_tokens: usage.prompt_tokens,
            cache_read_tokens: usage.prompt_cache_hit_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
            cost_usd,
        })
    }

    /// Spend for one profile in the current UTC calendar month.
    pub fn month_total(&self, profile: &str) -> rusqlite::Result<f64> {
        self.store.spend_month_total(profile, &current_utc_month())
    }
}

/// `YYYY-MM` for the current UTC calendar month. Calendar-month only for now; the
/// configurable reset day from Slice 7d-iv-b is deferred (note in 7e-iii).
pub fn current_utc_month() -> String {
    let now = now_rfc3339();
    now.get(..7).unwrap_or("").to_string()
}

fn finding_from_row(row: &rusqlite::Row) -> rusqlite::Result<Finding> {
    let json: String = row.get(0)?;
    serde_json::from_str(&json).map_err(to_sqlite_err)
}

fn parked_from_row(row: &rusqlite::Row) -> rusqlite::Result<ParkedItem> {
    let status: String = row.get(4)?;
    Ok(ParkedItem {
        id: row.get(0)?,
        session_id: row.get(1)?,
        action: row.get(2)?,
        detail: row.get(3)?,
        status: ParkedStatus::parse(&status),
        created: row.get(5)?,
        resolved: row.get(6)?,
    })
}

fn schedule_from_row(row: &rusqlite::Row) -> rusqlite::Result<Schedule> {
    let kind: String = row.get(1)?;
    let status: String = row.get(7)?;
    Ok(Schedule {
        id: row.get(0)?,
        kind: ScheduleKind::parse(&kind),
        spec: row.get(2)?,
        command: row.get(3)?,
        payload: row.get(4)?,
        args: row.get(5)?,
        run_at: row.get(6)?,
        status: ScheduleStatus::parse(&status),
        created: row.get(8)?,
        last_run: row.get(9)?,
        last_session_id: row.get(10)?,
    })
}

fn prompt_version_from_row(row: &rusqlite::Row) -> rusqlite::Result<PromptVersion> {
    Ok(PromptVersion {
        version: row.get(0)?,
        body: row.get(1)?,
        note: row.get(2)?,
        created: row.get(3)?,
    })
}

fn window_from_row(row: &rusqlite::Row) -> rusqlite::Result<WindowRecord> {
    Ok(WindowRecord {
        session_id: row.get(0)?,
        window_num: row.get(1)?,
        window_id: row.get(2)?,
        start_seq: row.get(3)?,
        end_seq: row.get(4)?,
        created: row.get(5)?,
    })
}

fn note_from_row(row: &rusqlite::Row) -> rusqlite::Result<SessionNote> {
    Ok(SessionNote {
        key: row.get(0)?,
        content: row.get(1)?,
        updated: row.get(2)?,
    })
}

fn window_num_for_seq(windows: &[WindowRecord], seq: i64) -> i64 {
    if windows.is_empty() {
        return 1;
    }
    for w in windows {
        if seq >= w.start_seq && (w.end_seq < 0 || seq <= w.end_seq) {
            return w.window_num;
        }
    }
    windows
        .last()
        .filter(|w| seq >= w.start_seq)
        .map_or(1, |w| w.window_num)
}

fn render_searchable_message(json: &str) -> String {
    let Ok(msg) = serde_json::from_str::<Message>(json) else {
        return json.to_string();
    };
    let mut parts = Vec::new();
    if let Some(c) = msg.content
        && !c.is_empty()
    {
        parts.push(c);
    }
    if let Some(calls) = msg.tool_calls {
        for call in calls {
            parts.push(format!(
                "{}({}) [id={}]",
                call.function.name, call.function.arguments, call.id
            ));
        }
    }
    if let Some(id) = msg.tool_call_id {
        parts.push(format!("[tool_call_id={id}]"));
    }
    if let Some(r) = msg.reasoning_content
        && !r.is_empty()
    {
        parts.push(r);
    }
    parts.join("\n")
}

fn render_verbatim_message(json: &str) -> (String, Option<String>) {
    let Ok(msg) = serde_json::from_str::<Message>(json) else {
        return (json.to_string(), None);
    };
    let tool_call_id = msg.tool_call_id.clone();
    let mut body = msg.content.unwrap_or_default();
    if let Some(calls) = msg.tool_calls
        && !calls.is_empty()
    {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        for call in calls {
            body.push_str(&format!(
                "[tool_call id={} name={}] {}\n",
                call.id, call.function.name, call.function.arguments
            ));
        }
    }
    (body, tool_call_id)
}

fn make_search_snippet(text: &str, needle_lower: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let chars: Vec<char> = flat.chars().collect();
    if chars.len() <= 180 {
        return flat;
    }
    let flat_lower = flat.to_lowercase();
    let char_pos = flat_lower
        .find(needle_lower)
        .map(|byte_idx| flat_lower[..byte_idx].chars().count())
        .unwrap_or(0);
    let start = char_pos.saturating_sub(60);
    let end = (start + 180).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push_str("...");
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push_str("...");
    }
    out
}

fn meta_from_row(row: &rusqlite::Row) -> rusqlite::Result<SessionMeta> {
    let status: String = row.get("status")?;
    Ok(SessionMeta {
        id: row.get("id")?,
        task: row.get("task")?,
        model: row.get("model")?,
        profile: row.get("profile")?,
        status: SessionStatus::parse(&status),
        created: row.get("created")?,
        updated: row.get("updated")?,
        last_step: row.get("last_step")?,
    })
}

fn insert_session(
    conn: &Connection,
    id: &str,
    task: &str,
    model: &str,
    profile: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO sessions (id, task, model, profile, status, created, updated, last_step)
         VALUES (?1, ?2, ?3, ?4, 'running', ?5, ?5, 0)",
        params![id, task, model, profile, now_rfc3339()],
    )?;
    Ok(())
}

fn read_transcript(conn: &Connection, id: &str) -> rusqlite::Result<Vec<Message>> {
    let mut stmt =
        conn.prepare("SELECT json FROM messages WHERE session_id = ?1 ORDER BY seq ASC")?;
    let rows = stmt.query_map([id], |row| {
        let json: String = row.get(0)?;
        serde_json::from_str::<Message>(&json).map_err(to_sqlite_err)
    })?;
    rows.collect()
}

/// Additive, idempotent migrations for databases created by an earlier version.
/// New tables (e.g. `digests`) go in `SCHEMA` with `IF NOT EXISTS` (run on every
/// open); this seam is for future `ALTER TABLE ... ADD COLUMN` back-fills.
fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let mut columns = conn.prepare("PRAGMA table_info(mythos_chats)")?;
    let names = columns
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !names.iter().any(|name| name == "promoted") {
        conn.execute(
            "ALTER TABLE mythos_chats ADD COLUMN promoted INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }

    let mut spend_cols = conn.prepare("PRAGMA table_info(spend)")?;
    let spend_names = spend_cols
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !spend_names.iter().any(|name| name == "cache_read_tokens") {
        conn.execute(
            "ALTER TABLE spend ADD COLUMN cache_read_tokens INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS windows (
           session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
           window_num INTEGER NOT NULL,
           window_id  TEXT NOT NULL,
           start_seq  INTEGER NOT NULL,
           end_seq    INTEGER NOT NULL,
           created    TEXT NOT NULL,
           PRIMARY KEY (session_id, window_num)
         );
         CREATE TABLE IF NOT EXISTS session_notes (
           session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
           key        TEXT NOT NULL,
           content    TEXT NOT NULL,
           updated    TEXT NOT NULL,
           PRIMARY KEY (session_id, key)
         );",
    )?;
    Ok(())
}

/// Wrap a serde error as a rusqlite error so store methods have one error type.
fn to_sqlite_err(e: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(e))
}

/// Current UTC time as an RFC 3339 string (matches agent-bbs's ISO timestamps).
fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// The loop's persistence hook. The agent calls [`Recorder::on_message`] for
/// every message it appends (in order) and [`Recorder::on_checkpoint`] at the end
/// of each completed step. Methods take `&self` (interior mutability) so the loop
/// holds the recorder behind a shared reference without changing `run`'s shape.
pub trait Recorder: Send + Sync {
    fn on_message(&self, msg: &Message);
    /// Persist a settled message group. The default preserves the legacy hook;
    /// SQLite overrides it with one transaction.
    fn on_messages(&self, messages: &[Message]) {
        for message in messages {
            self.on_message(message);
        }
    }
    fn on_checkpoint(&self, step: usize);
    /// Called when the loop folds raw messages `0..=covers_through` into a digest.
    /// Default no-op (non-persisting sessions keep nothing).
    fn on_digest(&self, _covers_through: i64, _text: &str, _tokens: i64) {}
    /// Called when `ContextMode::Rotate` closes or opens a context window.
    fn on_window(&self, _window_num: i64, _window_id: &str, _start_seq: i64, _end_seq: i64) {}
}

/// The default recorder: persists nothing. Used by chat/one-shot runs and tests.
pub struct NullRecorder;

impl Recorder for NullRecorder {
    fn on_message(&self, _msg: &Message) {}
    fn on_checkpoint(&self, _step: usize) {}
}

/// Persists the live transcript to a [`Store`] as the loop runs. A write failure
/// is logged, never propagated — losing a checkpoint must not crash a hunt.
pub struct SqliteRecorder {
    store: Store,
    session_id: String,
    next_seq: AtomicI64,
}

impl SqliteRecorder {
    /// `start_seq` is the sequence number of the next message to write — i.e. the
    /// count of messages already persisted (0 for a brand-new session, the loaded
    /// transcript length when resuming).
    pub fn new(store: Store, session_id: impl Into<String>, start_seq: i64) -> Self {
        SqliteRecorder {
            store,
            session_id: session_id.into(),
            next_seq: AtomicI64::new(start_seq),
        }
    }
}

impl Recorder for SqliteRecorder {
    fn on_message(&self, msg: &Message) {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        if let Err(e) = self.store.append_message(&self.session_id, seq, msg) {
            tracing::error!(session = %self.session_id, seq, error = %e, "failed to persist message");
        }
    }
    fn on_messages(&self, messages: &[Message]) {
        if messages.is_empty() {
            return;
        }
        let len = messages.len() as i64;
        let seq = self.next_seq.fetch_add(len, Ordering::SeqCst);
        if let Err(e) = self.store.append_messages(&self.session_id, seq, messages) {
            tracing::error!(
                session = %self.session_id,
                seq,
                count = messages.len(),
                error = %e,
                "failed to persist settled message group"
            );
        }
    }
    fn on_checkpoint(&self, step: usize) {
        if let Err(e) = self.store.set_last_step(&self.session_id, step as i64) {
            tracing::error!(session = %self.session_id, step, error = %e, "failed to checkpoint");
        }
    }
    fn on_digest(&self, covers_through: i64, text: &str, tokens: i64) {
        if let Err(e) = self
            .store
            .add_digest(&self.session_id, covers_through, text, tokens)
        {
            tracing::error!(session = %self.session_id, covers_through, error = %e, "failed to persist digest");
        }
    }
    fn on_window(&self, window_num: i64, window_id: &str, start_seq: i64, end_seq: i64) {
        if let Err(e) =
            self.store
                .record_window(&self.session_id, window_num, window_id, start_seq, end_seq)
        {
            tracing::error!(
                session = %self.session_id,
                window_num,
                start_seq,
                end_seq,
                error = %e,
                "failed to persist context window"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{FunctionCall, ToolCall};

    fn tool_call(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        }
    }

    /// A realistic transcript: user → assistant(tool_calls) → tool → assistant.
    fn sample_transcript() -> Vec<Message> {
        vec![
            Message::user("list the files"),
            Message::assistant_tool_calls(
                None,
                vec![tool_call("c1", "shell", r#"{"command":"ls"}"#)],
            )
            .with_reasoning(Some("inspect the dir first".into())),
            Message::tool("c1", "a.rs b.rs"),
            Message::assistant("There are two files: a.rs and b.rs."),
        ]
    }

    #[test]
    fn messages_round_trip_including_tool_pairing() {
        let store = Store::open_memory().unwrap();
        store
            .create_session("s1", "list the files", "deepseek-flash", "deepseek")
            .unwrap();
        let transcript = sample_transcript();
        for (i, m) in transcript.iter().enumerate() {
            store.append_message("s1", i as i64, m).unwrap();
        }
        let loaded = store.load_messages("s1").unwrap();
        // Exact fidelity: an interrupted run reconstructs an identical Vec, so the
        // assistant tool_calls turn and its matching tool result still line up.
        assert_eq!(loaded, transcript);
        assert_eq!(loaded[1].tool_calls.as_ref().unwrap()[0].id, "c1");
        // Thinking-mode reasoning must survive the store (else resume 400s).
        assert_eq!(
            loaded[1].reasoning_content.as_deref(),
            Some("inspect the dir first")
        );
        assert_eq!(loaded[2].tool_call_id.as_deref(), Some("c1"));
    }

    #[test]
    fn load_meta_absent_is_none() {
        let store = Store::open_memory().unwrap();
        assert!(store.load_meta("nope").unwrap().is_none());
    }

    #[test]
    fn status_and_step_persist() {
        let store = Store::open_memory().unwrap();
        store.create_session("s1", "t", "m", "p").unwrap();
        let meta = store.load_meta("s1").unwrap().unwrap();
        assert_eq!(meta.status, SessionStatus::Running);
        assert_eq!(meta.last_step, 0);

        store.set_last_step("s1", 3).unwrap();
        store.set_status("s1", SessionStatus::MaxSteps).unwrap();
        let meta = store.load_meta("s1").unwrap().unwrap();
        assert_eq!(meta.last_step, 3);
        assert_eq!(meta.status, SessionStatus::MaxSteps);
    }

    #[test]
    fn promoting_legacy_mythos_chat_preserves_transcript_and_discards_checkpoint() {
        let store = Store::open_memory().unwrap();
        store.create_mythos_chat("legacy", "mythos-model").unwrap();
        let transcript = [Message::user("hello"), Message::assistant("world")];
        for (seq, message) in transcript.iter().enumerate() {
            store.append_message("legacy", seq as i64, message).unwrap();
        }
        store
            .lock()
            .execute(
                "UPDATE mythos_chats SET sdk_id = ?2, sdk_cost_usd = 1.25 WHERE session_id = ?1",
                params!["legacy", Uuid::new_v4().to_string()],
            )
            .unwrap();

        assert!(store.mythos_chat_needs_promotion("legacy").unwrap());
        assert!(store.promote_mythos_chat("legacy").unwrap());
        assert!(!store.mythos_chat_needs_promotion("legacy").unwrap());
        assert!(!store.promote_mythos_chat("legacy").unwrap());
        assert!(store.load_mythos_chat("legacy").unwrap().is_none());
        assert_eq!(store.load_messages("legacy").unwrap(), transcript);

        let state: (i64, Option<String>, Option<f64>) = store
            .lock()
            .query_row(
                "SELECT promoted, sdk_id, sdk_cost_usd FROM mythos_chats WHERE session_id = ?1",
                ["legacy"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(state, (1, None, None));
    }

    #[test]
    fn migration_marks_existing_mythos_chats_as_unpromoted() {
        let path = std::env::temp_dir().join(format!(
            "berserker-d4-migration-{}-{}.sqlite3",
            std::process::id(),
            Uuid::new_v4()
        ));
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY NOT NULL,
                    task TEXT NOT NULL,
                    model TEXT NOT NULL,
                    profile TEXT NOT NULL,
                    status TEXT NOT NULL DEFAULT 'running',
                    created TEXT NOT NULL,
                    updated TEXT NOT NULL,
                    last_step INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE mythos_chats (
                    session_id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                    revision INTEGER NOT NULL DEFAULT 0,
                    sdk_id TEXT,
                    sdk_cost_usd REAL
                 );
                 INSERT INTO sessions
                    (id, task, model, profile, status, created, updated, last_step)
                 VALUES ('legacy', 'chat', 'm', 'mythos', 'done', 'now', 'now', 1);
                 INSERT INTO mythos_chats (session_id) VALUES ('legacy');",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert!(store.mythos_chat_needs_promotion("legacy").unwrap());
        drop(store);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn list_orders_by_updated_desc() {
        let store = Store::open_memory().unwrap();
        store.create_session("a", "first", "m", "p").unwrap();
        store.create_session("b", "second", "m", "p").unwrap();
        // Touch `a` so it becomes the most-recently-updated.
        store.append_message("a", 0, &Message::user("hi")).unwrap();
        let ids: Vec<String> = store
            .list_sessions()
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn recorder_appends_from_start_seq_and_checkpoints() {
        let store = Store::open_memory().unwrap();
        store.create_session("s1", "t", "m", "p").unwrap();
        // Seed message already persisted at seq 0 (the initial user task).
        store
            .append_message("s1", 0, &Message::user("the task"))
            .unwrap();

        let rec = SqliteRecorder::new(store.clone(), "s1", 1);
        rec.on_message(&Message::assistant_tool_calls(
            None,
            vec![tool_call("c1", "shell", "{}")],
        ));
        rec.on_message(&Message::tool("c1", "output"));
        rec.on_checkpoint(1);
        rec.on_message(&Message::assistant("done"));
        rec.on_checkpoint(1); // idempotent re-checkpoint of the same step

        let loaded = store.load_messages("s1").unwrap();
        assert_eq!(loaded.len(), 4);
        assert_eq!(loaded[0].content.as_deref(), Some("the task"));
        assert_eq!(loaded[3].content.as_deref(), Some("done"));
        assert_eq!(store.message_count("s1").unwrap(), 4);
        assert_eq!(store.load_meta("s1").unwrap().unwrap().last_step, 1);
    }

    #[test]
    fn status_str_round_trips() {
        for s in [
            SessionStatus::Running,
            SessionStatus::Done,
            SessionStatus::MaxSteps,
            SessionStatus::AuthRequired,
        ] {
            assert_eq!(SessionStatus::parse(s.as_str()), s);
        }
        assert_eq!(SessionStatus::parse("garbage"), SessionStatus::Running);
    }

    #[test]
    fn digests_round_trip_and_latest_wins() {
        let store = Store::open_memory().unwrap();
        store.create_session("s1", "t", "m", "p").unwrap();
        assert!(store.latest_digest("s1").unwrap().is_none());
        store.add_digest("s1", 5, "summary A", 120).unwrap();
        store.add_digest("s1", 12, "summary B", 200).unwrap();
        let d = store.latest_digest("s1").unwrap().unwrap();
        assert_eq!(d.covers_through, 12);
        assert_eq!(d.text, "summary B");
        assert_eq!(d.tokens, 200);
        // Re-folding to the same point replaces rather than duplicating.
        store.add_digest("s1", 12, "summary B2", 210).unwrap();
        let d = store.latest_digest("s1").unwrap().unwrap();
        assert_eq!(d.text, "summary B2");
    }

    #[test]
    fn parked_items_record_list_and_resolve() {
        let store = Store::open_memory().unwrap();
        store.create_session("s1", "t", "m", "p").unwrap();
        store.create_session("s2", "t", "m", "p").unwrap();
        assert!(store.list_parked_open().unwrap().is_empty());

        store
            .add_parked(
                "p1",
                "s1",
                "submit the finding",
                "IDOR confirmed, needs a report",
            )
            .unwrap();
        store
            .add_parked("p2", "s1", "rotate VPN region", "target geo-blocks my IP")
            .unwrap();
        store
            .add_parked("p3", "s2", "notify the program", "")
            .unwrap();

        // Open list spans sessions; per-session list is scoped.
        assert_eq!(store.list_parked_open().unwrap().len(), 3);
        let s1 = store.list_parked_for_session("s1").unwrap();
        assert_eq!(s1.len(), 2);
        // Oldest-first for a session: p1 then p2.
        assert_eq!(s1[0].id, "p1");
        assert_eq!(s1[0].action, "submit the finding");
        assert_eq!(s1[1].id, "p2");

        // Resolving removes it from the open lists but keeps the row.
        store.resolve_parked("p1", ParkedStatus::Approved).unwrap();
        store.resolve_parked("p3", ParkedStatus::Dismissed).unwrap();
        assert_eq!(store.list_parked_open().unwrap().len(), 1);
        let s1_open = store.list_parked_for_session("s1").unwrap();
        assert_eq!(s1_open.len(), 1);
        assert_eq!(s1_open[0].id, "p2");
        assert!(store.list_parked_for_session("s2").unwrap().is_empty());
    }

    #[test]
    fn parked_status_round_trips_and_is_fail_safe() {
        for s in [
            ParkedStatus::Parked,
            ParkedStatus::Approved,
            ParkedStatus::Dismissed,
        ] {
            assert_eq!(ParkedStatus::parse(s.as_str()), s);
        }
        assert_eq!(ParkedStatus::parse("garbage"), ParkedStatus::Parked);
    }

    fn sample_schedule(id: &str, run_at: &str, status: ScheduleStatus) -> Schedule {
        Schedule {
            id: id.into(),
            kind: ScheduleKind::Once,
            spec: None,
            command: "hunt".into(),
            payload: "find an IDOR".into(),
            args: "{}".into(),
            run_at: run_at.into(),
            status,
            created: "2026-11-01T00:00:00Z".into(),
            last_run: None,
            last_session_id: None,
        }
    }

    #[test]
    fn schedules_round_trip_list_get_delete() {
        let store = Store::open_memory().unwrap();
        assert!(store.list_schedules().unwrap().is_empty());
        store
            .add_schedule(&sample_schedule(
                "a",
                "2026-11-01T10:00:00Z",
                ScheduleStatus::Pending,
            ))
            .unwrap();
        store
            .add_schedule(&sample_schedule(
                "b",
                "2026-11-01T20:00:00Z",
                ScheduleStatus::Pending,
            ))
            .unwrap();
        store
            .add_schedule(&sample_schedule(
                "c",
                "2026-11-01T09:00:00Z",
                ScheduleStatus::Done,
            ))
            .unwrap();

        // Listed soonest `run_at` first.
        let ids: Vec<String> = store
            .list_schedules()
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids, ["c", "a", "b"]);

        let a = store.get_schedule("a").unwrap().unwrap();
        assert_eq!(a.kind, ScheduleKind::Once);
        assert_eq!(a.command, "hunt");
        assert!(a.last_run.is_none());

        store.delete_schedule("a").unwrap();
        assert!(store.get_schedule("a").unwrap().is_none());
        assert_eq!(store.list_schedules().unwrap().len(), 2);
        // Deleting an unknown id is a no-op, not an error.
        store.delete_schedule("nope").unwrap();
    }

    #[test]
    fn list_due_filters_by_status_and_time() {
        let store = Store::open_memory().unwrap();
        store
            .add_schedule(&sample_schedule(
                "a",
                "2026-11-01T10:00:00Z",
                ScheduleStatus::Pending,
            ))
            .unwrap();
        store
            .add_schedule(&sample_schedule(
                "b",
                "2026-11-01T20:00:00Z",
                ScheduleStatus::Pending,
            ))
            .unwrap();
        store
            .add_schedule(&sample_schedule(
                "c",
                "2026-11-01T09:00:00Z",
                ScheduleStatus::Done,
            ))
            .unwrap();

        // Only `a`: pending AND run_at <= now. `b` is in the future; `c` is settled.
        let due: Vec<String> = store
            .list_due_schedules("2026-11-01T12:00:00Z")
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(due, ["a"]);

        // At a later `now`, the future job becomes due too (soonest first).
        let due_later: Vec<String> = store
            .list_due_schedules("2026-11-02T00:00:00Z")
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(due_later, ["a", "b"]);
    }

    #[test]
    fn mark_fired_once_settles_and_stamps() {
        let store = Store::open_memory().unwrap();
        store
            .add_schedule(&sample_schedule(
                "x",
                "2026-11-01T10:00:00Z",
                ScheduleStatus::Pending,
            ))
            .unwrap();

        store
            .set_schedule_status("x", ScheduleStatus::Running)
            .unwrap();
        assert_eq!(
            store.get_schedule("x").unwrap().unwrap().status,
            ScheduleStatus::Running
        );

        // One-shot fire: Done, stamp last_run + last_session_id, leave run_at (next = None).
        store
            .mark_schedule_fired(
                "x",
                "2026-11-01T12:00:00Z",
                Some("sess-1"),
                ScheduleStatus::Done,
                None,
            )
            .unwrap();
        let x = store.get_schedule("x").unwrap().unwrap();
        assert_eq!(x.status, ScheduleStatus::Done);
        assert_eq!(x.last_run.as_deref(), Some("2026-11-01T12:00:00Z"));
        assert_eq!(x.last_session_id.as_deref(), Some("sess-1"));
        assert_eq!(x.run_at, "2026-11-01T10:00:00Z"); // COALESCE(None) keeps it
        // A settled job is no longer due.
        assert!(
            store
                .list_due_schedules("2026-11-03T00:00:00Z")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn mark_fired_interval_rearms_to_next_run() {
        let store = Store::open_memory().unwrap();
        let mut s = sample_schedule("iv", "2026-11-01T10:00:00Z", ScheduleStatus::Pending);
        s.kind = ScheduleKind::Interval;
        s.spec = Some("3600".to_string());
        s.command = "loop".to_string();
        store.add_schedule(&s).unwrap();

        // Daemon re-arm after a fire: stamp last_run, advance run_at, stay Pending.
        store
            .mark_schedule_fired(
                "iv",
                "2026-11-01T10:00:05Z",
                Some("sess-iv"),
                ScheduleStatus::Pending,
                Some("2026-11-01T11:00:05Z"),
            )
            .unwrap();
        let g = store.get_schedule("iv").unwrap().unwrap();
        assert_eq!(g.status, ScheduleStatus::Pending); // still armed
        assert_eq!(g.run_at, "2026-11-01T11:00:05Z"); // advanced one interval
        assert_eq!(g.last_run.as_deref(), Some("2026-11-01T10:00:05Z"));
        assert_eq!(g.last_session_id.as_deref(), Some("sess-iv"));
        assert_eq!(g.kind, ScheduleKind::Interval); // kind/spec preserved
        assert_eq!(g.spec.as_deref(), Some("3600"));
        // It becomes due again at a later now (recurs, unlike a settled one-shot).
        assert_eq!(
            store
                .list_due_schedules("2026-11-01T12:00:00Z")
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn schedule_enums_round_trip_and_are_fail_safe() {
        for k in [
            ScheduleKind::Once,
            ScheduleKind::Interval,
            ScheduleKind::Cron,
        ] {
            assert_eq!(ScheduleKind::parse(k.as_str()), k);
        }
        assert_eq!(ScheduleKind::parse("garbage"), ScheduleKind::Once);

        for s in [
            ScheduleStatus::Pending,
            ScheduleStatus::Running,
            ScheduleStatus::Done,
            ScheduleStatus::Failed,
            ScheduleStatus::Canceled,
        ] {
            assert_eq!(ScheduleStatus::parse(s.as_str()), s);
        }
        // Unknown status is inert (never auto-fired), not Pending.
        assert_eq!(ScheduleStatus::parse("garbage"), ScheduleStatus::Canceled);
    }

    fn sample_finding(id: &str, session: &str) -> Finding {
        Finding {
            id: id.into(),
            session_id: session.into(),
            title: "IDOR on /api/invoices/{id}".into(),
            vuln_class: "idor".into(),
            severity: Severity::High,
            vrt_path: "Broken Access Control > IDOR".into(),
            priority: Priority::P2,
            status: FindingStatus::NotSubmitted,
            kind: FindingKind::Proven,
            impact: Impact {
                demonstrated_count: Some(3),
                denominator: Some(12_000),
                restraint: "stopped at 3 of my own test accounts".into(),
            },
            attacker_goal: "read another tenant's invoice".into(),
            evidence: Evidence {
                poc_path: "poc/idor_invoices.py".into(),
                recovered_value: "ACME-INV-2026-0007 total $4,210".into(),
                liveness: Some(Liveness {
                    md5: "d41d8cd98f00b204e9800998ecf8427e".into(),
                    bytes: 512,
                    when: "2026-10-25T12:00:00Z".into(),
                }),
            },
            discovery_credit: "berserker/deepseek-flash".into(),
            created: "2026-10-25T12:00:00Z".into(),
        }
    }

    #[test]
    fn findings_round_trip_list_and_scope() {
        let store = Store::open_memory().unwrap();
        store.create_session("s1", "t", "m", "p").unwrap();
        store.create_session("s2", "t", "m", "p").unwrap();
        assert!(store.list_findings("s1").unwrap().is_empty());

        let f1 = sample_finding("f1", "s1");
        store.add_finding(&f1).unwrap();
        let mut f2 = sample_finding("f2", "s1");
        f2.created = "2026-10-25T13:00:00Z".into();
        f2.kind = FindingKind::ChainElement;
        store.add_finding(&f2).unwrap();
        let mut f3 = sample_finding("f3", "s2");
        f3.created = "2026-10-25T14:00:00Z".into();
        store.add_finding(&f3).unwrap();

        // Exact nested round-trip (impact/evidence/liveness all survive).
        assert_eq!(store.get_finding("f1").unwrap().unwrap(), f1);
        assert!(store.get_finding("nope").unwrap().is_none());

        // Per-session, oldest-first (discovery order).
        let s1: Vec<String> = store
            .list_findings("s1")
            .unwrap()
            .into_iter()
            .map(|f| f.id)
            .collect();
        assert_eq!(s1, vec!["f1", "f2"]);

        // All sessions, newest-first.
        let all: Vec<String> = store
            .list_all_findings()
            .unwrap()
            .into_iter()
            .map(|f| f.id)
            .collect();
        assert_eq!(all, vec!["f3", "f2", "f1"]);
    }

    #[test]
    fn set_finding_status_updates_and_ignores_unknown() {
        let store = Store::open_memory().unwrap();
        store.create_session("s1", "t", "m", "p").unwrap();
        store.add_finding(&sample_finding("f1", "s1")).unwrap();
        store.set_finding_status("f1", FindingStatus::Paid).unwrap();
        assert_eq!(
            store.get_finding("f1").unwrap().unwrap().status,
            FindingStatus::Paid
        );
        // Unknown id: a no-op, never an error.
        store
            .set_finding_status("ghost", FindingStatus::Paid)
            .unwrap();
    }

    #[test]
    fn finding_enums_round_trip_and_are_fail_safe() {
        for p in [
            Priority::P1,
            Priority::P2,
            Priority::P3,
            Priority::P4,
            Priority::P5,
            Priority::Tbd,
        ] {
            assert_eq!(Priority::parse(p.as_str()), p);
        }
        assert_eq!(Priority::parse("garbage"), Priority::Tbd);
        assert_eq!(Priority::parse("p3"), Priority::P3); // case-insensitive

        for s in [
            FindingStatus::NotSubmitted,
            FindingStatus::Submitted,
            FindingStatus::Triaged,
            FindingStatus::Duplicate,
            FindingStatus::Invalid,
            FindingStatus::Accepted,
            FindingStatus::Paid,
            FindingStatus::Informational,
            FindingStatus::Unknown,
        ] {
            assert_eq!(FindingStatus::parse(s.as_str()), s);
        }
        assert_eq!(FindingStatus::parse("weird"), FindingStatus::Unknown);

        for k in [
            FindingKind::Proven,
            FindingKind::ChainElement,
            FindingKind::Killed,
        ] {
            assert_eq!(FindingKind::parse(k.as_str()), k);
        }
        assert_eq!(FindingKind::parse("weird"), FindingKind::ChainElement);

        for sev in [
            Severity::Critical,
            Severity::High,
            Severity::Medium,
            Severity::Low,
            Severity::Info,
            Severity::Unknown,
        ] {
            assert_eq!(Severity::parse(sev.as_str()), sev);
        }
        assert_eq!(Severity::parse("spicy"), Severity::Unknown);
        assert_eq!(Severity::parse("informational"), Severity::Info); // alias
        // Strength ordering + the significance threshold (Medium+).
        assert!(Severity::Critical.rank() > Severity::High.rank());
        assert!(Severity::High.rank() > Severity::Medium.rank());
        assert!(Severity::Medium.rank() > Severity::Low.rank());
        assert!(Severity::Medium.is_significant());
        assert!(!Severity::Low.is_significant());
        assert!(!Severity::Unknown.is_significant());
    }

    #[test]
    fn finding_status_rank_orders_by_advancement() {
        use FindingStatus::*;
        assert!(Paid.rank() > Accepted.rank());
        assert!(Accepted.rank() > Triaged.rank());
        assert!(Triaged.rank() > Submitted.rank());
        assert!(Submitted.rank() > NotSubmitted.rank());
        assert!(Submitted.rank() > Unknown.rank());
        assert!(Unknown.rank() >= NotSubmitted.rank());
    }

    #[test]
    fn finding_json_is_fail_safe_and_defaults_missing_fields() {
        // A stored blob with unknown enum values must not fail the whole record —
        // each enum falls back to its safe default.
        let unknown = r#"{"id":"f1","session_id":"s1","title":"t","vrt_path":"",
            "priority":"P9","status":"ancient","kind":"mystery","severity":"spicy",
            "impact":{"demonstrated_count":null,"denominator":null,"restraint":""},
            "attacker_goal":"","evidence":{"poc_path":"","recovered_value":"","liveness":null},
            "discovery_credit":"","created":"2026-10-25T12:00:00Z"}"#;
        let f: Finding = serde_json::from_str(unknown).unwrap();
        assert_eq!(f.priority, Priority::Tbd);
        assert_eq!(f.status, FindingStatus::Unknown);
        assert_eq!(f.kind, FindingKind::ChainElement);
        assert_eq!(f.severity, Severity::Unknown);

        // A minimal blob (only the required fields) fills the rest from defaults.
        let minimal =
            r#"{"id":"f2","session_id":"s1","title":"t","created":"2026-10-25T12:00:00Z"}"#;
        let f: Finding = serde_json::from_str(minimal).unwrap();
        assert_eq!(f.priority, Priority::Tbd);
        assert_eq!(f.kind, FindingKind::ChainElement);
        assert_eq!(f.status, FindingStatus::NotSubmitted); // Default, not Unknown
        assert_eq!(f.severity, Severity::Unknown);
        assert_eq!(f.vuln_class, "");
        assert!(f.evidence.liveness.is_none());
        assert!(f.impact.demonstrated_count.is_none());
    }

    #[test]
    fn prompt_versions_snapshot_dedup_and_history() {
        let store = Store::open_memory().unwrap();
        assert!(store.latest_prompt_version().unwrap().is_none());

        // First snapshot = v1.
        assert_eq!(store.snapshot_body("body one", None).unwrap(), Some(1));
        // Unchanged body does not create a new version.
        assert_eq!(store.snapshot_body("body one", None).unwrap(), None);
        // A changed body = v2, with a note.
        assert_eq!(
            store.snapshot_body("body two", Some("edit")).unwrap(),
            Some(2)
        );

        let latest = store.latest_prompt_version().unwrap().unwrap();
        assert_eq!(latest.version, 2);
        assert_eq!(latest.body, "body two");
        assert_eq!(latest.note.as_deref(), Some("edit"));

        // History is ordered and append-only; a "revert" is just a new version.
        store
            .snapshot_body("body one", Some("revert to v1"))
            .unwrap();
        let all = store.list_prompt_versions().unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].version, 1);
        assert_eq!(all[2].body, "body one");
        assert_eq!(
            store.get_prompt_version(1).unwrap().unwrap().body,
            "body one"
        );
        assert!(store.get_prompt_version(99).unwrap().is_none());
    }

    fn spend_row(created: &str, session: Option<&str>, profile: &str, cost: f64) -> SpendRow {
        SpendRow {
            created: created.into(),
            session_id: session.map(str::to_string),
            profile: profile.into(),
            model: "m".into(),
            prompt_tokens: 10,
            cache_read_tokens: 4,
            completion_tokens: 5,
            total_tokens: 15,
            cost_usd: cost,
        }
    }

    #[test]
    fn spend_ledger_sums_by_month_profile_and_session() {
        let store = Store::open_memory().unwrap();
        store
            .record_spend(&spend_row(
                "2026-11-02T10:00:00+00:00",
                Some("s1"),
                "mythos",
                1.5,
            ))
            .unwrap();
        store
            .record_spend(&spend_row(
                "2026-11-19T12:00:00+00:00",
                Some("s1"),
                "mythos",
                2.5,
            ))
            .unwrap();
        store
            .record_spend(&spend_row(
                "2026-11-20T12:00:00+00:00",
                Some("s2"),
                "mythos",
                3.0,
            ))
            .unwrap();
        store
            .record_spend(&spend_row("2026-11-21T12:00:00+00:00", None, "mythos", 0.5))
            .unwrap();
        store
            .record_spend(&spend_row(
                "2026-10-31T23:59:59+00:00",
                Some("s1"),
                "mythos",
                99.0,
            ))
            .unwrap();
        store
            .record_spend(&spend_row(
                "2026-11-22T12:00:00+00:00",
                Some("s3"),
                "deepseek",
                9.0,
            ))
            .unwrap();

        assert!((store.spend_month_total("mythos", "2026-11").unwrap() - 7.5).abs() < 1e-9);
        assert!((store.spend_month_total("mythos", "2026-10").unwrap() - 99.0).abs() < 1e-9);
        assert_eq!(store.spend_month_total("mythos", "2026-12").unwrap(), 0.0);

        let by_profile = store.spend_month_by_profile("2026-11").unwrap();
        assert_eq!(by_profile.len(), 2);
        assert_eq!(by_profile[0].0, "deepseek");
        assert_eq!(by_profile[0].2, 1);
        assert_eq!(by_profile[1].0, "mythos");
        assert!((by_profile[1].1 - 7.5).abs() < 1e-9);
        assert_eq!(by_profile[1].2, 4);

        let by_session = store.spend_month_by_session("2026-11").unwrap();
        assert_eq!(by_session[0], (Some("s3".into()), 9.0));
        assert_eq!(by_session[1], (Some("s1".into()), 4.0));
        assert_eq!(by_session[2], (Some("s2".into()), 3.0));
        assert!(
            by_session
                .iter()
                .any(|(s, c)| s.is_none() && (*c - 0.5).abs() < 1e-9)
        );

        let s1 = store.spend_rows(Some("s1"), Some("2026-11")).unwrap();
        assert_eq!(s1.len(), 2);
        assert!((s1.iter().map(|r| r.cost_usd).sum::<f64>() - 4.0).abs() < 1e-9);
        assert_eq!(store.spend_rows(None, Some("2026-11")).unwrap().len(), 5);
    }

    #[test]
    fn session_status_roundtrips_the_new_stop_reasons() {
        for status in [
            SessionStatus::Running,
            SessionStatus::Done,
            SessionStatus::MaxSteps,
            SessionStatus::CostCap,
            SessionStatus::Refused,
            SessionStatus::AuthRequired,
        ] {
            assert_eq!(SessionStatus::parse(status.as_str()), status);
        }
        assert_eq!(SessionStatus::parse("garbage"), SessionStatus::Running);
    }

    #[test]
    fn windows_record_list_and_close_cleanly() {
        let store = Store::open_memory().unwrap();
        store.create_session("s1", "t", "m", "p").unwrap();
        assert!(store.latest_window("s1").unwrap().is_none());
        assert!(store.list_windows("s1").unwrap().is_empty());

        store.record_window("s1", 1, "w-one", 0, 9).unwrap();
        store.record_window("s1", 2, "w-two", 10, -1).unwrap();

        let all = store.list_windows("s1").unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].window_num, 1);
        assert_eq!(all[0].window_id, "w-one");
        assert_eq!(all[0].start_seq, 0);
        assert_eq!(all[0].end_seq, 9);
        assert_eq!(all[1].window_num, 2);
        assert_eq!(all[1].end_seq, -1);

        // Closing window 2 updates its end_seq in place.
        store.record_window("s1", 2, "w-two", 10, 24).unwrap();
        store.record_window("s1", 3, "w-three", 25, -1).unwrap();
        let latest = store.latest_window("s1").unwrap().unwrap();
        assert_eq!(latest.window_num, 3);
        assert_eq!(latest.window_id, "w-three");
        assert_eq!(latest.start_seq, 25);
        assert_eq!(store.list_windows("s1").unwrap()[1].end_seq, 24);
    }
}
