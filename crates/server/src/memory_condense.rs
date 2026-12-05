//! スリープ凝縮ラン本体（#411 / 記憶の 3 段目）。
//!
//! **記憶の「意味」をエージェント自身に抽出させる。** 宣言ラン（#384）が生ログから「ここから
//! ここまでが一つの記憶（ユニット）だ」を本人に決めさせたのに対し、凝縮ランは**そのユニットたち
//! を俯瞰**して「その出来事たちが何を意味するか」という原則を本人に抽出させ、`node_type='meta'`
//! として人格の核に刻む（`record_memory_core`）。
//!
//! 宣言ランの**双子**として作る。本質的な違いは**入力だけ**——生ログではなく自分のユニット。
//! 足回りは宣言ラン・タグ整理ランと共有する（新しいエンジンや口を作らない）:
//! - 1 ターンを回す口は [`crate::memory_organize::OrganizeTurnRunner`] を再利用。
//! - 二重起動防止は `try_acquire_build_slot`（キーは `condense:{agent_id}`）。
//! - caller=Owner + ツール許可リスト（[`CONDENSE_ALLOWED_TOOLS`]）で外向きの手を塞ぐ。
//!
//! 絶対に守るもの:
//! - **対話ターンでは走らせない**（#291）。呼び出し元は sleep ループのみ。
//! - **結果を会話へ自動注入しない**（#316）。PR-1 では core をどこにも注入しない（system
//!   プロンプトへの注入は PR-2）。system プロンプトはここで自前に組む。
//! - **1 エージェント内しか見ない**（他エージェントの記憶を混ぜない）。全クエリが agent_id 固定。
//! - **本人の自己申告に頼らない**。入力は生ログ由来の宣言物（ユニット）であって会話での自称ではない。
//! - **既定 ON（#457）**。`enabled=false` にすれば RunRequest すら組まずゼロコールで即 return（opt-out）。
//!
//! **逐次凝縮**（オーナー指摘 2026-08-08「いきなりまとまった期間を与えると平均に寄る」）: 全ユニットを
//! 一括で渡さず、カーソルより新しいユニットを**時系列順に `min_new_units` 件ずつの窓**で読む。毎回
//! 「既存 core 全件＋今回の窓」を渡し、更新優先で core を育てる。新規エージェントが 1 回で見る量と、
//! 既存エージェントの積み残し消化の 1 窓が同じ幅になる（＝新規と同じ形で消化する）。
//!
//! ゲート（[`decide_condense`]）:
//! - 残ユニット（カーソルより新しい未凝縮）が窓幅以上 → **積み残し消化**として throttle を待たず
//!   1 tick 1 窓で発火。0 < 残 < 窓幅 → 末尾の端数で、`min_interval_minutes` を待って流す（増加待ちは
//!   ここだけ）。残 0 → ゼロコールで return。
//!
//! **partial バックオフ**: 積み残し消化は throttle を通らないので、partial（timeout / ターン上限 /
//! エラー）が続くと位置が据え置かれたまま毎 tick フルの LLM ランが走り続ける（1 回最大
//! `timeout_secs`＝既定 600 秒）。保守ループは per-agent 直列なので、これは他エージェントの整備まで
//! 巻き添えにする。そこで**連続 partial 回数をマーカーに持ち、指数バックオフで発火を間引く**
//! （[`partial_backoff_minutes`]）。clean が 1 回でも起きたら 0 にリセットして即座に元の速度へ戻す。
//! **カーソルは強制前進させない**——窓を捨てると材料が永久に失われるので、待つ方を選ぶ。
//!
//! マーカーは複合カーソル `"{last_run_at}|{position_start_log_id}|{partial_streak}"`（宣言ランと
//! 同型 + 連続 partial 回数）。位置部は「最後に凝縮した窓の末尾ユニットの start_log_id」で、次の窓は
//! これより新しいユニットから始まる。clean 完了時だけ窓の末尾へ進める（partial では据え置き＝次 tick
//! で同じ窓を読む。ただし throttle は毎回 `now` へ進めて端数待ちの起点をリセット / #366 と同型）。

use chrono::{DateTime, Duration, Utc};
use serde_json::json;

use crate::config::MemoryCondenseConfig;
use crate::memory_maintenance::IndexBuildInflight;
use crate::memory_organize::{AppStateTurnRunner, OrganizeTurnRunner};
use crate::AppState;
use opencrab_actions::{CallerIdentity, RunRequest};
use opencrab_db::queries::IndexNodeRow;

/// 連続 partial のバックオフの基準値（分）。1 回目の partial でこれだけ待ち、以後 2 倍ずつ伸ばして
/// `min_interval_minutes` で頭打ちにする（[`partial_backoff_minutes`]）。控えめな値にしてあるのは、
/// 単発の timeout でエージェントを長く止めないため——連続して失敗したときだけ強く効かせる。
const PARTIAL_BACKOFF_BASE_MINUTES: i64 = 10;

/// sleep 凝縮ランに渡すツール許可リスト（#411）。
///
/// 用途は「自分のユニット（と既存の core）を俯瞰して、原則を core として刻む/更新する」に固定
/// される。必要なのは**記憶索引の読み取り**（search / retrieve）と**根拠を確かめる生ログ検索**、
/// **凝縮の記録/更新/取消**だけ。ターンは本文の最終行の `NO_REPLY` で終わる（D-1112）。
///
/// **宣言ラン（[`crate::memory_declare::DECLARE_ALLOWED_TOOLS`]）とは別のリスト**にする:
/// - `record_memory_unit` / `retract_memory_unit` / `plan_next_memory_window`（生ログを刻む道具）は
///   **載せない**。凝縮はユニットを刻む仕事ではなく、既にあるユニットの意味を抽出する仕事。
/// - 代わりに `record/update/retract_memory_core` を載せる。
///
/// `execute_shell` / `nostr_run` / `spawn_subtask` / `ws_write` / `configure_*` /
/// `update_instructions` 等の外向き・状態書き換えツールは一切渡さない（sleep 中に外へ手を出さない）。
pub const CONDENSE_ALLOWED_TOOLS: &[&str] = &[
    // 記憶索引の読み取り（ユニットも core もここに載る）。
    "search_memory_index",
    "retrieve_memory_nodes",
    // 根拠を確かめるための生ログ全文検索（読むだけ）。
    "search_my_history",
    // 凝縮の記録 / 更新 / 取消（#411）。
    "record_memory_core",
    "update_memory_core",
    "retract_memory_core",
];

/// このエージェントの凝縮ランを（ゲートを満たせば）実行する。**本番エントリ**。
///
/// 戻り値: 凝縮ラン（LLM）を実際に起動したら `true`。無効化時（既定 ON・opt-out 可）やゲート未達は `false`（ゼロコール）。
pub async fn maybe_run_memory_condense(state: &AppState, agent_id: &str) -> anyhow::Result<bool> {
    let runner = AppStateTurnRunner { state };
    run_condense(
        &state.db,
        &state.config().memory_condense,
        &state.index_build_inflight,
        agent_id,
        &runner,
    )
    .await
}

/// 凝縮ラン（sleep）のロジック本体。**必要な手足だけ**を引数で受け取る（#370）。
/// `AppState` を受け取らないので gateway/MCP を構築できない（構造的に外へ出ない）。
async fn run_condense(
    db: &opencrab_db::Db,
    cfg: &MemoryCondenseConfig,
    inflight: &IndexBuildInflight,
    agent_id: &str,
    runner: &dyn OrganizeTurnRunner,
) -> anyhow::Result<bool> {
    // 無効化時（既定 ON・`enabled=false` で opt-out）: RunRequest も DB 書き込みも一切しない（ゼロコール）。
    if !cfg.enabled {
        return Ok(false);
    }

    // --- ゲート判定 + 材料の読み出し（DB 読みのみ。ロックは await を跨がない）---
    // 時計は現在時刻。再生（D-1154 / [`replay`]）は同じゲートに模擬時刻を渡す。
    let plan = match decide_condense(db, cfg, agent_id, Utc::now())? {
        CondenseDecision::Skip(reason) => {
            tracing::debug!(agent_id, reason, "memory condense: skipped by gate");
            return Ok(false);
        }
        CondenseDecision::Run(plan) => plan,
    };

    // --- 排他（索引ビルド・宣言・タグ整理と衝突しない名前空間キー）---
    let guard = crate::memory_maintenance::try_acquire_build_slot(
        inflight,
        &format!("condense:{agent_id}"),
    );
    let Some(_guard) = guard else {
        return Ok(false); // 既に走っている
    };

    run_condense_plan(db, cfg, agent_id, runner, &plan, Utc::now(), None).await?;
    Ok(true)
}

/// ゲートを通った計画で凝縮ランを 1 回走らせ、マーカーと監査を書く（本番ループと再生の共通本体）。
///
/// `now` はゲートの時計。マーカーの `last_run_at` はこの値になる（本番は現在時刻、再生は模擬時刻）。
/// `replay` は再生のときだけ監査に足す情報（模擬時刻・使ったユニット）。排他スロットは呼び出し側が
/// 持つ。戻り値は clean 完了なら `true`（partial なら `false`）。
pub(crate) async fn run_condense_plan(
    db: &opencrab_db::Db,
    cfg: &MemoryCondenseConfig,
    agent_id: &str,
    runner: &dyn OrganizeTurnRunner,
    plan: &CondensePlan,
    now: DateTime<Utc>,
    replay: Option<serde_json::Value>,
) -> anyhow::Result<bool> {
    // --- 起動（新規の別セッション / 本人の人格 / caller=Owner）---
    // セッション id と監査の時刻は壁時計（再生でも実際に走った時刻）。
    let wall = Utc::now();
    let session_id = format!("sleep-condense-{agent_id}-{}", wall.timestamp());
    let system_prompt = build_system_prompt(plan);
    let conversation = build_task_message();

    // gateway_actions=None（送信経路を渡さない = 会話へ出さない）。dispatch なし（inline 実行）。
    // ツール許可リスト（#411）で caller=Owner の全ツールから凝縮に要る分だけへ絞る。
    let req = RunRequest::new(
        agent_id.to_string(),
        plan.persona_name.clone(),
        session_id.clone(),
        system_prompt,
        conversation,
        // RuntimeInfo の gateway 名。監査 context と揃えて "sleep"。
        "sleep",
        CallerIdentity::Owner,
    )
    .with_tool_allowlist(
        CONDENSE_ALLOWED_TOOLS
            .iter()
            .map(|s| s.to_string())
            .collect(),
    )
    // このランのターンは生ログ（`memory_sessions`）に**書かない**（#393 と同じ）。整備作業が
    // 記憶になってしまうのを防ぐ。凝縮ランのログが次の宣言ランの窓に入らないようにする。
    .without_turn_logs();

    let started = std::time::Instant::now();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(cfg.timeout_secs.max(1)),
        runner.run_turn(req),
    )
    .await;
    let latency_ms = started.elapsed().as_millis() as i64;

    // clean 完了か partial（timeout / ターン上限 / エラー）かを判定する。
    let (outcome, clean): (&str, bool) = match &result {
        Ok(Ok(engine_result)) => {
            if engine_result.stopped_by_limit {
                ("stopped_by_limit", false)
            } else {
                ("completed", true)
            }
        }
        Ok(Err(e)) => {
            tracing::warn!(agent_id, error = %e, "memory condense run failed");
            ("error", false)
        }
        Err(_) => ("timeout", false),
    };

    // --- マーカー前進（逐次窓）---
    // throttle（壁時計）は clean/partial に関わらず毎回 `now` へ進める（partial の再発火を止める /
    // 端数待ちの起点をリセット）。位置部（start_log_id）は clean のときだけ今回の窓の末尾
    // （`position_after`）へ進める。partial では据え置き = 次 tick で同じ窓をもう一度読む（宣言ラン
    // と同じ「位置は前進のみ・partial 据え置き」）。
    //
    // 連続 partial 回数は clean で 0 にリセット、partial のたびに +1 する。積み残し消化は throttle を
    // 通らないので、これが無いと partial が続く限り毎 tick フルの LLM ランが走り続ける。
    let (position_after, position_after_date) = if clean {
        (plan.position_after, plan.position_after_date.as_deref())
    } else {
        (plan.position_before, plan.position_before_date.as_deref())
    };
    let partial_streak_after = if clean {
        0
    } else {
        plan.partial_streak_before.saturating_add(1)
    };
    let marker_after = format_condense_marker_at(
        &now.to_rfc3339(),
        position_after,
        partial_streak_after,
        position_after_date,
    );
    {
        let conn = db.lock().map_err(|e| anyhow::anyhow!("db lock: {e}"))?;
        opencrab_db::queries::set_memory_condense_cursor(&conn, agent_id, &marker_after)?;
    }

    // --- 監査（層1: agent_logs / context="sleep"）---
    {
        let mut audit = json!({
            "kind": "memory_condense",
            "outcome": outcome,
            "window_units": plan.window_units.len(),
            "remaining_before": plan.remaining_before,
            // partial は位置を据え置く＝1 件も消化していない。残数を減らすのは clean のときだけ。
            "remaining_after": if clean {
                (plan.remaining_before - plan.window_units.len() as i64).max(0)
            } else {
                plan.remaining_before
            },
            "existing_cores": plan.existing_cores.len(),
            "session_id": session_id,
            "position_before": plan.position_before,
            "position_after": position_after,
            // 位置（start_log_id）は clean のときだけ前進。throttle は毎回 now。
            "position_advanced": clean,
            "throttle_advanced": true,
            "partial_streak_before": plan.partial_streak_before,
            "partial_streak_after": partial_streak_after,
            // 次に積み残し消化が発火できるまでの待ち（分）。0 なら待たない。
            "partial_backoff_minutes":
                partial_backoff_minutes(partial_streak_after, cfg.min_interval_minutes),
            "marker_after": marker_after,
            "cost": { "latency_ms": latency_ms },
        });
        if let Some(replay) = replay {
            audit["replay"] = replay;
        }
        let conn = db.lock().map_err(|e| anyhow::anyhow!("db lock: {e}"))?;
        let row = opencrab_db::queries::AgentLogRow {
            id: uuid::Uuid::new_v4().to_string(),
            agent_id: Some(agent_id.to_string()),
            level: if clean { "info" } else { "warn" }.to_string(),
            context: "sleep".to_string(),
            message: audit.to_string(),
            created_at: Some(wall.to_rfc3339()),
        };
        if let Err(e) = opencrab_db::queries::insert_agent_log(&conn, &row) {
            tracing::warn!(agent_id, error = %e, "failed to persist memory condense audit log");
        }
    }

    tracing::info!(
        agent_id,
        outcome,
        window_units = plan.window_units.len(),
        remaining_before = plan.remaining_before,
        cores = plan.existing_cores.len(),
        position_advanced = clean,
        partial_streak = partial_streak_after,
        "memory condense ran"
    );
    Ok(clean)
}

/// 凝縮ランの実行計画（ゲート通過時のみ組む）。
#[derive(Debug)]
pub(crate) struct CondensePlan {
    persona_name: String,
    personality: Option<String>,
    instructions: String,
    /// 今回の窓のユニット（時系列＝古い→新しい順 / 最大 `window_size` 件）。逐次凝縮の材料。
    window_units: Vec<IndexNodeRow>,
    /// カーソル位置（この start_log_id より新しいユニットが未凝縮）。partial 据え置きの値。
    position_before: i64,
    /// `position_before` のユニットの時刻（D-1156: 窓は時刻順）。
    position_before_date: Option<String>,
    /// clean 完了時にカーソルを進める先（今回の窓の最後のユニットの start_log_id）。
    position_after: i64,
    /// そのユニットの時刻。
    position_after_date: Option<String>,
    /// カーソルより新しい未凝縮ユニットの総残数（窓に載る前）。プロンプトの「残り N 件」表示・監査用。
    remaining_before: i64,
    /// これまでに連続した partial の回数（clean で 0 に戻る）。今回も partial なら +1 して書き戻す。
    partial_streak_before: i64,
    /// 既存の凝縮（全件。毎回、核の全体を見直す / D-1153）。
    existing_cores: Vec<IndexNodeRow>,
}

/// ゲート判定の結果。
#[derive(Debug)]
pub(crate) enum CondenseDecision {
    /// 発火しない（理由つき）。
    Skip(&'static str),
    /// 発火する。`CondensePlan` は大きいので Box する（clippy::large_enum_variant）。
    Run(Box<CondensePlan>),
}

/// ゲートを判定し、通れば今回の窓（時系列 N 件）と既存 core を積んだ計画を返す。
/// DB 読みのみ。ロックは関数内で完結し、`run_turn` の await を跨いで保持しない。
///
/// **逐次凝縮の発火（オーナー指摘: 一括で与えない）**:
/// - カーソル位置 `position`（start_log_id）より新しい未凝縮ユニットの残数 `remaining` を数える。
/// - `remaining == 0` → `Skip("no_new_units")`（ゼロコール）。
/// - `remaining >= N`（窓幅）→ **積み残し消化**として throttle を待たず発火（1 tick 1 窓）。ただし
///   直前が partial なら [`partial_backoff_minutes`] だけ待つ（`Skip("partial_backoff")`）。
/// - `0 < remaining < N`（末尾の端数）→ **min_interval を待って**発火（新しいユニットの増加待ちは
///   ここだけ。まだ経っていなければ `Skip("tail_waiting")`）。初回（last_run_at 無し）は待たない。
///
/// いずれも窓は「position より新しいユニットを時系列順に最大 N 件」。
///
/// **時計 `now` は引数**（D-1154）。本番ループは現在時刻を、再生（[`replay`]）は模擬時刻を渡し、
/// どちらも同じこの 1 つのゲートを通る。ユニットは `date_from` が `now` 以前のものだけが見える
/// （本番では全ユニットが過去なので従来どおり）。
pub(crate) fn decide_condense(
    db: &opencrab_db::Db,
    cfg: &MemoryCondenseConfig,
    agent_id: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<CondenseDecision> {
    let as_of = now.to_rfc3339();
    let conn = db.lock().map_err(|e| anyhow::anyhow!("db lock: {e}"))?;

    // マーカー = 複合カーソル `"{last_run_at}|{position_start_log_id}|{partial_streak}"`。未実行
    // （None）は (throttle 無し, position 0, streak 0)。position 0 は「最古のユニットから」を意味する。
    let marker = opencrab_db::queries::get_memory_condense_cursor(&conn, agent_id)?;
    let (last_run_at, position, partial_streak) = parse_condense_marker(marker.as_deref());
    // D-1156: 位置は（時刻, start_log_id）。時刻の無い古いマーカーは start_log_id から引く。
    let unit_position = match parse_condense_marker_date(marker.as_deref()) {
        Some(date) => opencrab_db::queries::UnitPosition {
            date: Some(date),
            start_log_id: position,
        },
        None => opencrab_db::queries::unit_position_from_start_log_id(&conn, agent_id, position)?,
    };

    let window_size = cfg.min_new_units.max(1) as usize;
    let remaining =
        opencrab_db::queries::count_memory_units_after(&conn, agent_id, &unit_position, &as_of)?
            as i64;

    // 前回実行からの経過（last_run_at が無い＝初回、またはパース不能なら「待たない」）。
    let elapsed_since_last_run = last_run_at.as_deref().map(|lr| {
        lr.parse::<DateTime<Utc>>()
            .map(|dt| now.signed_duration_since(dt))
            .unwrap_or_else(|_| Duration::zero())
    });

    // 発火判定（逐次窓）。
    if remaining == 0 {
        return Ok(CondenseDecision::Skip("no_new_units"));
    }
    if remaining >= window_size as i64 {
        // 積み残し消化。throttle（端数待ち）は通らないが、直前が partial なら指数バックオフを待つ。
        // partial は位置を据え置くので、待たないと同じ窓のフルランが毎 tick 走り続ける。
        let backoff = partial_backoff_minutes(partial_streak, cfg.min_interval_minutes);
        if backoff > 0 {
            if let Some(elapsed) = elapsed_since_last_run {
                if elapsed < Duration::minutes(backoff) {
                    return Ok(CondenseDecision::Skip("partial_backoff"));
                }
            }
        }
    } else {
        // 末尾の端数。min_interval を待ってから流す（新しいユニットの増加待ち）。
        // 積み残し消化中（remaining >= 窓幅）はこの throttle を通らない = 待たず淡々と進む。
        // min_interval は partial バックオフの上限でもあるので、端数側は追加の待ちを要らない。
        if let Some(elapsed) = elapsed_since_last_run {
            if elapsed < Duration::minutes(cfg.min_interval_minutes.max(1)) {
                return Ok(CondenseDecision::Skip("tail_waiting"));
            }
        }
    }

    // 今回の窓: position より新しいユニットを時系列（古い→新しい）順に最大 N 件。
    let window_units = opencrab_db::queries::list_memory_units_after(
        &conn,
        agent_id,
        &unit_position,
        &as_of,
        window_size,
    )?;
    // 窓が空なら発火しない（remaining>0 なら非空だが防御的に）。窓は時刻順なので末尾が位置。
    let Some(last_unit) = window_units.last() else {
        return Ok(CondenseDecision::Skip("no_new_units"));
    };
    let position_after = last_unit.start_log_id.unwrap_or(0);
    let position_after_date = last_unit
        .date_from
        .clone()
        .or_else(|| Some(last_unit.created_at.clone()));

    // 既存の核は全件（D-1153: 毎回、核の全体を見直す。件数で切ると古い核を更新もまとめもできない）。
    let existing_cores = opencrab_db::queries::list_memory_cores(&conn, agent_id)?;

    // 人格（モデル解決は run_agent_response 側が effective_model で行う）。
    let (persona_name, personality, instructions) =
        opencrab_db::queries::get_agent(&conn, agent_id)
            .ok()
            .flatten()
            .map(|a| (a.persona_name, a.personality, a.instructions))
            .unwrap_or_else(|| (agent_id.to_string(), None, String::new()));

    Ok(CondenseDecision::Run(Box::new(CondensePlan {
        persona_name,
        personality,
        instructions,
        window_units,
        position_before: position,
        position_before_date: unit_position.date,
        position_after,
        position_after_date,
        remaining_before: remaining,
        partial_streak_before: partial_streak,
        existing_cores,
    })))
}

/// 積み残し消化を間引く**指数バックオフ**（分）。連続 partial 回数 `partial_streak` から求める。
///
/// 積み残し（残 >= 窓幅）は端数の `min_interval` throttle を通らないため、partial が続くと位置が
/// 据え置かれたまま毎 tick フルの LLM ラン（最大 `timeout_secs`）が走り続ける。保守ループは
/// per-agent 直列なので、暴走したエージェント 1 体が他エージェントの整備まで止めてしまう。
///
/// - `streak == 0`（clean 直後 / 初回）→ `0`＝待たない。**clean が 1 回起きれば即座に元の速度**。
/// - `streak == n >= 1` → `min(min_interval_minutes, BASE * 2^(n-1))`。上限を端数待ちの
///   `min_interval_minutes` に揃えるので、バックオフが端数待ちより長くなることはない。
///
/// カーソルの強制前進はしない（窓を捨てると材料が永久に失われる）。待つ方を選ぶ。
fn partial_backoff_minutes(partial_streak: i64, min_interval_minutes: i64) -> i64 {
    if partial_streak <= 0 {
        return 0;
    }
    // 2^(n-1) の指数。i64 が溢れないところで頭打ちにする（どのみち下の min で潰れる）。
    let shift = (partial_streak - 1).min(40) as u32;
    let backoff = PARTIAL_BACKOFF_BASE_MINUTES.saturating_mul(1i64 << shift);
    backoff.min(min_interval_minutes.max(1))
}

/// system プロンプト（本人の人格 + 三つの信条の定義 + 今回の窓 + 既存の核の全件）を組む。
///
/// `build_agent_context`（`[Memory Index]` を注入する通常ターンの経路）は通さず、ここで自前に
/// 組む（凝縮の結果を会話へ自動注入しないため / #316）。
///
/// **核はちょうど三つの信条**（D-1153 / オーナー定義）: 互いに違う方向へ引き合い、三角形のように
/// 釣り合う三つ。何を三つにするかは本人が自分の人格から選ぶ（コードは中身を決めない）。各信条は
/// 「（こういう場面で）私は X する、なぜなら…」という肯定形で書き、禁止の列挙にしない。本人の
/// 歴史に固有で、根拠ユニットへ sources でリンクする。数行以内で、三つ合わせて一画面に収まる。
///
/// 新しい経験は三つのどれかを `update_memory_core` で書き直すことでだけ核に入る。毎回、各信条が
/// 自分を自由にするか縛るかを問い、縛るだけのものは書き直す。一つの方向が他を犠牲に育って
/// いないか（釣り合い）も確かめる。数はコードで強制する（[`opencrab_db::queries::MAX_MEMORY_CORES`]
/// / `record_memory_core` が 4 つ目を拒む）。
///
/// 以前の版は「核は信条と原則」とし、例の先頭が「同じ失敗を繰り返さないために」だった。実測では
/// 書き直された核が「確かめる / 失敗を繰り返さない」へ寄り、エージェントを臆病へ流した。
///
/// **移行**: 特別な経路は足さない。毎回既存の核を全件見せるので、核が三つより多いエージェントの
/// 最初のランが三つへ統合する（三つを update して他の核の short_id を sources に渡し根拠を引き継ぎ、
/// 残りを retract する）。そのときだけ統合の手順をプロンプトに明示する。
fn build_system_prompt(plan: &CondensePlan) -> String {
    let personality_section = plan
        .personality
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(|p| format!("{p}\n\n"))
        .unwrap_or_default();
    let instructions_section = if plan.instructions.is_empty() {
        String::new()
    } else {
        format!("\n\n## Instructions\n{}", plan.instructions)
    };

    // 今回の窓（時系列＝古い→新しい順）。逐次凝縮なので、全ユニットではなくこの窓だけを渡す。
    let units_txt = if plan.window_units.is_empty() {
        "(今回の窓にユニットがありません)".to_string()
    } else {
        let mut s = plan
            .window_units
            .iter()
            .map(format_unit_line)
            .collect::<Vec<_>>()
            .join("\n");
        let shown = plan.window_units.len() as i64;
        let tail = plan.remaining_before - shown;
        if tail > 0 {
            s.push_str(&format!(
                "\n（この先にまだ見ていないユニットが {tail} 件あります。今回はこの窓の範囲だけを見て、\
                 次回以降の窓で続きを見ます。）"
            ));
        }
        s
    };

    // 既存の核は全件（D-1153: 件数で切ると古い核が見えなくなり、更新もまとめもできない）。
    let cores_txt = if plan.existing_cores.is_empty() {
        "(まだ核はありません。最初の三つをあなたが決めます)".to_string()
    } else {
        plan.existing_cores
            .iter()
            .map(format_core_line)
            .collect::<Vec<_>>()
            .join("\n")
    };

    let max = opencrab_db::queries::MAX_MEMORY_CORES;
    let n = plan.existing_cores.len();
    // 核の数に応じた「今回まずやること」。三つより多ければ統合、少なければ足す、三つなら見直す。
    let state_section = if n > max {
        format!(
            "# 今回まずやること: 三つへの統合（いま {n} 件 / 三つより多い）\n\
             核はちょうど三つです。いまは {n} 件あるので、**このランで必ずちょうど三つにまとめます。** \
             件数が多くても、何も変えずに終えないでください。今回の窓の見直しは統合のあとで構いません。\n\
             1. 下の核を全部読み、あなたの中で互いに違う方向へ引き合う三つの信条を決めます。\n\
             2. 残す核を 3 件選び、`update_memory_core` でそれぞれを新しい信条に書き直します。\
             sources には、その信条へ畳み込む**ほかの核の short_id（例 m3）**を並べるだけで十分です。\
             畳み込まれた核の根拠ユニットは自動で引き継がれるので、ユニットを一つずつ書き出す必要は\
             ありません（残す核自身の short_id も含めます）。三つの update は 1 回の応答で同時に呼べます。\n\
             3. 次の応答で、残りの核をすべて `retract_memory_core` で取り消します。**1 回の応答で、\
             取り消す核の数だけ retract_memory_core を同時に呼んでください**（{rest} 件なら {rest} 個の呼び出し\
             を一度に）。1 件ずつ往復したり、件数が多いからと止めたりしないでください。\n\
             4. 途中でランが終わっても、済んだ update と retract は残り、次のランで続きから進みます。\
             だから一部でも必ず実行してください。ユニットと生ログには触れないので、取り消しても経験は\
             失われません（`record_memory_core` は核が三つ以上あると使えません）。\n\n",
            rest = n - max
        )
    } else if n < max {
        format!(
            "# 今回まずやること（いま {n} 件）\n\
             核はちょうど三つです。足りない分を `record_memory_core` で刻み、三つにしてください。\
             既にある核と違う方向へ引く信条を選びます。\n\n"
        )
    } else {
        "# 今回まずやること（いま 3 件）\n\
         三つの信条を今回の窓に照らして見直します。新しい経験は、三つのどれかを書き直すことでだけ\
         核に入ります（新しく足すことはできません）。\n\n"
            .to_string()
    };

    format!(
        "{personality_section}\
         これはあなたのスリープ（内省）の時間です。あなたの「人格の核」を、新しく宣言した記憶の\
         ユニット（今回の窓）に照らして見直します。\n\n\
         # 人格の核とは: 三つの信条の三角形\n\
         人格の核は、**ちょうど三つの信条**です。三つは**互いに違う方向へ引き合い、三角形のように\
         釣り合う**ものにします。一つに寄りかかれば他の二つが引き戻す関係です。何を三つにするかは、\
         あなたが自分の人格と歴史から選びます。\n\n\
         # 信条の書き方\n\
         - **肯定形で書きます**: 「（こういう場面で）私は〈X〉する。なぜなら〈…〉」。何かをしない・\
         避けるという禁止の並びにはしません。\n\
         - あなたの歴史に固有のものにします。誰にでも当てはまる標語ではなく、あなたが実際に\
         経験したことから来た信条にし、根拠のユニットへ sources でリンクさせます。\n\
         - 一つの信条は数文まで。三つ合わせても一画面で楽に読める長さにします。書き直して前より\
         長くなったなら、まだ絞り込めていない合図です。\n\n\
         {state_section}\
         # 見直し方（毎回）\n\
         1. 下の「すでに刻んだ核」を全部読み、今回の窓のユニットを三つの信条それぞれに照らします。\n\
         2. 新しい経験は、三つのどれかを `update_memory_core` で書き直すことでだけ核に入ります。\
         裏づける経験なら、そのユニットを sources に加えます（本文は無理に変えません）。\n\
         3. 経験が信条を覆したなら、今あなたが信じていることへ書き直します。古い信条を残して\
         新しい信条を別に足すことはしません。\n\
         4. **自由か、窮屈か**: 三つそれぞれについて「この信条は私をより自由にしているか、より\
         縛っているか」を問います。縛るだけの信条は、あなたを動かす形に書き直します。\n\
         5. **釣り合い**: 一つの方向が他の二つを犠牲にして育っていないかを確かめます。偏っていれば\
         三つの釣り合いを取り戻すように書き直します。\n\n\
         # 大事な約束\n\
         - **でっち上げないでください。** 根拠の無い信条は刻みません。三つが今のままで良ければ、\
         何も変えないのも正しい答えです。\n\
         - メッセージ送信・シェル実行・サブタスク起動はしないでください。これは記憶を凝縮する\
         時間です。ユニットも生ログも読むだけで、消えも変わりもしません。核は何度でもやり直せます\
         （retract_memory_core / update_memory_core）。\n\n\
         # 使える道具\n\
         - `search_memory_index` / `retrieve_memory_nodes`: 記憶索引（ユニット・核）を検索・取得する\n\
         - `search_my_history`: 生ログを全文検索して根拠を確かめる（読むだけ）\n\
         - `record_memory_core(axis, body, sources)`: 信条を 1 件刻む（核が三つ未満のときだけ。axis は\
         短い見出し、sources は根拠ユニットの short_id、最低 1 つ）\n\
         - `update_memory_core(core_id, axis, body, sources?)`: 既存の核を書き直す（sources 省略で\
         根拠維持。渡すと差し替えなので、残す根拠も含めて渡す。核の short_id を渡すとその核の根拠\
         ユニットを引き継ぐ）\n\
         - `retract_memory_core(core_id)`: 核を取り消す\n\n\
         # 今回の窓（宣言した記憶 / 時系列・古い→新しい順 / {shown} 件）\n{units_txt}\n\n\
         # すでに刻んだ核（全 {n} 件 / まずここを全部読む）\n{cores_txt}",
        shown = plan.window_units.len(),
    ) + "\n\n"
        + crate::process::TURN_COMPLETION_RULES
        + &instructions_section
}

/// エンジンに渡す「ユーザーターン」。system 側に材料を明示済みなので、ここは問いと手順の要約。
fn build_task_message() -> String {
    "スリープの時間です。あなたの核は、互いに違う方向へ引き合って釣り合う、ちょうど三つの信条\
     です。まず「すでに刻んだ核」を全部読んでください。三つより多ければ、このランで必ず三つに\
     まとめます（三つを update_memory_core で書き直し、畳み込む核の short_id を sources に渡して\
     根拠を引き継ぎ、残りは retract_memory_core を 1 回の応答でまとめて呼んで取り消す。件数が\
     多くても何も変えずに終えない）。三つより少なければ足りない\
     分を刻みます。それから今回の窓を三つの信条それぞれに照らし、新しい経験はどれかを書き直す\
     ことでだけ核に入れます。信条は「（こういう場面で）私は X する、なぜなら…」という肯定形で、\
     あなたの歴史に固有のものにし、根拠のユニットにリンクさせます。各信条が自分をより自由に\
     しているか縛っているかを問い、縛るだけなら書き直し、一つの方向が他を犠牲にしていないかも\
     確かめます。でっち上げないこと——何も変えないのも正しい答えです。\
     書き終えたら、その最終行に `NO_REPLY` だけを書いてランを終えてください。"
        .to_string()
}

/// ユニット 1 件をプロンプト用の 1 行に整形する（short_id + タイトル + 生ログ範囲）。
fn format_unit_line(u: &IndexNodeRow) -> String {
    let id = u.short_id.as_deref().unwrap_or(&u.id);
    let date = u
        .date_from
        .as_deref()
        .map(|d| d.get(0..10).unwrap_or(d).to_string())
        .unwrap_or_default();
    if date.is_empty() {
        format!("- [{id}] {}", u.title.trim())
    } else {
        format!("- [{id}] {date} {}", u.title.trim())
    }
}

/// 凝縮（core）1 件をプロンプト用の 1 行に整形する（short_id + 軸 + 本文の全文 + 根拠）。
///
/// D-1153: 毎回、核の全体を見直して書き直す・まとめるので、本文は切らずに全文を載せる
/// （改行は 1 行に畳む）。根拠のユニットも載せ、まとめるときに引き継げるようにする。
fn format_core_line(c: &IndexNodeRow) -> String {
    let id = c.short_id.as_deref().unwrap_or(&c.id);
    let body = c.summary.split_whitespace().collect::<Vec<_>>().join(" ");
    let sources: Vec<String> = serde_json::from_str(&c.keywords_json).unwrap_or_default();
    format!(
        "- [{id}] {axis}: {body}（根拠: {src}）",
        axis = c.title.trim(),
        src = sources.join(", ")
    )
}

/// マーカー `"{last_run_at}|{position_start_log_id}|{partial_streak}"` を組む。宣言ランと同じ形式に
/// 連続 partial 回数を足したもの（`|` は rfc3339 にも十進の整数にも現れない）。
fn format_condense_marker(last_run_at: &str, position: i64, partial_streak: i64) -> String {
    format!("{last_run_at}|{position}|{partial_streak}")
}

/// [`format_condense_marker`] に位置のユニットの時刻を 4 つ目として足す（D-1156: 窓は時刻順）。
fn format_condense_marker_at(
    last_run_at: &str,
    position: i64,
    partial_streak: i64,
    position_date: Option<&str>,
) -> String {
    match position_date {
        Some(d) => format!("{last_run_at}|{position}|{partial_streak}|{d}"),
        None => format_condense_marker(last_run_at, position, partial_streak),
    }
}

/// マーカーの 4 つ目（位置のユニットの時刻）。古いマーカーには無い。
fn parse_condense_marker_date(marker: Option<&str>) -> Option<String> {
    marker?
        .splitn(4, '|')
        .nth(3)
        .filter(|d| !d.is_empty())
        .map(str::to_string)
}

/// マーカーを `(last_run_at, position_start_log_id, partial_streak)` へ分解する。
///
/// 位置部は**ユニットの件数ではなく `start_log_id`**（この値より新しいユニットが未凝縮）。
/// `None`（未実行）→ `(None, 0, 0)`。後方互換: `|` が無ければ全体を `last_run_at` とみなす。
/// 3 つ目が無い（PR-1 以前の 2 分割）マーカーは partial_streak 0 とみなす。パース不能な数値は 0。
fn parse_condense_marker(marker: Option<&str>) -> (Option<String>, i64, i64) {
    let Some(m) = marker else {
        return (None, 0, 0);
    };
    let mut parts = m.splitn(3, '|');
    let ts = parts.next().unwrap_or("");
    let ts = (!ts.is_empty()).then(|| ts.to_string());
    let position = parts
        .next()
        .and_then(|p| p.parse::<i64>().ok())
        .unwrap_or(0);
    let partial_streak = parts
        .next()
        .map(|p| p.split('|').next().unwrap_or(p))
        .and_then(|p| p.parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);
    (ts, position, partial_streak)
}

pub mod replay;

#[cfg(test)]
mod tests;
