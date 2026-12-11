// ============================================
// refresh_child_counts（#1148）
// ============================================

fn child(id: &str, parent: &str) -> IndexNodeRow {
    let mut n = mk_topic_node(id, "a1", id, "", &[]);
    n.parent_id = Some(parent.to_string());
    n
}

fn count_of(conn: &Connection, id: &str) -> i32 {
    get_index_node(conn, id).unwrap().unwrap().child_count
}

#[test]
fn refresh_child_counts_updates_only_the_given_parents() {
    let conn = setup();
    insert_index_node(&conn, &mk_topic_node("p1", "a1", "p1", "", &[])).unwrap();
    insert_index_node(&conn, &mk_topic_node("p2", "a1", "p2", "", &[])).unwrap();
    insert_index_node(&conn, &child("c1", "p1")).unwrap();
    insert_index_node(&conn, &child("c2", "p1")).unwrap();
    insert_index_node(&conn, &child("c3", "p2")).unwrap();

    refresh_child_counts(&conn, ["p1"]).unwrap();
    assert_eq!(count_of(&conn, "p1"), 2);
    assert_eq!(count_of(&conn, "p2"), 0, "parents not named are left alone");

    refresh_child_counts(&conn, ["p2", "p2", "missing"]).unwrap();
    assert_eq!(count_of(&conn, "p2"), 1, "duplicates and unknown ids are harmless");
}

#[test]
fn refresh_child_counts_counts_zero_after_the_last_child_goes() {
    let conn = setup();
    insert_index_node(&conn, &mk_topic_node("p1", "a1", "p1", "", &[])).unwrap();
    insert_index_node(&conn, &child("c1", "p1")).unwrap();
    refresh_child_counts(&conn, ["p1"]).unwrap();
    assert_eq!(count_of(&conn, "p1"), 1);
    conn.execute("DELETE FROM memory_index_nodes WHERE id = 'c1'", [])
        .unwrap();
    refresh_child_counts(&conn, ["p1"]).unwrap();
    assert_eq!(count_of(&conn, "p1"), 0);
}

#[test]
fn refresh_child_counts_works_inside_an_open_transaction() {
    let conn = setup();
    insert_index_node(&conn, &mk_topic_node("p1", "a1", "p1", "", &[])).unwrap();
    insert_index_node(&conn, &child("c1", "p1")).unwrap();
    conn.execute_batch("BEGIN").unwrap();
    refresh_child_counts(&conn, ["p1"]).unwrap();
    conn.execute_batch("COMMIT").unwrap();
    assert_eq!(count_of(&conn, "p1"), 1);
}
