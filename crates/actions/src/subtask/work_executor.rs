//! D-1151: the executor of a work subtask.
//!
//! A work subtask is the agent itself continuing a main turn: it has exactly the turn's own
//! executor (same tools, utterance tools included, same caller, environment and gateway). An
//! utterance it makes goes through the same delivery and recording path as a main-turn
//! utterance, so it lands as one speech row in the main session.
//!
//! The only difference: its tool events carry the work subtask's run key (its sub-session, one
//! level deeper), so an observer can tell them from the main turn's.

use std::collections::HashSet;
use std::sync::Arc;

use opencrab_core::{ActionExecutor, ActionResult, ExecutorRun, FunctionDefinition};

pub struct WorkExecutor {
    inner: Arc<dyn ActionExecutor>,
    sub_session_id: String,
    depth: u32,
}

impl WorkExecutor {
    pub fn new(inner: Arc<dyn ActionExecutor>, sub_session_id: &str, depth: u32) -> Self {
        Self {
            inner,
            sub_session_id: sub_session_id.to_string(),
            depth,
        }
    }
}

#[async_trait::async_trait]
impl ActionExecutor for WorkExecutor {
    async fn execute(&self, name: &str, args: &serde_json::Value) -> ActionResult {
        self.execute_with_id(name, args, "").await
    }

    async fn execute_with_id(
        &self,
        name: &str,
        args: &serde_json::Value,
        tool_call_id: &str,
    ) -> ActionResult {
        let run = ExecutorRun {
            session_id: &self.sub_session_id,
            depth: self.depth,
        };
        self.inner
            .execute_in_run(run, name, args, tool_call_id)
            .await
    }

    fn list_tools(&self) -> Vec<FunctionDefinition> {
        self.inner.list_tools()
    }

    fn inline_tool_names(&self) -> HashSet<String> {
        self.inner.inline_tool_names()
    }

    fn utterance_tool_names(&self) -> HashSet<String> {
        self.inner.utterance_tool_names()
    }

    fn main_turn_tool_names(&self) -> HashSet<String> {
        self.inner.main_turn_tool_names()
    }

    fn rejects_before_run(&self, name: &str) -> bool {
        self.inner.rejects_before_run(name)
    }
}
