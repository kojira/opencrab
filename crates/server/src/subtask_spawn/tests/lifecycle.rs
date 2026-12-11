/// **#175 S4 の主目的**: Discord を通さない経路（web / REST 相当 = inner gateway なし）
/// から `spawn_subtask` が動き、完了が親セッションログへ着地する。
///
/// 旧実装は Discord ゲートウェイにしか無く、REST は LLM クライアントとして `None` を
/// 渡していたため「no LLM client available」で必ず失敗していた。
///
/// #450: 「spawn 直後は登録簿に載っている」assert は、子が即完了して registry から
/// remove した後に親が assert する競合を塞げていなかった（`:233-` の開始ゲートは
/// 「親 insert より先に子が remove しない」順序しか保証しない）。ここでは
/// **完了を `gate` の合図まで遅延**させ、親が登録を確認し終えるまで子が決着できない
/// ようにして順序を固定する（`sleep` で隠さない）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_subtask_runs_and_settles_without_discord() {
    // 子の完了ゲート。親が登録を確認するまで `true` を送らない。
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    let state = state_with_gated_llm("sub-engine done", gate_rx);
    let reg = registry();
    let sink = Arc::new(OrderCheckingSink::new(state.db.clone()));
    let actions = SystemGatewayActions::new(
        state.clone(),
        None, // inner gateway 無し（= web / REST / Nostr 経路）
        Some(reg.clone()),
        Some(sink.clone() as Arc<dyn SubtaskCompletionSink>),
    );

    let res = actions
        .execute(
            "spawn_subtask",
            &json!({ "task": "調べ物をする", "label": "job" }),
            &parent_ctx("web-parent-1"),
        )
        .await;
    assert!(res.success, "spawn_subtask: {:?}", res.error);
    let subtask_id = spawned_id(&res);

    // spawn は即座に返り、走行中エントリが共有登録簿に載っている。子はまだ `gate` の
    // 合図待ちで settle できないため、この確認は競合なく成立する（#450）。ここで登録が
    // 無ければ本物の退行（spawn したのに登録されない）＝赤になる。
    assert_eq!(res.data.as_ref().unwrap()["status"], "spawned");
    assert!(
        reg.contains_key(&subtask_id),
        "spawn 直後は登録簿に載っていなければならない"
    );
    // 親セッションログに subtask_spawned が残る。
    assert!(has_log_of_type(
        &state.db,
        "web-parent-1",
        "subtask_spawned"
    ));

    // 登録を確認したので、子の完了を許可する。
    gate_tx
        .send(true)
        .expect("gate receiver は sub-run が保持している");

    // 決着を待つ。
    assert!(
        wait_until(|| !sink.seen().is_empty()).await,
        "完了通知が届かない"
    );
    let seen = sink.seen();
    assert_eq!(seen.len(), 1, "決着通知はちょうど 1 本: {seen:?}");
    assert_eq!(seen[0].0, SettleKind::Completed);
    assert_eq!(seen[0].1, "completed", "sub-engine は正常終了する");
    // **順序契約**: sink が呼ばれた時点で完了本文は既に DB へ永続化されている。
    assert!(seen[0].2, "順序契約違反: DB 永続化より先に sink が発火した");

    assert_eq!(
        completed_result(&state.db, "web-parent-1").as_deref(),
        Some("sub-engine done"),
        "完了本文が親セッションログへ着地する"
    );
    // 決着後は登録簿から消える。
    assert!(!reg.contains_key(&subtask_id));
}

/// **停止の到達性**: spawn した subtask は、同じ `SystemGatewayActions` の
/// `cancel_subtask` が引く**同一の登録簿**に入る。別の登録簿へ入れると not found。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawned_subtask_is_cancellable_through_the_shared_registry() {
    let state = state_with_stub_llm("never", true);
    let reg = registry();
    let sink = Arc::new(OrderCheckingSink::new(state.db.clone()));
    let actions = SystemGatewayActions::new(
        state.clone(),
        None,
        Some(reg.clone()),
        Some(sink.clone() as Arc<dyn SubtaskCompletionSink>),
    );

    let res = actions
        .execute(
            "spawn_subtask",
            &json!({ "task": "終わらない仕事", "label": "endless" }),
            &parent_ctx("web-parent-1"),
        )
        .await;
    assert!(res.success, "spawn_subtask: {:?}", res.error);
    let subtask_id = spawned_id(&res);

    // 親セッションから停止できる。
    let cancelled = actions
        .execute(
            "cancel_subtask",
            &json!({ "subtask_id": subtask_id }),
            &parent_ctx("web-parent-1"),
        )
        .await;
    assert!(
        cancelled.success,
        "spawn した subtask は同一登録簿から停止できなければならない: {:?}",
        cancelled.error
    );
    assert!(!reg.contains_key(&subtask_id), "停止後は登録簿から消える");
    assert!(has_log_of_type(
        &state.db,
        "web-parent-1",
        "subtask_spawned"
    ));

    // 停止は `on_subtask_cancelled`（resume しない別メソッド）で通知される。
    let seen = sink.seen();
    assert_eq!(seen.len(), 1, "停止通知は 1 本: {seen:?}");
    assert_eq!(seen[0].0, SettleKind::Cancelled);

    // 二重決着しない: 完了ログは着地しない（止めたのに返信が届くのを防ぐ）。
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        !has_log_of_type(&state.db, "web-parent-1", "subtask_completed"),
        "停止した subtask の完了ログが着地してはならない"
    );
}

/// #298/#333: spawn した subtask は**親ターンの呼び出し元**を登録簿に持つ。
///
/// 決着時に `settle_completed` がこれを読んで sink へ渡し、resume が元の権限で走る。
/// #333 以降は sub-engine の実行 caller も同じ親 caller（`parent_caller`）なので、
/// 登録簿の caller は「実行時に見えていた権限」と一致する（resume でズレない）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawned_subtask_records_the_parent_caller() {
    let state = state_with_stub_llm("never", true);
    let reg = registry();
    let actions = SystemGatewayActions::new(state.clone(), None, Some(reg.clone()), None);

    let ctx = GatewayCallContext::new(GatewayCaller::Owner, "agent-x")
        .with_session_id("discord-agent-x-1-2");
    let res = actions
        .execute("spawn_subtask", &json!({ "task": "長い仕事" }), &ctx)
        .await;
    assert!(res.success, "spawn_subtask: {:?}", res.error);

    let subtask_id = spawned_id(&res);
    let entry = reg.get(&subtask_id).expect("登録簿に載る");
    assert_eq!(
        entry.caller,
        opencrab_actions::CallerIdentity::Owner,
        "親ターンの呼び出し元が登録簿に保持されていない（resume で降格する）"
    );
    entry.abort_handle.abort();
}

/// 昇格経路にはしない: 親が `Agent` なら登録簿の caller も `Agent`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawned_subtask_does_not_escalate_agent_callers() {
    let state = state_with_stub_llm("never", true);
    let reg = registry();
    let actions = SystemGatewayActions::new(state.clone(), None, Some(reg.clone()), None);

    let res = actions
        .execute(
            "spawn_subtask",
            &json!({ "task": "長い仕事" }),
            &parent_ctx("web-parent-1"),
        )
        .await;
    assert!(res.success, "{:?}", res.error);
    let subtask_id = spawned_id(&res);
    let entry = reg.get(&subtask_id).expect("登録簿に載る");
    assert_eq!(entry.caller, opencrab_actions::CallerIdentity::Agent);
    entry.abort_handle.abort();
}

/// #333 の本丸: sub-engine の**実行 caller** が親ターンの caller を継承すること、
/// および `spawn_subtask` 経由の迂回が閉じること。
///
/// sub-run に owner_only（#330）の `ws_read` を実際に呼ばせ、その結果で実行 caller を観測する
/// （D-1056 以降、ツール一覧は caller に依らず同じなので一覧では判別できない）。
/// - **親 Owner → サブ Owner**: `ws_read` が owner ゲートを通る（実装作業が死なない）。
/// - **親 Agent（外部由来ターン相当）→ サブ Agent**: owner ゲートで拒否される
///   （`spawn_subtask` を挟んでローカル操作へ昇格する迂回路の封鎖）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sub_engine_inherits_parent_caller_and_closes_spawn_bypass() {
    let seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let state = state_with_shell_and_capture(seen.clone());
    let reg = registry();
    let actions = SystemGatewayActions::new(state.clone(), None, Some(reg.clone()), None);

    // --- 親 Owner ---
    let owner_ctx =
        GatewayCallContext::new(GatewayCaller::Owner, "agent-x").with_session_id("sub-owner-1");
    let res = actions
        .execute("spawn_subtask", &json!({ "task": "t" }), &owner_ctx)
        .await;
    assert!(res.success, "spawn(owner): {:?}", res.error);
    assert!(
        wait_until(|| seen.lock().unwrap().len() >= 2).await,
        "親 Owner の sub-run が ws_read 結果まで進まない"
    );
    let owner_result = seen.lock().unwrap()[1][0].clone();
    assert!(
        owner_result.starts_with("tool_result:") && !owner_result.contains("requires owner"),
        "親 Owner のサブ run で ws_read が owner ゲートに落ちた（継承されていない / #333）: {owner_result}"
    );

    // 観測を混ぜないよう、次の spawn の前に走行中サブを止めて登録簿を空にする。
    let owner_calls = seen.lock().unwrap().len();
    for id in reg.iter().map(|e| e.key().clone()).collect::<Vec<_>>() {
        if let Some(e) = reg.get(&id) {
            e.abort_handle.abort();
        }
    }
    reg.clear();

    // --- 親 Agent（外部由来ターン相当）---
    let agent_ctx =
        GatewayCallContext::new(GatewayCaller::Agent, "agent-x").with_session_id("sub-agent-1");
    let res2 = actions
        .execute("spawn_subtask", &json!({ "task": "t" }), &agent_ctx)
        .await;
    assert!(res2.success, "spawn(agent): {:?}", res2.error);
    assert!(
        wait_until(|| seen.lock().unwrap().len() >= owner_calls + 2).await,
        "親 Agent の sub-run が ws_read 結果まで進まない"
    );
    let agent_result = seen.lock().unwrap()[owner_calls + 1][0].clone();
    assert!(
        agent_result.contains("requires owner"),
        "外部 Agent 親のサブ run で ws_read が owner ゲートを通った = spawn_subtask 迂回が開いている（#333）: {agent_result}"
    );

    for id in reg.iter().map(|e| e.key().clone()).collect::<Vec<_>>() {
        if let Some(e) = reg.get(&id) {
            e.abort_handle.abort();
        }
    }
}

/// セッション必須ガード（fail-closed）: session_id が無い文脈では起動できない。
#[tokio::test]
async fn spawn_subtask_requires_session_context() {
    let state = crate::test_app_state();
    let actions = SystemGatewayActions::new(state, None, Some(registry()), None);
    let ctx = GatewayCallContext::new(GatewayCaller::Agent, "agent-x");
    let res = actions
        .execute("spawn_subtask", &json!({ "task": "t" }), &ctx)
        .await;
    assert!(!res.success);
    assert!(res.error.unwrap().contains("セッション"));
}

/// `task` は必須。
#[tokio::test]
async fn spawn_subtask_requires_task() {
    let state = crate::test_app_state();
    let actions = SystemGatewayActions::new(state, None, Some(registry()), None);
    let res = actions
        .execute("spawn_subtask", &json!({}), &parent_ctx("web-parent-1"))
        .await;
    assert!(!res.success);
    assert!(res.error.unwrap().contains("'task' argument is required"));
}

/// **停止の到達性（fail-closed）**: 登録簿が未配線なら起動しない。走らせてしまうと
/// `cancel_subtask` から到達できない「見えない走行」になる。
#[tokio::test]
async fn spawn_subtask_refuses_without_a_registry() {
    let state = state_with_stub_llm("x", false);
    let actions = SystemGatewayActions::new(state.clone(), None, None, None);
    let res = actions
        .execute(
            "spawn_subtask",
            &json!({ "task": "t" }),
            &parent_ctx("web-parent-1"),
        )
        .await;
    assert!(!res.success, "登録簿が無ければ起動してはならない");
    assert!(res.error.unwrap().contains("登録簿"));
    assert!(!has_log_of_type(
        &state.db,
        "web-parent-1",
        "subtask_spawned"
    ));
}

/// A panic inside the sub-run must still settle the subtask as `error`, leave the registry
/// and notify the parent. Otherwise the parent waits forever and steering goes nowhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn panicking_subtask_settles_as_error() {
    let state = state_with_panicking_llm();
    let reg = registry();
    let sink = Arc::new(OrderCheckingSink::new(state.db.clone()));
    let actions = SystemGatewayActions::new(
        state.clone(),
        None,
        Some(reg.clone()),
        Some(sink.clone() as Arc<dyn SubtaskCompletionSink>),
    );
    let res = actions
        .execute(
            "spawn_subtask",
            &json!({ "task": "調べ物をする", "label": "job" }),
            &parent_ctx("web-parent-panic"),
        )
        .await;
    assert!(res.success, "spawn_subtask: {:?}", res.error);
    let subtask_id = spawned_id(&res);

    assert!(
        wait_until(|| !sink.seen().is_empty()).await,
        "a panicking subtask never settled"
    );
    let seen = sink.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].1, "error");
    let text = completed_result(&state.db, "web-parent-panic").unwrap_or_default();
    assert!(text.contains("panicked"), "completion text: {text}");
    assert!(!reg.contains_key(&subtask_id));
}
