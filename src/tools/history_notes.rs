//! Session-scoped history retrieval (`history_*`) and persistent scratchpad
//! notes (`note_*`) tools (Slice C3).
//!
//! When `ContextMode::Rotate` (or `Summarize`) folds away earlier conversation
//! windows, all raw messages remain untouched in SQLite `sessions.db`. These
//! tools let the model inspect window boundaries, search and page verbatim
//! earlier messages, and maintain a structured key-value scratchpad across
//! context rotations while keeping strict per-session isolation.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolError, ToolRegistry};
use crate::session::{MAX_HISTORY_READ_CHARS, Store};

const DEFAULT_SEARCH_LIMIT: usize = 20;
const MAX_SEARCH_LIMIT: usize = 100;

/// Register the session history (`history_*`) and scratchpad (`note_*`) tools
/// for an active persisted session. Under `read_only`, `note_write` and
/// `note_append` are omitted.
pub fn register_history_notes_tools(
    registry: &mut ToolRegistry,
    store: Store,
    session_id: String,
    read_only: bool,
) {
    registry.register(Arc::new(HistoryListWindowsTool {
        store: store.clone(),
        session_id: session_id.clone(),
    }));
    registry.register(Arc::new(HistorySearchTool {
        store: store.clone(),
        session_id: session_id.clone(),
    }));
    registry.register(Arc::new(HistoryReadItemTool {
        store: store.clone(),
        session_id: session_id.clone(),
    }));
    registry.register(Arc::new(NoteListTool {
        store: store.clone(),
        session_id: session_id.clone(),
    }));
    registry.register(Arc::new(NoteReadTool {
        store: store.clone(),
        session_id: session_id.clone(),
    }));
    if !read_only {
        registry.register(Arc::new(NoteWriteTool {
            store: store.clone(),
            session_id: session_id.clone(),
        }));
        registry.register(Arc::new(NoteAppendTool {
            store: store.clone(),
            session_id: session_id.clone(),
        }));
    }
    registry.register(Arc::new(NoteSearchTool { store, session_id }));
}

pub struct HistoryListWindowsTool {
    store: Store,
    session_id: String,
}

#[async_trait]
impl Tool for HistoryListWindowsTool {
    fn name(&self) -> &str {
        "history_list_windows"
    }

    fn description(&self) -> &str {
        "List all context windows recorded for the current session (window number, \
         window UUID, message sequence range, and open/closed state)."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    async fn execute(&self, _args: Value, _ctx: &ToolCtx) -> Result<String, ToolError> {
        let windows = self
            .store
            .list_session_windows(&self.session_id)
            .map_err(|e| ToolError::Exec(format!("listing session windows: {e}")))?;
        let total_messages = self
            .store
            .message_count(&self.session_id)
            .map_err(|e| ToolError::Exec(format!("counting session messages: {e}")))?;
        if windows.is_empty() {
            return Ok(format!(
                "windows: 1 (active, unrotated) | messages: 0..{} ({total_messages} total)",
                total_messages.saturating_sub(1)
            ));
        }
        let mut lines = Vec::with_capacity(windows.len() + 1);
        lines.push(format!(
            "windows: {} | total_messages: {total_messages}",
            windows.len()
        ));
        for w in windows {
            let range = if w.end_seq < 0 {
                format!("{}..open (latest seq {})", w.start_seq, total_messages - 1)
            } else {
                format!("{}..={}", w.start_seq, w.end_seq)
            };
            lines.push(format!(
                "- window {} ({}): seq {}",
                w.window_num, w.window_id, range
            ));
        }
        Ok(lines.join("\n"))
    }
}

pub struct HistorySearchTool {
    store: Store,
    session_id: String,
}

#[derive(Deserialize)]
struct HistorySearchArgs {
    query: String,
    #[serde(default)]
    window_num: Option<i64>,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for HistorySearchTool {
    fn name(&self) -> &str {
        "history_search"
    }

    fn description(&self) -> &str {
        "Search earlier raw messages and tool outputs in this session (across all \
         rotated windows or one optional `window_num`). Returns matching `seq` IDs \
         and snippets for `history_read_item`."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Case-insensitive substring or space-separated terms to match."
                },
                "window_num": {
                    "type": "integer",
                    "description": "Optional 1-based window number filter."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum matches to return (default 20, max 100)."
                }
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: HistorySearchArgs =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let query = args.query.trim();
        if query.is_empty() {
            return Err(ToolError::BadArgs("`query` must not be empty".into()));
        }
        let limit = args
            .limit
            .unwrap_or(DEFAULT_SEARCH_LIMIT)
            .clamp(1, MAX_SEARCH_LIMIT);
        let hits = self
            .store
            .search_session_messages(&self.session_id, query, args.window_num, limit)
            .map_err(|e| ToolError::Exec(format!("searching session history: {e}")))?;
        if hits.is_empty() {
            return Ok(format!("0 matches for {:?}", query));
        }
        let mut lines = Vec::with_capacity(hits.len() + 1);
        lines.push(format!("{} match(es) for {:?}:", hits.len(), query));
        for h in hits {
            lines.push(format!(
                "- [seq={} window={} role={}] {}",
                h.seq, h.window_num, h.role, h.snippet
            ));
        }
        Ok(lines.join("\n"))
    }
}

pub struct HistoryReadItemTool {
    store: Store,
    session_id: String,
}

#[derive(Deserialize)]
struct HistoryReadArgs {
    seq: i64,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    max_chars: Option<usize>,
}

#[async_trait]
impl Tool for HistoryReadItemTool {
    fn name(&self) -> &str {
        "history_read_item"
    }

    fn description(&self) -> &str {
        "Read a persisted session message or tool output verbatim by `seq` with \
         character-level paging (`offset`, `max_chars` up to 12,000 chars per call)."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "seq": {
                    "type": "integer",
                    "description": "0-based message sequence number returned by `history_search`."
                },
                "offset": {
                    "type": "integer",
                    "description": "0-based character offset for paging (default 0)."
                },
                "max_chars": {
                    "type": "integer",
                    "description": "Maximum characters to return in this page (default/max 12,000)."
                }
            },
            "required": ["seq"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: HistoryReadArgs =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        if args.seq < 0 {
            return Err(ToolError::BadArgs("`seq` must be >= 0".into()));
        }
        let offset = args.offset.unwrap_or(0);
        let max_chars = args
            .max_chars
            .unwrap_or(MAX_HISTORY_READ_CHARS)
            .clamp(1, MAX_HISTORY_READ_CHARS);
        let Some(page) = self
            .store
            .read_session_message(&self.session_id, args.seq, offset, max_chars)
            .map_err(|e| ToolError::Exec(format!("reading session message {}: {e}", args.seq)))?
        else {
            return Err(ToolError::BadArgs(format!(
                "no message at seq={} in this session",
                args.seq
            )));
        };

        let next_str = match page.next_offset {
            Some(next) => format!("next_offset={next}"),
            None => "eof".to_string(),
        };
        let call_meta = match page.tool_call_id.as_deref() {
            Some(id) => format!(" tool_call_id={id}"),
            None => String::new(),
        };
        Ok(format!(
            "[seq={} window={} role={}{} chars={}..{} of {} ({})]\n{}",
            page.seq,
            page.window_num,
            page.role,
            call_meta,
            page.offset,
            page.offset + page.returned_chars,
            page.total_chars,
            next_str,
            page.content
        ))
    }
}

pub struct NoteListTool {
    store: Store,
    session_id: String,
}

#[derive(Deserialize)]
struct NoteListArgs {
    #[serde(default)]
    prefix: Option<String>,
}

#[async_trait]
impl Tool for NoteListTool {
    fn name(&self) -> &str {
        "note_list"
    }

    fn description(&self) -> &str {
        "List persistent scratchpad note keys in this session, optionally filtered by `prefix`."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prefix": {
                    "type": "string",
                    "description": "Optional key prefix filter."
                }
            },
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: NoteListArgs =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let notes = self
            .store
            .note_list(&self.session_id, args.prefix.as_deref())
            .map_err(|e| ToolError::Exec(format!("listing notes: {e}")))?;
        if notes.is_empty() {
            return Ok("(no notes)".to_string());
        }
        let mut lines = Vec::with_capacity(notes.len());
        for n in notes {
            lines.push(format!(
                "- {} ({} chars, updated {})",
                n.key,
                n.content.chars().count(),
                n.updated
            ));
        }
        Ok(lines.join("\n"))
    }
}

pub struct NoteReadTool {
    store: Store,
    session_id: String,
}

#[derive(Deserialize)]
struct NoteReadArgs {
    key: String,
}

#[async_trait]
impl Tool for NoteReadTool {
    fn name(&self) -> &str {
        "note_read"
    }

    fn description(&self) -> &str {
        "Read a session scratchpad note verbatim by `key`."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "key": {
                    "type": "string",
                    "description": "Scratchpad note key."
                }
            },
            "required": ["key"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: NoteReadArgs =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let key = validate_note_key(&args.key)?;
        match self
            .store
            .note_read(&self.session_id, key)
            .map_err(|e| ToolError::Exec(format!("reading note '{key}': {e}")))?
        {
            Some(note) => Ok(note.content),
            None => Err(ToolError::BadArgs(format!(
                "no note with key '{key}' in this session"
            ))),
        }
    }
}

pub struct NoteWriteTool {
    store: Store,
    session_id: String,
}

#[derive(Deserialize)]
struct NoteWriteArgs {
    key: String,
    content: String,
}

#[async_trait]
impl Tool for NoteWriteTool {
    fn name(&self) -> &str {
        "note_write"
    }

    fn description(&self) -> &str {
        "Create or overwrite a persistent session scratchpad note (`key` -> `content`) \
         that survives context-window rotations and compactions."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "key": {
                    "type": "string",
                    "description": "Scratchpad note key (e.g. 'endpoints', 'hypotheses', 'creds')."
                },
                "content": {
                    "type": "string",
                    "description": "Full text content to store under `key`."
                }
            },
            "required": ["key", "content"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: NoteWriteArgs =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let key = validate_note_key(&args.key)?;
        self.store
            .note_write(&self.session_id, key, &args.content)
            .map_err(|e| ToolError::Exec(format!("writing note '{key}': {e}")))?;
        Ok(format!(
            "Saved note '{key}' ({} chars).",
            args.content.chars().count()
        ))
    }
}

pub struct NoteAppendTool {
    store: Store,
    session_id: String,
}

#[async_trait]
impl Tool for NoteAppendTool {
    fn name(&self) -> &str {
        "note_append"
    }

    fn description(&self) -> &str {
        "Append text to a persistent session scratchpad note (creating it if absent)."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "key": {
                    "type": "string",
                    "description": "Scratchpad note key."
                },
                "content": {
                    "type": "string",
                    "description": "Text to append to `key`."
                }
            },
            "required": ["key", "content"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: NoteWriteArgs =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let key = validate_note_key(&args.key)?;
        let total_chars = self
            .store
            .note_append(&self.session_id, key, &args.content)
            .map_err(|e| ToolError::Exec(format!("appending note '{key}': {e}")))?;
        Ok(format!(
            "Appended to note '{key}' ({total_chars} chars total)."
        ))
    }
}

pub struct NoteSearchTool {
    store: Store,
    session_id: String,
}

#[derive(Deserialize)]
struct NoteSearchArgs {
    query: String,
}

#[async_trait]
impl Tool for NoteSearchTool {
    fn name(&self) -> &str {
        "note_search"
    }

    fn description(&self) -> &str {
        "Search persistent session scratchpad notes by case-insensitive substring or terms."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Case-insensitive query string."
                }
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: NoteSearchArgs =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let query = args.query.trim();
        if query.is_empty() {
            return Err(ToolError::BadArgs("`query` must not be empty".into()));
        }
        let hits = self
            .store
            .note_search(&self.session_id, query)
            .map_err(|e| ToolError::Exec(format!("searching notes: {e}")))?;
        if hits.is_empty() {
            return Ok(format!("0 note matches for {:?}", query));
        }
        let mut lines = Vec::with_capacity(hits.len() + 1);
        lines.push(format!("{} note match(es) for {:?}:", hits.len(), query));
        for n in hits {
            let preview: String = n
                .content
                .replace(['\r', '\n'], " ")
                .chars()
                .take(160)
                .collect();
            lines.push(format!("- {}: {}", n.key, preview));
        }
        Ok(lines.join("\n"))
    }
}

fn validate_note_key(raw: &str) -> Result<&str, ToolError> {
    let key = raw.trim();
    if key.is_empty() {
        return Err(ToolError::BadArgs("`key` must not be empty".into()));
    }
    if key.len() > 256 {
        return Err(ToolError::BadArgs("`key` must be <= 256 bytes".into()));
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Agent;
    use crate::authorize::AllowAll;
    use crate::context::ContextMode;
    use crate::provider::{
        EventStream, FunctionCall, Message, Provider, ProviderError, ToolCall, ToolChoice, ToolSpec,
    };
    use crate::session::{Recorder, SqliteRecorder};
    use std::time::Duration;

    struct IdleProvider;
    impl Provider for IdleProvider {
        async fn chat_stream(
            &self,
            _messages: &[Message],
            _tools: &[ToolSpec],
            _tool_choice: ToolChoice,
        ) -> Result<EventStream, ProviderError> {
            Ok(Box::pin(futures_util::stream::empty()))
        }
    }

    fn ctx() -> ToolCtx {
        ToolCtx {
            workdir: std::env::temp_dir(),
            shell: "zsh".into(),
            default_timeout: Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn e2e_note_survives_rotation_and_history_retrieves_window_1_tool_output() {
        let store = Store::open_memory().unwrap();
        store
            .create_session("sess-a", "hunt target", "son-of-anton-v8", "llama")
            .unwrap();

        let mut reg = ToolRegistry::new();
        register_history_notes_tools(&mut reg, store.clone(), "sess-a".into(), false);

        // 1. Write a scratchpad note in window 1.
        let write_tool = reg.get("note_write").unwrap();
        write_tool
            .execute(
                json!({
                    "key": "admin-token",
                    "content": "Bearer eyJ_WINDOW1_EXACT_VERBATIM_TOKEN"
                }),
                &ctx(),
            )
            .await
            .unwrap();

        // Record window-1 transcript with a distinctive tool output.
        let w1_messages = vec![
            Message::user("hunt target"),
            Message::assistant_tool_calls(
                None,
                vec![ToolCall {
                    id: "c1".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "http_fetch".into(),
                        arguments: r#"{"url":"http://127.0.0.1:9999/debug"}"#.into(),
                    },
                }],
            ),
            Message::tool("c1", "SECRET_HEADER=X-Internal-Oracle-778899\nstatus=200"),
        ];
        for (seq, msg) in w1_messages.iter().enumerate() {
            store.append_message("sess-a", seq as i64, msg).unwrap();
        }

        // 2. Rotate to window 2!
        let rec: Arc<dyn Recorder> = Arc::new(SqliteRecorder::new(
            store.clone(),
            "sess-a",
            w1_messages.len() as i64,
        ));
        let agent = Agent::new(IdleProvider, reg, Box::new(AllowAll), ctx())
            .with_context_mode(ContextMode::Rotate)
            .with_recorder(rec);
        let rep = agent.compact_now(&w1_messages).await;
        assert_eq!(rep.folded, 3);
        assert_eq!(agent.current_window_num(), 2);

        // Re-fetch tools in window 2.
        let mut reg2 = ToolRegistry::new();
        register_history_notes_tools(&mut reg2, store.clone(), "sess-a".into(), false);

        // 3. Read note back verbatim in window 2.
        let read_note = reg2
            .get("note_read")
            .unwrap()
            .execute(json!({"key": "admin-token"}), &ctx())
            .await
            .unwrap();
        assert_eq!(read_note, "Bearer eyJ_WINDOW1_EXACT_VERBATIM_TOKEN");

        // Verify history_list_windows sees closed window 1 and open window 2.
        let win_list = reg2
            .get("history_list_windows")
            .unwrap()
            .execute(json!({}), &ctx())
            .await
            .unwrap();
        assert!(win_list.contains("window 1"), "{win_list}");
        assert!(win_list.contains("window 2"), "{win_list}");

        // 4. Search window-1 tool output via history_search and read verbatim via history_read_item.
        let search_out = reg2
            .get("history_search")
            .unwrap()
            .execute(
                json!({"query": "X-Internal-Oracle-778899", "window_num": 1}),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(search_out.contains("seq=2"), "{search_out}");
        assert!(search_out.contains("window=1"), "{search_out}");

        let item_out = reg2
            .get("history_read_item")
            .unwrap()
            .execute(json!({"seq": 2}), &ctx())
            .await
            .unwrap();
        assert!(item_out.contains("SECRET_HEADER=X-Internal-Oracle-778899\nstatus=200"));
        assert!(item_out.contains("(eof)"));
    }

    #[tokio::test]
    async fn history_read_item_pages_multibyte_utf8_safely_and_caps_response_size() {
        let store = Store::open_memory().unwrap();
        store
            .create_session("sess-utf8", "utf8 paging", "m", "llama")
            .unwrap();

        // 15,000 multi-byte chars (exceeds 12,000-char single-call cap).
        let big: String = (0..5_000).map(|i| format!("🦀{:01}✨", i % 10)).collect();
        assert_eq!(big.chars().count(), 15_000);
        store
            .append_message("sess-utf8", 0, &Message::tool("c1", big.clone()))
            .unwrap();

        let read_tool = HistoryReadItemTool {
            store: store.clone(),
            session_id: "sess-utf8".into(),
        };

        // Request an oversize max_chars (50,000) -> must clamp cleanly without splitting UTF-8!
        let first_page = read_tool
            .execute(json!({"seq": 0, "offset": 0, "max_chars": 50_000}), &ctx())
            .await
            .unwrap();
        let (header1, body1) = first_page.split_once('\n').unwrap();
        assert!(body1.chars().count() <= MAX_HISTORY_READ_CHARS);
        assert!(header1.contains("next_offset="), "{header1}");

        // Walk pages using small odd max_chars=7 across 4-byte emojis and reconstruct exact string!
        let mut offset = 0usize;
        let mut reconstructed = String::new();
        while offset < big.chars().count() {
            let page = store
                .read_session_message("sess-utf8", 0, offset, 997)
                .unwrap()
                .unwrap();
            assert!(page.returned_chars <= 997);
            reconstructed.push_str(&page.content);
            match page.next_offset {
                Some(next) => {
                    assert_eq!(next, offset + page.returned_chars);
                    offset = next;
                }
                None => break,
            }
        }
        assert_eq!(reconstructed, big);
    }

    #[tokio::test]
    async fn cross_session_isolation_blocks_messages_and_notes_across_sessions() {
        let store = Store::open_memory().unwrap();
        store.create_session("session-a", "a", "m", "p").unwrap();
        store.create_session("session-b", "b", "m", "p").unwrap();

        store
            .append_message(
                "session-a",
                0,
                &Message::assistant("TOP_SECRET_SESSION_A_PAYLOAD"),
            )
            .unwrap();
        store
            .note_write("session-a", "vault", "SESSION_A_PRIVATE_NOTE")
            .unwrap();

        let mut reg_b = ToolRegistry::new();
        register_history_notes_tools(&mut reg_b, store.clone(), "session-b".into(), false);

        // Session B searching for Session A's payload sees 0 matches.
        let hist_search = reg_b
            .get("history_search")
            .unwrap()
            .execute(json!({"query": "TOP_SECRET_SESSION_A_PAYLOAD"}), &ctx())
            .await
            .unwrap();
        assert!(hist_search.starts_with("0 matches"), "{hist_search}");

        // Session B reading seq=0 fails because session B has no seq=0.
        let hist_read = reg_b
            .get("history_read_item")
            .unwrap()
            .execute(json!({"seq": 0}), &ctx())
            .await;
        assert!(hist_read.is_err());

        // Session B cannot list, read, or search Session A's notes.
        let note_list = reg_b
            .get("note_list")
            .unwrap()
            .execute(json!({}), &ctx())
            .await
            .unwrap();
        assert_eq!(note_list, "(no notes)");

        let note_search = reg_b
            .get("note_search")
            .unwrap()
            .execute(json!({"query": "PRIVATE_NOTE"}), &ctx())
            .await
            .unwrap();
        assert!(note_search.starts_with("0 note matches"));

        let note_read = reg_b
            .get("note_read")
            .unwrap()
            .execute(json!({"key": "vault"}), &ctx())
            .await;
        assert!(note_read.is_err());
    }

    #[test]
    fn read_only_omits_note_write_and_note_append() {
        let store = Store::open_memory().unwrap();
        store.create_session("s-ro", "ro", "m", "p").unwrap();

        let mut full = ToolRegistry::new();
        register_history_notes_tools(&mut full, store.clone(), "s-ro".into(), false);
        assert_eq!(full.specs().len(), 8);
        assert!(full.get("note_write").is_some());
        assert!(full.get("note_append").is_some());

        let mut ro = ToolRegistry::new();
        register_history_notes_tools(&mut ro, store, "s-ro".into(), true);
        assert_eq!(ro.specs().len(), 6);
        assert!(ro.get("history_list_windows").is_some());
        assert!(ro.get("history_search").is_some());
        assert!(ro.get("history_read_item").is_some());
        assert!(ro.get("note_list").is_some());
        assert!(ro.get("note_read").is_some());
        assert!(ro.get("note_search").is_some());
        assert!(ro.get("note_write").is_none());
        assert!(ro.get("note_append").is_none());
    }
}
