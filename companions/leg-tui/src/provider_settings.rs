//! The provider settings a person enters on screen.
//!
//! The screen asks for the provider, the base URL, the model and the API key,
//! and keeps them in the per-user `provider.json`, which is the file leg reads
//! when the environment names no provider settings of its own.
//!
//! The key is never drawn, never logged and never stored anywhere but that
//! file. Its `Debug` prints `[REDACTED]`.

use std::fmt;
use std::path::{Path, PathBuf};

use leg_user_config::{
    PROVIDERS, ProviderSettings, environment_decides, provider_file_path, read_provider_file,
    write_provider_file,
};

/// The notice shown when no per-user folder resolves, and so nothing can be
/// saved.
pub const NO_CONFIG_FOLDER: &str =
    "No per-user configuration folder: set XDG_CONFIG_HOME, APPDATA or HOME.";

/// The protocol a provider speaks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProviderChoice {
    Anthropic,
    OpenAiChatCompletions,
    OpenAiResponses,
}

impl ProviderChoice {
    /// Every choice, in the order the screen lists them.
    pub const ALL: [ProviderChoice; 3] = [
        ProviderChoice::Anthropic,
        ProviderChoice::OpenAiResponses,
        ProviderChoice::OpenAiChatCompletions,
    ];

    /// The value the provider file holds.
    pub fn id(self) -> &'static str {
        match self {
            ProviderChoice::Anthropic => PROVIDERS[0],
            ProviderChoice::OpenAiChatCompletions => PROVIDERS[1],
            ProviderChoice::OpenAiResponses => PROVIDERS[2],
        }
    }

    /// The name the screen shows.
    pub fn label(self) -> &'static str {
        match self {
            ProviderChoice::Anthropic => "Anthropic",
            ProviderChoice::OpenAiChatCompletions => "Another server",
            ProviderChoice::OpenAiResponses => "OpenAI",
        }
    }

    /// The base URL the provider uses when the screen leaves it blank.
    pub fn default_base_url(self) -> &'static str {
        match self {
            ProviderChoice::Anthropic => "https://api.anthropic.com",
            ProviderChoice::OpenAiChatCompletions | ProviderChoice::OpenAiResponses => {
                "https://api.openai.com/v1"
            }
        }
    }

    /// The choice of a provider file value.
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "anthropic" => Some(ProviderChoice::Anthropic),
            "openai-chat-completions" => Some(ProviderChoice::OpenAiChatCompletions),
            "openai-responses" => Some(ProviderChoice::OpenAiResponses),
            _ => None,
        }
    }
}

/// The row the person is typing in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProviderField {
    Provider,
    BaseUrl,
    Model,
    ApiKey,
}

impl ProviderField {
    /// Every field, in the order the screen lists them.
    pub const ALL: [ProviderField; 4] = [
        ProviderField::Provider,
        ProviderField::BaseUrl,
        ProviderField::Model,
        ProviderField::ApiKey,
    ];

    /// The next field, wrapping at the end.
    pub fn next(self) -> Self {
        let index = ProviderField::ALL
            .iter()
            .position(|field| *field == self)
            .unwrap_or(0);
        ProviderField::ALL[(index + 1) % ProviderField::ALL.len()]
    }

    /// The field before this one, wrapping at the start.
    pub fn previous(self) -> Self {
        let index = ProviderField::ALL
            .iter()
            .position(|field| *field == self)
            .unwrap_or(0);
        ProviderField::ALL[(index + ProviderField::ALL.len() - 1) % ProviderField::ALL.len()]
    }
}

/// The values on the screen.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderDraft {
    pub provider: ProviderChoice,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
}

impl Default for ProviderDraft {
    fn default() -> Self {
        Self {
            provider: ProviderChoice::Anthropic,
            base_url: String::new(),
            model: String::new(),
            api_key: String::new(),
        }
    }
}

impl fmt::Debug for ProviderDraft {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderDraft")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &"[REDACTED]")
            .finish()
    }
}

impl ProviderDraft {
    /// The draft of the saved settings; the key is never part of it.
    pub fn from_saved(settings: &ProviderSettings) -> Self {
        Self {
            provider: ProviderChoice::from_id(&settings.provider)
                .unwrap_or(ProviderChoice::Anthropic),
            base_url: settings.base_url.clone().unwrap_or_default(),
            model: settings.model.clone().unwrap_or_default(),
            api_key: String::new(),
        }
    }

    /// The text of the field the person is in.
    pub fn field(&self, field: ProviderField) -> &str {
        match field {
            ProviderField::Provider => self.provider.label(),
            ProviderField::BaseUrl => &self.base_url,
            ProviderField::Model => &self.model,
            ProviderField::ApiKey => &self.api_key,
        }
    }

    /// Adds a character to the field the person is in.
    pub fn push(&mut self, field: ProviderField, character: char) {
        match field {
            ProviderField::Provider => {}
            ProviderField::BaseUrl => self.base_url.push(character),
            ProviderField::Model => self.model.push(character),
            ProviderField::ApiKey => self.api_key.push(character),
        }
    }

    /// Removes the last character of the field the person is in.
    pub fn pop(&mut self, field: ProviderField) {
        match field {
            ProviderField::Provider => {}
            ProviderField::BaseUrl => {
                self.base_url.pop();
            }
            ProviderField::Model => {
                self.model.pop();
            }
            ProviderField::ApiKey => {
                self.api_key.pop();
            }
        }
    }

    /// Clears the field the person is in.
    pub fn clear(&mut self, field: ProviderField) {
        match field {
            ProviderField::Provider => {}
            ProviderField::BaseUrl => self.base_url.clear(),
            ProviderField::Model => self.model.clear(),
            ProviderField::ApiKey => self.api_key.clear(),
        }
    }

    /// The key as dots, one per character, and never the key itself.
    pub fn masked_key(&self) -> String {
        "•".repeat(self.api_key.chars().count())
    }

    /// The next provider in the list, wrapping at the end.
    pub fn next_provider(&mut self) {
        let index = ProviderChoice::ALL
            .iter()
            .position(|choice| *choice == self.provider)
            .unwrap_or(0);
        self.provider = ProviderChoice::ALL[(index + 1) % ProviderChoice::ALL.len()];
    }

    /// The previous provider in the list, wrapping at the start.
    pub fn previous_provider(&mut self) {
        let index = ProviderChoice::ALL
            .iter()
            .position(|choice| *choice == self.provider)
            .unwrap_or(0);
        self.provider = ProviderChoice::ALL
            [(index + ProviderChoice::ALL.len() - 1) % ProviderChoice::ALL.len()];
    }
}

/// What the provider settings on this machine are.
#[derive(Clone, Debug)]
pub struct ProviderState {
    /// The environment decides alone, so the file is not read.
    pub environment_decides: bool,
    /// The path of the per-user file; `None` when no folder resolves.
    pub path: Option<PathBuf>,
    /// The saved settings, or the error that kept them from being read.
    pub saved: Result<Option<ProviderSettings>, String>,
}

impl ProviderState {
    /// The state of this machine.
    pub fn current() -> Self {
        Self::with(|name| std::env::var(name).ok())
    }

    /// The state seen through a lookup, so that a test needs no environment.
    pub fn with(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let path = provider_file_path(&lookup);
        let saved = match &path {
            Some(path) => read_provider_file(path),
            None => Ok(None),
        };
        Self {
            environment_decides: environment_decides(&lookup),
            path,
            saved,
        }
    }

    /// Reads the file again, so that a change made while the program runs is
    /// seen.
    pub fn refresh(&mut self) {
        if let Some(path) = self.path.as_ref() {
            self.saved = read_provider_file(path);
        }
    }

    /// The saved settings, when the file holds readable ones.
    pub fn saved_settings(&self) -> Option<&ProviderSettings> {
        match &self.saved {
            Ok(Some(settings)) => Some(settings),
            _ => None,
        }
    }

    /// The error that kept the file from being read.
    pub fn read_error(&self) -> Option<&str> {
        match &self.saved {
            Err(error) => Some(error.as_str()),
            Ok(_) => None,
        }
    }

    /// Whether the setup screen must show before the first turn.
    ///
    /// It shows when nothing else supplies a credential and the file can hold
    /// one. It does not show when the environment decides alone, because the
    /// file would be ignored, nor when no per-user folder resolves, because
    /// nothing could be saved.
    pub fn needs_setup(&self) -> bool {
        if self.path.is_none() || self.environment_decides {
            return false;
        }
        match self.saved_settings() {
            Some(settings) => settings.api_key.trim().is_empty(),
            None => true,
        }
    }
}

/// Whether the text is an absolute HTTP(S) URL with a host.
///
/// leg-tui has no URL parser, and a scheme on its own is not enough: the
/// authority must name a host.
pub fn is_absolute_http_url(text: &str) -> bool {
    let text = text.trim();
    let Some(rest) = strip_http_scheme(text) else {
        return false;
    };
    // No whitespace or control character belongs anywhere after the scheme.
    if rest.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return false;
    }
    // A bracketed IPv6 host is one unit.
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some(end) = after_bracket.find(']') else {
            return false;
        };
        if after_bracket[..end].is_empty() {
            return false;
        }
        let tail = &after_bracket[end + 1..];
        return tail.is_empty() || tail.starts_with(':');
    }
    let host = match authority.find(':') {
        Some(index) => &authority[..index],
        None => authority,
    };
    !host.is_empty()
}

fn strip_http_scheme(text: &str) -> Option<&str> {
    let (scheme, rest) = text.split_once("://")?;
    if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        Some(rest)
    } else {
        None
    }
}

/// Saves the draft in the per-user provider file.
///
/// The window of the saved file is kept while the provider, the base URL and
/// the model are unchanged, and dropped when one of them changes, because it
/// described the old model.
pub fn save(
    draft: &ProviderDraft,
    saved: Option<&ProviderSettings>,
    path: Option<&Path>,
) -> Result<(PathBuf, ProviderSettings), String> {
    let api_key = draft.api_key.trim();
    if api_key.is_empty() {
        return Err("Enter the API key.".to_string());
    }
    if api_key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("The key holds a space; paste it again.".to_string());
    }
    let base_url = draft.base_url.trim();
    if !base_url.is_empty() && !is_absolute_http_url(base_url) {
        return Err("The base URL must be an absolute http(s) URL.".to_string());
    }
    let model = draft.model.trim();
    if model.is_empty() && draft.provider == ProviderChoice::OpenAiChatCompletions {
        return Err("Another server needs a model; enter its name.".to_string());
    }
    let Some(path) = path else {
        return Err(NO_CONFIG_FOLDER.to_string());
    };
    let unchanged = saved.is_some_and(|saved| {
        saved.provider == draft.provider.id()
            && saved.base_url.as_deref().unwrap_or_default() == base_url
            && saved.model.as_deref().unwrap_or_default() == model
    });
    let settings = ProviderSettings {
        provider: draft.provider.id().to_string(),
        api_key: api_key.to_string(),
        base_url: (!base_url.is_empty()).then(|| base_url.to_string()),
        model: (!model.is_empty()).then(|| model.to_string()),
        context_window_tokens: unchanged
            .then(|| saved.and_then(|saved| saved.context_window_tokens))
            .flatten(),
    };
    write_provider_file(path, &settings)?;
    Ok((path.to_path_buf(), settings))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn a_url_needs_a_scheme_and_a_host() {
        for accepted in [
            "http://127.0.0.1:8080",
            "https://api.anthropic.com",
            "https://api.openai.com/v1",
            "http://[::1]:8080",
            "HTTPS://proxy.example",
        ] {
            assert!(
                is_absolute_http_url(accepted),
                "{accepted} should be accepted"
            );
        }
    }

    #[test]
    fn a_url_without_a_host_is_refused() {
        for refused in [
            "http://",
            "https://",
            "https:///v1",
            "http://:8080",
            "http://?x",
            "http://#x",
            "http://ho st",
            "http://h/a b",
            "ftp://host",
            "example.com",
            "http://[",
            "http://[]:8080",
        ] {
            assert!(
                !is_absolute_http_url(refused),
                "{refused} should be refused"
            );
        }
    }

    #[test]
    fn the_key_is_never_in_the_debug_text() {
        let draft = ProviderDraft {
            api_key: "sk-secret-sentinel".to_string(),
            ..ProviderDraft::default()
        };
        let text = format!("{draft:?}");
        assert!(!text.contains("sk-secret-sentinel"), "{text}");
        assert!(text.contains("[REDACTED]"), "{text}");
    }

    #[test]
    fn the_masked_key_is_one_dot_per_character() {
        let draft = ProviderDraft {
            api_key: "abcde".to_string(),
            ..ProviderDraft::default()
        };
        assert_eq!(draft.masked_key(), "•••••");
    }

    #[test]
    fn an_empty_key_is_refused_and_nothing_is_saved() {
        let path = std::env::temp_dir().join("leg-provider-settings-empty-key");
        let draft = ProviderDraft::default();
        let error = save(&draft, None, Some(&path)).expect_err("an empty key is refused");
        assert!(error.contains("API key"), "{error}");
        assert!(!path.exists());
    }

    #[test]
    fn a_key_with_a_space_inside_is_refused() {
        let path = std::env::temp_dir().join("leg-provider-settings-spaced-key");
        let draft = ProviderDraft {
            api_key: " sk with space ".to_string(),
            ..ProviderDraft::default()
        };
        let error = save(&draft, None, Some(&path)).expect_err("a spaced key is refused");
        assert!(error.contains("space"), "{error}");
        assert!(!path.exists());
    }

    #[test]
    fn every_choice_keeps_its_provider_file_value() {
        assert_eq!(
            ProviderChoice::ALL.map(|choice| (choice.label(), choice.id())),
            [
                ("Anthropic", "anthropic"),
                ("OpenAI", "openai-responses"),
                ("Another server", "openai-chat-completions"),
            ]
        );
        for choice in ProviderChoice::ALL {
            assert_eq!(ProviderChoice::from_id(choice.id()), Some(choice));
        }
    }

    #[test]
    fn a_base_url_that_is_not_absolute_is_refused() {
        let path = std::env::temp_dir().join("leg-provider-settings-bad-url");
        let draft = ProviderDraft {
            api_key: "sk-sentinel".to_string(),
            base_url: "https:///v1".to_string(),
            ..ProviderDraft::default()
        };
        let error = save(&draft, None, Some(&path)).expect_err("a bad base URL is refused");
        assert!(error.contains("base URL"), "{error}");
        assert!(!path.exists());
    }

    #[test]
    fn the_window_of_the_file_is_kept_while_the_model_is_unchanged() {
        let folder = std::env::temp_dir().join(format!(
            "leg-provider-settings-window-{}",
            std::process::id()
        ));
        let path = folder.join("provider.json");
        let saved = ProviderSettings {
            provider: "anthropic".to_string(),
            api_key: "sk-old".to_string(),
            base_url: Some("https://proxy.example".to_string()),
            model: Some("some-model".to_string()),
            context_window_tokens: Some(200_000),
        };
        let draft = ProviderDraft {
            provider: ProviderChoice::Anthropic,
            base_url: "https://proxy.example".to_string(),
            model: "some-model".to_string(),
            api_key: "sk-new".to_string(),
        };
        let (_, settings) = save(&draft, Some(&saved), Some(&path)).expect("the draft is saved");
        assert_eq!(settings.context_window_tokens, Some(200_000));
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn the_window_of_the_file_is_dropped_when_the_model_changes() {
        let folder = std::env::temp_dir().join(format!(
            "leg-provider-settings-window-dropped-{}",
            std::process::id()
        ));
        let path = folder.join("provider.json");
        let saved = ProviderSettings {
            provider: "anthropic".to_string(),
            api_key: "sk-old".to_string(),
            base_url: None,
            model: Some("some-model".to_string()),
            context_window_tokens: Some(200_000),
        };
        let draft = ProviderDraft {
            provider: ProviderChoice::Anthropic,
            base_url: String::new(),
            model: "another-model".to_string(),
            api_key: "sk-new".to_string(),
        };
        let (_, settings) = save(&draft, Some(&saved), Some(&path)).expect("the draft is saved");
        assert_eq!(settings.context_window_tokens, None);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn the_setup_screen_shows_only_without_a_credential() {
        let folder = std::env::temp_dir().join(format!(
            "leg-provider-settings-state-{}",
            std::process::id()
        ));
        let config = folder.join("config");
        std::fs::create_dir_all(&config).unwrap();
        let lookup = |name: &str| match name {
            "XDG_CONFIG_HOME" | "APPDATA" => Some(config.display().to_string()),
            _ => None,
        };
        let state = ProviderState::with(lookup);
        assert!(state.needs_setup());
        let draft = ProviderDraft {
            api_key: " sk-sentinel ".to_string(),
            ..ProviderDraft::default()
        };
        let (_, settings) = save(&draft, None, state.path.as_deref()).expect("the draft is saved");
        let saved_state = ProviderState {
            environment_decides: false,
            path: state.path.clone(),
            saved: Ok(Some(settings)),
        };
        assert!(!saved_state.needs_setup());
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_credential_in_the_environment_keeps_the_screen_away() {
        let folder = std::env::temp_dir().join(format!(
            "leg-provider-settings-environment-{}",
            std::process::id()
        ));
        let config = folder.join("config");
        std::fs::create_dir_all(&config).unwrap();
        let lookup = |name: &str| match name {
            "XDG_CONFIG_HOME" | "APPDATA" => Some(config.display().to_string()),
            "ANTHROPIC_API_KEY" => Some("sk-present".to_string()),
            _ => None,
        };
        let state = ProviderState::with(lookup);
        assert!(state.environment_decides);
        assert!(!state.needs_setup());
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn no_per_user_folder_leaves_the_screen_away() {
        let state = ProviderState::with(|_| None);
        assert!(state.path.is_none());
        assert!(!state.needs_setup());
    }

    #[test]
    fn the_draft_of_the_saved_settings_holds_no_key() {
        let saved = ProviderSettings {
            provider: "openai-responses".to_string(),
            api_key: "sk-old".to_string(),
            base_url: Some("https://proxy.example/v1".to_string()),
            model: Some("some-model".to_string()),
            context_window_tokens: None,
        };
        let draft = ProviderDraft::from_saved(&saved);
        assert_eq!(draft.provider, ProviderChoice::OpenAiResponses);
        assert_eq!(draft.base_url, "https://proxy.example/v1");
        assert_eq!(draft.model, "some-model");
        assert!(draft.api_key.is_empty());
    }

    #[test]
    fn a_provider_in_the_environment_decides_alone() {
        let state = ProviderState::with(lookup_from(&[("LEG_PROVIDER", "anthropic")]));
        assert!(state.environment_decides);
    }

    #[test]
    fn a_refreshed_state_sees_a_file_written_after_it_was_read() {
        let folder = std::env::temp_dir().join(format!(
            "leg-provider-settings-refresh-{}",
            std::process::id()
        ));
        let config = folder.join("config");
        std::fs::create_dir_all(&config).unwrap();
        let lookup = |name: &str| match name {
            "XDG_CONFIG_HOME" | "APPDATA" => Some(config.display().to_string()),
            _ => None,
        };
        let mut state = ProviderState::with(lookup);
        assert!(state.saved_settings().is_none());
        let path = state.path.clone().expect("the file has a path");
        write_provider_file(
            &path,
            &ProviderSettings {
                provider: "anthropic".to_string(),
                api_key: "sk-sentinel".to_string(),
                base_url: None,
                model: Some("edited-model".to_string()),
                context_window_tokens: None,
            },
        )
        .expect("the file is written");
        state.refresh();
        assert_eq!(
            state
                .saved_settings()
                .and_then(|settings| settings.model.clone()),
            Some("edited-model".to_string())
        );
        let _ = std::fs::remove_dir_all(&folder);
    }
}
