//! The tool calls of one generation (D-1151).
//!
//! A main turn (a run with a [`crate::ToolDispatcher`]) never runs a tool itself. When a
//! generation contains any non-utterance call, the utterance calls run here (they are the main
//! conversation's speech) and the rest of the turn is handed to ONE background work subtask that
//! continues it ([`crate::ToolDispatcher::hand_off`]). The main turn then ends.
//!
//! A run without a dispatcher (a work subtask itself, or a run that has no completion path) runs
//! its tools in order and feeds the results back to the next LLM call.

use anyhow::Result;
use opencrab_llm_types::ToolCall;

use super::{
    run::RunState,
    turn_budget::{apply_turn_budget, seat_tool_result},
    turn_view, SkillEngine,
};
use crate::engine::types::{EngineResult, WorkHandoff};

impl SkillEngine {
    /// Handles the tool calls of one generation. `Some` ends the run with that result.
    pub(super) async fn handle_tool_calls(
        &self,
        st: &mut RunState,
        model: &str,
        tool_calls: Vec<ToolCall>,
        content: Option<String>,
        termination_requested: bool,
    ) -> Result<Option<EngineResult>> {
        self.stop_at_gated_tool(&tool_calls)?; // D-1085 §12: provisional gate
        let next_llm_call_needed = tool_calls.iter().any(|tc| {
            !self.is_utterance_tool(&tc.function.name) || !self.is_action_allowed(&tc.function.name)
        });

        // 純発話＋NO_REPLY: 発話を配送して、この generation で明示終了する。
        if !next_llm_call_needed && termination_requested {
            let mut successful_utterance = false;
            for tool_call in &tool_calls {
                st.total_tool_calls += 1;
                let tool_name = &tool_call.function.name;
                let args = tool_call.arguments_json();
                let result = self
                    .executor
                    .execute_with_id(tool_name, &args, &tool_call.id)
                    .await;
                if result.success {
                    successful_utterance = true;
                    if tool_name == "reply" {
                        st.last_posting_utterance_id = Some(tool_call.id.clone());
                    }
                }
            }
            let response = content.unwrap_or_default();
            if successful_utterance || !response.trim().is_empty() {
                st.silent_origins.resolve_visible();
            } else {
                st.silent_origins.resolve_silent();
            }
            return Ok(Some(st.finish(
                response,
                false,
                Some(crate::engine::ExplicitTermination::NoReply),
            )));
        }

        // 発話クラス（reply/reaction/repost）の tool_call は機械行を永続しない（本文は配送経路が
        // speech として残す）。
        let persisted: Vec<&ToolCall> = tool_calls
            .iter()
            .filter(|tc| !self.is_utterance_tool(&tc.function.name))
            .collect();
        // D-1151 / D-1085 §12: a provisional run never starts work (that would hand off before
        // the said is committed); it stops here and the normal turn hands off.
        if let (Some(_), Some((gate, _)), false) = (
            &self.tool_dispatcher,
            &self.promotion_gate,
            persisted.is_empty(),
        ) {
            gate.abort();
            return Err(crate::engine::StoppedAtGatedTool.into());
        }
        // 本文＋照会/道具クラスの生成本文は holding 発話として 1 件だけ配送・保存する。
        let mut holding_delivered = false;
        if !persisted.is_empty() {
            if let Some(body) = content.as_deref().filter(|body| !body.trim().is_empty()) {
                // D-1111: the delivered speech came first; then the tool calls.
                let view = (&mut st.messages, &mut st.ledger, &mut st.silent_origins);
                holding_delivered = self.deliver_speech("holding speech", body, view).await?;
            }
        }
        let utterance_text_follows = !termination_requested
            && !next_llm_call_needed
            && self.on_continuation_speech.is_some();
        let undelivered_text = (!holding_delivered && !utterance_text_follows)
            .then(|| content.clone())
            .flatten();
        turn_view::tool_calls(
            &mut st.messages,
            &mut st.ledger,
            undelivered_text.clone(),
            tool_calls.clone(),
        );
        apply_turn_budget(&mut st.governor, &mut st.ledger, &mut st.messages, 0)?;

        // D-1151: a main turn hands the rest of its work to one work subtask.
        if let (Some(dispatcher), false) = (&self.tool_dispatcher, persisted.is_empty()) {
            let utterances: Vec<ToolCall> = tool_calls
                .iter()
                .filter(|tc| self.is_utterance_tool(&tc.function.name))
                .cloned()
                .collect();
            self.run_tools(st, &utterances).await?;
            let pending: Vec<ToolCall> = persisted.into_iter().cloned().collect();
            st.total_tool_calls += pending.len();
            let outcome = dispatcher.hand_off(WorkHandoff {
                messages: st.messages.clone(),
                pending,
                model: model.to_string(),
                system_cache_segments: st.system_cache_segments.clone(),
                conversation_waters: self.conversation_high.zip(self.conversation_low),
            });
            tracing::debug!(
                subtask_id = %outcome.subtask_id,
                label = %outcome.label,
                "turn: work handed to a background work subtask; the main turn ends"
            );
            // A lane without a delivery hook delivers the generation's text as the final reply.
            let response = undelivered_text.unwrap_or_default();
            if !response.trim().is_empty() {
                st.silent_origins.resolve_visible();
            }
            return Ok(Some(st.finish(response, false, None)));
        }

        // Notify on_tool_call callbacks.
        if !persisted.is_empty() && !self.on_tool_call.is_empty() {
            let calls_json = serde_json::to_string(&persisted).unwrap_or_default();
            // 配送済み holding は本文を渡さない（配送側が保存済み・二重保存回避）。
            let assistant_content = if holding_delivered {
                String::new()
            } else {
                content.clone().unwrap_or_default()
            };
            for cb in &self.on_tool_call {
                cb(assistant_content.clone(), calls_json.clone());
            }
        }
        self.run_tools(st, &tool_calls).await?;

        // 発話クラスのみで明示終了されていない生成に本文もある場合、次イテレーション前に途中発話
        // として配送・保存する。
        if !termination_requested && !next_llm_call_needed {
            if let Some(ref c) = content {
                if !c.trim().is_empty() {
                    st.last_generation_had_continuation_speech = true;
                    let view = (&mut st.messages, &mut st.ledger, &mut st.silent_origins);
                    if !self.deliver_speech("continuation speech", c, view).await? {
                        st.last_undelivered_speech = Some(c.clone());
                        st.silent_origins.resolve_visible();
                    }
                }
            }
        }
        Ok(None)
    }

    /// Runs `calls` in order and seats each result in the run's view.
    pub(super) async fn run_tools(&self, st: &mut RunState, calls: &[ToolCall]) -> Result<()> {
        for tool_call in calls {
            st.total_tool_calls += 1;
            let tool_name = &tool_call.function.name;
            tracing::debug!(
                iteration = st.iterations,
                tool = %tool_name,
                id = %tool_call.id,
                stage = "tool_call",
                "turn: ツール実行 開始（入）"
            );

            if !self.is_action_allowed(tool_name) {
                let denied = Self::permission_denied(tool_name);
                let result_json = serde_json::to_string(&denied)
                    .unwrap_or_else(|_| r#"{"error": "Permission denied"}"#.to_string());
                turn_view::tool_result(
                    &mut st.messages,
                    &mut st.ledger,
                    &tool_call.id,
                    &result_json,
                );
                apply_turn_budget(&mut st.governor, &mut st.ledger, &mut st.messages, 0)?;
                for cb in &self.on_tool_result {
                    cb(
                        tool_call.id.clone(),
                        tool_name.clone(),
                        result_json.clone(),
                        true,
                    );
                }
                continue;
            }

            let args = tool_call.arguments_json();

            // 発話クラス: 配送するが、モデルへは領収書本文を返さず最小 ack だけを返す（機械行なし）。
            if self.is_utterance_tool(tool_name) {
                let result = self
                    .executor
                    .execute_with_id(tool_name, &args, &tool_call.id)
                    .await;
                if result.success {
                    st.silent_origins.resolve_visible();
                    if tool_name == "reply" {
                        st.last_posting_utterance_id = Some(tool_call.id.clone());
                    }
                }
                turn_view::tool_result(&mut st.messages, &mut st.ledger, &tool_call.id, "{}");
                apply_turn_budget(&mut st.governor, &mut st.ledger, &mut st.messages, 0)?;
                continue;
            }

            let result = self
                .executor
                .execute_with_id(tool_name, &args, &tool_call.id)
                .await;
            tracing::debug!(
                iteration = st.iterations,
                tool = %tool_name,
                id = %tool_call.id,
                success = result.success,
                stage = "tool_call",
                "turn: ツール実行 完了（出）"
            );
            let result_json = serde_json::to_string(&result)
                .unwrap_or_else(|_| r#"{"error": "Failed to serialize result"}"#.to_string());
            // #284: LLM へ返す前に上限を効かせる（同ターンのプロンプトと DB の本文を一致させる）。
            let result_json = seat_tool_result(
                &mut st.governor,
                &mut st.ledger,
                &mut st.messages,
                tool_name,
                &result_json,
                |remaining| {
                    self.cap_tool_result(tool_name, &tool_call.id, result_json.clone(), remaining)
                },
            )?;
            turn_view::tool_result(
                &mut st.messages,
                &mut st.ledger,
                &tool_call.id,
                &result_json,
            );
            apply_turn_budget(&mut st.governor, &mut st.ledger, &mut st.messages, 0)?;
            st.shown.collect(&result.images);
            for cb in &self.on_tool_result {
                cb(
                    tool_call.id.clone(),
                    tool_name.clone(),
                    result_json.clone(),
                    !result.success,
                );
            }
        }
        Ok(())
    }
}
