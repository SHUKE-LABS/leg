//! OpenAI-compatible Responses transport.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::config::{LegConfig, OpenAiFlavor};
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

/// A transport for `POST /v1/responses`.
pub struct OpenAiResponsesClient<H: HttpClient> {
    config: LegConfig,
    http: H,
    tools: Vec<ToolSpec>,
    routes: RouteState,
}

impl OpenAiResponsesClient<RetryingHttpClient<UreqHttpClient>> {
    /// Creates a client that uses the configured timeout and retry policy.
    pub fn from_config(config: LegConfig) -> Self {
        let http = common::real_http(&config);
        Self::with_http(config, http)
    }
}

impl<H: HttpClient> OpenAiResponsesClient<H> {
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
        let (messages, system_prompt, tools, max_output_tokens): (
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
            max_output_tokens,
        )?;
        let token = common::bearer_token(&route.credential)?;
        let url = match &self.config.openai_responses_url {
            Some(url) => url.clone(),
            None => common::endpoint(&self.config.base_url, "responses"),
        };
        Ok(routes::RouteCall {
            prepared: PreparedRequest {
                url,
                headers: vec![
                    ("Authorization".to_string(), format!("Bearer {token}")),
                    ("content-type".to_string(), "application/json".to_string()),
                ],
                body,
            },
            streaming: true,
            max_tokens: max_output_tokens,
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
        let mut assembler = ResponsesAssembler {
            max_tokens: call.max_tokens,
            ..ResponsesAssembler::default()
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

impl<H: HttpClient> Transport for OpenAiResponsesClient<H> {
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
    max_output_tokens: u32,
) -> Result<String> {
    crate::thinking::ensure_message_image_input_supported(
        config.provider,
        &config.model,
        messages,
    )?;
    let mut request = json!({
        "model": config.model,
        "input": responses_input(messages)?,
        "max_output_tokens": max_output_tokens,
        "stream": true
    });
    if config.openai_flavor == OpenAiFlavor::ChatGpt {
        request["store"] = Value::Bool(false);
    }
    if let Some(ThinkingRequest::Effort(effort)) = config.thinking.request(max_output_tokens) {
        request["reasoning"] = json!({"effort": effort});
    }
    if let Some(instructions) = system_prompt {
        request["instructions"] = Value::String(instructions.to_string());
    }
    if !tools.is_empty() {
        request["tools"] = Value::Array(
            tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.input_schema
                    })
                })
                .collect(),
        );
    }
    common::serialize_request(&request, messages, "Responses")
}

fn responses_input(messages: &[Message]) -> Result<Vec<Value>> {
    let mut output = Vec::new();
    for message in messages {
        match message.role {
            Role::User => {
                let mut content = Vec::new();
                let mut tool_results = Vec::new();
                for block in &message.content {
                    match block {
                        ContentBlock::Text { text } => {
                            content.push(json!({"type": "input_text", "text": text}));
                        }
                        ContentBlock::Image {
                            source: source @ ImageSource::Base64 { .. },
                        } => {
                            content.push(json!({
                                "type": "input_image",
                                "image_url": common::image_data_url(source)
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
                            "type": "function_call_output",
                            "call_id": tool_use_id,
                            "output": content
                        })),
                        ContentBlock::Thinking { .. } => {
                            return Err(common::reject_thinking_block());
                        }
                        ContentBlock::ToolUse { .. } => {
                            return Err(common::reject_invalid_role_block("user", "tool call"));
                        }
                    }
                }
                if !content.is_empty() {
                    output.push(json!({"role": "user", "content": content}));
                }
                output.extend(tool_results);
            }
            Role::Assistant => {
                let mut content = Vec::new();
                let mut tool_calls = Vec::new();
                for block in &message.content {
                    match block {
                        ContentBlock::Text { text } => {
                            content.push(json!({"type": "output_text", "text": text}));
                        }
                        ContentBlock::ToolUse { id, name, input } => {
                            tool_calls.push(json!({
                                "type": "function_call",
                                "call_id": id,
                                "name": name,
                                "arguments": common::tool_arguments(input)?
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
                if !content.is_empty() {
                    output.push(json!({"role": "assistant", "content": content}));
                }
                output.extend(tool_calls);
            }
        }
    }
    Ok(output)
}

#[derive(Default)]
struct ResponsesAssembler {
    started: bool,
    stopped: bool,
    next_index: usize,
    text_indexes: BTreeMap<(usize, usize), usize>,
    tool_indexes: BTreeMap<String, usize>,
    reasoning_indexes: BTreeMap<String, usize>,
    open_blocks: BTreeSet<usize>,
    reply: Option<AssistantReply>,
    max_tokens: u32,
}

impl ResponsesAssembler {
    fn accept(
        &mut self,
        event: SseEvent,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        if event.name == "ping" {
            return on_event(StreamEvent::Ping);
        }
        let data: Value = match serde_json::from_str(&event.data) {
            Ok(data) => data,
            Err(_) if event.name == "error" => {
                return self.fail(&event.data, on_event);
            }
            Err(error) => {
                return Err(LegError::Decode(format!(
                    "malformed Responses SSE event: {error}"
                )));
            }
        };
        let event_type = data
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(&event.name);
        if event_type == "error" || event.name == "error" {
            return self.fail(&event.data, on_event);
        }
        if event_type == "response.failed" {
            return self.fail(&event.data, on_event);
        }
        if matches!(event_type, "response.completed" | "response.incomplete") {
            return self.complete(&data, on_event);
        }

        self.ensure_started(&data, on_event)?;
        match event_type {
            "response.created" | "response.in_progress" => {}
            "response.output_item.added" => {
                self.start_output_item(&data, on_event)?;
            }
            "response.content_part.added" => {
                self.start_text_block(&data, on_event)?;
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                let index = self.ensure_text_block(&data, on_event)?;
                let delta = data
                    .get("delta")
                    .and_then(Value::as_str)
                    .ok_or_else(|| LegError::Decode(format!("{event_type} event omitted delta")))?;
                if delta.is_empty() {
                    return Ok(());
                }
                on_event(StreamEvent::ContentBlockDelta {
                    index,
                    delta: data.clone(),
                })?;
            }
            "response.function_call_arguments.delta" => {
                let index = self.ensure_tool_block(&data, on_event)?;
                on_event(StreamEvent::ContentBlockDelta {
                    index,
                    delta: data.clone(),
                })?;
            }
            "response.reasoning_summary_part.added" => {
                self.ensure_reasoning_block(&data, on_event)?;
            }
            "response.reasoning_summary_text.delta" => {
                let index = self.ensure_reasoning_block(&data, on_event)?;
                let delta = data.get("delta").and_then(Value::as_str).ok_or_else(|| {
                    LegError::Decode(
                        "response.reasoning_summary_text.delta omitted delta".to_string(),
                    )
                })?;
                if !delta.is_empty() {
                    on_event(StreamEvent::ContentBlockDelta {
                        index,
                        delta: data.clone(),
                    })?;
                }
            }
            "response.reasoning_text.delta" => {
                let index = self.ensure_reasoning_block(&data, on_event)?;
                let delta = data.get("delta").and_then(Value::as_str).ok_or_else(|| {
                    LegError::Decode("response.reasoning_text.delta omitted delta".to_string())
                })?;
                if !delta.is_empty() {
                    on_event(StreamEvent::ContentBlockDelta {
                        index,
                        delta: data.clone(),
                    })?;
                }
            }
            "response.reasoning_summary_part.done"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_text.done" => {}
            "response.content_part.done" => {
                if let Some(index) = self.text_index(&data) {
                    self.close_block(index, on_event)?;
                }
            }
            "response.output_item.done" => {
                if let Some(index) = self.tool_index(&data) {
                    self.close_block(index, on_event)?;
                } else if let Some(index) = self.reasoning_index(&data) {
                    self.close_block(index, on_event)?;
                }
            }
            _ => {
                on_event(StreamEvent::Unknown {
                    name: event_type.to_string(),
                    data: event.data,
                })?;
            }
        }
        Ok(())
    }

    fn ensure_started(
        &mut self,
        data: &Value,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        if self.stopped {
            return Err(LegError::Decode(
                "Responses event arrived after the terminal response event".to_string(),
            ));
        }
        if !self.started {
            self.started = true;
            on_event(StreamEvent::MessageStart { data: data.clone() })?;
        }
        Ok(())
    }

    fn start_output_item(
        &mut self,
        data: &Value,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        let Some(item) = data.get("item") else {
            return Err(LegError::Decode(
                "response.output_item.added omitted item".to_string(),
            ));
        };
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => return self.start_reasoning(data, item, on_event),
            Some("function_call") => {}
            _ => return Ok(()),
        }
        let key = item
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| item.get("call_id").and_then(Value::as_str))
            .ok_or_else(|| LegError::Decode("Responses function call omitted item id".to_string()))?
            .to_string();
        if self.tool_indexes.contains_key(&key) {
            return Err(LegError::Decode(format!(
                "duplicate Responses function call item {key:?}"
            )));
        }
        let index = self.allocate_block();
        self.tool_indexes.insert(key, index);
        let mut content_block = json!({"type": "tool_use"});
        if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
            content_block["id"] = Value::String(call_id.to_string());
        }
        if let Some(name) = item.get("name").and_then(Value::as_str) {
            content_block["name"] = Value::String(name.to_string());
        }
        on_event(StreamEvent::ContentBlockStart {
            index,
            content_block,
        })
    }

    fn start_reasoning(
        &mut self,
        data: &Value,
        item: &Value,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        let key = reasoning_key(data).ok_or_else(|| {
            LegError::Decode("Responses reasoning item omitted id or output_index".to_string())
        })?;
        if self.reasoning_indexes.contains_key(&key) {
            return Err(LegError::Decode(format!(
                "duplicate Responses reasoning item {key:?}"
            )));
        }
        let index = self.allocate_block();
        self.reasoning_indexes.insert(key, index);
        if let Some(output_key) = reasoning_output_key(data) {
            self.reasoning_indexes.insert(output_key, index);
        }
        on_event(StreamEvent::ContentBlockStart {
            index,
            content_block: item.clone(),
        })
    }

    fn ensure_reasoning_block(
        &mut self,
        data: &Value,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<usize> {
        let key = reasoning_key(data).ok_or_else(|| {
            LegError::Decode(
                "Responses reasoning event omitted item_id or output_index".to_string(),
            )
        })?;
        if let Some(index) = self.reasoning_index_for_event(data) {
            return Ok(index);
        }
        let index = self.allocate_block();
        self.reasoning_indexes.insert(key, index);
        if let Some(output_key) = reasoning_output_key(data) {
            self.reasoning_indexes.insert(output_key, index);
        }
        on_event(StreamEvent::ContentBlockStart {
            index,
            content_block: json!({"type": "reasoning"}),
        })?;
        Ok(index)
    }

    fn start_text_block(
        &mut self,
        data: &Value,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        let part = data.get("part").unwrap_or(&Value::Null);
        if part.get("type").and_then(Value::as_str) != Some("output_text") {
            return Ok(());
        }
        let (output, content) = output_content_index(data)?;
        if self.text_indexes.contains_key(&(output, content)) {
            return Err(LegError::Decode(
                "duplicate Responses output text content part".to_string(),
            ));
        }
        let index = self.allocate_block();
        self.text_indexes.insert((output, content), index);
        on_event(StreamEvent::ContentBlockStart {
            index,
            content_block: part.clone(),
        })
    }

    fn ensure_text_block(
        &mut self,
        data: &Value,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<usize> {
        let key = output_content_index(data)?;
        if let Some(index) = self.text_indexes.get(&key) {
            return Ok(*index);
        }
        let index = self.allocate_block();
        self.text_indexes.insert(key, index);
        on_event(StreamEvent::ContentBlockStart {
            index,
            content_block: json!({"type": "output_text", "text": ""}),
        })?;
        Ok(index)
    }

    fn ensure_tool_block(
        &mut self,
        data: &Value,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<usize> {
        let key = data
            .get("item_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                LegError::Decode(
                    "response.function_call_arguments.delta omitted item_id".to_string(),
                )
            })?
            .to_string();
        if let Some(index) = self.tool_indexes.get(&key) {
            return Ok(*index);
        }
        let index = self.allocate_block();
        self.tool_indexes.insert(key, index);
        on_event(StreamEvent::ContentBlockStart {
            index,
            content_block: json!({"type": "tool_use"}),
        })?;
        Ok(index)
    }

    fn text_index(&self, data: &Value) -> Option<usize> {
        let key = output_content_index(data).ok()?;
        self.text_indexes.get(&key).copied()
    }

    fn tool_index(&self, data: &Value) -> Option<usize> {
        let item = data.get("item")?;
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return None;
        }
        let key = item
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| item.get("call_id").and_then(Value::as_str))?;
        self.tool_indexes.get(key).copied()
    }

    fn reasoning_index(&self, data: &Value) -> Option<usize> {
        let item = data.get("item")?;
        if item.get("type").and_then(Value::as_str) != Some("reasoning") {
            return None;
        }
        self.reasoning_index_for_event(data)
    }

    fn reasoning_index_for_event(&self, data: &Value) -> Option<usize> {
        reasoning_key(data)
            .and_then(|key| self.reasoning_indexes.get(&key).copied())
            .or_else(|| {
                reasoning_output_key(data).and_then(|key| self.reasoning_indexes.get(&key).copied())
            })
    }

    fn allocate_block(&mut self) -> usize {
        let index = self.next_index;
        self.next_index += 1;
        self.open_blocks.insert(index);
        index
    }

    fn close_block(
        &mut self,
        index: usize,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        if self.open_blocks.remove(&index) {
            on_event(StreamEvent::ContentBlockStop { index })?;
        }
        Ok(())
    }

    fn complete(
        &mut self,
        data: &Value,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        self.ensure_started(data, on_event)?;
        let response = data.get("response").ok_or_else(|| {
            LegError::Decode("terminal Responses event omitted response".to_string())
        })?;
        let reply = parse_response(response, self.max_tokens)?;
        for index in std::mem::take(&mut self.open_blocks) {
            on_event(StreamEvent::ContentBlockStop { index })?;
        }
        on_event(StreamEvent::MessageDelta { data: data.clone() })?;
        on_event(StreamEvent::MessageStop)?;
        self.reply = Some(reply);
        self.stopped = true;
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

    fn finish(self) -> Result<AssistantReply> {
        if !self.stopped {
            return Err(LegError::Decode(
                "Responses stream ended before response.completed".to_string(),
            ));
        }
        self.reply.ok_or_else(|| {
            LegError::Decode("Responses stream ended without an assembled reply".to_string())
        })
    }
}

fn reasoning_key(data: &Value) -> Option<String> {
    data.get("item_id")
        .and_then(Value::as_str)
        .or_else(|| {
            data.get("item")
                .and_then(|item| item.get("id"))
                .and_then(Value::as_str)
        })
        .map(str::to_string)
        .or_else(|| reasoning_output_key(data))
}

fn reasoning_output_key(data: &Value) -> Option<String> {
    data.get("output_index")
        .and_then(Value::as_u64)
        .map(|index| format!("output:{index}"))
}

fn output_content_index(data: &Value) -> Result<(usize, usize)> {
    let output = data
        .get("output_index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .ok_or_else(|| LegError::Decode("Responses event omitted output_index".to_string()))?;
    let content = data
        .get("content_index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .ok_or_else(|| LegError::Decode("Responses event omitted content_index".to_string()))?;
    Ok((output, content))
}

fn parse_response(response: &Value, max_tokens: u32) -> Result<AssistantReply> {
    let output = response
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| LegError::Decode("Responses body omitted output items".to_string()))?;
    let mut content = Vec::new();
    let mut refusal = false;
    for item in output {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    for part in parts {
                        match part.get("type").and_then(Value::as_str) {
                            Some("output_text") => {
                                let text =
                                    part.get("text").and_then(Value::as_str).ok_or_else(|| {
                                        LegError::Decode(
                                            "Responses output_text omitted text".to_string(),
                                        )
                                    })?;
                                content.push(ContentBlock::text(text));
                            }
                            Some("refusal") => {
                                let text = part.get("refusal").and_then(Value::as_str).ok_or_else(
                                    || {
                                        LegError::Decode(
                                            "Responses refusal omitted text".to_string(),
                                        )
                                    },
                                )?;
                                refusal = true;
                                content.push(ContentBlock::text(text));
                            }
                            _ => {}
                        }
                    }
                }
            }
            Some("function_call") => {
                let id = item.get("call_id").and_then(Value::as_str).ok_or_else(|| {
                    LegError::Decode("Responses function call omitted call_id".to_string())
                })?;
                let name = item.get("name").and_then(Value::as_str).ok_or_else(|| {
                    LegError::Decode("Responses function call omitted name".to_string())
                })?;
                let arguments = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        LegError::Decode("Responses function call omitted arguments".to_string())
                    })?;
                content.push(ContentBlock::ToolUse {
                    id: id.to_string(),
                    name: name.to_string(),
                    input: common::parse_tool_arguments(arguments)?,
                });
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
    if !has_tool_use && !has_text {
        if response.get("status").and_then(Value::as_str) == Some("incomplete")
            && let Some(stop_reason) = response
                .pointer("/incomplete_details/reason")
                .and_then(Value::as_str)
            && stop_reason == "max_output_tokens"
        {
            return Err(LegError::token_limit_reply(max_tokens, stop_reason));
        }
        return Err(LegError::Decode(
            "response contained no assistant text or tool call".to_string(),
        ));
    }

    let usage = response
        .get("usage")
        .map_or_else(TokenUsage::default, |usage| TokenUsage {
            input_tokens: usage.get("input_tokens").and_then(Value::as_u64),
            output_tokens: usage.get("output_tokens").and_then(Value::as_u64),
        });
    let stop_reason = if has_tool_use {
        Some(StopReason::ToolUse)
    } else if refusal {
        Some(StopReason::Refusal)
    } else if response
        .pointer("/incomplete_details/reason")
        .and_then(Value::as_str)
        == Some("max_output_tokens")
    {
        Some(StopReason::MaxTokens)
    } else {
        Some(StopReason::EndTurn)
    };
    Ok(AssistantReply::from_blocks(content, usage, stop_reason))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Credential, DEFAULT_MAX_TOKENS, Provider};
    use crate::error::Result as LegResult;
    use crate::transport::http::{HttpClient, HttpResponse};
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
        ) -> LegResult<HttpResponse> {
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
        ) -> LegResult<HttpResponse> {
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
            provider: Provider::OpenAiResponses,
            credential: Credential::Bearer("secret".to_string()),
            base_url: "https://api.openai.com/v1".to_string(),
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

    fn event(name: &str, data: Value) -> String {
        format!("event: {name}\ndata: {data}\n\n")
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
        let client = OpenAiResponsesClient::with_http(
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
                if provider == "openai-responses" && model == "o3-mini"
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
        let client = OpenAiResponsesClient::with_http(config, http);

        let call = client.send_conversation_with_attempts(&[image_message()]);

        assert_eq!(call.attempts, 1);
        assert_eq!(calls.get(), 1);
        assert!(matches!(
            call.result,
            Err(LegError::ImageInputUnsupported { provider, model })
                if provider == "openai-responses" && model == "vendor-vision-model"
        ));
    }

    fn tool_response() -> Value {
        json!({
            "id":"resp_1",
            "status":"completed",
            "output":[{
                "type":"function_call",
                "id":"fc_1",
                "call_id":"call_1",
                "name":"read",
                "arguments":"{\"path\":\"notes.txt\"}"
            }],
            "usage":{"input_tokens":4,"output_tokens":2}
        })
    }

    #[test]
    fn assembles_function_call_events_and_maps_responses_history() {
        let response = tool_response();
        let body = [
            event(
                "response.created",
                json!({"type":"response.created","response":{"id":"resp_1"}}),
            ),
            event(
                "response.output_item.added",
                json!({"type":"response.output_item.added","output_index":0,"item":{
                    "type":"function_call","id":"fc_1","call_id":"call_1","name":"read","arguments":""
                }}),
            ),
            event(
                "response.function_call_arguments.delta",
                json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":0,"delta":"{\"path\":\"notes.txt\"}"}),
            ),
            event(
                "response.output_item.done",
                json!({"type":"response.output_item.done","output_index":0,"item":{
                    "type":"function_call","id":"fc_1","call_id":"call_1","name":"read","arguments":"{\"path\":\"notes.txt\"}"
                }}),
            ),
            event(
                "response.completed",
                json!({"type":"response.completed","response":response}),
            ),
        ]
        .join("");
        let http = FakeHttp {
            body,
            request: RefCell::new(None),
        };
        let tool = ToolSpec::new(
            "read",
            "read a file",
            json!({"type":"object","properties":{"path":{"type":"string"}}}),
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
        let client = OpenAiResponsesClient::with_http(config(), http).with_tools(vec![tool]);
        let reply = client
            .send_conversation(&history)
            .expect("function-call response parses");
        assert_eq!(
            reply.content,
            [ContentBlock::ToolUse {
                id: "call_1".to_string(),
                name: "read".to_string(),
                input: json!({"path":"notes.txt"}),
            }]
        );
        assert_eq!(reply.stop_reason, Some(StopReason::ToolUse));
        assert_eq!(reply.usage.input_tokens, Some(4));

        let request = client.http.request.borrow();
        let (url, headers, body) = request.as_ref().expect("request captured");
        assert_eq!(url, "https://api.openai.com/v1/responses");
        assert!(
            headers
                .iter()
                .any(|(name, value)| name == "Authorization" && value == "Bearer secret")
        );
        let body: Value = serde_json::from_str(body).expect("request JSON");
        assert_eq!(body["stream"], true);
        assert!(body.get("store").is_none());
        assert_eq!(body["instructions"], "be concise");
        assert_eq!(body["tools"][0]["name"], "read");
        assert_eq!(body["input"][1]["type"], "function_call");
        assert_eq!(body["input"][2]["type"], "function_call_output");
    }

    #[test]
    fn chatgpt_flavor_posts_to_full_url_override_with_store_disabled() {
        let response = json!({
            "status":"completed",
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],
            "usage":{"input_tokens":1,"output_tokens":1}
        });
        let body = [
            event(
                "response.created",
                json!({"type":"response.created","response":{"id":"resp_chatgpt"}}),
            ),
            event(
                "response.completed",
                json!({"type":"response.completed","response":response}),
            ),
        ]
        .join("");
        let mut config = config();
        config.base_url = "https://ignored.example/v1".to_string();
        config.openai_responses_url =
            Some("https://chatgpt.example/backend-api/codex/responses".to_string());
        config.openai_flavor = OpenAiFlavor::ChatGpt;
        let http = FakeHttp {
            body,
            request: RefCell::new(None),
        };
        let client = OpenAiResponsesClient::with_http(config, http);
        let reply = client
            .send_conversation(&[Message::user("hi")])
            .expect("response parses");
        assert_eq!(reply.content, [ContentBlock::text("ok")]);

        let request = client.http.request.borrow();
        let (url, _, body) = request.as_ref().expect("request captured");
        assert_eq!(url, "https://chatgpt.example/backend-api/codex/responses");
        let body: Value = serde_json::from_str(body).expect("request JSON");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
    }

    #[test]
    fn explicit_system_prompt_override_reaches_responses_request() {
        let response = json!({
            "status":"completed",
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],
            "usage":{"input_tokens":1,"output_tokens":1}
        });
        let body = [
            event(
                "response.created",
                json!({"type":"response.created","response":{"id":"resp_override"}}),
            ),
            event(
                "response.completed",
                json!({"type":"response.completed","response":response}),
            ),
        ]
        .join("");
        let http = FakeHttp {
            body,
            request: RefCell::new(None),
        };
        let client = OpenAiResponsesClient::with_http(config(), http);
        client
            .send_conversation_with_system_prompt(
                &[Message::user("hi")],
                Some("caller\n\nroot\n\nnested"),
            )
            .result
            .expect("response parses");

        let request = client.http.request.borrow();
        let (_, _, body) = request.as_ref().expect("request captured");
        let body: Value = serde_json::from_str(body).expect("request JSON");
        assert_eq!(body["instructions"], "caller\n\nroot\n\nnested");
    }

    #[test]
    fn thinking_effort_is_sent_on_responses_requests() {
        let response = json!({
            "status":"completed",
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],
            "usage":{"input_tokens":1,"output_tokens":1}
        });
        let event_body = [
            event(
                "response.created",
                json!({"type":"response.created","response":{"id":"resp_thinking"}}),
            ),
            event(
                "response.completed",
                json!({"type":"response.completed","response":response}),
            ),
        ]
        .join("");
        let mut config = config();
        config.model = "o3-mini".to_string();
        config.thinking = crate::thinking::ThinkingConfig::resolve(
            Provider::OpenAiResponses,
            &config.model,
            None,
            None,
        )
        .expect("thinking config");
        let http = FakeHttp {
            body: event_body.clone(),
            request: RefCell::new(None),
        };
        let client = OpenAiResponsesClient::with_http(config, http);
        client
            .send_conversation(&[Message::user("hi")])
            .expect("response parses");

        let request = client.http.request.borrow();
        let (_, _, body) = request.as_ref().expect("request captured");
        let body: Value = serde_json::from_str(body).expect("request JSON");
        assert_eq!(body["reasoning"]["effort"], "high");
    }

    #[test]
    fn max_thinking_clamps_to_high_and_completes_responses_turn() {
        let response = json!({
            "status":"completed",
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],
            "usage":{"input_tokens":1,"output_tokens":1}
        });
        let event_body = [
            event(
                "response.created",
                json!({"type":"response.created","response":{"id":"resp_max"}}),
            ),
            event(
                "response.completed",
                json!({"type":"response.completed","response":response}),
            ),
        ]
        .join("");
        let mut config = config();
        config.model = "o3-mini".to_string();
        config.thinking = crate::thinking::ThinkingConfig::resolve(
            Provider::OpenAiResponses,
            &config.model,
            Some("max".to_string()),
            None,
        )
        .expect("thinking config");
        let http = FakeHttp {
            body: event_body,
            request: RefCell::new(None),
        };
        let client = OpenAiResponsesClient::with_http(config, http);
        client
            .send_conversation(&[Message::user("hi")])
            .expect("max-clamped response parses");

        let request = client.http.request.borrow();
        let (_, _, body) = request.as_ref().expect("request captured");
        let body: Value = serde_json::from_str(body).expect("request JSON");
        assert_eq!(body["reasoning"]["effort"], "high");
    }

    #[test]
    fn thinking_override_and_off_are_reflected_in_responses_body() {
        let response = json!({
            "status":"completed",
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],
            "usage":{"input_tokens":1,"output_tokens":1}
        });
        let event_body = [
            event(
                "response.created",
                json!({"type":"response.created","response":{"id":"resp_override"}}),
            ),
            event(
                "response.completed",
                json!({"type":"response.completed","response":response}),
            ),
        ]
        .join("");
        let mut override_config = config();
        override_config.model = "vendor-reasoning-model".to_string();
        override_config.thinking = crate::thinking::ThinkingConfig::resolve(
            Provider::OpenAiResponses,
            &override_config.model,
            Some("high".to_string()),
            Some(r#"{"high":"medium"}"#.to_string()),
        )
        .expect("thinking config");
        let http = FakeHttp {
            body: event_body.clone(),
            request: RefCell::new(None),
        };
        let client = OpenAiResponsesClient::with_http(override_config, http);
        client
            .send_conversation(&[Message::user("hi")])
            .expect("response parses");
        let request = client.http.request.borrow();
        let (_, _, request_body) = request.as_ref().expect("request captured");
        let request_body: Value = serde_json::from_str(request_body).expect("request JSON");
        assert_eq!(request_body["reasoning"]["effort"], "medium");

        let mut off_config = config();
        off_config.model = "o3-mini".to_string();
        off_config.thinking = crate::thinking::ThinkingConfig::resolve(
            Provider::OpenAiResponses,
            &off_config.model,
            Some("off".to_string()),
            None,
        )
        .expect("thinking config");
        let http = FakeHttp {
            body: event_body,
            request: RefCell::new(None),
        };
        let client = OpenAiResponsesClient::with_http(off_config, http);
        client
            .send_conversation(&[Message::user("hi")])
            .expect("response parses");
        let request = client.http.request.borrow();
        let (_, _, request_body) = request.as_ref().expect("request captured");
        let request_body: Value = serde_json::from_str(request_body).expect("request JSON");
        assert!(request_body.get("reasoning").is_none());
    }

    #[test]
    fn streams_output_text_and_maps_user_images() {
        let response = json!({
            "status":"completed",
            "output":[{
                "type":"message",
                "role":"assistant",
                "content":[{"type":"output_text","text":"hello"}]
            }],
            "usage":{"input_tokens":2,"output_tokens":1}
        });
        let body = [
            event(
                "response.created",
                json!({"type":"response.created","response":{"id":"resp_2"}}),
            ),
            event(
                "response.output_item.added",
                json!({"type":"response.output_item.added","output_index":0,"item":{
                    "type":"message","id":"msg_1","role":"assistant","content":[]
                }}),
            ),
            event(
                "response.content_part.added",
                json!({"type":"response.content_part.added","output_index":0,"content_index":0,"part":{
                    "type":"output_text","text":""
                }}),
            ),
            event(
                "response.output_text.delta",
                json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"hello"}),
            ),
            event(
                "response.completed",
                json!({"type":"response.completed","response":response}),
            ),
        ]
        .join("");
        let http = FakeHttp {
            body,
            request: RefCell::new(None),
        };
        let client = OpenAiResponsesClient::with_http(config(), http);
        let image = ContentBlock::Image {
            source: ImageSource::Base64 {
                media_type: "image/jpeg".to_string(),
                data: "aGVsbG8=".to_string(),
            },
        };
        let mut streamed = String::new();
        let reply = client
            .send_conversation_streaming_with_attempts(
                &[Message::new(
                    Role::User,
                    vec![ContentBlock::text("describe"), image],
                )],
                &mut |event| {
                    if let StreamEvent::ContentBlockDelta { delta, .. } = event
                        && delta.get("type").and_then(Value::as_str)
                            == Some("response.output_text.delta")
                    {
                        streamed.push_str(delta.get("delta").and_then(Value::as_str).unwrap());
                    }
                    Ok(())
                },
            )
            .result
            .expect("text response parses");
        assert_eq!(streamed, "hello");
        assert_eq!(reply.text, "hello");

        let request = client.http.request.borrow();
        let (_, _, body) = request.as_ref().expect("request captured");
        let body: Value = serde_json::from_str(body).expect("request JSON");
        assert_eq!(body["input"][0]["content"][1]["type"], "input_image");
        assert_eq!(
            body["input"][0]["content"][1]["image_url"],
            "data:image/jpeg;base64,aGVsbG8="
        );
    }

    #[test]
    fn streams_reasoning_summary_deltas_before_output_text() {
        let response = json!({
            "status":"completed",
            "output":[
                {
                    "type":"reasoning",
                    "id":"rs_1",
                    "summary":[{"type":"summary_text","text":"plan"}],
                    "content":[{"type":"reasoning_text","text":"private"}]
                },
                {
                    "type":"message",
                    "role":"assistant",
                    "content":[{"type":"output_text","text":"answer"}]
                }
            ],
            "usage":{"input_tokens":3,"output_tokens":2}
        });
        let body = [
            event(
                "response.created",
                json!({"type":"response.created","response":{"id":"resp_reasoning"}}),
            ),
            event(
                "response.output_item.added",
                json!({"type":"response.output_item.added","output_index":0,"item":{
                    "type":"reasoning","id":"rs_1","summary":[]
                }}),
            ),
            event(
                "response.reasoning_text.delta",
                json!({"type":"response.reasoning_text.delta","item_id":"rs_1","output_index":0,"content_index":0,"delta":"private"}),
            ),
            event(
                "response.reasoning_text.done",
                json!({"type":"response.reasoning_text.done","item_id":"rs_1","output_index":0,"content_index":0,"text":"private"}),
            ),
            event(
                "response.reasoning_summary_part.added",
                json!({"type":"response.reasoning_summary_part.added","item_id":"rs_1","output_index":0,"summary_index":0,"part":{
                    "type":"summary_text","text":""
                }}),
            ),
            event(
                "response.reasoning_summary_text.delta",
                json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"summary_index":0,"delta":"plan"}),
            ),
            event(
                "response.reasoning_summary_text.done",
                json!({"type":"response.reasoning_summary_text.done","item_id":"rs_1","output_index":0,"summary_index":0,"text":"plan"}),
            ),
            event(
                "response.output_item.done",
                json!({"type":"response.output_item.done","output_index":0,"item":{
                    "type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"plan"}],
                    "content":[{"type":"reasoning_text","text":"private"}]
                }}),
            ),
            event(
                "response.output_item.added",
                json!({"type":"response.output_item.added","output_index":1,"item":{
                    "type":"message","id":"msg_1","role":"assistant","content":[]
                }}),
            ),
            event(
                "response.content_part.added",
                json!({"type":"response.content_part.added","output_index":1,"content_index":0,"part":{
                    "type":"output_text","text":""
                }}),
            ),
            event(
                "response.output_text.delta",
                json!({"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"answer"}),
            ),
            event(
                "response.completed",
                json!({"type":"response.completed","response":response}),
            ),
        ]
        .join("");
        let http = FakeHttp {
            body,
            request: RefCell::new(None),
        };
        let client = OpenAiResponsesClient::with_http(config(), http);
        let mut events = Vec::new();
        let reply = client
            .send_conversation_streaming_with_attempts(&[Message::user("think")], &mut |event| {
                events.push(event);
                Ok(())
            })
            .result
            .expect("reasoning response parses");

        assert_eq!(reply.text, "answer");
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ContentBlockDelta { delta, .. }
                if delta["type"] == "response.reasoning_text.delta"
                    && delta["delta"] == "private"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ContentBlockDelta { delta, .. }
                if delta["type"] == "response.reasoning_summary_text.delta"
                    && delta["delta"] == "plan"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ContentBlockDelta { delta, .. }
                if delta["type"] == "response.output_text.delta"
                    && delta["delta"] == "answer"
        )));
    }

    #[test]
    fn incomplete_output_token_limit_without_content_has_dedicated_error() {
        let response = json!({
            "status":"incomplete",
            "output":[],
            "incomplete_details":{"reason":"max_output_tokens"}
        });
        let body = event(
            "response.incomplete",
            json!({"type":"response.incomplete","response":response}),
        );
        let http = FakeHttp {
            body,
            request: RefCell::new(None),
        };
        let mut config = config();
        config.max_tokens = 1024;
        let client = OpenAiResponsesClient::with_http(config, http);

        let error = client
            .send_conversation(&[Message::user("think")])
            .unwrap_err();

        assert!(matches!(
            &error,
            LegError::TokenLimit {
                max_tokens: 1024,
                stop_reason,
            } if stop_reason == "max_output_tokens"
        ));
        assert_eq!(error.stop_reason(), Some("max_output_tokens"));
    }

    #[test]
    fn rejects_provider_specific_thinking_blocks_in_history() {
        let error = responses_input(&[Message::new(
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
