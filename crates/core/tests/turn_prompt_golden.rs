//! #1149: bounded history reads build the same prompt, byte for byte, as reading the whole
//! session. The expected digest was produced by the code before #1149 (base 4bc6de9) on this same
//! fixture: cold start with start-time compaction, the turn-end snapshot, a steady turn on the
//! snapshot plus delta, compaction that has to page further back than the first tail page, and
//! both history windows (live, and a provisional snapshot with pending rows).

use opencrab_core::context_budget::{assemble_from_snapshot, TurnGovernor};
use opencrab_core::conversation::{
    build_conversation_string_with_waters, build_conversation_string_with_window,
    ConversationWindow, RecentWindow,
};
use opencrab_db::queries::SessionLogRow;
use sha2::{Digest, Sha256};

const AGENT: &str = "agent-golden";
const SESSION: &str = "sess-golden";
const AT: &str = "2026-12-01T09:30:00+00:00";

fn row(
    log_type: &str,
    speaker: Option<&str>,
    content: String,
    meta: Option<String>,
) -> SessionLogRow {
    SessionLogRow {
        id: None,
        agent_id: AGENT.into(),
        session_id: SESSION.into(),
        log_type: log_type.into(),
        content,
        speaker_id: speaker.map(str::to_string),
        turn_number: None,
        metadata_json: meta,
        created_at: Some(AT.into()),
    }
}

fn put(conn: &rusqlite::Connection, r: SessionLogRow) {
    opencrab_db::queries::insert_session_log_at(conn, &r, AT).unwrap();
}

fn call(i: usize) -> SessionLogRow {
    let calls = serde_json::json!([{
        "id": format!("tc-{i}"),
        "function": {"name": "lookup", "arguments": format!("{{\"q\":\"item {i} detail text\"}}")}
    }]);
    row(
        "tool_call",
        Some(AGENT),
        format!("call {i}"),
        Some(serde_json::json!({"tool_calls_json": calls.to_string()}).to_string()),
    )
}

fn result(i: usize, body: String) -> SessionLogRow {
    row(
        "tool_result",
        Some(AGENT),
        body,
        Some(serde_json::json!({"tool_call_id": format!("tc-{i}")}).to_string()),
    )
}

/// Rounds of user speech, the agent's reply and tool exchanges, with the row kinds the renderer
/// treats specially: an unresolved call near the start, duplicated spawn acks, a subtask
/// completion, a cancelled call, evaluation rows and heartbeat scaffolding (not retained).
fn seed(conn: &rusqlite::Connection, from: usize, rounds: usize) {
    for i in from..from + rounds {
        let user = format!("user-{}", i % 5);
        let meta = serde_json::json!({
            "external_origin": format!("origin-{i}"),
            "external_ref": format!("ref-{i}"),
            "user_name": format!("Name {}", i % 5),
            "owner": i % 5 == 0,
        });
        put(
            conn,
            row(
                "speech",
                Some(&user),
                format!("question {i} about the plan"),
                Some(meta.to_string()),
            ),
        );
        put(
            conn,
            row(
                "speech",
                Some(AGENT),
                format!("answer {i}, looking it up"),
                None,
            ),
        );
        put(conn, call(i));
        match i % 9 {
            1 if i < 10 => {} // left unresolved: its exchange group must always be kept
            4 => {
                let ack =
                    serde_json::json!({"status": "spawned", "subtask_id": format!("sub-{i}")})
                        .to_string();
                put(conn, result(i, ack.clone()));
                put(conn, result(i, ack));
                let done = serde_json::json!({
                    "type": "subtask_completed",
                    "subtask_id": format!("sub-{i}"),
                    "result": format!("subtask {i} finished"),
                });
                put(conn, row("system", None, done.to_string(), None));
            }
            6 => put(
                conn,
                row(
                    "tool_cancelled",
                    None,
                    format!("subtask 'x{i}' was cancelled"),
                    Some(serde_json::json!({"tool_call_id": format!("tc-{i}")}).to_string()),
                ),
            ),
            _ => put(
                conn,
                result(i, format!("result {i}: {}", "data ".repeat(i % 7 + 1))),
            ),
        }
        if i % 11 == 0 {
            put(
                conn,
                row("evaluation", Some("evaluator"), format!("score {i}"), None),
            );
            put(
                conn,
                row(
                    "system",
                    Some("heartbeat"),
                    "[heartbeat] prompt".into(),
                    None,
                ),
            );
        }
    }
}

fn turn_end(conn: &rusqlite::Connection, high: usize, low: usize) -> String {
    let assembled = assemble_from_snapshot(conn, SESSION, AGENT).unwrap();
    let bridge = opencrab_core::context_budget::load_bridge_lines(conn, AGENT, SESSION).unwrap();
    let (h, l) =
        opencrab_core::conversation::conversation_history_waters(conn, SESSION, AGENT, high, low);
    let out = TurnGovernor::new(h, l)
        .with_bridge(bridge)
        .finish_turn(
            conn,
            SESSION,
            &assembled.history,
            assembled.through_log_id,
            &assembled.text,
        )
        .unwrap();
    format!(
        "{}|{}|{:?}|{}",
        assembled.text, out.text, out.through_log_id, out.fired
    )
}

fn transcript() -> String {
    let mut parts = Vec::new();
    // Large waters: the first tail page does not reach a cut, so compaction pages back.
    let conn = opencrab_db::init_memory().unwrap();
    seed(&conn, 0, 900);
    parts.push(
        build_conversation_string_with_waters(&conn, SESSION, AGENT, 60_000, 30_000, false)
            .unwrap(),
    );
    // Small waters: start-time compaction cuts within the first page.
    parts.push(
        build_conversation_string_with_waters(&conn, SESSION, AGENT, 3_000, 1_500, false).unwrap(),
    );
    parts.push(turn_end(&conn, 3_000, 1_500));
    seed(&conn, 900, 3);
    parts.push(
        build_conversation_string_with_waters(&conn, SESSION, AGENT, 3_000, 1_500, false).unwrap(),
    );
    parts.push(turn_end(&conn, 3_000, 1_500));
    for speech_rows in [1, 7, 30, 100_000] {
        parts.push(
            build_conversation_string_with_window(
                &conn,
                SESSION,
                AGENT,
                3_000,
                1_500,
                false,
                Some(ConversationWindow {
                    speech_rows,
                    rows: RecentWindow::Live,
                }),
            )
            .unwrap(),
        );
    }
    let pending = vec![
        row("speech", Some("user-2"), "pending question".into(), None),
        row("speech", Some(AGENT), "pending prelude".into(), None),
    ];
    for speech_rows in [1, 2, 3, 30] {
        parts.push(
            build_conversation_string_with_window(
                &conn,
                SESSION,
                AGENT,
                3_000,
                1_500,
                false,
                Some(ConversationWindow {
                    speech_rows,
                    rows: RecentWindow::Snapshot {
                        high_water: 1_200,
                        pending: &pending,
                    },
                }),
            )
            .unwrap(),
        );
    }
    parts.join("\n=====\n")
}

#[test]
fn bounded_reads_build_the_same_prompt_as_whole_session_reads() {
    let text = transcript();
    let digest: String = Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    eprintln!("#1149 golden digest {digest} ({} bytes)", text.len());
    if let Ok(path) = std::env::var("OPENCRAB_GOLDEN_DUMP") {
        std::fs::write(path, &text).unwrap();
    }
    assert_eq!(digest, EXPECTED, "prompt changed");
}

/// Digest of [`transcript`] produced by the code before #1149 (base 4bc6de9).
const EXPECTED: &str = "197668d5c451c346e9eeb7ba61b9f82d4daa7f49e63afe1ab16c7ecc4c3b1d8e";
