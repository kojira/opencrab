//! D-1151: the work subtask continues a main turn from its hand-off.
//!
//! It is the same action loop ([`SkillEngine::run_loop`]) started from the turn's in-memory
//! request view instead of a fresh system + user message. It runs the handed-off tool calls,
//! feeds their results back, and keeps looping until the LLM gives its final answer. It never
//! reads the main session again; only its steer inbound ([`SkillEngine::set_live_inbound`]) adds
//! to its view.

use anyhow::Result;
use opencrab_llm_types::{Message, Role};

use super::{
    run::RunState, run_helpers::InitialTurn, turn_budget::message_plain_text, SkillEngine,
};
use crate::context_budget::{TokenLedger, TurnGovernor};
use crate::engine::types::{EngineResult, WorkHandoff};

impl SkillEngine {
    /// Continues `handoff` as a work subtask. `note` is shown to the LLM right after the
    /// handed-off tool results (it tells the LLM it now works in the background).
    pub async fn run_continuation(&self, handoff: WorkHandoff, note: &str) -> Result<EngineResult> {
        let WorkHandoff {
            messages,
            pending,
            model,
            system_cache_segments,
            conversation_waters,
        } = handoff;
        let mut ledger = TokenLedger::new();
        for (index, message) in messages.iter().enumerate() {
            let key = match (index, &message.role) {
                (0, Role::System) => "system".to_string(),
                (1, Role::User) => "user".to_string(),
                _ => format!("handoff:{index}"),
            };
            ledger.record(key, &message_plain_text(message));
        }
        let governor = conversation_waters.map(|(high, low)| {
            let mut gov = TurnGovernor::new(high, low);
            gov.inspect_turn_start(ledger.total());
            gov
        });
        let mut st = RunState::new(
            InitialTurn {
                messages,
                ledger,
                governor,
            },
            system_cache_segments,
            Vec::new(),
        );
        st.continued = true;
        // The handed-off calls are this run's first tool calls (the sub-session records them).
        if !self.on_tool_call.is_empty() {
            let calls_json = serde_json::to_string(&pending).unwrap_or_default();
            for cb in &self.on_tool_call {
                cb(String::new(), calls_json.clone());
            }
        }
        self.run_tools(&mut st, &pending).await?;
        st.messages.push(Message {
            role: Role::User,
            content: Some(opencrab_llm_types::MessageContent::Text(note.to_string())),
            name: None,
            function_call: None,
            tool_calls: None,
            tool_call_id: None,
        });
        st.ledger.record("work_note", note);
        self.run_loop(st, &model).await
    }
}
