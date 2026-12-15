use super::*;

fn config() -> RepetitionGuardConfig {
    RepetitionGuardConfig {
        min_chars: 100,
        window_chars: 800,
        check_every_chars: 20,
        min_entropy_bits: 1.5,
        low_digit_min_entropy_bits: 3.8,
        max_digit_ratio: 0.05,
        min_non_digit_chars: 50,
    }
}

/// Feeds `text` in small pieces, as deltas arrive, and returns the first stop.
fn run(text: &str) -> Option<RepetitionStop> {
    let mut guard = RepetitionGuard::new(config());
    let chars: Vec<char> = text.chars().collect();
    chars
        .chunks(7)
        .find_map(|piece| guard.push(&piece.iter().collect::<String>()))
}

#[test]
fn repeated_phrases_are_stopped() {
    let text = format!("確認します。{}", "以上。終了。確認。調査。".repeat(200));
    let stop = run(&text).expect("a phrase loop must stop");
    assert!(stop.chars < 2_000, "stopped late: {stop}");
}

#[test]
fn tabs_and_blank_runs_are_stopped() {
    let text = format!("進めます。{}", "\t\t\t\t\t\t\t \n ".repeat(200));
    assert!(run(&text).is_some());
}

#[test]
fn a_counter_is_stopped_by_its_separators() {
    let numbers: Vec<String> = (1..=1_500).map(|n| n.to_string()).collect();
    let text = format!("数えます。{}", numbers.join(" "));
    assert!(run(&text).is_some());
}

#[test]
fn ordinary_prose_is_not_stopped() {
    let text = "仕組みや障害に向き合うとき、私は実データと変更の効果を確かめ、未確認の因果を\
        可能性として扱う。記事の日付と市場データを照合し、原典と独立情報を確認します。\
        数分を目安に、確認できない点も区別してまとめます。冬の洗濯物は乾いたけど冷たい\
        のか、まだ湿っているのか判定が難しい。手のほうが洗濯歴は長いのに、最終的には\
        ほっぺたまで審査に参加する。忘れ物に気づくのは、靴を履き始める時刻と玄関を\
        出る時刻のあいだであることが多い。"
        .repeat(3);
    assert_eq!(run(&text), None);
}

#[test]
fn svg_paths_and_note_tables_are_not_stopped() {
    let svg = "<path fill=\"#843e23\" d=\"M300 95C186 95 122 231 130 339C137 448 219 473 300 \
        473C381 473 463 448 470 339Q358 66 469 63Q423 159 354 197Q376 225 376 262C421 355 320 \
        371 235 370C138 371 42 350 91 259Q91 229 109 208Z\"/>"
        .repeat(12);
    assert_eq!(run(&svg), None);
    let notes = "(40, 77, 1), (41, 74, 1), (42, 79, 2), (44, 75, 1), (45, 79, 1), (46, 81, 3), \
        (49, 76, .5), (49.5, 73, .5), (10, 83, 1.5), (11.5, 81, .5), (12, 81, 2), (14, 76, 1),\n"
        .repeat(12);
    assert_eq!(run(&notes), None);
}

#[test]
fn nothing_is_judged_before_min_chars() {
    let mut guard = RepetitionGuard::new(config());
    assert_eq!(guard.push(&"あ".repeat(99)), None);
    assert!(guard.push(&"あ".repeat(21)).is_some());
}
