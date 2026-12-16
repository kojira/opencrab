// D-1159: a `spawn_subtask` run uses the parent conversation's model and reasoning effort unless
// the agent names them, and `inherit_context` hands the parent conversation to the sub-run.

/// What one sub-run LLM call carried.
#[derive(Clone, Debug)]
struct SeenRequest {
    model: String,
    effort: Option<String>,
    text: String,
}

/// Records every request and ends in one step. Lists `test` and `other` as its models.
struct RecordingStub {
    seen: Arc<Mutex<Vec<SeenRequest>>>,
}

#[async_trait::async_trait]
impl opencrab_llm::traits::LlmProvider for RecordingStub {
    fn name(&self) -> &str {
        "mock"
    }
    fn sends_max_output_tokens(&self) -> bool {
        false
    }
    async fn available_models(&self) -> anyhow::Result<Vec<opencrab_llm::traits::ModelInfo>> {
        Ok(["test", "other"]
            .into_iter()
            .map(|id| opencrab_llm::traits::ModelInfo {
                id: id.to_string(),
                name: id.to_string(),
                context_window: 200_000,
                supports_function_calling: true,
                supports_vision: false,
            })
            .collect())
    }
    async fn chat_completion(
        &self,
        request: opencrab_llm::message::ChatRequest,
    ) -> anyhow::Result<opencrab_llm::message::ChatResponse> {
        let text = request
            .messages
            .iter()
            .filter_map(|m| match &m.content {
                Some(opencrab_llm::message::MessageContent::Text(t)) => Some(t.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.seen.lock().unwrap().push(SeenRequest {
            model: request.model.clone(),
            effort: request.reasoning_effort.clone(),
            text,
        });
        Ok(opencrab_llm::message::ChatResponse {
            id: "resp-1".to_string(),
            model: request.model,
            choices: vec![opencrab_llm::message::Choice {
                index: 0,
                message: opencrab_llm::message::Message::assistant("done\nNO_REPLY"),
                finish_reason: Some(opencrab_llm::message::FinishReason::Stop),
            }],
            usage: Default::default(),
            created: 0,
        })
    }
}

const PARENT: &str = "web-choice-parent";

/// `agent-x` (agent model `mock:test`, effort `low`) with a parent session whose conversation
/// was switched to `mock:other` / `high` and holds one remembered line.
fn state_with_recording(seen: Arc<Mutex<Vec<SeenRequest>>>, switched: bool) -> AppState {
    let state = crate::test_app_state();
    insert_agent_x(&state);
    {
        let conn = state.db.lock().unwrap();
        let patch = opencrab_db::queries::AgentPatch {
            model: Some(Some("mock:test".to_string())),
            reasoning_effort: Some(Some("low".to_string())),
            ..Default::default()
        };
        assert!(opencrab_db::queries::apply_agent_patch(&conn, "agent-x", &patch).unwrap());
        let mut pricing = opencrab_db::queries::ModelPricingRow {
            provider: "mock".to_string(),
            model: "other".to_string(),
            input_price_per_1m: 0.0,
            output_price_per_1m: 0.0,
            context_window: Some(200_000),
            max_output_tokens: Some(4_096),
            cached_input_price_per_1m: None,
            cache_write_price_per_1m: None,
        };
        opencrab_db::queries::upsert_model_pricing(&conn, &pricing).unwrap();
        pricing.model = "test".to_string();
        opencrab_db::queries::upsert_model_pricing(&conn, &pricing).unwrap();
        opencrab_db::queries::insert_session(
            &conn,
            &opencrab_db::queries::SessionRow {
                id: PARENT.to_string(),
                mode: "chat".to_string(),
                theme: String::new(),
                phase: "active".to_string(),
                turn_number: 0,
                status: "active".to_string(),
                participant_ids_json: json!(["agent-x"]).to_string(),
                facilitator_id: None,
                done_count: 0,
                max_turns: None,
                metadata_json: None,
            },
        )
        .unwrap();
        if switched {
            opencrab_db::queries::set_session_model(&conn, PARENT, Some("mock:other")).unwrap();
            opencrab_db::queries::set_session_reasoning_effort(
                &conn,
                PARENT,
                opencrab_db::queries::SessionEffortSlot::Default,
                Some("high"),
            )
            .unwrap();
        }
        opencrab_core::history::record_best_effort(
            &conn,
            "agent-x",
            PARENT,
            &opencrab_core::history::Event::System {
                content: "親の会話にだけある合言葉: ぺんぎん".to_string(),
                speaker_id: None,
                metadata: None,
            },
        );
    }
    let mut router = opencrab_llm::router::LlmRouter::new();
    router.add_provider(Arc::new(RecordingStub { seen }));
    state.llm_router.swap(router);
    state
}

async fn spawn_and_record(switched: bool, args: serde_json::Value) -> (GatewayActionResult, Vec<SeenRequest>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let state = state_with_recording(seen.clone(), switched);
    let actions = SystemGatewayActions::new(state, None, Some(registry()), None);
    let res = actions
        .execute("spawn_subtask", &args, &parent_ctx(PARENT))
        .await;
    if res.success {
        assert!(
            wait_until(|| !seen.lock().unwrap().is_empty()).await,
            "the sub-run never called the LLM"
        );
    }
    let calls = seen.lock().unwrap().clone();
    (res, calls)
}

/// Without `model`, the sub-run uses the parent conversation's model and effort, not the
/// agent's own setting (the bug: it ran on the agent's model).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subtask_follows_the_parent_conversation_model_and_effort() {
    let (res, calls) = spawn_and_record(true, json!({ "task": "調べる" })).await;
    assert!(res.success, "spawn_subtask: {:?}", res.error);
    assert_eq!(calls[0].model, "other");
    assert_eq!(calls[0].effort.as_deref(), Some("high"));
}

/// A parent conversation without overrides leaves the sub-run on the agent's setting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subtask_of_an_unswitched_conversation_uses_the_agent_setting() {
    let (res, calls) = spawn_and_record(false, json!({ "task": "調べる" })).await;
    assert!(res.success, "spawn_subtask: {:?}", res.error);
    assert_eq!(calls[0].model, "test");
    assert_eq!(calls[0].effort.as_deref(), Some("low"));
}

/// A named model and effort are used for the sub-run only; the parent conversation keeps its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_named_model_and_effort_apply_to_the_subtask_only() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let state = state_with_recording(seen.clone(), true);
    let actions = SystemGatewayActions::new(state.clone(), None, Some(registry()), None);
    let res = actions
        .execute(
            "spawn_subtask",
            &json!({ "task": "調べる", "model": "test", "reasoning_effort": "xhigh" }),
            &parent_ctx(PARENT),
        )
        .await;
    assert!(res.success, "spawn_subtask: {:?}", res.error);
    assert!(wait_until(|| !seen.lock().unwrap().is_empty()).await);
    let first = seen.lock().unwrap()[0].clone();
    assert_eq!(first.model, "test");
    assert_eq!(first.effort.as_deref(), Some("xhigh"));
    let conn = state.db.lock().unwrap();
    assert_eq!(
        opencrab_db::queries::get_session_model(&conn, PARENT).unwrap().as_deref(),
        Some("mock:other")
    );
    assert_eq!(
        opencrab_db::queries::get_session_reasoning_effort(
            &conn,
            PARENT,
            opencrab_db::queries::SessionEffortSlot::Default
        )
        .unwrap()
        .as_deref(),
        Some("high")
    );
}

/// A model outside the selectable list starts nothing and returns the list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_model_starts_nothing_and_lists_the_choices() {
    let (res, calls) = spawn_and_record(true, json!({ "task": "調べる", "model": "nope" })).await;
    assert!(!res.success);
    let error = res.error.unwrap_or_default();
    assert!(error.contains("mock:other") && error.contains("mock:test"), "{error}");
    assert!(calls.is_empty());
}

/// `inherit_context: true` puts the parent conversation before the task; the default does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inherit_context_hands_the_parent_conversation_to_the_subtask() {
    let (res, calls) = spawn_and_record(
        true,
        json!({ "task": "合言葉を答える", "inherit_context": true }),
    )
    .await;
    assert!(res.success, "spawn_subtask: {:?}", res.error);
    assert!(calls[0].text.contains("ぺんぎん"), "{}", calls[0].text);
    assert!(calls[0].text.contains("合言葉を答える"));

    let (res, calls) = spawn_and_record(true, json!({ "task": "合言葉を答える" })).await;
    assert!(res.success, "spawn_subtask: {:?}", res.error);
    assert!(!calls[0].text.contains("ぺんぎん"), "{}", calls[0].text);
}

/// D-1160: a time limit shorter than the model's give-up-and-retry time is raised to it and the
/// result says so; a longer one is kept.
#[test]
fn a_short_time_limit_is_raised_and_reported() {
    let raised = super::spawn::spawned_data("id", "subtask-id", "t", 180, 93);
    assert_eq!(raised["timeout_secs"], 93);
    assert!(raised.get("timeout_note").is_none());

    let raised = super::spawn::spawned_data("id", "subtask-id", "t", 60, 93);
    assert_eq!(raised["timeout_secs"], 93);
    let note = raised["timeout_note"].as_str().unwrap();
    assert!(note.contains("60") && note.contains("93"), "{note}");
}
