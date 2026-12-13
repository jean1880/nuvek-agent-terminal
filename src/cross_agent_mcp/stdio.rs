//! Bounded newline framing before rmcp sees a message. The SDK's default stdio transport
//! reads an unbounded line and can echo an unbounded request id, so neither is used here.
use agent_kit::mcp_transport::FrameReader;
pub(super) use agent_kit::mcp_transport::{bounded_ids, bounded_wire_ids};
use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use agent_core::delegation::ipc::MAX_FRAME;
use rmcp::service::{RoleServer, RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::Transport;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex;

type Cancel = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct ActiveRequest {
    callback: Option<Cancel>,
    cancelled: bool,
}

/// rmcp's 2026 lifecycle only interprets cancellation for subscriptions. Delegation waits
/// still need cancellation, so the transport also signals the exact active request's token.
#[derive(Clone, Default)]
pub(super) struct CancellationRegistry(
    Arc<std::sync::Mutex<std::collections::BTreeMap<String, ActiveRequest>>>,
);

impl CancellationRegistry {
    pub(super) fn register(
        &self,
        id: String,
        cancel: impl Fn() + Send + Sync + 'static,
    ) -> Registration {
        let cancel: Cancel = Arc::new(cancel);
        let already_cancelled = self
            .0
            .lock()
            .ok()
            .map(|mut active| {
                let entry = active.entry(id.clone()).or_default();
                entry.callback = Some(cancel.clone());
                entry.cancelled
            })
            .unwrap_or(true);
        if already_cancelled {
            cancel();
        }
        Registration {
            id,
            registry: self.clone(),
            callback: cancel,
        }
    }

    fn incoming(&self, id: String) {
        if let Ok(mut active) = self.0.lock() {
            active.insert(id, ActiveRequest::default());
        }
    }

    fn cancel(&self, id: &str) {
        let callback = self.0.lock().ok().and_then(|mut active| {
            let entry = active.get_mut(id)?;
            entry.cancelled = true;
            entry.callback.clone()
        });
        if let Some(cancel) = callback {
            cancel();
        }
    }

    fn completed(&self, id: &str) {
        if let Ok(mut active) = self.0.lock() {
            active.remove(id);
        }
    }

    #[cfg(test)]
    pub(super) fn active_count(&self) -> usize {
        self.0.lock().expect("registry lock").len()
    }
}

pub(super) struct Registration {
    id: String,
    registry: CancellationRegistry,
    callback: Cancel,
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Ok(mut active) = self.registry.0.lock() {
            // A response may finish before its handler's guard drops. Never remove a
            // subsequently reused id's new cancellation entry.
            if active
                .get(&self.id)
                .and_then(|entry| entry.callback.as_ref())
                .is_some_and(|callback| Arc::ptr_eq(callback, &self.callback))
            {
                active.remove(&self.id);
            }
        }
    }
}

/// Also bounds SDK handler tasks while the eager hello is pending. Four calls reach IPC;
/// lifecycle and discovery requests share this modest bridge-only ceiling.
const MAX_PENDING: usize = 16;

pub(super) type BoundedStdio = BoundedTransport<tokio::io::Stdin, tokio::io::Stdout>;

impl BoundedStdio {
    pub(super) fn new(cancellations: CancellationRegistry) -> Self {
        Self::with_io(tokio::io::stdin(), tokio::io::stdout()).with_cancellations(cancellations)
    }
}

pub(super) struct BoundedTransport<R, W> {
    reader: FrameReader<R>,
    writer: Arc<Mutex<Option<W>>>,
    pending: Arc<std::sync::Mutex<BTreeSet<String>>>,
    cancellations: CancellationRegistry,
    ended: bool,
    /// Told when a reply could not be written, which ends a wait for the next request.
    broken: Arc<tokio::sync::Notify>,
}

impl<R: AsyncRead, W: AsyncWrite> BoundedTransport<R, W> {
    pub(super) fn with_io(reader: R, writer: W) -> Self {
        Self {
            reader: FrameReader::new(reader, MAX_FRAME),
            writer: Arc::new(Mutex::new(Some(writer))),
            pending: Arc::default(),
            cancellations: CancellationRegistry::default(),
            ended: false,
            broken: Arc::default(),
        }
    }

    pub(super) fn with_cancellations(mut self, registry: CancellationRegistry) -> Self {
        self.cancellations = registry;
        self
    }
}

impl<R, W: AsyncWrite + Unpin> BoundedTransport<R, W> {
    /// Writes a reply the transport answers by itself. A reply that cannot be written means the
    /// transport is dead: it is marked ended and `None` is returned.
    async fn reply_or_end(&mut self, value: Value) -> Option<()> {
        if agent_kit::mcp_transport::write_value(
            &self.writer,
            value,
            MAX_FRAME,
            Duration::from_secs(5),
        )
        .await
        .is_err()
        {
            self.ended = true;
            return None;
        }
        Some(())
    }
}

fn rpc_error(code: i32, message: &str, id: Value) -> Value {
    json!({"jsonrpc":"2.0", "id": id, "error":{"code":code,"message":message}})
}

impl<R, W> Transport<RoleServer> for BoundedTransport<R, W>
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
{
    type Error = io::Error;

    fn send(
        &mut self,
        message: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        let writer = self.writer.clone();
        let pending = self.pending.clone();
        let cancellations = self.cancellations.clone();
        let broken = self.broken.clone();
        async move {
            let value = serde_json::to_value(message)
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
            if let Some(id) = value
                .get("id")
                .filter(|_| value.get("result").is_some() || value.get("error").is_some())
                .and_then(|id| serde_json::to_string(id).ok())
            {
                if let Ok(mut pending) = pending.lock() {
                    pending.remove(&id);
                    // SDK lifecycle/metadata validation can reject a tools/call before
                    // call_tool creates its Registration guard. Replies own cleanup too.
                    cancellations.completed(&id);
                }
            }
            let written = agent_kit::mcp_transport::write_value(
                &writer,
                value,
                MAX_FRAME,
                Duration::from_secs(5),
            )
            .await;
            if written.is_err() && writer.lock().await.is_none() {
                broken.notify_one();
            }
            written
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        if self.ended {
            return None;
        }
        loop {
            let next = tokio::select! {
                next = self.reader.next_frame() => next,
                () = self.broken.notified() => Ok(None),
            };
            let Ok(Some(line)) = next else {
                self.ended = true;
                return None;
            };
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            if !bounded_wire_ids(&line) {
                self.reply_or_end(rpc_error(
                    -32600,
                    "request id exceeds 256 encoded bytes",
                    Value::Null,
                ))
                .await?;
                continue;
            }
            let value: Value = match serde_json::from_slice(&line) {
                Ok(value) => value,
                Err(_) => {
                    // Ignore malformed bytes, matching the SDK's stdio compatibility
                    // behaviour. No parser error can disclose input text.
                    continue;
                }
            };
            if !bounded_ids(&value) {
                self.reply_or_end(rpc_error(
                    -32600,
                    "request id exceeds 256 encoded bytes",
                    Value::Null,
                ))
                .await?;
                continue;
            }
            if value
                .get("id")
                .is_some_and(|id| !id.is_string() && id.as_i64().is_none())
            {
                self.reply_or_end(rpc_error(-32600, "invalid MCP request id", Value::Null))
                    .await?;
                continue;
            }
            if value.get("method").and_then(Value::as_str) == Some("notifications/cancelled") {
                if let Some(id) = value
                    .get("params")
                    .and_then(|params| params.get("requestId"))
                    .and_then(|id| serde_json::to_string(id).ok())
                {
                    self.cancellations.cancel(&id);
                    // Legacy SDK lifecycles may end cancelled requests without a reply.
                    if let Ok(mut pending) = self.pending.lock() {
                        pending.remove(&id);
                    }
                }
            }
            // A non-object `arguments` cannot reach rmcp's typed handler. Return the same
            // schema error here instead of misclassifying it as an unknown JSON-RPC method.
            if value.get("method").and_then(Value::as_str) == Some("tools/call") {
                if let Some(arguments) = value
                    .get("params")
                    .and_then(|params| params.get("arguments"))
                {
                    if !arguments.is_object() {
                        if value
                            .pointer("/params/name")
                            .and_then(Value::as_str)
                            .and_then(agent_core::delegation::ToolName::parse)
                            .is_none()
                        {
                            if let Some(id) = value.get("id") {
                                self.reply_or_end(rpc_error(
                                    -32602,
                                    "unknown delegation tool",
                                    id.clone(),
                                ))
                                .await?;
                            }
                            continue;
                        }
                        let result =
                            super::error_result(agent_core::delegation::ToolError::invalid(
                                "arguments",
                                "not_an_object",
                            ));
                        let Ok(mut result) = serde_json::to_value(result) else {
                            self.ended = true;
                            return None;
                        };
                        if value
                            .pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion")
                            .and_then(Value::as_str)
                            .is_some_and(|version| version >= "2026-07-28")
                        {
                            result["resultType"] = json!("complete");
                        }
                        if let Some(id) = value.get("id") {
                            self.reply_or_end(json!({"jsonrpc":"2.0", "id":id, "result":result}))
                                .await?;
                        }
                        continue;
                    }
                }
            }
            let id = value.get("id").cloned();
            let parsed = match serde_json::from_value(value.clone()) {
                Ok(parsed) => parsed,
                Err(_) => {
                    if let Some(id) = id {
                        let code = match value.get("method").and_then(Value::as_str) {
                            Some(
                                "tools/call" | "tools/list" | "initialize" | "server/discover"
                                | "ping",
                            ) => -32602,
                            Some(_) => -32601,
                            None => -32600,
                        };
                        self.reply_or_end(rpc_error(
                            code,
                            "unsupported or invalid MCP request",
                            id,
                        ))
                        .await?;
                    }
                    continue;
                }
            };
            if let Some(id) = id.filter(|_| value.get("method").is_some()) {
                let Ok(encoded) = serde_json::to_string(&id) else {
                    self.ended = true;
                    return None;
                };
                let admitted = {
                    let Ok(mut pending) = self.pending.lock() else {
                        // The pending set can no longer be trusted: stop taking requests.
                        self.ended = true;
                        return None;
                    };
                    if pending.len() >= MAX_PENDING || pending.contains(&encoded) {
                        false
                    } else {
                        pending.insert(encoded.clone());
                        true
                    }
                };
                if !admitted {
                    self.reply_or_end(rpc_error(
                        -32000,
                        "too many pending MCP requests or duplicate id",
                        id,
                    ))
                    .await?;
                    continue;
                }
                if value.get("method").and_then(Value::as_str) == Some("tools/call") {
                    self.cancellations.incoming(encoded);
                }
            }
            return Some(parsed);
        }
    }

    async fn close(&mut self) -> io::Result<()> {
        self.ended = true;
        self.writer.lock().await.take();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `input` to a transport whose reader has gone, and reports what two receives see.
    fn receive_twice_with_a_dead_peer(input: &str) -> (bool, bool) {
        tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .expect("runtime")
            .block_on(async {
                let (output, peer) = tokio::io::duplex(64);
                drop(peer);
                let mut transport = BoundedTransport::with_io(input.as_bytes(), output);
                let first = Transport::<RoleServer>::receive(&mut transport).await;
                let second = Transport::<RoleServer>::receive(&mut transport).await;
                (first.is_some(), second.is_some())
            })
    }

    #[test]
    fn a_reply_that_cannot_be_written_ends_the_transport_without_more_input() {
        tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .expect("runtime")
            .block_on(async {
                let (_still_open, input) = tokio::io::duplex(64);
                let (output, peer) = tokio::io::duplex(64);
                drop(peer);
                let mut transport = BoundedTransport::with_io(input, output);
                let reply =
                    serde_json::from_value(json!({"jsonrpc":"2.0","id":1,"result":{}})).unwrap();
                assert!(Transport::<RoleServer>::send(&mut transport, reply)
                    .await
                    .is_err());
                let next = tokio::time::timeout(
                    Duration::from_secs(5),
                    Transport::<RoleServer>::receive(&mut transport),
                )
                .await
                .expect("receive ends");
                assert!(next.is_none());
            });
    }

    #[test]
    fn a_poisoned_pending_set_ends_the_transport() {
        let (first, second) = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .expect("runtime")
            .block_on(async {
                let (output, _peer) = tokio::io::duplex(4096);
                let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\
                             {\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n";
                let mut transport = BoundedTransport::with_io(input.as_bytes(), output);
                let pending = transport.pending.clone();
                let _ = std::thread::spawn(move || {
                    let _held = pending.lock();
                    panic!("poison the pending set");
                })
                .join();
                let first = Transport::<RoleServer>::receive(&mut transport).await;
                // A notification needs no pending entry, so only an ended transport refuses it.
                let second = Transport::<RoleServer>::receive(&mut transport).await;
                (first.is_some(), second.is_some())
            });
        assert_eq!((first, second), (false, false));
    }

    #[test]
    fn a_reply_that_cannot_be_written_ends_the_transport() {
        let ping = "{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\"}\n";
        let replied_by_the_transport = [
            // An unknown tool with arguments that are not an object.
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"nope\",\"arguments\":3}}\n",
            // A known tool with arguments that are not an object.
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"cross_agent_list\",\"arguments\":3}}\n",
            // An id that is neither a string nor an integer.
            "{\"jsonrpc\":\"2.0\",\"id\":1.5,\"method\":\"ping\"}\n",
        ];
        for request in replied_by_the_transport {
            let input = format!("{request}{ping}");
            assert_eq!(
                receive_twice_with_a_dead_peer(&input),
                (false, false),
                "{request}"
            );
        }
    }
}
