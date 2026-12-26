use anyhow::Result;
use rusqlite::{params, params_from_iter, Connection};
use serde::{Deserialize, Serialize};

#[allow(unused_imports)]
use super::*;

// ============================================
// LLM Logs
// ============================================

fn empty_provider_tool_history() -> String {
    "{}".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmLogRow {
    pub id: String,
    pub agent_id: String,
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub prompt: String,
    pub response: String,
    pub tool_calls: Option<String>,
    pub latency_ms: Option<i64>,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub error_code: Option<String>,
    pub error_body: Option<String>,
    pub requested_at: Option<String>,
    pub trigger_message_id: Option<String>,
    pub is_bot_iteration: bool,
    pub cache_read_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    #[serde(default = "empty_provider_tool_history")]
    pub provider_tool_history: String,
    pub created_at: String,
}

pub fn insert_llm_log(conn: &Connection, row: &LlmLogRow) -> Result<()> {
    conn.execute(
        "INSERT INTO llm_logs (id, agent_id, session_id, model, prompt, response, tool_calls, latency_ms, prompt_tokens, completion_tokens, total_tokens, error_code, error_body, requested_at, trigger_message_id, is_bot_iteration, cache_read_tokens, cache_creation_tokens, provider_tool_history, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
        params![
            row.id,
            row.agent_id,
            row.session_id,
            row.model,
            row.prompt,
            row.response,
            row.tool_calls,
            row.latency_ms,
            row.prompt_tokens,
            row.completion_tokens,
            row.total_tokens,
            row.error_code,
            row.error_body,
            row.requested_at,
            row.trigger_message_id,
            row.is_bot_iteration,
            row.cache_read_tokens,
            row.cache_creation_tokens,
            row.provider_tool_history,
            row.created_at,
        ],
    )?;
    Ok(())
}

pub fn get_llm_log(conn: &Connection, agent_id: &str, id: &str) -> Result<Option<LlmLogRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, agent_id, session_id, model, prompt, response, tool_calls,
                latency_ms, prompt_tokens, completion_tokens, total_tokens,
                error_code, error_body, requested_at, trigger_message_id,
                is_bot_iteration, cache_read_tokens, cache_creation_tokens,
                provider_tool_history, created_at
         FROM llm_logs WHERE agent_id = ?1 AND id = ?2",
    )?;
    let mut rows = stmt.query(params![agent_id, id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    Ok(Some(LlmLogRow {
        id: row.get(0)?,
        agent_id: row.get(1)?,
        session_id: row.get(2)?,
        model: row.get(3)?,
        prompt: row.get(4)?,
        response: row.get(5)?,
        tool_calls: row.get(6)?,
        latency_ms: row.get(7)?,
        prompt_tokens: row.get(8)?,
        completion_tokens: row.get(9)?,
        total_tokens: row.get(10)?,
        error_code: row.get(11)?,
        error_body: row.get(12)?,
        requested_at: row.get(13)?,
        trigger_message_id: row.get(14)?,
        is_bot_iteration: row
            .get::<_, i64>(15)
            .map(|value| value != 0)
            .unwrap_or(false),
        cache_read_tokens: row.get(16)?,
        cache_creation_tokens: row.get(17)?,
        provider_tool_history: row.get(18)?,
        created_at: row.get(19)?,
    }))
}

pub fn list_llm_logs(conn: &Connection, agent_id: &str, limit: i64) -> Result<Vec<LlmLogRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, agent_id, session_id, model, prompt, response, tool_calls,
                latency_ms, prompt_tokens, completion_tokens, total_tokens,
                error_code, error_body, requested_at, trigger_message_id,
                is_bot_iteration, cache_read_tokens, cache_creation_tokens,
                provider_tool_history, created_at
         FROM llm_logs
         WHERE agent_id = ?1
         ORDER BY created_at DESC
         LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![agent_id, limit], |row| {
        Ok(LlmLogRow {
            id: row.get(0)?,
            agent_id: row.get(1)?,
            session_id: row.get(2)?,
            model: row.get(3)?,
            prompt: row.get(4)?,
            response: row.get(5)?,
            tool_calls: row.get(6)?,
            latency_ms: row.get(7)?,
            prompt_tokens: row.get(8)?,
            completion_tokens: row.get(9)?,
            total_tokens: row.get(10)?,
            error_code: row.get(11)?,
            error_body: row.get(12)?,
            requested_at: row.get(13)?,
            trigger_message_id: row.get(14)?,
            is_bot_iteration: row.get::<_, i64>(15).map(|v| v != 0).unwrap_or(false),
            cache_read_tokens: row.get(16)?,
            cache_creation_tokens: row.get(17)?,
            provider_tool_history: row.get(18)?,
            created_at: row.get(19)?,
        })
    })?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmLogStatRow {
    pub date: String,
    pub count: i64,
    pub total_tokens: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub avg_latency_ms: f64,
    pub error_count: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
}

pub fn llm_logs_stats(conn: &Connection, agent_id: &str, days: i64) -> Result<Vec<LlmLogStatRow>> {
    let sql = "SELECT date(COALESCE(requested_at, created_at)) as date,
               COUNT(*) as count,
               COALESCE(SUM(total_tokens),0) as total_tokens,
               COALESCE(SUM(prompt_tokens),0) as prompt_tokens,
               COALESCE(SUM(completion_tokens),0) as completion_tokens,
               COALESCE(AVG(latency_ms),0) as avg_latency_ms,
               COUNT(CASE WHEN error_code IS NOT NULL THEN 1 END) as error_count,
               COALESCE(SUM(cache_read_tokens),0) as cache_read_tokens,
               COALESCE(SUM(cache_creation_tokens),0) as cache_creation_tokens
        FROM llm_logs
        WHERE agent_id = ?1
          -- #537: 両辺を julianday() で数値化してから比較する。左辺
          -- COALESCE(requested_at, created_at) は RFC3339（`...T...Z`）と
          -- `datetime('now')`（`... ...` = 空白区切り。created_at の DEFAULT）が
          -- 混在しうる（list_llm_log_months の doc 参照）。右辺 datetime('now', ?2)
          -- は常に空白区切りなので、生文字列比較では 11 文字目で `'T'`(0x54) >
          -- `' '`(0x20) となり、境界日の行が時刻に関係なく素通りして過剰計上される。
          -- julianday() は T/空白どちらの形式も実時刻へ解釈するため、真の時刻境界で
          -- 比較できる（解釈不能な値だけが NULL となり脱落するが、本番の全形式は解釈可能）。
          AND julianday(COALESCE(requested_at, created_at)) >= julianday('now', ?2)
        GROUP BY date(COALESCE(requested_at, created_at))
        ORDER BY date ASC";
    let days_param = format!("-{} days", days);
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params![agent_id, days_param], |row| {
        Ok(LlmLogStatRow {
            date: row.get(0)?,
            count: row.get(1)?,
            total_tokens: row.get(2)?,
            prompt_tokens: row.get(3)?,
            completion_tokens: row.get(4)?,
            avg_latency_ms: row.get(5)?,
            error_count: row.get(6)?,
            cache_read_tokens: row.get(7)?,
            cache_creation_tokens: row.get(8)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.into())
}

// ============================================
// LLM Logs アーカイブ（#337: 古いログを zip へ書き出して DB から外す）
// ============================================

/// `llm_logs` に存在する月（`YYYY-MM`）の一覧と各月の行数を、古い順に返す。
///
/// 月はタイムスタンプ `COALESCE(requested_at, created_at)` の先頭 7 文字で決める。
/// `substr` を使うのは RFC3339（`...T...+00:00`）と `datetime('now')` 形式
/// （`... ...`）が混在しても先頭 7 文字は常に `YYYY-MM` で安定なため
/// （`strftime` はタイムゾーン付き文字列で揺れうる）。両方 NULL の行は除外する。
pub fn list_llm_log_months(conn: &Connection) -> Result<Vec<(String, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT substr(COALESCE(requested_at, created_at), 1, 7) AS ym, COUNT(*) AS cnt
         FROM llm_logs
         WHERE COALESCE(requested_at, created_at) IS NOT NULL
         GROUP BY ym
         ORDER BY ym ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.into())
}

/// 指定月（`YYYY-MM`）に属する `llm_logs` 行の **id だけ**を、時刻昇順（同時刻は id 昇順）で返す。
///
/// アーカイブ時に「書き出す行」を確定させるための読み出し。本文（プロンプト全文）は
/// 1 か月で数 GB になるので、ここでは id だけを持ち、本文は [`list_llm_logs_by_ids`] で
/// 少しずつ読む（D-1165）。**検証後にこの id だけ**を削除する（月の述語で消さない）。
pub fn list_llm_log_ids_for_month(conn: &Connection, month: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT id FROM llm_logs
         WHERE substr(COALESCE(requested_at, created_at), 1, 7) = ?1
         ORDER BY COALESCE(requested_at, created_at) ASC, id ASC",
    )?;
    let rows = stmt.query_map(params![month], |row| row.get::<_, String>(0))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.into())
}

/// 指定 id 群の `llm_logs` 行を、**渡した id の順**で返す（無くなった id は飛ばす）。
///
/// アーカイブが本文を少しずつ読むための読み出し（D-1165）。呼び出し側が件数を絞る。
pub fn list_llm_logs_by_ids(conn: &Connection, ids: &[String]) -> Result<Vec<LlmLogRow>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT id, agent_id, session_id, model, prompt, response, tool_calls,
                latency_ms, prompt_tokens, completion_tokens, total_tokens,
                error_code, error_body, requested_at, trigger_message_id,
                is_bot_iteration, cache_read_tokens, cache_creation_tokens,
                provider_tool_history, created_at
         FROM llm_logs WHERE id IN ({placeholders})"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut found: std::collections::HashMap<String, LlmLogRow> = stmt
        .query_map(params_from_iter(ids.iter()), |row| {
            Ok(LlmLogRow {
                id: row.get(0)?,
                agent_id: row.get(1)?,
                session_id: row.get(2)?,
                model: row.get(3)?,
                prompt: row.get(4)?,
                response: row.get(5)?,
                tool_calls: row.get(6)?,
                latency_ms: row.get(7)?,
                prompt_tokens: row.get(8)?,
                completion_tokens: row.get(9)?,
                total_tokens: row.get(10)?,
                error_code: row.get(11)?,
                error_body: row.get(12)?,
                requested_at: row.get(13)?,
                trigger_message_id: row.get(14)?,
                is_bot_iteration: row.get::<_, i64>(15).map(|v| v != 0).unwrap_or(false),
                cache_read_tokens: row.get(16)?,
                cache_creation_tokens: row.get(17)?,
                provider_tool_history: row.get(18)?,
                created_at: row.get(19)?,
            })
        })?
        .map(|r| r.map(|row| (row.id.clone(), row)))
        .collect::<Result<_, _>>()?;
    Ok(ids.iter().filter_map(|id| found.remove(id)).collect())
}

/// 指定 id 群の `llm_logs` 行を**単一トランザクション**で削除し、削除件数を返す。
///
/// - 途中で失敗したらトランザクションごと巻き戻る（部分削除しない = DB が壊れない）。
/// - SQLite の変数上限を避けるためチャンク分割するが、**全チャンクを 1 つの
///   トランザクションに包む**ので原子性は保たれる。
/// - 月の述語ではなく**渡された id だけ**を消すので、書き出して検証済みでない行を
///   巻き込まない（アーカイブ後に挿入された同月の新しい行は残る）。
pub fn delete_llm_logs_by_ids(conn: &mut Connection, ids: &[String]) -> Result<usize> {
    if ids.is_empty() {
        return Ok(0);
    }
    let tx = conn.transaction()?;
    let mut deleted = 0usize;
    for chunk in ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!("DELETE FROM llm_logs WHERE id IN ({placeholders})");
        deleted += tx.execute(&sql, params_from_iter(chunk.iter()))?;
    }
    tx.commit()?;
    Ok(deleted)
}

#[cfg(test)]
mod archive_query_tests {
    use super::*;

    fn insert(conn: &Connection, id: &str, ts: &str) {
        let row = LlmLogRow {
            id: id.to_string(),
            agent_id: "a1".to_string(),
            session_id: None,
            model: Some("m".to_string()),
            prompt: format!("prompt for {id}"),
            response: format!("response for {id}"),
            tool_calls: None,
            latency_ms: None,
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: None,
            error_code: None,
            error_body: None,
            requested_at: Some(ts.to_string()),
            trigger_message_id: None,
            is_bot_iteration: false,
            cache_read_tokens: None,
            cache_creation_tokens: None,
            provider_tool_history: "{}".to_string(),
            created_at: ts.to_string(),
        };
        insert_llm_log(conn, &row).unwrap();
    }

    #[test]
    fn months_are_grouped_and_ordered() {
        let conn = crate::init_memory().unwrap();
        insert(&conn, "a", "2026-03-21T10:00:00+00:00");
        insert(&conn, "b", "2026-03-25T10:00:00+00:00");
        insert(&conn, "c", "2026-05-01T00:00:00+00:00");
        let months = list_llm_log_months(&conn).unwrap();
        assert_eq!(
            months,
            vec![("2026-03".to_string(), 2), ("2026-05".to_string(), 1)]
        );
    }

    #[test]
    fn rows_for_month_are_scoped() {
        let conn = crate::init_memory().unwrap();
        insert(&conn, "a", "2026-03-21T10:00:00+00:00");
        insert(&conn, "b", "2026-04-02T10:00:00+00:00");
        insert(&conn, "c", "2026-03-01T10:00:00+00:00");
        let ids = list_llm_log_ids_for_month(&conn, "2026-03").unwrap();
        assert_eq!(ids, vec!["c".to_string(), "a".to_string()]);
        // 本文は渡した id の順で返り、無い id は飛ばす。
        let rows =
            list_llm_logs_by_ids(&conn, &["a".to_string(), "zz".to_string(), "c".to_string()])
                .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, "a");
        assert_eq!(rows[0].prompt, "prompt for a");
        assert_eq!(rows[1].id, "c");
    }

    #[test]
    fn delete_by_ids_removes_only_listed_and_is_atomic() {
        let mut conn = crate::init_memory().unwrap();
        insert(&conn, "a", "2026-03-21T10:00:00+00:00");
        insert(&conn, "b", "2026-03-22T10:00:00+00:00");
        insert(&conn, "c", "2026-04-01T10:00:00+00:00");
        let deleted =
            delete_llm_logs_by_ids(&mut conn, &["a".to_string(), "b".to_string()]).unwrap();
        assert_eq!(deleted, 2);
        let remaining = list_llm_log_months(&conn).unwrap();
        assert_eq!(remaining, vec![("2026-04".to_string(), 1)]);
    }
}

#[cfg(test)]
mod stats_query_tests {
    use super::*;

    /// `now` からの相対時刻を **RFC3339（`...T...Z`）** で作る（本番の `requested_at` と
    /// 同じ形式）。`datetime('now', ?2)` は空白区切りなので、この T 形式の値を入れることで
    /// #537 の「境界日が生文字列比較で素通りする」条件を再現できる。
    fn t_offset(conn: &Connection, modifier: &str) -> String {
        conn.query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?1)",
            params![modifier],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    }

    fn insert_at(conn: &Connection, id: &str, ts: &str) {
        let row = LlmLogRow {
            id: id.to_string(),
            agent_id: "a1".to_string(),
            session_id: None,
            model: Some("m".to_string()),
            prompt: String::new(),
            response: String::new(),
            tool_calls: None,
            latency_ms: Some(10),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
            total_tokens: Some(2),
            error_code: None,
            error_body: None,
            requested_at: Some(ts.to_string()),
            trigger_message_id: None,
            is_bot_iteration: false,
            cache_read_tokens: None,
            cache_creation_tokens: None,
            provider_tool_history: "{}".to_string(),
            created_at: ts.to_string(),
        };
        insert_llm_log(conn, &row).unwrap();
    }

    fn total_count(conn: &Connection, days: i64) -> i64 {
        llm_logs_stats(conn, "a1", days)
            .unwrap()
            .iter()
            .map(|r| r.count)
            .sum()
    }

    /// #537 の中核: 境界日の行が**時刻**で正しく切られる。
    ///
    /// days=1 の境界は `datetime('now','-1 day')`（空白区切り）。左辺は T 形式なので、
    /// 旧実装の生文字列比較では 11 文字目で `'T'` > `' '` となり、**境界の 1 秒前**の
    /// 行（`-86401 秒`）まで素通りして過剰計上していた。julianday() 化で実時刻境界に
    /// なり、境界より前は除外・境界以降は算入される。
    #[test]
    fn boundary_is_compared_by_real_time_not_lexically() {
        let conn = crate::init_memory().unwrap();
        // days=1 の境界 = now-86400 秒。
        insert_at(&conn, "old", &t_offset(&conn, "-259200 seconds")); // 3 日前: 除外
        insert_at(&conn, "just_before", &t_offset(&conn, "-86401 seconds")); // 境界の 1 秒前: 除外（旧実装のバグ行）
        insert_at(&conn, "just_after", &t_offset(&conn, "-86399 seconds")); // 境界の 1 秒後: 算入
        insert_at(&conn, "recent", &t_offset(&conn, "-3600 seconds")); // 1 時間前: 算入

        // 修正後: 直近 1 日は just_after と recent の 2 行だけ。
        // 旧実装なら just_before も混じって 3 行になる（この assert が回帰ガード）。
        assert_eq!(
            total_count(&conn, 1),
            2,
            "境界の 1 秒前の行が時刻を無視して算入されている（#537 の過剰計上）"
        );

        // より広い窓（30 日）では 3 日前の old も含め全 4 行が入る（期間パラメタが効く）。
        assert_eq!(total_count(&conn, 30), 4);
    }

    /// 空白区切り（`datetime('now')` = created_at の DEFAULT 形式）の行も、T 形式の
    /// 境界と同様に実時刻で比較される（julianday() は両形式を解釈する）。左辺の形式に
    /// 依存しないことの回帰ガード。
    #[test]
    fn space_separated_timestamps_are_also_bounded_by_time() {
        let conn = crate::init_memory().unwrap();
        let space_before: String = conn
            .query_row(
                "SELECT datetime('now', ?1)", // 空白区切り
                params!["-86401 seconds"],
                |r| r.get(0),
            )
            .unwrap();
        let space_after: String = conn
            .query_row(
                "SELECT datetime('now', ?1)",
                params!["-3600 seconds"],
                |r| r.get(0),
            )
            .unwrap();
        insert_at(&conn, "sb", &space_before); // 境界前: 除外
        insert_at(&conn, "sa", &space_after); // 境界内: 算入
        assert_eq!(total_count(&conn, 1), 1);
    }
}
