//! D-1154: 時計を注入したゲートと、凝縮の再生のテスト。

use super::*;
use crate::memory_condense::format_condense_marker;
use opencrab_actions::RunRequest;
use opencrab_core::EngineResult;
use std::sync::Arc;

fn cfg(enabled: bool) -> MemoryCondenseConfig {
    MemoryCondenseConfig {
        enabled,
        min_new_units: 20,
        min_interval_minutes: 10080,
        timeout_secs: 600,
    }
}

fn t0() -> DateTime<Utc> {
    "2026-01-01T00:00:00Z".parse().unwrap()
}

/// `offsets_hours[i]` 時間後（t0 起点）に現れるユニットを順に宣言する（生ログ 1 件ずつ）。
fn seed_units_at(db: &opencrab_db::Db, agent_id: &str, offsets_hours: &[i64]) -> Vec<String> {
    let conn = db.lock().unwrap();
    let mut ids = Vec::new();
    for (i, h) in offsets_hours.iter().enumerate() {
        let log_id = opencrab_db::queries::insert_session_log(
            &conn,
            &opencrab_db::queries::SessionLogRow {
                id: None,
                agent_id: agent_id.to_string(),
                session_id: format!("s-{i}"),
                log_type: "message".to_string(),
                content: format!("出来事 {i}"),
                speaker_id: None,
                turn_number: None,
                metadata_json: None,
                created_at: None,
            },
        )
        .unwrap();
        let at = (t0() + Duration::hours(*h)).to_rfc3339();
        let node = opencrab_db::queries::record_memory_unit(
            &conn,
            agent_id,
            &format!("ユニット {i}"),
            "要約",
            log_id,
            log_id,
            Some(&at),
            Some(&at),
            &at,
        )
        .unwrap();
        ids.push(node.short_id.unwrap());
    }
    ids
}

fn set_marker(db: &opencrab_db::Db, agent_id: &str, m: &str) {
    let conn = db.lock().unwrap();
    opencrab_db::queries::set_memory_condense_cursor(&conn, agent_id, m).unwrap();
}

fn is_run(d: CondenseDecision) -> bool {
    matches!(d, CondenseDecision::Run(_))
}

// --- ゲート（時計を注入）---

#[test]
fn gate_runs_on_twenty_units() {
    let state = crate::test_app_state();
    seed_units_at(&state.db, "a1", &[0; 20]);
    set_marker(
        &state.db,
        "a1",
        &format_condense_marker(&t0().to_rfc3339(), 0, 0),
    );
    // 前回のスリープから 1 時間しか経っていなくても、20 件あれば眠る。
    let d = decide_condense(&state.db, &cfg(true), "a1", t0() + Duration::hours(1)).unwrap();
    assert!(is_run(d));
}

#[test]
fn gate_skips_nineteen_units_before_seven_days_and_runs_at_seven_days() {
    let state = crate::test_app_state();
    seed_units_at(&state.db, "a1", &[0; 19]);
    set_marker(
        &state.db,
        "a1",
        &format_condense_marker(&t0().to_rfc3339(), 0, 0),
    );
    let just_before = t0() + Duration::days(7) - Duration::seconds(1);
    match decide_condense(&state.db, &cfg(true), "a1", just_before).unwrap() {
        CondenseDecision::Skip(r) => assert_eq!(r, "tail_waiting"),
        other => panic!("expected Skip, got {other:?}"),
    }
    assert!(is_run(
        decide_condense(&state.db, &cfg(true), "a1", t0() + Duration::days(7)).unwrap()
    ));
    assert!(is_run(
        decide_condense(&state.db, &cfg(true), "a1", t0() + Duration::days(30)).unwrap()
    ));
}

#[test]
fn gate_does_not_see_units_from_the_future_of_its_clock() {
    let state = crate::test_app_state();
    // 10 件は t0、10 件は 10 日後。
    let mut hours = vec![0; 10];
    hours.extend(vec![240; 10]);
    seed_units_at(&state.db, "a1", &hours);
    set_marker(
        &state.db,
        "a1",
        &format_condense_marker(&t0().to_rfc3339(), 0, 0),
    );
    // t0 + 1h: 見えるのは 10 件だけ（20 件規則では眠らず、7 日も経っていない）。
    assert!(!is_run(
        decide_condense(&state.db, &cfg(true), "a1", t0() + Duration::hours(1)).unwrap()
    ));
    // t0 + 7 日: 端数 10 件で眠る。窓は見えている 10 件だけ。
    match decide_condense(&state.db, &cfg(true), "a1", t0() + Duration::days(7)).unwrap() {
        CondenseDecision::Run(p) => {
            assert_eq!(p.window_units.len(), 10);
            assert_eq!(p.remaining_before, 10);
        }
        other => panic!("expected Run, got {other:?}"),
    }
}

// --- 再生 ---

/// 何も構築しないフェイク。呼ばれたときに見えている核の数を記録し、毎回核を 1 つ書き足す
/// （三つまで / 前の回の結果を次の回が見ることを確かめる）。
struct FakeRunner {
    db: opencrab_db::Db,
    cores_seen: Mutex<Vec<usize>>,
}

#[async_trait::async_trait]
impl OrganizeTurnRunner for FakeRunner {
    async fn run_turn(&self, req: RunRequest) -> anyhow::Result<EngineResult> {
        let conn = self.db.lock().unwrap();
        let cores = opencrab_db::queries::list_memory_cores(&conn, &req.agent_id)?;
        self.cores_seen.lock().unwrap().push(cores.len());
        if cores.len() < 3 {
            let unit = opencrab_db::queries::list_memory_units_after(
                &conn,
                &req.agent_id,
                &opencrab_db::queries::UnitPosition::default(),
                "9999-01-01T00:00:00Z",
                1,
            )?;
            let sid = unit[0].short_id.clone().unwrap();
            opencrab_db::queries::record_memory_core(
                &conn,
                &req.agent_id,
                &format!("信条 {}", cores.len()),
                "本文",
                &[sid],
                &Utc::now().to_rfc3339(),
            )?;
        }
        Ok(EngineResult {
            response: String::new(),
            iterations: 1,
            tool_calls_made: 0,
            stopped_by_limit: false,
            explicit_termination: None,
            silent_origins: Vec::new(),
            last_posting_utterance_id: None,
            last_generation_had_continuation_speech: false,
            xml_fallback_parses: 0,
        })
    }
}

async fn run_replay(
    state: &crate::AppState,
    agent_id: &str,
    until: DateTime<Utc>,
    enabled: bool,
) -> (Vec<String>, Vec<ReplayedSleep>, Vec<usize>) {
    let runner = FakeRunner {
        db: state.db.clone(),
        cores_seen: Mutex::new(Vec::new()),
    };
    let retracted = Arc::new(Mutex::new(Vec::new()));
    let slept = Arc::new(Mutex::new(Vec::new()));
    let (r, s) = (retracted.clone(), slept.clone());
    replay_condense(
        &state.db,
        &cfg(enabled),
        agent_id,
        &runner,
        until,
        &move |ev| match ev {
            ReplayEvent::Retracted(ids) => *r.lock().unwrap() = ids,
            ReplayEvent::Slept(x) => s.lock().unwrap().push(x),
        },
    )
    .await
    .unwrap();
    let seen = runner.cores_seen.lock().unwrap().clone();
    let r = retracted.lock().unwrap().clone();
    let s = slept.lock().unwrap().clone();
    (r, s, seen)
}

/// 合成の時系列: 最初の 45 件は 1 時間おき（t0..t0+44h）、そのあと 3 件が 2 日おき、さらに
/// 30 日の空白のあと 1 件。
fn timeline() -> Vec<i64> {
    let mut h: Vec<i64> = (0..45).collect();
    h.extend([44 + 48, 44 + 96, 44 + 144]);
    h.push(44 + 144 + 24 * 30);
    h
}

#[tokio::test]
async fn replay_sleeps_at_the_points_the_live_gate_would() {
    let state = crate::test_app_state();
    seed_units_at(&state.db, "a1", &timeline());
    let until = t0() + Duration::days(400);
    let (_, sleeps, seen) = run_replay(&state, "a1", until, true).await;

    let got: Vec<(String, &str, usize)> = sleeps
        .iter()
        .map(|s| (s.sim_time.clone(), s.rule, s.units.len()))
        .collect();
    let at = |h: i64| (t0() + Duration::hours(h)).to_rfc3339();
    // 初回: 最初のユニットが現れた瞬間（前回なし＝待たない）に 1 件で眠る。
    // 2 回目: そこから 20 件溜まったとき（ユニット 21 = t0+20h）。3 回目: t0+40h。
    // 4 回目: 前回（t0+40h）から 7 日経った時点で、そのとき見えている端数（41..44 と 2 日おきの 3 件）。
    // 5 回目: 30 日空いた最後の 1 件。前回 + 7 日はユニットより先に来るが、そのときは何も無い。
    //         最後のユニットが現れた時点で前回から 7 日以上経っているので、その場で眠る。
    let expected = vec![
        (at(0), "first", 1),
        (at(20), "units", 20),
        (at(40), "units", 20),
        (at(40 + 24 * 7), "interval", 7),
        (at(44 + 144 + 24 * 30), "interval", 1),
    ];
    assert_eq!(got, expected);
    assert!(sleeps.iter().all(|s| s.clean));
    // 一つずつ順に: 各回は前の回が残した核を見る。
    assert_eq!(seen, vec![0, 1, 2, 3, 3]);

    // マーカーは最後のスリープ（模擬時刻）と最後のユニットの位置。
    let conn = state.db.lock().unwrap();
    let m = opencrab_db::queries::get_memory_condense_cursor(&conn, "a1")
        .unwrap()
        .unwrap();
    let (last, pos, streak) = parse_condense_marker(Some(&m));
    assert_eq!(last.unwrap(), at(44 + 144 + 24 * 30));
    assert_eq!(pos, 49, "最後のユニットの start_log_id");
    assert_eq!(streak, 0);
    // 監査: 本番と同じ memory_condense が 5 件、それぞれ模擬時刻つき。
    let logs = opencrab_db::queries::list_agent_logs(&conn, Some("a1"), None, 100).unwrap();
    let audits: Vec<serde_json::Value> = logs
        .iter()
        .filter(|r| r.context == "sleep")
        .filter_map(|r| serde_json::from_str::<serde_json::Value>(&r.message).ok())
        .filter(|v| v["kind"] == "memory_condense")
        .collect();
    assert_eq!(audits.len(), 5);
    assert!(audits.iter().all(|a| a["replay"]["sim_time"].is_string()));
}

#[tokio::test]
async fn replay_stops_its_clock_at_until() {
    let state = crate::test_app_state();
    seed_units_at(&state.db, "a1", &timeline());
    // t0+30h で止める: 初回と 20 件の 1 回だけ。
    let (_, sleeps, _) = run_replay(&state, "a1", t0() + Duration::hours(30), true).await;
    assert_eq!(sleeps.len(), 2);
}

#[tokio::test]
async fn replay_retracts_existing_cores_first_and_runs_when_disabled() {
    let state = crate::test_app_state();
    let ids = seed_units_at(&state.db, "a1", &[0; 3]);
    let old: Vec<String> = {
        let conn = state.db.lock().unwrap();
        let now = Utc::now().to_rfc3339();
        (0..3)
            .map(|i| {
                opencrab_db::queries::record_memory_core(
                    &conn,
                    "a1",
                    &format!("古い信条 {i}"),
                    "古い本文",
                    &[ids[0].clone()],
                    &now,
                )
                .unwrap()
                .node
                .id
            })
            .collect()
    };
    set_marker(
        &state.db,
        "a1",
        &format_condense_marker(&Utc::now().to_rfc3339(), 3, 0),
    );

    // enabled=false でも再生は走る（オーナーの明示操作）。
    let (retracted, sleeps, seen) = run_replay(&state, "a1", t0() + Duration::days(1), false).await;
    let mut r = retracted.clone();
    r.sort();
    let mut o = old.clone();
    o.sort();
    assert_eq!(r, o, "既存の核を全部取り消す");
    assert_eq!(seen.first(), Some(&0), "最初のスリープは空の核から");
    assert_eq!(sleeps.len(), 1);
    let conn = state.db.lock().unwrap();
    let cores = opencrab_db::queries::list_memory_cores(&conn, "a1").unwrap();
    assert!(cores.iter().all(|c| !old.contains(&c.id)));
    // ユニットは触らない。
    assert_eq!(
        opencrab_db::queries::count_memory_units(&conn, "a1").unwrap(),
        3
    );
}

#[tokio::test]
async fn start_replay_refuses_while_condense_is_in_flight() {
    let state = crate::test_app_state();
    let _slot = crate::memory_maintenance::try_acquire_build_slot(
        &state.index_build_inflight,
        "condense:a1",
    )
    .unwrap();
    assert_eq!(start_replay(&state, "a1"), Err(StartError::Busy));
}

/// 別の接続が書き込み中でも、開始時の取り消しは busy_timeout まで待って成功する（コピー試験で
/// 2 体同時に始めたとき、遅延トランザクションの SQLITE_BUSY で即座に失敗した回帰）。
#[test]
fn reset_waits_for_another_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.db");
    let db = opencrab_db::Db::open(path.to_str().unwrap()).unwrap();
    let ids = seed_units_at(&db, "a1", &[0]);
    {
        let conn = db.lock().unwrap();
        let now = Utc::now().to_rfc3339();
        opencrab_db::queries::record_memory_core(&conn, "a1", "信条", "本文", &ids, &now).unwrap();
    }
    // 別の接続が書き込みロックを 300ms 持つ。
    let writer = db.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let h = std::thread::spawn(move || {
        let conn = writer.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        // 実際に書く（コミット後に相手の読みスナップショットが古くなる形）。
        conn.execute(
            "INSERT INTO agent_logs (id, agent_id, level, context, message) VALUES ('x', 'a2', 'info', 'sleep', '{}')",
            [],
        )
        .unwrap();
        tx.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        conn.execute_batch("COMMIT").unwrap();
    });
    rx.recv().unwrap();
    let conn = db.lock().unwrap();
    let retracted = reset_condense(&conn, "a1").unwrap();
    assert_eq!(retracted.len(), 1);
    h.join().unwrap();
}
