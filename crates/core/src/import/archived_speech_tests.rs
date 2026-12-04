//! 過去の発言の取り込み（D-1156）: オーナーの印・重複・再取り込み・id と時刻の並び。
//! id はすべて架空。

use super::*;

const AGENT: &str = "a1";
const PLACE: &str = "place-1";
const OWNER: &str = "owner-1";
const GUEST: &str = "guest-1";

fn person(id: &str, message_ref: Option<&str>, text: &str, at: &str) -> ArchivedSpeech {
    ArchivedSpeech {
        place: PLACE.into(),
        place_name: "general".into(),
        speaker: ArchivedSpeaker::Person {
            id: Some(id.into()),
            name: Some(format!("{id}-name")),
            message_ref: message_ref.map(str::to_string),
        },
        text: text.into(),
        created_at: at.into(),
    }
}

fn agent(text: &str, at: &str) -> ArchivedSpeech {
    ArchivedSpeech {
        place: PLACE.into(),
        place_name: "general".into(),
        speaker: ArchivedSpeaker::Agent {
            reply_to: Some("r-1".into()),
        },
        text: text.into(),
        created_at: at.into(),
    }
}

fn opts() -> ArchiveImportOptions {
    ArchiveImportOptions {
        session_prefix: format!("ext-{AGENT}-"),
        existing_session_prefix: "ext-".into(),
        source_tag: "archive".into(),
        owner_ids: Vec::new(),
        dry_run: false,
    }
}

fn rows(conn: &Connection) -> Vec<(i64, String, String, String, serde_json::Value)> {
    let mut stmt = conn
        .prepare(
            "SELECT id, session_id, content, created_at, metadata_json FROM memory_sessions
             WHERE agent_id = ?1 ORDER BY id",
        )
        .unwrap();
    stmt.query_map(params![AGENT], |r| {
        let meta: Option<String> = r.get(4)?;
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            meta.and_then(|m| serde_json::from_str(&m).ok())
                .unwrap_or(serde_json::Value::Null),
        ))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

/// gateway が書いた形のオーナーの既存行（`metadata.owner = true`）。
fn seed_gateway_owner_row(conn: &Connection, text: &str, at: &str) {
    let row = Event::InboundSpeech {
        speaker_id: OWNER,
        text,
        metadata: Some(json!({"source": "external", "owner": true, "external_ref": "g-1"})),
    }
    .row(AGENT, &format!("ext-{AGENT}-guild-{PLACE}"));
    history::write_row_at(conn, &row, at).unwrap();
}

#[test]
fn rows_land_at_their_original_time_with_owner_marked_like_gateway_rows() {
    let conn = opencrab_db::init_memory().unwrap();
    seed_gateway_owner_row(&conn, "別の日の発言", "2026-09-01T00:00:00+00:00");
    let speeches = vec![
        person(
            GUEST,
            Some("m-2"),
            "こんにちは",
            "2026-03-01T10:01:00+00:00",
        ),
        person(OWNER, Some("m-1"), "おはよう", "2026-03-01T10:00:00+00:00"),
        agent("おはようございます", "2026-03-01T10:00:20+00:00"),
    ];
    let report = import_archived_speech(&conn, AGENT, &speeches, &opts()).unwrap();
    assert_eq!(report.inserted, 3);
    assert_eq!(report.owner_rows, 1);
    assert_eq!(
        report.first_at.as_deref(),
        Some("2026-03-01T10:00:00+00:00")
    );
    assert_eq!(report.last_at.as_deref(), Some("2026-03-01T10:01:00+00:00"));

    let all = rows(&conn);
    let imported: Vec<_> = all.iter().filter(|r| r.4["import"] == "archive").collect();
    // id は時刻順の連続した塊。
    let ids: Vec<i64> = imported.iter().map(|r| r.0).collect();
    assert_eq!(ids, vec![ids[0], ids[0] + 1, ids[0] + 2]);
    assert_eq!(report.first_id, Some(ids[0]));
    assert_eq!(report.last_id, Some(ids[2]));
    let texts: Vec<&str> = imported.iter().map(|r| r.2.as_str()).collect();
    assert_eq!(texts, vec!["おはよう", "おはようございます", "こんにちは"]);
    assert_eq!(imported[0].3, "2026-03-01T10:00:00+00:00");
    assert!(imported
        .iter()
        .all(|r| r.1 == format!("ext-{AGENT}-{PLACE}")));
    // オーナーの印は gateway の行と同じキー。相手と本人の行には付かない。
    assert_eq!(
        imported[0].4[crate::conversation::OWNER_SPEAKER_METADATA],
        true
    );
    assert!(imported[1].4.get("owner").is_none());
    assert!(imported[2].4.get("owner").is_none());
    assert_eq!(imported[0].4["external_ref"], "m-1");
}

#[test]
fn duplicates_of_existing_rows_are_skipped_by_reference_or_by_text_and_time() {
    let conn = opencrab_db::init_memory().unwrap();
    // 以前の取り込み（同じ場所・別のセッション名）に同じ発言がある。
    let old = Event::InboundSpeech {
        speaker_id: GUEST,
        text: "同じ 発言",
        metadata: Some(json!({"external_ref": "m-5"})),
    }
    .row(AGENT, &format!("ext-{AGENT}-guild-{PLACE}"));
    history::write_row_at(&conn, &old, "2026-03-01T09:00:00+00:00").unwrap();
    let reply = Event::AgentSpeech {
        text: "返事です",
        metadata: None,
    }
    .row(AGENT, &format!("ext-{AGENT}-guild-{PLACE}"));
    history::write_row_at(&conn, &reply, "2026-03-01T09:00:10+00:00").unwrap();

    let speeches = vec![
        // 参照が同じ（本文が違っても重複）。
        person(
            GUEST,
            Some("m-5"),
            "編集後の発言",
            "2026-03-01T09:00:00+00:00",
        ),
        // 本文（空白を除く）が同じで 2 分以内。
        agent("返事 です", "2026-03-01T09:02:00+00:00"),
        // 本文は同じだが時刻が離れている＝別の出来事。
        agent("返事です", "2026-03-02T09:00:00+00:00"),
        // 別の場所の同じ本文は重複ではない。
        ArchivedSpeech {
            place: "place-2".into(),
            ..agent("返事です", "2026-03-01T09:00:10+00:00")
        },
    ];
    let report = import_archived_speech(&conn, AGENT, &speeches, &opts()).unwrap();
    assert_eq!(report.duplicates, 2);
    assert_eq!(report.inserted, 2);
}

#[test]
fn reimporting_the_same_archive_adds_nothing() {
    let conn = opencrab_db::init_memory().unwrap();
    let speeches = vec![
        person(OWNER, Some("m-1"), "おはよう", "2026-03-01T10:00:00+00:00"),
        person(GUEST, None, "参照なし", "2026-03-01T10:00:30+00:00"),
        agent("おはようございます", "2026-03-01T10:00:20+00:00"),
    ];
    let first = import_archived_speech(&conn, AGENT, &speeches, &opts()).unwrap();
    assert_eq!(first.inserted, 3);
    let before = rows(&conn).len();
    let again = import_archived_speech(&conn, AGENT, &speeches, &opts()).unwrap();
    assert_eq!(again.inserted, 0);
    assert_eq!(again.duplicates, 3);
    assert_eq!(again.first_id, None);
    assert_eq!(rows(&conn).len(), before);
}

#[test]
fn dry_run_counts_without_writing() {
    let conn = opencrab_db::init_memory().unwrap();
    let speeches = vec![person(
        OWNER,
        Some("m-1"),
        "おはよう",
        "2026-03-01T10:00:00+00:00",
    )];
    let report = import_archived_speech(
        &conn,
        AGENT,
        &speeches,
        &ArchiveImportOptions {
            dry_run: true,
            owner_ids: vec![OWNER.into()],
            ..opts()
        },
    )
    .unwrap();
    assert_eq!(report.inserted, 1);
    assert_eq!(report.owner_rows, 1);
    assert!(rows(&conn).is_empty());
}
