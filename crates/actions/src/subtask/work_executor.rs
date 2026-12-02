//! D-1151: the executor of a work subtask.
//!
//! A work subtask continues a main turn with that turn's own executor (same tools, caller,
//! environment and gateway). Two things differ, both here:
//! - it does not speak: utterance tools (reply / reaction / …) are hidden and refused, so all
//!   speech stays in the main session;
//! - its tool events carry the work subtask's run key (its sub-session, one level deeper), so an
//!   observer can tell them from the main turn's.

use std::collections::HashSet;
use std::sync::Arc;

use opencrab_core::{ActionExecutor, ActionResult, ExecutorRun, FunctionDefinition};

pub struct WorkExecutor {
    inner: Arc<dyn ActionExecutor>,
    utterance: HashSet<String>,
    sub_session_id: String,
    depth: u32,
}

impl WorkExecutor {
    pub fn new(inner: Arc<dyn ActionExecutor>, sub_session_id: &str, depth: u32) -> Self {
        let utterance = inner.utterance_tool_names();
        Self {
            inner,
            utterance,
            sub_session_id: sub_session_id.to_string(),
            depth,
        }
    }

    fn refused(name: &str) -> ActionResult {
        ActionResult {
            success: false,
            data: serde_json::Value::Null,
            error: Some(format!(
                "'{name}' is not available in a work subtask: the main conversation does the \
                 talking. End with your final answer instead."
            )),
            ..Default::default()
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
        if self.utterance.contains(name) {
            return Self::refused(name);
        }
        let run = ExecutorRun {
            session_id: &self.sub_session_id,
            depth: self.depth,
        };
        self.inner
            .execute_in_run(run, name, args, tool_call_id)
            .await
    }

    fn list_tools(&self) -> Vec<FunctionDefinition> {
        self.inner
            .list_tools()
            .into_iter()
            .filter(|tool| !self.utterance.contains(&tool.name))
            .collect()
    }

    fn rejects_before_run(&self, name: &str) -> bool {
        self.utterance.contains(name) || self.inner.rejects_before_run(name)
    }
}
