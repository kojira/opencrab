//! D-1155: the agent's condensed cores (its three creeds) are in every turn's system prompt.

use super::prompt::build_agent_context;
use opencrab_actions::CallerIdentity;

/// Records one unit for `agent_id` and returns its short id (a core needs a source unit).
fn seed_unit(conn: &rusqlite::Connection, agent_id: &str, i: usize) -> String {
    let now = chrono::Utc::now().to_rfc3339();
    let log_id = opencrab_db::queries::insert_session_log(
        conn,
        &opencrab_db::queries::SessionLogRow {
            id: None,
            agent_id: agent_id.to_string(),
            session_id: format!("s-{i}"),
            log_type: "message".to_string(),
            content: format!("event {i}"),
            speaker_id: None,
            turn_number: None,
            metadata_json: None,
            created_at: None,
        },
    )
    .unwrap();
    opencrab_db::queries::record_memory_unit(
        conn,
        agent_id,
        &format!("unit {i}"),
        "summary",
        log_id,
        log_id,
        Some(&now),
        Some(&now),
        &now,
    )
    .unwrap()
    .short_id
    .unwrap()
}

fn seed_core(conn: &rusqlite::Connection, agent_id: &str, i: usize, axis: &str, body: &str) {
    let src = seed_unit(conn, agent_id, i);
    let now = chrono::Utc::now().to_rfc3339();
    opencrab_db::queries::record_memory_core(conn, agent_id, axis, body, &[src], &now).unwrap();
}

#[test]
fn system_prompt_contains_the_agents_three_cores_axis_and_body() {
    let conn = opencrab_db::init_memory().unwrap();
    seed_core(
        &conn,
        "a1",
        0,
        "誠実さ",
        "わからないことはわからないと言う。",
    );
    seed_core(
        &conn,
        "a1",
        1,
        "好奇心",
        "知らない話題には自分から踏み込む。",
    );
    seed_core(&conn, "a1", 2, "節度", "相手の時間を奪いすぎない。");

    let (prompt, _) = build_agent_context(&conn, "a1", &CallerIdentity::Owner);

    assert_eq!(prompt.matches("## Personality Core").count(), 1, "{prompt}");
    for (axis, body) in [
        ("誠実さ", "わからないことはわからないと言う。"),
        ("好奇心", "知らない話題には自分から踏み込む。"),
        ("節度", "相手の時間を奪いすぎない。"),
    ] {
        assert!(
            prompt.contains(&format!("### {axis}\n{body}")),
            "core {axis} is missing from the system prompt:\n{prompt}"
        );
    }
    // The section sits in the fixed part, before the caller-dependent break.
    let core_at = prompt.find("## Personality Core").unwrap();
    let break_at = prompt
        .find(opencrab_llm_types::SYSTEM_SEGMENT_BREAK)
        .unwrap();
    assert!(core_at < break_at, "{prompt}");
}

#[test]
fn no_section_when_the_agent_has_no_cores() {
    let conn = opencrab_db::init_memory().unwrap();
    let (prompt, _) = build_agent_context(&conn, "a1", &CallerIdentity::Owner);
    assert!(!prompt.contains("## Personality Core"), "{prompt}");
}

#[test]
fn another_agents_cores_never_appear() {
    let conn = opencrab_db::init_memory().unwrap();
    seed_core(
        &conn,
        "a1",
        0,
        "誠実さ",
        "わからないことはわからないと言う。",
    );
    seed_core(&conn, "other", 1, "他人の軸", "他のエージェントの信条。");

    let (prompt, _) = build_agent_context(&conn, "a1", &CallerIdentity::Owner);
    assert!(prompt.contains("### 誠実さ"), "{prompt}");
    assert!(
        !prompt.contains("他人の軸") && !prompt.contains("他のエージェントの信条。"),
        "another agent's core leaked into the prompt:\n{prompt}"
    );

    // An agent with only another agent's cores gets no section at all.
    let (empty, _) = build_agent_context(&conn, "a2", &CallerIdentity::Owner);
    assert!(!empty.contains("## Personality Core"), "{empty}");
}
