//! Fake-provider and `leg` command helpers shared by integration-test binaries.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use serde_json::Value;

pub struct PausedSseServer {
    pub base_url: String,
    pub requests: Arc<Mutex<Vec<String>>>,
    pub first_chunk_sent: mpsc::Receiver<()>,
    pub continue_stream: mpsc::Sender<()>,
    pub server: thread::JoinHandle<()>,
}

pub fn spawn_paused_sse_server(first_body: String, rest_body: String) -> PausedSseServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind paused SSE server");
    let addr = listener.local_addr().expect("local addr");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let (first_sent, first_received) = mpsc::channel();
    let (continue_stream, continue_received) = mpsc::channel();

    let server = thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let Some(request) = read_request_body(&mut stream) else {
            return;
        };
        captured.lock().unwrap().push(request);
        let content_length = first_body.len() + rest_body.len();
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {content_length}\r\nConnection: close\r\n\r\n"
        );
        if stream.write_all(headers.as_bytes()).is_err()
            || stream.write_all(first_body.as_bytes()).is_err()
            || stream.flush().is_err()
        {
            return;
        }
        let _ = first_sent.send(());
        let _ = continue_received.recv_timeout(Duration::from_secs(10));
        let _ = stream.write_all(rest_body.as_bytes());
        let _ = stream.flush();
    });

    PausedSseServer {
        base_url: format!("http://{addr}"),
        requests,
        first_chunk_sent: first_received,
        continue_stream,
        server,
    }
}

pub fn sse_event(name: &str, data: Value) -> String {
    format!(
        "event: {name}\ndata: {}\n\n",
        serde_json::to_string(&data).expect("serialize SSE event")
    )
}

/// Reads one HTTP/1.1 request and returns its `Content-Length` body.
pub fn read_request_body(stream: &mut impl Read) -> Option<String> {
    let mut buf = [0u8; 8192];
    let mut received = Vec::new();
    let header_end = loop {
        if let Some(pos) = received.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(n) => received.extend_from_slice(&buf[..n]),
        }
    };

    let headers = String::from_utf8_lossy(&received[..header_end]);
    let content_length: usize = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())?
        })
        .unwrap_or(0);

    while received.len() - header_end < content_length {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => received.extend_from_slice(&buf[..n]),
        }
    }
    Some(String::from_utf8_lossy(&received[header_end..]).into_owned())
}

/// A fresh temp working directory holding `notes.txt` = `TODO\n`.
pub fn fixture_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("leg-e2e-{tag}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    std::fs::write(dir.join("notes.txt"), "TODO\n").expect("write fixture file");
    dir
}

/// A `leg` command running in `cwd` against the fake provider at `base_url`.
pub fn leg(cwd: &Path, base_url: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_leg"));
    // Avoid inheriting developer-installed Skills into prompt assertions.
    let isolated_home = cwd.join(".test-home");
    cmd.current_dir(cwd)
        .env("HOME", &isolated_home)
        .env("USERPROFILE", &isolated_home)
        .env("CODEX_HOME", isolated_home.join(".codex"))
        .env("LEG_HOOKS_CONFIG", empty_hooks_config_path())
        .env("ANTHROPIC_API_KEY", "test-key")
        .env("ANTHROPIC_BASE_URL", base_url)
        .env("LEG_MODEL", "claude-test-model")
        .env("LEG_THINKING", "off")
        .env("LEG_CONTEXT_WINDOW_TOKENS", "200000")
        .env("LEG_TIMEOUT_SECS", "5")
        .env_remove("LEG_EVENT_LOG")
        .env_remove("LEG_SYSTEM_PROMPT")
        .env_remove("LEG_PRETOOL_HOOK")
        .env_remove("LEG_CONTEXT_RESERVE_TOKENS")
        .env_remove("LEG_CONTEXT_KEEP_RECENT_TOKENS");
    cmd
}

/// An explicit empty config keeps subprocess tests independent of a developer's
/// project or per-user hook files. Hook-specific tests can override this env var.
fn empty_hooks_config_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let path =
            std::env::temp_dir().join(format!("leg-e2e-empty-hooks-{}.json", std::process::id()));
        std::fs::write(&path, r#"{"version":1,"hooks":[]}"#)
            .expect("write isolated empty hooks config");
        path
    })
    .clone()
}
