//! Request routing and handlers

use crate::{
    client::{buffer_streamed_chat, Endpoint, UpstreamClient},
    config::ResponsesMode,
    failover::FailoverSlot,
    health::{health_check, HealthState},
    middleware::{logging_middleware, loopback_only_middleware, route_auth, SharedRouteTable},
    model_rewrite::ModelRewriter,
    replay::{classify, ReplayDecision},
};
use axum::{
    body::Body,
    http::{header, HeaderMap, Response, StatusCode},
    middleware,
    response::IntoResponse,
    routing::{get, post},
    Extension, Json, Router,
};
use bytes::Bytes;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use polydeck_core::messages_chat::{chat_to_messages, messages_to_chat, MessagesStreamAdapter};
use polydeck_core::responses_chat::{chat_to_response, responses_to_chat, StreamAdapter, ToolMap};
use polydeck_core::responses_stream::ResponsesStreamRepair;
use polydeck_core::types::ThinkingSupport;
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    sync::{Arc, OnceLock},
};
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, error, info, warn};

pub mod effort;
mod models;
mod respond;
pub mod smart_route;
mod sse;

pub use effort::{effort_to_budget_tokens, inject_thinking_if_needed};
pub use smart_route::{
    AuditLog, BodyShape, RouteAuditRecord, RouteDecision, RouteReason, SmartRouteEngine,
};

use effort::{inject_max_price, normalize_effort, sanitize_messages_effort};
use models::handle_models;
#[cfg(test)]
use models::synthesize_models_response;
#[cfg(test)]
use polydeck_core::messages_stream::MessagesStreamRepair;
use respond::{error_from_body, json_error, passthrough_error, response_with_body, sse_error};
#[cfg(test)]
use sse::repair_sse_block;
use sse::{buffer_messages_response, parse_sse_block, passthrough_messages_stream, take_sse_block};

#[derive(Clone)]
pub struct AppState {
    pub upstream: UpstreamClient,
    pub rewriter: ModelRewriter,
    pub health: HealthState,
    pub failover: Option<FailoverSlot>,
    pub responses_mode: ResponsesMode,
    pub responses_native: Arc<OnceLock<bool>>,
    pub max_price_per_request: Option<f64>,
    pub rate_limiter_registry: Arc<crate::rate_limiter::RateLimiterRegistry>,
    pub primary_provider_id: String,
    pub rate_limit_settings: polydeck_core::profile::RateLimitSettings,
    pub max_retries: u32,
    pub default_effort_level: Option<String>,
    /// Whether the upstream returns *signed* thinking blocks. Gates injection.
    pub thinking_support: ThinkingSupport,
    /// Output ceiling configured for Claude Code and reflected in discovery.
    pub claude_max_output_tokens: Option<u64>,
    /// The upstream's protocol marker (`openai`, `anthropic`, `responses`, ...).
    /// Used to decide whether a Messages request needs the Chat bridge.
    pub upstream_protocol: String,
    /// Compiled smart-route engine, `None` when the layer is disabled. One
    /// instance shared by every route — the config is global.
    pub smart_route: Option<Arc<SmartRouteEngine>>,
    /// The provider's known models, for smart-route validation.
    pub provider_models: Vec<String>,
    /// Ring buffer of routing decisions, shared with the Tauri shell.
    pub audit: Arc<AuditLog>,
}

impl AppState {
    fn forward_responses_natively(&self) -> bool {
        match self.responses_mode {
            ResponsesMode::Native => true,
            ResponsesMode::Bridge => false,
            ResponsesMode::Auto => self.responses_native.get().copied().unwrap_or(true),
        }
    }

    fn remember_responses_support(&self, native: bool) {
        if self.responses_mode == ResponsesMode::Auto && self.responses_native.set(native).is_ok() {
            if native {
                debug!("Upstream serves /v1/responses natively; passthrough locked in");
            } else {
                info!("Upstream has no /v1/responses endpoint; bridging to /v1/chat/completions");
            }
        }
    }

    /// Whether Anthropic Messages requests must be translated to Chat
    /// Completions for this upstream.
    ///
    /// Only an OpenAI-protocol relay is bridged. Anthropic upstreams already
    /// speak `/v1/messages`, while Responses endpoints do not necessarily expose
    /// `/v1/chat/completions`.
    fn bridges_messages_to_chat(&self) -> bool {
        matches!(
            self.upstream_protocol.trim().to_ascii_lowercase().as_str(),
            "openai" | "chat_completions" | "openai_chat_completions"
        )
    }
}

struct UpstreamAttempt {
    response: reqwest::Response,
    switched_to: Option<String>,
    /// The model-unavailable fallback fired and the request was resent with
    /// `default_model`. Surfaced so handlers can append the retry to the
    /// audit trail.
    #[allow(dead_code)]
    fallback_used: bool,
}

/// Upstream error bodies that mean "this model does not exist here". Only
/// 4xx-class failures qualify — a 5xx or a 429 says the *provider* is in
/// trouble, and re-sending the same prompt on the default model would just
/// bill twice for a request that was never about the model.
const MODEL_UNAVAILABLE_MARKERS: [&str; 6] = [
    "model not found",
    "does not exist",
    "invalid model",
    "no such model",
    "unknown model",
    "model_not_found",
];

fn is_model_unavailable(status: reqwest::StatusCode, body: &str) -> bool {
    if !matches!(
        status,
        reqwest::StatusCode::BAD_REQUEST
            | reqwest::StatusCode::NOT_FOUND
            | reqwest::StatusCode::UNPROCESSABLE_ENTITY
    ) {
        return false;
    }
    let detail = body.to_ascii_lowercase();
    MODEL_UNAVAILABLE_MARKERS.iter().any(|m| detail.contains(m))
}

enum SendError {
    Unavailable(String),
    NotReplayable {
        provider_id: String,
        reason: String,
        error: String,
    },
}

impl SendError {
    /// `is_stream` must reflect the client's request: a streaming client needs an
    /// SSE-framed failure, or it is left waiting for a terminal event that never
    /// arrives. The rate limiter's 90s queue timeout also lands here, so this is
    /// not only an upstream-outage path.
    fn into_response(self, is_stream: bool) -> Response<Body> {
        if is_stream {
            let message = match &self {
                SendError::Unavailable(error) => format!("Upstream error: {error}"),
                SendError::NotReplayable {
                    provider_id,
                    reason,
                    error,
                } => format!(
                    "Provider '{provider_id}' failed ({error}) and the request was not replayed: {reason}"
                ),
            };
            error!("{} (reported to the streaming client as SSE)", message);
            return sse_error(StatusCode::BAD_GATEWAY, message, None);
        }
        match self {
            SendError::Unavailable(error) => {
                error!("Upstream request failed: {}", error);
                json_error(
                    StatusCode::BAD_GATEWAY,
                    format!("Upstream error: {}", error),
                )
            }
            SendError::NotReplayable {
                provider_id,
                reason,
                error,
            } => {
                warn!(
                    "Provider '{}' failed and the request was not replayed ({}): {}",
                    provider_id, reason, error
                );
                json_error(StatusCode::BAD_GATEWAY, format!(
                    "Provider '{}' failed ({}). AI Deck switched to a backup provider but did not retry this request because it is not safe to replay: {}. Resend the request to use the new provider.",
                    provider_id, error, reason
                ))
            }
        }
    }
}

async fn send_upstream(
    state: &AppState,
    endpoint: Endpoint,
    headers: &HeaderMap,
    body: Value,
) -> Result<UpstreamAttempt, SendError> {
    let estimated_tokens = crate::rate_limiter::estimate_tokens(&body);
    let failover = match state.failover.as_ref() {
        Some(slot) => slot.get().await,
        None => None,
    };

    let Some(failover) = failover else {
        let provider_id = &state.primary_provider_id;
        let limiter = state
            .rate_limiter_registry
            .get_or_create(provider_id, &state.rate_limit_settings)
            .await;
        // Runtime fallback preconditions, resolved once: enabled in the
        // smart-route settings and a default model to resend on.
        let (fallback_enable, default_model) = state
            .smart_route
            .as_ref()
            .map(|e| {
                let cfg = e.settings();
                (
                    cfg.fallback_enable,
                    cfg.default_model.clone().unwrap_or_default(),
                )
            })
            .unwrap_or((false, String::new()));

        // 1. Acquire token from token bucket (queues asynchronously if limit reached)
        {
            let mut guard = limiter.lock().await;
            if let Err(err) = guard
                .acquire(estimated_tokens, std::time::Duration::from_secs(90))
                .await
            {
                return Err(SendError::Unavailable(err));
            }
        }

        // 2. Send upstream with internal 429 queueing & retry loop
        let mut last_error = String::new();
        for attempt in 0..=state.max_retries {
            let res = state.upstream.send(endpoint, body.clone()).await;
            match res {
                Ok(response) => {
                    let status = response.status();
                    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                        let retry_after = response
                            .headers()
                            .get("retry-after")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse::<u64>().ok())
                            .map(std::time::Duration::from_secs);

                        {
                            let mut guard = limiter.lock().await;
                            guard.on_429(retry_after);
                        }

                        if attempt < state.max_retries {
                            let backoff = retry_after.unwrap_or_else(|| {
                                std::time::Duration::from_secs(
                                    2u64.saturating_pow(attempt + 1).clamp(2, 20),
                                )
                            });
                            warn!(
                                "Upstream returned 429 (attempt {}/{}); gateway queueing retry in {:.1}s...",
                                attempt + 1, state.max_retries + 1, backoff.as_secs_f64()
                            );
                            tokio::time::sleep(backoff).await;
                            let mut guard = limiter.lock().await;
                            let _ = guard
                                .acquire(estimated_tokens, std::time::Duration::from_secs(60))
                                .await;
                            continue;
                        }
                        return Ok(UpstreamAttempt {
                            response,
                            switched_to: None,
                            fallback_used: false,
                        });
                    }

                    if !status.is_server_error() {
                        let mut guard = limiter.lock().await;
                        guard.on_success();
                    }
                    // Model-unavailable fallback: a 4xx whose body says the
                    // model does not exist is not transient, so the retry loop
                    // above never resends. One resend on the default model, if
                    // the user enabled it, turns a dead end into a served
                    // request. Safe for streams too: the response has not been
                    // read yet, so no byte has reached the client.
                    if fallback_enable && !status.is_success() && !status.is_server_error() {
                        let error_body = response.text().await.unwrap_or_default();
                        if is_model_unavailable(status, &error_body) {
                            let body_model =
                                body.get("model").and_then(Value::as_str).unwrap_or("");
                            if default_model != body_model && !default_model.is_empty() {
                                warn!(
                                    "smart-route: upstream rejected model '{}' as unavailable; retrying once on default model '{}'",
                                    body_model, default_model
                                );
                                let mut fallback_body = body.clone();
                                fallback_body["model"] = Value::String(default_model.to_string());
                                match state.upstream.send(endpoint, fallback_body).await {
                                    Ok(retried) => {
                                        if !retried.status().is_server_error() {
                                            let mut guard = limiter.lock().await;
                                            guard.on_success();
                                        }
                                        // Whether the resend succeeded or
                                        // failed, it is the answer the client
                                        // gets — the original response was
                                        // consumed reading its error.
                                        return Ok(UpstreamAttempt {
                                            response: retried,
                                            switched_to: None,
                                            fallback_used: true,
                                        });
                                    }
                                    Err(e) => {
                                        return Err(SendError::Unavailable(e.message));
                                    }
                                }
                            }
                            // No fallback possible: rebuild the error response
                            // from the text we consumed.
                            return Ok(UpstreamAttempt {
                                response: http_response_from_error(status, &error_body),
                                switched_to: None,
                                fallback_used: false,
                            });
                        }
                        // Not a model-unavailable error: the body was
                        // consumed above, so rebuild the response for the
                        // caller to pass through verbatim.
                        return Ok(UpstreamAttempt {
                            response: http_response_from_error(status, &error_body),
                            switched_to: None,
                            fallback_used: false,
                        });
                    }
                    return Ok(UpstreamAttempt {
                        response,
                        switched_to: None,
                        fallback_used: false,
                    });
                }
                Err(e) => {
                    last_error = e.message;
                    if attempt < state.max_retries {
                        let backoff = std::time::Duration::from_millis(200 * (1 << attempt));
                        tokio::time::sleep(backoff).await;
                        continue;
                    }
                    return Err(SendError::Unavailable(last_error));
                }
            }
        }
        return Err(SendError::Unavailable(format!(
            "Request failed after {} attempts: {}",
            state.max_retries + 1,
            last_error
        )));
    };

    let (provider_id, response, never_sent, error_text) =
        match failover.send(endpoint, body.clone()).await {
            Ok((_pid, response)) if !is_failure_status(response.status()) => {
                return Ok(UpstreamAttempt {
                    response,
                    switched_to: None,
                    fallback_used: false,
                });
            }
            Ok((pid, response)) => {
                let status = response.status();
                (
                    pid,
                    Some(response),
                    false,
                    format!("upstream returned {}", status),
                )
            }
            Err(error) => {
                warn!(
                    "Upstream request failed on failover chain: {}",
                    error.message
                );
                (String::new(), None, error.never_sent, error.message)
            }
        };
    let current = failover.status().await.current_provider_id;
    if current != provider_id {
        let decision = classify(headers, &body, never_sent);
        if let ReplayDecision::Unsafe(reason) = decision {
            return Err(SendError::NotReplayable {
                provider_id,
                reason: reason.to_string(),
                error: error_text,
            });
        }
        match failover.send(endpoint, body).await {
            Ok((_, retried)) => {
                return Ok(UpstreamAttempt {
                    response: retried,
                    switched_to: Some(current),
                    fallback_used: false,
                })
            }
            Err(error) => return Err(SendError::Unavailable(error.message)),
        }
    }
    match response {
        Some(response) => Ok(UpstreamAttempt {
            response,
            switched_to: None,
            fallback_used: false,
        }),
        None => Err(SendError::Unavailable(format!(
            "All providers unavailable: {}",
            error_text
        ))),
    }
}

/// Rebuild a `reqwest::Response` from an error body the fallback check already
/// consumed, so the original error still reaches the client byte-for-byte.
/// `Response::from(http::Response)` is reqwest's documented way to wrap a
/// fully-buffered in-memory response (see `client.rs::json_response`).
fn http_response_from_error(status: reqwest::StatusCode, body: &str) -> reqwest::Response {
    let inner = axum::http::Response::builder()
        .status(status)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(body.to_string())
        .expect("in-memory response body cannot fail");
    reqwest::Response::from(inner)
}

fn is_failure_status(status: reqwest::StatusCode) -> bool {
    status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

/// Build the router.
///
/// `health` is shared by every profile, so `/health` keeps its own state and stays
/// unauthenticated — diagnostics read it, and it reveals nothing profile-specific.
/// The API routes take their `AppState` from a request extension that
/// [`route_auth`] fills in from the caller's token, which is what lets one listener
/// serve several profiles at once.
pub fn build_router(health: HealthState, table: SharedRouteTable) -> Router {
    let health_router = Router::new()
        .route("/health", get(health_check))
        .with_state(Arc::new(health));
    let api_router = Router::new()
        .route("/v1/responses", post(handle_responses))
        .route("/responses", post(handle_responses))
        .route("/v1/chat/completions", post(handle_chat_completions))
        .route("/chat/completions", post(handle_chat_completions))
        .route("/v1/messages", post(handle_messages))
        .route("/messages", post(handle_messages))
        .route("/v1/messages/count_tokens", post(handle_count_tokens))
        .route("/messages/count_tokens", post(handle_count_tokens))
        .route("/v1/models", get(handle_models))
        .route("/models", get(handle_models))
        .layer(middleware::from_fn_with_state(table, route_auth));
    health_router
        .merge(api_router)
        .layer(middleware::from_fn(logging_middleware))
        .layer(middleware::from_fn(loopback_only_middleware))
}

/// Strip a `claude-code/` discovery prefix from a model id, returning the
/// upstream-facing name and whether the prefix was present.
fn strip_claude_code_prefix(model: &str) -> (String, bool) {
    match model.strip_prefix("claude-code/") {
        Some(rest) if !rest.is_empty() => (rest.to_string(), true),
        _ => (model.to_string(), false),
    }
}

/// Point `body["model"]` at the upstream model, returning the name the client
/// sent.
///
/// Responses have to echo that original string back: the mapping is many-to-one,
/// so the upstream name cannot be translated back, and handing the client an
/// unfamiliar (or retired) model name makes it show a deprecation warning and
/// persist the wrong model on `/resume`.
fn rewrite_model_in_place(body: &mut Value, rewriter: &ModelRewriter) -> Option<String> {
    let client_model = body.get("model")?.as_str()?.to_string();
    // The `claude-code/` prefix is a picker-only alias, not part of the model
    // name. Strip it before rewriting so `claude-code/gpt-5.6-luna` maps to
    // whatever upstream serves `gpt-5.6-luna`.
    let (bare, had_prefix) = strip_claude_code_prefix(&client_model);
    let rewritten = rewriter.rewrite_request(&bare);
    if had_prefix && rewritten == bare {
        // No rewrite rule touched it; keep the bare name, drop the prefix.
        body["model"] = Value::String(bare);
    } else if rewritten != client_model {
        debug!("Rewrote model {} -> {}", client_model, rewritten);
        body["model"] = Value::String(rewritten);
    }
    Some(client_model)
}

/// The one entry point for model routing on request bodies. Contract order:
///
/// 1. `force_model` non-empty → use it, nothing else runs.
/// 2. Global alias map (`model_alias_map`) replaces the inbound model name.
/// 3. Per-profile `ModelRewriter` rules (existing behaviour, when
///    `profile_rewrite`).
/// 4. The smart-route engine: `#MODEL:` tag → custom rules → category →
///    `default_model` → provider-model validation.
///
/// `enable_route=false` leaves the whole function equivalent to
/// [`rewrite_model_in_place`]. Returns the name the client sent, for
/// response echo — the alias and the routed model never leak to the client.
fn route_model(
    body: &mut Value,
    state: &AppState,
    shape: BodyShape,
    profile_rewrite: bool,
) -> Option<String> {
    let Some(engine) = state.smart_route.as_ref() else {
        return rewrite_model_in_place(body, &state.rewriter);
    };
    let cfg = engine.settings();

    let client_model = body.get("model")?.as_str()?.to_string();
    // Step 1: forced model wins over every other rule.
    if let Some(force) = cfg.force_model.as_ref().filter(|m| !m.is_empty()) {
        if &client_model != force {
            info!("smart-route: forcing model {} -> {}", client_model, force);
            body["model"] = Value::String(force.clone());
        }
        return Some(client_model);
    }

    // Step 2: global alias map, keyed on the inbound name.
    let (bare, _had_prefix) = strip_claude_code_prefix(&client_model);
    let aliased = cfg
        .model_alias_map
        .get(&bare)
        .cloned()
        .unwrap_or(bare.clone());
    if aliased != body.get("model").and_then(Value::as_str).unwrap_or("") {
        debug!("smart-route: alias {} -> {}", client_model, aliased);
        body["model"] = Value::String(aliased.clone());
    }

    // Step 3: the per-profile rewriter, on the aliased name.
    if profile_rewrite {
        rewrite_model_in_place(body, &state.rewriter);
    }
    let after_profile = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or(&aliased)
        .to_string();

    // Steps 4-8.
    let decision = engine.decide(body, shape, &after_profile, &state.provider_models);
    if let Some(warn) = &decision.validation_warn {
        warn!("smart-route: {}", warn);
    }
    if decision.routed_model != after_profile {
        debug!(
            "smart-route: {} -> {} ({})",
            after_profile,
            decision.routed_model,
            decision.reason.as_str()
        );
    }
    let record = RouteAuditRecord {
        request_id: uuid::Uuid::new_v4().to_string(),
        timestamp: chrono::Utc::now().to_rfc3339(),
        client_id: state.primary_provider_id.clone(),
        endpoint: shape_endpoint(shape).to_string(),
        original_model: client_model.clone(),
        aliased_model: after_profile.clone(),
        routed_model: decision.routed_model.clone(),
        route_reason: decision.reason.as_str().to_string(),
        match_rule: decision.match_rule.clone(),
        thinking_effort: thinking_effort_of(body, shape),
        input_tokens: crate::rate_limiter::estimate_tokens(body),
        is_fallback: false,
    };
    body["model"] = Value::String(decision.routed_model);
    state.audit.push(record);
    Some(client_model)
}

fn shape_endpoint(shape: BodyShape) -> &'static str {
    match shape {
        BodyShape::Messages => "messages",
        BodyShape::Responses => "responses",
        BodyShape::ChatCompletions => "chat_completions",
    }
}

/// The effort marker a request carries, for the audit log. Extracts whatever
/// field its dialect uses; `None` when the request did not ask for thinking.
fn thinking_effort_of(body: &Value, shape: BodyShape) -> Option<String> {
    match shape {
        BodyShape::Messages => body
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .or_else(|| {
                body.get("thinking")
                    .and_then(|t| t.get("effort"))
                    .and_then(Value::as_str)
            })
            .map(str::to_string),
        BodyShape::Responses => body
            .pointer("/reasoning/effort")
            .and_then(Value::as_str)
            .map(str::to_string),
        BodyShape::ChatCompletions => body
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

const CLAUDE_CODE_SYNC_MAX_TOKENS: u64 = 16_384;

#[derive(Clone, Copy, PartialEq, Eq)]
enum MessagesStreamMode {
    Json,
    Sse,
    BufferedSse,
}

fn is_claude_code_user_agent(headers: &HeaderMap) -> bool {
    let product = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .and_then(|user_agent| user_agent.split_ascii_whitespace().next());
    product
        .and_then(|product| product.split_once('/'))
        .is_some_and(|(name, version)| {
            !version.is_empty()
                && (name.eq_ignore_ascii_case("claude-cli")
                    || name.eq_ignore_ascii_case("claude-code"))
        })
}

/// Keep the client's response format separate from the upstream request mode.
fn prepare_messages_stream(
    headers: &HeaderMap,
    body: &mut Value,
) -> Result<MessagesStreamMode, String> {
    if body.get("stream").and_then(Value::as_bool) == Some(true) {
        return Ok(MessagesStreamMode::Sse);
    }
    if !is_claude_code_user_agent(headers) {
        return Ok(MessagesStreamMode::Json);
    }

    let object = body
        .as_object_mut()
        .ok_or("Expected a Messages JSON object")?;
    if let Some(max_tokens) = object
        .get("max_tokens")
        .and_then(Value::as_u64)
        .filter(|&max_tokens| max_tokens > CLAUDE_CODE_SYNC_MAX_TOKENS)
    {
        return Err(format!(
            "Claude Code requests with max_tokens above {CLAUDE_CODE_SYNC_MAX_TOKENS} require stream=true (received {max_tokens})"
        ));
    }
    object.insert("stream".into(), Value::Bool(true));
    Ok(MessagesStreamMode::BufferedSse)
}

async fn handle_messages(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response<Body> {
    state.health.increment_connections();
    let _guard = ConnectionGuard(&state.health);
    debug!("Processing /messages request");

    let stream_mode = match prepare_messages_stream(&headers, &mut body) {
        Ok(mode) => mode,
        Err(message) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "type": "error",
                    "error": { "type": "invalid_request_error", "message": message }
                })),
            )
                .into_response();
        }
    };
    let client_stream = stream_mode == MessagesStreamMode::Sse;

    let client_model = route_model(&mut body, &state, BodyShape::Messages, true);
    if state.bridges_messages_to_chat() {
        return handle_bridged_messages(&state, &headers, body, client_model, stream_mode).await;
    }
    // Keep the routed request intact for the relay-specific fallback below.
    // Thinking injection and effort sanitization mutate the native request.
    let bridge_body = body.clone();
    inject_thinking_if_needed(
        &mut body,
        state.default_effort_level.as_deref(),
        state.thinking_support,
    );
    let upstream_model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_default();
    sanitize_messages_effort(&mut body, &upstream_model);
    let effort = body.get("reasoning_effort").and_then(Value::as_str);
    debug!(
        "messages-request model={} max_tokens={:?} thinking.type={:?} thinking.budget_tokens={:?} effort={:?}",
        upstream_model,
        body.get("max_tokens").and_then(|v| v.as_u64()),
        body
            .get("thinking")
            .and_then(|t| t.get("type"))
            .and_then(|v| v.as_str()),
        body.get("thinking")
            .and_then(|t| t.get("budget_tokens"))
            .and_then(|v| v.as_u64()),
        effort,
    );
    let start = std::time::Instant::now();
    let attempt = match send_upstream(&state, Endpoint::Messages, &headers, body).await {
        Ok(a) => a,
        Err(e) => return e.into_response(client_stream),
    };
    if let Some(p) = &attempt.switched_to {
        info!("Request retried on failover provider '{}'", p);
    }
    let upstream_response = attempt.response;
    state
        .health
        .record_request(start.elapsed().as_millis() as u64);
    if !upstream_response.status().is_success() {
        // The upstream's own error text used to reach nothing but the client, which
        // made a 400 invisible here and cost a whole diagnostic session. Truncated
        // because error bodies can carry an echo of the entire request.
        let status = upstream_response.status();
        let raw = upstream_response.text().await.unwrap_or_default();
        warn!(
            "upstream-error status={} is_stream={} body={}",
            status,
            client_stream,
            raw.chars().take(600).collect::<String>()
        );
        if rejects_messages_dispatch(status, &raw) {
            info!(
                "Upstream rejected /v1/messages dispatch with {}; retrying through the Chat bridge",
                status
            );
            return handle_bridged_messages(
                &state,
                &headers,
                bridge_body,
                client_model,
                stream_mode,
            )
            .await;
        }
        return error_from_body(status, raw, client_stream);
    }
    match stream_mode {
        MessagesStreamMode::Sse => passthrough_messages_stream(upstream_response),
        MessagesStreamMode::Json => passthrough_nonstream(upstream_response, client_model).await,
        MessagesStreamMode::BufferedSse => {
            match buffer_messages_response(upstream_response).await {
                Ok(mut message) => {
                    restore_client_model(&mut message, client_model.as_deref());
                    Json(message).into_response()
                }
                Err(error) => json_error(StatusCode::BAD_GATEWAY, error),
            }
        }
    }
}

/// Some OpenAI-compatible relays reject Messages requests by putting the caller
/// into a group whose `allow_dispatch` is false. The error text is specific
/// enough to fall back safely even when protocol detection labelled the relay
/// as Anthropic.
fn rejects_messages_dispatch(status: StatusCode, body: &str) -> bool {
    if status != StatusCode::FORBIDDEN && status != StatusCode::NOT_FOUND {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("does not allow") && lower.contains("/v1/messages") && lower.contains("dispatch")
}

/// Serve an Anthropic Messages request against an OpenAI Chat Completions
/// upstream.
///
/// `client_model` is captured before the request is translated because the
/// response must echo the model name Claude Code selected, not the relay's
/// rewritten wire name.
async fn handle_bridged_messages(
    state: &AppState,
    headers: &HeaderMap,
    body: Value,
    client_model: Option<String>,
    stream_mode: MessagesStreamMode,
) -> Response<Body> {
    let converted = match messages_to_chat(&body, state.default_effort_level.as_deref()) {
        Ok(converted) => converted,
        Err(error) => {
            error!("Failed to convert Messages request: {}", error);
            return json_error(StatusCode::UNPROCESSABLE_ENTITY, error.to_string());
        }
    };
    for warning in &converted.warnings {
        warn!("Messages bridge: {warning}");
    }

    let upstream_stream = converted.stream;
    let chat_body = converted.body;
    let upstream_model = chat_body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    debug!(
        "messages bridge -> chat/completions model={} stream={}",
        upstream_model, upstream_stream
    );

    let start = std::time::Instant::now();
    let attempt = match send_upstream(state, Endpoint::ChatCompletions, headers, chat_body).await {
        Ok(attempt) => attempt,
        // Claude Code handles the Anthropic JSON error shape even when it asked
        // for a stream, so do not wrap this in the Responses-specific SSE error.
        Err(error) => return error.into_response(false),
    };
    if let Some(provider) = &attempt.switched_to {
        info!("Request retried on failover provider '{}'", provider);
    }
    let upstream_response = attempt.response;
    state
        .health
        .record_request(start.elapsed().as_millis() as u64);

    if !upstream_response.status().is_success() {
        let status = upstream_response.status();
        let raw = upstream_response.text().await.unwrap_or_default();
        warn!(
            "upstream-error bridge=messages->chat status={} body={}",
            status,
            raw.chars().take(600).collect::<String>()
        );
        return error_from_body(status, raw, false);
    }

    let response_model = client_model
        .filter(|model| !model.is_empty())
        .unwrap_or(upstream_model);
    if stream_mode == MessagesStreamMode::Sse {
        return messages_stream_from_chat(upstream_response, response_model);
    }

    let upstream_response = if stream_mode == MessagesStreamMode::BufferedSse {
        let buffered = buffer_streamed_chat(upstream_response, &response_model).await;
        if !buffered.status().is_success() {
            let status = buffered.status();
            let raw = buffered.text().await.unwrap_or_default();
            return error_from_body(status, raw, false);
        }
        buffered
    } else {
        upstream_response
    };
    let chat_response: Value = match upstream_response.json().await {
        Ok(response) => response,
        Err(error) => {
            error!("Failed to parse bridged Chat response: {}", error);
            return json_error(StatusCode::BAD_GATEWAY, "Invalid upstream response");
        }
    };
    if stream_mode == MessagesStreamMode::BufferedSse
        && !chat_response
            .pointer("/choices/0/finish_reason")
            .is_some_and(Value::is_string)
    {
        return json_error(
            StatusCode::BAD_GATEWAY,
            "Upstream Chat stream ended without a finish reason",
        );
    }
    let response = match chat_to_messages(&chat_response, &response_model) {
        Ok(response) => response,
        Err(error) => {
            error!("Failed to convert Chat response to Messages: {}", error);
            return json_error(StatusCode::BAD_GATEWAY, error.to_string());
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(response.to_string()))
        .unwrap()
}

fn messages_stream_error(message: &str) -> String {
    format!(
        "event: error\ndata: {}\n\n",
        json!({
            "type": "error",
            "error": {
                "type": "api_error",
                "message": message
            }
        })
    )
}

/// Translate an upstream Chat Completions SSE stream into Anthropic Messages
/// events. The upstream is asked for a stream, so reasoning-heavy turns keep
/// flowing instead of being buffered until completion.
fn messages_stream_from_chat(
    upstream_response: reqwest::Response,
    model: String,
) -> Response<Body> {
    let mut adapter = MessagesStreamAdapter::new(model);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(100);
    for event in adapter.start() {
        let _ = tx.try_send(Ok(Bytes::from(event)));
    }
    tokio::spawn(async move {
        let mut events = upstream_response.bytes_stream().eventsource();
        let mut truncated_reason = None;
        loop {
            let next_item = tokio::time::timeout(SSE_STREAM_IDLE_TIMEOUT, events.next()).await;
            match next_item {
                Ok(Some(Ok(event))) if event.data == "[DONE]" => break,
                Ok(Some(Ok(event))) => match serde_json::from_str::<Value>(&event.data) {
                    Ok(chunk) => {
                        for converted in adapter.push_chat_chunk(&chunk) {
                            if tx.send(Ok(Bytes::from(converted))).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(error) => {
                        warn!("Bridged Chat chunk did not parse as JSON, skipping: {error}");
                    }
                },
                Ok(Some(Err(error))) => {
                    warn!("Bridged Messages stream read error: {error}");
                    let _ = tx
                        .send(Ok(Bytes::from(messages_stream_error(&format!(
                            "Stream error: {error}"
                        )))))
                        .await;
                    truncated_reason = Some("max_tokens");
                    break;
                }
                Ok(None) => break,
                Err(_elapsed) => {
                    warn!(
                        "Bridged Messages stream idle timeout (300s without data); closing the turn"
                    );
                    let _ = tx
                        .send(Ok(Bytes::from(messages_stream_error(
                            "Upstream SSE stream idle timeout: no data chunk received for 300s",
                        ))))
                        .await;
                    truncated_reason = Some("max_tokens");
                    break;
                }
            }
        }
        for event in adapter.finish_with_reason(truncated_reason) {
            if tx.send(Ok(Bytes::from(event))).await.is_err() {
                return;
            }
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap()
}

async fn handle_count_tokens(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response<Body> {
    state.health.increment_connections();
    let _guard = ConnectionGuard(&state.health);
    debug!("Processing /messages/count_tokens request");
    rewrite_model_in_place(&mut body, &state.rewriter);
    if state.bridges_messages_to_chat() {
        let tokens = crate::rate_limiter::estimate_tokens(&body).max(1);
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({ "input_tokens": tokens }).to_string(),
            ))
            .unwrap();
    }
    match send_upstream(&state, Endpoint::CountTokens, &headers, body.clone()).await {
        Ok(attempt) => {
            if attempt.response.status().is_success() {
                passthrough_verbatim(attempt.response).await
            } else {
                let tokens = crate::rate_limiter::estimate_tokens(&body).max(1);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "input_tokens": tokens }).to_string(),
                    ))
                    .unwrap()
            }
        }
        Err(_) => {
            let tokens = crate::rate_limiter::estimate_tokens(&body).max(1);
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "input_tokens": tokens }).to_string(),
                ))
                .unwrap()
        }
    }
}

async fn handle_responses(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response<Body> {
    state.health.increment_connections();
    let _guard = ConnectionGuard(&state.health);
    debug!("Processing /v1/responses request");
    inject_max_price(&mut body, state.max_price_per_request);
    sanitize_responses_effort(&mut body);
    // A tool type outside the narrow set real upstreams implement has to go
    // through the bridge: `responses_to_chat` renames the tool and records the
    // mapping so the reply can be rewritten back. Native passthrough returns
    // the upstream reply verbatim, so converting only the request would hand
    // the client a tool name it never registered.
    if requires_tool_bridge(&body) {
        debug!("Responses body carries non-native tool types; bridging");
        return handle_bridged_responses(&state, &headers, body).await;
    }
    if state.forward_responses_natively() {
        return handle_native_responses(&state, &headers, body).await;
    }
    handle_bridged_responses(&state, &headers, body).await
}

/// Tool types an OpenAI-compatible Responses upstream can be expected to accept.
///
/// The published spec has far more (`custom`, `namespace`, `apply_patch`,
/// `local_shell`, `file_search`, ...), but real relays implement a subset and
/// reject the rest outright with a deserialization error. Probed against
/// Agnes: `function` is accepted; `custom`, `namespace`, `apply_patch` and
/// `file_search` all fail with `unknown variant`.
const NATIVE_RESPONSES_TOOL_TYPES: [&str; 4] =
    ["function", "web_search_preview", "code_interpreter", "mcp"];

/// True when `tools[]` holds a type native passthrough cannot safely carry.
fn requires_tool_bridge(body: &Value) -> bool {
    let Some(tools) = body.get("tools").and_then(Value::as_array) else {
        return false;
    };
    tools.iter().any(|tool| {
        // A tool with no `type` is malformed; leave the verdict to the upstream
        // rather than forcing a bridge on it.
        tool.get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| !NATIVE_RESPONSES_TOOL_TYPES.contains(&t))
    })
}

/// Sanitize reasoning effort on an OpenAI Responses body (`/reasoning/effort`).
/// The model lives at `/model`; missing it means no upstream name to judge the
/// effort against, so pass through untouched.
fn sanitize_responses_effort(body: &mut Value) {
    let Some(effort) = body.pointer("/reasoning/effort").and_then(Value::as_str) else {
        return;
    };
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    match normalize_effort(effort, model) {
        Some(clean) => {
            if let Some(reasoning) = body.get_mut("reasoning").and_then(|r| r.as_object_mut()) {
                reasoning.insert("effort".to_string(), Value::String(clean));
            }
        }
        None => {
            let now_empty = match body.get_mut("reasoning").and_then(|r| r.as_object_mut()) {
                Some(reasoning) => {
                    reasoning.remove("effort");
                    reasoning.is_empty()
                }
                None => false,
            };
            // Don't ship a bare `reasoning: {}`; picky relays reject it.
            if now_empty {
                body.as_object_mut().map(|o| o.remove("reasoning"));
            }
        }
    }
}

async fn handle_native_responses(
    state: &AppState,
    headers: &HeaderMap,
    mut body: Value,
) -> Response<Body> {
    // Native passthrough never rewrote the model before smart route; the
    // profile rewriter is skipped so `enable_route=false` keeps this path
    // byte-identical to its old behaviour.
    route_model(&mut body, state, BodyShape::Responses, false);
    let is_stream = body
        .get("stream")
        .and_then(|s| s.as_bool())
        .unwrap_or(false);
    let start = std::time::Instant::now();
    let attempt = match send_upstream(state, Endpoint::Responses, headers, body.clone()).await {
        Ok(a) => a,
        Err(e) => return e.into_response(is_stream),
    };
    if let Some(p) = &attempt.switched_to {
        info!("Request retried on failover provider '{}'", p);
    }
    let upstream_response = attempt.response;
    state
        .health
        .record_request(start.elapsed().as_millis() as u64);
    // Bridge-on-rejection applies in Native too, not just Auto: a provider
    // pinned to Native still gets 400'd by an upstream that only implements
    // part of the Responses shape, and passing that through just fails the
    // user's request. Bridge mode is excluded — it never reaches here.
    if !upstream_response.status().is_success() {
        let status = upstream_response.status();
        let resp_headers = upstream_response.headers().clone();
        let resp_body = upstream_response.bytes().await.unwrap_or_default();
        if is_missing_responses_error(status, &resp_body) {
            info!(
                "Upstream rejected /v1/responses with {}; falling back to bridge",
                status
            );
            state.remember_responses_support(false);
            return handle_bridged_responses(state, headers, body).await;
        }
        if state.responses_mode == ResponsesMode::Auto {
            state.remember_responses_support(true);
        }
        // Same reasoning as passthrough_error: a streaming client must get a
        // terminal SSE event rather than a JSON body it will never parse.
        if is_stream {
            let raw = String::from_utf8_lossy(&resp_body);
            let framed = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            return sse_error(framed, format!("Upstream returned {status}"), Some(&raw));
        }
        return response_with_body(status, &resp_headers, resp_body);
    }
    state.remember_responses_support(true);
    if is_stream {
        passthrough_raw_stream(upstream_response)
    } else {
        passthrough_verbatim(upstream_response).await
    }
}

async fn handle_bridged_responses(
    state: &AppState,
    headers: &HeaderMap,
    mut body: Value,
) -> Response<Body> {
    // Route before conversion: the final upstream model decides whether
    // `xhigh`/`max` is preserved by `responses_to_chat`. Routing afterwards
    // would let an alias or forced model downgrade the effort first.
    let client_model = route_model(&mut body, state, BodyShape::Responses, true);
    let converted = match responses_to_chat(&body, None) {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to convert request: {}", e);
            return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.to_string());
        }
    };
    let chat_body = converted.body;
    let tools = converted.tools;
    let is_stream = chat_body
        .get("stream")
        .and_then(|s| s.as_bool())
        .unwrap_or(false);
    let start = std::time::Instant::now();
    let attempt = match send_upstream(state, Endpoint::ChatCompletions, headers, chat_body).await {
        Ok(a) => a,
        Err(e) => return e.into_response(is_stream),
    };
    if let Some(p) = &attempt.switched_to {
        info!("Request retried on failover provider '{}'", p);
    }
    let upstream_response = attempt.response;
    state
        .health
        .record_request(start.elapsed().as_millis() as u64);
    if !upstream_response.status().is_success() {
        return passthrough_error(upstream_response, is_stream).await;
    }
    if is_stream {
        handle_responses_stream(upstream_response, client_model.unwrap_or_default(), tools).await
    } else {
        handle_responses_nonstream(upstream_response, client_model, &tools).await
    }
}

const POOL_REJECTION_MARKERS: [&str; 6] = [
    "no safe maximum price",
    "per-request maximum price",
    "continuation or media usage",
    "invalid url",
    "unsupported endpoint",
    "unknown endpoint",
];

/// Markers for an upstream that speaks Responses but rejects part of the request
/// shape it was handed — most often a tool type it never implemented.
///
/// `requires_tool_bridge` catches the known-bad types up front; this is the net
/// for upstreams whose accepted set differs from the one we assume. Retrying
/// through the bridge downgrades the request to Chat Completions, which every
/// OpenAI-compatible upstream implements.
const SHAPE_REJECTION_MARKERS: [&str; 4] = [
    "unknown variant",
    "json_parse_error",
    "failed to deserialize the json body",
    "unknown field",
];

fn is_missing_responses_error(status: reqwest::StatusCode, body: &[u8]) -> bool {
    if matches!(
        status,
        reqwest::StatusCode::NOT_FOUND
            | reqwest::StatusCode::METHOD_NOT_ALLOWED
            | reqwest::StatusCode::NOT_IMPLEMENTED
    ) {
        return true;
    }
    if !matches!(
        status,
        reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::UNPROCESSABLE_ENTITY
    ) {
        return false;
    }
    let detail = String::from_utf8_lossy(body).to_ascii_lowercase();
    POOL_REJECTION_MARKERS.iter().any(|m| detail.contains(m))
        || SHAPE_REJECTION_MARKERS.iter().any(|m| detail.contains(m))
}

/// SSE stream idle timeout: how long an upstream may go without sending any
/// bytes before the gateway cuts the stream and synthesises a terminal event.
///
/// 25s was measured to be too aggressive for OpenAI-protocol upstreams: a
/// reasoning model's silent thinking phase, a relay that buffers before
/// flushing, or a network stall can each exceed 25s. Anthropic upstreams were
/// immune only because they emit periodic `ping` events that reset the timer —
/// which is why Codex sessions dropped while Claude Code sessions held. 300s
/// still bounds a genuinely dead connection without killing slow turns.
pub const SSE_STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Stream `/v1/responses` verbatim, supplying a terminal event if the upstream
/// stops mid-flight.
///
/// The bytes still reach the client unchanged — they are only *also* split on SSE
/// boundaries so [`ResponsesStreamRepair`] can see the events. Measured against
/// sotamodel, a long `reasoning.effort=high` request has its chunked body cut off
/// between two `reasoning_summary_text.delta` events, with no terminal event; the
/// client then discards the whole turn. Synthesising the `response.completed` the
/// upstream owed keeps the partial reasoning and text that did arrive.
pub(super) fn passthrough_raw_stream(upstream_response: reqwest::Response) -> Response<Body> {
    let status = StatusCode::from_u16(upstream_response.status().as_u16())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = upstream_response
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(100);
    tokio::spawn(async move {
        let mut byte_stream = upstream_response.bytes_stream();
        let mut repair = ResponsesStreamRepair::new();
        let mut buf: Vec<u8> = Vec::new();
        // Why the reason strings differ: `upstream_disconnected` is the upstream
        // cutting the body, `idle_timeout` is this gateway giving up on a stream
        // that went quiet. Both land in `incomplete_details.reason`, so the client
        // can tell which happened.
        let reason = loop {
            let next_item = tokio::time::timeout(SSE_STREAM_IDLE_TIMEOUT, byte_stream.next()).await;
            match next_item {
                Ok(Some(Ok(bytes))) => {
                    buf.extend_from_slice(&bytes);
                    while let Some(block) = take_sse_block(&mut buf) {
                        if let Some((name, data)) = parse_sse_block(&block) {
                            repair.observe(&name, &data);
                        }
                    }
                    if tx.send(Ok(bytes)).await.is_err() {
                        // Client hung up; nothing left to repair for.
                        return;
                    }
                }
                Ok(Some(Err(e))) => {
                    warn!("Upstream raw stream read error: {e}");
                    break "upstream_disconnected";
                }
                Ok(None) => break "upstream_disconnected",
                Err(_elapsed) => {
                    warn!("Upstream raw stream idle timeout (300s without data)");
                    break "idle_timeout";
                }
            }
        };
        // A trailing block with no blank line after it still carries an event.
        if !buf.is_empty() {
            if let Some((name, data)) = parse_sse_block(&buf) {
                repair.observe(&name, &data);
            }
        }
        if repair.saw_terminal() {
            debug!("Upstream responses stream ended with its own terminal event");
            return;
        }
        let open = repair.open_count();
        for event in repair.finish_truncated(reason) {
            if tx.send(Ok(Bytes::from(event))).await.is_err() {
                return;
            }
        }
        warn!(
            "Responses stream ended with no terminal event ({reason}); \
             synthesised response.completed, {open} item(s) were still open"
        );
    });
    let builder = Response::builder()
        .status(status)
        .header(
            header::CONTENT_TYPE,
            content_type.unwrap_or(header::HeaderValue::from_static("text/event-stream")),
        )
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive");
    builder
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap()
}

async fn handle_chat_completions(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response<Body> {
    state.health.increment_connections();
    let _guard = ConnectionGuard(&state.health);
    debug!("Processing /v1/chat/completions request");
    let client_model = route_model(&mut body, &state, BodyShape::ChatCompletions, true);
    let is_stream = body
        .get("stream")
        .and_then(|s| s.as_bool())
        .unwrap_or(false);
    let start = std::time::Instant::now();
    let attempt = match send_upstream(&state, Endpoint::ChatCompletions, &headers, body).await {
        Ok(a) => a,
        Err(e) => return e.into_response(is_stream),
    };
    if let Some(p) = &attempt.switched_to {
        info!("Request retried on failover provider '{}'", p);
    }
    let upstream_response = attempt.response;
    state
        .health
        .record_request(start.elapsed().as_millis() as u64);
    if !upstream_response.status().is_success() {
        return passthrough_error(upstream_response, is_stream).await;
    }
    if is_stream {
        passthrough_stream(upstream_response, client_model).await
    } else {
        passthrough_nonstream(upstream_response, client_model).await
    }
}

async fn handle_responses_nonstream(
    upstream_response: reqwest::Response,
    client_model: Option<String>,
    tools: &ToolMap,
) -> Response<Body> {
    let chat_response: Value = match upstream_response.json().await {
        Ok(v) => v,
        Err(e) => {
            error!("Failed to parse upstream JSON: {}", e);
            return json_error(StatusCode::BAD_GATEWAY, "Invalid upstream response");
        }
    };
    let mut resp = match chat_to_response(&chat_response, tools) {
        Ok(r) => r,
        Err(e) => {
            error!("Failed to convert response: {}", e);
            return json_error(StatusCode::BAD_GATEWAY, e.to_string());
        }
    };
    restore_client_model(&mut resp, client_model.as_deref());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(resp.to_string()))
        .unwrap()
}

/// Bridge a Chat Completions SSE stream back to Responses events.
///
/// Uses the core adapter, not the gateway's own `stream_adapter`. That one
/// accumulates `delta.tool_calls` into state and only reveals them inside the
/// final `response.completed` snapshot, emitting no `response.output_item.added`
/// or `response.function_call_arguments.delta` along the way. Codex reads tool
/// calls from the incremental events and ignores the closing snapshot, so every
/// tool call was invisible to it: the model asked to run `exec_command`, Codex
/// saw only an empty text message, and the turn ended with nothing executed.
///
/// The core adapter emits the incremental events and, because it holds the
/// `ToolMap`, restores a bridged custom tool's original name — `apply_patch`
/// reaches the client under that name rather than the renamed one the Chat call
/// used.
async fn handle_responses_stream(
    upstream_response: reqwest::Response,
    client_model: String,
    tools: ToolMap,
) -> Response<Body> {
    let mut adapter = StreamAdapter::new(client_model, tools);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(100);
    for event in adapter.start() {
        let _ = tx.send(Ok(Bytes::from(event))).await;
    }
    tokio::spawn(async move {
        let mut upstream_events = upstream_response.bytes_stream().eventsource();
        // Every exit below must reach `adapter.finish()`: `response.completed` is the
        // only event Codex accepts as an end of turn (see `sse_error`), so returning
        // early emits an `error` frame it treats as a dead stream and drops the turn.
        loop {
            let next_item =
                tokio::time::timeout(SSE_STREAM_IDLE_TIMEOUT, upstream_events.next()).await;
            match next_item {
                Ok(Some(Ok(event))) if event.data == "[DONE]" => break,
                Ok(Some(Ok(event))) => match serde_json::from_str::<Value>(&event.data) {
                    Ok(chunk) => {
                        for converted in adapter.push_chat_chunk(&chunk) {
                            if tx.send(Ok(Bytes::from(converted))).await.is_err() {
                                return;
                            }
                        }
                    }
                    // Skip, don't fail the turn: one unparseable chunk is a
                    // upstream hiccup, and breaking here discards everything the
                    // turn produced so far. Matches the passthrough paths, where
                    // an unparseable block is forwarded verbatim and dropped.
                    Err(e) => {
                        warn!("Upstream chunk did not parse as JSON, skipping: {e}");
                    }
                },
                Ok(Some(Err(e))) => {
                    warn!("Upstream bridged stream read error: {e}");
                    adapter.mark_truncated("上游连接中断");
                    let err_msg =
                        serde_json::json!({"error": format!("Stream error: {e}")}).to_string();
                    let _ = tx
                        .send(Ok(Bytes::from(format!(
                            "event: error\ndata: {err_msg}\n\n"
                        ))))
                        .await;
                    break;
                }
                Ok(None) => break,
                Err(_elapsed) => {
                    warn!("Upstream bridged responses SSE stream idle timeout (300s without data); closing the turn");
                    adapter.mark_truncated("上游 300 秒无数据，网关判定超时");
                    let err_msg = serde_json::json!({
                        "error": {
                            "message": "Upstream SSE stream idle timeout: no data chunk received for 300s",
                            "type": "timeout_error",
                            "code": 504
                        }
                    }).to_string();
                    let _ = tx
                        .send(Ok(Bytes::from(format!(
                            "event: error\ndata: {err_msg}\n\n"
                        ))))
                        .await;
                    break;
                }
            }
        }
        for event in adapter.finish() {
            let _ = tx.send(Ok(Bytes::from(event))).await;
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap()
}

/// Put the client's own model name back on a response body.
///
/// No-op when the client sent no model or the response carries none, so an
/// upstream that omits the field keeps omitting it.
fn restore_client_model(json: &mut Value, client_model: Option<&str>) {
    let Some(client_model) = client_model else {
        return;
    };
    if json
        .get("model")
        .and_then(|m| m.as_str())
        .is_some_and(|m| m != client_model)
    {
        json["model"] = Value::String(client_model.to_string());
    }
}

async fn passthrough_nonstream(
    upstream_response: reqwest::Response,
    client_model: Option<String>,
) -> Response<Body> {
    let mut json: Value = match upstream_response.json().await {
        Ok(v) => v,
        Err(e) => {
            error!("Failed to parse upstream JSON: {}", e);
            return json_error(StatusCode::BAD_GATEWAY, "Invalid upstream response");
        }
    };
    restore_client_model(&mut json, client_model.as_deref());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json.to_string()))
        .unwrap()
}

async fn passthrough_stream(
    upstream_response: reqwest::Response,
    client_model: Option<String>,
) -> Response<Body> {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(100);
    tokio::spawn(async move {
        let mut events = upstream_response.bytes_stream().eventsource();
        loop {
            let next_item = tokio::time::timeout(SSE_STREAM_IDLE_TIMEOUT, events.next()).await;
            let chunk = match next_item {
                Ok(Some(Ok(event))) if event.data == "[DONE]" => {
                    let _ = tx.send(Ok(Bytes::from("data: [DONE]\n\n"))).await;
                    return;
                }
                Ok(Some(Ok(event))) => event.data,
                Ok(Some(Err(e))) => {
                    let err_msg =
                        serde_json::json!({"error": format!("Stream error: {e}")}).to_string();
                    let _ = tx
                        .send(Ok(Bytes::from(format!("data: {err_msg}\n\n"))))
                        .await;
                    return;
                }
                Ok(None) => return,
                Err(_elapsed) => {
                    warn!("Upstream chat completions SSE stream idle timeout (300s without data); closing connection");
                    let err_msg = serde_json::json!({
                        "error": {
                            "message": "Upstream SSE stream idle timeout: no data chunk received for 300s",
                            "type": "timeout_error",
                            "code": 504
                        }
                    }).to_string();
                    let _ = tx
                        .send(Ok(Bytes::from(format!("data: {err_msg}\n\n"))))
                        .await;
                    return;
                }
            };
            let payload = match serde_json::from_str::<Value>(&chunk) {
                Ok(mut json) => {
                    restore_client_model(&mut json, client_model.as_deref());
                    format!("data: {}\n\n", json)
                }
                Err(_) => format!("data: {}\n\n", chunk),
            };
            if tx.send(Ok(Bytes::from(payload))).await.is_err() {
                return;
            }
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap()
}

pub(super) async fn passthrough_verbatim(upstream_response: reqwest::Response) -> Response<Body> {
    let status = StatusCode::from_u16(upstream_response.status().as_u16())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = upstream_response
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned();
    let body_bytes = upstream_response.bytes().await.unwrap_or_default();
    let mut builder = Response::builder().status(status);
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    builder.body(Body::from(body_bytes)).unwrap()
}

struct ConnectionGuard<'a>(&'a HealthState);
impl Drop for ConnectionGuard<'_> {
    fn drop(&mut self) {
        self.0.decrement_connections();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn body_text(response: Response<Body>) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body should be readable");
        String::from_utf8_lossy(&bytes).to_string()
    }

    #[tokio::test]
    async fn stream_errors_end_with_response_completed_not_failed() {
        // Codex accepts only `response.completed` as a clean end of turn. Sending
        // `response.failed` put it into retry: measured at once a minute for 18
        // minutes, ending with `stream disconnected before completion:
        // response.failed event received` and no message shown at all. Emitting
        // JSON instead ended the session silently. So the failure is delivered as
        // a completed turn whose assistant text is the error.
        let response = sse_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Upstream returned 503 Service Unavailable",
            Some(r#"{"error":{"code":"model_not_found","message":"No available channel"}}"#),
        );
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/event-stream")
        );
        assert_eq!(response.status(), StatusCode::OK);

        let body = body_text(response).await;
        assert!(body.contains("event: error"), "missing error event: {body}");
        assert!(
            body.contains("event: response.completed"),
            "must terminate with response.completed: {body}"
        );
        assert!(
            !body.contains("response.failed"),
            "response.failed sends Codex into an 18-minute retry loop: {body}"
        );
        // The reason has to reach the user as assistant text, not only as metadata.
        assert!(
            body.contains("output_text"),
            "error must be carried as assistant text: {body}"
        );
        assert!(
            body.contains("No available channel"),
            "upstream message must be visible to the user: {body}"
        );
        // And still be machine-readable for a client that inspects the response.
        assert!(
            body.contains("gateway_error"),
            "failure not recorded on the response: {body}"
        );
    }

    #[tokio::test]
    async fn stream_error_payload_parses_as_responses_events() {
        // Guard the framing itself: Codex parses each `data:` line as JSON, so a
        // malformed body would look like yet another disconnect.
        let response = sse_error(StatusCode::BAD_GATEWAY, "boom", None);
        let body = body_text(response).await;
        let mut saw_completed_output = false;
        for block in body.split("\n\n").filter(|b| !b.trim().is_empty()) {
            let data = block
                .lines()
                .find_map(|l| l.strip_prefix("data: "))
                .unwrap_or_else(|| panic!("block without a data line: {block}"));
            let parsed: Value =
                serde_json::from_str(data).unwrap_or_else(|e| panic!("bad JSON {e}: {data}"));
            if parsed["type"] == "response.completed" {
                let output = parsed["response"]["output"]
                    .as_array()
                    .expect("completed event needs an output array");
                assert_eq!(output.len(), 1, "expected one message item");
                assert_eq!(output[0]["type"], "message");
                assert_eq!(output[0]["status"], "completed");
                saw_completed_output = true;
            }
        }
        assert!(saw_completed_output, "no response.completed block: {body}");
    }

    #[tokio::test]
    async fn non_stream_errors_stay_json() {
        let response = json_error(StatusCode::BAD_GATEWAY, "boom");
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = body_text(response).await;
        assert!(
            !body.contains("event: "),
            "json path must not be SSE: {body}"
        );
    }

    #[tokio::test]
    async fn send_error_follows_the_client_stream_mode() {
        let streaming = SendError::Unavailable("queue timeout".into()).into_response(true);
        assert_eq!(
            streaming
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/event-stream"),
            "the rate limiter's 90s queue timeout also reaches a streaming client"
        );
        let body = body_text(streaming).await;
        assert!(body.contains("queue timeout"), "reason lost: {body}");
        assert!(
            body.contains("event: response.completed") && !body.contains("response.failed"),
            "must end the turn cleanly, not send Codex into retry: {body}"
        );

        let plain = SendError::Unavailable("queue timeout".into()).into_response(false);
        assert_eq!(
            plain
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
    }

    fn state(responses_mode: ResponsesMode) -> AppState {
        AppState {
            upstream: UpstreamClient::new(
                "https://api.example.com".into(),
                "key".into(),
                Duration::from_secs(5),
                0,
                false,
            )
            .unwrap(),
            rewriter: ModelRewriter::new(&[]).unwrap(),
            health: HealthState::new(),
            failover: None,
            responses_mode,
            responses_native: Arc::new(OnceLock::new()),
            max_price_per_request: None,
            rate_limiter_registry: Arc::new(crate::rate_limiter::RateLimiterRegistry::new()),
            primary_provider_id: "test".into(),
            rate_limit_settings: polydeck_core::profile::RateLimitSettings::default(),
            max_retries: 3,
            default_effort_level: None,
            thinking_support: ThinkingSupport::Signed,
            claude_max_output_tokens: None,
            upstream_protocol: "anthropic".into(),
            smart_route: None,
            provider_models: vec![],
            audit: Arc::new(AuditLog::new()),
        }
    }

    #[test]
    fn response_echoes_the_name_the_client_sent() {
        let rules =
            crate::model_rewrite::generate_provider_model_rewrites(&["glm-4.6".to_string()], false);
        let rewriter = ModelRewriter::new(&rules).unwrap();

        let mut request = serde_json::json!({ "model": "claude-opus-5" });
        let client_model = rewrite_model_in_place(&mut request, &rewriter);
        assert_eq!(client_model.as_deref(), Some("claude-opus-5"));
        assert_eq!(request["model"], "glm-4.6");

        let mut response = serde_json::json!({ "model": "glm-4.6", "id": "msg_1" });
        restore_client_model(&mut response, client_model.as_deref());
        assert_eq!(response["model"], "claude-opus-5");
    }

    #[test]
    fn restore_client_model_leaves_a_modelless_response_alone() {
        let mut response = serde_json::json!({ "id": "msg_1" });
        restore_client_model(&mut response, Some("claude-opus-5"));
        assert!(response.get("model").is_none());
    }

    #[test]
    fn native_mode_always_passes_through() {
        let s = state(ResponsesMode::Native);
        assert!(s.forward_responses_natively());
        s.remember_responses_support(false);
        assert!(s.forward_responses_natively());
    }

    /// Probed against Agnes: only these four survive native passthrough.
    #[test]
    fn native_tool_types_do_not_force_a_bridge() {
        for t in ["function", "web_search_preview", "code_interpreter", "mcp"] {
            let body = serde_json::json!({ "model": "m", "tools": [{ "type": t }] });
            assert!(!requires_tool_bridge(&body), "{t} should stay native");
        }
    }

    /// The Agnes 400 listed `function`/`web_search_preview`/`code_interpreter`/`mcp`
    /// as the accepted set; every other spec type has to be bridged.
    #[test]
    fn spec_tool_types_outside_the_native_set_force_a_bridge() {
        for t in [
            "custom",
            "namespace",
            "apply_patch",
            "file_search",
            "local_shell",
            "shell",
            "computer",
            "computer_use_preview",
            "image_generation",
            "tool_search",
            "web_search",
        ] {
            let body = serde_json::json!({ "model": "m", "tools": [{ "type": t }] });
            assert!(requires_tool_bridge(&body), "{t} should bridge");
        }
    }

    #[test]
    fn one_bad_tool_among_many_bridges_the_whole_request() {
        // Codex sends the offending `custom` tool alongside plain functions;
        // the original report had it at tools[7].
        let mut tools: Vec<Value> = (0..7)
            .map(|i| serde_json::json!({ "type": "function", "name": format!("f{i}") }))
            .collect();
        tools.push(serde_json::json!({ "type": "custom", "name": "apply_patch" }));
        let body = serde_json::json!({ "model": "agnes-2.5-flash", "tools": tools });
        assert!(requires_tool_bridge(&body));
    }

    #[test]
    fn absent_or_empty_tools_stay_native() {
        assert!(!requires_tool_bridge(&serde_json::json!({ "model": "m" })));
        assert!(!requires_tool_bridge(
            &serde_json::json!({ "model": "m", "tools": [] })
        ));
        // Not an array — nothing to inspect, leave the verdict upstream.
        assert!(!requires_tool_bridge(
            &serde_json::json!({ "model": "m", "tools": "x" })
        ));
    }

    #[test]
    fn a_typeless_tool_is_left_for_the_upstream_to_reject() {
        let body = serde_json::json!({ "model": "m", "tools": [{ "name": "no_type" }] });
        assert!(!requires_tool_bridge(&body));
    }

    /// The verbatim Agnes rejection must trigger the bridge fallback.
    #[test]
    fn agnes_tool_type_rejection_triggers_bridge_fallback() {
        let agnes = br#"{"error":{"message":"***.BadRequestError: OpenAIException - {\"error\":{\"message\":\"Invalid JSON data: Failed to deserialize the JSON body into the target type: tools[7].type: unknown variant `custom`, expected one of `function`, `web_search_preview`, `code_interpreter`, `mcp` at line 1 column 46194\",\"type\":\"invalid_request_error\",\"code\":\"json_parse_error\"}}","type":"upstream_error","param":"","code":"400"}}"#;
        assert!(is_missing_responses_error(
            reqwest::StatusCode::BAD_REQUEST,
            agnes
        ));
    }

    #[test]
    fn shape_rejections_are_recognised_generically() {
        for marker in [
            b"unknown variant `apply_patch`".as_slice(),
            b"json_parse_error".as_slice(),
            b"Failed to deserialize the JSON body".as_slice(),
            b"unknown field `defer_loading`".as_slice(),
        ] {
            assert!(
                is_missing_responses_error(reqwest::StatusCode::BAD_REQUEST, marker),
                "{}",
                String::from_utf8_lossy(marker)
            );
        }
    }

    /// An ordinary 400 must still surface to the client, not silently re-run.
    #[test]
    fn unrelated_bad_requests_do_not_trigger_fallback() {
        for body in [
            b"{\"error\":{\"message\":\"insufficient quota\"}}".as_slice(),
            b"{\"error\":{\"message\":\"model not found\"}}".as_slice(),
            b"{\"error\":{\"message\":\"context length exceeded\"}}".as_slice(),
        ] {
            assert!(!is_missing_responses_error(
                reqwest::StatusCode::BAD_REQUEST,
                body
            ));
        }
        // 401/403/429/500 are never a shape problem regardless of body text.
        for status in [
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            assert!(!is_missing_responses_error(
                status,
                b"unknown variant `custom`"
            ));
        }
    }

    #[test]
    fn bridge_mode_always_converts() {
        let s = state(ResponsesMode::Bridge);
        assert!(!s.forward_responses_natively());
        s.remember_responses_support(true);
        assert!(!s.forward_responses_natively());
    }

    #[test]
    fn auto_mode_tries_native_first() {
        assert!(state(ResponsesMode::Auto).forward_responses_natively());
    }

    #[test]
    fn auto_mode_keeps_first_answer() {
        let s = state(ResponsesMode::Auto);
        s.remember_responses_support(false);
        assert!(!s.forward_responses_natively());
        s.remember_responses_support(true);
        assert!(!s.forward_responses_natively());
    }

    #[test]
    fn endpoint_absence_triggers_bridge() {
        for status in [
            reqwest::StatusCode::NOT_FOUND,
            reqwest::StatusCode::METHOD_NOT_ALLOWED,
            reqwest::StatusCode::NOT_IMPLEMENTED,
        ] {
            assert!(is_missing_responses_error(status, b""), "{status}");
        }
    }
    #[test]
    fn test_inject_thinking_logic() {
        let mut body1 = serde_json::json!({
            "model": "claude-opus-5",
            "messages": [{"role": "user", "content": "hello"}],
            "max_tokens": 32000,
            "temperature": 0.7
        });
        inject_thinking_if_needed(&mut body1, Some("high"), ThinkingSupport::Signed);
        assert_eq!(body1["thinking"]["type"], "enabled");
        assert_eq!(body1["thinking"]["budget_tokens"], 16384);
        assert_eq!(body1["temperature"], 1.0);

        let mut body2 = serde_json::json!({
            "model": "claude-opus-5",
            "messages": [{"role": "user", "content": "hello"}],
            "max_tokens": 2000
        });
        inject_thinking_if_needed(&mut body2, Some("max"), ThinkingSupport::Signed);
        assert_eq!(body2["thinking"]["type"], "enabled");
        assert_eq!(body2["thinking"]["budget_tokens"], 1999);

        let mut body3 = serde_json::json!({
            "model": "claude-opus-5",
            "messages": [{"role": "user", "content": "hello"}],
            "max_tokens": 500
        });
        inject_thinking_if_needed(&mut body3, Some("high"), ThinkingSupport::Signed);
        assert!(body3.get("thinking").is_none());

        let mut body4 = serde_json::json!({
            "model": "claude-opus-5",
            "messages": [{"role": "user", "content": "hello"}],
            "max_tokens": 4000
        });
        inject_thinking_if_needed(&mut body4, Some("none"), ThinkingSupport::Signed);
        assert!(body4.get("thinking").is_none());

        let mut body5 = serde_json::json!({
            "model": "claude-opus-5",
            "messages": [{"role": "user", "content": "hello"}],
            "thinking": { "type": "enabled", "budget_tokens": 4000 }
        });
        inject_thinking_if_needed(&mut body5, Some("high"), ThinkingSupport::Signed);
        assert_eq!(body5["thinking"]["budget_tokens"], 4000);
    }

    fn injectable_body() -> Value {
        serde_json::json!({
            "model": "claude-opus-5",
            "messages": [{"role": "user", "content": "hello"}],
            "max_tokens": 32000
        })
    }

    #[test]
    fn no_effort_level_means_no_injection() {
        // Every profile ships with `defaultEffortLevel: null`. The old code read
        // that as "high", so injection fired on upstreams nobody had vetted.
        let mut body = injectable_body();
        inject_thinking_if_needed(&mut body, None, ThinkingSupport::Signed);
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn unsigned_upstream_never_gets_injection() {
        // The Agnes case. Injecting here is what stranded the turn's tool_use and
        // poisoned every later request in the session.
        let mut body = injectable_body();
        inject_thinking_if_needed(&mut body, Some("high"), ThinkingSupport::Unsigned);
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn unprobed_upstream_never_gets_injection() {
        let mut body = injectable_body();
        inject_thinking_if_needed(&mut body, Some("high"), ThinkingSupport::Unprobed);
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn unprobed_upstream_strips_client_thinking() {
        let mut body = injectable_body();
        body["thinking"] = serde_json::json!({
            "type": "enabled",
            "budget_tokens": 8192
        });
        inject_thinking_if_needed(&mut body, Some("medium"), ThinkingSupport::Unprobed);
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn absent_thinking_upstream_never_gets_injection() {
        let mut body = injectable_body();
        inject_thinking_if_needed(&mut body, Some("high"), ThinkingSupport::Absent);
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn both_gates_open_injects() {
        let mut body = injectable_body();
        inject_thinking_if_needed(&mut body, Some("low"), ThinkingSupport::Signed);
        assert_eq!(body["thinking"]["budget_tokens"], 2048);
    }

    #[test]
    fn normalize_effort_keeps_whitelisted_levels() {
        for level in ["low", "medium", "high", "xhigh", "max"] {
            assert_eq!(
                normalize_effort(level, "gpt-5.6-luna"),
                Some(level.to_string()),
                "{level}"
            );
            assert_eq!(
                normalize_effort(&level.to_uppercase(), "gpt-5.6-luna"),
                Some(level.to_string()),
                "{level} upper"
            );
        }
    }

    #[test]
    fn normalize_effort_maps_minimal_to_low() {
        assert_eq!(
            normalize_effort("minimal", "gpt-5.6-luna"),
            Some("low".to_string())
        );
    }

    #[test]
    fn normalize_effort_drops_disabled_and_unknown() {
        assert_eq!(normalize_effort("none", "gpt-5.6-luna"), None);
        assert_eq!(normalize_effort("off", "gpt-5.6-luna"), None);
        assert_eq!(normalize_effort("bogus", "gpt-5.6-luna"), None);
    }

    #[test]
    fn normalize_effort_drops_for_autothinking_models() {
        // DeepSeek reasoner variants and QwQ auto-think; effort would 400.
        assert_eq!(normalize_effort("high", "deepseek-r1"), None);
        assert_eq!(normalize_effort("high", "deepseek-reasoner"), None);
        assert_eq!(normalize_effort("high", "qwen-qwq-32b"), None);
        // A plain DeepSeek model keeps a valid effort.
        assert_eq!(
            normalize_effort("high", "deepseek-v4-pro-0813"),
            Some("high".to_string())
        );
    }

    #[test]
    fn sanitize_messages_effort_removes_bad_field() {
        let mut body =
            serde_json::json!({ "model": "deepseek-v4-pro-0813", "reasoning_effort": "bogus" });
        sanitize_messages_effort(&mut body, "deepseek-v4-pro-0813");
        assert!(body.get("reasoning_effort").is_none());

        let mut body2 =
            serde_json::json!({ "model": "deepseek-v4-pro-0813", "reasoning_effort": "max" });
        sanitize_messages_effort(&mut body2, "deepseek-v4-pro-0813");
        assert_eq!(body2["reasoning_effort"], "max");
    }

    #[test]
    fn sanitize_responses_effort_rewrites_in_reasoning_object() {
        let mut body = serde_json::json!({
            "model": "gpt-5.6-luna",
            "reasoning": { "effort": "minimal" }
        });
        sanitize_responses_effort(&mut body);
        assert_eq!(body["reasoning"]["effort"], "low");

        // Effort was the only key, so the empty `reasoning` object goes too.
        let mut body2 = serde_json::json!({
            "model": "qwen-qwq-32b",
            "reasoning": { "effort": "high" }
        });
        sanitize_responses_effort(&mut body2);
        assert!(body2.get("reasoning").is_none());

        // Siblings survive: only `effort` is stripped.
        let mut body3 = serde_json::json!({
            "model": "qwen-qwq-32b",
            "reasoning": { "effort": "high", "summary": "none" }
        });
        sanitize_responses_effort(&mut body3);
        assert!(body3["reasoning"].get("effort").is_none());
        assert_eq!(body3["reasoning"]["summary"], "none");

        // `none` from a stale config.toml is what 400'd the relay; it must drop.
        let mut body4 = serde_json::json!({
            "model": "deepseek-v4-pro-0813",
            "reasoning": { "effort": "none", "summary": "none" }
        });
        sanitize_responses_effort(&mut body4);
        assert!(body4["reasoning"].get("effort").is_none());
    }

    /// Original ids stay addressable for Codex/OpenAI clients. Claude Code's
    /// discovery only keeps ids containing `claude` or `anthropic`, so each
    /// foreign id also gets a `claude-code/` alias that carries the real
    /// display name into the picker.
    #[test]
    fn synthesize_models_response_adds_claude_visible_aliases() {
        let raw = serde_json::json!({
            "data": [
                { "id": "gpt-5.6-luna" },
                { "id": "claude-opus-5" },
                { "id": "deepseek-v4-pro-0813" },
                { "id": "deepseek-v4.1-flash" }
            ]
        });
        let resp = synthesize_models_response(raw, ThinkingSupport::Signed, None);
        let ids: Vec<&str> = resp["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![
                "gpt-5.6-luna",
                "claude-opus-5",
                "deepseek-v4-pro-0813",
                "deepseek-v4.1-flash",
                "claude-code/gpt-5.6-luna",
                "claude-code/deepseek-v4-pro-0813",
                "claude-code/deepseek-v4.1-flash"
            ]
        );

        // Every model gets capabilities with effort enabled and Anthropic page fields.
        assert_eq!(resp["has_more"], false);
        assert_eq!(resp["first_id"], "gpt-5.6-luna");
        assert_eq!(resp["last_id"], "claude-code/deepseek-v4.1-flash");
        for m in resp["data"].as_array().unwrap() {
            assert_eq!(m["capabilities"]["effort"]["supported"], true);
            for level in ["low", "medium", "high", "xhigh", "max"] {
                assert_eq!(m["capabilities"]["effort"][level]["supported"], true);
            }
        }

        // The alias must keep the upstream display name, which is what Claude
        // Code renders in the picker; the `claude-code/` prefix is only the
        // discoverable wire id.
        let alias = resp["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "claude-code/gpt-5.6-luna")
            .expect("foreign model should have a Claude Code visible alias");
        assert_eq!(alias["display_name"], "gpt-5.6-luna");

        // A name already visible to Claude Code must not be duplicated.
        assert!(!ids.contains(&"claude-code/claude-opus-5"));
    }

    #[test]
    fn alias_is_not_added_when_the_upstream_already_serves_it() {
        let raw = serde_json::json!({
            "data": [
                { "id": "glm-5.3" },
                { "id": "claude-code/glm-5.3" }
            ]
        });
        let resp = synthesize_models_response(raw, ThinkingSupport::Signed, None);
        let ids: Vec<&str> = resp["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(ids.len(), unique.len(), "目录里出现了重复 id: {ids:?}");
    }

    #[test]
    fn synthesize_models_response_preserves_existing_capabilities() {
        let raw = serde_json::json!({
            "data": [
                { "id": "m1", "capabilities": { "thinking": { "supported": false }, "custom": { "supported": false }, "effort": { "supported": false, "high": { "supported": false, "extra": 42 }, "max": { "supported": false } } } }
            ]
        });
        let resp = synthesize_models_response(raw, ThinkingSupport::Signed, None);
        assert_eq!(
            resp["data"][0]["capabilities"]["effort"]["supported"],
            false
        );
        let caps = &resp["data"][0]["capabilities"];
        assert_eq!(caps["custom"]["supported"], false);
        assert_eq!(caps["thinking"]["supported"], true);
        assert_eq!(
            caps["effort"]["high"],
            serde_json::json!({"supported": false, "extra": 42})
        );
        assert_eq!(caps["effort"]["max"]["supported"], false);
        assert!(caps["effort"].get("low").is_none());
        assert!(caps["effort"].get("medium").is_none());
        assert!(caps["effort"].get("xhigh").is_none());
    }

    #[test]
    fn synthesize_models_response_adds_max_to_deepseek_v4_existing_capabilities() {
        let raw = serde_json::json!({
            "data": [{
                "id": "deepseek-v4.1-flash",
                "capabilities": {
                    "effort": {
                        "supported": true,
                        "high": { "supported": true }
                    }
                }
            }]
        });
        let resp = synthesize_models_response(raw, ThinkingSupport::Unsigned, None);
        assert_eq!(
            resp["data"][0]["capabilities"]["effort"]["max"]["supported"],
            true
        );
        assert_eq!(
            resp["data"][0]["capabilities"]["effort"]["xhigh"]["supported"],
            true
        );
    }

    #[test]
    fn model_discovery_reflects_measured_thinking_support_and_output_limit() {
        let raw = serde_json::json!({
            "data": [
                { "id": "glm-5.3-flash", "max_tokens": 32000 }
            ]
        });
        let resp =
            synthesize_models_response(raw.clone(), ThinkingSupport::Unprobed, Some(262_144));
        assert_eq!(
            resp["data"][0]["capabilities"]["thinking"]["supported"],
            false
        );
        assert_eq!(resp["data"][0]["max_tokens"], 262_144);

        let resp = synthesize_models_response(raw, ThinkingSupport::Signed, None);
        assert_eq!(
            resp["data"][0]["capabilities"]["thinking"]["supported"],
            true
        );
        assert_eq!(resp["data"][0]["max_tokens"], 32000);
    }

    #[test]
    fn rewrite_model_in_place_strips_claude_code_prefix() {
        let rules = crate::model_rewrite::generate_provider_model_rewrites(
            &["gpt-5.6-luna".to_string()],
            false,
        );
        let rewriter = ModelRewriter::new(&rules).unwrap();

        let mut body = serde_json::json!({ "model": "claude-code/gpt-5.6-luna" });
        let client_model = rewrite_model_in_place(&mut body, &rewriter);
        // Client echo keeps the full picker id.
        assert_eq!(client_model.as_deref(), Some("claude-code/gpt-5.6-luna"));
        // Upstream gets the bare name (self-map passthrough).
        assert_eq!(body["model"], "gpt-5.6-luna");
    }

    #[test]
    fn strip_claude_code_prefix_edge_cases() {
        assert_eq!(
            strip_claude_code_prefix("claude-code/gpt-5.6-luna").0,
            "gpt-5.6-luna"
        );
        assert!(strip_claude_code_prefix("claude-code/gpt-5.6-luna").1);
        assert_eq!(strip_claude_code_prefix("gpt-5.6-luna").0, "gpt-5.6-luna");
        assert!(!strip_claude_code_prefix("gpt-5.6-luna").1);
        assert_eq!(strip_claude_code_prefix("claude-code/").0, "claude-code/");
    }

    fn s(block: &[u8]) -> String {
        String::from_utf8(block.to_vec()).unwrap()
    }

    #[test]
    fn take_sse_block_waits_for_a_complete_block() {
        // A block split across chunks must not be emitted early.
        let mut buf = b"event: message_stop\nda".to_vec();
        assert!(take_sse_block(&mut buf).is_none());
        buf.extend_from_slice(b"ta: {}\n\nevent: next\ndata: {}\n\n");
        assert_eq!(
            s(&take_sse_block(&mut buf).unwrap()),
            "event: message_stop\ndata: {}\n\n"
        );
        assert_eq!(
            s(&take_sse_block(&mut buf).unwrap()),
            "event: next\ndata: {}\n\n"
        );
        assert!(take_sse_block(&mut buf).is_none());
    }

    #[test]
    fn take_sse_block_does_not_split_a_crlf_block_through_its_middle() {
        // `\r\n\r\n` contains no `\n\n`, but a naive scan that checks LF first
        // across two CRLF blocks would cut at the wrong offset.
        let mut buf = b"event: a\r\ndata: {}\r\n\r\nevent: b\r\ndata: {}\r\n\r\n".to_vec();
        assert_eq!(
            s(&take_sse_block(&mut buf).unwrap()),
            "event: a\r\ndata: {}\r\n\r\n"
        );
        assert_eq!(
            s(&take_sse_block(&mut buf).unwrap()),
            "event: b\r\ndata: {}\r\n\r\n"
        );
    }

    #[test]
    fn parse_sse_block_falls_back_to_the_payload_type() {
        let (name, _) = parse_sse_block(b"data: {\"type\":\"message_stop\"}\n\n").unwrap();
        assert_eq!(name, "message_stop");
    }

    /// The Agnes sequence: no `message_delta`, so one is inserted before
    /// `message_stop` and the original block still follows it verbatim.
    #[test]
    fn repair_inserts_a_delta_before_message_stop() {
        let mut r = MessagesStreamRepair::new();
        let start = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n";
        assert_eq!(repair_sse_block(&mut r, start.to_vec()).len(), 1);
        let tool = b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\"}}\n\n";
        assert_eq!(repair_sse_block(&mut r, tool.to_vec()).len(), 1);

        let out = repair_sse_block(&mut r, b"event: message_stop\ndata: {}\n\n".to_vec());
        assert_eq!(out.len(), 2, "expected an inserted delta plus the original");
        assert!(s(&out[0]).starts_with("event: message_delta\n"));
        assert!(s(&out[0]).contains("\"stop_reason\":\"tool_use\""));
        assert!(s(&out[0]).contains("\"input_tokens\":7"));
        assert_eq!(s(&out[1]), "event: message_stop\ndata: {}\n\n");
        assert!(r.repaired());
    }

    #[test]
    fn a_conforming_stream_is_passed_through_untouched() {
        let mut r = MessagesStreamRepair::new();
        let blocks: Vec<Vec<u8>> = vec![
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n".to_vec(),
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n".to_vec(),
            b"event: message_stop\ndata: {}\n\n".to_vec(),
        ];
        let mut emitted = Vec::new();
        for b in blocks.clone() {
            emitted.extend(repair_sse_block(&mut r, b));
        }
        assert_eq!(emitted, blocks);
        assert!(!r.repaired());
    }

    #[test]
    fn an_unparseable_block_is_never_dropped() {
        let mut r = MessagesStreamRepair::new();
        let junk = b": keep-alive comment\n\n".to_vec();
        assert_eq!(repair_sse_block(&mut r, junk.clone()), vec![junk]);
    }

    /// Build a `reqwest::Response` whose body arrives as the given chunks, so the
    /// function under test sees real chunk boundaries rather than one blob.
    fn upstream_streaming(chunks: Vec<&'static str>) -> reqwest::Response {
        let stream = futures_util::stream::iter(
            chunks
                .into_iter()
                .map(|c| Ok::<Bytes, std::io::Error>(Bytes::from(c))),
        );
        let inner = axum::http::Response::builder()
            .status(200)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(reqwest::Body::wrap_stream(stream))
            .unwrap();
        reqwest::Response::from(inner)
    }

    #[tokio::test]
    async fn buffered_messages_rejects_a_truncated_stream() {
        let upstream = upstream_streaming(vec![concat!(
            r#"event: message_start"#,
            "\n",
            r#"data: {"type":"message_start","message":{"content":[]}}"#,
            "\n\n"
        )]);
        let error = buffer_messages_response(upstream).await.unwrap_err();
        assert!(error.contains("before message_stop"), "{error}");
    }

    async fn collect_body(resp: Response<Body>) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// End-to-end over the real streaming function: the measured Agnes sequence
    /// in, a client-parseable turn out.
    #[tokio::test]
    async fn messages_stream_repairs_the_agnes_sequence_end_to_end() {
        // Chunk splits fall mid-event on purpose: one block is cut inside its
        // `data:` line, and two blocks share a chunk.
        let upstream = upstream_streaming(vec![
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":42,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_st",
            "art\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"Bash\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ]);

        let body = collect_body(passthrough_messages_stream(upstream)).await;

        // The delta must land before message_stop, or the client still cannot
        // finalise the turn.
        let delta_at = body
            .find("event: message_delta")
            .expect("no delta supplied");
        let stop_at = body.find("event: message_stop").expect("no message_stop");
        assert!(
            delta_at < stop_at,
            "delta must precede message_stop:\n{body}"
        );

        // A tool_use block was opened, so the turn stopped to call the tool.
        assert!(
            body.contains("\"stop_reason\":\"tool_use\""),
            "body:\n{body}"
        );
        assert!(
            body.contains("\"input_tokens\":42"),
            "usage not carried:\n{body}"
        );

        // Every upstream event survives, and the reassembled block is intact.
        for expected in [
            "event: message_start",
            "event: content_block_start",
            "event: content_block_delta",
            "event: content_block_stop",
            "event: message_stop",
        ] {
            assert!(body.contains(expected), "dropped {expected}:\n{body}");
        }
        assert!(
            body.contains("\"type\":\"content_block_start\",\"index\":0"),
            "split block was not reassembled:\n{body}"
        );
        assert_eq!(body.matches("event: message_delta").count(), 1);

        // Every block is well-formed SSE: parses as JSON, ends blank-line.
        assert!(body.ends_with("\n\n"), "stream must end blank-line");
        for block in body.split("\n\n").filter(|b| !b.trim().is_empty()) {
            let data = block
                .lines()
                .find_map(|l| l.strip_prefix("data: "))
                .unwrap_or_else(|| panic!("block has no data line: {block}"));
            serde_json::from_str::<Value>(data)
                .unwrap_or_else(|e| panic!("block payload not JSON ({e}): {block}"));
        }
    }

    /// A conforming upstream must come out byte-for-byte, chunking aside.
    #[tokio::test]
    async fn messages_stream_leaves_a_conforming_upstream_alone() {
        let events = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":9}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let upstream = upstream_streaming(vec![events]);
        let body = collect_body(passthrough_messages_stream(upstream)).await;
        assert_eq!(body, events);
        assert_eq!(body.matches("event: message_delta").count(), 1);
    }

    /// Like [`upstream_streaming`], but the body fails after the given chunks, so
    /// the stream dies mid-flight instead of ending cleanly.
    fn upstream_streaming_then_error(chunks: Vec<&'static str>) -> reqwest::Response {
        let ok = chunks
            .into_iter()
            .map(|c| Ok::<Bytes, std::io::Error>(Bytes::from(c)));
        let stream = futures_util::stream::iter(
            ok.chain(std::iter::once(Err(std::io::Error::other("upstream cut")))),
        );
        let inner = axum::http::Response::builder()
            .status(200)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(reqwest::Body::wrap_stream(stream))
            .unwrap();
        reqwest::Response::from(inner)
    }

    /// The sotamodel failure on the bridge path: the upstream stops without
    /// `[DONE]`. Codex accepts only `response.completed` as an end of turn, so
    /// bailing out early cost the whole turn including the text that did arrive.
    #[tokio::test]
    async fn bridged_stream_cut_mid_flight_still_completes_the_turn() {
        let upstream = upstream_streaming_then_error(vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"}}]}\n\n",
        ]);
        let body =
            collect_body(handle_responses_stream(upstream, "m".into(), ToolMap::default()).await)
                .await;

        assert_eq!(
            body.matches("event: response.completed").count(),
            1,
            "truncated bridge stream must end with exactly one terminal event:\n{body}"
        );
        assert!(
            body.contains("partial answer"),
            "text received before the cut was dropped:\n{body}"
        );
    }

    /// An unparseable chunk is skipped and the turn completes normally: one bad
    /// chunk is an upstream hiccup, not a reason to discard everything before it.
    #[tokio::test]
    async fn bridged_stream_unparseable_chunk_still_completes_the_turn() {
        let upstream = upstream_streaming(vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"before\"}}]}\n\n",
            "data: {not json}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\" after\"}}]}\n\n",
            "data: [DONE]\n\n",
        ]);
        let body =
            collect_body(handle_responses_stream(upstream, "m".into(), ToolMap::default()).await)
                .await;

        assert!(
            !body.contains("event: error"),
            "a skipped chunk must not emit an error frame:\n{body}"
        );
        assert!(
            body.contains("event: response.completed"),
            "no terminal event:\n{body}"
        );
        assert!(
            body.contains("before after"),
            "text around the bad chunk was dropped:\n{body}"
        );
    }

    /// The healthy path is unchanged: one terminal event, no error frame.
    #[tokio::test]
    async fn bridged_stream_completes_normally_without_an_error_frame() {
        let upstream = upstream_streaming(vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
            "data: [DONE]\n\n",
        ]);
        let body =
            collect_body(handle_responses_stream(upstream, "m".into(), ToolMap::default()).await)
                .await;

        assert_eq!(body.matches("event: response.completed").count(), 1);
        assert!(!body.contains("event: error"), "body:\n{body}");
        assert!(body.contains("hello"), "body:\n{body}");
    }

    /// A stream cut off before its blank line must still reach the client.
    #[tokio::test]
    async fn messages_stream_flushes_a_trailing_partial_block() {
        let upstream = upstream_streaming(vec![
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0}",
        ]);
        let body = collect_body(passthrough_messages_stream(upstream)).await;
        assert!(
            body.contains("event: content_block_delta"),
            "trailing partial block was dropped:\n{body}"
        );
    }
}
