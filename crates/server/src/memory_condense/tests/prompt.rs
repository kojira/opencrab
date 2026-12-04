use super::*;

// --- プロンプト ---

/// D-1112: the condense run states how a turn ends (the conversation prompt's rule).
#[test]
fn prompt_states_how_the_run_ends() {
    let state = crate::test_app_state();
    seed_units(&state, "a1", 3);
    let plan = match decide_condense(&state.db, &cfg(true, 1, 1440), "a1", Utc::now()).unwrap() {
        CondenseDecision::Run(p) => p,
        other => panic!("expected Run, got {other:?}"),
    };
    let sp = build_system_prompt(&plan);
    assert!(sp.contains(crate::process::TURN_COMPLETION_RULES));
    assert!(!sp.contains("declare_done"));
}

fn seed_core(state: &AppState, agent_id: &str, axis: &str, body: &str, src: &str) -> String {
    let conn = state.db.lock().unwrap();
    let now = Utc::now().to_rfc3339();
    opencrab_db::queries::record_memory_core(&conn, agent_id, axis, body, &[src.to_string()], &now)
        .unwrap()
        .node
        .short_id
        .unwrap()
}

/// Seeds a core row directly, bypassing the three-core limit of `record_memory_core`. Production
/// databases hold more than three cores from before the limit; this reproduces them.
fn seed_legacy_core(state: &AppState, agent_id: &str, i: usize, body: &str, src: &str) -> String {
    let conn = state.db.lock().unwrap();
    let now = Utc::now().to_rfc3339();
    let root = opencrab_db::queries::ensure_condensed_root(&conn, agent_id, &now).unwrap();
    let short_id = opencrab_db::queries::next_short_id(&conn, agent_id, "m").unwrap();
    opencrab_db::queries::insert_index_node(
        &conn,
        &IndexNodeRow {
            id: format!("legacy-core-{i}"),
            agent_id: agent_id.to_string(),
            parent_id: Some(root),
            node_type: "meta".to_string(),
            source_type: "condensed".to_string(),
            title: "信条".to_string(),
            summary: body.to_string(),
            start_log_id: None,
            end_log_id: None,
            source_session_id: None,
            date_from: None,
            date_to: None,
            depth: 1,
            child_count: 0,
            token_count: 0,
            created_at: now.clone(),
            updated_at: now,
            short_id: Some(short_id.clone()),
            keywords_json: serde_json::to_string(&[src]).unwrap(),
            summary_refreshed_at: None,
        },
    )
    .unwrap();
    short_id
}

fn plan_for(state: &AppState) -> Box<CondensePlan> {
    match decide_condense(&state.db, &cfg(true, 1, 1440), "a1", Utc::now()).unwrap() {
        CondenseDecision::Run(p) => p,
        other => panic!("expected Run, got {other:?}"),
    }
}

/// D-1153: every run reviews the whole core, so the plan and the prompt carry every existing
/// core (the old limit of 40 hid older cores, which then could never be updated or merged).
#[test]
fn plan_and_prompt_contain_every_existing_core() {
    let state = crate::test_app_state();
    let unit_ids = seed_units(&state, "a1", 3);
    let total = 55;
    let core_ids: Vec<String> = (0..total)
        .map(|i| seed_legacy_core(&state, "a1", i, &format!("原則その{i}"), &unit_ids[0]))
        .collect();
    let plan = plan_for(&state);
    assert_eq!(
        plan.existing_cores.len(),
        total,
        "全件が計画に載る（40 で切らない）"
    );
    let sp = build_system_prompt(&plan);
    for (i, id) in core_ids.iter().enumerate() {
        assert!(
            sp.contains(&format!("[{id}]")),
            "核 {id} がプロンプトに載る"
        );
        assert!(
            sp.contains(&format!("原則その{i}（")),
            "核 {id} の本文が載る"
        );
    }
    assert!(sp.contains(&format!("全 {total} 件")));
}

/// The core line shows the whole body (not a 60-char head) and its source units, so the agent
/// can rewrite and merge cores.
#[test]
fn core_line_shows_full_body_and_sources() {
    let state = crate::test_app_state();
    let unit_ids = seed_units(&state, "a1", 3);
    let long_body = "長い原則。".repeat(30);
    let id = seed_core(&state, "a1", "信条", &long_body, &unit_ids[1]);
    let sp = build_system_prompt(&plan_for(&state));
    assert!(sp.contains(&format!(
        "- [{id}] 信条: {long_body}（根拠: {}）",
        unit_ids[1]
    )));
}

/// D-1153 (owner design): the core is exactly three creeds that pull in different directions and
/// balance like a triangle, written in the positive form, specific and linked to sources; every
/// review asks whether each creed frees or constrains, and checks the balance.
#[test]
fn prompt_states_three_creed_triangle_positive_form_and_freedom_check() {
    let state = crate::test_app_state();
    let unit_ids = seed_units(&state, "a1", 3);
    seed_core(&state, "a1", "試す", "私は新しいものを試す", &unit_ids[0]);
    let sp = build_system_prompt(&plan_for(&state));
    for needle in [
        // 三つの信条の三角形。
        "**ちょうど三つの信条**",
        "**互いに違う方向へ引き合い、三角形のように釣り合う**",
        "何を三つにするかは、あなたが自分の人格と歴史から選びます",
        // 肯定形・固有・根拠・短さ。
        "**肯定形で書きます**",
        "「（こういう場面で）私は〈X〉する。なぜなら〈…〉」",
        "禁止の並びにはしません",
        "sources でリンク",
        "一画面で楽に読める",
        // 新しい経験は書き直しでだけ入る / 覆されたら書き直す。
        "三つのどれかを `update_memory_core` で書き直すことでだけ核に入ります",
        "今あなたが信じていることへ書き直します",
        // 自由か窮屈か / 釣り合い。
        "**自由か、窮屈か**",
        "縛るだけの信条は、あなたを動かす形に書き直します",
        "**釣り合い**",
        "一つの方向が他の二つを犠牲にして育っていないか",
        // 残すもの: でっち上げない・外へ出ない・道具・窓・既存の核。
        "でっち上げないでください",
        "何も変えないのも正しい答え",
        "メッセージ送信・シェル実行・サブタスク起動はしないでください",
        "# 使える道具",
        "# 今回の窓",
        "# すでに刻んだ核（全 1 件",
        "私は新しいものを試す",
    ] {
        assert!(sp.contains(needle), "system prompt must contain: {needle}");
    }
    assert!(sp.contains(&unit_ids[0]));
    // 旧版の「信条と原則」の定義と、「同じ失敗を繰り返さない」を先頭にした例は消した。
    for gone in [
        "信条と原則",
        "同じ失敗を繰り返さない",
        "視点（ノルマではありません）",
        "本当に新しい原則が見えたときだけ",
        "いくつにするかはあなたが決めます",
    ] {
        assert!(!sp.contains(gone), "old prompt text must be gone: {gone}");
    }
    // 1 件しか無いので統合の指示は出ず、足りない分を刻む指示が出る。
    assert!(!sp.contains("三つへの統合"));
    assert!(sp.contains("足りない分を `record_memory_core` で刻み"));

    let task = build_task_message();
    for needle in [
        "ちょうど三つの信条",
        "肯定形",
        "より自由に",
        "他を犠牲にしていないか",
        "NO_REPLY",
    ] {
        assert!(task.contains(needle), "task message must contain: {needle}");
    }
    assert!(!task.contains("信条と原則"));
}

/// Migration: an agent with more than three cores is told to consolidate to exactly three in this
/// run (update three, folding the others in via sources, retract the rest, many per response).
#[test]
fn prompt_instructs_consolidating_to_three_when_more_than_three() {
    let state = crate::test_app_state();
    let unit_ids = seed_units(&state, "a1", 3);
    for i in 0..5 {
        seed_legacy_core(&state, "a1", i, &format!("古い核{i}"), &unit_ids[0]);
    }
    let sp = build_system_prompt(&plan_for(&state));
    for needle in [
        "三つへの統合（いま 5 件 / 三つより多い）",
        "**このランで必ずちょうど三つにまとめます。**",
        "何も変えずに終えないでください",
        "`update_memory_core` でそれぞれを新しい信条に書き直します",
        "**ほかの核の short_id（例 m3）**",
        "残りの核をすべて `retract_memory_core` で取り消します",
        "取り消す核の数だけ retract_memory_core を同時に呼んでください**（2 件なら 2 個の呼び出し",
        "済んだ update と retract は残り、次のランで続きから進みます",
    ] {
        assert!(sp.contains(needle), "system prompt must contain: {needle}");
    }

    // ちょうど三つなら統合の指示は出ない（書き直しでだけ入る）。
    let state3 = crate::test_app_state();
    let u3 = seed_units(&state3, "a1", 3);
    for i in 0..3 {
        seed_core(&state3, "a1", "信条", &format!("核{i}"), &u3[0]);
    }
    let sp3 = build_system_prompt(&plan_for(&state3));
    assert!(!sp3.contains("三つへの統合"));
    assert!(sp3.contains("新しく足すことはできません"));
}
