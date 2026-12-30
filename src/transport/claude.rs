//! A Claude-compatible Messages client.
//!
//! [`ClaudeClient`] implements [`Transport`] against `POST /v1/messages`. It
//! sends a full conversation history (one or more role-tagged turns), plus any
//! declared [`ToolSpec`]s, and decodes one assistant reply. Message content is
//! sent and parsed as content blocks: images and signed thinking are retained,
//! `tool_use` blocks in a reply are decoded alongside text, and `tool_result`
//! blocks go out on a follow-up user turn. Streaming response assembly is
//! tested without a network via a fake [`HttpClient`].

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::config::{Credential, LegConfig, Provider};
use crate::error::{LegError, Result};
use crate::image_input::{MAX_IMAGE_REQUEST_BYTES, validate_message_image_limits};
use crate::model::{
    AssistantReply, ContentBlock, Message, StopReason, TokenUsage, ToolSpec, as_single_text,
    messages_for_model,
};
use crate::thinking::{ThinkingConfig, ThinkingRequest};
use crate::transport::http::{HttpCallOptions, HttpClient, UreqHttpClient};
use crate::transport::routes::{self, Clock, PreparedRequest, RouteAttempt, RouteState};
use crate::transport::sse::{SseDecoder, SseEvent};
use crate::transport::{
    CallPrompt, RetryPolicy, RetryingHttpClient, StreamEvent, Transport, TransportCall,
};

/// The Messages API version pinned by this client.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

/// A Claude-compatible Messages client over an arbitrary [`HttpClient`].
pub struct ClaudeClient<H: HttpClient> {
    config: LegConfig,
    http: H,
    tools: Vec<ToolSpec>,
    routes: RouteState,
}

impl ClaudeClient<RetryingHttpClient<UreqHttpClient>> {
    /// Creates a client that talks to the provider over real HTTP, using the
    /// timeout and retry policy from `config`.
    pub fn from_config(config: LegConfig) -> Self {
        let retry_policy = RetryPolicy::new(config.max_retries, config.retry_base_delay);
        let http = RetryingHttpClient::new(
            UreqHttpClient::with_timeouts(config.timeout, config.stream_idle_timeout),
            retry_policy,
        );
        Self::with_http(config, http)
    }
}

impl<H: HttpClient> ClaudeClient<H> {
    /// Creates a client over a caller-supplied [`HttpClient`].
    ///
    /// Used by tests to inject a fake transport; production code uses
    /// [`ClaudeClient::from_config`].
    pub fn with_http(config: LegConfig, http: H) -> Self {
        let routes = RouteState::new(routes::routes_from_config(&config));
        Self {
            config,
            http,
            tools: Vec::new(),
            routes,
        }
    }

    /// Sets the static tool list advertised on every request.
    ///
    /// An empty list (the default) omits the request's `tools` key entirely.
    pub fn with_tools(mut self, tools: Vec<ToolSpec>) -> Self {
        self.tools = tools;
        self
    }

    /// Replaces the clock the route cooldowns are measured against.
    ///
    /// Used by tests that need a cooldown to expire.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.routes = RouteState::with_clock(self.routes.routes().to_vec(), clock);
        self
    }

    /// The full Messages endpoint URL for the configured base URL.
    fn endpoint(&self) -> String {
        format!("{}/v1/messages", self.config.base_url.trim_end_matches('/'))
    }

    /// The route at `index`, when the transport has one.
    fn route_at(&self, index: usize) -> Result<&routes::Route> {
        self.routes
            .routes()
            .get(index)
            .ok_or_else(|| crate::error::LegError::Config(format!("unknown route index {index}")))
    }

    /// Builds the request for one route, with that route's model, credential,
    /// and thinking.
    fn prepare_request(
        &self,
        route: &routes::Route,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_tokens: u32,
        streaming: bool,
    ) -> Result<PreparedRequest> {
        // A route only accepts the thinking blocks its own model wrote.
        let filtered = messages_for_model(messages, &route.model);
        let body = build_request_body_with_stream_and_thinking(
            &route.model,
            max_tokens,
            &filtered,
            system_prompt,
            &self.tools,
            Some(&route.thinking),
            streaming,
        )?;
        let (auth_name, auth_value) = auth_header(&route.credential);
        Ok(PreparedRequest {
            url: self.endpoint(),
            headers: vec![
                (auth_name.to_string(), auth_value),
                (
                    "anthropic-version".to_string(),
                    ANTHROPIC_VERSION.to_string(),
                ),
                ("content-type".to_string(), "application/json".to_string()),
            ],
            body,
        })
    }

    /// Maps one route's HTTP response onto a reply or a terminal error.
    fn parse_route_response(
        route: &routes::Route,
        response: &crate::transport::http::HttpResponse,
        max_tokens: u32,
        has_images: bool,
    ) -> Result<AssistantReply> {
        parse_response(response.status, &response.body, max_tokens).map_err(|error| {
            error
                .classify_image_input_response(
                    Provider::Anthropic.as_str(),
                    &route.model,
                    has_images,
                    response.status,
                    &response.body,
                )
                .classify_image_input_rejection(
                    Provider::Anthropic.as_str(),
                    &route.model,
                    has_images,
                )
        })
    }

    /// Builds the wire request of one route for one planned request.
    fn build_route_request(
        &self,
        route: &routes::Route,
        request: &routes::RouteRequest,
        max_tokens: u32,
    ) -> Result<routes::RouteCall> {
        match request {
            routes::RouteRequest::Serving {
                messages,
                system_prompt,
                streaming,
            } => {
                let prompt = match system_prompt {
                    crate::transport::ServingPrompt::Configured => {
                        self.config.system_prompt.as_deref()
                    }
                    crate::transport::ServingPrompt::Explicit(prompt) => prompt.as_deref(),
                };
                Ok(routes::RouteCall {
                    prepared: self
                        .prepare_request(route, messages, prompt, max_tokens, *streaming)?,
                    streaming: *streaming,
                    max_tokens,
                    has_images: has_image_input(messages),
                })
            }
            routes::RouteRequest::Summary {
                messages,
                system_prompt,
                max_output_tokens,
            } => {
                // A route only accepts the thinking blocks its own model wrote.
                let filtered = messages_for_model(messages, &route.model);
                let body = build_request_body_with_stream_and_thinking(
                    &route.model,
                    *max_output_tokens,
                    &filtered,
                    system_prompt.as_deref(),
                    &[],
                    Some(&route.thinking),
                    false,
                )?;
                let (auth_name, auth_value) = auth_header(&route.credential);
                Ok(routes::RouteCall {
                    prepared: PreparedRequest {
                        url: self.endpoint(),
                        headers: vec![
                            (auth_name.to_string(), auth_value),
                            (
                                "anthropic-version".to_string(),
                                ANTHROPIC_VERSION.to_string(),
                            ),
                            ("content-type".to_string(), "application/json".to_string()),
                        ],
                        body,
                    },
                    streaming: false,
                    max_tokens: *max_output_tokens,
                    has_images: has_image_input(messages),
                })
            }
        }
    }

    /// Sends one prepared route request and maps its response onto a reply.
    fn send_route_request(
        &self,
        route: &routes::Route,
        call: &routes::RouteCall,
        stop_on_empty_pool: bool,
        on_stream_event: &mut Option<&mut dyn FnMut(StreamEvent) -> Result<()>>,
    ) -> RouteAttempt<AssistantReply> {
        let headers: Vec<(&str, &str)> = call
            .prepared
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        if !call.streaming {
            let http_call = self.http.post_json_with_attempts_and_options(
                &call.prepared.url,
                &headers,
                &call.prepared.body,
                HttpCallOptions { stop_on_empty_pool },
            );
            let attempts = http_call.attempts;
            return match http_call.result {
                Ok(response) => {
                    let result = Self::parse_route_response(
                        route,
                        &response,
                        call.max_tokens,
                        call.has_images,
                    );
                    let failure = routes::classify_route_failure(
                        &result,
                        response.status,
                        &response.body,
                        response.retry_after.clone(),
                    );
                    RouteAttempt {
                        result,
                        attempts,
                        failure,
                        content_started: false,
                    }
                }
                Err(error) => RouteAttempt {
                    result: Err(error),
                    attempts,
                    failure: None,
                    content_started: false,
                },
            };
        }

        let mut decoder = SseDecoder::default();
        let mut assembler = StreamAssembler {
            max_tokens: call.max_tokens,
            ..StreamAssembler::default()
        };
        let content_started = std::cell::Cell::new(false);
        let http_call = {
            let mut accept_event = |event: SseEvent| {
                if matches!(
                    event.name.as_str(),
                    "content_block_start" | "content_block_delta"
                ) {
                    content_started.set(true);
                }
                match on_stream_event.as_mut() {
                    Some(on_event) => assembler.accept(event, &mut **on_event),
                    None => assembler.accept(event, &mut |_| Ok(())),
                }
            };
            self.http.post_json_streaming_and_options(
                &call.prepared.url,
                &headers,
                &call.prepared.body,
                HttpCallOptions { stop_on_empty_pool },
                &mut |chunk| decoder.push(chunk, &mut accept_event),
            )
        };
        let attempts = http_call.attempts;
        match http_call.result {
            Err(error) => RouteAttempt {
                result: Err(error),
                attempts,
                failure: None,
                content_started: content_started.get(),
            },
            Ok(response) if (200..300).contains(&response.status) => {
                let result = {
                    let mut accept_event = |event| match on_stream_event.as_mut() {
                        Some(on_event) => assembler.accept(event, &mut **on_event),
                        None => assembler.accept(event, &mut |_| Ok(())),
                    };
                    decoder.finish(&mut accept_event)
                };
                let result = result.and_then(|()| assembler.finish());
                RouteAttempt {
                    result,
                    attempts,
                    failure: None,
                    content_started: content_started.get(),
                }
            }
            Ok(response) => {
                let result =
                    Self::parse_route_response(route, &response, call.max_tokens, call.has_images);
                let failure = routes::classify_route_failure(
                    &result,
                    response.status,
                    &response.body,
                    response.retry_after.clone(),
                );
                RouteAttempt {
                    result,
                    attempts,
                    failure,
                    content_started: content_started.get(),
                }
            }
        }
    }

    /// Sends one buffered conversation, reporting the route switches of the
    /// call as they happen.
    fn send_buffered(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        let max_tokens = self.config.max_tokens;
        let mut planner = routes::FixedRequestPlanner::new(routes::RouteRequest::Serving {
            messages: Arc::from(messages.to_vec()),
            system_prompt: crate::transport::ServingPrompt::Explicit(
                system_prompt.map(str::to_string),
            ),
            streaming: false,
        });
        let mut on_stream_event = None;
        routes::call_with_routes(
            &self.routes,
            &mut planner,
            |route, request| self.build_route_request(route, request, max_tokens),
            |route, call, stop_on_empty_pool| {
                self.send_route_request(route, call, stop_on_empty_pool, &mut on_stream_event)
            },
            on_switch,
        )
    }

    /// Sends one streaming conversation, reporting the route switches of the
    /// call as they happen.
    fn send_streamed(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        let max_tokens = self.config.max_tokens;
        let mut planner = routes::FixedRequestPlanner::new(routes::RouteRequest::Serving {
            messages: Arc::from(messages.to_vec()),
            system_prompt: crate::transport::ServingPrompt::Explicit(
                system_prompt.map(str::to_string),
            ),
            streaming: true,
        });
        let mut on_stream_event = Some(on_event);
        routes::call_with_routes(
            &self.routes,
            &mut planner,
            |route, request| self.build_route_request(route, request, max_tokens),
            |route, call, stop_on_empty_pool| {
                self.send_route_request(route, call, stop_on_empty_pool, &mut on_stream_event)
            },
            on_switch,
        )
    }

    /// Sends one bounded, tool-free summary request, reporting the route
    /// switches of the call as they happen.
    fn send_summary(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        let mut planner = routes::FixedRequestPlanner::new(routes::RouteRequest::Summary {
            messages: Arc::from(messages.to_vec()),
            system_prompt: system_prompt.map(str::to_string),
            max_output_tokens,
        });
        let mut on_stream_event = None;
        routes::call_with_routes(
            &self.routes,
            &mut planner,
            |route, request| self.build_route_request(route, request, self.config.max_tokens),
            |route, call, stop_on_empty_pool| {
                self.send_route_request(route, call, stop_on_empty_pool, &mut on_stream_event)
            },
            on_switch,
        )
    }
}

impl<H: HttpClient> Transport for ClaudeClient<H> {
    fn configured_system_prompt(&self) -> Option<&str> {
        self.config.system_prompt.as_deref()
    }

    fn has_fallback_routes(&self) -> bool {
        self.routes.routes().len() > 1
    }

    fn send_conversation(&self, messages: &[Message]) -> Result<AssistantReply> {
        self.send_conversation_with_attempts(messages).result
    }

    fn send_conversation_with_attempts(
        &self,
        messages: &[Message],
    ) -> TransportCall<AssistantReply> {
        self.send_conversation_with_system_prompt(messages, self.config.system_prompt.as_deref())
    }

    fn send_conversation_with_system_prompt(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
    ) -> TransportCall<AssistantReply> {
        self.send_buffered(messages, system_prompt, &mut |_| Ok(()))
    }

    fn send_conversation_with_switches(
        &self,
        messages: &[Message],
        prompt: CallPrompt<'_>,
        on_stream_event: Option<&mut dyn FnMut(StreamEvent) -> Result<()>>,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        let system_prompt = match prompt {
            CallPrompt::Configured => self.config.system_prompt.as_deref(),
            CallPrompt::Explicit(prompt) => prompt,
        };
        match on_stream_event {
            Some(on_event) => self.send_streamed(messages, system_prompt, on_event, on_switch),
            None => self.send_buffered(messages, system_prompt, on_switch),
        }
    }

    fn send_conversation_streaming_with_attempts(
        &self,
        messages: &[Message],
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        self.send_conversation_streaming_with_system_prompt(
            messages,
            self.config.system_prompt.as_deref(),
            on_event,
        )
    }

    fn send_conversation_streaming_with_system_prompt(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        self.send_streamed(messages, system_prompt, on_event, &mut |_| Ok(()))
    }

    fn estimate_input_bytes(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        streaming: bool,
    ) -> Result<usize> {
        // The guard must hold for every route the request could be served by,
        // so the largest route-specific body decides.
        let mut largest = 0;
        for route in self.routes.routes() {
            let body = self.prepare_request(
                route,
                messages,
                system_prompt,
                self.config.max_tokens,
                streaming,
            )?;
            largest = largest.max(body.body.len());
        }
        Ok(largest)
    }

    fn estimate_summary_input_bytes(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
    ) -> Result<usize> {
        let mut largest = 0;
        for route in self.routes.routes() {
            let filtered = messages_for_model(messages, &route.model);
            let body = build_request_body_with_stream_and_thinking(
                &route.model,
                max_output_tokens,
                &filtered,
                system_prompt,
                &[],
                Some(&route.thinking),
                false,
            )?;
            largest = largest.max(body.len());
        }
        Ok(largest)
    }

    fn estimate_route_input_bytes(
        &self,
        index: usize,
        messages: &[Message],
        system_prompt: Option<&str>,
        streaming: bool,
    ) -> Result<usize> {
        let route = self.route_at(index)?;
        let body = self.prepare_request(
            route,
            messages,
            system_prompt,
            self.config.max_tokens,
            streaming,
        )?;
        Ok(body.body.len())
    }

    fn estimate_route_summary_input_bytes(
        &self,
        index: usize,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
    ) -> Result<usize> {
        let route = self.route_at(index)?;
        let filtered = messages_for_model(messages, &route.model);
        let body = build_request_body_with_stream_and_thinking(
            &route.model,
            max_output_tokens,
            &filtered,
            system_prompt,
            &[],
            Some(&route.thinking),
            false,
        )?;
        Ok(body.len())
    }

    fn send_transaction(
        &self,
        planner: &mut dyn routes::RoutePlanner,
        on_stream_event: Option<&mut dyn FnMut(StreamEvent) -> Result<()>>,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        let max_tokens = self.config.max_tokens;
        let mut on_stream_event = on_stream_event;
        routes::call_with_routes(
            &self.routes,
            planner,
            |route, request| self.build_route_request(route, request, max_tokens),
            |route, call, stop_on_empty_pool| {
                self.send_route_request(route, call, stop_on_empty_pool, &mut on_stream_event)
            },
            on_switch,
        )
    }

    fn send_context_summary(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
    ) -> TransportCall<AssistantReply> {
        self.send_summary(messages, system_prompt, max_output_tokens, &mut |_| Ok(()))
    }

    fn send_context_summary_with_switches(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        self.send_summary(messages, system_prompt, max_output_tokens, on_switch)
    }
}

/// Maps the resolved [`Credential`] onto the wire-level auth header pair.
///
/// The credential is read from the already-resolved config (no env lookup
/// happens per request) and converted into the matching name/value pair;
/// bearer credentials use `Authorization`.
/// `ApiKey` -> `x-api-key`, `OAuth` -> `Authorization: Bearer <token>`.
///
/// Returns an owned value for the auth header so it can live on the caller's
/// stack frame and be borrowed into the `&[(&str, &str)]` slice that
/// `HttpClient::post_json` requires.
fn auth_header(credential: &Credential) -> (&'static str, String) {
    match credential {
        Credential::ApiKey(key) => ("x-api-key", key.clone()),
        Credential::OAuth(token) | Credential::Bearer(token) => {
            ("Authorization", format!("Bearer {token}"))
        }
    }
}

/// Serializes a Messages request body for `model` carrying `messages` in order.
///
/// Each turn's [`Role`](crate::model::Role) is emitted as its wire `role` value,
/// preserving order so multi-turn history reaches the provider intact. A turn
/// that is exactly one text block is sent as a bare `content` string; any other
/// turn (images, thinking, tool calls/results, or multiple blocks) is sent as
/// the block array.
/// When
/// `system_prompt` is `Some`, it is emitted as the request's `system` field;
/// `None` omits the field entirely. Likewise `tools` is emitted only when
/// non-empty, so a tool-less request is byte-identical to one built before tool
/// declarations existed.
#[cfg(test)]
fn build_request_body(
    model: &str,
    max_tokens: u32,
    messages: &[Message],
    system_prompt: Option<&str>,
    tools: &[ToolSpec],
) -> Result<String> {
    build_request_body_with_stream_and_thinking(
        model,
        max_tokens,
        messages,
        system_prompt,
        tools,
        None,
        false,
    )
}

fn build_request_body_with_stream_and_thinking(
    model: &str,
    max_tokens: u32,
    messages: &[Message],
    system_prompt: Option<&str>,
    tools: &[ToolSpec],
    thinking_config: Option<&ThinkingConfig>,
    stream: bool,
) -> Result<String> {
    crate::thinking::ensure_message_image_input_supported(Provider::Anthropic, model, messages)?;
    validate_message_image_limits(messages)?;
    let has_images = messages.iter().any(|message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. }))
    });
    let (thinking, output_config) =
        match thinking_config.and_then(|config| config.request(max_tokens)) {
            Some(ThinkingRequest::Effort(effort)) => (
                Some(ThinkingBlock {
                    kind: "adaptive",
                    budget_tokens: None,
                }),
                Some(OutputConfig { effort }),
            ),
            Some(ThinkingRequest::Budget(budget_tokens)) => (
                Some(ThinkingBlock {
                    kind: "enabled",
                    budget_tokens: Some(budget_tokens),
                }),
                None,
            ),
            None => (None, None),
        };
    let request = MessagesRequest {
        model,
        max_tokens,
        system: system_prompt,
        thinking,
        output_config,
        messages: messages
            .iter()
            .map(|message| RequestMessage {
                role: message.role.as_str(),
                content: match as_single_text(&message.content) {
                    Some(text) => RequestContent::Text(text),
                    None => RequestContent::Blocks(&message.content),
                },
            })
            .collect(),
        tools,
        stream: stream.then_some(true),
    };
    let body = serde_json::to_string(&request)
        .map_err(|err| LegError::Transport(format!("failed to serialize request: {err}")))?;
    if has_images && body.len() > MAX_IMAGE_REQUEST_BYTES {
        return Err(LegError::Usage(
            "serialized image request exceeds the 32 MB Messages API request limit".to_string(),
        ));
    }
    Ok(body)
}

fn has_image_input(messages: &[Message]) -> bool {
    messages.iter().any(|message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. }))
    })
}

/// Maps an HTTP status and body onto an [`AssistantReply`] or [`LegError`].
///
/// 2xx responses are decoded into a reply; non-2xx statuses become the matching
/// explicit error variant, surfacing the provider's message and optional
/// error type rather than hiding the failure. A `rate_limit_error` is
/// rate-limited regardless of HTTP status.
fn parse_response(status: u16, body: &str, max_tokens: u32) -> Result<AssistantReply> {
    if (200..300).contains(&status) {
        return parse_success(body, max_tokens);
    }

    if let Some(error) = super::html_error(status, body) {
        return Err(error);
    }
    let (error_type, message) = extract_error_details(body);
    if error_type.as_deref() == Some("rate_limit_error") || status == 429 {
        return Err(LegError::RateLimited(error_message_with_type(
            error_type.as_deref(),
            message,
        )));
    }

    Err(match status {
        401 => LegError::Auth(error_message_with_type(error_type.as_deref(), message)),
        500..=599 => LegError::Server {
            status,
            error_type,
            message,
        },
        _ => LegError::Api {
            status,
            error_type,
            message,
        },
    })
}

/// Decodes a successful Messages response into an [`AssistantReply`].
///
/// Supported content blocks are kept in order; unknown block types are
/// skipped so a newer provider shape still decodes. The provider's optional
/// terminal reason is retained as a [`StopReason`]. A body that fails to
/// decode, a malformed supported block, or a reply with neither non-empty
/// text nor a tool call is a [`LegError::Decode`], except a token-limited
/// reply, which carries its stop reason in [`LegError::TokenLimit`].
fn parse_success(body: &str, max_tokens: u32) -> Result<AssistantReply> {
    let response: MessagesResponse = serde_json::from_str(body)
        .map_err(|err| LegError::Decode(format!("malformed Messages response: {err}")))?;

    let stop_reason = response.stop_reason;
    let mut content = Vec::new();
    for block in response.content {
        match block.get("type").and_then(serde_json::Value::as_str) {
            Some("text") | Some("image") | Some("thinking") | Some("tool_use") => {
                let block: ContentBlock = serde_json::from_value(block).map_err(|err| {
                    LegError::Decode(format!("malformed response content block: {err}"))
                })?;
                content.push(block);
            }
            _ => {}
        }
    }

    let has_tool_use = content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolUse { .. }));
    let has_text = content
        .iter()
        .any(|block| matches!(block, ContentBlock::Text { text } if !text.is_empty()));
    if !has_text && !has_tool_use {
        if let Some(reason) = stop_reason.as_deref()
            && reason == "max_tokens"
        {
            return Err(LegError::token_limit_reply(max_tokens, reason));
        }
        return Err(LegError::Decode(
            "response contained no assistant text or tool call".to_string(),
        ));
    }

    // A missing `usage` block (or a missing field within it) is recorded as
    // `None`, not an error — usage is observability, never a decode failure.
    let usage = response
        .usage
        .map_or_else(TokenUsage::default, |u| TokenUsage {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
        });

    Ok(AssistantReply::from_blocks(
        content,
        usage,
        stop_reason.as_deref().map(StopReason::from_wire),
    ))
}

struct PartialContentBlock {
    value: serde_json::Value,
    partial_json: String,
}

#[derive(Default)]
struct StreamAssembler {
    started: bool,
    stopped: bool,
    blocks: BTreeMap<usize, PartialContentBlock>,
    completed: BTreeMap<usize, Option<ContentBlock>>,
    usage: TokenUsage,
    stop_reason: Option<StopReason>,
    max_tokens: u32,
}

impl StreamAssembler {
    fn accept(
        &mut self,
        event: SseEvent,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        if event.name == "ping" {
            return on_event(StreamEvent::Ping);
        }
        if event.name == "error" {
            let (error_type, message) = extract_error_details(&event.data);
            on_event(StreamEvent::Error {
                error_type: error_type.clone(),
                message: message.clone(),
            })?;
            return Err(stream_error(error_type, message));
        }
        if !matches!(
            event.name.as_str(),
            "message_start"
                | "content_block_start"
                | "content_block_delta"
                | "content_block_stop"
                | "message_delta"
                | "message_stop"
        ) {
            return on_event(StreamEvent::Unknown {
                name: event.name,
                data: event.data,
            });
        }

        let data: serde_json::Value = serde_json::from_str(&event.data).map_err(|error| {
            LegError::Decode(format!("malformed {} SSE event: {error}", event.name))
        })?;
        if let Some(event_type) = data.get("type").and_then(serde_json::Value::as_str)
            && event_type != event.name
        {
            return Err(LegError::Decode(format!(
                "SSE event {:?} contained type {event_type:?}",
                event.name
            )));
        }

        match event.name.as_str() {
            "message_start" => {
                if self.started || self.stopped {
                    return Err(LegError::Decode(
                        "duplicate message_start in SSE stream".to_string(),
                    ));
                }
                let message = data.get("message").ok_or_else(|| {
                    LegError::Decode("message_start event omitted message".to_string())
                })?;
                self.started = true;
                self.merge_usage(message.get("usage"))?;
                on_event(StreamEvent::MessageStart { data })
            }
            "content_block_start" => {
                self.ensure_message_open()?;
                let index = event_index(&data)?;
                let content_block = data.get("content_block").ok_or_else(|| {
                    LegError::Decode("content_block_start omitted content_block".to_string())
                })?;
                if self.blocks.contains_key(&index) || self.completed.contains_key(&index) {
                    return Err(LegError::Decode(format!(
                        "duplicate content block index {index}"
                    )));
                }
                self.blocks.insert(
                    index,
                    PartialContentBlock {
                        value: content_block.clone(),
                        partial_json: String::new(),
                    },
                );
                on_event(StreamEvent::ContentBlockStart {
                    index,
                    content_block: content_block.clone(),
                })
            }
            "content_block_delta" => {
                self.ensure_message_open()?;
                let index = event_index(&data)?;
                let delta = data.get("delta").ok_or_else(|| {
                    LegError::Decode("content_block_delta omitted delta".to_string())
                })?;
                let block = self.blocks.get_mut(&index).ok_or_else(|| {
                    LegError::Decode(format!(
                        "content_block_delta referenced unopened block {index}"
                    ))
                })?;
                apply_content_delta(block, delta)?;
                on_event(StreamEvent::ContentBlockDelta {
                    index,
                    delta: delta.clone(),
                })
            }
            "content_block_stop" => {
                self.ensure_message_open()?;
                let index = event_index(&data)?;
                let block = self.blocks.remove(&index).ok_or_else(|| {
                    LegError::Decode(format!(
                        "content_block_stop referenced unopened block {index}"
                    ))
                })?;
                let content = finish_content_block(block)?;
                self.completed.insert(index, content);
                on_event(StreamEvent::ContentBlockStop { index })
            }
            "message_delta" => {
                self.ensure_message_open()?;
                self.merge_usage(data.get("usage"))?;
                if let Some(reason) = data.pointer("/delta/stop_reason")
                    && !reason.is_null()
                {
                    let reason = reason.as_str().ok_or_else(|| {
                        LegError::Decode("message_delta stop_reason was not text".to_string())
                    })?;
                    self.stop_reason = Some(StopReason::from_wire(reason));
                }
                on_event(StreamEvent::MessageDelta { data })
            }
            "message_stop" => {
                self.ensure_message_open()?;
                if !self.blocks.is_empty() {
                    return Err(LegError::Decode(
                        "message_stop arrived before all content blocks stopped".to_string(),
                    ));
                }
                self.stopped = true;
                on_event(StreamEvent::MessageStop)
            }
            _ => on_event(StreamEvent::Unknown {
                name: event.name,
                data: event.data,
            }),
        }
    }

    fn ensure_message_open(&self) -> Result<()> {
        if !self.started {
            return Err(LegError::Decode(
                "SSE event arrived before message_start".to_string(),
            ));
        }
        if self.stopped {
            return Err(LegError::Decode(
                "SSE event arrived after message_stop".to_string(),
            ));
        }
        Ok(())
    }

    fn merge_usage(&mut self, usage: Option<&serde_json::Value>) -> Result<()> {
        let Some(usage) = usage.filter(|value| !value.is_null()) else {
            return Ok(());
        };
        let usage: UsageBlock = serde_json::from_value(usage.clone())
            .map_err(|error| LegError::Decode(format!("malformed stream usage: {error}")))?;
        self.usage.input_tokens = usage.input_tokens.or(self.usage.input_tokens);
        self.usage.output_tokens = usage.output_tokens.or(self.usage.output_tokens);
        Ok(())
    }

    fn finish(self) -> Result<AssistantReply> {
        if !self.started {
            return Err(LegError::Decode(
                "SSE stream ended before message_start".to_string(),
            ));
        }
        if !self.stopped {
            return Err(LegError::Decode(
                "SSE stream ended before message_stop".to_string(),
            ));
        }
        if !self.blocks.is_empty() {
            return Err(LegError::Decode(
                "SSE stream ended with an open content block".to_string(),
            ));
        }

        let content: Vec<ContentBlock> = self.completed.into_values().flatten().collect();
        let has_tool_use = content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolUse { .. }));
        let has_text = content
            .iter()
            .any(|block| matches!(block, ContentBlock::Text { text } if !text.is_empty()));
        if !has_text && !has_tool_use {
            if let Some(reason @ StopReason::MaxTokens) = self.stop_reason.as_ref() {
                return Err(LegError::token_limit_reply(
                    self.max_tokens,
                    reason.as_str(),
                ));
            }
            return Err(LegError::Decode(
                "response contained no assistant text or tool call".to_string(),
            ));
        }

        Ok(AssistantReply::from_blocks(
            content,
            self.usage,
            self.stop_reason,
        ))
    }
}

fn event_index(data: &serde_json::Value) -> Result<usize> {
    data.get("index")
        .and_then(serde_json::Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .ok_or_else(|| LegError::Decode("SSE content-block event omitted index".to_string()))
}

fn apply_content_delta(block: &mut PartialContentBlock, delta: &serde_json::Value) -> Result<()> {
    let block_type = block.value.get("type").and_then(serde_json::Value::as_str);
    if !matches!(block_type, Some("text" | "tool_use" | "thinking")) {
        return Ok(());
    }
    let delta_type = delta
        .get("type")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| LegError::Decode("content delta omitted type".to_string()))?;
    match delta_type {
        "text_delta" => {
            require_block_type(block, "text", delta_type)?;
            let text = delta
                .get("text")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| LegError::Decode("text_delta omitted text".to_string()))?;
            append_block_string(&mut block.value, "text", text)
        }
        "input_json_delta" => {
            require_block_type(block, "tool_use", delta_type)?;
            let partial_json = delta
                .get("partial_json")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    LegError::Decode("input_json_delta omitted partial_json".to_string())
                })?;
            block.partial_json.push_str(partial_json);
            Ok(())
        }
        "thinking_delta" => {
            require_block_type(block, "thinking", delta_type)?;
            let thinking = delta
                .get("thinking")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| LegError::Decode("thinking_delta omitted thinking".to_string()))?;
            append_block_string(&mut block.value, "thinking", thinking)
        }
        "signature_delta" => {
            require_block_type(block, "thinking", delta_type)?;
            let signature = delta
                .get("signature")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| LegError::Decode("signature_delta omitted signature".to_string()))?;
            append_block_string(&mut block.value, "signature", signature)
        }
        _ => Ok(()),
    }
}

fn require_block_type(block: &PartialContentBlock, expected: &str, delta_type: &str) -> Result<()> {
    if block.value.get("type").and_then(serde_json::Value::as_str) == Some(expected) {
        Ok(())
    } else {
        Err(LegError::Decode(format!(
            "{delta_type} referenced a non-{expected} content block"
        )))
    }
}

fn append_block_string(block: &mut serde_json::Value, field: &str, suffix: &str) -> Result<()> {
    let current = match block.get(field) {
        Some(serde_json::Value::String(value)) => value.clone(),
        None => String::new(),
        _ => {
            return Err(LegError::Decode(format!(
                "content block field {field:?} was not text"
            )));
        }
    };
    let object = block
        .as_object_mut()
        .ok_or_else(|| LegError::Decode("content block start was not an object".to_string()))?;
    object.insert(
        field.to_string(),
        serde_json::Value::String(format!("{current}{suffix}")),
    );
    Ok(())
}

fn finish_content_block(mut block: PartialContentBlock) -> Result<Option<ContentBlock>> {
    let block_type = block
        .value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    if block_type.as_deref() == Some("tool_use") && !block.partial_json.is_empty() {
        let input = serde_json::from_str(&block.partial_json).map_err(|error| {
            LegError::Decode(format!("malformed tool-use input JSON delta: {error}"))
        })?;
        block
            .value
            .as_object_mut()
            .ok_or_else(|| {
                LegError::Decode("tool-use content block was not an object".to_string())
            })?
            .insert("input".to_string(), input);
    }

    match block_type.as_deref() {
        Some("text" | "image" | "thinking" | "tool_use") => serde_json::from_value(block.value)
            .map(Some)
            .map_err(|error| {
                LegError::Decode(format!("malformed streamed content block: {error}"))
            }),
        _ => Ok(None),
    }
}

fn stream_error(error_type: Option<String>, message: String) -> LegError {
    match error_type.as_deref() {
        Some("rate_limit_error") => {
            LegError::RateLimited(error_message_with_type(error_type.as_deref(), message))
        }
        Some("authentication_error") => {
            LegError::Auth(error_message_with_type(error_type.as_deref(), message))
        }
        _ => LegError::ProviderStream {
            error_type,
            message,
        },
    }
}

/// Pulls the provider error type and `error.message` out of a Claude error
/// body, falling back to the raw body (trimmed) when it is unparseable.
fn extract_error_details(body: &str) -> (Option<String>, String) {
    if let Ok(parsed) = serde_json::from_str::<ErrorResponse>(body) {
        return (parsed.error.error_type, parsed.error.message);
    }
    let trimmed = body.trim();
    let message = if trimmed.is_empty() {
        "no response body".to_string()
    } else {
        trimmed.to_string()
    };
    (None, message)
}

fn error_message_with_type(error_type: Option<&str>, message: String) -> String {
    match error_type {
        Some(error_type) => format!("{error_type}: {message}"),
        None => message,
    }
}

#[derive(Serialize)]
struct MessagesRequest<'a> {
    model: &'a str,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig>,
    messages: Vec<RequestMessage<'a>>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    tools: &'a [ToolSpec],
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
}

#[derive(Serialize)]
struct ThinkingBlock {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_tokens: Option<u32>,
}

#[derive(Serialize)]
struct OutputConfig {
    effort: String,
}

#[derive(Serialize)]
struct RequestMessage<'a> {
    role: &'a str,
    content: RequestContent<'a>,
}

/// A request turn's `content`: the Messages API accepts either a bare string
/// or an array of content blocks.
#[derive(Serialize)]
#[serde(untagged)]
enum RequestContent<'a> {
    Text(&'a str),
    Blocks(&'a [ContentBlock]),
}

#[derive(Deserialize)]
struct MessagesResponse {
    /// Raw blocks, filtered by `type` in [`parse_success`] so unknown block
    /// types are skipped rather than failing the decode.
    #[serde(default)]
    content: Vec<serde_json::Value>,
    #[serde(default)]
    usage: Option<UsageBlock>,
    #[serde(default)]
    /// Provider terminal state, such as `end_turn` or `max_tokens`.
    stop_reason: Option<String>,
}

/// The provider's `usage` object. Each count is optional so a partial or absent
/// block degrades to `None` per field rather than failing the decode.
#[derive(Deserialize)]
struct UsageBlock {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct ErrorResponse {
    error: ErrorDetail,
}

#[derive(Deserialize)]
struct ErrorDetail {
    #[serde(default, rename = "type")]
    error_type: Option<String>,
    message: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Credential, DEFAULT_MAX_TOKENS};
    use crate::events::{ExchangeMeta, Outcome};
    use crate::message::{MessageEnvelope, MessageKind};
    use crate::model::{Prompt, Role};
    use crate::participant::{LocalParticipant, Participant};
    use crate::tools::{ContextTurn, ToolLoop, ToolRegistry};
    use crate::transport::{RetryPolicy, RetryingHttpClient};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::time::Duration;

    /// A fake transport that records the last request and returns a canned
    /// response.
    struct FakeHttp {
        status: u16,
        body: String,
        last_url: RefCell<Option<String>>,
        last_headers: RefCell<Vec<(String, String)>>,
        last_body: RefCell<Option<String>>,
    }

    impl FakeHttp {
        fn new(status: u16, body: &str) -> Self {
            Self {
                status,
                body: body.to_string(),
                last_url: RefCell::new(None),
                last_headers: RefCell::new(Vec::new()),
                last_body: RefCell::new(None),
            }
        }
    }

    impl HttpClient for FakeHttp {
        fn post_json(
            &self,
            url: &str,
            headers: &[(&str, &str)],
            body: &str,
        ) -> Result<crate::transport::http::HttpResponse> {
            *self.last_url.borrow_mut() = Some(url.to_string());
            *self.last_headers.borrow_mut() = headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            *self.last_body.borrow_mut() = Some(body.to_string());
            Ok(crate::transport::http::HttpResponse {
                status: self.status,
                body: self.body.clone(),
                retry_after: None,
            })
        }

        fn post_json_streaming(
            &self,
            url: &str,
            headers: &[(&str, &str)],
            body: &str,
            on_chunk: &mut dyn FnMut(&[u8]) -> Result<()>,
        ) -> crate::transport::http::HttpCall {
            let result = self.post_json(url, headers, body).and_then(|response| {
                if (200..300).contains(&response.status) {
                    for chunk in response.body.as_bytes().chunks(7) {
                        on_chunk(chunk)?;
                    }
                    Ok(crate::transport::http::HttpResponse {
                        body: String::new(),
                        ..response
                    })
                } else {
                    Ok(response)
                }
            });
            crate::transport::http::HttpCall::new(result, 1)
        }
    }

    struct ScriptedHttp {
        responses: RefCell<VecDeque<(u16, String)>>,
        calls: Rc<Cell<usize>>,
    }

    impl ScriptedHttp {
        fn new(responses: Vec<(u16, String)>, calls: Rc<Cell<usize>>) -> Self {
            Self {
                responses: RefCell::new(responses.into()),
                calls,
            }
        }
    }

    impl HttpClient for ScriptedHttp {
        fn post_json(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
            _body: &str,
        ) -> Result<crate::transport::http::HttpResponse> {
            self.calls.set(self.calls.get() + 1);
            let Some((status, body)) = self.responses.borrow_mut().pop_front() else {
                return Err(LegError::Transport(
                    "scripted HTTP response queue exhausted".to_string(),
                ));
            };
            Ok(crate::transport::http::HttpResponse {
                status,
                body,
                retry_after: None,
            })
        }
    }

    fn sse_event(name: &str, data: serde_json::Value) -> String {
        format!(
            "event: {name}\ndata: {}\n\n",
            serde_json::to_string(&data).expect("serializes SSE event")
        )
    }

    fn config_with(base_url: &str, model: &str) -> LegConfig {
        config_with_credential(
            base_url,
            model,
            Credential::ApiKey("secret-key".to_string()),
        )
    }

    fn config_with_credential(base_url: &str, model: &str, credential: Credential) -> LegConfig {
        LegConfig {
            provider: crate::config::Provider::Anthropic,
            credential,
            base_url: base_url.to_string(),
            openai_responses_url: None,
            openai_flavor: crate::config::OpenAiFlavor::Api,
            model: model.to_string(),
            timeout: Duration::from_secs(60),
            stream_idle_timeout: Duration::from_secs(120),
            bash_timeout_secs: crate::config::DEFAULT_BASH_TIMEOUT_SECS,
            max_tokens: DEFAULT_MAX_TOKENS,
            thinking: crate::thinking::ThinkingConfig::disabled(),
            context_budget: None,
            context_reserve_tokens: None,
            context_keep_recent_tokens: None,
            context_policy: None,
            fallback_routes: Vec::new(),
            max_retries: crate::config::DEFAULT_MAX_RETRIES,
            retry_base_delay: Duration::from_millis(crate::config::DEFAULT_RETRY_BASE_DELAY_MS),
            max_tool_rounds: None,
            system_prompt: None,
            pre_tool_hook: None,
            hooks: crate::hooks::HookSet::default(),
        }
    }

    const SUCCESS_BODY: &str = r#"{
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "Hello there"}],
        "stop_reason": "end_turn"
    }"#;

    #[test]
    fn extracts_assistant_text_from_valid_response() {
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, SUCCESS_BODY),
        );
        let reply = client.send(&Prompt::new("hi")).expect("should succeed");
        assert_eq!(reply.text, "Hello there");
        assert_eq!(reply.stop_reason, Some(StopReason::EndTurn));
    }

    #[test]
    fn streaming_assembles_a_reply_identical_to_the_buffered_path() {
        let mut stream = String::new();
        stream.push_str(&sse_event(
            "message_start",
            serde_json::json!({
                "type": "message_start",
                "message": {
                    "id": "msg_1",
                    "usage": {"input_tokens": 12, "output_tokens": 0}
                }
            }),
        ));
        stream.push_str("event: ping\ndata: {}\n\n");
        stream.push_str("event: future_event\ndata: provider extension\n\n");
        stream.push_str(&sse_event(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "thinking", "thinking": ""}
            }),
        ));
        stream.push_str(&sse_event(
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "private"}
            }),
        ));
        stream.push_str(&sse_event(
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "signature_delta", "signature": "sig+/="}
            }),
        ));
        stream.push_str(&sse_event(
            "content_block_stop",
            serde_json::json!({"type": "content_block_stop", "index": 0}),
        ));
        stream.push_str(&sse_event(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start",
                "index": 1,
                "content_block": {"type": "text", "text": ""}
            }),
        ));
        for text in ["read ", "notes"] {
            stream.push_str(&sse_event(
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": {"type": "text_delta", "text": text}
                }),
            ));
        }
        stream.push_str(&sse_event(
            "content_block_stop",
            serde_json::json!({"type": "content_block_stop", "index": 1}),
        ));
        stream.push_str(&sse_event(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start",
                "index": 2,
                "content_block": {
                    "type": "tool_use",
                    "id": "toolu_1",
                    "name": "read",
                    "input": {}
                }
            }),
        ));
        for partial_json in ["{\"path\":\"", "notes.txt\"}"] {
            stream.push_str(&sse_event(
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta",
                    "index": 2,
                    "delta": {"type": "input_json_delta", "partial_json": partial_json}
                }),
            ));
        }
        stream.push_str(&sse_event(
            "content_block_stop",
            serde_json::json!({"type": "content_block_stop", "index": 2}),
        ));
        stream.push_str(&sse_event(
            "message_delta",
            serde_json::json!({
                "type": "message_delta",
                "delta": {"stop_reason": "tool_use", "stop_sequence": null},
                "usage": {"output_tokens": 34}
            }),
        ));
        stream.push_str(&sse_event(
            "message_stop",
            serde_json::json!({"type": "message_stop"}),
        ));

        let buffered = r#"{
            "content": [
                {"type": "thinking", "thinking": "private", "signature": "sig+/="},
                {"type": "text", "text": "read notes"},
                {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "notes.txt"}}
            ],
            "usage": {"input_tokens": 12, "output_tokens": 34},
            "stop_reason": "tool_use"
        }"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, &stream),
        );
        let mut events = Vec::new();
        let call = client.send_conversation_streaming_with_attempts(
            &[Message::user("inspect")],
            &mut |event| {
                events.push(event);
                Ok(())
            },
        );

        let reply = call.result.expect("stream assembles a reply");
        assert_eq!(call.attempts, 1);
        assert_eq!(
            reply,
            parse_success(buffered, DEFAULT_MAX_TOKENS).expect("buffered reply decodes")
        );
        assert_eq!(reply.text, "read notes");
        assert!(matches!(
            events.first(),
            Some(StreamEvent::MessageStart { .. })
        ));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Ping))
        );
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Unknown { name, data }
                if name == "future_event" && data == "provider extension"
        )));
        assert!(matches!(events.last(), Some(StreamEvent::MessageStop)));
        let text_deltas: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ContentBlockDelta { delta, .. }
                    if delta.get("type").and_then(serde_json::Value::as_str)
                        == Some("text_delta") =>
                {
                    delta.get("text").and_then(serde_json::Value::as_str)
                }
                _ => None,
            })
            .collect();
        assert_eq!(text_deltas, ["read ", "notes"]);

        let sent: serde_json::Value =
            serde_json::from_str(client.http.last_body.borrow().as_deref().unwrap())
                .expect("stream request is JSON");
        assert_eq!(sent["stream"], true);
    }

    #[test]
    fn streaming_provider_error_is_emitted_and_returned() {
        let mut stream = String::new();
        stream.push_str(&sse_event(
            "message_start",
            serde_json::json!({
                "type": "message_start",
                "message": {"usage": {"input_tokens": 3}}
            }),
        ));
        stream.push_str(&sse_event(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "text", "text": ""}
            }),
        ));
        stream.push_str(&sse_event(
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "partial"}
            }),
        ));
        stream.push_str(&sse_event(
            "error",
            serde_json::json!({
                "type": "error",
                "error": {"type": "api_error", "message": "generation failed"}
            }),
        ));
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, &stream),
        );
        let mut events = Vec::new();
        let call = client.send_conversation_streaming_with_attempts(
            &[Message::user("inspect")],
            &mut |event| {
                events.push(event);
                Ok(())
            },
        );

        assert!(matches!(
            call.result,
            Err(LegError::ProviderStream {
                error_type: Some(ref error_type),
                ref message,
            }) if error_type == "api_error" && message == "generation failed"
        ));
        assert!(matches!(
            events.last(),
            Some(StreamEvent::Error {
                error_type: Some(error_type),
                message
            }) if error_type == "api_error" && message == "generation failed"
        ));
    }

    #[test]
    fn decodes_max_tokens_stop_reason_without_rejecting_reply() {
        let body = r#"{
            "content": [{"type": "text", "text": "unfinished"}],
            "stop_reason": "max_tokens"
        }"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, body),
        );

        let reply = client.send(&Prompt::new("hi")).expect("should succeed");

        assert_eq!(reply.text, "unfinished");
        assert_eq!(reply.stop_reason, Some(StopReason::MaxTokens));
    }

    #[test]
    fn thinking_only_max_tokens_json_reply_has_dedicated_error() {
        let body = r#"{
            "content": [{"type": "thinking", "thinking": "private", "signature": "sig"}],
            "stop_reason": "max_tokens"
        }"#;
        let mut config = config_with("https://api.anthropic.com", "claude-sonnet-4-6");
        config.max_tokens = 1024;
        let client = ClaudeClient::with_http(config, FakeHttp::new(200, body));

        let error = client.send(&Prompt::new("hi")).unwrap_err();

        assert!(matches!(
            error,
            LegError::TokenLimit {
                max_tokens: 1024,
                ref stop_reason,
            } if stop_reason == "max_tokens"
        ));
        assert_eq!(error.kind(), "decode");
        assert_eq!(error.stop_reason(), Some("max_tokens"));
        assert_eq!(
            error.to_string(),
            "response decode error: reply hit max_tokens (1024) before producing text or a tool call; raise LEG_MAX_TOKENS"
        );
    }

    #[test]
    fn thinking_only_max_tokens_sse_reply_has_dedicated_error() {
        let mut stream = String::new();
        stream.push_str(&sse_event(
            "message_start",
            serde_json::json!({
                "type": "message_start",
                "message": {"usage": {"input_tokens": 1}}
            }),
        ));
        stream.push_str(&sse_event(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "thinking", "thinking": "", "signature": "sig"}
            }),
        ));
        stream.push_str(&sse_event(
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "private"}
            }),
        ));
        stream.push_str(&sse_event(
            "content_block_stop",
            serde_json::json!({"type": "content_block_stop", "index": 0}),
        ));
        stream.push_str(&sse_event(
            "message_delta",
            serde_json::json!({
                "type": "message_delta",
                "delta": {"stop_reason": "max_tokens", "stop_sequence": null}
            }),
        ));
        stream.push_str(&sse_event(
            "message_stop",
            serde_json::json!({"type": "message_stop"}),
        ));

        let mut config = config_with("https://api.anthropic.com", "claude-sonnet-4-6");
        config.max_tokens = 1024;
        let client = ClaudeClient::with_http(config, FakeHttp::new(200, &stream));
        let call = client
            .send_conversation_streaming_with_attempts(&[Message::user("hi")], &mut |_| Ok(()));

        let error = call.result.unwrap_err();
        assert_eq!(call.attempts, 1);
        assert!(matches!(
            error,
            LegError::TokenLimit {
                max_tokens: 1024,
                ref stop_reason,
            } if stop_reason == "max_tokens"
        ));
    }

    #[test]
    fn success_without_stop_reason_remains_backward_compatible() {
        let body = r#"{
            "content": [{"type": "text", "text": "complete enough"}]
        }"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, body),
        );

        let reply = client.send(&Prompt::new("hi")).expect("should succeed");

        assert_eq!(reply.text, "complete enough");
        assert_eq!(reply.stop_reason, None);
    }

    #[test]
    fn decodes_token_usage_from_response() {
        let body = r#"{
            "content": [{"type": "text", "text": "hi"}],
            "usage": {"input_tokens": 12, "output_tokens": 34}
        }"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, body),
        );
        let reply = client.send(&Prompt::new("hi")).expect("should succeed");
        assert_eq!(reply.usage.input_tokens, Some(12));
        assert_eq!(reply.usage.output_tokens, Some(34));
    }

    #[test]
    fn success_without_usage_block_records_absent_tokens() {
        // SUCCESS_BODY carries no `usage`: the reply still succeeds and usage is
        // recorded as unknown (None), never a decode error.
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, SUCCESS_BODY),
        );
        let reply = client.send(&Prompt::new("hi")).expect("should succeed");
        assert_eq!(reply.text, "Hello there");
        assert_eq!(reply.usage.input_tokens, None);
        assert_eq!(reply.usage.output_tokens, None);
    }

    #[test]
    fn partial_usage_block_records_present_field_only() {
        let body = r#"{
            "content": [{"type": "text", "text": "hi"}],
            "usage": {"input_tokens": 7}
        }"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, body),
        );
        let reply = client.send(&Prompt::new("hi")).expect("should succeed");
        assert_eq!(reply.usage.input_tokens, Some(7));
        assert_eq!(reply.usage.output_tokens, None);
    }

    #[test]
    fn keeps_text_and_tool_use_blocks_in_order() {
        let body = r#"{
            "content": [
                {"type": "text", "text": "part one "},
                {"type": "tool_use", "id": "t1", "name": "x", "input": {}},
                {"type": "text", "text": "part two"}
            ]
        }"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-opus-4-8"),
            FakeHttp::new(200, body),
        );
        let reply = client.send(&Prompt::new("hi")).expect("should succeed");
        assert_eq!(reply.text, "part one part two");
        assert_eq!(
            reply.content,
            vec![
                ContentBlock::text("part one "),
                ContentBlock::ToolUse {
                    id: "t1".to_string(),
                    name: "x".to_string(),
                    input: serde_json::json!({}),
                },
                ContentBlock::text("part two"),
            ]
        );
    }

    #[test]
    fn decodes_image_and_thinking_blocks_in_order() {
        let body = r#"{
            "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw=="}},
                {"type": "thinking", "thinking": "private reasoning", "signature": "sig+/=:"},
                {"type": "text", "text": "answer"}
            ]
        }"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, body),
        );

        let reply = client.send(&Prompt::new("hi")).expect("should succeed");

        assert_eq!(reply.text, "answer");
        assert_eq!(
            reply.content,
            vec![
                ContentBlock::Image {
                    source: crate::model::ImageSource::Base64 {
                        media_type: "image/png".to_string(),
                        data: "iVBORw==".to_string(),
                    },
                },
                ContentBlock::Thinking {
                    thinking: "private reasoning".to_string(),
                    signature: "sig+/=:".to_string(),
                },
                ContentBlock::text("answer"),
            ]
        );
    }

    #[test]
    fn skips_unknown_block_types() {
        let body = r#"{
            "content": [
                {"type": "future_block", "data": "ignored"},
                {"type": "text", "text": "answer"}
            ]
        }"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, body),
        );
        let reply = client.send(&Prompt::new("hi")).expect("should succeed");
        assert_eq!(reply.content, vec![ContentBlock::text("answer")]);
    }

    #[test]
    fn serializes_image_and_thinking_blocks_with_messages_api_shapes() {
        let history = [
            Message::new(
                Role::Assistant,
                vec![ContentBlock::Thinking {
                    thinking: "private reasoning".to_string(),
                    signature: "sig+/=:".to_string(),
                }],
            ),
            Message::new(
                Role::User,
                vec![
                    ContentBlock::Image {
                        source: crate::model::ImageSource::Base64 {
                            media_type: "image/webp".to_string(),
                            data: "cmlmZg==".to_string(),
                        },
                    },
                    ContentBlock::text("inspect"),
                ],
            ),
        ];
        let body = build_request_body("m", 16, &history, None, &[]).expect("serializes");

        assert_eq!(
            body,
            concat!(
                r#"{"model":"m","max_tokens":16,"messages":["#,
                r#"{"role":"assistant","content":[{"type":"thinking","thinking":"private reasoning","signature":"sig+/=:"}]},"#,
                r#"{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/webp","data":"cmlmZg=="}},{"type":"text","text":"inspect"}]}"#,
                r#"]}"#,
            )
        );
    }

    #[test]
    fn rejects_an_over_limit_image_before_dispatching_the_request() {
        let calls = Rc::new(Cell::new(0));
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            ScriptedHttp::new(Vec::new(), calls.clone()),
        );
        let image = ContentBlock::Image {
            source: crate::model::ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: "x".repeat(crate::image_input::MAX_BASE64_IMAGE_BYTES + 1),
            },
        };

        let error = client
            .send_conversation(&[Message::new(Role::User, vec![image])])
            .expect_err("an over-limit image is rejected before dispatch");

        assert!(matches!(error, LegError::Usage(_)));
        assert_eq!(calls.get(), 0, "the request never reached the provider");
    }

    #[test]
    fn malformed_tool_use_block_is_decode_error() {
        let body = r#"{"content": [{"type": "tool_use", "name": "x"}]}"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, body),
        );
        assert!(matches!(
            client.send(&Prompt::new("hi")).unwrap_err(),
            LegError::Decode(_)
        ));
    }

    #[test]
    fn tool_result_follow_up_serializes_block_arrays() {
        let tool_use = ContentBlock::ToolUse {
            id: "toolu_1".to_string(),
            name: "read".to_string(),
            input: serde_json::json!({"path": "a.txt"}),
        };
        let history = [
            Message::user("read a.txt"),
            Message::new(Role::Assistant, vec![tool_use]),
            Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: "toolu_1".to_string(),
                    content: "hello".to_string(),
                    is_error: Some(false),
                }],
            ),
        ];
        let body = build_request_body("m", 16, &history, None, &[]).expect("serializes");
        assert_eq!(
            body,
            concat!(
                r#"{"model":"m","max_tokens":16,"messages":["#,
                r#"{"role":"user","content":"read a.txt"},"#,
                r#"{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"read","input":{"path":"a.txt"}}]},"#,
                r#"{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"hello","is_error":false}]}"#,
                r#"]}"#,
            )
        );
    }

    #[test]
    fn request_uses_configured_endpoint_model_key_and_version() {
        let http = FakeHttp::new(200, SUCCESS_BODY);
        // Trailing slash on the base URL must not double up in the path.
        let client = ClaudeClient::with_http(
            config_with("https://proxy.example/", "claude-test-model"),
            http,
        );
        client
            .send(&Prompt::new("hello world"))
            .expect("should succeed");

        let FakeHttp {
            last_url,
            last_headers,
            last_body,
            ..
        } = &client.http;
        assert_eq!(
            last_url.borrow().as_deref(),
            Some("https://proxy.example/v1/messages")
        );

        let headers = last_headers.borrow();
        assert!(headers.contains(&("x-api-key".to_string(), "secret-key".to_string())));
        assert!(headers.contains(&(
            "anthropic-version".to_string(),
            ANTHROPIC_VERSION.to_string()
        )));

        let sent = last_body.borrow();
        let value: serde_json::Value =
            serde_json::from_str(sent.as_deref().unwrap()).expect("body is json");
        assert_eq!(value["model"], "claude-test-model");
        assert_eq!(value["max_tokens"], DEFAULT_MAX_TOKENS);
        assert_eq!(value["messages"][0]["role"], "user");
        assert_eq!(value["messages"][0]["content"], "hello world");
    }

    #[test]
    fn request_carries_configured_max_tokens() {
        let mut config = config_with("https://api.anthropic.com", "claude-sonnet-4-6");
        config.max_tokens = 4096;
        let client = ClaudeClient::with_http(config, FakeHttp::new(200, SUCCESS_BODY));
        client.send(&Prompt::new("hi")).expect("should succeed");

        let sent = client.http.last_body.borrow();
        let value: serde_json::Value =
            serde_json::from_str(sent.as_deref().unwrap()).expect("body is json");
        assert_eq!(value["max_tokens"], 4096);
    }

    #[test]
    fn request_carries_adaptive_effort_for_known_claude_model() {
        let mut config = config_with("https://api.anthropic.com", "claude-sonnet-4-6");
        config.thinking = crate::thinking::ThinkingConfig::resolve(
            crate::config::Provider::Anthropic,
            &config.model,
            None,
            None,
        )
        .expect("thinking config");
        let client = ClaudeClient::with_http(config, FakeHttp::new(200, SUCCESS_BODY));
        client.send(&Prompt::new("hi")).expect("should succeed");

        let sent = client.http.last_body.borrow();
        let value: serde_json::Value =
            serde_json::from_str(sent.as_deref().unwrap()).expect("body is json");
        assert_eq!(value["thinking"], serde_json::json!({"type": "adaptive"}));
        assert_eq!(value["output_config"]["effort"], "high");
    }

    #[test]
    fn budget_style_thinking_keeps_answer_room() {
        let mut config = config_with("https://api.anthropic.com", "claude-3-7-sonnet-20250219");
        config.max_tokens = 4096;
        config.thinking = crate::thinking::ThinkingConfig::resolve(
            crate::config::Provider::Anthropic,
            &config.model,
            Some("high".to_string()),
            None,
        )
        .expect("thinking config");
        let client = ClaudeClient::with_http(config, FakeHttp::new(200, SUCCESS_BODY));
        client.send(&Prompt::new("hi")).expect("should succeed");

        let sent = client.http.last_body.borrow();
        let value: serde_json::Value =
            serde_json::from_str(sent.as_deref().unwrap()).expect("body is json");
        assert_eq!(
            value["thinking"],
            serde_json::json!({"type": "enabled", "budget_tokens": 3072})
        );
        assert!(value.get("output_config").is_none());
    }

    #[test]
    fn off_omits_claude_thinking_fields() {
        let mut config = config_with("https://api.anthropic.com", "claude-sonnet-4-6");
        config.thinking = crate::thinking::ThinkingConfig::resolve(
            crate::config::Provider::Anthropic,
            &config.model,
            Some("off".to_string()),
            None,
        )
        .expect("thinking config");
        let client = ClaudeClient::with_http(config, FakeHttp::new(200, SUCCESS_BODY));
        client.send(&Prompt::new("hi")).expect("should succeed");

        let sent = client.http.last_body.borrow();
        let value: serde_json::Value =
            serde_json::from_str(sent.as_deref().unwrap()).expect("body is json");
        assert!(value.get("thinking").is_none());
        assert!(value.get("output_config").is_none());
    }

    #[test]
    fn send_conversation_serializes_full_history_in_order() {
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, SUCCESS_BODY),
        );
        let history = [
            Message::user("first"),
            Message::assistant("reply one"),
            Message::user("second"),
        ];
        client.send_conversation(&history).expect("should succeed");

        let sent = client.http.last_body.borrow();
        let value: serde_json::Value =
            serde_json::from_str(sent.as_deref().unwrap()).expect("body is json");
        let messages = value["messages"].as_array().expect("messages is an array");
        assert_eq!(messages.len(), 3, "the full history is sent, got: {value}");
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "first");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"], "reply one");
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"], "second");
    }

    #[test]
    fn request_omits_system_field_when_system_prompt_is_none() {
        let http = FakeHttp::new(200, SUCCESS_BODY);
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            http,
        );
        client.send(&Prompt::new("hi")).expect("should succeed");

        let sent = client.http.last_body.borrow();
        let value: serde_json::Value =
            serde_json::from_str(sent.as_deref().unwrap()).expect("body is json");
        assert!(
            value.get("system").is_none(),
            "system field must be absent when system_prompt is None, got: {value}"
        );
    }

    #[test]
    fn request_includes_system_field_when_system_prompt_is_some() {
        let mut config = config_with("https://api.anthropic.com", "claude-sonnet-4-6");
        config.system_prompt = Some("You are a terse agent.".to_string());
        let client = ClaudeClient::with_http(config, FakeHttp::new(200, SUCCESS_BODY));
        client.send(&Prompt::new("hi")).expect("should succeed");

        let sent = client.http.last_body.borrow();
        let value: serde_json::Value =
            serde_json::from_str(sent.as_deref().unwrap()).expect("body is json");
        assert_eq!(value["system"], "You are a terse agent.");
    }

    #[test]
    fn explicit_system_prompt_override_reaches_request_body() {
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, SUCCESS_BODY),
        );
        client
            .send_conversation_with_system_prompt(
                &[Message::user("hi")],
                Some("caller\n\nroot\n\nnested"),
            )
            .result
            .expect("should succeed");

        let sent = client.http.last_body.borrow();
        let value: serde_json::Value =
            serde_json::from_str(sent.as_deref().unwrap()).expect("body is json");
        assert_eq!(value["system"], "caller\n\nroot\n\nnested");
    }

    #[test]
    fn text_only_request_body_is_byte_identical() {
        let body =
            build_request_body("m", 16, &[Message::user("hi")], None, &[]).expect("serializes");
        assert_eq!(
            body,
            r#"{"model":"m","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#
        );

        let body = build_request_body("m", 16, &[Message::user("hi")], Some("sys"), &[])
            .expect("serializes");
        assert_eq!(
            body,
            r#"{"model":"m","max_tokens":16,"system":"sys","messages":[{"role":"user","content":"hi"}]}"#
        );
    }

    #[test]
    fn request_includes_tools_when_configured() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        });
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, SUCCESS_BODY),
        )
        .with_tools(vec![ToolSpec::new("read", "Read a file.", schema.clone())]);
        client.send(&Prompt::new("hi")).expect("should succeed");

        let sent = client.http.last_body.borrow();
        let value: serde_json::Value =
            serde_json::from_str(sent.as_deref().unwrap()).expect("body is json");
        assert_eq!(
            value["tools"],
            serde_json::json!([{
                "name": "read",
                "description": "Read a file.",
                "input_schema": schema
            }])
        );
    }

    #[test]
    fn request_omits_tools_key_when_list_is_empty() {
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, SUCCESS_BODY),
        )
        .with_tools(Vec::new());
        client.send(&Prompt::new("hi")).expect("should succeed");

        let sent = client.http.last_body.borrow();
        let value: serde_json::Value =
            serde_json::from_str(sent.as_deref().unwrap()).expect("body is json");
        assert!(
            value.get("tools").is_none(),
            "tools key must be absent when no tools are declared, got: {value}"
        );
    }

    #[test]
    fn request_oauth_credential_emits_bearer_header_and_no_api_key() {
        let http = FakeHttp::new(200, SUCCESS_BODY);
        let client = ClaudeClient::with_http(
            config_with_credential(
                "https://api.anthropic.com",
                "claude-sonnet-4-6",
                Credential::OAuth("tok-123".to_string()),
            ),
            http,
        );
        client
            .send(&Prompt::new("hello world"))
            .expect("should succeed");

        let FakeHttp { last_headers, .. } = &client.http;
        let headers = last_headers.borrow();
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "Authorization" && v == "Bearer tok-123"),
            "expected `Authorization: Bearer tok-123` header, got: {headers:?}"
        );
        assert!(
            !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-api-key")),
            "OAuth credential must not emit an `x-api-key` header, got: {headers:?}"
        );
        // The other pinned headers still ride along.
        assert!(headers.contains(&(
            "anthropic-version".to_string(),
            ANTHROPIC_VERSION.to_string()
        )));
        assert!(headers.contains(&("content-type".to_string(), "application/json".to_string())));
    }

    #[test]
    fn unauthorized_maps_to_auth_error() {
        let body = r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(401, body),
        );
        match client.send(&Prompt::new("hi")).unwrap_err() {
            LegError::Auth(msg) => {
                assert_eq!(msg, "authentication_error: invalid x-api-key")
            }
            other => panic!("expected Auth, got {other:?}"),
        }
    }

    #[test]
    fn too_many_requests_maps_to_rate_limited() {
        let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(429, body),
        );
        match client.send(&Prompt::new("hi")).unwrap_err() {
            LegError::RateLimited(msg) => {
                assert_eq!(msg, "rate_limit_error: slow down")
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[test]
    fn rate_limit_error_type_overrides_server_status() {
        let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Error"}}"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(503, body),
        );
        let err = client.send(&Prompt::new("hi")).unwrap_err();
        assert_eq!(err.kind(), "rate_limited");
        assert!(err.to_string().contains("rate_limit_error"));
        match err {
            LegError::RateLimited(message) => {
                assert_eq!(message, "rate_limit_error: Error")
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[test]
    fn server_error_maps_to_server_variant_with_status() {
        let body = r#"{"type":"error","error":{"type":"overloaded_error","message":"overloaded"}}"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(503, body),
        );
        match client.send(&Prompt::new("hi")).unwrap_err() {
            LegError::Server {
                status,
                error_type,
                message,
            } => {
                assert_eq!(status, 503);
                assert_eq!(error_type.as_deref(), Some("overloaded_error"));
                assert_eq!(message, "overloaded");
            }
            other => panic!("expected Server, got {other:?}"),
        }
    }

    #[test]
    fn api_error_type_on_server_status_stays_server_and_is_displayed() {
        let body = r#"{"type":"error","error":{"type":"api_error","message":"Error"}}"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(500, body),
        );
        let err = client.send(&Prompt::new("hi")).unwrap_err();
        assert_eq!(err.kind(), "server");
        assert_eq!(
            err.to_string(),
            "provider server error (500, api_error): Error"
        );
        match err {
            LegError::Server {
                status,
                error_type,
                message,
            } => {
                assert_eq!(status, 500);
                assert_eq!(error_type.as_deref(), Some("api_error"));
                assert_eq!(message, "Error");
            }
            other => panic!("expected Server, got {other:?}"),
        }
    }

    #[test]
    fn other_status_maps_to_api_variant() {
        let body =
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad model"}}"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(400, body),
        );
        match client.send(&Prompt::new("hi")).unwrap_err() {
            LegError::Api {
                status,
                error_type,
                message,
            } => {
                assert_eq!(status, 400);
                assert_eq!(error_type.as_deref(), Some("invalid_request_error"));
                assert_eq!(message, "bad model");
            }
            other => panic!("expected Api, got {other:?}"),
        }
    }

    #[test]
    fn later_round_bad_request_is_delivered_without_retry() {
        const TOOL_USE_BODY: &str = r#"{
            "content": [{
                "type": "tool_use",
                "id": "toolu_1",
                "name": "echo",
                "input": {"text": "hi"}
            }],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 1, "output_tokens": 2}
        }"#;
        const ERROR_BODY: &str = r#"{
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "prompt is too long"
            }
        }"#;

        let http_calls = Rc::new(Cell::new(0));
        let tool_calls = Rc::new(Cell::new(0));
        let registry = crate::tools::tests::echo_registry(tool_calls.clone());
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            ScriptedHttp::new(
                vec![
                    (200, TOOL_USE_BODY.to_string()),
                    (400, ERROR_BODY.to_string()),
                ],
                http_calls.clone(),
            ),
        )
        .with_tools(registry.specs());
        let transport = ToolLoop::new(client, registry, None);
        let participant = LocalParticipant::new(
            transport,
            ExchangeMeta {
                model: "claude-sonnet-4-6".to_string(),
                base_url: "https://api.anthropic.com".to_string(),
            },
        );
        let request = MessageEnvelope::new(
            "m-1",
            "c-1",
            "user",
            "assistant",
            MessageKind::Request,
            "hello",
            1_700_000_000_000,
        );

        let response = participant.respond(&request);

        assert_eq!(response.kind, MessageKind::Error);
        assert_eq!(
            response.body,
            "provider error (400, invalid_request_error): prompt is too long"
        );
        assert_eq!(tool_calls.get(), 1);
        assert_eq!(http_calls.get(), 2);
        match &response
            .exchange
            .expect("wrapped exchange")
            .exchange
            .outcome
        {
            Outcome::Error {
                kind,
                message,
                attempts,
                ..
            } => {
                assert_eq!(kind, "api");
                assert_eq!(
                    message,
                    "provider error (400, invalid_request_error): prompt is too long"
                );
                assert_eq!(*attempts, Some(2));
            }
            other => panic!("expected delivered error outcome, got {other:?}"),
        }
    }

    #[test]
    fn an_html_error_body_is_reduced_to_status_and_title() {
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(
                501,
                "\n<!DOCTYPE html><html><head><title>Error response</title></head></html>",
            ),
        );
        assert_eq!(
            client.send(&Prompt::new("hi")).unwrap_err().to_string(),
            "provider server error (501): Error response"
        );
    }

    #[test]
    fn error_body_without_json_falls_back_to_raw_text() {
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(502, "  upstream timeout  "),
        );
        match client.send(&Prompt::new("hi")).unwrap_err() {
            LegError::Server {
                status,
                error_type,
                message,
            } => {
                assert_eq!(status, 502);
                assert_eq!(error_type, None);
                assert_eq!(message, "upstream timeout");
            }
            other => panic!("expected Server, got {other:?}"),
        }
    }

    #[test]
    fn malformed_success_body_is_decode_error() {
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, "not json"),
        );
        assert!(matches!(
            client.send(&Prompt::new("hi")).unwrap_err(),
            LegError::Decode(_)
        ));
    }

    #[test]
    fn tool_only_reply_parses_with_tool_use_stop_reason() {
        let body = r#"{
            "content": [{"type": "tool_use", "id": "t1", "name": "x", "input": {"a": 1}}],
            "stop_reason": "tool_use"
        }"#;
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FakeHttp::new(200, body),
        );
        let reply = client.send(&Prompt::new("hi")).expect("should succeed");
        assert_eq!(reply.text, "");
        assert_eq!(reply.stop_reason, Some(StopReason::ToolUse));
        assert_eq!(
            reply.content,
            vec![ContentBlock::ToolUse {
                id: "t1".to_string(),
                name: "x".to_string(),
                input: serde_json::json!({"a": 1}),
            }]
        );
    }

    #[test]
    fn success_with_no_text_or_tool_use_is_decode_error() {
        for body in [
            r#"{"content": []}"#,
            r#"{"content": [{"type": "text", "text": ""}]}"#,
            r#"{"content": [{"type": "thinking", "thinking": "hmm", "signature": "s"}]}"#,
            r#"{"content": [{"type": "thinking", "thinking": "hmm", "signature": "s"}], "stop_reason": "end_turn"}"#,
            r#"{"content": [{"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "a"}}]}"#,
        ] {
            let client = ClaudeClient::with_http(
                config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
                FakeHttp::new(200, body),
            );
            assert!(
                matches!(
                    client.send(&Prompt::new("hi")).unwrap_err(),
                    LegError::Decode(_)
                ),
                "expected Decode for {body}"
            );
        }
    }

    /// A fake transport that always returns a transport-level error.
    struct FailingHttp;

    impl HttpClient for FailingHttp {
        fn post_json(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
            _body: &str,
        ) -> Result<crate::transport::http::HttpResponse> {
            Err(LegError::Transport("connection timed out".to_string()))
        }
    }

    struct ResponseReadFailingHttp(Rc<Cell<usize>>);

    impl HttpClient for ResponseReadFailingHttp {
        fn post_json(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
            _body: &str,
        ) -> Result<crate::transport::http::HttpResponse> {
            self.0.set(self.0.get() + 1);
            Err(LegError::ResponseRead(
                "failed to read response body".to_string(),
            ))
        }
    }

    #[test]
    fn retryable_statuses_retry_and_keep_the_total_attempt_count() {
        const ERROR_BODY: &str =
            r#"{"type":"error","error":{"type":"api_error","message":"try again"}}"#;

        for status in [408, 429, 500, 502, 503, 504, 529] {
            let calls = Rc::new(Cell::new(0));
            let http = RetryingHttpClient::new(
                ScriptedHttp::new(
                    vec![
                        (status, ERROR_BODY.to_string()),
                        (200, SUCCESS_BODY.to_string()),
                    ],
                    calls.clone(),
                ),
                RetryPolicy::new(1, Duration::ZERO),
            );
            let client = ClaudeClient::with_http(
                config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
                http,
            );

            let call = client.send_with_attempts(&Prompt::new("hi"));

            assert_eq!(
                call.result.expect("eligible status should retry").text,
                "Hello there",
                "status {status}"
            );
            assert_eq!(call.attempts, 2, "status {status}");
            assert_eq!(calls.get(), 2, "status {status}");
        }
    }

    #[test]
    fn non_retryable_http_status_does_not_retry() {
        const ERROR_BODY: &str =
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad model"}}"#;
        let calls = Rc::new(Cell::new(0));
        let http = RetryingHttpClient::new(
            ScriptedHttp::new(
                vec![
                    (400, ERROR_BODY.to_string()),
                    (200, SUCCESS_BODY.to_string()),
                ],
                calls.clone(),
            ),
            RetryPolicy::new(2, Duration::ZERO),
        );
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            http,
        );

        let call = client.send_with_attempts(&Prompt::new("hi"));

        assert!(matches!(
            call.result,
            Err(LegError::Api { status: 400, .. })
        ));
        assert_eq!(call.attempts, 1);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn unknown_model_image_rejection_is_classified_without_retry() {
        const ERROR_BODY: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"model does not support image input"}}"#;
        let calls = Rc::new(Cell::new(0));
        let http = RetryingHttpClient::new(
            ScriptedHttp::new(vec![(400, ERROR_BODY.to_string())], calls.clone()),
            RetryPolicy::new(2, Duration::ZERO),
        );
        let client = ClaudeClient::with_http(
            config_with("https://proxy.example", "vendor-vision-model"),
            http,
        );
        let image = ContentBlock::Image {
            source: crate::model::ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: "aGVsbG8=".to_string(),
            },
        };

        let call = client.send_conversation_with_attempts(&[Message::new(
            Role::User,
            vec![ContentBlock::text("describe"), image],
        )]);

        assert_eq!(call.attempts, 1);
        assert_eq!(calls.get(), 1);
        assert!(matches!(
            call.result,
            Err(LegError::ImageInputUnsupported { provider, model })
                if provider == "anthropic" && model == "vendor-vision-model"
        ));
    }

    #[test]
    fn response_body_read_failure_is_not_retried() {
        let calls = Rc::new(Cell::new(0));
        let http = RetryingHttpClient::new(
            ResponseReadFailingHttp(calls.clone()),
            RetryPolicy::new(2, Duration::ZERO),
        );
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            http,
        );

        let call = client.send_with_attempts(&Prompt::new("hi"));

        assert!(matches!(call.result, Err(LegError::ResponseRead(_))));
        assert_eq!(call.attempts, 1);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn timeout_transport_error() {
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "claude-sonnet-4-6"),
            FailingHttp,
        );
        match client.send(&Prompt::new("hi")).unwrap_err() {
            LegError::Transport(msg) => assert!(msg.contains("timed out")),
            other => panic!("expected Transport, got {other:?}"),
        }
    }

    /// An HTTP fake that answers a scripted list of responses and records
    /// every request it received.
    struct RecordingHttp {
        responses: RefCell<VecDeque<(u16, String, Option<String>)>>,
        requests: RecordedRequests,
    }

    impl RecordingHttp {
        fn new(responses: Vec<(u16, String, Option<String>)>) -> Self {
            Self {
                responses: RefCell::new(responses.into()),
                requests: Rc::new(RefCell::new(Vec::new())),
            }
        }
    }

    /// The requests a [`RecordingHttp`] received.
    type RecordedRequests = Rc<RefCell<Vec<(Vec<(String, String)>, String)>>>;

    fn recorded_header(requests: &RecordedRequests, index: usize, name: &str) -> Option<String> {
        requests
            .borrow()
            .get(index)?
            .0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    }

    fn recorded_body(requests: &RecordedRequests, index: usize) -> String {
        requests
            .borrow()
            .get(index)
            .map(|(_, body)| body.clone())
            .unwrap_or_default()
    }

    impl HttpClient for RecordingHttp {
        fn post_json(
            &self,
            _url: &str,
            headers: &[(&str, &str)],
            body: &str,
        ) -> Result<crate::transport::http::HttpResponse> {
            self.requests.borrow_mut().push((
                headers
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect(),
                body.to_string(),
            ));
            let Some((status, body, retry_after)) = self.responses.borrow_mut().pop_front() else {
                return Err(LegError::Transport(
                    "scripted HTTP response queue exhausted".to_string(),
                ));
            };
            Ok(crate::transport::http::HttpResponse {
                status,
                body,
                retry_after,
            })
        }
    }

    /// A configuration with one fallback route behind the primary.
    fn config_with_fallback() -> LegConfig {
        let mut config = config_with("https://api.anthropic.com", "primary-model");
        config.fallback_routes = vec![crate::config::FallbackRoute {
            credential: Credential::ApiKey("fallback-key".to_string()),
            model: "fallback-model".to_string(),
            context_window_tokens: 100_000,
            thinking: crate::thinking::ThinkingConfig::disabled(),
        }];
        config
    }

    const EMPTY_POOL_BODY: &str = r#"{"error":"all backends rate-limited"}"#;

    #[test]
    fn an_empty_pool_response_fails_over_to_the_next_route() {
        let http = RecordingHttp::new(vec![
            (503, EMPTY_POOL_BODY.to_string(), Some("30".to_string())),
            (200, SUCCESS_BODY.to_string(), None),
        ]);
        let requests = http.requests.clone();
        let client = ClaudeClient::with_http(config_with_fallback(), http);

        let call = client.send_conversation_with_attempts(&[Message::user("hi")]);

        assert_eq!(call.result.expect("served").text, "Hello there");
        assert_eq!(requests.borrow().len(), 2, "one request per route");
        assert_eq!(
            recorded_header(&requests, 0, "x-api-key").as_deref(),
            Some("secret-key")
        );
        assert_eq!(
            recorded_header(&requests, 1, "x-api-key").as_deref(),
            Some("fallback-key")
        );
        assert!(recorded_body(&requests, 0).contains("primary-model"));
        assert!(recorded_body(&requests, 1).contains("fallback-model"));

        assert_eq!(call.trace.serving_model.as_deref(), Some("fallback-model"));
        assert_eq!(call.trace.switches.len(), 1);
        assert_eq!(
            call.trace.switches[0].reason,
            routes::RouteSwitchReason::EmptyPool
        );
        assert_eq!(call.trace.switches[0].from_model, "primary-model");
        assert_eq!(call.trace.switches[0].to_model, "fallback-model");
    }

    #[test]
    fn a_route_switch_is_reported_before_the_next_route_is_tried() {
        let http = RecordingHttp::new(vec![
            (503, EMPTY_POOL_BODY.to_string(), Some("30".to_string())),
            (200, SUCCESS_BODY.to_string(), None),
        ]);
        let requests = http.requests.clone();
        let client = ClaudeClient::with_http(config_with_fallback(), http);
        let mut observed: Vec<String> = Vec::new();

        let call = client.send_conversation_with_switches(
            &[Message::user("hi")],
            crate::transport::CallPrompt::Configured,
            None,
            &mut |switch| {
                observed.push(format!(
                    "{}->{} after {} request(s)",
                    switch.from_model,
                    switch.to_model,
                    requests.borrow().len()
                ));
                Ok(())
            },
        );

        assert!(call.result.is_ok());
        assert_eq!(
            observed,
            vec!["primary-model->fallback-model after 1 request(s)".to_string()],
            "the switch is reported before the next route's request"
        );
    }

    #[test]
    fn an_image_rejection_does_not_switch_routes() {
        // The provider answers a retryable status for a deterministic
        // modality rejection: no other route can answer it either.
        const ERROR_BODY: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"model does not support image input"}}"#;
        let http = RecordingHttp::new(vec![
            (429, ERROR_BODY.to_string(), None),
            (200, SUCCESS_BODY.to_string(), None),
        ]);
        let requests = http.requests.clone();
        let client = ClaudeClient::with_http(config_with_fallback(), http);
        let image = ContentBlock::Image {
            source: crate::model::ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: "aGVsbG8=".to_string(),
            },
        };

        let call = client.send_conversation_with_attempts(&[Message::new(
            Role::User,
            vec![ContentBlock::text("describe"), image],
        )]);

        assert!(matches!(
            call.result,
            Err(LegError::ImageInputUnsupported { .. })
        ));
        assert_eq!(
            requests.borrow().len(),
            1,
            "the rejection is not retried on another route"
        );
        assert!(call.trace.switches.is_empty());
    }

    #[test]
    fn an_image_rejection_does_not_switch_routes_while_streaming() {
        const ERROR_BODY: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"model does not support image input"}}"#;
        let http = RecordingHttp::new(vec![
            (429, ERROR_BODY.to_string(), None),
            (200, SUCCESS_BODY.to_string(), None),
        ]);
        let requests = http.requests.clone();
        let client = ClaudeClient::with_http(config_with_fallback(), http);
        let image = ContentBlock::Image {
            source: crate::model::ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: "aGVsbG8=".to_string(),
            },
        };

        let call = client.send_conversation_streaming_with_attempts(
            &[Message::new(
                Role::User,
                vec![ContentBlock::text("describe"), image],
            )],
            &mut |_| Ok(()),
        );

        assert!(matches!(
            call.result,
            Err(LegError::ImageInputUnsupported { .. })
        ));
        assert_eq!(
            requests.borrow().len(),
            1,
            "the rejection is not retried on another route"
        );
        assert!(call.trace.switches.is_empty());
    }

    #[test]
    fn an_empty_pool_response_is_not_retried_on_the_same_route() {
        let http = RecordingHttp::new(vec![
            (503, EMPTY_POOL_BODY.to_string(), Some("30".to_string())),
            (200, SUCCESS_BODY.to_string(), None),
        ]);
        let sleeps = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sleeping = sleeps.clone();
        let http = RetryingHttpClient::with_sleep(
            http,
            RetryPolicy::new(3, Duration::from_millis(1)),
            std::sync::Arc::new(move |_delay: Duration| {
                sleeping.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }),
        );
        let client = ClaudeClient::with_http(config_with_fallback(), http);

        let call = client.send_conversation_with_attempts(&[Message::user("hi")]);

        assert!(call.result.is_ok());
        assert_eq!(call.attempts, 2, "one attempt per route");
        assert_eq!(
            sleeps.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the empty-pool response is not retried"
        );
    }

    #[test]
    fn a_route_without_an_alternative_keeps_the_ordinary_retry() {
        let http = RecordingHttp::new(vec![
            (503, EMPTY_POOL_BODY.to_string(), Some("1".to_string())),
            (200, SUCCESS_BODY.to_string(), None),
        ]);
        let sleeps = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sleeping = sleeps.clone();
        let http = RetryingHttpClient::with_sleep(
            http,
            RetryPolicy::new(3, Duration::from_millis(1)),
            std::sync::Arc::new(move |_delay: Duration| {
                sleeping.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }),
        );
        let client = ClaudeClient::with_http(
            config_with("https://api.anthropic.com", "primary-model"),
            http,
        );

        let call = client.send_conversation_with_attempts(&[Message::user("hi")]);

        assert!(call.result.is_ok());
        assert_eq!(
            sleeps.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the empty pool is retried when no route can serve"
        );
    }

    #[test]
    fn the_fallback_route_leaves_out_the_primary_models_thinking_blocks() {
        let http = RecordingHttp::new(vec![
            (503, EMPTY_POOL_BODY.to_string(), None),
            (200, SUCCESS_BODY.to_string(), None),
        ]);
        let requests = http.requests.clone();
        let client = ClaudeClient::with_http(config_with_fallback(), http);

        let history = vec![
            Message::with_model(
                Role::Assistant,
                vec![ContentBlock::Thinking {
                    thinking: "private reasoning".to_string(),
                    signature: "sig".to_string(),
                }],
                Some("primary-model".to_string()),
            ),
            Message::user("continue"),
        ];
        client
            .send_conversation_with_attempts(&history)
            .result
            .expect("served");

        assert!(
            recorded_body(&requests, 0).contains("private reasoning"),
            "the primary route keeps the thinking block it wrote"
        );
        assert!(
            !recorded_body(&requests, 1).contains("private reasoning"),
            "the fallback route leaves another model's thinking block out"
        );
    }

    #[test]
    fn the_request_estimate_covers_the_largest_route_body() {
        let client =
            ClaudeClient::with_http(config_with_fallback(), RecordingHttp::new(Vec::new()));
        let history = vec![Message::user("hi")];

        let estimate = client
            .estimate_input_bytes(&history, None, false)
            .expect("estimates");
        let primary = client
            .prepare_request(
                &client.routes.routes()[0],
                &history,
                None,
                client.config.max_tokens,
                false,
            )
            .expect("prepares");
        let fallback = client
            .prepare_request(
                &client.routes.routes()[1],
                &history,
                None,
                client.config.max_tokens,
                false,
            )
            .expect("prepares");

        assert_eq!(estimate, primary.body.len().max(fallback.body.len()));
    }

    #[test]
    fn a_session_returns_to_the_primary_route_once_its_cooldown_passes() {
        let clock = routes::ManualClock::new(0);
        let http = RecordingHttp::new(vec![
            (503, EMPTY_POOL_BODY.to_string(), Some("60".to_string())),
            (200, SUCCESS_BODY.to_string(), None),
            (200, SUCCESS_BODY.to_string(), None),
            (200, SUCCESS_BODY.to_string(), None),
        ]);
        let client =
            ClaudeClient::with_http(config_with_fallback(), http).with_clock(clock.clock());

        let first = client.send_conversation_with_attempts(&[Message::user("one")]);
        assert_eq!(first.trace.serving_model.as_deref(), Some("fallback-model"));

        // The primary is still cooling down, so the fallback serves again.
        let second = client.send_conversation_with_attempts(&[Message::user("two")]);
        assert_eq!(
            second.trace.serving_model.as_deref(),
            Some("fallback-model")
        );
        assert_eq!(
            second.trace.switches[0].reason,
            routes::RouteSwitchReason::CooldownActive
        );

        // Once the cooldown passes, the primary serves again by itself.
        clock.advance(Duration::from_secs(60));
        let third = client.send_conversation_with_attempts(&[Message::user("three")]);
        assert_eq!(third.trace.serving_model.as_deref(), Some("primary-model"));
        assert_eq!(
            third.trace.switches[0].reason,
            routes::RouteSwitchReason::CooldownExpired
        );
    }

    /// A configuration whose primary route and fallback route carry their own
    /// windows.
    fn config_with_route_windows(primary_window: u64, fallback_window: u64) -> LegConfig {
        let mut config = config_with("https://api.anthropic.com", "primary-model");
        config.context_budget = Some(crate::config::ContextBudget {
            window_tokens: primary_window,
            reserve_tokens: 32_000,
            keep_recent_tokens: 8_192,
        });
        config.context_policy = Some(crate::config::ContextPolicy {
            window_tokens: primary_window,
            reserve_tokens: 32_000,
            keep_recent_tokens: None,
        });
        config.fallback_routes = vec![crate::config::FallbackRoute {
            credential: Credential::ApiKey("fallback-key".to_string()),
            model: "fallback-model".to_string(),
            context_window_tokens: fallback_window,
            thinking: crate::thinking::ThinkingConfig::disabled(),
        }];
        config
    }

    /// A history of roughly 400k tokens.
    fn large_history() -> Vec<Message> {
        vec![
            Message::user(format!("OLDHISTORY {}", "history ".repeat(120_000))),
            Message::assistant("old answer"),
            Message::user("current turn"),
        ]
    }

    /// The summary request of a compaction, in the recorded bodies.
    fn is_summary_request(body: &str) -> bool {
        body.contains("context-compaction writer")
    }

    #[test]
    fn the_primary_window_serves_a_large_history_without_compaction() {
        let http = RecordingHttp::new(vec![(200, SUCCESS_BODY.to_string(), None)]);
        let requests = http.requests.clone();
        let client = ClaudeClient::with_http(config_with_route_windows(1_000_000, 256_000), http);
        let tool_loop = ToolLoop::new(client, ToolRegistry::new(), None);
        let mut compactions = 0;

        let call = tool_loop.run_observed_with_system_prompt_and_context_with_attempts(
            &large_history(),
            None,
            ContextTurn::new("sess-large-history", 0),
            &mut |_| {},
            &mut |_| compactions += 1,
        );

        assert!(call.result.is_ok(), "the primary serves the turn");
        assert_eq!(compactions, 0, "the primary's window carries the history");
        assert_eq!(requests.borrow().len(), 1, "the primary served the request");
        assert_eq!(
            recorded_header(&requests, 0, "x-api-key").as_deref(),
            Some("secret-key"),
            "the primary route served the request"
        );
        assert!(
            recorded_body(&requests, 0).contains("OLDHISTORY"),
            "the primary served the whole history"
        );
    }

    #[test]
    fn the_fallback_compacts_to_its_own_window_before_its_first_request() {
        let http = RecordingHttp::new(vec![
            (503, EMPTY_POOL_BODY.to_string(), Some("30".to_string())),
            (200, SUCCESS_BODY.to_string(), None),
            (200, SUCCESS_BODY.to_string(), None),
            (200, SUCCESS_BODY.to_string(), None),
        ]);
        let requests = http.requests.clone();
        let client = ClaudeClient::with_http(config_with_route_windows(1_000_000, 256_000), http);
        let tool_loop = ToolLoop::new(client, ToolRegistry::new(), None);
        let mut compactions = 0;
        let mut switches: Vec<(String, String)> = Vec::new();
        let mut requests_at_switch = 0;

        let call = tool_loop.run_observed_with_system_prompt_and_context_with_attempts(
            &large_history(),
            None,
            ContextTurn::new("sess-fallback-compaction", 0),
            &mut |event| {
                if let crate::tools::ToolEvent::RouteSwitch {
                    from_model,
                    to_model,
                    ..
                } = event
                {
                    switches.push((from_model.to_string(), to_model.to_string()));
                    requests_at_switch = requests.borrow().len();
                }
            },
            &mut |_| compactions += 1,
        );

        assert!(call.result.is_ok(), "the fallback serves the turn");
        assert_eq!(
            switches,
            vec![("primary-model".to_string(), "fallback-model".to_string())],
            "the fallback replaced the primary exactly once"
        );
        assert_eq!(
            requests_at_switch, 1,
            "the switch precedes the fallback's first request"
        );
        assert_eq!(compactions, 1, "the history is compacted once");
        let recorded = requests.borrow();
        assert_eq!(
            recorded.len(),
            4,
            "the primary failed once, the fallback summarized and served"
        );
        for index in 1..recorded.len() {
            assert_eq!(
                recorded_header(&requests, index, "x-api-key").as_deref(),
                Some("fallback-key"),
                "request {index} runs on the fallback route"
            );
            assert!(
                recorded_body(&requests, index).contains("fallback-model"),
                "request {index} names the fallback model"
            );
        }
        assert!(
            is_summary_request(&recorded_body(&requests, 1)),
            "the fallback carries the internal summary"
        );
        assert!(
            is_summary_request(&recorded_body(&requests, 2)),
            "the fallback carries the rest of the summary"
        );
        let serving = recorded_body(&requests, recorded.len() - 1);
        assert!(
            !is_summary_request(&serving),
            "the last request serves the turn"
        );
        assert!(
            !serving.contains("OLDHISTORY"),
            "the fallback served the compacted history"
        );
    }

    #[test]
    fn a_route_that_cannot_carry_the_turn_is_skipped_without_a_request() {
        let http = RecordingHttp::new(vec![(
            503,
            EMPTY_POOL_BODY.to_string(),
            Some("30".to_string()),
        )]);
        let requests = http.requests.clone();
        // The fallback's usable budget cannot carry the active turn.
        let client = ClaudeClient::with_http(config_with_route_windows(1_000_000, 40_000), http);
        let tool_loop = ToolLoop::new(client, ToolRegistry::new(), None);
        let mut switches = 0;

        let history = vec![
            Message::user("old answer"),
            Message::user("current turn ".repeat(10_000)),
        ];
        let call = tool_loop.run_observed_with_system_prompt_and_context_with_attempts(
            &history,
            None,
            ContextTurn::new("sess-unfit-fallback", 0),
            &mut |event| {
                if let crate::tools::ToolEvent::RouteSwitch { .. } = event {
                    switches += 1;
                }
            },
            &mut |_| {},
        );

        let error = call.result.expect_err("no route can carry the turn");
        // The primary was asked and failed with a provider error, so the
        // provider error is the turn's real failure: the context error names
        // the routes that could not fit only when every candidate was
        // context-unfit.
        assert_eq!(error.kind(), "server");
        assert_eq!(
            requests.borrow().len(),
            1,
            "the skipped route received no request"
        );
        assert_eq!(switches, 0, "the skipped route reported no switch");
    }

    #[test]
    fn a_provider_failure_after_an_unfit_route_keeps_the_provider_error() {
        let http = RecordingHttp::new(vec![(
            503,
            EMPTY_POOL_BODY.to_string(),
            Some("30".to_string()),
        )]);
        let requests = http.requests.clone();
        // The primary's window cannot carry the active turn; the fallback is
        // asked and fails with a provider error.
        let client = ClaudeClient::with_http(config_with_route_windows(40_000, 1_000_000), http);
        let tool_loop = ToolLoop::new(client, ToolRegistry::new(), None);
        let mut switches: Vec<(String, String, routes::RouteSwitchReason)> = Vec::new();
        let mut requests_at_switch = 0;

        // About 43k tokens: the primary's usable budget is 8k, the
        // fallback's is 968k.
        let history = vec![
            Message::user("old answer"),
            Message::user("current turn ".repeat(10_000)),
        ];
        let call = tool_loop.run_observed_with_system_prompt_and_context_with_attempts(
            &history,
            None,
            ContextTurn::new("sess-mixed-routes", 0),
            &mut |event| {
                if let crate::tools::ToolEvent::RouteSwitch {
                    from_model,
                    to_model,
                    reason,
                    ..
                } = event
                {
                    switches.push((from_model.to_string(), to_model.to_string(), reason));
                    requests_at_switch = requests.borrow().len();
                }
            },
            &mut |_| {},
        );

        let error = call.result.expect_err("the fallback failed");
        assert_eq!(
            error.kind(),
            "server",
            "the provider error survives the skipped route: {error}"
        );
        assert_eq!(requests.borrow().len(), 1, "only the fallback was asked");
        assert_eq!(
            switches,
            vec![(
                "primary-model".to_string(),
                "fallback-model".to_string(),
                routes::RouteSwitchReason::ContextUnfit
            )],
            "the skipped primary is named by the one switch"
        );
        assert_eq!(
            requests_at_switch, 0,
            "the switch precedes the fallback's first request"
        );
        assert_eq!(
            recorded_header(&requests, 0, "x-api-key").as_deref(),
            Some("fallback-key"),
            "the fallback served the turn"
        );
    }

    #[test]
    fn a_primary_that_cannot_carry_the_turn_is_skipped_for_the_fallback() {
        let http = RecordingHttp::new(vec![(200, SUCCESS_BODY.to_string(), None)]);
        let requests = http.requests.clone();
        // The primary's window cannot carry the active turn; the fallback's
        // larger window can.
        let client = ClaudeClient::with_http(config_with_route_windows(200_000, 1_000_000), http);
        let tool_loop = ToolLoop::new(client, ToolRegistry::new(), None);
        let mut switches: Vec<(String, String, routes::RouteSwitchReason)> = Vec::new();
        let mut requests_at_switch = 0;

        // About 240k tokens: the primary's usable budget is 168k, the
        // fallback's is 968k.
        let history = vec![
            Message::user("old answer"),
            Message::user("current turn ".repeat(60_000)),
        ];
        let call = tool_loop.run_observed_with_system_prompt_and_context_with_attempts(
            &history,
            None,
            ContextTurn::new("sess-unfit-primary", 0),
            &mut |event| {
                if let crate::tools::ToolEvent::RouteSwitch {
                    from_model,
                    to_model,
                    reason,
                    ..
                } = event
                {
                    switches.push((from_model.to_string(), to_model.to_string(), reason));
                    requests_at_switch = requests.borrow().len();
                }
            },
            &mut |_| {},
        );

        assert!(call.result.is_ok(), "the fallback serves the turn");
        assert_eq!(
            switches,
            vec![(
                "primary-model".to_string(),
                "fallback-model".to_string(),
                routes::RouteSwitchReason::ContextUnfit
            )],
            "the skipped primary is named by the one switch"
        );
        assert_eq!(
            requests_at_switch, 0,
            "the switch precedes the fallback's first request"
        );
        assert_eq!(
            requests.borrow().len(),
            1,
            "the skipped primary received no request"
        );
        assert_eq!(
            recorded_header(&requests, 0, "x-api-key").as_deref(),
            Some("fallback-key"),
            "the fallback served the turn"
        );
    }

    #[test]
    fn the_return_to_the_primary_keeps_the_compacted_history() {
        let clock = routes::ManualClock::new(0);
        let http = RecordingHttp::new(vec![
            (503, EMPTY_POOL_BODY.to_string(), Some("30".to_string())),
            (200, SUCCESS_BODY.to_string(), None),
            (200, SUCCESS_BODY.to_string(), None),
            (200, SUCCESS_BODY.to_string(), None),
            (200, SUCCESS_BODY.to_string(), None),
        ]);
        let requests = http.requests.clone();
        let client = ClaudeClient::with_http(config_with_route_windows(1_000_000, 256_000), http)
            .with_clock(clock.clock());
        let tool_loop = ToolLoop::new(client, ToolRegistry::new(), None);
        let mut compactions = 0;
        let history = large_history();

        let first = tool_loop.run_observed_with_system_prompt_and_context_with_attempts(
            &history,
            None,
            ContextTurn::new("sess-cooldown-return", 0),
            &mut |_| {},
            &mut |_| compactions += 1,
        );
        assert!(first.result.is_ok(), "the fallback serves the first turn");
        assert_eq!(compactions, 1, "the fallback compacted the history");

        // Once the primary's cooldown passes, the primary serves again.
        clock.advance(Duration::from_secs(60));
        let second = tool_loop.run_observed_with_system_prompt_and_context_with_attempts(
            &history,
            None,
            ContextTurn::new("sess-cooldown-return", 1),
            &mut |_| {},
            &mut |_| compactions += 1,
        );

        assert!(second.result.is_ok(), "the primary serves the second turn");
        assert_eq!(compactions, 1, "the primary did not compact again");
        let recorded = requests.borrow();
        let last = recorded.len() - 1;
        assert_eq!(
            recorded_header(&requests, last, "x-api-key").as_deref(),
            Some("secret-key"),
            "the primary served the second turn"
        );
        assert!(
            !recorded_body(&requests, last).contains("OLDHISTORY"),
            "the compacted history is not restored on the larger route"
        );
    }
}
