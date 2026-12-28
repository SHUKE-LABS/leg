//! `leg exchange --stream-json` must not run a tool once its stdout consumer
//! has closed.
//!
//! Keep this the only test in this file. A child forked by a parallel test
//! holds a copy of every open descriptor until it execs, including the read end
//! of the stdout pipe below. The pipe then stays writable after the test drops
//! its reader, and leg correctly goes on to run the tool. Cargo gives each file
//! its own process, so no other test can fork here.
//!
//! Linux only: on Apple targets, creating a pipe and marking it close-on-exec
//! are separate steps, so a child can also inherit the read end across exec.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

struct PausedSseServer {
    base_url: String,
    requests: Arc<Mutex<Vec<String>>>,
    first_chunk_sent: mpsc::Receiver<()>,
    continue_stream: mpsc::Sender<()>,
    server: thread::JoinHandle<()>,
}

fn spawn_paused_sse_server(first_body: String, rest_body: String) -> PausedSseServer {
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

fn sse_event(data: Value) -> String {
    let name = data["type"].as_str().expect("event type");
    format!("event: {name}\ndata: {data}\n\n")
}

/// The reply up to the text delta, which leg streams before the pause.
fn text_delta_events() -> String {
    [
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 1, "output_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "before tool"}}),
    ]
    .into_iter()
    .map(sse_event)
    .collect()
}

/// The rest of the reply: a `bash` call that leaves `dispatched.txt` if it runs.
fn bash_call_events() -> String {
    let input = json!({"command": "touch dispatched.txt"}).to_string();
    [
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_stream", "name": "bash", "input": {}}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": input}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": null}, "usage": {"output_tokens": 2}}),
        json!({"type": "message_stop"}),
    ]
    .into_iter()
    .map(sse_event)
    .collect()
}

/// Reads one HTTP/1.1 request and returns its `Content-Length` body.
fn read_request_body(stream: &mut impl Read) -> Option<String> {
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

/// A fresh temp working directory.
fn fixture_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("leg-broken-stdout-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    dir
}

/// A `leg` command running in `cwd` against the fake provider at `base_url`,
/// isolated from the developer's Skills, hooks, and settings.
fn leg(cwd: &Path, base_url: &str) -> Command {
    let home = cwd.join(".test-home");
    let hooks = cwd.join("hooks.json");
    std::fs::write(&hooks, r#"{"version":1,"hooks":[]}"#).expect("write empty hooks config");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_leg"));
    cmd.current_dir(cwd)
        .env("HOME", &home)
        .env("CODEX_HOME", home.join(".codex"))
        .env("LEG_HOOKS_CONFIG", &hooks)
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

#[test]
fn exchange_stream_json_broken_stdout_stops_before_tool_dispatch() {
    let PausedSseServer {
        base_url,
        requests,
        first_chunk_sent,
        continue_stream,
        server,
    } = spawn_paused_sse_server(text_delta_events(), bash_call_events());
    let cwd = fixture_dir();
    let mut command = leg(&cwd, &base_url);
    command.arg("exchange").arg("--stream-json");
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn leg");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(b"hello\n")
        .expect("write request");
    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut start_line = String::new();
    stdout
        .read_line(&mut start_line)
        .expect("read flushed turn_start");
    let start: Value = serde_json::from_str(&start_line).expect("turn_start is JSON");
    assert_eq!(start["event"], "turn_start");
    assert!(
        first_chunk_sent
            .recv_timeout(Duration::from_secs(5))
            .is_ok()
    );
    let mut text_delta_line = String::new();
    stdout
        .read_line(&mut text_delta_line)
        .expect("read flushed text delta");
    let text_delta: Value = serde_json::from_str(&text_delta_line).expect("text delta is JSON");
    assert_eq!(text_delta["event"], "text_delta");
    assert_eq!(text_delta["text"], "before tool");

    drop(stdout);
    let _ = continue_stream.send(());
    let output = child.wait_with_output().expect("wait for broken-pipe exit");
    server.join().expect("join paused SSE server");

    assert!(
        !output.status.success(),
        "broken stdout must fail the exchange"
    );
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert!(
        !cwd.join("dispatched.txt").exists(),
        "no tool may dispatch after its stream consumer closes; status={:?}, stdout={:?}, stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.stderr.is_empty(),
        "broken stdout error reaches stderr"
    );
    std::fs::remove_dir_all(&cwd).ok();
}
