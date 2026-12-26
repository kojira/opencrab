//! One turn's view of a session's history without holding the session in memory (#1149).
//!
//! [`SessionHistory::load`] streams the session once and keeps only an outline per retained row
//! (id, exchange group, speech flags) and what rendering needs from every row: the short refs
//! (§9A), the completed tool call ids, the unresolved exchange groups and the duplicate spawn
//! acks. Row bodies are read only for the rows a turn renders: the delta after a snapshot, a
//! window's rows, or a tail of exchange groups that compaction pages back through
//! ([`SessionHistory::compact_paged`]).

use std::collections::{BTreeSet, HashMap, HashSet};

use opencrab_db::queries::SessionLogRow;
use rusqlite::Connection;

use super::compact::{CompactItem, CompactLane, CompactOutcome};
use crate::conversation::{format_single_log_with_echo, spawn_ack_subtask_id, ConversationRefs};

/// Newest user speech rows whose exchange groups stay in the recent lane.
const NEWEST_USER_ROWS: usize = 5;
/// Newest rows whose exchange groups stay in the recent lane.
const RECENT_TAIL_ROWS: usize = 8;
/// Rows of the first tail page compaction reads. Each further page is four times larger.
const FIRST_PAGE_ROWS: usize = 512;
/// Rows read from the DB per query when rendering a range.
const RENDER_PAGE_ROWS: usize = 1_000;

#[derive(Debug, Clone, Copy)]
struct OutlineRow {
    id: Option<i64>,
    gid: u64,
    speech: bool,
    user: bool,
}

/// The outline of a session's retained rows (see the module doc).
#[derive(Debug, Clone)]
pub struct SessionHistory {
    session_id: String,
    agent_id: String,
    refs: ConversationRefs,
    completed: HashSet<String>,
    rows: Vec<OutlineRow>,
    unresolved: HashSet<u64>,
    dup_spawns: HashSet<usize>,
    last_gid: u64,
    // Grouping state while rows are observed.
    open_group: Option<u64>,
    call_to_group: HashMap<String, u64>,
    calls: Vec<(String, u64)>,
    spawns: Vec<(u64, usize, String)>,
}

impl SessionHistory {
    fn new(conn: &Connection, session_id: &str, agent_id: &str) -> Self {
        let mut refs = ConversationRefs::new(agent_id);
        if let Ok(Some(agent)) = opencrab_db::queries::get_agent(conn, agent_id) {
            refs.set_agent_name(agent.name);
        }
        Self {
            session_id: session_id.to_string(),
            agent_id: agent_id.to_string(),
            refs,
            completed: HashSet::new(),
            rows: Vec::new(),
            unresolved: HashSet::new(),
            dup_spawns: HashSet::new(),
            last_gid: 0,
            open_group: None,
            call_to_group: HashMap::new(),
            calls: Vec::new(),
            spawns: Vec::new(),
        }
    }

    /// Streams the session's rows with `id <= through_id` (bodies only where the outline needs
    /// them) and builds the outline.
    pub fn load(
        conn: &Connection,
        session_id: &str,
        agent_id: &str,
        through_id: i64,
    ) -> anyhow::Result<Self> {
        Self::load_hiding_inbound_after(conn, session_id, agent_id, through_id, i64::MAX)
    }

    /// D-1164: [`Self::load`] without the inbound speech rows (speech not by the agent) whose id
    /// is after `inbound_through`. Hidden rows are not in the outline, so nothing renders,
    /// numbers or compacts them.
    pub fn load_hiding_inbound_after(
        conn: &Connection,
        session_id: &str,
        agent_id: &str,
        through_id: i64,
        inbound_through: i64,
    ) -> anyhow::Result<Self> {
        let mut history = Self::new(conn, session_id, agent_id);
        opencrab_db::queries::for_each_session_log_outline(conn, session_id, through_id, |log| {
            let later_inbound = log.log_type == "speech"
                && log.id.is_some_and(|id| id > inbound_through)
                && log.speaker_id.as_deref() != Some(agent_id);
            if !later_inbound {
                history.observe(&log);
            }
            Ok(())
        })?;
        history.finish();
        Ok(history)
    }

    /// The outline of rows already in memory (in id order).
    pub fn from_rows(
        conn: &Connection,
        session_id: &str,
        agent_id: &str,
        logs: &[SessionLogRow],
    ) -> Self {
        let mut history = Self::new(conn, session_id, agent_id);
        for log in logs {
            history.observe(log);
        }
        history.finish();
        history
    }

    /// Rows not written yet (a provisional run's pending rows): they number refs and complete tool
    /// calls like the rows before them, but are not part of the outline.
    pub(crate) fn observe_pending(&mut self, log: &SessionLogRow) {
        self.refs.observe(log);
        if let Some(id) = completed_call_id(log) {
            self.completed.insert(id);
        }
    }

    fn observe(&mut self, log: &SessionLogRow) {
        if !crate::conversation::is_retained_in_conversation(log) {
            return;
        }
        let pos = self.rows.len();
        self.refs.observe(log);
        if let Some(id) = completed_call_id(log) {
            self.completed.insert(id);
        }
        let speech = log.log_type == "speech";
        let user = speech
            && log
                .speaker_id
                .as_deref()
                .is_some_and(|s| s != self.agent_id);
        let assistant = speech && log.speaker_id.as_deref() == Some(self.agent_id.as_str());
        let gid = if user {
            self.open_group = None;
            self.new_group()
        } else if assistant {
            let gid = self.new_group();
            self.open_group = Some(gid);
            gid
        } else if log.log_type == "tool_call" {
            let gid = match self.open_group {
                Some(gid) => gid,
                None => {
                    let gid = self.new_group();
                    self.open_group = Some(gid);
                    gid
                }
            };
            for id in super::governor::tool_call_ids_from_log(log) {
                self.call_to_group.insert(id.clone(), gid);
                self.calls.push((id, gid));
            }
            gid
        } else if log.log_type == "tool_result" || log.log_type == "tool_cancelled" {
            let joined = super::governor::tool_call_id_from_meta(log.metadata_json.as_deref())
                .and_then(|id| self.call_to_group.get(&id).copied())
                .or(self.open_group);
            match joined {
                Some(gid) => gid,
                None => self.new_group(),
            }
        } else {
            self.open_group = None;
            self.new_group()
        };
        if let Some(sid) = spawn_ack_subtask_id(log) {
            self.spawns.push((gid, pos, sid));
        }
        self.rows.push(OutlineRow {
            id: log.id,
            gid,
            speech,
            user,
        });
    }

    fn new_group(&mut self) -> u64 {
        self.last_gid += 1;
        self.last_gid
    }

    fn finish(&mut self) {
        for (id, gid) in std::mem::take(&mut self.calls) {
            if !self.completed.contains(&id) {
                self.unresolved.insert(gid);
            }
        }
        self.call_to_group = HashMap::new();
        // A parallel batch records one spawn ack per call; only the first one in item order
        // (group, then row) is shown (row295 item4).
        let mut spawns = std::mem::take(&mut self.spawns);
        spawns.sort_by_key(|(gid, pos, _)| (*gid, *pos));
        let mut seen = HashSet::new();
        for (_, pos, sid) in spawns {
            if !seen.insert(sid) {
                self.dup_spawns.insert(pos);
            }
        }
    }

    /// The newest retained row id (0 when the session has none).
    pub fn last_id(&self) -> i64 {
        self.rows.iter().rev().find_map(|r| r.id).unwrap_or(0)
    }

    fn position_of(&self, id: i64) -> Option<usize> {
        self.rows.binary_search_by_key(&Some(id), |r| r.id).ok()
    }

    /// A renderer for rows of this session (the delta and window rendering).
    pub(crate) fn renderer(&self) -> RowRenderer<'_> {
        RowRenderer {
            history: self,
            seen_spawns: HashSet::new(),
            out: String::new(),
            rendered: 0,
            last_id: None,
        }
    }

    /// Renders the retained rows with `after_id < id <= through_id`, reading them in pages.
    pub(crate) fn render_range(
        &self,
        conn: &Connection,
        renderer: &mut RowRenderer<'_>,
        after_id: i64,
        through_id: i64,
    ) -> anyhow::Result<()> {
        let mut after = after_id;
        loop {
            let page = opencrab_db::queries::list_session_logs_between(
                conn,
                &self.session_id,
                after,
                through_id,
                RENDER_PAGE_ROWS,
            )?;
            let Some(last) = page.last().and_then(|r| r.id) else {
                return Ok(());
            };
            for log in &page {
                if log.id.and_then(|id| self.position_of(id)).is_some() {
                    renderer.push(log);
                }
            }
            after = last;
        }
    }

    /// The id of the `nth` (0-based) newest speech row, if the session has that many.
    pub(crate) fn nth_newest_speech_id(&self, nth: usize) -> Option<i64> {
        self.rows
            .iter()
            .rev()
            .filter(|r| r.speech)
            .nth(nth)
            .and_then(|r| r.id)
    }

    /// The compaction items of `logs`, which are the rows this outline was built from.
    pub(crate) fn items_of_rows(&self, logs: &[SessionLogRow]) -> Vec<CompactItem> {
        let retained = logs
            .iter()
            .filter(|l| crate::conversation::is_retained_in_conversation(l))
            .cloned()
            .enumerate()
            .collect();
        self.items_for(retained)
    }

    /// Runs `compact` over a tail of whole exchange groups, plus every unresolved group, growing
    /// the tail until `compact` reports that it cut (older groups cannot change the outcome) or the
    /// whole session is read. `compact` returns the outcome and whether it cut.
    pub(crate) fn compact_paged(
        &self,
        conn: &Connection,
        mut compact: impl FnMut(&[CompactItem]) -> (CompactOutcome, bool),
    ) -> anyhow::Result<CompactOutcome> {
        let n = self.rows.len();
        let mut page = FIRST_PAGE_ROWS;
        loop {
            let start = n.saturating_sub(page);
            let mut gids: HashSet<u64> = self.rows[start..].iter().map(|r| r.gid).collect();
            gids.extend(self.unresolved.iter().copied());
            gids.insert(self.last_gid);
            let positions: BTreeSet<usize> = self
                .rows
                .iter()
                .enumerate()
                .filter(|(_, r)| gids.contains(&r.gid))
                .map(|(i, _)| i)
                .collect();
            let rows = self.load_positions(conn, &positions)?;
            let items = self.items_for(rows);
            let (outcome, cut) = compact(&items);
            if cut || start == 0 {
                return Ok(outcome);
            }
            page = page.saturating_mul(4);
        }
    }

    /// Reads the rows at `positions`, one range query per run of consecutive positions.
    fn load_positions(
        &self,
        conn: &Connection,
        positions: &BTreeSet<usize>,
    ) -> anyhow::Result<Vec<(usize, SessionLogRow)>> {
        let mut out = Vec::with_capacity(positions.len());
        let mut iter = positions.iter().copied().peekable();
        while let Some(first) = iter.next() {
            let mut last = first;
            while iter.peek() == Some(&(last + 1)) {
                last = iter.next().unwrap_or(last);
            }
            let (Some(from), Some(to)) = (self.rows[first].id, self.rows[last].id) else {
                continue;
            };
            let mut after = from - 1;
            loop {
                let page = opencrab_db::queries::list_session_logs_between(
                    conn,
                    &self.session_id,
                    after,
                    to,
                    RENDER_PAGE_ROWS,
                )?;
                let Some(page_last) = page.last().and_then(|r| r.id) else {
                    break;
                };
                for log in page {
                    if let Some(pos) = log.id.and_then(|id| self.position_of(id)) {
                        out.push((pos, log));
                    }
                }
                after = page_last;
            }
        }
        Ok(out)
    }

    /// Compaction items, in the order of their exchange groups (group, then row).
    fn items_for(&self, mut rows: Vec<(usize, SessionLogRow)>) -> Vec<CompactItem> {
        rows.sort_by_key(|(pos, _)| (self.rows[*pos].gid, *pos));
        let mut recent_gids: HashSet<u64> = self
            .rows
            .iter()
            .rev()
            .filter(|r| r.user)
            .take(NEWEST_USER_ROWS)
            .map(|r| r.gid)
            .collect();
        recent_gids.extend(self.rows.iter().rev().take(RECENT_TAIL_ROWS).map(|r| r.gid));
        let mut items = Vec::with_capacity(rows.len());
        for (pos, log) in rows {
            if self.dup_spawns.contains(&pos) {
                continue;
            }
            let gid = self.rows[pos].gid;
            let text = format_single_log_with_echo(&log, Some(&self.completed), Some(&self.refs));
            // row318 検知器（items 経路も同じ描画器を通る）。#847: speech 本文は対象外（構造ヘッダは見る）。
            if let Some(line) = crate::conversation::leaked_identifier_in_render(&log, &text) {
                tracing::warn!(
                    session_id = %self.session_id,
                    log_id = log.id.unwrap_or(0),
                    log_type = %log.log_type,
                    leaked = %line,
                    "items 描画に生識別子が残存（描画器バグ・短縮形が出ていない）"
                );
            }
            let key = format!("log:{}", log.id.unwrap_or(pos as i64));
            let tokens = crate::tokens::measure_item_tokens(&text);
            // #1049: 話者で抜き出さない。必ず残すのは未決着のツール組だけ。
            let must_keep = self.unresolved.contains(&gid);
            let lane = if must_keep || recent_gids.contains(&gid) {
                CompactLane::RecentVerbatim
            } else if log.log_type == "tool_call" || log.log_type == "tool_result" {
                CompactLane::Echoable
            } else {
                CompactLane::OldHistory
            };
            items.push(CompactItem {
                key,
                tokens,
                text,
                lane,
                log_id: log.id,
                must_keep,
                group_id: Some(gid),
            });
        }
        items
    }
}

fn completed_call_id(log: &SessionLogRow) -> Option<String> {
    if log.log_type == "tool_result" || log.log_type == "tool_cancelled" {
        super::governor::tool_call_id_from_meta(log.metadata_json.as_deref())
    } else {
        None
    }
}

/// Renders rows the way a turn's conversation shows them: short refs numbered over the whole
/// session, completed tool calls, and a parallel batch's spawn acks once.
pub(crate) struct RowRenderer<'a> {
    history: &'a SessionHistory,
    seen_spawns: HashSet<String>,
    out: String,
    rendered: usize,
    last_id: Option<i64>,
}

impl RowRenderer<'_> {
    pub(crate) fn push(&mut self, log: &SessionLogRow) {
        if let Some(id) = log.id {
            self.last_id = Some(id);
        }
        // 並行バッチの spawn 受理（同一 subtask を call ごとに重複記録）は初出だけ残す（row295 item4）。
        if let Some(sid) = spawn_ack_subtask_id(log) {
            if !self.seen_spawns.insert(sid) {
                return;
            }
        }
        let h = self.history;
        let text = format_single_log_with_echo(log, Some(&h.completed), Some(&h.refs));
        // row318 検知器: delta 描画に生識別子が残る＝描画器のバグ。fail-loud に WARN。
        // #847/row339: speech 本文は原文のまま描画するので検知対象から外す（構造ヘッダ行は見る）。
        if let Some(line) = crate::conversation::leaked_identifier_in_render(log, &text) {
            tracing::warn!(
                session_id = %h.session_id,
                log_id = log.id.unwrap_or(0),
                log_type = %log.log_type,
                leaked = %line,
                "delta 描画に生識別子が残存（描画器バグ・短縮形が出ていない）"
            );
        }
        if self.rendered > 0 {
            self.out.push('\n');
        }
        self.out.push_str(&text);
        self.rendered += 1;
    }

    /// The rendered rows joined by newlines, and the id of the last row pushed (shown or not).
    pub(crate) fn finish(self) -> (String, Option<i64>) {
        (self.out, self.last_id)
    }
}
