//! The loopback transport: how the guest reaches the Android host app.
//!
//! On Android the guest and the host are two apps with two users. They share
//! no directory, so there is no Unix socket both can reach and the host
//! cannot write into the guest workspace. The transport is a TCP connection
//! on 127.0.0.1 that also carries the bytes of a copied file.
//!
//! Every app on the device can open a loopback port, so both sides prove that
//! they hold the secret of the pairing code. The host opens with a random
//! challenge. Every line after it starts with an HMAC-SHA256 over its sender,
//! its place in the exchange, the challenge, and its body; the secret itself
//! is never sent. The digest of a copied file is in such a line, so the bytes
//! are covered too.
//!
//! ```text
//! host   {"leg_bridge":1,"challenge":"<64 hex>"}
//! guest  <hmac> {"frame":<the request frame>,"upload_bytes":<size or null>}
//! host   <hmac> {"upload":{}}                  files.export only
//! guest  <the bytes>
//! guest  <hmac> {"sha256":"<64 hex>"}
//! host   <hmac> {"download":{"copy_id":…,"name":…,"size_bytes":…}}
//! host   <the pieces>                          media.export, files.import
//! host   <hmac> {"reply":<the host's answer>}
//! ```
//!
//! A piece of a download is a length in four big-endian bytes and that many
//! bytes. The length 0 ends a download early, and the reply says why. The
//! host may also reply before it took all bytes of an upload; it then reads
//! on until the guest closes, so the reply is not lost.
//!
//! A download is staged beside its destination and committed after the host
//! answered `ok` with the size and the digest the guest counted itself.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use super::adapter::{
    ConnectFailure, ConnectionError, HostAdapter, HostConnection, HostExchange, HostOutcome,
    HostRequest, POLL_INTERVAL, StreamConnection, connect_within, exchange,
};
use super::protocol::{self, MAX_TIMEOUT_MS, Sha256, hex, sha256};
use super::schema::{self, InputSchema, MAX_TRANSFER_BYTES, is_generated_id, is_safe_basename};

/// The largest piece of a file that is read or written at once.
const CHUNK_BYTES: usize = 128 * 1024;

/// The prefix of a staging directory under the managed root.
const STAGING_PREFIX: &str = ".staging-";

/// The managed root, below the home directory of the guest.
const MANAGED_ROOT: &str = ".local/share/leg/bridge";

/// What the pairing code of the host app holds: `leg1-<port>-<64 hex digits>`.
#[derive(Clone, PartialEq, Eq)]
pub struct Pairing {
    /// The loopback port the host listens on.
    port: u16,
    /// The secret both sides prove.
    secret: [u8; 32],
}

impl Pairing {
    /// Reads a pairing code.
    pub fn parse(code: &str) -> Option<Self> {
        let (port, digits) = code.trim().strip_prefix("leg1-")?.split_once('-')?;
        if !schema::is_checksum(digits) {
            return None;
        }
        let mut secret = [0u8; 32];
        for (index, byte) in secret.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&digits[index * 2..index * 2 + 2], 16).ok()?;
        }
        Some(Self {
            port: port.parse().ok().filter(|port| *port > 0)?,
            secret,
        })
    }
}

/// The transport to the Android host app.
pub struct LoopbackHostAdapter {
    /// The file that holds the pairing code.
    pairing_file: PathBuf,
    /// The directory the copies of the guest live in.
    managed_root: Option<PathBuf>,
}

impl LoopbackHostAdapter {
    /// Creates a transport that reads its pairing code from `pairing_file`
    /// and keeps its copies below `home`.
    pub fn new(pairing_file: impl Into<PathBuf>, home: Option<PathBuf>) -> Self {
        Self {
            pairing_file: pairing_file.into(),
            managed_root: home.map(|home| home.join(MANAGED_ROOT)),
        }
    }

    /// Carries one request to the host.
    ///
    /// The error is an outcome of a request that did not reach the host.
    fn carry(
        &self,
        request: &HostRequest,
        deadline: Instant,
    ) -> Result<HostOutcome, Box<HostOutcome>> {
        let pairing = fs::read_to_string(&self.pairing_file)
            .ok()
            .and_then(|code| Pairing::parse(&code))
            .ok_or_else(|| {
                unavailable(
                    "no_host_transport",
                    "the guest has no valid pairing code of the host app",
                )
            })?;
        let root = self.managed_root.as_deref().ok_or_else(|| {
            failed(
                "io_failure",
                "the guest has no home directory for its copies",
            )
        })?;

        // The file is opened before the host is asked, so the user never
        // confirms the export of a file the guest cannot read.
        let schema = protocol::capability(&request.capability).map(|entry| entry.schema);
        let upload = match schema {
            Some(InputSchema::FilesExport) => Some(open_managed(root, &request.input)?),
            _ => None,
        };
        // A preview moves no bytes.
        let transfer = match (schema, request.approval_token.is_some()) {
            (Some(InputSchema::FilesImport), _) | (Some(InputSchema::MediaExport), true) => {
                Transfer::Download
            }
            (Some(InputSchema::FilesExport), true) => Transfer::Upload,
            _ => Transfer::None,
        };

        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, pairing.port);
        let stream = connect_within(
            move || TcpStream::connect(address),
            "the host app".to_string(),
            deadline,
        )
        .map_err(|failure| match failure {
            ConnectFailure::TimedOut => HostOutcome::TimedOut,
            ConnectFailure::Cancelled => HostOutcome::Cancelled,
            ConnectFailure::Unreachable(message) => HostOutcome::Unavailable {
                reason: "host_unreachable".to_string(),
                message,
            },
        })?;
        let mut stream = StreamConnection::over_loopback(stream).map_err(before_request)?;
        let challenge = read_challenge(&mut stream, deadline).map_err(before_request)?;

        let mut connection = LoopbackConnection {
            stream,
            secret: pairing.secret,
            challenge,
            sent: 0,
            received: 0,
            deadline,
            root,
            transfer,
            upload,
            staged: None,
            failure: None,
        };
        let outcome = exchange(&mut connection, request, deadline);
        if let Some(failure) = connection.failure.take() {
            return Ok(failure);
        }
        let staged = connection.staged.take();
        // The host sees the end of the exchange before the guest commits.
        drop(connection);
        match outcome {
            HostOutcome::Ok(result) if transfer == Transfer::Download => {
                Ok(commit(staged, result, request, schema, deadline))
            }
            // Dropping the staged copy removes it.
            other => Ok(other),
        }
    }
}

impl HostAdapter for LoopbackHostAdapter {
    fn dispatch(&mut self, request: &HostRequest, deadline: Instant) -> HostExchange {
        // The Android host refuses a frame with more than 30 seconds, also
        // for a picker, so a longer request ends after that time.
        let deadline = deadline.min(Instant::now() + Duration::from_millis(MAX_TIMEOUT_MS));
        match self.carry(request, deadline) {
            Ok(outcome) => HostExchange {
                outcome,
                reached: true,
            },
            Err(outcome) => HostExchange {
                outcome: *outcome,
                reached: false,
            },
        }
    }
}

/// Which way the bytes of a request go.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Transfer {
    /// The request carries no file.
    None,
    /// The host sends a file.
    Download,
    /// The guest sends a file.
    Upload,
}

/// The first line of the host.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    /// The version of this transport.
    leg_bridge: u64,
    /// The random challenge of this connection.
    challenge: String,
}

/// An authenticated line of the host.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum HostMessage {
    /// The bytes of a file follow.
    Download {
        /// The id the host gave the copy.
        copy_id: String,
        /// The name of the copy.
        name: String,
        /// How many bytes follow.
        size_bytes: u64,
    },
    /// The host is ready for the bytes of the guest's file.
    Upload {},
    /// The answer to the request.
    Reply(Value),
}

/// The authenticated connection of one request.
struct LoopbackConnection<'a> {
    /// The socket.
    stream: StreamConnection<TcpStream>,
    /// The secret of the pairing code.
    secret: [u8; 32],
    /// The challenge the host opened with.
    challenge: String,
    /// How many lines the guest sent.
    sent: u64,
    /// How many lines the guest received.
    received: u64,
    /// When the request ends.
    deadline: Instant,
    /// The managed root of the guest.
    root: &'a Path,
    /// The transfer the request may still make.
    transfer: Transfer,
    /// The file an export sends, and its size.
    upload: Option<(File, u64)>,
    /// The file the host sent.
    staged: Option<Staged>,
    /// Why the guest itself ended the exchange.
    failure: Option<HostOutcome>,
}

impl HostConnection for LoopbackConnection<'_> {
    fn send(&mut self, frame: &str, deadline: Instant) -> Result<(), ConnectionError> {
        let size = self.upload.as_ref().map(|(_, size)| *size);
        let size = json!(size);
        self.send_line(
            &format!("{{\"frame\":{frame},\"upload_bytes\":{size}}}"),
            deadline,
        )
    }

    fn receive(&mut self, wait: Duration) -> Result<Option<Vec<u8>>, ConnectionError> {
        let Some(line) = self.stream.receive(wait)? else {
            return Ok(None);
        };
        let Some(message) = self.open_line(&line) else {
            return Err(self.fail(failed(
                "host_protocol_violation",
                "the host sent a line without a valid proof of the pairing secret",
            )));
        };
        match message {
            HostMessage::Reply(reply) => Ok(Some(reply.to_string().into_bytes())),
            HostMessage::Download {
                copy_id,
                name,
                size_bytes,
            } if self.transfer == Transfer::Download => {
                self.transfer = Transfer::None;
                self.download(&copy_id, &name, size_bytes)?;
                Ok(None)
            }
            HostMessage::Upload {} if self.transfer == Transfer::Upload => {
                self.transfer = Transfer::None;
                self.upload()?;
                Ok(None)
            }
            _ => Err(self.fail(failed(
                "host_protocol_violation",
                "the host started a transfer the request did not ask for",
            ))),
        }
    }
}

impl LoopbackConnection<'_> {
    /// Ends the exchange with an outcome of the guest's own.
    fn fail(&mut self, outcome: HostOutcome) -> ConnectionError {
        self.failure = Some(outcome);
        ConnectionError::Closed
    }

    /// Ends the exchange because a file of the guest failed.
    fn fail_io(&mut self, what: &str, error: &std::io::Error) -> ConnectionError {
        self.fail(io_outcome(what, error))
    }

    /// Sends one authenticated line.
    fn send_line(&mut self, body: &str, deadline: Instant) -> Result<(), ConnectionError> {
        let proof = proof(&self.secret, "guest", self.sent, &self.challenge, body);
        self.sent += 1;
        self.stream
            .send(&format!("{} {body}", hex(&proof)), deadline)
    }

    /// Checks the proof of one line and reads its body.
    fn open_line(&mut self, line: &[u8]) -> Option<HostMessage> {
        let (claimed, body) = std::str::from_utf8(line).ok()?.split_once(' ')?;
        let expected = hex(&proof(
            &self.secret,
            "host",
            self.received,
            &self.challenge,
            body,
        ));
        self.received += 1;
        if !equal_in_constant_time(claimed.as_bytes(), expected.as_bytes()) {
            return None;
        }
        serde_json::from_str(body).ok()
    }

    /// The error of a request that ended while a file was on its way.
    fn check_time(&self) -> Result<(), ConnectionError> {
        if crate::interrupt::is_signaled() {
            return Err(ConnectionError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(ConnectionError::Timeout);
        }
        Ok(())
    }

    /// Takes the bytes of a file into a staging directory.
    fn download(&mut self, copy_id: &str, name: &str, size: u64) -> Result<(), ConnectionError> {
        if !is_generated_id(copy_id) || !is_safe_basename(name) || size > MAX_TRANSFER_BYTES {
            return Err(self.fail(failed(
                "host_protocol_violation",
                "the host sent a file outside the limits of a transfer",
            )));
        }
        let (mut staged, mut file) = Staged::create(self.root, copy_id, name)
            .map_err(|error| self.fail_io("the copy could not be created", &error))?;
        let mut digest = Sha256::new();
        let mut chunk = vec![0u8; CHUNK_BYTES];
        let mut left = size;
        while left > 0 {
            let mut length = [0u8; 4];
            self.read_exact(&mut length)?;
            let length = u32::from_be_bytes(length) as usize;
            if length == 0 {
                // The reply follows. The staged copy ends here.
                return Ok(());
            }
            if length > CHUNK_BYTES || length as u64 > left {
                return Err(self.fail(failed(
                    "host_protocol_violation",
                    "the host sent more bytes than it announced",
                )));
            }
            self.read_exact(&mut chunk[..length])?;
            digest.update(&chunk[..length]);
            file.write_all(&chunk[..length])
                .map_err(|error| self.fail_io("the copy could not be written", &error))?;
            left -= length as u64;
        }
        file.sync_all()
            .map_err(|error| self.fail_io("the copy could not be written", &error))?;
        staged.size = size;
        staged.sha256 = hex(&digest.finish());
        self.staged = Some(staged);
        Ok(())
    }

    /// Fills `bytes` from the host.
    fn read_exact(&mut self, bytes: &mut [u8]) -> Result<(), ConnectionError> {
        let mut filled = 0;
        while filled < bytes.len() {
            self.check_time()?;
            filled += self
                .stream
                .read_chunk(&mut bytes[filled..], POLL_INTERVAL)?;
        }
        Ok(())
    }

    /// Sends the bytes of the guest's file and their digest.
    ///
    /// The upload ends early when the host replies before it took every byte.
    fn upload(&mut self) -> Result<(), ConnectionError> {
        let Some((mut file, size)) = self.upload.take() else {
            return Err(ConnectionError::Closed);
        };
        let mut digest = Sha256::new();
        let mut chunk = vec![0u8; CHUNK_BYTES];
        let mut left = size;
        while left > 0 {
            self.check_time()?;
            if self.stream.has_input()? {
                return Ok(());
            }
            let wanted = usize::try_from(left).map_or(CHUNK_BYTES, |left| left.min(CHUNK_BYTES));
            let count = file
                .read(&mut chunk[..wanted])
                .and_then(|count| match count {
                    0 => Err(ErrorKind::UnexpectedEof.into()),
                    count => Ok(count),
                })
                .map_err(|error| self.fail_io("the file could not be read", &error))?;
            digest.update(&chunk[..count]);
            self.stream.write_bytes(&chunk[..count], self.deadline)?;
            left -= count as u64;
        }
        let digest = hex(&digest.finish());
        self.send_line(&json!({ "sha256": digest }).to_string(), self.deadline)
    }
}

/// A copy the host sent that is not committed.
///
/// Dropping it removes the staging directory.
struct Staged {
    /// The staging directory, under the managed root.
    directory: PathBuf,
    /// The directory the copy is committed as.
    destination: PathBuf,
    /// The id the host gave the copy.
    copy_id: String,
    /// The name of the copy.
    name: String,
    /// How many bytes the guest counted.
    size: u64,
    /// The digest the guest computed.
    sha256: String,
}

impl Staged {
    /// Creates an empty copy.
    ///
    /// The bridge holds the state lock, so a staging directory that is there
    /// already belongs to a guest process that was killed.
    fn create(root: &Path, copy_id: &str, name: &str) -> std::io::Result<(Self, File)> {
        DirBuilder::new().recursive(true).mode(0o700).create(root)?;
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if entry
                .file_name()
                .as_bytes()
                .starts_with(STAGING_PREFIX.as_bytes())
                && entry.file_type()?.is_dir()
            {
                fs::remove_dir_all(entry.path())?;
            }
        }
        let directory = root.join(format!("{STAGING_PREFIX}{copy_id}"));
        DirBuilder::new().mode(0o700).create(&directory)?;
        let staged = Self {
            destination: root.join(copy_id),
            copy_id: copy_id.to_string(),
            name: name.to_string(),
            size: 0,
            sha256: String::new(),
            directory,
        };
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(staged.directory.join(name))?;
        Ok((staged, file))
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // After a commit the directory has its new name.
        let _ = fs::remove_dir_all(&self.directory);
    }
}

/// Commits the copy when the host's answer describes the bytes that arrived.
fn commit(
    staged: Option<Staged>,
    result: Value,
    request: &HostRequest,
    schema: Option<InputSchema>,
    deadline: Instant,
) -> HostOutcome {
    // The bridge refuses a result outside the schema, with its own message.
    if schema.is_none_or(|schema| schema::validate_result(schema, &request.input, &result).is_err())
    {
        return HostOutcome::Ok(result);
    }
    let Some(staged) = staged.filter(|staged| {
        result["copy_id"] == staged.copy_id.as_str()
            && result["name"] == staged.name.as_str()
            && result["size_bytes"] == staged.size
            && result["sha256"] == staged.sha256.as_str()
    }) else {
        return failed(
            "host_protocol_violation",
            "the host's answer does not describe the file it sent",
        );
    };
    if crate::interrupt::is_signaled() {
        return HostOutcome::Cancelled;
    }
    if Instant::now() >= deadline {
        return HostOutcome::TimedOut;
    }
    // A rename never replaces a directory that holds a file, and it refuses
    // a destination that is anything else than a directory.
    match fs::rename(&staged.directory, &staged.destination) {
        Ok(()) => HostOutcome::Ok(result),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::AlreadyExists | ErrorKind::DirectoryNotEmpty | ErrorKind::NotADirectory
            ) =>
        {
            HostOutcome::Denied {
                reason: "duplicate_destination".to_string(),
                message: "the guest already has a copy with this id".to_string(),
            }
        }
        Err(error) => io_outcome("the copy could not be committed", &error),
    }
}

/// Opens the managed copy an export names, without following a link.
fn open_managed(root: &Path, input: &Value) -> Result<(File, u64), HostOutcome> {
    let refused = |message: &str| HostOutcome::Denied {
        reason: "invalid_selection".to_string(),
        message: message.to_string(),
    };
    let missing = || refused("the guest has no such managed copy");
    let copy_id = input["copy_id"].as_str().unwrap_or_default();
    let name = input["relative_path"]
        .as_str()
        .filter(|_| is_generated_id(copy_id))
        .and_then(|path| schema::managed_name(path, copy_id))
        .ok_or_else(missing)?;

    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root.join(copy_id))
        .map_err(|_| missing())?;
    let name = std::ffi::CString::new(name).map_err(|_| missing())?;
    // SAFETY: the directory descriptor and the name are valid for the call,
    // and a descriptor it returns is owned by nobody else. O_NONBLOCK keeps
    // the open of a pipe from waiting for its other end.
    let file = unsafe {
        let descriptor = libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        );
        if descriptor < 0 {
            return Err(missing());
        }
        File::from_raw_fd(descriptor)
    };
    let metadata = file
        .metadata()
        .map_err(|error| io_outcome("the file could not be read", &error))?;
    if !metadata.is_file() {
        return Err(refused("the managed copy is not a regular file"));
    }
    if metadata.len() > MAX_TRANSFER_BYTES {
        return Err(failed(
            "size_limit",
            "the file is larger than the transfer limit",
        ));
    }
    Ok((file, metadata.len()))
}

/// Reads the first line of the host.
fn read_challenge(
    stream: &mut StreamConnection<TcpStream>,
    deadline: Instant,
) -> Result<String, ConnectionError> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ConnectionError::Timeout);
        }
        if let Some(line) = stream.receive(left.min(POLL_INTERVAL))? {
            return serde_json::from_slice::<Hello>(&line)
                .ok()
                .filter(|hello| hello.leg_bridge == 1 && schema::is_checksum(&hello.challenge))
                .map(|hello| hello.challenge)
                .ok_or(ConnectionError::Closed);
        }
    }
}

/// The proof of one line.
fn proof(secret: &[u8; 32], sender: &str, index: u64, challenge: &str, body: &str) -> [u8; 32] {
    hmac_sha256(
        secret,
        format!("{sender}:{index}\n{challenge}\n{body}").as_bytes(),
    )
}

/// HMAC-SHA256 (RFC 2104) with a key that fits one block.
pub(super) fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    debug_assert!(key.len() <= 64);
    let pad = |byte: u8| {
        let mut block = [byte; 64];
        for (slot, key) in block.iter_mut().zip(key) {
            *slot ^= key;
        }
        block
    };
    let inner = sha256(&[&pad(0x36), message].concat());
    sha256(&[pad(0x5c).as_slice(), &inner].concat())
}

/// Compares two proofs without telling where they differ.
fn equal_in_constant_time(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0, |difference, (left, right)| difference | (left ^ right))
            == 0
}

/// The outcome of a connection that broke before the request was sent.
fn before_request(error: ConnectionError) -> HostOutcome {
    match error {
        ConnectionError::Timeout => HostOutcome::TimedOut,
        ConnectionError::Cancelled => HostOutcome::Cancelled,
        _ => unavailable(
            "host_unreachable",
            "the port of the pairing code is not served by the host app",
        ),
    }
}

/// The outcome of a local file operation that failed.
fn io_outcome(what: &str, error: &std::io::Error) -> HostOutcome {
    match error.kind() {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => {
            failed("insufficient_space", "the guest has no space for the copy")
        }
        kind => failed("io_failure", &format!("{what}: {kind}")),
    }
}

/// A failure with a stable reason.
fn failed(reason: &str, message: &str) -> HostOutcome {
    HostOutcome::Failed {
        reason: reason.to_string(),
        message: message.to_string(),
    }
}

/// An unavailable host with a stable reason.
fn unavailable(reason: &str, message: &str) -> HostOutcome {
    HostOutcome::Unavailable {
        reason: reason.to_string(),
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_the_published_vectors() {
        // RFC 4231, test cases 1 and 2.
        for (key, message, expected) in [
            (
                [0x0b; 20].as_slice(),
                "Hi There",
                "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
            ),
            (
                b"Jefe".as_slice(),
                "what do ya want for nothing?",
                "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            ),
        ] {
            assert_eq!(hex(&hmac_sha256(key, message.as_bytes())), expected);
        }
    }

    /// The host app has the same vector (`ProofTest.java`).
    #[test]
    fn a_line_proof_matches_the_host() {
        let secret = [7u8; 32];
        let challenge = "ab".repeat(32);
        assert_eq!(
            hex(&proof(&secret, "guest", 0, &challenge, "{\"é\":1}")),
            "9294221d4fcdb68097cad35297f3d38d34c4540941a21ce95d5c9791ce9ef846"
        );
    }

    #[test]
    fn a_pairing_code_is_read_strictly() {
        let digits = "0f".repeat(32);
        let pairing = Pairing::parse(&format!("leg1-40123-{digits}\n")).expect("a valid code");
        assert!(pairing.port == 40123 && pairing.secret == [0x0f; 32]);
        for code in [
            String::new(),
            format!("leg1-0-{digits}"),
            format!("leg1-65536-{digits}"),
            format!("leg2-40123-{digits}"),
            format!("leg1-40123-{}", digits.to_uppercase()),
            format!("leg1-40123-{}", &digits[2..]),
        ] {
            assert!(Pairing::parse(&code).is_none(), "accepted {code:?}");
        }
    }
}
