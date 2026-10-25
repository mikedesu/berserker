//! `park` — hand an operator-only action back to the operator (autonomy modes).
//!
//! The Phase-5 outward-action seam. During an unattended `hunt`/`loop` there is no
//! human to approve an irreversible or outward step — submitting/reporting a
//! finding, notifying or messaging anyone, changing VPN/network region, or acting
//! where authorization is genuinely ambiguous. Rather than let the agent do such a
//! thing autonomously (it must not) or stop the whole run on the first one (it
//! should keep hunting), `park` **records** the action for the operator and returns
//! a result that tells the agent to pivot and carry on. The operator reviews parked
//! items with `berserker parked` and settles them on `resume`.
//!
//! This tool never performs the action — it only writes a row to the `parked`
//! table (keyed by the session), so it is a pure handoff. It is registered **only**
//! in the autonomy modes (`hunt`/`loop`); interactive `run`/`resume` has the
//! operator present and uses the normal approval seam instead.

use async_trait::async_trait;
use serde::Deserialize;
use uuid::Uuid;

use super::{Tool, ToolCtx, ToolError};
use crate::session::Store;

/// Records parked items against one session.
pub struct ParkTool {
    store: Store,
    session_id: String,
}

#[derive(Deserialize)]
struct ParkArgs {
    action: String,
    #[serde(default)]
    reason: Option<String>,
}

impl ParkTool {
    pub fn new(store: Store, session_id: impl Into<String>) -> Self {
        ParkTool {
            store,
            session_id: session_id.into(),
        }
    }
}

#[async_trait]
impl Tool for ParkTool {
    fn name(&self) -> &str {
        "park"
    }
    fn description(&self) -> &str {
        "Record an action that ONLY THE OPERATOR may take, so they can decide on it \
         later — for example submitting or reporting a finding, notifying/messaging/\
         contacting anyone, changing VPN or network region, or acting where your \
         authorization is genuinely ambiguous. This does NOT perform the action; it \
         hands it to the operator. Use it only as a genuine last resort when you \
         cannot continue your in-scope work without the operator — never to avoid \
         doing in-scope work, and never while you still have leads to pursue. After \
         calling it, pivot to other in-scope work and keep going; it does not stop \
         the run. Report before you notify."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "description": "A short label of the operator-only action, e.g. 'submit the IDOR finding'."},
                "reason": {"type": "string", "description": "Why it needs the operator, plus any detail they will need to decide (evidence, target, where)."}
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }
    async fn execute(&self, args: serde_json::Value, _ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: ParkArgs =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let action = args.action.trim();
        if action.is_empty() {
            return Err(ToolError::BadArgs("`action` must not be empty".into()));
        }
        let detail = args.reason.as_deref().unwrap_or("").trim();
        let id = Uuid::new_v4().to_string();
        self.store
            .add_parked(&id, &self.session_id, action, detail)
            .map_err(|e| ToolError::Exec(format!("recording the parked action: {e}")))?;
        Ok(format!(
            "Parked for the operator: \"{action}\". Recorded — the operator will \
             review it on resume. Do NOT attempt this action yourself. Pivot to \
             other in-scope work and continue the hunt."
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{ParkedStatus, Store};
    use std::time::Duration;

    fn ctx() -> ToolCtx {
        ToolCtx {
            workdir: std::env::temp_dir(),
            shell: "zsh".into(),
            default_timeout: Duration::from_secs(5),
        }
    }

    fn store_with_session(id: &str) -> Store {
        let store = Store::open_memory().unwrap();
        store.create_session(id, "goal", "m", "p").unwrap();
        store
    }

    #[tokio::test]
    async fn park_records_an_item_and_tells_the_agent_to_pivot() {
        let store = store_with_session("s1");
        let tool = ParkTool::new(store.clone(), "s1");
        let out = tool
            .execute(
                serde_json::json!({
                    "action": "submit the IDOR finding",
                    "reason": "reproduced at /api/invoices/{id}; needs a report"
                }),
                &ctx(),
            )
            .await
            .unwrap();
        // The result steers the agent to keep working, not to stop.
        assert!(out.contains("Pivot"), "{out}");
        assert!(out.contains("Do NOT attempt"), "{out}");

        let open = store.list_parked_open().unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].session_id, "s1");
        assert_eq!(open[0].action, "submit the IDOR finding");
        assert_eq!(open[0].status, ParkedStatus::Parked);
        assert!(open[0].detail.contains("/api/invoices"));
    }

    #[tokio::test]
    async fn park_without_a_reason_is_allowed() {
        let store = store_with_session("s1");
        let tool = ParkTool::new(store.clone(), "s1");
        tool.execute(serde_json::json!({"action": "notify the program"}), &ctx())
            .await
            .unwrap();
        let open = store.list_parked_open().unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].detail, "");
    }

    #[tokio::test]
    async fn empty_action_is_bad_args() {
        let store = store_with_session("s1");
        let tool = ParkTool::new(store, "s1");
        let err = tool
            .execute(serde_json::json!({"action": "   "}), &ctx())
            .await;
        assert!(matches!(err, Err(ToolError::BadArgs(_))));
    }
}
