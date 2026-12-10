// Bounded reads for one turn's conversation (#1149). A turn must not hold a whole session's rows
// in memory: it streams an outline of the session once and reads only the rows it renders.

fn session_log_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionLogRow> {
    Ok(SessionLogRow {
        id: row.get(0)?,
        agent_id: row.get(1)?,
        session_id: row.get(2)?,
        log_type: row.get(3)?,
        content: row.get(4)?,
        speaker_id: row.get(5)?,
        turn_number: row.get(6)?,
        metadata_json: row.get(7)?,
        created_at: row.get(8)?,
    })
}

/// Streams a session's rows with `id <= through_id` in id order, one row at a time, without
/// collecting them. `content` is read only for `system`, `tool_result` and `tool_cancelled` rows;
/// every other row has an empty `content` (the outline needs speakers, types and metadata only).
pub fn for_each_session_log_outline(
    conn: &Connection,
    session_id: &str,
    through_id: i64,
    mut f: impl FnMut(SessionLogRow) -> Result<()>,
) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id, agent_id, session_id, log_type,
                CASE WHEN log_type IN ('system', 'tool_result', 'tool_cancelled')
                     THEN content ELSE '' END,
                speaker_id, turn_number, metadata_json, created_at
         FROM memory_sessions WHERE session_id = ?1 AND id <= ?2 ORDER BY id ASC",
    )?;
    let mut rows = stmt.query(params![session_id, through_id])?;
    while let Some(row) = rows.next()? {
        f(session_log_from_row(row)?)?;
    }
    Ok(())
}

/// At most `limit` of a session's rows with `after_id < id <= through_id`, oldest first (id ASC).
pub fn list_session_logs_between(
    conn: &Connection,
    session_id: &str,
    after_id: i64,
    through_id: i64,
    limit: usize,
) -> Result<Vec<SessionLogRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, agent_id, session_id, log_type, content, speaker_id, turn_number, metadata_json, created_at
         FROM memory_sessions WHERE session_id = ?1 AND id > ?2 AND id <= ?3 ORDER BY id ASC LIMIT ?4",
    )?;
    let rows = stmt.query_map(
        params![session_id, after_id, through_id, limit as i64],
        session_log_from_row,
    )?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// The newest speech row in a session not spoken by `agent_id` (a row without a speaker counts).
pub fn latest_non_agent_speech_log(
    conn: &Connection,
    session_id: &str,
    agent_id: &str,
) -> Result<Option<SessionLogRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, agent_id, session_id, log_type, content, speaker_id, turn_number, metadata_json, created_at
         FROM memory_sessions
         WHERE session_id = ?1 AND log_type = 'speech' AND (speaker_id IS NULL OR speaker_id != ?2)
         ORDER BY id DESC LIMIT 1",
    )?;
    let row = stmt
        .query_map(params![session_id, agent_id], session_log_from_row)?
        .next();
    Ok(row.transpose()?)
}
