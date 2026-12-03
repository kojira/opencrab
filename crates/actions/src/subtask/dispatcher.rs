use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures::FutureExt;
use opencrab_core::{
    ActionExecutor, ActionResult, DispatchOutcome, EngineResult, FunctionDefinition, ToolCall,
    ToolDispatcher, WorkHandoff,
};

use super::settle::{settle_completed, SettleContext};
use super::sink::SubtaskCompletionSink;
use super::{
    CallerIdentity, SpawnedSubtask, SubtaskLifecycle, SubtaskRegistry,
    DEFAULT_DISPATCH_TIMEOUT_SECS,
};

/// `Arc<dyn ActionExecutor>` を `ActionExecutor` として使えるようにする薄い委譲ラッパ。
///
/// `SkillEngine::new` は `Box<dyn ActionExecutor>` を取るので、1 つの `Arc` を engine へ渡す
/// ときに使う。
pub struct SharedExecutor(pub Arc<dyn ActionExecutor>);

#[async_trait::async_trait]
impl ActionExecutor for SharedExecutor {
    async fn execute(&self, name: &str, args: &serde_json::Value) -> ActionResult {
        self.0.execute(name, args).await
    }
    async fn execute_with_id(
        &self,
        name: &str,
        args: &serde_json::Value,
        tool_call_id: &str,
    ) -> ActionResult {
        self.0.execute_with_id(name, args, tool_call_id).await
    }
    fn list_tools(&self) -> Vec<FunctionDefinition> {
        self.0.list_tools()
    }
    fn inline_tool_names(&self) -> HashSet<String> {
        self.0.inline_tool_names()
    }
    fn utterance_tool_names(&self) -> HashSet<String> {
        self.0.utterance_tool_names()
    }
    fn main_turn_tool_names(&self) -> HashSet<String> {
        self.0.main_turn_tool_names()
    }
    fn rejects_before_run(&self, name: &str) -> bool {
        self.0.rejects_before_run(name)
    }
}

/// ツールの属性で `dispatch == Inline` に分類される名前の既定集合（制御ツールと core inline）。
///
/// D-1151 以降、main ターンはどのツールも自分では実行しない（発話以外は全て work subtask へ
/// 渡る）ので、この分類は実行の分岐には使わない。ツール定義の属性（`GatewayActionDef.class`）と
/// core の分類（[`crate::bridge::CORE_INLINE_ACTIONS`] / [`crate::bridge::CORE_DISPATCHABLE_ACTIONS`]）
/// の整合を検査するために残す。
pub fn default_non_dispatch_tools() -> HashSet<String> {
    let mut set: HashSet<String> = [
        "spawn_subtask",
        "cancel_subtask",
        "report_progress",
        "steer_subtask",
        "describe_tools",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for name in crate::bridge::CORE_INLINE_ACTIONS
        .iter()
        .chain(crate::bridge::CORE_MAIN_TURN_ACTIONS)
    {
        set.insert((*name).to_string());
    }
    set
}

/// One work subtask to run (D-1151): the hand-off and where the run lives.
pub struct WorkRun {
    pub handoff: WorkHandoff,
    pub subtask_id: String,
    /// The subtask's own session (`subtask-<id>`). Its tool calls, results and intermediate
    /// steps are recorded only here; it receives steer here.
    pub sub_session_id: String,
    /// Shown to the LLM right after the handed-off tool results.
    pub note: String,
}

type WorkFuture = Pin<Box<dyn Future<Output = anyhow::Result<EngineResult>> + Send>>;

/// Runs a work subtask with the turn's agent, caller, tools and environment. The server
/// supplies it (`run_agent_response` continuing the hand-off), so the work runs the same
/// action loop as a turn.
pub type WorkRunner = Arc<dyn Fn(WorkRun) -> WorkFuture + Send + Sync>;

/// D-1151: the main turn hands the rest of its work to ONE background work subtask.
///
/// The subtask continues the turn's conversation (its in-memory request view and the pending
/// tool calls) with the turn's caller, runs the tools, feeds the results back to the LLM and
/// keeps looping until the LLM's final answer. The main turn returns at once and releases the
/// session; it never waits.
///
/// The main session gets exactly these rows from a work subtask, each one insert:
/// 1. at hand-off, a `subtask_spawned` marker (after the turn's own speech);
/// 2. at completion, one `subtask_completed` row carrying the subtask's final answer (offloaded
///    like any tool result when it exceeds the inline limit), or the cancel / timeout row.
///
/// Everything else the subtask does is recorded in its own sub-session. After the completion
/// row the sink starts one main-session turn ([`super::dispatch_settled`]) in which the agent
/// decides what to say.
///
/// 不変条件（既存の subtask と同じ）:
/// - **必ず決着する**: タイムアウト（`DEFAULT_DISPATCH_TIMEOUT_SECS`）は `timeout`、panic は
///   `error` として settle し、registry に死骸を残さない。
/// - **cancel と競合しない**: `SubtaskLifecycle` により停止と決着は排他。
/// - **insert-before-run**: registry へ載せ終えるまで走らせない。
pub struct SubtaskToolDispatcher {
    runner: WorkRunner,
    registry: SubtaskRegistry,
    db: opencrab_db::Db,
    /// 完了の配送口（gateway 別）。
    sink: Arc<dyn SubtaskCompletionSink>,
    agent_id: String,
    parent_session_id: String,
    /// 発話クラス（撃ちっぱなし）のツール名。main ターンに残るのはこれだけ。
    utterance: HashSet<String>,
    /// gateway 不透明な返信ルーティング token（#167）。
    reply_target: Option<String>,
    /// このターンの呼び出し元（#298）。work subtask はこの caller で走り、完了ターンもこの
    /// caller で始まる。
    caller: CallerIdentity,
    timeout: std::time::Duration,
    /// 上限超過の最終回答を退避するワークスペース root。`None` なら退避せず切り詰める。
    workspace_root: Option<std::path::PathBuf>,
    /// 親ターンの深さ（D-1087）。
    depth: u32,
    /// The origin of the said this work is for (recorded on the `subtask_spawned` row).
    origin: Option<String>,
}

impl SubtaskToolDispatcher {
    pub fn new(
        utterance: HashSet<String>,
        runner: WorkRunner,
        registry: SubtaskRegistry,
        db: opencrab_db::Db,
        sink: Arc<dyn SubtaskCompletionSink>,
        agent_id: impl Into<String>,
        parent_session_id: impl Into<String>,
    ) -> Self {
        Self {
            runner,
            registry,
            db,
            sink,
            agent_id: agent_id.into(),
            parent_session_id: parent_session_id.into(),
            utterance,
            reply_target: None,
            caller: CallerIdentity::Agent,
            timeout: std::time::Duration::from_secs(DEFAULT_DISPATCH_TIMEOUT_SECS),
            workspace_root: None,
            depth: 0,
            origin: None,
        }
    }

    /// The origin of the said the handed-off work is for (D-1151).
    pub fn with_origin(mut self, origin: Option<String>) -> Self {
        self.origin = origin;
        self
    }

    /// work subtask のタイムアウトを差し替える（既定 = `DEFAULT_DISPATCH_TIMEOUT_SECS`）。
    pub fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// 上限超過の最終回答の退避先（エージェントのワークスペース root）。
    pub fn with_workspace_root(mut self, root: Option<std::path::PathBuf>) -> Self {
        self.workspace_root = root;
        self
    }

    /// 返信ルーティング token（#167）。settle 時に `SubtaskSettled.reply_target` へ載る。
    pub fn with_reply_target(mut self, reply_target: Option<String>) -> Self {
        self.reply_target = reply_target;
        self
    }

    /// 親ターンの深さ（D-1087）。
    pub fn with_depth(mut self, depth: u32) -> Self {
        self.depth = depth;
        self
    }

    /// このターンの呼び出し元（#298）。
    pub fn with_caller(mut self, caller: CallerIdentity) -> Self {
        self.caller = caller;
        self
    }
}

/// `tool(主要引数)` 形式のラベル。args が object なら最初の値を 40 文字までプレビューする。
fn call_label(call: &ToolCall) -> String {
    let args = call.arguments_json();
    let preview = args
        .as_object()
        .and_then(|m| m.values().next())
        .map(|v| match v {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default();
    let preview: String = preview.chars().take(40).collect();
    if preview.is_empty() {
        format!("{}()", call.function.name)
    } else {
        format!("{}({preview})", call.function.name)
    }
}

/// 渡したツール呼び出しのラベル（`tool(arg), tool(arg)` を 120 文字で打ち切る）。
fn work_label(calls: &[ToolCall]) -> String {
    let joined = calls.iter().map(call_label).collect::<Vec<_>>().join(", ");
    let truncated: String = joined.chars().take(120).collect();
    if truncated.len() < joined.len() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

/// 渡したツール名（重複を除いた `", "` 区切り / #184）。
fn work_tool_names(calls: &[ToolCall]) -> String {
    let mut names: Vec<&str> = Vec::new();
    for c in calls {
        if !names.contains(&c.function.name.as_str()) {
            names.push(&c.function.name);
        }
    }
    names.join(", ")
}

/// What the work subtask's LLM is told once it takes over (D-1151).
pub fn work_note(subtask_id: &str) -> String {
    format!(
        "[work subtask {subtask_id}] You now continue this work in the background as a work \
         subtask, with the same caller and the same tools. You can still speak, reply and like \
         directly; those go out to the conversation as usual. Finish the work with the tools \
         you need. Your final answer (the text you end with, followed by NO_REPLY) is not sent \
         to anyone: it is what the main conversation receives as this subtask's completion. Put \
         the conclusion there, not the raw tool output."
    )
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// The work subtask's exit reason and the text the main session receives.
fn work_outcome(
    result: Result<std::thread::Result<anyhow::Result<EngineResult>>, tokio::time::error::Elapsed>,
    sub_session_id: &str,
    timeout: std::time::Duration,
) -> (&'static str, String) {
    match result {
        Ok(Ok(Ok(er))) => {
            let reason = if er.stopped_by_limit {
                "stopped_by_limit"
            } else {
                "completed"
            };
            let text = if er.response.trim().is_empty() {
                format!("(no final answer; the work is recorded in `{sub_session_id}`)")
            } else {
                er.response
            };
            (reason, text)
        }
        Ok(Ok(Err(e))) => ("error", format!("Error: {e:#}")),
        Ok(Err(panic)) => (
            "error",
            format!("work subtask panicked: {}", panic_message(&*panic)),
        ),
        Err(_) => (
            "timeout",
            format!(
                "The work subtask did not finish within {}s and was stopped. It is unfinished. \
                 What it did is recorded in the `{sub_session_id}` session.",
                timeout.as_secs()
            ),
        ),
    }
}

impl SubtaskToolDispatcher {
    /// The sub-session row and the main session's `subtask_spawned` marker (one insert each).
    fn record_start(&self, subtask_id: &str, sub_session_id: &str, label: &str) {
        let Ok(conn) = self.db.lock() else {
            tracing::error!(
                subtask_id,
                "work subtask: db lock failed; start not recorded"
            );
            return;
        };
        let session = opencrab_db::queries::SessionRow {
            id: sub_session_id.to_string(),
            mode: "subtask".to_string(),
            theme: format!("Subtask: {label}"),
            phase: "active".to_string(),
            turn_number: 0,
            status: "active".to_string(),
            participant_ids_json: serde_json::json!([&self.agent_id]).to_string(),
            facilitator_id: None,
            done_count: 0,
            max_turns: None,
            metadata_json: Some(
                serde_json::json!({
                    "parent_session_id": self.parent_session_id,
                    "depth": self.depth + 1,
                    "subtask_id": subtask_id,
                })
                .to_string(),
            ),
        };
        if let Err(e) = opencrab_db::queries::insert_session(&conn, &session) {
            tracing::error!(subtask_id, "work subtask: sub-session insert failed: {e}");
        }
        let spawned = opencrab_core::history::Event::System {
            content: serde_json::json!({
                "type": "subtask_spawned",
                "subtask_id": subtask_id,
                "session_id": sub_session_id,
                "label": label,
                "origin": self.origin,
                "spawned_at": chrono::Utc::now().to_rfc3339(),
            })
            .to_string(),
            speaker_id: None,
            metadata: None,
        };
        opencrab_core::history::record_best_effort(
            &conn,
            &self.agent_id,
            &self.parent_session_id,
            &spawned,
        );
    }
}

impl ToolDispatcher for SubtaskToolDispatcher {
    fn is_utterance(&self, tool_name: &str) -> bool {
        self.utterance.contains(tool_name)
    }

    fn hand_off(&self, handoff: WorkHandoff) -> DispatchOutcome {
        let subtask_id = uuid::Uuid::new_v4().to_string();
        let sub_session_id = format!("subtask-{subtask_id}");
        let label = work_label(&handoff.pending);
        let tool_names = work_tool_names(&handoff.pending);
        self.record_start(&subtask_id, &sub_session_id, &label);

        let runner = self.runner.clone();
        let registry = self.registry.clone();
        let db = self.db.clone();
        let sink = self.sink.clone();
        let agent_id = self.agent_id.clone();
        let parent_session_id = self.parent_session_id.clone();
        let timeout = self.timeout;
        let workspace_root = self.workspace_root.clone();
        let task_label = label.clone();
        let subtask_id_task = subtask_id.clone();
        let sub_session_id_task = sub_session_id.clone();
        let started_instant = std::time::Instant::now();
        let lifecycle = SubtaskLifecycle::new();
        let lifecycle_task = lifecycle.clone();
        let run = WorkRun {
            handoff,
            subtask_id: subtask_id.clone(),
            sub_session_id: sub_session_id.clone(),
            note: work_note(&subtask_id),
        };

        // 開始ゲート: registry へ insert し終えるまでタスク本体を走らせない。
        let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();

        let join = tokio::spawn(async move {
            let _ = start_rx.await;
            let work = std::panic::AssertUnwindSafe(runner(run)).catch_unwind();
            let result = tokio::time::timeout(timeout, work).await;
            let (exit_reason, result_text) = work_outcome(result, &sub_session_id_task, timeout);
            // The final answer is offloaded like any tool result when it exceeds the inline
            // limit (workspace tmp file + notice); the main session gets the notice.
            let result_text = opencrab_core::tool_result_log::sanitize_tool_result_for_log(
                "subtask_completed",
                &result_text,
                &parent_session_id,
                &subtask_id_task,
                workspace_root.as_deref(),
            );

            // D-1087: 終端を活動の観測者へ伝える（決着の記録より先）。
            sink.on_subtask_lifecycle(&crate::subtask::SubtaskLifecycleEvent {
                subtask_id: &subtask_id_task,
                sub_session_id: &sub_session_id_task,
                parent_session_id: &parent_session_id,
                agent_id: &agent_id,
                status: crate::subtask::SubtaskLifecycleStatus::from_exit_reason(exit_reason),
                label: &task_label,
                task: "",
                detail: None,
                duration_ms: Some(started_instant.elapsed().as_millis() as u64),
                result_text: Some(&result_text),
            });

            // DB 永続化 → registry 除去 → 完了ターン（sink）。
            settle_completed(
                &registry,
                &db,
                sink.as_ref(),
                SettleContext {
                    parent_session_id,
                    agent_id,
                    subtask_id: subtask_id_task,
                    sub_session_id: sub_session_id_task,
                    exit_reason: exit_reason.to_string(),
                    lifecycle: lifecycle_task,
                },
                &result_text,
            );
        });

        self.registry.insert(
            subtask_id.clone(),
            SpawnedSubtask {
                abort_handle: join.abort_handle(),
                session_id: sub_session_id.clone(),
                parent_session_id: self.parent_session_id.clone(),
                agent_id: self.agent_id.clone(),
                label: label.clone(),
                tool_name: tool_names,
                started_at: std::time::Instant::now(),
                reply_target: self.reply_target.clone(),
                // このターンの呼び出し元をそのまま引き継ぐ（#298）。
                caller: self.caller.clone(),
                lifecycle,
                // D-1151: the work subtask runs an LLM loop that reads steer between steps.
                steerable: true,
            },
        );
        self.sink
            .on_subtask_lifecycle(&crate::subtask::SubtaskLifecycleEvent {
                subtask_id: &subtask_id,
                sub_session_id: &sub_session_id,
                parent_session_id: &self.parent_session_id,
                agent_id: &self.agent_id,
                status: crate::subtask::SubtaskLifecycleStatus::Started,
                label: &label,
                task: "",
                detail: None,
                duration_ms: None,
                result_text: None,
            });
        let _ = start_tx.send(());

        DispatchOutcome { subtask_id, label }
    }
}
