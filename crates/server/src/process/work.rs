//! D-1151: the work subtask runner.
//!
//! A main turn hands the rest of its work to one background work subtask
//! (`opencrab_actions::SubtaskToolDispatcher`). This module runs it: the same `SkillEngine`
//! action loop, continued from the turn's in-memory request view, with the turn's executor (its
//! caller, tools, environment and gateway). It records its tool calls, results and
//! intermediate steps only in its own sub-session, reads steer from there, and never reads the
//! main session again.

use std::sync::Arc;

use super::*;

/// Everything of the turn a work subtask keeps (moved into the runner closure).
pub(super) struct WorkContext {
    pub state: AppState,
    pub agent_id: String,
    pub agent_name: String,
    /// The turn's executor. The work subtask runs its tools through it.
    pub executor: Arc<dyn opencrab_core::ActionExecutor>,
    pub depth: u32,
    pub reasoning_effort: Option<String>,
    pub web_search: bool,
    pub max_output_tokens: Option<u32>,
    pub workspace_root: std::path::PathBuf,
    pub last_metrics_id: Arc<std::sync::Mutex<Option<String>>>,
    pub di_op_names: std::collections::HashSet<String>,
}

/// The runner the turn's dispatcher uses to start work subtasks.
pub(super) fn work_runner(ctx: WorkContext) -> opencrab_actions::WorkRunner {
    let ctx = Arc::new(ctx);
    Arc::new(move |run: opencrab_actions::WorkRun| {
        let ctx = Arc::clone(&ctx);
        Box::pin(async move { run_work(&ctx, run).await })
    })
}

async fn run_work(
    ctx: &WorkContext,
    run: opencrab_actions::WorkRun,
) -> anyhow::Result<opencrab_core::EngineResult> {
    let sub_session = run.sub_session_id.as_str();
    let metrics_ctx = MetricsContext {
        db: ctx.state.db.clone(),
        agent_id: ctx.agent_id.clone(),
        session_id: Some(sub_session.to_string()),
        last_metrics_id: ctx.last_metrics_id.clone(),
        current_purpose: Arc::new(std::sync::Mutex::new("subtask".to_string())),
    };
    let llm_client = LlmRouterAdapter::new(ctx.state.llm_router.clone())
        .with_metrics(metrics_ctx)
        .with_agent_id(&ctx.agent_id);
    let executor =
        opencrab_actions::WorkExecutor::new(ctx.executor.clone(), sub_session, ctx.depth + 1);
    // A work subtask is not bounded by the main turn's iteration cap; its timeout bounds it.
    let mut engine =
        opencrab_core::SkillEngine::new(Box::new(llm_client), Box::new(executor), usize::MAX);
    engine.set_assistant_history_name(ctx.agent_name.clone());
    if let Some(effort) = &ctx.reasoning_effort {
        engine.set_reasoning_effort(effort.clone());
    }
    if ctx.web_search {
        engine.set_web_search(true);
    }
    if let Some(max_out) = ctx.max_output_tokens {
        engine.set_max_output_tokens(max_out);
    }
    engine.set_tool_result_offload(sub_session.to_string(), Some(ctx.workspace_root.clone()));
    // #647: steer delivered to this subtask is read between its LLM steps.
    engine.set_live_inbound(Arc::new(SubtaskSteerInbound::new(
        ctx.state.db.clone(),
        sub_session,
    )));
    set_llm_log_callback(
        &mut engine,
        ctx.state.db.clone(),
        ctx.agent_id.clone(),
        sub_session.to_string(),
        None,
    );
    // Its tool calls and results are recorded only in its own sub-session.
    set_turn_log_callbacks(
        &mut engine,
        TurnLogWriter::direct(ctx.state.db.clone()),
        ctx.agent_id.clone(),
        sub_session.to_string(),
        ctx.workspace_root.clone(),
        ctx.di_op_names.clone(),
    );
    tracing::debug!(
        agent_id = %ctx.agent_id,
        subtask_id = %run.subtask_id,
        session_id = %sub_session,
        stage = "work",
        "work subtask: continuing the handed-off turn"
    );
    engine.run_continuation(run.handoff, &run.note).await
}
