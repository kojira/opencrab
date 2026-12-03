#![cfg(test)]
//! D-1151: once a main turn uses a tool, the rest of its work is ONE background work subtask
//! with the turn's caller. The main session never waits for it, keeps only whole rows of it,
//! and reacts to its completion in one completion turn.
//!
//! Real `AppState`, the real extgate socket and a scripted LLM. The gateway declares one slow
//! operation (`slow_op`) whose `invoke` the test holds, so the work subtask is still running
//! while other saids arrive.

use serde_json::json;

use super::work_subtask_support::*;

/// The owner's turn: says it will look, and calls the slow operation (handed off).
fn owner_turn() -> Rule {
    rule(
        |r| !is_work(r) && history(r).contains("OWNER-ASK") && !history(r).contains("完了]"),
        |_| {
            let mut m = tool_call("c1", "slow_op", json!({}));
            m.content = Some(opencrab_llm::message::MessageContent::Text(
                "見てくるね".to_string(),
            ));
            m
        },
    )
}

/// The non-owner's turn: answers it in its own turn.
fn other_turn() -> Rule {
    rule(
        |r| !is_work(r) && history(r).contains("OTHER-HI"),
        |_| opencrab_llm::message::Message::assistant("OTHER-REPLY\nNO_REPLY"),
    )
}

/// The work subtask, after `slow_op`: reads a workspace file as the owner (owner-only tool).
fn work_reads() -> Rule {
    rule(
        |r| is_work(r) && after_result(r, "c1"),
        |_| tool_call("c2", "ws_read", json!({"path": "notes.txt"})),
    )
}

/// The work subtask, after `ws_read`: its conclusion.
fn work_concludes() -> Rule {
    rule(
        |r| is_work(r) && after_result(r, "c2"),
        |_| opencrab_llm::message::Message::assistant("WORK-CONCLUSION\nNO_REPLY"),
    )
}

/// The completion turn: reads `[sN 完了]` and answers the owner.
fn completion_turn() -> Rule {
    rule(
        |r| !is_work(r) && history(r).contains("WORK-CONCLUSION"),
        |_| opencrab_llm::message::Message::assistant("FINAL-ANSWER\nNO_REPLY"),
    )
}

/// (a) An owner turn hands off `slow_op`. While it runs a non-owner said gets its own turn,
/// without waiting. The work's next LLM step still runs `ws_read` as the owner, and the final
/// answer is delivered once.
#[tokio::test]
async fn owner_work_keeps_the_owner_caller_while_a_non_owner_turn_runs() {
    let h = Harness::start(vec![
        owner_turn(),
        other_turn(),
        work_reads(),
        work_concludes(),
        completion_turn(),
    ])
    .await;
    h.said("o1", "owner-1", true, "OWNER-ASK").await;
    h.wait("the slow op is invoked", || {
        !h.frames_where(|f| f["m"] == "invoke").is_empty()
    })
    .await;
    h.said("o2", "bot-2", false, "OTHER-HI").await;
    h.wait("the non-owner turn replies", || {
        h.says().contains(&"OTHER-REPLY".to_string())
    })
    .await;
    assert!(
        !h.says().contains(&"FINAL-ANSWER".to_string()),
        "the non-owner turn ran while the work was still running"
    );
    h.release_invoke();
    h.wait("the final answer", || {
        h.says().contains(&"FINAL-ANSWER".to_string())
    })
    .await;

    let main = h.main_session();
    let sub = h.sub_sessions(&main)[0].clone();
    let read = h
        .tool_results(&sub)
        .into_iter()
        .find(|(tool, _, _)| tool == "ws_read")
        .expect("ws_read ran in the work subtask");
    assert!(!read.1, "ws_read ran as the owner: {}", read.2);
    assert!(read.2.contains("NOTE-BODY"), "{}", read.2);
    assert_eq!(
        h.says().iter().filter(|s| *s == "FINAL-ANSWER").count(),
        1,
        "the final answer is delivered once"
    );
}

/// (b) The main turn returns and frees the session before the work finishes: a second said's
/// turn completes while the work's tool is still held.
#[tokio::test]
async fn main_turn_returns_before_the_work_subtask_finishes() {
    let h = Harness::start(vec![owner_turn(), other_turn()]).await;
    h.said("o1", "owner-1", true, "OWNER-ASK").await;
    h.wait("the slow op is invoked", || {
        !h.frames_where(|f| f["m"] == "invoke").is_empty()
    })
    .await;
    let main = h.main_session();
    h.wait("the owner turn ends", || {
        h.frames_where(|f| f["m"] == "activity" && f["state"] == "ended")
            .len()
            == 1
    })
    .await;
    assert_eq!(h.running(&main), 1, "the work subtask is still running");

    h.said("o2", "bot-2", false, "OTHER-HI").await;
    h.wait("the second turn replies", || {
        h.says().contains(&"OTHER-REPLY".to_string())
    })
    .await;
    assert_eq!(h.running(&main), 1, "the second turn finished first");
    h.release_invoke();
}

/// (c) After the work settles exactly one completion turn runs; it sees `[sN 完了]` and its
/// reply is delivered once.
#[tokio::test]
async fn one_completion_turn_follows_the_work_and_replies_once() {
    let h = Harness::start(vec![
        owner_turn(),
        work_reads(),
        work_concludes(),
        completion_turn(),
    ])
    .await;
    h.said("o1", "owner-1", true, "OWNER-ASK").await;
    h.wait("the slow op is invoked", || {
        !h.frames_where(|f| f["m"] == "invoke").is_empty()
    })
    .await;
    h.release_invoke();
    h.wait("the final answer", || {
        h.says().contains(&"FINAL-ANSWER".to_string())
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let completion_turns = h.requests_where(|r| !is_work(r) && history(r).contains("完了]"));
    assert_eq!(completion_turns.len(), 1, "exactly one completion turn");
    assert!(history(&completion_turns[0]).contains("[s1 (e1 の作業) 完了]"));
    assert_eq!(h.says(), vec!["見てくるね", "FINAL-ANSWER"]);
}

/// (c') A long conclusion is offloaded like any tool result; the completion turn sees the
/// notice, hands its `ws_read` to a new work subtask, and that read succeeds as the owner.
#[tokio::test]
async fn long_conclusion_is_offloaded_and_read_by_a_new_owner_work_subtask() {
    let long = "LONG-LINE with several distinct words 0123456789\n".repeat(2_000);
    let completion_reads = rule(
        |r| !is_work(r) && history(r).contains("Tool result withheld"),
        |r| {
            let notice = history(r);
            let at = notice.find("tmp/").unwrap();
            let path: String = notice[at..]
                .chars()
                .take_while(|c| !matches!(c, '`' | ' ' | ')' | '\n'))
                .collect();
            tool_call("c3", "ws_read", json!({"path": path, "line_count": 1}))
        },
    );
    let h = Harness::start(vec![
        owner_turn(),
        rule(
            move |r| is_work(r) && after_result(r, "c1"),
            move |_| opencrab_llm::message::Message::assistant(format!("{long}NO_REPLY")),
        ),
        completion_reads,
        rule(
            |r| is_work(r) && after_result(r, "c3"),
            |_| opencrab_llm::message::Message::assistant("READ-IT\nNO_REPLY"),
        ),
    ])
    .await;
    h.said("o1", "owner-1", true, "OWNER-ASK").await;
    h.wait("the slow op is invoked", || {
        !h.frames_where(|f| f["m"] == "invoke").is_empty()
    })
    .await;
    h.release_invoke();
    let main = h.main_session();
    h.wait("a second work subtask reads the offloaded answer", || {
        h.sub_sessions(&main).len() == 2
            && h.tool_results(&h.sub_sessions(&main)[1])
                .iter()
                .any(|(tool, _, _)| tool == "ws_read")
    })
    .await;
    let sub2 = h.sub_sessions(&main)[1].clone();
    let (_, is_error, content) = h
        .tool_results(&sub2)
        .into_iter()
        .find(|(tool, _, _)| tool == "ws_read")
        .unwrap();
    assert!(!is_error, "the read runs as the owner: {content}");
    assert!(content.contains("LONG-LINE"), "{content}");
}

/// (d) The main session keeps only whole rows: the owner's said, the turn's speech, `sN`
/// started, the non-owner's said and turn rows, `sN` completed, the completion turn's speech.
/// None of the work's tool rows are there; the next turn's history shows only those rows.
#[tokio::test]
async fn main_session_keeps_only_whole_rows_of_the_work() {
    let h = Harness::start(vec![
        owner_turn(),
        other_turn(),
        work_reads(),
        work_concludes(),
        completion_turn(),
    ])
    .await;
    h.said("o1", "owner-1", true, "OWNER-ASK").await;
    h.wait("the slow op is invoked", || {
        !h.frames_where(|f| f["m"] == "invoke").is_empty()
    })
    .await;
    h.said("o2", "bot-2", false, "OTHER-HI").await;
    h.wait("the non-owner turn replies", || {
        h.says().contains(&"OTHER-REPLY".to_string())
    })
    .await;
    // The non-owner turn saw the work as running, not as partial results.
    let other = h.requests_where(|r| !is_work(r) && history(r).contains("OTHER-HI"));
    let other_history = history(&other[0]);
    assert!(
        other_history.contains("[s1 (e1 の作業) 開始]"),
        "{other_history}"
    );
    assert!(!other_history.contains("[tool_call]"), "{other_history}");
    assert!(!other_history.contains("[tool_result]"), "{other_history}");

    h.release_invoke();
    h.wait("the final answer", || {
        h.says().contains(&"FINAL-ANSWER".to_string())
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let main = h.main_session();
    let labels = h.row_labels(&main);
    // A turn's NO_REPLY end row is recorded when its engine returns, before its final say is
    // delivered (as for every turn). The handed-off owner turn has no end row: it did not end
    // the work, it passed it on.
    let expected: Vec<String> = [
        "speech:OWNER-ASK",
        "speech:見てくるね",
        "system:subtask_spawned",
        "speech:OTHER-HI",
        "system:turn_terminated",
        "speech:OTHER-REPLY",
        "system:subtask_completed",
        "system:turn_terminated",
        "speech:FINAL-ANSWER",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(labels, expected, "main session rows: {labels:#?}");
    assert!(
        h.tool_results(&main).is_empty(),
        "no tool row of the work in main"
    );
    assert!(!labels.iter().any(|l| l == "tool_call"));

    let completion = h.requests_where(|r| !is_work(r) && history(r).contains("WORK-CONCLUSION"));
    let rendered = history(&completion[0]);
    eprintln!("D-1151 rendered main history:\n{rendered}");
    assert!(rendered.contains("[s1 (e1 の作業) 開始]"));
    assert!(rendered.contains("[s1 (e1 の作業) 完了]"));
    assert!(
        !rendered.contains("NOTE-BODY"),
        "the work's raw tool output stays in its session"
    );
    assert_eq!(h.says().iter().filter(|s| *s == "FINAL-ANSWER").count(), 1);
}

/// (e) A later main turn steers the running work subtask by its `sN`; the subtask's next LLM
/// request carries the steer.
#[tokio::test]
async fn a_later_turn_steers_the_running_work_subtask() {
    let h = Harness::start(vec![
        owner_turn(),
        rule(
            |r| !is_work(r) && history(r).contains("OWNER-STEER"),
            |_| {
                tool_call(
                    "c9",
                    "steer_subtask",
                    json!({"subtask_id": "s1", "message": "STEER-X"}),
                )
            },
        ),
        work_reads(),
        work_concludes(),
        completion_turn(),
    ])
    .await;
    h.said("o1", "owner-1", true, "OWNER-ASK").await;
    h.wait("the slow op is invoked", || {
        !h.frames_where(|f| f["m"] == "invoke").is_empty()
    })
    .await;
    h.said("o2", "owner-1", true, "OWNER-STEER").await;
    let main = h.main_session();
    h.wait("the steer lands in the first work subtask", || {
        let subs = h.sub_sessions(&main);
        !subs.is_empty() && h.rows(&subs[0]).iter().any(|r| r.log_type == "steer")
    })
    .await;
    h.release_invoke();
    h.wait("the work's next LLM step", || {
        !h.requests_where(|r| is_work(r) && after_result(r, "c1"))
            .is_empty()
    })
    .await;
    let next = &h.requests_where(|r| is_work(r) && after_result(r, "c1"))[0];
    assert!(
        all_text(next).contains("STEER-X"),
        "the steer reaches the next LLM step"
    );
}

/// D-1151b (a): the work subtask is the agent itself and speaks directly. Its `like` is
/// delivered once to the gateway and lands as one speech row in the main session, through the
/// same path a main-turn utterance takes; none of the subtask's tool rows reach main.
#[tokio::test]
async fn work_subtask_utterance_is_delivered_once_and_recorded_in_main() {
    let h = Harness::start(vec![
        owner_turn(),
        rule(
            |r| is_work(r) && after_result(r, "c1"),
            |_| tool_call("c2", "like", json!({"target": "o1"})),
        ),
        rule(
            |r| is_work(r) && after_result(r, "c2"),
            |_| opencrab_llm::message::Message::assistant("WORK-CONCLUSION\nNO_REPLY"),
        ),
        completion_turn(),
    ])
    .await;
    h.said("o1", "owner-1", true, "OWNER-ASK").await;
    h.wait("the slow op is invoked", || {
        !h.frames_where(|f| f["m"] == "invoke").is_empty()
    })
    .await;
    h.release_invoke();
    h.wait("the final answer", || {
        h.says().contains(&"FINAL-ANSWER".to_string())
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let likes = h.frames_where(|f| f["m"] == "invoke" && f["operation"] == "like");
    assert_eq!(likes.len(), 1, "the like is delivered once: {likes:?}");
    assert_eq!(likes[0]["payload"]["target"], "o1");

    let main = h.main_session();
    let like_rows: Vec<_> = h
        .rows(&main)
        .into_iter()
        .filter(|row| {
            row.log_type == "speech"
                && row.metadata_json.as_deref().is_some_and(|m| {
                    serde_json::from_str::<serde_json::Value>(m).unwrap()["utterance_kind"]
                        == "like"
                })
        })
        .collect();
    assert_eq!(like_rows.len(), 1, "one speech row for the like in main");
    let labels = h.row_labels(&main);
    assert!(
        !labels
            .iter()
            .any(|l| l == "tool_call" || l == "tool_result"),
        "no tool row of the subtask in main: {labels:#?}"
    );
    let sub = h.sub_sessions(&main)[0].clone();
    assert!(
        h.rows(&sub).iter().all(|r| r.log_type != "speech"
            || !r
                .metadata_json
                .as_deref()
                .unwrap_or("")
                .contains("utterance_kind")),
        "the like is recorded in main, not in the sub-session"
    );
}

/// D-1151b (b): the work subtask has the same tools as the main turn, utterance tools included.
#[tokio::test]
async fn work_subtask_has_the_main_turn_utterance_tools() {
    let h = Harness::start(vec![owner_turn(), work_concludes(), completion_turn()]).await;
    h.said("o1", "owner-1", true, "OWNER-ASK").await;
    h.wait("the slow op is invoked", || {
        !h.frames_where(|f| f["m"] == "invoke").is_empty()
    })
    .await;
    h.release_invoke();
    h.wait("the work's first LLM step", || {
        !h.requests_where(is_work).is_empty()
    })
    .await;
    let names = |r: &opencrab_llm::message::ChatRequest| -> Vec<String> {
        r.functions
            .iter()
            .flatten()
            .map(|f| f.name.clone())
            .collect()
    };
    let main = names(&h.requests_where(|r| !is_work(r) && history(r).contains("OWNER-ASK"))[0]);
    let work = names(&h.requests_where(is_work)[0]);
    assert!(main.contains(&"like".to_string()), "{main:?}");
    assert!(work.contains(&"like".to_string()), "{work:?}");
    for name in &main {
        assert!(
            work.contains(name),
            "{name} is missing in the work subtask: {work:?}"
        );
    }
}
