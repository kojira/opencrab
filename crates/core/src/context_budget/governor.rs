//! ターン統御（#826-B）。
//!
//! 圧縮の正時はターン終了直後。開始は組立と検査のみ（超過だけ途中扱い）。
//! 途中は超過時だけ刈る。派生スナップショットは行追加のみ。
//! 本番経路はすべてここを通り、発火は [`take_governor_events`] で観測できる。

use std::cell::RefCell;

use rusqlite::Connection;

use super::compact::{
    compact_to_low_water, should_compact, CompactItem, CompactOutcome, CompactPhase,
};
use super::history::SessionHistory;
use super::ledger::TokenLedger;

thread_local! {
    static EVENT_SINK: RefCell<Vec<GovernorEvent>> = const { RefCell::new(Vec::new()) };
}

/// 統御が出すイベント。本番経路がここへ積む。テストはこれの順を見る。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GovernorEvent {
    Inspect {
        phase: CompactPhase,
        tokens: usize,
    },
    CompactFired {
        phase: CompactPhase,
        before: usize,
        after: usize,
    },
    SnapshotWritten {
        through_log_id: i64,
        token_count: usize,
    },
    LowWaterUnreachable,
}

/// テストが本番発火点の順を取る。取るたびに空になる。
pub fn take_governor_events() -> Vec<GovernorEvent> {
    EVENT_SINK.with(|s| std::mem::take(&mut *s.borrow_mut()))
}

fn emit(ev: GovernorEvent) {
    EVENT_SINK.with(|s| s.borrow_mut().push(ev));
}

/// 1 セッションのターン統御。
#[derive(Debug, Clone)]
pub struct TurnGovernor {
    pub conversation_high: usize,
    pub conversation_low: usize,
    events: Vec<GovernorEvent>,
    /// 逐語で残せなかった区間をつなぐトピック要約（#1049）。空なら案内 1 行だけ。
    bridge: Vec<super::bridge::BridgeLine>,
}

impl TurnGovernor {
    pub fn new(conversation_high: usize, conversation_low: usize) -> Self {
        Self {
            conversation_high,
            conversation_low,
            events: Vec::new(),
            bridge: Vec::new(),
        }
    }

    /// 開始時・終了時の圧縮で使うトピック要約を載せる。
    pub fn with_bridge(mut self, bridge: Vec<super::bridge::BridgeLine>) -> Self {
        self.bridge = bridge;
        self
    }

    pub fn events(&self) -> &[GovernorEvent] {
        &self.events
    }

    fn push(&mut self, ev: GovernorEvent) {
        emit(ev.clone());
        self.events.push(ev);
    }

    /// ターン開始: 組立結果を検査するだけ。ここでは刈らない。
    pub fn inspect_turn_start(&mut self, tokens: usize) {
        self.push(GovernorEvent::Inspect {
            phase: CompactPhase::TurnStart,
            tokens,
        });
    }

    /// 開始時に高水位を越えていたときだけ、途中超過と同じ圧縮を走らせる。
    pub fn compact_start_if_over(
        &mut self,
        conn: &Connection,
        tokens: usize,
        history: &SessionHistory,
    ) -> Result<Option<CompactOutcome>, anyhow::Error> {
        self.inspect_turn_start(tokens);
        if !should_compact(tokens, self.conversation_high) {
            return Ok(None);
        }
        let mut outcome = self.fire(conn, CompactPhase::MidTurn, history)?;
        outcome.before_tokens = tokens;
        Ok(Some(outcome))
    }

    /// append 後の総量が高水位を超えたとき、合成 user 文字列だけを低水位まで刈る。
    ///
    /// `other_tokens` は system / 構造化 tool など user 以外。user 車線の水位から引く。
    pub fn compact_user_on_append(
        &mut self,
        ledger_total: usize,
        user_items: &[CompactItem],
        other_tokens: usize,
    ) -> Option<CompactOutcome> {
        self.push(GovernorEvent::Inspect {
            phase: CompactPhase::MidTurn,
            tokens: ledger_total,
        });
        if !should_compact(ledger_total, self.conversation_high) {
            return None;
        }
        let high = self.conversation_high.saturating_sub(other_tokens);
        let low = self.conversation_low.saturating_sub(other_tokens);
        let outcome = compact_to_low_water(user_items, high, low);
        self.push(GovernorEvent::CompactFired {
            phase: CompactPhase::MidTurn,
            before: ledger_total,
            after: other_tokens.saturating_add(outcome.after_tokens),
        });
        Some(outcome)
    }

    /// ターン終了直後の正時。超過していれば刈り、スナップショットを追記する。
    ///
    /// 非発火時は `assembled_text`（スナップショット＋差分の全文）を書く。
    /// 差分 items だけを書いて履歴を捨てない。
    pub fn finish_turn(
        &mut self,
        conn: &Connection,
        session_id: &str,
        history: &SessionHistory,
        through_log_id: i64,
        assembled_text: &str,
    ) -> Result<CompactOutcome, anyhow::Error> {
        let before = crate::tokens::estimate_tokens(assembled_text);
        let outcome = if should_compact(before, self.conversation_high) {
            let mut fired = self.fire(conn, CompactPhase::TurnEnd, history)?;
            fired.before_tokens = before;
            fired
        } else {
            CompactOutcome {
                fired: false,
                before_tokens: before,
                after_tokens: before,
                text: assembled_text.to_string(),
                through_log_id: Some(through_log_id),
                low_water_unreachable: false,
                exhausted: false,
            }
        };
        if outcome.low_water_unreachable {
            self.push(GovernorEvent::LowWaterUnreachable);
        }
        persist_snapshot(
            conn,
            session_id,
            &outcome.text,
            through_log_id,
            outcome.after_tokens,
        )?;
        self.push(GovernorEvent::SnapshotWritten {
            through_log_id,
            token_count: outcome.after_tokens,
        });
        Ok(outcome)
    }

    /// Compacts the session's history, reading only the tail of exchange groups the outcome
    /// depends on (#1149).
    fn fire(
        &mut self,
        conn: &Connection,
        phase: CompactPhase,
        history: &SessionHistory,
    ) -> Result<CompactOutcome, anyhow::Error> {
        let (high, low) = (self.conversation_high, self.conversation_low);
        let bridge = &self.bridge;
        let outcome = history.compact_paged(conn, |items| {
            super::compact::compact_with_bridge_cut(items, high, low, bridge)
        })?;
        self.push(GovernorEvent::CompactFired {
            phase,
            before: outcome.before_tokens,
            after: outcome.after_tokens,
        });
        Ok(outcome)
    }
}

/// スナップショット＋水位印より後の差分を組み立てる。開始時 compact はしない。
///
/// #1149: the session is streamed once into a [`SessionHistory`] outline (short refs, completed
/// calls, exchange groups); only the delta rows after the snapshot are read whole. Compaction
/// items are built later, from a tail of the session, only if a compaction fires.
pub fn assemble_from_snapshot(
    conn: &Connection,
    session_id: &str,
    agent_id: &str,
) -> Result<AssembledConversation, anyhow::Error> {
    assemble_from_snapshot_through(conn, session_id, agent_id, i64::MAX)
}

/// D-1164: [`assemble_from_snapshot`] without the inbound speech recorded after
/// `inbound_through` (`i64::MAX`: none hidden). The agent's own rows stay. The snapshot used is
/// the newest one that holds no row after `inbound_through`.
pub fn assemble_from_snapshot_through(
    conn: &Connection,
    session_id: &str,
    agent_id: &str,
    inbound_through: i64,
) -> Result<AssembledConversation, anyhow::Error> {
    let snap = if inbound_through == i64::MAX {
        opencrab_db::queries::latest_conversation_snapshot(conn, session_id)?
    } else {
        opencrab_db::queries::latest_conversation_snapshot_through(
            conn,
            session_id,
            inbound_through,
        )?
    };
    let history = SessionHistory::load_hiding_inbound_after(
        conn,
        session_id,
        agent_id,
        i64::MAX,
        inbound_through,
    )?;
    let after = snap.as_ref().map_or(i64::MIN, |s| s.through_log_id);
    let mut renderer = history.renderer();
    history.render_range(conn, &mut renderer, after, i64::MAX)?;
    let (delta, last_delta_id) = renderer.finish();
    // #826 snapshot は凍結済みテキストの blob で、§9A/refs 描画経路を通らずそのまま連結される。
    // row339: 世代ゲートで復元する。新規凍結（v2 マーカー付き）は生成元が既にクリーン（構造=u/e/c/s・
    // 本文=原文）なのでスクラブせず本文原文のまま復元する（本文の UUID/npub/64hex を再マスクしない＝
    // compaction 後も「本文原文」裁定を守る）。マーカー無しの legacy blob（載せ替え前の歴史データ・
    // 構造に生識別子混在）だけ従来どおり read 時スクラブする。触るのは派生キャッシュの読み出しだけで
    // 正本 session_logs は書き換えない。次の finish_turn で v2 マーカー付きで再永続化され snapshot は自己治癒する。
    let text = match &snap {
        Some(s) => {
            let base = crate::conversation::restore_frozen_snapshot(&s.compacted_conversation);
            if delta.is_empty() {
                base
            } else {
                format!("{base}\n{delta}")
            }
        }
        None if delta.is_empty() => crate::conversation::NO_MESSAGES_MARKER.to_string(),
        None => delta,
    };
    let mut ledger = TokenLedger::new();
    ledger.record("assembled", &text);
    let through = last_delta_id
        .or_else(|| snap.as_ref().map(|s| s.through_log_id))
        .unwrap_or(0);

    Ok(AssembledConversation {
        text,
        tokens: ledger.total(),
        through_log_id: through,
        history,
        ledger,
    })
}

/// 組立結果。
#[derive(Debug, Clone)]
pub struct AssembledConversation {
    pub text: String,
    pub tokens: usize,
    pub through_log_id: i64,
    /// The session's outline. Compaction reads the rows it needs through it.
    pub history: SessionHistory,
    pub ledger: TokenLedger,
}

/// 正本ログから車線付き単位を作る。各行は 1 回だけ測る。
///
/// tool_call と対応 result は同じ [`super::compact::ExchangeGroup`] になる。`logs` は呼び出し側が
/// 既に持つ行（id 順）。
pub fn items_from_logs(
    conn: &Connection,
    session_id: &str,
    agent_id: &str,
    logs: &[opencrab_db::queries::SessionLogRow],
) -> Result<Vec<CompactItem>, anyhow::Error> {
    Ok(SessionHistory::from_rows(conn, session_id, agent_id, logs).items_of_rows(logs))
}

pub(super) fn tool_call_id_from_meta(meta: Option<&str>) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(meta?).ok()?;
    v.get("tool_call_id")
        .and_then(|x| x.as_str())
        .map(ToOwned::to_owned)
}

pub(super) fn tool_call_ids_from_log(log: &opencrab_db::queries::SessionLogRow) -> Vec<String> {
    let Some(meta) = log.metadata_json.as_deref() else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(meta) else {
        return Vec::new();
    };
    let Some(raw) = v.get("tool_calls_json").and_then(|x| x.as_str()) else {
        return Vec::new();
    };
    let Ok(arr) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    arr.as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.get("id")
                        .and_then(|id| id.as_str())
                        .map(ToOwned::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn persist_snapshot(
    conn: &Connection,
    session_id: &str,
    compacted: &str,
    through_log_id: i64,
    token_count: usize,
) -> Result<i64, anyhow::Error> {
    // row339: 生成元の描画は既にクリーン（構造=u/e/c/s 短縮参照・本文=原文）。v2 マーカーを付けて
    // read 時 full スクラブをスキップさせ、本文原文を compaction 後も保つ（[`restore_frozen_snapshot`]）。
    let row = opencrab_db::queries::ConversationSnapshotRow {
        id: None,
        session_id: session_id.to_string(),
        compacted_conversation: crate::conversation::frozen_snapshot_with_marker(compacted),
        through_log_id,
        token_count: token_count as i64,
        created_at: None,
    };
    opencrab_db::queries::insert_conversation_snapshot(conn, &row)
}
