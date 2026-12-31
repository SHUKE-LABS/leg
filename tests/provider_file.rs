//! The commands that call a provider use the per-user `provider.json` when the
//! environment holds no provider settings.

#[allow(dead_code)]
mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use leg_user_config::{PROVIDERS, ProviderSettings, provider_file_path, write_provider_file};

const KEY: &str = "provider-file-key-458";

/// Accepts one request, refuses it with status 401, and hands over its text.
fn refusing_provider() -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind provider");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let (sender, requests) = mpsc::channel();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept request");
        let mut recorded = Recorder(&mut stream, Vec::new());
        common::read_request_body(&mut recorded).expect("whole request");
        let request = String::from_utf8_lossy(&recorded.1).into_owned();
        let body = r#"{"error":{"type":"authentication_error","message":"refused"}}"#;
        let _ = write!(
            stream,
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sender.send(request);
    });
    (url, requests)
}

/// Keeps a copy of what is read, headers included.
struct Recorder<'a, R>(&'a mut R, Vec<u8>);

impl<R: Read> Read for Recorder<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.0.read(buffer)?;
        self.1.extend_from_slice(&buffer[..count]);
        Ok(count)
    }
}

/// A `leg` command with no provider variables and a per-user folder in `cwd`
/// whose `provider.json` names `provider` at `base_url`.
fn leg_with_file(cwd: &Path, provider: &str, base_url: &str) -> Command {
    let config = cwd.join("config");
    let path = provider_file_path(|_| Some(config.display().to_string())).expect("file path");
    let settings = ProviderSettings {
        provider: provider.to_string(),
        api_key: KEY.to_string(),
        base_url: Some(base_url.to_string()),
        model: Some("file-model".to_string()),
        context_window_tokens: Some(200_000),
    };
    write_provider_file(&path, &settings).expect("write provider file");

    let mut command = common::leg(cwd, base_url);
    command
        .env("XDG_CONFIG_HOME", &config)
        .env("APPDATA", &config);
    for name in [
        "LEG_PROVIDER",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "OPENAI_API_KEY",
        "OPENAI_BASE_URL",
        "OPENAI_RESPONSES_URL",
        "LEG_OPENAI_FLAVOR",
        "LEG_FALLBACK_ROUTES",
        "LEG_MODEL",
        "LEG_CONTEXT_WINDOW_TOKENS",
    ] {
        command.env_remove(name);
    }
    command
}

/// Runs `args` and returns the request the provider got.
fn request_of(provider: &str, args: &[&str]) -> String {
    let cwd = common::fixture_dir("provider-file");
    let (base_url, requests) = refusing_provider();
    let mut child = leg_with_file(&cwd, provider, &base_url)
        .args(args)
        .env("LEG_SESSION_DIR", cwd.join("sessions"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn leg");
    // `ask` may exit without reading its input.
    let _ = child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(b"hello\n");
    let output = child.wait_with_output().expect("leg exits");
    let text = format!("{output:?}");
    let request = requests
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|_| panic!("{args:?} did not reach the provider: {text}"));
    assert!(!text.contains(KEY), "{text}");
    let _ = std::fs::remove_dir_all(&cwd);
    request
}

#[test]
fn ask_uses_the_provider_file_for_every_provider() {
    for (provider, endpoint, header) in [
        (PROVIDERS[0], "POST /v1/messages ", "x-api-key: "),
        (
            PROVIDERS[1],
            "POST /v1/chat/completions ",
            "authorization: bearer ",
        ),
        (
            PROVIDERS[2],
            "POST /v1/responses ",
            "authorization: bearer ",
        ),
    ] {
        let request = request_of(provider, &["ask", "hello"]);
        assert!(request.starts_with(endpoint), "{request}");
        assert!(
            request
                .to_lowercase()
                .contains(&format!("{header}{KEY}\r\n")),
            "{request}"
        );
        assert!(request.contains(r#""model":"file-model""#), "{request}");
    }
}

#[test]
fn a_chat_completions_file_without_a_model_is_a_config_error() {
    for args in [&["ask", "hello"][..], &["session"]] {
        let cwd = common::fixture_dir("provider-file-no-model");
        let (base_url, requests) = refusing_provider();
        let mut command = leg_with_file(&cwd, PROVIDERS[1], &base_url);
        let path = provider_file_path(|_| Some(cwd.join("config").display().to_string()))
            .expect("file path");
        let settings = ProviderSettings {
            provider: PROVIDERS[1].to_string(),
            api_key: KEY.to_string(),
            base_url: Some(base_url),
            model: None,
            context_window_tokens: None,
        };
        write_provider_file(&path, &settings).expect("write provider file");
        let output = command
            .args(args)
            .env("LEG_SESSION_DIR", cwd.join("sessions"))
            .stdin(Stdio::null())
            .output()
            .expect("run leg");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?}: {stderr}");
        assert!(stderr.contains("configuration error"), "{args:?}: {stderr}");
        assert!(stderr.contains("LEG_MODEL"), "{args:?}: {stderr}");
        assert!(stderr.contains("openai-responses"), "{args:?}: {stderr}");
        assert!(requests.try_recv().is_err(), "{args:?} sent a request");
        let _ = std::fs::remove_dir_all(&cwd);
    }
}

#[test]
fn session_and_exchange_use_the_provider_file() {
    for args in [
        &["session"][..],
        &["exchange"],
        &["exchange", "--new-session"],
        &["exchange", "--stream-json", "--new-session"],
    ] {
        let request = request_of("anthropic", args);
        assert!(request.contains(KEY), "{args:?}: {request}");
        assert!(
            request.contains(r#""model":"file-model""#),
            "{args:?}: {request}"
        );
    }
}
