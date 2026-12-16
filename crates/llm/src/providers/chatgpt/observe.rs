//! D-1083: incremental read of a 2xx Responses SSE body that forwards output text deltas.
//!
//! The body is still accumulated in full and parsed by `parse_exchange`, so the final exchange
//! does not depend on what was forwarded.

use super::*;
use crate::providers::sse::line_stream;
use crate::repetition_guard::{RepetitionGuard, RepetitionGuardConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForwardState {
    /// No `output_text.delta` seen yet. Items that end before it (reasoning, web_search) do not
    /// freeze forwarding.
    BeforeFirstText,
    /// Forwarding deltas of the first item that produced text.
    Forwarding,
    /// That item ended; nothing more is forwarded for this response.
    Frozen,
}

/// Decides, line by line, which deltas belong to the first output text item.
pub(super) struct OutputTextObserver {
    state: ForwardState,
    current_event: String,
}

impl OutputTextObserver {
    pub(super) fn new() -> Self {
        Self {
            state: ForwardState::BeforeFirstText,
            current_event: String::new(),
        }
    }

    /// Returns the delta text to forward for one SSE line, if any.
    pub(super) fn observe_line(&mut self, line: &str) -> Option<String> {
        let line = line.trim();
        if let Some(ev) = line.strip_prefix("event:") {
            self.current_event = ev.trim().to_string();
            return None;
        }
        let data = line.strip_prefix("data:")?.trim();
        let parsed: Value = serde_json::from_str(data).ok()?;
        let event = parsed["type"].as_str().unwrap_or(&self.current_event);
        match event {
            "response.output_text.delta" => {
                if self.state == ForwardState::Frozen {
                    return None;
                }
                self.state = ForwardState::Forwarding;
                parsed["delta"].as_str().map(str::to_string)
            }
            "response.output_item.done"
            | "response.output_item.completed"
            | "response.output_item.added" => {
                if self.state == ForwardState::Forwarding {
                    self.state = ForwardState::Frozen;
                }
                None
            }
            _ => None,
        }
    }
}

/// Generated text of one SSE line that the repetition guard watches (D-1158): output text and
/// tool-call argument deltas.
fn generated_text(line: &str) -> Option<String> {
    let data = line.trim().strip_prefix("data:")?.trim();
    let parsed: Value = serde_json::from_str(data).ok()?;
    match parsed["type"].as_str()? {
        "response.output_text.delta" | "response.function_call_arguments.delta" => {
            parsed["delta"].as_str().map(str::to_string)
        }
        _ => None,
    }
}

/// Reads a successful SSE body line by line, forwards first-item deltas to `sink`, and returns
/// the body text (lines joined with `\n`, which `parse_exchange` reads line by line).
///
/// D-1158: with a `guard`, the generated text is checked as it arrives and the read is abandoned
/// with an error once it has become repetitive, so the router retries at once instead of after the
/// read timeout.
///
/// D-1160: with a `stall` limit, a response that sends nothing at all (not even the server's
/// keep-alive comments) for that long is abandoned with an error, so the router retries it.
pub(super) async fn read_observed_body(
    resp: reqwest::Response,
    sink: Option<&OutputTextSink>,
    guard: Option<RepetitionGuardConfig>,
    stall: Option<Duration>,
) -> Result<String> {
    let mut lines = line_stream(resp.bytes_stream());
    let mut observer = OutputTextObserver::new();
    let mut guard = guard.map(RepetitionGuard::new);
    let mut body = String::new();
    loop {
        let next = match stall {
            Some(limit) => match tokio::time::timeout(limit, lines.next()).await {
                Ok(next) => next,
                Err(_) => {
                    tracing::warn!(
                        stall_secs = limit.as_secs(),
                        "ChatGPT: response stalled; abandoning it"
                    );
                    anyhow::bail!(
                        "ChatGPT: response stalled (nothing received for {}s)",
                        limit.as_secs()
                    );
                }
            },
            None => lines.next().await,
        };
        let Some(line) = next else { break };
        let line = line.context("ChatGPT: failed to read response body")?;
        if let Some(sink) = sink {
            if let Some(delta) = observer.observe_line(&line) {
                sink(OutputTextEvent::Delta(delta));
            }
        }
        if let (Some(guard), Some(text)) = (guard.as_mut(), generated_text(&line)) {
            if let Some(stop) = guard.push(&text) {
                tracing::warn!(%stop, "ChatGPT: repetitive output; abandoning the response");
                anyhow::bail!("ChatGPT: {stop}");
            }
        }
        body.push_str(&line);
        body.push('\n');
    }
    Ok(body)
}
