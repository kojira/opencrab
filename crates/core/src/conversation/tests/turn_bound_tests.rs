/// D-1164: a turn shows the inbound speech up to the event that started it. A message that
/// arrived later (someone else's, while the turn waited) is not this turn's to answer; the
/// agent's own rows stay visible whenever they were recorded.
mod turn_bound_tests {
    use crate::conversation::{
        build_conversation_string_through, build_conversation_string_with_window,
        ConversationWindow, RecentWindow,
    };

    const AGENT: &str = "agent-1";
    const SESSION: &str = "sess-bound";

    fn insert(conn: &rusqlite::Connection, log_type: &str, speaker: Option<&str>, content: &str) -> i64 {
        let row = opencrab_db::queries::SessionLogRow {
            id: None,
            agent_id: AGENT.into(),
            session_id: SESSION.into(),
            log_type: log_type.into(),
            content: content.into(),
            speaker_id: speaker.map(str::to_string),
            turn_number: None,
            metadata_json: None,
            created_at: None,
        };
        opencrab_db::queries::insert_session_log(conn, &row).unwrap()
    }

    /// guest reacts (the turn's event), then the owner writes, then the agent says something.
    fn seed() -> (rusqlite::Connection, i64) {
        let conn = opencrab_db::init_memory().unwrap();
        insert(&conn, "speech", Some("owner"), "earlier-owner");
        insert(&conn, "speech", Some(AGENT), "earlier-agent");
        let event = insert(&conn, "speech", Some("guest"), "guest-reaction");
        insert(&conn, "speech", Some("owner"), "owner-asks-later");
        insert(&conn, "speech", Some(AGENT), "agent-said-later");
        (conn, event)
    }

    fn build(conn: &rusqlite::Connection, bound: Option<i64>, window: bool) -> String {
        build_conversation_string_through(
            conn,
            SESSION,
            AGENT,
            45_000,
            20_000,
            false,
            window.then_some(ConversationWindow {
                speech_rows: 30,
                rows: RecentWindow::Live,
            }),
            bound,
        )
        .unwrap()
    }

    #[test]
    fn later_inbound_is_hidden_and_own_rows_stay() {
        let (conn, event) = seed();
        for window in [false, true] {
            let out = build(&conn, Some(event), window);
            assert!(out.contains("guest-reaction"), "{out}");
            assert!(out.contains("earlier-owner"), "{out}");
            assert!(!out.contains("owner-asks-later"), "{out}");
            assert!(out.contains("agent-said-later"), "{out}");
        }
    }

    #[test]
    fn no_bound_is_the_unbounded_conversation() {
        let (conn, _) = seed();
        let default = build_conversation_string_with_window(
            &conn, SESSION, AGENT, 45_000, 20_000, false, None,
        )
        .unwrap();
        assert_eq!(build(&conn, None, false), default);
        assert!(default.contains("owner-asks-later"));
    }

    /// A snapshot frozen after the later message is not used by a turn bounded before it.
    #[test]
    fn a_snapshot_past_the_bound_is_not_used() {
        let (conn, event) = seed();
        let last = opencrab_db::queries::latest_session_log_id(&conn, SESSION).unwrap();
        opencrab_db::queries::insert_conversation_snapshot(
            &conn,
            &opencrab_db::queries::ConversationSnapshotRow {
                id: None,
                session_id: SESSION.into(),
                compacted_conversation: "FROZEN owner-asks-later".into(),
                through_log_id: last,
                token_count: 4,
                created_at: None,
            },
        )
        .unwrap();
        let out = build(&conn, Some(event), false);
        assert!(!out.contains("FROZEN"), "{out}");
        assert!(!out.contains("owner-asks-later"), "{out}");
        assert!(out.contains("guest-reaction"), "{out}");
        // Unbounded, the snapshot is used as before.
        assert!(build(&conn, None, false).contains("FROZEN"));
    }
}
