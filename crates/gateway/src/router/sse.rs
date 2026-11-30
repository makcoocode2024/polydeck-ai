//! Server-sent event framing and stream relays.
//!
//! Block splitting, event parsing, and the two passthrough streams: one verbatim,
//! one that runs Anthropic events through `MessagesStreamRepair`. Kept together
//! because they all deal in raw SSE bytes rather than in request semantics.

use axum::{
    body::Body,
    http::{header, Response, StatusCode},
};
use bytes::Bytes;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use polydeck_core::messages_stream::{Emit, MessagesStreamRepair};
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, convert::Infallible};
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, warn};

use super::SSE_STREAM_IDLE_TIMEOUT;

/// Split off the first complete SSE block in `buf`, returning its bytes.
///
/// A block ends at the first blank line. Both `\n\n` and `\r\n\r\n` terminate
/// one, so whichever *ends* earlier wins — testing `\n\n` first would split a
/// CRLF block through its own middle.
pub(super) fn take_sse_block(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|i| i + 2);
    let crlf = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
    let end = match (lf, crlf) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    Some(buf.drain(..end).collect())
}

/// Read the `event:` name and `data:` payload out of one raw SSE block.
///
/// The event name is optional in SSE; Anthropic also carries a `type` in the
/// payload, so fall back to that when the field is absent.
pub(super) fn parse_sse_block(block: &[u8]) -> Option<(String, Value)> {
    let text = std::str::from_utf8(block).ok()?;
    let mut name: Option<&str> = None;
    let mut data = String::new();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("event:") {
            name = Some(v.trim());
        } else if let Some(v) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(v.trim_start());
        }
    }
    let parsed: Value = serde_json::from_str(&data).ok()?;
    let resolved = name
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .or_else(|| {
            parsed
                .get("type")
                .and_then(Value::as_str)
                .map(str::to_string)
        })?;
    Some((resolved, parsed))
}

/// Feed one raw SSE block through the repair, returning the bytes to write.
///
/// The original block is always forwarded verbatim, so a conforming upstream —
/// and any block that does not parse — reaches the client byte-for-byte.
pub(super) fn repair_sse_block(repair: &mut MessagesStreamRepair, block: Vec<u8>) -> Vec<Vec<u8>> {
    let Some((name, data)) = parse_sse_block(&block) else {
        // Distinguishes "the upstream omitted an event" from "this gateway split a
        // block through its middle". Both end as an unopened index at the client,
        // but only the second is ours to fix, so the raw bytes have to be visible.
        warn!(
            "unparseable SSE block, {} bytes: {:?}",
            block.len(),
            String::from_utf8_lossy(&block[..block.len().min(200)])
        );
        return vec![block];
    };
    match repair.observe(&name, &data) {
        Emit::Passthrough => vec![block],
        Emit::InsertBefore(inserts) => {
            let mut out: Vec<Vec<u8>> = inserts.into_iter().map(String::into_bytes).collect();
            out.push(block);
            out
        }
    }
}

/// Assemble a native Messages reply for a synchronous caller whose upstream
/// request was forced to stream. Some compatible endpoints still return JSON.
pub(super) async fn buffer_messages_response(response: reqwest::Response) -> Result<Value, String> {
    let is_sse = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"));
    if !is_sse {
        let message: Value = response
            .json()
            .await
            .map_err(|error| format!("Invalid upstream Messages response: {error}"))?;
        return if message.get("content").is_some_and(Value::is_array) {
            Ok(message)
        } else {
            Err("Upstream JSON response is missing Messages content".into())
        };
    }

    let mut events = response.bytes_stream().eventsource();
    let mut message = None;
    let mut blocks = BTreeMap::<u64, BufferedContentBlock>::new();
    while let Some(event) = events.next().await {
        let event =
            event.map_err(|error| format!("Failed to read upstream Messages stream: {error}"))?;
        let mut data: Value = serde_json::from_str(&event.data)
            .map_err(|error| format!("Invalid Messages stream event: {error}"))?;
        let kind = if event.event == "message" {
            data.get("type").and_then(Value::as_str).unwrap_or_default()
        } else {
            &event.event
        };
        match kind {
            "message_start" => {
                message = Some(
                    data.get_mut("message")
                        .and_then(Value::as_object_mut)
                        .map(std::mem::take)
                        .ok_or("Messages stream has an invalid message_start")?,
                );
            }
            "content_block_start" => {
                let index = data["index"]
                    .as_u64()
                    .ok_or("Messages stream block is missing its index")?;
                let fields = data
                    .get_mut("content_block")
                    .and_then(Value::as_object_mut)
                    .map(std::mem::take)
                    .ok_or("Messages stream has an invalid content_block_start")?;
                blocks.insert(
                    index,
                    BufferedContentBlock {
                        fields,
                        partial_json: String::new(),
                    },
                );
            }
            "content_block_delta" => {
                let index = data["index"]
                    .as_u64()
                    .ok_or("Messages stream block is missing its index")?;
                let block = blocks
                    .get_mut(&index)
                    .ok_or("Messages stream sent a delta before its content block")?;
                let delta = data
                    .get_mut("delta")
                    .ok_or("Messages content block delta is missing")?;
                block.apply_delta(delta)?;
            }
            "message_delta" => {
                let message = message
                    .as_mut()
                    .ok_or("Messages stream sent a delta before message_start")?;
                if let Some(delta) = data.get_mut("delta").and_then(Value::as_object_mut) {
                    message.extend(std::mem::take(delta));
                }
                if let Some(usage) = data.get_mut("usage").and_then(Value::as_object_mut) {
                    let target = message.entry("usage").or_insert(Value::Null);
                    if target.is_null() {
                        *target = json!({});
                    }
                    let target = target
                        .as_object_mut()
                        .ok_or("Messages stream usage is not an object")?;
                    target.extend(
                        std::mem::take(usage)
                            .into_iter()
                            .filter(|(_, count)| !count.is_null()),
                    );
                }
            }
            "message_stop" => {
                let mut message = message.ok_or("Messages stream is missing message_start")?;
                if !blocks.is_empty() {
                    let content = blocks
                        .into_values()
                        .map(BufferedContentBlock::finish)
                        .collect::<Result<Vec<_>, _>>()?;
                    message.insert("content".into(), Value::Array(content));
                }
                let has_tool_use = message
                    .get("content")
                    .and_then(Value::as_array)
                    .ok_or("Messages stream is missing message content")?
                    .iter()
                    .any(|block| block["type"] == "tool_use");
                if message.get("stop_reason").is_none_or(Value::is_null) {
                    let reason = if has_tool_use { "tool_use" } else { "end_turn" };
                    message.insert("stop_reason".into(), Value::String(reason.into()));
                }
                return Ok(Value::Object(message));
            }
            "error" => {
                return Err(data
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Upstream Messages stream returned an error")
                    .to_string());
            }
            _ => {}
        }
    }
    Err("Messages stream ended before message_stop".into())
}

struct BufferedContentBlock {
    fields: Map<String, Value>,
    partial_json: String,
}

impl BufferedContentBlock {
    fn apply_delta(&mut self, delta: &mut Value) -> Result<(), String> {
        let field = match delta["type"].as_str().unwrap_or_default() {
            "text_delta" => "text",
            "thinking_delta" => "thinking",
            "signature_delta" => "signature",
            "input_json_delta" => {
                let fragment = delta["partial_json"]
                    .as_str()
                    .ok_or("Invalid Messages input_json_delta")?;
                self.partial_json.push_str(fragment);
                return Ok(());
            }
            "citations_delta" => {
                let citation = delta
                    .get_mut("citation")
                    .filter(|value| value.is_object())
                    .ok_or("Invalid Messages citations_delta")?
                    .take();
                let citations = self.fields.entry("citations").or_insert(Value::Null);
                if citations.is_null() {
                    *citations = Value::Array(Vec::new());
                }
                citations
                    .as_array_mut()
                    .ok_or("Messages block citations are not an array")?
                    .push(citation);
                return Ok(());
            }
            kind => return Err(format!("Unsupported Messages content block delta: {kind}")),
        };
        let fragment = delta[field]
            .as_str()
            .ok_or("Invalid Messages content block text delta")?;
        let target = self
            .fields
            .entry(field)
            .or_insert_with(|| Value::String(String::new()));
        let Value::String(text) = target else {
            return Err(format!("Messages block {field} is not a string"));
        };
        text.push_str(fragment);
        Ok(())
    }

    fn finish(mut self) -> Result<Value, String> {
        if !self.partial_json.is_empty() {
            let input = serde_json::from_str::<Map<String, Value>>(&self.partial_json)
                .map_err(|error| format!("Invalid streamed tool input JSON: {error}"))?;
            self.fields.insert("input".into(), Value::Object(input));
        }
        Ok(Value::Object(self.fields))
    }
}

/// Stream `/v1/messages` while supplying the `message_delta` Agnes omits.
///
/// Same passthrough as [`passthrough_raw_stream`], except the bytes are split on
/// SSE boundaries so [`MessagesStreamRepair`] can see the events. Without the
/// synthesised `message_delta` the client has no `stop_reason` and fails the turn
/// with `API Error: Content block not found`.
pub(super) fn passthrough_messages_stream(upstream_response: reqwest::Response) -> Response<Body> {
    let status = StatusCode::from_u16(upstream_response.status().as_u16())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = upstream_response
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(100);
    tokio::spawn(async move {
        let mut byte_stream = upstream_response.bytes_stream();
        let mut repair = MessagesStreamRepair::new();
        let mut buf: Vec<u8> = Vec::new();
        loop {
            let next_item = tokio::time::timeout(SSE_STREAM_IDLE_TIMEOUT, byte_stream.next()).await;
            match next_item {
                Ok(Some(Ok(bytes))) => {
                    buf.extend_from_slice(&bytes);
                    while let Some(block) = take_sse_block(&mut buf) {
                        for out in repair_sse_block(&mut repair, block) {
                            if tx.send(Ok(Bytes::from(out))).await.is_err() {
                                // The client hung up mid-stream. That is what a
                                // client-side turn failure looks like from here, so
                                // the index state at that moment is the evidence.
                                warn!(
                                    "client disconnected mid-stream; orphans {:?}; opened {:?}; blocks {:?}",
                                    repair.orphan_indices(),
                                    repair.open_indices(),
                                    repair.block_types()
                                );
                                return;
                            }
                        }
                    }
                }
                // Both of these used to emit a bare `data: {"error":...}` frame,
                // which is not an Anthropic event at all — the client cannot parse
                // it, and the turn ended with no `message_stop` either way. Falling
                // through to finish_truncated below closes the turn instead, so the
                // text that did arrive survives.
                Ok(Some(Err(e))) => {
                    warn!("Upstream messages stream read error: {e}");
                    break;
                }
                Ok(None) => break,
                Err(_elapsed) => {
                    warn!("Upstream messages stream idle timeout (300s without data)");
                    break;
                }
            }
        }
        // A final block without its blank line still has to reach the client.
        if !buf.is_empty() {
            for out in repair_sse_block(&mut repair, std::mem::take(&mut buf)) {
                if tx.send(Ok(Bytes::from(out))).await.is_err() {
                    return;
                }
            }
        }
        for out in repair.finish_truncated() {
            if tx.send(Ok(Bytes::from(out))).await.is_err() {
                return;
            }
        }
        if repair.truncated() {
            warn!(
                "Messages stream ended with no message_stop; closed the turn, \
                 open blocks {:?}",
                repair.open_indices()
            );
        }
        if repair.repaired() {
            debug!("Supplied a message_delta the upstream omitted");
        }
        // An orphan index is the client's `Content block not found` condition, seen
        // from this side. Logged at warn because the client fails the whole turn.
        if !repair.orphan_indices().is_empty() {
            warn!(
                "orphan content_block indices {:?}; opened {:?}; blocks {:?}",
                repair.orphan_indices(),
                repair.open_indices(),
                repair.block_types()
            );
        } else {
            debug!(
                "content_block indices paired; opened {:?}",
                repair.open_indices()
            );
        }
    });
    Response::builder()
        .status(status)
        .header(
            header::CONTENT_TYPE,
            content_type.unwrap_or(header::HeaderValue::from_static("text/event-stream")),
        )
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap()
}
