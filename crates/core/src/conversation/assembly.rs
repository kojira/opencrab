use crate::context_budget::{
    assemble_from_snapshot_through, TurnGovernor, CONTEXT_BUDGET_EXHAUSTED,
};
use crate::tokens::estimate_tokens;

/// コンパクション時に最低限保持する最近のログ件数。
/// 旧 `fit_logs_to_budget` 経路（対比テスト用）だけが参照する。
#[allow(dead_code)]
pub(super) const RECENT_MIN_LOGS: usize = 10;
/// コンパクション時に**必ず**保持する直近ユーザー発言の件数（#284）。
///
/// `RECENT_MIN_LOGS` は「直近 N 件のログ」しか保証しない。ツール往復が走ると
/// 直近 10 件が tool_call / tool_result だけで埋まり、ユーザー発言が 1 件も
/// プロンプトに載らないまま応答する（= #284 の事故）。ログ種別に関係なく
/// 「直近のユーザー発言 N 件」を別枠で確保し、予算配分でも最優先で取る。
///
/// 5 件の根拠: 実例では直近 10 件が tool_result 5 + evaluation 2 + 自分の発言 3 で
/// 埋まり、ユーザー発言が 0 件になっていた。ユーザーは指示を短文で連投する
/// （「全員フォローして」「無視？」「つらい」）ため、1〜2 件では直前の言い直しだけを
/// 拾って元の指示を落とす。5 件なら一連の連投をまたいで意図が読める。
pub const RECENT_MIN_USER_SPEECHES: usize = 5;

/// 会話履歴が空のときに `build_conversation_inner` が返すマーカー（#691 の判定にも使う）。
pub const NO_MESSAGES_MARKER: &str = "No messages yet.";

/// LLMへ渡す会話履歴だけを囲む構造タグ（#691）。
///
/// `[ID] [時刻]:` 形式の履歴と生成位置の境界を、ユーザー命令を追加せず明示する。
/// 履歴が空（`NO_MESSAGES_MARKER`）のときはタグを付けない。
pub const CONVERSATION_HISTORY_START: &str = "<conversation_history>";
pub const CONVERSATION_HISTORY_END: &str = "</conversation_history>";

/// セッションログから会話文字列を構築する（トークン予算ベースのコンパクション対応）。
///
/// `context_budget_tokens` はこの会話セクションに使えるトークン予算（`conversation_high`）。
/// Memory Index の注入判定は [`crate::context_budget::apply_line_items`] に一本化する。
/// ここは判定結果（`include_memory_index`）だけを受け取り、部分切り詰めはしない。
pub fn build_conversation_string(
    conn: &rusqlite::Connection,
    session_id: &str,
    agent_id: &str,
    context_budget_tokens: usize,
) -> Result<String, anyhow::Error> {
    build_conversation_string_with_memory_index(
        conn,
        session_id,
        agent_id,
        context_budget_tokens,
        true,
    )
}

/// [`build_conversation_string`] と同じだが、Memory Index を載せるかを呼び出し側が決める。
pub fn build_conversation_string_with_memory_index(
    conn: &rusqlite::Connection,
    session_id: &str,
    agent_id: &str,
    context_budget_tokens: usize,
    include_memory_index: bool,
) -> Result<String, anyhow::Error> {
    build_conversation_string_with_waters(
        conn,
        session_id,
        agent_id,
        context_budget_tokens,
        context_budget_tokens / 2,
        include_memory_index,
    )
}

/// 二水位を明示して会話を組む（#826-B）。開始は組立と検査。高水位超過のときだけ刈る。
///
/// 既定プロフィールの履歴（前置・snapshot+差分・圧縮）。窓を使う軽量ターンは
/// [`build_conversation_string_with_window`] に [`ConversationWindow`] を渡す。
pub fn build_conversation_string_with_waters(
    conn: &rusqlite::Connection,
    session_id: &str,
    agent_id: &str,
    conversation_high: usize,
    conversation_low: usize,
    include_memory_index: bool,
) -> Result<String, anyhow::Error> {
    build_conversation_string_with_window(
        conn,
        session_id,
        agent_id,
        conversation_high,
        conversation_low,
        include_memory_index,
        None,
    )
}

/// 会話文字列の唯一の組立。`window` が履歴の取り方だけを選ぶ。
///
/// - `None`: 既定の履歴。前置（台帳・Memory Index・人物像）、snapshot+差分、圧縮。
/// - `Some`: 窓の履歴（D-1085 §13.1）。前置なし・圧縮なしで、窓の行だけを同じ描画器で並べる。
///
/// 水位（`conversation_*`）と `include_memory_index` は `None` のときだけ使う。
pub fn build_conversation_string_with_window(
    conn: &rusqlite::Connection,
    session_id: &str,
    agent_id: &str,
    conversation_high: usize,
    conversation_low: usize,
    include_memory_index: bool,
    window: Option<ConversationWindow<'_>>,
) -> Result<String, anyhow::Error> {
    build_conversation_string_through(
        conn,
        session_id,
        agent_id,
        conversation_high,
        conversation_low,
        include_memory_index,
        window,
        None,
    )
}

/// D-1164: [`build_conversation_string_with_window`] without the inbound speech recorded after
/// row `inbound_through` (`None`: nothing hidden). The agent's own rows (replies, tool rows,
/// subtask results) are shown whenever they were recorded.
///
/// A turn runs with the caller of the event that started it. A message that arrived after that
/// event (while the turn waited in the session's queue) is not this turn's to answer: it gets its
/// own turn, with its own caller.
#[allow(clippy::too_many_arguments)]
pub fn build_conversation_string_through(
    conn: &rusqlite::Connection,
    session_id: &str,
    agent_id: &str,
    conversation_high: usize,
    conversation_low: usize,
    include_memory_index: bool,
    window: Option<ConversationWindow<'_>>,
    inbound_through: Option<i64>,
) -> Result<String, anyhow::Error> {
    let through = inbound_through.unwrap_or(i64::MAX);
    if let Some(window) = window {
        return build_windowed_history(conn, session_id, agent_id, window, through);
    }
    let prefix = build_context_prefix_sections(conn, session_id, agent_id, include_memory_index);
    let (inner_budget, inner_low) =
        history_waters_after_prefix(&prefix, conversation_high, conversation_low);
    let inner =
        build_conversation_inner(conn, session_id, agent_id, inner_budget, inner_low, through)?;

    // #691: 履歴が空（真似る対象が無い）ときは出力指示を付けない。
    let history_is_empty = inner == NO_MESSAGES_MARKER;

    let mut parts = prefix.ordered();
    if history_is_empty {
        parts.push(inner);
    } else {
        parts.push(format!(
            "{CONVERSATION_HISTORY_START}\n{inner}\n{CONVERSATION_HISTORY_END}"
        ));
    }
    Ok(parts.join("\n\n"))
}

/// D-1085 §13: which rows a lightweight turn's history window is cut from.
#[derive(Debug, Clone, Copy)]
pub enum RecentWindow<'a> {
    /// The session as it is now.
    Live,
    /// A provisional run's snapshot: the rows with `id <= high_water`, then `pending` (rows that
    /// are not written yet, in order). Nothing newer than `high_water` is read.
    Snapshot {
        high_water: i64,
        pending: &'a [opencrab_db::queries::SessionLogRow],
    },
}

/// D-1085 §13.1: the history a lightweight turn renders — which rows, and from how many speech
/// rows back.
#[derive(Debug, Clone, Copy)]
pub struct ConversationWindow<'a> {
    /// Start at the `speech_rows`-th most recent speech row (a window always starts at a speech
    /// row, so tool and system rows do not push a whole turn out of it).
    pub speech_rows: usize,
    /// The rows the window is cut from.
    pub rows: RecentWindow<'a>,
}

/// D-1085 §13.1: the row rendering of [`build_conversation_string_with_waters`] over every
/// retained row (speech, tool, system) from the window's speech row on. No prefix sections
/// (ledger, memory index, impressions), no snapshot and no compaction.
fn build_windowed_history(
    conn: &rusqlite::Connection,
    session_id: &str,
    agent_id: &str,
    window: ConversationWindow<'_>,
    bound: i64,
) -> Result<String, anyhow::Error> {
    // #1149: the session is streamed once into an outline (refs numbered over every row); only the
    // window's rows are read whole.
    let (through, pending): (i64, &[opencrab_db::queries::SessionLogRow]) = match window.rows {
        RecentWindow::Live => (i64::MAX, &[]),
        RecentWindow::Snapshot {
            high_water,
            pending,
        } => (high_water, pending),
    };
    let mut history = crate::context_budget::SessionHistory::load_hiding_inbound_after(
        conn, session_id, agent_id, through, bound,
    )?;
    for row in pending {
        history.observe_pending(row);
    }
    // The window starts at the `speech_rows`-th most recent speech row, counting `pending` first.
    let nth = window.speech_rows.saturating_sub(1);
    let pending_speech: Vec<usize> = pending
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, row)| row.log_type == "speech")
        .map(|(i, _)| i)
        .collect();
    let (after_id, pending_from) = match pending_speech.get(nth) {
        Some(&i) => (None, i),
        None => {
            let start = history.nth_newest_speech_id(nth - pending_speech.len());
            (Some(start.map_or(i64::MIN, |id| id - 1)), 0)
        }
    };
    let mut renderer = history.renderer();
    if let Some(after) = after_id {
        history.render_range(conn, &mut renderer, after, through)?;
    }
    for row in &pending[pending_from..] {
        renderer.push(row);
    }
    let (inner, _) = renderer.finish();
    if inner.is_empty() {
        return Ok(NO_MESSAGES_MARKER.to_string());
    }
    Ok(format!(
        "{CONVERSATION_HISTORY_START}\n{inner}\n{CONVERSATION_HISTORY_END}"
    ))
}

/// 履歴本文（`<conversation_history>` の内側）に使える二水位。
///
/// `conversation_high` / `conversation_low` から、会話車線に計上する前置（台帳・人物像）、
/// その区切り、履歴タグを引いた値。開始組立とターン終了の正時（D-1077）が同じ量
/// （組立本文の token）を同じ水位で比べるための単一の計算。ずれると、終了時が書いた
/// スナップショットを次の開始時が毎ターン刈り直してプロンプトキャッシュが切れる。
pub fn conversation_history_waters(
    conn: &rusqlite::Connection,
    session_id: &str,
    agent_id: &str,
    conversation_high: usize,
    conversation_low: usize,
) -> (usize, usize) {
    // [Memory Index] は fixed 済みで水位から引かないので組み立てない。
    let prefix = build_context_prefix_sections(conn, session_id, agent_id, false);
    history_waters_after_prefix(&prefix, conversation_high, conversation_low)
}

fn history_waters_after_prefix(
    prefix: &ContextPrefixSections,
    conversation_high: usize,
    conversation_low: usize,
) -> (usize, usize) {
    // conversation_high から引くのは会話車線（台帳・人物像）。MI は fixed 済み。
    let mut inner_budget = conversation_high;
    for section in prefix.billed() {
        inner_budget = inner_budget.saturating_sub(estimate_tokens(section));
    }
    // #536: 最後の `parts.join("\n\n")` の区切りも出力へ含まれるので計上する。
    // 会話車線の区切りだけを conversation_high から引く（MI は fixed 済み）。
    inner_budget = inner_budget.saturating_sub(prefix.billed().count() * estimate_tokens("\n\n"));
    // #691: 非空履歴を囲む開始・終了タグと改行を会話予算から先に引く。
    // 空履歴ではタグを付けないため、この予約分は使われない。
    let boundary_cost = estimate_tokens(CONVERSATION_HISTORY_START)
        + estimate_tokens(CONVERSATION_HISTORY_END)
        + estimate_tokens("\n\n");
    inner_budget = inner_budget.saturating_sub(boundary_cost);
    let prefix_cost = conversation_high.saturating_sub(inner_budget);
    (inner_budget, conversation_low.saturating_sub(prefix_cost))
}

/// 会話本文の前に置く固定セクション（台帳 / [Memory Index] / [Impressions]）。
struct ContextPrefixSections {
    ledger: Option<String>,
    memory_index: Option<String>,
    impressions: Option<String>,
}

impl ContextPrefixSections {
    fn billed(&self) -> impl Iterator<Item = &String> {
        self.ledger.iter().chain(self.impressions.iter())
    }

    fn ordered(&self) -> Vec<String> {
        let mut parts = Vec::new();
        if let Some(s) = &self.ledger {
            parts.push(s.clone());
        }
        if let Some(s) = &self.memory_index {
            parts.push(s.clone());
        }
        if let Some(s) = &self.impressions {
            parts.push(s.clone());
        }
        parts
    }
}

/// すべて `session_id` を「いま走っているセッション」として解決する。best-effort で、
/// どれが欠けても会話構築は続行する。
///
/// Memory Index の注入判定は呼び出し側（`apply_line_items`）が行う。
fn build_context_prefix_sections(
    conn: &rusqlite::Connection,
    session_id: &str,
    agent_id: &str,
    include_memory_index: bool,
) -> ContextPrefixSections {
    // タスク台帳（前向きワーキング状態）を会話の先頭に前置する。
    // system prompt 側は 1h キャッシュされるため、毎ターン変わる台帳状態はここに置く。
    // 台帳の読み出し失敗で返信自体を殺さない（warn して台帳なしで続行）。
    let ledger = match crate::task_ledger::build_ledger_section(conn, agent_id, session_id) {
        Ok(section) => section,
        Err(e) => {
            tracing::warn!("failed to build task ledger section for session {session_id}: {e}");
            None
        }
    };

    // [Memory Index]: 長期記憶のコンパクトな目次を常時前置する（月次要約 + 本人が
    // 宣言した記憶の単位 + 未宣言の現在月 topic、short_id 付き）。台帳と同じく
    // 「動的状態は会話側」（system は 1h キャッシュ）。best-effort — 失敗しても
    // 返信は殺さない。
    // コンパクション時の [Past context summary]（build_conversation_inner 内、
    // 現セッションの topic のみ）とは役割が異なり、こちらは現セッション由来の
    // topic を除外するため short_id が両方に出ることはない（invariant）。
    // 宣言ユニットはエージェント単位（生涯スコープ）でこちらにだけ出る
    // （get_topic_nodes_for_session は node_type='topic' しか拾わない / #403）。
    // 入れる/入れないは `apply_line_items` の判定をそのまま使う。部分切り詰めはしない。
    let memory_index = if include_memory_index {
        match crate::memory_index::build_memory_index_section(conn, agent_id, session_id) {
            Ok(section) => section,
            Err(e) => {
                tracing::warn!(
                    "failed to build memory index section for session {session_id}: {e}"
                );
                None
            }
        }
    } else {
        None
    };

    // [Impressions]: いま話している相手の人物像（#314）。人物像は agent スコープ
    // （経路をまたいで同じ相手なら同じ 1 行）だが、**載せるのは直近の発話者の分だけ**で、
    // 人数もフィールド長もビルダ側で上限が掛かっている。台帳・memory index と同じく
    // best-effort — 読み出しに失敗しても返信は殺さない。
    let impressions =
        match crate::impression_section::build_impression_section(conn, agent_id, session_id) {
            Ok(section) => section,
            Err(e) => {
                tracing::warn!("failed to build impression section for session {session_id}: {e}");
                None
            }
        };

    ContextPrefixSections {
        ledger,
        memory_index,
        impressions,
    }
}

/// 会話文字列本体の構築（タスク台帳の前置は `build_conversation_string` 側で行う）。
///
/// 開始時はスナップショット＋差分の組立と検査だけ。高水位超過のときだけ低水位まで刈る。
/// 現行の開始時 `fit_logs_to_budget` は走らせない。
fn build_conversation_inner(
    conn: &rusqlite::Connection,
    session_id: &str,
    agent_id: &str,
    conversation_high: usize,
    conversation_low: usize,
    through: i64,
) -> Result<String, anyhow::Error> {
    let assembled = assemble_from_snapshot_through(conn, session_id, agent_id, through)?;
    if assembled.text == NO_MESSAGES_MARKER {
        return Ok(assembled.text);
    }
    let bridge = crate::context_budget::load_bridge_lines(conn, agent_id, session_id)?;
    let mut gov = TurnGovernor::new(conversation_high, conversation_low).with_bridge(bridge);
    let Some(outcome) = gov.compact_start_if_over(conn, assembled.tokens, &assembled.history)?
    else {
        return Ok(assembled.text);
    };
    if outcome.exhausted {
        return Err(anyhow::anyhow!(
            "{CONTEXT_BUDGET_EXHAUSTED}: conversation tokens after inviolable lanes exceed input_high"
        ));
    }
    Ok(outcome.text)
}
