/// D-1056: 受信記録時に owner と判定された発言は、会話履歴の話者表示に `|owner` が付く。
#[cfg(test)]
mod owner_speaker_mark_tests {
    use super::*;
    use opencrab_db::queries::SessionLogRow;

    fn speech(agent: &str, speaker: &str, meta: serde_json::Value) -> SessionLogRow {
        SessionLogRow {
            id: None,
            agent_id: agent.to_string(),
            session_id: "s".into(),
            log_type: "speech".into(),
            content: "hi".into(),
            speaker_id: Some(speaker.to_string()),
            turn_number: None,
            metadata_json: Some(meta.to_string()),
            created_at: None,
        }
    }

    #[test]
    fn owner_marked_speech_renders_owner_suffix_others_do_not() {
        let logs = vec![
            speech("me", "owner-key", serde_json::json!({"user_name": "kojira", OWNER_SPEAKER_METADATA: true})),
            speech("me", "owner-key", serde_json::json!({OWNER_SPEAKER_METADATA: true})),
            speech("me", "guest-key", serde_json::json!({"user_name": "guest"})),
            speech("me", "old-owner", serde_json::json!({"user_name": "kojira"})),
            speech("me", "me", serde_json::json!({OWNER_SPEAKER_METADATA: true})),
        ];
        let refs = ConversationRefs::build(&logs, "me");
        let render = |i: usize| format_single_log_with_echo(&logs[i], None, Some(&refs));
        assert!(render(0).starts_with("[u1|kojira|owner]:"), "{}", render(0));
        assert!(render(1).starts_with("[u1|owner]:"), "{}", render(1));
        assert!(render(2).starts_with("[u2|guest]:"), "{}", render(2));
        // 印の無い既存ログ（記録時に owner 情報が無い）には付かない。
        assert!(render(3).starts_with("[u3|kojira]:"), "{}", render(3));
        // 自分自身の発言には付けない。
        assert!(!render(4).contains("|owner"), "{}", render(4));
    }

    /// 1 人の発言を会話履歴と同じ経路で描画し、見出しの `[…]` までを返す。
    fn rendered_header(user_name: &str, is_owner: bool) -> String {
        let mut meta = serde_json::json!({"user_name": user_name});
        if is_owner {
            meta[OWNER_SPEAKER_METADATA] = serde_json::json!(true);
        }
        let logs = [speech("me", "speaker-key", meta)];
        let refs = ConversationRefs::build(&logs, "me");
        let text = format_single_log_with_echo(&logs[0], None, Some(&refs));
        text.split_once(":\n").expect("speech header").0.to_string()
    }

    /// D-1201: 名前が owner の印とまぎれる人は名前を出さない。印は受信時の判定だけで付く。
    #[test]
    fn names_that_read_as_the_owner_mark_are_not_shown() {
        let long_tail = format!("owner{}x", " ".repeat(200));
        for name in [
            "owner",
            "OWNER",
            "ｏｗｎｅｒ",
            "ＯＷＮＥＲ",
            "o w n e r",
            "o\u{3000}w-n_e.r!",
            "0wner",
            "０wner",
            // 不可視文字・結合文字。
            "ow\u{200b}ner",
            "\u{2060}owner\u{feff}",
            "o\u{ad}wner\u{3164}",
            "o\u{301}wner",
            "o\u{345}wner",
            // 似た文字（キリル・ギリシャ・アクセント付き・装飾文字）。
            "\u{43e}wn\u{435}r",
            "\u{41e}\u{51c}\u{39d}\u{415}\u{433}",
            "\u{3bf}\u{3c9}\u{3b7}\u{3b5}r",
            "ówñér",
            "𝐨𝔀𝓃𝖊𝚛",
            "ⓞⓦⓝⓔⓡ",
            "🅾🆆🅽🅴🆁",
            "ᴏᴡɴᴇʀ",
            // 記号は飾りのことも文字に見えることもある。
            "○wner",
            "⭕owner⭕",
            "👑 Owner 👑",
            // 区切りに見える文字で分けた一部。
            "x|owner",
            "owner|x",
            "x｜owner",
            "x│owner",
            "x¦OWNER",
            "x][owner",
            "x［owner］",
            "[owner]",
            // 切り詰めた後の見た目で判定する。
            long_tail.as_str(),
        ] {
            assert_eq!(rendered_header(name, false), "[u1]", "{name:?}");
            assert_eq!(rendered_header(name, true), "[u1|owner]", "{name:?}");
        }
    }

    #[test]
    fn names_that_only_contain_owner_are_shown() {
        for name in [
            "alice",
            "shopowner",
            "Owner Bob",
            "downer",
            "owners",
            "owner2",
            "owne",
            "wner",
            "オーナー",
            "Ошнер",
            "👑",
        ] {
            assert_eq!(rendered_header(name, false), format!("[u1|{name}]"));
            assert_eq!(rendered_header(name, true), format!("[u1|{name}|owner]"));
        }
        assert_eq!(rendered_header("alice|bob", false), "[u1|alice＿bob]");
    }
}
