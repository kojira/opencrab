// ============================================
// キュレーション記憶の節（D-1157 / #1145）: curated 行 → 木の節の同期
// ============================================

fn curate_section_source(conn: &Connection, id: &str, category: &str, content: &str) {
    upsert_curated_memory(
        conn,
        &CuratedMemoryRow {
            id: id.to_string(),
            agent_id: "a1".to_string(),
            category: category.to_string(),
            content: content.to_string(),
            created_at: String::new(),
        },
    )
    .unwrap();
}

fn curated_fts_hits(conn: &Connection, q: &str) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT node_id FROM memory_index_fts WHERE agent_id = 'a1' AND memory_index_fts MATCH ?1")
        .unwrap();
    stmt.query_map(params![q], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<std::result::Result<_, _>>()
        .unwrap()
}

#[test]
fn sections_land_under_same_named_category_with_full_text() {
    let conn = setup();
    curate_section_source(&conn, "c1", "long_term/送金ルール", "- 送金は kojira の確認を取ってから");
    curate_section_source(&conn, "c2", "user_profile", "kojira は Asia/Tokyo");
    curate_section_source(&conn, "c3", "daily_log/2026-08-11", "日記");
    curate_section_source(&conn, "c4", "reflection", "ふりかえり");

    let out = sync_curated_sections(&conn, "a1", "2026-12-13T00:00:00Z").unwrap();
    assert_eq!(out, CuratedSyncOutcome { created: 2, updated: 0, removed: 0 });

    let sec = get_index_node(&conn, "cursec-c1").unwrap().unwrap();
    assert_eq!(sec.node_type, "topic");
    assert_eq!(sec.source_type, "curated");
    assert_eq!(sec.title, "送金ルール");
    assert_eq!(sec.summary, "- 送金は kojira の確認を取ってから");
    assert!(sec.short_id.as_deref().unwrap().starts_with('t'));
    let parent = get_index_node(&conn, sec.parent_id.as_deref().unwrap()).unwrap().unwrap();
    assert_eq!((parent.node_type.as_str(), parent.title.as_str()), ("category", "送金ルール"));
    assert_eq!(parent.child_count, 1);
    assert_eq!(sec.depth, parent.depth + 1);

    let profile = get_index_node(&conn, "cursec-c2").unwrap().unwrap();
    let pparent = get_index_node(&conn, profile.parent_id.as_deref().unwrap()).unwrap().unwrap();
    assert_eq!(pparent.title, "ユーザープロフィール");

    // daily_log / reflection は節にしない。
    assert!(get_index_node(&conn, "cursec-c3").unwrap().is_none());
    assert!(get_index_node(&conn, "cursec-c4").unwrap().is_none());

    // 本文が全文検索に載る。
    assert!(curated_fts_hits(&conn, "確認を取って").contains(&"cursec-c1".to_string()));
    let ids = list_curated_ids_in_tree(&conn, "a1").unwrap();
    assert!(ids.contains("c1") && ids.contains("c2") && !ids.contains("c3"));
}

#[test]
fn reuses_existing_seeded_category_instead_of_duplicating() {
    let conn = setup();
    curate_section_source(&conn, "c1", "long_term/vkoma", "- 進行中");
    let root = ensure_category_root(&conn, "a1", "t0").unwrap();
    let seeded = insert_category_node(&conn, "a1", &root, "vkoma", "", "t0").unwrap();
    sync_curated_sections(&conn, "a1", "t1").unwrap();
    let sec = get_index_node(&conn, "cursec-c1").unwrap().unwrap();
    assert_eq!(sec.parent_id.as_deref(), Some(seeded.id.as_str()));
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memory_index_nodes WHERE title = 'vkoma' AND node_type = 'category'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn resync_is_idempotent_and_follows_edits_and_deletes() {
    let conn = setup();
    curate_section_source(&conn, "c1", "long_term/A100", "- GPU 8 枚");
    curate_section_source(&conn, "c2", "long_term/Nostr", "- relay");
    sync_curated_sections(&conn, "a1", "t1").unwrap();
    let sid = get_index_node(&conn, "cursec-c1").unwrap().unwrap().short_id;

    // 変化なし → 何も書かない。
    let out = sync_curated_sections(&conn, "a1", "t2").unwrap();
    assert_eq!(out.changed(), 0);

    // 本文の書き換え → 同じ節（同じ short_id）が更新され、FTS も新しい本文になる。
    curate_section_source(&conn, "c1", "long_term/A100", "- GPU 4 枚に減った");
    assert!(!list_curated_ids_in_tree(&conn, "a1").unwrap().contains("c1"));
    let out = sync_curated_sections(&conn, "a1", "t3").unwrap();
    assert_eq!(out, CuratedSyncOutcome { created: 0, updated: 1, removed: 0 });
    let sec = get_index_node(&conn, "cursec-c1").unwrap().unwrap();
    assert_eq!(sec.short_id, sid);
    assert_eq!(sec.summary, "- GPU 4 枚に減った");
    assert!(curated_fts_hits(&conn, "減った").contains(&"cursec-c1".to_string()));
    assert!(curated_fts_hits(&conn, "\"GPU 8\"").is_empty());

    // 元の行が消えたら節も消える（FTS も）。カテゴリの child_count も直る。
    let parent_id = get_index_node(&conn, "cursec-c2").unwrap().unwrap().parent_id.unwrap();
    assert!(delete_curated_memory_entry(&conn, "a1", "c2").unwrap());
    let out = sync_curated_sections(&conn, "a1", "t4").unwrap();
    assert_eq!(out.removed, 1);
    assert!(get_index_node(&conn, "cursec-c2").unwrap().is_none());
    assert!(curated_fts_hits(&conn, "relay").is_empty());
    assert_eq!(get_index_node(&conn, &parent_id).unwrap().unwrap().child_count, 0);
}

#[test]
fn sections_stay_out_of_session_log_topic_queries() {
    let conn = setup();
    curate_section_source(&conn, "c1", "long_term/A100", "- GPU");
    sync_curated_sections(&conn, "a1", "t1").unwrap();
    // キーワード補完・カテゴリ割当の対象（session_log topic）に混ざらない。
    assert!(list_topics_missing_keywords(&conn, "a1", 10).unwrap().is_empty());
    assert!(list_unassigned_topics(&conn, "a1", 10).unwrap().is_empty());
    assert_eq!(list_curated_section_nodes(&conn, "a1").unwrap().len(), 1);
}
