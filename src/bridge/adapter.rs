//! The host-adapter seam and the fixed host transport.
//!
//! The host owns the transport, the permission prompt, the dispatch, the
//! cancellation, and the user confirmation. The bridge only owns the
//! protocol, so it reaches the host through the [`HostAdapter`] trait: a
//! later mobile slice implements that trait for its platform, and this slice
//! ships the seam plus the one fixed transport the plan names — a Unix
//! socket endpoint in `LEG_BRIDGE_HOST_SOCKET`. The Android host is reached
//! over the `loopback` transport instead.
//!
//! The transport is a socket and nothing else: it never loads a
//! request-selected command, plugin, native library, or endpoint. The
//! endpoint comes from the environment, the request never names one.

use std::collections::hash_map::DefaultHasher;
use std::fmt::Write as _;
#[cfg(unix)]
use std::fs;
use std::hash::{Hash, Hasher};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::protocol::{
    BridgeError, BridgeStatus, MAX_REVIEW_BYTES, MAX_USER_TIMEOUT_MS, MIN_TIMEOUT_MS,
    PROTOCOL_VERSION,
};

/// The largest frame the bridge reads from the host.
pub const MAX_HOST_FRAME_BYTES: usize = 64 * 1024;

/// The longest the bridge waits for one read before it looks at the clock
/// again.
pub(super) const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// The longest the bridge waits for one write attempt before it looks at the
/// clock and at the interrupt flag again.
#[cfg(unix)]
const WRITE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// A request the bridge hands to the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostRequest {
    /// The protocol version the request speaks.
    pub version: u64,
    /// The request id the caller chose.
    pub request_id: String,
    /// The token that ties the host's answer to this request.
    pub nonce: String,
    /// The capability the request names.
    pub capability: String,
    /// The structured input the request carries.
    pub input: Value,
    /// The digest of the input, so the host can bind its approval to it.
    pub input_sha256: String,
    /// The approval token a previous answer issued, when the caller replays it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_token: Option<String>,
}

/// The frame that carries a request to the host.
#[derive(Serialize)]
struct RequestFrame<'a> {
    /// The request itself.
    #[serde(flatten)]
    request: &'a HostRequest,
    /// The time the request has left when the frame goes out.
    ///
    /// The host counts it from the moment the frame arrives, so the work the
    /// bridge did before, such as the wait for the state lock, is not in it.
    timeout_ms: u64,
}

/// The time left until `deadline` in whole milliseconds, within the bounds
/// the host accepts.
fn time_left_ms(deadline: Instant) -> u64 {
    let left = deadline.saturating_duration_since(Instant::now());
    u64::try_from(left.as_millis())
        .unwrap_or(MAX_USER_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_USER_TIMEOUT_MS)
}

/// What the host answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostOutcome {
    /// The capability ran; the answer carries its result.
    Ok(Value),
    /// The capability needs an approval; the answer carries the token and the
    /// review summary the host wants a human to see.
    ApprovalRequired {
        /// The one-time token the host issued.
        approval_token: String,
        /// The reviewable summary of what the host would do.
        review: Value,
    },
    /// The host refused the request.
    Denied {
        /// The stable, machine-readable refusal reason.
        reason: String,
        /// The human-readable refusal detail.
        message: String,
    },
    /// The request was cancelled before it finished.
    Cancelled,
    /// The host cannot serve the capability.
    Unavailable {
        /// The stable, machine-readable reason.
        reason: String,
        /// The human-readable detail.
        message: String,
    },
    /// The host failed, crashed, or broke the protocol.
    Failed {
        /// The stable, machine-readable reason.
        reason: String,
        /// The human-readable detail.
        message: String,
    },
    /// The host did not answer in time.
    TimedOut,
}

/// What the host answered, and whether the request reached it.
///
/// The two are separate facts. A transport that never connected did not
/// deliver the request, so nothing happened and the request id stays free; a
/// transport that carried the request may have started the work, so the id is
/// used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostExchange {
    /// The outcome of the exchange.
    pub outcome: HostOutcome,
    /// Whether the request reached the host.
    pub reached: bool,
}

/// The seam a platform adapter implements.
///
/// The host answers one request at a time; the bridge gives it a deadline and
/// expects one answer before that deadline.
pub trait HostAdapter {
    /// Hands one request to the host and waits for its answer.
    fn dispatch(&mut self, request: &HostRequest, deadline: Instant) -> HostExchange;

    /// Whether a host on this transport may ask the user itself and run a
    /// request without a token in the same exchange.
    fn host_may_ask_user(&self) -> bool {
        false
    }
}

/// The transport the bridge uses when the host configured none.
///
/// The bridge is useless without a host, but it is not broken: it answers
/// with the unavailable status, so a caller learns that no host answered
/// rather than that the request failed.
pub struct UnavailableAdapter;

impl HostAdapter for UnavailableAdapter {
    fn dispatch(&mut self, _request: &HostRequest, _deadline: Instant) -> HostExchange {
        HostExchange {
            outcome: HostOutcome::Unavailable {
                reason: "no_host_transport".to_string(),
                message: "the host configured no capability transport for the guest".to_string(),
            },
            reached: false,
        }
    }
}

/// What went wrong on the connection to the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionError {
    /// The host closed the connection before it answered.
    Closed,
    /// The host's frame was larger than the limit.
    TooLarge,
    /// The connection ran past the request deadline.
    Timeout,
    /// The guest interrupted the request while the connection was busy.
    Cancelled,
    /// The connection itself failed.
    Io(String),
}

/// The connection the transport talks to the host over.
///
/// The seam is small on purpose: the transport writes one frame and reads
/// one frame. A platform that cannot use a Unix socket supplies its own
/// implementation of this trait, and the protocol around it stays the same.
pub trait HostConnection {
    /// Writes one frame to the host, before `deadline`.
    ///
    /// The failure is typed: a write that ran past the deadline and a write
    /// that was cancelled are not the same thing as a broken connection, and
    /// the bridge answers them differently.
    fn send(&mut self, frame: &str, deadline: Instant) -> Result<(), ConnectionError>;

    /// Reads one frame from the host, waiting at most `wait` for it.
    ///
    /// The call returns `Ok(None)` when the host sent nothing within `wait`;
    /// a frame that arrives in pieces stays in the connection's own buffer.
    /// The frame comes back as bytes: the bridge decodes it strictly, so a
    /// frame that is not text never reaches the parser.
    fn receive(&mut self, wait: Duration) -> Result<Option<Vec<u8>>, ConnectionError>;
}

/// The answer the host writes back over the transport.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostReply {
    /// The protocol version the answer speaks.
    version: u64,
    /// The token that ties the answer to the request.
    nonce: String,
    /// The request id the answer belongs to.
    request_id: String,
    /// The outcome of the request.
    status: BridgeStatus,
    /// The capability result, when there is one.
    #[serde(default)]
    result: Option<Value>,
    /// The structured failure, when there is one.
    #[serde(default)]
    error: Option<BridgeError>,
}

/// The fixed host transport: a Unix socket endpoint.
///
/// The host listens on the socket and the guest connects to it. The endpoint
/// comes from the environment, so a request can never choose it.
pub struct SocketHostAdapter {
    /// The socket the bridge connects to.
    path: PathBuf,
}

impl SocketHostAdapter {
    /// Creates a transport that talks to the host through `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The socket the bridge connects to.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl HostAdapter for SocketHostAdapter {
    fn host_may_ask_user(&self) -> bool {
        true
    }

    fn dispatch(&mut self, request: &HostRequest, deadline: Instant) -> HostExchange {
        #[cfg(unix)]
        {
            let target = self.path.clone();
            let stream = match connect_within(
                move || std::os::unix::net::UnixStream::connect(target),
                format!("the host socket {}", self.path.display()),
                deadline,
            ) {
                Ok(stream) => stream,
                // Nothing was carried to the host, so the request id stays
                // free: the caller may try again with the same id.
                Err(ConnectFailure::TimedOut) => {
                    return HostExchange {
                        outcome: HostOutcome::TimedOut,
                        reached: false,
                    };
                }
                Err(ConnectFailure::Cancelled) => {
                    return HostExchange {
                        outcome: HostOutcome::Cancelled,
                        reached: false,
                    };
                }
                Err(ConnectFailure::Unreachable(message)) => {
                    return HostExchange {
                        outcome: HostOutcome::Unavailable {
                            reason: "host_unreachable".to_string(),
                            message,
                        },
                        reached: false,
                    };
                }
            };
            let mut connection =
                match StreamConnection::<std::os::unix::net::UnixStream>::new(stream) {
                    Ok(connection) => connection,
                    Err(error) => {
                        return HostExchange {
                            outcome: HostOutcome::Failed {
                                reason: "transport_error".to_string(),
                                message: transport_message(error),
                            },
                            reached: false,
                        };
                    }
                };
            // The host is connected, so the request may have reached it. A
            // write that failed halfway is not proof that it did not, so the
            // request id is used.
            HostExchange {
                outcome: exchange(&mut connection, request, deadline),
                reached: true,
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (request, deadline);
            HostExchange {
                outcome: HostOutcome::Unavailable {
                    reason: "host_transport_unsupported".to_string(),
                    message:
                        "this platform has no Unix socket transport; the guest runs on a Unix host"
                            .to_string(),
                },
                reached: false,
            }
        }
    }
}

/// Why the transport could not reach the host.
#[cfg(unix)]
pub(super) enum ConnectFailure {
    /// The endpoint could not be reached.
    Unreachable(String),
    /// The deadline ran out before the endpoint answered.
    TimedOut,
    /// The request was cancelled while the bridge was connecting.
    Cancelled,
}

/// Connects to the host within the deadline.
///
/// The connect is a call into the operating system that may block, so it
/// runs beside the bridge rather than in it: the bridge waits for it within
/// the request's deadline, and gives the connection up when the deadline is
/// reached. A connect that finishes later closes its socket and is dropped.
#[cfg(unix)]
pub(super) fn connect_within<S: Send + 'static>(
    connect: impl FnOnce() -> std::io::Result<S> + Send + 'static,
    endpoint: String,
    deadline: Instant,
) -> Result<S, ConnectFailure> {
    use std::sync::mpsc;

    let (sender, receiver) = mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("leg-bridge-connect".to_string())
        .spawn(move || {
            let _ = sender.send(connect());
        });
    if worker.is_err() {
        return Err(ConnectFailure::Unreachable(format!(
            "the bridge could not start a connection to {endpoint}"
        )));
    }

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ConnectFailure::TimedOut);
        }
        if crate::interrupt::is_signaled() {
            return Err(ConnectFailure::Cancelled);
        }
        match receiver.recv_timeout(remaining.min(POLL_INTERVAL)) {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(error)) => {
                return Err(ConnectFailure::Unreachable(format!(
                    "{endpoint} could not be reached: {error}"
                )));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(ConnectFailure::Unreachable(format!(
                    "{endpoint} could not be reached"
                )));
            }
        }
    }
}

/// The connection to the host over a nonblocking socket.
#[cfg(unix)]
pub(super) struct StreamConnection<S> {
    /// The socket the bridge talks to the host over.
    stream: S,
    /// The bytes of a frame that arrived in pieces.
    buffer: Vec<u8>,
}

/// Writes `bytes` of filler over a real host socket, for the tests.
///
/// The helper is test-only: it lets the tests drive the socket write path
/// over a real connection — including a write that stalls because the host
/// stopped reading, which no fake connection can reproduce.
#[cfg(all(test, unix))]
pub(crate) fn write_over_a_socket(
    path: &Path,
    bytes: usize,
    deadline: Instant,
) -> Result<(), ConnectionError> {
    let mut connection = connect_over_a_socket(path)?;
    connection.send(&"x".repeat(bytes), deadline)
}

/// Connects to a real host socket for the transport tests.
///
/// The helper is test-only so a test can send a request and control exactly
/// when the host closes the connection before it calls `receive`.
#[cfg(all(test, unix))]
pub(crate) fn connect_over_a_socket(path: &Path) -> Result<impl HostConnection, ConnectionError> {
    use std::os::unix::net::UnixStream;

    let stream =
        UnixStream::connect(path).map_err(|error| ConnectionError::Io(error.to_string()))?;
    StreamConnection::<std::os::unix::net::UnixStream>::new(stream)
}

#[cfg(unix)]
impl StreamConnection<std::os::unix::net::UnixStream> {
    /// Creates a connection over the Unix socket `stream`.
    fn new(stream: std::os::unix::net::UnixStream) -> Result<Self, ConnectionError> {
        stream.set_nonblocking(true).map_err(not_nonblocking)?;
        Ok(Self {
            stream,
            buffer: Vec::new(),
        })
    }
}

#[cfg(unix)]
impl StreamConnection<std::net::TcpStream> {
    /// Creates a connection over the loopback socket `stream`.
    pub(super) fn over_loopback(stream: std::net::TcpStream) -> Result<Self, ConnectionError> {
        stream.set_nonblocking(true).map_err(not_nonblocking)?;
        Ok(Self {
            stream,
            buffer: Vec::new(),
        })
    }
}

/// The failure of a socket that stays blocking.
#[cfg(unix)]
fn not_nonblocking(error: std::io::Error) -> ConnectionError {
    ConnectionError::Io(format!(
        "the host socket could not be made nonblocking: {error}"
    ))
}

/// Waits until a nonblocking host socket is ready, or until `wait` elapses.
///
/// The socket is polled at least once, so a zero `wait` only looks.
#[cfg(unix)]
fn wait_for_socket(
    stream: &impl AsRawFd,
    events: libc::c_short,
    wait: Duration,
) -> Result<bool, ConnectionError> {
    let deadline = Instant::now() + wait;
    loop {
        if crate::interrupt::is_signaled() {
            return Err(ConnectionError::Cancelled);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = remaining.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
        let mut descriptor = libc::pollfd {
            fd: stream.as_raw_fd(),
            events,
            revents: 0,
        };
        // SAFETY: `descriptor` points to one valid poll descriptor for the
        // duration of the call, and its fd is borrowed from `stream`.
        let ready = unsafe { libc::poll(&mut descriptor, 1, timeout) };
        if ready > 0 {
            if descriptor.revents & libc::POLLNVAL != 0 {
                return Err(ConnectionError::Io(
                    "the host socket is not a valid poll descriptor".to_string(),
                ));
            }
            return Ok(true);
        }
        if ready == 0 {
            return Ok(false);
        }
        let error = std::io::Error::last_os_error();
        if matches!(
            error.kind(),
            std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
        ) {
            continue;
        }
        return Err(ConnectionError::Io(format!(
            "the host socket could not be polled: {error}"
        )));
    }
}

#[cfg(unix)]
impl<S: std::io::Read + std::io::Write + AsRawFd> HostConnection for StreamConnection<S> {
    fn send(&mut self, frame: &str, deadline: Instant) -> Result<(), ConnectionError> {
        let mut bytes = frame.as_bytes().to_vec();
        bytes.push(b'\n');
        self.write_bytes(&bytes, deadline)
    }

    fn receive(&mut self, wait: Duration) -> Result<Option<Vec<u8>>, ConnectionError> {
        if let Some(frame) = self.take_frame()? {
            return Ok(Some(frame));
        }
        let mut chunk = [0u8; 4096];
        match self.read_socket(&mut chunk, wait)? {
            0 => Ok(None),
            count => {
                self.buffer.extend_from_slice(&chunk[..count]);
                self.take_frame()
            }
        }
    }
}

#[cfg(unix)]
impl<S: std::io::Read + std::io::Write + AsRawFd> StreamConnection<S> {
    /// Writes all of `bytes` to the host, before `deadline`.
    pub(super) fn write_bytes(
        &mut self,
        bytes: &[u8],
        deadline: Instant,
    ) -> Result<(), ConnectionError> {
        // The write is bounded by the deadline: the nonblocking socket is
        // polled in short intervals, and the bridge gives the write up when
        // the deadline is reached rather than waiting for a host that stopped
        // reading.
        //
        // The poll gives up on an attempt after a short interval rather than
        // after the whole of the remaining time, so the loop looks at the
        // clock and at the interrupt flag every few tens of milliseconds. A
        // host that stopped reading therefore cannot hold a cancelled request
        // until the deadline.
        let mut written = 0;
        while written < bytes.len() {
            if crate::interrupt::is_signaled() {
                return Err(ConnectionError::Cancelled);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ConnectionError::Timeout);
            }
            let wait = remaining.min(WRITE_POLL_INTERVAL);
            if !wait_for_socket(&self.stream, libc::POLLOUT, wait)? {
                continue;
            }
            match self.stream.write(&bytes[written..]) {
                Ok(0) => {
                    return Err(ConnectionError::Io(
                        "the host socket accepted no bytes".to_string(),
                    ));
                }
                Ok(count) => written += count,
                // The socket buffer is full for now: the loop looks at the
                // clock and at the interrupt flag again before it writes more.
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                // The write was interrupted: the loop looks at the clock and
                // at the interrupt flag again before it writes more.
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => {
                    return Err(ConnectionError::Io(format!(
                        "the host socket could not be written: {error}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Whether the host sent something, or closed.
    pub(super) fn has_input(&self) -> Result<bool, ConnectionError> {
        Ok(!self.buffer.is_empty() || wait_for_socket(&self.stream, libc::POLLIN, Duration::ZERO)?)
    }

    /// Reads the bytes that arrive within `wait` into `chunk`.
    ///
    /// Bytes that came with an earlier frame are first. The answer is 0 when
    /// nothing arrived in time; a host that closed is an error.
    pub(super) fn read_chunk(
        &mut self,
        chunk: &mut [u8],
        wait: Duration,
    ) -> Result<usize, ConnectionError> {
        if !self.buffer.is_empty() {
            let count = self.buffer.len().min(chunk.len());
            chunk[..count].copy_from_slice(&self.buffer[..count]);
            self.buffer.drain(..count);
            return Ok(count);
        }
        self.read_socket(chunk, wait)
    }

    /// Reads what the socket delivers within `wait` into `chunk`.
    fn read_socket(&mut self, chunk: &mut [u8], wait: Duration) -> Result<usize, ConnectionError> {
        if !wait_for_socket(&self.stream, libc::POLLIN, wait)? {
            return Ok(0);
        }
        match self.stream.read(chunk) {
            Ok(0) => Err(ConnectionError::Closed),
            Ok(count) => Ok(count),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Ok(0)
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                if crate::interrupt::is_signaled() {
                    Err(ConnectionError::Cancelled)
                } else {
                    Ok(0)
                }
            }
            Err(error) => Err(ConnectionError::Io(error.to_string())),
        }
    }
}

#[cfg(unix)]
impl<S> StreamConnection<S> {
    /// Takes the frame out of the buffer, when one arrived whole.
    ///
    /// The frame is measured before it is taken: a host that sends a frame
    /// larger than the limit is refused, whether the frame ends in this read
    /// or in a later one.
    fn take_frame(&mut self) -> Result<Option<Vec<u8>>, ConnectionError> {
        if let Some(position) = self.buffer.iter().position(|byte| *byte == b'\n') {
            if position > MAX_HOST_FRAME_BYTES {
                return Err(ConnectionError::TooLarge);
            }
            let frame = self.buffer.drain(..=position).collect::<Vec<u8>>();
            return Ok(Some(frame[..frame.len() - 1].to_vec()));
        }
        if self.buffer.len() > MAX_HOST_FRAME_BYTES {
            return Err(ConnectionError::TooLarge);
        }
        Ok(None)
    }
}

/// Carries one request to the host and reads its answer.
///
/// The exchange is the part of the transport every platform shares: it sends
/// the request, waits for the answer within the deadline, and turns a broken
/// answer into a distinct outcome.
pub fn exchange(
    connection: &mut dyn HostConnection,
    request: &HostRequest,
    deadline: Instant,
) -> HostOutcome {
    if crate::interrupt::is_signaled() {
        return HostOutcome::Cancelled;
    }

    let frame = match serde_json::to_string(&RequestFrame {
        request,
        timeout_ms: time_left_ms(deadline),
    }) {
        Ok(frame) => frame,
        Err(error) => {
            return HostOutcome::Failed {
                reason: "transport_error".to_string(),
                message: format!("the request could not be serialized: {error}"),
            };
        }
    };
    if let Err(error) = connection.send(&frame, deadline) {
        // A write that ran past the deadline and a write that was cancelled
        // are the two outcomes the contract names; a broken connection is a
        // transport failure.
        return match error {
            ConnectionError::Timeout => HostOutcome::TimedOut,
            ConnectionError::Cancelled => HostOutcome::Cancelled,
            other => HostOutcome::Failed {
                reason: "transport_error".to_string(),
                message: transport_message(other),
            },
        };
    }

    loop {
        if crate::interrupt::is_signaled() {
            return HostOutcome::Cancelled;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return HostOutcome::TimedOut;
        }

        match connection.receive(remaining.min(POLL_INTERVAL)) {
            Ok(Some(frame)) => return read_frame(&frame, request),
            Ok(None) => {}
            Err(ConnectionError::Closed) => {
                return HostOutcome::Failed {
                    reason: "host_crashed".to_string(),
                    message: "the host closed the connection without answering".to_string(),
                };
            }
            Err(ConnectionError::TooLarge) => {
                return HostOutcome::Failed {
                    reason: "host_protocol_violation".to_string(),
                    message: format!(
                        "the host's answer is larger than the {MAX_HOST_FRAME_BYTES} byte limit"
                    ),
                };
            }
            Err(ConnectionError::Io(error)) => {
                return HostOutcome::Failed {
                    reason: "host_crashed".to_string(),
                    message: format!("the host's answer could not be read: {error}"),
                };
            }
            Err(ConnectionError::Timeout) => return HostOutcome::TimedOut,
            Err(ConnectionError::Cancelled) => return HostOutcome::Cancelled,
        }
    }
}

/// The message a transport failure carries.
fn transport_message(error: ConnectionError) -> String {
    match error {
        ConnectionError::Io(message) => message,
        ConnectionError::Closed => "the host closed the connection without answering".to_string(),
        ConnectionError::TooLarge => {
            format!("the host's answer is larger than the {MAX_HOST_FRAME_BYTES} byte limit")
        }
        ConnectionError::Timeout => {
            "the host socket could not be written before the deadline".to_string()
        }
        ConnectionError::Cancelled => "the request was cancelled before it finished".to_string(),
    }
}

/// Turns the host's answer into a bridge outcome.
///
/// The frame is measured and decoded before it is parsed: a frame that is
/// larger than the limit is a protocol violation, and a frame that is not
/// valid UTF-8 is a frame the host cannot answer with.
fn read_frame(frame: &[u8], request: &HostRequest) -> HostOutcome {
    if frame.len() > MAX_HOST_FRAME_BYTES {
        return HostOutcome::Failed {
            reason: "host_protocol_violation".to_string(),
            message: format!(
                "the host's answer is larger than the {MAX_HOST_FRAME_BYTES} byte limit"
            ),
        };
    }
    let frame = match std::str::from_utf8(frame) {
        Ok(text) => text,
        Err(_) => {
            return HostOutcome::Failed {
                reason: "host_crashed".to_string(),
                message: "the host's answer is not valid UTF-8".to_string(),
            };
        }
    };
    read_answer(frame, request)
}

/// Turns the host's answer into a bridge outcome.
fn read_answer(frame: &str, request: &HostRequest) -> HostOutcome {
    let reply: HostReply = match serde_json::from_str(frame) {
        Ok(reply) => reply,
        Err(error) => {
            return HostOutcome::Failed {
                reason: "host_crashed".to_string(),
                message: format!("the host's answer could not be read: {error}"),
            };
        }
    };
    if reply.version != PROTOCOL_VERSION {
        return HostOutcome::Failed {
            reason: "host_protocol_violation".to_string(),
            message: format!(
                "the host answered with version {}, not version {PROTOCOL_VERSION}",
                reply.version
            ),
        };
    }
    if reply.nonce != request.nonce || reply.request_id != request.request_id {
        return HostOutcome::Failed {
            reason: "host_protocol_violation".to_string(),
            message: "the host's answer belongs to another request".to_string(),
        };
    }
    outcome_from_reply(reply)
}

/// Turns the host's answer into a bridge outcome.
fn outcome_from_reply(reply: HostReply) -> HostOutcome {
    match reply.status {
        BridgeStatus::Ok => HostOutcome::Ok(reply.result.unwrap_or(Value::Null)),
        BridgeStatus::ApprovalRequired => {
            let result = reply.result.unwrap_or(Value::Null);
            let Some(fields) = result.as_object() else {
                return HostOutcome::Failed {
                    reason: "host_protocol_violation".to_string(),
                    message: "the host asked for an approval without a review summary".to_string(),
                };
            };
            let Some(approval_token) = fields.get("approval_token").and_then(Value::as_str) else {
                return HostOutcome::Failed {
                    reason: "host_protocol_violation".to_string(),
                    message: "the host asked for an approval without a token".to_string(),
                };
            };
            // An approval a human has to answer is worth nothing without a
            // summary of what the host would do, so a host that asks for an
            // approval without one broke the protocol.
            let Some(review) = fields.get("review").filter(|review| !review.is_null()) else {
                return HostOutcome::Failed {
                    reason: "host_protocol_violation".to_string(),
                    message: "the host asked for an approval without a review summary".to_string(),
                };
            };
            if !(review.is_object() || review.is_string()) {
                return HostOutcome::Failed {
                    reason: "host_protocol_violation".to_string(),
                    message: "the host asked for an approval with a review summary that is not \
                               reviewable"
                        .to_string(),
                };
            }
            // An empty summary is not a summary: a human asked to approve
            // nothing learns nothing about what would happen.
            if !review_is_substantive(review) {
                return HostOutcome::Failed {
                    reason: "host_protocol_violation".to_string(),
                    message: "the host asked for an approval with an empty review summary"
                        .to_string(),
                };
            }
            if review.to_string().len() > MAX_REVIEW_BYTES {
                return HostOutcome::Failed {
                    reason: "host_protocol_violation".to_string(),
                    message: format!(
                        "the host asked for an approval with a review summary that is larger than \
                         the {MAX_REVIEW_BYTES} byte limit"
                    ),
                };
            }
            HostOutcome::ApprovalRequired {
                approval_token: approval_token.to_string(),
                review: review.clone(),
            }
        }
        BridgeStatus::Denied => {
            let (reason, message) =
                split_error(reply.error, "denied", "the host refused the request");
            HostOutcome::Denied { reason, message }
        }
        BridgeStatus::Cancelled => HostOutcome::Cancelled,
        BridgeStatus::Unavailable => {
            let (reason, message) = split_error(
                reply.error,
                "unavailable",
                "the host cannot serve the capability",
            );
            HostOutcome::Unavailable { reason, message }
        }
        BridgeStatus::Error => {
            let (reason, message) = split_error(reply.error, "host_error", "the host failed");
            HostOutcome::Failed { reason, message }
        }
    }
}

/// Whether a review summary tells a human something.
///
/// A summary is substantive when it carries content: a string with more than
/// whitespace in it, or an object with at least one field that holds
/// something. An empty string, an empty object, and an object whose fields
/// are all empty are not summaries.
fn review_is_substantive(review: &Value) -> bool {
    match review {
        Value::String(text) => !text.trim().is_empty(),
        Value::Object(fields) => fields.values().any(value_is_substantive),
        _ => false,
    }
}

/// Whether a value carries content a reader can see.
fn value_is_substantive(value: &Value) -> bool {
    match value {
        Value::String(text) => !text.trim().is_empty(),
        Value::Object(fields) => fields.values().any(value_is_substantive),
        Value::Array(items) => items.iter().any(value_is_substantive),
        Value::Number(_) | Value::Bool(_) => true,
        Value::Null => false,
    }
}

/// Splits a structured failure into a reason and a message.
///
/// The host's own strings are bounded on the way in: the answer the bridge
/// writes stays within its limit whatever the host said.
fn split_error(
    error: Option<BridgeError>,
    default_reason: &str,
    default_message: &str,
) -> (String, String) {
    match error {
        Some(error) => {
            let bounded = BridgeError::from_host(&error.reason, &error.message, "");
            (bounded.reason, bounded.message)
        }
        None => (default_reason.to_string(), default_message.to_string()),
    }
}

/// Builds the token that ties one request to its answer.
pub fn new_nonce() -> String {
    let bytes = random_bytes(16).unwrap_or_else(fallback_bytes);
    let mut nonce = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(nonce, "{byte:02x}");
    }
    nonce
}

/// Reads random bytes from the operating system.
#[cfg(unix)]
fn random_bytes(length: usize) -> Option<Vec<u8>> {
    use std::io::Read as _;

    let mut file = fs::File::open("/dev/urandom").ok()?;
    let mut bytes = vec![0u8; length];
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

/// Reads random bytes from the operating system.
#[cfg(not(unix))]
fn random_bytes(_length: usize) -> Option<Vec<u8>> {
    None
}

/// Derives nonce bytes from the clock when the system source is unavailable.
fn fallback_bytes() -> Vec<u8> {
    let mut hasher = DefaultHasher::new();
    unix_seconds().hash(&mut hasher);
    std::process::id().hash(&mut hasher);
    std::time::Instant::now().elapsed().hash(&mut hasher);
    hasher.finish().to_le_bytes().to_vec()
}

/// The current time in seconds since the Unix epoch.
fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}
