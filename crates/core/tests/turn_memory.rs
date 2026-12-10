//! #1149: one turn's conversation work must not hold the whole session in memory.
//!
//! A counting global allocator records the peak of live heap bytes while one turn runs over a
//! session of about 100k rows (about 11MB of text): the start assembly
//! (`build_conversation_string_with_waters`) and the turn-end snapshot (the same steps as the
//! server's turn end). The peak is measured above the bytes already live before the turn.
//!
//! Run with `--nocapture` to see the numbers.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            if new_size >= layout.size() {
                let now = LIVE.fetch_add(new_size - layout.size(), Ordering::Relaxed)
                    + (new_size - layout.size());
                PEAK.fetch_max(now, Ordering::Relaxed);
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        p
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const AGENT: &str = "agent-mem";
const SESSION: &str = "sess-mem";
const HIGH: usize = 45_000;
const LOW: usize = 20_000;
/// Rows in the fixture session (about the size measured on the QC core).
const ROWS: usize = 100_000;

fn row(
    log_type: &str,
    speaker: Option<&str>,
    content: String,
    meta: Option<String>,
) -> opencrab_db::queries::SessionLogRow {
    opencrab_db::queries::SessionLogRow {
        id: None,
        agent_id: AGENT.into(),
        session_id: SESSION.into(),
        log_type: log_type.into(),
        content,
        speaker_id: speaker.map(str::to_string),
        turn_number: None,
        metadata_json: meta,
        created_at: None,
    }
}

/// A session of `ROWS` rows: user speech (with an inbound origin), the agent's reply, and a tool
/// call with its result, about 110 bytes of text per row.
fn seed(conn: &rusqlite::Connection) {
    let tx = conn.unchecked_transaction().unwrap();
    let text = "the quick brown fox jumps over the lazy dog and keeps running far away ";
    let mut n = 0usize;
    let mut i = 0usize;
    while n < ROWS {
        let user = format!("user-{}", i % 7);
        let meta = serde_json::json!({"external_origin": format!("origin-{i}")}).to_string();
        let rows = [
            row("speech", Some(&user), format!("q{i} {text}"), Some(meta)),
            row("speech", Some(AGENT), format!("a{i} {text}"), None),
            row(
                "tool_call",
                Some(AGENT),
                format!("call{i}"),
                Some(
                    serde_json::json!({"tool_calls_json": serde_json::json!([{
                        "id": format!("tc-{i}"),
                        "function": {"name": "lookup", "arguments": format!("{{\"q\":\"{i} {text}\"}}")}
                    }]).to_string()})
                    .to_string(),
                ),
            ),
            row(
                "tool_result",
                Some(AGENT),
                format!("result{i} {text}"),
                Some(serde_json::json!({"tool_call_id": format!("tc-{i}")}).to_string()),
            ),
        ];
        for r in &rows {
            opencrab_db::queries::insert_session_log_at(conn, r, "2026-12-01T00:00:00+00:00")
                .unwrap();
            n += 1;
        }
        i += 1;
    }
    tx.commit().unwrap();
}

/// The server's turn end (`persist_turn_end_snapshot`).
fn turn_end(conn: &rusqlite::Connection) {
    use opencrab_core::context_budget as cb;
    let assembled = cb::assemble_from_snapshot(conn, SESSION, AGENT).unwrap();
    let bridge = cb::load_bridge_lines(conn, AGENT, SESSION).unwrap();
    let (h, l) =
        opencrab_core::conversation::conversation_history_waters(conn, SESSION, AGENT, HIGH, LOW);
    cb::TurnGovernor::new(h, l)
        .with_bridge(bridge)
        .finish_turn(
            conn,
            SESSION,
            &assembled.history,
            assembled.through_log_id,
            &assembled.text,
        )
        .unwrap();
}

/// One turn: start assembly, then the turn-end snapshot. Returns (conversation, peak bytes).
fn measure_turn(conn: &rusqlite::Connection) -> (String, usize) {
    let base = LIVE.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    let conversation = opencrab_core::conversation::build_conversation_string_with_waters(
        conn, SESSION, AGENT, HIGH, LOW, false,
    )
    .unwrap();
    turn_end(conn);
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(base);
    (conversation, peak)
}

#[test]
fn one_turn_over_a_100k_row_session_stays_small() {
    let conn = opencrab_db::init_memory().unwrap();
    seed(&conn);

    // Cold: no snapshot yet (the first turn of a long session).
    let (cold, cold_peak) = measure_turn(&conn);
    // Steady: a snapshot exists and one new line arrived.
    opencrab_db::queries::insert_session_log(
        &conn,
        &row("speech", Some("user-1"), "one more line".into(), None),
    )
    .unwrap();
    let (steady, steady_peak) = measure_turn(&conn);
    eprintln!(
        "#1149 turn peak: cold={:.1}MB steady={:.1}MB (cold prompt {} bytes, steady prompt {} bytes)",
        cold_peak as f64 / 1e6,
        steady_peak as f64 / 1e6,
        cold.len(),
        steady.len()
    );
    assert!(steady.contains("one more line"));
    // Before #1149 (every turn loaded the whole session several times): cold 212MB, steady 121MB.
    // Steady turns now read only the delta and the tail they render. A cold turn (no snapshot yet)
    // still renders the whole delta once to measure it, as before.
    assert!(steady_peak < 24_000_000, "steady={steady_peak}");
    assert!(cold_peak < 120_000_000, "cold={cold_peak}");
}
