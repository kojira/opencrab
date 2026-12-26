//! V3 turn の subtask 決着 sink。既存の `with_dispatch` / `run_session_turn` を再利用する。
//!
//! Discord / Nostr / REST は `RunRequest::with_dispatch` を付ける。V3（extgate inbound）
//! だけが付けていなかったため、`process.rs` が dispatcher を刺さず SkillEngine が
//! 全ツールを `execute_with_id` で同期実行していた。

use std::sync::Arc;

use opencrab_actions::{
    delivery_effect, run_session_turn, AgentRuntime, CallerIdentity, LiveInboundScope, RunRequest,
    SubtaskCompletionSink, SubtaskLifecycleEvent, SubtaskRegistry, SubtaskSettled,
    TurnModelProfile,
};

use crate::activity_stream::ActivityEmitter;
use crate::delivery::apply_delivery_effect;
use crate::listen::{emit_activity, emit_ended_activity};
use crate::registry::ExtgateState;

/// `session_id_for_binding` と同じ接頭辞。`dispatch_settled` が親セッション判定に使う。
pub const EXTGATE_SESSION_PREFIX: &str = "extgate-";

/// #915 §13.3.5: activity ended に載せる `completed_target`（🏁 の付け先＝最終生成の最後の投稿の
/// 発話 id）を選ぶ。通常ターン（`inbound::enqueue_turn`）と resume ターン（`resume_v3_turn`）で
/// 規則は共通なので 1 実装に集約する（単一実装）。**送る＝🏁 を付ける／`None`＝付けない**。
///
/// - `engine_completion`: `(最終生成の最後の投稿系utterance-opのcall_id, stopped_by_limit,
///   最終生成が途中本文を配送したか, NO_REPLYで明示終了したか)`。engineを回さなかったターンは
///   `None`。
/// - `parent_session_has_running`: 終了時点でこの parent session に進行中があれば付けない。
///   ターン中に開始した履歴だけでは抑止しない。終了前に全件決着していれば idle である。
/// - `final_say_id`: 最終応答が say を配送したときのその delivery_id。
/// - `last_continuation_say`: callback が最終生成の本文を配送したとき、そのsayの
///   delivery_id。field名は互換のため維持する。
pub(crate) fn select_completed_target(
    engine_completion: Option<(Option<String>, bool, bool, bool)>,
    parent_session_has_running: bool,
    final_say_id: Option<String>,
    last_continuation_say: Option<String>,
) -> Option<String> {
    if parent_session_has_running {
        return None;
    }
    engine_completion.and_then(
        |(last_reply, stopped_by_limit, final_had_speech, ended_with_no_reply)| {
            if stopped_by_limit {
                if final_had_speech {
                    last_continuation_say
                } else {
                    last_reply
                }
            } else {
                final_say_id.or(if final_had_speech {
                    last_continuation_say
                } else {
                    last_reply.or(if ended_with_no_reply {
                        last_continuation_say
                    } else {
                        None
                    })
                })
            }
        },
    )
}

/// V3 の `RunRequest` に既存の `with_dispatch` を常時付ける。ノブ分岐は置かない。
///
/// `process.rs` の `auto_dispatch` は触らない（撤去は別 PR）。sink が無いと
/// dispatcher が刺さらず、SkillEngine が全ツールを同期実行する。
///
/// D-1149: この binding の gateway が hello で宣言した環境（D-1091）もここで付ける。said の
/// 通常ターン・定時実行・subtask 決着後の resume・先行生成は全てこの関数で request を仕上げる
/// ので、どの経路の `execute_shell`（dispatch された subtask を含む）も同じ binding の環境で動く。
pub fn v3_attach_dispatch(
    mut req: RunRequest,
    state: &ExtgateState,
    instance_id: &str,
    only_speaker: bool,
    speaker_id: impl Into<String>,
    registry: SubtaskRegistry,
    sink: Arc<dyn SubtaskCompletionSink>,
) -> RunRequest {
    req = req.with_dispatch(Some(registry), sink);
    let run_env = state.live_run_env(instance_id);
    if !run_env.is_empty() {
        req = req.with_run_env(run_env);
    }
    if only_speaker {
        req = req.with_live_inbound_scope(LiveInboundScope::OnlySpeaker(speaker_id.into()));
    }
    req
}

/// 決着を親セッションの `run_session_turn` へ戻す。配送は既存の `apply_delivery_effect`。
pub struct ExtgateCompletionSink<R: AgentRuntime> {
    pub state: Arc<ExtgateState>,
    pub runtime: R,
    pub instance_id: String,
    pub binding_id: String,
    pub agent_id: String,
    pub session_id: String,
    pub only_speaker: bool,
    pub speaker_id: String,
    pub system_context: String,
    /// D-1081: profile of the turn that created this sink; said-less resumes reuse it.
    pub model_profile: TurnModelProfile,
    /// D-1087: the activity stream of this turn (tool executions and subtask lifecycles).
    /// `None` when the sink is built outside a `said`-carrying turn (timed fire, provisional),
    /// where nothing observes the run.
    pub activity: Option<Arc<ActivityEmitter>>,
}

impl<R: AgentRuntime> Clone for ExtgateCompletionSink<R> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            runtime: self.runtime.clone(),
            instance_id: self.instance_id.clone(),
            binding_id: self.binding_id.clone(),
            agent_id: self.agent_id.clone(),
            session_id: self.session_id.clone(),
            only_speaker: self.only_speaker,
            speaker_id: self.speaker_id.clone(),
            system_context: self.system_context.clone(),
            model_profile: self.model_profile,
            activity: self.activity.clone(),
        }
    }
}

impl<R: AgentRuntime> SubtaskCompletionSink for ExtgateCompletionSink<R> {
    fn session_prefix(&self) -> &'static str {
        EXTGATE_SESSION_PREFIX
    }

    /// 接頭辞ではなく **sink が実際に握る session** と等値比較する。
    ///
    /// extgate の session は gateway が決めるキー（または移行済みの記録が持つ session）で、
    /// 決まった接頭辞を持たない。接頭辞前提の既定判定だと、その決着を全て門前払いして resume が
    /// 起きなかった（#838 row284）。この sink は spawn 時に握った `session_id` を保持しているので、
    /// それと一致するかで判定すれば取り違えずに継続できる。
    fn owns_parent_session(&self, session_id: &str) -> bool {
        session_id == self.session_id
    }

    fn forwards_progress(&self) -> bool {
        false
    }

    /// D-1151: the completion of a work subtask starts ONE main-session turn (queued behind
    /// the session's other turns by the session lock) with the work's caller. In it the agent
    /// sees `[sN 完了]` and decides what to say.
    fn deliver_continuation(&self, ev: SubtaskSettled) {
        let sink = self.clone();
        tokio::spawn(async move {
            resume_v3_turn(sink, ev).await;
        });
    }

    /// D-1151: a cancelled subtask is also an end the main session reacts to, like its
    /// completion.
    fn on_subtask_cancelled(&self, ev: SubtaskSettled) {
        if self.owns_parent_session(&ev.session_id) {
            self.deliver_continuation(ev);
        }
    }

    /// D-1087: 走行のライフサイクルも同じ活動 stream に載せる。観測者が居なければ何もしない。
    fn on_subtask_lifecycle(&self, ev: &SubtaskLifecycleEvent<'_>) {
        if let Some(activity) = &self.activity {
            activity.lifecycle(ev);
        }
    }

    /// D-1087: このターンの活動 stream を副実行へ引き継ぐ（副実行のツール実行も載る）。
    fn tool_event_sink(&self) -> Option<Arc<dyn opencrab_actions::ToolEventSink>> {
        self.activity
            .as_ref()
            .map(|activity| Arc::clone(activity) as Arc<dyn opencrab_actions::ToolEventSink>)
    }
}

async fn resume_v3_turn<R: AgentRuntime>(sink: ExtgateCompletionSink<R>, ev: SubtaskSettled) {
    // 完了ターンは発端 said の無い自己ターン。heartbeat（#925）と同型なので共有ヘルパへ委譲する。
    // D-1151: the work's said (its origin, carried as the subtask's reply target) stays the
    // origin of any work this turn hands off again.
    run_v3_said_less_turn(sink, ev.caller.clone(), None, ev.reply_target.clone()).await;
}

/// D-1164: the newest row of the session when a said-less turn's event happens. The turn shows
/// inbound speech only up to it (it runs with its event's caller, not the caller of a message
/// that arrived while it waited for the session). A failed read hides nothing.
pub(crate) fn event_bound<R: AgentRuntime>(runtime: &R, session_id: &str) -> Option<i64> {
    match runtime.latest_session_log_id(session_id) {
        Ok(id) => Some(id),
        Err(e) => {
            tracing::warn!(session_id, "said-less turn bound: {e}");
            None
        }
    }
}

/// gateway の `system_context`（Nostr の応答文脈・オーナー鍵・heartbeat 指示）を system の
/// 末尾セグメント（リクエスト毎に変わる部分）として付ける（D-1056）。前の固定部・caller 部の
/// プロンプトキャッシュを壊さないよう、区切りの後ろへ置く。
pub(crate) fn with_system_context(system: String, system_context: &str) -> String {
    if system_context.is_empty() {
        system
    } else {
        format!(
            "{system}{}{system_context}",
            opencrab_core::SYSTEM_SEGMENT_BREAK
        )
    }
}

/// 定時実行の発火を、その会話の履歴へ出来事として記録する（D-1120）。描画は
/// `opencrab_core::conversation` の `timed_fire`。
fn record_timed_fire<R: AgentRuntime>(sink: &ExtgateCompletionSink<R>, message: &str) {
    let Ok(conn) = sink.state.db.lock() else {
        tracing::warn!(session_id = %sink.session_id, "timed-fire: history lock failed");
        return;
    };
    let event = opencrab_core::history::Event::System {
        content: serde_json::json!({ "type": "timed_fire", "message": message }).to_string(),
        speaker_id: None,
        metadata: None,
    };
    opencrab_core::history::record_best_effort(&conn, &sink.agent_id, &sink.session_id, &event);
}

/// 発端 said の無い自己ターン（resume 継続 / #925 heartbeat）を 1 本駆動する共有実装。
///
/// `caller` は実行権限（resume は spawn 時の caller・heartbeat は `Owner`）。発話は返信先を
/// 持たない（D-1093）。started（origin=None・👀 は付けない）→ system＋`prompt_suffix` → `run_session_turn`
/// （新規 said を記録しない）→ 継続（`v3_attach_dispatch`＋`ExtgateCompletionSink`）→ 配送
/// （`apply_delivery_effect`）→ 🏁（`select_completed_target`）を、通常ターンと同じ機構で回す。
///
/// `trigger`（定時実行の発火文・D-1120）は、セッションの直列ロックを取ってからこのターンの出来事
/// として履歴へ 1 回だけ記録する。resume（`None`）はそれを持ち回らないので、発火の指示が後続の
/// ターンで「いま起きたこと」として繰り返されない。
pub(crate) async fn run_v3_said_less_turn<R: AgentRuntime>(
    sink: ExtgateCompletionSink<R>,
    caller: CallerIdentity,
    trigger: Option<String>,
    work_origin: Option<String>,
) {
    let locks = sink.runtime.session_locks();
    let session_id = sink.session_id.clone();
    // D-1164: read before waiting for the session (the event happens now, not when the turn runs).
    let inbound_through = event_bound(&sink.runtime, &session_id);
    locks
        .run_serialized(&session_id, async move {
            if let Some(message) = trigger.as_deref() {
                record_timed_fire(&sink, message);
            }
            let activity_id = uuid::Uuid::new_v4().to_string();
            // D-1087: このターンの活動はこの activity に属する（継承した sink を使い回すため
            // ここで差し替える）。
            if let Some(activity) = &sink.activity {
                activity.set_activity_id(&activity_id);
            }
            emit_activity(
                &sink.state,
                &sink.instance_id,
                &sink.binding_id,
                &activity_id,
                "started",
                None,
                None,
            )
            .await;
            let (system, name) = sink.runtime.build_agent_context(&sink.agent_id, &caller);
            let system = with_system_context(system, &sink.system_context);
            let registry = sink.runtime.subtask_registry_for(&sink.session_id);
            let dispatch: Arc<dyn SubtaskCompletionSink> = Arc::new(sink.clone());
            let only_speaker = sink.only_speaker;
            let speaker_id = sink.speaker_id.clone();
            let last_continuation_say = Arc::new(std::sync::Mutex::new(None::<String>));
            // DI 拡張 §8: resume ターンでも宣言能力を tool set へ載せる（連鎖して更に DI 操作を
            // 呼べるように）。宣言が無ければ None。
            let ops_actions: Option<Arc<dyn opencrab_gateway::GatewayActions>> =
                crate::ops_projection::ExtgateOpsGatewayActions::for_binding(
                    Arc::clone(&sink.state),
                    &sink.instance_id,
                    &sink.binding_id,
                    &sink.session_id,
                    &sink.agent_id,
                )
                .map(|a| Arc::new(a) as Arc<dyn opencrab_gateway::GatewayActions>);
            let turn = run_session_turn(
                &sink.runtime,
                &sink.session_id,
                &sink.agent_id,
                inbound_through,
                sink.model_profile,
                &system,
                "",
                |raw| raw.to_string(),
                |conversation| {
                    let mut req = RunRequest::new(
                        sink.agent_id.clone(),
                        name.clone(),
                        sink.session_id.clone(),
                        system.clone(),
                        conversation,
                        "extgate",
                        caller.clone(),
                    )
                    .with_work_origin(work_origin.clone())
                    // #964: resume ターンで畳み込んだ said にも、その said を含む LLM request の
                    // 直前に read+origin を付ける（主ターンと同じ境界・1 origin 1 回）。同時に
                    // origin を畳み込み済みに記録し独立ターンを抑止。
                    .with_on_read_origin({
                        let state = Arc::clone(&sink.state);
                        let instance_id = sink.instance_id.clone();
                        let binding_id = sink.binding_id.clone();
                        let session_id = sink.session_id.clone();
                        Arc::new(move |origin: String| {
                            let state = Arc::clone(&state);
                            let instance_id = instance_id.clone();
                            let binding_id = binding_id.clone();
                            let session_id = session_id.clone();
                            Box::pin(async move {
                                let activity_id = uuid::Uuid::new_v4().to_string();
                                crate::listen::emit_activity(
                                    &state,
                                    &instance_id,
                                    &binding_id,
                                    &activity_id,
                                    "read",
                                    Some(origin.as_str()),
                                    None,
                                )
                                .await;
                                // #933: 畳み込んだ said の seq を external_origins から引き、
                                // per-session の畳み込み高水位へ単調記録（非消費）。
                                if let Some(seq) =
                                    crate::inbound::seq_for_origin(&state, &binding_id, &origin)
                                {
                                    state.mark_folded_seq(&session_id, seq);
                                }
                            })
                        })
                    })
                    .with_on_continuation_speech({
                        let state = Arc::clone(&sink.state);
                        let instance_id = sink.instance_id.clone();
                        let binding_id = sink.binding_id.clone();
                        let agent_id = sink.agent_id.clone();
                        let session_id = sink.session_id.clone();
                        let latest = Arc::clone(&last_continuation_say);
                        Arc::new(move |speech: String| {
                            let state = Arc::clone(&state);
                            let instance_id = instance_id.clone();
                            let binding_id = binding_id.clone();
                            let agent_id = agent_id.clone();
                            let session_id = session_id.clone();
                            let latest = Arc::clone(&latest);
                            Box::pin(async move {
                                let delivery_id = crate::delivery::deliver_intermediate_say(
                                    &state,
                                    &instance_id,
                                    &binding_id,
                                    &agent_id,
                                    &session_id,
                                    &speech,
                                    None,
                                )
                                .await
                                .map_err(|e| {
                                    anyhow::anyhow!(
                                        "extgate resume intermediate say failed: {}",
                                        e.code.as_str()
                                    )
                                })?;
                                *latest.lock().expect("continuation say id lock") =
                                    Some(delivery_id);
                                Ok(())
                            })
                        })
                    });
                    if let Some(ga) = ops_actions.clone() {
                        req = req.with_gateway_actions(ga);
                    }
                    // D-1087: resume ターンのツール実行も同じ活動 stream に載せる。
                    if let Some(activity) = &sink.activity {
                        req = req.with_tool_event_sink(
                            Arc::clone(activity) as Arc<dyn opencrab_actions::ToolEventSink>
                        );
                    }
                    v3_attach_dispatch(
                        req,
                        &sink.state,
                        &sink.instance_id,
                        only_speaker,
                        speaker_id.clone(),
                        registry.clone(),
                        Arc::clone(&dispatch),
                    )
                },
            )
            .await;
            let engine_result = turn.as_ref().and_then(|result| result.as_ref().ok());
            let engine_completion = engine_result.map(|er| {
                (
                    er.last_posting_utterance_id.clone(),
                    er.stopped_by_limit,
                    er.last_generation_had_continuation_speech,
                    er.explicit_termination.is_some(),
                )
            });
            let silent_origins = engine_result
                .map(|er| er.silent_origins.clone())
                .unwrap_or_default();
            let engine_succeeded = turn.as_ref().is_some_and(Result::is_ok);
            let effect = match turn {
                Some(r) => delivery_effect(
                    r,
                    opencrab_actions::DeliveryContext {
                        session_id: &sink.session_id,
                        agent_id: &sink.agent_id,
                        origin: "extgate",
                    },
                ),
                None => opencrab_actions::DeliveryEffect::Empty,
            };
            let final_say_id = apply_delivery_effect(
                &sink.state,
                &sink.instance_id,
                &sink.binding_id,
                &sink.agent_id,
                &sink.session_id,
                effect,
                // 発端 said の無いターン: 失敗通知の相関先も無い。
                None,
                None,
            )
            .await;
            let parent_session_has_running = !sink
                .runtime
                .subtask_registry_for(&sink.session_id)
                .is_empty();
            let completed_target = select_completed_target(
                engine_completion,
                parent_session_has_running,
                final_say_id,
                last_continuation_say
                    .lock()
                    .expect("continuation say id lock")
                    .clone(),
            );
            // D-1087: 活動の frame はキュー越しなので、`ended` の前に書き終える。
            if let Some(activity) = &sink.activity {
                activity.flush().await;
            }
            if engine_succeeded {
                emit_ended_activity(
                    &sink.state,
                    &sink.instance_id,
                    &sink.binding_id,
                    &activity_id,
                    completed_target.as_deref(),
                    &silent_origins,
                )
                .await;
            }
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::session_id_for_binding;
    use opencrab_actions::{CallerIdentity, NoopCompletionSink, SubtaskRegistries};
    use std::sync::Arc;

    /// D-1056: gateway の system_context は区切りの後ろ（末尾セグメント）へ付き、
    /// 固定部・caller 部（skill index）の本文を変えない。空なら何も付けない。
    #[test]
    fn system_context_is_appended_as_tail_segment() {
        let b = opencrab_core::SYSTEM_SEGMENT_BREAK;
        let system = format!("stable{b}skills");
        let joined = with_system_context(system.clone(), "nostr reply context");
        let segments: Vec<&str> = joined.split(b).collect();
        assert_eq!(segments, vec!["stable", "skills", "nostr reply context"]);
        assert_eq!(with_system_context(system.clone(), ""), system);
    }

    #[test]
    fn subtask_settled_during_parent_turn_allows_final_completed_target() {
        assert_eq!(
            select_completed_target(
                Some((Some("utterance-call-id".to_string()), false, true, false,)),
                false,
                None,
                Some("say-delivery-id".to_string()),
            ),
            Some("say-delivery-id".to_string())
        );
    }

    #[test]
    fn final_callback_speech_uses_its_delivery_id_as_completed_target() {
        assert_eq!(
            select_completed_target(
                Some((Some("utterance-call-id".to_string()), false, true, false,)),
                false,
                None,
                Some("say-delivery-id".to_string()),
            ),
            Some("say-delivery-id".to_string())
        );
    }

    #[test]
    fn no_reply_after_continuation_reacts_to_the_previous_say() {
        assert_eq!(
            select_completed_target(
                Some((None, false, false, true)),
                false,
                None,
                Some("previous-say".to_string()),
            ),
            Some("previous-say".to_string())
        );
    }

    #[test]
    fn exhausted_turn_reacts_to_the_last_post_instead_of_posting_a_message() {
        assert_eq!(
            select_completed_target(
                Some((None, true, true, false)),
                false,
                None,
                Some("last-say".to_string()),
            ),
            Some("last-say".to_string())
        );
        assert_eq!(
            select_completed_target(
                Some((Some("last-reply".to_string()), true, false, false)),
                false,
                None,
                None,
            ),
            Some("last-reply".to_string())
        );
    }

    #[test]
    fn v3_run_request_always_attaches_dispatch() {
        let session_id = session_id_for_binding("bind-1");
        let registry = SubtaskRegistries::new().registry_for(&session_id);
        let state = ExtgateState::new(opencrab_db::Db::memory().unwrap());
        let req = v3_attach_dispatch(
            RunRequest::new(
                "agent-1",
                "A",
                session_id,
                "sys",
                "conv",
                "extgate",
                CallerIdentity::Owner,
            ),
            &state,
            "instance-1",
            false,
            "author",
            registry,
            Arc::new(NoopCompletionSink),
        );
        assert!(
            req.completion_sink.is_some(),
            "V3 は常に with_dispatch する（sink 無しだと process.rs が dispatcher を刺さない）"
        );
        assert!(req.subtask_registry.is_some());
        assert_eq!(req.gateway, "extgate");
        assert!(req.session_id.starts_with(EXTGATE_SESSION_PREFIX));
    }
}
