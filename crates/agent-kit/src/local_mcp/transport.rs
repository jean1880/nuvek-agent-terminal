use crate::mcp_transport::{bounded_ids, bounded_wire_ids, write_value, FrameReader};
use rmcp::service::{RoleClient, RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::Transport;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    future::Future,
    io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncWrite};

pub(super) const MAX_FRAME: usize = 1024 * 1024;
/// Server requests (each answered with an error) allowed between two responses.
const MAX_SERVER_REQUESTS: usize = 128;
/// Notifications read between two responses before the rest count as dropped. None is ever
/// kept (only `tools/list_changed` marks discovery stale), so a chatty server costs no memory.
const MAX_NOTIFICATIONS: usize = 128;
/// The notification rate past which the connection fails: more than 2,000 frames, or 8 MiB
/// of them, within one fixed 10 s window (so at most twice that across a window boundary).
/// A server streaming them without pause would otherwise keep this runtime's reader busy,
/// idle or not; a server that logs now and then, for hours, never comes near it.
const NOTIFICATION_RATE_FRAMES: usize = 2_000;
const NOTIFICATION_RATE_BYTES: usize = 8 * 1024 * 1024;
const NOTIFICATION_WINDOW: Duration = Duration::from_secs(10);

/// The time source of the notification rate; tests supply their own.
type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Notifications read in the current rate window.
struct RateWindow {
    clock: Clock,
    start: Option<Instant>,
    frames: usize,
    bytes: usize,
}
impl RateWindow {
    /// Counts one notification; false once the rate is passed.
    fn admit(&mut self, bytes: usize) -> bool {
        let now = (self.clock)();
        if self
            .start
            .is_none_or(|start| now.saturating_duration_since(start) >= NOTIFICATION_WINDOW)
        {
            self.start = Some(now);
            self.frames = 0;
            self.bytes = 0;
        }
        self.frames += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        self.frames <= NOTIFICATION_RATE_FRAMES && self.bytes <= NOTIFICATION_RATE_BYTES
    }
}

pub(super) struct ClientTransport<R, W> {
    reader: FrameReader<R>,
    writer: Arc<tokio::sync::Mutex<Option<W>>>,
    pending: Arc<Mutex<BTreeSet<String>>>,
    pub stale: Arc<std::sync::atomic::AtomicBool>,
    pub closed: Arc<std::sync::atomic::AtomicBool>,
    pub failure: Arc<Mutex<Option<&'static str>>>,
    pub received_bytes: Arc<std::sync::atomic::AtomicUsize>,
    /// Notifications past [`MAX_NOTIFICATIONS`] in one wait for a response.
    dropped: usize,
    rate: RateWindow,
    ended: bool,
    /// Told when a request could not be written, which ends a wait for its response.
    broken: Arc<tokio::sync::Notify>,
}

impl<R: AsyncRead, W: AsyncWrite> ClientTransport<R, W> {
    pub fn new(reader: R, writer: W) -> Self {
        Self::with_clock(reader, writer, Arc::new(Instant::now))
    }
    fn with_clock(reader: R, writer: W, clock: Clock) -> Self {
        Self {
            rate: RateWindow {
                clock,
                start: None,
                frames: 0,
                bytes: 0,
            },
            reader: FrameReader::new(reader, MAX_FRAME),
            writer: Arc::new(tokio::sync::Mutex::new(Some(writer))),
            pending: Default::default(),
            stale: Default::default(),
            closed: Default::default(),
            failure: Default::default(),
            received_bytes: Default::default(),
            dropped: 0,
            ended: false,
            broken: Default::default(),
        }
    }
    fn fail(&mut self, why: &'static str) {
        self.ended = true;
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        if let Ok(mut failure) = self.failure.lock() {
            *failure = Some(why);
        }
    }
}

impl<R, W> Transport<RoleClient> for ClientTransport<R, W>
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
{
    type Error = io::Error;
    fn send(
        &mut self,
        message: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        let writer = self.writer.clone();
        let pending = self.pending.clone();
        let broken = self.broken.clone();
        async move {
            let value = serde_json::to_value(message)
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
            if let Some(id) = value.get("id") {
                let id = id.to_string();
                let mut pending = pending
                    .lock()
                    .map_err(|_| io::Error::from(io::ErrorKind::Other))?;
                if pending.len() >= 4 || !pending.insert(id) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
            let written = write_value(&writer, value, MAX_FRAME, Duration::from_secs(5)).await;
            if written.is_err() && writer.lock().await.is_none() {
                broken.notify_one();
            }
            written
        }
    }
    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        if self.ended {
            return None;
        }
        let mut requests = 0usize;
        let mut notifications = 0usize;
        loop {
            let next = tokio::select! {
                next = self.reader.next_frame() => next,
                () = self.broken.notified() => {
                    self.fail("MCP request could not be written.");
                    return None;
                }
            };
            let line = match next {
                Ok(Some(line)) => line,
                Ok(None) => {
                    self.fail("MCP server closed its output.");
                    return None;
                }
                Err(_) => {
                    self.fail("MCP server sent an oversized, partial or unreadable frame.");
                    return None;
                }
            };
            self.received_bytes
                .fetch_add(line.len(), std::sync::atomic::Ordering::Relaxed);
            if !bounded_wire_ids(&line) {
                self.fail("MCP server sent an oversized wire ID.");
                return None;
            }
            let value: Value = match serde_json::from_slice(&line) {
                Ok(value) if bounded_ids(&value) => value,
                _ => {
                    self.fail("MCP server sent invalid JSON or an oversized ID.");
                    return None;
                }
            };
            // Reverse requests are unsupported, including during discovery. Answer here so
            // SDK startup cannot ignore them or log their potentially sensitive contents.
            if value.get("method").is_some() {
                if let Some(id) = value.get("id") {
                    if !id.is_string() && id.as_i64().is_none() {
                        self.fail("Invalid MCP request ID.");
                        return None;
                    }
                    // Each request costs a written answer: a server that keeps asking fails.
                    requests += 1;
                    if requests > MAX_SERVER_REQUESTS {
                        self.fail("MCP server exceeded the server request limit.");
                        return None;
                    }
                    if write_value(&self.writer, json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Client requests are unsupported"}}), MAX_FRAME, Duration::from_secs(5)).await.is_err() { self.fail("MCP reverse response could not be written."); return None; }
                } else {
                    notifications += 1;
                    if !self.rate.admit(line.len()) {
                        self.fail("MCP server exceeded the notification rate limit.");
                        return None;
                    }
                    if value.get("method").and_then(Value::as_str)
                        == Some("notifications/tools/list_changed")
                    {
                        self.stale.store(true, std::sync::atomic::Ordering::Release);
                    } else if notifications > MAX_NOTIFICATIONS {
                        // Progress and log messages are never kept; past the limit they are
                        // counted as dropped unless their rate ends the connection.
                        self.dropped = self.dropped.saturating_add(1);
                    }
                }
                tokio::task::yield_now().await;
                continue;
            }
            let correlated = self.pending.lock().is_ok_and(|mut pending| {
                if let Some(id) = value.get("id").filter(|id| !id.is_null()) {
                    pending.remove(&id.to_string())
                        || id
                            .as_str()
                            .and_then(|id| id.parse::<i64>().ok())
                            .is_some_and(|id| pending.remove(&id.to_string()))
                } else if value.get("error").is_some() && pending.len() == 1 {
                    // The SDK accepts an id-less protocol error when there is exactly one
                    // possible request; never guess when startup fallback left two IDs.
                    pending.pop_first();
                    true
                } else {
                    false
                }
            });
            if !correlated {
                self.fail("MCP server returned an uncorrelated response.");
                return None;
            }
            match serde_json::from_value(value) {
                Ok(message) => return Some(message),
                Err(_) => {
                    self.fail("MCP server returned an invalid response.");
                    return None;
                }
            }
        }
    }
    async fn close(&mut self) -> io::Result<()> {
        self.ended = true;
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        self.writer.lock().await.take();
        Ok(())
    }
}

impl<R, W> Drop for ClientTransport<R, W> {
    fn drop(&mut self) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        if self.dropped > 0 {
            // A count only: notification contents never reach a log.
            eprintln!(
                "agent-terminal: an MCP server sent {} notifications past the limit of {MAX_NOTIFICATIONS} between responses; they were dropped.",
                self.dropped
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bad_responses_are_terminal_and_never_echo_peer_text() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                for input in [
                    "not-json-secret-canary\n",
                    "{\"jsonrpc\":\"2.0\",\"id\":999,\"result\":{}}\n",
                    "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}",
                ] {
                    let (writer, _peer) = tokio::io::duplex(4096);
                    let mut transport = ClientTransport::new(input.as_bytes(), writer);
                    assert!(transport.receive().await.is_none());
                    assert!(transport.receive().await.is_none());
                    assert!(!transport
                        .failure
                        .lock()
                        .unwrap()
                        .unwrap()
                        .contains("secret-canary"));
                }
            });
    }

    #[test]
    fn chatty_notifications_are_dropped_and_only_server_requests_are_bounded() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let notification =
                    "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n";
                let response = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n";
                let input = format!("{}{response}", notification.repeat(1000));
                let (writer, _peer) = tokio::io::duplex(4096);
                let mut transport = ClientTransport::new(input.as_bytes(), writer);
                let request =
                    serde_json::from_value(json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
                        .unwrap();
                transport.send(request).await.unwrap();
                assert!(transport.receive().await.is_some());
                assert_eq!(transport.dropped, 1000 - MAX_NOTIFICATIONS);
                assert!(transport.failure.lock().unwrap().is_none());

                let ask =
                    "{\"jsonrpc\":\"2.0\",\"id\":\"r\",\"method\":\"sampling/createMessage\"}\n";
                let input = format!("{}{response}", ask.repeat(MAX_SERVER_REQUESTS + 1));
                let (writer, _peer) = tokio::io::duplex(1024 * 1024);
                let mut transport = ClientTransport::new(input.as_bytes(), writer);
                assert!(transport.receive().await.is_none());
                assert!(transport.failure.lock().unwrap().is_some());
            });
    }

    /// A clock that moves on by `step` each time it is read: one read per notification.
    fn stepping(step: Duration) -> Clock {
        let now = Arc::new(Mutex::new(Instant::now()));
        Arc::new(move || {
            let mut now = now.lock().unwrap();
            *now += step;
            *now
        })
    }

    #[test]
    fn a_slow_trickle_of_notifications_survives_and_a_burst_ends_the_connection() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let notification =
                    "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{}}\n";
                let response = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n";
                let padded = format!(
                    "{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{{\"data\":\"{}\"}}}}\n",
                    "x".repeat(512 * 1024)
                );
                let run = |input: String, step: Duration| async move {
                    let (writer, _peer) = tokio::io::duplex(4096);
                    let mut transport =
                        ClientTransport::with_clock(input.as_bytes(), writer, stepping(step));
                    let request =
                        serde_json::from_value(json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
                            .unwrap();
                    transport.send(request).await.unwrap();
                    let answered = transport.receive().await.is_some();
                    let failure = *transport.failure.lock().unwrap();
                    (answered, failure)
                };
                // One log line every 2 s for almost seven idle hours, then the response.
                let (answered, failure) = run(
                    format!("{}{response}", notification.repeat(12_000)),
                    Duration::from_secs(2),
                )
                .await;
                assert!(answered && failure.is_none());
                // As fast as the window allows, but no faster, also survives.
                let (answered, _) = run(
                    format!("{}{response}", notification.repeat(NOTIFICATION_RATE_FRAMES)),
                    Duration::ZERO,
                )
                .await;
                assert!(answered);
                // A burst past the rate ends it, by count or by bytes.
                for input in [
                    format!(
                        "{}{response}",
                        notification.repeat(NOTIFICATION_RATE_FRAMES + 1)
                    ),
                    format!(
                        "{}{response}",
                        padded.repeat(NOTIFICATION_RATE_BYTES / (512 * 1024) + 1)
                    ),
                ] {
                    let (answered, failure) = run(input, Duration::from_millis(1)).await;
                    assert!(!answered);
                    assert!(failure.is_some_and(|why| why.contains("notification rate")));
                }
            });
    }

    #[test]
    fn numeric_string_and_unambiguous_idless_errors_match_sdk_startup_rules() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            for response in [
                "{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"result\":{}}\n",
                "{\"jsonrpc\":\"2.0\",\"error\":{\"code\":-32601,\"message\":\"unsupported\"}}\n",
            ] {
                let (writer, _peer) = tokio::io::duplex(4096);
                let mut transport = ClientTransport::new(response.as_bytes(),writer);
                let request = serde_json::from_value(json!({"jsonrpc":"2.0","id":1,"method":"ping"})).unwrap();
                transport.send(request).await.unwrap();
                assert!(transport.receive().await.is_some());
                assert!(transport.pending.lock().unwrap().is_empty());
            }
        });
    }
}
