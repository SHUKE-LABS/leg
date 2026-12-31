//! Environment-backed runtime configuration.
//!
//! [`LegConfig`] holds everything the single-turn first-reply path needs to
//! reach a provider. Loading is split into [`LegConfig::from_env`] (the real
//! entry point) and a pure [`LegConfig::from_lookup`] so parsing can be tested
//! deterministically without mutating the process environment.
//!
//! Authentication is modelled as a typed [`Credential`]. Anthropic keeps its
//! API-key/OAuth precedence, while both OpenAI wire protocols share
//! `OPENAI_API_KEY` and `OPENAI_BASE_URL`. The Responses protocol may also
//! take a full `OPENAI_RESPONSES_URL` and a `LEG_OPENAI_FLAVOR` request shape.
//!
//! When the environment names no credential, provider or URL, all three come
//! from the per-user `provider.json`, if there is one. They are never mixed, so
//! a key cannot go to a server it was not meant for.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use leg_user_config::{ProviderSettings, provider_file_path, read_provider_file};

use crate::error::{LegError, Result};
use crate::hooks::{HookEvent, HookSet, SelectedHook, discover_hook_config_paths, load_hook_set};
use crate::thinking::ThinkingConfig;

/// Default base URL for the Claude-compatible Messages API.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// Default base URL for OpenAI-compatible APIs.
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

/// Default Anthropic model id when `LEG_MODEL` is unset.
pub const DEFAULT_MODEL: &str = "claude-sonnet-5-6";

/// Default model id of the OpenAI Responses protocol when `LEG_MODEL` is unset.
///
/// Chat Completions has no default: OpenAI limits tools there for its current
/// models, and the other servers that speak it have model names of their own.
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-6.2-sol";

/// Default request-phase and buffered-body timeout in seconds when
/// `LEG_TIMEOUT_SECS` is unset.
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// Default idle timeout in seconds for streaming responses.
pub const DEFAULT_STREAM_IDLE_TIMEOUT_SECS: u64 = 120;

/// Default `bash` command timeout in seconds when `LEG_BASH_TIMEOUT_SECS` is unset.
pub const DEFAULT_BASH_TIMEOUT_SECS: u64 = 120;

/// Default `max_tokens` requested per reply when `LEG_MAX_TOKENS` is unset.
pub const DEFAULT_MAX_TOKENS: u32 = 32000;

/// Upper cap for the default recent-history token allowance.
pub const DEFAULT_CONTEXT_KEEP_RECENT_TOKENS_CAP: u64 = 8192;

/// Context window used for a model whose own window leg does not know.
pub const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 128_000;

/// Input and output allowances used by context-window management.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    /// The primary route's context window, in tokens.
    pub window_tokens: u64,
    /// Tokens reserved for the next provider reply and internal summary.
    pub reserve_tokens: u64,
    /// Recent historical context to retain during compaction.
    pub keep_recent_tokens: u64,
}

impl ContextBudget {
    /// Usable input allowance after reserving reply capacity.
    pub const fn input_tokens(self) -> u64 {
        self.window_tokens.saturating_sub(self.reserve_tokens)
    }
}

/// The context-window policy shared by every route, kept raw so each route
/// can derive its own budget.
///
/// The reserve is shared policy: it is the reply capacity every route must
/// leave free. The keep-recent allowance is shared too when the operator
/// configured one, and derived from the route's own window when it did not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ContextPolicy {
    /// The primary route's context window, in tokens.
    pub window_tokens: u64,
    /// The tokens reserved for the next provider reply and internal summary.
    pub reserve_tokens: u64,
    /// The explicitly configured keep-recent allowance, when the operator set
    /// one. `None` derives the allowance from each route's own window.
    pub keep_recent_tokens: Option<u64>,
}

/// Derives one route's context budget from the shared policy.
///
/// A route whose window cannot carry the shared reserve, or whose explicitly
/// configured keep-recent allowance does not fit its usable budget, has no
/// budget: the route stays loadable and is skipped before any request.
pub(crate) fn route_context_budget(
    policy: &ContextPolicy,
    window_tokens: u64,
) -> Option<ContextBudget> {
    if policy.reserve_tokens >= window_tokens {
        return None;
    }
    let usable = window_tokens - policy.reserve_tokens;
    let keep_recent_tokens = policy
        .keep_recent_tokens
        .unwrap_or_else(|| (usable / 2).min(DEFAULT_CONTEXT_KEEP_RECENT_TOKENS_CAP));
    if keep_recent_tokens == 0 || keep_recent_tokens >= usable {
        return None;
    }
    Some(ContextBudget {
        window_tokens,
        reserve_tokens: policy.reserve_tokens,
        keep_recent_tokens,
    })
}

/// Derives the primary route's context budget from its window.
///
/// The reserve defaults to the reply capacity every route leaves free, and the
/// keep-recent allowance to half the usable budget, capped. A reserve that
/// cannot fit the window, or a keep-recent allowance that does not fit the
/// usable budget, is a configuration error.
fn context_budget_for(
    window_tokens: u64,
    configured_reserve: Option<u64>,
    configured_keep_recent: Option<u64>,
    max_tokens: u32,
) -> Result<ContextBudget> {
    let reserve_tokens = configured_reserve.unwrap_or(max_tokens as u64);
    if reserve_tokens >= window_tokens {
        return Err(LegError::Config(format!(
            "LEG_CONTEXT_RESERVE_TOKENS ({reserve_tokens}) must be less than the primary route's context window ({window_tokens}); every LEG_FALLBACK_ROUTES route carries its own window"
        )));
    }
    let usable = window_tokens - reserve_tokens;
    let default_keep_recent = (usable / 2).min(DEFAULT_CONTEXT_KEEP_RECENT_TOKENS_CAP);
    let keep_recent_tokens = configured_keep_recent.unwrap_or(default_keep_recent);
    if keep_recent_tokens == 0 || keep_recent_tokens >= usable {
        return Err(LegError::Config(format!(
            "LEG_CONTEXT_KEEP_RECENT_TOKENS ({keep_recent_tokens}) must satisfy 0 < keep_recent < usable context budget ({usable} = window - reserve); increase LEG_CONTEXT_WINDOW_TOKENS or lower LEG_CONTEXT_RESERVE_TOKENS"
        )));
    }
    Ok(ContextBudget {
        window_tokens,
        reserve_tokens,
        keep_recent_tokens,
    })
}

/// The unknown-window line prints once per process.
static UNKNOWN_CONTEXT_WINDOW_WARNED: AtomicBool = AtomicBool::new(false);

/// The line leg prints when a model has no known context window.
fn unknown_context_window_warning(model: &str) -> String {
    format!(
        "warning: model {model:?} has no known context window; using {DEFAULT_CONTEXT_WINDOW_TOKENS} tokens; set LEG_CONTEXT_WINDOW_TOKENS to name the model's window"
    )
}

/// Warns once per process that the selected model's own window is unknown.
fn warn_unknown_context_window(model: &str) {
    if !UNKNOWN_CONTEXT_WINDOW_WARNED.swap(true, Ordering::Relaxed) {
        eprintln!("{}", unknown_context_window_warning(model));
    }
}

/// Default number of retries for transient provider failures.
pub const DEFAULT_MAX_RETRIES: usize = 2;

/// Default base delay for provider retry backoff, in milliseconds.
pub const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 250;

/// The provider and wire protocol selected for the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    /// Anthropic Messages API (`POST /v1/messages`).
    Anthropic,
    /// OpenAI Chat Completions API (`POST /v1/chat/completions`).
    OpenAiChatCompletions,
    /// OpenAI Responses API (`POST /v1/responses`).
    OpenAiResponses,
}

impl Provider {
    /// Stable wire/display name for this provider protocol.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAiChatCompletions => "openai-chat-completions",
            Self::OpenAiResponses => "openai-responses",
        }
    }
}

/// OpenAI Responses request flavor, from `LEG_OPENAI_FLAVOR`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OpenAiFlavor {
    /// The public OpenAI API request shape.
    #[default]
    Api,
    /// The ChatGPT backend request shape, which requires `store: false`.
    ChatGpt,
}

/// Authentication credential for the selected provider.
///
/// Variants map 1:1 onto the wire-format header the transport emits, including
/// OpenAI API keys sent with bearer authorization:
/// `ApiKey` -> `x-api-key`, `OAuth` -> `Authorization: Bearer <token>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credential {
    /// An Anthropic API key, sent as the `x-api-key` header.
    ApiKey(String),
    /// An OAuth bearer token, sent as the `Authorization: Bearer <token>`
    /// header.
    OAuth(String),
    /// An OpenAI-compatible API key, sent as an `Authorization: Bearer` token.
    Bearer(String),
}

/// One ordered fallback route for a quota-exhausted gateway pool.
///
/// A route carries its own credential, model, and context window. The
/// provider, base URL, and wire protocol stay shared with the primary route:
/// a route may swap the credential and the model, never the protocol.
#[derive(Debug, Clone)]
pub struct FallbackRoute {
    /// The route's credential, in the primary route's credential form.
    pub credential: Credential,
    /// The model this route requests.
    pub model: String,
    /// The route's own context window, in tokens.
    pub context_window_tokens: u64,
    /// The route's resolved thinking configuration.
    pub(crate) thinking: ThinkingConfig,
}

/// Runtime configuration for leg's first-reply path.
#[derive(Debug, Clone)]
pub struct LegConfig {
    /// Selected provider and wire protocol, from `LEG_PROVIDER`.
    pub provider: Provider,
    /// Resolved provider credential.
    pub credential: Credential,
    /// Provider base URL, from `ANTHROPIC_BASE_URL` or `OPENAI_BASE_URL`.
    pub base_url: String,
    /// Full Responses endpoint from `OPENAI_RESPONSES_URL`, used verbatim in
    /// place of the URL derived from `base_url`. Unset or blank means `None`.
    pub openai_responses_url: Option<String>,
    /// OpenAI Responses request flavor, from `LEG_OPENAI_FLAVOR`.
    pub openai_flavor: OpenAiFlavor,
    /// Model id to request. From `LEG_MODEL`, defaulting to a provider-specific
    /// model.
    pub model: String,
    /// Timeout for request setup phases and total buffered-body reads. Derived
    /// from `LEG_TIMEOUT_SECS`, defaulting to [`DEFAULT_TIMEOUT_SECS`]. Must be
    /// a positive integer; zero would fail request phases immediately.
    pub timeout: Duration,
    /// Maximum silence while reading a streamed response. Derived from
    /// `LEG_STREAM_IDLE_TIMEOUT_SECS`, defaulting to
    /// [`DEFAULT_STREAM_IDLE_TIMEOUT_SECS`]. Must be a positive integer.
    pub stream_idle_timeout: Duration,
    /// Default `bash` command timeout in seconds. Derived from
    /// `LEG_BASH_TIMEOUT_SECS`, defaulting to [`DEFAULT_BASH_TIMEOUT_SECS`].
    /// Must be a positive integer.
    pub bash_timeout_secs: u64,
    /// Maximum output tokens to request per reply. From `LEG_MAX_TOKENS`,
    /// defaulting to [`DEFAULT_MAX_TOKENS`]. Must be a positive integer; zero is
    /// rejected because the API rejects it.
    pub max_tokens: u32,
    /// Provider-neutral thinking configuration resolved from `LEG_THINKING`,
    /// `LEG_THINKING_MAP`, and the selected model's capability table.
    pub(crate) thinking: ThinkingConfig,
    /// The primary route's context budget. `None` leaves stateless calls
    /// without budgeting; a session resolves one before it starts.
    pub context_budget: Option<ContextBudget>,
    /// The tokens reserved for the next provider reply, from
    /// `LEG_CONTEXT_RESERVE_TOKENS`. `None` falls back to `LEG_MAX_TOKENS`.
    pub context_reserve_tokens: Option<u64>,
    /// The recent history kept during compaction, from
    /// `LEG_CONTEXT_KEEP_RECENT_TOKENS`. `None` derives it from the route's
    /// own window.
    pub context_keep_recent_tokens: Option<u64>,
    /// The raw context-window policy every route derives its own budget
    /// from. `None` until a session resolves one.
    pub(crate) context_policy: Option<ContextPolicy>,
    /// Maximum retries per provider request. From `LEG_MAX_RETRIES`,
    /// defaulting to [`DEFAULT_MAX_RETRIES`]; zero disables retries.
    pub max_retries: usize,
    /// Base delay for retry backoff. From `LEG_RETRY_BASE_DELAY_MS`,
    /// defaulting to [`DEFAULT_RETRY_BASE_DELAY_MS`].
    pub retry_base_delay: Duration,
    /// Optional maximum tool-use rounds per turn. From `LEG_MAX_TOOL_ROUNDS`;
    /// unset or blank means unbounded, while a configured value must be a
    /// positive integer.
    pub max_tool_rounds: Option<usize>,
    /// Optional caller-provided system prompt. When `LEG_SYSTEM_PROMPT` names a
    /// readable file, this holds its content; the CLI appends the current
    /// project instructions before sending each provider turn. Unset or blank
    /// leaves this `None` and omits the field when no project instructions are
    /// present.
    pub system_prompt: Option<String>,
    /// Optional executable run before every tool dispatch. From
    /// `LEG_PRETOOL_HOOK`; unset or blank disables the hook.
    pub pre_tool_hook: Option<PathBuf>,
    /// Declarative hooks loaded from the highest-precedence v1 configuration.
    pub hooks: HookSet,
    /// Ordered fallback routes, from `LEG_FALLBACK_ROUTES`.
    ///
    /// Empty when the variable is unset, which keeps the single-route
    /// behavior byte-identical to a run without fallback routes.
    pub fallback_routes: Vec<FallbackRoute>,
}

impl LegConfig {
    /// Resolves the context budget a long-lived session runs under.
    ///
    /// The primary route's window is the operator's `LEG_CONTEXT_WINDOW_TOKENS`,
    /// else the model's own window, else [`DEFAULT_CONTEXT_WINDOW_TOKENS`] with
    /// one line on stderr that names the model and the variable. The budget and
    /// the shared policy are installed, so every fallback route derives its own
    /// budget from its own window.
    pub fn resolve_context_budget(&mut self) -> Result<ContextBudget> {
        if let Some(budget) = self.context_budget {
            return Ok(budget);
        }
        let window_tokens = match crate::thinking::model_context_window(self.provider, &self.model)
        {
            Some(window_tokens) => window_tokens,
            None => {
                warn_unknown_context_window(&self.model);
                DEFAULT_CONTEXT_WINDOW_TOKENS
            }
        };
        let budget = context_budget_for(
            window_tokens,
            self.context_reserve_tokens,
            self.context_keep_recent_tokens,
            self.max_tokens,
        )?;
        self.context_budget = Some(budget);
        self.context_policy = Some(ContextPolicy {
            window_tokens,
            reserve_tokens: budget.reserve_tokens,
            keep_recent_tokens: self.context_keep_recent_tokens,
        });
        Ok(budget)
    }

    /// Loads configuration from the process environment and the per-user
    /// configuration files.
    pub fn from_env() -> Result<Self> {
        let mut config = Self::from_lookup_or_provider_file(process_env_lookup)?;
        let cwd = std::env::current_dir().map_err(|error| {
            LegError::Config(format!(
                "could not determine current directory for hooks config: {error}"
            ))
        })?;
        let paths = discover_hook_config_paths(&cwd, process_env_lookup);
        config.hooks = load_hook_set(&paths, read_hook_config_file)?;
        Ok(config)
    }

    /// Loads configuration from `lookup`, taking the provider settings from
    /// the per-user `provider.json` when `lookup` names none.
    fn from_lookup_or_provider_file(lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let Some(file) = provider_file_settings(&lookup)? else {
            return Self::from_lookup(lookup);
        };
        let (key_var, url_var) = if file.provider == Provider::Anthropic.as_str() {
            ("ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL")
        } else {
            ("OPENAI_API_KEY", "OPENAI_BASE_URL")
        };
        Self::from_lookup(|name| match name {
            "LEG_PROVIDER" => Some(file.provider.clone()),
            "LEG_MODEL" => non_empty(lookup(name)).or_else(|| file.model.clone()),
            "LEG_CONTEXT_WINDOW_TOKENS" => non_empty(lookup(name))
                .or_else(|| file.context_window_tokens.map(|tokens| tokens.to_string())),
            _ if name == key_var => Some(file.api_key.clone()),
            _ if name == url_var => file.base_url.clone(),
            _ => lookup(name),
        })
    }

    /// Loads configuration from an arbitrary key lookup.
    ///
    /// `lookup` returns the value for a variable name, or `None` when it is
    /// unset. This is the pure environment-parsing core behind
    /// [`LegConfig::from_env`]; hook file discovery is tested through the
    /// injectable loader in [`crate::hooks`].
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let provider = parse_provider(non_empty(lookup("LEG_PROVIDER")))?;
        let (credential, base_url, default_model) = match provider {
            Provider::Anthropic => (
                resolve_credential(&lookup)?,
                non_empty(lookup("ANTHROPIC_BASE_URL"))
                    .unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
                Some(DEFAULT_MODEL),
            ),
            Provider::OpenAiChatCompletions | Provider::OpenAiResponses => (
                resolve_openai_credential(&lookup)?,
                non_empty(lookup("OPENAI_BASE_URL"))
                    .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_string()),
                (provider == Provider::OpenAiResponses).then_some(DEFAULT_OPENAI_MODEL),
            ),
        };
        let openai_responses_url = non_empty(lookup("OPENAI_RESPONSES_URL"));
        let openai_flavor = parse_openai_flavor(non_empty(lookup("LEG_OPENAI_FLAVOR")))?;
        if openai_flavor == OpenAiFlavor::ChatGpt && provider == Provider::OpenAiChatCompletions {
            return Err(LegError::Config(
                "LEG_OPENAI_FLAVOR=chatgpt requires LEG_PROVIDER=openai-responses, got LEG_PROVIDER=openai-chat-completions".to_string(),
            ));
        }
        let model = non_empty(lookup("LEG_MODEL"))
            .or_else(|| default_model.map(str::to_string))
            .ok_or_else(|| {
                LegError::Config(
                    "openai-chat-completions has no default model: set LEG_MODEL, or use the provider openai-responses for OpenAI".to_string(),
                )
            })?;

        let thinking = ThinkingConfig::resolve(
            provider,
            &model,
            non_empty(lookup("LEG_THINKING")),
            non_empty(lookup("LEG_THINKING_MAP")),
        )?;

        let fallback_routes = parse_fallback_routes(
            non_empty(lookup("LEG_FALLBACK_ROUTES")),
            provider,
            &credential,
            &thinking,
        )?;

        let timeout_secs = match non_empty(lookup("LEG_TIMEOUT_SECS")) {
            Some(raw) => {
                let parsed = raw.parse::<u64>().map_err(|_| {
                    LegError::Config(format!(
                        "LEG_TIMEOUT_SECS must be a positive integer, got {raw:?}"
                    ))
                })?;
                if parsed == 0 {
                    return Err(LegError::Config(
                        "LEG_TIMEOUT_SECS must be greater than zero".to_string(),
                    ));
                }
                parsed
            }
            None => DEFAULT_TIMEOUT_SECS,
        };

        let stream_idle_timeout_secs = match non_empty(lookup("LEG_STREAM_IDLE_TIMEOUT_SECS")) {
            Some(raw) => {
                let parsed = raw.parse::<u64>().map_err(|_| {
                    LegError::Config(format!(
                        "LEG_STREAM_IDLE_TIMEOUT_SECS must be a positive integer, got {raw:?}"
                    ))
                })?;
                if parsed == 0 {
                    return Err(LegError::Config(
                        "LEG_STREAM_IDLE_TIMEOUT_SECS must be greater than zero".to_string(),
                    ));
                }
                parsed
            }
            None => DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
        };

        let bash_timeout_secs = match non_empty(lookup("LEG_BASH_TIMEOUT_SECS")) {
            Some(raw) => {
                let parsed = raw.parse::<u64>().map_err(|_| {
                    LegError::Config(format!(
                        "LEG_BASH_TIMEOUT_SECS must be a positive integer, got {raw:?}"
                    ))
                })?;
                if parsed == 0 {
                    return Err(LegError::Config(
                        "LEG_BASH_TIMEOUT_SECS must be greater than zero".to_string(),
                    ));
                }
                parsed
            }
            None => DEFAULT_BASH_TIMEOUT_SECS,
        };

        let max_tokens = match non_empty(lookup("LEG_MAX_TOKENS")) {
            Some(raw) => {
                let parsed = raw.parse::<u32>().map_err(|_| {
                    LegError::Config(format!(
                        "LEG_MAX_TOKENS must be a positive integer, got {raw:?}"
                    ))
                })?;
                if parsed == 0 {
                    return Err(LegError::Config(
                        "LEG_MAX_TOKENS must be greater than zero".to_string(),
                    ));
                }
                parsed
            }
            None => DEFAULT_MAX_TOKENS,
        };

        let context_window_tokens = parse_optional_positive_u64(
            "LEG_CONTEXT_WINDOW_TOKENS",
            non_empty(lookup("LEG_CONTEXT_WINDOW_TOKENS")),
        )?;
        let configured_reserve = parse_optional_positive_u64(
            "LEG_CONTEXT_RESERVE_TOKENS",
            non_empty(lookup("LEG_CONTEXT_RESERVE_TOKENS")),
        )?;
        let configured_keep_recent = parse_optional_positive_u64(
            "LEG_CONTEXT_KEEP_RECENT_TOKENS",
            non_empty(lookup("LEG_CONTEXT_KEEP_RECENT_TOKENS")),
        )?;
        let context_budget = match context_window_tokens {
            Some(window_tokens) => Some(context_budget_for(
                window_tokens,
                configured_reserve,
                configured_keep_recent,
                max_tokens,
            )?),
            None => None,
        };
        // The raw policy is kept so every fallback route derives its own
        // budget from its own window instead of borrowing the primary's.
        let context_policy = context_window_tokens.map(|window_tokens| ContextPolicy {
            window_tokens,
            reserve_tokens: configured_reserve.unwrap_or(max_tokens as u64),
            keep_recent_tokens: configured_keep_recent,
        });

        let max_retries = match non_empty(lookup("LEG_MAX_RETRIES")) {
            Some(raw) => raw.parse::<usize>().map_err(|_| {
                LegError::Config(format!(
                    "LEG_MAX_RETRIES must be a non-negative integer, got {raw:?}"
                ))
            })?,
            None => DEFAULT_MAX_RETRIES,
        };

        let retry_base_delay_ms = match non_empty(lookup("LEG_RETRY_BASE_DELAY_MS")) {
            Some(raw) => raw.parse::<u64>().map_err(|_| {
                LegError::Config(format!(
                    "LEG_RETRY_BASE_DELAY_MS must be a non-negative integer, got {raw:?}"
                ))
            })?,
            None => DEFAULT_RETRY_BASE_DELAY_MS,
        };

        let max_tool_rounds = match non_empty(lookup("LEG_MAX_TOOL_ROUNDS")) {
            Some(raw) => {
                let parsed = raw.parse::<usize>().map_err(|_| {
                    LegError::Config(format!(
                        "LEG_MAX_TOOL_ROUNDS must be a positive integer, got {raw:?}"
                    ))
                })?;
                if parsed == 0 {
                    return Err(LegError::Config(
                        "LEG_MAX_TOOL_ROUNDS must be greater than zero".to_string(),
                    ));
                }
                Some(parsed)
            }
            None => None,
        };

        let system_prompt = resolve_system_prompt(non_empty(lookup("LEG_SYSTEM_PROMPT")))?;
        let pre_tool_hook = non_empty(lookup("LEG_PRETOOL_HOOK")).map(PathBuf::from);

        Ok(Self {
            provider,
            credential,
            base_url,
            openai_responses_url,
            openai_flavor,
            model,
            timeout: Duration::from_secs(timeout_secs),
            stream_idle_timeout: Duration::from_secs(stream_idle_timeout_secs),
            bash_timeout_secs,
            max_tokens,
            thinking,
            context_budget,
            context_reserve_tokens: configured_reserve,
            context_keep_recent_tokens: configured_keep_recent,
            context_policy,
            max_retries,
            retry_base_delay: Duration::from_millis(retry_base_delay_ms),
            max_tool_rounds,
            system_prompt,
            pre_tool_hook,
            hooks: HookSet::default(),
            fallback_routes,
        })
    }

    /// Selects the hooks matching an event and optional tool name.
    ///
    /// When selecting `PreToolUse`, the legacy `LEG_PRETOOL_HOOK` candidate
    /// comes first, followed by matching declarative entries in file order.
    pub fn select_hooks(&self, event: HookEvent, tool: Option<&str>) -> Vec<SelectedHook<'_>> {
        let mut selected = Vec::new();
        if event == HookEvent::PreToolUse
            && let Some(path) = self.pre_tool_hook.as_deref()
        {
            selected.push(SelectedHook::LegacyPreTool(path));
        }
        selected.extend(
            self.hooks
                .select(event, tool)
                .into_iter()
                .map(SelectedHook::Declarative),
        );
        selected
    }
}

fn process_env_lookup(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// The settings of the per-user `provider.json`, unless the environment names
/// a credential, a provider or a URL of its own. The file is not opened then.
fn provider_file_settings(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Option<ProviderSettings>> {
    // The rule lives in the per-user crate, so leg and its hosts read the file
    // the same way.
    if leg_user_config::environment_decides(lookup) {
        return Ok(None);
    }
    match provider_file_path(lookup) {
        Some(path) => read_provider_file(&path).map_err(LegError::Config),
        None => Ok(None),
    }
}

fn read_hook_config_file(path: &Path) -> std::io::Result<String> {
    std::fs::read_to_string(path)
}

fn parse_optional_positive_u64(name: &str, raw: Option<String>) -> Result<Option<u64>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let parsed = raw
        .parse::<u64>()
        .map_err(|_| LegError::Config(format!("{name} must be a positive integer, got {raw:?}")))?;
    if parsed == 0 {
        return Err(LegError::Config(format!(
            "{name} must be greater than zero"
        )));
    }
    Ok(Some(parsed))
}

/// Parses `LEG_FALLBACK_ROUTES` into the ordered route list.
///
/// The value is a JSON array of route objects; each route names its
/// `credential`, `model`, and `context_window_tokens`, and may name a
/// `thinking` level. Every error names the variable and the offending field
/// and never echoes the raw JSON or a credential value.
fn parse_fallback_routes(
    raw: Option<String>,
    provider: Provider,
    primary_credential: &Credential,
    primary_thinking: &ThinkingConfig,
) -> Result<Vec<FallbackRoute>> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|error| {
        LegError::Config(format!(
            "LEG_FALLBACK_ROUTES must be a JSON array of route objects ({error})"
        ))
    })?;
    let entries = value.as_array().ok_or_else(|| {
        LegError::Config("LEG_FALLBACK_ROUTES must be a JSON array of route objects".to_string())
    })?;

    let mut routes = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let object = entry.as_object().ok_or_else(|| {
            LegError::Config(format!(
                "LEG_FALLBACK_ROUTES[{index}] must be a JSON object"
            ))
        })?;

        let credential = match object.get("credential").and_then(serde_json::Value::as_str) {
            Some(token) if !token.trim().is_empty() => token.trim().to_string(),
            _ => {
                return Err(LegError::Config(format!(
                    "LEG_FALLBACK_ROUTES[{index}].credential must be a non-blank string"
                )));
            }
        };
        let model = match object.get("model").and_then(serde_json::Value::as_str) {
            Some(model) if !model.trim().is_empty() => model.trim().to_string(),
            _ => {
                return Err(LegError::Config(format!(
                    "LEG_FALLBACK_ROUTES[{index}].model must be a non-blank string"
                )));
            }
        };
        let context_window_tokens = match object.get("context_window_tokens") {
            Some(serde_json::Value::Number(number)) => match number.as_u64() {
                Some(0) | None => {
                    return Err(LegError::Config(format!(
                        "LEG_FALLBACK_ROUTES[{index}].context_window_tokens must be a positive integer"
                    )));
                }
                Some(value) => value,
            },
            _ => {
                return Err(LegError::Config(format!(
                    "LEG_FALLBACK_ROUTES[{index}].context_window_tokens must be a positive integer"
                )));
            }
        };
        let thinking = match object.get("thinking") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(raw)) => Some(crate::thinking::parse_level(
                raw.trim(),
                &format!("LEG_FALLBACK_ROUTES[{index}].thinking"),
            )?),
            Some(_) => {
                return Err(LegError::Config(format!(
                    "LEG_FALLBACK_ROUTES[{index}].thinking must be a string"
                )));
            }
        };

        let thinking = primary_thinking.resolve_route(provider, &model, thinking)?;
        routes.push(FallbackRoute {
            credential: credential_like(primary_credential, credential),
            model,
            context_window_tokens,
            thinking,
        });
    }
    Ok(routes)
}

/// Builds a route credential in the primary route's credential form.
///
/// A route may swap the credential value, never its wire form: an
/// `x-api-key` primary stays an `x-api-key` route.
fn credential_like(primary: &Credential, token: String) -> Credential {
    match primary {
        Credential::ApiKey(_) => Credential::ApiKey(token),
        Credential::OAuth(_) => Credential::OAuth(token),
        Credential::Bearer(_) => Credential::Bearer(token),
    }
}

/// Resolves the optional system prompt from the `LEG_SYSTEM_PROMPT` path.
///
/// `path` is the already-trimmed value of the variable (or `None` when unset or
/// blank). When present, the file at that path is read and its content returned;
/// a missing or unreadable file is a [`LegError::Config`] naming both the
/// variable and the path, so the command fails at startup before any network
/// call. An unset or blank variable yields `None`, preserving the no-system
/// behaviour.
fn resolve_system_prompt(path: Option<String>) -> Result<Option<String>> {
    let Some(path) = path else {
        return Ok(None);
    };
    std::fs::read_to_string(&path).map(Some).map_err(|err| {
        LegError::Config(format!(
            "LEG_SYSTEM_PROMPT points to a file that could not be read ({path}): {err}"
        ))
    })
}

/// Builds the system prompt for one provider turn.
///
/// The configured `LEG_SYSTEM_PROMPT` content is followed by repository
/// instructions discovered from the git root down to the current directory.
/// Discovery is deliberately performed for every turn so a resumed session
/// sees the files that exist now rather than a copy from its earlier run.
pub(crate) fn system_prompt_for_turn(base: Option<&str>) -> Result<Option<String>> {
    let cwd = std::env::current_dir().map_err(|err| {
        LegError::Config(format!(
            "failed to resolve the current working directory: {err}"
        ))
    })?;
    compose_system_prompt(base, instruction_directories(&cwd))
}

/// Composes a base prompt with the contents of the supplied instruction
/// directories. Keeping this separate makes ordering and empty-input behavior
/// testable without changing the process working directory.
fn compose_system_prompt(
    base: Option<&str>,
    directories: impl IntoIterator<Item = PathBuf>,
) -> Result<Option<String>> {
    let mut parts = Vec::new();
    if let Some(base) = base {
        parts.push(base.to_string());
    }

    for directory in directories {
        let path = directory.join("AGENTS.md");
        if !path.is_file() {
            continue;
        }
        let content = std::fs::read_to_string(&path).map_err(|err| {
            LegError::Config(format!(
                "failed to read project instructions {path:?}: {err}"
            ))
        })?;
        parts.push(content);
    }

    Ok((!parts.is_empty()).then(|| parts.join("\n\n")))
}

/// Returns the directories whose `AGENTS.md` files apply to `cwd`, ordered
/// from the repository root to the nearest directory. A non-repository
/// working directory contributes only itself.
pub(crate) fn instruction_directories(cwd: &Path) -> Vec<PathBuf> {
    // Git for Windows may print a root with different separators, casing, or
    // a path-prefix form than `current_dir`. Canonicalizing both sides makes
    // the ancestor comparison semantic instead of dependent on that spelling.
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let Some(root) = git_root(&cwd) else {
        return vec![cwd];
    };
    let root = std::fs::canonicalize(&root).unwrap_or(root);

    let mut directories = Vec::new();
    let mut current = cwd.as_path();
    loop {
        directories.push(current.to_path_buf());
        if current == root {
            directories.reverse();
            return directories;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        current = parent;
    }

    // A defensive fallback for an unexpected path representation from git:
    // never inspect directories outside the caller's working tree.
    vec![cwd.to_path_buf()]
}

/// Resolves the git root for `cwd`. A failed git probe means that `cwd` is
/// outside a repository, which is the normal fallback for temporary workspaces
/// and callers that do not have git installed.
fn git_root(cwd: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8(output.stdout).ok()?;
    let root = PathBuf::from(raw.trim());
    if root.is_absolute() {
        Some(root)
    } else {
        Some(cwd.join(root))
    }
}

/// Resolves the provider credential with the documented precedence.
///
/// Iterates the candidate `(variable, variant)` pairs in order; the first
/// variable whose lookup returns `Some` is the resolved credential. A
/// present-but-blank value is an error (and does *not* fall through to a later
/// candidate), because exporting a credential variable empty is almost always
/// a misconfiguration rather than an explicit "skip me" signal. If no
/// variable is present at all, that is also an error.
type CredentialBuilder = fn(String) -> Credential;

static ANTHROPIC_CREDENTIAL_CANDIDATES: [(&str, CredentialBuilder); 3] = [
    ("ANTHROPIC_API_KEY", Credential::ApiKey),
    ("ANTHROPIC_AUTH_TOKEN", Credential::OAuth),
    ("CLAUDE_CODE_OAUTH_TOKEN", Credential::OAuth),
];

fn parse_provider(value: Option<String>) -> Result<Provider> {
    match value.as_deref() {
        None | Some("anthropic") => Ok(Provider::Anthropic),
        Some("openai-chat-completions") => Ok(Provider::OpenAiChatCompletions),
        Some("openai-responses") => Ok(Provider::OpenAiResponses),
        Some(value) => Err(LegError::Config(format!(
            "LEG_PROVIDER must be one of anthropic, openai-chat-completions, or openai-responses, got {value:?}"
        ))),
    }
}

fn parse_openai_flavor(value: Option<String>) -> Result<OpenAiFlavor> {
    match value.as_deref() {
        None | Some("api") => Ok(OpenAiFlavor::Api),
        Some("chatgpt") => Ok(OpenAiFlavor::ChatGpt),
        Some(value) => Err(LegError::Config(format!(
            "LEG_OPENAI_FLAVOR must be one of api or chatgpt, got {value:?}"
        ))),
    }
}

fn resolve_credential(lookup: &impl Fn(&str) -> Option<String>) -> Result<Credential> {
    for &(var, make) in &ANTHROPIC_CREDENTIAL_CANDIDATES {
        let Some(raw) = lookup(var) else {
            continue;
        };
        if raw.trim().is_empty() {
            return Err(LegError::Config(format!("{var} is set but empty")));
        }
        let credential = make(raw);
        if matches!(
            &credential,
            Credential::OAuth(token) if token.trim_start().starts_with("sk-ant-oat")
        ) {
            return Err(LegError::Config(format!(
                "{var} contains a Claude subscription OAuth token (from claude setup-token); these tokens are unsupported outside Claude Code. Set ANTHROPIC_API_KEY to an Anthropic Console API key instead."
            )));
        }
        return Ok(credential);
    }

    let candidates = ANTHROPIC_CREDENTIAL_CANDIDATES
        .iter()
        .map(|(var, _)| *var)
        .collect::<Vec<_>>()
        .join(", ");
    Err(LegError::Config(format!(
        "no Anthropic credential set: set one of {candidates}"
    )))
}

fn resolve_openai_credential(lookup: &impl Fn(&str) -> Option<String>) -> Result<Credential> {
    let Some(raw) = lookup("OPENAI_API_KEY") else {
        return Err(LegError::Config(
            "no OpenAI credential set: set OPENAI_API_KEY".to_string(),
        ));
    };
    if raw.trim().is_empty() {
        return Err(LegError::Config(
            "OPENAI_API_KEY is set but empty".to_string(),
        ));
    }
    Ok(Credential::Bearer(raw))
}

/// Treats a present-but-blank value as absent so a defaulted variable that is
/// exported empty still falls back to its default.
fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    /// A per-user configuration folder that holds `provider.json`.
    struct ProviderFile(PathBuf);

    impl ProviderFile {
        fn new(tag: &str, provider: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "leg-config-provider-{tag}-{provider}-{}",
                std::process::id()
            ));
            let file = Self(root);
            leg_user_config::write_provider_file(
                &file.path(),
                &ProviderSettings {
                    provider: provider.to_string(),
                    api_key: "file-key".to_string(),
                    base_url: Some("https://file.example".to_string()),
                    model: Some("file-model".to_string()),
                    context_window_tokens: Some(150_000),
                },
            )
            .expect("write provider file");
            file
        }

        fn path(&self) -> PathBuf {
            self.0.join("leg").join("provider.json")
        }

        /// Loads with this folder as the per-user one and `pairs` as the rest
        /// of the environment.
        fn load(&self, pairs: &[(&str, &str)]) -> Result<LegConfig> {
            let root = self.0.display().to_string();
            let folder_var = if cfg!(windows) {
                "APPDATA"
            } else {
                "XDG_CONFIG_HOME"
            };
            let mut pairs = pairs.to_vec();
            pairs.push((folder_var, &root));
            LegConfig::from_lookup_or_provider_file(lookup_from(&pairs))
        }
    }

    impl Drop for ProviderFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn provider_file_supplies_every_provider_when_the_environment_names_none() {
        for (name, provider) in leg_user_config::PROVIDERS.into_iter().zip([
            Provider::Anthropic,
            Provider::OpenAiChatCompletions,
            Provider::OpenAiResponses,
        ]) {
            let file = ProviderFile::new("supplies", name);
            // Blank settings count as unset.
            let config = file
                .load(&[("LEG_PROVIDER", ""), ("LEG_FALLBACK_ROUTES", " ")])
                .expect("file config loads");
            assert_eq!(config.provider, provider);
            assert_eq!(
                config.credential,
                if provider == Provider::Anthropic {
                    Credential::ApiKey("file-key".to_string())
                } else {
                    Credential::Bearer("file-key".to_string())
                }
            );
            assert_eq!(config.base_url, "https://file.example");
            assert_eq!(config.model, "file-model");
            assert_eq!(config.context_budget.unwrap().window_tokens, 150_000);
        }
    }

    #[test]
    fn environment_model_and_window_win_over_a_provider_file_in_use() {
        let file = ProviderFile::new("override", "anthropic");
        let config = file
            .load(&[
                ("LEG_MODEL", "env-model"),
                ("LEG_CONTEXT_WINDOW_TOKENS", "90000"),
            ])
            .expect("config loads");
        assert_eq!(
            config.credential,
            Credential::ApiKey("file-key".to_string())
        );
        assert_eq!(config.model, "env-model");
        assert_eq!(config.context_budget.unwrap().window_tokens, 90_000);
    }

    #[test]
    fn environment_provider_settings_never_mix_with_the_provider_file() {
        let file = ProviderFile::new("mix", "anthropic");
        let config = file
            .load(&[("ANTHROPIC_API_KEY", "env-key")])
            .expect("config loads");
        assert_eq!(config.credential, Credential::ApiKey("env-key".to_string()));
        assert_eq!(config.base_url, DEFAULT_BASE_URL);
        assert_eq!(config.model, DEFAULT_MODEL);
        assert_eq!(config.context_budget, None);

        // Each of these leaves the environment without a usable Anthropic
        // credential, so an error proves that the file's key was not used.
        for (name, value) in [
            ("ANTHROPIC_API_KEY", ""),
            ("ANTHROPIC_AUTH_TOKEN", ""),
            ("CLAUDE_CODE_OAUTH_TOKEN", ""),
            ("OPENAI_API_KEY", "other-key"),
            ("LEG_FALLBACK_ROUTES", "[]"),
            ("LEG_PROVIDER", "anthropic"),
            ("ANTHROPIC_BASE_URL", "https://env.example"),
            ("OPENAI_BASE_URL", "https://env.example"),
            ("OPENAI_RESPONSES_URL", "https://env.example"),
        ] {
            let with_file = file.load(&[(name, value)]).unwrap_err().to_string();
            let without_file = LegConfig::from_lookup(lookup_from(&[(name, value)]))
                .unwrap_err()
                .to_string();
            assert_eq!(with_file, without_file, "{name}");
        }
    }

    #[test]
    fn a_broken_provider_file_fails_only_when_it_would_be_used() {
        let file = ProviderFile::new("broken", "anthropic");
        // Overwriting keeps the private mode of the file.
        std::fs::write(file.path(), r#"{"api_key":"file-key""#).expect("break the file");
        let error = file.load(&[]).unwrap_err().to_string();
        assert!(
            error.contains(&file.path().display().to_string()),
            "{error}"
        );
        assert!(!error.contains("file-key"), "{error}");
        file.load(&[("ANTHROPIC_API_KEY", "env-key")])
            .expect("the environment does not need the file");

        std::fs::remove_file(file.path()).expect("remove the file");
        assert_eq!(
            file.load(&[]).unwrap_err().to_string(),
            LegConfig::from_lookup(|_| None).unwrap_err().to_string()
        );
    }

    #[test]
    fn composes_system_prompt_in_root_to_nearest_order() {
        let root = std::env::temp_dir().join(format!(
            "leg-config-agents-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).expect("create instruction directories");
        std::fs::write(root.join("AGENTS.md"), "root rules").expect("write root instructions");
        std::fs::write(nested.join("AGENTS.md"), "nested rules")
            .expect("write nested instructions");

        let prompt = compose_system_prompt(Some("caller rules"), [root.clone(), nested.clone()])
            .expect("compose system prompt")
            .expect("prompt exists");

        assert_eq!(prompt, "caller rules\n\nroot rules\n\nnested rules");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn non_repository_discovery_reads_only_the_working_directory() {
        let parent = std::env::temp_dir().join(format!(
            "leg-config-agents-nongit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        let cwd = parent.join("workspace");
        std::fs::create_dir_all(&cwd).expect("create non-repository workspace");
        std::fs::write(parent.join("AGENTS.md"), "parent rules")
            .expect("write parent instructions");
        std::fs::write(cwd.join("AGENTS.md"), "working directory rules")
            .expect("write working-directory instructions");

        assert!(
            git_root(&cwd).is_none(),
            "temporary workspace must be non-git"
        );
        let prompt = compose_system_prompt(None, instruction_directories(&cwd))
            .expect("compose system prompt")
            .expect("working-directory prompt exists");

        assert_eq!(prompt, "working directory rules");
        let _ = std::fs::remove_dir_all(parent);
    }

    #[test]
    fn repository_discovery_reaches_the_git_root() {
        let root = std::env::temp_dir().join(format!(
            "leg-config-agents-git-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).expect("create repository workspace");
        let git_status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .expect("run git init");
        assert!(git_status.success(), "git init failed");
        std::fs::write(root.join("AGENTS.md"), "root rules").expect("write root instructions");
        std::fs::write(nested.join("AGENTS.md"), "nested rules")
            .expect("write nested instructions");

        let prompt = compose_system_prompt(None, instruction_directories(&nested))
            .expect("compose system prompt")
            .expect("repository prompt exists");

        assert_eq!(prompt, "root rules\n\nnested rules");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn no_agents_preserves_base_or_omits_system_prompt() {
        assert_eq!(
            compose_system_prompt(None, Vec::<PathBuf>::new()).unwrap(),
            None
        );
        assert_eq!(
            compose_system_prompt(Some("caller rules"), Vec::<PathBuf>::new()).unwrap(),
            Some("caller rules".to_string())
        );
    }

    #[test]
    fn applies_defaults_when_only_api_key_present() {
        let cfg = LegConfig::from_lookup(lookup_from(&[("ANTHROPIC_API_KEY", "secret")]))
            .expect("config should load");
        assert_eq!(cfg.provider, Provider::Anthropic);
        assert_eq!(cfg.credential, Credential::ApiKey("secret".to_string()));
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
        assert_eq!(cfg.model, DEFAULT_MODEL);
        assert_eq!(cfg.timeout, Duration::from_secs(DEFAULT_TIMEOUT_SECS));
        assert_eq!(
            cfg.stream_idle_timeout,
            Duration::from_secs(DEFAULT_STREAM_IDLE_TIMEOUT_SECS)
        );
        assert_eq!(cfg.bash_timeout_secs, DEFAULT_BASH_TIMEOUT_SECS);
        assert_eq!(cfg.max_tokens, DEFAULT_MAX_TOKENS);
        assert_eq!(
            cfg.thinking.request(DEFAULT_MAX_TOKENS),
            Some(crate::thinking::ThinkingRequest::Effort("high".to_string()))
        );
        assert_eq!(cfg.max_retries, DEFAULT_MAX_RETRIES);
        assert_eq!(
            cfg.retry_base_delay,
            Duration::from_millis(DEFAULT_RETRY_BASE_DELAY_MS)
        );
        assert_eq!(cfg.max_tool_rounds, None);
        assert_eq!(cfg.system_prompt, None);
        assert_eq!(cfg.pre_tool_hook, None);
    }

    #[test]
    fn default_max_tokens_is_32000() {
        assert_eq!(DEFAULT_MAX_TOKENS, 32000);
    }

    #[test]
    fn context_budget_defaults_from_the_explicit_window_and_max_tokens() {
        let cfg = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "secret"),
            ("LEG_CONTEXT_WINDOW_TOKENS", "100000"),
        ]))
        .expect("valid context window");
        assert_eq!(
            cfg.context_budget,
            Some(ContextBudget {
                window_tokens: 100_000,
                reserve_tokens: DEFAULT_MAX_TOKENS as u64,
                keep_recent_tokens: 8192,
            })
        );

        let cfg = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "secret"),
            ("LEG_MAX_TOKENS", "200"),
            ("LEG_CONTEXT_WINDOW_TOKENS", "1000"),
        ]))
        .expect("custom max tokens feed the reserve default");
        assert_eq!(
            cfg.context_budget,
            Some(ContextBudget {
                window_tokens: 1000,
                reserve_tokens: 200,
                keep_recent_tokens: 400,
            })
        );
    }

    #[test]
    fn context_budget_rejects_invalid_values_and_unusable_combinations() {
        for (name, value) in [
            ("LEG_CONTEXT_WINDOW_TOKENS", "0"),
            ("LEG_CONTEXT_WINDOW_TOKENS", "wide"),
            ("LEG_CONTEXT_RESERVE_TOKENS", "0"),
            ("LEG_CONTEXT_RESERVE_TOKENS", "many"),
            ("LEG_CONTEXT_KEEP_RECENT_TOKENS", "0"),
            ("LEG_CONTEXT_KEEP_RECENT_TOKENS", "many"),
        ] {
            let mut pairs = vec![("ANTHROPIC_API_KEY", "secret")];
            if name != "LEG_CONTEXT_WINDOW_TOKENS" {
                pairs.push(("LEG_CONTEXT_WINDOW_TOKENS", "100000"));
            }
            pairs.push((name, value));
            let error = LegConfig::from_lookup(lookup_from(&pairs)).unwrap_err();
            assert!(error.to_string().contains(name), "{name}={value}: {error}");
        }

        for pairs in [
            vec![
                ("ANTHROPIC_API_KEY", "secret"),
                ("LEG_CONTEXT_WINDOW_TOKENS", "100"),
                ("LEG_CONTEXT_RESERVE_TOKENS", "100"),
            ],
            vec![
                ("ANTHROPIC_API_KEY", "secret"),
                ("LEG_CONTEXT_WINDOW_TOKENS", "100"),
                ("LEG_CONTEXT_RESERVE_TOKENS", "10"),
                ("LEG_CONTEXT_KEEP_RECENT_TOKENS", "90"),
            ],
            vec![
                ("ANTHROPIC_API_KEY", "secret"),
                ("LEG_CONTEXT_WINDOW_TOKENS", "32001"),
            ],
        ] {
            assert!(matches!(
                LegConfig::from_lookup(lookup_from(&pairs)),
                Err(LegError::Config(_))
            ));
        }
    }

    #[test]
    fn a_session_resolves_its_window_from_the_model() {
        let mut cfg = LegConfig::from_lookup(lookup_from(&[("ANTHROPIC_API_KEY", "secret")]))
            .expect("a session may start without an explicit window");
        assert_eq!(
            cfg.context_budget, None,
            "a stateless call carries no budget"
        );
        let budget = cfg
            .resolve_context_budget()
            .expect("the default model names its own window");
        assert_eq!(budget.window_tokens, 1_000_000);
        assert_eq!(cfg.context_budget, Some(budget));
        let policy = cfg.context_policy.expect("a context policy");
        assert_eq!(policy.window_tokens, 1_000_000);
    }

    #[test]
    fn the_explicit_window_wins_over_the_models_own_window() {
        let mut cfg = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "secret"),
            ("LEG_MODEL", "claude-sonnet-5-6"),
            ("LEG_CONTEXT_WINDOW_TOKENS", "100000"),
        ]))
        .expect("config");
        let budget = cfg.resolve_context_budget().expect("a budget");
        assert_eq!(budget.window_tokens, 100_000);
    }

    #[test]
    fn a_known_model_names_its_own_window() {
        for (model, window_tokens) in [
            ("claude-opus-5-6", 1_000_000),
            ("claude-sonnet-5-6", 1_000_000),
            ("claude-haiku-5-5", 1_000_000),
            ("claude-opus-4-6", 1_000_000),
            ("claude-sonnet-4-6", 1_000_000),
            ("claude-opus-4-8", 1_000_000),
            ("claude-opus-4", 200_000),
            ("claude-sonnet-4-5", 200_000),
        ] {
            let mut cfg = LegConfig::from_lookup(lookup_from(&[
                ("ANTHROPIC_API_KEY", "secret"),
                ("LEG_MODEL", model),
            ]))
            .expect("config");
            let budget = cfg.resolve_context_budget().expect("a budget");
            assert_eq!(budget.window_tokens, window_tokens, "{model}");
        }
    }

    #[test]
    fn an_unknown_model_uses_the_default_window_and_says_so() {
        let mut cfg = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "secret"),
            ("LEG_MODEL", "vendor-unknown-model"),
        ]))
        .expect("config");
        let budget = cfg.resolve_context_budget().expect("a budget");
        assert_eq!(budget.window_tokens, DEFAULT_CONTEXT_WINDOW_TOKENS);
        let warning = unknown_context_window_warning("vendor-unknown-model");
        assert!(warning.contains("vendor-unknown-model"), "{warning}");
        assert!(warning.contains("LEG_CONTEXT_WINDOW_TOKENS"), "{warning}");
        assert_eq!(warning.matches("warning:").count(), 1, "{warning}");
    }

    #[test]
    fn an_invalid_window_still_fails_at_load() {
        for value in ["0", "wide"] {
            let error = LegConfig::from_lookup(lookup_from(&[
                ("ANTHROPIC_API_KEY", "secret"),
                ("LEG_CONTEXT_WINDOW_TOKENS", value),
            ]))
            .unwrap_err();
            assert!(
                error.to_string().contains("LEG_CONTEXT_WINDOW_TOKENS"),
                "{value}: {error}"
            );
        }
    }

    #[test]
    fn the_reserve_and_keep_recent_alone_no_longer_fail_a_session() {
        let mut cfg = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "secret"),
            ("LEG_CONTEXT_RESERVE_TOKENS", "20000"),
            ("LEG_CONTEXT_KEEP_RECENT_TOKENS", "4096"),
        ]))
        .expect("a session may start with only the reserve and keep-recent set");
        let budget = cfg.resolve_context_budget().expect("a budget");
        assert_eq!(budget.window_tokens, 1_000_000);
        assert_eq!(budget.reserve_tokens, 20_000);
        assert_eq!(budget.keep_recent_tokens, 4096);
    }

    #[test]
    fn the_range_checks_use_the_chosen_window() {
        let mut cfg = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "secret"),
            ("LEG_MODEL", "claude-sonnet-5-6"),
            ("LEG_CONTEXT_RESERVE_TOKENS", "2000000"),
        ]))
        .expect("config");
        let error = cfg.resolve_context_budget().unwrap_err();
        let message = error.to_string();
        assert!(message.contains("2000000"), "{message}");
        assert!(message.contains("1000000"), "{message}");
    }

    #[test]
    fn a_stateless_call_keeps_its_budget_free() {
        let cfg = LegConfig::from_lookup(lookup_from(&[("ANTHROPIC_API_KEY", "secret")]))
            .expect("config");
        assert_eq!(cfg.context_budget, None);
        assert_eq!(cfg.context_policy, None);
    }

    #[test]
    fn the_default_model_is_claude_sonnet_5_6() {
        let cfg = LegConfig::from_lookup(lookup_from(&[("ANTHROPIC_API_KEY", "secret")]))
            .expect("config");
        assert_eq!(cfg.model, "claude-sonnet-5-6");
        assert_eq!(DEFAULT_MODEL, "claude-sonnet-5-6");
    }

    #[test]
    fn openai_protocols_share_credentials_base_url_and_model_settings() {
        for (provider, expected) in [
            ("openai-chat-completions", Provider::OpenAiChatCompletions),
            ("openai-responses", Provider::OpenAiResponses),
        ] {
            let cfg = LegConfig::from_lookup(lookup_from(&[
                ("LEG_PROVIDER", provider),
                ("OPENAI_API_KEY", "openai-secret"),
                ("OPENAI_BASE_URL", "https://proxy.example/v1"),
                ("LEG_MODEL", "custom-model"),
            ]))
            .expect("OpenAI config should load");

            assert_eq!(cfg.provider, expected);
            assert_eq!(
                cfg.credential,
                Credential::Bearer("openai-secret".to_string())
            );
            assert_eq!(cfg.base_url, "https://proxy.example/v1");
            assert_eq!(cfg.model, "custom-model");
        }
    }

    #[test]
    fn openai_responses_uses_the_openai_defaults() {
        let cfg = LegConfig::from_lookup(lookup_from(&[
            ("LEG_PROVIDER", "openai-responses"),
            ("OPENAI_API_KEY", "openai-secret"),
        ]))
        .expect("OpenAI config should load");

        assert_eq!(cfg.provider, Provider::OpenAiResponses);
        assert_eq!(cfg.base_url, DEFAULT_OPENAI_BASE_URL);
        assert_eq!(cfg.model, "gpt-6.2-sol");
        assert_eq!(cfg.thinking.request(cfg.max_tokens), None);
    }

    #[test]
    fn chat_completions_without_a_model_is_a_config_error() {
        for model in [None, Some(" ")] {
            let mut pairs = vec![
                ("LEG_PROVIDER", "openai-chat-completions"),
                ("OPENAI_API_KEY", "openai-secret"),
            ];
            pairs.extend(model.map(|model| ("LEG_MODEL", model)));
            let error = LegConfig::from_lookup(lookup_from(&pairs)).unwrap_err();
            assert!(matches!(error, LegError::Config(_)));
            let message = error.to_string();
            assert!(message.contains("LEG_MODEL"), "{message}");
            assert!(message.contains("openai-responses"), "{message}");
        }
    }

    #[test]
    fn openai_responses_url_and_flavor_default_and_override() {
        let cfg = LegConfig::from_lookup(lookup_from(&[
            ("LEG_PROVIDER", "openai-responses"),
            ("OPENAI_API_KEY", "openai-secret"),
            ("OPENAI_RESPONSES_URL", "  "),
            ("LEG_OPENAI_FLAVOR", ""),
        ]))
        .expect("blank values fall back to defaults");
        assert_eq!(cfg.openai_responses_url, None);
        assert_eq!(cfg.openai_flavor, OpenAiFlavor::Api);

        let cfg = LegConfig::from_lookup(lookup_from(&[
            ("LEG_PROVIDER", "openai-responses"),
            ("OPENAI_API_KEY", "openai-secret"),
            (
                "OPENAI_RESPONSES_URL",
                "https://chatgpt.example/backend-api/codex/responses",
            ),
            ("LEG_OPENAI_FLAVOR", "chatgpt"),
        ]))
        .expect("Responses overrides load");
        assert_eq!(
            cfg.openai_responses_url.as_deref(),
            Some("https://chatgpt.example/backend-api/codex/responses")
        );
        assert_eq!(cfg.openai_flavor, OpenAiFlavor::ChatGpt);

        let cfg = LegConfig::from_lookup(lookup_from(&[
            ("LEG_PROVIDER", "openai-chat-completions"),
            ("OPENAI_API_KEY", "openai-secret"),
            ("LEG_MODEL", "custom-model"),
            ("LEG_OPENAI_FLAVOR", "api"),
        ]))
        .expect("api flavor is valid for Chat Completions");
        assert_eq!(cfg.openai_flavor, OpenAiFlavor::Api);
    }

    #[test]
    fn rejects_invalid_or_mismatched_openai_flavor() {
        let invalid = LegConfig::from_lookup(lookup_from(&[
            ("LEG_PROVIDER", "openai-responses"),
            ("OPENAI_API_KEY", "openai-secret"),
            ("LEG_OPENAI_FLAVOR", "codex"),
        ]))
        .unwrap_err();
        assert!(matches!(invalid, LegError::Config(_)));
        assert!(invalid.to_string().contains("LEG_OPENAI_FLAVOR"));

        let mismatched = LegConfig::from_lookup(lookup_from(&[
            ("LEG_PROVIDER", "openai-chat-completions"),
            ("OPENAI_API_KEY", "openai-secret"),
            ("LEG_OPENAI_FLAVOR", "chatgpt"),
        ]))
        .unwrap_err();
        assert!(matches!(mismatched, LegError::Config(_)));
        let message = mismatched.to_string();
        assert!(message.contains("LEG_OPENAI_FLAVOR"), "{message}");
        assert!(message.contains("LEG_PROVIDER"), "{message}");
    }

    #[test]
    fn rejects_unknown_provider_and_missing_or_blank_openai_credentials() {
        let invalid_provider = LegConfig::from_lookup(lookup_from(&[
            ("LEG_PROVIDER", "other"),
            ("ANTHROPIC_API_KEY", "secret"),
        ]))
        .unwrap_err();
        assert!(matches!(invalid_provider, LegError::Config(_)));
        assert!(invalid_provider.to_string().contains("LEG_PROVIDER"));

        for pairs in [
            vec![("LEG_PROVIDER", "openai-responses")],
            vec![
                ("LEG_PROVIDER", "openai-chat-completions"),
                ("OPENAI_API_KEY", "  "),
            ],
        ] {
            let err = LegConfig::from_lookup(lookup_from(&pairs)).unwrap_err();
            assert!(matches!(err, LegError::Config(_)));
            assert!(err.to_string().contains("OPENAI_API_KEY"));
        }
    }

    #[test]
    fn overrides_are_honored() {
        let cfg = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "secret"),
            ("ANTHROPIC_BASE_URL", "https://proxy.example"),
            ("LEG_MODEL", "claude-opus-4-8"),
            ("LEG_TIMEOUT_SECS", "5"),
            ("LEG_STREAM_IDLE_TIMEOUT_SECS", "8"),
            ("LEG_BASH_TIMEOUT_SECS", "30"),
            ("LEG_MAX_TOKENS", "42"),
            ("LEG_MAX_RETRIES", "5"),
            ("LEG_RETRY_BASE_DELAY_MS", "300"),
            ("LEG_MAX_TOOL_ROUNDS", "3"),
            ("LEG_PRETOOL_HOOK", "/tmp/pre-tool-hook"),
        ]))
        .expect("config should load");
        assert_eq!(cfg.base_url, "https://proxy.example");
        assert_eq!(cfg.model, "claude-opus-4-8");
        assert_eq!(cfg.timeout, Duration::from_secs(5));
        assert_eq!(cfg.stream_idle_timeout, Duration::from_secs(8));
        assert_eq!(cfg.bash_timeout_secs, 30);
        assert_eq!(cfg.max_tokens, 42);
        assert_eq!(cfg.max_retries, 5);
        assert_eq!(cfg.retry_base_delay, Duration::from_millis(300));
        assert_eq!(cfg.max_tool_rounds, Some(3));
        assert_eq!(
            cfg.pre_tool_hook.as_deref(),
            Some(std::path::Path::new("/tmp/pre-tool-hook"))
        );
    }

    #[test]
    fn oauth_token_precedence_over_missing_api_key() {
        let cfg = LegConfig::from_lookup(lookup_from(&[("ANTHROPIC_AUTH_TOKEN", "tok")]))
            .expect("config should load");
        assert_eq!(cfg.credential, Credential::OAuth("tok".to_string()));
    }

    #[test]
    fn rejects_subscription_oauth_tokens() {
        for (var, token) in [
            ("ANTHROPIC_AUTH_TOKEN", "sk-ant-oat01-x"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat01-x"),
            ("ANTHROPIC_AUTH_TOKEN", " \tsk-ant-oat01-x"),
        ] {
            let err = LegConfig::from_lookup(lookup_from(&[(var, token)])).unwrap_err();
            let message = match err {
                LegError::Config(message) => message,
                other => panic!("expected configuration error, got {other:?}"),
            };
            assert!(message.contains(var));
            assert!(message.contains("ANTHROPIC_API_KEY"));
            assert!(message.contains("Claude subscription OAuth token"));
            assert!(message.contains("claude setup-token"));
            assert!(message.contains("unsupported outside Claude Code"));
        }
    }

    #[test]
    fn api_key_takes_precedence_over_subscription_oauth_token() {
        let cfg = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "secret"),
            ("ANTHROPIC_AUTH_TOKEN", "sk-ant-oat01-x"),
        ]))
        .expect("config should load");
        assert_eq!(cfg.credential, Credential::ApiKey("secret".to_string()));
    }

    #[test]
    fn missing_credential_is_config_error() {
        let err = LegConfig::from_lookup(lookup_from(&[])).unwrap_err();
        assert!(matches!(err, LegError::Config(_)));
    }

    #[test]
    fn blank_credential_is_config_error_without_fallthrough() {
        let err = LegConfig::from_lookup(lookup_from(&[("ANTHROPIC_API_KEY", "   ")])).unwrap_err();
        assert!(matches!(err, LegError::Config(_)));
    }

    #[test]
    fn zero_timeout_is_rejected() {
        let err = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "secret"),
            ("LEG_TIMEOUT_SECS", "0"),
        ]))
        .unwrap_err();
        assert!(matches!(err, LegError::Config(_)));
    }

    #[test]
    fn zero_or_non_integer_stream_idle_timeout_is_rejected() {
        for raw in ["0", "abc"] {
            let err = LegConfig::from_lookup(lookup_from(&[
                ("ANTHROPIC_API_KEY", "secret"),
                ("LEG_STREAM_IDLE_TIMEOUT_SECS", raw),
            ]))
            .unwrap_err();
            assert!(matches!(err, LegError::Config(_)), "{raw}");
            assert!(err.to_string().contains("LEG_STREAM_IDLE_TIMEOUT_SECS"));
        }
    }

    #[test]
    fn zero_or_non_integer_bash_timeout_is_rejected() {
        for raw in ["0", "abc"] {
            let err = LegConfig::from_lookup(lookup_from(&[
                ("ANTHROPIC_API_KEY", "secret"),
                ("LEG_BASH_TIMEOUT_SECS", raw),
            ]))
            .unwrap_err();
            assert!(matches!(err, LegError::Config(_)), "{raw}");
        }
    }

    #[test]
    fn zero_max_tokens_is_rejected() {
        let err = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "secret"),
            ("LEG_MAX_TOKENS", "0"),
        ]))
        .unwrap_err();
        assert!(matches!(err, LegError::Config(_)));
    }

    #[test]
    fn thinking_level_is_validated_and_map_overrides_provider_value() {
        let invalid = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "secret"),
            ("LEG_THINKING", "deep"),
        ]))
        .unwrap_err();
        assert!(invalid.to_string().contains("LEG_THINKING"));
        assert!(invalid.to_string().contains("minimal"));

        let cfg = LegConfig::from_lookup(lookup_from(&[
            ("LEG_PROVIDER", "openai-responses"),
            ("OPENAI_API_KEY", "secret"),
            ("LEG_MODEL", "vendor-reasoning-model"),
            ("LEG_THINKING_MAP", r#"{"high":"medium"}"#),
        ]))
        .expect("thinking override should load");
        assert_eq!(
            cfg.thinking.request(DEFAULT_MAX_TOKENS),
            Some(crate::thinking::ThinkingRequest::Effort(
                "medium".to_string()
            ))
        );
    }

    #[test]
    fn invalid_budget_thinking_override_is_rejected() {
        let invalid = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "secret"),
            ("LEG_MODEL", "claude-3-7-sonnet-20250219"),
            ("LEG_THINKING_MAP", r#"{"high":"not-a-budget"}"#),
        ]))
        .unwrap_err();
        assert!(matches!(invalid, LegError::Config(_)));
        assert!(invalid.to_string().contains("LEG_THINKING_MAP"));
        assert!(invalid.to_string().contains("high"));
    }

    #[test]
    fn retry_count_zero_is_valid_and_invalid_values_are_rejected() {
        let cfg = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "secret"),
            ("LEG_MAX_RETRIES", "0"),
            ("LEG_RETRY_BASE_DELAY_MS", "0"),
        ]))
        .expect("zero retries and delay should be valid");
        assert_eq!(cfg.max_retries, 0);
        assert_eq!(cfg.retry_base_delay, Duration::ZERO);

        for (var, value) in [
            ("LEG_MAX_RETRIES", "-1"),
            ("LEG_MAX_RETRIES", "many"),
            ("LEG_RETRY_BASE_DELAY_MS", "-1"),
            ("LEG_RETRY_BASE_DELAY_MS", "slow"),
        ] {
            let err = LegConfig::from_lookup(lookup_from(&[
                ("ANTHROPIC_API_KEY", "secret"),
                (var, value),
            ]))
            .unwrap_err();
            assert!(matches!(err, LegError::Config(_)), "{var}={value}");
        }
    }

    #[test]
    fn zero_or_non_integer_max_tool_rounds_are_rejected() {
        for raw in ["0", "abc"] {
            let err = LegConfig::from_lookup(lookup_from(&[
                ("ANTHROPIC_API_KEY", "secret"),
                ("LEG_MAX_TOOL_ROUNDS", raw),
            ]))
            .unwrap_err();
            assert!(matches!(err, LegError::Config(_)), "{raw}");
        }
    }

    #[test]
    fn blank_optional_vars_fall_back_to_defaults() {
        let cfg = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "secret"),
            ("LEG_MODEL", "  "),
            ("ANTHROPIC_BASE_URL", ""),
            ("LEG_BASH_TIMEOUT_SECS", "  "),
            ("LEG_MAX_TOOL_ROUNDS", "  "),
            ("LEG_MAX_RETRIES", "  "),
            ("LEG_RETRY_BASE_DELAY_MS", "  "),
            ("LEG_PRETOOL_HOOK", "  "),
        ]))
        .expect("config should load");
        assert_eq!(cfg.model, DEFAULT_MODEL);
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
        assert_eq!(cfg.bash_timeout_secs, DEFAULT_BASH_TIMEOUT_SECS);
        assert_eq!(cfg.max_tool_rounds, None);
        assert_eq!(cfg.max_retries, DEFAULT_MAX_RETRIES);
        assert_eq!(
            cfg.retry_base_delay,
            Duration::from_millis(DEFAULT_RETRY_BASE_DELAY_MS)
        );
        assert_eq!(cfg.pre_tool_hook, None);
    }

    #[test]
    fn parses_ordered_fallback_routes() {
        let routes = r#"[{"credential":"fallback-key","model":"fallback-model","context_window_tokens":120000},{"credential":"second-key","model":"second-model","context_window_tokens":80000}]"#;
        let config = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "primary-key"),
            ("LEG_FALLBACK_ROUTES", routes),
        ]))
        .expect("config");

        assert_eq!(config.fallback_routes.len(), 2);
        assert_eq!(config.fallback_routes[0].model, "fallback-model");
        assert_eq!(config.fallback_routes[0].context_window_tokens, 120_000);
        assert_eq!(config.fallback_routes[1].model, "second-model");
        assert!(matches!(
            &config.fallback_routes[0].credential,
            Credential::ApiKey(token) if token == "fallback-key"
        ));
    }

    #[test]
    fn a_route_keeps_the_primary_credential_form() {
        let routes = r#"[{"credential":"fallback-key","model":"fallback-model","context_window_tokens":120000}]"#;
        let config = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_AUTH_TOKEN", "primary-token"),
            ("LEG_FALLBACK_ROUTES", routes),
        ]))
        .expect("config");

        assert!(matches!(
            &config.fallback_routes[0].credential,
            Credential::OAuth(token) if token == "fallback-key"
        ));
    }

    #[test]
    fn no_fallback_routes_leaves_the_route_list_empty() {
        let config = LegConfig::from_lookup(lookup_from(&[("ANTHROPIC_API_KEY", "primary-key")]))
            .expect("config");
        assert!(config.fallback_routes.is_empty());
    }

    #[test]
    fn a_malformed_fallback_routes_value_names_the_variable() {
        let error = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "primary-key"),
            ("LEG_FALLBACK_ROUTES", "not json"),
        ]))
        .expect_err("rejects a malformed value");
        let message = error.to_string();
        assert!(message.contains("LEG_FALLBACK_ROUTES"), "{message}");
    }

    #[test]
    fn a_fallback_routes_value_that_is_not_an_array_is_rejected() {
        let error = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "primary-key"),
            (
                "LEG_FALLBACK_ROUTES",
                r#"{"credential":"k","model":"m","context_window_tokens":1}"#,
            ),
        ]))
        .expect_err("rejects a non-array value");
        assert!(error.to_string().contains("LEG_FALLBACK_ROUTES"));
    }

    #[test]
    fn a_missing_route_field_is_reported_with_its_index() {
        let error = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "primary-key"),
            (
                "LEG_FALLBACK_ROUTES",
                r#"[{"credential":"fallback-key","context_window_tokens":1000}]"#,
            ),
        ]))
        .expect_err("rejects a route without a model");
        let message = error.to_string();
        assert!(
            message.contains("LEG_FALLBACK_ROUTES[0].model"),
            "{message}"
        );
    }

    #[test]
    fn a_route_error_never_echoes_the_credential() {
        let error = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "primary-key"),
            (
                "LEG_FALLBACK_ROUTES",
                r#"[{"credential":"super-secret","model":"","context_window_tokens":1000}]"#,
            ),
        ]))
        .expect_err("rejects a route without a model");
        let message = error.to_string();
        assert!(
            message.contains("LEG_FALLBACK_ROUTES[0].model"),
            "{message}"
        );
        assert!(!message.contains("super-secret"), "{message}");
        assert!(!message.contains("primary-key"), "{message}");
    }

    #[test]
    fn a_zero_context_window_is_rejected() {
        let error = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "primary-key"),
            (
                "LEG_FALLBACK_ROUTES",
                r#"[{"credential":"fallback-key","model":"fallback-model","context_window_tokens":0}]"#,
            ),
        ]))
        .expect_err("rejects a zero window");
        let message = error.to_string();
        assert!(
            message.contains("LEG_FALLBACK_ROUTES[0].context_window_tokens"),
            "{message}"
        );
    }

    #[test]
    fn the_session_window_is_the_primary_route_window() {
        let routes = r#"[{"credential":"fallback-key","model":"fallback-model","context_window_tokens":120000}]"#;
        let config = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "primary-key"),
            ("LEG_CONTEXT_WINDOW_TOKENS", "200000"),
            ("LEG_FALLBACK_ROUTES", routes),
        ]))
        .expect("config");

        let budget = config.context_budget.expect("a context budget");
        assert_eq!(
            budget.window_tokens, 200_000,
            "the session budgets against the primary route's own window"
        );
    }

    #[test]
    fn every_route_derives_its_own_budget_from_its_own_window() {
        let routes = r#"[{"credential":"fallback-key","model":"fallback-model","context_window_tokens":120000}]"#;
        let config = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "primary-key"),
            ("LEG_CONTEXT_WINDOW_TOKENS", "200000"),
            ("LEG_FALLBACK_ROUTES", routes),
        ]))
        .expect("config");

        let policy = config.context_policy.expect("a context policy");
        let primary = route_context_budget(&policy, 200_000).expect("the primary's budget");
        let fallback =
            route_context_budget(&policy, config.fallback_routes[0].context_window_tokens)
                .expect("the fallback's budget");
        assert_eq!(primary.window_tokens, 200_000);
        assert_eq!(fallback.window_tokens, 120_000);
        assert_eq!(
            fallback.reserve_tokens, primary.reserve_tokens,
            "the reserve is shared policy"
        );
        assert!(
            fallback.input_tokens() < primary.input_tokens(),
            "the smaller route carries less: {} < {}",
            fallback.input_tokens(),
            primary.input_tokens()
        );
    }

    #[test]
    fn a_fallback_route_that_cannot_carry_the_policy_stays_loadable() {
        let routes = r#"[{"credential":"fallback-key","model":"fallback-model","context_window_tokens":1000}]"#;
        let config = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "primary-key"),
            ("LEG_CONTEXT_WINDOW_TOKENS", "200000"),
            ("LEG_CONTEXT_RESERVE_TOKENS", "32000"),
            ("LEG_FALLBACK_ROUTES", routes),
        ]))
        .expect("config");

        let policy = config.context_policy.expect("a context policy");
        assert!(
            route_context_budget(&policy, config.fallback_routes[0].context_window_tokens)
                .is_none(),
            "the small route has no budget: it is context-unfit, not a config error"
        );
        assert_eq!(
            config
                .context_budget
                .expect("a context budget")
                .window_tokens,
            200_000,
            "the primary route still budgets its own window"
        );
    }

    #[test]
    fn a_fallback_route_whose_keep_recent_does_not_fit_stays_loadable() {
        let routes = r#"[{"credential":"fallback-key","model":"fallback-model","context_window_tokens":120000}]"#;
        let config = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "primary-key"),
            ("LEG_CONTEXT_WINDOW_TOKENS", "200000"),
            ("LEG_CONTEXT_RESERVE_TOKENS", "32000"),
            ("LEG_CONTEXT_KEEP_RECENT_TOKENS", "100000"),
            ("LEG_FALLBACK_ROUTES", routes),
        ]))
        .expect("config");

        let policy = config.context_policy.expect("a context policy");
        assert!(
            route_context_budget(&policy, config.fallback_routes[0].context_window_tokens)
                .is_none(),
            "the route's keep-recent allowance does not fit its usable budget"
        );
    }

    #[test]
    fn a_route_without_thinking_inherits_the_primarys_resolved_level() {
        let routes = r#"[{"credential":"fallback-key","model":"claude-sonnet-4-6","context_window_tokens":120000}]"#;
        let config = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "primary-key"),
            ("LEG_MODEL", "claude-sonnet-4-6"),
            ("LEG_THINKING", "high"),
            ("LEG_FALLBACK_ROUTES", routes),
        ]))
        .expect("config");

        assert_eq!(
            config.fallback_routes[0].thinking.resolved_level(),
            config.thinking.resolved_level()
        );
    }

    #[test]
    fn a_route_with_thinking_resolves_it_against_the_route_model() {
        let routes = r#"[{"credential":"fallback-key","model":"claude-sonnet-4-6","context_window_tokens":120000,"thinking":"low"}]"#;
        let config = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "primary-key"),
            ("LEG_MODEL", "claude-sonnet-4-6"),
            ("LEG_THINKING", "high"),
            ("LEG_FALLBACK_ROUTES", routes),
        ]))
        .expect("config");

        assert_eq!(
            config.fallback_routes[0].thinking.resolved_level(),
            Some(crate::thinking::ThinkingLevel::Low)
        );
    }

    #[test]
    fn a_route_with_an_unusable_thinking_level_is_rejected() {
        let error = LegConfig::from_lookup(lookup_from(&[
            ("ANTHROPIC_API_KEY", "primary-key"),
            (
                "LEG_FALLBACK_ROUTES",
                r#"[{"credential":"fallback-key","model":"claude-sonnet-4-6","context_window_tokens":120000,"thinking":"loud"}]"#,
            ),
        ]))
        .expect_err("rejects an unusable thinking level");
        assert!(
            error
                .to_string()
                .contains("LEG_FALLBACK_ROUTES[0].thinking"),
            "{error}"
        );
    }
}
