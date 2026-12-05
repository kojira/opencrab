// D-1156: ユニットは時刻順に並ぶ（取り込んだ過去の会話は id が新しく日付が古い）。

fn unit(conn: &Connection, title: &str, from: i64, date: &str) -> IndexNodeRow {
    record_memory_unit(
        conn,
        "a1",
        title,
        "s",
        from,
        from,
        Some(date),
        Some(date),
        "2026-12-01T00:00:00+00:00",
    )
    .unwrap()
}

fn titles(units: &[IndexNodeRow]) -> Vec<&str> {
    units.iter().map(|u| u.title.as_str()).collect()
}

#[test]
fn units_are_listed_by_time_not_by_log_id() {
    let conn = setup();
    // 12 月の会話（id 小）のあとに、3 月の会話を取り込んだ（id 大）。
    unit(&conn, "dec", 10, "2026-12-01T00:00:00+00:00");
    unit(&conn, "mar", 500, "2026-03-01T00:00:00+00:00");
    unit(&conn, "apr", 600, "2026-04-01T00:00:00+00:00");

    assert_eq!(
        titles(&list_memory_units(&conn, "a1").unwrap()),
        vec!["dec", "apr", "mar"]
    );
    assert_eq!(
        titles(&list_recent_memory_units(&conn, "a1", 2).unwrap()),
        vec!["dec", "apr"]
    );
    let as_of = "2027-01-01T00:00:00+00:00";
    let window =
        list_memory_units_after(&conn, "a1", &UnitPosition::default(), as_of, 10).unwrap();
    assert_eq!(titles(&window), vec!["mar", "apr", "dec"]);
}

#[test]
fn condense_window_continues_after_a_time_position_and_hides_future_units() {
    let conn = setup();
    unit(&conn, "mar", 500, "2026-03-01T00:00:00+00:00");
    unit(&conn, "apr", 600, "2026-04-01T00:00:00+00:00");
    unit(&conn, "dec", 10, "2026-12-01T00:00:00+00:00");
    let after_mar = UnitPosition {
        date: Some("2026-03-01T00:00:00+00:00".into()),
        start_log_id: 500,
    };
    let as_of = "2026-06-01T00:00:00+00:00";
    assert_eq!(
        titles(&list_memory_units_after(&conn, "a1", &after_mar, as_of, 10).unwrap()),
        vec!["apr"],
        "dec is still in the future at as_of"
    );
    assert_eq!(
        count_memory_units_after(&conn, "a1", &after_mar, "2027-01-01T00:00:00+00:00").unwrap(),
        2
    );
}

#[test]
fn old_id_only_position_is_converted_to_the_time_of_its_unit() {
    let conn = setup();
    unit(&conn, "dec", 10, "2026-12-01T00:00:00+00:00");
    unit(&conn, "mar", 500, "2026-03-01T00:00:00+00:00");
    // 旧マーカーは「start_log_id 10 まで凝縮済み」。その単位の時刻へ直す。
    let pos = unit_position_from_start_log_id(&conn, "a1", 10).unwrap();
    assert_eq!(pos.date.as_deref(), Some("2026-12-01T00:00:00+00:00"));
    assert_eq!(
        unit_position_from_start_log_id(&conn, "a1", 0).unwrap(),
        UnitPosition::default()
    );
}
