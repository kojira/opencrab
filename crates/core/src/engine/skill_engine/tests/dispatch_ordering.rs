    // -----------------------------------------------------------------------
    // D-1151: a main turn never runs a tool itself. Every non-utterance call of a generation —
    // and everything after it — goes to ONE work subtask; the turn ends.
    // -----------------------------------------------------------------------

    /// An executor that records what it ran.
    struct OrderExecutor {
        order: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl ActionExecutor for OrderExecutor {
        async fn execute(&self, name: &str, _args: &Value) -> ActionResult {
            self.order.lock().unwrap().push(name.to_string());
            successful_action_result()
        }
        fn list_tools(&self) -> Vec<FunctionDefinition> {
            vec![]
        }
    }

    fn order_engine(
        responses: Vec<ChatResponse>,
    ) -> (SkillEngine, Arc<RecordingDispatcher>, Arc<std::sync::Mutex<Vec<String>>>) {
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut engine = SkillEngine::new(
            Box::new(MockLlm::new(responses)),
            Box::new(OrderExecutor {
                order: order.clone(),
            }),
            10,
        );
        let dispatcher = Arc::new(RecordingDispatcher::new(&[]));
        engine.set_tool_dispatcher(dispatcher.clone());
        (engine, dispatcher, order)
    }

    /// The whole batch, in the LLM's order, becomes one work subtask; the main turn runs none
    /// of it, makes no further LLM call, and ends.
    #[tokio::test]
    async fn every_non_utterance_call_goes_to_one_work_subtask_in_order() {
        let (engine, dispatcher, order) = order_engine(vec![tool_call_response(vec![
            tc("tc-1", "record_task_progress", serde_json::json!({"note": "x"})),
            tc("tc-2", "write_file", serde_json::json!({"path": "x"})),
            tc("tc-3", "execute_shell", serde_json::json!({"cmd": "build"})),
        ])]);
        let result = engine.run("system", "go", "test-model").await.unwrap();

        assert_eq!(dispatcher.batches.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            dispatcher.dispatched.lock().unwrap().as_slice(),
            &["record_task_progress,write_file,execute_shell"]
        );
        assert!(order.lock().unwrap().is_empty(), "the main turn runs no tool");
        assert_eq!(result.iterations, 1, "no LLM call after the hand-off");
        assert!(result.explicit_termination.is_none());
    }

    /// Utterances of the same generation are spoken by the main turn, before the hand-off; the
    /// work subtask receives only the other calls.
    #[tokio::test]
    async fn utterances_stay_in_the_main_turn_before_the_hand_off() {
        let (engine, dispatcher, order) = order_engine(vec![tool_call_response(vec![
            tc("tc-1", "reply", serde_json::json!({"text": "見てくる"})),
            tc("tc-2", "ws_read", serde_json::json!({"path": "a"})),
        ])]);
        engine.run("system", "go", "test-model").await.unwrap();

        assert_eq!(order.lock().unwrap().as_slice(), &["reply"]);
        assert_eq!(dispatcher.dispatched.lock().unwrap().as_slice(), &["ws_read"]);
        let handoff = dispatcher.last.lock().unwrap().clone().unwrap();
        let last = handoff.messages.last().unwrap();
        assert_eq!(last.role, Role::Tool, "the utterance's ack is seated before the hand-off");
        assert_eq!(last.tool_call_id.as_deref(), Some("tc-1"));
    }

    /// The hand-off carries the turn so far: the assistant message with all its calls is the
    /// last message the main turn produced (besides utterance acks), and the model is the turn's.
    #[tokio::test]
    async fn the_hand_off_carries_the_conversation_and_the_model() {
        let (engine, dispatcher, _order) = order_engine(vec![tool_call_response(vec![tc(
            "tc-1",
            "execute_shell",
            serde_json::json!({"cmd": "ls"}),
        )])]);
        engine.run("system", "go", "turn-model").await.unwrap();

        let handoff = dispatcher.last.lock().unwrap().clone().unwrap();
        assert_eq!(handoff.model, "turn-model");
        assert_eq!(handoff.pending.len(), 1);
        let last = handoff.messages.last().unwrap();
        assert_eq!(last.role, Role::Assistant);
        assert_eq!(last.tool_calls.as_ref().unwrap()[0].id, "tc-1");
        assert_eq!(handoff.messages[1].role, Role::User);
    }

    /// Without a dispatcher (a work subtask itself) the tools run in order and the loop goes on.
    #[tokio::test]
    async fn without_a_dispatcher_tools_run_in_order() {
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let engine = SkillEngine::new(
            Box::new(MockLlm::new(vec![
                tool_call_response(vec![
                    tc("tc-1", "write_file", serde_json::json!({})),
                    tc("tc-2", "execute_shell", serde_json::json!({})),
                ]),
                final_text_response("done"),
            ])),
            Box::new(OrderExecutor {
                order: order.clone(),
            }),
            10,
        );
        let result = engine.run("system", "go", "m").await.unwrap();
        assert_eq!(order.lock().unwrap().as_slice(), &["write_file", "execute_shell"]);
        assert_eq!(result.response, "done");
    }

    /// The work subtask continues from the hand-off: it runs the pending calls, the LLM sees
    /// their results and the work note, and it ends with its final answer.
    #[tokio::test]
    async fn run_continuation_runs_pending_calls_then_loops_to_the_final_answer() {
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let engine = SkillEngine::new(
            Box::new(CapturingLlm::new(
                vec![
                    tool_call_response(vec![tc("tc-2", "ws_read", serde_json::json!({}))]),
                    final_text_response("conclusion"),
                ],
                requests.clone(),
            )),
            Box::new(OrderExecutor {
                order: order.clone(),
            }),
            usize::MAX,
        );
        let call = tc("tc-1", "execute_shell", serde_json::json!({}));
        let mut assistant = Message::assistant("");
        assistant.content = None;
        assistant.tool_calls = Some(vec![call.clone()]);
        let handoff = crate::WorkHandoff {
            messages: vec![Message::system("sys"), Message::user("go"), assistant],
            pending: vec![call],
            model: "m".into(),
            system_cache_segments: None,
            conversation_waters: None,
        };
        let result = engine.run_continuation(handoff, "WORK-NOTE").await.unwrap();

        assert_eq!(result.response, "conclusion");
        assert_eq!(order.lock().unwrap().as_slice(), &["execute_shell", "ws_read"]);
        let first = &requests.lock().unwrap()[0];
        assert_eq!(first[3].role, Role::Tool);
        assert_eq!(first[3].tool_call_id.as_deref(), Some("tc-1"));
        assert_eq!(first[4].text_content(), Some("WORK-NOTE"));
    }
