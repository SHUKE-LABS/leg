//! The guest side of the Android transport.
//!
//! The test plays the host app: it listens on a loopback port, proves the
//! pairing secret, and sends or takes the bytes of a file. The bridge runs as
//! the `leg-bridge` command, in a home directory of its own.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use leg::bridge::protocol::{hex, sha256, sha256_hex};
use serde_json::{Value, json};

const SECRET: [u8; 32] = [0x42; 32];
const COPY_ID: &str = "0123456789abcdef0123456789abcdef";

fn proof(secret: &[u8; 32], sender: &str, index: u64, challenge: &str, body: &str) -> String {
    let pad = |byte: u8| -> Vec<u8> {
        (0..64)
            .map(|at| byte ^ secret.get(at).copied().unwrap_or(0))
            .collect()
    };
    let message = format!("{sender}:{index}\n{challenge}\n{body}");
    let inner = sha256(&[pad(0x36), message.into_bytes()].concat());
    hex(&sha256(&[pad(0x5c), inner.to_vec()].concat()))
}

/// One connection, seen from the host.
struct Connection {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    secret: [u8; 32],
    challenge: String,
    sent: u64,
    received: u64,
}

impl Connection {
    /// Reads a line of the guest and checks its proof.
    fn line(&mut self) -> Value {
        let mut line = String::new();
        self.reader.read_line(&mut line).expect("a guest line");
        let (claimed, body) = line.trim_end().split_once(' ').expect("a proof and a body");
        let expected = proof(&SECRET, "guest", self.received, &self.challenge, body);
        assert_eq!(claimed, expected, "the guest proves the secret");
        self.received += 1;
        serde_json::from_str(body).expect("a JSON body")
    }

    /// Sends a line with the proof of this host.
    fn send(&mut self, body: &Value) {
        let body = body.to_string();
        let proof = proof(&self.secret, "host", self.sent, &self.challenge, &body);
        self.sent += 1;
        let _ = self
            .writer
            .write_all(format!("{proof} {body}\n").as_bytes());
    }

    /// Answers the request of `frame`.
    fn reply(&mut self, frame: &Value, status: &str, result: Value) {
        self.send(&json!({"reply": {
            "version": 1, "nonce": frame["nonce"], "request_id": frame["request_id"],
            "status": status, "result": result, "error": null,
        }}));
    }

    /// Answers the request of `frame` with a failure.
    fn fail(&mut self, frame: &Value, status: &str, reason: &str) {
        self.send(&json!({"reply": {
            "version": 1, "nonce": frame["nonce"], "request_id": frame["request_id"],
            "status": status, "result": null, "error": {"reason": reason, "message": "gone"},
        }}));
    }

    /// Announces a file and sends `bytes` of it, in pieces.
    fn download(&mut self, name: &str, size: u64, bytes: &[u8]) {
        self.send(&json!({"download": {"copy_id": COPY_ID, "name": name, "size_bytes": size}}));
        for piece in bytes.chunks(100_000) {
            self.piece(piece.len() as u32, piece);
        }
    }

    /// Sends a piece of a file behind the length `length`.
    fn piece(&mut self, length: u32, bytes: &[u8]) {
        let _ = self.writer.write_all(&length.to_be_bytes());
        let _ = self.writer.write_all(bytes);
    }

    /// Waits until the guest closes the connection.
    fn closed(&mut self) {
        let _ = self.reader.read_to_end(&mut Vec::new());
    }
}

/// A paired guest and the host that answers it.
struct Guest {
    home: PathBuf,
    connections: Arc<AtomicUsize>,
    calls: AtomicUsize,
}

impl Drop for Guest {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

impl Guest {
    /// Starts a host that proves `secret` and runs `serve` for every request.
    fn with_secret(
        secret: [u8; 32],
        serve: impl Fn(&mut Connection, Value) + Send + 'static,
    ) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let home = std::env::temp_dir().join(format!(
            "leg-loopback-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&home).expect("create the home directory");
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind a loopback port");
        let port = listener.local_addr().expect("the port").port();
        fs::write(
            home.join("pairing"),
            format!("leg1-{port}-{}\n", hex(&SECRET)),
        )
        .expect("write the pairing code");
        let connections = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&connections);
        // The thread ends with the test process.
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut writer = stream.expect("a connection");
                count.fetch_add(1, Ordering::Relaxed);
                let challenge = sha256_hex(b"a challenge");
                let hello = json!({"leg_bridge": 1, "challenge": challenge});
                let _ = writer.write_all(format!("{hello}\n").as_bytes());
                let mut connection = Connection {
                    reader: BufReader::new(writer.try_clone().expect("clone the socket")),
                    writer,
                    secret,
                    challenge,
                    sent: 0,
                    received: 0,
                };
                let envelope = connection.line();
                serve(&mut connection, envelope);
            }
        });
        Self {
            home,
            connections,
            calls: AtomicUsize::new(0),
        }
    }

    fn new(serve: impl Fn(&mut Connection, Value) + Send + 'static) -> Self {
        Self::with_secret(SECRET, serve)
    }

    fn root(&self) -> PathBuf {
        self.home.join(".local/share/leg/bridge")
    }

    /// Writes a managed copy the way an import would.
    fn put(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let directory = self.root().join(COPY_ID);
        fs::create_dir_all(&directory).expect("create the copy directory");
        fs::write(directory.join(name), bytes).expect("write the copy");
        directory.join(name)
    }

    /// Everything under the managed root.
    fn copies(&self) -> Vec<String> {
        fs::read_dir(self.root()).map_or_else(
            |_| Vec::new(),
            |entries| {
                entries
                    .map(|entry| entry.expect("an entry").file_name().into_string().unwrap())
                    .collect()
            },
        )
    }

    fn start(&self, capability: &str, input: &Value, token: Option<&str>, timeout: u64) -> Child {
        let call = self.calls.fetch_add(1, Ordering::Relaxed);
        let mut request = json!({
            "version": 1, "request_id": format!("r-{call}"), "capability": capability,
            "input": input, "timeout_ms": timeout,
        });
        if let Some(token) = token {
            request["approval_token"] = json!(token);
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_leg-bridge"))
            .env_remove("LEG_BRIDGE_HOST_SOCKET")
            .env("LEG_BRIDGE_HOST_PAIRING", self.home.join("pairing"))
            .env("LEG_BRIDGE_STATE_DIR", self.home.join("state"))
            .env("HOME", &self.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start leg-bridge");
        let mut stdin = child.stdin.take().expect("the standard input");
        writeln!(stdin, "{request}").expect("send the request");
        child
    }

    fn ask(&self, capability: &str, input: &Value, token: Option<&str>) -> Value {
        answer(self.start(capability, input, token, 10_000))
    }

    /// Runs `media.export` with the approval the host gives.
    fn export_media(&self) -> Value {
        let token = self.approve("media.export", &media_export());
        self.ask("media.export", &media_export(), Some(&token))
    }

    /// Runs the preview and returns its token.
    fn approve(&self, capability: &str, input: &Value) -> String {
        let preview = self.ask(capability, input, None);
        assert_eq!(preview["status"], "approval_required", "{preview}");
        preview["result"]["approval_token"]
            .as_str()
            .expect("a token")
            .to_string()
    }
}

fn answer(child: Child) -> Value {
    let output = child.wait_with_output().expect("the bridge ran");
    serde_json::from_slice(&output.stdout).expect("the answer is JSON")
}

fn media_export() -> Value {
    json!({"asset_id": "a-1", "destination": "guest_workspace"})
}

fn file_export() -> Value {
    json!({"copy_id": COPY_ID, "relative_path": format!("{COPY_ID}/clip.mp4"),
           "destination": "files_picker"})
}

fn media_result(name: &str, bytes: &[u8]) -> Value {
    json!({"authorization": "full", "copy_id": COPY_ID, "relative_path": format!("{COPY_ID}/{name}"),
           "name": name, "media_type": "video", "size_bytes": bytes.len(), "sha256": sha256_hex(bytes)})
}

/// Answers a preview, and runs `serve` for a request with a token.
fn approved(
    serve: impl Fn(&mut Connection, &Value) + Send + 'static,
) -> impl Fn(&mut Connection, Value) + Send + 'static {
    move |connection, envelope| {
        let frame = &envelope["frame"];
        if frame["approval_token"].is_null() {
            // Every token is a new one, as a used token is refused.
            let token = format!("token-0123456789-{}", frame["request_id"].as_str().unwrap());
            let review = json!({"operation": "copy"});
            connection.reply(
                frame,
                "approval_required",
                json!({"approval_token": token, "review": review}),
            );
        } else {
            serve(connection, frame);
        }
    }
}

fn assert_failure(answer: &Value, status: &str, reason: &str) {
    assert_eq!(answer["status"], status, "{answer}");
    assert_eq!(answer["error"]["reason"], reason, "{answer}");
}

/// More than one chunk, and no multiple of a chunk.
fn content() -> Vec<u8> {
    (0..300_001u32).map(|at| (at % 251) as u8).collect()
}

#[test]
fn a_search_crosses_the_paired_connection() {
    let (sender, envelopes) = mpsc::channel();
    let guest = Guest::new(move |connection, envelope| {
        let asset = json!({"asset_id": "a-1", "media_type": "video", "duration_ms": 9000,
            "created_at": "2026-01-02T03:04:05Z", "width": 640, "height": 480,
            "size_bytes": 5_000_000_000u64});
        let result = json!({"authorization": "limited", "assets": [asset], "truncated": false});
        connection.reply(&envelope["frame"], "ok", result);
        sender.send(envelope).unwrap();
    });
    let input = json!({"filter": {"media_type": "video"}, "sort": "duration_desc"});
    let answer = guest.ask("media.search", &input, None);
    assert_eq!(answer["status"], "ok", "{answer}");
    assert_eq!(answer["result"]["assets"][0]["asset_id"], "a-1");
    let envelope = envelopes.recv().unwrap();
    assert_eq!(envelope["upload_bytes"], Value::Null);
    assert_eq!(envelope["frame"]["version"], 1);
}

#[test]
fn an_approved_export_is_committed_whole() {
    let guest = Guest::new(approved(|connection, frame| {
        let bytes = content();
        connection.download("clip.mp4", bytes.len() as u64, &bytes);
        connection.reply(frame, "ok", media_result("clip.mp4", &bytes));
    }));
    // A bridge that was killed left this behind.
    fs::create_dir_all(guest.root().join(".staging-dead")).unwrap();
    let answer = guest.export_media();
    assert_eq!(answer["status"], "ok", "{answer}");
    let path = guest
        .root()
        .join(answer["result"]["relative_path"].as_str().unwrap());
    assert_eq!(fs::read(path).unwrap(), content());
    assert_eq!(guest.copies(), [COPY_ID]);
}

#[test]
fn a_transfer_that_breaks_leaves_nothing() {
    type Serve = fn(&mut Connection, &Value);
    let cases: [(&str, Serve, &str, &str); 10] = [
        (
            "truncated",
            |connection, _| connection.download("clip.mp4", 1000, &[1; 400]),
            "error",
            "host_crashed",
        ),
        (
            "oversized",
            |connection, _| connection.download("clip.mp4", 268_435_457, &[]),
            "error",
            "host_protocol_violation",
        ),
        (
            "an unsafe name",
            |connection, _| connection.download("../clip.mp4", 1, &[1]),
            "error",
            "host_protocol_violation",
        ),
        (
            "another digest",
            |connection, frame| {
                connection.download("clip.mp4", 4, b"1234");
                connection.reply(frame, "ok", media_result("clip.mp4", b"1235"));
            },
            "error",
            "host_protocol_violation",
        ),
        (
            "a host path in the result",
            |connection, frame| {
                connection.download("clip.mp4", 4, b"1234");
                let mut result = media_result("clip.mp4", b"1234");
                result["uri"] = json!("content://media/external/video/media/1");
                connection.reply(frame, "ok", result);
            },
            "error",
            "host_protocol_violation",
        ),
        (
            "ok without a file",
            |connection, frame| connection.reply(frame, "ok", media_result("clip.mp4", b"1234")),
            "error",
            "host_protocol_violation",
        ),
        (
            "a second file",
            |connection, _| {
                connection.download("clip.mp4", 4, b"1234");
                connection.download("clip.mp4", 4, b"1234");
            },
            "error",
            "host_protocol_violation",
        ),
        (
            "refused after the bytes",
            |connection, frame| {
                connection.download("clip.mp4", 4, b"1234");
                connection.fail(frame, "unavailable", "permission_revoked");
            },
            "unavailable",
            "permission_revoked",
        ),
        (
            "ended by the host in the middle",
            |connection, frame| {
                connection.download("clip.mp4", 1000, &[1; 400]);
                connection.piece(0, &[]);
                connection.fail(frame, "error", "timeout");
            },
            "error",
            "timeout",
        ),
        (
            "a piece past the end",
            |connection, _| {
                connection.download("clip.mp4", 1000, &[1; 400]);
                connection.piece(601, &[1; 601]);
            },
            "error",
            "host_protocol_violation",
        ),
    ];
    for (name, serve, status, reason) in cases {
        let guest = Guest::new(approved(serve));
        let answer = guest.export_media();
        eprintln!("{name}: {answer}");
        assert_failure(&answer, status, reason);
        assert!(guest.copies().is_empty(), "{name}: {:?}", guest.copies());
    }
}

#[test]
fn an_import_result_never_names_a_host_path() {
    let good = json!({"copy_id": COPY_ID, "relative_path": format!("{COPY_ID}/a.txt"),
        "name": "a.txt", "content_type": "text/plain", "size_bytes": 1, "sha256": sha256_hex(b"1")});
    for (field, value) in [
        ("name", "content://com.android.providers/1"),
        ("name", "/data/user/0/app/cache/a.txt"),
        ("relative_path", "/storage/emulated/0/a.txt"),
        ("uri", "content://com.android.providers/1"),
    ] {
        let mut result = good.clone();
        result[field] = json!(value);
        let guest = Guest::new(move |connection, envelope| {
            connection.download("a.txt", 1, b"1");
            connection.reply(&envelope["frame"], "ok", result.clone());
        });
        let answer = guest.ask(
            "files.import",
            &json!({"destination": "guest_workspace"}),
            None,
        );
        assert_failure(&answer, "error", "host_protocol_violation");
        assert!(guest.copies().is_empty());
    }
    let guest = Guest::new(move |connection, envelope| {
        connection.download("a.txt", 1, b"1");
        connection.reply(&envelope["frame"], "ok", good.clone());
    });
    let answer = guest.ask(
        "files.import",
        &json!({"destination": "guest_workspace"}),
        None,
    );
    assert_eq!(answer["status"], "ok", "{answer}");
}

/// The Android host refuses a frame with more than 30 seconds.
#[test]
fn a_picker_request_sends_no_more_than_the_android_host_takes() {
    let (sender, sent) = mpsc::channel();
    let guest = Guest::new(move |connection, envelope| {
        let frame = &envelope["frame"];
        sender.send(frame["timeout_ms"].as_u64()).unwrap();
        connection.fail(frame, "cancelled", "cancelled");
    });
    let import = json!({"destination": "guest_workspace"});
    let child = guest.start("files.import", &import, None, 300_000);
    assert_failure(&answer(child), "cancelled", "cancelled");
    let sent = sent.recv().unwrap().expect("the frame carries a deadline");
    assert!(
        (20_000..=30_000).contains(&sent),
        "the frame carries {sent}"
    );
}

#[test]
fn an_existing_copy_is_not_replaced() {
    let guest = Guest::new(approved(|connection, frame| {
        connection.download("clip.mp4", 3, b"new");
        connection.reply(frame, "ok", media_result("clip.mp4", b"new"));
    }));
    let path = guest.put("clip.mp4", b"old");
    assert_failure(&guest.export_media(), "denied", "duplicate_destination");
    assert_eq!(fs::read(path).unwrap(), b"old");
    assert_eq!(guest.copies(), [COPY_ID]);
}

#[test]
fn a_host_without_the_secret_is_refused() {
    let guest = Guest::with_secret([1; 32], |connection, envelope| {
        connection.reply(&envelope["frame"], "ok", json!({}));
    });
    let answer = guest.ask(
        "files.import",
        &json!({"destination": "guest_workspace"}),
        None,
    );
    assert_failure(&answer, "error", "host_protocol_violation");
}

#[test]
fn a_preview_takes_no_file() {
    let guest = Guest::new(|connection, _| {
        connection.download("clip.mp4", 4, b"1234");
        connection.closed();
    });
    let answer = guest.ask("media.export", &media_export(), None);
    assert_failure(&answer, "error", "host_protocol_violation");
    assert!(guest.copies().is_empty());
}

/// The Android host moves the bytes after the approval, so it never runs a
/// request without one.
#[test]
fn a_preview_the_host_runs_is_a_protocol_violation() {
    let bytes = b"1234";
    let file_result = json!({"export_id": "e-1", "name": "clip.mp4", "content_type": "video/mp4",
                             "size_bytes": bytes.len(), "sha256": sha256_hex(bytes)});
    let cases = [
        ("files.export", file_export(), file_result),
        (
            "media.export",
            media_export(),
            media_result("clip.mp4", bytes),
        ),
    ];
    for (capability, input, result) in cases {
        let guest = Guest::new(move |connection, envelope| {
            connection.reply(&envelope["frame"], "ok", result.clone());
        });
        guest.put("clip.mp4", bytes);
        let answer = guest.ask(capability, &input, None);
        assert_failure(&answer, "error", "host_protocol_violation");
        assert_eq!(
            answer["error"]["message"],
            "the host ran a capability that needs an approval without one"
        );
        assert!(answer["result"].is_null(), "{capability}");
    }
}

#[test]
fn an_exported_copy_reaches_the_host_whole() {
    let (sender, received) = mpsc::channel();
    let guest = Guest::new(approved(move |connection, frame| {
        connection.send(&json!({"upload": {}}));
        let mut bytes = vec![0; content().len()];
        connection.reader.read_exact(&mut bytes).unwrap();
        let trailer = connection.line();
        connection.reply(
            frame,
            "ok",
            json!({"export_id": "e-1", "name": "clip.mp4", "content_type": "video/mp4",
                   "size_bytes": bytes.len(), "sha256": trailer["sha256"]}),
        );
        sender.send((bytes, trailer)).unwrap();
    }));
    guest.put("clip.mp4", &content());
    let token = guest.approve("files.export", &file_export());
    let answer = guest.ask("files.export", &file_export(), Some(&token));
    assert_eq!(answer["status"], "ok", "{answer}");
    let (bytes, trailer) = received.recv().unwrap();
    assert_eq!(bytes, content());
    assert_eq!(trailer["sha256"], sha256_hex(&content()));
}

#[test]
fn an_answer_in_the_middle_of_an_upload_is_read() {
    let guest = Guest::new(approved(|connection, frame| {
        connection.send(&json!({"upload": {}}));
        connection.reader.read_exact(&mut [0; 1000]).unwrap();
        connection.fail(frame, "error", "timeout");
        connection.closed();
    }));
    // More than the socket holds, so the guest is still sending.
    guest.put("clip.mp4", &vec![7; 32 << 20]);
    let token = guest.approve("files.export", &file_export());
    let answer = guest.ask("files.export", &file_export(), Some(&token));
    assert_failure(&answer, "error", "timeout");
    // The bridge says "gone" only when it read the answer of the host.
    assert_eq!(answer["error"]["message"], "gone", "{answer}");
}

#[test]
fn an_export_of_anything_else_never_reaches_the_host() {
    let guest = Guest::new(|_, _| {});
    let refused = |case: &str, status: &str, reason: &str| {
        let answer = guest.ask("files.export", &file_export(), None);
        eprintln!("{case}: {answer}");
        assert_failure(&answer, status, reason);
    };
    refused("missing", "denied", "invalid_selection");

    let path = guest.put("clip.mp4", b"1");
    fs::remove_file(&path).unwrap();
    symlink("/etc/hostname", &path).unwrap();
    refused("a link", "denied", "invalid_selection");

    fs::remove_file(&path).unwrap();
    let made = Command::new("mkfifo").arg(&path).status().unwrap();
    assert!(made.success());
    refused("a pipe", "denied", "invalid_selection");

    fs::remove_file(&path).unwrap();
    fs::File::create(&path)
        .unwrap()
        .set_len(268_435_457)
        .unwrap();
    refused("too large", "error", "size_limit");

    let directory = path.parent().unwrap();
    let elsewhere = guest.home.join("elsewhere");
    fs::remove_file(&path).unwrap();
    fs::rename(directory, &elsewhere).unwrap();
    fs::write(elsewhere.join("clip.mp4"), b"1").unwrap();
    symlink(&elsewhere, directory).unwrap();
    refused("a linked directory", "denied", "invalid_selection");

    assert_eq!(guest.connections.load(Ordering::Relaxed), 0);
}

/// Starts an export that stalls in the middle of the file.
fn stalled(timeout: u64) -> (Guest, Child) {
    let (sender, started) = mpsc::channel();
    let guest = Guest::new(approved(move |connection, _| {
        connection.download("clip.mp4", 1000, &[1; 400]);
        sender.send(()).unwrap();
        connection.closed();
    }));
    let token = guest.approve("media.export", &media_export());
    let child = guest.start("media.export", &media_export(), Some(&token), timeout);
    started.recv().unwrap();
    // The staging directory is there while the file is on its way.
    let deadline = Instant::now() + Duration::from_secs(5);
    while guest.copies().is_empty() {
        assert!(Instant::now() < deadline, "the transfer did not start");
        thread::sleep(Duration::from_millis(5));
    }
    (guest, child)
}

#[test]
fn a_cancelled_transfer_leaves_nothing() {
    let (guest, child) = stalled(20_000);
    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    assert_failure(&answer(child), "cancelled", "cancelled");
    assert!(guest.copies().is_empty());
}

#[test]
fn a_transfer_past_the_deadline_leaves_nothing() {
    let (guest, child) = stalled(1_500);
    assert_failure(&answer(child), "error", "timeout");
    assert!(guest.copies().is_empty());
}

#[test]
fn a_guest_without_a_host_is_unavailable() {
    let guest = Guest::new(|_, _| {});
    let import = json!({"destination": "guest_workspace"});
    let pairing = guest.home.join("pairing");

    // A port that nobody serves: it was free a moment ago.
    let port = TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .unwrap()
        .port();
    fs::write(&pairing, format!("leg1-{port}-{}", hex(&SECRET))).unwrap();
    assert_failure(
        &guest.ask("files.import", &import, None),
        "unavailable",
        "host_unreachable",
    );

    for code in [Some("not a code"), None] {
        match code {
            Some(code) => fs::write(&pairing, code).unwrap(),
            None => fs::remove_file(&pairing).unwrap(),
        }
        assert_failure(
            &guest.ask("files.import", &import, None),
            "unavailable",
            "no_host_transport",
        );
    }
    assert!(!Path::new(&guest.root()).exists());
}
