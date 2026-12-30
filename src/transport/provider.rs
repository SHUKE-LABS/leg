use crate::config::{LegConfig, Provider};
use crate::error::Result;
use crate::model::{AssistantReply, Message, ToolSpec};
use crate::transport::claude::ClaudeClient;
use crate::transport::http::{HttpClient, UreqHttpClient};
use crate::transport::openai::chat_completions::OpenAiChatCompletionsClient;
use crate::transport::openai::responses::OpenAiResponsesClient;
use crate::transport::routes::{self, RouteSwitch};
use crate::transport::{CallPrompt, RetryingHttpClient, StreamEvent, Transport, TransportCall};

type RuntimeHttp = RetryingHttpClient<UreqHttpClient>;

/// The provider client the CLI talks to.
///
/// The HTTP client is a type parameter so a test can drive this production
/// wrapper over a scripted provider; production code uses [`RuntimeHttp`].
pub(crate) enum ProviderTransport<H: HttpClient = RuntimeHttp> {
    Anthropic(ClaudeClient<H>),
    OpenAiChatCompletions(OpenAiChatCompletionsClient<H>),
    OpenAiResponses(OpenAiResponsesClient<H>),
}

impl ProviderTransport<RuntimeHttp> {
    pub(crate) fn from_config(config: LegConfig, tools: Vec<ToolSpec>) -> Self {
        match config.provider {
            Provider::Anthropic => {
                Self::Anthropic(ClaudeClient::from_config(config).with_tools(tools))
            }
            Provider::OpenAiChatCompletions => Self::OpenAiChatCompletions(
                OpenAiChatCompletionsClient::from_config(config).with_tools(tools),
            ),
            Provider::OpenAiResponses => {
                Self::OpenAiResponses(OpenAiResponsesClient::from_config(config).with_tools(tools))
            }
        }
    }
}

impl<H: HttpClient> ProviderTransport<H> {
    /// Creates the Anthropic provider over a caller-supplied HTTP client.
    ///
    /// Used by tests to drive this wrapper's route failover; the CLI uses
    /// [`ProviderTransport::from_config`].
    #[cfg(test)]
    pub(crate) fn anthropic_with_http(config: LegConfig, http: H, tools: Vec<ToolSpec>) -> Self {
        Self::Anthropic(ClaudeClient::with_http(config, http).with_tools(tools))
    }
}

impl<H: HttpClient> Transport for ProviderTransport<H> {
    fn configured_system_prompt(&self) -> Option<&str> {
        match self {
            Self::Anthropic(client) => client.configured_system_prompt(),
            Self::OpenAiChatCompletions(client) => client.configured_system_prompt(),
            Self::OpenAiResponses(client) => client.configured_system_prompt(),
        }
    }

    fn has_fallback_routes(&self) -> bool {
        match self {
            Self::Anthropic(client) => client.has_fallback_routes(),
            Self::OpenAiChatCompletions(client) => client.has_fallback_routes(),
            Self::OpenAiResponses(client) => client.has_fallback_routes(),
        }
    }

    fn send_conversation(&self, messages: &[Message]) -> Result<AssistantReply> {
        match self {
            Self::Anthropic(client) => client.send_conversation(messages),
            Self::OpenAiChatCompletions(client) => client.send_conversation(messages),
            Self::OpenAiResponses(client) => client.send_conversation(messages),
        }
    }

    fn send_conversation_with_attempts(
        &self,
        messages: &[Message],
    ) -> TransportCall<AssistantReply> {
        match self {
            Self::Anthropic(client) => client.send_conversation_with_attempts(messages),
            Self::OpenAiChatCompletions(client) => client.send_conversation_with_attempts(messages),
            Self::OpenAiResponses(client) => client.send_conversation_with_attempts(messages),
        }
    }

    fn send_conversation_with_system_prompt(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
    ) -> TransportCall<AssistantReply> {
        match self {
            Self::Anthropic(client) => {
                client.send_conversation_with_system_prompt(messages, system_prompt)
            }
            Self::OpenAiChatCompletions(client) => {
                client.send_conversation_with_system_prompt(messages, system_prompt)
            }
            Self::OpenAiResponses(client) => {
                client.send_conversation_with_system_prompt(messages, system_prompt)
            }
        }
    }

    fn send_conversation_with_switches(
        &self,
        messages: &[Message],
        prompt: CallPrompt<'_>,
        on_stream_event: Option<&mut dyn FnMut(StreamEvent) -> Result<()>>,
        on_switch: &mut dyn FnMut(&RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        match self {
            Self::Anthropic(client) => {
                client.send_conversation_with_switches(messages, prompt, on_stream_event, on_switch)
            }
            Self::OpenAiChatCompletions(client) => {
                client.send_conversation_with_switches(messages, prompt, on_stream_event, on_switch)
            }
            Self::OpenAiResponses(client) => {
                client.send_conversation_with_switches(messages, prompt, on_stream_event, on_switch)
            }
        }
    }

    fn send_context_summary_with_switches(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
        on_switch: &mut dyn FnMut(&RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        match self {
            Self::Anthropic(client) => client.send_context_summary_with_switches(
                messages,
                system_prompt,
                max_output_tokens,
                on_switch,
            ),
            Self::OpenAiChatCompletions(client) => client.send_context_summary_with_switches(
                messages,
                system_prompt,
                max_output_tokens,
                on_switch,
            ),
            Self::OpenAiResponses(client) => client.send_context_summary_with_switches(
                messages,
                system_prompt,
                max_output_tokens,
                on_switch,
            ),
        }
    }

    fn estimate_input_bytes(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        streaming: bool,
    ) -> Result<usize> {
        match self {
            Self::Anthropic(client) => {
                client.estimate_input_bytes(messages, system_prompt, streaming)
            }
            Self::OpenAiChatCompletions(client) => {
                client.estimate_input_bytes(messages, system_prompt, streaming)
            }
            Self::OpenAiResponses(client) => {
                client.estimate_input_bytes(messages, system_prompt, streaming)
            }
        }
    }

    fn estimate_summary_input_bytes(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
    ) -> Result<usize> {
        match self {
            Self::Anthropic(client) => {
                client.estimate_summary_input_bytes(messages, system_prompt, max_output_tokens)
            }
            Self::OpenAiChatCompletions(client) => {
                client.estimate_summary_input_bytes(messages, system_prompt, max_output_tokens)
            }
            Self::OpenAiResponses(client) => {
                client.estimate_summary_input_bytes(messages, system_prompt, max_output_tokens)
            }
        }
    }

    fn send_context_summary(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
    ) -> TransportCall<AssistantReply> {
        match self {
            Self::Anthropic(client) => {
                client.send_context_summary(messages, system_prompt, max_output_tokens)
            }
            Self::OpenAiChatCompletions(client) => {
                client.send_context_summary(messages, system_prompt, max_output_tokens)
            }
            Self::OpenAiResponses(client) => {
                client.send_context_summary(messages, system_prompt, max_output_tokens)
            }
        }
    }

    fn estimate_route_input_bytes(
        &self,
        index: usize,
        messages: &[Message],
        system_prompt: Option<&str>,
        streaming: bool,
    ) -> Result<usize> {
        match self {
            Self::Anthropic(client) => {
                client.estimate_route_input_bytes(index, messages, system_prompt, streaming)
            }
            Self::OpenAiChatCompletions(client) => {
                client.estimate_route_input_bytes(index, messages, system_prompt, streaming)
            }
            Self::OpenAiResponses(client) => {
                client.estimate_route_input_bytes(index, messages, system_prompt, streaming)
            }
        }
    }

    fn estimate_route_summary_input_bytes(
        &self,
        index: usize,
        messages: &[Message],
        system_prompt: Option<&str>,
        max_output_tokens: u32,
    ) -> Result<usize> {
        match self {
            Self::Anthropic(client) => client.estimate_route_summary_input_bytes(
                index,
                messages,
                system_prompt,
                max_output_tokens,
            ),
            Self::OpenAiChatCompletions(client) => client.estimate_route_summary_input_bytes(
                index,
                messages,
                system_prompt,
                max_output_tokens,
            ),
            Self::OpenAiResponses(client) => client.estimate_route_summary_input_bytes(
                index,
                messages,
                system_prompt,
                max_output_tokens,
            ),
        }
    }

    fn send_transaction(
        &self,
        planner: &mut dyn routes::RoutePlanner,
        on_stream_event: Option<&mut dyn FnMut(StreamEvent) -> Result<()>>,
        on_switch: &mut dyn FnMut(&RouteSwitch) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        match self {
            Self::Anthropic(client) => client.send_transaction(planner, on_stream_event, on_switch),
            Self::OpenAiChatCompletions(client) => {
                client.send_transaction(planner, on_stream_event, on_switch)
            }
            Self::OpenAiResponses(client) => {
                client.send_transaction(planner, on_stream_event, on_switch)
            }
        }
    }

    fn send_conversation_streaming_with_attempts(
        &self,
        messages: &[Message],
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        match self {
            Self::Anthropic(client) => {
                client.send_conversation_streaming_with_attempts(messages, on_event)
            }
            Self::OpenAiChatCompletions(client) => {
                client.send_conversation_streaming_with_attempts(messages, on_event)
            }
            Self::OpenAiResponses(client) => {
                client.send_conversation_streaming_with_attempts(messages, on_event)
            }
        }
    }

    fn send_conversation_streaming_with_system_prompt(
        &self,
        messages: &[Message],
        system_prompt: Option<&str>,
        on_event: &mut dyn FnMut(StreamEvent) -> Result<()>,
    ) -> TransportCall<AssistantReply> {
        match self {
            Self::Anthropic(client) => client.send_conversation_streaming_with_system_prompt(
                messages,
                system_prompt,
                on_event,
            ),
            Self::OpenAiChatCompletions(client) => client
                .send_conversation_streaming_with_system_prompt(messages, system_prompt, on_event),
            Self::OpenAiResponses(client) => client.send_conversation_streaming_with_system_prompt(
                messages,
                system_prompt,
                on_event,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Credential, DEFAULT_MAX_TOKENS};
    use crate::thinking::ThinkingConfig;
    use crate::transport::http::HttpResponse;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::time::Duration;

    /// A scripted provider that answers each request in turn.
    struct ScriptedHttp {
        responses: RefCell<VecDeque<HttpResponse>>,
        calls: Rc<Cell<usize>>,
    }

    impl ScriptedHttp {
        fn new(responses: Vec<HttpResponse>, calls: Rc<Cell<usize>>) -> Self {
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
        ) -> Result<HttpResponse> {
            self.calls.set(self.calls.get() + 1);
            let response = self
                .responses
                .borrow_mut()
                .pop_front()
                .expect("the scripted provider answers every request");
            Ok(response)
        }
    }

    fn config_with_fallback() -> LegConfig {
        LegConfig {
            provider: Provider::Anthropic,
            credential: Credential::ApiKey("secret-key".to_string()),
            base_url: "https://api.anthropic.com".to_string(),
            openai_responses_url: None,
            openai_flavor: crate::config::OpenAiFlavor::Api,
            model: "primary-model".to_string(),
            timeout: Duration::from_secs(60),
            stream_idle_timeout: Duration::from_secs(120),
            bash_timeout_secs: crate::config::DEFAULT_BASH_TIMEOUT_SECS,
            max_tokens: DEFAULT_MAX_TOKENS,
            thinking: ThinkingConfig::disabled(),
            context_budget: None,
            context_reserve_tokens: None,
            context_keep_recent_tokens: None,
            context_policy: None,
            fallback_routes: vec![crate::config::FallbackRoute {
                credential: Credential::ApiKey("fallback-key".to_string()),
                model: "fallback-model".to_string(),
                context_window_tokens: 100_000,
                thinking: ThinkingConfig::disabled(),
            }],
            max_retries: crate::config::DEFAULT_MAX_RETRIES,
            retry_base_delay: Duration::from_millis(crate::config::DEFAULT_RETRY_BASE_DELAY_MS),
            max_tool_rounds: None,
            system_prompt: None,
            pre_tool_hook: None,
            hooks: crate::hooks::HookSet::default(),
        }
    }

    const EMPTY_POOL_BODY: &str = r#"{"error":"all backends rate-limited"}"#;
    const SUCCESS_BODY: &str = r#"{
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "Hello there"}],
        "stop_reason": "end_turn"
    }"#;

    #[test]
    fn the_provider_transport_reports_a_switch_before_the_next_route_is_tried() {
        let calls = Rc::new(Cell::new(0));
        let http = ScriptedHttp::new(
            vec![
                HttpResponse {
                    status: 503,
                    body: EMPTY_POOL_BODY.to_string(),
                    retry_after: Some("30".to_string()),
                },
                HttpResponse {
                    status: 200,
                    body: SUCCESS_BODY.to_string(),
                    retry_after: None,
                },
            ],
            calls.clone(),
        );
        let transport =
            ProviderTransport::anthropic_with_http(config_with_fallback(), http, Vec::new());
        let mut observed: Vec<String> = Vec::new();

        let call = transport.send_conversation_with_switches(
            &[Message::user("hi")],
            CallPrompt::Configured,
            None,
            &mut |switch| {
                observed.push(format!(
                    "{}->{} after {} request(s)",
                    switch.from_model,
                    switch.to_model,
                    calls.get()
                ));
                Ok(())
            },
        );

        assert!(call.result.is_ok());
        assert_eq!(
            observed,
            vec!["primary-model->fallback-model after 1 request(s)".to_string()],
            "the wrapper reports the switch before the next route's request"
        );
        assert_eq!(call.trace.switches.len(), 1);
    }

    #[test]
    fn the_provider_transport_reports_a_summary_switch_while_the_summary_runs() {
        let calls = Rc::new(Cell::new(0));
        let http = ScriptedHttp::new(
            vec![
                HttpResponse {
                    status: 503,
                    body: EMPTY_POOL_BODY.to_string(),
                    retry_after: Some("30".to_string()),
                },
                HttpResponse {
                    status: 200,
                    body: SUCCESS_BODY.to_string(),
                    retry_after: None,
                },
            ],
            calls.clone(),
        );
        let transport =
            ProviderTransport::anthropic_with_http(config_with_fallback(), http, Vec::new());
        let mut observed: Vec<String> = Vec::new();

        let call = transport.send_context_summary_with_switches(
            &[Message::user("summarize")],
            Some("instructions"),
            1_024,
            &mut |switch| {
                observed.push(format!(
                    "{}->{} after {} request(s)",
                    switch.from_model,
                    switch.to_model,
                    calls.get()
                ));
                Ok(())
            },
        );

        assert!(call.result.is_ok());
        assert_eq!(
            observed,
            vec!["primary-model->fallback-model after 1 request(s)".to_string()],
            "the wrapper reports the summary's switch while the summary runs"
        );
        assert_eq!(call.trace.switches.len(), 1);
    }
}
