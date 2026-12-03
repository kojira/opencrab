// D-1152a: an utterance whose delivery ends indeterminate leaves one note in its session.

/// The gateway side of these tests: answers every invoke with `outcome`.
struct FixedInvoke(fn() -> opencrab_gate_client::InvokeOutcome);

#[async_trait]
impl opencrab_gate_client::InvokeHandler for FixedInvoke {
    async fn handle(
        &self,
        _call_id: &str,
        _session_key: &str,
        _operation: &str,
        _payload: &Value,
    ) -> opencrab_gate_client::InvokeOutcome {
        (self.0)()
    }
}

fn notes_of(h: &Harness, session_id: &str, kind: &str) -> Vec<opencrab_db::queries::SessionLogRow> {
    let conn = h.state.db.lock().unwrap();
    opencrab_db::queries::list_session_logs_by_session(&conn, session_id)
        .unwrap()
        .into_iter()
        .filter(|l| l.log_type == "system" && l.content.contains(&format!("\"{kind}\"")))
        .collect()
}

async fn wait_delivery_state(h: &Harness, binding_id: &str, want: &str) {
    for _ in 0..250 {
        let st: Option<String> = h
            .state
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT state FROM deliveries WHERE binding_id = ?1",
                [binding_id],
                |r| r.get(0),
            )
            .ok();
        if st.as_deref() == Some(want) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("delivery of {binding_id} never became {want}");
}

/// The conversation the agent's next turn is built from (core's renderer).
fn next_turn_conversation(h: &Harness, session_id: &str) -> String {
    let conn = h.state.db.lock().unwrap();
    opencrab_core::conversation::build_conversation_string(&conn, session_id, "agent-1", 100_000)
        .unwrap()
}

/// (a) The production case: the gateway could not tell whether its post went out (an attachment
/// upload failed), answered the reply invoke indeterminate and closed the connection
/// (`invoke_indeterminate`). The session gets exactly one `delivery_indeterminate` note naming
/// the operation, and the next turn's conversation says it is unknown whether it arrived.
#[tokio::test]
async fn indeterminate_utterance_leaves_one_note_for_the_next_turn() {
    let h = Harness::start().await;
    let instance_id = uuid();
    put_instance(&h, &instance_id, true).await;
    let client = opencrab_gate_client::client::InstanceClient::spawn_with_operations(
        h.sock.clone(),
        instance_id.clone(),
        "agent-1".into(),
        "u1".into(),
        opencrab_gate_client::SayPolicy::AcceptToLiveQueue,
        Some(ops_reply()),
        opencrab_gate_client::RuntimeCapabilities::default(),
        Arc::new(FixedInvoke(|| opencrab_gate_client::InvokeOutcome::Indeterminate)),
    );
    for _ in 0..250 {
        if h.state.lock_registry().unwrap().get(&instance_id).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let session_id = "chan-indet".to_string();
    let binding_id = session_row(&h, &instance_id, &session_id).row_id;
    let ops = ExtgateOpsGatewayActions::for_binding(
        Arc::clone(&h.state),
        &instance_id,
        &binding_id,
        &session_id,
        "agent-1",
    )
    .unwrap();
    let ctx = GatewayCallContext::for_agent("agent-1");
    let result = ops
        .execute("reply", &json!({"event": "e1", "text": "画像つきの返事"}), &ctx)
        .await;
    assert!(result.success, "{:?}", result.error);

    wait_delivery_state(&h, &binding_id, "indeterminate").await;
    let notes = notes_of(&h, &session_id, "delivery_indeterminate");
    assert_eq!(notes.len(), 1, "exactly one note: {notes:?}");
    let note: Value = serde_json::from_str(&notes[0].content).unwrap();
    assert_eq!(note, json!({"type": "delivery_indeterminate", "operation": "reply"}));
    let conversation = next_turn_conversation(&h, &session_id);
    assert!(
        conversation.contains("直前の発言（reply）が相手に届いたかは不明"),
        "{conversation}"
    );
    drop(client);
}

/// (b) An utterance still waiting for its answer when the connection simply closes gets the same
/// note, once, in the session it was said in.
#[tokio::test]
async fn utterance_pending_at_connection_close_leaves_one_note() {
    let h = Harness::start().await;
    let instance_id = uuid();
    put_instance(&h, &instance_id, true).await;
    let mut s = h.connect().await;
    assert_eq!(hello_with_ops(&mut s, &instance_id, 1, &ops_reply()).await["m"], "ok");
    let session_id = "chan-close".to_string();
    let binding_id = session_row(&h, &instance_id, &session_id).row_id;
    let ops = ExtgateOpsGatewayActions::for_binding(
        Arc::clone(&h.state),
        &instance_id,
        &binding_id,
        &session_id,
        "agent-1",
    )
    .unwrap();
    let ctx = GatewayCallContext::for_agent("agent-1");
    let result = ops
        .execute("reply", &json!({"event": "e1", "text": "切れる前の返事"}), &ctx)
        .await;
    assert!(result.success, "{:?}", result.error);
    let _ = read_until(&mut s, |v| v["m"] == "invoke").await;
    drop(s);

    wait_delivery_state(&h, &binding_id, "indeterminate").await;
    wait_not_live(&h, &instance_id).await;
    let notes = notes_of(&h, &session_id, "delivery_indeterminate");
    assert_eq!(notes.len(), 1, "exactly one note: {notes:?}");
    assert!(notes[0].content.contains("\"operation\":\"reply\""), "{}", notes[0].content);
    assert!(next_turn_conversation(&h, &session_id).contains("届いたかは不明"));
}

/// (c) A delivered utterance gets no note, also when the connection closes afterwards.
#[tokio::test]
async fn delivered_utterance_gets_no_note() {
    let h = Harness::start().await;
    let instance_id = uuid();
    put_instance(&h, &instance_id, true).await;
    let mut s = h.connect().await;
    assert_eq!(hello_with_ops(&mut s, &instance_id, 1, &ops_reply()).await["m"], "ok");
    let session_id = "chan-ok".to_string();
    let binding_id = session_row(&h, &instance_id, &session_id).row_id;
    let ops = ExtgateOpsGatewayActions::for_binding(
        Arc::clone(&h.state),
        &instance_id,
        &binding_id,
        &session_id,
        "agent-1",
    )
    .unwrap();
    let ctx = GatewayCallContext::for_agent("agent-1");
    let result = ops
        .execute("reply", &json!({"event": "e1", "text": "届く返事"}), &ctx)
        .await;
    assert!(result.success, "{:?}", result.error);
    let invoke = read_until(&mut s, |v| v["m"] == "invoke").await;
    write_frame(&mut s, &json!({"id": invoke["id"], "m": "ok"})).await;
    wait_delivery_state(&h, &binding_id, "delivered").await;
    drop(s);
    wait_not_live(&h, &instance_id).await;

    assert!(notes_of(&h, &session_id, "delivery_indeterminate").is_empty());
    assert!(notes_of(&h, &session_id, "delivery_failed").is_empty());
}
