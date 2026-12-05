//! POST /api/agents/{id}/import/openclaw-sessions — OpenClaw のセッションログ
//! （`agents/<name>/sessions/`）から過去の会話を、そのエージェントの記録へ本来の日時で入れる
//! （D-1156）。ほかの取り込み（`/import/sync`）と同じく、ローカルのオーナー API。
//!
//! 入れた行は連続した id の塊（中は時刻順）になる。索引・宣言は通常のループでこの塊を読み、
//! 凝縮はユニットを時刻順に見る。古い日付のユニットが凝縮の位置より前に入るので、塊を宣言し
//! 終えたらオーナーが凝縮の再生（`POST /api/agents/{id}/memory/condense/replay`）を流す。

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;

use crate::openclaw_archive;
use crate::AppState;

#[derive(Debug, Deserialize)]
pub struct SessionsImportRequest {
    /// `agents/<name>/sessions` ディレクトリ（サーバーから読めるパス）。
    pub sessions_dir: String,
    /// オーナーとして印を付ける利用者 id（既存行でオーナーと分かる送り主に足す）。
    #[serde(default)]
    pub owner_ids: Vec<String>,
    /// true なら書かずに数えるだけ。
    #[serde(default)]
    pub dry_run: bool,
}

fn error(status: StatusCode, msg: impl ToString) -> (StatusCode, Json<serde_json::Value>) {
    (
        status,
        Json(serde_json::json!({ "error": msg.to_string() })),
    )
}

pub async fn import_openclaw_sessions(
    Path(agent_id): Path<String>,
    State(state): State<AppState>,
    Json(req): Json<SessionsImportRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = std::path::PathBuf::from(&req.sessions_dir);
    if !dir.is_dir() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "sessions_dir is not a directory",
        ));
    }
    let scan =
        openclaw_archive::scan_sessions_dir(&dir).map_err(|e| error(StatusCode::BAD_REQUEST, e))?;
    let speeches = openclaw_archive::to_archived(&scan);
    let opts = opencrab_core::import::ArchiveImportOptions {
        session_prefix: openclaw_archive::session_prefix(&agent_id),
        existing_session_prefix: openclaw_archive::EXISTING_SESSION_PREFIX.to_string(),
        source_tag: openclaw_archive::SOURCE_TAG.to_string(),
        owner_ids: req.owner_ids,
        dry_run: req.dry_run,
    };
    let report = {
        let conn = state
            .db
            .lock()
            .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        let agent = opencrab_db::queries::get_agent(&conn, &agent_id)
            .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        if agent.is_none() {
            return Err(error(StatusCode::NOT_FOUND, "Agent not found"));
        }
        opencrab_core::import::import_archived_speech(&conn, &agent_id, &speeches, &opts)
            .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e))?
    };
    Ok(Json(serde_json::json!({
        "agent_id": agent_id,
        "dry_run": report.dry_run,
        "inserted": report.inserted,
        "duplicates": report.duplicates,
        "owner_rows": report.owner_rows,
        "id_range": { "first": report.first_id, "last": report.last_id },
        "date_range": { "first": report.first_at, "last": report.last_at },
        "places": report.places,
        "scan": scan.stats,
        "next": "index and declare read the block in their normal loop; once declared, run POST /api/agents/{id}/memory/condense/replay",
    })))
}

#[cfg(test)]
#[path = "import_sessions_tests.rs"]
mod tests;
