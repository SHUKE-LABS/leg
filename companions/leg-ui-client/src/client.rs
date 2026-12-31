use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak, mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use leg_user_config::{provider_file_path, read_provider_file};
use serde::Serialize;
use serde_json::{Map, Value};
use thiserror::Error;

use crate::content::ContentBlock;
use crate::protocol::{RouteSwitch, StreamDecoder, StreamEvent, StreamFailure};
use crate::resolve::{ResolveError, resolve_leg};

const START_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONTROL_LINE: usize = 64 * 1024;
const MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_DIAGNOSTIC_BYTES: usize = 64 * 1024;
static SESSION_ID_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Clone, Debug, Default)]
pub struct ClientConfig {
    /// Native `leg` path or the published `@shukelabs/leg` launcher.
    pub leg_bin: Option<PathBuf>,
    /// Companion supervisor path. By default it is beside the host executable.
    pub supervisor_bin: Option<PathBuf>,
    /// Session store override. If absent, `LEG_SESSION_DIR`, XDG, then HOME apply.
    pub session_store_dir: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub enum LegSession {
    New,
    NewWithId(String),
    Existing(String),
}

#[derive(Clone, Debug)]
pub struct TurnRequest {
    pub prompt: String,
    pub cwd: PathBuf,
    pub session: LegSession,
    /// Optional ordered content. Image blocks contain attachment identities,
    /// never paths or bytes.
    pub content: Option<Vec<ContentBlock>>,
    /// Ordered canonical context directories after the primary `cwd`. They are
    /// sent to leg as workspace context only; `cwd` stays the process cwd.
    pub additional_directories: Vec<PathBuf>,
    /// The model of this turn. leg gets it as `LEG_MODEL`, in place of the
    /// inherited one.
    pub model: Option<String>,
}

impl TurnRequest {
    pub fn new(prompt: impl Into<String>, cwd: impl Into<PathBuf>, session: LegSession) -> Self {
        Self {
            prompt: prompt.into(),
            cwd: cwd.into(),
            session,
            content: None,
            additional_directories: Vec::new(),
            model: None,
        }
    }

    pub fn new_with_content(
        prompt: impl Into<String>,
        cwd: impl Into<PathBuf>,
        session: LegSession,
        content: Vec<ContentBlock>,
    ) -> Self {
        Self {
            prompt: prompt.into(),
            cwd: cwd.into(),
            session,
            content: Some(content),
            additional_directories: Vec::new(),
            model: None,
        }
    }

    pub fn with_content(mut self, content: Vec<ContentBlock>) -> Self {
        self.content = Some(content);
        self
    }

    pub fn with_additional_directories(mut self, directories: Vec<PathBuf>) -> Self {
        self.additional_directories = directories;
        self
    }

    pub fn with_model(mut self, model: Option<String>) -> Self {
        self.model = model;
        self
    }
}

#[derive(Debug, Error)]
pub enum StartError {
    #[error(transparent)]
    Resolve(#[from] ResolveError),
    #[error("could not determine the session store: {0}")]
    SessionStore(String),
    #[error("working directory {0:?} is not an existing directory")]
    InvalidCwd(PathBuf),
    #[error("invalid session id; use only ASCII letters, digits, '-' and '_'")]
    InvalidSessionId,
    #[error(
        "the companion supervisor is unavailable at {path:?}: {message}; install leg-ui-supervisor beside the companion or set LEG_UI_SUPERVISOR_BIN"
    )]
    SupervisorUnavailable { path: PathBuf, message: String },
    #[error("session is busy: another companion turn owns it")]
    Busy,
    /// The message names its own cause; it often carries leg's `error:` line.
    #[error("{0}")]
    Supervisor(String),
    #[error("turn content contains an inline image payload; use a managed attachment ref")]
    InvalidContent,
}

#[derive(Clone, Debug, Error)]
pub enum ClientError {
    #[error("the companion supervisor stopped before reporting a result")]
    SupervisorStopped,
    #[error("the leg stream is incomplete: {0}")]
    Incomplete(String),
    #[error("invalid leg stream: {0}")]
    Protocol(#[from] StreamFailure),
    #[error("could not send Stop to the companion supervisor: {0}")]
    Stop(String),
}

#[derive(Clone, Debug)]
pub enum TurnOutcome {
    Succeeded {
        response: Value,
        capped: bool,
    },
    Failed {
        response: Option<Value>,
        message: String,
    },
    Stopped {
        response: Option<Value>,
    },
    Incomplete {
        message: String,
        forced: bool,
    },
}

#[derive(Clone, Debug, Serialize)]
struct StartRequestWire<'a> {
    kind: &'static str,
    leg_path: String,
    cwd: String,
    store_dir: String,
    prompt: &'a str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<&'a [ContentBlock]>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    additional_directories: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    session: SessionWire<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<StartAttemptWire<'a>>,
}

#[derive(Clone, Debug, Serialize)]
struct StartAttemptWire<'a> {
    draft_id: &'a str,
    token: &'a str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SessionWire<'a> {
    New { session_id: &'a str },
    Existing { session_id: &'a str },
}

enum WorkerMessage {
    Event(StreamEvent),
    Protocol(StreamFailure),
    Finished(TurnOutcome),
}

pub struct Client {
    config: ClientConfig,
}

impl Client {
    pub fn new(config: ClientConfig) -> Self {
        Self { config }
    }

    pub fn start(&self, request: TurnRequest) -> Result<TurnHandle, StartError> {
        self.start_with_attempt(request, None)
    }

    pub(crate) fn start_catalog_new(
        &self,
        request: TurnRequest,
        draft_id: &str,
        attempt_token: &str,
    ) -> Result<TurnHandle, StartError> {
        self.start_with_attempt(request, Some((draft_id, attempt_token)))
    }

    fn start_with_attempt(
        &self,
        request: TurnRequest,
        attempt: Option<(&str, &str)>,
    ) -> Result<TurnHandle, StartError> {
        if request
            .content
            .as_deref()
            .is_some_and(|content| content.iter().any(|block| !block.is_wire_safe()))
        {
            return Err(StartError::InvalidContent);
        }
        if attempt.is_some() && !matches!(&request.session, LegSession::NewWithId(_)) {
            return Err(StartError::InvalidSessionId);
        }
        let resolved = resolve_leg(self.config.leg_bin.as_deref())?;
        let store_dir = resolve_store_dir(self.config.session_store_dir.as_deref())?;
        let cwd = fs::canonicalize(&request.cwd)
            .map_err(|_| StartError::InvalidCwd(request.cwd.clone()))?;
        if !cwd.is_dir() {
            return Err(StartError::InvalidCwd(cwd));
        }
        let generated_session_id;
        let session = match &request.session {
            LegSession::New => {
                generated_session_id = new_native_session_id();
                SessionWire::New {
                    session_id: &generated_session_id,
                }
            }
            LegSession::NewWithId(id) => {
                if !safe_session_id(id) || !native_session_id(id) {
                    return Err(StartError::InvalidSessionId);
                }
                SessionWire::New { session_id: id }
            }
            LegSession::Existing(id) => {
                if !safe_session_id(id) {
                    return Err(StartError::InvalidSessionId);
                }
                SessionWire::Existing { session_id: id }
            }
        };
        let supervisor = resolve_supervisor(self.config.supervisor_bin.as_deref())?;
        let mut command = Command::new(&supervisor);
        command
            .arg("--internal-supervisor")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(|error| {
            StartError::Supervisor(format!(
                "failed to execute {}: {error}",
                supervisor.display()
            ))
        })?;
        let child_stdin = child.stdin.take().expect("supervisor stdin is piped");
        let child_stdout = child.stdout.take().expect("supervisor stdout is piped");
        let child_stderr = child.stderr.take().expect("supervisor stderr is piped");
        let stderr_thread = spawn_stderr_reader(child_stderr);

        let wire = StartRequestWire {
            kind: "start",
            leg_path: resolved.path.to_string_lossy().into_owned(),
            cwd: cwd.to_string_lossy().into_owned(),
            store_dir: store_dir.to_string_lossy().into_owned(),
            prompt: &request.prompt,
            content: request.content.as_deref(),
            additional_directories: request
                .additional_directories
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
            model: request.model.as_deref(),
            session,
            attempt: attempt.map(|(draft_id, token)| StartAttemptWire { draft_id, token }),
        };
        let mut child_stdin = child_stdin;
        serde_json::to_writer(&mut child_stdin, &wire)
            .map_err(|error| StartError::Supervisor(error.to_string()))?;
        child_stdin
            .write_all(b"\n")
            .and_then(|()| child_stdin.flush())
            .map_err(|error| StartError::Supervisor(error.to_string()))?;

        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("leg-ui-supervisor-handshake".to_string())
            .spawn(move || {
                let mut reader = BufReader::new(child_stdout);
                let mut line = Vec::new();
                let result = read_bounded_line(&mut reader, &mut line, MAX_CONTROL_LINE)
                    .map(|has_line| (has_line, line, reader));
                let _ = ack_tx.send(result);
            })
            .map_err(|error| StartError::Supervisor(error.to_string()))?;

        let (has_line, ack_line, reader) = match ack_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => {
                disconnect_supervisor_for_cleanup(child_stdin, child, stderr_thread);
                return Err(StartError::Supervisor(format!(
                    "could not read supervisor startup: {error}; the supervisor was disconnected so it can clean up any owned child"
                )));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                disconnect_supervisor_for_cleanup(child_stdin, child, stderr_thread);
                return Err(StartError::Supervisor(
                    "supervisor startup timed out; its control pipe was closed so it can clean up any owned child"
                        .to_string(),
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                disconnect_supervisor_for_cleanup(child_stdin, child, stderr_thread);
                return Err(StartError::Supervisor(
                    "supervisor startup reader stopped; its control pipe was closed so it can clean up any owned child"
                        .to_string(),
                ));
            }
        };
        if !has_line {
            let status = child.wait().ok();
            let stderr = join_stderr(stderr_thread);
            return Err(StartError::Supervisor(supervisor_startup_failure_message(
                &status, &stderr,
            )));
        }
        let ack: Value = serde_json::from_slice(&ack_line)
            .map_err(|_| StartError::Supervisor("invalid startup response".to_string()))?;
        match ack.get("_supervisor").and_then(Value::as_str) {
            Some("ready") => {}
            Some("busy") => {
                drop(child_stdin);
                let _ = child.wait();
                let _ = stderr_thread.join();
                return Err(StartError::Busy);
            }
            Some("error") => {
                let message = ack
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("supervisor setup failed");
                drop(child_stdin);
                let _ = child.wait();
                let stderr = redacted_text(&join_stderr(stderr_thread));
                let message = if stderr.is_empty() {
                    message.to_string()
                } else {
                    format!("{message}; {stderr}")
                };
                return Err(StartError::Supervisor(bounded_text(&message)));
            }
            _ => {
                disconnect_supervisor_for_cleanup(child_stdin, child, stderr_thread);
                return Err(StartError::Supervisor(
                    "invalid supervisor startup response; the supervisor was disconnected so it can clean up any owned child"
                        .to_string(),
                ));
            }
        }

        let control = Arc::new(Mutex::new(Some(child_stdin)));
        let weak_control = Arc::downgrade(&control);
        let (message_tx, message_rx) = mpsc::channel();
        let stop_requested = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicBool::new(true));
        let worker_stop_requested = Arc::clone(&stop_requested);
        thread::Builder::new()
            .name("leg-ui-turn-reader".to_string())
            .spawn(move || {
                watch_supervisor(
                    child,
                    reader,
                    stderr_thread,
                    message_tx,
                    weak_control,
                    worker_stop_requested,
                );
            })
            .map_err(|error| StartError::Supervisor(error.to_string()))?;

        Ok(TurnHandle {
            control,
            messages: message_rx,
            pending: VecDeque::new(),
            finished: None,
            protocol_error: None,
            stop_requested,
            active,
        })
    }
}

pub struct TurnHandle {
    control: Arc<Mutex<Option<ChildStdin>>>,
    messages: mpsc::Receiver<WorkerMessage>,
    pending: VecDeque<StreamEvent>,
    finished: Option<TurnOutcome>,
    protocol_error: Option<StreamFailure>,
    stop_requested: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
}

#[derive(Clone)]
pub struct TurnStopHandle {
    control: Arc<Mutex<Option<ChildStdin>>>,
    stop_requested: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
}

impl TurnStopHandle {
    /// Requests interruption without needing access to the stream reader.
    pub fn stop(&self) -> Result<(), ClientError> {
        if !self.active.load(Ordering::Acquire) {
            return Ok(());
        }
        if self.stop_requested.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        send_control(&self.control, "stop").map_err(ClientError::Stop)
    }
}

impl TurnHandle {
    pub fn stop_handle(&self) -> TurnStopHandle {
        TurnStopHandle {
            control: Arc::clone(&self.control),
            stop_requested: Arc::clone(&self.stop_requested),
            active: Arc::clone(&self.active),
        }
    }

    /// Waits for the next validated stream event. `None` means the turn ended.
    pub fn observe(&mut self) -> Result<Option<StreamEvent>, ClientError> {
        if let Some(event) = self.pending.pop_front() {
            return Ok(Some(event));
        }
        if let Some(error) = self.protocol_error.clone() {
            return Err(ClientError::Protocol(error));
        }
        if self.finished.is_some() {
            return Ok(None);
        }
        match self.messages.recv() {
            Ok(WorkerMessage::Event(event)) => Ok(Some(event)),
            Ok(WorkerMessage::Protocol(error)) => {
                self.protocol_error = Some(error.clone());
                Err(ClientError::Protocol(error))
            }
            Ok(WorkerMessage::Finished(outcome)) => {
                self.active.store(false, Ordering::Release);
                self.finished = Some(outcome);
                Ok(None)
            }
            Err(_) => {
                self.active.store(false, Ordering::Release);
                Err(ClientError::SupervisorStopped)
            }
        }
    }

    /// Requests interruption. Call `wait` to collect the final distinct outcome.
    pub fn stop(&mut self) -> Result<(), ClientError> {
        self.stop_handle().stop()
    }

    /// Waits for process cleanup and returns the authoritative terminal outcome.
    /// Stream events not previously observed remain available through `observe`.
    pub fn wait(&mut self) -> Result<TurnOutcome, ClientError> {
        if let Some(outcome) = &self.finished {
            return Ok(outcome.clone());
        }
        loop {
            match self.messages.recv() {
                Ok(WorkerMessage::Event(event)) => self.pending.push_back(event),
                Ok(WorkerMessage::Protocol(error)) => self.protocol_error = Some(error),
                Ok(WorkerMessage::Finished(outcome)) => {
                    self.active.store(false, Ordering::Release);
                    self.finished = Some(outcome.clone());
                    return Ok(outcome);
                }
                Err(_) => {
                    self.active.store(false, Ordering::Release);
                    return Err(ClientError::Incomplete(
                        "supervisor message channel closed before a result".to_string(),
                    ));
                }
            }
        }
    }
}

impl Drop for TurnHandle {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        if let Ok(mut slot) = self.control.lock() {
            slot.take();
        }
    }
}

fn resolve_supervisor(override_path: Option<&Path>) -> Result<PathBuf, StartError> {
    let candidate = if let Some(path) = override_path {
        path.to_path_buf()
    } else if let Some(path) = std::env::var_os("LEG_UI_SUPERVISOR_BIN") {
        PathBuf::from(path)
    } else {
        let executable =
            std::env::current_exe().map_err(|error| StartError::SupervisorUnavailable {
                path: PathBuf::new(),
                message: error.to_string(),
            })?;
        let parent = executable.parent().unwrap_or_else(|| Path::new("."));
        parent.join(supervisor_name())
    };
    let canonical =
        fs::canonicalize(&candidate).map_err(|error| StartError::SupervisorUnavailable {
            path: candidate.clone(),
            message: error.to_string(),
        })?;
    if !canonical.is_file() {
        return Err(StartError::SupervisorUnavailable {
            path: canonical,
            message: "not a regular file".to_string(),
        });
    }
    Ok(canonical)
}

#[cfg(windows)]
fn supervisor_name() -> &'static OsStr {
    OsStr::new("leg-ui-supervisor.exe")
}

#[cfg(not(windows))]
fn supervisor_name() -> &'static OsStr {
    OsStr::new("leg-ui-supervisor")
}

fn resolve_store_dir(override_path: Option<&Path>) -> Result<PathBuf, StartError> {
    let path = if let Some(path) = override_path {
        path.to_path_buf()
    } else if let Some(path) = std::env::var_os("LEG_SESSION_DIR") {
        if path.is_empty() {
            return Err(StartError::SessionStore(
                "LEG_SESSION_DIR must not be blank".to_string(),
            ));
        }
        PathBuf::from(path)
    } else if let Some(path) = std::env::var_os("XDG_STATE_HOME").filter(|p| !p.is_empty()) {
        PathBuf::from(path).join("leg").join("sessions")
    } else {
        let home = std::env::var_os("HOME")
            .filter(|path| !path.is_empty())
            .or_else(|| std::env::var_os("USERPROFILE").filter(|path| !path.is_empty()))
            .ok_or_else(|| {
                StartError::SessionStore(
                    "could not determine HOME for the default session store".to_string(),
                )
            })?;
        PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("leg")
            .join("sessions")
    };
    fs::create_dir_all(&path).map_err(|error| {
        StartError::SessionStore(format!("could not create {}: {error}", path.display()))
    })?;
    fs::canonicalize(&path).map_err(|error| {
        StartError::SessionStore(format!(
            "could not canonicalize {}: {error}",
            path.display()
        ))
    })
}

fn safe_session_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

fn native_session_id(id: &str) -> bool {
    let Some(suffix) = id.strip_prefix("sess-") else {
        return false;
    };
    let components = suffix.split('-').collect::<Vec<_>>();
    (components.len() == 2 || components.len() == 3)
        && components.iter().all(|component| {
            !component.is_empty() && component.chars().all(|ch| ch.is_ascii_digit())
        })
}

pub(crate) fn new_native_session_id() -> String {
    let sequence = SESSION_ID_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!("sess-{}-{timestamp}-{sequence}", std::process::id())
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    output: &mut Vec<u8>,
    limit: usize,
) -> io::Result<bool> {
    output.clear();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(!output.is_empty());
        }
        let length = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        if output.len() + length > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "supervisor control record is too large",
            ));
        }
        let has_newline = available[length - 1] == b'\n';
        output.extend_from_slice(&available[..length]);
        reader.consume(length);
        if has_newline {
            return Ok(true);
        }
    }
}

fn spawn_stderr_reader(stderr: ChildStderr) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || drain_capped(stderr, MAX_DIAGNOSTIC_BYTES))
}

fn drain_capped(mut reader: impl Read, cap: usize) -> Vec<u8> {
    let mut output = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let keep = cap.saturating_sub(output.len()).min(count);
                output.extend_from_slice(&chunk[..keep]);
            }
        }
    }
    output
}

fn join_stderr(reader: thread::JoinHandle<Vec<u8>>) -> Vec<u8> {
    reader.join().unwrap_or_default()
}

fn disconnect_supervisor_for_cleanup(
    child_stdin: ChildStdin,
    mut child: Child,
    stderr_reader: thread::JoinHandle<Vec<u8>>,
) {
    // Closing the control pipe lets the guardian stop its owned process tree.
    // Reap it in the background so dropping a handle stays nonblocking and
    // long-lived hosts do not retain a zombie supervisor.
    drop(child_stdin);
    thread::spawn(move || {
        let _ = child.wait();
        let _ = stderr_reader.join();
    });
}

/// Builds the message for a leg process that exited before a turn started.
/// Leg's `error:` line comes first because narrow displays show only the start.
pub(crate) fn supervisor_startup_failure_message(
    status: &Option<std::process::ExitStatus>,
    stderr: &[u8],
) -> String {
    let status = format!("supervisor exited before startup ({status:?})");
    let (error, rest) = split_error_line(&redacted_text(stderr));
    let parts = [error, status, rest];
    bounded_text(&join_nonempty(&parts, "; "))
}

/// Moves the first `error:` line ahead of any earlier warnings.
fn error_first_text(stderr: &[u8]) -> String {
    let (error, rest) = split_error_line(&redacted_text(stderr));
    bounded_text(&join_nonempty(&[error, rest], "; "))
}

fn split_error_line(text: &str) -> (String, String) {
    let mut error = None;
    let mut rest = Vec::new();
    for line in text.lines() {
        if error.is_none() && line.trim_start().starts_with("error:") {
            error = Some(line.trim().to_string());
        } else {
            rest.push(line);
        }
    }
    (
        error.unwrap_or_default(),
        rest.join("\n").trim().to_string(),
    )
}

fn join_nonempty(parts: &[String], separator: &str) -> String {
    parts
        .iter()
        .filter(|part| !part.is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(separator)
}

/// Redacts before any truncation, so a cut can never expose part of a secret.
fn redacted_text(bytes: &[u8]) -> String {
    redact_credentials(String::from_utf8_lossy(bytes).trim().to_string())
}

/// Bounds and redacts a startup failure for display or a durable receipt.
pub fn startup_failure_text(message: &str) -> String {
    bounded_text(&redacted_text(message.as_bytes()))
}

fn bounded_text(text: &str) -> String {
    let mut chars = text.trim().chars();
    let result: String = chars.by_ref().take(600).collect();
    if chars.next().is_some() {
        format!("{result}…")
    } else {
        result
    }
}

fn send_control(control: &Arc<Mutex<Option<ChildStdin>>>, kind: &str) -> Result<(), String> {
    let mut slot = control
        .lock()
        .map_err(|_| "control stream lock is poisoned".to_string())?;
    let writer = slot
        .as_mut()
        .ok_or_else(|| "supervisor control stream is closed".to_string())?;
    serde_json::to_writer(&mut *writer, &serde_json::json!({"kind": kind}))
        .map_err(|error| error.to_string())?;
    writer
        .write_all(b"\n")
        .and_then(|()| writer.flush())
        .map_err(|error| error.to_string())
}

fn watch_supervisor(
    mut child: Child,
    mut reader: BufReader<ChildStdout>,
    stderr_thread: thread::JoinHandle<Vec<u8>>,
    message_tx: mpsc::Sender<WorkerMessage>,
    control: Weak<Mutex<Option<ChildStdin>>>,
    stop_requested: Arc<AtomicBool>,
) {
    let mut decoder = StreamDecoder::default();
    let mut terminal: Option<Value> = None;
    let mut terminal_capped = false;
    let mut forced = false;
    let mut protocol_error: Option<StreamFailure> = None;
    let mut line = Vec::new();
    loop {
        match read_bounded_line(&mut reader, &mut line, MAX_RECORD_BYTES) {
            Ok(false) => break,
            Err(_) => {
                protocol_error.get_or_insert(StreamFailure::InvalidJson);
                request_internal_stop(&control);
                break;
            }
            Ok(true) => {
                let record: Value = match serde_json::from_slice(&line) {
                    Ok(value) => value,
                    Err(_) => {
                        protocol_error.get_or_insert(StreamFailure::InvalidJson);
                        let _ =
                            message_tx.send(WorkerMessage::Protocol(StreamFailure::InvalidJson));
                        request_internal_stop(&control);
                        continue;
                    }
                };
                if let Some(helper_message) = record.get("_supervisor").and_then(Value::as_str) {
                    if helper_message == "finished" {
                        forced = record
                            .get("forced")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                    } else {
                        protocol_error
                            .get_or_insert(StreamFailure::InvalidField("supervisor record"));
                    }
                    continue;
                }
                match decoder.accept(&line) {
                    Ok(event) => {
                        let mut event = event;
                        redact_stream_event(&mut event);
                        if let StreamEvent::TurnEnd {
                            response, capped, ..
                        } = &event
                        {
                            terminal = Some(response.clone());
                            terminal_capped = *capped;
                        }
                        if message_tx.send(WorkerMessage::Event(event)).is_err() {
                            request_internal_stop(&control);
                            break;
                        }
                    }
                    Err(error) => {
                        if protocol_error.is_none() {
                            let _ = message_tx.send(WorkerMessage::Protocol(error.clone()));
                            protocol_error = Some(error);
                        }
                        request_internal_stop(&control);
                    }
                }
            }
        }
    }
    let status = child.wait();
    let stderr = join_stderr(stderr_thread);
    let exit_code = status.ok().and_then(|status| status.code());
    let outcome = classify_outcome(
        terminal,
        protocol_error,
        exit_code,
        forced,
        terminal_capped,
        stop_requested.load(Ordering::Acquire),
        &error_first_text(&stderr),
    );
    let _ = message_tx.send(WorkerMessage::Finished(outcome));
}

fn request_internal_stop(control: &Weak<Mutex<Option<ChildStdin>>>) {
    if let Some(control) = control.upgrade() {
        let _ = send_control(&control, "stop");
    }
}

fn classify_outcome(
    terminal: Option<Value>,
    protocol_error: Option<StreamFailure>,
    exit_code: Option<i32>,
    forced: bool,
    capped: bool,
    stop_requested: bool,
    stderr: &str,
) -> TurnOutcome {
    if forced {
        return TurnOutcome::Incomplete {
            message: "owned process tree required forced termination".to_string(),
            forced: true,
        };
    }
    if let Some(error) = protocol_error {
        return TurnOutcome::Incomplete {
            message: error.to_string(),
            forced: false,
        };
    }
    let Some(response) = terminal else {
        return match (exit_code, stop_requested) {
            (Some(130 | 143), true) => TurnOutcome::Stopped { response: None },
            (code, _) => TurnOutcome::Incomplete {
                message: if stderr.is_empty() {
                    format!("leg exited with status {code:?} without a terminal turn_end record")
                } else {
                    bounded_text(&format!(
                        "leg exited without a terminal turn_end record: {stderr}"
                    ))
                },
                forced: false,
            },
        };
    };
    let kind = response.get("kind").and_then(Value::as_str).unwrap_or("");
    let outcome_kind = response
        .get("exchange")
        .and_then(|value| value.get("exchange"))
        .and_then(|value| value.get("outcome"))
        .and_then(|value| value.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match (kind, exit_code) {
        ("response", Some(0)) => TurnOutcome::Succeeded { response, capped },
        ("error", Some(code)) if code != 0 && outcome_kind == "interrupted" => {
            TurnOutcome::Stopped {
                response: Some(response),
            }
        }
        ("error", Some(code)) if code != 0 => TurnOutcome::Failed {
            response: Some(response.clone()),
            message: response_message(&response)
                .map(redact_credentials)
                .unwrap_or_else(|| {
                    if stderr.is_empty() {
                        format!("leg failed with exit code {code}")
                    } else {
                        stderr.to_string()
                    }
                }),
        },
        ("response", Some(code)) if code != 0 => TurnOutcome::Incomplete {
            message: format!("successful response disagrees with leg exit code {code}"),
            forced: false,
        },
        ("error", Some(0)) => TurnOutcome::Incomplete {
            message: "error response disagrees with successful leg exit status".to_string(),
            forced: false,
        },
        (_, _) if stop_requested => TurnOutcome::Stopped {
            response: Some(response),
        },
        _ => TurnOutcome::Incomplete {
            message: "leg exited without a consistent terminal outcome".to_string(),
            forced: false,
        },
    }
}

fn response_message(response: &Value) -> Option<String> {
    response
        .get("exchange")?
        .get("exchange")?
        .get("outcome")?
        .get("message")?
        .as_str()
        .map(str::to_string)
        .or_else(|| response.get("body")?.as_str().map(str::to_string))
}

pub(crate) fn redact_credentials(message: String) -> String {
    let mut secrets: Vec<String> = std::env::vars_os()
        .filter_map(|(name, value)| {
            let name = name.to_string_lossy().to_ascii_uppercase();
            let secret_name = name.contains("API_KEY")
                || name.contains("AUTH_TOKEN")
                || name.contains("OAUTH_TOKEN")
                || name.contains("SECRET")
                || name.contains("PASSWORD")
                || name.contains("CREDENTIAL");
            let value = value.to_string_lossy().into_owned();
            (secret_name && !value.is_empty()).then_some(value)
        })
        .collect();
    if let Some(routes) = std::env::var_os("LEG_FALLBACK_ROUTES") {
        secrets.extend(fallback_route_secrets(&routes.to_string_lossy()));
    }
    if let Some(path) = provider_file_path(|name| std::env::var(name).ok()) {
        static KEYS: Mutex<ProviderFileKeys> = Mutex::new(ProviderFileKeys::new());
        let mut keys = KEYS.lock().unwrap_or_else(PoisonError::into_inner);
        secrets.extend_from_slice(keys.refresh(&path));
    }
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets
        .iter()
        .fold(message, |text, secret| text.replace(secret, "[REDACTED]"))
}

/// Every key this process has seen in the per-user `provider.json`.
///
/// A replaced key stays in the list, because a turn that started with it can
/// still report it.
struct ProviderFileKeys {
    keys: Vec<String>,
    /// The version of the file that was read last. Redaction runs for every
    /// string of a transcript, so an unchanged file is not read again.
    version: Option<FileVersion>,
}

#[derive(PartialEq)]
struct FileVersion {
    modified: Option<SystemTime>,
    length: u64,
    /// Each save makes a new file, so this tells apart two saves of the same
    /// length within one tick of the file system's clock.
    #[cfg(unix)]
    inode: u64,
}

impl ProviderFileKeys {
    const fn new() -> Self {
        Self {
            keys: Vec::new(),
            version: None,
        }
    }

    fn refresh(&mut self, path: &Path) -> &[String] {
        let version = std::fs::metadata(path).ok().map(|metadata| FileVersion {
            modified: metadata.modified().ok(),
            length: metadata.len(),
            #[cfg(unix)]
            inode: std::os::unix::fs::MetadataExt::ino(&metadata),
        });
        // A file that cannot be used is tried again each time: `chmod` makes
        // it usable without changing its version.
        if version.is_some()
            && version != self.version
            && let Ok(Some(settings)) = read_provider_file(path)
        {
            if !self.keys.contains(&settings.api_key) {
                self.keys.push(settings.api_key);
            }
            self.version = version;
        }
        &self.keys
    }
}

/// The secrets inside a `LEG_FALLBACK_ROUTES` value: every route credential,
/// trimmed as leg sends it, or the whole value when it is not valid JSON and
/// the credentials cannot be told apart from the rest.
fn fallback_route_secrets(raw: &str) -> Vec<String> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    let Ok(routes) = serde_json::from_str::<Value>(raw) else {
        return vec![raw.to_string()];
    };
    routes
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|route| route.get("credential")?.as_str())
        .map(|credential| credential.trim().to_string())
        .filter(|credential| !credential.is_empty())
        .collect()
}

pub(crate) fn redact_route_switch(switch: &mut RouteSwitch) {
    for text in [
        &mut switch.from_model,
        &mut switch.to_model,
        &mut switch.reason,
    ] {
        *text = redact_credentials(std::mem::take(text));
    }
}

fn redact_stream_event(event: &mut StreamEvent) {
    match event {
        StreamEvent::TurnStart {
            request,
            provider,
            model,
            session_id,
            ..
        } => {
            redact_value(request);
            *provider = redact_credentials(std::mem::take(provider));
            *model = redact_credentials(std::mem::take(model));
            if let Some(session_id) = session_id {
                *session_id = redact_credentials(std::mem::take(session_id));
            }
        }
        StreamEvent::TextDelta { text, .. } => {
            *text = redact_credentials(std::mem::take(text));
        }
        StreamEvent::ToolRound { content, model, .. } => {
            redact_value(content);
            if let Some(model) = model {
                *model = redact_credentials(std::mem::take(model));
            }
        }
        StreamEvent::RouteSwitch { switch, .. } => redact_route_switch(switch),
        StreamEvent::ToolCall {
            tool_use_id,
            tool_name,
            input,
            ..
        } => {
            *tool_use_id = redact_credentials(std::mem::take(tool_use_id));
            *tool_name = redact_credentials(std::mem::take(tool_name));
            redact_value(input);
        }
        StreamEvent::ToolResult {
            tool_use_id,
            tool_name,
            status,
            output,
            ..
        } => {
            *tool_use_id = redact_credentials(std::mem::take(tool_use_id));
            *tool_name = redact_credentials(std::mem::take(tool_name));
            *status = redact_credentials(std::mem::take(status));
            redact_value(output);
        }
        StreamEvent::TurnEnd {
            response,
            session_id,
            ..
        } => {
            redact_value(response);
            if let Some(session_id) = session_id {
                *session_id = redact_credentials(std::mem::take(session_id));
            }
        }
        StreamEvent::Unknown { event, record, .. } => {
            *event = redact_credentials(std::mem::take(event));
            redact_value(record);
        }
    }
}

pub(crate) fn redact_value(value: &mut Value) {
    redact_value_inner(value, true);
}

/// Redacts provider image bytes from private trail records while retaining
/// attachment refs long enough for the catalog to derive its retry copy.
pub(crate) fn redact_trail_value(value: &mut Value) {
    redact_value_inner(value, false);
}

fn redact_value_inner(value: &mut Value, strip_attachment_identity: bool) {
    match value {
        Value::String(text) => *text = redact_credentials(std::mem::take(text)),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| redact_value_inner(item, strip_attachment_identity)),
        Value::Object(object) => {
            let is_image = object.get("type").and_then(Value::as_str) == Some("image");
            let source_type = object
                .get("source")
                .and_then(Value::as_object)
                .and_then(|source| source.get("type"))
                .and_then(Value::as_str);
            if is_image && source_type == Some("base64") {
                if let Some(data) = object
                    .get_mut("source")
                    .and_then(Value::as_object_mut)
                    .and_then(|source| source.get_mut("data"))
                {
                    *data = Value::String("[REDACTED_IMAGE]".to_string());
                }
            } else if is_image && strip_attachment_identity && source_type == Some("attachment") {
                let source = object
                    .get("source")
                    .and_then(Value::as_object)
                    .expect("image attachment source is an object");
                let mut safe_source = Map::new();
                safe_source.insert("type".to_string(), Value::String("attachment".into()));
                for field in ["media_type", "byte_len"] {
                    if let Some(value) = source.get(field) {
                        safe_source.insert(field.to_string(), value.clone());
                    }
                }
                object.insert("source".to_string(), Value::Object(safe_source));
            }
            object
                .values_mut()
                .for_each(|item| redact_value_inner(item, strip_attachment_identity));
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redaction_removes_attachment_identity_from_client_values() {
        let mut value = json!({
            "request": {
                "content": [{
                    "type": "image",
                    "source": {
                        "type": "attachment",
                        "id": "upload-secret",
                        "media_type": "image/png",
                        "byte_len": 13,
                        "sha256": "deadbeef"
                    }
                }]
            }
        });

        redact_value(&mut value);

        let source = &value["request"]["content"][0]["source"];
        assert_eq!(source["type"], "attachment");
        assert_eq!(source["media_type"], "image/png");
        assert_eq!(source["byte_len"], 13);
        assert!(source.get("id").is_none());
        assert!(source.get("sha256").is_none());
    }

    #[test]
    fn startup_failure_shows_the_error_before_warnings() {
        let stderr = b"warning: no model configured\nerror: set the window\n  detail\n";
        let message = supervisor_startup_failure_message(&None, stderr);

        assert_eq!(
            message,
            "error: set the window; supervisor exited before startup (None); \
             warning: no model configured\n  detail"
        );
        assert_eq!(
            error_first_text(stderr),
            "error: set the window; warning: no model configured\n  detail"
        );
        assert_eq!(error_first_text(b"plain failure\n"), "plain failure");
    }

    #[test]
    fn startup_failure_stays_bounded_and_keeps_the_error() {
        let stderr = format!("warning: {}\nerror: the cause\n", "w".repeat(700));
        let message = supervisor_startup_failure_message(&None, stderr.as_bytes());

        assert!(message.starts_with("error: the cause; "), "{message}");
        assert_eq!(message.chars().count(), 601);
        assert!(message.ends_with('…'));
    }

    #[test]
    fn exit_without_a_terminal_record_bounds_the_whole_message() {
        let stderr = format!("error: the cause\n{}", "w".repeat(700));
        let outcome = classify_outcome(
            None,
            None,
            Some(1),
            false,
            false,
            false,
            &error_first_text(stderr.as_bytes()),
        );
        let TurnOutcome::Incomplete { message, .. } = outcome else {
            panic!("expected an incomplete outcome, got {outcome:?}");
        };

        assert!(
            message
                .starts_with("leg exited without a terminal turn_end record: error: the cause; "),
            "{message}"
        );
        assert_eq!(message.chars().count(), 601);
        assert!(message.ends_with('…'));
    }

    #[test]
    fn startup_failure_redacts_credentials_before_it_is_bounded() {
        const KEY: &str = "LEG_STARTUP_TEST_API_KEY";
        const SECRET: &str = "startup-test-key-value";
        let Ok(secret) = std::env::var(KEY) else {
            // A child process holds the variable, so parallel tests never see it.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "client::tests::startup_failure_redacts_credentials_before_it_is_bounded",
                ])
                .env(KEY, SECRET)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}"
            );
            return;
        };
        let stderr = format!("warning: first\nerror: rejected {secret}\n");
        let message = supervisor_startup_failure_message(&None, stderr.as_bytes());
        assert!(
            message.starts_with("error: rejected [REDACTED]; "),
            "{message}"
        );
        assert!(!message.contains(&secret));

        // The limit falls inside the key.
        let long = format!("{}{secret}", "x".repeat(595));
        let message = startup_failure_text(&long);
        assert!(!message.contains("start"), "{message}");
        assert!(message.contains("[REDA"), "{message}");
    }

    #[test]
    fn provider_file_keys_follow_the_file_and_keep_replaced_keys() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("leg").join("provider.json");
        let save = |key: &str| {
            let settings = leg_user_config::ProviderSettings {
                provider: "anthropic".into(),
                api_key: key.into(),
                base_url: None,
                model: None,
                context_window_tokens: None,
            };
            leg_user_config::write_provider_file(&path, &settings).unwrap();
        };
        let mut keys = ProviderFileKeys::new();
        assert!(keys.refresh(&path).is_empty());

        save("first-file-key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let set_mode = |mode| {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            set_mode(0o644);
            assert!(keys.refresh(&path).is_empty());
            set_mode(0o600);
        }
        assert_eq!(keys.refresh(&path), ["first-file-key"]);

        save("other-length-file-key");
        let both = ["first-file-key", "other-length-file-key"];
        assert_eq!(keys.refresh(&path), both);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(keys.refresh(&path), both);
    }

    #[test]
    fn fallback_route_secrets_are_the_credentials_or_the_whole_broken_value() {
        let routes = json!([
            {"credential": " first-key ", "model": "a", "context_window_tokens": 1},
            {"credential": "second-key", "model": "b", "context_window_tokens": 1},
            {"credential": "  ", "model": "c"},
            {"model": "d"},
        ])
        .to_string();
        assert_eq!(fallback_route_secrets(&routes), ["first-key", "second-key"]);

        let broken = r#"[{"credential":"first-key""#;
        assert_eq!(fallback_route_secrets(broken), [broken]);

        for harmless in ["", "  ", "[]"] {
            assert!(fallback_route_secrets(harmless).is_empty(), "{harmless:?}");
        }
    }

    fn response(kind: &str) -> Value {
        json!({
            "kind": kind,
            "exchange": {"exchange": {"outcome": {"kind": "provider_error"}}}
        })
    }

    #[test]
    fn missing_terminal_is_incomplete_even_after_zero_exit() {
        assert!(matches!(
            classify_outcome(None, None, Some(0), false, false, false, ""),
            TurnOutcome::Incomplete { forced: false, .. }
        ));
    }

    #[test]
    fn exit_and_terminal_disagreement_is_incomplete() {
        assert!(matches!(
            classify_outcome(
                Some(response("response")),
                None,
                Some(1),
                false,
                false,
                false,
                ""
            ),
            TurnOutcome::Incomplete { forced: false, .. }
        ));
        assert!(matches!(
            classify_outcome(
                Some(response("error")),
                None,
                Some(0),
                false,
                false,
                false,
                ""
            ),
            TurnOutcome::Incomplete { forced: false, .. }
        ));
    }

    #[test]
    fn consistent_terminal_outcomes_preserve_failure_and_cap_status() {
        assert!(matches!(
            classify_outcome(
                Some(response("error")),
                None,
                Some(1),
                false,
                false,
                false,
                ""
            ),
            TurnOutcome::Failed { .. }
        ));
        assert!(matches!(
            classify_outcome(
                Some(response("response")),
                None,
                Some(0),
                false,
                true,
                false,
                ""
            ),
            TurnOutcome::Succeeded { capped: true, .. }
        ));
    }
}
