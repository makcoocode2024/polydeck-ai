//! Offline wire coverage for the Claude Code Messages streaming policy.

use axum::{
    extract::State,
    http::{header, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json, Router,
};
use polydeck_gateway::{
    config::{GatewayConfig, UpstreamConfig},
    server::GatewayServer,
};
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinHandle};

const TOKEN: &str = "adk_claude_stream_test";
const CLAUDE_CLI: &str = "claude-cli/2.1.0 (external, cli)";
const CLAUDE_CODE: &str = "ClAuDe-CoDe/2.1.0 another-product/1.0";
const MAX_SYNC_TOKENS: u64 = 16_384;
const MESSAGES: &str = "/v1/messages";
const CHAT: &str = "/v1/chat/completions";
const COUNT_TOKENS: &str = "/v1/messages/count_tokens";

const NATIVE_SSE: &str = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_stub","type":"message","role":"assistant","model":"stub-model","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":11,"output_tokens":1,"cache_read_input_tokens":3}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Checking"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":" the weather"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"dGVzdA=="}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hel"}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"lo"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: content_block_start
data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_stub","name":"get_weather","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"city\":"}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"Paris\"}"}}

event: content_block_stop
data: {"type":"content_block_stop","index":2}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":7}}

event: message_stop
data: {"type":"message_stop"}

"#;

const CHAT_SSE: &str = r#"data: {"id":"chatcmpl_stub","object":"chat.completion.chunk","model":"stub-model","choices":[{"index":0,"delta":{"role":"assistant","content":"Hel"},"finish_reason":null}]}

data: {"choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":null}]}

data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: {"choices":[],"usage":{"prompt_tokens":13,"completion_tokens":8,"total_tokens":21}}

data: [DONE]

"#;

#[derive(Clone, Copy)]
enum Upstream {
    Native,
    Chat,
    DispatchFallback,
}

type Requests = Arc<Mutex<Vec<(String, Value)>>>;

async fn upstream_reply(
    State((upstream, requests)): State<(Upstream, Requests)>,
    uri: Uri,
    Json(body): Json<Value>,
) -> Response {
    let stream = body["stream"].as_bool().unwrap_or(false);
    requests.lock().unwrap().push((uri.path().to_owned(), body));
    match (uri.path(), stream) {
        (MESSAGES, _) if matches!(upstream, Upstream::DispatchFallback) => (
            StatusCode::FORBIDDEN,
            Json(json!({"error": {"message": "This group does not allow /v1/messages dispatch"}})),
        )
            .into_response(),
        (MESSAGES, true) => ([(header::CONTENT_TYPE, "text/event-stream")], NATIVE_SSE).into_response(),
        (CHAT, true) => ([(header::CONTENT_TYPE, "text/event-stream")], CHAT_SSE).into_response(),
        (MESSAGES, false) => Json(json!({
            "id": "msg_sync", "type": "message", "role": "assistant", "model": "stub-model",
            "content": [{"type": "text", "text": "sync reply"}], "stop_reason": "end_turn",
            "usage": {"input_tokens": 2, "output_tokens": 3}
        }))
        .into_response(),
        (CHAT, false) => Json(json!({
            "id": "chatcmpl_sync", "object": "chat.completion", "model": "stub-model",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "sync reply"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}
        }))
        .into_response(),
        (COUNT_TOKENS, _) => Json(json!({"input_tokens": 7})).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

struct GatewayFixture {
    _gateway: GatewayServer,
    upstream_task: JoinHandle<()>,
    client: reqwest::Client,
    base_url: String,
    requests: Requests,
}

impl GatewayFixture {
    async fn start(upstream: Upstream) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Requests::default();
        let stub = Router::new()
            .fallback(upstream_reply)
            .with_state((upstream, Arc::clone(&requests)));
        let upstream_task = tokio::spawn(async move {
            axum::serve(listener, stub).await.unwrap();
        });

        let mut config = GatewayConfig::single(
            UpstreamConfig {
                provider_id: None,
                base_url: upstream_url,
                api_key: "stub-key".into(),
                protocol: if matches!(upstream, Upstream::Chat) {
                    "openai".into()
                } else {
                    "anthropic".into()
                },
                local_token: TOKEN.into(),
                max_price_per_request: None,
                responses_mode: Default::default(),
                rate_limit: Default::default(),
                default_effort_level: None,
                thinking_support: Default::default(),
                claude_max_output_tokens: None,
                relay_chat_compat: Default::default(),
                accept_invalid_certs: false,
                models: vec![],
            },
            vec![],
        );
        config.timeout = Duration::from_secs(5);
        config.max_retries = 0;
        let mut gateway = GatewayServer::new(config);
        let addr = gateway.start().await.expect("gateway did not start");
        Self {
            _gateway: gateway,
            upstream_task,
            client: reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap(),
            base_url: format!("http://{addr}"),
            requests,
        }
    }

    fn request(
        &self,
        path: &str,
        ua: Option<&str>,
        stream: Option<bool>,
        max_tokens: u64,
    ) -> reqwest::RequestBuilder {
        let mut body = json!({
            "model": "stub-model",
            "max_tokens": max_tokens,
            "messages": [{"role": "user", "content": "hi"}]
        });
        if let Some(stream) = stream {
            body["stream"] = json!(stream);
        }
        let request = self
            .client
            .post(format!("{}{path}", self.base_url))
            .json(&body);
        match ua {
            Some(ua) => request.header(header::USER_AGENT, ua),
            None => request,
        }
    }

    async fn post(
        &self,
        path: &str,
        ua: Option<&str>,
        stream: Option<bool>,
        max_tokens: u64,
    ) -> reqwest::Response {
        self.request(path, ua, stream, max_tokens)
            .bearer_auth(TOKEN)
            .send()
            .await
            .expect("gateway did not answer")
    }

    fn take_requests(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl Drop for GatewayFixture {
    fn drop(&mut self) {
        self.upstream_task.abort();
    }
}

fn assert_content_type(response: &reqwest::Response, expected: &str) {
    let content_type = response.headers()[header::CONTENT_TYPE].to_str().unwrap();
    assert_eq!(content_type.split(';').next(), Some(expected));
}

async fn json_body(response: reqwest::Response, status: StatusCode) -> Value {
    assert_eq!(response.status(), status);
    assert_content_type(&response, "application/json");
    response.json().await.expect("gateway did not return JSON")
}

#[tokio::test]
async fn rejects_long_sync_claude_code_requests_without_forwarding() {
    let gateway = GatewayFixture::start(Upstream::Native).await;
    for (path, ua, stream) in [
        (MESSAGES, CLAUDE_CLI, Some(false)),
        ("/messages", CLAUDE_CODE, None),
    ] {
        let response = gateway
            .post(path, Some(ua), stream, MAX_SYNC_TOKENS + 1)
            .await;
        let error = json_body(response, StatusCode::BAD_REQUEST).await;
        assert_eq!(error["type"], "error");
        assert_eq!(error["error"]["type"], "invalid_request_error");
        let message = error["error"]["message"].as_str().unwrap();
        let compact = message.replace(
            |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '\u{0060}'),
            "",
        );
        assert!(
            compact.contains("stream:true") || compact.contains("stream=true"),
            "{message}"
        );
        assert!(
            gateway.take_requests().is_empty(),
            "{path} forwarded a rejected request"
        );
    }
}

#[tokio::test]
async fn assembles_native_stream_at_the_exact_sync_limit() {
    let gateway = GatewayFixture::start(Upstream::Native).await;
    let response = gateway
        .post(MESSAGES, Some(CLAUDE_CLI), Some(false), MAX_SYNC_TOKENS)
        .await;
    let message = json_body(response, StatusCode::OK).await;
    assert_eq!(message["type"], "message");
    assert_eq!(message["id"], "msg_stub");
    assert_eq!(message["stop_reason"], "tool_use");
    assert_eq!(
        message["content"],
        json!([
            {"type": "thinking", "thinking": "Checking the weather", "signature": "dGVzdA=="},
            {"type": "text", "text": "Hello"},
            {"type": "tool_use", "id": "toolu_stub", "name": "get_weather", "input": {"city": "Paris"}}
        ])
    );
    assert_eq!(
        message["usage"],
        json!({"input_tokens": 11, "output_tokens": 7, "cache_read_input_tokens": 3})
    );
    let seen = gateway.take_requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, MESSAGES);
    assert_eq!(seen[0].1["stream"].as_bool(), Some(true));
    assert_eq!(seen[0].1["max_tokens"], MAX_SYNC_TOKENS);
}

#[tokio::test]
async fn assembles_chat_bridge_stream_and_keeps_usage_on_dispatch_fallback() {
    let cases: [(Upstream, &[&str]); 2] = [
        (Upstream::Chat, &[CHAT]),
        (Upstream::DispatchFallback, &[MESSAGES, CHAT]),
    ];
    for (upstream, expected_paths) in cases {
        let gateway = GatewayFixture::start(upstream).await;
        let response = gateway
            .post("/messages", Some(CLAUDE_CODE), None, MAX_SYNC_TOKENS)
            .await;
        let message = json_body(response, StatusCode::OK).await;
        assert_eq!(message["type"], "message");
        assert_eq!(
            message["content"],
            json!([{"type": "text", "text": "Hello"}])
        );
        assert_eq!(message["stop_reason"], "end_turn");
        assert_eq!(message["usage"]["input_tokens"], 13);
        assert_eq!(message["usage"]["output_tokens"], 8);
        let seen = gateway.take_requests();
        let paths: Vec<_> = seen.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths.as_slice(), expected_paths);
        assert!(seen
            .iter()
            .all(|(_, body)| body["stream"].as_bool() == Some(true)));
        assert_eq!(
            seen.last().unwrap().1["stream_options"]["include_usage"],
            true
        );
    }
}

#[tokio::test]
async fn explicit_stream_above_the_sync_limit_still_returns_messages_sse() {
    for (upstream, expected_path) in [(Upstream::Native, MESSAGES), (Upstream::Chat, CHAT)] {
        let gateway = GatewayFixture::start(upstream).await;
        let response = gateway
            .post(MESSAGES, Some(CLAUDE_CLI), Some(true), MAX_SYNC_TOKENS + 1)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_content_type(&response, "text/event-stream");
        let sse = response.text().await.unwrap();
        for event in ["message_start", "content_block_delta", "message_stop"] {
            assert!(sse.contains(&format!("event: {event}\n")), "{sse}");
        }
        let seen = gateway.take_requests();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, expected_path);
        assert_eq!(seen[0].1["stream"].as_bool(), Some(true));
        assert_eq!(seen[0].1["max_tokens"], MAX_SYNC_TOKENS + 1);
    }
}

#[tokio::test]
async fn other_clients_can_keep_large_synchronous_requests() {
    for (upstream, expected_path) in [(Upstream::Native, MESSAGES), (Upstream::Chat, CHAT)] {
        let gateway = GatewayFixture::start(upstream).await;
        for (ua, stream) in [
            (Some("other-client/1.0 claude-cli/2.1.0"), Some(false)),
            (None, None),
        ] {
            let response = gateway
                .post(MESSAGES, ua, stream, MAX_SYNC_TOKENS + 1)
                .await;
            let message = json_body(response, StatusCode::OK).await;
            assert_eq!(message["content"][0]["text"], "sync reply");
            let seen = gateway.take_requests();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].0, expected_path);
            assert_eq!(seen[0].1["max_tokens"], MAX_SYNC_TOKENS + 1);
            let expected_stream = if matches!(upstream, Upstream::Chat) {
                Some(false)
            } else {
                stream
            };
            assert_eq!(
                seen[0].1.get("stream"),
                expected_stream.map(Value::Bool).as_ref()
            );
        }
    }
}

#[tokio::test]
async fn matching_user_agent_does_not_bypass_authentication() {
    let gateway = GatewayFixture::start(Upstream::Native).await;
    for (ua, token, max_tokens) in [
        (Some(CLAUDE_CLI), None, MAX_SYNC_TOKENS + 1),
        (Some(CLAUDE_CODE), Some("invalid-token"), MAX_SYNC_TOKENS),
        (None, None, MAX_SYNC_TOKENS + 1),
    ] {
        let request = gateway.request(MESSAGES, ua, Some(false), max_tokens);
        let request = match token {
            Some(token) => request.bearer_auth(token),
            None => request,
        };
        assert_eq!(
            request.send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert!(gateway.take_requests().is_empty());
}

#[tokio::test]
async fn claude_code_policy_is_limited_to_post_messages() {
    let gateway = GatewayFixture::start(Upstream::Native).await;
    let get = gateway
        .client
        .get(format!("{}{MESSAGES}", gateway.base_url))
        .header(header::USER_AGENT, CLAUDE_CLI)
        .bearer_auth(TOKEN)
        .json(&json!({"max_tokens": MAX_SYNC_TOKENS + 1, "stream": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(get.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(gateway.take_requests().is_empty());

    let response = gateway
        .post(
            COUNT_TOKENS,
            Some(CLAUDE_CLI),
            Some(false),
            MAX_SYNC_TOKENS + 1,
        )
        .await;
    assert_eq!(
        json_body(response, StatusCode::OK).await,
        json!({"input_tokens": 7})
    );
    let seen = gateway.take_requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, COUNT_TOKENS);
    assert_eq!(seen[0].1["stream"], false);
}
