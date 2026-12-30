//! The tool system: a [`Tool`] trait (name + JSON-Schema parameters + async
//! `execute`), a [`ToolRegistry`] that dispatches by name and advertises the
//! tools to the model, and the per-run [`ToolCtx`] (workspace, shell, timeout)
//! handed to each execution.
//!
//! Tool output is deliberately unbounded here in Slice 1; central output
//! bounding (cap lines/bytes, spill overflow) lands in the agent loop in Slice 2
//! so every tool benefits from it uniformly.

pub mod bbs;
pub mod compact;
pub mod edit;
pub mod files;
pub mod grep;
pub mod history_notes;
pub mod http;
pub mod kiroku;
pub mod output;
pub mod park;
pub mod remember;
pub mod shell;
pub mod skill;
pub mod telegram;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::provider::ToolSpec;

/// Context handed to every tool execution.
#[derive(Debug, Clone)]
pub struct ToolCtx {
    /// The workspace root commands run in.
    pub workdir: PathBuf,
    /// The shell `shell` uses (operator's `$SHELL`, default zsh).
    pub shell: String,
    /// Default wall-clock timeout when a tool call does not set its own.
    pub default_timeout: Duration,
}

/// Privacy-safe execution metadata that a tool may return beside its model-facing
/// text. The agent uses this only for structured diagnostics; it never derives
/// metadata by parsing the tool's payload.
#[derive(Debug, Default, Clone, Copy)]
pub struct ToolOutputMeta {
    /// Effective wall-clock timeout for this invocation, when the tool has one.
    pub timeout: Option<Duration>,
    /// Process exit code, when the tool represents a completed process.
    pub exit_code: Option<i32>,
    /// Terminating signal, when the platform exposes one.
    pub signal: Option<i32>,
}

/// A tool's model-facing output plus optional structured execution metadata.
#[derive(Debug)]
pub struct ToolOutput {
    pub text: String,
    pub meta: ToolOutputMeta,
}

impl ToolOutput {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            meta: ToolOutputMeta::default(),
        }
    }
}

/// Why a tool failed. Fed back to the model as data (never fatal to the run);
/// the loop turns it into a tool-result message so the model can adapt.
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    BadArgs(String),
    #[error("{0}")]
    Exec(String),
    #[error("timed out after {elapsed:?} (limit {limit:?})")]
    Timeout {
        limit: Duration,
        elapsed: Duration,
        /// Captured stdout/stderr up to the deadline. This remains model-facing
        /// data and is never admitted to the diagnostic journal.
        partial_output: String,
    },
}

/// A callable tool. `execute` is async (tools do I/O); the trait is used behind
/// `Arc<dyn Tool>`, so it is boxed via `async_trait`.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Stable identifier the model calls by.
    fn name(&self) -> &str;
    /// One-line description shown to the model.
    fn description(&self) -> &str;
    /// JSON Schema for the arguments object.
    fn parameters(&self) -> serde_json::Value;
    /// Run the tool, returning text for the model (or a [`ToolError`]).
    async fn execute(&self, args: serde_json::Value, ctx: &ToolCtx) -> Result<String, ToolError>;
    /// Run the tool with optional structured metadata. Existing tools need not
    /// override this; process-backed tools can do so without changing their
    /// public model-facing result.
    async fn execute_detailed(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx,
    ) -> Result<ToolOutput, ToolError> {
        self.execute(args, ctx).await.map(ToolOutput::new)
    }
}

/// Registry of tools, dispatched by name. Preserves registration order so the
/// advertised tool list is stable.
#[derive(Default)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
    order: Vec<String>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.name().to_string();
        if self.tools.insert(name.clone(), tool).is_none() {
            self.order.push(name);
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// The tool definitions to advertise to the model, in registration order.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.order
            .iter()
            .filter_map(|name| self.tools.get(name))
            .map(|tool| ToolSpec::function(tool.name(), tool.description(), tool.parameters()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dummy(&'static str);
    #[async_trait]
    impl Tool for Dummy {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "dummy"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &ToolCtx,
        ) -> Result<String, ToolError> {
            Ok("ok".into())
        }
    }

    #[test]
    fn specs_follow_registration_order_and_dispatch_by_name() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(Dummy("shell")));
        reg.register(Arc::new(Dummy("grep")));
        let specs = reg.specs();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].function.name, "shell");
        assert_eq!(specs[1].function.name, "grep");
        assert!(reg.get("shell").is_some());
        assert!(reg.get("missing").is_none());
    }
}
