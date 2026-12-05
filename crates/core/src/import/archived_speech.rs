//! 外部の記録から取り出した過去の発言（[`ArchivedSpeech`]）を、そのエージェントの会話の記録
//! （`memory_sessions`）へ本来の日時で入れる（D-1156）。どの外部の形式から来たかは知らない。
//! 形式ごとの読み取りは呼び出し側（server）が持つ。
//!
//! - **セッション**: `<session_prefix><place>`。接頭辞は呼び出し側が、そのエージェントの既存の
//!   セッションに合わせて渡す。いまの会話のセッションとは別にする。会話の組み立ては行 id 順
//!   なので、いまのセッションへ混ぜると過去の発言が「最新」に見えてしまう。
//! - **並び**: 全部の場所の行を時刻順に並べ、1 トランザクションで入れる。取り込んだ範囲は
//!   連続した id の塊になり、その中では id が時刻順になる。
//! - **重複**: このエージェントの同じ場所の既存行（`<existing_session_prefix>…-<place>` の
//!   セッション）と比べ、発言の参照（`external_ref`）が同じか、本文（空白を除く）が同じで時刻の
//!   差が [`SAME_EVENT_WINDOW_MS`] 以内なら入れない。参照は `external_ref` に残すので、もう一度
//!   流しても 1 行も増えない。
//! - **オーナー**: gateway と同じく `metadata.owner = true`。オーナーは、このエージェントの既存行で
//!   `owner` が付いている送り主と、呼び出し側が渡した id。
//!
//! 生ログは消さない・書き換えない（足すだけ）。

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::json;

use crate::history::{self, Event};

/// 同じ出来事とみなす時刻の差（ミリ秒）。以前の取り込みは投稿時刻、外部のエージェントの
/// ログは返事を作り終えた時刻なので、同じ返事でも数十秒ずれる（実測で最大 2 分）。
pub const SAME_EVENT_WINDOW_MS: i64 = 180_000;

/// 誰の発言か。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum ArchivedSpeaker {
    /// 相手。`id` は外部の利用者 id（分からなければ `None`）、`message_ref` は発言の参照。
    Person {
        id: Option<String>,
        name: Option<String>,
        message_ref: Option<String>,
    },
    /// エージェント本人。`reply_to` はそのターンを始めた発言の参照。
    Agent { reply_to: Option<String> },
}

/// 取り込む 1 発言。
#[derive(Debug, Clone, Serialize)]
pub struct ArchivedSpeech {
    /// 発言した場所の id（セッション名の末尾になる）。
    pub place: String,
    /// 場所の表示名（報告用）。
    pub place_name: String,
    pub speaker: ArchivedSpeaker,
    pub text: String,
    /// RFC3339（`DateTime::to_rfc3339()` の表記。DB の他の行と揃える）。
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ArchiveImportOptions {
    /// 新しく入れる行のセッション名の接頭辞（`<session_prefix><place>`）。
    pub session_prefix: String,
    /// 重複を探す既存セッションの接頭辞（`<existing_session_prefix>…-<place>`）。
    pub existing_session_prefix: String,
    /// 取り込んだ行の目印（`metadata.import`）。
    pub source_tag: String,
    /// オーナーとして印を付ける利用者 id（既存行から分かる分に足す）。
    pub owner_ids: Vec<String>,
    /// true なら書かずに数えるだけ。
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PlaceReport {
    pub place: String,
    pub name: String,
    pub session_id: String,
    pub user_rows: usize,
    pub agent_rows: usize,
    pub duplicates: usize,
    pub first_at: Option<String>,
    pub last_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ArchiveImportReport {
    pub agent_id: String,
    pub inserted: usize,
    pub duplicates: usize,
    pub owner_rows: usize,
    /// 入れた行の id の範囲（連続した塊）。
    pub first_id: Option<i64>,
    pub last_id: Option<i64>,
    /// 入れた行の時刻の範囲。
    pub first_at: Option<String>,
    pub last_at: Option<String>,
    pub places: Vec<PlaceReport>,
    pub dry_run: bool,
}

/// `speeches` をエージェント `agent_id` の記録へ入れる。
pub fn import_archived_speech(
    conn: &Connection,
    agent_id: &str,
    speeches: &[ArchivedSpeech],
    opts: &ArchiveImportOptions,
) -> Result<ArchiveImportReport> {
    anyhow::ensure!(
        !opts.session_prefix.is_empty(),
        "session_prefix must not be empty"
    );
    let mut owners = existing_owner_speakers(conn, agent_id)?;
    owners.extend(opts.owner_ids.iter().map(|s| s.trim().to_string()));
    owners.retain(|s| !s.is_empty());
    let names = sender_ids_by_name(speeches);

    let mut by_place: BTreeMap<String, Vec<&ArchivedSpeech>> = BTreeMap::new();
    for m in speeches {
        by_place.entry(m.place.clone()).or_default().push(m);
    }

    let mut planned: Vec<(String, opencrab_db::queries::SessionLogRow)> = Vec::new();
    let mut report = ArchiveImportReport {
        agent_id: agent_id.to_string(),
        dry_run: opts.dry_run,
        ..Default::default()
    };
    for (place, msgs) in &by_place {
        let session_id = format!("{}{place}", opts.session_prefix);
        let mut seen = Existing::load(conn, agent_id, &opts.existing_session_prefix, place)?;
        let mut ch = PlaceReport {
            place: place.clone(),
            name: msgs[0].place_name.clone(),
            session_id: session_id.clone(),
            ..Default::default()
        };
        for m in msgs {
            let ms = epoch_ms(&m.created_at);
            let message_id = match &m.speaker {
                ArchivedSpeaker::Person { message_ref, .. } => message_ref.as_deref(),
                ArchivedSpeaker::Agent { .. } => None,
            };
            if seen.contains(message_id, &m.text, ms) {
                ch.duplicates += 1;
                continue;
            }
            seen.add(message_id, &m.text, ms);
            let row = build_row(agent_id, &session_id, m, &owners, &names, &opts.source_tag);
            if is_owner_row(&row) {
                report.owner_rows += 1;
            }
            match m.speaker {
                ArchivedSpeaker::Person { .. } => ch.user_rows += 1,
                ArchivedSpeaker::Agent { .. } => ch.agent_rows += 1,
            }
            if ch.first_at.is_none() {
                ch.first_at = Some(m.created_at.clone());
            }
            ch.last_at = Some(m.created_at.clone());
            planned.push((m.created_at.clone(), row));
        }
        report.duplicates += ch.duplicates;
        report.places.push(ch);
    }

    // 全部の場所を時刻順に（同時刻は走査順を保つ）。id がこの順に振られる。
    planned.sort_by_key(|p| epoch_ms(&p.0));
    report.inserted = planned.len();
    report.first_at = planned.first().map(|p| p.0.clone());
    report.last_at = planned.last().map(|p| p.0.clone());
    if opts.dry_run || planned.is_empty() {
        return Ok(report);
    }
    let tx = conn.unchecked_transaction()?;
    for (created_at, row) in &planned {
        let id = history::write_row_at(&tx, row, created_at)?;
        report.first_id.get_or_insert(id);
        report.last_id = Some(id);
    }
    tx.commit()?;
    Ok(report)
}

fn build_row(
    agent_id: &str,
    session_id: &str,
    m: &ArchivedSpeech,
    owners: &HashSet<String>,
    names: &HashMap<String, String>,
    source_tag: &str,
) -> opencrab_db::queries::SessionLogRow {
    match &m.speaker {
        ArchivedSpeaker::Person {
            id: sender_id,
            name: sender_name,
            message_ref: message_id,
        } => {
            let speaker = sender_id
                .clone()
                .or_else(|| sender_name.as_ref().and_then(|n| names.get(n).cloned()))
                .or_else(|| sender_name.clone())
                .unwrap_or_else(|| "unknown".to_string());
            let mut meta = json!({
                "source": "external",
                "user_name": sender_name.clone().unwrap_or_default(),
                "session_key": session_id,
                "place_id": m.place,
                "import": source_tag,
            });
            if let Some(mid) = message_id {
                meta["external_ref"] = json!(mid);
            }
            if owners
                .iter()
                .any(|o| crate::owner::is_owner_id(o, &speaker))
            {
                meta[crate::conversation::OWNER_SPEAKER_METADATA] = json!(true);
            }
            Event::InboundSpeech {
                speaker_id: &speaker,
                text: &m.text,
                metadata: Some(meta),
            }
            .row(agent_id, session_id)
        }
        ArchivedSpeaker::Agent { reply_to } => {
            let mut meta = json!({
                "source": "external_response",
                "utterance_kind": "reply",
                "place_id": m.place,
                "import": source_tag,
            });
            if let Some(r) = reply_to {
                meta["reply_to_ref"] = json!(r);
            }
            Event::AgentSpeech {
                text: &m.text,
                metadata: Some(meta),
            }
            .row(agent_id, session_id)
        }
    }
}

fn is_owner_row(row: &opencrab_db::queries::SessionLogRow) -> bool {
    row.metadata_json
        .as_deref()
        .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
        .and_then(|v| {
            v.get(crate::conversation::OWNER_SPEAKER_METADATA)?
                .as_bool()
        })
        .unwrap_or(false)
}

/// 送り主の id が書かれていない発言（溜まった発言の一部）を、同じ名前の発言から補う。
fn sender_ids_by_name(messages: &[ArchivedSpeech]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for m in messages {
        if let ArchivedSpeaker::Person {
            id: Some(id),
            name: Some(name),
            ..
        } = &m.speaker
        {
            map.entry(name.clone()).or_insert_with(|| id.clone());
        }
    }
    map
}

/// このエージェントの既存行で、gateway がオーナーと記録した送り主。
fn existing_owner_speakers(conn: &Connection, agent_id: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT speaker_id FROM memory_sessions
         WHERE agent_id = ?1 AND speaker_id IS NOT NULL AND metadata_json LIKE '%\"owner\":true%'",
    )?;
    let rows = stmt.query_map(params![agent_id], |r| r.get::<_, String>(0))?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// 同じ場所の既存行（重複判定用）。
struct Existing {
    message_ids: HashSet<String>,
    by_text: HashMap<String, Vec<i64>>,
}

impl Existing {
    fn load(conn: &Connection, agent_id: &str, prefix: &str, place: &str) -> Result<Self> {
        let mut stmt = conn.prepare(
            "SELECT content, created_at, metadata_json FROM memory_sessions
             WHERE agent_id = ?1 AND log_type = 'speech'
               AND substr(session_id, 1, length(?2)) = ?2
               AND (session_id = ?2 || ?3
                    OR substr(session_id, -length(?3) - 1) = '-' || ?3)",
        )?;
        let rows = stmt.query_map(params![agent_id, prefix, place], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut me = Self {
            message_ids: HashSet::new(),
            by_text: HashMap::new(),
        };
        for row in rows {
            let (content, created_at, meta) = row?;
            let mid = meta
                .as_deref()
                .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
                .and_then(|v| v.get("external_ref")?.as_str().map(str::to_string));
            me.add(mid.as_deref(), &content, epoch_ms(&created_at));
        }
        Ok(me)
    }

    fn contains(&self, message_id: Option<&str>, text: &str, ms: Option<i64>) -> bool {
        if message_id.is_some_and(|id| self.message_ids.contains(id)) {
            return true;
        }
        let (Some(ms), Some(times)) = (ms, self.by_text.get(&text_key(text))) else {
            return false;
        };
        times.iter().any(|t| (t - ms).abs() <= SAME_EVENT_WINDOW_MS)
    }

    fn add(&mut self, message_id: Option<&str>, text: &str, ms: Option<i64>) {
        if let Some(id) = message_id {
            self.message_ids.insert(id.to_string());
        }
        if let Some(ms) = ms {
            self.by_text.entry(text_key(text)).or_default().push(ms);
        }
    }
}

/// 本文の比較キー（空白の違いを無視する）。
fn text_key(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn epoch_ms(ts: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|t| t.timestamp_millis())
}

#[cfg(test)]
#[path = "archived_speech_tests.rs"]
mod tests;
