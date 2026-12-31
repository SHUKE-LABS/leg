//! Per-user configuration files shared by leg and its companion hosts.
//!
//! The crate owns the per-user folder rule and `provider.json`, which holds
//! the provider settings a person saved instead of exporting them. It also
//! owns the rule that says when the environment decides alone, so that leg
//! and its hosts read the file the same way. Error texts name the file and
//! the fix, and never quote a value from the file: any of them could be the
//! API key.

use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value};

/// The values `provider` accepts, which are those of `LEG_PROVIDER`.
pub const PROVIDERS: [&str; 3] = ["anthropic", "openai-chat-completions", "openai-responses"];

/// The model leg asks Anthropic for when nothing names one.
pub const DEFAULT_MODEL: &str = "claude-sonnet-5-6";

/// The model leg asks for over the OpenAI Responses protocol when nothing
/// names one.
///
/// Chat Completions has no default: OpenAI limits tools there for its current
/// models, and the other servers that speak it have model names of their own.
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-6.2-sol";

/// The model of a provider in [`PROVIDERS`] when nothing names one.
pub fn default_model(provider: &str) -> Option<&'static str> {
    match provider {
        "anthropic" => Some(DEFAULT_MODEL),
        "openai-responses" => Some(DEFAULT_OPENAI_MODEL),
        _ => None,
    }
}

/// The variables that hold a credential, which are those leg reads and that a
/// tool child must never inherit.
pub const CREDENTIAL_ENV_VARS: [&str; 5] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "OPENAI_API_KEY",
    // `LEG_FALLBACK_ROUTES` carries route credentials, so a tool child must
    // never inherit it.
    "LEG_FALLBACK_ROUTES",
];

/// The variables that hold a credential, in the order leg reads them.
pub fn credential_env_vars() -> impl Iterator<Item = &'static str> {
    CREDENTIAL_ENV_VARS.iter().copied()
}

/// Whether the environment alone decides the provider settings, so that
/// `provider.json` is not read at all.
///
/// The environment decides when it holds a credential, a provider or a URL. A
/// blank credential variable is still set, and leg reports it as such; a blank
/// `LEG_FALLBACK_ROUTES` carries no credential and counts as unset.
pub fn environment_decides(lookup: impl Fn(&str) -> Option<String>) -> bool {
    let credential_is_set = credential_env_vars().any(|name| {
        let value = lookup(name);
        if name == "LEG_FALLBACK_ROUTES" {
            non_empty(value).is_some()
        } else {
            value.is_some()
        }
    });
    if credential_is_set {
        return true;
    }
    [
        "LEG_PROVIDER",
        "ANTHROPIC_BASE_URL",
        "OPENAI_BASE_URL",
        "OPENAI_RESPONSES_URL",
    ]
    .into_iter()
    .any(|name| non_empty(lookup(name)).is_some())
}

const FIELDS: [&str; 5] = [
    "provider",
    "api_key",
    "base_url",
    "model",
    "context_window_tokens",
];

static TEMPORARY_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The provider settings `provider.json` holds.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderSettings {
    /// One of [`PROVIDERS`].
    pub provider: String,
    /// The API key of that provider.
    pub api_key: String,
    /// The base URL; `None` means the provider's default.
    pub base_url: Option<String>,
    /// The model id; `None` means the provider's default.
    pub model: Option<String>,
    /// The model's context window, in tokens.
    pub context_window_tokens: Option<u64>,
}

impl fmt::Debug for ProviderSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderSettings")
            .field("provider", &self.provider)
            .field("api_key", &"[REDACTED]")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("context_window_tokens", &self.context_window_tokens)
            .finish()
    }
}

/// The folder of leg's per-user configuration files: `%APPDATA%\leg` on
/// Windows, elsewhere `$XDG_CONFIG_HOME/leg` or `$HOME/.config/leg`.
///
/// `None` means that the variables it needs are unset or blank.
pub fn user_config_dir(lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let folder = |name: &str| {
        lookup(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    #[cfg(windows)]
    let root = folder("APPDATA");
    #[cfg(not(windows))]
    let root =
        folder("XDG_CONFIG_HOME").or_else(|| folder("HOME").map(|home| home.join(".config")));
    root.map(|root| root.join("leg"))
}

/// The path of the per-user `provider.json`.
pub fn provider_file_path(lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    user_config_dir(lookup).map(|folder| folder.join("provider.json"))
}

/// Treats a present-but-blank value as absent, so a defaulted variable that is
/// exported empty still falls back to its default.
fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

/// Reads the provider settings at `path`; `None` means that there is no file.
///
/// On Unix a file that anyone but its owner can access is refused.
pub fn read_provider_file(path: &Path) -> Result<Option<ProviderSettings>, String> {
    let cannot_read =
        |error: io::Error| format!("could not read provider file {}: {error}", path.display());
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(cannot_read(error)),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = file.metadata().map_err(cannot_read)?.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(format!(
                "provider file {} holds an API key and other users can access it; run: chmod 600 '{}'",
                path.display(),
                path.display().to_string().replace('\'', r"'\''"),
            ));
        }
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(cannot_read)?;
    parse(path, &bytes).map(Some)
}

/// Saves `settings` at `path`, creating its folder when needed.
///
/// The file is replaced atomically and, on Unix, has mode 0600 from its first
/// byte. A failure leaves an earlier file as it was. A symbolic link at `path`
/// is replaced, not followed.
pub fn write_provider_file(path: &Path, settings: &ProviderSettings) -> Result<(), String> {
    let mut object = Map::new();
    object.insert("provider".into(), settings.provider.as_str().into());
    object.insert("api_key".into(), settings.api_key.as_str().into());
    if let Some(base_url) = &settings.base_url {
        object.insert("base_url".into(), base_url.as_str().into());
    }
    if let Some(model) = &settings.model {
        object.insert("model".into(), model.as_str().into());
    }
    if let Some(tokens) = settings.context_window_tokens {
        object.insert("context_window_tokens".into(), tokens.into());
    }
    let bytes = format!("{:#}\n", Value::Object(object)).into_bytes();
    // What cannot be read back must not replace a working file.
    parse(path, &bytes)?;
    replace_file(path, &bytes)
        .map_err(|error| format!("could not save provider file {}: {error}", path.display()))
}

fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let folder = path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder)?;

    let (temporary, mut file) = create_temporary(folder)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    // Windows cannot rename a file that is still open.
    drop(file);
    let replaced = written.and_then(|()| fs::rename(&temporary, path));
    if replaced.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    replaced
}

fn create_temporary(folder: &Path) -> io::Result<(PathBuf, File)> {
    loop {
        let path = folder.join(format!(
            ".provider.json.{}-{}.tmp",
            std::process::id(),
            TEMPORARY_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            // Left by an earlier process that had this id.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

fn parse(path: &Path, bytes: &[u8]) -> Result<ProviderSettings, String> {
    let invalid = |detail: String| format!("invalid provider file {}: {detail}", path.display());
    // Only the position is safe to repeat; serde_json can quote the input.
    let value: Value = serde_json::from_slice(bytes).map_err(|error| {
        invalid(format!(
            "fix the JSON at line {}, column {}",
            error.line(),
            error.column()
        ))
    })?;
    let object = value
        .as_object()
        .ok_or_else(|| invalid("the file must hold one JSON object".into()))?;
    if object.keys().any(|name| !FIELDS.contains(&name.as_str())) {
        return Err(invalid(format!(
            "remove the unknown field; the fields are {}",
            FIELDS.join(", ")
        )));
    }

    // A blank value counts as absent, as a blank environment variable does.
    let text = |name: &str| match object.get(name) {
        None => Ok(None),
        Some(Value::String(value)) => {
            Ok(Some(value.clone()).filter(|value| !value.trim().is_empty()))
        }
        Some(_) => Err(invalid(format!("{name} must be a string"))),
    };
    let required = |name: &str| {
        text(name)?.ok_or_else(|| invalid(format!("{name} is required and must not be blank")))
    };

    let provider = required("provider")?;
    if !PROVIDERS.contains(&provider.as_str()) {
        return Err(invalid(format!(
            "provider must be one of {}",
            PROVIDERS.join(", ")
        )));
    }
    let api_key = required("api_key")?;
    if api_key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid(
            "api_key must not contain spaces, line ends or control characters".into(),
        ));
    }
    let context_window_tokens =
        match object.get("context_window_tokens") {
            None => None,
            Some(value) => Some(value.as_u64().filter(|tokens| *tokens > 0).ok_or_else(|| {
                invalid("context_window_tokens must be a positive integer".into())
            })?),
        };
    Ok(ProviderSettings {
        provider,
        api_key,
        base_url: text("base_url")?,
        model: text("model")?,
        context_window_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "sk-provider-file-sentinel";

    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "leg-user-config-{}-{}",
                std::process::id(),
                TEMPORARY_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn private_file(&self, contents: &str) -> PathBuf {
            let path = self.0.join("provider.json");
            fs::write(&path, contents).unwrap();
            #[cfg(unix)]
            set_mode(&path, 0o600);
            path
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn settings() -> ProviderSettings {
        ProviderSettings {
            provider: "openai-responses".into(),
            api_key: KEY.into(),
            base_url: Some("https://proxy.example/v1".into()),
            model: Some("some-model".into()),
            context_window_tokens: Some(200_000),
        }
    }

    /// A lookup over a map, so the rule is tested without the process
    /// environment.
    fn lookup_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn an_empty_environment_leaves_the_file_in_charge() {
        assert!(!environment_decides(lookup_from(&[])));
    }

    #[test]
    fn a_credential_in_the_environment_decides_alone() {
        for name in CREDENTIAL_ENV_VARS {
            assert!(
                environment_decides(lookup_from(&[(name, "sk-present")])),
                "{name} should decide the provider settings"
            );
        }
    }

    #[test]
    fn a_blank_credential_is_set_but_a_blank_fallback_route_is_not() {
        assert!(environment_decides(lookup_from(&[(
            "ANTHROPIC_API_KEY",
            ""
        )])));
        assert!(environment_decides(lookup_from(&[("OPENAI_API_KEY", " ")])));
        assert!(!environment_decides(lookup_from(&[(
            "LEG_FALLBACK_ROUTES",
            ""
        )])));
        assert!(environment_decides(lookup_from(&[(
            "LEG_FALLBACK_ROUTES",
            "[]"
        )])));
    }

    #[test]
    fn a_provider_or_a_url_in_the_environment_decides_alone() {
        for name in [
            "LEG_PROVIDER",
            "ANTHROPIC_BASE_URL",
            "OPENAI_BASE_URL",
            "OPENAI_RESPONSES_URL",
        ] {
            assert!(
                environment_decides(lookup_from(&[(name, "https://proxy.example")])),
                "{name} should decide the provider settings"
            );
            assert!(
                !environment_decides(lookup_from(&[(name, "  ")])),
                "a blank {name} should leave the file in charge"
            );
        }
    }

    #[test]
    fn written_settings_read_back_and_a_missing_file_is_none() {
        let folder = Folder::new();
        let path = folder.0.join("new").join("leg").join("provider.json");
        assert_eq!(read_provider_file(&path), Ok(None));

        write_provider_file(&path, &settings()).unwrap();
        assert_eq!(read_provider_file(&path), Ok(Some(settings())));

        let short = ProviderSettings {
            base_url: None,
            model: None,
            context_window_tokens: None,
            ..settings()
        };
        write_provider_file(&path, &short).unwrap();
        assert_eq!(read_provider_file(&path), Ok(Some(short)));
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn a_blank_optional_field_means_the_default() {
        let folder = Folder::new();
        let path = folder.private_file(&format!(
            r#"{{"provider":"anthropic","api_key":"{KEY}","base_url":" ","model":""}}"#
        ));
        let settings = read_provider_file(&path).unwrap().unwrap();
        assert_eq!((settings.base_url, settings.model), (None, None));
    }

    #[test]
    fn a_broken_file_names_the_path_and_the_fix_but_never_the_key() {
        let folder = Folder::new();
        for (contents, fix) in [
            (format!(r#"{{"api_key":"{KEY}" oops"#), "line 1, column"),
            (format!(r#""{KEY}""#), "one JSON object"),
            (
                format!(r#"{{"provider":"anthropic","api_key":"k","{KEY}":1}}"#),
                "provider, api_key, base_url, model, context_window_tokens",
            ),
            (format!(r#"{{"api_key":"{KEY}"}}"#), "provider is required"),
            (
                r#"{"provider":"anthropic"}"#.to_string(),
                "api_key is required",
            ),
            (
                r#"{"provider":"anthropic","api_key":"  "}"#.to_string(),
                "api_key is required",
            ),
            (
                format!(r#"{{"provider":"{KEY}","api_key":"k"}}"#),
                "anthropic, openai-chat-completions, openai-responses",
            ),
            (
                format!(r#"{{"provider":"anthropic","api_key":["{KEY}"]}}"#),
                "api_key must be a string",
            ),
            (
                format!(r#"{{"provider":"anthropic","api_key":"{KEY}\n"}}"#),
                "must not contain spaces",
            ),
            (
                format!(
                    r#"{{"provider":"anthropic","api_key":"k","context_window_tokens":"{KEY}"}}"#
                ),
                "positive integer",
            ),
            (
                format!(
                    r#"{{"provider":"anthropic","api_key":"{KEY}","context_window_tokens":0}}"#
                ),
                "positive integer",
            ),
        ] {
            let path = folder.private_file(&contents);
            let error = read_provider_file(&path).unwrap_err();
            assert!(error.contains(&path.display().to_string()), "{error}");
            assert!(error.contains(fix), "{error}");
            assert!(!error.contains(KEY), "{error}");
        }
        assert!(!format!("{:?}", settings()).contains(KEY));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_others_can_access_is_refused_with_the_command_that_fixes_it() {
        let folder = Folder::new();
        let path = folder.private_file(&format!(r#"{{"provider":"anthropic","api_key":"{KEY}"}}"#));
        for open_mode in [0o644, 0o640, 0o604, 0o620] {
            set_mode(&path, open_mode);
            let error = read_provider_file(&path).unwrap_err();
            assert!(
                error.contains(&format!("chmod 600 '{}'", path.display())),
                "{error}"
            );
            assert!(!error.contains(KEY), "{error}");
        }
        set_mode(&path, 0o600);
        assert!(read_provider_file(&path).unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_write_is_private_and_replaces_a_link_instead_of_its_target() {
        let folder = Folder::new();
        let path = folder.0.join("leg").join("provider.json");
        write_provider_file(&path, &settings()).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);

        // An earlier file with open permissions does not pass them on.
        set_mode(&path, 0o644);
        write_provider_file(&path, &settings()).unwrap();
        assert_eq!(mode(&path), 0o600);

        let target = folder.0.join("target");
        fs::write(&target, "untouched").unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        write_provider_file(&path, &settings()).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched");
        assert!(fs::symlink_metadata(&path).unwrap().is_file());
    }

    #[test]
    fn a_failed_write_leaves_what_was_there_and_no_temporary_file() {
        let folder = Folder::new();
        let path = folder.0.join("provider.json");
        write_provider_file(&path, &settings()).unwrap();
        let before = fs::read(&path).unwrap();
        let invalid = ProviderSettings {
            api_key: format!("{KEY} "),
            ..settings()
        };
        let error = write_provider_file(&path, &invalid).unwrap_err();
        assert!(!error.contains(KEY), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);

        // The last step, the rename, fails on a folder.
        let taken = folder.0.join("taken");
        fs::create_dir_all(taken.join("child")).unwrap();
        let error = write_provider_file(&taken, &settings()).unwrap_err();
        assert!(error.contains(&taken.display().to_string()), "{error}");
        assert!(taken.join("child").is_dir());
        assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_write_that_cannot_start_leaves_the_old_file() {
        let folder = Folder::new();
        let path = folder.0.join("leg").join("provider.json");
        write_provider_file(&path, &settings()).unwrap();
        let before = fs::read(&path).unwrap();
        let parent = path.parent().unwrap();
        set_mode(parent, 0o500);
        // Root ignores folder permissions, so there is nothing to test then.
        let refused = File::create(parent.join("probe")).is_err();
        let result = write_provider_file(
            &path,
            &ProviderSettings {
                model: None,
                ..settings()
            },
        );
        set_mode(parent, 0o700);
        if refused {
            assert!(result.is_err());
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }
}
