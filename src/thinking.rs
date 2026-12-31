//! Provider-neutral reasoning configuration and model capability mapping.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::config::Provider;
use crate::error::{LegError, Result};
use crate::model::{ContentBlock, Message};

/// The minimum answer room retained when a provider shares its output ceiling
/// between thinking and the visible answer.
pub(crate) const MIN_ANSWER_TOKENS: u32 = 1024;

const ALLOWED_LEVELS: &str = "off, minimal, low, medium, high, xhigh, max";

/// Parses a thinking level, naming the configuration variable in the error.
///
/// `variable` is the name of the setting the value came from (`LEG_THINKING`,
/// or a `LEG_FALLBACK_ROUTES` route field), so a rejected value always points
/// at the knob that has to change.
pub(crate) fn parse_level(raw: &str, variable: &str) -> Result<ThinkingLevel> {
    let level = match raw {
        "off" => ThinkingLevel::Off,
        "minimal" => ThinkingLevel::Minimal,
        "low" => ThinkingLevel::Low,
        "medium" => ThinkingLevel::Medium,
        "high" => ThinkingLevel::High,
        "xhigh" => ThinkingLevel::XHigh,
        "max" => ThinkingLevel::Max,
        _ => {
            return Err(LegError::Config(format!(
                "{variable} must be one of {ALLOWED_LEVELS}, got {raw:?}"
            )));
        }
    };
    Ok(level)
}

/// The provider-neutral thinking levels accepted by `LEG_THINKING`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ThinkingLevel {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        parse_level(raw, "LEG_THINKING")
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    const fn budget(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::Minimal => 1024,
            Self::Low => 2048,
            Self::Medium => 8192,
            Self::High => 16384,
            Self::XHigh => 32768,
            Self::Max => 65536,
        }
    }
}

/// How a provider accepts a resolved level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThinkingEncoding {
    Effort,
    Budget,
}

/// Whether a known provider/model accepts image input. Unknown models are
/// intentionally represented by `None` from [`image_input_capability`] so a
/// compatible endpoint gets one normal chance to answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageInputCapability {
    Supported,
    Unsupported,
}

/// The resolved thinking request to add to a provider body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ThinkingRequest {
    Effort(String),
    Budget(u32),
}

/// Thinking settings resolved once while loading `LegConfig`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ThinkingConfig {
    requested: ThinkingLevel,
    encoding: Option<ThinkingEncoding>,
    supported: Vec<ThinkingLevel>,
    /// Explicit provider values from `LEG_THINKING_MAP`. `None` means that the
    /// corresponding level is deliberately unsupported.
    overrides: BTreeMap<ThinkingLevel, Option<String>>,
}

impl Default for ThinkingConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

impl ThinkingConfig {
    pub(crate) fn disabled() -> Self {
        Self {
            requested: ThinkingLevel::Off,
            encoding: None,
            supported: Vec::new(),
            overrides: BTreeMap::new(),
        }
    }

    pub(crate) fn resolve(
        provider: Provider,
        model: &str,
        raw_level: Option<String>,
        raw_map: Option<String>,
    ) -> Result<Self> {
        // Without a setting of the person, these models use their own default.
        let default_level = if raw_map.is_none()
            && provider == Provider::OpenAiResponses
            && model.starts_with(GPT_6_PREFIX)
        {
            "off"
        } else {
            "high"
        };
        let requested = ThinkingLevel::parse(raw_level.as_deref().unwrap_or(default_level))?;
        let overrides = parse_map(raw_map)?;
        Self::resolve_with(provider, model, requested, overrides)
    }

    /// Resolves a fallback route's thinking configuration.
    ///
    /// An explicit route level is resolved against the route's own model with
    /// the shared `LEG_THINKING_MAP`. An omitted route level inherits the
    /// primary route's *already resolved* request level — never a missing
    /// level, which would silently default the route to `high`.
    pub(crate) fn resolve_route(
        &self,
        provider: Provider,
        model: &str,
        explicit: Option<ThinkingLevel>,
    ) -> Result<Self> {
        let requested = match explicit {
            Some(level) => level,
            None => match self.resolved_level() {
                Some(level) => level,
                None => {
                    return Ok(Self {
                        requested: ThinkingLevel::Off,
                        encoding: None,
                        supported: Vec::new(),
                        overrides: self.overrides.clone(),
                    });
                }
            },
        };
        Self::resolve_with(provider, model, requested, self.overrides.clone())
    }

    /// The level this configuration actually requests, once the model's
    /// capability table has clamped it.
    ///
    /// `None` when no thinking is requested at all (thinking is off, or the
    /// model has no known thinking capability).
    pub(crate) fn resolved_level(&self) -> Option<ThinkingLevel> {
        self.encoding?;
        self.supported
            .iter()
            .rev()
            .copied()
            .find(|level| *level <= self.requested)
    }

    fn resolve_with(
        provider: Provider,
        model: &str,
        requested: ThinkingLevel,
        overrides: BTreeMap<ThinkingLevel, Option<String>>,
    ) -> Result<Self> {
        let capability = capability_for(provider, model);
        if capability.is_some_and(|capability| capability.encoding == ThinkingEncoding::Budget) {
            validate_budget_overrides(&overrides)?;
        }
        if !requested.is_enabled() {
            return Ok(Self {
                requested,
                encoding: None,
                supported: Vec::new(),
                overrides,
            });
        }

        let has_override_value = overrides.values().any(Option::is_some);
        let encoding = capability
            .map(|capability| capability.encoding)
            .or_else(|| has_override_value.then_some(ThinkingEncoding::Effort));

        let supported: Vec<ThinkingLevel> = if let Some(capability) = capability {
            capability
                .supported
                .iter()
                .copied()
                .filter(|level| !matches!(overrides.get(level), Some(None)))
                .collect()
        } else {
            overrides
                .iter()
                .filter_map(|(level, value)| {
                    level
                        .is_enabled()
                        .then_some(value.as_ref().map(|_| *level))
                        .flatten()
                })
                .collect()
        };

        if encoding.is_none() || supported.is_empty() {
            eprintln!("{}", unknown_model_warning(model));
        }

        Ok(Self {
            requested,
            encoding,
            supported,
            overrides,
        })
    }

    /// Resolves the request for a provider call with this output-token limit.
    pub(crate) fn request(&self, max_tokens: u32) -> Option<ThinkingRequest> {
        let level = self
            .supported
            .iter()
            .rev()
            .copied()
            .find(|level| *level <= self.requested)?;
        match self.encoding? {
            ThinkingEncoding::Effort => Some(ThinkingRequest::Effort(
                self.overrides
                    .get(&level)
                    .and_then(|value| value.clone())
                    .unwrap_or_else(|| level.as_str().to_string()),
            )),
            ThinkingEncoding::Budget => {
                let requested_budget = self
                    .overrides
                    .get(&level)
                    .and_then(|value| value.as_deref())
                    .and_then(|value| value.parse::<u32>().ok())
                    .unwrap_or_else(|| level.budget());
                let answer_room = max_tokens.saturating_sub(MIN_ANSWER_TOKENS);
                let budget = requested_budget.min(answer_room);
                (budget >= MIN_ANSWER_TOKENS).then_some(ThinkingRequest::Budget(budget))
            }
        }
    }

    #[cfg(test)]
    fn requested(&self) -> ThinkingLevel {
        self.requested
    }
}

#[derive(Debug)]
struct ModelCapability {
    provider: Provider,
    prefix: &'static str,
    encoding: ThinkingEncoding,
    supported: &'static [ThinkingLevel],
    image_input: ImageInputCapability,
    /// The model's own context window, in tokens, as its provider's model page
    /// gives it. `None` where the page gives none.
    context_window_tokens: Option<u64>,
}

const CLAUDE_EFFORT_LEVELS: &[ThinkingLevel] = &[
    ThinkingLevel::Low,
    ThinkingLevel::Medium,
    ThinkingLevel::High,
    ThinkingLevel::XHigh,
    ThinkingLevel::Max,
];
const CLAUDE_4_6_EFFORT_LEVELS: &[ThinkingLevel] = &[
    ThinkingLevel::Low,
    ThinkingLevel::Medium,
    ThinkingLevel::High,
    ThinkingLevel::Max,
];
const OPENAI_EFFORT_LEVELS: &[ThinkingLevel] = &[
    ThinkingLevel::Minimal,
    ThinkingLevel::Low,
    ThinkingLevel::Medium,
    ThinkingLevel::High,
];
/// The GPT-6 models refuse `none` and `minimal`.
const GPT_6_EFFORT_LEVELS: &[ThinkingLevel] = &[
    ThinkingLevel::Low,
    ThinkingLevel::Medium,
    ThinkingLevel::High,
];
const GPT_6_PREFIX: &str = "gpt-6";
const BUDGET_LEVELS: &[ThinkingLevel] = &[
    ThinkingLevel::Minimal,
    ThinkingLevel::Low,
    ThinkingLevel::Medium,
    ThinkingLevel::High,
];

/// Built-in model capability table. Prefixes accept dated model aliases and
/// provider-compatible suffixes without attempting to infer capabilities from
/// arbitrary unknown ids.
const MODEL_CAPABILITIES: &[ModelCapability] = &[
    // Anthropic models with adaptive/effort-style thinking.
    ModelCapability {
        provider: Provider::Anthropic,
        prefix: "claude-opus-5",
        encoding: ThinkingEncoding::Effort,
        supported: CLAUDE_EFFORT_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 1M tokens: https://platform.claude.com/docs/en/models/opus-5-6/overview
        context_window_tokens: Some(1_000_000),
    },
    ModelCapability {
        provider: Provider::Anthropic,
        prefix: "claude-sonnet-5",
        encoding: ThinkingEncoding::Effort,
        supported: CLAUDE_EFFORT_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 1M tokens: https://platform.claude.com/docs/en/models/sonnet-5-6/overview
        context_window_tokens: Some(1_000_000),
    },
    ModelCapability {
        provider: Provider::Anthropic,
        prefix: "claude-haiku-5",
        encoding: ThinkingEncoding::Effort,
        supported: CLAUDE_EFFORT_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 1M tokens: https://platform.claude.com/docs/en/models/haiku-5-5/overview
        context_window_tokens: Some(1_000_000),
    },
    ModelCapability {
        provider: Provider::Anthropic,
        prefix: "claude-opus-4-6",
        encoding: ThinkingEncoding::Effort,
        supported: CLAUDE_4_6_EFFORT_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 1M tokens: https://platform.claude.com/docs/en/models/opus-4-6/overview
        context_window_tokens: Some(1_000_000),
    },
    ModelCapability {
        provider: Provider::Anthropic,
        prefix: "claude-sonnet-4-6",
        encoding: ThinkingEncoding::Effort,
        supported: CLAUDE_4_6_EFFORT_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 1M tokens: https://platform.claude.com/docs/en/models/sonnet-4-6/overview
        context_window_tokens: Some(1_000_000),
    },
    // Older Claude models use the extended-thinking budget shape.
    ModelCapability {
        provider: Provider::Anthropic,
        prefix: "claude-3-7-sonnet",
        encoding: ThinkingEncoding::Budget,
        supported: BUDGET_LEVELS,
        image_input: ImageInputCapability::Supported,
        // the model page is gone and the models overview leaves it out: https://platform.claude.com/docs/en/models/sonnet-3-7/overview
        context_window_tokens: None,
    },
    ModelCapability {
        provider: Provider::Anthropic,
        prefix: "claude-opus-4-5",
        encoding: ThinkingEncoding::Budget,
        supported: BUDGET_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 200K tokens: https://platform.claude.com/docs/en/models/opus-4-5/overview
        context_window_tokens: Some(200_000),
    },
    ModelCapability {
        provider: Provider::Anthropic,
        prefix: "claude-sonnet-4-5",
        encoding: ThinkingEncoding::Budget,
        supported: BUDGET_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 200K tokens: https://platform.claude.com/docs/en/models/overview (the Sonnet 4.5 row)
        context_window_tokens: Some(200_000),
    },
    // Opus 4.7 and Opus 4.8 keep the Opus 4 thinking shape and carry
    // their own context window, so they need rows ahead of `claude-opus-4`.
    ModelCapability {
        provider: Provider::Anthropic,
        prefix: "claude-opus-4-7",
        encoding: ThinkingEncoding::Budget,
        supported: BUDGET_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 1M tokens: https://platform.claude.com/docs/en/models/opus-4-7/overview
        context_window_tokens: Some(1_000_000),
    },
    ModelCapability {
        provider: Provider::Anthropic,
        prefix: "claude-opus-4-8",
        encoding: ThinkingEncoding::Budget,
        supported: BUDGET_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 1M tokens: https://platform.claude.com/docs/en/models/opus-4-8/overview
        context_window_tokens: Some(1_000_000),
    },
    ModelCapability {
        provider: Provider::Anthropic,
        prefix: "claude-opus-4",
        encoding: ThinkingEncoding::Budget,
        supported: BUDGET_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 200K tokens: https://platform.claude.com/docs/en/models/overview (the Opus 4 and Opus 4.1 rows)
        context_window_tokens: Some(200_000),
    },
    ModelCapability {
        provider: Provider::Anthropic,
        prefix: "claude-sonnet-4",
        encoding: ThinkingEncoding::Budget,
        supported: BUDGET_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 200K tokens: https://platform.claude.com/docs/en/models/overview (the Sonnet 4 row)
        context_window_tokens: Some(200_000),
    },
    ModelCapability {
        provider: Provider::Anthropic,
        prefix: "claude-haiku-4",
        encoding: ThinkingEncoding::Budget,
        supported: BUDGET_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 200K tokens: https://platform.claude.com/docs/en/models/overview (the Haiku 4.5 row)
        context_window_tokens: Some(200_000),
    },
    // OpenAI reasoning models expose the effort string directly.
    // These reasoning variants are known text-only models. Keep their
    // entries ahead of the broader `o1`/`o3` prefixes below.
    ModelCapability {
        provider: Provider::OpenAiResponses,
        prefix: "o1-mini",
        encoding: ThinkingEncoding::Effort,
        supported: OPENAI_EFFORT_LEVELS,
        image_input: ImageInputCapability::Unsupported,
        // 128K tokens: https://developers.openai.com/api/docs/models/o1-mini
        context_window_tokens: Some(128_000),
    },
    ModelCapability {
        provider: Provider::OpenAiResponses,
        prefix: "o3-mini",
        encoding: ThinkingEncoding::Effort,
        supported: OPENAI_EFFORT_LEVELS,
        image_input: ImageInputCapability::Unsupported,
        // 200K tokens: https://developers.openai.com/api/docs/models/o3-mini
        context_window_tokens: Some(200_000),
    },
    ModelCapability {
        provider: Provider::OpenAiChatCompletions,
        prefix: "o1-mini",
        encoding: ThinkingEncoding::Effort,
        supported: OPENAI_EFFORT_LEVELS,
        image_input: ImageInputCapability::Unsupported,
        // 128K tokens: https://developers.openai.com/api/docs/models/o1-mini
        context_window_tokens: Some(128_000),
    },
    ModelCapability {
        provider: Provider::OpenAiChatCompletions,
        prefix: "o3-mini",
        encoding: ThinkingEncoding::Effort,
        supported: OPENAI_EFFORT_LEVELS,
        image_input: ImageInputCapability::Unsupported,
        // 200K tokens: https://developers.openai.com/api/docs/models/o3-mini
        context_window_tokens: Some(200_000),
    },
    ModelCapability {
        provider: Provider::OpenAiResponses,
        prefix: "o1",
        encoding: ThinkingEncoding::Effort,
        supported: OPENAI_EFFORT_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 200K tokens: https://developers.openai.com/api/docs/models/o1
        context_window_tokens: Some(200_000),
    },
    ModelCapability {
        provider: Provider::OpenAiResponses,
        prefix: "o3",
        encoding: ThinkingEncoding::Effort,
        supported: OPENAI_EFFORT_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 200K tokens: https://developers.openai.com/api/docs/models/o3
        context_window_tokens: Some(200_000),
    },
    ModelCapability {
        provider: Provider::OpenAiResponses,
        prefix: "o4",
        encoding: ThinkingEncoding::Effort,
        supported: OPENAI_EFFORT_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 200K tokens: https://developers.openai.com/api/docs/models/o4-mini
        context_window_tokens: Some(200_000),
    },
    ModelCapability {
        provider: Provider::OpenAiResponses,
        prefix: "gpt-5",
        encoding: ThinkingEncoding::Effort,
        supported: OPENAI_EFFORT_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 400K tokens: https://developers.openai.com/api/docs/models/gpt-5
        context_window_tokens: Some(400_000),
    },
    ModelCapability {
        provider: Provider::OpenAiResponses,
        prefix: GPT_6_PREFIX,
        encoding: ThinkingEncoding::Effort,
        supported: GPT_6_EFFORT_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 1,050,000 tokens: https://developers.openai.com/api/docs/models/gpt-6.2-sol
        context_window_tokens: Some(1_050_000),
    },
    ModelCapability {
        provider: Provider::OpenAiChatCompletions,
        prefix: "o1",
        encoding: ThinkingEncoding::Effort,
        supported: OPENAI_EFFORT_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 200K tokens: https://developers.openai.com/api/docs/models/o1
        context_window_tokens: Some(200_000),
    },
    ModelCapability {
        provider: Provider::OpenAiChatCompletions,
        prefix: "o3",
        encoding: ThinkingEncoding::Effort,
        supported: OPENAI_EFFORT_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 200K tokens: https://developers.openai.com/api/docs/models/o3
        context_window_tokens: Some(200_000),
    },
    ModelCapability {
        provider: Provider::OpenAiChatCompletions,
        prefix: "o4",
        encoding: ThinkingEncoding::Effort,
        supported: OPENAI_EFFORT_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 200K tokens: https://developers.openai.com/api/docs/models/o4-mini
        context_window_tokens: Some(200_000),
    },
    ModelCapability {
        provider: Provider::OpenAiChatCompletions,
        prefix: "gpt-5",
        encoding: ThinkingEncoding::Effort,
        supported: OPENAI_EFFORT_LEVELS,
        image_input: ImageInputCapability::Supported,
        // 400K tokens: https://developers.openai.com/api/docs/models/gpt-5
        context_window_tokens: Some(400_000),
    },
];

fn capability_for(provider: Provider, model: &str) -> Option<&'static ModelCapability> {
    let model = normalized_model(provider, model);

    MODEL_CAPABILITIES
        .iter()
        .find(|capability| capability.provider == provider && model.starts_with(capability.prefix))
}

fn normalized_model(provider: Provider, model: &str) -> &str {
    if provider == Provider::Anthropic {
        let model = model.strip_suffix("[1m]").unwrap_or(model);
        match model {
            "opus" => "claude-opus-5",
            "sonnet" => "claude-sonnet-5",
            "haiku" => "claude-haiku-5",
            model => model,
        }
    } else {
        model
    }
}

/// Returns the known image-input capability for a provider/model pair.
/// `None` means the model is unknown and should be tried once normally.
pub(crate) fn image_input_capability(
    provider: Provider,
    model: &str,
) -> Option<ImageInputCapability> {
    capability_for(provider, model).map(|capability| capability.image_input)
}

/// Returns the model's own context window, in tokens.
///
/// `None` means the model is unknown, or its provider page gives no window.
pub(crate) fn model_context_window(provider: Provider, model: &str) -> Option<u64> {
    capability_for(provider, model).and_then(|capability| capability.context_window_tokens)
}

/// Applies the image capability check to a provider conversation without
/// materializing a second copy of its ordered content blocks.
pub(crate) fn ensure_message_image_input_supported(
    provider: Provider,
    model: &str,
    messages: &[Message],
) -> Result<()> {
    if messages.iter().any(|message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. }))
    }) {
        return reject_known_unsupported_image_input(provider, model, true);
    }
    Ok(())
}

fn reject_known_unsupported_image_input(
    provider: Provider,
    model: &str,
    has_image: bool,
) -> Result<()> {
    if has_image
        && image_input_capability(provider, model) == Some(ImageInputCapability::Unsupported)
    {
        return Err(LegError::ImageInputUnsupported {
            provider: provider.as_str().to_string(),
            model: model.to_string(),
        });
    }
    Ok(())
}

fn validate_budget_overrides(overrides: &BTreeMap<ThinkingLevel, Option<String>>) -> Result<()> {
    for (level, value) in overrides {
        let Some(value) = value else {
            continue;
        };
        let budget = value.parse::<u32>().map_err(|_| {
            LegError::Config(format!(
                "LEG_THINKING_MAP value for {:?} must be a decimal budget of at least {MIN_ANSWER_TOKENS} for budget-style models",
                level.as_str()
            ))
        })?;
        if budget < MIN_ANSWER_TOKENS {
            return Err(LegError::Config(format!(
                "LEG_THINKING_MAP value for {:?} must be a decimal budget of at least {MIN_ANSWER_TOKENS} for budget-style models",
                level.as_str()
            )));
        }
    }
    Ok(())
}

fn parse_map(raw: Option<String>) -> Result<BTreeMap<ThinkingLevel, Option<String>>> {
    let Some(raw) = raw else {
        return Ok(BTreeMap::new());
    };
    let value: Value = serde_json::from_str(&raw).map_err(|error| {
        LegError::Config(format!("LEG_THINKING_MAP must be a JSON object: {error}"))
    })?;
    let object = value
        .as_object()
        .ok_or_else(|| LegError::Config("LEG_THINKING_MAP must be a JSON object".to_string()))?;
    let mut parsed = BTreeMap::new();
    for (key, value) in object {
        let level = ThinkingLevel::parse(key).map_err(|_| {
            LegError::Config(format!(
                "LEG_THINKING_MAP contains invalid level {key:?}; allowed levels are {ALLOWED_LEVELS}"
            ))
        })?;
        let mapped = match value {
            Value::Null => None,
            Value::String(value) => Some(value.clone()),
            _ => {
                return Err(LegError::Config(format!(
                    "LEG_THINKING_MAP value for {key:?} must be a string or null"
                )));
            }
        };
        parsed.insert(level, mapped);
    }
    Ok(parsed)
}

fn unknown_model_warning(model: &str) -> String {
    format!(
        "warning: model {model:?} has no known thinking capability; set LEG_THINKING_MAP to configure it"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_levels_and_rejects_unknown_values() {
        for level in ["off", "minimal", "low", "medium", "high", "xhigh", "max"] {
            assert!(ThinkingLevel::parse(level).is_ok(), "{level}");
        }
        let error = ThinkingLevel::parse("extreme").unwrap_err();
        assert!(error.to_string().contains(ALLOWED_LEVELS));
    }

    #[test]
    fn defaults_to_high_for_a_known_claude_model() {
        let config = ThinkingConfig::resolve(Provider::Anthropic, "claude-sonnet-4-6", None, None)
            .expect("thinking config");
        assert_eq!(config.requested(), ThinkingLevel::High);
        assert_eq!(
            config.request(32_000),
            Some(ThinkingRequest::Effort("high".to_string()))
        );
    }

    #[test]
    fn resolves_claude_code_aliases_and_one_million_suffix() {
        for (model, expected_prefix) in [
            ("opus", "claude-opus-5"),
            ("opus[1m]", "claude-opus-5"),
            ("sonnet", "claude-sonnet-5"),
            ("sonnet[1m]", "claude-sonnet-5"),
            ("haiku", "claude-haiku-5"),
            ("haiku[1m]", "claude-haiku-5"),
            // Keep coverage for full ids, which already prefix-match before
            // the suffix is stripped.
            ("claude-opus-5-5[1m]", "claude-opus-5"),
        ] {
            assert_eq!(
                capability_for(Provider::Anthropic, model).map(|capability| capability.prefix),
                Some(expected_prefix),
                "model: {model}"
            );
        }

        assert!(capability_for(Provider::Anthropic, "opus-foo").is_none());
        assert!(capability_for(Provider::OpenAiResponses, "opus").is_none());
    }

    #[test]
    fn xhigh_clamps_to_high_for_claude_4_6_models() {
        for model in ["claude-opus-4-6", "claude-sonnet-4-6"] {
            let config = ThinkingConfig::resolve(
                Provider::Anthropic,
                model,
                Some("xhigh".to_string()),
                None,
            )
            .expect("thinking config");
            assert_eq!(
                config.request(32_000),
                Some(ThinkingRequest::Effort("high".to_string())),
                "model: {model}"
            );
        }
    }

    #[test]
    fn clamps_max_to_high_for_openai_effort_models() {
        let config = ThinkingConfig::resolve(
            Provider::OpenAiResponses,
            "o3-mini",
            Some("max".to_string()),
            None,
        )
        .expect("thinking config");
        assert_eq!(
            config.request(32_000),
            Some(ThinkingRequest::Effort("high".to_string()))
        );
    }

    #[test]
    fn gpt_6_sends_an_effort_only_when_the_person_sets_one() {
        for (level, map, effort) in [
            (None, None, None),
            (Some("off"), None, None),
            (Some("minimal"), None, None),
            (Some("low"), None, Some("low")),
            (Some("high"), None, Some("high")),
            (Some("max"), None, Some("high")),
            (None, Some(r#"{"high":"xhigh"}"#), Some("xhigh")),
        ] {
            let config = ThinkingConfig::resolve(
                Provider::OpenAiResponses,
                "gpt-6.2-sol",
                level.map(str::to_string),
                map.map(str::to_string),
            )
            .expect("thinking config");
            assert_eq!(
                config.request(32_000),
                effort.map(|effort| ThinkingRequest::Effort(effort.to_string())),
                "{level:?} {map:?}"
            );
        }
    }

    #[test]
    fn clamps_budget_to_answer_room() {
        let config = ThinkingConfig::resolve(
            Provider::Anthropic,
            "claude-3-7-sonnet-20250219",
            Some("high".to_string()),
            None,
        )
        .expect("thinking config");
        assert_eq!(config.request(4096), Some(ThinkingRequest::Budget(3072)));
    }

    #[test]
    fn unsupported_legacy_claude_model_does_not_enable_thinking() {
        let config = ThinkingConfig::resolve(
            Provider::Anthropic,
            "claude-3-5-sonnet-20241022",
            Some("high".to_string()),
            None,
        )
        .expect("thinking config");
        assert_eq!(config.request(32_000), None);
    }

    #[test]
    fn override_maps_unknown_model_to_effort_value() {
        let config = ThinkingConfig::resolve(
            Provider::OpenAiResponses,
            "vendor-reasoning-model",
            Some("high".to_string()),
            Some(r#"{"high":"medium"}"#.to_string()),
        )
        .expect("thinking config");
        assert_eq!(
            config.request(32_000),
            Some(ThinkingRequest::Effort("medium".to_string()))
        );
    }

    #[test]
    fn unknown_warning_names_model_and_override_variable_once() {
        let warning = unknown_model_warning("vendor-unknown");
        assert!(warning.contains("vendor-unknown"));
        assert!(warning.contains("LEG_THINKING_MAP"));
        assert_eq!(warning.matches("warning:").count(), 1);
    }

    #[test]
    fn parses_null_map_values_as_unsupported() {
        let config = ThinkingConfig::resolve(
            Provider::OpenAiResponses,
            "o3-mini",
            Some("high".to_string()),
            Some(r#"{"high":null,"medium":"medium"}"#.to_string()),
        )
        .expect("thinking config");
        assert_eq!(
            config.request(32_000),
            Some(ThinkingRequest::Effort("medium".to_string()))
        );
    }

    #[test]
    fn model_context_windows_come_from_the_provider_pages() {
        for (provider, model, window) in [
            (Provider::Anthropic, "claude-opus-5-6", Some(1_000_000)),
            (Provider::Anthropic, "claude-sonnet-5-6", Some(1_000_000)),
            (Provider::Anthropic, "claude-haiku-5-5", Some(1_000_000)),
            (Provider::Anthropic, "claude-opus-4-6", Some(1_000_000)),
            (Provider::Anthropic, "claude-sonnet-4-6", Some(1_000_000)),
            (Provider::Anthropic, "claude-opus-4-7", Some(1_000_000)),
            (Provider::Anthropic, "claude-opus-4-8", Some(1_000_000)),
            (Provider::Anthropic, "claude-opus-4", Some(200_000)),
            (Provider::Anthropic, "claude-opus-4-5", Some(200_000)),
            (Provider::Anthropic, "claude-sonnet-4-5", Some(200_000)),
            (Provider::Anthropic, "claude-3-7-sonnet", None),
            (Provider::Anthropic, "vendor-unknown-model", None),
            (Provider::OpenAiResponses, "gpt-5", Some(400_000)),
            (Provider::OpenAiResponses, "gpt-6.2-sol", Some(1_050_000)),
            (Provider::OpenAiResponses, "o1-mini", Some(128_000)),
            (Provider::OpenAiResponses, "o3", Some(200_000)),
            (Provider::OpenAiChatCompletions, "o3-mini", Some(200_000)),
        ] {
            assert_eq!(model_context_window(provider, model), window, "{model}");
        }
    }

    #[test]
    fn known_text_only_reasoning_models_reject_images_but_unknown_models_remain_open() {
        assert_eq!(
            image_input_capability(Provider::OpenAiResponses, "o3-mini"),
            Some(ImageInputCapability::Unsupported)
        );
        assert_eq!(
            image_input_capability(Provider::OpenAiResponses, "gpt-6.2-sol"),
            Some(ImageInputCapability::Supported)
        );
        assert_eq!(
            image_input_capability(Provider::OpenAiResponses, "vendor-vision-model"),
            None
        );
        let content = [ContentBlock::Image {
            source: crate::model::ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: "a".to_string(),
            },
        }];
        let error = ensure_message_image_input_supported(
            Provider::OpenAiResponses,
            "o3-mini",
            &[Message::new(crate::model::Role::User, content.to_vec())],
        )
        .unwrap_err();
        assert_eq!(error.kind(), "image_input_unsupported");
        assert!(
            ensure_message_image_input_supported(
                Provider::OpenAiResponses,
                "vendor-vision-model",
                &[Message::new(crate::model::Role::User, content.to_vec())]
            )
            .is_ok()
        );
    }
}
