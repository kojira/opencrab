//! D-1159: the model, reasoning effort and starting context of a `spawn_subtask` run.
//!
//! The sub-session is a new conversation, so without this the subtask fell back to the agent's
//! own setting even when the parent conversation was switched to another model. Every value
//! follows the parent conversation unless the agent names one for the subtask.

use crate::AppState;

/// What the sub-run starts with.
pub(super) struct SubtaskChoice {
    /// The model the sub-run is pinned to.
    pub model: String,
    /// The reasoning effort written to the sub-session (`None` = the model's own default).
    pub reasoning_effort: Option<String>,
    /// The parent conversation as the sub-run's first input (`inherit_context`).
    pub inherited_context: Option<String>,
}

fn string_arg<'a>(args: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    args.get(name)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

/// Resolves the subtask's model and effort from `args` and the parent conversation, and builds
/// the inherited context when asked. `Err` is the message returned to the agent; nothing starts.
pub(super) async fn resolve(
    state: &AppState,
    agent_id: &str,
    parent_session_id: &str,
    args: &serde_json::Value,
) -> Result<SubtaskChoice, String> {
    let model = match string_arg(args, "model") {
        Some(requested) => {
            let catalog = crate::api::llm::available_models(state).await;
            let canonical = opencrab_actions::resolve_exact_model(&catalog.models, requested)
                .map_err(|e| {
                    let why = match e {
                        opencrab_actions::ModelResolutionError::Ambiguous => {
                            "1つに決まらない"
                        }
                        _ => "選べるモデルの一覧にない",
                    };
                    format!(
                        "spawn_subtask: model '{requested}' は{why}ため起動しませんでした。選べるモデル: {}",
                        catalog.models.join(", ")
                    )
                })?;
            let conn = state
                .db
                .lock()
                .map_err(|_| "spawn_subtask: db lock failed")?;
            crate::process::check_agent_model_change(&conn, None, Some(&canonical), true)
                .map_err(|e| format!("spawn_subtask: model '{canonical}' は使えません: {e}"))?;
            canonical
        }
        None => {
            let conn = state
                .db
                .lock()
                .map_err(|_| "spawn_subtask: db lock failed")?;
            parent_model(&conn, agent_id, parent_session_id, &state.default_model())
                .map_err(|e| format!("spawn_subtask: 親の会話のモデルを読めません: {e}"))?
        }
    };

    let reasoning_effort = match string_arg(args, "reasoning_effort") {
        Some(effort) => Some(effort.to_string()),
        None => {
            let conn = state
                .db
                .lock()
                .map_err(|_| "spawn_subtask: db lock failed")?;
            opencrab_db::queries::effective_reasoning_effort_for_session(
                &conn,
                agent_id,
                parent_session_id,
                opencrab_db::queries::SessionEffortSlot::Default,
            )
            .map_err(|e| format!("spawn_subtask: 親の会話の思考の強さを読めません: {e}"))?
            .0
        }
    };

    let inherit = args
        .get("inherit_context")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let inherited_context = if inherit {
        Some(parent_context(state, agent_id, parent_session_id, &model)?)
    } else {
        None
    };

    Ok(SubtaskChoice {
        model,
        reasoning_effort,
        inherited_context,
    })
}

/// The parent conversation's model: its `/model` override, else the agent's model. A parent
/// without a session row has no override (the same as an empty one).
fn parent_model(
    conn: &rusqlite::Connection,
    agent_id: &str,
    parent_session_id: &str,
    default_model: &str,
) -> anyhow::Result<String> {
    let has_session = opencrab_db::queries::get_session(conn, parent_session_id)?.is_some();
    if has_session {
        opencrab_db::queries::effective_model_for_session(
            conn,
            agent_id,
            parent_session_id,
            default_model,
        )
    } else {
        opencrab_db::queries::effective_model_for_agent(conn, agent_id, default_model)
    }
}

/// The parent conversation built the same way as a turn of it, within the sub-run model's
/// conversation budget.
fn parent_context(
    state: &AppState,
    agent_id: &str,
    parent_session_id: &str,
    model: &str,
) -> Result<String, String> {
    let conn = state
        .db
        .lock()
        .map_err(|_| "spawn_subtask: db lock failed")?;
    let functions_tokens = crate::process::core_functions_tokens()
        .map_err(|e| format!("spawn_subtask: 会話を引き継げません: {e}"))?;
    let env = crate::process::resolve_agent_request_envelope(crate::process::RequestEnvelopeArgs {
        conn: &conn,
        agent_id,
        session_id: parent_session_id,
        default_model: &state.default_model(),
        pinned_model: Some(model),
        policy: &state.context_budget_policy(),
        system_prompt: "",
        runtime_context_text: "",
        functions_tokens,
        entrypoint: "spawn_subtask_inherit_context",
    })
    .map_err(|e| format!("spawn_subtask: 会話を引き継げません: {e}"))?;
    crate::process::build_conversation_string_with_waters(
        &conn,
        parent_session_id,
        agent_id,
        env.conversation_high,
        env.conversation_low,
        crate::process::include_memory_index(&env),
    )
    .map_err(|e| format!("spawn_subtask: 会話を引き継げません: {e}"))
}

/// The sub-run's first input: the inherited conversation (if any), then the task.
pub(super) fn first_input(task: &str, inherited_context: Option<&str>) -> String {
    match inherited_context {
        Some(context) => format!(
            "{context}\n\n[サブタスクとして依頼された作業]\n上は親の会話です。これを踏まえて、次の作業をしてください。\n\n{task}"
        ),
        None => task.to_string(),
    }
}
