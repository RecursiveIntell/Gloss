//! OpenAI "Sign in with ChatGPT" Responses API provider.
//!
//! Inference is authorized by the SIWC OAuth access token (see
//! `chatgpt_oauth.rs`) and sent to the public Responses API at
//! `https://api.openai.com/v1/responses`. The OAuth bearer is never reused as a
//! Chat Completions API key and there is no silent fallback to a paid API key.
//!
//! Wire contract (mirrors the SIWC reference):
//! - `POST /responses` with `stream: true` and `store: false`; `input` is the
//!   complete message array with the system prompt sent as `developer`.
//! - Unsupported fields (`temperature`, `top_p`, `max_output_tokens`,
//!   `metadata`, `previous_response_id`, `truncation`, `user`, ...) are never
//!   sent.
//! - SSE `response.output_text.delta` yields tokens, `response.completed` is
//!   the terminal marker, `response.incomplete` / `response.failed` / `error`
//!   are typed failures.
//! - 401 refreshes once, then fails visibly; 403 and `subscription_sharing_*`
//!   policy codes are terminal provider-policy refusals (no credential rotation,
//!   no fallback); 503 and sharing-unavailable codes retry transiently, bounded.
//! - The model catalog is `GET /v1/models` → `models[].slug` with
//!   `visibility == "list"` (not the API-key `data[].id` shape).

use super::{
    provider_cancelled_error, provider_http_failure, ChatRequest, ChatToken, LlmExecutionContext,
    LlmProvider, ModelInfo, ProviderType,
};
use crate::error::GlossError;
use crate::provider_config_store::SecretStore;
use crate::providers::chatgpt_oauth;
use async_trait::async_trait;
use futures::stream::{self, Stream};
use futures::StreamExt;
use serde_json::{json, Value};
use std::pin::Pin;
use std::time::Duration;

pub const BASE_URL: &str = "https://api.openai.com/v1";
const PROVIDER: &str = "openai-chatgpt";
const MAX_TRANSIENT_RETRIES: u32 = 2;

/// Error codes that mean this ChatGPT plan/app may not use this route.
const TERMINAL_POLICY_CODES: &[&str] = &[
    "subscription_sharing_user_not_eligible",
    "subscription_sharing_usage_limit_exceeded",
    "subscription_sharing_unsupported_capability",
    "subscription_sharing_route_not_supported",
    "subscription_sharing_invalid_user",
    "chatpass_v2_scope_not_authorized",
    "chatpass_v2_invalid_authorization_context",
    "chatgpt_session_changed",
];

/// Error codes that are transient on the same provider (bounded retry).
const TRANSIENT_POLICY_CODES: &[&str] = &[
    "subscription_sharing_usage_unavailable",
    "subscription_sharing_user_unavailable",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorClass {
    Terminal,
    Transient,
    Other,
}

fn classify_error_code(code: &str) -> ErrorClass {
    if TERMINAL_POLICY_CODES.contains(&code) {
        ErrorClass::Terminal
    } else if TRANSIENT_POLICY_CODES.contains(&code) {
        ErrorClass::Transient
    } else {
        ErrorClass::Other
    }
}

#[derive(Debug, Clone)]
pub struct OpenAiChatGptProvider {
    client: reqwest::Client,
    secret_store: SecretStore,
}

impl OpenAiChatGptProvider {
    pub fn new(client: reqwest::Client, secret_store: SecretStore) -> Self {
        Self {
            client,
            secret_store,
        }
    }

    async fn access_token(
        &self,
        force_refresh: bool,
    ) -> Result<chatgpt_oauth::ChatGptTokenRecord, GlossError> {
        chatgpt_oauth::ensure_valid_token(&self.secret_store, &self.client, force_refresh)
            .await
            .map_err(GlossError::from)
    }
}

/// Build the Responses API request body for a Gloss chat request.
pub fn build_responses_body(request: &ChatRequest) -> Value {
    let mut input: Vec<Value> = Vec::new();
    if let Some(system) = request
        .system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
    {
        input.push(json!({ "role": "developer", "content": system }));
    }
    for message in &request.messages {
        let role = if message.role == "system" {
            "developer"
        } else {
            message.role.as_str()
        };
        input.push(json!({ "role": role, "content": message.content }));
    }
    // Only the supported fields: model, input, stream, store. Sampling controls
    // and token caps are unsupported on this route and are never sent.
    json!({
        "model": request.model,
        "input": input,
        "stream": true,
        "store": false,
    })
}

/// Parse one Responses API SSE `data:` payload into a chat token.
///
/// Unknown lifecycle events are ignored; deltas yield text; `completed` is the
/// terminal marker; `incomplete`, `failed` and `error` are failures.
pub fn parse_responses_stream_event(data: &str) -> Result<Option<ChatToken>, GlossError> {
    if data == "[DONE]" {
        return Err(super::sse::protocol_error(
            PROVIDER,
            "ChatGPT stream ended without response.completed",
        ));
    }
    let value: Value = serde_json::from_str(data)
        .map_err(|_| super::sse::protocol_error(PROVIDER, "Invalid JSON in SSE event"))?;
    let event_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match event_type {
        "response.output_text.delta" => {
            let delta = value
                .get("delta")
                .and_then(Value::as_str)
                .ok_or_else(|| super::sse::protocol_error(PROVIDER, "delta event without text"))?;
            Ok(Some(ChatToken {
                token: delta.to_string(),
                done: false,
            }))
        }
        "response.completed" => Ok(Some(ChatToken {
            token: String::new(),
            done: true,
        })),
        "response.incomplete" => {
            let reason = value
                .pointer("/response/incomplete_details/reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            Err(super::sse::protocol_error(
                PROVIDER,
                &format!("ChatGPT response incomplete ({reason})"),
            ))
        }
        "response.failed" => {
            let code = value
                .pointer("/response/error/code")
                .and_then(Value::as_str)
                .unwrap_or("chatgpt_response_failed");
            let message = value
                .pointer("/response/error/message")
                .and_then(Value::as_str)
                .unwrap_or("ChatGPT response failed");
            Err(super::sse::protocol_error(
                PROVIDER,
                &format!("{} ({code})", super::sanitize_provider_error_body(message)),
            ))
        }
        "error" => {
            let code = value
                .get("code")
                .and_then(Value::as_str)
                .or_else(|| value.pointer("/error/code").and_then(Value::as_str))
                .unwrap_or("chatgpt_stream_error");
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| value.pointer("/error/message").and_then(Value::as_str))
                .unwrap_or("ChatGPT stream error");
            Err(super::sse::protocol_error(
                PROVIDER,
                &format!("{} ({code})", super::sanitize_provider_error_body(message)),
            ))
        }
        // Lifecycle / non-text events that carry no assistant text.
        "response.created"
        | "response.in_progress"
        | "response.output_item.added"
        | "response.output_item.done"
        | "response.content_part.added"
        | "response.content_part.done"
        | "response.output_text.done"
        | "response.refusal.delta"
        | "response.refusal.done"
        | "response.reasoning_summary_text.delta"
        | "response.reasoning_summary_text.done"
        | "response.reasoning_summary_part.added"
        | "response.reasoning_summary_part.done"
        | "" => Ok(None),
        _ => Ok(None),
    }
}

// Some local callers collect a single result even though SIWC requires SSE.
async fn collect_response(
    mut tokens: impl Stream<Item = Result<ChatToken, GlossError>> + Unpin,
) -> Result<ChatToken, GlossError> {
    let mut text = String::new();
    while let Some(token) = tokens.next().await {
        let token = token?;
        crate::chat_limits::append_response_token(&mut text, &token.token, PROVIDER)?;
        if token.done {
            return Ok(ChatToken {
                token: text,
                done: true,
            });
        }
    }
    Err(super::sse::protocol_error(
        PROVIDER,
        "ChatGPT stream ended without response.completed",
    ))
}

/// Parse the SIWC model catalog (`models[].slug`, `visibility == "list"`).
pub fn parse_model_catalog(body: &Value) -> Vec<ModelInfo> {
    let mut models = Vec::new();
    let Some(items) = body.get("models").and_then(Value::as_array) else {
        return models;
    };
    for item in items {
        if item.get("visibility").and_then(Value::as_str) != Some("list") {
            continue;
        }
        let Some(slug) = item
            .get("slug")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|slug| !slug.is_empty())
        else {
            continue;
        };
        let display_name = item
            .get("display_name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or(slug);
        models.push(ModelInfo {
            id: slug.to_string(),
            display_name: display_name.to_string(),
            provider: ProviderType::OpenAiChatGpt,
            parameter_size: None,
            context_window: None,
        });
    }
    models
}

fn policy_error(message: String) -> GlossError {
    GlossError::Provider {
        provider: PROVIDER.to_string(),
        source: anyhow::anyhow!(message),
    }
}

fn error_code_from_body(body: &Value) -> Option<String> {
    body.get("error")
        .and_then(|error| {
            error
                .get("code")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
        })
        .map(str::to_string)
        .or_else(|| body.get("code").and_then(Value::as_str).map(str::to_string))
}

impl OpenAiChatGptProvider {
    async fn send_response_request(
        &self,
        body: &Value,
        ctx: &LlmExecutionContext,
    ) -> Result<reqwest::Response, GlossError> {
        let url = format!("{BASE_URL}/responses");
        let mut force_refresh = false;
        let mut transient_attempts: u32 = 0;
        loop {
            ctx.check_cancelled(PROVIDER, "before_http_send")?;
            let token = self.access_token(force_refresh).await?;
            let send = self
                .client
                .post(&url)
                .bearer_auth(&token.access_token)
                .header("Content-Type", "application/json")
                .header("Accept", "text/event-stream")
                .json(body)
                .send();
            let response = tokio::select! {
                _ = ctx.cancellation.cancelled() => {
                    return Err(provider_cancelled_error(
                        PROVIDER,
                        "waiting_for_response_headers",
                        ctx.attempt_id.as_deref(),
                    ));
                }
                result = send => result.map_err(|error| GlossError::Provider {
                    provider: PROVIDER.to_string(),
                    source: error.into(),
                })?,
            };
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            if status == reqwest::StatusCode::UNAUTHORIZED && !force_refresh {
                force_refresh = true;
                continue;
            }
            let body_text = response.text().await.unwrap_or_default();
            let parsed: Value = serde_json::from_str(&body_text).unwrap_or(Value::Null);
            let code = error_code_from_body(&parsed);
            if status == reqwest::StatusCode::FORBIDDEN
                || code
                    .as_deref()
                    .is_some_and(|code| classify_error_code(code) == ErrorClass::Terminal)
            {
                return Err(policy_error(format!(
                    "ChatGPT plan usage blocked this request (HTTP {}, {}); no fallback was attempted.",
                    status.as_u16(),
                    code.as_deref().unwrap_or("forbidden")
                )));
            }
            let transient = status == reqwest::StatusCode::SERVICE_UNAVAILABLE
                || code
                    .as_deref()
                    .is_some_and(|code| classify_error_code(code) == ErrorClass::Transient);
            if transient && transient_attempts < MAX_TRANSIENT_RETRIES {
                transient_attempts += 1;
                tokio::time::sleep(Duration::from_millis(1500)).await;
                continue;
            }
            return Err(GlossError::Provider {
                provider: PROVIDER.to_string(),
                source: anyhow::anyhow!(
                    "HTTP {} ({})",
                    status.as_u16(),
                    super::sanitize_provider_error_body(&body_text)
                ),
            });
        }
    }
}

#[async_trait]
impl LlmProvider for OpenAiChatGptProvider {
    async fn list_models(&self) -> Result<Vec<ModelInfo>, GlossError> {
        let url = format!("{BASE_URL}/models");
        let mut force_refresh = false;
        loop {
            let token = self.access_token(force_refresh).await?;
            let response = self
                .client
                .get(&url)
                .bearer_auth(&token.access_token)
                .header("Accept", "application/json")
                .send()
                .await
                .map_err(|error| GlossError::Provider {
                    provider: PROVIDER.to_string(),
                    source: error.into(),
                })?;
            if response.status() == reqwest::StatusCode::UNAUTHORIZED && !force_refresh {
                force_refresh = true;
                continue;
            }
            if !response.status().is_success() {
                return Err(provider_http_failure(
                    PROVIDER,
                    response,
                    &LlmExecutionContext::uncancellable(),
                )
                .await);
            }
            let body = super::bounded_json_response(
                PROVIDER,
                response,
                &LlmExecutionContext::uncancellable(),
            )
            .await?;
            return Ok(parse_model_catalog(&body));
        }
    }

    async fn chat(
        &self,
        request: ChatRequest,
        ctx: LlmExecutionContext,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatToken, GlossError>> + Send>>, GlossError> {
        ctx.check_cancelled(PROVIDER, "before_request_build")?;
        let body = build_responses_body(&request);
        let response = self.send_response_request(&body, &ctx).await?;
        let tokens =
            super::sse::response_stream(response, ctx, PROVIDER, parse_responses_stream_event);
        if request.stream {
            return Ok(tokens);
        }
        Ok(Box::pin(stream::iter([
            Ok(collect_response(tokens).await?),
        ])))
    }

    async fn health_check(&self) -> Result<bool, GlossError> {
        Ok(self.list_models().await.is_ok())
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::OpenAiChatGpt
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{test_http, ChatMessage};

    fn request() -> ChatRequest {
        ChatRequest {
            model: "gpt-account-model".to_string(),
            system_prompt: Some("You are Gloss.".to_string()),
            messages: vec![
                ChatMessage {
                    role: "user".to_string(),
                    content: "hello".to_string(),
                    images: None,
                },
                ChatMessage {
                    role: "assistant".to_string(),
                    content: "hi".to_string(),
                    images: None,
                },
            ],
            max_tokens: 2048,
            temperature: 0.7,
            top_p: Some(0.9),
            top_k: Some(40),
            min_p: Some(0.05),
            repeat_penalty: Some(1.1),
            stream: true,
            num_ctx: Some(8192),
        }
    }

    #[test]
    fn responses_body_sends_full_history_developer_role_and_no_unsupported_fields() {
        let body = build_responses_body(&request());
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["store"], json!(false));
        assert_eq!(body["model"], json!("gpt-account-model"));
        let input = body["input"].as_array().expect("input array");
        assert_eq!(input.len(), 3);
        assert_eq!(input[0]["role"], json!("developer"));
        assert_eq!(input[0]["content"], json!("You are Gloss."));
        assert_eq!(input[1]["role"], json!("user"));
        assert_eq!(input[2]["role"], json!("assistant"));
        for unsupported in [
            "temperature",
            "top_p",
            "top_k",
            "max_tokens",
            "max_output_tokens",
            "metadata",
            "previous_response_id",
            "truncation",
            "user",
        ] {
            assert!(
                body.get(unsupported).is_none(),
                "{unsupported} must not be sent"
            );
        }
    }

    #[test]
    fn responses_body_maps_system_messages_to_developer() {
        let mut req = request();
        req.system_prompt = None;
        req.messages = vec![ChatMessage {
            role: "system".to_string(),
            content: "policy".to_string(),
            images: None,
        }];
        req.stream = false;
        let body = build_responses_body(&req);
        assert_eq!(body["input"][0]["role"], json!("developer"));
        assert_eq!(body["stream"], json!(true));
    }

    #[test]
    fn sse_delta_and_completed_are_the_token_and_terminal_markers() {
        let delta =
            parse_responses_stream_event(r#"{"type":"response.output_text.delta","delta":"Hel"}"#)
                .expect("delta parses")
                .expect("delta yields token");
        assert_eq!(delta.token, "Hel");
        assert!(!delta.done);
        let done = parse_responses_stream_event(
            r#"{"type":"response.completed","response":{"status":"completed"}}"#,
        )
        .expect("completed parses")
        .expect("completed yields token");
        assert!(done.done);
        assert!(parse_responses_stream_event(
            r#"{"type":"response.output_text.done","text":"Hel"}"#
        )
        .expect("lifecycle event")
        .is_none());
    }

    #[tokio::test]
    async fn responses_stream_requires_completed_after_a_delta() {
        let delta = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n";
        let cases = [
            (
                "data: {\"type\":\"response.completed\"}\n\ndata: [DONE]\n\n",
                None,
            ),
            ("data: [DONE]\n\n", Some("response.completed")),
            ("", Some("Unexpected EOF")),
            (
                "data: {\"type\":\"response.failed\"}\n\n",
                Some("ChatGPT response failed"),
            ),
            (
                "data: {\"type\":\"response.incomplete\"}\n\n",
                Some("ChatGPT response incomplete"),
            ),
        ];

        for (end, expected_error) in cases {
            let (url, server) =
                test_http::respond("200 OK", format!("{delta}{end}").into_bytes(), "").await;
            let response = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap()
                .get(url)
                .send()
                .await
                .unwrap();
            let mut tokens = crate::providers::sse::response_stream(
                response,
                LlmExecutionContext::uncancellable(),
                PROVIDER,
                parse_responses_stream_event,
            );
            let first = tokens.next().await.unwrap().unwrap();
            assert_eq!(first.token, "hello");
            assert!(!first.done);
            let terminal = tokens.next().await.unwrap();
            if let Some(message) = expected_error {
                assert!(terminal.unwrap_err().to_string().contains(message));
            } else {
                assert!(terminal.unwrap().done);
            }
            assert!(tokens.next().await.is_none());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn collected_response_requires_completion_and_preserves_output_limit() {
        let delta = |token: &str| {
            Ok(ChatToken {
                token: token.to_owned(),
                done: false,
            })
        };
        let completed = || {
            Ok(ChatToken {
                token: String::new(),
                done: true,
            })
        };
        let token = collect_response(stream::iter([delta("hello"), delta(" world"), completed()]))
            .await
            .unwrap();
        assert_eq!(token.token, "hello world");
        assert!(token.done);

        let error = collect_response(stream::iter([delta("partial")]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("response.completed"));

        let limit = "x".repeat(crate::chat_limits::MAX_CHAT_RESPONSE_BYTES);
        let error = collect_response(stream::iter([delta(&limit), delta("x"), completed()]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("response_byte_limit"));
    }

    #[test]
    fn sse_incomplete_failed_and_error_are_typed_failures() {
        let incomplete = parse_responses_stream_event(
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
        )
        .unwrap_err();
        assert!(incomplete.to_string().contains("incomplete"));
        let failed = parse_responses_stream_event(
            r#"{"type":"response.failed","response":{"error":{"code":"server_error","message":"boom"}}}"#,
        )
        .unwrap_err();
        assert!(failed.to_string().contains("server_error"));
        let error = parse_responses_stream_event(
            r#"{"type":"error","code":"rate_limit","message":"slow down"}"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("rate_limit"));
        assert!(parse_responses_stream_event("not json").is_err());
    }

    #[test]
    fn catalog_filters_to_visible_slugs() {
        let body = json!({
            "models": [
                {"slug": "gpt-5-codex", "display_name": "GPT-5 Codex", "visibility": "list"},
                {"slug": "hidden-model", "visibility": "hide"},
                {"slug": "", "visibility": "list"},
                {"display_name": "no slug", "visibility": "list"},
                {"slug": "gpt-5", "visibility": "list"}
            ]
        });
        let models = parse_model_catalog(&body);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gpt-5-codex");
        assert_eq!(models[0].display_name, "GPT-5 Codex");
        assert_eq!(models[0].provider, ProviderType::OpenAiChatGpt);
        assert_eq!(models[1].id, "gpt-5");
        assert_eq!(models[1].display_name, "gpt-5");
    }

    #[test]
    fn error_classification_keeps_policy_refusals_terminal() {
        assert_eq!(
            classify_error_code("subscription_sharing_usage_limit_exceeded"),
            ErrorClass::Terminal
        );
        assert_eq!(
            classify_error_code("subscription_sharing_usage_unavailable"),
            ErrorClass::Transient
        );
        assert_eq!(classify_error_code("server_error"), ErrorClass::Other);
        assert_eq!(
            error_code_from_body(&json!({"error": {"code": "something"}})).as_deref(),
            Some("something")
        );
    }
}
