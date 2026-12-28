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

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};

use common::{PausedSseServer, fixture_dir, leg, spawn_paused_sse_server, sse_event};

fn typed_sse_event(data: Value) -> String {
    let name = data["type"].as_str().expect("event type").to_string();
    sse_event(&name, data)
}

/// The reply up to the text delta, which leg streams before the pause.
fn text_delta_events() -> String {
    [
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 1, "output_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "before tool"}}),
    ]
    .into_iter()
    .map(typed_sse_event)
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
    .map(typed_sse_event)
    .collect()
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
    let cwd = fixture_dir("exchange-stream-broken-pipe");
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
