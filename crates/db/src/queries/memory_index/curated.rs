use anyhow::Result;
use rusqlite::{params, Connection};

#[allow(unused_imports)]
use super::*;

// ============================================
// キュレーション記憶の節（D-1157 / #1145）
// ============================================
//
// エージェントが手書きした curated 記憶（`long_term/<見出し>` / `user_profile` /
// `agent_rules`）を、記憶の木（`memory_index_nodes`）に **節** として写す。
//
// - 節は `node_type='topic'` + `source_type='curated'`。session_log を前提にする既存処理
//   （索引ビルド・キーワード補完・月次ロールアップ・[Memory Index] の topic 行）は
//   どれも `source_type='session_log'` か session/period の親子で topic を絞るので、節は
//   そこに混ざらない。
// - 親は同名のカテゴリノード（`resolve_or_create_tag`）。browse ではカテゴリの下に見える。
// - 本文は `summary` にそのまま持つ（要約し直さない）。FTS にも載り、
//   `retrieve_memory_nodes` は summary を返すので本文がそのまま読める。
// - id は `cursec-<curated 行 id>`。curated 行の id は upsert で変わらないので、本文が
//   書き換わっても同じ節を更新する。
// - 元の `memory_curated` 行は消さない。節はその写しで、行が消えたら節も消す。

/// 節として木に写す curated カテゴリ。`long_term` は `long_term/<見出し>` の各行が
/// 1 節、`user_profile` / `agent_rules` は行ごとに固定のカテゴリ名の下に置く。
const PROFILE_CATEGORY: &str = "ユーザープロフィール";
const RULES_CATEGORY: &str = "エージェントのルール";

/// 節 id の接頭辞。
const SECTION_ID_PREFIX: &str = "cursec-";

/// 1 回の同期で何をしたか。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CuratedSyncOutcome {
    pub created: usize,
    pub updated: usize,
    pub removed: usize,
}

impl CuratedSyncOutcome {
    pub fn changed(&self) -> usize {
        self.created + self.updated + self.removed
    }
}

/// curated 1 行を、置き場所（カテゴリ名）と節の見出しに分ける。対象外なら `None`。
fn placement(category: &str) -> Option<(String, String)> {
    if let Some(heading) = category.strip_prefix("long_term/") {
        let heading = heading.trim();
        if heading.is_empty() {
            return None;
        }
        return Some((heading.to_string(), heading.to_string()));
    }
    let (cat, base) = if let Some(rest) = category.strip_prefix("user_profile") {
        (PROFILE_CATEGORY, rest)
    } else if let Some(rest) = category.strip_prefix("agent_rules") {
        (RULES_CATEGORY, rest)
    } else {
        return None;
    };
    // 素の `user_profile` は見出しもカテゴリ名。`user_profile/<x>` は `<x>` を見出しにする。
    let heading = match base.strip_prefix('/').map(str::trim) {
        Some(h) if !h.is_empty() => h.to_string(),
        Some(_) => return None,
        None if base.is_empty() => cat.to_string(),
        None => return None,
    };
    Some((cat.to_string(), heading))
}

struct CuratedRow {
    id: String,
    category: String,
    content: String,
}

fn list_section_sources(conn: &Connection, agent_id: &str) -> Result<Vec<CuratedRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, category, content FROM memory_curated
         WHERE agent_id = ?1
           AND (category LIKE 'long_term/_%'
                OR category IN ('user_profile', 'agent_rules')
                OR category LIKE 'user_profile/_%' OR category LIKE 'agent_rules/_%')
         ORDER BY category ASC",
    )?;
    let rows = stmt.query_map(params![agent_id], |row| {
        Ok(CuratedRow {
            id: row.get(0)?,
            category: row.get(1)?,
            content: row.get(2)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// curated 記憶を木の節に同期する（LLM を使わない・冪等）。
///
/// 本文・見出し・置き場所が変わった節だけを書き換え、元の行が消えた節は消す。
/// 変化が無ければ何も書かない。
pub fn sync_curated_sections(
    conn: &Connection,
    agent_id: &str,
    now: &str,
) -> Result<CuratedSyncOutcome> {
    let mut outcome = CuratedSyncOutcome::default();
    let sources = list_section_sources(conn, agent_id)?;
    let mut live_ids = std::collections::HashSet::new();
    for row in &sources {
        let Some((category, heading)) = placement(&row.category) else {
            continue;
        };
        let node_id = format!("{SECTION_ID_PREFIX}{}", row.id);
        live_ids.insert(node_id.clone());
        let parent_id = resolve_or_create_tag(conn, agent_id, &category, now)?;
        let parent_depth = get_index_node(conn, &parent_id)?
            .map(|n| n.depth)
            .unwrap_or(1);
        match get_index_node(conn, &node_id)? {
            Some(node)
                if node.title == heading
                    && node.summary == row.content
                    && node.parent_id.as_deref() == Some(parent_id.as_str()) => {}
            Some(node) => {
                update_section(conn, &node, &parent_id, parent_depth, &heading, row, now)?;
                outcome.updated += 1;
            }
            None => {
                insert_section(
                    conn,
                    agent_id,
                    &node_id,
                    &parent_id,
                    parent_depth,
                    &heading,
                    row,
                    now,
                )?;
                outcome.created += 1;
            }
        }
    }
    for stale in list_section_node_ids(conn, agent_id)? {
        if !live_ids.contains(&stale) {
            delete_index_node(conn, &stale)?;
            outcome.removed += 1;
        }
    }
    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
fn insert_section(
    conn: &Connection,
    agent_id: &str,
    node_id: &str,
    parent_id: &str,
    parent_depth: i32,
    heading: &str,
    row: &CuratedRow,
    now: &str,
) -> Result<()> {
    let node = IndexNodeRow {
        id: node_id.to_string(),
        agent_id: agent_id.to_string(),
        parent_id: Some(parent_id.to_string()),
        node_type: "topic".to_string(),
        source_type: "curated".to_string(),
        title: heading.to_string(),
        summary: row.content.clone(),
        start_log_id: None,
        end_log_id: None,
        source_session_id: None,
        date_from: None,
        date_to: None,
        depth: parent_depth + 1,
        child_count: 0,
        token_count: 0,
        created_at: now.to_string(),
        updated_at: now.to_string(),
        short_id: Some(next_short_id(conn, agent_id, "t")?),
        keywords_json: "[]".to_string(),
        summary_refreshed_at: None,
    };
    insert_index_node(conn, &node)?;
    // read-back: OR IGNORE が CHECK 違反や short_id 衝突を握り潰していないか（#344）。
    if get_index_node(conn, node_id)?.is_none() {
        anyhow::bail!("節「{heading}」を木に作れませんでした");
    }
    refresh_child_count(conn, parent_id)
}

fn update_section(
    conn: &Connection,
    node: &IndexNodeRow,
    parent_id: &str,
    parent_depth: i32,
    heading: &str,
    row: &CuratedRow,
    now: &str,
) -> Result<()> {
    with_index_savepoint(conn, |tx| {
        tx.execute(
            "UPDATE memory_index_nodes
             SET parent_id = ?1, depth = ?2, title = ?3, summary = ?4, updated_at = ?5
             WHERE id = ?6",
            params![
                parent_id,
                parent_depth + 1,
                heading,
                row.content,
                now,
                node.id
            ],
        )?;
        fts_upsert_node(
            tx,
            &node.id,
            &node.agent_id,
            &node.node_type,
            &node.source_type,
            heading,
            &row.content,
            &node.keywords_json,
        )?;
        refresh_child_count(tx, parent_id)?;
        if let Some(old_parent) = node.parent_id.as_deref().filter(|p| *p != parent_id) {
            refresh_child_count(tx, old_parent)?;
        }
        Ok(())
    })
}

fn refresh_child_count(conn: &Connection, parent_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE memory_index_nodes
         SET child_count = (SELECT COUNT(*) FROM memory_index_nodes c WHERE c.parent_id = ?1)
         WHERE id = ?1",
        params![parent_id],
    )?;
    Ok(())
}

fn list_section_node_ids(conn: &Connection, agent_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT id FROM memory_index_nodes WHERE agent_id = ?1 AND source_type = 'curated'",
    )?;
    let rows = stmt.query_map(params![agent_id], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// 木に本文どおり写っている curated 行の id。プロンプトはこれらを丸ごと注入せず、
/// 木の節（[Memory Index] の見出し行）から引かせる。写っていない行（同期前・同期失敗）は
/// 従来どおりプロンプトに残す。
pub fn list_curated_ids_in_tree(
    conn: &Connection,
    agent_id: &str,
) -> Result<std::collections::HashSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT c.id FROM memory_curated c
         JOIN memory_index_nodes n ON n.id = 'cursec-' || c.id
         WHERE c.agent_id = ?1 AND n.agent_id = ?1 AND n.summary = c.content",
    )?;
    let rows = stmt.query_map(params![agent_id], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// [Memory Index] に並べる節（見出し順）。
pub fn list_curated_section_nodes(conn: &Connection, agent_id: &str) -> Result<Vec<IndexNodeRow>> {
    let sql = format!(
        "SELECT {INDEX_NODE_COLUMNS} FROM memory_index_nodes
         WHERE agent_id = ?1 AND source_type = 'curated' AND node_type = 'topic'
         ORDER BY title ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![agent_id], index_node_from_row)?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::placement;

    #[test]
    fn placement_maps_each_curated_kind() {
        assert_eq!(
            placement("long_term/送金ルール"),
            Some(("送金ルール".into(), "送金ルール".into()))
        );
        assert_eq!(
            placement("user_profile"),
            Some(("ユーザープロフィール".into(), "ユーザープロフィール".into()))
        );
        assert_eq!(
            placement("agent_rules/口調"),
            Some(("エージェントのルール".into(), "口調".into()))
        );
        assert_eq!(placement("long_term/ "), None);
        assert_eq!(placement("daily_log/2026-08-11"), None);
        assert_eq!(placement("reflection"), None);
        assert_eq!(placement("user_profiles"), None);
    }
}
