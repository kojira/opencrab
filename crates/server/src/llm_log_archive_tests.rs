//! `llm_log_archive` のテスト（行数上限のため別ファイル）。
use super::*;
use std::io::Read;

fn mk_row(id: &str, ts: &str) -> LlmLogRow {
    LlmLogRow {
        id: id.to_string(),
        agent_id: "a1".to_string(),
        session_id: Some("s1".to_string()),
        model: Some("m".to_string()),
        prompt: format!("prompt-{id}"),
        response: format!("response-{id}"),
        tool_calls: None,
        latency_ms: Some(10),
        prompt_tokens: Some(1),
        completion_tokens: Some(2),
        total_tokens: Some(3),
        error_code: None,
        error_body: None,
        requested_at: Some(ts.to_string()),
        trigger_message_id: None,
        is_bot_iteration: false,
        cache_read_tokens: None,
        cache_creation_tokens: None,
        provider_tool_history: "{}".to_string(),
        created_at: ts.to_string(),
    }
}

fn mk_db(rows: &[LlmLogRow]) -> Db {
    let conn = opencrab_db::init_memory().unwrap();
    for r in rows {
        opencrab_db::queries::insert_llm_log(&conn, r).unwrap();
    }
    Db::from_connection(conn)
}

fn count_rows(db: &Db) -> i64 {
    let conn = db.lock().unwrap();
    conn.query_row("SELECT COUNT(*) FROM llm_logs", [], |r| r.get(0))
        .unwrap()
}

// now = 2026-08-02。retention 30 日 → カットオフ 2026-07-03。
fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 8, 2, 12, 0, 0).unwrap()
}

#[test]
fn eligibility_keeps_boundary_and_recent_months() {
    // 2026-06 は月末 6/30 < 7/03 → 対象。2026-07 は月末 7/31 > 7/03 → 残す。
    assert!(month_is_eligible("2026-05", 30, now()));
    assert!(month_is_eligible("2026-06", 30, now()));
    assert!(!month_is_eligible("2026-07", 30, now()));
    assert!(!month_is_eligible("2026-08", 30, now()));
    assert!(!month_is_eligible("garbage", 30, now()));
}

#[test]
fn old_month_is_written_and_deleted_recent_kept() {
    let dir = tempfile::tempdir().unwrap();
    let rows = vec![
        mk_row("old-a", "2026-05-10T10:00:00+00:00"),
        mk_row("old-b", "2026-05-20T10:00:00+00:00"),
        mk_row("recent", "2026-07-20T10:00:00+00:00"),
    ];
    let db = mk_db(&rows);

    let report = archive_llm_logs(&db, dir.path(), 30, now()).unwrap();

    // 古い 5 月だけ書き出して削除、直近 7 月は残る。
    assert_eq!(report.months.len(), 1);
    assert_eq!(report.months[0].month, "2026-05");
    assert_eq!(report.months[0].archived_rows, 2);
    assert_eq!(report.months[0].deleted_rows, 2);
    assert!(report.errors.is_empty());
    assert_eq!(count_rows(&db), 1); // recent が残る

    let zip = dir.path().join("llm_logs-2026-05.jsonl.zip");
    assert!(zip.exists());
    assert!(!dir.path().join("llm_logs-2026-05.jsonl.zip.tmp").exists());
}

#[test]
fn rows_are_restorable_from_zip() {
    let dir = tempfile::tempdir().unwrap();
    let rows = vec![
        mk_row("r1", "2026-05-10T10:00:00+00:00"),
        mk_row("r2", "2026-05-11T09:30:00+00:00"),
    ];
    let db = mk_db(&rows);
    archive_llm_logs(&db, dir.path(), 30, now()).unwrap();

    // zip → JSONL → LlmLogRow に完全復元できる。
    let file = std::fs::File::open(dir.path().join("llm_logs-2026-05.jsonl.zip")).unwrap();
    let mut archive = zip::ZipArchive::new(file).unwrap();
    let mut entry = archive.by_name("llm_logs-2026-05.jsonl").unwrap();
    let mut content = String::new();
    entry.read_to_string(&mut content).unwrap();
    let restored: Vec<LlmLogRow> = content
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(restored.len(), 2);
    assert_eq!(restored[0].id, "r1");
    assert_eq!(restored[0].prompt, "prompt-r1");
    assert_eq!(restored[1].id, "r2");
    assert_eq!(restored[1].response, "response-r2");
}

#[test]
fn idempotent_second_run_is_noop() {
    let dir = tempfile::tempdir().unwrap();
    let rows = vec![mk_row("old-a", "2026-05-10T10:00:00+00:00")];
    let db = mk_db(&rows);

    let r1 = archive_llm_logs(&db, dir.path(), 30, now()).unwrap();
    assert_eq!(r1.total_deleted(), 1);
    assert_eq!(count_rows(&db), 0);

    // 2 回目: 対象行がもう無いので何もしない（二重削除しない・壊れない）。
    let r2 = archive_llm_logs(&db, dir.path(), 30, now()).unwrap();
    assert!(r2.months.is_empty());
    assert!(r2.errors.is_empty());
    assert_eq!(count_rows(&db), 0);
}

// 最重要: 書き出しに失敗したら 1 行も消さない。
//
// tmp zip の書き出し先に**ディレクトリ**を先置きして `File::create` を失敗させる。
// 実際の書き出し経路を通して失敗を起こし、DB 行が残ることを固定する。
#[test]
fn write_failure_does_not_delete_any_row() {
    let dir = tempfile::tempdir().unwrap();
    let rows = vec![
        mk_row("old-a", "2026-05-10T10:00:00+00:00"),
        mk_row("old-b", "2026-05-20T10:00:00+00:00"),
    ];
    let db = mk_db(&rows);

    // 2026-05 の tmp 出力名と同名のディレクトリを作って File::create を失敗させる。
    std::fs::create_dir(dir.path().join("llm_logs-2026-05.jsonl.zip.tmp")).unwrap();

    let report = archive_llm_logs(&db, dir.path(), 30, now()).unwrap();

    // 月は失敗として記録され、行は 1 つも消えていない。
    assert!(report.months.is_empty());
    assert_eq!(report.errors.len(), 1);
    assert!(report.errors[0].starts_with("2026-05:"));
    assert_eq!(count_rows(&db), 2);
}

// D-1165: まとまり（WRITE_CHUNK_ROWS）をまたぐ月も、全行が時刻順のまま書かれて消える。
#[test]
fn month_larger_than_one_chunk_is_archived_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let n = WRITE_CHUNK_ROWS * 2 + 3;
    let rows: Vec<LlmLogRow> = (0..n)
        .map(|i| {
            mk_row(
                &format!("r{i:04}"),
                &format!("2026-05-10T10:{:02}:{:02}+00:00", i / 60, i % 60),
            )
        })
        .collect();
    let db = mk_db(&rows);
    let report = archive_llm_logs(&db, dir.path(), 30, now()).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.total_deleted(), n);
    assert_eq!(count_rows(&db), 0);

    let file = std::fs::File::open(dir.path().join("llm_logs-2026-05.jsonl.zip")).unwrap();
    let mut archive = zip::ZipArchive::new(file).unwrap();
    let mut content = String::new();
    archive
        .by_name("llm_logs-2026-05.jsonl")
        .unwrap()
        .read_to_string(&mut content)
        .unwrap();
    let got: Vec<String> = content
        .lines()
        .map(|l| serde_json::from_str::<LlmLogRow>(l).unwrap().id)
        .collect();
    let want: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    assert_eq!(got, want);
}

// D-1165: 書き出しの途中で失敗したら、書きかけの tmp を残さず、行も消さない。
#[test]
fn failed_write_removes_partial_tmp_and_keeps_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = mk_db(&[mk_row("old-a", "2026-05-10T10:00:00+00:00")]);
    let failing = |path: &Path, _: &str, _: &Db, _: &[String]| -> Result<()> {
        std::fs::write(path, b"partial")?;
        bail!("disk full")
    };
    let res = archive_one_month_with(&db, dir.path(), "2026-05", failing);
    assert!(res.is_err());
    assert!(!dir.path().join("llm_logs-2026-05.jsonl.zip.tmp").exists());
    assert_eq!(count_rows(&db), 1);
}

// 検証（読み直し）で不一致なら消さない、を verify 単体で固定する。
#[test]
fn verify_rejects_row_count_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.jsonl.zip");
    let db = mk_db(&[mk_row("r1", "2026-05-10T10:00:00+00:00")]);
    write_jsonl_zip(&path, "x.jsonl", &db, &["r1".to_string()]).unwrap();

    // DB 側が 2 行あった想定 → zip は 1 行なので不一致で Err。
    let expected = vec!["r1".to_string(), "r2".to_string()];
    assert!(verify_zip(&path, "x.jsonl", &expected).is_err());
    // 行数が同じでも id が違えば Err。
    assert!(verify_zip(&path, "x.jsonl", &["r9".to_string()]).is_err());
    assert!(verify_zip(&path, "x.jsonl", &["r1".to_string()]).is_ok());
}

// 最重要（#341-3）: 検証を強制失敗させたとき、フル経路（archive_one_month）で
// **削除に到達しない**ことを固定する。書き出し関数を差し替え、DB は 2 行なのに
// zip には 1 行しか書かせず、verify を不一致で落とす。
#[test]
fn verify_failure_deletes_nothing_full_path() {
    let dir = tempfile::tempdir().unwrap();
    let rows = vec![
        mk_row("old-a", "2026-05-10T10:00:00+00:00"),
        mk_row("old-b", "2026-05-20T10:00:00+00:00"),
    ];
    let db = mk_db(&rows);

    // 検証を必ず失敗させる書き出し（渡された行のうち先頭 1 行だけ書く）。
    let bad_writer = |path: &Path, inner: &str, db: &Db, ids: &[String]| {
        write_jsonl_zip(path, inner, db, &ids[..1])
    };
    let res = archive_one_month_with(&db, dir.path(), "2026-05", bad_writer);

    assert!(res.is_err(), "verify 不一致で Err になるはず");
    // フル経路で削除に到達していない（2 行のまま）。
    assert_eq!(count_rows(&db), 2);
    // verify で弾かれるので rename されず、最終 zip は存在しない。
    assert!(!dir.path().join("llm_logs-2026-05.jsonl.zip").exists());
}

// #341-1: 再起動をまたいでも「プロセス開始時刻」ではなくマーカー起点で発火する。
#[test]
fn is_due_fires_on_first_run_and_after_interval() {
    let day = chrono::Duration::seconds(86400);
    // マーカー無し（= 一度も走っていない）は即発火。
    assert!(is_due(None, now(), day));
    // 直近に走っていれば発火しない。
    assert!(!is_due(
        Some(now() - chrono::Duration::hours(1)),
        now(),
        day
    ));
    // interval を過ぎていれば発火。
    assert!(is_due(
        Some(now() - chrono::Duration::hours(25)),
        now(),
        day
    ));
}

#[test]
fn restart_still_fires_via_persisted_marker() {
    let dir = tempfile::tempdir().unwrap();
    let rows = vec![mk_row("old-a", "2026-05-10T10:00:00+00:00")];
    let db = mk_db(&rows);
    let day = chrono::Duration::seconds(86400);

    // 1) 初回起動（マーカー無し）: interval を待たずに即発火して書き出し・削除。
    let r1 = run_tick_if_due(&db, dir.path(), 30, day, now()).unwrap();
    assert!(r1.is_some(), "初回はマーカーが無いので即発火するはず");
    assert_eq!(count_rows(&db), 0);
    assert!(read_last_run(&last_run_path(dir.path())).is_some());

    // 2) すぐ再起動（1 分後）: 直近に走ったので発火しない（= 再起動連打でも二重実行しない）。
    let r2 = run_tick_if_due(
        &db,
        dir.path(),
        30,
        day,
        now() + chrono::Duration::minutes(1),
    )
    .unwrap();
    assert!(r2.is_none(), "直近に走ったばかりなら発火しない");

    // 3) interval 経過後の再起動: マーカー起点で判定して再び発火する。
    let r3 = run_tick_if_due(
        &db,
        dir.path(),
        30,
        day,
        now() + chrono::Duration::hours(25),
    )
    .unwrap();
    assert!(
        r3.is_some(),
        "前回から interval 経てば再起動をまたいでも発火する"
    );
}

#[test]
fn last_run_marker_roundtrips() {
    let dir = tempfile::tempdir().unwrap();
    let path = last_run_path(dir.path());
    assert!(read_last_run(&path).is_none());
    write_last_run(&path, now()).unwrap();
    assert_eq!(read_last_run(&path), Some(now()));
}

// #341 提案2: 空になった古い月へ遅延 insert された 1 行が、過去にアーカイブ済みの
// 旧 zip を上書きして「消えて zip も無い」状態を作らないことを固定する。
#[test]
fn stray_late_insert_does_not_overwrite_existing_zip() {
    let dir = tempfile::tempdir().unwrap();
    let rows = vec![
        mk_row("a", "2026-05-10T10:00:00+00:00"),
        mk_row("b", "2026-05-20T10:00:00+00:00"),
    ];
    let db = mk_db(&rows);

    // 1 回目: 2026-05 を書き出して削除。canonical zip ができる。
    let r1 = archive_llm_logs(&db, dir.path(), 30, now()).unwrap();
    assert_eq!(r1.total_deleted(), 2);
    let canonical = dir.path().join("llm_logs-2026-05.jsonl.zip");
    assert!(canonical.exists());

    // 空になった 2026-05 へ遅延 insert（バックフィル / クロック巻き戻し相当）で 1 行。
    {
        let conn = db.lock().unwrap();
        opencrab_db::queries::insert_llm_log(&conn, &mk_row("stray", "2026-05-15T10:00:00+00:00"))
            .unwrap();
    }

    // 2 回目: stray を書き出して削除するが、canonical zip は上書きしない。
    let r2 = archive_llm_logs(&db, dir.path(), 30, now()).unwrap();
    assert_eq!(r2.total_deleted(), 1);
    assert_eq!(count_rows(&db), 0);

    // canonical zip は元の 2 行（a, b）のまま = 上書きされていない。
    let file = std::fs::File::open(&canonical).unwrap();
    let mut archive = zip::ZipArchive::new(file).unwrap();
    let mut entry = archive.by_name("llm_logs-2026-05.jsonl").unwrap();
    let mut content = String::new();
    entry.read_to_string(&mut content).unwrap();
    let restored: Vec<LlmLogRow> = content
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(restored.len(), 2);
    let ids: HashSet<&str> = restored.iter().map(|r| r.id.as_str()).collect();
    assert!(ids.contains("a") && ids.contains("b"));

    // stray は別名の zip に保存されている（旧 zip とは別ファイル）。
    let extra: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("llm_logs-2026-05-") && n.ends_with(".jsonl.zip"))
        .collect();
    assert_eq!(extra.len(), 1, "stray 用の別名 zip が 1 つできる");
}
