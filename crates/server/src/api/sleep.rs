//! スリープ棚卸しの監査ログ参照 API（ダッシュボードのスリープ履歴ビュー用）。
//!
//! 層1（構造化監査）は `agent_logs`（context="sleep"）に JSON で保存されている。
//! ここではそれを取り出してパースし、フロントに構造化して返す。生プロンプト/生応答
//! （層2）は `llm_log_ids` 経由で既存の LLM ログ画面から辿れる。

use axum::extract::{Path, State};
use axum::Json;
use serde_json::json;

use crate::AppState;

/// GET /api/agents/{id}/sleep-logs — スリープ棚卸しの履歴（新しい順）。
pub async fn get_sleep_logs(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let conn = match state.db.lock() {
        Ok(c) => c,
        Err(_) => return Json(json!({ "logs": [] })),
    };
    let rows =
        opencrab_db::queries::list_agent_logs(&conn, Some(&id), None, 100).unwrap_or_default();

    let logs: Vec<serde_json::Value> = rows
        .into_iter()
        .filter(|r| r.context == "sleep")
        .map(|r| {
            // message は層1の構造化 JSON。壊れていても created_at は返す。
            let parsed: serde_json::Value =
                serde_json::from_str(&r.message).unwrap_or(serde_json::Value::Null);
            json!({
                "id": r.id,
                "created_at": r.created_at,
                "audit": parsed,
            })
        })
        .collect();

    Json(json!({ "logs": logs }))
}

/// POST /api/agents/{id}/memory/condense/replay — 凝縮の再生（D-1154）をバックグラウンドで始める。
///
/// オーナー操作（ダッシュボードと同じコア REST）。既存の核を取り消し、過去のスリープを今の仕様で
/// 順に走らせる。すぐ返す（202）。同じエージェントの凝縮が走っていれば 409。
/// `[memory_condense] enabled=false` でも走る（明示操作なので）。
pub async fn start_condense_replay(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> (axum::http::StatusCode, Json<serde_json::Value>) {
    let exists = state
        .db
        .lock()
        .ok()
        .and_then(|c| opencrab_db::queries::get_agent(&c, &id).ok().flatten())
        .is_some();
    if !exists {
        return (
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({ "error": "agent not found" })),
        );
    }
    match crate::memory_condense::replay::start_replay(&state, &id) {
        Ok(()) => (
            axum::http::StatusCode::ACCEPTED,
            Json(json!({ "started": true, "agent_id": id })),
        ),
        Err(_) => (
            axum::http::StatusCode::CONFLICT,
            Json(
                json!({ "started": false, "error": "a condense run is in flight for this agent" }),
            ),
        ),
    }
}

/// GET /api/agents/{id}/memory/condense/replay — 再生の状態（このプロセスで始めたもの）。
pub async fn get_condense_replay(
    Path(id): Path<String>,
) -> (axum::http::StatusCode, Json<serde_json::Value>) {
    match crate::memory_condense::replay::replay_status(&id) {
        Some(s) => (axum::http::StatusCode::OK, Json(json!(s))),
        None => (
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({ "error": "no replay started for this agent" })),
        ),
    }
}
