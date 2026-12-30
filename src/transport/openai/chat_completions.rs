//! OpenAI-compatible Chat Completions transport.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::config::LegConfig;
use crate::error::{LegError, Result};
use crate::model::{
    AssistantReply, ContentBlock, ImageSource, Message, Role, StopReason, TokenUsage, ToolSpec,
    messages_for_model,
};
use crate::thinking::ThinkingRequest;
use crate::transport::http::{HttpCallOptions, HttpClient, UreqHttpClient};
use crate::transport::routes::{self, Clock, PreparedRequest, Route, RouteAttempt, RouteState};
use crate::transport::sse::{SseDecoder, SseEvent};
use crate::transport::{CallPrompt, RetryingHttpClient, StreamEvent, Transport, TransportCall};

use super::common;

/// A transport for `POST /v1/chat/completions`.
pub struct OpenAiChatCompletionsClient<H: HttpClient> {
    config: LegConfig,
    http: H,
    tools: Vec<ToolSpec>,
    routes: RouteState,
}

impl OpenAiChatCompletionsClient<RetryingHttpClient<UreqHttpClient>> {
    /// Creates a client that uses the configured timeout and retry policy.
    pub fn from_config(config: LegConfig) -> Self {
        let http = common::real_http(&config);
        Self::with_http(config, http)
    }
}

impl<H: HttpClient> OpenAiChatCompletionsClient<H> {
    /// Creates a client over a caller-supplied HTTP implementation.
    pub fn with_http(config: LegConfig, http: H) -> Self {
        let routes = RouteState::new(routes::routes_from_config(&config));
        Self {
            config,
            http,
            tools: Vec::new(),
            routes,
        }
    }

    /// Sets the tools advertised on every request.
    pub fn with_tools(mut self, tools: Vec<ToolSpec>) -> Self {
        self.tools = tools;
        self
    }

    /// Replaces the clock the route cooldowns are measured against.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.routes = RouteState::with_clock(self.routes.routes().to_vec(), clock);
        self
    }

    /// The configuration a route's request is built from: the shared
    /// configuration with the route's model, credential, and thinking.
    fn route_config(&self, route: &Route) -> LegConfig {
        let mut config = self.config.clone();
        config.model = route.model.clone();
        config.credential = route.credential.clone();
        config.thinking = route.thinking.clone();
        config
    }

    /// The route at `index`, when the transport has one.
    fn route_at(&self, index: usize) -> Result<&Route> {
        self.routes
            .routes()
            .get(index)
            .ok_or_else(|| LegError::Config(format!("unknown route index {index}")))
    }

    /// Builds the wire request of one route for one planned request.
    fn build_route_request(
        &self,
        route: &Route,
        request: &routes::RouteRequest,
    ) -> Result<routes::RouteCall> {
        let (messages, system_prompt, tools, max_tokens): (
            &[Message],
            Option<&str>,
            &[ToolSpec],
            u32,
        ) = match request {
            routes::RouteRequest::Serving {
                messages,
                system_prompt,
                ..
            } => {
                let prompt = match system_prompt {
                    crate::transport::ServingPrompt::Configured => {
                        self.config.system_prompt.as_deref()
                    }
                    crate::transport::ServingPrompt::Explicit(prompt) => prompt.as_deref(),
                };
                (
                    messages.as_ref(),
                    prompt,
                    self.tools.as_slice(),
                    self.config.max_tokens,
                )
            }
            routes::RouteRequest::Summary {
                messages,
                system_prompt,
                max_output_tokens,
            } => (
                messages.as_ref(),
                system_prompt.as_deref(),
                &[],
                *max_output_tokens,
            ),
        };
        // A route only accepts the thinking blocks its own model wrote.
        let filtered = messages_for_model(messages, &route.model);
        let config = self.route_config(route);
        let body = build_request_body_with_max_tokens(
            &config,
            &filtered,
            tools,
            system_prompt,
            max_tokens,
        )?;
        let token = common::bearer_token(&route.credential)?;
        Ok(routes::RouteCall {
            prepared: PreparedRequest {
                url: common::endpoint(&self.config.base_url, "chat/completions"),
                headers: vec![
                    ("Authorization".to_string(), format!("Bearer {token}")),
                    ("content-type".to_string(), "application/json".to_string()),
                ],
                body,
            },
            streaming: true,
            max_tokens,
            has_images: common::has_image_input(messages),
        })
    }

    /// Sends one prepared route request and maps its response onto a reply.
    fn send_route_request(
        &self,
        route: &Route,
        call: &routes::RouteCall,
        stop_on_empty_pool: bool,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> RouteAttempt<AssistantReply> {
        let provider = self.config.provider;
        let has_images = call.has_images;
        let headers: Vec<(&str, &str)> = call
            .prepared
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let mut decoder = SseDecoder::default();
        let mut assembler = ChatAssembler {
            max_tokens: call.max_tokens,
            ..ChatAssembler::default()
        };
        let content_started = std::cell::Cell::new(false);
        let http_call = {
            let mut forward = |event: StreamEvent| {
                if matches!(
                    event,
                    StreamEvent::ContentBlockStart { .. } | StreamEvent::ContentBlockDelta { .. }
                ) {
                    content_started.set(true);
                }
                on_event(event)
            };
            let mut accept_event = |event: SseEvent| assembler.accept(event, &mut forward);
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
                result: Err(error.classify_image_input_rejection(
                    provider.as_str(),
                    &route.model,
                    has_images,
                )),
                attempts,
                failure: None,
                content_started: content_started.get(),
            },
            Ok(response) if (200..300).contains(&response.status) => {
                let result = {
                    let mut forward = |event: StreamEvent| on_event(event);
                    let mut accept_event = |event: SseEvent| assembler.accept(event, &mut forward);
                    decoder.finish(&mut accept_event)
                };
                let result = result.and_then(|()| assembler.finish()).map_err(|error| {
                    error.classify_image_input_rejection(
                        provider.as_str(),
                        &route.model,
                        has_images,
                    )
                });
                RouteAttempt {
                    result,
                    attempts,
                    failure: None,
                    content_started: content_started.get(),
                }
            }
            Ok(response) => {
                let status = response.status;
                let body = response.body;
                let result = Err(common::api_error(status, &body)
                    .classify_image_input_response(
                        provider.as_str(),
                        &route.model,
                        has_images,
                        status,
                        &body,
                    )
                    .classify_image_input_rejection(provider.as_str(), &route.model, has_images));
                let failure = routes::classify_route_failure(
                    &result,
                    status,
                    &body,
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

    /// Sends one serving request across the ordered routes.
    fn send_serving(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        let mut planner = routes::FixedRequestPlanner::new(routes::RouteRequest::Serving {
            messages: std::sync::Arc::from(messages.to_vec()),
            system_prompt: crate::transport::ServingPrompt::Explicit(
                system_prompt.map(str::to_string),
            ),
            streaming: true,
        });
        routes::call_with_routes(
            &self.routes,
            &mut planner,
            |route, request| self.build_route_request(route, request),
            |route, call, stop_on_empty_pool| {
                self.send_route_request(route, call, stop_on_empty_pool, on_event)
            },
            on_switch,
        )
    }

    /// Sends one bounded, tool-free summary request across the ordered routes.
    fn send_summary(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        let mut planner = routes::FixedRequestPlanner::new(routes::RouteRequest::Summary {
            messages: std::sync::Arc::from(messages.to_vec()),
            system_prompt: system_prompt.map(str::to_string),
            max_output_tokens,
        });
        let mut ignore_event = |_: StreamEvent| Ok(());
        routes::call_with_routes(
            &self.routes,
            &mut planner,
            |route, request| self.build_route_request(route, request),
            |route, call, stop_on_empty_pool| {
                self.send_route_request(route, call, stop_on_empty_pool, &mut ignore_event)
            },
            on_switch,
        )
    }
}

impl<H: HttpClient> Transport for OpenAiChatCompletionsClient<H> {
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
        self.send_conversation_streaming_with_system_prompt(
            messages,
            self.config.system_prompt.as_deref(),
            &mut |_| Ok(()),
        )
    }

    fn send_conversation_with_system_prompt(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
    ) -> TransportCall<AssistantReply> {
        self.send_conversation_streaming_with_system_prompt(
            messages,
            system_prompt,
            &mut |_| Ok(()),
        )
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
        self.send_serving(messages, system_prompt, on_event, &mut |_| Ok(()))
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
        let mut ignore_event = |_: StreamEvent| Ok(());
        let on_event: &mut dyn FnMut(StreamEvent) -> Result<()> = match on_stream_event {
            Some(on_event) => on_event,
            None => &mut ignore_event,
        };
        self.send_serving(messages, system_prompt, on_event, on_switch)
    }

    fn estimate_input_bytes(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        _streaming: bool,
    ) -> Result<usize> {
        // The guard must hold for every route the request could be served by,
        // so the largest route-specific body decides.
        let mut largest = 0;
        for route in self.routes.routes() {
            let filtered = messages_for_model(messages, &route.model);
            let config = self.route_config(route);
            let body = build_request_body_with_max_tokens(
                &config,
                &filtered,
                &self.tools,
                system_prompt,
                self.config.max_tokens,
            )?;
            largest = largest.max(body.len());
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
            let config = self.route_config(route);
            let body = build_request_body_with_max_tokens(
                &config,
                &filtered,
                &[],
                system_prompt,
                max_output_tokens,
            )?;
            largest = largest.max(body.len());
        }
        Ok(largest)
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

    fn estimate_route_input_bytes(
        &self,
        index: usize,
        messages: &[Message],
        system_prompt: Option<&str>,
        _streaming: bool,
    ) -> Result<usize> {
        let route = self.route_at(index)?;
        let filtered = messages_for_model(messages, &route.model);
        let config = self.route_config(route);
        let body = build_request_body_with_max_tokens(
            &config,
            &filtered,
            &self.tools,
            system_prompt,
            self.config.max_tokens,
        )?;
        Ok(body.len())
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
        let config = self.route_config(route);
        let body = build_request_body_with_max_tokens(
            &config,
            &filtered,
            &[],
            system_prompt,
            max_output_tokens,
        )?;
        Ok(body.len())
    }

    fn send_transaction(
        &self,
        planner: &mut dyn routes::RoutePlanner,
        on_stream_event: Option<&mut dyn FnMut(StreamEvent) -> Result<()>>,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        let mut ignore_event = |_: StreamEvent| Ok(());
        let on_event: &mut dyn FnMut(StreamEvent) -> Result<()> = match on_stream_event {
            Some(on_event) => on_event,
            None => &mut ignore_event,
        };
        routes::call_with_routes(
            &self.routes,
            planner,
            |route, request| self.build_route_request(route, request),
            |route, call, stop_on_empty_pool| {
                self.send_route_request(route, call, stop_on_empty_pool, on_event)
            },
            on_switch,
        )
    }
}

fn build_request_body_with_max_tokens(
    config: &LegConfig,
    messages: &[Message],
    tools: &[ToolSpec],
    system_prompt: Option<&str>,
    max_tokens: u32,
) -> Result<String> {
    crate::thinking::ensure_message_image_input_supported(
        config.provider,
        &config.model,
        messages,
    )?;
    let mut api_messages = Vec::new();
    if let Some(system_prompt) = system_prompt {
        api_messages.push(json!({"role": "system", "content": system_prompt}));
    }
    api_messages.extend(chat_messages(messages)?);

    let mut request = json!({
        "model": config.model,
        "messages": api_messages,
        "max_tokens": max_tokens,
        "stream": true,
        "stream_options": {"include_usage": true}
    });
    if let Some(ThinkingRequest::Effort(effort)) = config.thinking.request(max_tokens) {
        request["reasoning_effort"] = Value::String(effort);
    }
    if !tools.is_empty() {
        request["tools"] = Value::Array(
            tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.input_schema
                        }
                    })
                })
                .collect(),
        );
    }

    common::serialize_request(&request, messages, "Chat Completions")
}

fn chat_messages(messages: &[Message]) -> Result<Vec<Value>> {
    let mut output = Vec::new();
    for message in messages {
        match message.role {
            Role::User => {
                let mut text = String::new();
                let mut parts = Vec::new();
                let mut has_text = false;
                let mut has_image = false;
                let mut tool_results = Vec::new();
                for block in &message.content {
                    match block {
                        ContentBlock::Text { text: value } => {
                            has_text = true;
                            text.push_str(value);
                            parts.push(json!({"type": "text", "text": value}));
                        }
                        ContentBlock::Image {
                            source: source @ ImageSource::Base64 { .. },
                        } => {
                            has_image = true;
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": {"url": common::image_data_url(source)}
                            }));
                        }
                        ContentBlock::Image { .. } => {
                            return Err(LegError::Usage(
                                "image attachment was not resolved before provider serialization"
                                    .to_string(),
                            ));
                        }
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } => tool_results.push(json!({
                            "role": "tool",
                            "tool_call_id": tool_use_id,
                            "content": content
                        })),
                        ContentBlock::Thinking { .. } => {
                            return Err(common::reject_thinking_block());
                        }
                        ContentBlock::ToolUse { .. } => {
                            return Err(common::reject_invalid_role_block("user", "tool call"));
                        }
                    }
                }
                if has_text || has_image {
                    let content = if has_image {
                        Value::Array(parts)
                    } else {
                        Value::String(text)
                    };
                    output.push(json!({"role": "user", "content": content}));
                }
                output.extend(tool_results);
            }
            Role::Assistant => {
                let mut text = String::new();
                let mut tool_calls = Vec::new();
                for block in &message.content {
                    match block {
                        ContentBlock::Text { text: value } => text.push_str(value),
                        ContentBlock::ToolUse { id, name, input } => {
                            tool_calls.push(json!({
                                "id": id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": common::tool_arguments(input)?
                                }
                            }));
                        }
                        ContentBlock::Thinking { .. } => {
                            return Err(common::reject_thinking_block());
                        }
                        ContentBlock::Image { .. } => {
                            return Err(common::reject_invalid_role_block("assistant", "image"));
                        }
                        ContentBlock::ToolResult { .. } => {
                            return Err(common::reject_invalid_role_block(
                                "assistant",
                                "tool result",
                            ));
                        }
                    }
                }
                if !text.is_empty() || !tool_calls.is_empty() {
                    let content = if text.is_empty() && !tool_calls.is_empty() {
                        Value::Null
                    } else {
                        Value::String(text)
                    };
                    let mut item = json!({"role": "assistant", "content": content});
                    if !tool_calls.is_empty() {
                        item["tool_calls"] = Value::Array(tool_calls);
                    }
                    output.push(item);
                }
            }
        }
    }
    Ok(output)
}

#[derive(Default)]
struct ChatAssembler {
    started: bool,
    stopped: bool,
    next_index: usize,
    text_index: Option<usize>,
    reasoning_index: Option<usize>,
    text: String,
    refusal: bool,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    block_order: Vec<BlockOrder>,
    open_blocks: Vec<usize>,
    usage: TokenUsage,
    stop_reason: Option<StopReason>,
    provider_stop_reason: Option<String>,
    max_tokens: u32,
}

struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
    block_index: usize,
}

#[derive(Clone, Copy)]
enum BlockOrder {
    Text,
    Tool(usize),
}

impl ChatAssembler {
    fn accept(
        &mut self,
        event: SseEvent,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        if event.name == "ping" {
            return on_event(StreamEvent::Ping);
        }
        if event.name == "error" {
            return self.fail(&event.data, on_event);
        }
        if event.name != "message" {
            return on_event(StreamEvent::Unknown {
                name: event.name,
                data: event.data,
            });
        }
        if event.data == "[DONE]" {
            return self.stop(on_event);
        }

        let data: Value = serde_json::from_str(&event.data).map_err(|error| {
            LegError::Decode(format!("malformed Chat Completions SSE event: {error}"))
        })?;
        if data.get("error").is_some() {
            return self.fail(&event.data, on_event);
        }
        self.ensure_started(&data, on_event)?;
        self.merge_usage(data.get("usage"))?;

        let choices = data
            .get("choices")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                LegError::Decode("Chat Completions chunk omitted choices".to_string())
            })?;
        if let Some(choice) = choices.first() {
            let delta = choice.get("delta").unwrap_or(&Value::Null);
            if chat_reasoning_present(delta) {
                self.accept_reasoning(delta, &data, on_event)?;
            }
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                self.accept_text(text, &data, on_event)?;
            }
            if let Some(text) = delta.get("refusal").and_then(Value::as_str) {
                self.refusal = true;
                self.accept_text(text, &data, on_event)?;
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    self.accept_tool_delta(call, &data, on_event)?;
                }
            }
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                self.provider_stop_reason = Some(reason.to_string());
                self.stop_reason = Some(if self.refusal && reason == "stop" {
                    StopReason::Refusal
                } else {
                    common::finish_reason(reason)
                });
                on_event(StreamEvent::MessageDelta { data: data.clone() })?;
            }
        } else if data.get("usage").is_some() {
            on_event(StreamEvent::MessageDelta { data: data.clone() })?;
        }
        Ok(())
    }

    fn accept_reasoning(
        &mut self,
        _delta: &Value,
        event_data: &Value,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        let index = match self.reasoning_index {
            Some(index) => index,
            None => {
                let index = self.next_index;
                self.next_index += 1;
                self.reasoning_index = Some(index);
                self.open_blocks.push(index);
                on_event(StreamEvent::ContentBlockStart {
                    index,
                    content_block: json!({"type": "reasoning"}),
                })?;
                index
            }
        };
        on_event(StreamEvent::ContentBlockDelta {
            index,
            delta: event_data.clone(),
        })
    }

    fn ensure_started(
        &mut self,
        data: &Value,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        if self.stopped {
            return Err(LegError::Decode(
                "Chat Completions event arrived after [DONE]".to_string(),
            ));
        }
        if !self.started {
            self.started = true;
            on_event(StreamEvent::MessageStart { data: data.clone() })?;
        }
        Ok(())
    }

    fn accept_text(
        &mut self,
        text: &str,
        data: &Value,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        let index = match self.text_index {
            Some(index) => index,
            None => {
                let index = self.next_index;
                self.next_index += 1;
                self.text_index = Some(index);
                self.block_order.push(BlockOrder::Text);
                self.open_blocks.push(index);
                on_event(StreamEvent::ContentBlockStart {
                    index,
                    content_block: json!({"type": "text", "text": ""}),
                })?;
                index
            }
        };
        self.text.push_str(text);
        on_event(StreamEvent::ContentBlockDelta {
            index,
            delta: data.clone(),
        })
    }

    fn accept_tool_delta(
        &mut self,
        delta: &Value,
        event_data: &Value,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        let tool_index = delta
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
            .ok_or_else(|| {
                LegError::Decode("Chat Completions tool delta omitted index".to_string())
            })?;
        if !self.tool_calls.contains_key(&tool_index) {
            let block_index = self.next_index;
            self.next_index += 1;
            self.tool_calls.insert(
                tool_index,
                PartialToolCall {
                    id: String::new(),
                    name: String::new(),
                    arguments: String::new(),
                    block_index,
                },
            );
            self.block_order.push(BlockOrder::Tool(tool_index));
            self.open_blocks.push(block_index);
            on_event(StreamEvent::ContentBlockStart {
                index: block_index,
                content_block: json!({"type": "tool_use"}),
            })?;
        }

        let tool = self
            .tool_calls
            .get_mut(&tool_index)
            .expect("tool call inserted above");
        if let Some(id) = delta.get("id").and_then(Value::as_str) {
            tool.id.push_str(id);
        }
        if let Some(function) = delta.get("function") {
            if let Some(name) = function.get("name").and_then(Value::as_str) {
                tool.name.push_str(name);
            }
            if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                tool.arguments.push_str(arguments);
            }
        }
        on_event(StreamEvent::ContentBlockDelta {
            index: tool.block_index,
            delta: event_data.clone(),
        })
    }

    fn merge_usage(&mut self, value: Option<&Value>) -> Result<()> {
        let Some(value) = value else {
            return Ok(());
        };
        self.usage.input_tokens = value
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .or(self.usage.input_tokens);
        self.usage.output_tokens = value
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .or(self.usage.output_tokens);
        Ok(())
    }

    fn fail(
        &mut self,
        data: &str,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        let (error_type, message, error) = common::stream_error(data);
        on_event(StreamEvent::Error {
            error_type,
            message,
        })?;
        Err(error)
    }

    fn stop(&mut self, on_event: &mut dyn FnMut(StreamEvent) -> Result<()>) -> Result<()> {
        if !self.started {
            return Err(LegError::Decode(
                "Chat Completions stream ended before its first chunk".to_string(),
            ));
        }
        if self.stopped {
            return Err(LegError::Decode(
                "Chat Completions stream contained duplicate [DONE]".to_string(),
            ));
        }
        if self.stop_reason.is_none() {
            return Err(LegError::Decode(
                "Chat Completions stream ended without a finish_reason".to_string(),
            ));
        }
        for index in self.open_blocks.drain(..) {
            on_event(StreamEvent::ContentBlockStop { index })?;
        }
        self.stopped = true;
        on_event(StreamEvent::MessageStop)
    }

    fn finish(self) -> Result<AssistantReply> {
        if !self.stopped {
            return Err(LegError::Decode(
                "Chat Completions stream ended before [DONE]".to_string(),
            ));
        }

        let mut content = Vec::new();
        for block in self.block_order {
            match block {
                BlockOrder::Text if !self.text.is_empty() => {
                    content.push(ContentBlock::text(self.text.clone()));
                }
                BlockOrder::Text => {}
                BlockOrder::Tool(index) => {
                    let tool = self
                        .tool_calls
                        .get(&index)
                        .expect("ordered tool call exists");
                    if tool.id.is_empty() || tool.name.is_empty() {
                        return Err(LegError::Decode(
                            "Chat Completions tool call omitted id or function name".to_string(),
                        ));
                    }
                    content.push(ContentBlock::ToolUse {
                        id: tool.id.clone(),
                        name: tool.name.clone(),
                        input: common::parse_tool_arguments(&tool.arguments)?,
                    });
                }
            }
        }
        if content.is_empty() {
            if let Some(reason) = self.provider_stop_reason.as_deref()
                && reason == "length"
            {
                return Err(LegError::token_limit_reply(self.max_tokens, reason));
            }
            return Err(LegError::Decode(
                "response contained no assistant text or tool call".to_string(),
            ));
        }
        let stop_reason = if self.tool_calls.is_empty() {
            self.stop_reason
        } else {
            Some(StopReason::ToolUse)
        };
        Ok(AssistantReply::from_blocks(
            content,
            self.usage,
            stop_reason,
        ))
    }
}

fn chat_reasoning_present(delta: &Value) -> bool {
    [
        "reasoning_content",
        "reasoning",
        "reasoning_summary",
        "reasoning_details",
        "encrypted_content",
    ]
    .iter()
    .any(|field| {
        delta
            .get(*field)
            .is_some_and(|value| !value.is_null() && !value.as_array().is_some_and(Vec::is_empty))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Credential, DEFAULT_MAX_TOKENS, Provider};
    use crate::error::Result as HttpResult;
    use crate::transport::http::HttpResponse;
    use crate::transport::{RetryPolicy, RetryingHttpClient};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::Duration;

    type CapturedRequest = (String, Vec<(String, String)>, String);

    struct FakeHttp {
        body: String,
        request: RefCell<Option<CapturedRequest>>,
    }

    struct StatusHttp {
        status: u16,
        body: String,
        calls: Rc<Cell<usize>>,
    }

    impl HttpClient for StatusHttp {
        fn post_json(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
            _body: &str,
        ) -> HttpResult<HttpResponse> {
            self.calls.set(self.calls.get() + 1);
            Ok(HttpResponse {
                status: self.status,
                body: self.body.clone(),
                retry_after: None,
            })
        }
    }

    impl HttpClient for FakeHttp {
        fn post_json(
            &self,
            url: &str,
            headers: &[(&str, &str)],
            body: &str,
        ) -> HttpResult<HttpResponse> {
            *self.request.borrow_mut() = Some((
                url.to_string(),
                headers
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.to_string()))
                    .collect(),
                body.to_string(),
            ));
            Ok(HttpResponse {
                status: 200,
                body: self.body.clone(),
                retry_after: None,
            })
        }
    }

    fn config() -> LegConfig {
        LegConfig {
            provider: Provider::OpenAiChatCompletions,
            credential: Credential::Bearer("secret".to_string()),
            base_url: "https://api.openai.com".to_string(),
            openai_responses_url: None,
            openai_flavor: crate::config::OpenAiFlavor::Api,
            model: "test-model".to_string(),
            timeout: Duration::from_secs(5),
            stream_idle_timeout: Duration::from_secs(120),
            bash_timeout_secs: crate::config::DEFAULT_BASH_TIMEOUT_SECS,
            max_tokens: DEFAULT_MAX_TOKENS,
            thinking: crate::thinking::ThinkingConfig::disabled(),
            context_budget: None,
            context_reserve_tokens: None,
            context_keep_recent_tokens: None,
            context_policy: None,
            fallback_routes: Vec::new(),
            max_retries: 0,
            retry_base_delay: Duration::ZERO,
            max_tool_rounds: None,
            system_prompt: Some("be concise".to_string()),
            pre_tool_hook: None,
            hooks: crate::hooks::HookSet::default(),
        }
    }

    fn stream(chunks: &[Value]) -> String {
        chunks
            .iter()
            .map(|chunk| format!("data: {chunk}\n\n"))
            .collect::<String>()
            + "data: [DONE]\n\n"
    }

    fn image_message() -> Message {
        Message::new(
            Role::User,
            vec![
                ContentBlock::text("describe"),
                ContentBlock::Image {
                    source: ImageSource::Base64 {
                        media_type: "image/png".to_string(),
                        data: "aGVsbG8=".to_string(),
                    },
                },
            ],
        )
    }

    #[test]
    fn known_text_only_model_rejects_image_before_http_call() {
        let calls = Rc::new(Cell::new(0));
        let mut config = config();
        config.model = "o3-mini".to_string();
        let client = OpenAiChatCompletionsClient::with_http(
            config,
            StatusHttp {
                status: 200,
                body: String::new(),
                calls: Rc::clone(&calls),
            },
        );

        let call = client.send_conversation_with_attempts(&[image_message()]);

        assert_eq!(call.attempts, 0);
        assert_eq!(calls.get(), 0);
        assert!(matches!(
            call.result,
            Err(LegError::ImageInputUnsupported { provider, model })
                if provider == "openai-chat-completions" && model == "o3-mini"
        ));
    }

    #[test]
    fn unknown_model_image_rejection_is_classified_without_retry() {
        let calls = Rc::new(Cell::new(0));
        let http = RetryingHttpClient::new(
            StatusHttp {
                status: 400,
                body: r#"{"error":{"type":"invalid_request_error","message":"model does not support image input"}}"#.to_string(),
                calls: Rc::clone(&calls),
            },
            RetryPolicy::new(2, Duration::ZERO),
        );
        let mut config = config();
        config.model = "vendor-vision-model".to_string();
        let client = OpenAiChatCompletionsClient::with_http(config, http);

        let call = client.send_conversation_with_attempts(&[image_message()]);

        assert_eq!(call.attempts, 1);
        assert_eq!(calls.get(), 1);
        assert!(matches!(
            call.result,
            Err(LegError::ImageInputUnsupported { provider, model })
                if provider == "openai-chat-completions" && model == "vendor-vision-model"
        ));
    }

    #[test]
    fn streams_text_usage_and_openai_auth() {
        let http = FakeHttp {
            body: stream(&[
                json!({"choices":[{"delta":{"role":"assistant","content":"hello"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1}}),
            ]),
            request: RefCell::new(None),
        };
        let client = OpenAiChatCompletionsClient::with_http(config(), http);
        let mut text = String::new();
        let call = client.send_conversation_streaming_with_attempts(
            &[Message::user("hi")],
            &mut |event| {
                if let StreamEvent::ContentBlockDelta { delta, .. } = event
                    && let Some(value) = delta
                        .pointer("/choices/0/delta/content")
                        .and_then(Value::as_str)
                {
                    text.push_str(value);
                }
                Ok(())
            },
        );
        let reply = call.result.expect("stream parses");
        assert_eq!(text, "hello");
        assert_eq!(reply.text, "hello");
        assert_eq!(reply.usage.input_tokens, Some(3));
        assert_eq!(reply.usage.output_tokens, Some(1));

        let request = client.http.request.borrow();
        let (url, headers, body) = request.as_ref().expect("request captured");
        assert_eq!(url, "https://api.openai.com/v1/chat/completions");
        assert!(
            headers
                .iter()
                .any(|(name, value)| name == "Authorization" && value == "Bearer secret")
        );
        let body: Value = serde_json::from_str(body).expect("request JSON");
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["content"], "hi");
    }

    #[test]
    fn streams_chat_reasoning_content_before_the_assistant_text() {
        let http = FakeHttp {
            body: stream(&[
                json!({"choices":[{"delta":{"role":"assistant","reasoning_content":"plan "},"finish_reason":null}]}),
                json!({"choices":[{"delta":{"reasoning_content":"first"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{"content":"answer"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ]),
            request: RefCell::new(None),
        };
        let client = OpenAiChatCompletionsClient::with_http(config(), http);
        let mut events = Vec::new();
        let reply = client
            .send_conversation_streaming_with_attempts(&[Message::user("think")], &mut |event| {
                events.push(event);
                Ok(())
            })
            .result
            .expect("reasoning stream parses");

        assert_eq!(reply.text, "answer");
        let reasoning: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ContentBlockDelta { delta, .. } => delta
                    .pointer("/choices/0/delta/reasoning_content")
                    .and_then(Value::as_str),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning, ["plan ", "first"]);
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ContentBlockStart {
                content_block,
                ..
            } if content_block["type"] == "reasoning"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ContentBlockDelta { delta, .. }
                if delta.pointer("/choices/0/delta/content")
                    .and_then(Value::as_str)
                    == Some("answer")
        )));
    }

    #[test]
    fn explicit_system_prompt_override_reaches_chat_request() {
        let http = FakeHttp {
            body: stream(&[
                json!({"choices":[{"delta":{"role":"assistant","content":"ok"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ]),
            request: RefCell::new(None),
        };
        let client = OpenAiChatCompletionsClient::with_http(config(), http);
        client
            .send_conversation_with_system_prompt(
                &[Message::user("hi")],
                Some("caller\n\nroot\n\nnested"),
            )
            .result
            .expect("stream parses");

        let request = client.http.request.borrow();
        let (_, _, body) = request.as_ref().expect("request captured");
        let body: Value = serde_json::from_str(body).expect("request JSON");
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "caller\n\nroot\n\nnested");
    }

    #[test]
    fn thinking_effort_is_sent_on_chat_completions_requests() {
        let http = FakeHttp {
            body: stream(&[
                json!({"choices":[{"delta":{"role":"assistant","content":"ok"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ]),
            request: RefCell::new(None),
        };
        let mut config = config();
        config.model = "o3-mini".to_string();
        config.thinking = crate::thinking::ThinkingConfig::resolve(
            Provider::OpenAiChatCompletions,
            &config.model,
            None,
            None,
        )
        .expect("thinking config");
        let client = OpenAiChatCompletionsClient::with_http(config, http);
        client
            .send_conversation(&[Message::user("hi")])
            .expect("response parses");

        let request = client.http.request.borrow();
        let (_, _, body) = request.as_ref().expect("request captured");
        let body: Value = serde_json::from_str(body).expect("request JSON");
        assert_eq!(body["reasoning_effort"], "high");
    }

    #[test]
    fn off_omits_chat_completions_reasoning_field() {
        let http = FakeHttp {
            body: stream(&[
                json!({"choices":[{"delta":{"role":"assistant","content":"ok"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ]),
            request: RefCell::new(None),
        };
        let mut config = config();
        config.model = "o3-mini".to_string();
        config.thinking = crate::thinking::ThinkingConfig::resolve(
            Provider::OpenAiChatCompletions,
            &config.model,
            Some("off".to_string()),
            None,
        )
        .expect("thinking config");
        let client = OpenAiChatCompletionsClient::with_http(config, http);
        client
            .send_conversation(&[Message::user("hi")])
            .expect("response parses");

        let request = client.http.request.borrow();
        let (_, _, body) = request.as_ref().expect("request captured");
        let body: Value = serde_json::from_str(body).expect("request JSON");
        assert!(body.get("reasoning_effort").is_none());
    }

    #[test]
    fn length_finish_without_content_has_dedicated_error() {
        let http = FakeHttp {
            body: stream(&[json!({"choices":[{"delta":{},"finish_reason":"length"}]})]),
            request: RefCell::new(None),
        };
        let mut config = config();
        config.max_tokens = 1024;
        let client = OpenAiChatCompletionsClient::with_http(config, http);

        let error = client
            .send_conversation(&[Message::user("think")])
            .unwrap_err();

        assert!(matches!(
            &error,
            LegError::TokenLimit {
                max_tokens: 1024,
                stop_reason,
            } if stop_reason == "length"
        ));
        assert_eq!(error.kind(), "decode");
        assert_eq!(error.stop_reason(), Some("length"));
        assert!(error.to_string().contains("raise LEG_MAX_TOKENS"));
    }

    #[test]
    fn incrementally_assembles_function_arguments_and_serializes_history() {
        let http = FakeHttp {
            body: stream(&[
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"read","arguments":"{\"path\":"}}]},"finish_reason":null}]}),
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"notes.txt\"}"}}]},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            ]),
            request: RefCell::new(None),
        };
        let tool = ToolSpec::new(
            "read",
            "read a file",
            json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        );
        let history = [
            Message::user("inspect"),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: "old_call".to_string(),
                    name: "read".to_string(),
                    input: json!({"path":"old.txt"}),
                }],
            ),
            Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: "old_call".to_string(),
                    content: "old file".to_string(),
                    is_error: None,
                }],
            ),
        ];
        let client = OpenAiChatCompletionsClient::with_http(config(), http).with_tools(vec![tool]);
        let reply = client
            .send_conversation(&history)
            .expect("tool reply parses");
        assert_eq!(
            reply.content,
            [ContentBlock::ToolUse {
                id: "call_1".to_string(),
                name: "read".to_string(),
                input: json!({"path":"notes.txt"}),
            }]
        );
        assert_eq!(reply.stop_reason, Some(StopReason::ToolUse));

        let request = client.http.request.borrow();
        let (_, _, body) = request.as_ref().expect("request captured");
        let body: Value = serde_json::from_str(body).expect("request JSON");
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "read");
        assert_eq!(body["messages"][2]["tool_calls"][0]["id"], "old_call");
        assert!(body["messages"][2]["content"].is_null());
        assert_eq!(
            body["messages"][2]["tool_calls"][0]["function"]["arguments"],
            "{\"path\":\"old.txt\"}"
        );
        assert_eq!(body["messages"][3]["role"], "tool");
        assert_eq!(body["messages"][3]["tool_call_id"], "old_call");
        assert_eq!(body["messages"][3]["content"], "old file");
    }

    #[test]
    fn maps_user_images_to_chat_completions_image_url_parts() {
        let http = FakeHttp {
            body: stream(&[
                json!({"choices":[{"delta":{"content":"seen"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ]),
            request: RefCell::new(None),
        };
        let image = ContentBlock::Image {
            source: ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: "aGVsbG8=".to_string(),
            },
        };
        let client = OpenAiChatCompletionsClient::with_http(config(), http);
        client
            .send_conversation(&[Message::new(
                Role::User,
                vec![ContentBlock::text("what is this?"), image],
            )])
            .expect("image reply parses");

        let request = client.http.request.borrow();
        let (_, _, body) = request.as_ref().expect("request captured");
        let body: Value = serde_json::from_str(body).expect("request JSON");
        assert_eq!(
            body["messages"][1]["content"][1]["image_url"]["url"],
            "data:image/png;base64,aGVsbG8="
        );
    }

    #[test]
    fn rejects_provider_specific_thinking_blocks_in_history() {
        let error = chat_messages(&[Message::new(
            Role::Assistant,
            vec![ContentBlock::Thinking {
                thinking: "hidden reasoning".to_string(),
                signature: "signature".to_string(),
            }],
        )])
        .unwrap_err();

        assert!(matches!(error, LegError::Usage(_)));
        assert!(error.to_string().contains("original provider"));
    }
}
