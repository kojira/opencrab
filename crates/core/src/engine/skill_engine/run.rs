use anyhow::Result;

use super::{
    run_helpers::{self, classify_call_failure, initialize_turn, normalize_response, InitialTurn},
    silent_origins::SilentOriginTracker,
    turn_budget::apply_turn_budget,
    view_images::ViewImages,
    SkillEngine,
};
use crate::context_budget::{TokenLedger, TurnGovernor};
use crate::engine::types::{ChatRequest, EngineResult, LlmCallLog, LlmExchangeLog};
use opencrab_llm_types::Message;

/// The state of one run of the action loop (D-1151). A main turn starts it from its system and
/// user message; a work subtask starts it from the turn it continues ([`super::work`]).
pub(super) struct RunState {
    pub(super) messages: Vec<Message>,
    pub(super) ledger: TokenLedger,
    pub(super) governor: Option<TurnGovernor>,
    pub(super) shown: ViewImages,
    pub(super) iterations: usize,
    pub(super) pending_read_origins: Vec<String>,
    pub(super) silent_origins: SilentOriginTracker,
    pub(super) total_tool_calls: usize,
    pub(super) xml_fallback_parses: usize,
    /// #915: 各生成で最後に成功した投稿系 utterance-op の call_id。生成開始時にリセットし、
    /// 上限到達時だけ直前（打ち切られた最終生成）の値を保持して返す。
    pub(super) last_posting_utterance_id: Option<String>,
    pub(super) last_generation_had_continuation_speech: bool,
    /// 配送フックの無い run（subtask 等）は、単独 NO_REPLY で直前の本文を失わない。
    pub(super) last_undelivered_speech: Option<String>,
    pub(super) system_cache_segments: Option<Vec<usize>>,
    /// D-1151: a work subtask polls its steer inbound before its first LLM call too.
    pub(super) continued: bool,
}

impl RunState {
    pub(super) fn new(
        InitialTurn {
            messages,
            ledger,
            governor,
        }: InitialTurn,
        system_cache_segments: Option<Vec<usize>>,
        pending_read_origins: Vec<String>,
    ) -> Self {
        Self {
            messages,
            ledger,
            governor,
            shown: ViewImages::default(),
            iterations: 0,
            pending_read_origins,
            silent_origins: SilentOriginTracker::new(),
            total_tool_calls: 0,
            xml_fallback_parses: 0,
            last_posting_utterance_id: None,
            last_generation_had_continuation_speech: false,
            last_undelivered_speech: None,
            system_cache_segments,
            continued: false,
        }
    }

    /// The result of a run that ends here with `response`.
    pub(super) fn finish(
        &mut self,
        response: String,
        stopped_by_limit: bool,
        explicit_termination: Option<crate::engine::ExplicitTermination>,
    ) -> EngineResult {
        let silent = std::mem::replace(&mut self.silent_origins, SilentOriginTracker::new());
        EngineResult {
            response,
            iterations: self.iterations,
            tool_calls_made: self.total_tool_calls,
            stopped_by_limit,
            explicit_termination,
            silent_origins: silent.into_silent(),
            last_posting_utterance_id: self.last_posting_utterance_id.take(),
            last_generation_had_continuation_speech: self.last_generation_had_continuation_speech,
            xml_fallback_parses: self.xml_fallback_parses,
        }
    }
}

impl SkillEngine {
    /// Run the action loop on `model` with the user message's images.
    ///
    /// D-1135: one model for the whole turn. `select_llm` changes the conversation's model like
    /// `/model`, which the next turn reads.
    pub async fn run_with_images(
        &self,
        system_context: &str,
        user_message: &str,
        model: &str,
        image_urls: &[String],
    ) -> Result<EngineResult> {
        // プロンプトキャッシュはプロバイダの能力としてプロバイダ側が適用する（#44）。
        // D-1056: 区切り付き system を 1 本に戻し、区切り位置はキャッシュ用 metadata へ。
        let (system_context, system_cache_segments) =
            opencrab_llm_types::join_system_segments(system_context);
        let initial = initialize_turn(
            &system_context,
            user_message,
            image_urls,
            (self.conversation_high, self.conversation_low),
        );
        // 発端originは初回だけconsumeし、走行中の新着はrequestへappendした時点で加える。
        let initial_read_origin = self
            .initial_read_origin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let state = RunState::new(
            initial,
            system_cache_segments,
            initial_read_origin.into_iter().collect(),
        );
        self.run_loop(state, model).await
    }

    /// The action loop: LLM call, tools, and again, until the LLM ends the run.
    pub(super) async fn run_loop(&self, mut st: RunState, model: &str) -> Result<EngineResult> {
        let model = model.to_string();
        loop {
            st.iterations += 1;

            if st.iterations > self.max_iterations {
                tracing::warn!(
                    iterations = st.iterations,
                    max = self.max_iterations,
                    "SkillEngine reached max iterations, stopping"
                );
                // 資源切れを assistant 発言に偽装しない。gateway は既に配送した最後の
                // 投稿へ完了リアクションを付け、server は turn_exhausted を履歴へ残す。
                st.silent_origins = SilentOriginTracker::new();
                return Ok(st.finish(String::new(), true, None));
            }
            st.last_posting_utterance_id = None;
            st.last_generation_had_continuation_speech = false;

            // #289: 走行中に届いた新着（main は said / work subtask は steer）を、この呼び出しの
            // 入力へ差分だけ足す。足すだけで応答は強制しない。1 周目は引かない（ターン開始時の
            // 履歴が既に含む）。D-1151: work subtask は最初の呼び出しの前にも引く。
            if st.iterations > 1 || st.continued {
                if let Some(source) = &self.live_inbound {
                    for folded in source.poll_new_with_origin() {
                        super::live_inbound::append(
                            folded,
                            &mut st.messages,
                            &mut st.ledger,
                            &mut st.pending_read_origins,
                            &st.silent_origins,
                            Some(st.iterations),
                        );
                    }
                }
            }
            apply_turn_budget(&mut st.governor, &mut st.ledger, &mut st.messages, 0)?;

            // #665: LLM 呼び出しの入り。
            tracing::debug!(
                iteration = st.iterations,
                model = %model,
                messages = st.messages.len(),
                stage = "llm_call",
                "turn: LLM リクエスト 開始（入）"
            );

            // §2.7: describe_tools の活性化を反映するため毎イテレーション list_tools を取り直す。
            let tools = self.executor.list_tools();

            let request = ChatRequest {
                model: model.clone(),
                messages: st.shown.seat(&mut st.messages, &mut st.ledger),
                functions: if tools.is_empty() {
                    None
                } else {
                    Some(tools.clone())
                },
                function_call: None,
                temperature: Some(0.7),
                max_tokens: self.max_output_tokens,
                stop: None,
                stream: None,
                metadata: run_helpers::request_metadata(
                    self.web_search,
                    st.system_cache_segments.as_deref(),
                    &st.messages,
                ),
                agent_id: None,
                reasoning_effort: self.reasoning_effort.clone(),
            };

            let request_for_log = st.shown.redact_for_log(&request);
            let requested_at =
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

            // #964: この exact request に新しく含めた origin の read 通知を `llm.chat` の直前に出す。
            for origin in st.pending_read_origins.drain(..) {
                if st.silent_origins.include_in_request(origin.clone()) {
                    if let Some(cb) = &self.on_read_origin {
                        cb(origin).await;
                    }
                }
            }

            let call_start = std::time::Instant::now();
            let exchange_result = self.chat_for_iteration(request).await;
            let latency_ms = call_start.elapsed().as_millis() as i64;
            tracing::debug!(
                iteration = st.iterations,
                latency_ms,
                ok = exchange_result.is_ok(),
                stage = "llm_call",
                "turn: LLM リクエスト 完了（出）"
            );

            // #706 / #676: 「このターンの応答は使えるか」を log_callback の前に判定し、種別を
            // engine 側で確定させる（process はその値を写すだけ）。
            let response_result = match &exchange_result {
                Ok(exchange) => Ok(exchange.response.clone()),
                Err(error) => Err(anyhow::anyhow!(error.to_string())),
            };
            let call_failure =
                classify_call_failure(&response_result, &model, self.max_output_tokens);
            let call_log = LlmCallLog {
                request: request_for_log.clone(),
                response: exchange_result
                    .as_ref()
                    .ok()
                    .map(|exchange| exchange.response.clone()),
                error_str: call_failure.as_ref().map(|failure| failure.body.clone()),
                error_code: call_failure.as_ref().map(|failure| failure.code.clone()),
                latency_ms,
                requested_at: requested_at.clone(),
                is_bot_iteration: st.iterations > 1 || st.continued,
            };

            if let Some(cb) = &self.log_callback {
                cb(&call_log);
            }
            if let Some(cb) = &self.exchange_log_callback {
                let provider_tool_history = exchange_result
                    .as_ref()
                    .map(|exchange| exchange.provider_tool_history.clone())
                    .unwrap_or_else(|_| opencrab_llm_types::ProviderToolHistory {
                        // A transport error carries no reliable resolved-provider identity here.
                        state: opencrab_llm_types::ProviderToolHistoryState::NotRequested,
                        provider: None,
                        calls: Vec::new(),
                        citations: Vec::new(),
                    });
                cb(&LlmExchangeLog {
                    call: call_log,
                    provider_tool_history,
                });
            }

            // transport 失敗と、意味的に使えない応答（空 #706 / 切り捨て #676）はここ 1 点で
            // fail loud に打ち切る。D-1131: 失敗したモデルを LlmCallFailed に載せる。
            let failure = match (&exchange_result, call_failure) {
                (_, Some(failure)) => Some(failure),
                (Err(error), None) => Some(run_helpers::CallFailure {
                    code: "error".to_string(),
                    body: error.to_string(),
                }),
                (Ok(_), None) => None,
            };
            if let Some(run_helpers::CallFailure { code, body }) = failure {
                tracing::error!(iteration = st.iterations, error_code = %code, model = %model,
                    stage = "turn_failed", "turn: LLM 呼び出しが失敗したためターン失敗（fail loud）");
                let failed = crate::engine::types::LlmCallFailed {
                    model: model.clone(),
                    code,
                    body,
                };
                return Err(failed.into());
            }
            let response = exchange_result?.response;

            let normalized = normalize_response(&response);
            let mut content = normalized.content;
            let tool_calls = normalized.tool_calls;

            if normalized.xml_tool_count > 0 {
                // harness 剪定の計測（codex プロバイダは意図的にこのフォールバックに依存する）。
                st.xml_fallback_parses += 1;
                tracing::debug!(
                    count = normalized.xml_tool_count,
                    model = %model,
                    "Parsed XML function_calls from content (harness fallback fired)"
                );
            }

            // ターンは既定で継続する。LLM が NO_REPLY を明示した生成だけが終了を要求する。
            let termination = content
                .as_deref()
                .map(crate::continue_marker::terminate_at_no_reply);
            let termination_requested = termination
                .as_ref()
                .is_some_and(|termination| termination.terminated());
            if termination_requested {
                content = termination
                    .as_ref()
                    .and_then(|termination| termination.speech().map(str::to_string));
            }

            if let Some(ref text) = content {
                if !text.trim().is_empty() {
                    if let Some(ref cb) = self.on_response_text {
                        cb(text.clone());
                    }
                }
            }

            if !tool_calls.is_empty() {
                if let Some(result) = self
                    .handle_tool_calls(&mut st, &model, tool_calls, content, termination_requested)
                    .await?
                {
                    return Ok(result);
                }
                continue;
            }

            // tool call が無い本文も NO_REPLY が無ければ途中発話として次へ。
            if !termination_requested {
                if let Some(ref c) = content {
                    // #898: 途中発話をループ中に配送・保存する。配送失敗はターンを失敗させる。
                    st.last_generation_had_continuation_speech = true;
                    let view = (&mut st.messages, &mut st.ledger, &mut st.silent_origins);
                    if let Some(held) = self.speech_or_hold(c, view).await? {
                        st.last_undelivered_speech = Some(held);
                    }
                    apply_turn_budget(&mut st.governor, &mut st.ledger, &mut st.messages, 0)?;
                }
                continue;
            }

            if content.as_deref().is_none_or(|text| text.trim().is_empty()) {
                st.silent_origins.resolve_silent();
            }

            // NO_REPLY生成中に新着が届いていたら、終了より新着を優先する。
            let late_inbound = (self.live_inbound.as_ref())
                .map(|source| source.poll_new_with_origin())
                .unwrap_or_default();
            if !late_inbound.is_empty() {
                if let Some(ref speech) = content {
                    if !speech.trim().is_empty() {
                        st.last_generation_had_continuation_speech = true;
                        let view = (&mut st.messages, &mut st.ledger, &mut st.silent_origins);
                        if let Some(held) = self.speech_or_hold(speech, view).await? {
                            st.last_undelivered_speech = Some(held);
                        }
                    }
                }
                for folded in late_inbound {
                    super::live_inbound::append(
                        folded,
                        &mut st.messages,
                        &mut st.ledger,
                        &mut st.pending_read_origins,
                        &st.silent_origins,
                        None,
                    );
                }
                apply_turn_budget(&mut st.governor, &mut st.ledger, &mut st.messages, 0)?;
                continue;
            }

            // No tool calls and no late inbound: this is the final response.
            let final_text = content
                .filter(|text| !text.trim().is_empty())
                .or(st.last_undelivered_speech.take())
                .unwrap_or_default();
            if !final_text.trim().is_empty() {
                st.silent_origins.resolve_visible();
            }
            tracing::debug!(
                iteration = st.iterations,
                text_len = final_text.len(),
                "SkillEngine final response ready"
            );
            let explicit =
                termination_requested.then_some(crate::engine::ExplicitTermination::NoReply);
            return Ok(st.finish(final_text, false, explicit));
        }
    }
}
