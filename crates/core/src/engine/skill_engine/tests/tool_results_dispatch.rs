    /// D-1151: a main turn's tool call is not run by the turn (the executor is not called) and
    /// no tool result is seated: the turn hands the work off and ends after one LLM call. The
    /// generation's text is the turn's reply on a lane without a delivery hook.
    #[tokio::test]
    async fn test_auto_dispatch_hands_off_and_ends_the_turn() {
        use std::sync::{Arc, Mutex};

        let llm = MockLlm::new(vec![resp(
            Some("鍵の生成を始める"),
            vec![tc("tc-1", "nostr_generate_key", serde_json::json!({}))],
        )]);
        let called = Arc::new(Mutex::new(Vec::new()));
        let executor = MockExecutor::new().with_call_log(called.clone());
        let mut engine = SkillEngine::new(Box::new(llm), Box::new(executor), 10);
        let dispatcher = Arc::new(RecordingDispatcher::new(&[]));
        engine.set_tool_dispatcher(dispatcher.clone());
        let seen_tool_results: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen_tool_results.clone();
        engine.add_on_tool_result(move |_id, name, json, _err| {
            seen_clone.lock().unwrap().push(format!("{name}:{json}"));
        });

        let result = engine
            .run("system", "鍵を作って", "test-model")
            .await
            .unwrap();

        assert!(called.lock().unwrap().is_empty(), "the main turn runs no tool");
        assert_eq!(
            dispatcher.dispatched.lock().unwrap().as_slice(),
            &["nostr_generate_key"]
        );
        assert!(seen_tool_results.lock().unwrap().is_empty(), "no tool row in the main session");
        assert_eq!(result.response, "鍵の生成を始める");
        assert_eq!(result.iterations, 1);
    }

    /// #284: **巨大なツール結果を生のまま LLM へ返さない。**
    ///
    /// 実事故では 76,661 バイトのフォロー一覧がそのままプロンプトへ積まれ、同ターンの
    /// 会話（ユーザー発言を含む）が押し出された。DB 永続化側には上限があったのに
    /// `messages.push(Message::tool(...))` だけが素通りしていた非対称が原因。
    /// ここでは「LLM が次の呼び出しで実際に見る tool メッセージ」を捕まえて上限内で
    /// あることと、全文の在り処が案内されることを固定する。
    #[tokio::test]
    async fn huge_tool_result_is_capped_before_reaching_the_llm() {
        use std::sync::{Arc, Mutex};

        /// 2 回目の呼び出しで受け取った messages を記録する LLM。
        struct CapturingLlm {
            responses: Mutex<Vec<ChatResponse>>,
            seen_tool_messages: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl LlmClient for CapturingLlm {
            async fn chat(&self, request: ChatRequest) -> anyhow::Result<ChatResponse> {
                for m in &request.messages {
                    if m.role == Role::Tool {
                        if let Some(MessageContent::Text(t)) = &m.content {
                            self.seen_tool_messages.lock().unwrap().push(t.clone());
                        }
                    }
                }
                let mut responses = self.responses.lock().unwrap();
                if responses.is_empty() {
                    anyhow::bail!("no more mock responses");
                }
                Ok(responses.remove(0))
            }
        }

        let workspace = tempfile::TempDir::new().unwrap();
        let seen_tool_messages: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let llm = CapturingLlm {
            responses: Mutex::new(vec![
                tool_call_response(vec![tc("tc-1", "test_tool", serde_json::json!({}))]),
                final_text_response("ok"),
            ]),
            seen_tool_messages: seen_tool_messages.clone(),
        };
        // 事故と同規模の結果を返すツール。
        let executor = MockExecutor::new().add_result(
            "test_tool",
            ActionResult {
                success: true,
                data: serde_json::json!({ "list": "npub1abcdefgh ".repeat(7_000) }),
                error: None,
                ..Default::default()
            },
        );

        let mut engine = SkillEngine::new(Box::new(llm), Box::new(executor), 10);
        engine.set_tool_result_offload("sess1", Some(workspace.path().to_path_buf()));
        // DB へ渡る本文（callback）も同じ capped 本文であること。
        let logged: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let logged_clone = logged.clone();
        engine.add_on_tool_result(move |_id, _name, json, _err| {
            logged_clone.lock().unwrap().push(json);
        });

        let result = engine
            .run("system", "一覧を見せて", "test-model")
            .await
            .unwrap();
        assert_eq!(result.response, "ok");

        let seen = seen_tool_messages.lock().unwrap();
        let tool_msg = seen
            .first()
            .expect("LLM が tool メッセージを受け取っていない");
        assert!(
            crate::tokens::estimate_tokens(tool_msg)
                < crate::tool_result_log::TOOL_RESULT_TOKEN_LIMIT,
            "LLM へ {} トークンの tool_result が渡っている（上限 {}）",
            crate::tokens::estimate_tokens(tool_msg),
            crate::tool_result_log::TOOL_RESULT_TOKEN_LIMIT
        );
        // #294: 生データは 1 バイトも渡らない（プレビューも無い）。
        assert!(
            !tool_msg.contains("npub1abcdefgh"),
            "生データが LLM へ渡っている: {tool_msg}"
        );
        assert!(
            tool_msg.contains("withheld"),
            "退避の案内が無い: {tool_msg}"
        );
        assert!(
            tool_msg.contains("tmp/sess1-tc-1.json"),
            "全文の在り処が案内されていない: {tool_msg}"
        );
        assert!(tool_msg.contains("lines"), "行数が無い: {tool_msg}");
        assert!(tool_msg.contains("tokens"), "トークン数が無い: {tool_msg}");
        // 全文はワークスペースに残り、エージェントが読める。
        assert!(workspace.path().join("tmp/sess1-tc-1.json").exists());
        // 同ターンで見えた本文と、DB へ渡る本文が一致する（次ターンで内容が変わらない）。
        assert_eq!(
            logged.lock().unwrap().as_slice(),
            std::slice::from_ref(tool_msg)
        );
    }

    /// 退避先が未設定でも上限は効く（sub-engine / 直呼びでも素通りさせない）。
    #[tokio::test]
    async fn tool_result_is_capped_even_without_an_offload_target() {
        use std::sync::{Arc, Mutex};

        struct CapturingLlm {
            responses: Mutex<Vec<ChatResponse>>,
            seen: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl LlmClient for CapturingLlm {
            async fn chat(&self, request: ChatRequest) -> anyhow::Result<ChatResponse> {
                for m in &request.messages {
                    if m.role == Role::Tool {
                        if let Some(MessageContent::Text(t)) = &m.content {
                            self.seen.lock().unwrap().push(t.clone());
                        }
                    }
                }
                let mut responses = self.responses.lock().unwrap();
                Ok(responses.remove(0))
            }
        }

        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let llm = CapturingLlm {
            responses: Mutex::new(vec![
                tool_call_response(vec![tc("tc-1", "test_tool", serde_json::json!({}))]),
                final_text_response("ok"),
            ]),
            seen: seen.clone(),
        };
        let executor = MockExecutor::new().add_result(
            "test_tool",
            ActionResult {
                success: true,
                data: serde_json::json!({ "blob": "z".repeat(100_000) }),
                error: None,
                ..Default::default()
            },
        );
        let engine = SkillEngine::new(Box::new(llm), Box::new(executor), 10);
        engine.run("system", "やって", "test-model").await.unwrap();

        let seen = seen.lock().unwrap();
        let tool_msg = seen.first().unwrap();
        assert!(
            crate::tokens::estimate_tokens(tool_msg)
                < crate::tool_result_log::TOOL_RESULT_TOKEN_LIMIT
        );
        assert!(tool_msg.contains("could not be saved"));
        // 退避できなくても生データは流さない（#294）。
        assert!(
            !tool_msg.contains("zzz"),
            "生データが流れている: {tool_msg}"
        );
    }

    /// D-1151: control tools (report_progress, describe_tools, …) are handed off too: a main
    /// turn runs no tool at all.
    #[tokio::test]
    async fn test_control_tools_are_handed_off_too() {
        use std::sync::Arc;

        let llm = MockLlm::new(vec![tool_call_response(vec![tc(
            "tc-1",
            "describe_tools",
            serde_json::json!({}),
        )])]);
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let executor = MockExecutor::new().with_call_log(calls.clone());
        let mut engine = SkillEngine::new(Box::new(llm), Box::new(executor), 10);
        let dispatcher = Arc::new(RecordingDispatcher::new(&[]));
        engine.set_tool_dispatcher(dispatcher.clone());

        let result = engine.run("system", "go", "test-model").await.unwrap();
        assert_eq!(dispatcher.dispatched.lock().unwrap().as_slice(), &["describe_tools"]);
        assert!(calls.lock().unwrap().is_empty());
        assert_eq!(result.tool_calls_made, 1);
    }


    /// D-1060: ツール結果の画像は直後の LLM 呼び出しから、そのターンの終わりまで同じ位置に載る。
    /// 並列 tool_call では全 tool 結果の後ろに置き、結果 JSON に画像は入らない。
    #[tokio::test]
    async fn tool_result_images_stay_for_the_rest_of_the_turn() {
        use std::sync::{Arc, Mutex};
        let has_image = |messages: &[Message]| {
            messages.iter().any(|m| {
                matches!(&m.content, Some(MessageContent::Multi(parts))
                    if parts.iter().any(|p| matches!(p, opencrab_llm_types::ContentPart::ImageUrl { .. })))
            })
        };
        let requests = Arc::new(Mutex::new(Vec::new()));
        let llm = CapturingLlm::new(
            vec![
                tool_call_response(vec![
                    tc("tc-img", "view_image", serde_json::json!({"path": "a.png"})),
                    tc("tc-other", "test_tool", serde_json::json!({})),
                ]),
                tool_call_response(vec![tc("tc-2", "test_tool", serde_json::json!({}))]),
                final_text_response("done"),
            ],
            requests.clone(),
        );
        let executor = MockExecutor::new()
            .add_result(
                "view_image",
                ActionResult {
                    success: true,
                    data: serde_json::json!({"viewed": "a.png"}),
                    images: vec!["data:image/png;base64,QUJD".to_string()],
                    ..Default::default()
                },
            )
            .add_result("test_tool", successful_action_result());
        let engine = SkillEngine::new(Box::new(llm), Box::new(executor), 5);
        engine.run("system", "look", "test-model").await.unwrap();

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(!has_image(&requests[0]));
        assert!(has_image(&requests[1]), "next request must carry the image");
        assert!(has_image(&requests[2]), "image must stay until the turn ends");
        let image_pos = |messages: &[Message]| {
            messages.iter().position(|m| {
                matches!(&m.content, Some(MessageContent::Multi(parts))
                    if parts.iter().any(|p| matches!(p, opencrab_llm_types::ContentPart::ImageUrl { .. })))
            })
        };
        assert_eq!(image_pos(&requests[1]), image_pos(&requests[2]), "same position for cache");
        let second = &requests[1];
        let last = second.last().unwrap();
        assert_eq!(last.role, Role::User);
        let tool_positions: Vec<usize> = second
            .iter()
            .enumerate()
            .filter(|(_, m)| m.role == Role::Tool)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(tool_positions.len(), 2);
        assert!(tool_positions.iter().all(|&i| i < second.len() - 1));
        let tool_json = second[tool_positions[0]].text_content().unwrap();
        assert!(!tool_json.contains("QUJD"), "result JSON must not carry images");
    }
