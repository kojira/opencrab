#![cfg(test)]
//! D-1151c: reading the agent's own records, reading the workspace and controlling subtasks run
//! in the main turn itself; the main turn hands work to a work subtask only at another tool.
//!
//! Same harness as `work_subtask_test`: real `AppState`, the real extgate socket, a scripted
//! LLM and a gateway whose `slow_op` invoke the test holds.

use std::sync::{Arc, Mutex};

use serde_json::json;

use super::work_subtask_support::*;

/// The owner's turn: says it will look, and calls the slow operation (handed off).
fn owner_turn() -> Rule {
    rule(
        |r| !is_work(r) && history(r).contains("OWNER-ASK") && !history(r).contains("完了]"),
        |_| tool_call("c1", "slow_op", json!({})),
    )
}

/// The main-turn request that follows the result of tool call `id`.
fn main_after(id: &'static str) -> impl Fn(&opencrab_llm::message::ChatRequest) -> bool {
    move |r| !is_work(r) && after_result(r, id)
}

/// The text of the tool result of call `id` the request carries.
fn result_of(req: &opencrab_llm::message::ChatRequest, id: &str) -> String {
    req.messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some(id))
        .and_then(|m| m.text_content())
        .unwrap_or_default()
        .to_string()
}

/// (a) The completion turn reads the finished work subtask's conversation with
/// `read_my_history(session_id=subtask-…)` and gets its rows in the same turn; no second work
/// subtask starts.
#[tokio::test]
async fn completion_turn_reads_the_finished_subtask_session_in_the_same_turn() {
    let sub_session = Arc::new(Mutex::new(String::new()));
    let seen = sub_session.clone();
    let asked = sub_session.clone();
    let h = Harness::start(vec![
        owner_turn(),
        rule(
            |r| is_work(r) && after_result(r, "c1"),
            move |r| {
                let text = all_text(r);
                let at = text.find("[work subtask ").unwrap() + "[work subtask ".len();
                let id: String = text[at..].chars().take_while(|c| *c != ']').collect();
                *seen.lock().unwrap() = format!("subtask-{id}");
                tool_call("c2", "ws_read", json!({"path": "notes.txt"}))
            },
        ),
        rule(
            |r| is_work(r) && after_result(r, "c2"),
            |_| opencrab_llm::message::Message::assistant("WORK-CONCLUSION\nNO_REPLY"),
        ),
        rule(
            |r| !is_work(r) && history(r).contains("WORK-CONCLUSION"),
            move |_| {
                let session_id = asked.lock().unwrap().clone();
                tool_call("c5", "read_my_history", json!({"session_id": session_id}))
            },
        ),
        rule(main_after("c5"), |_| {
            opencrab_llm::message::Message::assistant("READ-DONE\nNO_REPLY")
        }),
    ])
    .await;
    h.said("o1", "owner-1", true, "OWNER-ASK").await;
    h.wait("the slow op is invoked", || {
        !h.frames_where(|f| f["m"] == "invoke").is_empty()
    })
    .await;
    h.release_invoke();
    h.wait("the completion turn reads the subtask session", || {
        !h.requests_where(main_after("c5")).is_empty()
    })
    .await;

    let read = result_of(&h.requests_where(main_after("c5"))[0], "c5");
    assert!(read.contains("NOTE-BODY"), "the sub-session rows: {read}");
    let main = h.main_session();
    assert_eq!(h.sub_sessions(&main).len(), 1, "no second work subtask");
    assert!(h
        .tool_results(&main)
        .iter()
        .any(|(tool, is_error, _)| tool == "read_my_history" && !is_error));
}

/// (b) An offloaded long conclusion: the owner's completion turn reads it with `ws_read` in the
/// same turn; a non-owner's turn asking for the same file gets the refusal in its own turn.
/// Neither starts a work subtask.
#[tokio::test]
async fn ws_read_of_an_offloaded_result_runs_in_the_main_turn_for_owner_and_non_owner() {
    let long = "LONG-LINE with several distinct words 0123456789\n".repeat(2_000);
    let path = Arc::new(Mutex::new(String::new()));
    let (found, reused) = (path.clone(), path.clone());
    let h = Harness::start(vec![
        owner_turn(),
        rule(
            move |r| is_work(r) && after_result(r, "c1"),
            move |_| opencrab_llm::message::Message::assistant(format!("{long}NO_REPLY")),
        ),
        rule(
            |r| !is_work(r) && history(r).contains("Tool result withheld"),
            move |r| {
                let notice = history(r);
                let at = notice.find("tmp/").unwrap();
                let p: String = notice[at..]
                    .chars()
                    .take_while(|c| !matches!(c, '`' | ' ' | ')' | '\n'))
                    .collect();
                *found.lock().unwrap() = p.clone();
                tool_call("c3", "ws_read", json!({"path": p, "line_count": 1}))
            },
        ),
        rule(main_after("c3"), |_| {
            opencrab_llm::message::Message::assistant("READ-IT\nNO_REPLY")
        }),
        rule(
            |r| !is_work(r) && history(r).contains("OTHER-READ"),
            move |_| {
                let p = reused.lock().unwrap().clone();
                tool_call("n1", "ws_read", json!({"path": p}))
            },
        ),
        rule(main_after("n1"), |_| {
            opencrab_llm::message::Message::assistant("OTHER-DONE\nNO_REPLY")
        }),
    ])
    .await;
    h.said("o1", "owner-1", true, "OWNER-ASK").await;
    h.wait("the slow op is invoked", || {
        !h.frames_where(|f| f["m"] == "invoke").is_empty()
    })
    .await;
    h.release_invoke();
    h.wait("the owner reads the offloaded answer", || {
        !h.requests_where(main_after("c3")).is_empty()
    })
    .await;
    let owner_read = result_of(&h.requests_where(main_after("c3"))[0], "c3");
    assert!(owner_read.contains("LONG-LINE"), "{owner_read}");

    h.said("o2", "bot-2", false, "OTHER-READ").await;
    h.wait("the non-owner turn sees the refusal", || {
        !h.requests_where(main_after("n1")).is_empty()
    })
    .await;
    let refused = result_of(&h.requests_where(main_after("n1"))[0], "n1");
    assert!(refused.contains("requires owner"), "{refused}");
    assert!(!refused.contains("LONG-LINE"), "{refused}");

    let main = h.main_session();
    assert_eq!(
        h.sub_sessions(&main).len(),
        1,
        "only the first work subtask"
    );
}

/// (c) A later owner turn steers, then cancels, the running work subtask from the main turn;
/// each takes effect before that turn's next LLM step, and no work subtask is spawned for it.
#[tokio::test]
async fn steer_and_cancel_take_effect_within_the_main_turn() {
    let h = Harness::start(vec![
        owner_turn(),
        rule(
            |r| !is_work(r) && history(r).contains("OWNER-STEER"),
            |_| {
                tool_call(
                    "c8",
                    "steer_subtask",
                    json!({"subtask_id": "s1", "message": "STEER-X"}),
                )
            },
        ),
        rule(main_after("c8"), |_| {
            tool_call("c9", "cancel_subtask", json!({"subtask_id": "s1"}))
        }),
        rule(main_after("c9"), |_| {
            opencrab_llm::message::Message::assistant("STOPPED\nNO_REPLY")
        }),
    ])
    .await;
    h.said("o1", "owner-1", true, "OWNER-ASK").await;
    h.wait("the slow op is invoked", || {
        !h.frames_where(|f| f["m"] == "invoke").is_empty()
    })
    .await;
    let main = h.main_session();
    let sub = h.sub_sessions(&main)[0].clone();
    h.said("o2", "owner-1", true, "OWNER-STEER").await;
    h.wait("the main turn sees the steer result", || {
        !h.requests_where(main_after("c8")).is_empty()
    })
    .await;
    let steered = result_of(&h.requests_where(main_after("c8"))[0], "c8");
    assert!(steered.contains("\"steered\":true"), "{steered}");
    assert!(
        h.rows(&sub).iter().any(|r| r.log_type == "steer"),
        "the steer landed before the turn's next step"
    );

    h.wait("the main turn sees the cancel result", || {
        !h.requests_where(main_after("c9")).is_empty()
    })
    .await;
    let cancelled = result_of(&h.requests_where(main_after("c9"))[0], "c9");
    assert!(cancelled.contains("\"cancelled\":true"), "{cancelled}");
    assert_eq!(h.running(&main), 0, "the work subtask is stopped");
    assert_eq!(
        h.sub_sessions(&main).len(),
        1,
        "no work subtask for the control"
    );
}

/// (d) `describe_tools` runs in the main turn and the turn keeps looping; its next call,
/// `execute_shell`, is handed to a work subtask.
#[tokio::test]
async fn describe_tools_runs_in_main_and_execute_shell_hands_off() {
    let h = Harness::start(vec![
        rule(
            |r| !is_work(r) && history(r).contains("OWNER-ASK-SHELL"),
            |_| tool_call("d1", "describe_tools", json!({"names": ["execute_shell"]})),
        ),
        rule(main_after("d1"), |_| {
            tool_call("d2", "execute_shell", json!({"command": "printenv"}))
        }),
        rule(
            |r| is_work(r) && after_result(r, "d2"),
            |_| opencrab_llm::message::Message::assistant("SHELL-DONE\nNO_REPLY"),
        ),
    ])
    .await;
    h.said("o1", "owner-1", true, "OWNER-ASK-SHELL").await;
    h.wait("the work subtask runs the shell", || {
        !h.requests_where(|r| is_work(r) && after_result(r, "d2"))
            .is_empty()
    })
    .await;

    let main = h.main_session();
    let in_main: Vec<String> = h.tool_results(&main).into_iter().map(|t| t.0).collect();
    assert_eq!(in_main, vec!["describe_tools".to_string()]);
    let subs = h.sub_sessions(&main);
    assert_eq!(subs.len(), 1);
    let in_sub: Vec<String> = h.tool_results(&subs[0]).into_iter().map(|t| t.0).collect();
    assert_eq!(in_sub, vec!["execute_shell".to_string()]);
}
