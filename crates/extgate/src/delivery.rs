//! DeliveryEffect → reply + sending 同一 TX、その後 say 1 回。V3 §6.3 / §7.4。

#[cfg(any(test, feature = "extgate-probe"))]
use std::sync::atomic::Ordering;
use std::sync::Arc;

use opencrab_actions::{DeliveryEffect, TranscriptSource};
use opencrab_core::history;
use opencrab_db::queries::SessionLogRow;
use rusqlite::{params, Connection, TransactionBehavior};
use uuid::Uuid;

use crate::error::{ErrorCode, GateError};
use crate::ids::now_nanos;
use crate::listen::emit_turn_failed;
use crate::protocol::{say_frame, write_json};
use crate::registry::{ExtgateState, Pending};

#[allow(clippy::too_many_arguments)]
pub async fn apply_delivery_effect(
    state: &Arc<ExtgateState>,
    instance_id: &str,
    binding_id: &str,
    agent_id: &str,
    session_id: &str,
    effect: DeliveryEffect,
    // The origin of the said that started the turn, if any. Used only to tell the gateway which
    // inbound message a failed turn belongs to (`turn_failed`). It is never a reply destination:
    // a plain say carries none (D-1093).
    failure_origin: Option<&str>,
    stream_id: Option<&str>,
) -> Option<String> {
    match effect {
        DeliveryEffect::Text { body, .. } => {
            if body.is_empty() {
                tracing::error!("DeliveryEffect::Text body is empty; fail-loud");
                crate::close::close_live(
                    state,
                    Some(instance_id),
                    None,
                    ErrorCode::Disconnect,
                    None,
                    None,
                )
                .await;
                state.halt();
                return None;
            }
            match send_text(
                state,
                instance_id,
                binding_id,
                agent_id,
                session_id,
                &body,
                stream_id,
            )
            .await
            {
                Ok(delivery_id) => return Some(delivery_id),
                Err(e) => {
                    if e.code == ErrorCode::NotConnected {
                        return None;
                    }
                    tracing::error!(code = e.code.as_str(), "delivery failed");
                    if e.code == ErrorCode::StoreError {
                        crate::close::close_live(
                            state,
                            Some(instance_id),
                            None,
                            ErrorCode::StoreError,
                            None,
                            None,
                        )
                        .await;
                        state.halt();
                    }
                }
            }
        }
        DeliveryEffect::NoReply => {
            // 配送層は既に visible_speech_after_markers で沈黙判定済み。ここは何もしない。
        }
        DeliveryEffect::Empty | DeliveryEffect::Failed { .. } => {
            if let DeliveryEffect::Failed { error } = &effect {
                tracing::error!(error = %error, "session turn failed");
                // R3(❌): ターン失敗を発端 origin つきで gateway へ通知する（gateway が ❌ を付ける）。
                // error 本文は wire に載せない（多エージェント相互反応ループ防止・#668）。発端 said の
                // 無いターン（resume / heartbeat）は None＝付ける先が無いので通知しない。
                if let Some(origin) = failure_origin {
                    emit_turn_failed(state, instance_id, binding_id, origin).await;
                }
            }
        }
    }
    None
}

/// 明示終了前の途中iterationの発話を、最終応答と同じ経路
/// （[`send_text`] = say配送＋memory_sessions speech保存）で1件配送・保存する。
/// engineがループ中にawaitし、`Err`はターンを失敗させる。
#[allow(clippy::too_many_arguments)]
pub async fn deliver_intermediate_say(
    state: &Arc<ExtgateState>,
    instance_id: &str,
    binding_id: &str,
    agent_id: &str,
    session_id: &str,
    body: &str,
    stream_id: Option<&str>,
) -> Result<String, GateError> {
    send_text(
        state,
        instance_id,
        binding_id,
        agent_id,
        session_id,
        body,
        stream_id,
    )
    .await
}

/// The history event of the agent's speech a say delivers.
pub(crate) fn say_speech(body: &str) -> history::Event<'_> {
    history::Event::AgentSpeech {
        text: body,
        metadata: Some(
            serde_json::json!({"source": TranscriptSource::new("external", "external_response").reply()}),
        ),
    }
}

/// The memory_sessions speech row a say records (held until a provisional run is promoted).
pub(crate) fn say_speech_row(agent_id: &str, session_id: &str, body: &str) -> SessionLogRow {
    say_speech(body).row(agent_id, session_id)
}

/// D-1085 §13.2: delivers a say whose speech row was already recorded (the held continuation
/// speech of a promoted provisional run).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn deliver_recorded_say(
    state: &Arc<ExtgateState>,
    instance_id: &str,
    binding_id: &str,
    agent_id: &str,
    session_id: &str,
    body: &str,
    stream_id: Option<&str>,
) -> Result<String, GateError> {
    send_say(
        state,
        instance_id,
        binding_id,
        agent_id,
        session_id,
        body,
        stream_id,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_text(
    state: &Arc<ExtgateState>,
    instance_id: &str,
    binding_id: &str,
    agent_id: &str,
    session_id: &str,
    body: &str,
    stream_id: Option<&str>,
) -> Result<String, GateError> {
    send_say(
        state,
        instance_id,
        binding_id,
        agent_id,
        session_id,
        body,
        stream_id,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_say(
    state: &Arc<ExtgateState>,
    instance_id: &str,
    binding_id: &str,
    agent_id: &str,
    session_id: &str,
    body: &str,
    stream_id: Option<&str>,
    record_speech: bool,
) -> Result<String, GateError> {
    // D-1099: the instance being live is the only condition; the gateway owns the session.
    let (writer, session_key) = state
        .live_route(instance_id, binding_id)
        .ok_or_else(|| GateError::new(ErrorCode::NotConnected))?;

    let delivery_id = Uuid::new_v4().to_string();
    let now = now_nanos();
    let payload = delivery_payload(body, agent_id, session_id, "say");
    {
        let mut conn = state.db.lock().map_err(|_| GateError::store())?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| GateError::store())?;
        #[cfg(any(test, feature = "extgate-probe"))]
        if state.probe.fail_reply_log.load(Ordering::SeqCst) {
            let _ = tx.rollback();
            return Err(GateError::store());
        }
        if record_speech {
            history::record(&tx, agent_id, session_id, &say_speech(body))
                .map_err(|_| GateError::store())?;
        }
        #[cfg(any(test, feature = "extgate-probe"))]
        if state.probe.fail_delivery_insert.load(Ordering::SeqCst) {
            let _ = tx.rollback();
            return Err(GateError::store());
        }
        tx.execute(
            "INSERT INTO deliveries (delivery_id, binding_id, payload_json, state, error, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'sending', NULL, ?4, ?4)",
            params![delivery_id, binding_id, payload, now],
        )
        .map_err(|_| GateError::store())?;
        tx.commit().map_err(|_| GateError::store())?;
    }

    {
        let mut reg = state.lock_registry()?;
        let Some(live) = reg.get_mut(instance_id) else {
            mark_indeterminate(state, std::slice::from_ref(&delivery_id))?;
            return Err(GateError::new(ErrorCode::Disconnect));
        };
        live.pending.insert(
            delivery_id.clone(),
            Pending::Say {
                delivery_id: delivery_id.clone(),
            },
        );
    }

    let write_err = write_json(
        &writer,
        &say_frame(&delivery_id, &session_key, body, stream_id),
    )
    .await
    .is_err();
    #[cfg(any(test, feature = "extgate-probe"))]
    let write_err = write_err || state.probe.fail_say_write.load(Ordering::SeqCst);
    if write_err {
        mark_indeterminate(state, std::slice::from_ref(&delivery_id))?;
        crate::close::close_live(
            state,
            Some(instance_id),
            None,
            ErrorCode::Disconnect,
            None,
            None,
        )
        .await;
        return Err(GateError::new(ErrorCode::Disconnect));
    }
    Ok(delivery_id)
}

pub fn mark_indeterminate(state: &ExtgateState, delivery_ids: &[String]) -> Result<(), GateError> {
    if delivery_ids.is_empty() {
        return Ok(());
    }
    let conn = state.db.lock().map_err(|_| GateError::store())?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|_| GateError::store())?;
    let now = now_nanos();
    for id in delivery_ids {
        settle_indeterminate(&tx, id, "disconnect", now)?;
    }
    tx.commit().map_err(|_| GateError::store())?;
    Ok(())
}

/// The only `sending → indeterminate` transition of a delivery (`error` is `disconnect` or the
/// restart recovery's). D-1152a: when the row really changes, the agent's session gets one
/// `delivery_indeterminate` note in the same transaction, so a delivery is noted at most once and
/// a delivered one never.
pub(crate) fn settle_indeterminate(
    conn: &Connection,
    delivery_id: &str,
    error: &str,
    now: i64,
) -> Result<(), GateError> {
    let changed = conn
        .execute(
            "UPDATE deliveries
             SET state = 'indeterminate', error = ?3, updated_at = ?2
             WHERE delivery_id = ?1 AND state = 'sending'",
            params![delivery_id, now, error],
        )
        .map_err(|_| GateError::store())?;
    if changed == 1 {
        record_delivery_note(conn, delivery_id, DeliveryNote::Indeterminate);
    }
    Ok(())
}

/// How an utterance's delivery ended without being confirmed, as the agent sees it next turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeliveryNote {
    /// D-1148: the gateway refused it; nothing was published.
    Failed,
    /// D-1152a: the connection broke first; whether it was published is unknown.
    Indeterminate,
}

impl DeliveryNote {
    fn kind(self) -> &'static str {
        match self {
            Self::Failed => "delivery_failed",
            Self::Indeterminate => "delivery_indeterminate",
        }
    }
}

/// `deliveries.payload_json`: the text, and the session the utterance was said in (where its
/// speech row is; a work subtask's utterance names the main session) so that a later note about
/// its delivery goes to the same place, also after a restart.
pub(crate) fn delivery_payload(
    text: &str,
    agent_id: &str,
    session_id: &str,
    operation: &str,
) -> String {
    serde_json::json!({
        "text": text,
        "said_in": {"agent_id": agent_id, "session_id": session_id, "operation": operation},
    })
    .to_string()
}

/// Records `note` about delivery `delivery_id` in the session its utterance was said in. A row
/// written before `said_in` existed falls back to its gateway session (operation unknown). A lost
/// note is logged and does not stop the caller.
pub(crate) fn record_delivery_note(conn: &Connection, delivery_id: &str, note: DeliveryNote) {
    let Some((agent_id, session_id, operation)) = utterance_place(conn, delivery_id) else {
        tracing::error!(%delivery_id, kind = note.kind(), "delivery note: no session for delivery");
        return;
    };
    let mut content = serde_json::json!({"type": note.kind()});
    if let Some(operation) = operation {
        content["operation"] = serde_json::Value::String(operation);
    }
    let event = history::Event::System {
        content: content.to_string(),
        speaker_id: None,
        metadata: None,
    };
    if let Err(e) = history::record(conn, &agent_id, &session_id, &event) {
        tracing::error!(%session_id, kind = note.kind(), "delivery note failed: {e}");
    }
}

/// `(agent_id, session_id, operation)` of a delivery's utterance.
fn utterance_place(
    conn: &Connection,
    delivery_id: &str,
) -> Option<(String, String, Option<String>)> {
    let (binding_id, payload): (String, String) = conn
        .query_row(
            "SELECT binding_id, payload_json FROM deliveries WHERE delivery_id = ?1",
            [delivery_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()?;
    let payload: serde_json::Value = serde_json::from_str(&payload).ok()?;
    let said_in = &payload["said_in"];
    if let (Some(agent_id), Some(session_id)) =
        (said_in["agent_id"].as_str(), said_in["session_id"].as_str())
    {
        let operation = said_in["operation"].as_str().map(str::to_string);
        return Some((agent_id.to_string(), session_id.to_string(), operation));
    }
    let found = opencrab_db::queries::gate_session_by_row(conn, &binding_id).ok()??;
    Some((found.agent_id, found.session_id, None))
}

pub fn mark_delivered(state: &ExtgateState, delivery_id: &str) -> Result<(), GateError> {
    let conn = state.db.lock().map_err(|_| GateError::store())?;
    let now = now_nanos();
    conn.execute(
        "UPDATE deliveries
         SET state = 'delivered', error = NULL, updated_at = ?2
         WHERE delivery_id = ?1 AND state = 'sending'",
        params![delivery_id, now],
    )
    .map_err(|_| GateError::store())?;
    Ok(())
}

pub fn mark_failed(state: &ExtgateState, delivery_id: &str) -> Result<(), GateError> {
    let conn = state.db.lock().map_err(|_| GateError::store())?;
    let now = now_nanos();
    conn.execute(
        "UPDATE deliveries
         SET state = 'failed', error = 'external_rejected', updated_at = ?2
         WHERE delivery_id = ?1 AND state = 'sending'",
        params![delivery_id, now],
    )
    .map_err(|_| GateError::store())?;
    Ok(())
}
