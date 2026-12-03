//! Request-level refactoring diagnostics, shared by the endpoint dispatcher
//! and the reconnecting relay. Never log arguments, edit texts or response
//! bodies here. A received response is not proof that the host received it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rmcp::{ErrorData, model::CallToolResult};
use serde_json::Value;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// A process-local identity. Pair with the log's PID; JSON-RPC ids alone are
/// only unique within a connection and can be reused after a response.
pub fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, PartialEq)]
struct Outcome {
    kind: &'static str,
    reason: String,
    disk: &'static str,
    written: Option<usize>,
    analysis: Option<&'static str>,
    restored: Option<usize>,
    uncertain: Option<usize>,
}

impl Outcome {
    fn new(kind: &'static str, reason: &str, disk: &'static str) -> Self {
        Self { kind, reason: reason.to_owned(), disk, written: None,
            analysis: None, restored: None, uncertain: None }
    }
}

/// One invocation, not one changed file. Dropping it without a response leaves
/// the result and disk unknown: cancelling a waiter does not stop its analysis
/// thread, and that thread may still write.
#[derive(Debug)]
pub struct Call {
    layer: &'static str,
    connection: u64,
    call: u64,
    request_id: Value,
    operation: String,
    mode: &'static str,
    attempt: u32,
    started: Instant,
    finished: bool,
}

impl Call {
    /// Observe refactoring tools only. `arguments` is inspected for `apply`
    /// alone; no user code, symbol names or paths enter the new events.
    pub fn start(
        layer: &'static str,
        connection: u64,
        request_id: Value,
        operation: &str,
        arguments: Option<&serde_json::Map<String, Value>>,
    ) -> Option<Self> {
        if !matches!(operation, "rename_symbol" | "rename_batch" | "move_item" | "rename_crate"
            | "item_mv" | "mod_mv" | "file_mv") {
            return None;
        }
        let mode = {
            match arguments.and_then(|args| args.get("apply")) {
                None | Some(Value::Null) | Some(Value::Bool(false)) => "preview",
                Some(Value::Bool(true)) => "apply",
                Some(_) => "invalid",
            }
        };
        let call = Self {
            layer, connection, call: next_id(), request_id,
            operation: operation.to_owned(), mode, attempt: 1, started: Instant::now(), finished: false,
        };
        call.event("start", 1, &Outcome::new("pending", "awaiting result", call.unknown_disk()), None);
        Some(call)
    }

    fn unknown_disk(&self) -> &'static str {
        if self.mode == "preview" { "not_written" } else { "unknown" }
    }

    /// A suffix for the existing memory start/end labels, making concurrent
    /// identical calls distinguishable without changing their parser's shape.
    pub fn memory_tag(&self) -> String {
        format!(" [refactor_call={} connection={} request_id={} mode={}]",
            self.call, self.connection, self.request_id, self.mode)
    }

    fn event(&self, phase: &str, attempt: u32, outcome: &Outcome, code: Option<i64>) {
        tracing::info!(target: "rmc_server::refactor",
            layer = self.layer, connection = self.connection, call = self.call,
            request_id = %self.request_id, operation = %self.operation, mode = self.mode,
            phase, attempt, elapsed_ms = self.started.elapsed().as_millis() as u64,
            outcome = outcome.kind, reason = %outcome.reason, disk_state = outcome.disk,
            written_files = ?outcome.written, error_code = ?code,
            analysis_state = ?outcome.analysis, restored_files = ?outcome.restored,
            uncertain_files = ?outcome.uncertain,
            "refactor request");
    }

    /// The dispatcher finished; the transport may still fail to deliver this
    /// answer. Inspect only the summary fields of a successful mover result.
    pub fn finish_result(&mut self, result: &Result<CallToolResult, ErrorData>) {
        let (outcome, code) = match result {
            Err(error) => (failure_with_data(error.code.0.into(), &error.message,
                error.data.as_ref(), self.unknown_disk()), Some(error.code.0.into())),
            Ok(result) if result.is_error == Some(true) => (
                Outcome::new("tool_error", "tool returned isError", self.unknown_disk()), None),
            Ok(result) => {
                let summary = result.content.iter().filter_map(|content| content.as_text())
                    .find_map(|text| serde_json::from_str::<Value>(&text.text).ok());
                (success(summary.as_ref(), self.mode), None)
            }
        };
        self.event("finish", 1, &outcome, code);
        self.finished = true;
    }

    /// Relay observation, before it forwards the response to stdout. No result
    /// body is rendered in the log, even if `show_edits` was requested.
    pub fn response_received(&mut self, response: &Value, attempt: u32) {
        let (outcome, code) = if let Some(error) = response.get("error") {
            let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603);
            (failure_with_data(code, error.get("message").and_then(Value::as_str).unwrap_or(""),
                error.get("data"), self.unknown_disk()), Some(code))
        } else if response.pointer("/result/isError").and_then(Value::as_bool) == Some(true) {
            (Outcome::new("tool_error", "tool returned isError", self.unknown_disk()), None)
        } else if !response.pointer("/result/content").is_some_and(Value::is_array) {
            (Outcome::new("unknown", "response has no tool result", self.unknown_disk()), None)
        } else {
            let summary = response.pointer("/result/content").and_then(Value::as_array)
                .into_iter().flatten().filter_map(|content| content.get("text").and_then(Value::as_str))
                .find_map(|text| serde_json::from_str::<Value>(text).ok());
            (success(summary.as_ref(), self.mode), None)
        };
        self.event("response_received", attempt, &outcome, code);
        self.finished = true;
    }

    /// A notification is evidence of cancellation, not evidence that execution
    /// stopped. Timeout is claimed only when explicitly named by the sender.
    pub fn cancelled(&mut self, reason: Option<&str>, attempt: u32) {
        let timeout = reason.is_some_and(|reason| {
            let reason = reason.to_ascii_lowercase();
            reason.contains("timeout") || reason.contains("timed out") || reason.contains("deadline")
        });
        self.event("cancel_requested", attempt, &Outcome::new(
            if timeout { "timeout" } else { "cancelled" },
            "host requested cancellation; execution may continue", self.unknown_disk()), None);
        self.finished = true;
    }

    /// rmcp also cancels this token when the connection closes. Without the
    /// notification reason the dispatcher cannot infer a timeout or its cause.
    pub fn context_cancelled(&self) {
        self.event("cancel_observed", 1, &Outcome::new("cancelled",
            "request context cancelled; execution may continue", self.unknown_disk()), None);
    }

    /// Lost transport, not an analyzer refusal. This says nothing about the
    /// disk even when a state-changing request will not be retried.
    pub fn transport_lost(&self, reason: &str, attempt: u32) {
        self.event("transport_lost", attempt,
            &Outcome::new("transport_lost", reason, self.unknown_disk()), None);
    }

    /// A permitted retry keeps the logical call id, but names the new attempt.
    pub fn replayed(&mut self, attempt: u32) {
        self.attempt = attempt;
        self.event("retry", attempt, &Outcome::new("pending",
            "request replayed after reconnect", self.unknown_disk()), None);
    }

    /// The relay cannot obtain an answer. Kept separate from daemon results.
    pub fn abandon(&mut self, attempt: u32) {
        self.event("finish", attempt, &Outcome::new("response_lost",
            "no response; inspect disk before retrying apply", self.unknown_disk()), None);
        self.finished = true;
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        if !self.finished {
            self.event("abandoned", self.attempt, &Outcome::new("unknown",
                "observer dropped before result; execution may continue", self.unknown_disk()), None);
        }
    }
}

fn success(summary: Option<&Value>, mode: &str) -> Outcome {
    let mut outcome = Outcome::new("success", "response computed", if mode == "preview" { "not_written" } else { "unknown" });
    if let Some(written) = summary.and_then(|summary| summary.get("written")).and_then(Value::as_array) {
        outcome.written = Some(written.len());
        outcome.disk = if written.is_empty() { "not_written" } else { "written" };
    }
    outcome
}

// Old mover errors have no typed stage information. Recognize only evidence
// carried by their existing messages; unknown errors must not imply no writes.
// Never print arbitrary error text: panics/deserialization errors may carry code.
fn failure(code: i64, message: &str, unknown_disk: &'static str) -> Outcome {
    if message.starts_with("rust-analyzer refused")
        || message.starts_with("Rename failed: rust-analyzer rename refused:") {
        // The refusal's final clause is RA's reason; keep user paths/names and
        // arbitrary supplied strings out of the event as well.
        let reason = if message.contains("Cannot move a module as an item") {
            "cannot move a module as an item"
        } else if message.contains("does not name an item") {
            "path does not name an item"
        } else if message.contains("does not name a module") {
            "destination does not name a module"
        } else if message.contains("No crate named") {
            "crate not found in this workspace"
        } else if message.contains("public") {
            "visibility requirements not satisfied"
        } else if message.contains("invalid identifier") {
            "invalid identifier"
        } else { "rust-analyzer declined the refactoring" };
        Outcome::new("analyzer_refused", reason, "not_written")
    } else if message.contains("are written, but the analysis did not take them in") {
        let mut outcome = Outcome::new("sync_error", "files written; analysis synchronization failed", "written");
        outcome.written = message.strip_prefix("the ").and_then(|tail| tail.split_once(" file(s)")).and_then(|(n, _)| n.parse().ok());
        outcome
    } else if message.contains("file(s) were written:") && message.contains("writing ") {
        let mut outcome = Outcome::new("write_error", "commit failed after reported writes; inspect files", "unknown");
        outcome.written = message.rsplit_once(" file(s) were written:")
            .and_then(|(head, _)| head.rsplit_once(" after "))
            .and_then(|(_, counts)| counts.split_once(" of "))
            .and_then(|(n, _)| n.parse().ok());
        outcome.disk = match outcome.written { Some(0) => "not_written", Some(_) => "partial", None => "unknown" };
        outcome
    } else if message.contains("nothing written") || message.contains("symbolic link; refusing") {
        Outcome::new("write_error", "write precondition or staging failed; nothing written", "not_written")
    } else if message.starts_with("failed to deserialize parameters:") {
        Outcome::new("invalid_params", "parameter deserialization failed", "not_written")
    } else if message.contains("cancelled") || message.contains("canceled") {
        Outcome::new("cancelled", "cancellation reported by tool", unknown_disk)
    } else if message.contains("timed out") || message.contains("deadline exceeded") {
        Outcome::new("timeout", "timeout reported by tool", unknown_disk)
    } else if code == -32602 {
        // Invalid-params is also used by rename for an analyzer refusal. It
        // is not, on its own, proof of a deserialization error or no writes.
        Outcome::new("invalid_params", "request rejected; stage unavailable", unknown_disk)
    } else {
        Outcome::new("error", "tool failed; stage unavailable", unknown_disk)
    }
}

/// The reliability writer supplies ApplyFailure as error.data.apply_state.
/// Read only known state values and counts, never paths, cause or backups.
/// Its Display also carries apply_state JSON while older endpoints have no
/// error.data adapter. Plain old errors have only the evidence handled above.
fn failure_with_data(code: i64, message: &str, data: Option<&Value>, unknown_disk: &'static str) -> Outcome {
    let embedded = message.split_once("; apply_state=").and_then(|(_, tail)| {
        serde_json::Deserializer::from_str(tail).into_iter::<Value>().next()?.ok()
    });
    let state = data.and_then(|data| data.get("apply_state")
        .or_else(|| data.get("disk_state").map(|_| data))).or(embedded.as_ref());
    let disk = state.and_then(|state| state.get("disk_state")).and_then(Value::as_str);
    let disk = match disk {
        Some("unchanged") => "unchanged",
        Some("rolled_back") => "rolled_back",
        Some("partial") => "partial",
        Some("applied") => "applied",
        _ => return failure(code, message, unknown_disk),
    };
    let cause = state.and_then(|state| state.get("cause")).and_then(Value::as_str).unwrap_or(message);
    let analysis_sync = cause.contains("analysis synchronization");
    let git_sync = cause.contains("Git tracking failed");
    let kind = if analysis_sync || git_sync { "sync_error" }
        else if disk == "applied" { "error" } else { "write_error" };
    let mut outcome = Outcome::new(kind,
        if analysis_sync { "files written; analysis synchronization failed" }
        else if git_sync { "files written; Git synchronization failed" }
        else if disk == "applied" { "apply failed after writes; stage unavailable" }
        else if message.contains("file changed while preparing the edit") { "file changed while preparing the edit" }
        else if message.contains("symbolic links are refused") { "write target is not a regular file; symbolic links refused" }
        else if message.contains("Permission denied") { "filesystem permission denied" }
        else if message.contains("No space left on device") { "filesystem full" }
        else { "apply failed; see reported disk and analysis state" }, disk);
    let count = |key| state.and_then(|state| state.get(key)).and_then(Value::as_array).map(Vec::len);
    outcome.written = count("written");
    outcome.restored = count("restored");
    outcome.uncertain = count("uncertain");
    outcome.analysis = match state.and_then(|state| state.get("analysis_state")).and_then(Value::as_str) {
        Some("invalidated") => Some("invalidated"),
        Some("not_attempted") => Some("not_attempted"),
        _ => None,
    };
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rename_modes_follow_the_apply_flag() {
        for name in ["rename_symbol","rename_batch"] {
            let args=json!({"apply":true});
            let call=Call::start("daemon",1,json!(1),name,args.as_object()).unwrap();
            assert_eq!(call.mode,"apply");
            let call=Call::start("daemon",1,json!(2),name,None).unwrap();
            assert_eq!(call.mode,"preview");
        }
    }

    #[test]
    fn errors_preserve_only_known_disk_evidence() {
        let cases = [
            (-32602, "rust-analyzer refused move `x`: Cannot move a module as an item", "analyzer_refused", "not_written"),
            (-32602, "failed to deserialize parameters: missing field `item`", "invalid_params", "not_written"),
            (-32603, "the 2 file(s) are written, but the analysis did not take them in: failed", "sync_error", "written"),
            (-32603, "writing x failed (denied) after 1 of 2 file(s) were written: [x]", "write_error", "partial"),
            (-32603, "staging failed: nothing written", "write_error", "not_written"),
            (-32603, "request timed out", "timeout", "unknown"),
            (-32603, "analysis cancelled", "cancelled", "unknown"),
            (-32602, "a later validation failed", "invalid_params", "unknown"),
            (-32603, "panic with secret source", "error", "unknown"),
        ];
        for (code, message, kind, disk) in cases {
            let outcome = failure(code, message, "unknown");
            assert_eq!((outcome.kind, outcome.disk), (kind, disk), "{message}");
            assert!(!outcome.reason.contains("secret source"));
        }
    }

    #[test]
    fn success_reads_write_summary_and_preview_never_claims_writes() {
        let summary = json!({"written": ["a", "b"], "changes": [{"inserted": "secret source"}]});
        let result = success(Some(&summary), "apply");
        assert_eq!((result.disk, result.written), ("written", Some(2)));
        assert_eq!(success(None, "apply").disk, "unknown");
        assert_eq!(success(None, "preview").disk, "not_written");
        assert_eq!(success(Some(&json!({"written": []})), "apply").disk, "not_written");
    }

    #[test]
    fn typed_apply_state_is_read_without_rendering_paths_or_cause() {
        for disk in ["unchanged", "rolled_back", "partial", "applied"] {
            let cause = if disk == "applied" { "analysis synchronization failed: secret source" } else { "secret source" };
            let data = json!({"apply_state": {"disk_state": disk, "cause": cause,
                "written": ["secret path"], "restored": [], "uncertain": [], "analysis_state": "invalidated"}});
            let outcome = failure_with_data(-32603, "apply failed", Some(&data), "unknown");
            assert_eq!(outcome.disk, disk);
            assert_eq!(outcome.written, Some(1));
            assert_eq!(outcome.analysis, Some("invalidated"));
            assert!(!format!("{outcome:?}").contains("secret"));
            assert_eq!(outcome.kind, if disk == "applied" { "sync_error" } else { "write_error" });
            let display = format!("apply failed; apply_state={}; inspect disk", data["apply_state"]);
            assert_eq!(failure_with_data(-32603, &display, None, "unknown"), outcome);
        }
        assert_eq!(failure_with_data(-32603, "unknown", Some(&json!({"apply_state": {"disk_state": "future"}})), "unknown").disk, "unknown");
        assert_eq!(failure_with_data(-32603, "unknown", Some(&json!({"apply_state": {
            "disk_state": "applied", "cause": "unknown failure"}})), "unknown").kind, "error");
    }
}
