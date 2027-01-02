//! The guest integration test for the capability bridge.
//!
//! The bridge is driven the way a mobile Skill drives it: through the
//! existing `bash` tool, with one request on standard input. The host side of
//! the transport is played by the test, which listens on the Unix socket the
//! bridge connects to.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(unix)]
use std::time::Instant;

use leg::tools::{BashTool, ToolHandler};
use serde_json::{Value, json};

/// The bridge binary the guest calls.
const BRIDGE: &str = env!("CARGO_BIN_EXE_leg-bridge");

/// A scratch directory removed when the test ends.
struct Scratch {
    /// The scratch directory itself.
    path: PathBuf,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Creates a scratch directory named after the test.
fn scratch(name: &str) -> Scratch {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    // The name is cut short: the host socket lives in this directory, and a
    // Unix socket path is short on some platforms.
    let short: String = name.chars().take(20).collect();
    let path = std::env::temp_dir().join(format!(
        "leg-bridge-guest-{short}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("create scratch directory");
    Scratch { path }
}

/// Whether the test host can run the `bash` tool.
fn bash_available() -> bool {
    let mut probe = Command::new("bash");
    #[cfg(windows)]
    if let Some(path) = std::env::var_os("PATH") {
        probe.env("PATH", path);
    }
    probe
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The path a shell can use to reach `path`.
///
/// Git Bash needs the MSYS form of a Windows path to run a binary; the
/// environment variables keep the native form, because the bridge reads them
/// as the operating system paths they are.
fn shell_path(path: &Path) -> String {
    let value = path.to_string_lossy();
    #[cfg(windows)]
    {
        let normalized = value.replace('\\', "/");
        if let Some((drive, rest)) = normalized.split_once(":/") {
            return format!("/{}/{}", drive.to_ascii_lowercase(), rest);
        }
        normalized
    }
    #[cfg(not(windows))]
    {
        value.into_owned()
    }
}

/// Quotes a value for the shell.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Builds the command a guest Skill runs to reach the bridge.
///
/// The host socket is named by the environment, never by the request.
fn bridge_command(socket: Option<&Path>, state_dir: &Path, request: &str) -> String {
    let transport = match socket {
        Some(socket) => format!(
            "LEG_BRIDGE_HOST_SOCKET={} ",
            shell_quote(&socket.to_string_lossy())
        ),
        None => String::new(),
    };
    format!(
        "{transport}LEG_BRIDGE_STATE_DIR={} {} <<'BRIDGE_REQUEST'\n{}\nBRIDGE_REQUEST\n",
        shell_quote(&state_dir.to_string_lossy()),
        shell_quote(&shell_path(Path::new(BRIDGE))),
        request.trim_end(),
    )
}

/// Runs one request through the `bash` tool and returns the bridge's answer.
fn ask(socket: Option<&Path>, state_dir: &Path, request: &str) -> Value {
    run_command(&bridge_command(socket, state_dir, request))
}

/// Runs one command through the `bash` tool and returns the bridge's answer.
fn run_command(command: &str) -> Value {
    let tool = BashTool::new();
    let output = tool
        .call(&json!({
            "command": command,
            "description": "call the capability bridge",
            "timeout": 60,
        }))
        .expect("the bash tool ran the bridge");
    let output: Value = serde_json::from_str(&output).expect("the tool result is JSON");
    assert_eq!(
        output["exit_code"], 0,
        "the bridge failed: {}",
        output["stderr"]
    );
    let stdout = output["stdout"]
        .as_str()
        .expect("the bridge wrote to stdout");
    let line = stdout.trim();
    assert!(!line.is_empty(), "the bridge wrote no answer");
    serde_json::from_str(line).expect("the answer is JSON")
}

/// A request the bridge accepts.
fn request(id: &str, capability: &str, input: Value) -> String {
    json!({
        "version": 1,
        "request_id": id,
        "capability": capability,
        "input": input,
    })
    .to_string()
}

/// Asserts the status the bridge answered with.
///
/// The whole answer is in the failure message: the failure reason and its
/// message are what tell two answers apart.
fn assert_status(answer: &Value, status: &str) {
    assert_eq!(answer["status"], status, "the bridge answered: {answer}");
}

/// Asserts the failure reason the bridge answered with.
fn assert_reason(answer: &Value, reason: &str) {
    assert_eq!(
        answer["error"]["reason"], reason,
        "the bridge answered: {answer}"
    );
}

/// The host the fixture plays.
///
/// The host listens on a Unix socket, reads the request the bridge writes,
/// and answers it the way the test asks for.
#[cfg(unix)]
mod host {
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    /// What the fixture host does with a request.
    pub enum Answer {
        /// Answer with this status and result.
        Reply {
            /// The status the host answers with.
            status: String,
            /// The result the host answers with.
            result: Value,
        },
        /// Answer with this status and failure.
        Failure {
            /// The status the host answers with.
            status: String,
            /// The failure the host answers with.
            reason: String,
            /// The detail the host answers with.
            message: String,
        },
        /// Close the connection without answering.
        Crash,
        /// Stay silent until the test ends.
        Silent,
        /// Write these bytes as the answer.
        Raw(Vec<u8>),
    }

    /// The fixture host.
    pub struct Fixture {
        /// The socket the bridge connects to.
        pub path: std::path::PathBuf,
        /// How many requests the host received.
        pub connections: Arc<AtomicUsize>,
        /// The requests the host received.
        pub seen: Arc<Mutex<Vec<Value>>>,
        /// The thread the host runs in.
        handle: Option<JoinHandle<()>>,
        /// The flag that tells the host to stop.
        stop: Arc<AtomicBool>,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    impl Fixture {
        /// Starts a host that answers every request with `answer`.
        pub fn start(
            path: std::path::PathBuf,
            answer: impl Fn(&Value) -> Answer + Send + 'static,
        ) -> Self {
            let _ = std::fs::remove_file(&path);
            let listener = UnixListener::bind(&path).expect("bind the host socket");
            listener
                .set_nonblocking(true)
                .expect("the host socket polls for requests");

            let connections = Arc::new(AtomicUsize::new(0));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));

            let handle = {
                let connections = Arc::clone(&connections);
                let seen = Arc::clone(&seen);
                let stop = Arc::clone(&stop);
                thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                connections.fetch_add(1, Ordering::Relaxed);
                                serve(stream, &answer, &seen, &stop);
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };

            Self {
                path,
                connections,
                seen,
                handle: Some(handle),
                stop,
            }
        }

        /// How many requests the host received.
        pub fn connection_count(&self) -> usize {
            self.connections.load(Ordering::Relaxed)
        }

        /// The requests the host received.
        pub fn requests(&self) -> Vec<Value> {
            self.seen.lock().expect("the host lock").clone()
        }
    }

    /// Answers one request the way the fixture says.
    fn serve(
        mut stream: UnixStream,
        answer: &impl Fn(&Value) -> Answer,
        seen: &Arc<Mutex<Vec<Value>>>,
        stop: &Arc<AtomicBool>,
    ) {
        // A socket that a non-blocking listener accepted keeps the
        // non-blocking flag on some platforms, and the fixture cannot tell
        // the platforms apart. It therefore reads and writes with the
        // refusals a non-blocking socket hands out, so the host answers the
        // same way everywhere.
        if let Err(error) = stream.set_nonblocking(true) {
            eprintln!("the fixture could not set the socket to non-blocking: {error}");
        }
        let mut writer = match stream.try_clone() {
            Ok(writer) => writer,
            Err(error) => {
                eprintln!("the fixture could not clone the socket: {error}");
                return;
            }
        };

        let deadline = Instant::now() + Duration::from_secs(10);
        let line = match read_line(&mut stream, deadline) {
            Some(line) => line,
            None => {
                eprintln!("the fixture read no request line");
                return;
            }
        };
        if line.trim().is_empty() {
            eprintln!("the fixture read an empty request line");
            return;
        }
        let request: Value = match serde_json::from_str(line.trim()) {
            Ok(request) => request,
            Err(error) => {
                eprintln!("the fixture could not parse the request: {error}: {line}");
                return;
            }
        };
        seen.lock().expect("the host lock").push(request.clone());

        match answer(&request) {
            Answer::Reply { status, result } => {
                let reply = json!({
                    "version": 1,
                    "nonce": request["nonce"],
                    "request_id": request["request_id"],
                    "status": status,
                    "result": result,
                    "error": null,
                });
                write_frame(&mut writer, format!("{reply}\n").as_bytes(), deadline);
            }
            Answer::Failure {
                status,
                reason,
                message,
            } => {
                let reply = json!({
                    "version": 1,
                    "nonce": request["nonce"],
                    "request_id": request["request_id"],
                    "status": status,
                    "result": null,
                    "error": {"reason": reason, "message": message},
                });
                write_frame(&mut writer, format!("{reply}\n").as_bytes(), deadline);
            }
            Answer::Crash => {}
            Answer::Raw(bytes) => {
                write_frame(&mut writer, &bytes, deadline);
            }
            Answer::Silent => {
                // The host says nothing until the test ends.
                let deadline = Instant::now() + Duration::from_secs(60);
                while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    /// Reads one line from the socket.
    ///
    /// The bytes that arrived stay in the buffer when the socket refuses the
    /// read: a line that arrives in pieces is still one line.
    fn read_line(socket: &mut UnixStream, deadline: Instant) -> Option<String> {
        let mut buffer: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
                return String::from_utf8(buffer[..position].to_vec()).ok();
            }
            if Instant::now() >= deadline {
                return None;
            }
            match socket.read(&mut chunk) {
                Ok(0) => return None,
                Ok(count) => buffer.extend_from_slice(&chunk[..count]),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => {
                    eprintln!("the fixture could not read the request: {error}");
                    return None;
                }
            }
        }
    }

    /// Writes the whole frame to the socket.
    ///
    /// The write waits for the socket to take the bytes: a frame that is
    /// larger than the socket buffer is written in pieces.
    fn write_frame(socket: &mut UnixStream, bytes: &[u8], deadline: Instant) -> bool {
        let mut written = 0;
        while written < bytes.len() {
            if Instant::now() >= deadline {
                eprintln!("the fixture did not finish the answer in time");
                return false;
            }
            match socket.write(&bytes[written..]) {
                Ok(0) => return false,
                Ok(count) => written += count,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => {
                    eprintln!("the fixture could not write the answer: {error}");
                    return false;
                }
            }
        }
        true
    }
}

#[cfg(unix)]
#[test]
fn the_guest_reaches_the_capability_through_the_bash_tool() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("success");
    let state_dir = scratch.path.join("state");

    let fixture = host::Fixture::start(scratch.path.join("host.sock"), |_request| {
        host::Answer::Reply {
            status: "ok".to_string(),
            result: json!({"items": ["summer.jpg"]}),
        }
    });
    let socket = Some(fixture.path.as_path());

    let answer = ask(
        socket,
        &state_dir,
        &request("r-1", "files.list", json!({"limit": 5})),
    );

    assert_eq!(answer["version"], 1);
    assert_eq!(answer["request_id"], "r-1");
    assert_status(&answer, "ok");
    assert_eq!(answer["result"]["items"], json!(["summer.jpg"]));
    assert!(answer["error"].is_null());
}

#[cfg(unix)]
#[test]
fn the_guest_round_trips_a_structured_shortcut_result() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("shortcut-result");
    let state_dir = scratch.path.join("state");
    let result = json!({
        "ok": true,
        "count": 2,
        "source": "deterministic-shortcut",
    });

    let fixture_result = result.clone();
    let fixture = host::Fixture::start(scratch.path.join("host.sock"), move |request| {
        if request["approval_token"].is_string() {
            host::Answer::Reply {
                status: "ok".to_string(),
                result: fixture_result.clone(),
            }
        } else {
            host::Answer::Reply {
                status: "approval_required".to_string(),
                result: json!({
                    "approval_token": "token-shortcut-result",
                    "review": "run the registered Bridge JSON Shortcut",
                }),
            }
        }
    });
    let socket = Some(fixture.path.as_path());

    let input = json!({
        "name": "Bridge JSON",
        "input": {"format": "json"},
    });
    let preview = ask(
        socket,
        &state_dir,
        &request("shortcut-result-preview", "shortcuts.invoke", input.clone()),
    );
    assert_status(&preview, "approval_required");
    let token = preview["result"]["approval_token"]
        .as_str()
        .expect("the preview carries an approval token");
    let approved = json!({
        "version": 1,
        "request_id": "shortcut-result-1",
        "capability": "shortcuts.invoke",
        "input": input,
        "approval_token": token,
    })
    .to_string();
    let answer = ask(socket, &state_dir, &approved);

    assert_status(&answer, "ok");
    assert_eq!(answer["result"], result);
    assert!(answer["error"].is_null());
    assert_eq!(fixture.connection_count(), 2);
    let requests = fixture.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["capability"], "shortcuts.invoke");
    assert_eq!(requests[1]["input"]["name"], "Bridge JSON");
    assert_eq!(requests[1]["input"]["input"]["format"], "json");
    assert_eq!(requests[1]["approval_token"], token);
}

#[test]
fn a_bad_request_never_reaches_the_host() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("bad-request");
    let state_dir = scratch.path.join("state");

    #[cfg(unix)]
    let fixture = host::Fixture::start(scratch.path.join("host.sock"), |_request| {
        host::Answer::Reply {
            status: "ok".to_string(),
            result: json!({}),
        }
    });
    #[cfg(unix)]
    let socket = Some(fixture.path.as_path());
    #[cfg(not(unix))]
    let socket: Option<&Path> = None;

    let cases = [
        (
            json!({"version": 2, "request_id": "r-1", "capability": "files.list", "input": {}}),
            "unsupported_version",
        ),
        (
            json!({"version": 1, "request_id": "r-2", "capability": "photos.delete", "input": {}}),
            "unknown_capability",
        ),
        (
            json!({"version": 1, "request_id": "r-3", "capability": "files.read", "input": {"path": "/etc/passwd"}}),
            "invalid_path",
        ),
        (
            json!({"version": 1, "request_id": "r-4", "capability": "files.list", "input": {}, "command": "rm -rf /"}),
            "unknown_field",
        ),
    ];

    for (line, reason) in cases {
        let answer = ask(socket, &state_dir, &line.to_string());
        assert_status(&answer, "error");
        assert_reason(&answer, reason);
    }

    let malformed = ask(socket, &state_dir, "{\"version\":1,");
    assert_status(&malformed, "error");
    assert_reason(&malformed, "malformed_request");

    // A member name the request repeats makes the request ambiguous.
    let duplicate = ask(
        socket,
        &state_dir,
        r#"{"version":1,"request_id":"r-5","capability":"photos.export","input":{"asset_id":"A2","asset_id":"A1","destination":"guest_workspace"}}"#,
    );
    assert_status(&duplicate, "error");
    assert_reason(&duplicate, "malformed_request");

    let unbounded = ask(
        socket,
        &state_dir,
        &request(
            "r-6",
            "photos.search",
            json!({"filter": {"media_type": "video"}, "sort": "duration_desc", "limit": 101}),
        ),
    );
    assert_status(&unbounded, "error");
    assert_reason(&unbounded, "invalid_input");

    #[cfg(unix)]
    assert_eq!(
        fixture.connection_count(),
        0,
        "a refused request reached the host"
    );
}

#[cfg(unix)]
#[test]
fn the_host_receives_the_canonical_digest_of_the_input() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("canonical-digest");
    let state_dir = scratch.path.join("state");

    let fixture = host::Fixture::start(scratch.path.join("host.sock"), |_request| {
        host::Answer::Reply {
            status: "ok".to_string(),
            result: json!({"authorization": "full", "assets": [], "truncated": false}),
        }
    });
    let socket = Some(fixture.path.as_path());

    let answer = ask(
        socket,
        &state_dir,
        r#"{"version":1,"request_id":"r-1","capability":"photos.search","input":{"sort":"duration_desc","filter":{"media_type":"video"},"limit":20}}"#,
    );
    assert_status(&answer, "ok");

    // The digest of `{"filter":{"media_type":"video"},"limit":20,"sort":"duration_desc"}`.
    let requests = fixture.requests();
    assert_eq!(
        requests[0]["input_sha256"],
        "a9a83ee45388e790690d5f5683782ecf738d5f703189c18b139a01f29c8bce4a"
    );
}

/// The requests a host on the socket may run after it asked the user itself,
/// each with a result inside its schema.
#[cfg(unix)]
fn host_asked_requests() -> Vec<(&'static str, Value, Value)> {
    let photo = |destination: &str, relative_path: Value| {
        (
            "photos.export",
            json!({"asset_id": "A1", "destination": destination}),
            json!({
                "authorization": "full",
                "copy_id": "c0ffee",
                "relative_path": relative_path,
                "name": "clip.mov",
                "media_type": "video",
                "size_bytes": 12,
                "sha256": "ab".repeat(32),
            }),
        )
    };
    vec![
        (
            "shortcuts.invoke",
            json!({"name": "Bridge JSON", "input": {"format": "json"}}),
            json!({"ok": true}),
        ),
        photo("guest_workspace", json!("c0ffee/clip.mov")),
        photo("files_picker", Value::Null),
        (
            "files.export",
            json!({"copy_id": "c0ffee", "relative_path": "c0ffee/notes.txt", "destination": "files_picker"}),
            json!({
                "export_id": "e-1",
                "name": "notes.txt",
                "content_type": "text/plain",
                "size_bytes": 12,
                "sha256": "ab".repeat(32),
            }),
        ),
    ]
}

/// A host that answers every request `ok` with `result`.
#[cfg(unix)]
fn host_that_runs(scratch: &Scratch, result: Value) -> host::Fixture {
    host::Fixture::start(scratch.path.join("host.sock"), move |_request| {
        host::Answer::Reply {
            status: "ok".to_string(),
            result: result.clone(),
        }
    })
}

#[cfg(unix)]
#[test]
fn a_host_that_asked_the_user_itself_answers_in_one_exchange() {
    if !bash_available() {
        return;
    }
    for (index, (capability, input, result)) in host_asked_requests().into_iter().enumerate() {
        let scratch = scratch(&format!("asked-{index}"));
        let state_dir = scratch.path.join("state");
        let fixture = host_that_runs(&scratch, result.clone());

        let answer = ask(
            Some(fixture.path.as_path()),
            &state_dir,
            &request("r-1", capability, input),
        );

        assert_status(&answer, "ok");
        assert_eq!(answer["result"], result, "{capability}");
        assert!(answer["error"].is_null());
        assert_eq!(fixture.connection_count(), 1);
        let ledger = leg::bridge::state::BridgeState::load(&state_dir).expect("load the ledger");
        assert!(ledger.is_known("r-1"), "{capability}");
        assert!(ledger.approvals.is_empty(), "{capability}");
    }
}

#[cfg(unix)]
#[test]
fn a_host_that_asked_the_user_itself_still_keeps_the_result_schema() {
    if !bash_available() {
        return;
    }
    // A Shortcut may return anything, so it has no result schema.
    let exports = host_asked_requests()
        .into_iter()
        .filter(|(capability, ..)| *capability != "shortcuts.invoke");
    for (index, (capability, input, mut result)) in exports.enumerate() {
        let scratch = scratch(&format!("schema-{index}"));
        result["host_path"] = json!("/var/mobile/clip.mov");
        let fixture = host_that_runs(&scratch, result);

        let answer = ask(
            Some(fixture.path.as_path()),
            &scratch.path.join("state"),
            &request("r-1", capability, input),
        );

        assert_status(&answer, "error");
        assert_reason(&answer, "host_protocol_violation");
        assert!(answer["result"].is_null(), "{capability}");
    }
}

#[cfg(unix)]
#[test]
fn a_preview_of_another_capability_the_host_runs_is_answered_error() {
    if !bash_available() {
        return;
    }
    let cases = [
        ("photos.read", json!({"id": "A1"}), json!({"id": "A1"})),
        (
            "media.export",
            json!({"asset_id": "A1", "destination": "guest_workspace"}),
            json!({
                "authorization": "full",
                "copy_id": "c0ffee",
                "relative_path": "c0ffee/clip.mov",
                "name": "clip.mov",
                "media_type": "video",
                "size_bytes": 12,
                "sha256": "ab".repeat(32),
            }),
        ),
    ];
    for (index, (capability, input, result)) in cases.into_iter().enumerate() {
        let scratch = scratch(&format!("ran-{index}"));
        let fixture = host_that_runs(&scratch, result);

        let answer = ask(
            Some(fixture.path.as_path()),
            &scratch.path.join("state"),
            &request("r-1", capability, input),
        );

        assert_status(&answer, "error");
        assert_reason(&answer, "host_protocol_violation");
        assert_eq!(
            answer["error"]["message"],
            "the host ran a capability that needs an approval without one"
        );
        assert!(answer["result"].is_null(), "{capability}");
        assert_eq!(fixture.connection_count(), 1);
    }
}

#[cfg(unix)]
#[test]
fn an_approved_export_redeems_its_token_once() {
    if !bash_available() {
        return;
    }
    let exports = host_asked_requests()
        .into_iter()
        .filter(|(capability, ..)| *capability != "shortcuts.invoke");
    for (index, (capability, input, result)) in exports.enumerate() {
        let scratch = scratch(&format!("token-{index}"));
        let state_dir = scratch.path.join("state");
        let exported = result.clone();
        let fixture = host::Fixture::start(scratch.path.join("host.sock"), move |request| {
            if request["approval_token"].is_string() {
                host::Answer::Reply {
                    status: "ok".to_string(),
                    result: exported.clone(),
                }
            } else {
                host::Answer::Reply {
                    status: "approval_required".to_string(),
                    result: json!({
                        "approval_token": "token-0123456789abcdef",
                        "review": {"summary": "copies one file"},
                    }),
                }
            }
        });
        let socket = Some(fixture.path.as_path());

        let preview = ask(
            socket,
            &state_dir,
            &request("r-1", capability, input.clone()),
        );
        assert_status(&preview, "approval_required");
        let token = &preview["result"]["approval_token"];
        let follow_up = |id: &str| {
            json!({
                "version": 1,
                "request_id": id,
                "capability": capability,
                "input": input,
                "approval_token": token,
            })
            .to_string()
        };

        let answer = ask(socket, &state_dir, &follow_up("r-2"));
        assert_status(&answer, "ok");
        assert_eq!(answer["result"], result, "{capability}");
        assert_eq!(&fixture.requests()[1]["approval_token"], token);

        let again = ask(socket, &state_dir, &follow_up("r-3"));
        assert_status(&again, "denied");
        assert_reason(&again, "approval_used");
        assert_eq!(fixture.connection_count(), 2, "a used token was sent");
    }
}

#[test]
fn an_oversized_request_never_reaches_the_host() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("oversized");
    let state_dir = scratch.path.join("state");

    #[cfg(unix)]
    let fixture = host::Fixture::start(scratch.path.join("host.sock"), |_request| {
        host::Answer::Reply {
            status: "ok".to_string(),
            result: json!({}),
        }
    });
    #[cfg(unix)]
    let socket = Some(fixture.path.as_path());
    #[cfg(not(unix))]
    let socket: Option<&Path> = None;

    // The payload goes through a file: a command line cannot carry it.
    let payload = scratch.path.join("oversized.ndjson");
    fs::write(&payload, "x".repeat(64 * 1024 + 1)).expect("write the oversized request");
    let transport = match socket {
        Some(socket) => format!(
            "export LEG_BRIDGE_HOST_SOCKET={}; ",
            shell_quote(&socket.to_string_lossy())
        ),
        None => String::new(),
    };
    let command = format!(
        "{transport}export LEG_BRIDGE_STATE_DIR={}; cat {} | {}",
        shell_quote(&state_dir.to_string_lossy()),
        shell_quote(&shell_path(&payload)),
        shell_quote(&shell_path(Path::new(BRIDGE))),
    );
    let answer = run_command(&command);

    assert_status(&answer, "error");
    assert_reason(&answer, "request_too_large");
    #[cfg(unix)]
    assert_eq!(
        fixture.connection_count(),
        0,
        "the oversized request reached the host"
    );
}

#[cfg(unix)]
#[test]
fn a_request_id_is_used_once() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("duplicate");
    let state_dir = scratch.path.join("state");

    let fixture = host::Fixture::start(scratch.path.join("host.sock"), |_request| {
        host::Answer::Reply {
            status: "ok".to_string(),
            result: json!({"items": []}),
        }
    });
    let socket = Some(fixture.path.as_path());

    let first = ask(socket, &state_dir, &request("r-1", "files.list", json!({})));
    assert_status(&first, "ok");

    let second = ask(socket, &state_dir, &request("r-1", "files.list", json!({})));
    assert_status(&second, "error");
    assert_reason(&second, "duplicate_request_id");
    assert_eq!(
        fixture.connection_count(),
        1,
        "the duplicate request reached the host"
    );
}

#[cfg(unix)]
#[test]
fn an_approval_the_user_refuses_is_answered_denied() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("denied");
    let state_dir = scratch.path.join("state");

    let fixture = host::Fixture::start(scratch.path.join("host.sock"), |request| {
        if request["approval_token"].is_string() {
            host::Answer::Failure {
                status: "denied".to_string(),
                reason: "user_refused".to_string(),
                message: "the user refused the request".to_string(),
            }
        } else {
            host::Answer::Reply {
                status: "approval_required".to_string(),
                result: json!({
                    "approval_token": "token-0123456789abcdef",
                    "review": {"summary": "reads the photo library"},
                }),
            }
        }
    });
    let socket = Some(fixture.path.as_path());

    let pending = ask(
        socket,
        &state_dir,
        &request("r-1", "photos.list", json!({"limit": 1})),
    );
    assert_status(&pending, "approval_required");
    let token = pending["result"]["approval_token"]
        .as_str()
        .expect("the answer carries a token")
        .to_string();

    // The follow-up request carries a fresh request id, the same capability
    // and input, and the token.
    let follow_up = json!({
        "version": 1,
        "request_id": "r-2",
        "capability": "photos.list",
        "input": {"limit": 1},
        "approval_token": token,
    })
    .to_string();
    let answer = ask(socket, &state_dir, &follow_up);

    assert_status(&answer, "denied");
    assert_eq!(answer["request_id"], "r-2");

    // The host received both requests, and the follow-up carried the token.
    #[cfg(unix)]
    {
        let requests = fixture.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["request_id"], "r-1");
        assert!(requests[0]["approval_token"].is_null());
        assert_eq!(requests[1]["request_id"], "r-2");
        assert_eq!(requests[1]["approval_token"], token);
    }
}

#[cfg(unix)]
#[test]
fn a_cancelled_request_is_answered_cancelled() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("cancelled");
    let state_dir = scratch.path.join("state");

    let fixture = host::Fixture::start(scratch.path.join("host.sock"), |_request| {
        host::Answer::Failure {
            status: "cancelled".to_string(),
            reason: "cancelled".to_string(),
            message: "the user cancelled the request".to_string(),
        }
    });
    let socket = Some(fixture.path.as_path());

    let answer = ask(socket, &state_dir, &request("r-1", "files.list", json!({})));

    assert_status(&answer, "cancelled");
    assert_reason(&answer, "cancelled");
}

#[cfg(unix)]
#[test]
fn a_request_the_host_ignores_times_out() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("timeout");
    let state_dir = scratch.path.join("state");

    let fixture = host::Fixture::start(scratch.path.join("host.sock"), |_request| {
        host::Answer::Silent
    });
    let socket = Some(fixture.path.as_path());

    let line = json!({
        "version": 1,
        "request_id": "r-1",
        "capability": "files.list",
        "input": {},
        "timeout_ms": 500,
    })
    .to_string();

    let started = Instant::now();
    let answer = ask(socket, &state_dir, &line);
    let elapsed = started.elapsed();

    assert_status(&answer, "error");
    assert_reason(&answer, "timeout");
    assert!(
        elapsed < std::time::Duration::from_secs(30),
        "the request did not stop at its deadline: {elapsed:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_host_that_crashes_is_answered_error() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("crash");
    let state_dir = scratch.path.join("state");

    let fixture = host::Fixture::start(scratch.path.join("host.sock"), |_request| {
        host::Answer::Crash
    });
    let socket = Some(fixture.path.as_path());

    let answer = ask(socket, &state_dir, &request("r-1", "files.list", json!({})));

    assert_status(&answer, "error");
    assert_reason(&answer, "host_crashed");
    assert_eq!(
        fixture.connection_count(),
        1,
        "the crashed request was dispatched again"
    );
}

#[cfg(unix)]
#[test]
fn a_permission_the_host_withholds_is_answered_unavailable() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("permission");
    let state_dir = scratch.path.join("state");

    let fixture = host::Fixture::start(scratch.path.join("host.sock"), |_request| {
        host::Answer::Failure {
            status: "unavailable".to_string(),
            reason: "permission_denied".to_string(),
            message: "the host does not grant this capability".to_string(),
        }
    });
    let socket = Some(fixture.path.as_path());

    let answer = ask(socket, &state_dir, &request("r-1", "files.list", json!({})));

    assert_status(&answer, "unavailable");
    assert_reason(&answer, "permission_denied");
}

#[test]
fn a_request_that_is_not_text_is_refused() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("not-text");
    let state_dir = scratch.path.join("state");

    // Bytes that are not UTF-8 are a malformed request, not a request with
    // replacement characters in it.
    let command = format!(
        "export LEG_BRIDGE_STATE_DIR={}; printf '\\xff\\xfe\\n' | {}",
        shell_quote(&state_dir.to_string_lossy()),
        shell_quote(&shell_path(Path::new(BRIDGE))),
    );
    let answer = run_command(&command);

    assert_status(&answer, "error");
    assert_reason(&answer, "malformed_request");
}

#[test]
fn a_guest_without_a_host_is_answered_unavailable() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("unavailable");
    let state_dir = scratch.path.join("state");

    // No host socket is configured, so the bridge has no transport.
    let answer = ask(None, &state_dir, &request("r-1", "files.list", json!({})));

    assert_status(&answer, "unavailable");
    assert_reason(&answer, "no_host_transport");
}

#[cfg(unix)]
#[test]
fn a_host_that_is_not_listening_is_answered_unavailable() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("absent-host");
    let state_dir = scratch.path.join("state");

    // The socket is configured, but nothing listens on it.
    let socket = scratch.path.join("absent.sock");
    let answer = ask(
        Some(&socket),
        &state_dir,
        &request("r-1", "files.list", json!({})),
    );

    assert_status(&answer, "unavailable");
    assert_reason(&answer, "host_unreachable");
}

#[cfg(unix)]
#[test]
fn a_host_that_sends_a_huge_frame_is_refused() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("huge-frame");
    let state_dir = scratch.path.join("state");

    let fixture = host::Fixture::start(scratch.path.join("host.sock"), |_request| {
        // A frame that is over the limit, ended in one piece.
        let mut bytes = vec![b'x'; 70 * 1024];
        bytes.push(b'\n');
        host::Answer::Raw(bytes)
    });
    let socket = Some(fixture.path.as_path());

    let answer = ask(socket, &state_dir, &request("r-1", "files.list", json!({})));

    assert_status(&answer, "error");
    assert_reason(&answer, "host_protocol_violation");
    assert_eq!(
        fixture.connection_count(),
        1,
        "the oversized frame was dispatched again"
    );
}

#[cfg(unix)]
#[test]
fn a_host_that_sends_a_frame_that_is_not_text_is_refused() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("frame-not-text");
    let state_dir = scratch.path.join("state");

    let fixture = host::Fixture::start(scratch.path.join("host.sock"), |_request| {
        host::Answer::Raw(vec![0xff, 0xfe, b'\n'])
    });
    let socket = Some(fixture.path.as_path());

    let answer = ask(socket, &state_dir, &request("r-1", "files.list", json!({})));

    assert_status(&answer, "error");
    assert_reason(&answer, "host_crashed");
}

#[cfg(unix)]
#[test]
fn a_host_that_asks_for_an_approval_without_a_summary_is_refused() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("no-review");
    let state_dir = scratch.path.join("state");

    let fixture = host::Fixture::start(scratch.path.join("host.sock"), |_request| {
        host::Answer::Reply {
            status: "approval_required".to_string(),
            result: json!({"approval_token": "token-0123456789abcdef"}),
        }
    });
    let socket = Some(fixture.path.as_path());

    let answer = ask(socket, &state_dir, &request("r-1", "files.list", json!({})));

    assert_status(&answer, "error");
    assert_reason(&answer, "host_protocol_violation");
}

#[test]
fn a_guest_with_a_ledger_it_cannot_read_is_refused() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("foreign-ledger");
    let state_dir = scratch.path.join("state");
    fs::create_dir_all(&state_dir).expect("create the state directory");
    fs::write(
        state_dir.join("state.json"),
        r#"{"schema":"somebody.elses.state/v9","requests":{}}"#,
    )
    .expect("write the foreign ledger");

    // The ledger is not the file the bridge wrote, so the bridge refuses it
    // rather than reading it as its own.
    let answer = ask(None, &state_dir, &request("r-1", "files.list", json!({})));

    assert_status(&answer, "error");
    assert_reason(&answer, "state_unavailable");
    // The failure happened before the request was dispatched, but the caller
    // still learns which request failed.
    assert_eq!(answer["request_id"], "r-1");
}

#[cfg(unix)]
#[test]
fn the_bridge_keeps_the_request_values_out_of_its_diagnostics() {
    if !bash_available() {
        return;
    }
    let scratch = scratch("secrets");
    let state_dir = scratch.path.join("state");

    let fixture = host::Fixture::start(scratch.path.join("host.sock"), |_request| {
        host::Answer::Reply {
            status: "approval_required".to_string(),
            result: json!({
                "approval_token": "token-0123456789abcdef",
                "review": {"summary": "reads the photo library"},
            }),
        }
    });
    let socket = Some(fixture.path.as_path());

    let secret = "s3cr3t-photo-contents";
    let answer = ask(
        socket,
        &state_dir,
        &request(
            "r-1",
            "shortcuts.invoke",
            json!({"name": "morning", "input": {"photo": secret}}),
        ),
    );
    assert_status(&answer, "approval_required");

    let audit = fs::read_to_string(state_dir.join("audit.log")).expect("the audit summary");
    assert!(audit.contains("r-1"));
    assert!(
        !audit.contains(secret),
        "the audit summary carried a request value: {audit}"
    );
    assert!(
        !audit.contains("morning"),
        "the audit summary carried a request value: {audit}"
    );
}
