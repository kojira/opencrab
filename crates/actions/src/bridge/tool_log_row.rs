//! `tool_logs` row helpers for [`super::executor::BridgedExecutor`].

use opencrab_core::ActionResult as CoreActionResult;

use super::is_rejection;

/// `tool_logs.outcome` への写像。未知の第 4 態を発明しない。
pub(super) fn tool_log_outcome(result: &CoreActionResult) -> &'static str {
    if result.success {
        "done"
    } else if is_rejection(result.error.as_deref()) {
        "refused"
    } else {
        "failed"
    }
}

/// 結果の要約。成功は data、失敗は error。空には落とさない（無いときだけ空文字）。
pub(super) fn tool_log_result_text(result: &CoreActionResult) -> String {
    if result.success {
        match &result.data {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    } else {
        result.error.clone().unwrap_or_default()
    }
}
