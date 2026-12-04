//! POST /api/agents/{id}/import/openclaw-sessions（D-1156）。id はすべて架空。

use super::*;

fn seed_agent(state: &AppState, id: &str) {
    let conn = state.db.lock().unwrap();
    opencrab_db::queries::upsert_agent(
        &conn,
        &opencrab_db::queries::AgentRow {
            agent_id: id.into(),
            name: "Agent".into(),
            job_title: None,
            organization: None,
            image_url: None,
            persona_name: "agent".into(),
            personality: None,
            instructions: String::new(),
            model: None,
            reasoning_effort: None,
            web_search: None,
            metadata_json: None,
        },
    )
    .unwrap();
}

fn sessions_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let user = serde_json::json!({
        "type": "message",
        "timestamp": "2026-03-01T10:00:00Z",
        "message": {"role": "user", "content": [{"type": "text", "text":
            "Conversation info (untrusted metadata):\n```json\n{\"conversation_label\": \"Guild #general channel id:100000000000001\", \"message_id\": \"m-1\", \"sender_id\": \"200000000000001\"}\n```\n\nこんにちは"}]},
    });
    let reply = serde_json::json!({
        "type": "message",
        "timestamp": "2026-03-01T10:00:10Z",
        "message": {"role": "assistant", "stopReason": "stop",
                    "content": [{"type": "text", "text": "こんにちは！"}]},
    });
    std::fs::write(dir.path().join("s.jsonl"), format!("{user}\n{reply}\n")).unwrap();
    dir
}

fn req(dir: &std::path::Path) -> SessionsImportRequest {
    SessionsImportRequest {
        sessions_dir: dir.to_string_lossy().into(),
        owner_ids: vec!["200000000000001".into()],
        dry_run: false,
    }
}

#[tokio::test]
async fn import_reports_id_and_date_range_and_is_idempotent() {
    let state = crate::test_app_state();
    seed_agent(&state, "a1");
    let dir = sessions_dir();

    let Json(first) = import_openclaw_sessions(
        Path("a1".into()),
        State(state.clone()),
        Json(req(dir.path())),
    )
    .await
    .unwrap();
    assert_eq!(first["inserted"], 2);
    assert_eq!(first["owner_rows"], 1);
    let a = first["id_range"]["first"].as_i64().unwrap();
    assert_eq!(first["id_range"]["last"].as_i64().unwrap(), a + 1);
    assert_eq!(first["date_range"]["first"], "2026-03-01T10:00:00+00:00");
    assert_eq!(first["date_range"]["last"], "2026-03-01T10:00:10+00:00");

    let Json(again) = import_openclaw_sessions(
        Path("a1".into()),
        State(state.clone()),
        Json(req(dir.path())),
    )
    .await
    .unwrap();
    assert_eq!(again["inserted"], 0);
    assert_eq!(again["duplicates"], 2);
}

#[tokio::test]
async fn unknown_agent_and_missing_dir_are_rejected() {
    let state = crate::test_app_state();
    let dir = sessions_dir();
    let err = import_openclaw_sessions(
        Path("nobody".into()),
        State(state.clone()),
        Json(req(dir.path())),
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, StatusCode::NOT_FOUND);

    seed_agent(&state, "a1");
    let err = import_openclaw_sessions(
        Path("a1".into()),
        State(state),
        Json(req(&dir.path().join("missing"))),
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, StatusCode::BAD_REQUEST);
}
