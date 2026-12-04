//! 凝縮の再生（D-1154）: エージェントの過去のスリープを、**今のスリープ仕様のまま**過去の時間に
//! 当てはめて順に走らせ、人格の核（三つの信条）を歴史の始めから書き直していく。
//!
//! ゲートも凝縮ランも新しく書かない。模擬時計を進めながら、本番ループと同じ
//! [`super::decide_condense`]（時計を引数に取る）と同じ [`super::run_condense_plan`]（同じ
//! プロンプト・同じ三つの信条の規則・同じ道具・同じタイムアウト）を呼ぶだけ。マーカーも本番の
//! ランと同じ形で書く（`last_run_at` は模擬時刻）。
//!
//! - 模擬時計はユニットの時刻（`date_from`）。ユニットは `date_from` が時計以前のものだけが見える。
//! - 時計を進める先は「次のユニットが現れる時刻」「前回のスリープ + min_interval（端数の待ち明け）」
//!   「前回 + partial バックオフ」のうち最も早いもの。そこで同じゲートを問い、Run ならその場で
//!   眠る。眠ったあとは同じ時刻でもう一度ゲートを問う（20 件以上溜まっていれば続けて眠る）。
//! - 時計は現在時刻を越えない。最後のスリープがマーカーに残り、本番ループがそこから続ける。
//! - 開始時に既存の核をすべて取り消し、マーカーを消す（空の核から始める）。ユニットと生ログは
//!   触らない。
//! - スリープは厳密に一つずつ。各回は前の回が残した核を見る。
//! - `[memory_condense] enabled=false` でも走る（オーナーの明示操作なので）。
//! - 同じエージェントの本番の凝縮とは同時に走らない（同じ排他スロット `condense:{agent_id}`）。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::json;

use super::{
    decide_condense, parse_condense_marker, partial_backoff_minutes, run_condense_plan,
    CondenseDecision,
};
use crate::config::MemoryCondenseConfig;
use crate::memory_organize::{AppStateTurnRunner, OrganizeTurnRunner};
use crate::AppState;

/// 同じ窓で partial がこの回数続いたら再生を止める（マーカーは本番と同じく据え置き。本番ループが
/// バックオフしながら続きを引き取る）。無限に同じ窓を叩き続けないための上限。
const MAX_CONSECUTIVE_PARTIALS: usize = 3;

/// 再生した 1 回のスリープ。
#[derive(Debug, Clone, Serialize)]
pub struct ReplayedSleep {
    /// 模擬時刻（このスリープの `last_run_at`）。
    pub sim_time: String,
    /// 発火した規則: `units`（窓幅以上溜まった）/ `interval`（端数で min_interval 経過）/
    /// `first`（初回・前回なし）。
    pub rule: &'static str,
    /// 使ったユニットの short_id（時系列順）。
    pub units: Vec<String>,
    /// 使ったユニットの `date_from` の最初と最後。
    pub unit_dates: (Option<String>, Option<String>),
    /// clean 完了なら true（partial は false＝位置据え置き）。
    pub clean: bool,
    /// このスリープの壁時計の所要（ミリ秒）。
    pub wall_ms: i64,
}

/// 1 エージェントの再生の状態（GET で返す）。
#[derive(Debug, Clone, Serialize)]
pub struct ReplayStatus {
    pub agent_id: String,
    /// `running` / `done` / `failed`。
    pub state: &'static str,
    pub started_at: String,
    pub finished_at: Option<String>,
    /// 開始時に取り消した核の id。
    pub retracted_cores: Vec<String>,
    pub sleeps: Vec<ReplayedSleep>,
    pub error: Option<String>,
}

/// 再生の状態表（プロセス内。再起動で消える。結果そのものは DB の核・マーカー・監査に残る）。
static STATUS: LazyLock<Mutex<HashMap<String, ReplayStatus>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn update_status(agent_id: &str, f: impl FnOnce(&mut ReplayStatus)) {
    if let Some(s) = STATUS.lock().unwrap().get_mut(agent_id) {
        f(s);
    }
}

/// 再生の現在の状態（一度も始めていなければ None）。
pub fn replay_status(agent_id: &str) -> Option<ReplayStatus> {
    STATUS.lock().unwrap().get(agent_id).cloned()
}

/// 再生を始められなかった理由。
#[derive(Debug, PartialEq)]
pub enum StartError {
    /// 同じエージェントの凝縮（本番または再生）が走っている。
    Busy,
}

/// 再生をバックグラウンドで始めてすぐ返す（本番エントリ / オーナーの API から呼ぶ）。
pub fn start_replay(state: &AppState, agent_id: &str) -> Result<(), StartError> {
    let guard = crate::memory_maintenance::try_acquire_build_slot(
        &state.index_build_inflight,
        &format!("condense:{agent_id}"),
    )
    .ok_or(StartError::Busy)?;
    STATUS.lock().unwrap().insert(
        agent_id.to_string(),
        ReplayStatus {
            agent_id: agent_id.to_string(),
            state: "running",
            started_at: Utc::now().to_rfc3339(),
            finished_at: None,
            retracted_cores: Vec::new(),
            sleeps: Vec::new(),
            error: None,
        },
    );
    let state = state.clone();
    let agent_id = agent_id.to_string();
    tokio::spawn(async move {
        let _guard = guard; // 再生の間ずっと本番の凝縮を締め出す。
        let runner = AppStateTurnRunner { state: &state };
        let cfg = state.config().memory_condense.clone();
        let result = replay_condense(&state.db, &cfg, &agent_id, &runner, Utc::now(), &|ev| {
            let agent_id = agent_id.clone();
            match ev {
                ReplayEvent::Retracted(ids) => {
                    update_status(&agent_id, |s| s.retracted_cores = ids)
                }
                ReplayEvent::Slept(sleep) => update_status(&agent_id, |s| s.sleeps.push(sleep)),
            }
        })
        .await;
        update_status(&agent_id, |s| {
            s.finished_at = Some(Utc::now().to_rfc3339());
            match result {
                Ok(()) => s.state = "done",
                Err(e) => {
                    s.state = "failed";
                    s.error = Some(e.to_string());
                }
            }
        });
    });
    Ok(())
}

/// 再生の進み（状態表へ書く / テストで集める）。
pub enum ReplayEvent {
    Retracted(Vec<String>),
    Slept(ReplayedSleep),
}

/// 再生の本体。**排他スロットは呼び出し側が持つ**（[`start_replay`]）。
///
/// `until` は模擬時計の上限（本番は開始時の現在時刻）。`on_event` は進みの通知。
pub(crate) async fn replay_condense(
    db: &opencrab_db::Db,
    cfg: &MemoryCondenseConfig,
    agent_id: &str,
    runner: &dyn OrganizeTurnRunner,
    until: DateTime<Utc>,
    on_event: &(dyn Fn(ReplayEvent) + Send + Sync),
) -> anyhow::Result<()> {
    // --- 空の核から始める: 既存の核をすべて取り消し、マーカーを消す（ユニット・生ログは触らない）---
    let (retracted, dates) = {
        let conn = db.lock().map_err(|e| anyhow::anyhow!("db lock: {e}"))?;
        let retracted = reset_condense(&conn, agent_id)?;
        let dates: Vec<DateTime<Utc>> =
            opencrab_db::queries::list_memory_unit_dates(&conn, agent_id)?
                .iter()
                .filter_map(|d| d.parse::<DateTime<Utc>>().ok())
                .collect();
        audit(
            &conn,
            agent_id,
            json!({
                "kind": "memory_condense_replay",
                "phase": "start",
                "retracted_cores": retracted,
                "units_with_dates": dates.len(),
            }),
        );
        (retracted, dates)
    };
    on_event(ReplayEvent::Retracted(retracted));

    let Some(&first) = dates.first() else {
        return Ok(()); // ユニットが無い = 眠ることが無い。
    };
    let mut clock = first;
    let mut partials = 0usize;
    let mut sleeps = 0usize;
    while clock <= until {
        match decide_condense(db, cfg, agent_id, clock)? {
            CondenseDecision::Run(plan) => {
                let (last_run_before, _, _) = read_marker(db, agent_id)?;
                let rule = if plan.remaining_before >= cfg.min_new_units.max(1) {
                    "units"
                } else if last_run_before.is_none() {
                    "first"
                } else {
                    "interval"
                };
                let units: Vec<String> = plan
                    .window_units
                    .iter()
                    .map(|u| u.short_id.clone().unwrap_or_else(|| u.id.clone()))
                    .collect();
                let unit_dates = (
                    plan.window_units.first().and_then(|u| u.date_from.clone()),
                    plan.window_units.last().and_then(|u| u.date_from.clone()),
                );
                let replay = json!({
                    "sim_time": clock.to_rfc3339(),
                    "rule": rule,
                    "units": units,
                    "unit_dates": [unit_dates.0, unit_dates.1],
                });
                let started = std::time::Instant::now();
                let clean =
                    run_condense_plan(db, cfg, agent_id, runner, &plan, clock, Some(replay))
                        .await?;
                sleeps += 1;
                on_event(ReplayEvent::Slept(ReplayedSleep {
                    sim_time: clock.to_rfc3339(),
                    rule,
                    units,
                    unit_dates,
                    clean,
                    wall_ms: started.elapsed().as_millis() as i64,
                }));
                if clean {
                    partials = 0;
                } else {
                    partials += 1;
                    if partials >= MAX_CONSECUTIVE_PARTIALS {
                        anyhow::bail!(
                            "{partials} partial sleeps in a row at {}; stopped (the live loop continues from the cursor)",
                            clock.to_rfc3339()
                        );
                    }
                }
                // 同じ時刻でもう一度ゲートを問う（窓幅以上溜まっていれば続けて眠る）。
                continue;
            }
            CondenseDecision::Skip(_) => {}
        }
        match next_clock(db, cfg, agent_id, clock, &dates)? {
            Some(next) => clock = next,
            None => break,
        }
    }

    let conn = db.lock().map_err(|e| anyhow::anyhow!("db lock: {e}"))?;
    let cursor = opencrab_db::queries::get_memory_condense_cursor(&conn, agent_id)?;
    audit(
        &conn,
        agent_id,
        json!({
            "kind": "memory_condense_replay",
            "phase": "done",
            "sleeps": sleeps,
            "marker_after": cursor,
        }),
    );
    Ok(())
}

/// 空の核へ戻す: 凝縮の核をすべて取り消し、マーカーを消す。取り消した核の id を返す。
///
/// 一つの `BEGIN IMMEDIATE` トランザクションで行う。書き込みロックを先に取るので、ほかの接続が
/// 書いている間は busy_timeout まで待つ（読んでから書く遅延トランザクションだと SQLITE_BUSY で
/// 即座に失敗する）。途中で失敗すれば何も変えない。
fn reset_condense(conn: &rusqlite::Connection, agent_id: &str) -> anyhow::Result<Vec<String>> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| {
        let mut retracted = Vec::new();
        for core in opencrab_db::queries::list_memory_cores(conn, agent_id)? {
            retracted.push(opencrab_db::queries::retract_memory_core(
                conn, agent_id, &core.id,
            )?);
        }
        opencrab_db::queries::clear_memory_condense_cursor(conn, agent_id)?;
        Ok(retracted)
    })();
    match result {
        Ok(v) => {
            conn.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// 模擬時計の次の行き先: 次のユニットが現れる時刻・前回 + min_interval・前回 + partial バックオフ
/// のうち、今より後で最も早いもの。どれも無ければ None（これ以上ゲートの答えは変わらない）。
fn next_clock(
    db: &opencrab_db::Db,
    cfg: &MemoryCondenseConfig,
    agent_id: &str,
    clock: DateTime<Utc>,
    dates: &[DateTime<Utc>],
) -> anyhow::Result<Option<DateTime<Utc>>> {
    let (last_run_at, _, streak) = read_marker(db, agent_id)?;
    let mut candidates: Vec<DateTime<Utc>> = dates
        .iter()
        .copied()
        .find(|d| *d > clock)
        .into_iter()
        .collect();
    if let Some(last) = last_run_at {
        candidates.push(last + Duration::minutes(cfg.min_interval_minutes.max(1)));
        let backoff = partial_backoff_minutes(streak, cfg.min_interval_minutes);
        if backoff > 0 {
            candidates.push(last + Duration::minutes(backoff));
        }
    }
    Ok(candidates.into_iter().filter(|c| *c > clock).min())
}

fn read_marker(
    db: &opencrab_db::Db,
    agent_id: &str,
) -> anyhow::Result<(Option<DateTime<Utc>>, i64, i64)> {
    let conn = db.lock().map_err(|e| anyhow::anyhow!("db lock: {e}"))?;
    let marker = opencrab_db::queries::get_memory_condense_cursor(&conn, agent_id)?;
    let (last, pos, streak) = parse_condense_marker(marker.as_deref());
    Ok((last.and_then(|l| l.parse().ok()), pos, streak))
}

fn audit(conn: &rusqlite::Connection, agent_id: &str, msg: serde_json::Value) {
    let row = opencrab_db::queries::AgentLogRow {
        id: uuid::Uuid::new_v4().to_string(),
        agent_id: Some(agent_id.to_string()),
        level: "info".to_string(),
        context: "sleep".to_string(),
        message: msg.to_string(),
        created_at: Some(Utc::now().to_rfc3339()),
    };
    if let Err(e) = opencrab_db::queries::insert_agent_log(conn, &row) {
        tracing::warn!(agent_id, error = %e, "failed to persist condense replay audit log");
    }
}

#[cfg(test)]
#[path = "replay_tests.rs"]
mod tests;
