//! Resource limits and admission checks against them.

use super::error::{ErrorCode, ToolError};

/// Defaults the request normaliser fills.
pub const DEFAULT_PAGE_EVENTS: u32 = 100;
pub const DEFAULT_PAGE_BYTES: u32 = 64 * 1024;
pub const DEFAULT_WAIT_TIMEOUT_MS: u32 = 10_000;
pub const DEFAULT_LIST_LIMIT: u32 = 50;

/// Resource limits. Time values are milliseconds; sizes are bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    // How many workers run, how deep a tree goes and how many starts wait are never limited:
    // only what one message, page or connection may hold is.
    // IPC.
    pub ipc_connections: u32,
    /// Unauthenticated connections, inside `ipc_connections`.
    pub ipc_preauth: u32,
    pub max_frame: u32,
    pub max_inflight: u32,
    pub hello_deadline_ms: u64,
    pub frame_body_deadline_ms: u64,
    pub write_deadline_ms: u64,
    pub outbound_queue_frames: u32,
    pub outbound_queue_bytes: u32,
    // Bridge.
    pub bridge_stdio_bytes: u32,
    pub welcome_deadline_ms: u64,
    pub reconnect_deadline_ms: u64,
    // agy and attestation.
    pub agy_hello_window_ms: u64,
    /// Observed calls kept per principal generation (oldest dropped first).
    pub observed_calls: u32,
    pub attestation_wait_ms: u64,
    // Waits.
    pub waits_app: u32,
    pub waits_principal: u32,
    pub wait_timeout_default_ms: u32,
    pub wait_timeout_max_ms: u32,
    // Request sizes.
    pub max_task_bytes: u32,
    pub max_message_bytes: u32,
    pub max_name_chars: u32,
    pub max_model_bytes: u32,
    pub max_effort_bytes: u32,
    pub max_base_bytes: u32,
    // Pages.
    pub page_events_default: u32,
    pub page_events_max: u32,
    pub page_bytes_min: u32,
    pub page_bytes_default: u32,
    pub page_bytes_max: u32,
    pub wait_workers_max: u32,
    pub ack_batch_max: u32,
    pub list_page_default: u32,
    pub list_page_max: u32,
    // Runs and continuations.
    /// How long a run works before its parent is told it is still running. Nothing is
    /// cancelled: the parent decides whether to look at it.
    pub run_check_in_after_ms: u64,
    /// How often the parent is told again while the same run goes on.
    pub run_check_in_every_ms: u64,
    pub continuations_per_task: u8,
    // L2 scan.
    pub l2_scan_depth: u32,
    pub l2_scan_entries: u32,
    // Output bounds.
    pub output_budget: u32,
    pub max_request_id_bytes: u32,
    pub max_summary_bytes: u32,
    pub max_receipt_bytes: u32,
    pub max_error_details_bytes: u32,
    pub max_ack_bytes: u32,
    pub max_warnings: u32,
    // Capabilities catalogue field caps.
    pub capabilities_profiles: u32,
    pub capabilities_models: u32,
    pub capabilities_efforts: u32,
    pub capabilities_blockers: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            ipc_connections: 32,
            ipc_preauth: 8,
            max_frame: super::ipc::MAX_FRAME as u32,
            max_inflight: 4,
            hello_deadline_ms: 5_000,
            frame_body_deadline_ms: 5_000,
            write_deadline_ms: 5_000,
            outbound_queue_frames: 16,
            outbound_queue_bytes: 4 * 1024 * 1024,
            bridge_stdio_bytes: 1024 * 1024,
            welcome_deadline_ms: super::ipc::WELCOME_DEADLINE_MS,
            reconnect_deadline_ms: super::ipc::RECONNECT_DEADLINE_MS,
            agy_hello_window_ms: 30_000,
            observed_calls: 256,
            attestation_wait_ms: 2_000,
            waits_app: 64,
            waits_principal: 8,
            wait_timeout_default_ms: DEFAULT_WAIT_TIMEOUT_MS,
            wait_timeout_max_ms: 30_000,
            max_task_bytes: 64 * 1024,
            max_message_bytes: 16 * 1024,
            max_name_chars: 80,
            max_model_bytes: 128,
            max_effort_bytes: 32,
            max_base_bytes: 256,
            page_events_default: DEFAULT_PAGE_EVENTS,
            page_events_max: 500,
            page_bytes_min: 1024,
            page_bytes_default: DEFAULT_PAGE_BYTES,
            page_bytes_max: 256 * 1024,
            wait_workers_max: 32,
            ack_batch_max: 100,
            list_page_default: DEFAULT_LIST_LIMIT,
            list_page_max: 100,
            run_check_in_after_ms: 15 * 60 * 1000,
            run_check_in_every_ms: 30 * 60 * 1000,
            continuations_per_task: super::mailbox::ContinuationBudget::MAX,
            l2_scan_depth: 8,
            l2_scan_entries: 4096,
            output_budget: super::wire::OUTPUT_BUDGET as u32,
            max_request_id_bytes: super::wire::MAX_REQUEST_ID_BYTES as u32,
            max_summary_bytes: super::wire::MAX_SUMMARY_BYTES as u32,
            max_receipt_bytes: super::wire::MAX_RECEIPT_BYTES as u32,
            max_error_details_bytes: super::wire::MAX_ERROR_DETAILS_BYTES as u32,
            max_ack_bytes: super::wire::MAX_ACK_BYTES as u32,
            max_warnings: super::wire::MAX_WARNINGS as u32,
            capabilities_profiles: 32,
            capabilities_models: 64,
            capabilities_efforts: 8,
            capabilities_blockers: 16,
        }
    }
}

/// What is in use now, as the supervisor counts it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Processes up, plus launches admitted and not yet holding one.
    pub live_processes: u32,
    pub waits_app: u32,
    pub waits_principal: u32,
    pub connections: u32,
    pub preauth_connections: u32,
}

fn capacity(limit: &str) -> ToolError {
    ToolError::new(
        ErrorCode::CapacityReached,
        format!("delegation limit reached: {limit}"),
    )
    .with_detail("limit", limit)
}

/// One more open wait.
pub fn admit_wait(l: &Limits, u: &Usage) -> Result<(), ToolError> {
    if u.waits_app >= l.waits_app {
        return Err(capacity("waits_app"));
    }
    if u.waits_principal >= l.waits_principal {
        return Err(capacity("waits_principal"));
    }
    Ok(())
}

/// One more (unauthenticated) connection; `false` closes it at once.
pub fn admit_connection(l: &Limits, u: &Usage) -> bool {
    u.connections < l.ipc_connections && u.preauth_connections < l.ipc_preauth
}

/// A read or wait page's `(max_events, max_bytes)`: defaults when omitted, `invalid_argument`
/// out of range.
pub fn clamp_page(
    l: &Limits,
    max_events: Option<u32>,
    max_bytes: Option<u32>,
) -> Result<(u32, u32), ToolError> {
    let events = max_events.unwrap_or(l.page_events_default);
    if events < 1 || events > l.page_events_max {
        return Err(ToolError::invalid("max_events", "out_of_range"));
    }
    let bytes = max_bytes.unwrap_or(l.page_bytes_default);
    if bytes < l.page_bytes_min || bytes > l.page_bytes_max {
        return Err(ToolError::invalid("max_bytes", "out_of_range"));
    }
    Ok((events, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delegation::ipc::{RECONNECT_DEADLINE_MS, WELCOME_DEADLINE_MS};

    #[test]
    fn deadlines_are_the_contract_values_and_separate() {
        let l = Limits::default();
        assert_eq!(l.welcome_deadline_ms, 2_000);
        assert_eq!(l.reconnect_deadline_ms, 2_000);
        assert_eq!(WELCOME_DEADLINE_MS, 2_000);
        assert_eq!(RECONNECT_DEADLINE_MS, 2_000);
        // Two constants, each its own deadline: the reconnect counts from the detected loss.
        let mut changed = l;
        changed.reconnect_deadline_ms = 3_000;
        assert_ne!(changed.welcome_deadline_ms, changed.reconnect_deadline_ms);
        assert_eq!(l.hello_deadline_ms, 5_000);
        assert_eq!(l.agy_hello_window_ms, 30_000);
        assert_eq!(l.observed_calls, 256);
        assert_eq!(l.l2_scan_depth, 8);
        assert_eq!(l.l2_scan_entries, 4096);
        assert_eq!(l.output_budget, 786_432);
    }
}
