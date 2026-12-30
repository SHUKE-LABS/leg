//! Provider transport boundary.
//!
//! This module defines the seam between leg's typed model and a concrete
//! provider client. [`Transport`] is the stable boundary the CLI and tests
//! depend on; the [`claude`] submodule provides a Claude-compatible Messages
//! client, while [`openai`] provides OpenAI-compatible Chat Completions and
//! Responses clients. The [`http`] module isolates underlying HTTP execution so
//! provider request/response logic can be tested without a network.

pub mod claude;
pub mod http;
pub mod openai;
pub(crate) mod provider;
pub mod retry;
pub mod routes;
mod sse;

use crate::error::{LegError, Result};
use crate::model::{AssistantReply, Message, Prompt};

pub use retry::{RetryPolicy, RetryingHttpClient};

/// Maps an error reply whose body is an HTML page, such as one from a proxy, to
/// an error with the status code and the page title. `None` for any other body.
pub(crate) fn html_error(status: u16, body: &str) -> Option<LegError> {
    let page = body.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    // ASCII lowercasing keeps byte offsets, so they are valid in `page` too.
    let lower = page.to_ascii_lowercase();
    if !lower.starts_with('<') || !(lower.contains("<!doctype html") || lower.contains("<html")) {
        return None;
    }
    let title =
        html_title(page, &lower).unwrap_or_else(|| "HTML error page without a title".to_string());
    Some(match status {
        // These two variants print no status code of their own.
        401 => LegError::Auth(format!("HTTP {status}: {title}")),
        429 => LegError::RateLimited(format!("HTTP {status}: {title}")),
        500..=599 => LegError::Server {
            status,
            error_type: None,
            message: title,
        },
        _ => LegError::Api {
            status,
            error_type: None,
            message: title,
        },
    })
}

fn html_title(page: &str, lower: &str) -> Option<String> {
    let tag = lower.find("<title")?;
    let start = tag + lower[tag..].find('>')? + 1;
    let end = start + lower[start..].find("</title")?;
    let title = page[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!title.is_empty()).then_some(title)
}

/// One provider event emitted while a response is streaming.
///
/// Message and content-block payloads retain their provider JSON shape so
/// callers can observe metadata beyond the fields used to assemble a reply.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// The provider began an assistant message.
    MessageStart {
        /// The provider's `message_start` payload.
        data: serde_json::Value,
    },
    /// The provider began one content block.
    ContentBlockStart {
        /// The block's index in the assistant reply.
        index: usize,
        /// The provider's initial content-block object.
        content_block: serde_json::Value,
    },
    /// The provider emitted a content-block delta.
    ContentBlockDelta {
        /// The block's index in the assistant reply.
        index: usize,
        /// The provider's delta object.
        delta: serde_json::Value,
    },
    /// The provider finished one content block.
    ContentBlockStop {
        /// The block's index in the assistant reply.
        index: usize,
    },
    /// The provider emitted message-level metadata.
    MessageDelta {
        /// The provider's `message_delta` payload.
        data: serde_json::Value,
    },
    /// The provider finished the assistant message.
    MessageStop,
    /// The provider sent an SSE ping.
    Ping,
    /// The provider sent a stream-level error event.
    Error {
        /// The provider's error type, when supplied.
        error_type: Option<String>,
        /// The provider's error message.
        message: String,
    },
    /// A valid but currently unrecognized provider event.
    Unknown {
        /// The SSE event name.
        name: String,
        /// The raw event data.
        data: String,
    },
}

/// A transport call's result and the number of provider attempts it used.
///
/// Attempts count provider-call invocations, including retries and calls from
/// earlier tool-loop rounds. Concrete clients report zero for local request
/// construction failures; the default counts one call for transports without
/// lower-level attempt metadata.
///
/// The [`trace`](TransportCall::trace) records which model served the call
/// and which routes it switched through, so a turn's request record can name
/// the model that actually answered.
#[derive(Debug)]
pub struct TransportCall<T> {
    /// The reply or terminal error.
    pub result: Result<T>,
    /// Total provider attempts used for this call.
    pub attempts: u64,
    /// The ordered route trace of this call.
    pub trace: routes::CallTrace,
}

impl<T> TransportCall<T> {
    /// Creates a transport call result with its attempt count.
    pub fn new(result: Result<T>, attempts: u64) -> Self {
        Self {
            result,
            attempts,
            trace: routes::CallTrace::default(),
        }
    }

    /// Creates a transport call result with its attempt count and route trace.
    pub fn with_trace(result: Result<T>, attempts: u64, trace: routes::CallTrace) -> Self {
        Self {
            result,
            attempts,
            trace,
        }
    }

    pub(crate) fn completed(result: Result<T>, attempts: u64) -> Self {
        Self::new(result, attempts)
    }
}

/// The system prompt one provider call uses.
#[derive(Debug, Clone, Copy)]
pub enum CallPrompt<'a> {
    /// The transport's own configured system prompt.
    Configured,
    /// An explicit system prompt for this call; `None` sends no system
    /// prompt at all.
    Explicit(Option<&'a str>),
}

/// The system prompt one serving request uses.
#[derive(Debug, Clone)]
pub enum ServingPrompt {
    /// The transport's own configured system prompt.
    Configured,
    /// An explicit system prompt; `None` sends no system prompt at all.
    Explicit(Option<String>),
}

/// Sends a conversation and returns a single assembled reply.
///
/// Synchronous and single-call, with no tool execution: a reply's `tool_use`
/// blocks are returned to the caller, who may send `tool_result` blocks back
/// on a later call ([`crate::tools::ToolLoop`] does this). The streaming
/// methods additionally expose ordered provider events while assembling the
/// same final reply. Every call maps the full message history onto a provider
/// request, so a multi-turn session resends its accumulated turns.
pub trait Transport {
    /// System prompt selected by this transport's configuration, when any.
    fn configured_system_prompt(&self) -> Option<&str> {
        None
    }

    /// Whether this transport has fallback routes beyond its primary one.
    ///
    /// The trail records a round's serving model only when fallback routes
    /// exist, so a run without them keeps its event lines unchanged.
    fn has_fallback_routes(&self) -> bool {
        false
    }

    /// Sends `messages` (the full conversation history, oldest first) and
    /// returns the assistant's reply to the latest turn.
    fn send_conversation(&self, messages: &[Message]) -> Result<AssistantReply>;

    /// Sends `messages`, also reporting the total provider-attempt count.
    ///
    /// Implementations that do not expose lower-level metadata treat one
    /// transport call as one provider attempt. HTTP-backed clients report the
    /// cumulative attempts from their shared retrying HTTP client.
    fn send_conversation_with_attempts(
        &self,
        messages: &[Message],
    ) -> TransportCall<AssistantReply> {
        TransportCall::new(self.send_conversation(messages), 1)
    }

    /// Sends `messages` with an explicit system-prompt snapshot for this
    /// provider call. The default preserves transports that do not expose a
    /// separate system-prompt field; provider transports override it.
    fn send_conversation_with_system_prompt(
        &self,
        messages: &[Message],
        _system_prompt: Option<&str>,
    ) -> TransportCall<AssistantReply> {
        self.send_conversation_with_attempts(messages)
    }

    /// Serializes the complete provider request used for a normal call and
    /// returns its UTF-8 byte length. Production transports override this with
    /// their exact wire body; the default is a conservative transport-neutral
    /// representation for test and downstream transports.
    fn estimate_input_bytes(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        streaming: bool,
    ) -> Result<usize> {
        let wire_messages = messages
            .iter()
            .map(|message| {
                serde_json::json!({
                    "role": message.role.as_str(),
                    "content": message.content,
                })
            })
            .collect::<Vec<_>>();
        serde_json::to_vec(&serde_json::json!({
            "system": system_prompt,
            "messages": wire_messages,
            "stream": streaming,
        }))
        .map(|bytes| bytes.len())
        .map_err(|error| {
            crate::error::LegError::Transport(format!(
                "failed to estimate provider request: {error}"
            ))
        })
    }

    /// Estimates a tool-free internal summary request with the requested
    /// output limit. Production transports serialize their own exact body.
    fn estimate_summary_input_bytes(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
    ) -> Result<usize> {
        let bytes = self.estimate_input_bytes(messages, system_prompt, false)?;
        Ok(bytes.saturating_add(max_output_tokens.to_string().len()))
    }

    /// The exact serialized request size of one route.
    ///
    /// A transport with routes answers with that route's own wire body, so
    /// the budget of the route that serves the next request decides what
    /// fits. The default keeps the transport-neutral estimate.
    fn estimate_route_input_bytes(
        &self,
        _index: usize,
        messages: &[Message],
        system_prompt: Option<&str>,
        streaming: bool,
    ) -> Result<usize> {
        self.estimate_input_bytes(messages, system_prompt, streaming)
    }

    /// The exact serialized size of one route's internal summary request.
    fn estimate_route_summary_input_bytes(
        &self,
        _index: usize,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
    ) -> Result<usize> {
        self.estimate_summary_input_bytes(messages, system_prompt, max_output_tokens)
    }

    /// Runs one provider call as a route transaction.
    ///
    /// The transport offers every candidate route to `planner`, sends the
    /// planner's requests on the one route that serves the call — the
    /// internal summary and the serving request alike — and commits or
    /// discards the staged context around it. A transport without routes
    /// answers the planner once, with an unmanaged candidate.
    fn send_transaction(
        &self,
        planner: &mut dyn routes::RoutePlanner,
        mut on_stream_event: Option<&mut dyn FnMut(StreamEvent) -> Result<()>>,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        let candidate = routes::Candidate {
            index: 0,
            model: "",
            context: routes::RouteContext::Unmanaged,
        };
        let decision = match planner.decide(&candidate) {
            Ok(decision) => decision,
            Err(error) => {
                planner.discard();
                return TransportCall::with_trace(Err(error), 0, routes::CallTrace::default());
            }
        };
        let (mut request, mut is_summary) = match decision {
            routes::Decision::ContextUnfit { reason } => {
                planner.discard();
                let error = crate::error::LegError::ContextWindow(format!(
                    "the request does not fit the configured context window: {reason}"
                ));
                return TransportCall::with_trace(Err(error), 0, routes::CallTrace::default());
            }
            routes::Decision::Serve(request) => (request, false),
            routes::Decision::Summarize(request) => (request, true),
        };
        let mut attempts = 0_u64;
        let mut trace = routes::CallTrace::default();
        let mut committed = false;
        loop {
            if !is_summary && !committed {
                planner.commit();
                committed = true;
            }
            let call = match &request {
                routes::RouteRequest::Serving {
                    messages,
                    system_prompt,
                    streaming,
                } => {
                    let prompt = match system_prompt {
                        ServingPrompt::Configured => CallPrompt::Configured,
                        ServingPrompt::Explicit(prompt) => CallPrompt::Explicit(prompt.as_deref()),
                    };
                    let mut events = on_stream_event.as_mut();
                    let event_sink = match (streaming, events.as_mut()) {
                        (true, Some(on_event)) => {
                            Some(&mut **on_event as &mut dyn FnMut(StreamEvent) -> Result<()>)
                        }
                        _ => None,
                    };
                    self.send_conversation_with_switches(messages, prompt, event_sink, on_switch)
                }
                routes::RouteRequest::Summary {
                    messages,
                    system_prompt,
                    max_output_tokens,
                } => self.send_context_summary_with_switches(
                    messages,
                    system_prompt.as_deref(),
                    *max_output_tokens,
                    on_switch,
                ),
            };
            attempts = attempts.saturating_add(call.attempts);
            if is_summary {
                // The internal summary is a real call, but its model does not
                // serve the turn: only its switches join the turn's trace.
                trace.merge_switches(&call.trace);
            } else {
                trace.merge(&call.trace);
            }
            let value = match call.result {
                Ok(value) => value,
                Err(error) => {
                    planner.discard();
                    // A rejected internal summary is the compaction's own
                    // failure, not the serving request's.
                    let error = if is_summary {
                        planner.summary_failed(error)
                    } else {
                        error
                    };
                    return TransportCall::with_trace(Err(error), attempts, trace);
                }
            };
            if !is_summary {
                return TransportCall::with_trace(Ok(value), attempts, trace);
            }
            let next = match planner.after_summary(&value) {
                Ok(next) => next,
                Err(error) => {
                    planner.discard();
                    return TransportCall::with_trace(Err(error), attempts, trace);
                }
            };
            match next {
                routes::Decision::Summarize(summary) => {
                    request = summary;
                }
                routes::Decision::Serve(serving) => {
                    request = serving;
                    is_summary = false;
                }
                routes::Decision::ContextUnfit { reason } => {
                    planner.discard();
                    let error = crate::error::LegError::ContextWindow(format!(
                        "the request does not fit the configured context window: {reason}"
                    ));
                    return TransportCall::with_trace(Err(error), attempts, trace);
                }
            }
        }
    }

    /// Sends a bounded, tool-free internal context-summary request. Concrete
    /// provider clients override this to disable advertised tools and apply
    /// `max_output_tokens` to the wire request.
    fn send_context_summary(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        _max_output_tokens: u32,
    ) -> TransportCall<AssistantReply> {
        self.send_conversation_with_system_prompt(messages, system_prompt)
    }

    /// Sends `messages`, reporting every route switch in occurrence order.
    ///
    /// A switch is reported before the route that follows it is tried, so a
    /// consumer sees the switch before the content that route produces. A
    /// transport that can report a switch while the call runs overrides this
    /// method; the default reports the switches of the returned trace once the
    /// call has finished.
    fn send_conversation_with_switches(
        &self,
        messages: &[Message],
        prompt: CallPrompt<'_>,
        on_stream_event: Option<&mut dyn FnMut(StreamEvent) -> Result<()>>,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        let call = match (prompt, on_stream_event) {
            (CallPrompt::Configured, None) => self.send_conversation_with_attempts(messages),
            (CallPrompt::Configured, Some(on_event)) => {
                self.send_conversation_streaming_with_attempts(messages, on_event)
            }
            (CallPrompt::Explicit(prompt), None) => {
                self.send_conversation_with_system_prompt(messages, prompt)
            }
            (CallPrompt::Explicit(prompt), Some(on_event)) => {
                self.send_conversation_streaming_with_system_prompt(messages, prompt, on_event)
            }
        };
        if let Err(error) = report_switches(&call.trace, on_switch) {
            return TransportCall::with_trace(Err(error), call.attempts, call.trace);
        }
        call
    }

    /// [`Transport::send_context_summary`] that also reports the route
    /// switches of the internal call, in occurrence order.
    fn send_context_summary_with_switches(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        let call = self.send_context_summary(messages, system_prompt, max_output_tokens);
        if let Err(error) = report_switches(&call.trace, on_switch) {
            return TransportCall::with_trace(Err(error), call.attempts, call.trace);
        }
        call
    }

    /// Streams provider events while assembling the assistant reply.
    ///
    /// The default preserves compatibility with buffered transports: it
    /// returns their assembled reply without emitting events. Streaming
    /// implementations override this method.
    fn send_conversation_streaming_with_attempts(
        &self,
        messages: &[Message],
        _on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        self.send_conversation_with_attempts(messages)
    }

    /// Streaming counterpart to
    /// [`Transport::send_conversation_with_system_prompt`].
    fn send_conversation_streaming_with_system_prompt(
        &self,
        messages: &[Message],
        _system_prompt: Option<&str>,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        self.send_conversation_streaming_with_attempts(messages, on_event)
    }

    /// [`Transport::send_conversation_streaming_with_attempts`] without
    /// attempt metadata.
    fn send_conversation_streaming(
        &self,
        messages: &[Message],
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> Result<AssistantReply> {
        self.send_conversation_streaming_with_attempts(messages, on_event)
            .result
    }

    /// Sends a single user `prompt` and returns the assistant's reply.
    ///
    /// Wraps the prompt as a one-message user conversation and delegates to
    /// [`Transport::send_conversation`], so single-turn callers and tests are
    /// unchanged by the multi-turn primitive.
    fn send(&self, prompt: &Prompt) -> Result<AssistantReply> {
        self.send_conversation(std::slice::from_ref(&Message::user(prompt.text.as_str())))
    }

    /// [`Transport::send`] with attempt metadata.
    fn send_with_attempts(&self, prompt: &Prompt) -> TransportCall<AssistantReply> {
        self.send_conversation_with_attempts(std::slice::from_ref(&Message::user(
            prompt.text.as_str(),
        )))
    }
}

/// Reports the switches of a finished call to `on_switch`.
///
/// A transport that cannot report a switch while the call runs hands its
/// switches over in the returned trace; this reports them once the call has
/// finished.
fn report_switches(
    trace: &routes::CallTrace,
    on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
) -> Result<()> {
    for switch in &trace.switches {
        on_switch(switch)?;
    }
    Ok(())
}

/// A shared reference to a transport is itself a transport, so a wrapper such
/// as [`crate::tools::ToolLoop`] can borrow one.
impl<T: Transport + ?Sized> Transport for &T {
    fn configured_system_prompt(&self) -> Option<&str> {
        (**self).configured_system_prompt()
    }

    fn has_fallback_routes(&self) -> bool {
        (**self).has_fallback_routes()
    }

    fn send_conversation(&self, messages: &[Message]) -> Result<AssistantReply> {
        (**self).send_conversation(messages)
    }

    fn send_conversation_with_attempts(
        &self,
        messages: &[Message],
    ) -> TransportCall<AssistantReply> {
        (**self).send_conversation_with_attempts(messages)
    }

    fn send_conversation_with_system_prompt(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
    ) -> TransportCall<AssistantReply> {
        (**self).send_conversation_with_system_prompt(messages, system_prompt)
    }

    fn estimate_input_bytes(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        streaming: bool,
    ) -> Result<usize> {
        (**self).estimate_input_bytes(messages, system_prompt, streaming)
    }

    fn estimate_summary_input_bytes(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
    ) -> Result<usize> {
        (**self).estimate_summary_input_bytes(messages, system_prompt, max_output_tokens)
    }

    fn estimate_route_input_bytes(
        &self,
        index: usize,
        messages: &[Message],
        system_prompt: Option<&str>,
        streaming: bool,
    ) -> Result<usize> {
        (**self).estimate_route_input_bytes(index, messages, system_prompt, streaming)
    }

    fn estimate_route_summary_input_bytes(
        &self,
        index: usize,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
    ) -> Result<usize> {
        (**self).estimate_route_summary_input_bytes(
            index,
            messages,
            system_prompt,
            max_output_tokens,
        )
    }

    fn send_transaction(
        &self,
        planner: &mut dyn routes::RoutePlanner,
        on_stream_event: Option<&mut dyn FnMut(StreamEvent) -> Result<()>>,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        (**self).send_transaction(planner, on_stream_event, on_switch)
    }

    fn send_context_summary(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
    ) -> TransportCall<AssistantReply> {
        (**self).send_context_summary(messages, system_prompt, max_output_tokens)
    }

    fn send_conversation_with_switches(
        &self,
        messages: &[Message],
        prompt: CallPrompt<'_>,
        on_stream_event: Option<&mut dyn FnMut(StreamEvent) -> Result<()>>,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        (**self).send_conversation_with_switches(messages, prompt, on_stream_event, on_switch)
    }

    fn send_context_summary_with_switches(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
        on_switch: &mut dyn FnMut(&routes::RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        (**self).send_context_summary_with_switches(
            messages,
            system_prompt,
            max_output_tokens,
            on_switch,
        )
    }

    fn send_conversation_streaming_with_attempts(
        &self,
        messages: &[Message],
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        (**self).send_conversation_streaming_with_attempts(messages, on_event)
    }

    fn send_conversation_streaming_with_system_prompt(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        (**self).send_conversation_streaming_with_system_prompt(messages, system_prompt, on_event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_html_error_page_becomes_its_status_and_title() {
        let page = "<!DOCTYPE HTML>\n<html lang=\"en\">\n<head>\n<title>\n  Not \n Implemented </title>\n</head><body><h1>x</h1></body></html>";
        for body in [
            page.to_string(),
            format!("\r\n  {page}"),
            format!("\u{feff}{page}"),
            format!("\u{feff}\n{page}"),
        ] {
            let error = html_error(501, &body).expect("the body is HTML");
            assert_eq!(
                error.to_string(),
                "provider server error (501): Not Implemented"
            );
        }
    }

    #[test]
    fn an_html_error_names_the_status_for_every_kind() {
        let page = "<html><head><TITLE class=\"t\">Denied</TITLE></head></html>";
        for (status, expected) in [
            (401, "authentication error: HTTP 401: Denied"),
            (403, "provider error (403): Denied"),
            (429, "rate limited: HTTP 429: Denied"),
            (502, "provider server error (502): Denied"),
        ] {
            assert_eq!(html_error(status, page).unwrap().to_string(), expected);
        }
    }

    #[test]
    fn an_html_error_without_a_title_shows_no_markup() {
        for page in [
            "<html><body>é down</body></html>",
            "<html><title> </title></html>",
            "<html><title>cut off",
        ] {
            assert_eq!(
                html_error(503, page).unwrap().to_string(),
                "provider server error (503): HTML error page without a title"
            );
        }
    }

    #[test]
    fn other_error_bodies_are_not_html() {
        for body in [
            "",
            "upstream timeout",
            "expected JSON, got <html>",
            r#"{"error":{"message":"<html>"}}"#,
            "<?xml version=\"1.0\"?><Error><Code>AccessDenied</Code></Error>",
        ] {
            assert!(html_error(500, body).is_none(), "{body}");
        }
    }
}
