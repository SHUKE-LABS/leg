//! Private process guardian used by `Client`. The helper owns the exclusive
//! session lock and the native leg process, so controller death cannot release
//! ownership while a tool is still running.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use fs2::FileExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sysinfo::{ProcessStatus, ProcessesToUpdate, System};

use crate::content::ContentBlock;
use crate::process_owner::{OwnerState, ProcessOwner};

const MAX_START_REQUEST: usize = 16 * 1024 * 1024;
const MAX_STREAM_RECORD: usize = 16 * 1024 * 1024;
const MAX_CHILD_STDERR: usize = 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const STOP_GRACE: Duration = Duration::from_secs(2);
/// How long the supervisor waits for the native to show a sign of life
/// before it announces readiness.
const STARTUP_GRACE: Duration = Duration::from_millis(250);
/// How often the startup grace checks the native's exit status.
const STARTUP_POLL: Duration = Duration::from_millis(5);
/// How long the supervisor waits for the output reader to reach the end of
/// the native's stdout after that native exited inside the startup grace.
const OUTPUT_CLOSE_GRACE: Duration = Duration::from_millis(250);
/// How many times the supervisor reads the process table before it accepts an
/// empty one.
const PROCESS_TABLE_READS: usize = 10;
const PROCESS_TABLE_RETRY_DELAY: Duration = Duration::from_millis(5);

#[derive(Debug, Deserialize)]
struct StartRequest {
    kind: String,
    leg_path: PathBuf,
    cwd: PathBuf,
    store_dir: PathBuf,
    prompt: String,
    #[serde(default)]
    content: Option<Vec<ContentBlock>>,
    #[serde(default)]
    additional_directories: Vec<PathBuf>,
    #[serde(default)]
    model: Option<String>,
    session: SessionMode,
    #[serde(default)]
    attempt: Option<StartAttempt>,
}

#[derive(Clone, Debug, Deserialize)]
struct StartAttempt {
    draft_id: String,
    token: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SessionMode {
    New { session_id: String },
    Existing { session_id: String },
}

enum Message {
    Output(Result<Vec<u8>, String>),
    OutputClosed,
    Control(Control),
}

enum Control {
    Stop,
    Disconnected,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct ProcessIdentity {
    owner: ProcessOwner,
    pgid: i32,
    executable: Option<PathBuf>,
}

pub fn run_from_stdin() -> Result<i32, String> {
    let stdin = io::stdin();
    let mut input = BufReader::new(stdin);
    let mut line = Vec::new();
    if !read_bounded_line(&mut input, &mut line, MAX_START_REQUEST)
        .map_err(|error| error.to_string())?
    {
        return Err("controller closed before sending a start request".to_string());
    }
    let request: StartRequest = serde_json::from_slice(&line)
        .map_err(|_| "invalid controller start request".to_string())?;
    if request.kind != "start" {
        return Err("unsupported supervisor request".to_string());
    }
    supervise(request, input)
}

fn supervise(request: StartRequest, input: BufReader<io::Stdin>) -> Result<i32, String> {
    if request
        .content
        .as_deref()
        .is_some_and(|content| content.iter().any(|block| !block.is_wire_safe()))
    {
        return Err("turn content must use validated managed attachment refs".to_string());
    }
    fs::create_dir_all(&request.store_dir).map_err(|error| {
        format!(
            "could not create session store {}: {error}",
            request.store_dir.display()
        )
    })?;
    let store_dir = fs::canonicalize(&request.store_dir).map_err(|error| {
        format!(
            "could not canonicalize session store {}: {error}",
            request.store_dir.display()
        )
    })?;
    let attempt_owner = match (&request.attempt, &request.session) {
        (Some(attempt), SessionMode::New { session_id }) => {
            if !safe_session_id(session_id) || !native_session_id(session_id) {
                return Err("invalid preallocated session id".to_string());
            }
            let owner = ProcessOwner::current()?;
            crate::catalog::publish_supervisor_owner(
                &store_dir,
                &attempt.draft_id,
                &attempt.token,
                session_id,
                owner.clone(),
            )?;
            Some(owner)
        }
        (Some(_), _) => return Err("catalog attempt metadata requires a new session".to_string()),
        (None, _) => None,
    };
    let (mut creation_lock, mut session_lock): (Option<File>, Option<File>) = match &request.session
    {
        SessionMode::New { session_id } => {
            if !safe_session_id(session_id) || !native_session_id(session_id) {
                return Err("invalid preallocated session id".to_string());
            }
            let creation_lock = acquire_creation_lock(&store_dir)?;
            let session_lock = match try_session_lock(&store_dir, session_id)? {
                Some(lock) => lock,
                None => {
                    write_control(&json!({"_supervisor":"busy"}))
                        .map_err(|error| error.to_string())?;
                    return Ok(0);
                }
            };
            (Some(creation_lock), Some(session_lock))
        }
        SessionMode::Existing { session_id } => {
            if !safe_session_id(session_id) {
                return Err("invalid session id".to_string());
            }
            match try_session_lock(&store_dir, session_id)? {
                Some(lock) => (None, Some(lock)),
                None => {
                    write_control(&json!({"_supervisor":"busy"}))
                        .map_err(|error| error.to_string())?;
                    return Ok(0);
                }
            }
        }
    };

    let mut command = Command::new(&request.leg_path);
    command.args(["exchange", "--stream-json"]);
    match &request.session {
        SessionMode::New { session_id } => {
            command.args(["--new-session-id", session_id]);
        }
        SessionMode::Existing { session_id } => {
            command.args(["--session", session_id]);
        }
    }
    if let Some(model) = &request.model {
        command.env("LEG_MODEL", model);
    }
    command
        .current_dir(&request.cwd)
        .env("LEG_SESSION_DIR", &store_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0000_0200); // CREATE_NEW_PROCESS_GROUP
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            write_control(&json!({
                "_supervisor":"error",
                "message":format!("could not start native leg executable: {error}")
            }))
            .map_err(|write_error| write_error.to_string())?;
            return Err(format!("could not start native leg executable: {error}"));
        }
    };
    let leg_pid = child.id();
    let Some(root_identity) = capture_process_identity(leg_pid) else {
        let (child_code, message) = identity_capture_failure(&mut child);
        write_control(&json!({
            "_supervisor":"error",
            "message":message
        }))
        .map_err(|error| error.to_string())?;
        return Ok(child_code);
    };
    let child_stdin = child.stdin.take().expect("leg stdin is piped");
    let child_stdout = child.stdout.take().expect("leg stdout is piped");
    let child_stderr = child.stderr.take().expect("leg stderr is piped");

    let (message_tx, message_rx) = mpsc::channel();
    let native_output_seen = Arc::new(AtomicBool::new(false));
    let native_output_closed = Arc::new(AtomicBool::new(false));
    spawn_output_reader(
        child_stdout,
        message_tx.clone(),
        Arc::clone(&native_output_seen),
        Arc::clone(&native_output_closed),
    );
    let mut stderr_thread = Some(thread::spawn(move || {
        drain_capped(child_stderr, MAX_CHILD_STDERR)
    }));
    spawn_control_reader(input, message_tx);

    let mut child_stdin = child_stdin;
    let prompt_write = write_turn_input(&mut child_stdin, &request);
    drop(child_stdin);
    if let Err(error) = prompt_write {
        // Leg usually closed stdin because it already exited, so its own
        // stderr explains the failure better than the broken pipe does.
        let _ = child.kill();
        let status = child
            .wait()
            .map_err(|_| format!("could not send the prompt to leg stdin: {error}"))?;
        let stderr = stderr_thread
            .take()
            .map(|thread| thread.join().unwrap_or_default())
            .unwrap_or_default();
        if stderr.is_empty() {
            return Err(format!("could not send the prompt to leg stdin: {error}"));
        }
        let (child_code, message) = startup_exit_diagnostic(status, &stderr);
        write_control(&json!({
            "_supervisor":"error",
            "message":message
        }))
        .map_err(|error| error.to_string())?;
        return Ok(child_code);
    }
    // A native that dies at startup must surface a bounded startup
    // diagnostic, not a turn that starts and then fails. The identity
    // capture only catches that exit when the native is already a zombie by
    // the time it runs, so the detection depends on how fast the host
    // enumerates its processes. Give the native a short grace to prove it is
    // up: its first output ends the grace, and an early exit ends it once
    // the reader has drained whatever the native left in its pipe.
    let grace_deadline = Instant::now() + startup_grace();
    let mut early_exit = None;
    while !native_output_seen.load(Ordering::SeqCst) {
        if let Ok(Some(status)) = child.try_wait() {
            early_exit = Some(status);
            break;
        }
        if Instant::now() >= grace_deadline {
            break;
        }
        thread::sleep(STARTUP_POLL);
    }
    if let Some(status) = early_exit {
        // The native exited inside the grace. Its records can still sit in
        // the pipe, so the reader drains them before the exit is judged: a
        // native that produced output ran a turn, and only a native that
        // exited without a single record is a startup failure.
        let drained = wait_for_output_close(&native_output_closed, OUTPUT_CLOSE_GRACE);
        if early_exit_is_startup_failure(drained, native_output_seen.load(Ordering::SeqCst)) {
            return startup_failure(&mut stderr_thread, status);
        }
    }
    write_control(&json!({"_supervisor":"ready"})).map_err(|error| error.to_string())?;

    let mut stdout_closed = false;
    let mut status = None;
    let mut stop_started: Option<Instant> = None;
    let mut stop_deadline: Option<Instant> = None;
    let mut forced = false;
    let mut observed = HashSet::new();
    let mut active_tool_ids = HashSet::new();
    let mut session_id_seen = matches!(&request.session, SessionMode::Existing { .. });
    let mut handoff_recorded = false;

    loop {
        if !handoff_recorded
            && let (Some(attempt), Some(owner), SessionMode::New { session_id }) = (
                request.attempt.as_ref(),
                attempt_owner.as_ref(),
                &request.session,
            )
            && managed_session_trail_exists(&store_dir, session_id)
        {
            match crate::catalog::publish_native_session_handoff(
                &store_dir,
                &attempt.draft_id,
                &attempt.token,
                session_id,
                session_id,
                owner,
            ) {
                Ok(()) => {
                    handoff_recorded = true;
                    creation_lock.take();
                }
                Err(error) => {
                    eprintln!("could not persist native session handoff: {error}");
                    begin_stop(
                        leg_pid,
                        &root_identity,
                        status.is_none(),
                        &mut observed,
                        &mut stop_started,
                        &mut stop_deadline,
                    );
                }
            }
        }
        if status.is_none() && (stop_started.is_some() || !active_tool_ids.is_empty()) {
            observed.extend(snapshot_owned_processes(&root_identity));
            observed.insert(root_identity.clone());
        }
        if let Some(deadline) = stop_deadline
            && Instant::now() >= deadline
            && !forced
            && (status.is_none() || any_observed_alive(&observed))
        {
            observed.extend(snapshot_owned_processes(&root_identity));
            observed.insert(root_identity.clone());
            force_owned_tree(&observed, &mut child, status.is_none());
            forced = true;
        }

        if status.is_none() {
            match child.try_wait() {
                Ok(Some(child_status)) => status = Some(child_status),
                Ok(None) => {}
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("could not inspect native leg process: {error}"));
                }
            }
        }

        if status.is_some() && stdout_closed {
            if stop_started.is_none() {
                if any_observed_alive(&observed) {
                    // The native leg exited while an observed tool process
                    // survived. Keep the lock through a bounded cleanup grace.
                    begin_stop(
                        leg_pid,
                        &root_identity,
                        false,
                        &mut observed,
                        &mut stop_started,
                        &mut stop_deadline,
                    );
                } else {
                    break;
                }
            } else if !any_observed_alive(&observed) {
                break;
            }
            if stop_deadline.is_some_and(|deadline| Instant::now() >= deadline) && forced {
                while any_observed_alive(&observed) {
                    force_owned_tree(&observed, &mut child, false);
                    thread::sleep(POLL_INTERVAL);
                }
                break;
            }
        }

        match message_rx.recv_timeout(POLL_INTERVAL) {
            Ok(Message::Output(Ok(line))) => {
                update_active_tools(&line, &mut active_tool_ids);
                if !session_id_seen && is_turn_start_for_new_session(&line) {
                    let Some(id) = extract_session_id(&line) else {
                        eprintln!("leg stream did not expose the new session id at turn_start");
                        begin_stop(
                            leg_pid,
                            &root_identity,
                            status.is_none(),
                            &mut observed,
                            &mut stop_started,
                            &mut stop_deadline,
                        );
                        continue;
                    };
                    let expected_id = match &request.session {
                        SessionMode::New { session_id } => session_id.as_str(),
                        SessionMode::Existing { .. } => unreachable!("existing IDs start seen"),
                    };
                    if !safe_session_id(&id) || id != expected_id {
                        eprintln!("leg stream returned an unexpected new session id");
                        begin_stop(
                            leg_pid,
                            &root_identity,
                            status.is_none(),
                            &mut observed,
                            &mut stop_started,
                            &mut stop_deadline,
                        );
                        continue;
                    }
                    if session_lock.is_none() {
                        eprintln!("new session lock was not reserved before native startup");
                        begin_stop(
                            leg_pid,
                            &root_identity,
                            status.is_none(),
                            &mut observed,
                            &mut stop_started,
                            &mut stop_deadline,
                        );
                        continue;
                    }
                    if !handoff_recorded && let Some(attempt) = request.attempt.as_ref() {
                        let SessionMode::New {
                            session_id: candidate_session_id,
                        } = &request.session
                        else {
                            unreachable!("catalog attempts only start new sessions")
                        };
                        if let Err(error) = crate::catalog::publish_native_session_handoff(
                            &store_dir,
                            &attempt.draft_id,
                            &attempt.token,
                            candidate_session_id,
                            &id,
                            attempt_owner
                                .as_ref()
                                .expect("catalog attempt has a verified supervisor identity"),
                        ) {
                            eprintln!("could not persist native session handoff: {error}");
                            begin_stop(
                                leg_pid,
                                &root_identity,
                                status.is_none(),
                                &mut observed,
                                &mut stop_started,
                                &mut stop_deadline,
                            );
                            continue;
                        }
                        handoff_recorded = true;
                    }
                    creation_lock.take();
                    session_id_seen = true;
                }
                if let Err(error) = write_raw_record(&line) {
                    if error.kind() == io::ErrorKind::BrokenPipe {
                        begin_stop(
                            leg_pid,
                            &root_identity,
                            status.is_none(),
                            &mut observed,
                            &mut stop_started,
                            &mut stop_deadline,
                        );
                    } else {
                        eprintln!("could not forward leg stream record: {error}");
                        begin_stop(
                            leg_pid,
                            &root_identity,
                            status.is_none(),
                            &mut observed,
                            &mut stop_started,
                            &mut stop_deadline,
                        );
                    }
                }
            }
            Ok(Message::Output(Err(error))) => {
                eprintln!("could not read native leg stdout: {error}");
                stdout_closed = true;
                begin_stop(
                    leg_pid,
                    &root_identity,
                    status.is_none(),
                    &mut observed,
                    &mut stop_started,
                    &mut stop_deadline,
                );
            }
            Ok(Message::OutputClosed) => stdout_closed = true,
            Ok(Message::Control(Control::Stop)) | Ok(Message::Control(Control::Disconnected)) => {
                begin_stop(
                    leg_pid,
                    &root_identity,
                    status.is_none(),
                    &mut observed,
                    &mut stop_started,
                    &mut stop_deadline,
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => stdout_closed = true,
        }
    }

    if status.is_none() {
        status = child.wait().ok();
    }
    // `try_wait` reaps on success, but calling wait again is harmless and makes
    // the guard's lifetime visibly extend through process completion.
    let child_code = status.as_ref().and_then(exit_code).unwrap_or(1);
    let stderr = stderr_thread
        .take()
        .map(|thread| thread.join().unwrap_or_default())
        .unwrap_or_default();
    let stderr = redact_credentials(&String::from_utf8_lossy(&stderr));
    if !stderr.is_empty() {
        let _ = io::stderr().write_all(stderr.as_bytes());
        let _ = io::stderr().flush();
    }
    let _ = write_control(&json!({"_supervisor":"finished","forced":forced}));
    drop(session_lock.take());
    drop(creation_lock.take());
    if forced { Ok(124) } else { Ok(child_code) }
}

/// The startup grace. A debug build lets a test replace it, so that the test
/// does not depend on how fast the host starts the native. A release build
/// always uses `STARTUP_GRACE`.
fn startup_grace() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(millis) = std::env::var("LEG_UI_TEST_STARTUP_GRACE_MS")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        return Duration::from_millis(millis);
    }
    STARTUP_GRACE
}

fn write_turn_input(stdin: &mut impl Write, request: &StartRequest) -> io::Result<()> {
    if request.content.is_none() && request.additional_directories.is_empty() {
        return stdin
            .write_all(request.prompt.as_bytes())
            .and_then(|()| stdin.flush());
    }
    if request
        .content
        .iter()
        .flatten()
        .any(|block| !block.is_wire_safe())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "turn content must use validated managed attachment refs",
        ));
    }
    let session_id = match &request.session {
        SessionMode::New { session_id } | SessionMode::Existing { session_id } => session_id,
    };
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let mut envelope = json!({
        "schema": "baton.message/v1",
        "message_id": format!("companion-{session_id}-{ts_ms}"),
        "conversation_id": session_id,
        "from": "companion",
        "to": "leg",
        "kind": "request",
        "body": request.prompt,
        "ts_ms": ts_ms,
    });
    if let Some(content) = &request.content {
        envelope["content"] = json!(content);
    }
    if let Some(context) = workspace_context(request) {
        envelope["workspace_context"] = context;
    }
    serde_json::to_writer(&mut *stdin, &envelope)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    stdin.write_all(b"\n").and_then(|()| stdin.flush())
}

/// The primary `cwd` followed by the ordered additional directories, or `None`
/// when there are no additional directories so legacy requests keep their shape.
fn workspace_context(request: &StartRequest) -> Option<Value> {
    if request.additional_directories.is_empty() {
        return None;
    }
    let directories = std::iter::once(&request.cwd)
        .chain(&request.additional_directories)
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    Some(json!({ "directories": directories }))
}

fn open_lock_file(path: &Path) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .map_err(|error| format!("could not open lock file {}: {error}", path.display()))
}

pub(crate) fn try_session_lock(store_dir: &Path, session_id: &str) -> Result<Option<File>, String> {
    let path = store_dir.join(format!(".leg-ui-session-{session_id}.lock"));
    let _coordination = lock_coordination(&path, session_id)?;
    let lock = open_lock_file(&path)?;
    match lock.try_lock_exclusive() {
        Ok(()) => Ok(Some(lock)),
        Err(error) if is_lock_contended(&error) => Ok(None),
        Err(error) => Err(format!("could not lock session {session_id}: {error}")),
    }
}

/// `fs2` uses `WouldBlock` on Unix but the platform lock-contended error on
/// Windows. Match the dependency's exact sentinel so genuine I/O failures
/// still make ownership unknown instead of being treated as an active lock.
fn is_lock_contended(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
        || fs2::lock_contended_error()
            .raw_os_error()
            .is_some_and(|code| error.raw_os_error() == Some(code))
}

/// Reads whether a driver lock is held without creating the primary lock. The
/// short coordination sidecar keeps this display probe from reserving the
/// primary lock while a supervisor is claiming ownership.
pub(crate) fn session_lock_is_held(store_dir: &Path, session_id: &str) -> Result<bool, String> {
    let path = store_dir.join(format!(".leg-ui-session-{session_id}.lock"));
    lock_is_held_if_present(&path, session_id)
}

fn lock_is_held_if_present(path: &Path, label: &str) -> Result<bool, String> {
    lock_is_held_if_present_after_coordination_release(path, label, || {})
}

/// The callback marks a deterministic test boundary after both locks are released.
fn lock_is_held_if_present_after_coordination_release(
    path: &Path,
    label: &str,
    after_coordination_release: impl FnOnce(),
) -> Result<bool, String> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    let lock = match options.open(path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("could not open {label} lock: {error}")),
    };
    let coordination = lock_coordination(path, label)?;
    match lock.try_lock_exclusive() {
        Ok(()) => {
            FileExt::unlock(&lock)
                .map_err(|error| format!("could not release {label} lock probe: {error}"))?;
            drop(coordination);
            after_coordination_release();
            Ok(false)
        }
        Err(error) if is_lock_contended(&error) => Ok(true),
        Err(error) => Err(format!("could not inspect {label} lock: {error}")),
    }
}

fn acquire_creation_lock(store_dir: &Path) -> Result<File, String> {
    let path = store_dir.join(".leg-ui-client-create.lock");
    let lock = open_lock_file(&path)?;
    let coordination = lock_coordination(&path, "session creation")?;
    match lock.try_lock_exclusive() {
        Ok(()) => {
            drop(coordination);
            Ok(lock)
        }
        Err(error) if is_lock_contended(&error) => {
            drop(coordination);
            // Wait without the sidecar; the exclusive primary lock marks ownership to probes.
            lock.lock_exclusive()
                .map_err(|error| format!("could not acquire session creation guard: {error}"))?;
            Ok(lock)
        }
        Err(error) => Err(format!("could not acquire session creation guard: {error}")),
    }
}

fn lock_coordination(path: &Path, label: &str) -> Result<File, String> {
    let mut name = path
        .file_name()
        .ok_or_else(|| format!("invalid {label} lock path"))?
        .to_os_string();
    name.push(".coord");
    let guard_path = path.with_file_name(name);
    let guard = open_lock_file(&guard_path)
        .map_err(|error| format!("could not open {label} lock coordination guard: {error}"))?;
    guard
        .lock_exclusive()
        .map_err(|error| format!("could not acquire {label} lock coordination guard: {error}"))?;
    Ok(guard)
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
            !component.is_empty()
                && component
                    .chars()
                    .all(|character| character.is_ascii_digit())
        })
}

fn spawn_output_reader(
    stdout: ChildStdout,
    tx: mpsc::Sender<Message>,
    output_seen: Arc<AtomicBool>,
    output_closed: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            match read_bounded_line(&mut reader, &mut line, MAX_STREAM_RECORD) {
                Ok(true) => {
                    output_seen.store(true, Ordering::SeqCst);
                    if tx.send(Message::Output(Ok(line.clone()))).is_err() {
                        return;
                    }
                }
                Ok(false) => {
                    // The reader reached the end of the native's stdout, so
                    // every record it produced has been read by now.
                    output_closed.store(true, Ordering::SeqCst);
                    let _ = tx.send(Message::OutputClosed);
                    return;
                }
                Err(error) => {
                    output_closed.store(true, Ordering::SeqCst);
                    let _ = tx.send(Message::Output(Err(error.to_string())));
                    return;
                }
            }
        }
    });
}

fn spawn_control_reader(input: BufReader<io::Stdin>, tx: mpsc::Sender<Message>) {
    thread::spawn(move || {
        let mut input = input;
        let mut line = Vec::new();
        loop {
            match read_bounded_line(&mut input, &mut line, MAX_START_REQUEST) {
                Ok(false) => {
                    let _ = tx.send(Message::Control(Control::Disconnected));
                    return;
                }
                Err(_) => {
                    let _ = tx.send(Message::Control(Control::Disconnected));
                    return;
                }
                Ok(true) => {
                    if serde_json::from_slice::<Value>(&line)
                        .ok()
                        .and_then(|value| {
                            value
                                .get("kind")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .as_deref()
                        == Some("stop")
                    {
                        let _ = tx.send(Message::Control(Control::Stop));
                    }
                }
            }
        }
    });
}

fn managed_session_trail_exists(store_dir: &Path, session_id: &str) -> bool {
    let path = store_dir.join(format!("{session_id}.jsonl"));
    let Ok(metadata) = fs::symlink_metadata(&path) else {
        return false;
    };
    if !metadata.file_type().is_file() {
        return false;
    }
    fs::canonicalize(path)
        .ok()
        .and_then(|canonical| canonical.parent().map(Path::to_path_buf))
        .as_deref()
        == Some(store_dir)
}

fn is_turn_start_for_new_session(line: &[u8]) -> bool {
    serde_json::from_slice::<Value>(line)
        .ok()
        .is_some_and(|value| {
            value.get("event").and_then(Value::as_str) == Some("turn_start")
                && value.get("schema").and_then(Value::as_str) == Some("leg.exchange.stream/v1")
        })
}

fn extract_session_id(line: &[u8]) -> Option<String> {
    serde_json::from_slice::<Value>(line)
        .ok()?
        .get("session_id")?
        .as_str()
        .map(str::to_string)
}

fn update_active_tools(line: &[u8], active: &mut HashSet<String>) {
    let Ok(record) = serde_json::from_slice::<Value>(line) else {
        return;
    };
    if record.get("schema").and_then(Value::as_str) != Some("leg.exchange.stream/v1") {
        return;
    }
    let Some(id) = record.get("tool_use_id").and_then(Value::as_str) else {
        return;
    };
    match record.get("event").and_then(Value::as_str) {
        Some("tool_call") => {
            active.insert(id.to_string());
        }
        Some("tool_result") => {
            active.remove(id);
        }
        _ => {}
    }
}

fn begin_stop(
    leg_pid: u32,
    root_identity: &ProcessIdentity,
    child_running: bool,
    observed: &mut HashSet<ProcessIdentity>,
    started: &mut Option<Instant>,
    deadline: &mut Option<Instant>,
) {
    if started.is_some() {
        return;
    }
    observed.extend(snapshot_owned_processes(root_identity));
    observed.insert(root_identity.clone());
    #[cfg(unix)]
    if child_running && current_identity(root_identity) {
        // Child::try_wait has not reaped this child, so the PID cannot have
        // been reused by an unrelated process.
        unsafe {
            let _ = libc::kill(leg_pid as libc::pid_t, libc::SIGINT);
        }
    }
    #[cfg(windows)]
    {
        if child_running && current_identity(root_identity) {
            send_windows_ctrl_break(leg_pid);
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = leg_pid;
    }
    *started = Some(Instant::now());
    *deadline = Some(Instant::now() + STOP_GRACE);
}

fn process_table() -> System {
    process_table_from(|| {
        let mut system = System::new();
        system.refresh_processes(ProcessesToUpdate::All, true);
        system
    })
}

/// An empty table is a failed read, because this process is always running.
/// `sysinfo` reports no error for it: on macOS the read fails when many
/// processes start between its count and its list. Without a retry, a live
/// native looks absent, and the supervisor kills it before it gets the prompt.
fn process_table_from(mut read: impl FnMut() -> System) -> System {
    let mut system = read();
    for _ in 1..PROCESS_TABLE_READS {
        if !system.processes().is_empty() {
            break;
        }
        thread::sleep(PROCESS_TABLE_RETRY_DELAY);
        system = read();
    }
    system
}

fn capture_process_identity(pid: u32) -> Option<ProcessIdentity> {
    let system = process_table();
    system
        .processes()
        .iter()
        .find(|(candidate, _)| candidate.as_u32() == pid)
        .and_then(|(_, process)| process_identity(pid, process))
}

fn snapshot_owned_processes(root: &ProcessIdentity) -> HashSet<ProcessIdentity> {
    let system = process_table();
    let Some((_, process)) = system
        .processes()
        .iter()
        .find(|(pid, _)| pid.as_u32() == root.owner.pid)
    else {
        return HashSet::new();
    };
    if process_identity(root.owner.pid, process).as_ref() != Some(root) {
        return HashSet::new();
    }
    let mut processes = HashMap::new();
    for (pid, process) in system.processes() {
        let raw_pid = pid.as_u32();
        let parent = process.parent().map(|parent| parent.as_u32());
        if let Some(identity) = process_identity(raw_pid, process) {
            processes.insert(raw_pid, (parent, identity));
        }
    }
    let mut descendants = HashSet::new();
    let mut queue = VecDeque::from([root.owner.pid]);
    while let Some(parent) = queue.pop_front() {
        for (pid, (candidate_parent, identity)) in &processes {
            if *candidate_parent == Some(parent)
                && *pid != root.owner.pid
                && descendants.insert(identity.clone())
            {
                queue.push_back(*pid);
            }
        }
    }
    descendants
}

fn process_group(pid: u32) -> i32 {
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return -1;
        };
        let group = unsafe { libc::getpgid(pid) };
        if group < 0 { -1 } else { group }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        -1
    }
}

#[cfg(windows)]
fn send_windows_ctrl_break(process_group_id: u32) {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};

    // SAFETY: `leg` starts in its own console process group; Windows scopes
    // this control event to that group rather than the TUI's group.
    unsafe {
        GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, process_group_id);
    }
}

fn process_identity(pid: u32, process: &sysinfo::Process) -> Option<ProcessIdentity> {
    if process.status() == ProcessStatus::Zombie {
        return None;
    }
    Some(ProcessIdentity {
        owner: ProcessOwner::capture(pid).ok()?,
        pgid: process_group(pid),
        executable: process.exe().map(Path::to_path_buf),
    })
}

fn current_identity(identity: &ProcessIdentity) -> bool {
    if identity.owner.inspect() != OwnerState::Alive {
        return false;
    }
    let system = process_table();
    system.processes().iter().any(|(pid, process)| {
        pid.as_u32() == identity.owner.pid
            && process.status() != ProcessStatus::Zombie
            && process_identity(identity.owner.pid, process).as_ref() == Some(identity)
    })
}

fn any_observed_alive(observed: &HashSet<ProcessIdentity>) -> bool {
    observed.iter().any(current_identity)
}

#[cfg(any(windows, test))]
fn terminate_if_birth_token_matches<R>(
    expected_birth_token: &str,
    actual_birth_token: Option<&str>,
    terminate: impl FnOnce() -> R,
) -> Option<R> {
    (actual_birth_token == Some(expected_birth_token)).then(terminate)
}

#[cfg(windows)]
fn terminate_windows_process_if_identity_matches(identity: &ProcessIdentity) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
        TerminateProcess,
    };

    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            0,
            identity.owner.pid,
        )
    };
    if handle.is_null() {
        return false;
    }

    let mut created = unsafe { std::mem::zeroed::<FILETIME>() };
    let mut exited = unsafe { std::mem::zeroed::<FILETIME>() };
    let mut kernel = unsafe { std::mem::zeroed::<FILETIME>() };
    let mut user = unsafe { std::mem::zeroed::<FILETIME>() };
    let birth_token =
        (unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) }
            != 0)
            .then(|| {
                let created =
                    (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
                format!("windows:{created}")
            });
    let terminated = terminate_if_birth_token_matches(
        &identity.owner.birth_token,
        birth_token.as_deref(),
        || unsafe { TerminateProcess(handle, 1) != 0 },
    )
    .unwrap_or(false);
    unsafe {
        CloseHandle(handle);
    }
    terminated
}

fn force_owned_tree(observed: &HashSet<ProcessIdentity>, child: &mut Child, child_running: bool) {
    #[cfg(unix)]
    {
        for identity in observed {
            if current_identity(identity) {
                unsafe {
                    let _ = libc::kill(identity.owner.pid as libc::pid_t, libc::SIGKILL);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        for identity in observed {
            let _ = terminate_windows_process_if_identity_matches(identity);
        }
    }
    if child_running {
        // This Child has not been reaped; its PID still names our process.
        let _ = child.kill();
    }
}

fn write_control(value: &Value) -> io::Result<()> {
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    serde_json::to_writer(&mut writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn write_raw_record(line: &[u8]) -> io::Result<()> {
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writer.write_all(line)?;
    if !line.ends_with(b"\n") {
        writer.write_all(b"\n")?;
    }
    writer.flush()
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
                "stream record too large",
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

fn drain_capped(mut reader: impl Read, limit: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => return kept,
            Ok(count) => {
                let remaining = limit.saturating_sub(kept.len());
                kept.extend_from_slice(&buffer[..count.min(remaining)]);
            }
        }
    }
}

fn startup_exit_diagnostic(status: std::process::ExitStatus, stderr: &[u8]) -> (i32, String) {
    let child_code = exit_code(&status).unwrap_or(1);
    let message = crate::client::supervisor_startup_failure_message(&Some(status), stderr);
    (child_code, message)
}

/// Decides whether a native that exited inside the startup grace failed to
/// start. Only a native that stayed silent did: one that produced a record
/// ran a turn, even when it exited right after.
fn early_exit_is_startup_failure(drained: bool, output_seen: bool) -> bool {
    drained && !output_seen
}

/// Waits for the output reader to reach the end of the native's stdout.
/// Returns whether the reader reached that end inside the grace: a reader
/// that did not means the native's records are still unread, so the caller
/// cannot claim that the native stayed silent.
fn wait_for_output_close(output_closed: &AtomicBool, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    while !output_closed.load(Ordering::SeqCst) {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(STARTUP_POLL);
    }
    true
}

/// Reports a native that exited before it produced any output as a startup
/// failure, with the bounded diagnostic the client turns into a start error.
fn startup_failure(
    stderr_thread: &mut Option<thread::JoinHandle<Vec<u8>>>,
    status: std::process::ExitStatus,
) -> Result<i32, String> {
    let stderr = stderr_thread
        .take()
        .map(|thread| thread.join().unwrap_or_default())
        .unwrap_or_default();
    let (child_code, message) = startup_exit_diagnostic(status, &stderr);
    write_control(&json!({"_supervisor":"error","message":message}))
        .map_err(|error| error.to_string())?;
    Ok(child_code)
}

/// Reports why the native's identity could not be captured. An exiting macOS
/// process loses its process information shortly before `waitpid` can reap it,
/// so a child that looks live gets `STARTUP_GRACE` to finish its exit. Only a
/// child that outlives that grace is killed as an identity failure.
fn identity_capture_failure(child: &mut Child) -> (i32, String) {
    let deadline = Instant::now() + STARTUP_GRACE;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            let stderr = child.stderr.take().expect("leg stderr is piped");
            let stderr = drain_capped(stderr, crate::client::MAX_DIAGNOSTIC_BYTES);
            return startup_exit_diagnostic(status, &stderr);
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(STARTUP_POLL);
    }
    let _ = child.kill();
    let _ = child.wait();
    (
        1,
        "could not verify the native leg process identity".to_string(),
    )
}

fn redact_credentials(stderr: &str) -> String {
    crate::client::redact_credentials(stderr.to_string())
}

fn exit_code(status: &std::process::ExitStatus) -> Option<i32> {
    if let Some(code) = status.code() {
        return Some(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(|signal| 128 + signal)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn session_ids_match_core_filename_contract() {
        assert!(safe_session_id("abc-123_X"));
        assert!(!safe_session_id(""));
        assert!(!safe_session_id("../trail"));
        assert!(!safe_session_id("你好"));
        assert!(native_session_id("sess-12-34"));
        assert!(native_session_id("sess-12-34-5"));
        assert!(!native_session_id("session-12-34"));
        assert!(!native_session_id("sess-12"));
        assert!(!native_session_id("sess-12-x"));
        assert!(!native_session_id("sess-12-34/../trail"));
    }

    #[test]
    fn content_envelope_carries_attachment_identity_without_payload_or_path() {
        let request = StartRequest {
            kind: "start".to_string(),
            leg_path: PathBuf::from("/opt/leg"),
            cwd: PathBuf::from("/workspace"),
            store_dir: PathBuf::from("/state"),
            prompt: "describe".to_string(),
            additional_directories: Vec::new(),
            model: None,
            content: Some(vec![
                ContentBlock::Text {
                    text: "describe".to_string(),
                },
                ContentBlock::Image {
                    source: crate::content::ImageSource::Attachment {
                        id: "upload-1".to_string(),
                        media_type: "image/png".to_string(),
                        byte_len: 5,
                        sha256: "0".repeat(64),
                    },
                },
            ]),
            session: SessionMode::New {
                session_id: "sess-1-2".to_string(),
            },
            attempt: None,
        };
        let mut bytes = Vec::new();

        write_turn_input(&mut bytes, &request).expect("writes envelope");

        let value: Value = serde_json::from_slice(&bytes).expect("valid envelope");
        assert_eq!(value["content"][1]["source"]["type"], "attachment");
        assert_eq!(value["content"][1]["source"]["id"], "upload-1");
        assert!(!value.to_string().contains("/workspace"));
        assert!(!value.to_string().contains("/state"));
        assert!(!value.to_string().contains("aGVsbG8="));
        assert!(value.get("workspace_context").is_none());
    }

    fn text_request(additional_directories: Vec<PathBuf>) -> StartRequest {
        StartRequest {
            kind: "start".to_string(),
            leg_path: PathBuf::from("/opt/leg"),
            cwd: PathBuf::from("/workspace"),
            store_dir: PathBuf::from("/state"),
            prompt: "line one\nline two".to_string(),
            content: None,
            additional_directories,
            model: None,
            session: SessionMode::Existing {
                session_id: "sess-1-2".to_string(),
            },
            attempt: None,
        }
    }

    #[test]
    fn text_turn_without_additional_directories_keeps_the_raw_prompt() {
        let mut bytes = Vec::new();

        write_turn_input(&mut bytes, &text_request(Vec::new())).expect("writes prompt");

        assert_eq!(bytes, b"line one\nline two");
    }

    #[test]
    fn additional_directories_emit_ordered_workspace_context_with_unchanged_body() {
        let mut bytes = Vec::new();
        let request = text_request(vec![PathBuf::from("/extra dir"), PathBuf::from("/another")]);

        write_turn_input(&mut bytes, &request).expect("writes envelope");

        let value: Value = serde_json::from_slice(&bytes).expect("valid envelope");
        assert_eq!(value["schema"], "baton.message/v1");
        assert_eq!(value["body"], "line one\nline two");
        assert!(value.get("content").is_none());
        assert_eq!(
            value["workspace_context"],
            json!({"directories": ["/workspace", "/extra dir", "/another"]})
        );
    }

    #[test]
    fn stream_tool_events_track_process_work_until_its_result() {
        let mut active = HashSet::new();
        update_active_tools(
            br#"{"schema":"leg.exchange.stream/v1","event":"tool_call","tool_use_id":"toolu-1"}"#,
            &mut active,
        );
        assert!(active.contains("toolu-1"));
        update_active_tools(
            br#"{"schema":"leg.exchange.stream/v1","event":"tool_result","tool_use_id":"toolu-1"}"#,
            &mut active,
        );
        assert!(active.is_empty());
    }

    #[test]
    fn process_birth_identity_is_verifiable() {
        #[cfg(target_os = "linux")]
        {
            let owner = ProcessOwner::current().expect("capture current process birth identity");
            assert!(owner.birth_token.starts_with("linux:"));
            assert_eq!(owner.inspect(), OwnerState::Alive);
        }
    }

    #[test]
    fn reused_pid_identity_is_not_terminated() {
        let mut terminated = false;
        let result =
            terminate_if_birth_token_matches("windows:expected", Some("windows:reused"), || {
                terminated = true
            });
        assert_eq!(result, None);
        assert!(!terminated);
    }

    #[test]
    fn an_empty_process_table_is_read_again() {
        let mut reads = 0;
        let system = process_table_from(|| {
            reads += 1;
            let mut system = System::new();
            if reads == 3 {
                system.refresh_processes(ProcessesToUpdate::All, true);
            }
            system
        });
        assert_eq!(reads, 3);
        assert!(
            system
                .processes()
                .keys()
                .any(|pid| pid.as_u32() == std::process::id())
        );
    }

    #[test]
    fn a_process_table_that_stays_empty_stops_at_the_bound() {
        let mut reads = 0;
        let system = process_table_from(|| {
            reads += 1;
            System::new()
        });
        assert_eq!(reads, PROCESS_TABLE_READS);
        assert!(system.processes().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn reused_pid_identity_is_never_signaled() {
        let mut child = Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("start process for identity check");
        let mut identity =
            capture_process_identity(child.id()).expect("capture child process birth identity");
        identity.owner.birth_token.push_str("-reused-pid");

        force_owned_tree(&HashSet::from([identity]), &mut child, false);
        assert!(child.try_wait().expect("inspect child status").is_none());
        child.kill().expect("clean up identity test child");
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn exited_child_startup_diagnostic_reports_status_and_bounds_stderr() {
        let mut child = Command::new("sh")
            .args([
                "-c",
                "printf 'fixture startup failure: ' >&2; head -c 700 /dev/zero >&2; exit 1",
            ])
            .stderr(Stdio::piped())
            .spawn()
            .expect("start early-exit fixture");
        let status = child.wait().expect("wait for early-exit fixture");
        let expected_status = format!("Some({status:?})");

        let stderr = drain_capped(
            child.stderr.take().expect("fixture stderr is piped"),
            crate::client::MAX_DIAGNOSTIC_BYTES,
        );

        let (code, message) = startup_exit_diagnostic(status, &stderr);

        assert_eq!(code, 1);
        assert!(message.contains(&format!(
            "supervisor exited before startup ({expected_status})"
        )));
        assert!(message.contains("fixture startup failure"));
        assert!(message.ends_with('…'));
    }

    #[cfg(unix)]
    #[test]
    fn exiting_child_identity_failure_reports_its_startup_diagnostic() {
        let mut child = Command::new("sh")
            .args([
                "-c",
                "printf 'fixture startup failure' >&2; echo ready; read -r _; exit 1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start exiting identity fixture");
        // The grace must cover only the exit: a loaded host can take longer
        // than the whole grace to start `sh`.
        let mut ready = String::new();
        io::BufReader::new(child.stdout.take().expect("fixture stdout is piped"))
            .read_line(&mut ready)
            .expect("wait for the running fixture");
        assert_eq!(ready, "ready\n");
        let stdin = child.stdin.take().expect("fixture stdin is piped");
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            drop(stdin);
        });

        let (code, message) = identity_capture_failure(&mut child);

        release.join().expect("release the fixture");
        let status = child.wait().expect("read the reaped fixture status");
        assert_eq!(status.code(), Some(1));
        assert_eq!(code, 1);
        assert!(
            message.contains(&format!(
                "supervisor exited before startup (Some({status:?}))"
            )),
            "{message}"
        );
        assert!(message.contains("fixture startup failure"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn live_child_identity_failure_keeps_identity_error() {
        let mut child = Command::new("sleep")
            .arg("5")
            .stderr(Stdio::piped())
            .spawn()
            .expect("start live identity fixture");

        let (code, message) = identity_capture_failure(&mut child);

        assert_eq!(code, 1);
        assert_eq!(message, "could not verify the native leg process identity");
        assert!(
            child
                .try_wait()
                .expect("inspect terminated identity fixture")
                .is_some()
        );
    }

    #[test]
    fn display_probe_releases_primary_before_coordination_guard() {
        let scratch = tempfile::tempdir().expect("scratch directory");
        let store = scratch.path();
        let session_id = "sess-123-456";
        let lock_path = store.join(format!(".leg-ui-session-{session_id}.lock"));
        File::create(&lock_path).expect("create primary lock");

        let (released_tx, released_rx) = mpsc::sync_channel(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel(1);
        let probe_path = lock_path.clone();
        let probe = std::thread::spawn(move || {
            lock_is_held_if_present_after_coordination_release(&probe_path, session_id, || {
                released_tx.send(()).expect("signal guard release");
                resume_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("resume probe");
            })
        });

        released_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("probe released its coordination guard");
        let lock = try_session_lock(store, session_id)
            .expect("acquire session lock after probe")
            .expect("probe must release the primary lock before its guard");
        FileExt::unlock(&lock).expect("release session lock");
        resume_tx.send(()).expect("resume probe");
        assert!(!probe.join().expect("join probe").expect("probe succeeds"));
    }

    #[test]
    fn lock_contention_sentinel_is_recognized_on_all_platforms() {
        assert!(is_lock_contended(&fs2::lock_contended_error()));
        assert!(is_lock_contended(&std::io::Error::from(
            std::io::ErrorKind::WouldBlock,
        )));
        assert!(!is_lock_contended(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "unrelated I/O failure",
        )));
    }

    #[test]
    fn an_early_exit_is_a_startup_failure_only_when_the_native_stayed_silent() {
        assert!(early_exit_is_startup_failure(true, false));
        assert!(!early_exit_is_startup_failure(true, true));
        assert!(!early_exit_is_startup_failure(false, false));
    }

    #[test]
    fn the_output_close_grace_reports_a_reader_that_did_not_reach_the_end() {
        let closed = AtomicBool::new(true);
        assert!(wait_for_output_close(&closed, Duration::from_millis(0)));

        let open = AtomicBool::new(false);
        assert!(!wait_for_output_close(&open, Duration::from_millis(0)));
    }
}
