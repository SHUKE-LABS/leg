//! Authenticated loopback HTTP host for companion session control.

mod attachments;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, Path as RoutePath, Query, Request, State};
use axum::http::header::{AUTHORIZATION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, ORIGIN};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response, Sse, sse::Event};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use fs2::FileExt;
use leg_ui_client::{
    AttachmentRef, CatalogError, CatalogRunState, CatalogSession, CatalogTurn, ContentBlock,
    RouteSwitch, SessionCatalog, SessionCatalogConfig, SessionInterface, StreamEvent, TurnOutcome,
    TurnStopHandle, startup_failure_text, turn_fingerprint,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, broadcast};

const INDEX_HTML: &str = include_str!("assets/index.html");
const APP_JS: &str = include_str!("assets/app.js");
const CONTROLLER_JS: &str = include_str!("assets/controller.js");
#[cfg(feature = "browser-e2e-themes")]
const THEME_REGISTRY_JS: &str = include_str!("assets/themes/registry-e2e.js");
#[cfg(not(feature = "browser-e2e-themes"))]
const THEME_REGISTRY_JS: &str = include_str!("assets/themes/registry.js");
const DEFAULT_THEME_JS: &str = include_str!("assets/themes/default.js");
const DEFAULT_THEME_HTML: &str = include_str!("assets/themes/default.html");
const DEFAULT_THEME_CSS: &str = include_str!("assets/themes/default.css");
const SHARED_RENDERER_JS: &str = include_str!("assets/themes/shared-renderer.js");
#[cfg(feature = "browser-e2e-themes")]
const FIXTURE_THEME_JS: &str = include_str!("assets/themes/fixture.js");
#[cfg(feature = "browser-e2e-themes")]
const FIXTURE_THEME_HTML: &str = include_str!("assets/themes/fixture.html");
#[cfg(feature = "browser-e2e-themes")]
const FIXTURE_THEME_CSS: &str = include_str!("assets/themes/fixture.css");
/// Fixed default so the launch address stays stable across restarts.
pub const DEFAULT_PORT: u16 = 13579;
const STORE_NAME: &str = "web-host-state.json";
const LOCK_NAME: &str = ".leg-web.lock";
const STORE_VERSION: u32 = 1;
const DEFAULT_EVENT_BUFFER: usize = 256;
const DEFAULT_RECEIPTS: usize = 128;
const MAX_BODY_BYTES: usize = 64 * 1024;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug)]
pub struct HostConfig {
    /// Only `127.0.0.1` is accepted. Port `0` asks the OS for a free port.
    pub bind_addr: SocketAddr,
    pub catalog: SessionCatalogConfig,
    pub event_buffer: usize,
    pub receipt_limit: usize,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, DEFAULT_PORT)),
            catalog: SessionCatalogConfig::default(),
            event_buffer: DEFAULT_EVENT_BUFFER,
            receipt_limit: DEFAULT_RECEIPTS,
        }
    }
}

#[derive(Debug)]
pub enum HostError {
    BindAddress(SocketAddr),
    PortInUse(SocketAddr),
    Io(io::Error),
    Catalog(CatalogError),
    State(String),
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BindAddress(addr) => write!(
                f,
                "refusing Web bind address {addr}; leg-web binds only 127.0.0.1"
            ),
            Self::PortInUse(addr) => write!(
                f,
                "{addr} is already in use; pass --bind 127.0.0.1:<port>, or 127.0.0.1:0 for any free port"
            ),
            Self::Io(error) => write!(f, "Web host I/O failed: {error}"),
            Self::Catalog(error) => write!(f, "could not open the shared session catalog: {error}"),
            Self::State(message) => write!(f, "Web host state is invalid: {message}"),
        }
    }
}

impl std::error::Error for HostError {}

impl From<io::Error> for HostError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<CatalogError> for HostError {
    fn from(error: CatalogError) -> Self {
        Self::Catalog(error)
    }
}

#[derive(Clone)]
pub struct Host {
    state: HostState,
    bind_addr: SocketAddr,
}

pub struct BoundHost {
    host: Host,
    listener: TcpListener,
    addr: SocketAddr,
}

impl Host {
    pub fn open(config: HostConfig) -> Result<Self, HostError> {
        validate_bind_address(config.bind_addr)?;
        if config.event_buffer == 0 || config.receipt_limit == 0 {
            return Err(HostError::State(
                "event buffer and receipt retention must be positive".into(),
            ));
        }
        let catalog = SessionCatalog::open(config.catalog)?;
        let attachments = attachments::AttachmentStore::open(catalog.sessions_dir())
            .map_err(|error| HostError::State(error.to_string()))?;
        attachments.cleanup_expired();
        let durable =
            DurableStore::open(catalog.state_dir().join(STORE_NAME), config.receipt_limit)?;
        let live_namespaces = catalog
            .list()?
            .into_iter()
            .map(|session| session.id)
            .chain(durable.read(|data| {
                data.aliases
                    .iter()
                    .flat_map(|(actual, ledger)| [actual.clone(), ledger.clone()])
                    .collect::<Vec<_>>()
            }))
            .collect::<HashSet<_>>();
        attachments.cleanup_orphans(&live_namespaces);
        let host_lock = acquire_host_lock(catalog.state_dir())?;
        let token = random_hex(32)?;
        let runtime = Runtime::default();
        let (shutdown_tx, _) = broadcast::channel(1);
        let state = HostState {
            inner: Arc::new(HostInner {
                catalog,
                attachments,
                token,
                authority: Arc::new(Mutex::new(None)),
                durable,
                runtime: Mutex::new(runtime),
                attachment_reservations: Mutex::new(HashSet::new()),
                acceptance_gates: Mutex::new(HashMap::new()),
                #[cfg(test)]
                test_hooks: TestHooks::default(),
                workers: Mutex::new(Vec::new()),
                shutdown_tx,
                shutting_down: AtomicBool::new(false),
                _host_lock: host_lock,
                event_buffer: config.event_buffer,
                receipt_limit: config.receipt_limit,
            }),
        };
        state.recover_after_restart()?;
        Ok(Self {
            state,
            bind_addr: config.bind_addr,
        })
    }

    pub async fn bind(self) -> Result<BoundHost, HostError> {
        let listener =
            TcpListener::bind(self.bind_addr)
                .await
                .map_err(|error| match error.kind() {
                    io::ErrorKind::AddrInUse => HostError::PortInUse(self.bind_addr),
                    _ => HostError::Io(error),
                })?;
        let addr = listener.local_addr()?;
        *lock(&self.state.inner.authority) = Some(authority_for(addr));
        Ok(BoundHost {
            host: self,
            listener,
            addr,
        })
    }
}

impl BoundHost {
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Contains the one-time bootstrap token only in the URL fragment.
    pub fn launch_url(&self) -> String {
        format!(
            "http://{}/#{}",
            authority_for(self.addr),
            self.host.state.inner.token
        )
    }

    pub fn router(&self) -> Router {
        build_router(self.host.state.clone())
    }

    pub async fn serve<F>(self, shutdown: F) -> Result<(), HostError>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let router = self.router();
        let shutdown_state = self.host.state.clone();
        let shutdown_state_for_signal = shutdown_state.clone();
        let graceful_shutdown = async move {
            shutdown.await;
            shutdown_state_for_signal.shutdown();
        };
        let result = axum::serve(self.listener, router)
            .with_graceful_shutdown(graceful_shutdown)
            .await
            .map_err(HostError::Io);
        shutdown_state.shutdown();
        result
    }
}

#[derive(Clone)]
struct HostState {
    inner: Arc<HostInner>,
}

struct HostInner {
    catalog: SessionCatalog,
    attachments: attachments::AttachmentStore,
    token: String,
    authority: Arc<Mutex<Option<String>>>,
    durable: DurableStore,
    runtime: Mutex<Runtime>,
    attachment_reservations: Mutex<HashSet<String>>,
    acceptance_gates: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    #[cfg(test)]
    test_hooks: TestHooks,
    workers: Mutex<Vec<JoinHandle<()>>>,
    shutdown_tx: broadcast::Sender<()>,
    shutting_down: AtomicBool,
    // Holding the lock file keeps the single-host claim process-owned.
    _host_lock: File,
    event_buffer: usize,
    receipt_limit: usize,
}

#[cfg(test)]
#[derive(Default)]
struct TestHooks {
    pause_after_durable_receipt: Mutex<Option<AcceptancePause>>,
    gate_attempts: Mutex<Option<tokio::sync::mpsc::UnboundedSender<&'static str>>>,
}

#[cfg(test)]
struct AcceptancePause {
    entered: std::sync::mpsc::Sender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

#[derive(Default)]
struct Runtime {
    sessions: HashMap<String, SessionRuntime>,
    aliases: HashMap<String, String>,
    selected_by_tab: HashMap<String, String>,
}

struct SessionRuntime {
    events: VecDeque<HostEvent>,
    wake: broadcast::Sender<u64>,
    active: Option<ActiveRun>,
    live: Option<LiveSnapshot>,
}

struct ActiveRun {
    turn_id: String,
    stop: PendingStop,
    stop_requested: bool,
    attachment_ids: HashSet<String>,
}

#[derive(Clone)]
struct PendingStop {
    inner: Arc<PendingStopInner>,
}

struct PendingStopInner {
    requested: AtomicBool,
    handle: Mutex<Option<TurnStopHandle>>,
}

impl PendingStop {
    fn new() -> Self {
        Self {
            inner: Arc::new(PendingStopInner {
                requested: AtomicBool::new(false),
                handle: Mutex::new(None),
            }),
        }
    }

    fn requested(&self) -> bool {
        self.inner.requested.load(Ordering::Acquire)
    }

    fn stop(&self) -> Result<(), ()> {
        self.inner.requested.store(true, Ordering::Release);
        if let Some(handle) = lock(&self.inner.handle).as_ref() {
            handle.stop().map_err(|_| ())?;
        }
        Ok(())
    }

    fn attach(&self, handle: TurnStopHandle) {
        *lock(&self.inner.handle) = Some(handle.clone());
        if self.inner.requested.load(Ordering::Acquire) {
            let _ = handle.stop();
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LiveSnapshot {
    turn_id: String,
    turn_index: Option<u64>,
    prompt: String,
    text: String,
    status: String,
    started_at_ms: u64,
    provider: Option<String>,
    /// The model that serves the turn: the configured one until leg reports
    /// that another route took over.
    model: Option<String>,
    active_tool: Option<Value>,
    tools: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    route_switches: Vec<RouteSwitch>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostEvent {
    session_id: String,
    turn_id: String,
    cursor: u64,
    kind: String,
    data: Value,
}

type EventSubscription = (Vec<HostEvent>, Option<Value>, broadcast::Receiver<u64>, u64);

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReceiptStatus {
    Accepted,
    Running,
    Succeeded,
    Failed,
    Stopped,
    Incomplete,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    request_id: u64,
    prompt_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_only_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attachment_ids_sha256: Option<String>,
    turn_id: String,
    status: ReceiptStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outcome: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery_evidence: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionLedger {
    high_water: u64,
    cursor: u64,
    #[serde(default)]
    receipts: VecDeque<Receipt>,
}

#[derive(Debug, PartialEq)]
enum SubmissionDecision {
    New,
    Replay(Receipt),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubmissionReject {
    Stale,
    Conflict,
    Unexpected,
    Exhausted,
}

#[derive(Clone)]
struct NewSubmission {
    requested_id: String,
    ledger_id: String,
    bound_session_id: Option<String>,
    request_id: u64,
    turn_id: String,
    prompt: String,
    content: Option<Vec<ContentBlock>>,
    attachment_ids: Vec<String>,
    attachment_namespace: String,
    retry_turn_index: Option<u64>,
    stop: PendingStop,
}

struct SubmissionAcceptance {
    receipt: SubmissionReceipt,
}

fn submission_decision(
    ledger: Option<&SessionLedger>,
    request_id: u64,
    prompt_hash: &str,
) -> Result<SubmissionDecision, SubmissionReject> {
    let high_water = ledger.map(|ledger| ledger.high_water).unwrap_or(0);
    let Some(next_id) = high_water.checked_add(1) else {
        return Err(SubmissionReject::Exhausted);
    };
    if request_id < next_id {
        let receipt = ledger
            .and_then(|ledger| {
                ledger
                    .receipts
                    .iter()
                    .find(|receipt| receipt.request_id == request_id)
            })
            .ok_or(SubmissionReject::Stale)?;
        if !constant_time_eq(receipt.prompt_sha256.as_bytes(), prompt_hash.as_bytes()) {
            return Err(SubmissionReject::Conflict);
        }
        return Ok(SubmissionDecision::Replay(receipt.clone()));
    }
    if request_id != next_id {
        return Err(SubmissionReject::Unexpected);
    }
    Ok(SubmissionDecision::New)
}

fn prompt_only_fingerprint(prompt: &str) -> String {
    turn_fingerprint(prompt, None)
}

fn attachment_ids_fingerprint(ids: &[String]) -> String {
    let bytes = serde_json::to_vec(ids).expect("attachment IDs are serializable");
    hex(&Sha256::digest(bytes))
}

fn is_startup_failure(outcome: &Value) -> bool {
    outcome["reason"] == "startup_failed"
}

fn is_terminal_receipt(status: ReceiptStatus) -> bool {
    matches!(
        status,
        ReceiptStatus::Succeeded
            | ReceiptStatus::Failed
            | ReceiptStatus::Stopped
            | ReceiptStatus::Incomplete
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DurableData {
    version: u32,
    #[serde(default)]
    sessions: HashMap<String, SessionLedger>,
    /// A new draft becomes a real leg session at the first turn_start event.
    #[serde(default)]
    aliases: HashMap<String, String>,
}

impl Default for DurableData {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            sessions: HashMap::new(),
            aliases: HashMap::new(),
        }
    }
}

#[derive(Clone)]
struct DurableStore {
    path: PathBuf,
    data: Arc<Mutex<DurableData>>,
}

impl DurableStore {
    fn open(path: PathBuf, receipt_limit: usize) -> Result<Self, HostError> {
        let data = match fs::read(&path) {
            Ok(bytes) => {
                let data: DurableData = serde_json::from_slice(&bytes)
                    .map_err(|error| HostError::State(error.to_string()))?;
                if data.version != STORE_VERSION {
                    return Err(HostError::State(format!(
                        "unsupported state version {}",
                        data.version
                    )));
                }
                data
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => DurableData::default(),
            Err(error) => return Err(error.into()),
        };
        let store = Self {
            path,
            data: Arc::new(Mutex::new(data)),
        };
        store.transact(|data| {
            for ledger in data.sessions.values_mut() {
                while ledger.receipts.len() > receipt_limit {
                    ledger.receipts.pop_front();
                }
                for receipt in ledger.receipts.iter_mut().filter(|receipt| {
                    matches!(
                        receipt.status,
                        ReceiptStatus::Accepted | ReceiptStatus::Running
                    )
                }) {
                    receipt.status = ReceiptStatus::Incomplete;
                    receipt.recovery_evidence =
                        Some("host_restart_requires_explicit_submission".into());
                }
            }
            Ok(())
        })?;
        Ok(store)
    }

    fn transact<T>(
        &self,
        update: impl FnOnce(&mut DurableData) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let mut data = lock(&self.data);
        let previous = data.clone();
        let result = update(&mut data)?;
        if let Err(error) = write_atomic(&self.path, &data) {
            *data = previous;
            return Err(error.into());
        }
        Ok(result)
    }

    fn read<T>(&self, read: impl FnOnce(&DurableData) -> T) -> T {
        read(&lock(&self.data))
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSession {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameSession {
    name: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetWorkspace {
    cwd: String,
}

#[derive(Clone, Debug, Deserialize)]
struct DirectoryQuery {
    path: String,
}

#[derive(Clone, Debug, Serialize)]
struct DirectoryListing {
    path: String,
    parent: Option<String>,
    directories: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkspacePathError {
    NotAbsolute,
    HomeUnresolved,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectSession {
    session_id: String,
    tab_id: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitTurn {
    request_id: u64,
    prompt: String,
    #[serde(default)]
    attachments: Option<Vec<String>>,
    #[serde(default)]
    retry_turn_index: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
struct EventQuery {
    #[serde(default)]
    after: u64,
}

#[derive(Clone, Debug, Serialize)]
struct Snapshot {
    session: CatalogSession,
    turn_id: Option<String>,
    cursor: u64,
    next_request_id: Option<u64>,
    high_water: u64,
    last_submission: Option<Receipt>,
    active: Option<LiveSnapshot>,
    recovery_required: bool,
}

#[derive(Clone, Debug, Serialize)]
struct SubmissionReceipt {
    request_id: u64,
    turn_id: String,
    session_id: String,
    status: ReceiptStatus,
    duplicate: bool,
}

#[derive(Debug)]
struct ApiError(StatusCode, &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

fn api_error(status: StatusCode, message: &'static str) -> ApiError {
    ApiError(status, message)
}

fn home_directory() -> Option<PathBuf> {
    let candidates = if cfg!(windows) {
        [std::env::var_os("USERPROFILE"), std::env::var_os("HOME")]
    } else {
        [std::env::var_os("HOME"), None]
    };
    candidates
        .into_iter()
        .flatten()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .find(|path| path.is_absolute())
}

fn resolve_workspace_path(value: &str, home: Option<&Path>) -> Result<PathBuf, WorkspacePathError> {
    let tilde_suffix = if value == "~" {
        Some("")
    } else {
        value
            .strip_prefix("~/")
            .or_else(|| value.strip_prefix("~\\"))
    };

    if let Some(suffix) = tilde_suffix {
        let home = home
            .filter(|path| path.is_absolute())
            .ok_or(WorkspacePathError::HomeUnresolved)?;
        let mut relative = PathBuf::new();
        for component in suffix.split(['/', '\\']).filter(|part| !part.is_empty()) {
            relative.push(component);
        }
        return Ok(home.join(relative));
    }

    let path = PathBuf::from(value);
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(WorkspacePathError::NotAbsolute)
    }
}

fn workspace_path_error(error: WorkspacePathError) -> ApiError {
    match error {
        WorkspacePathError::NotAbsolute => {
            api_error(StatusCode::BAD_REQUEST, "workspace_must_be_absolute")
        }
        WorkspacePathError::HomeUnresolved => {
            api_error(StatusCode::BAD_REQUEST, "workspace_home_unresolved")
        }
    }
}

fn directory_io_error(error: io::Error) -> ApiError {
    match error.kind() {
        io::ErrorKind::NotFound => api_error(StatusCode::NOT_FOUND, "directory_not_found"),
        io::ErrorKind::NotADirectory => {
            api_error(StatusCode::BAD_REQUEST, "directory_not_a_directory")
        }
        io::ErrorKind::PermissionDenied => api_error(StatusCode::FORBIDDEN, "directory_unreadable"),
        _ => api_error(StatusCode::INTERNAL_SERVER_ERROR, "directory_unreadable"),
    }
}

fn directory_parent(path: &Path) -> Option<&Path> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty() && *parent != path)
}

fn directory_is_hidden(entry: &fs::DirEntry, name: &str) -> bool {
    if name.starts_with('.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        entry
            .metadata()
            .is_ok_and(|metadata| metadata.file_attributes() & 0x2 != 0)
    }
    #[cfg(not(windows))]
    {
        let _ = entry;
        false
    }
}

fn directory_entries(
    entries: impl IntoIterator<Item = io::Result<fs::DirEntry>>,
) -> Vec<(bool, String)> {
    let mut directories = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let is_directory = if file_type.is_dir() {
            true
        } else if file_type.is_symlink() {
            fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_dir())
        } else {
            false
        };
        if !is_directory {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        directories.push((directory_is_hidden(&entry, &name), name));
    }
    directories
}

fn build_router(state: HostState) -> Router {
    let attachment_routes = Router::new()
        .route("/api/sessions/{id}/attachments", post(upload_attachment))
        .route(
            "/api/sessions/{id}/attachments/{attachment_id}",
            delete(delete_attachment),
        )
        .layer(DefaultBodyLimit::max(attachments::MAX_UPLOAD_BODY_BYTES));
    let router = Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/controller.js", get(controller_js))
        .route("/themes/registry.js", get(theme_registry_js))
        .route("/themes/default.js", get(default_theme_js))
        .route("/themes/default.html", get(default_theme_html))
        .route("/themes/default.css", get(default_theme_css))
        .route("/themes/shared-renderer.js", get(shared_renderer_js))
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route("/api/fs/dirs", get(list_directories))
        .route("/api/sessions/select", post(select_session))
        .route("/api/sessions/{id}", get(get_session).patch(rename_session))
        .route("/api/sessions/{id}/workspace", put(set_workspace))
        .route("/api/sessions/{id}/submit", post(submit_turn))
        .route("/api/sessions/{id}/stop", post(stop_turn))
        .route("/api/sessions/{id}/snapshot", get(get_snapshot))
        .route("/api/sessions/{id}/events", get(events))
        // Keep the legacy JSON API capped at 64 KiB. The attachment routes
        // are merged after this layer and carry their own multipart limit.
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES));
    #[cfg(feature = "browser-e2e-themes")]
    let router = router
        .route("/themes/fixture.js", get(fixture_theme_js))
        .route("/themes/fixture.html", get(fixture_theme_html))
        .route("/themes/fixture.css", get(fixture_theme_css));
    router
        .merge(attachment_routes)
        .layer(middleware::from_fn_with_state(state.clone(), guard_request))
        .with_state(state)
}

async fn guard_request(State(state): State<HostState>, request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    let api = path.starts_with("/api/");
    let expected_authority = lock(&state.inner.authority).clone();
    let Some(expected_authority) = expected_authority else {
        return api_error(StatusCode::SERVICE_UNAVAILABLE, "host_not_ready").into_response();
    };
    let host_matches = request
        .headers()
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case(&expected_authority));
    let uri_authority_matches = request
        .uri()
        .authority()
        .is_none_or(|authority| authority.as_str().eq_ignore_ascii_case(&expected_authority));
    if !host_matches || !uri_authority_matches {
        return api_error(StatusCode::BAD_REQUEST, "invalid_host").into_response();
    }

    if api {
        let origin_matches = request
            .headers()
            .get(ORIGIN)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|origin| origin == format!("http://{expected_authority}"));
        let origin_present = request.headers().contains_key(ORIGIN);
        let unsafe_method = !matches!(
            *request.method(),
            Method::GET | Method::HEAD | Method::OPTIONS
        );
        if (origin_present || unsafe_method) && !origin_matches {
            return api_error(StatusCode::FORBIDDEN, "invalid_origin").into_response();
        }
        if !authorization_matches(request.headers().get(AUTHORIZATION), &state.inner.token) {
            return api_error(StatusCode::UNAUTHORIZED, "unauthorized").into_response();
        }
    } else if !is_embedded_asset(&path) {
        return api_error(StatusCode::NOT_FOUND, "not_found").into_response();
    } else if request.method() != Method::GET {
        return api_error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed").into_response();
    }

    let mut response = next.run(request).await;
    if api && !response.status().is_success() && !response_is_json(&response) {
        let status = response.status();
        response = api_error(status, api_rejection_code(&path, status)).into_response();
    }
    response.headers_mut().insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    response
        .headers_mut()
        .insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    if !api {
        response.headers_mut().insert(
            CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'",
            ),
        );
    }
    response
}

fn response_is_json(response: &Response) -> bool {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(';').next().is_some_and(|media_type| {
                media_type.trim().eq_ignore_ascii_case("application/json")
            })
        })
}

fn api_rejection_code(path: &str, status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST if path.ends_with("/events") => "invalid_cursor",
        StatusCode::BAD_REQUEST if path.contains("/attachments") => "attachment_invalid",
        StatusCode::BAD_REQUEST => "invalid_request",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
        StatusCode::PAYLOAD_TOO_LARGE if path.contains("/attachments") => "attachment_too_large",
        StatusCode::PAYLOAD_TOO_LARGE => "request_too_large",
        StatusCode::UNSUPPORTED_MEDIA_TYPE => "unsupported_media_type",
        StatusCode::UNPROCESSABLE_ENTITY => "invalid_request",
        status if status.is_server_error() => "internal_error",
        _ => "invalid_request",
    }
}

async fn index() -> Response {
    static_response("text/html; charset=utf-8", INDEX_HTML)
}

async fn app_js() -> Response {
    static_response("text/javascript; charset=utf-8", APP_JS)
}

async fn controller_js() -> Response {
    static_response("text/javascript; charset=utf-8", CONTROLLER_JS)
}

async fn theme_registry_js() -> Response {
    static_response("text/javascript; charset=utf-8", THEME_REGISTRY_JS)
}

async fn default_theme_js() -> Response {
    static_response("text/javascript; charset=utf-8", DEFAULT_THEME_JS)
}

async fn default_theme_html() -> Response {
    static_response("text/html; charset=utf-8", DEFAULT_THEME_HTML)
}

async fn default_theme_css() -> Response {
    static_response("text/css; charset=utf-8", DEFAULT_THEME_CSS)
}

async fn shared_renderer_js() -> Response {
    static_response("text/javascript; charset=utf-8", SHARED_RENDERER_JS)
}

#[cfg(feature = "browser-e2e-themes")]
async fn fixture_theme_js() -> Response {
    static_response("text/javascript; charset=utf-8", FIXTURE_THEME_JS)
}

#[cfg(feature = "browser-e2e-themes")]
async fn fixture_theme_html() -> Response {
    static_response("text/html; charset=utf-8", FIXTURE_THEME_HTML)
}

#[cfg(feature = "browser-e2e-themes")]
async fn fixture_theme_css() -> Response {
    static_response("text/css; charset=utf-8", FIXTURE_THEME_CSS)
}

fn is_embedded_asset(path: &str) -> bool {
    matches!(
        path,
        "/" | "/app.js"
            | "/controller.js"
            | "/themes/registry.js"
            | "/themes/default.js"
            | "/themes/default.html"
            | "/themes/default.css"
            | "/themes/shared-renderer.js"
    ) || (cfg!(feature = "browser-e2e-themes")
        && matches!(
            path,
            "/themes/fixture.js" | "/themes/fixture.html" | "/themes/fixture.css"
        ))
}

fn static_response(content_type: &'static str, content: &'static str) -> Response {
    let mut response = Response::new(Body::from(content));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

async fn list_sessions(State(state): State<HostState>) -> Result<Json<Value>, ApiError> {
    let sessions = state
        .inner
        .catalog
        .list()
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "catalog_unavailable"))?;
    let live_namespaces = state.live_attachment_namespaces(&sessions);
    state.inner.attachments.cleanup_orphans(&live_namespaces);
    Ok(Json(json!({"sessions": sessions})))
}

async fn upload_attachment(
    State(state): State<HostState>,
    RoutePath(id): RoutePath<String>,
    mut multipart: Multipart,
) -> Result<Json<AttachmentRef>, ApiError> {
    let namespace = state.attachment_namespace(&id)?;
    let mut uploaded = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|_| api_error(StatusCode::BAD_REQUEST, "attachment_invalid"))?
    {
        if field.name() != Some("file") || uploaded.is_some() {
            return Err(api_error(StatusCode::BAD_REQUEST, "attachment_invalid"));
        }
        let media_type = field
            .content_type()
            .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "attachment_mime_invalid"))?
            .to_string();
        let bytes = field
            .bytes()
            .await
            .map_err(|_| api_error(StatusCode::BAD_REQUEST, "attachment_invalid"))?;
        uploaded = Some((media_type, bytes));
    }
    let Some((media_type, bytes)) = uploaded else {
        return Err(api_error(StatusCode::BAD_REQUEST, "attachment_missing"));
    };
    let reference = state
        .inner
        .attachments
        .stage(&namespace, &media_type, &bytes)
        .map_err(map_attachment_error)?;
    Ok(Json(reference))
}

async fn delete_attachment(
    State(state): State<HostState>,
    RoutePath((id, attachment_id)): RoutePath<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let namespace = state.attachment_namespace(&id)?;
    let removed = state
        .inner
        .attachments
        .remove_id(&namespace, &attachment_id)
        .map_err(map_attachment_error)?;
    if !removed {
        return Err(api_error(StatusCode::NOT_FOUND, "attachment_missing"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn list_directories(
    Query(query): Query<DirectoryQuery>,
) -> Result<Json<DirectoryListing>, ApiError> {
    let home = home_directory();
    let requested =
        resolve_workspace_path(&query.path, home.as_deref()).map_err(workspace_path_error)?;
    let canonical_path = fs::canonicalize(&requested).map_err(directory_io_error)?;
    let path = dunce::simplified(&canonical_path).to_owned();
    let metadata = fs::metadata(&path).map_err(directory_io_error)?;
    if !metadata.is_dir() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "directory_not_a_directory",
        ));
    }

    let entries = fs::read_dir(&path).map_err(directory_io_error)?;
    let mut directories = directory_entries(entries);
    directories.sort_by(|(left_hidden, left), (right_hidden, right)| {
        left_hidden
            .cmp(right_hidden)
            .then_with(|| left.to_lowercase().cmp(&right.to_lowercase()))
            .then_with(|| left.cmp(right))
    });

    Ok(Json(DirectoryListing {
        path: path.to_string_lossy().into_owned(),
        parent: directory_parent(&path).map(|parent| parent.to_string_lossy().into_owned()),
        directories: directories.into_iter().map(|(_, name)| name).collect(),
    }))
}

async fn create_session(
    State(state): State<HostState>,
    Json(body): Json<CreateSession>,
) -> Result<(StatusCode, Json<CatalogSession>), ApiError> {
    create_session_with_home(state, body, home_directory())
}

fn create_session_with_home(
    state: HostState,
    body: CreateSession,
    home: Option<PathBuf>,
) -> Result<(StatusCode, Json<CatalogSession>), ApiError> {
    if let Some(name) = body.name.as_deref() {
        validate_name(name)?;
    }
    let cwd = body
        .cwd
        .as_deref()
        .map(|cwd| resolve_workspace_path(cwd, home.as_deref()))
        .transpose()
        .map_err(workspace_path_error)?;
    let session = state
        .inner
        .catalog
        .create_draft(SessionInterface::Web, body.name, cwd.as_deref())
        .map_err(map_catalog_error)?;
    Ok((StatusCode::CREATED, Json(session)))
}

async fn select_session(
    State(state): State<HostState>,
    Json(body): Json<SelectSession>,
) -> Result<Json<CatalogSession>, ApiError> {
    validate_tab_id(&body.tab_id)?;
    let session = state.catalog_session(&body.session_id)?;
    let mut runtime = lock(&state.inner.runtime);
    if !runtime.selected_by_tab.contains_key(&body.tab_id) && runtime.selected_by_tab.len() >= 256 {
        return Err(api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "tab_limit_reached",
        ));
    }
    runtime.selected_by_tab.insert(body.tab_id, body.session_id);
    Ok(Json(session))
}

async fn get_session(
    State(state): State<HostState>,
    RoutePath(id): RoutePath<String>,
) -> Result<Json<CatalogSession>, ApiError> {
    Ok(Json(state.catalog_session(&id)?))
}

async fn rename_session(
    State(state): State<HostState>,
    RoutePath(id): RoutePath<String>,
    Json(body): Json<RenameSession>,
) -> Result<StatusCode, ApiError> {
    state.catalog_session(&id)?;
    if let Some(name) = body.name.as_deref() {
        validate_name(name)?;
    }
    state
        .inner
        .catalog
        .rename(&id, body.name)
        .map_err(map_catalog_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_workspace(
    State(state): State<HostState>,
    RoutePath(id): RoutePath<String>,
    Json(body): Json<SetWorkspace>,
) -> Result<StatusCode, ApiError> {
    set_workspace_with_home(state, id, body, home_directory()).await
}

async fn set_workspace_with_home(
    state: HostState,
    id: String,
    body: SetWorkspace,
    home: Option<PathBuf>,
) -> Result<StatusCode, ApiError> {
    if !valid_session_id(&id) {
        return Err(api_error(StatusCode::NOT_FOUND, "session_not_found"));
    }
    let cwd = resolve_workspace_path(&body.cwd, home.as_deref()).map_err(workspace_path_error)?;
    let ledger_id = state.ledger_id(&id);
    #[cfg(test)]
    state.note_gate_attempt("workspace");
    let gate = state.acceptance_gate(&ledger_id);
    let _gate = gate.lock().await;
    if state.runtime_is_busy(&ledger_id) {
        return Err(api_error(StatusCode::CONFLICT, "session_busy"));
    }
    let blocking_state = state.clone();
    tokio::task::spawn_blocking(move || {
        blocking_state.catalog_session(&id)?;
        blocking_state
            .inner
            .catalog
            .set_workspace(&id, &cwd)
            .map_err(map_catalog_error)
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "workspace_worker_failed"))??;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_snapshot(
    State(state): State<HostState>,
    RoutePath(id): RoutePath<String>,
) -> Result<Json<Snapshot>, ApiError> {
    Ok(Json(state.snapshot(&id)?))
}

async fn submit_turn(
    State(state): State<HostState>,
    RoutePath(id): RoutePath<String>,
    Json(body): Json<SubmitTurn>,
) -> Result<(StatusCode, Json<SubmissionReceipt>), ApiError> {
    if body.prompt.trim().is_empty() {
        state.cleanup_request_attachments(&id, body.attachments.as_deref().unwrap_or_default());
        return Err(api_error(StatusCode::BAD_REQUEST, "prompt_is_blank"));
    }
    if !valid_session_id(&id) {
        return Err(api_error(StatusCode::NOT_FOUND, "session_not_found"));
    }
    if state.inner.shutting_down.load(Ordering::Acquire) {
        state.cleanup_request_attachments(&id, body.attachments.as_deref().unwrap_or_default());
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "host_shutting_down",
        ));
    }
    let ledger_id = state.ledger_id(&id);
    #[cfg(test)]
    state.note_gate_attempt("submit");
    let gate = state.acceptance_gate(&ledger_id);
    let gate_guard = gate.lock_owned().await;
    if state.inner.shutting_down.load(Ordering::Acquire) {
        state.cleanup_request_attachments(&id, body.attachments.as_deref().unwrap_or_default());
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "host_shutting_down",
        ));
    }
    let blocking_state = state.clone();
    let acceptance = tokio::task::spawn_blocking(move || {
        // The blocking task can outlive this HTTP future, so it owns the gate.
        let _gate_guard = gate_guard;
        blocking_state.accept_submission(&id, body)
    })
    .await
    .map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "submission_worker_failed",
        )
    })??;
    let response = acceptance.receipt;
    let status = if response.duplicate {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(response)))
}

async fn stop_turn(
    State(state): State<HostState>,
    RoutePath(id): RoutePath<String>,
) -> Result<Json<Value>, ApiError> {
    if !valid_session_id(&id) {
        return Err(api_error(StatusCode::NOT_FOUND, "session_not_found"));
    }
    let ledger_id = state.ledger_id(&id);
    #[cfg(test)]
    state.note_gate_attempt("stop");
    let gate = state.acceptance_gate(&ledger_id);
    let _gate = gate.lock().await;
    let stop = {
        let mut runtime = lock(&state.inner.runtime);
        let runtime_key = runtime_id(&runtime, &ledger_id);
        if let Some(entry) = runtime.sessions.get_mut(&runtime_key)
            && let Some(active) = entry.active.as_mut()
        {
            if active.stop_requested {
                return Ok(Json(json!({
                    "session_id": id,
                    "turn_id": active.turn_id,
                    "status": "stop_requested",
                })));
            }
            active.stop_requested = true;
            let turn_id = active.turn_id.clone();
            let stop = active.stop.clone();
            if let Some(live) = entry.live.as_mut() {
                live.status = "stopping".into();
            }
            Some((turn_id, stop))
        } else {
            None
        }
    };
    if let Some((turn_id, stop)) = stop {
        stop.stop()
            .map_err(|_| api_error(StatusCode::SERVICE_UNAVAILABLE, "stop_unavailable"))?;
        return Ok(Json(json!({
            "session_id": id,
            "turn_id": turn_id,
            "status": "stop_requested",
        })));
    }

    let session = state.catalog_session_or_bound_alias(&id)?;
    let latest = state.latest_receipt(&ledger_id);
    Ok(Json(json!({
        "session_id": id,
        "status": latest.map(|r| format!("{:?}", r.status).to_ascii_lowercase()).unwrap_or_else(|| "idle".into()),
        "run_state": session.run_state,
    })))
}

async fn events(
    State(state): State<HostState>,
    RoutePath(id): RoutePath<String>,
    Query(query): Query<EventQuery>,
) -> Result<Sse<impl tokio_stream::Stream<Item = Result<Event, std::convert::Infallible>>>, ApiError>
{
    state.catalog_session_or_bound_alias(&id)?;
    let ledger_id = state.ledger_id(&id);
    let (initial, reset_snapshot, mut receiver, mut last_cursor) =
        state.subscribe(&id, &ledger_id, query.after)?;
    let mut shutdown_receiver = state.inner.shutdown_tx.subscribe();
    let stream = async_stream::stream! {
        if let Some(snapshot) = reset_snapshot {
            let cursor = snapshot.get("cursor").and_then(Value::as_u64).unwrap_or(last_cursor);
            last_cursor = cursor;
            yield Ok(Event::default().event("reset").id(cursor.to_string()).json_data(snapshot).expect("JSON event"));
        } else {
            for event in initial {
                last_cursor = event.cursor;
                yield Ok(Event::default().event("update").id(event.cursor.to_string()).json_data(event).expect("JSON event"));
            }
        }
        loop {
            tokio::select! {
                _ = shutdown_receiver.recv() => break,
                received = receiver.recv() => match received {
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                    match state.catch_up(&id, &ledger_id, last_cursor) {
                        Ok((_events, Some(snapshot))) => {
                            let cursor = snapshot.get("cursor").and_then(Value::as_u64).unwrap_or(last_cursor);
                            last_cursor = cursor;
                            yield Ok(Event::default().event("reset").id(cursor.to_string()).json_data(snapshot).expect("JSON event"));
                        }
                        Ok((events, None)) => {
                            for event in events {
                                last_cursor = event.cursor;
                                yield Ok(Event::default().event("update").id(event.cursor.to_string()).json_data(event).expect("JSON event"));
                            }
                        }
                        Err(_) => break,
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    };
    Ok(Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default()))
}

impl HostState {
    #[cfg(test)]
    fn note_gate_attempt(&self, operation: &'static str) {
        if let Some(sender) = lock(&self.inner.test_hooks.gate_attempts).as_ref() {
            let _ = sender.send(operation);
        }
    }

    #[cfg(test)]
    fn pause_after_durable_receipt(&self) {
        if let Some(pause) = lock(&self.inner.test_hooks.pause_after_durable_receipt).take() {
            let _ = pause.entered.send(());
            let _ = lock(&pause.release).recv();
        }
    }

    fn acceptance_gate(&self, ledger_id: &str) -> Arc<AsyncMutex<()>> {
        let mut gates = lock(&self.inner.acceptance_gates);
        gates.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = gates.get(ledger_id).and_then(Weak::upgrade) {
            return gate;
        }
        let gate = Arc::new(AsyncMutex::new(()));
        gates.insert(ledger_id.to_string(), Arc::downgrade(&gate));
        gate
    }

    fn live_attachment_namespaces(&self, sessions: &[CatalogSession]) -> HashSet<String> {
        let mut namespaces = sessions
            .iter()
            .map(|session| session.id.clone())
            .collect::<HashSet<_>>();
        self.inner.durable.read(|data| {
            for (actual, ledger) in &data.aliases {
                namespaces.insert(actual.clone());
                namespaces.insert(ledger.clone());
            }
        });
        namespaces.extend(lock(&self.inner.attachment_reservations).iter().cloned());
        namespaces
    }

    fn reserve_attachment_namespace(&self, namespace: &str) {
        lock(&self.inner.attachment_reservations).insert(namespace.to_string());
    }

    fn release_attachment_namespace(&self, namespace: &str) {
        lock(&self.inner.attachment_reservations).remove(namespace);
    }

    fn catalog_session(&self, id: &str) -> Result<CatalogSession, ApiError> {
        if !valid_session_id(id) {
            return Err(api_error(StatusCode::NOT_FOUND, "session_not_found"));
        }
        self.inner.catalog.get(id).map_err(map_catalog_error)
    }

    fn catalog_session_or_bound_alias(&self, id: &str) -> Result<CatalogSession, ApiError> {
        if !valid_session_id(id) {
            return Err(api_error(StatusCode::NOT_FOUND, "session_not_found"));
        }
        match self.inner.catalog.get(id) {
            Ok(session) => Ok(session),
            Err(CatalogError::NotFound(_)) => {
                let bound_id = self.inner.durable.read(|data| {
                    data.aliases.iter().find_map(|(actual, ledger_id)| {
                        (ledger_id == id && actual != id).then(|| actual.clone())
                    })
                });
                match bound_id {
                    Some(bound_id) => self.inner.catalog.get(&bound_id).map_err(map_catalog_error),
                    None => Err(api_error(StatusCode::NOT_FOUND, "session_not_found")),
                }
            }
            Err(error) => Err(map_catalog_error(error)),
        }
    }

    fn ledger_id(&self, id: &str) -> String {
        self.inner.durable.read(|data| {
            data.aliases
                .get(id)
                .cloned()
                .unwrap_or_else(|| id.to_string())
        })
    }

    fn attachment_namespace(&self, id: &str) -> Result<String, ApiError> {
        self.catalog_session_or_bound_alias(id)?;
        if id.starts_with("draft-")
            && let Some(bound_id) = self.inner.durable.read(|data| {
                data.aliases.iter().find_map(|(actual, ledger_id)| {
                    (ledger_id == id && actual != id).then(|| actual.clone())
                })
            })
        {
            return Ok(bound_id);
        }
        Ok(id.to_string())
    }

    fn active_attachment_ids(&self, ledger_id: &str) -> HashSet<String> {
        let runtime = lock(&self.inner.runtime);
        let key = runtime_id(&runtime, ledger_id);
        runtime
            .sessions
            .get(&key)
            .and_then(|entry| entry.active.as_ref())
            .map(|active| active.attachment_ids.clone())
            .unwrap_or_default()
    }

    fn cleanup_attachment_ids(&self, ledger_id: &str, namespace: &str, ids: &[String]) {
        let active = self.active_attachment_ids(ledger_id);
        let removable = ids
            .iter()
            .filter(|id| !active.contains(*id))
            .cloned()
            .collect::<Vec<_>>();
        self.inner.attachments.remove_ids(namespace, &removable);
    }

    fn cleanup_request_attachments(&self, id: &str, ids: &[String]) {
        let namespace = self
            .attachment_namespace(id)
            .unwrap_or_else(|_| id.to_string());
        let ledger_id = self.ledger_id(id);
        self.cleanup_attachment_ids(&ledger_id, &namespace, ids);
    }

    fn latest_receipt(&self, id: &str) -> Option<Receipt> {
        self.inner.durable.read(|data| {
            data.sessions
                .get(id)
                .and_then(|s| s.receipts.back())
                .cloned()
        })
    }

    fn snapshot(&self, id: &str) -> Result<Snapshot, ApiError> {
        let session = self.catalog_session_or_bound_alias(id)?;
        let ledger_id = self.ledger_id(id);
        let (high_water, cursor, last_submission, runtime_key_hint) =
            self.inner.durable.read(|data| {
                let ledger = data.sessions.get(&ledger_id);
                (
                    ledger.map(|l| l.high_water).unwrap_or(0),
                    ledger.map(|l| l.cursor).unwrap_or(0),
                    ledger.and_then(|l| l.receipts.back()).cloned(),
                    data.aliases
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| id.to_string()),
                )
            });
        let runtime = lock(&self.inner.runtime);
        let runtime_key = runtime_id(&runtime, &runtime_key_hint);
        let active = runtime
            .sessions
            .get(&runtime_key)
            .and_then(|entry| entry.live.clone());
        let latest_event_turn = runtime
            .sessions
            .get(&runtime_key)
            .and_then(|entry| entry.events.back())
            .map(|event| event.turn_id.clone());
        let recovery_required = last_submission.as_ref().is_some_and(|receipt| {
            matches!(receipt.status, ReceiptStatus::Incomplete)
                || (matches!(
                    receipt.status,
                    ReceiptStatus::Accepted | ReceiptStatus::Running
                ) && active.is_none())
        }) || matches!(session.run_state, CatalogRunState::Unknown);
        let turn_id = active
            .as_ref()
            .map(|live| live.turn_id.clone())
            .or_else(|| {
                last_submission
                    .as_ref()
                    .map(|receipt| receipt.turn_id.clone())
            })
            .or(latest_event_turn);
        Ok(Snapshot {
            session,
            turn_id,
            cursor,
            next_request_id: high_water.checked_add(1),
            high_water,
            last_submission,
            active,
            recovery_required,
        })
    }

    fn accept_submission(
        &self,
        id: &str,
        body: SubmitTurn,
    ) -> Result<SubmissionAcceptance, ApiError> {
        if !valid_session_id(id) {
            return Err(api_error(StatusCode::NOT_FOUND, "session_not_found"));
        }
        let source_attachment_namespace = self.attachment_namespace(id)?;
        let attachment_ids = body.attachments.clone().unwrap_or_default();
        if body.retry_turn_index.is_some() && body.attachments.is_some() {
            self.cleanup_request_attachments(id, &attachment_ids);
            return Err(api_error(StatusCode::BAD_REQUEST, "invalid_content"));
        }
        let ledger_id = self.ledger_id(id);
        let retry_intent = body.retry_turn_index.map(|turn_index| {
            self.inner
                .catalog
                .retry_intent_for_turn(id, turn_index)
                .map_err(map_catalog_error)
        });
        let retry_intent = match retry_intent.transpose() {
            Ok(intent) => intent,
            Err(error) => {
                self.cleanup_request_attachments(id, &attachment_ids);
                return Err(error);
            }
        };

        let prompt_only_hash = prompt_only_fingerprint(&body.prompt);
        let attachment_ids_hash = attachment_ids_fingerprint(&attachment_ids);
        let prior_receipt = self.inner.durable.read(|data| {
            data.sessions.get(&ledger_id).and_then(|ledger| {
                ledger
                    .receipts
                    .iter()
                    .find(|receipt| receipt.request_id == body.request_id)
                    .cloned()
            })
        });
        // Attachment IDs are ephemeral. Resolve fresh IDs and compare their
        // content fingerprint below; only the prompt-only identity can reject
        // before resolution. The exact ID hash remains part of the terminal
        // replay fast path for receipts whose staged bytes were cleaned up.
        if prior_receipt.as_ref().is_some_and(|receipt| {
            receipt
                .prompt_only_sha256
                .as_deref()
                .is_some_and(|expected| expected != prompt_only_hash)
        }) {
            self.cleanup_request_attachments(id, &attachment_ids);
            return Err(api_error(StatusCode::CONFLICT, "submission_id_conflict"));
        }
        let terminal_identity_match = prior_receipt.as_ref().is_some_and(|receipt| {
            is_terminal_receipt(receipt.status)
                && receipt.prompt_only_sha256.as_deref() == Some(prompt_only_hash.as_str())
                && receipt.attachment_ids_sha256.as_deref() == Some(attachment_ids_hash.as_str())
        });
        let mut terminal_replay = false;
        let resolved_content = if retry_intent.is_some() || attachment_ids.is_empty() {
            None
        } else {
            match self
                .inner
                .attachments
                .resolve_ids(&source_attachment_namespace, &attachment_ids)
            {
                Ok(content) => Some(content),
                Err(error)
                    if terminal_identity_match
                        && matches!(
                            error,
                            attachments::AttachmentError::Missing
                                | attachments::AttachmentError::Expired
                        ) =>
                {
                    terminal_replay = true;
                    None
                }
                Err(error) => {
                    self.cleanup_request_attachments(id, &attachment_ids);
                    return Err(map_attachment_error(error));
                }
            }
        };
        if terminal_replay {
            let previous = prior_receipt.expect("terminal replay has a receipt");
            self.cleanup_request_attachments(id, &attachment_ids);
            return Ok(SubmissionAcceptance {
                receipt: SubmissionReceipt {
                    request_id: previous.request_id,
                    turn_id: previous.turn_id,
                    session_id: previous.session_id.unwrap_or_else(|| id.to_string()),
                    status: previous.status,
                    duplicate: true,
                },
            });
        }
        let prompt_hash = retry_intent.as_ref().map_or_else(
            || turn_fingerprint(&body.prompt, resolved_content.as_deref()),
            |intent| intent.fingerprint().to_string(),
        );
        let decision = self.inner.durable.read(|data| {
            submission_decision(data.sessions.get(&ledger_id), body.request_id, &prompt_hash)
        });
        match decision {
            Ok(SubmissionDecision::Replay(previous)) => {
                if retry_intent
                    .as_ref()
                    .is_some_and(|intent| intent.visible_prompt() != body.prompt)
                {
                    self.cleanup_request_attachments(id, &attachment_ids);
                    return Err(api_error(StatusCode::CONFLICT, "submission_id_conflict"));
                }
                // A startup failure keeps its images for a later send.
                if !previous.outcome.as_ref().is_some_and(is_startup_failure) {
                    self.cleanup_request_attachments(id, &attachment_ids);
                }
                return Ok(SubmissionAcceptance {
                    receipt: SubmissionReceipt {
                        request_id: previous.request_id,
                        turn_id: previous.turn_id,
                        session_id: previous.session_id.unwrap_or_else(|| id.to_string()),
                        status: previous.status,
                        duplicate: true,
                    },
                });
            }
            Ok(SubmissionDecision::New) => {
                // `resolve_ids` has already validated every staged byte and
                // constructed the authoritative content blocks.
            }
            Err(SubmissionReject::Stale) => {
                self.cleanup_request_attachments(id, &attachment_ids);
                return Err(api_error(StatusCode::CONFLICT, "submission_id_stale"));
            }
            Err(SubmissionReject::Conflict) => {
                self.cleanup_request_attachments(id, &attachment_ids);
                return Err(api_error(StatusCode::CONFLICT, "submission_id_conflict"));
            }
            Err(SubmissionReject::Unexpected) => {
                self.cleanup_request_attachments(id, &attachment_ids);
                return Err(api_error(StatusCode::CONFLICT, "submission_id_unexpected"));
            }
            Err(SubmissionReject::Exhausted) => {
                self.cleanup_request_attachments(id, &attachment_ids);
                return Err(api_error(StatusCode::CONFLICT, "submission_id_exhausted"));
            }
        }
        if let (Some(turn_index), Some(submitted_intent)) =
            (body.retry_turn_index, retry_intent.as_ref())
        {
            let current_intent = self
                .inner
                .catalog
                .prepare_retry(id)
                .map_err(map_catalog_error)?;
            if current_intent.turn_index() != turn_index
                || current_intent.visible_prompt() != body.prompt
                || current_intent.fingerprint() != submitted_intent.fingerprint()
            {
                self.cleanup_request_attachments(id, &attachment_ids);
                return Err(api_error(StatusCode::CONFLICT, "retry_unavailable"));
            }
        }
        if self.runtime_is_busy(&ledger_id) {
            self.cleanup_request_attachments(id, &attachment_ids);
            return Err(api_error(StatusCode::CONFLICT, "session_busy"));
        }
        let current = match self.catalog_session(id) {
            Ok(current) => current,
            Err(error) => {
                self.cleanup_request_attachments(id, &attachment_ids);
                return Err(error);
            }
        };
        if current.run_state != CatalogRunState::Idle {
            self.cleanup_request_attachments(id, &attachment_ids);
            return Err(api_error(StatusCode::CONFLICT, "session_busy"));
        }
        let bound_session_id = if id.starts_with("draft-") {
            let mut available = None;
            for _ in 0..128 {
                let candidate = match self.inner.catalog.allocate_new_session_id() {
                    Ok(candidate) => candidate,
                    Err(error) => {
                        self.cleanup_request_attachments(id, &attachment_ids);
                        return Err(map_catalog_error(error));
                    }
                };
                let reserved = self.inner.durable.read(|data| {
                    data.aliases.contains_key(&candidate) || data.sessions.contains_key(&candidate)
                });
                if !reserved {
                    available = Some(candidate);
                    break;
                }
            }
            let Some(candidate) = available else {
                self.cleanup_request_attachments(id, &attachment_ids);
                return Err(api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "session_id_unavailable",
                ));
            };
            Some(candidate)
        } else {
            None
        };
        let mut attachment_namespace = source_attachment_namespace.clone();
        let mut reserved_attachment_namespace = None;
        if let Some(bound_id) = &bound_session_id
            && !attachment_ids.is_empty()
        {
            // The native catalog does not publish the preallocated session
            // until its first turn_start. Keep its staged bytes live while a
            // concurrent session-list refresh performs orphan cleanup.
            self.reserve_attachment_namespace(bound_id);
            reserved_attachment_namespace = Some(bound_id.clone());
            if let Err(error) = self.inner.attachments.rehome(
                &source_attachment_namespace,
                bound_id,
                resolved_content.as_deref(),
            ) {
                self.release_attachment_namespace(bound_id);
                self.cleanup_attachment_ids(
                    &ledger_id,
                    &source_attachment_namespace,
                    &attachment_ids,
                );
                self.cleanup_attachment_ids(&ledger_id, bound_id, &attachment_ids);
                return Err(map_attachment_error(error));
            }
            attachment_namespace = bound_id.clone();
        }
        let turn_id = random_hex(16).map_err(|_| {
            if let Some(namespace) = reserved_attachment_namespace.as_deref() {
                self.release_attachment_namespace(namespace);
            }
            self.inner
                .attachments
                .remove_ids(&attachment_namespace, &attachment_ids);
            api_error(StatusCode::INTERNAL_SERVER_ERROR, "random_unavailable")
        })?;
        let accepted = Receipt {
            request_id: body.request_id,
            prompt_sha256: prompt_hash.clone(),
            prompt_only_sha256: Some(prompt_only_hash.clone()),
            attachment_ids_sha256: Some(attachment_ids_hash.clone()),
            turn_id: turn_id.clone(),
            status: ReceiptStatus::Accepted,
            session_id: Some(id.to_string()),
            outcome: None,
            recovery_evidence: None,
        };
        if self
            .inner
            .durable
            .transact(|data| {
                if !matches!(
                    submission_decision(
                        data.sessions.get(&ledger_id),
                        body.request_id,
                        &prompt_hash
                    ),
                    Ok(SubmissionDecision::New)
                ) {
                    return Err(HostError::State(
                        "submission changed before durable acceptance".into(),
                    ));
                }
                if let Some(bound_id) = &bound_session_id {
                    if data.aliases.contains_key(bound_id) || data.sessions.contains_key(bound_id) {
                        return Err(HostError::State(
                            "preallocated session id was already reserved".into(),
                        ));
                    }
                    data.aliases.insert(bound_id.clone(), ledger_id.clone());
                }
                let ledger = data.sessions.entry(ledger_id.clone()).or_default();
                ledger.high_water = body.request_id;
                ledger.receipts.push_back(accepted.clone());
                while ledger.receipts.len() > self.inner.receipt_limit {
                    ledger.receipts.pop_front();
                }
                Ok(())
            })
            .is_err()
        {
            if let Some(namespace) = reserved_attachment_namespace.as_deref() {
                self.release_attachment_namespace(namespace);
            }
            self.cleanup_attachment_ids(&ledger_id, &attachment_namespace, &attachment_ids);
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "state_unavailable",
            ));
        }
        #[cfg(test)]
        self.pause_after_durable_receipt();
        let pending_stop = PendingStop::new();
        if let Some(bound_id) = &bound_session_id {
            lock(&self.inner.runtime)
                .aliases
                .insert(bound_id.clone(), ledger_id.clone());
        }
        self.ensure_runtime(&ledger_id);
        {
            let mut runtime = lock(&self.inner.runtime);
            let key = runtime_id(&runtime, &ledger_id);
            let entry = runtime
                .sessions
                .entry(key)
                .or_insert_with(SessionRuntime::new);
            entry.active = Some(ActiveRun {
                turn_id: turn_id.clone(),
                stop: pending_stop.clone(),
                stop_requested: false,
                attachment_ids: attachment_ids.iter().cloned().collect(),
            });
            entry.live = Some(LiveSnapshot {
                turn_id: turn_id.clone(),
                turn_index: None,
                prompt: body.prompt.clone(),
                text: String::new(),
                status: "starting".into(),
                started_at_ms: now_millis(),
                provider: None,
                model: None,
                active_tool: None,
                tools: Vec::new(),
                route_switches: Vec::new(),
            });
        }
        let _ = self.append_event(
            &ledger_id,
            id,
            &turn_id,
            "accepted",
            json!({"request_id": body.request_id}),
        );
        let _ = self.finish_receipt(
            &ledger_id,
            body.request_id,
            ReceiptStatus::Running,
            Some(id.to_string()),
            json!({"status": "running"}),
        );
        let submission = NewSubmission {
            requested_id: id.to_string(),
            ledger_id: ledger_id.clone(),
            bound_session_id,
            request_id: body.request_id,
            turn_id: turn_id.clone(),
            prompt: body.prompt,
            content: resolved_content,
            attachment_ids,
            attachment_namespace,
            retry_turn_index: body.retry_turn_index,
            stop: pending_stop,
        };
        let owner_submission = submission.clone();
        let state = self.clone();
        let worker = thread::Builder::new()
            .name("leg-web-turn-owner".into())
            .spawn(move || state.run_submission_owner(owner_submission));
        let worker = match worker {
            Ok(worker) => worker,
            Err(error) => {
                self.fail_startup(
                    &submission,
                    &format!("the host could not start a turn worker: {error}"),
                );
                return Ok(SubmissionAcceptance {
                    receipt: SubmissionReceipt {
                        request_id: body.request_id,
                        turn_id,
                        session_id: id.to_string(),
                        status: ReceiptStatus::Incomplete,
                        duplicate: false,
                    },
                });
            }
        };
        self.reap_finished_workers();
        lock(&self.inner.workers).push(worker);
        Ok(SubmissionAcceptance {
            receipt: SubmissionReceipt {
                request_id: body.request_id,
                turn_id,
                session_id: id.to_string(),
                status: ReceiptStatus::Running,
                duplicate: false,
            },
        })
    }

    fn runtime_is_busy(&self, ledger_id: &str) -> bool {
        let runtime = lock(&self.inner.runtime);
        let key = runtime_id(&runtime, ledger_id);
        runtime
            .sessions
            .get(&key)
            .is_some_and(|entry| entry.active.is_some())
    }

    fn run_submission_owner(&self, submission: NewSubmission) {
        let mut bound_id = submission.requested_id.clone();
        let mut session_bound = false;
        let mut turn = match self.start_turn(
            &submission.requested_id,
            &submission.prompt,
            submission.content.as_deref(),
            submission.retry_turn_index,
            submission.bound_session_id.as_deref(),
        ) {
            Ok(turn) => turn,
            Err(error) => {
                self.fail_startup(&submission, &error.to_string());
                return;
            }
        };
        submission.stop.attach(turn.stop_handle());
        let mut binding_failed = false;
        let mut event_seen = false;
        let stream_closed = loop {
            let event = match turn.observe() {
                Ok(Some(event)) => event,
                Ok(None) => break true,
                Err(_) => break false,
            };
            event_seen = true;
            if let StreamEvent::TurnStart {
                session_id: Some(session_id),
                ..
            } = &event
            {
                if submission
                    .bound_session_id
                    .as_deref()
                    .is_some_and(|expected| expected != session_id)
                {
                    binding_failed = true;
                    let _ = submission.stop.stop();
                } else if submission.requested_id.starts_with("draft-") {
                    if self
                        .bind_alias(&submission.requested_id, session_id, submission.request_id)
                        .is_err()
                    {
                        binding_failed = true;
                        let _ = submission.stop.stop();
                    } else {
                        bound_id = session_id.clone();
                        session_bound = true;
                    }
                } else {
                    bound_id = session_id.clone();
                    session_bound = true;
                }
            }
            let _ = self.record_stream_event(
                &submission.ledger_id,
                &bound_id,
                &submission.turn_id,
                event,
            );
        };
        // EOF is not success; wait() supplies the driver's terminal result.
        let result = turn.wait();
        // Leg can also exit just after the handshake, before any event. That is
        // still a startup failure unless Stop or a stream error explains it.
        if stream_closed
            && !event_seen
            && !submission.stop.requested()
            && let Ok(TurnOutcome::Incomplete {
                message,
                forced: false,
            }) = &result
        {
            self.fail_startup(&submission, message);
            return;
        }
        let (status, outcome) = match result {
            Ok(outcome) => outcome_summary(&outcome),
            Err(_) => (ReceiptStatus::Incomplete, json!({"status": "incomplete"})),
        };
        let (status, outcome) = if binding_failed {
            (
                ReceiptStatus::Incomplete,
                json!({"status": "incomplete", "reason": "session_binding_failed"}),
            )
        } else {
            (status, outcome)
        };
        if !session_bound {
            self.release_unbound_session_alias(&submission);
        }
        self.finish_submission(&submission, &bound_id, status, outcome.clone());
        self.clear_active_run(&submission);
        let _ = self.append_event(
            &submission.ledger_id,
            &bound_id,
            &submission.turn_id,
            "outcome",
            outcome,
        );
    }

    /// Ends a submission whose turn never started. The browser gets the reason
    /// and can send the same staged images again.
    fn fail_startup(&self, submission: &NewSubmission, message: &str) {
        let outcome = json!({
            "status": "incomplete",
            "reason": "startup_failed",
            "message": startup_failure_text(message),
        });
        if self.release_unbound_session_alias(submission)
            && submission.attachment_namespace != submission.requested_id
        {
            // The draft no longer resolves to the reserved session, so its
            // images move back. On failure, orphan cleanup removes them and a
            // resend reports them missing.
            let _ = self.inner.attachments.rehome(
                &submission.attachment_namespace,
                &submission.requested_id,
                submission.content.as_deref(),
            );
        }
        self.finish_submission(
            submission,
            &submission.requested_id,
            ReceiptStatus::Incomplete,
            outcome.clone(),
        );
        self.clear_active_run(submission);
        let _ = self.append_event(
            &submission.ledger_id,
            &submission.requested_id,
            &submission.turn_id,
            "outcome",
            outcome,
        );
    }

    fn finish_submission(
        &self,
        submission: &NewSubmission,
        session_id: &str,
        status: ReceiptStatus,
        outcome: Value,
    ) {
        if !is_startup_failure(&outcome) {
            self.inner
                .attachments
                .remove_ids(&submission.attachment_namespace, &submission.attachment_ids);
        }
        self.release_attachment_namespace(&submission.attachment_namespace);
        let _ = self.finish_receipt(
            &submission.ledger_id,
            submission.request_id,
            status,
            Some(session_id.to_string()),
            outcome,
        );
    }

    /// Returns whether a reserved session alias was released.
    fn release_unbound_session_alias(&self, submission: &NewSubmission) -> bool {
        let Some(session_id) = &submission.bound_session_id else {
            return false;
        };
        // A failed stream can leave a native trail before it emits turn_start.
        // The catalog may adopt that exact trail during recovery, so keep the
        // submitted draft ID resolvable through its reserved session alias.
        if self.inner.catalog.get(session_id).is_ok() {
            return false;
        }
        let _ = self.inner.durable.transact(|data| {
            if data.aliases.get(session_id) == Some(&submission.ledger_id) {
                data.aliases.remove(session_id);
            }
            Ok(())
        });
        let mut runtime = lock(&self.inner.runtime);
        if runtime.aliases.get(session_id) == Some(&submission.ledger_id) {
            runtime.aliases.remove(session_id);
        }
        true
    }

    fn clear_active_run(&self, submission: &NewSubmission) {
        let mut runtime = lock(&self.inner.runtime);
        let key = runtime_id(&runtime, &submission.ledger_id);
        if let Some(entry) = runtime.sessions.get_mut(&key)
            && entry
                .active
                .as_ref()
                .is_some_and(|active| active.turn_id == submission.turn_id)
        {
            entry.active = None;
            entry.live = None;
        }
    }

    fn start_turn(
        &self,
        id: &str,
        prompt: &str,
        content: Option<&[ContentBlock]>,
        retry_turn_index: Option<u64>,
        bound_session_id: Option<&str>,
    ) -> Result<CatalogTurn, CatalogError> {
        if let Some(turn_index) = retry_turn_index {
            let intent = self.inner.catalog.prepare_retry(id)?;
            if intent.turn_index() != turn_index {
                return Err(CatalogError::StaleRetry);
            }
            return self
                .inner
                .catalog
                .confirm_retry(&intent, SessionInterface::Web);
        }
        if id.starts_with("draft-") {
            let bound_session_id = bound_session_id.ok_or_else(|| {
                CatalogError::Catalog("draft submission has no reserved native id".into())
            })?;
            return self.inner.catalog.start_new_with_id_content(
                id,
                bound_session_id.to_string(),
                SessionInterface::Web,
                prompt.to_string(),
                content.map(ToOwned::to_owned),
            );
        }
        if let Ok(intent) = self.inner.catalog.prepare_retry(id)
            && intent.prompt() == prompt
            && intent.fingerprint() == turn_fingerprint(prompt, content)
        {
            return self
                .inner
                .catalog
                .confirm_retry(&intent, SessionInterface::Web);
        }
        self.inner.catalog.start_existing_with_content(
            id,
            SessionInterface::Web,
            prompt.to_string(),
            content.map(ToOwned::to_owned),
        )
    }

    fn reap_finished_workers(&self) {
        let finished = {
            let mut workers = lock(&self.inner.workers);
            let mut finished = Vec::new();
            let mut index = 0;
            while index < workers.len() {
                if workers[index].is_finished() {
                    finished.push(workers.swap_remove(index));
                } else {
                    index += 1;
                }
            }
            finished
        };
        for worker in finished {
            let _ = worker.join();
        }
    }

    fn ensure_runtime(&self, id: &str) {
        let mut runtime = lock(&self.inner.runtime);
        runtime
            .sessions
            .entry(id.to_string())
            .or_insert_with(SessionRuntime::new);
    }

    fn bind_alias(
        &self,
        draft_id: &str,
        session_id: &str,
        request_id: u64,
    ) -> Result<(), ApiError> {
        self.inner
            .durable
            .transact(|data| {
                if data
                    .aliases
                    .get(session_id)
                    .is_some_and(|existing| existing != draft_id)
                {
                    return Err(HostError::State(
                        "native session id was reserved by another ledger".into(),
                    ));
                }
                data.aliases
                    .insert(session_id.to_string(), draft_id.to_string());
                if let Some(receipt) = data.sessions.get_mut(draft_id).and_then(|ledger| {
                    ledger
                        .receipts
                        .iter_mut()
                        .find(|receipt| receipt.request_id == request_id)
                }) {
                    receipt.session_id = Some(session_id.to_string());
                }
                Ok(())
            })
            .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "state_unavailable"))?;
        let mut runtime = lock(&self.inner.runtime);
        runtime
            .aliases
            .insert(session_id.to_string(), draft_id.to_string());
        Ok(())
    }

    fn finish_receipt(
        &self,
        ledger_id: &str,
        request_id: u64,
        status: ReceiptStatus,
        session_id: Option<String>,
        outcome: Value,
    ) -> Result<(), ApiError> {
        self.inner
            .durable
            .transact(|data| {
                if let Some(receipt) = data.sessions.get_mut(ledger_id).and_then(|ledger| {
                    ledger
                        .receipts
                        .iter_mut()
                        .find(|r| r.request_id == request_id)
                }) {
                    receipt.status = status;
                    receipt.session_id = session_id;
                    receipt.outcome = Some(outcome);
                    receipt.recovery_evidence = None;
                }
                Ok(())
            })
            .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "state_unavailable"))
    }

    fn append_event(
        &self,
        ledger_id: &str,
        session_id: &str,
        turn_id: &str,
        kind: &str,
        data: Value,
    ) -> Result<HostEvent, ApiError> {
        let cursor = self
            .inner
            .durable
            .transact(|data| {
                let ledger = data.sessions.entry(ledger_id.to_string()).or_default();
                ledger.cursor = ledger
                    .cursor
                    .checked_add(1)
                    .ok_or_else(|| HostError::State("event cursor exhausted".into()))?;
                Ok(ledger.cursor)
            })
            .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "state_unavailable"))?;
        let event = HostEvent {
            session_id: session_id.to_string(),
            turn_id: turn_id.to_string(),
            cursor,
            kind: kind.to_string(),
            data,
        };
        let mut runtime = lock(&self.inner.runtime);
        let key = runtime_id(&runtime, ledger_id);
        let entry = runtime
            .sessions
            .entry(key)
            .or_insert_with(SessionRuntime::new);
        entry.events.push_back(event.clone());
        while entry.events.len() > self.inner.event_buffer {
            entry.events.pop_front();
        }
        let _ = entry.wake.send(cursor);
        Ok(event)
    }

    fn record_stream_event(
        &self,
        ledger_id: &str,
        session_id: &str,
        turn_id: &str,
        event: StreamEvent,
    ) -> Result<(), ApiError> {
        let observed_at_ms = matches!(
            &event,
            StreamEvent::ToolCall { .. } | StreamEvent::ToolResult { .. }
        )
        .then(now_millis);
        let mut value = stream_event_value(&event);
        if let Some(observed_at_ms) = observed_at_ms {
            value["observed_at_ms"] = json!(observed_at_ms);
        }
        let serving_model = event.serving_model();
        let mut serving_model_changed = false;
        let active_turn_index = {
            let mut runtime = lock(&self.inner.runtime);
            let key = runtime_id(&runtime, ledger_id);
            let entry = runtime
                .sessions
                .entry(key)
                .or_insert_with(SessionRuntime::new);
            if let Some(live) = entry.live.as_mut() {
                if live.status != "stopping" {
                    live.status = "running".into();
                }
                if let Some(model) = serving_model
                    && live.model.as_deref() != Some(model)
                {
                    live.model = Some(model.to_string());
                    serving_model_changed = true;
                }
                match &event {
                    StreamEvent::TurnStart {
                        provider,
                        turn_index,
                        ..
                    } => {
                        live.provider = Some(provider.clone());
                        live.turn_index = *turn_index;
                    }
                    StreamEvent::RouteSwitch { switch, .. } => {
                        live.route_switches.push(switch.clone());
                    }
                    StreamEvent::TextDelta { text, .. } => live.text.push_str(text),
                    StreamEvent::ToolCall {
                        tool_use_id,
                        tool_name,
                        input,
                        ..
                    } => {
                        let tool = json!({
                            "tool_use_id": tool_use_id,
                            "tool_name": tool_name,
                            "input": input,
                            "status": "running",
                            "call_observed_at_ms": observed_at_ms,
                        });
                        live.active_tool = Some(tool.clone());
                        live.tools.push(tool);
                    }
                    StreamEvent::ToolResult {
                        tool_use_id,
                        status,
                        output,
                        ..
                    } => {
                        if let Some(tool) = live.tools.iter_mut().rev().find(|item| {
                            item.get("tool_use_id").and_then(Value::as_str) == Some(tool_use_id)
                        }) {
                            tool["status"] = Value::String(status.clone());
                            tool["output"] = output.clone();
                            tool["result_observed_at_ms"] = json!(observed_at_ms);
                        }
                        live.active_tool = None;
                    }
                    _ => {}
                }
            }
            entry.live.as_ref().and_then(|live| live.turn_index)
        };
        if let StreamEvent::TurnStart {
            provider,
            model,
            turn_index: Some(turn_index),
            ..
        } = &event
        {
            update_turn_metadata(&self.inner.catalog, session_id, *turn_index, |entry| {
                *entry = json!({
                    "provider": provider,
                    "model": model,
                    "started_at_ms": now_millis(),
                });
            });
        }
        match &event {
            StreamEvent::RouteSwitch { .. } | StreamEvent::ToolRound { .. } => {
                if serving_model_changed && let Some(turn_index) = active_turn_index {
                    update_turn_metadata(&self.inner.catalog, session_id, turn_index, |entry| {
                        entry["model"] = json!(serving_model);
                    });
                }
            }
            StreamEvent::ToolCall { tool_use_id, .. } => {
                if let (Some(turn_index), Some(observed_at_ms)) =
                    (active_turn_index, observed_at_ms)
                {
                    save_tool_observation(
                        &self.inner.catalog,
                        session_id,
                        turn_index,
                        tool_use_id,
                        "call_observed_at_ms",
                        observed_at_ms,
                    );
                }
            }
            StreamEvent::ToolResult { tool_use_id, .. } => {
                if let (Some(turn_index), Some(observed_at_ms)) =
                    (active_turn_index, observed_at_ms)
                {
                    save_tool_observation(
                        &self.inner.catalog,
                        session_id,
                        turn_index,
                        tool_use_id,
                        "result_observed_at_ms",
                        observed_at_ms,
                    );
                }
            }
            StreamEvent::TurnEnd {
                capped,
                turn_index: Some(turn_index),
                ..
            } => {
                update_turn_metadata(&self.inner.catalog, session_id, *turn_index, |entry| {
                    entry["capped"] = json!(capped);
                    if let Some(model) = serving_model {
                        entry["model"] = json!(model);
                    }
                });
            }
            _ => {}
        }
        self.append_event(ledger_id, session_id, turn_id, "stream", value)?;
        Ok(())
    }

    fn subscribe(
        &self,
        id: &str,
        ledger_id: &str,
        after: u64,
    ) -> Result<EventSubscription, ApiError> {
        self.ensure_runtime(ledger_id);
        let runtime_id_value;
        let receiver;
        {
            let runtime = lock(&self.inner.runtime);
            runtime_id_value = runtime_id(&runtime, ledger_id);
            receiver = runtime
                .sessions
                .get(&runtime_id_value)
                .expect("runtime created")
                .wake
                .subscribe();
        }
        let (events, reset) = self.catch_up(id, ledger_id, after)?;
        let cursor = if let Some(snapshot) = &reset {
            snapshot
                .get("cursor")
                .and_then(Value::as_u64)
                .unwrap_or(after)
        } else {
            events.last().map(|e| e.cursor).unwrap_or(after)
        };
        Ok((events, reset, receiver, cursor))
    }

    fn catch_up(
        &self,
        id: &str,
        ledger_id: &str,
        after: u64,
    ) -> Result<(Vec<HostEvent>, Option<Value>), ApiError> {
        let high_water = self
            .inner
            .durable
            .read(|data| data.sessions.get(ledger_id).map(|l| l.cursor).unwrap_or(0));
        if after > high_water {
            return Err(api_error(StatusCode::BAD_REQUEST, "cursor_ahead_of_host"));
        }
        let runtime = lock(&self.inner.runtime);
        let key = runtime_id(&runtime, ledger_id);
        let entry = runtime.sessions.get(&key);
        let events: Vec<HostEvent> = entry
            .map(|entry| {
                entry
                    .events
                    .iter()
                    .filter(|event| event.cursor > after)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let oldest = entry.and_then(|entry| entry.events.front().map(|event| event.cursor));
        let expired = (after < high_water && oldest.is_none())
            || oldest.is_some_and(|oldest| after.saturating_add(1) < oldest);
        drop(runtime);
        if expired {
            let mut snapshot = serde_json::to_value(self.snapshot(id)?).map_err(|_| {
                api_error(StatusCode::INTERNAL_SERVER_ERROR, "snapshot_unavailable")
            })?;
            snapshot["cursor"] = json!(high_water);
            Ok((Vec::new(), Some(snapshot)))
        } else {
            Ok((events, None))
        }
    }

    fn recover_after_restart(&self) -> Result<(), HostError> {
        let ids = self
            .inner
            .durable
            .read(|data| data.sessions.keys().cloned().collect::<Vec<_>>());
        for id in ids {
            let active = self.inner.durable.read(|data| {
                data.sessions
                    .get(&id)
                    .and_then(|ledger| ledger.receipts.back())
                    .is_some_and(|receipt| matches!(receipt.status, ReceiptStatus::Incomplete))
            });
            if !active {
                continue;
            }
            let session_id = if id.starts_with("draft-") {
                self.recover_draft_alias(&id)?
            } else {
                id.clone()
            };
            let _ = self.inner.attachments.remove_namespace(&id);
            if session_id != id {
                let _ = self.inner.attachments.remove_namespace(&session_id);
            }
            let evidence = self
                .inner
                .catalog
                .get(&session_id)
                .ok()
                .map(|session| match session.run_state {
                    CatalogRunState::Active => "driver_reports_owned_run_active",
                    CatalogRunState::Idle => "driver_reports_idle_after_restart",
                    CatalogRunState::Unknown => "driver_ownership_unknown",
                })
                .unwrap_or("catalog_has_no_bound_session");
            self.inner.durable.transact(|data| {
                if let Some(receipt) = data
                    .sessions
                    .get_mut(&id)
                    .and_then(|ledger| ledger.receipts.back_mut())
                    && matches!(receipt.status, ReceiptStatus::Incomplete)
                {
                    receipt.recovery_evidence = Some(evidence.into());
                }
                Ok(())
            })?;
            self.ensure_runtime(&id);
            let turn_id = self
                .latest_receipt(&id)
                .map(|receipt| receipt.turn_id)
                .unwrap_or_default();
            let _ = self.append_event(
                &id,
                &session_id,
                &turn_id,
                "recovery",
                json!({"status": "incomplete", "evidence": evidence}),
            );
        }
        Ok(())
    }

    fn recover_draft_alias(&self, draft_id: &str) -> Result<String, HostError> {
        self.inner.catalog.recover_pending_new_session(draft_id)?;
        // A reserved alias is confirmed only after the catalog moves the draft record.
        let draft_exists = match self.inner.catalog.get(draft_id) {
            Ok(_) => true,
            Err(CatalogError::NotFound(_)) => false,
            Err(error) => return Err(error.into()),
        };
        let reserved_ids = self.inner.durable.read(|data| {
            data.aliases
                .iter()
                .filter(|&(_, ledger_id)| ledger_id == draft_id)
                .map(|(actual, _)| actual.clone())
                .collect::<Vec<_>>()
        });
        let mut bound_ids = Vec::new();
        for actual in reserved_ids {
            match self.inner.catalog.get(&actual) {
                Ok(_) => bound_ids.push(actual),
                Err(CatalogError::NotFound(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        bound_ids.sort();
        let receipt_session_id = self
            .latest_receipt(draft_id)
            .and_then(|receipt| receipt.session_id);
        let bound_id = if draft_exists {
            None
        } else {
            receipt_session_id
                .filter(|session_id| bound_ids.contains(session_id))
                .or_else(|| bound_ids.first().cloned())
        };
        let session_id = bound_id.clone().unwrap_or_else(|| draft_id.to_string());

        self.inner.durable.transact(|data| {
            data.aliases.retain(|actual, ledger_id| {
                ledger_id != draft_id || bound_id.as_deref() == Some(actual.as_str())
            });
            if let Some(bound_id) = &bound_id {
                data.aliases.insert(bound_id.clone(), draft_id.to_string());
            }
            if let Some(receipt) = data
                .sessions
                .get_mut(draft_id)
                .and_then(|ledger| ledger.receipts.back_mut())
                && matches!(receipt.status, ReceiptStatus::Incomplete)
            {
                receipt.session_id = Some(session_id.clone());
            }
            Ok(())
        })?;
        Ok(session_id)
    }

    fn shutdown(&self) {
        if self.inner.shutting_down.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.inner.shutdown_tx.send(());
        let stops = {
            let runtime = lock(&self.inner.runtime);
            runtime
                .sessions
                .values()
                .filter_map(|entry| entry.active.as_ref().map(|active| active.stop.clone()))
                .collect::<Vec<_>>()
        };
        for stop in stops {
            let _ = stop.stop();
        }
        for worker in std::mem::take(&mut *lock(&self.inner.workers)) {
            let _ = worker.join();
        }
    }
}

impl SessionRuntime {
    fn new() -> Self {
        let (wake, _) = broadcast::channel(128);
        Self {
            events: VecDeque::new(),
            wake,
            active: None,
            live: None,
        }
    }
}

fn runtime_id(runtime: &Runtime, id: &str) -> String {
    runtime
        .aliases
        .get(id)
        .cloned()
        .unwrap_or_else(|| id.to_string())
}

fn outcome_summary(outcome: &TurnOutcome) -> (ReceiptStatus, Value) {
    match outcome {
        TurnOutcome::Succeeded { capped, .. } => (
            ReceiptStatus::Succeeded,
            json!({"status": "succeeded", "capped": capped}),
        ),
        TurnOutcome::Failed { .. } => (ReceiptStatus::Failed, json!({"status": "failed"})),
        TurnOutcome::Stopped { .. } => (ReceiptStatus::Stopped, json!({"status": "stopped"})),
        TurnOutcome::Incomplete { forced, .. } => (
            ReceiptStatus::Incomplete,
            json!({"status": "incomplete", "forced": forced}),
        ),
    }
}

fn stream_event_value(event: &StreamEvent) -> Value {
    match event {
        StreamEvent::TurnStart {
            seq,
            request,
            provider,
            model,
            session_id,
            turn_index,
        } => {
            json!({"event":"turn_start","seq":seq,"request":request,"provider":provider,"model":model,"session_id":session_id,"turn_index":turn_index})
        }
        StreamEvent::TextDelta {
            seq,
            round_index,
            block_index,
            text,
        } => {
            json!({"event":"text_delta","seq":seq,"round_index":round_index,"block_index":block_index,"text":text})
        }
        StreamEvent::ToolRound {
            seq,
            round_index,
            content,
            model,
        } => {
            json!({"event":"tool_round","seq":seq,"round_index":round_index,"content":content,"model":model})
        }
        StreamEvent::RouteSwitch { seq, switch } => {
            let mut value = json!(switch);
            value["event"] = json!("route_switch");
            value["seq"] = json!(seq);
            value
        }
        StreamEvent::ToolCall {
            seq,
            round_index,
            tool_use_id,
            tool_name,
            input,
        } => {
            json!({"event":"tool_call","seq":seq,"round_index":round_index,"tool_use_id":tool_use_id,"tool_name":tool_name,"input":input})
        }
        StreamEvent::ToolResult {
            seq,
            round_index,
            tool_use_id,
            tool_name,
            status,
            output,
        } => {
            json!({"event":"tool_result","seq":seq,"round_index":round_index,"tool_use_id":tool_use_id,"tool_name":tool_name,"status":status,"output":output})
        }
        StreamEvent::TurnEnd {
            seq,
            response,
            capped,
            session_id,
            turn_index,
            ..
        } => {
            json!({"event":"turn_end","seq":seq,"response":response,"capped":capped,"session_id":session_id,"turn_index":turn_index})
        }
        StreamEvent::Unknown { seq, event, record } => {
            json!({"event":event,"seq":seq,"record":record})
        }
    }
}

/// Changes one turn's entry in the saved `web.turn_metadata` record.
fn update_turn_metadata(
    catalog: &SessionCatalog,
    session_id: &str,
    turn_index: u64,
    update: impl FnOnce(&mut Value),
) {
    let mut metadata = catalog
        .get(session_id)
        .ok()
        .and_then(|session| session.display.get("web.turn_metadata").cloned())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let entry = &mut metadata[turn_index.to_string()];
    if !entry.is_object() {
        *entry = json!({});
    }
    update(entry);
    let _ = catalog.save_display_metadata(session_id, "web.turn_metadata".into(), metadata);
}

fn save_tool_observation(
    catalog: &SessionCatalog,
    session_id: &str,
    turn_index: u64,
    tool_use_id: &str,
    field: &str,
    observed_at_ms: u64,
) {
    let mut metadata = catalog
        .get(session_id)
        .ok()
        .and_then(|session| session.display.get("web.tool_observations").cloned())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let turns = metadata
        .as_object_mut()
        .expect("tool observation metadata is an object");
    let turn = turns
        .entry(turn_index.to_string())
        .or_insert_with(|| json!({}));
    if !turn.is_object() {
        *turn = json!({});
    }
    let tools = turn
        .as_object_mut()
        .expect("turn observations are an object");
    let tool = tools
        .entry(tool_use_id.to_string())
        .or_insert_with(|| json!({}));
    if !tool.is_object() {
        *tool = json!({});
    }
    tool[field] = json!(observed_at_ms);
    let _ = catalog.save_display_metadata(session_id, "web.tool_observations".into(), metadata);
}

fn validate_bind_address(addr: SocketAddr) -> Result<(), HostError> {
    if addr.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
        return Err(HostError::BindAddress(addr));
    }
    Ok(())
}

fn authority_for(addr: SocketAddr) -> String {
    format!("127.0.0.1:{}", addr.port())
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn authorization_matches(value: Option<&HeaderValue>, token: &str) -> bool {
    let Some(value) = value.and_then(|value| value.to_str().ok()) else {
        return false;
    };
    let Some(candidate) = value.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(candidate.as_bytes(), token.as_bytes())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut difference = left.len() ^ right.len();
    for index in 0..left.len().max(right.len()) {
        difference |= usize::from(
            left.get(index).copied().unwrap_or(0) ^ right.get(index).copied().unwrap_or(0),
        );
    }
    difference == 0
}

fn random_hex(bytes: usize) -> Result<String, HostError> {
    let mut value = vec![0u8; bytes];
    getrandom::fill(&mut value).map_err(|error| HostError::State(error.to_string()))?;
    Ok(hex(&value))
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn validate_name(name: &str) -> Result<(), ApiError> {
    if name.trim().is_empty() || name.chars().count() > 120 || name.chars().any(char::is_control) {
        return Err(api_error(StatusCode::BAD_REQUEST, "invalid_session_name"));
    }
    Ok(())
}

fn validate_tab_id(id: &str) -> Result<(), ApiError> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(api_error(StatusCode::BAD_REQUEST, "invalid_tab_id"));
    }
    Ok(())
}

fn map_catalog_error(error: CatalogError) -> ApiError {
    match error {
        CatalogError::NotFound(_) | CatalogError::InvalidSessionId => {
            api_error(StatusCode::NOT_FOUND, "session_not_found")
        }
        CatalogError::Busy => api_error(StatusCode::CONFLICT, "session_busy"),
        CatalogError::WorkspaceRequired(_) | CatalogError::WorkspaceMissing(_) => {
            api_error(StatusCode::CONFLICT, "workspace_required")
        }
        CatalogError::ReadOnly(_) => api_error(StatusCode::CONFLICT, "session_read_only"),
        CatalogError::AlreadyExists(_) => api_error(StatusCode::CONFLICT, "session_exists"),
        CatalogError::NoRetry(_) | CatalogError::StaleRetry => {
            api_error(StatusCode::CONFLICT, "retry_unavailable")
        }
        _ => api_error(StatusCode::INTERNAL_SERVER_ERROR, "catalog_unavailable"),
    }
}

fn map_attachment_error(error: attachments::AttachmentError) -> ApiError {
    use attachments::AttachmentError;

    match error {
        AttachmentError::Missing => api_error(StatusCode::NOT_FOUND, "attachment_missing"),
        AttachmentError::Expired => api_error(StatusCode::GONE, "attachment_expired"),
        AttachmentError::TooLarge => {
            api_error(StatusCode::PAYLOAD_TOO_LARGE, "attachment_too_large")
        }
        AttachmentError::MimeMismatch => {
            api_error(StatusCode::BAD_REQUEST, "attachment_mime_invalid")
        }
        AttachmentError::DigestMismatch | AttachmentError::Invalid => {
            api_error(StatusCode::BAD_REQUEST, "attachment_invalid")
        }
        AttachmentError::Io => {
            api_error(StatusCode::INTERNAL_SERVER_ERROR, "attachment_unavailable")
        }
    }
}

fn acquire_host_lock(state_dir: &Path) -> Result<File, HostError> {
    let path = state_dir.join(LOCK_NAME);
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    let contended_code = fs2::lock_contended_error().raw_os_error();
    file.try_lock_exclusive().map_err(|error| {
        let is_contended = error.kind() == io::ErrorKind::WouldBlock
            || contended_code.is_some_and(|code| error.raw_os_error() == Some(code));
        if is_contended {
            HostError::State(
                "another leg-web host already owns this catalog; use its printed URL or stop it before starting another".into(),
            )
        } else {
            HostError::Io(error)
        }
    })?;
    Ok(file)
}

fn write_atomic(path: &Path, data: &DurableData) -> io::Result<()> {
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let temporary = parent.join(format!(".web-host-state-{}-{sequence}.tmp", process::id()));
    let bytes = serde_json::to_vec(data).map_err(io::Error::other)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    if let Err(error) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    drop(file);
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    #[cfg(unix)]
    if let Ok(directory) = File::open(parent) {
        let _ = directory.sync_all();
    }
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request as HttpRequest;
    use http_body_util::BodyExt;
    use tempfile::TempDir;
    use tower::ServiceExt;

    fn test_host() -> (Host, TempDir) {
        test_host_with_limits(DEFAULT_EVENT_BUFFER, DEFAULT_RECEIPTS)
    }

    fn test_host_with_limits(event_buffer: usize, receipt_limit: usize) -> (Host, TempDir) {
        let temp = TempDir::new().unwrap();
        let host = Host::open(HostConfig {
            catalog: SessionCatalogConfig {
                state_dir: Some(temp.path().to_path_buf()),
                ..SessionCatalogConfig::default()
            },
            event_buffer,
            receipt_limit,
            ..HostConfig::default()
        })
        .unwrap();
        *lock(&host.state.inner.authority) = Some("127.0.0.1:43127".into());
        (host, temp)
    }

    #[cfg(unix)]
    fn test_host_with_driver(temp: &TempDir, leg: &Path, supervisor: &Path) -> Host {
        let host = Host::open(HostConfig {
            catalog: SessionCatalogConfig {
                state_dir: Some(temp.path().to_path_buf()),
                leg_bin: Some(leg.to_path_buf()),
                supervisor_bin: Some(supervisor.to_path_buf()),
            },
            ..HostConfig::default()
        })
        .unwrap();
        *lock(&host.state.inner.authority) = Some("127.0.0.1:43127".into());
        host
    }

    #[test]
    fn restart_recovers_pending_incomplete_draft_receipt() {
        let (host, temp) = test_host();
        let draft = host
            .state
            .inner
            .catalog
            .create_draft(
                SessionInterface::Web,
                Some("pending draft".into()),
                Some(temp.path()),
            )
            .unwrap();
        let bound_draft = host
            .state
            .inner
            .catalog
            .create_draft(
                SessionInterface::Web,
                Some("bound pending draft".into()),
                Some(temp.path()),
            )
            .unwrap();
        let bound_id = "sess-pending-bound";
        let draft_attachment = host
            .state
            .inner
            .attachments
            .stage(&draft.id, "image/png", b"\x89PNG\r\n\x1a\nfixture")
            .unwrap();
        let bound_attachment = host
            .state
            .inner
            .attachments
            .stage(bound_id, "image/png", b"\x89PNG\r\n\x1a\nfixture")
            .unwrap();
        let draft_attachment_path = host
            .state
            .inner
            .catalog
            .sessions_dir()
            .join("attachments")
            .join(&draft.id)
            .join(&draft_attachment.id);
        let bound_attachment_path = host
            .state
            .inner
            .catalog
            .sessions_dir()
            .join("attachments")
            .join(bound_id)
            .join(&bound_attachment.id);
        assert!(draft_attachment_path.is_file());
        assert!(bound_attachment_path.is_file());
        let catalog_path = temp.path().join("catalog.json");
        let mut catalog: Value = serde_json::from_slice(&fs::read(&catalog_path).unwrap()).unwrap();
        catalog["sessions"][&draft.id]["pending_new_turn"] = json!(true);
        let sessions = catalog["sessions"].as_object_mut().unwrap();
        let bound_metadata = sessions.remove(&bound_draft.id).unwrap();
        sessions.insert(bound_id.to_string(), bound_metadata);
        fs::write(&catalog_path, serde_json::to_vec(&catalog).unwrap()).unwrap();
        host.state
            .inner
            .durable
            .transact(|data| {
                let ledger = data.sessions.entry(draft.id.clone()).or_default();
                ledger.high_water = 1;
                ledger.receipts.push_back(Receipt {
                    request_id: 1,
                    prompt_sha256: "00".into(),
                    prompt_only_sha256: None,
                    attachment_ids_sha256: None,
                    turn_id: "turn-pending".into(),
                    status: ReceiptStatus::Running,
                    session_id: Some(draft.id.clone()),
                    outcome: Some(json!({"status": "running"})),
                    recovery_evidence: None,
                });
                let bound_ledger = data.sessions.entry(bound_draft.id.clone()).or_default();
                bound_ledger.high_water = 1;
                bound_ledger.receipts.push_back(Receipt {
                    request_id: 1,
                    prompt_sha256: "11".into(),
                    prompt_only_sha256: None,
                    attachment_ids_sha256: None,
                    turn_id: "turn-bound-pending".into(),
                    status: ReceiptStatus::Running,
                    session_id: Some(bound_id.into()),
                    outcome: Some(json!({"status": "running"})),
                    recovery_evidence: None,
                });
                data.aliases.insert(bound_id.into(), bound_draft.id.clone());
                Ok(())
            })
            .unwrap();
        host.state
            .inner
            .durable
            .transact(|data| {
                data.aliases
                    .insert("sess-pending-reserved".into(), draft.id.clone());
                Ok(())
            })
            .unwrap();
        assert!(
            host.state
                .inner
                .catalog
                .get(&draft.id)
                .unwrap()
                .pending_new_turn
        );
        host.state.shutdown();
        drop(host);

        let recovered = Host::open(HostConfig {
            catalog: SessionCatalogConfig {
                state_dir: Some(temp.path().to_path_buf()),
                ..SessionCatalogConfig::default()
            },
            ..HostConfig::default()
        })
        .unwrap();
        let recovered_draft = recovered.state.inner.catalog.get(&draft.id).unwrap();
        assert!(recovered_draft.pending_new_turn);
        assert_eq!(recovered_draft.run_state, CatalogRunState::Unknown);
        assert!(recovered_draft.warnings.iter().any(|warning| {
            warning.contains("legacy pending draft")
                && warning.contains("copy the saved prompt and workspace")
        }));
        assert_eq!(
            recovered.state.snapshot(&draft.id).unwrap().session.id,
            draft.id
        );
        assert_eq!(
            recovered
                .state
                .snapshot(&bound_draft.id)
                .unwrap()
                .session
                .id,
            bound_id
        );
        assert_eq!(
            recovered
                .state
                .inner
                .durable
                .read(|data| data.aliases.clone()),
            HashMap::from([(bound_id.to_string(), bound_draft.id.clone())])
        );
        assert!(!draft_attachment_path.exists());
        assert!(!bound_attachment_path.exists());
        let receipt = recovered.state.latest_receipt(&draft.id).unwrap();
        assert_eq!(receipt.status, ReceiptStatus::Incomplete);
        assert_eq!(receipt.session_id.as_deref(), Some(draft.id.as_str()));
        assert_eq!(
            receipt.recovery_evidence.as_deref(),
            Some("driver_ownership_unknown")
        );
        let bound_receipt = recovered.state.latest_receipt(&bound_draft.id).unwrap();
        assert_eq!(bound_receipt.status, ReceiptStatus::Incomplete);
        assert_eq!(bound_receipt.session_id.as_deref(), Some(bound_id));
        recovered.state.shutdown();
    }

    async fn round_trip_json(router: &Router, request: HttpRequest<Body>) -> (StatusCode, Value) {
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    fn api_request(host: &Host, path: &str) -> HttpRequest<Body> {
        HttpRequest::builder()
            .uri(path)
            .header(HOST, "127.0.0.1:43127")
            .header(ORIGIN, "http://127.0.0.1:43127")
            .header(AUTHORIZATION, format!("Bearer {}", host.state.inner.token))
            .body(Body::empty())
            .unwrap()
    }

    fn api_json_request(
        host: &Host,
        method: Method,
        path: &str,
        body: &str,
        content_type: bool,
    ) -> HttpRequest<Body> {
        let mut request = HttpRequest::builder()
            .method(method)
            .uri(path)
            .header(HOST, "127.0.0.1:43127")
            .header(ORIGIN, "http://127.0.0.1:43127")
            .header(AUTHORIZATION, format!("Bearer {}", host.state.inner.token));
        if content_type {
            request = request.header(CONTENT_TYPE, "application/json");
        }
        request.body(Body::from(body.to_owned())).unwrap()
    }

    fn api_multipart_request(
        host: &Host,
        path: &str,
        field_name: &str,
        media_type: &str,
        bytes: &[u8],
    ) -> HttpRequest<Body> {
        let boundary = "leg-web-test-boundary";
        let mut body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{field_name}\"; filename=\"fixture.png\"\r\nContent-Type: {media_type}\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        HttpRequest::builder()
            .method(Method::POST)
            .uri(path)
            .header(HOST, "127.0.0.1:43127")
            .header(ORIGIN, "http://127.0.0.1:43127")
            .header(AUTHORIZATION, format!("Bearer {}", host.state.inner.token))
            .header(
                CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap()
    }

    async fn assert_api_error_json(
        response: Response,
        expected_status: StatusCode,
        expected_code: &str,
        forbidden: &str,
    ) {
        assert_eq!(response.status(), expected_status);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&body);
        assert!(
            !text.contains(forbidden),
            "error echoed request input: {text}"
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"error": expected_code})
        );
    }

    fn encode_query_component(value: &str) -> String {
        let mut encoded = String::new();
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
                encoded.push(byte as char);
            } else {
                encoded.push_str(&format!("%{byte:02X}"));
            }
        }
        encoded
    }

    #[test]
    fn workspace_tilde_paths_join_components_with_both_separator_styles() {
        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let expected = home.join("dotfiles");

        assert_eq!(
            resolve_workspace_path("~/dotfiles", Some(home)),
            Ok(expected.clone())
        );
        assert_eq!(
            resolve_workspace_path(r"~\dotfiles", Some(home)),
            Ok(expected.clone())
        );
        assert_eq!(
            resolve_workspace_path("~", Some(home)),
            Ok(home.to_path_buf())
        );
        assert_eq!(
            resolve_workspace_path("~other/dotfiles", Some(home)),
            Err(WorkspacePathError::NotAbsolute)
        );
        assert_eq!(
            resolve_workspace_path("relative/dotfiles", Some(home)),
            Err(WorkspacePathError::NotAbsolute)
        );
        assert_eq!(
            resolve_workspace_path("~/dotfiles", None),
            Err(WorkspacePathError::HomeUnresolved)
        );
        assert_eq!(
            resolve_workspace_path("~/dotfiles", Some(Path::new("relative-home"))),
            Err(WorkspacePathError::HomeUnresolved)
        );
        assert_eq!(
            workspace_path_error(WorkspacePathError::HomeUnresolved).1,
            "workspace_home_unresolved"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_userprofile_expands_both_tilde_separator_styles() {
        let home = PathBuf::from(std::env::var_os("USERPROFILE").expect("USERPROFILE is set"));
        assert!(home.is_absolute());
        let expected = home.join("dotfiles");
        assert_eq!(
            resolve_workspace_path("~/dotfiles", Some(&home)),
            Ok(expected.clone())
        );
        assert_eq!(
            resolve_workspace_path(r"~\dotfiles", Some(&home)),
            Ok(expected)
        );
    }

    #[tokio::test]
    async fn create_and_set_workspace_expand_tilde_paths_and_reject_other_relative_paths() {
        let (host, temp) = test_host();
        let home = temp.path().join("home");
        let dotfiles = home.join("dotfiles");
        fs::create_dir_all(&dotfiles).unwrap();
        let canonical_home = home.canonicalize().unwrap();
        let canonical_dotfiles = dotfiles.canonicalize().unwrap();

        let (status, created_home) = create_session_with_home(
            host.state.clone(),
            CreateSession {
                name: Some("home path".into()),
                cwd: Some("~".into()),
            },
            Some(home.clone()),
        )
        .unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(
            created_home.0.cwd.as_deref(),
            Some(canonical_home.as_path())
        );

        let (status, created) = create_session_with_home(
            host.state.clone(),
            CreateSession {
                name: Some("tilde path".into()),
                cwd: Some("~/dotfiles".into()),
            },
            Some(home.clone()),
        )
        .unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(created.0.cwd.as_deref(), Some(canonical_dotfiles.as_path()));

        let (_, created_backslash) = create_session_with_home(
            host.state.clone(),
            CreateSession {
                name: Some("windows-style path".into()),
                cwd: Some(r"~\dotfiles".into()),
            },
            Some(home.clone()),
        )
        .unwrap();
        assert_eq!(
            created_backslash.0.cwd.as_deref(),
            Some(canonical_dotfiles.as_path())
        );

        let result = set_workspace_with_home(
            host.state.clone(),
            created.0.id.clone(),
            SetWorkspace { cwd: "~".into() },
            Some(home.clone()),
        )
        .await;
        assert_eq!(result.unwrap(), StatusCode::NO_CONTENT);
        let stored = host.state.inner.catalog.get(&created.0.id).unwrap();
        assert_eq!(stored.cwd.as_deref(), Some(canonical_home.as_path()));

        for value in [r"~\dotfiles", "~/dotfiles"] {
            let result = set_workspace_with_home(
                host.state.clone(),
                created.0.id.clone(),
                SetWorkspace { cwd: value.into() },
                Some(home.clone()),
            )
            .await;
            assert_eq!(result.unwrap(), StatusCode::NO_CONTENT);
            let stored = host.state.inner.catalog.get(&created.0.id).unwrap();
            assert_eq!(stored.cwd.as_deref(), Some(canonical_dotfiles.as_path()));
        }

        for value in ["~other/dotfiles", "relative/dotfiles"] {
            let error = create_session_with_home(
                host.state.clone(),
                CreateSession {
                    name: None,
                    cwd: Some(value.into()),
                },
                Some(home.clone()),
            )
            .unwrap_err();
            assert_eq!(error.0, StatusCode::BAD_REQUEST);
            assert_eq!(error.1, "workspace_must_be_absolute");

            let error = set_workspace_with_home(
                host.state.clone(),
                created.0.id.clone(),
                SetWorkspace { cwd: value.into() },
                Some(home.clone()),
            )
            .await
            .unwrap_err();
            assert_eq!(error.0, StatusCode::BAD_REQUEST);
            assert_eq!(error.1, "workspace_must_be_absolute");
        }

        let error = create_session_with_home(
            host.state.clone(),
            CreateSession {
                name: None,
                cwd: Some("~".into()),
            },
            None,
        )
        .unwrap_err();
        assert_eq!(error.1, "workspace_home_unresolved");

        let error = set_workspace_with_home(
            host.state.clone(),
            created.0.id.clone(),
            SetWorkspace { cwd: "~".into() },
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(error.1, "workspace_home_unresolved");
    }

    #[tokio::test]
    async fn directory_listing_requires_auth_and_returns_only_directories_with_stable_errors() {
        let (host, temp) = test_host();
        let folder = temp.path().join("browser-root");
        fs::create_dir_all(folder.join("visible")).unwrap();
        fs::create_dir_all(folder.join(".hidden")).unwrap();
        fs::write(folder.join("readme.txt"), "not a directory").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(folder.join("missing"), folder.join("dangling")).unwrap();
        let canonical_folder = folder.canonicalize().unwrap();
        let expected_folder = dunce::simplified(&canonical_folder);
        let canonical_parent = temp.path().canonicalize().unwrap();
        let expected_parent = dunce::simplified(&canonical_parent);
        let router = build_router(host.state.clone());

        let missing_auth = HttpRequest::builder()
            .uri("/api/fs/dirs?path=%7E")
            .header(HOST, "127.0.0.1:43127")
            .header(ORIGIN, "http://127.0.0.1:43127")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.clone().oneshot(missing_auth).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        let path_query = encode_query_component(&folder.to_string_lossy());
        let (status, listing) = round_trip_json(
            &router,
            api_request(&host, &format!("/api/fs/dirs?path={path_query}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listing}");
        assert_eq!(listing["path"], expected_folder.to_string_lossy().as_ref());
        assert_eq!(
            listing["parent"],
            expected_parent.to_string_lossy().as_ref()
        );
        #[cfg(windows)]
        assert!(!listing["path"].as_str().unwrap().starts_with(r"\\?\"));
        assert_eq!(listing["directories"], json!(["visible", ".hidden"]));

        let missing = encode_query_component(&folder.join("missing").to_string_lossy());
        let (status, error) = round_trip_json(
            &router,
            api_request(&host, &format!("/api/fs/dirs?path={missing}")),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error["error"], "directory_not_found");

        let file = encode_query_component(&folder.join("readme.txt").to_string_lossy());
        let (status, error) = round_trip_json(
            &router,
            api_request(&host, &format!("/api/fs/dirs?path={file}")),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"], "directory_not_a_directory");
        assert_eq!(directory_parent(Path::new("/")), None);
        #[cfg(windows)]
        assert_eq!(directory_parent(Path::new(r"C:\")), None);
        assert_eq!(
            directory_io_error(io::Error::from(io::ErrorKind::PermissionDenied)).1,
            "directory_unreadable"
        );
    }

    #[test]
    fn directory_entries_skip_bad_items_and_keep_siblings() {
        let temp = TempDir::new().unwrap();
        let folder = temp.path().join("browser-root");
        fs::create_dir_all(folder.join("alpha")).unwrap();
        fs::create_dir_all(folder.join("beta")).unwrap();
        fs::write(folder.join("readme.txt"), "not a directory").unwrap();

        let entries = std::iter::once(Err::<fs::DirEntry, _>(io::Error::other("injected")))
            .chain(fs::read_dir(&folder).unwrap());
        let mut names: Vec<_> = directory_entries(entries)
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        names.sort();

        assert_eq!(names, ["alpha", "beta"]);
    }

    #[cfg(unix)]
    #[test]
    fn directory_entries_follow_directory_symlinks_only() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let folder = temp.path().join("browser-root");
        let target = folder.join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(folder.join("readme.txt"), "not a directory").unwrap();
        symlink(&target, folder.join("directory-link")).unwrap();
        symlink(folder.join("readme.txt"), folder.join("file-link")).unwrap();
        symlink(folder.join("missing"), folder.join("dangling-link")).unwrap();

        let mut names: Vec<_> = directory_entries(fs::read_dir(&folder).unwrap())
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        names.sort();

        assert_eq!(names, ["directory-link", "target"]);
    }

    #[cfg(windows)]
    #[test]
    fn directory_entries_follow_directory_junctions() {
        let temp = TempDir::new().unwrap();
        let folder = temp.path().join("browser-root");
        let target = folder.join("target");
        let junction = folder.join("directory-junction");
        fs::create_dir_all(&target).unwrap();
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "mklink failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let names: Vec<_> = directory_entries(fs::read_dir(&folder).unwrap())
            .into_iter()
            .map(|(_, name)| name)
            .collect();

        assert!(names.iter().any(|name| name == "directory-junction"));
    }

    #[test]
    fn refuses_non_loopback_configuration() {
        assert!(validate_bind_address("0.0.0.0:0".parse().unwrap()).is_err());
        assert!(validate_bind_address("[::1]:0".parse().unwrap()).is_err());
        assert!(validate_bind_address("127.0.0.1:8080".parse().unwrap()).is_ok());
        assert!(validate_bind_address("127.0.0.1:0".parse().unwrap()).is_ok());
    }

    #[test]
    fn default_bind_is_the_fixed_loopback_port() {
        assert_eq!(
            HostConfig::default().bind_addr,
            SocketAddr::from((Ipv4Addr::LOCALHOST, DEFAULT_PORT))
        );
    }

    #[tokio::test]
    async fn occupied_port_reports_a_bind_hint() {
        let temp = TempDir::new().unwrap();
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = occupied.local_addr().unwrap();
        let host = Host::open(HostConfig {
            bind_addr: addr,
            catalog: SessionCatalogConfig {
                state_dir: Some(temp.path().to_path_buf()),
                ..SessionCatalogConfig::default()
            },
            ..HostConfig::default()
        })
        .unwrap();
        let error = host.bind().await.err().unwrap();
        assert!(matches!(error, HostError::PortInUse(reported) if reported == addr));
        assert!(error.to_string().contains("--bind 127.0.0.1:"));
    }

    #[tokio::test]
    async fn binding_uses_loopback_and_the_os_assigned_port() {
        let temp = TempDir::new().unwrap();
        let host = Host::open(HostConfig {
            bind_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            catalog: SessionCatalogConfig {
                state_dir: Some(temp.path().to_path_buf()),
                ..SessionCatalogConfig::default()
            },
            ..HostConfig::default()
        })
        .unwrap();
        let bound = host.bind().await.unwrap();
        assert_eq!(bound.local_addr().ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_ne!(bound.local_addr().port(), 0);
        let url = bound.launch_url();
        assert!(url.starts_with(&format!("http://127.0.0.1:{}/#", bound.local_addr().port())));
        let fragment = url.split_once('#').unwrap().1;
        assert_eq!(fragment.len(), 64);
    }

    #[tokio::test]
    async fn host_lock_is_process_owned_and_prevents_a_second_host() {
        let temp = TempDir::new().unwrap();
        let config = HostConfig {
            catalog: SessionCatalogConfig {
                state_dir: Some(temp.path().to_path_buf()),
                ..SessionCatalogConfig::default()
            },
            ..HostConfig::default()
        };
        let host = Host::open(config.clone()).unwrap();
        let error = Host::open(config).err().unwrap().to_string();
        assert!(error.contains("another leg-web host"));
        drop(host);
    }

    #[tokio::test]
    async fn unauthenticated_or_hostile_requests_cannot_read_or_mutate() {
        let (host, _temp) = test_host();
        let session = host
            .state
            .inner
            .catalog
            .create_draft(SessionInterface::Web, Some("private-session".into()), None)
            .unwrap();
        let submit_path = format!("/api/sessions/{}/submit", session.id);
        let router = build_router(host.state.clone());
        let missing = HttpRequest::builder()
            .uri("/api/sessions")
            .header(HOST, "127.0.0.1:43127")
            .header(ORIGIN, "http://127.0.0.1:43127")
            .body(Body::empty())
            .unwrap();
        let missing_response = router.clone().oneshot(missing).await.unwrap();
        assert_eq!(missing_response.status(), StatusCode::UNAUTHORIZED);
        let missing_body = missing_response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert!(!String::from_utf8_lossy(&missing_body).contains("private-session"));

        let unauthorized_submit = HttpRequest::builder()
            .method(Method::POST)
            .uri(&submit_path)
            .header(HOST, "127.0.0.1:43127")
            .header(ORIGIN, "http://127.0.0.1:43127")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"request_id":1,"prompt":"start"}"#))
            .unwrap();
        assert_eq!(
            router
                .clone()
                .oneshot(unauthorized_submit)
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );

        let mut bad_origin = api_request(&host, "/api/sessions");
        bad_origin
            .headers_mut()
            .insert(ORIGIN, HeaderValue::from_static("https://attacker.invalid"));
        assert_eq!(
            router.clone().oneshot(bad_origin).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );

        let hostile_submit = HttpRequest::builder()
            .method(Method::POST)
            .uri(&submit_path)
            .header(HOST, "127.0.0.1:43127")
            .header(ORIGIN, "https://attacker.invalid")
            .header(AUTHORIZATION, format!("Bearer {}", host.state.inner.token))
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"request_id":1,"prompt":"start"}"#))
            .unwrap();
        assert_eq!(
            router
                .clone()
                .oneshot(hostile_submit)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );

        let mut bad_host = api_request(&host, "/api/sessions");
        bad_host
            .headers_mut()
            .insert(HOST, HeaderValue::from_static("attacker.invalid"));
        assert_eq!(
            router.clone().oneshot(bad_host).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );

        let hostile_stop = HttpRequest::builder()
            .method(Method::POST)
            .uri(format!("/api/sessions/{}/stop", session.id))
            .header(HOST, "attacker.invalid")
            .header(ORIGIN, "http://127.0.0.1:43127")
            .header(AUTHORIZATION, format!("Bearer {}", host.state.inner.token))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.oneshot(hostile_stop).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );

        let unchanged = host.state.inner.catalog.get(&session.id).unwrap();
        assert_eq!(unchanged.name.as_deref(), Some("private-session"));
        host.state
            .inner
            .durable
            .read(|data| assert!(data.sessions.is_empty()));
        assert!(lock(&host.state.inner.runtime).sessions.is_empty());
    }

    #[tokio::test]
    async fn static_assets_bootstrap_from_fragment_and_contain_no_token() {
        let (host, _temp) = test_host();
        let persisted = fs::read_to_string(host.inner_state_dir().join(STORE_NAME)).unwrap();
        assert!(!persisted.contains(&host.state.inner.token));
        let router = build_router(host.state.clone());
        let response = router
            .oneshot(
                HttpRequest::builder()
                    .uri("/")
                    .header(HOST, "127.0.0.1:43127")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert!(!String::from_utf8_lossy(&body).contains(&host.state.inner.token));
        assert!(!APP_JS.contains(&host.state.inner.token));
        assert!(CONTROLLER_JS.contains("location.hash"));
        assert!(CONTROLLER_JS.contains("sessionStorage"));
        assert!(CONTROLLER_JS.contains("replaceState"));
        assert!(!INDEX_HTML.contains("/app.css"));
        assert!(APP_JS.contains("/themes/registry.js"));
        assert!(APP_JS.contains("/controller.js"));
        let controller_response = build_router(host.state.clone())
            .oneshot(
                HttpRequest::builder()
                    .uri("/controller.js")
                    .header(HOST, "127.0.0.1:43127")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(controller_response.status(), StatusCode::OK);
        assert_eq!(
            controller_response.headers().get(CONTENT_TYPE).unwrap(),
            "text/javascript; charset=utf-8"
        );
        assert!(THEME_REGISTRY_JS.contains("/themes/default.js"));
        assert!(DEFAULT_THEME_CSS.contains(".composer"));
        assert!(SHARED_RENDERER_JS.contains("createSharedRenderer"));
        let css_response = build_router(host.state.clone())
            .oneshot(
                HttpRequest::builder()
                    .uri("/themes/default.css")
                    .header(HOST, "127.0.0.1:43127")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(css_response.status(), StatusCode::OK);
        assert_eq!(
            css_response.headers().get(CONTENT_TYPE).unwrap(),
            "text/css; charset=utf-8"
        );
        assert!(
            css_response
                .headers()
                .get(CONTENT_SECURITY_POLICY)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("style-src 'self'")
        );

        let shared_renderer_response = build_router(host.state.clone())
            .oneshot(
                HttpRequest::builder()
                    .uri("/themes/shared-renderer.js")
                    .header(HOST, "127.0.0.1:43127")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(shared_renderer_response.status(), StatusCode::OK);
        assert_eq!(
            shared_renderer_response
                .headers()
                .get(CONTENT_TYPE)
                .unwrap(),
            "text/javascript; charset=utf-8"
        );

        let unknown = build_router(host.state.clone())
            .oneshot(
                HttpRequest::builder()
                    .uri("/themes/not-registered.js")
                    .header(HOST, "127.0.0.1:43127")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

        let wrong_method = build_router(host.state.clone())
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/themes/default.html")
                    .header(HOST, "127.0.0.1:43127")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);

        #[cfg(feature = "browser-e2e-themes")]
        {
            assert!(THEME_REGISTRY_JS.contains("id: \"fixture\""));
            let fixture = build_router(host.state.clone())
                .oneshot(
                    HttpRequest::builder()
                        .uri("/themes/fixture.css")
                        .header(HOST, "127.0.0.1:43127")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(fixture.status(), StatusCode::OK);
        }
    }

    #[test]
    fn the_saved_and_live_model_follow_the_route_that_serves_the_turn() {
        let (host, _temp) = test_host();
        let id = host
            .state
            .inner
            .catalog
            .create_draft(SessionInterface::Web, Some("serving-model".into()), None)
            .unwrap()
            .id;
        host.state.ensure_runtime(&id);
        lock(&host.state.inner.runtime)
            .sessions
            .get_mut(&id)
            .unwrap()
            .live = Some(LiveSnapshot {
            turn_id: "turn-switch".into(),
            turn_index: None,
            prompt: "hello".into(),
            text: String::new(),
            status: "starting".into(),
            started_at_ms: now_millis(),
            provider: None,
            model: None,
            active_tool: None,
            tools: Vec::new(),
            route_switches: Vec::new(),
        });
        let record = |event| {
            host.state
                .record_stream_event(&id, &id, "turn-switch", event)
                .unwrap();
            let snapshot = host.state.snapshot(&id).unwrap();
            let live = snapshot.active.unwrap();
            let saved = &snapshot.session.display["web.turn_metadata"]["3"];
            assert_eq!(saved["provider"], "anthropic");
            assert_eq!(saved["model"].as_str(), live.model.as_deref());
            (live.model.unwrap(), live.route_switches)
        };

        let (model, switches) = record(StreamEvent::TurnStart {
            seq: 0,
            request: json!({"schema": "baton.message/v1"}),
            provider: "anthropic".into(),
            model: "primary".into(),
            session_id: Some(id.clone()),
            turn_index: Some(3),
        });
        assert_eq!((model.as_str(), switches.len()), ("primary", 0));

        let switch = RouteSwitch {
            from_model: "primary".into(),
            to_model: "fallback".into(),
            reason: "reason_from_the_future".into(),
            cooldown_until_ms: None,
        };
        let event = StreamEvent::RouteSwitch {
            seq: 1,
            switch: switch.clone(),
        };
        assert_eq!(
            stream_event_value(&event),
            json!({
                "event": "route_switch",
                "seq": 1,
                "from_model": "primary",
                "to_model": "fallback",
                "reason": "reason_from_the_future",
                "cooldown_until_ms": null,
            })
        );
        let (model, switches) = record(event);
        assert_eq!((model.as_str(), switches), ("fallback", vec![switch]));

        let (model, _) = record(StreamEvent::ToolRound {
            seq: 2,
            round_index: 0,
            content: json!([]),
            model: Some("round-model".into()),
        });
        assert_eq!(model, "round-model");

        let (model, switches) = record(StreamEvent::TurnEnd {
            last_call_context: None,
            seq: 3,
            response: json!({"exchange": {"exchange": {"request": {"model": "final-model"}}}}),
            capped: false,
            session_id: Some(id.clone()),
            turn_index: Some(3),
        });
        assert_eq!((model.as_str(), switches.len()), ("final-model", 1));
    }

    #[test]
    fn turn_start_metadata_is_kept_in_the_live_and_session_snapshots() {
        let (host, _temp) = test_host();
        let draft = host
            .state
            .inner
            .catalog
            .create_draft(SessionInterface::Web, Some("metadata-test".into()), None)
            .unwrap();
        host.state.ensure_runtime(&draft.id);
        {
            let mut runtime = lock(&host.state.inner.runtime);
            let entry = runtime.sessions.get_mut(&draft.id).unwrap();
            entry.live = Some(LiveSnapshot {
                turn_id: "turn-metadata".into(),
                turn_index: None,
                prompt: "hello".into(),
                text: String::new(),
                status: "starting".into(),
                started_at_ms: now_millis(),
                provider: None,
                model: None,
                active_tool: None,
                tools: Vec::new(),
                route_switches: Vec::new(),
            });
        }

        host.state
            .record_stream_event(
                &draft.id,
                &draft.id,
                "turn-metadata",
                StreamEvent::TurnStart {
                    seq: 0,
                    request: json!({"schema": "baton.message/v1"}),
                    provider: "anthropic".into(),
                    model: "fixture-model".into(),
                    session_id: Some(draft.id.clone()),
                    turn_index: Some(0),
                },
            )
            .unwrap();

        host.state
            .record_stream_event(
                &draft.id,
                &draft.id,
                "turn-metadata",
                StreamEvent::ToolCall {
                    seq: 1,
                    round_index: 0,
                    tool_use_id: "reuse-id".into(),
                    tool_name: "bash".into(),
                    input: json!({"command": "pwd"}),
                },
            )
            .unwrap();
        host.state
            .record_stream_event(
                &draft.id,
                &draft.id,
                "turn-metadata",
                StreamEvent::ToolResult {
                    seq: 2,
                    round_index: 0,
                    tool_use_id: "reuse-id".into(),
                    tool_name: "bash".into(),
                    status: "completed".into(),
                    output: json!("done"),
                },
            )
            .unwrap();

        let snapshot = host.state.snapshot(&draft.id).unwrap();
        let live = snapshot.active.unwrap();
        assert_eq!(live.provider.as_deref(), Some("anthropic"));
        assert_eq!(live.model.as_deref(), Some("fixture-model"));
        assert_eq!(live.turn_index, Some(0));
        assert!(live.started_at_ms > 0);
        assert!(live.tools[0]["call_observed_at_ms"].as_u64().is_some());
        assert!(live.tools[0]["result_observed_at_ms"].as_u64().is_some());
        assert_eq!(live.tools[0]["status"], "completed");
        assert_eq!(
            snapshot.session.display["web.turn_metadata"]["0"]["provider"],
            "anthropic"
        );
        assert_eq!(
            snapshot.session.display["web.turn_metadata"]["0"]["model"],
            "fixture-model"
        );
        assert!(snapshot.session.display["web.tool_observations"]["0"]["reuse-id"]["call_observed_at_ms"]
            .as_u64()
            .is_some());
        assert!(snapshot.session.display["web.tool_observations"]["0"]["reuse-id"]["result_observed_at_ms"]
            .as_u64()
            .is_some());
        let first_call_timestamp = snapshot.session.display["web.tool_observations"]["0"]["reuse-id"]["call_observed_at_ms"]
            .as_u64()
            .unwrap();
        save_tool_observation(
            &host.state.inner.catalog,
            &draft.id,
            1,
            "reuse-id",
            "call_observed_at_ms",
            first_call_timestamp + 1,
        );
        let display = host.state.inner.catalog.get(&draft.id).unwrap().display;
        assert_eq!(
            display["web.tool_observations"]["0"]["reuse-id"]["call_observed_at_ms"],
            first_call_timestamp
        );
        assert_eq!(
            display["web.tool_observations"]["1"]["reuse-id"]["call_observed_at_ms"],
            first_call_timestamp + 1
        );
        assert!(
            display["web.tool_observations"]["1"]["reuse-id"]["result_observed_at_ms"].is_null()
        );

        {
            let mut runtime = lock(&host.state.inner.runtime);
            runtime
                .sessions
                .get_mut(&draft.id)
                .unwrap()
                .live
                .as_mut()
                .unwrap()
                .status = "stopping".into();
        }
        host.state
            .record_stream_event(
                &draft.id,
                &draft.id,
                "turn-metadata",
                StreamEvent::TextDelta {
                    seq: 3,
                    round_index: 0,
                    block_index: 0,
                    text: "late text".into(),
                },
            )
            .unwrap();
        host.state
            .record_stream_event(
                &draft.id,
                &draft.id,
                "turn-metadata",
                StreamEvent::TurnEnd {
                    last_call_context: None,
                    seq: 4,
                    response: json!({}),
                    capped: true,
                    session_id: Some(draft.id.clone()),
                    turn_index: Some(0),
                },
            )
            .unwrap();
        let snapshot = host.state.snapshot(&draft.id).unwrap();
        let live = snapshot.active.unwrap();
        assert_eq!(live.status, "stopping");
        assert_eq!(live.text, "late text");
        assert_eq!(
            snapshot.session.display["web.turn_metadata"]["0"]["capped"],
            true
        );
    }

    #[tokio::test]
    async fn retry_submission_replays_durable_receipt_before_active_catalog_gate() {
        let (host, temp) = test_host();
        let draft = host
            .state
            .inner
            .catalog
            .create_draft(
                SessionInterface::Web,
                Some("retry identity".into()),
                Some(temp.path()),
            )
            .unwrap();
        let id = "sess-retry-288";
        let catalog_path = temp.path().join("catalog.json");
        let mut catalog: Value = serde_json::from_slice(&fs::read(&catalog_path).unwrap()).unwrap();
        let sessions = catalog["sessions"].as_object_mut().unwrap();
        let record = sessions.remove(&draft.id).unwrap();
        sessions.insert(id.to_string(), record);
        fs::write(&catalog_path, serde_json::to_vec(&catalog).unwrap()).unwrap();

        let content = vec![ContentBlock::Image {
            source: leg_ui_client::ImageSource::Attachment {
                id: "private-ref".into(),
                media_type: "image/png".into(),
                byte_len: 8,
                sha256: "11".repeat(32),
            },
        }];
        let trail = [
            json!({
                "schema": "baton.exchange/v1",
                "event": "session_start",
                "session_id": id,
                "ts_ms": 1
            }),
            json!({
                "schema": "baton.exchange/v1",
                "event": "request",
                "session_id": id,
                "turn_index": 0,
                "prompt": "retry me",
                "content": serde_json::to_value(&content).unwrap()
            }),
            json!({
                "schema": "baton.exchange/v1",
                "event": "response_error",
                "session_id": id,
                "turn_index": 0,
                "kind": "provider_error",
                "message": "failed"
            }),
        ]
        .into_iter()
        .map(|event| serde_json::to_string(&event).unwrap() + "\n")
        .collect::<String>();
        fs::write(
            host.state
                .inner
                .catalog
                .sessions_dir()
                .join(format!("{id}.jsonl")),
            trail,
        )
        .unwrap();

        let prompt_hash = turn_fingerprint("retry me", Some(&content));
        host.state
            .inner
            .durable
            .transact(|data| {
                let ledger = data.sessions.entry(id.to_string()).or_default();
                ledger.high_water = 1;
                ledger.receipts.push_back(Receipt {
                    request_id: 1,
                    prompt_sha256: prompt_hash.clone(),
                    prompt_only_sha256: None,
                    attachment_ids_sha256: None,
                    turn_id: "turn-retry".into(),
                    status: ReceiptStatus::Running,
                    session_id: Some(id.into()),
                    outcome: Some(json!({"status": "running"})),
                    recovery_evidence: None,
                });
                Ok(())
            })
            .unwrap();

        let lock_path = host
            .state
            .inner
            .catalog
            .sessions_dir()
            .join(format!(".leg-ui-session-{id}.lock"));
        let session_lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)
            .unwrap();
        session_lock.lock_exclusive().unwrap();

        let router = build_router(host.state.clone());
        let retry_body = || {
            json!({
                "request_id": 1,
                "prompt": "retry me",
                "retry_turn_index": 0
            })
            .to_string()
        };
        let (status, active_duplicate) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{id}/submit"),
                &retry_body(),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{active_duplicate}");
        assert_eq!(active_duplicate["duplicate"], true);
        assert_eq!(active_duplicate["turn_id"], "turn-retry");
        assert_eq!(active_duplicate["status"], "running");

        drop(session_lock);
        host.state
            .finish_receipt(
                id,
                1,
                ReceiptStatus::Succeeded,
                Some(id.into()),
                json!({"status": "succeeded"}),
            )
            .unwrap();
        let (status, completed_duplicate) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{id}/submit"),
                &retry_body(),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{completed_duplicate}");
        assert_eq!(completed_duplicate["duplicate"], true);
        assert_eq!(completed_duplicate["turn_id"], "turn-retry");
        assert_eq!(completed_duplicate["status"], "succeeded");

        let conflict_body = json!({
            "request_id": 1,
            "prompt": "changed retry",
            "retry_turn_index": 0
        })
        .to_string();
        let (status, conflict) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{id}/submit"),
                &conflict_body,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
        assert_eq!(conflict["error"], "submission_id_conflict");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fresh_retry_uses_private_prompt_after_public_redaction() {
        use std::process::Command;

        const CHILD_MARKER: &str = "LEG_WEB_RETRY_FIXTURE_CHILD";
        if std::env::var_os(CHILD_MARKER).is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::fresh_retry_uses_private_prompt_after_public_redaction",
                    "--nocapture",
                ])
                .env(CHILD_MARKER, "1")
                .env("LEG_WEB_RETRY_SECRET", "web-retry-secret-288")
                .status()
                .expect("start isolated redaction fixture test");
            assert!(
                status.success(),
                "isolated redaction fixture failed: {status}"
            );
            return;
        }
        let secret = std::env::var("LEG_WEB_RETRY_SECRET").expect("fixture secret is set");
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().join("workspace");
        let fixture_dir = workspace.join("fixture");
        fs::create_dir_all(&fixture_dir).unwrap();
        let log_path = fixture_dir.join("retry-input.json");
        let leg = fixture_dir.join("fake-leg");
        let source = fixture_dir.join("fake_leg.rs");
        let log_literal = format!("{:?}", log_path.to_string_lossy().to_string());
        let source_text = format!(
            r#"
use std::env;
use std::fs;
use std::io::Read;
use std::path::PathBuf;

fn main() {{
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args == ["--version"] {{
        println!("leg 0.14.0");
        return;
    }}
    if args == ["--help"] {{
        println!("usage: leg exchange --stream-json --session --new-session-id");
        return;
    }}
    if args.first().map(String::as_str) != Some("exchange") {{
        std::process::exit(2);
    }}
    let session_id = args
        .windows(2)
        .find(|pair| pair[0] == "--new-session-id" || pair[0] == "--session")
        .map(|pair| pair[1].clone())
        .expect("session argument");
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    fs::write(PathBuf::from({log_literal}), &input).unwrap();
    let start = format!(
        "{{{{\"schema\":\"leg.exchange.stream/v1\",\"event\":\"turn_start\",\"seq\":0,\"provider\":\"fixture\",\"model\":\"fixture\",\"session_id\":\"{{session_id}}\",\"turn_index\":1,\"request\":{{{{\"schema\":\"baton.message/v1\",\"message_id\":\"request-1\",\"conversation_id\":\"{{session_id}}\",\"kind\":\"request\",\"body\":\"[REDACTED]\"}}}}}}}}"
    );
    let end = format!(
        "{{{{\"schema\":\"leg.exchange.stream/v1\",\"event\":\"turn_end\",\"seq\":1,\"capped\":false,\"session_id\":\"{{session_id}}\",\"turn_index\":1,\"response\":{{{{\"schema\":\"baton.message/v1\",\"message_id\":\"response-1\",\"conversation_id\":\"{{session_id}}\",\"in_reply_to\":\"request-1\",\"kind\":\"response\",\"body\":\"ok\"}}}}}}}}"
    );
    println!("{{start}}");
    println!("{{end}}");
}}
"#
        );
        fs::write(&source, source_text).unwrap();
        let compiled = Command::new("rustc")
            .args(["--edition=2021"])
            .arg(&source)
            .arg("-o")
            .arg(&leg)
            .output()
            .unwrap();
        assert!(
            compiled.status.success(),
            "failed to compile retry fixture: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );

        let supervisor = std::env::current_exe()
            .unwrap()
            .parent()
            .and_then(Path::parent)
            .unwrap()
            .join("leg-ui-supervisor");
        assert!(supervisor.is_file(), "missing supervisor at {supervisor:?}");
        let host = test_host_with_driver(&temp, &leg, &supervisor);
        let router = build_router(host.state.clone());
        let draft = host
            .state
            .inner
            .catalog
            .create_draft(
                SessionInterface::Web,
                Some("redacted retry".into()),
                Some(&workspace),
            )
            .unwrap();
        let id = "sess-web-retry-secret";
        let catalog_path = temp.path().join("catalog.json");
        let mut catalog: Value = serde_json::from_slice(&fs::read(&catalog_path).unwrap()).unwrap();
        let sessions = catalog["sessions"].as_object_mut().unwrap();
        let record = sessions.remove(&draft.id).unwrap();
        sessions.insert(id.to_string(), record);
        fs::write(&catalog_path, serde_json::to_vec(&catalog).unwrap()).unwrap();

        let private_prompt = format!("retry with {secret}");
        let raw_content = json!([{
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": "image/png",
                "data": "iVBORw0KGgo="
            }
        }]);
        let trail = [
            json!({
                "schema": "baton.exchange/v1",
                "event": "session_start",
                "session_id": id,
                "ts_ms": 1
            }),
            json!({
                "schema": "baton.exchange/v1",
                "event": "request",
                "session_id": id,
                "turn_index": 0,
                "prompt": private_prompt,
                "content": raw_content
            }),
            json!({
                "schema": "baton.exchange/v1",
                "event": "response_error",
                "session_id": id,
                "turn_index": 0,
                "kind": "provider_error",
                "message": "failed"
            }),
        ]
        .into_iter()
        .map(|event| serde_json::to_string(&event).unwrap() + "\n")
        .collect::<String>();
        fs::write(
            host.state
                .inner
                .catalog
                .sessions_dir()
                .join(format!("{id}.jsonl")),
            trail,
        )
        .unwrap();

        let visible_prompt = "retry with [REDACTED]".to_string();
        let (status, accepted) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{id}/submit"),
                &json!({
                    "request_id": 1,
                    "prompt": visible_prompt,
                    "retry_turn_index": 0
                })
                .to_string(),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        assert_eq!(accepted["duplicate"], false);
        let snapshot = wait_for_receipt(&host, &router, id, 1).await;
        assert_eq!(snapshot["session"]["turns"][0]["prompt"], visible_prompt);
        let serialized = snapshot.to_string();
        assert!(!serialized.contains(&secret));

        let input = fs::read_to_string(log_path).unwrap();
        assert!(
            input.contains(&private_prompt),
            "private prompt was not sent"
        );
        assert!(input.contains("\"type\":\"attachment\""));
        assert!(!input.contains("iVBORw0KGgo="));
    }

    #[tokio::test]
    async fn malformed_json_unknown_ids_and_traversal_have_no_effect() {
        let (host, _temp) = test_host();
        let router = build_router(host.state.clone());
        let malformed = router
            .clone()
            .oneshot(api_json_request(
                &host,
                Method::POST,
                "/api/sessions",
                "MALFORMED_SENTINEL {",
                true,
            ))
            .await
            .unwrap();
        assert_api_error_json(
            malformed,
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "MALFORMED_SENTINEL",
        )
        .await;

        let unknown_field = router
            .clone()
            .oneshot(api_json_request(
                &host,
                Method::POST,
                "/api/sessions",
                r#"{"name":"safe","UNKNOWN_FIELD_SENTINEL":"private"}"#,
                true,
            ))
            .await
            .unwrap();
        assert_api_error_json(
            unknown_field,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
            "UNKNOWN_FIELD_SENTINEL",
        )
        .await;

        let bad_query = router
            .clone()
            .oneshot(api_request(
                &host,
                "/api/sessions/not-a-session/events?after=CURSOR_SENTINEL",
            ))
            .await
            .unwrap();
        assert_api_error_json(
            bad_query,
            StatusCode::BAD_REQUEST,
            "invalid_cursor",
            "CURSOR_SENTINEL",
        )
        .await;

        let missing_content_type = router
            .clone()
            .oneshot(api_json_request(
                &host,
                Method::POST,
                "/api/sessions",
                r#"{"name":"CONTENT_TYPE_SENTINEL"}"#,
                false,
            ))
            .await
            .unwrap();
        assert_api_error_json(
            missing_content_type,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "CONTENT_TYPE_SENTINEL",
        )
        .await;

        let unknown = router
            .clone()
            .oneshot(api_json_request(
                &host,
                Method::POST,
                "/api/sessions/unknown/submit",
                r#"{"request_id":1,"prompt":"start"}"#,
                true,
            ))
            .await
            .unwrap();
        assert_api_error_json(unknown, StatusCode::NOT_FOUND, "session_not_found", "start").await;
        let traversal = router
            .oneshot(api_request(&host, "/api/sessions/%2e%2e%2fetc%2fpasswd"))
            .await
            .unwrap();
        assert_api_error_json(
            traversal,
            StatusCode::NOT_FOUND,
            "session_not_found",
            "/etc/passwd",
        )
        .await;
        assert!(host.inner_sessions().is_empty());
    }

    #[tokio::test]
    async fn authenticated_multipart_upload_returns_only_opaque_metadata() {
        let (host, _temp) = test_host();
        let session = host
            .state
            .inner
            .catalog
            .create_draft(SessionInterface::Web, Some("attachment".into()), None)
            .unwrap();
        let router = build_router(host.state.clone());
        let response = router
            .clone()
            .oneshot(api_multipart_request(
                &host,
                &format!("/api/sessions/{}/attachments", session.id),
                "file",
                "image/png",
                b"\x89PNG\r\n\x1a\nfixture",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["media_type"], "image/png");
        assert_eq!(value["byte_len"], 15);
        assert_eq!(value["sha256"].as_str().unwrap().len(), 64);
        assert!(value.get("path").is_none());
        assert!(value.get("token").is_none());
        assert!(value["id"].as_str().unwrap().starts_with("upload-"));

        let mut delete_request = api_request(
            &host,
            &format!(
                "/api/sessions/{}/attachments/{}",
                session.id,
                value["id"].as_str().unwrap()
            ),
        );
        *delete_request.method_mut() = Method::DELETE;
        let delete = router.oneshot(delete_request).await.unwrap();
        assert_eq!(delete.status(), StatusCode::NO_CONTENT);
        host.state.shutdown();
    }

    #[tokio::test]
    async fn attachment_submit_rejections_are_bounded_and_do_not_start_turns() {
        let (host, _temp) = test_host();
        let first = host
            .state
            .inner
            .catalog
            .create_draft(SessionInterface::Web, Some("first".into()), None)
            .unwrap();
        let second = host
            .state
            .inner
            .catalog
            .create_draft(SessionInterface::Web, Some("second".into()), None)
            .unwrap();
        let router = build_router(host.state.clone());
        let image = b"\x89PNG\r\n\x1a\nfixture";

        let (status, body) = round_trip_json(
            &router,
            api_multipart_request(
                &host,
                &format!("/api/sessions/{}/attachments", first.id),
                "file",
                "image/png",
                b"not an image",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "attachment_invalid");

        let mut unauthorized = api_multipart_request(
            &host,
            &format!("/api/sessions/{}/attachments", first.id),
            "file",
            "image/png",
            image,
        );
        unauthorized.headers_mut().remove(AUTHORIZATION);
        let (status, body) = round_trip_json(&router, unauthorized).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "unauthorized");

        let mut hostile_origin = api_multipart_request(
            &host,
            &format!("/api/sessions/{}/attachments", first.id),
            "file",
            "image/png",
            image,
        );
        hostile_origin
            .headers_mut()
            .insert(ORIGIN, HeaderValue::from_static("https://attacker.invalid"));
        let (status, body) = round_trip_json(&router, hostile_origin).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "invalid_origin");

        let (status, body) = round_trip_json(
            &router,
            api_multipart_request(
                &host,
                &format!("/api/sessions/{}/attachments", first.id),
                "other",
                "image/png",
                image,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "attachment_invalid");

        let (status, body) = round_trip_json(
            &router,
            api_multipart_request(
                &host,
                &format!("/api/sessions/{}/attachments", first.id),
                "file",
                "image/jpeg",
                image,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "attachment_mime_invalid");

        let (status, uploaded) = round_trip_json(
            &router,
            api_multipart_request(
                &host,
                &format!("/api/sessions/{}/attachments", first.id),
                "file",
                "image/png",
                image,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{uploaded}");
        let reference: AttachmentRef = serde_json::from_value(uploaded).unwrap();

        let rejected_reference = host
            .state
            .inner
            .attachments
            .stage(&first.id, "image/png", image)
            .unwrap();
        let rejected_path = host
            .state
            .inner
            .catalog
            .sessions_dir()
            .join("attachments")
            .join(&first.id)
            .join(&rejected_reference.id);
        assert!(rejected_path.is_file());
        let (status, body) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{}/submit", first.id),
                &json!({
                    "request_id": 1,
                    "prompt": "   ",
                    "attachments": [rejected_reference.id]
                })
                .to_string(),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "prompt_is_blank");
        assert!(!rejected_path.exists(), "rejected send left staged bytes");

        let (status, body) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{}/submit", second.id),
                &json!({"request_id": 1, "prompt": "cross session", "attachments": [reference.id]})
                    .to_string(),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "attachment_missing");

        let (status, body) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{}/submit", first.id),
                &json!({"request_id": 1, "prompt": "unknown", "attachments": ["upload-unknown"]})
                    .to_string(),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "attachment_missing");

        let (status, body) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{}/submit", first.id),
                &json!({"request_id": 1, "prompt": "escaped", "attachments": ["../escape"]})
                    .to_string(),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "attachment_invalid");

        let expired_reference = host
            .state
            .inner
            .attachments
            .stage(&first.id, "image/png", image)
            .unwrap();
        host.state
            .inner
            .attachments
            .expire_for_test(&first.id, &expired_reference.id)
            .unwrap();
        let (status, body) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{}/submit", first.id),
                &json!({
                    "request_id": 1,
                    "prompt": "expired",
                    "attachments": [expired_reference.id]
                })
                .to_string(),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::GONE, "{body}");
        assert_eq!(body["error"], "attachment_expired");

        let aggregate_bytes = {
            let mut bytes = vec![0; 6_500_000];
            bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
            bytes
        };
        let aggregate_ids = (0..4)
            .map(|_| {
                host.state
                    .inner
                    .attachments
                    .stage(&first.id, "image/png", &aggregate_bytes)
                    .unwrap()
                    .id
            })
            .collect::<Vec<_>>();
        let (status, body) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{}/submit", first.id),
                &json!({
                    "request_id": 1,
                    "prompt": "aggregate overflow",
                    "attachments": aggregate_ids
                })
                .to_string(),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
        assert_eq!(body["error"], "attachment_too_large");

        let mut oversized_image = vec![0u8; attachments::MAX_RAW_IMAGE_BYTES + 1];
        oversized_image[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        let (status, body) = round_trip_json(
            &router,
            api_multipart_request(
                &host,
                &format!("/api/sessions/{}/attachments", first.id),
                "file",
                "image/png",
                &oversized_image,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
        assert_eq!(body["error"], "attachment_too_large");

        let boundary = "leg-web-test-boundary";
        let mut oversized_body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"too-large.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .into_bytes();
        oversized_body.extend(std::iter::repeat_n(
            b'x',
            attachments::MAX_UPLOAD_BODY_BYTES + 1,
        ));
        oversized_body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let oversized = HttpRequest::builder()
            .method(Method::POST)
            .uri(format!("/api/sessions/{}/attachments", first.id))
            .header(HOST, "127.0.0.1:43127")
            .header(ORIGIN, "http://127.0.0.1:43127")
            .header(AUTHORIZATION, format!("Bearer {}", host.state.inner.token))
            .header(
                CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(oversized_body))
            .unwrap();
        let (status, body) = round_trip_json(&router, oversized).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "attachment_invalid");

        host.state
            .inner
            .durable
            .read(|data| assert!(data.sessions.is_empty()));
        assert!(lock(&host.state.inner.runtime).sessions.is_empty());
        host.state.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejected_attachment_submit_does_not_invoke_native_provider() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().unwrap();
        let leg = temp.path().join("leg-marker");
        let provider_calls = temp.path().join("provider-calls");
        fs::write(
            &leg,
            format!(
                "#!/bin/sh\nprintf called > {}\nexit 1\n",
                provider_calls.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&leg, fs::Permissions::from_mode(0o700)).unwrap();
        let supervisor = std::env::current_exe()
            .unwrap()
            .parent()
            .and_then(Path::parent)
            .unwrap()
            .join("leg-ui-supervisor");
        assert!(supervisor.is_file(), "missing supervisor at {supervisor:?}");
        let host = test_host_with_driver(&temp, &leg, &supervisor);
        let session = host
            .state
            .inner
            .catalog
            .create_draft(SessionInterface::Web, Some("reject".into()), None)
            .unwrap();
        let reference = host
            .state
            .inner
            .attachments
            .stage(&session.id, "image/png", b"\x89PNG\r\n\x1a\nfixture")
            .unwrap();
        let path = host
            .state
            .inner
            .catalog
            .sessions_dir()
            .join("attachments")
            .join(&session.id)
            .join(&reference.id);
        let router = build_router(host.state.clone());
        let (status, body) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{}/submit", session.id),
                &json!({
                    "request_id": 1,
                    "prompt": "",
                    "attachments": [reference.id]
                })
                .to_string(),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "prompt_is_blank");
        assert!(!path.exists());
        assert!(
            !provider_calls.exists(),
            "a rejected upload triggered a native/provider process"
        );
        host.state.shutdown();
    }

    #[tokio::test]
    async fn terminal_attachment_cleanup_allows_image_receipt_replay() {
        let (host, _temp) = test_host();
        let session = host
            .state
            .inner
            .catalog
            .create_draft(SessionInterface::Web, Some("replay".into()), None)
            .unwrap();
        let bytes = b"\x89PNG\r\n\x1a\nfixture";
        let reference = host
            .state
            .inner
            .attachments
            .stage(&session.id, "image/png", bytes)
            .unwrap();
        let content = vec![ContentBlock::image(reference.clone())];
        let prompt = "replay image";
        let fingerprint = turn_fingerprint(prompt, Some(&content));
        host.state
            .inner
            .durable
            .transact(|data| {
                let ledger = data.sessions.entry(session.id.clone()).or_default();
                ledger.high_water = 1;
                ledger.receipts.push_back(Receipt {
                    request_id: 1,
                    prompt_sha256: fingerprint.clone(),
                    prompt_only_sha256: Some(prompt_only_fingerprint(prompt)),
                    attachment_ids_sha256: Some(attachment_ids_fingerprint(std::slice::from_ref(
                        &reference.id,
                    ))),
                    turn_id: "turn-replay-image".into(),
                    status: ReceiptStatus::Succeeded,
                    session_id: Some(session.id.clone()),
                    outcome: Some(json!({"status": "succeeded"})),
                    recovery_evidence: None,
                });
                Ok(())
            })
            .unwrap();
        host.state
            .inner
            .attachments
            .remove_content(&session.id, Some(&content));

        let router = build_router(host.state.clone());
        let (status, replay) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{}/submit", session.id),
                &json!({"request_id": 1, "prompt": prompt, "attachments": [reference.id]})
                    .to_string(),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay["duplicate"], true);
        assert_eq!(replay["turn_id"], "turn-replay-image");
        assert_eq!(replay["status"], "succeeded");

        let fresh_reference = host
            .state
            .inner
            .attachments
            .stage(&session.id, "image/png", bytes)
            .unwrap();
        let fresh_path = host
            .state
            .inner
            .catalog
            .sessions_dir()
            .join("attachments")
            .join(&session.id)
            .join(&fresh_reference.id);
        let (status, fresh_replay) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{}/submit", session.id),
                &json!({
                    "request_id": 1,
                    "prompt": prompt,
                    "attachments": [fresh_reference.id]
                })
                .to_string(),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{fresh_replay}");
        assert_eq!(fresh_replay["duplicate"], true);
        assert_eq!(fresh_replay["turn_id"], "turn-replay-image");
        assert!(
            !fresh_path.exists(),
            "duplicate replay left fresh staged bytes"
        );

        let changed_reference = host
            .state
            .inner
            .attachments
            .stage(&session.id, "image/png", b"\x89PNG\r\n\x1a\nchanged")
            .unwrap();
        let changed_path = host
            .state
            .inner
            .catalog
            .sessions_dir()
            .join("attachments")
            .join(&session.id)
            .join(&changed_reference.id);
        let (status, changed_replay) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{}/submit", session.id),
                &json!({
                    "request_id": 1,
                    "prompt": prompt,
                    "attachments": [changed_reference.id]
                })
                .to_string(),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{changed_replay}");
        assert_eq!(changed_replay["error"], "submission_id_conflict");
        assert!(
            !changed_path.exists(),
            "conflicting replay left staged bytes"
        );
        host.state.shutdown();
    }

    #[test]
    fn terminal_submission_cleanup_removes_staged_content() {
        let (host, _temp) = test_host();
        let session = host
            .state
            .inner
            .catalog
            .create_draft(SessionInterface::Web, Some("cleanup".into()), None)
            .unwrap();
        let reference = host
            .state
            .inner
            .attachments
            .stage(&session.id, "image/png", b"\x89PNG\r\n\x1a\nfixture")
            .unwrap();
        let content = vec![ContentBlock::image(reference.clone())];
        let path = host
            .state
            .inner
            .catalog
            .sessions_dir()
            .join("attachments")
            .join(&session.id)
            .join(&reference.id);
        assert!(path.is_file());
        let submission = NewSubmission {
            requested_id: session.id.clone(),
            ledger_id: session.id.clone(),
            bound_session_id: None,
            request_id: 1,
            turn_id: "turn-cleanup".into(),
            prompt: "cleanup".into(),
            content: Some(content),
            attachment_ids: vec![reference.id.clone()],
            attachment_namespace: session.id.clone(),
            retry_turn_index: None,
            stop: PendingStop::new(),
        };
        host.state.finish_submission(
            &submission,
            &session.id,
            ReceiptStatus::Stopped,
            json!({"status": "stopped"}),
        );
        assert!(!path.exists());
        host.state.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn accepted_image_replay_preserves_the_active_attachment_and_native_call() {
        use std::process::Command;

        let temp = TempDir::new().unwrap();
        let workspace = temp.path().join("workspace");
        let fixture_dir = workspace.join("fixture");
        fs::create_dir_all(&fixture_dir).unwrap();
        let log_path = fixture_dir.join("image-input.log");
        let release_path = fixture_dir.join("release");
        let started_path = fixture_dir.join("started.id");
        let leg = fixture_dir.join("fake-leg");
        let source = fixture_dir.join("fake_leg.rs");
        let log_literal = format!("{:?}", log_path.to_string_lossy().to_string());
        let release_literal = format!("{:?}", release_path.to_string_lossy().to_string());
        let started_literal = format!("{:?}", started_path.to_string_lossy().to_string());
        fs::write(
            &source,
            format!(
                r#"
use std::env;
use std::fs::{{self, OpenOptions}};
use std::io::{{Read, Write}};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

fn main() {{
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args == ["--version"] {{
        println!("leg 0.14.0");
        return;
    }}
    if args == ["--help"] {{
        println!("usage: leg exchange --stream-json --new-session-id <id>");
        return;
    }}
    if args.first().map(String::as_str) != Some("exchange") {{
        std::process::exit(2);
    }}
    let session_id = args
        .windows(2)
        .find(|pair| pair[0] == "--new-session-id" || pair[0] == "--session")
        .map(|pair| pair[1].clone())
        .expect("session argument");
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(PathBuf::from({log_literal}))
        .unwrap();
    log.write_all(input.as_bytes()).unwrap();
    log.write_all(b"\n---CALL---\n").unwrap();
    fs::write(PathBuf::from({started_literal}), &session_id).unwrap();
    let session_dir = PathBuf::from(env::var_os("LEG_SESSION_DIR").unwrap());
    fs::create_dir_all(&session_dir).unwrap();
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(session_dir.join(format!("{{session_id}}.jsonl")))
        .unwrap();
    while !PathBuf::from({release_literal}).exists() {{
        thread::sleep(Duration::from_millis(10));
    }}
    let start = format!(
        "{{{{\"schema\":\"leg.exchange.stream/v1\",\"event\":\"turn_start\",\"seq\":0,\"provider\":\"fixture\",\"model\":\"fixture\",\"session_id\":\"{{session_id}}\",\"turn_index\":0,\"request\":{{{{\"schema\":\"baton.message/v1\",\"message_id\":\"request-1\",\"conversation_id\":\"{{session_id}}\",\"kind\":\"request\",\"body\":\"[REDACTED]\"}}}}}}}}"
    );
    let end = format!(
        "{{{{\"schema\":\"leg.exchange.stream/v1\",\"event\":\"turn_end\",\"seq\":1,\"capped\":false,\"session_id\":\"{{session_id}}\",\"turn_index\":0,\"response\":{{{{\"schema\":\"baton.message/v1\",\"message_id\":\"response-1\",\"conversation_id\":\"{{session_id}}\",\"in_reply_to\":\"request-1\",\"kind\":\"response\",\"body\":\"ok\"}}}}}}}}"
    );
    println!("{{start}}");
    println!("{{end}}");
}}
"#
            ),
        )
        .unwrap();
        let compiled = Command::new("rustc")
            .args(["--edition=2021"])
            .arg(&source)
            .arg("-o")
            .arg(&leg)
            .output()
            .unwrap();
        assert!(
            compiled.status.success(),
            "failed to compile image replay fixture: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let supervisor = std::env::current_exe()
            .unwrap()
            .parent()
            .and_then(Path::parent)
            .unwrap()
            .join("leg-ui-supervisor");
        assert!(supervisor.is_file(), "missing supervisor at {supervisor:?}");

        let host = test_host_with_driver(&temp, &leg, &supervisor);
        let router = build_router(host.state.clone());
        let draft = host
            .state
            .inner
            .catalog
            .create_draft(
                SessionInterface::Web,
                Some("image replay".into()),
                Some(&workspace),
            )
            .unwrap();
        let reference = host
            .state
            .inner
            .attachments
            .stage(&draft.id, "image/png", b"\x89PNG\r\n\x1a\nfixture")
            .unwrap();
        let attachment_id = reference.id.clone();
        let first_request = json!({
            "request_id": 1,
            "prompt": "HOLD-IMAGE",
            "attachments": [attachment_id.clone()]
        })
        .to_string();
        let (status, accepted) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{}/submit", draft.id),
                &first_request,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let bound_id = wait_for_fixture_id(&fixture_dir, "started").await;
        let attachment_path = host
            .state
            .inner
            .catalog
            .sessions_dir()
            .join("attachments")
            .join(&bound_id)
            .join(&attachment_id);
        assert!(attachment_path.is_file());

        let (status, duplicate) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{}/submit", draft.id),
                &first_request,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{duplicate}");
        assert_eq!(duplicate["duplicate"], true);
        assert!(matches!(
            duplicate["status"].as_str(),
            Some("accepted" | "running")
        ));

        let replacement = host
            .state
            .inner
            .attachments
            .stage(&bound_id, "image/png", b"\x89PNG\r\n\x1a\nchanged")
            .unwrap();
        let replacement_path = host
            .state
            .inner
            .catalog
            .sessions_dir()
            .join("attachments")
            .join(&bound_id)
            .join(&replacement.id);
        let changed_image = json!({
            "request_id": 1,
            "prompt": "HOLD-IMAGE",
            "attachments": [replacement.id.clone()]
        })
        .to_string();
        let (status, changed_image_body) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{}/submit", draft.id),
                &changed_image,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{changed_image_body}");
        assert_eq!(changed_image_body["error"], "submission_id_conflict");
        assert!(
            !replacement_path.exists(),
            "conflict cleanup kept a spare image"
        );
        assert!(attachment_path.is_file());

        let conflict = json!({
            "request_id": 1,
            "prompt": "changed while running",
            "attachments": [attachment_id.clone()]
        })
        .to_string();
        let (status, conflict_body) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{}/submit", draft.id),
                &conflict,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{conflict_body}");
        assert_eq!(conflict_body["error"], "submission_id_conflict");
        assert!(
            attachment_path.is_file(),
            "replay cleanup removed active image"
        );

        let input = fs::read_to_string(&log_path).unwrap();
        assert_eq!(input.matches("---CALL---").count(), 1, "{input}");
        assert!(input.contains("\"type\":\"image\""), "{input}");
        assert!(input.contains("\"media_type\":\"image/png\""), "{input}");

        fs::write(&release_path, "release").unwrap();
        let terminal = wait_for_receipt(&host, &router, &bound_id, 1).await;
        assert_eq!(terminal["last_submission"]["status"], "succeeded");
        assert!(!attachment_path.exists(), "terminal run left staged image");
        assert_eq!(
            fs::read_to_string(&log_path)
                .unwrap()
                .matches("---CALL---")
                .count(),
            1
        );
        host.state.shutdown();
    }

    /// Compiles a native fixture whose next run follows `fixture/mode`.
    #[cfg(unix)]
    fn startup_fixture(temp: &TempDir) -> (Host, Router, PathBuf, PathBuf) {
        let workspace = temp.path().join("workspace");
        let fixture_dir = workspace.join("fixture");
        fs::create_dir_all(&fixture_dir).unwrap();
        let source = fixture_dir.join("fake_leg.rs");
        let leg = fixture_dir.join("fake-leg");
        fs::write(
            &source,
            r#"
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

unsafe extern "C" {
    fn signal(signal: i32, handler: extern "C" fn(i32)) -> extern "C" fn(i32);
    fn _exit(status: i32) -> !;
}

extern "C" fn exit_on_interrupt(signal: i32) {
    unsafe { _exit(128 + signal) }
}

fn fail() -> ! {
    eprintln!("warning: fixture warning");
    eprintln!("error: fixture setting is missing");
    std::process::exit(1);
}

fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args == ["--version"] {
        println!("leg 0.14.0");
        return;
    }
    if args == ["--help"] {
        println!("usage: leg exchange --stream-json --new-session-id <id>");
        return;
    }
    let mut session_id = args
        .windows(2)
        .find(|pair| pair[0] == "--new-session-id" || pair[0] == "--session")
        .map(|pair| pair[1].clone())
        .expect("session argument");
    let fixture = env::current_dir().unwrap().join("fixture");
    let mode = fs::read_to_string(fixture.join("mode")).unwrap();
    if mode == "exit-before-read" {
        fail();
    }
    let mut input = String::new();
    io::stdin().read_to_string(&mut input).unwrap();
    if mode == "exit-after-ready" {
        // Outlasts the supervisor's startup grace, so the start call succeeds.
        thread::sleep(Duration::from_secs(1));
        fail();
    }
    // A test runner started in the background passes on an ignored SIGINT.
    unsafe { signal(2, exit_on_interrupt); }
    fs::write(fixture.join("input.log"), &input).unwrap();
    fs::write(fixture.join("started.id"), &session_id).unwrap();
    if mode == "hold" {
        thread::sleep(Duration::from_secs(30));
        return;
    }
    let session_dir = PathBuf::from(env::var_os("LEG_SESSION_DIR").unwrap());
    fs::create_dir_all(&session_dir).unwrap();
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(session_dir.join(format!("{session_id}.jsonl")))
        .unwrap();
    if mode == "wrong-session" {
        session_id = "sess-1-1".into();
    }
    println!("{{\"schema\":\"leg.exchange.stream/v1\",\"event\":\"turn_start\",\"seq\":0,\"provider\":\"fixture\",\"model\":\"fixture\",\"session_id\":\"{session_id}\",\"turn_index\":0,\"request\":{{\"schema\":\"baton.message/v1\",\"message_id\":\"request-1\",\"conversation_id\":\"conversation-1\",\"kind\":\"request\",\"body\":\"prompt\"}}}}");
    io::stdout().flush().unwrap();
    if mode == "exit-after-start" {
        fail();
    }
    println!("{{\"schema\":\"leg.exchange.stream/v1\",\"event\":\"turn_end\",\"seq\":1,\"capped\":false,\"session_id\":\"{session_id}\",\"turn_index\":0,\"response\":{{\"schema\":\"baton.message/v1\",\"message_id\":\"response-1\",\"conversation_id\":\"conversation-1\",\"in_reply_to\":\"request-1\",\"kind\":\"response\",\"body\":\"ok\"}}}}");
}
"#,
        )
        .unwrap();
        let compiled = std::process::Command::new("rustc")
            .args(["--edition=2021"])
            .arg(&source)
            .arg("-o")
            .arg(&leg)
            .output()
            .unwrap();
        assert!(
            compiled.status.success(),
            "failed to compile startup fixture: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let supervisor = std::env::current_exe()
            .unwrap()
            .parent()
            .and_then(Path::parent)
            .unwrap()
            .join("leg-ui-supervisor");
        assert!(supervisor.is_file(), "missing supervisor at {supervisor:?}");
        let host = test_host_with_driver(temp, &leg, &supervisor);
        let router = build_router(host.state.clone());
        (host, router, workspace, fixture_dir)
    }

    #[cfg(unix)]
    fn web_draft(host: &Host, workspace: &Path) -> String {
        host.state
            .inner
            .catalog
            .create_draft(SessionInterface::Web, None, Some(workspace))
            .unwrap()
            .id
    }

    #[cfg(unix)]
    fn stage_png(host: &Host, namespace: &str) -> String {
        host.state
            .inner
            .attachments
            .stage(namespace, "image/png", b"\x89PNG\r\n\x1a\nfixture")
            .unwrap()
            .id
    }

    #[cfg(unix)]
    fn staged_path(host: &Host, namespace: &str, id: &str) -> PathBuf {
        host.state
            .inner
            .catalog
            .sessions_dir()
            .join("attachments")
            .join(namespace)
            .join(id)
    }

    #[cfg(unix)]
    async fn submit_turn(
        host: &Host,
        router: &Router,
        session_id: &str,
        request_id: u64,
        prompt: &str,
        attachments: &[&str],
    ) -> (StatusCode, Value) {
        let body = json!({
            "request_id": request_id,
            "prompt": prompt,
            "attachments": attachments,
        })
        .to_string();
        round_trip_json(
            router,
            api_json_request(
                host,
                Method::POST,
                &format!("/api/sessions/{session_id}/submit"),
                &body,
                true,
            ),
        )
        .await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_failure_reports_its_reason_and_keeps_images_for_a_resend() {
        let temp = TempDir::new().unwrap();
        let (host, router, workspace, fixture_dir) = startup_fixture(&temp);
        let mode = fixture_dir.join("mode");
        // An envelope larger than the pipe makes the start call itself fail. The
        // other leg fails only after the start call succeeded.
        let long_prompt = "p".repeat(50_000);
        let cases = [
            ("exit-before-read", long_prompt.as_str()),
            ("exit-after-ready", "short prompt"),
        ];
        for (failure, prompt) in cases {
            for existing in [false, true] {
                let case = format!("{failure}, existing={existing}");
                let draft = web_draft(&host, &workspace);
                let mut session = draft.clone();
                let mut request_id = 0;
                if existing {
                    fs::write(&mode, "succeed").unwrap();
                    request_id += 1;
                    submit_turn(&host, &router, &draft, request_id, "earlier", &[]).await;
                    let earlier = wait_for_receipt(&host, &router, &draft, request_id).await;
                    assert_eq!(earlier["last_submission"]["status"], "succeeded", "{case}");
                    session = earlier["last_submission"]["session_id"]
                        .as_str()
                        .unwrap()
                        .to_string();
                    assert_ne!(session, draft);
                }

                let image = stage_png(&host, &session);
                let staged = staged_path(&host, &session, &image);
                fs::write(&mode, failure).unwrap();
                request_id += 1;
                let (status, accepted) =
                    submit_turn(&host, &router, &session, request_id, prompt, &[&image]).await;
                assert_eq!(status, StatusCode::ACCEPTED, "{case}: {accepted}");
                let failed = wait_for_receipt(&host, &router, &session, request_id).await;
                let last = &failed["last_submission"];
                assert_eq!(last["status"], "incomplete", "{case}: {last}");
                assert_eq!(
                    last["outcome"]["reason"], "startup_failed",
                    "{case}: {last}"
                );
                assert!(
                    last["outcome"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("error: fixture setting is missing; "),
                    "{case}: {last}"
                );
                assert!(staged.is_file(), "{case}: image was removed");

                let (status, replay) =
                    submit_turn(&host, &router, &session, request_id, prompt, &[&image]).await;
                assert_eq!(status, StatusCode::OK, "{case}: {replay}");
                assert_eq!(replay["duplicate"], true, "{case}");
                assert!(staged.is_file(), "{case}: replay removed the image");

                fs::write(&mode, "succeed").unwrap();
                request_id += 1;
                let (status, resent) =
                    submit_turn(&host, &router, &session, request_id, prompt, &[&image]).await;
                assert_eq!(status, StatusCode::ACCEPTED, "{case}: {resent}");
                let sent = wait_for_receipt(&host, &router, &session, request_id).await;
                assert_eq!(sent["last_submission"]["status"], "succeeded", "{case}");
                let input = fs::read_to_string(fixture_dir.join("input.log")).unwrap();
                assert!(input.contains(&image), "{case}: image was not delivered");
                assert!(!staged.exists(), "{case}: completed turn left its image");
            }
        }
        host.state.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopped_started_and_misbound_turns_are_not_startup_failures() {
        let temp = TempDir::new().unwrap();
        let (host, router, workspace, fixture_dir) = startup_fixture(&temp);
        for mode in ["hold", "exit-after-start", "wrong-session"] {
            let _ = fs::remove_file(fixture_dir.join("started.id"));
            fs::write(fixture_dir.join("mode"), mode).unwrap();
            let draft = web_draft(&host, &workspace);
            let image = stage_png(&host, &draft);
            let (status, accepted) =
                submit_turn(&host, &router, &draft, 1, "prompt", &[&image]).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{mode}: {accepted}");
            let native = wait_for_fixture_id(&fixture_dir, "started").await;
            if mode == "hold" {
                let mut stop = api_request(&host, &format!("/api/sessions/{draft}/stop"));
                *stop.method_mut() = Method::POST;
                let (status, stopped) = round_trip_json(&router, stop).await;
                assert_eq!(status, StatusCode::OK, "{stopped}");
            }
            let ended = wait_for_receipt(&host, &router, &draft, 1).await;
            let last = &ended["last_submission"];
            let expected = if mode == "hold" {
                "stopped"
            } else {
                "incomplete"
            };
            assert_eq!(last["status"], expected, "{mode}: {last}");
            assert_ne!(
                last["outcome"]["reason"], "startup_failed",
                "{mode}: {last}"
            );
            for namespace in [&draft, &native] {
                assert!(
                    !staged_path(&host, namespace, &image).exists(),
                    "{mode}: ended turn left its image"
                );
            }
        }
        host.state.shutdown();
    }

    #[test]
    fn host_restart_removes_orphaned_staged_attachments() {
        let (host, temp) = test_host();
        let reference = host
            .state
            .inner
            .attachments
            .stage("orphan-session", "image/png", b"\x89PNG\r\n\x1a\nfixture")
            .unwrap();
        let path = temp
            .path()
            .join("sessions")
            .join("attachments")
            .join("orphan-session")
            .join(&reference.id);
        assert!(path.is_file());
        host.state.shutdown();
        drop(host);

        let recovered = Host::open(HostConfig {
            catalog: SessionCatalogConfig {
                state_dir: Some(temp.path().to_path_buf()),
                ..SessionCatalogConfig::default()
            },
            ..HostConfig::default()
        })
        .unwrap();
        assert!(!path.exists(), "restart left an orphaned staged image");
        recovered.state.shutdown();
    }

    #[test]
    fn authorization_check_uses_fixed_work_and_token_is_256_bits() {
        let (host, _temp) = test_host();
        assert_eq!(host.state.inner.token.len(), 64);
        assert!(!authorization_matches(
            Some(&HeaderValue::from_static("Bearer short")),
            &host.state.inner.token
        ));
        let valid = HeaderValue::from_str(&format!("Bearer {}", host.state.inner.token)).unwrap();
        assert!(authorization_matches(Some(&valid), &host.state.inner.token));
        assert!(!authorization_matches(
            Some(&HeaderValue::from_static(
                "Bearer 0000000000000000000000000000000000000000000000000000000000000000"
            )),
            &host.state.inner.token
        ));
    }

    #[test]
    fn durable_receipt_summary_does_not_copy_provider_response_content() {
        let (status, receipt) = outcome_summary(&TurnOutcome::Succeeded {
            response: json!({"credential_echo": "provider-secret", "content": "answer"}),
            capped: false,
        });
        assert_eq!(status, ReceiptStatus::Succeeded);
        assert_eq!(receipt, json!({"status": "succeeded", "capped": false}));
        assert!(!receipt.to_string().contains("provider-secret"));
    }

    #[test]
    fn receipt_high_water_survives_bounded_eviction() {
        let receipt = |request_id, prompt_sha256: &str| Receipt {
            request_id,
            prompt_sha256: prompt_sha256.into(),
            prompt_only_sha256: None,
            attachment_ids_sha256: None,
            turn_id: format!("turn-{request_id}"),
            status: ReceiptStatus::Succeeded,
            session_id: Some("session-a".into()),
            outcome: None,
            recovery_evidence: None,
        };
        let mut ledger = SessionLedger {
            high_water: 4,
            cursor: 0,
            receipts: VecDeque::from([receipt(3, "hash-three"), receipt(4, "hash-four")]),
        };
        assert!(matches!(
            submission_decision(Some(&ledger), 3, "hash-three"),
            Ok(SubmissionDecision::Replay(_))
        ));
        assert_eq!(
            submission_decision(Some(&ledger), 3, "different"),
            Err(SubmissionReject::Conflict)
        );
        assert_eq!(
            submission_decision(Some(&ledger), 1, "hash-one"),
            Err(SubmissionReject::Stale)
        );
        assert_eq!(
            submission_decision(Some(&ledger), 6, "hash-six"),
            Err(SubmissionReject::Unexpected)
        );
        assert_eq!(
            submission_decision(Some(&ledger), 5, "hash-five"),
            Ok(SubmissionDecision::New)
        );
        ledger.high_water = u64::MAX;
        assert_eq!(
            submission_decision(Some(&ledger), 1, "hash-one"),
            Err(SubmissionReject::Exhausted)
        );
    }

    #[test]
    fn reusing_a_request_id_with_a_changed_image_conflicts() {
        let first_content = [ContentBlock::image(AttachmentRef::new(
            "upload-first",
            "image/png",
            13,
            "0".repeat(64),
        ))];
        let changed_content = [ContentBlock::image(AttachmentRef::new(
            "upload-second",
            "image/png",
            13,
            "1".repeat(64),
        ))];
        let first_hash = turn_fingerprint("describe", Some(&first_content));
        let changed_hash = turn_fingerprint("describe", Some(&changed_content));
        assert_ne!(first_hash, changed_hash);

        let ledger = SessionLedger {
            high_water: 1,
            cursor: 0,
            receipts: VecDeque::from([Receipt {
                request_id: 1,
                prompt_sha256: first_hash.clone(),
                prompt_only_sha256: None,
                attachment_ids_sha256: None,
                turn_id: "turn-1".into(),
                status: ReceiptStatus::Succeeded,
                session_id: Some("sess-1".into()),
                outcome: None,
                recovery_evidence: None,
            }]),
        };
        assert!(matches!(
            submission_decision(Some(&ledger), 1, &first_hash),
            Ok(SubmissionDecision::Replay(_))
        ));
        assert_eq!(
            submission_decision(Some(&ledger), 1, &changed_hash),
            Err(SubmissionReject::Conflict)
        );
    }

    #[test]
    fn failed_start_keeps_the_durable_request_id_spent() {
        let (host, _temp) = test_host();
        let receipt = |request_id, status| Receipt {
            request_id,
            prompt_sha256: format!("hash-{request_id}"),
            prompt_only_sha256: None,
            attachment_ids_sha256: None,
            turn_id: format!("turn-{request_id}"),
            status,
            session_id: Some("session-a".into()),
            outcome: None,
            recovery_evidence: None,
        };
        host.state
            .inner
            .durable
            .transact(|data| {
                let ledger = data.sessions.entry("session-a".into()).or_default();
                ledger.high_water = 2;
                ledger
                    .receipts
                    .push_back(receipt(1, ReceiptStatus::Succeeded));
                ledger
                    .receipts
                    .push_back(receipt(2, ReceiptStatus::Running));
                Ok(())
            })
            .unwrap();

        host.state
            .finish_receipt(
                "session-a",
                2,
                ReceiptStatus::Incomplete,
                Some("session-a".into()),
                json!({"status": "incomplete"}),
            )
            .unwrap();

        host.state.inner.durable.read(|data| {
            let ledger = data.sessions.get("session-a").unwrap();
            assert_eq!(ledger.high_water, 2);
            assert_eq!(ledger.receipts.len(), 2);
            assert_eq!(ledger.receipts[1].request_id, 2);
            assert_eq!(ledger.receipts[1].status, ReceiptStatus::Incomplete);
        });
    }

    #[test]
    fn expired_cursor_resets_to_snapshot_and_valid_cursor_catches_up_once() {
        let (host, _temp) = test_host_with_limits(2, 4);
        let draft = host
            .state
            .inner
            .catalog
            .create_draft(SessionInterface::Web, Some("test".into()), None)
            .unwrap();
        let id = draft.id;
        host.state.ensure_runtime(&id);
        for n in 1..=3 {
            host.state
                .append_event(&id, &id, "turn-test", "stream", json!({"n": n}))
                .unwrap();
        }
        let (events, reset) = host.state.catch_up(&id, &id, 1).unwrap();
        assert!(reset.is_none());
        assert_eq!(
            events.iter().map(|event| event.cursor).collect::<Vec<_>>(),
            [2, 3]
        );
        let (events, reset) = host.state.catch_up(&id, &id, 3).unwrap();
        assert!(events.is_empty());
        assert!(reset.is_none());
        let (events, reset) = host.state.catch_up(&id, &id, 0).unwrap();
        assert!(events.is_empty());
        let snapshot = reset.unwrap();
        assert_eq!(snapshot["cursor"], 3);
        assert_eq!(snapshot["turn_id"], "turn-test");
        assert_eq!(
            host.state.catch_up(&id, &id, 4).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn restart_marks_every_unfinished_receipt_incomplete_without_replaying() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join(STORE_NAME);
        let receipt = |request_id, status| Receipt {
            request_id,
            prompt_sha256: format!("hash-{request_id}"),
            prompt_only_sha256: None,
            attachment_ids_sha256: None,
            turn_id: format!("turn-{request_id}"),
            status,
            session_id: None,
            outcome: None,
            recovery_evidence: None,
        };
        {
            let store = DurableStore::open(path.clone(), 2).unwrap();
            store
                .transact(|data| {
                    let ledger = data.sessions.entry("draft-example".into()).or_default();
                    ledger.high_water = 2;
                    ledger
                        .receipts
                        .push_back(receipt(1, ReceiptStatus::Accepted));
                    ledger
                        .receipts
                        .push_back(receipt(2, ReceiptStatus::Running));
                    Ok(())
                })
                .unwrap();
        }
        let store = DurableStore::open(path, 2).unwrap();
        store.read(|data| {
            let ledger = data.sessions.get("draft-example").unwrap();
            assert_eq!(ledger.high_water, 2);
            assert!(
                ledger
                    .receipts
                    .iter()
                    .all(|receipt| matches!(receipt.status, ReceiptStatus::Incomplete))
            );
            assert_eq!(ledger.receipts.len(), 2);
        });
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn held_draft_binding_does_not_block_other_sessions_on_one_worker() {
        use std::process::Command;
        use std::time::{Duration, Instant};

        let temp = TempDir::new().unwrap();
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let fixture_dir = workspace.join("fixture");
        fs::create_dir_all(&fixture_dir).unwrap();
        let log_path = fixture_dir.join("turns.log");
        let leg = fixture_dir.join("fake-leg");
        let source = fixture_dir.join("fake_leg.rs");
        fs::write(
            &source,
            r#"
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

unsafe extern "C" {
    fn signal(signal: i32, handler: extern "C" fn(i32)) -> extern "C" fn(i32);
    fn _exit(status: i32) -> !;
}

extern "C" fn exit_on_interrupt(signal: i32) {
    unsafe { _exit(128 + signal) }
}

extern "C" fn ignore_interrupt(_: i32) {}

fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args == ["--version"] {
        println!("leg 0.14.0");
        return;
    }
    if args == ["--help"] {
        println!("usage: leg exchange --stream-json --new-session-id <id>");
        return;
    }
    if args.first().map(String::as_str) != Some("exchange") {
        std::process::exit(2);
    }
    let session_id = args
        .windows(2)
        .find(|pair| pair[0] == "--new-session-id" || pair[0] == "--session")
        .map(|pair| pair[1].clone())
        .expect("session argument");
    let mut prompt = String::new();
    io::stdin().read_to_string(&mut prompt).unwrap();
    if prompt == "HOLD-PENDING-STOP" {
        unsafe { signal(2, exit_on_interrupt); }
    } else if prompt == "HOLD-CANCELLED" {
        unsafe { signal(2, ignore_interrupt); }
    }
    let fixture = env::current_dir().unwrap().join("fixture");
    let mut log = OpenOptions::new().create(true).append(true).open(fixture.join("turns.log")).unwrap();
    // One write keeps concurrent sessions from interleaving a single log line.
    log.write_all(format!("{session_id}|{prompt}\n").as_bytes()).unwrap();
    if prompt == "FAIL-BEFORE-TRAIL" {
        std::process::exit(1);
    }
    let session_dir = PathBuf::from(env::var_os("LEG_SESSION_DIR").unwrap());
    fs::create_dir_all(&session_dir).unwrap();
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(session_dir.join(format!("{session_id}.jsonl")))
        .unwrap();
    fs::write(fixture.join(format!("{prompt}.id")), &session_id).unwrap();
    if prompt == "FAIL-START" {
        std::process::exit(1);
    }
    if prompt.starts_with("HOLD") {
        let release = fixture.join(format!("{prompt}.release"));
        while !release.exists() {
            thread::sleep(Duration::from_millis(10));
        }
    }
    fs::write(fixture.join(format!("{prompt}.finished")), "finished").unwrap();
    let start = format!(
        "{{\"schema\":\"leg.exchange.stream/v1\",\"event\":\"turn_start\",\"seq\":0,\"provider\":\"fixture\",\"model\":\"fixture\",\"session_id\":\"{session_id}\",\"turn_index\":0,\"request\":{{\"schema\":\"baton.message/v1\",\"message_id\":\"request-{prompt}\",\"conversation_id\":\"conversation-{prompt}\",\"kind\":\"request\",\"body\":\"{prompt}\"}}}}"
    );
    let end = format!(
        "{{\"schema\":\"leg.exchange.stream/v1\",\"event\":\"turn_end\",\"seq\":1,\"capped\":false,\"session_id\":\"{session_id}\",\"turn_index\":0,\"response\":{{\"schema\":\"baton.message/v1\",\"message_id\":\"response-{prompt}\",\"conversation_id\":\"conversation-{prompt}\",\"in_reply_to\":\"request-{prompt}\",\"kind\":\"response\",\"body\":\"ok\"}}}}"
    );
    println!("{start}");
    println!("{end}");
}
"#,
        )
        .unwrap();
        let compiled = Command::new("rustc")
            .args(["--edition=2021"])
            .arg(&source)
            .arg("-o")
            .arg(&leg)
            .output()
            .expect("rustc is available to build the native fixture");
        assert!(
            compiled.status.success(),
            "failed to compile native leg fixture: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let supervisor = std::env::current_exe()
            .unwrap()
            .parent()
            .and_then(Path::parent)
            .unwrap()
            .join("leg-ui-supervisor");
        assert!(supervisor.is_file(), "missing supervisor at {supervisor:?}");
        let host = test_host_with_driver(&temp, &leg, &supervisor);
        let router = build_router(host.state.clone());

        let release_files = ["HOLD-A", "HOLD-D", "HOLD-CANCELLED"]
            .map(|prompt| fixture_dir.join(format!("{prompt}.release")));
        let (watchdog_tx, watchdog_rx) = std::sync::mpsc::channel();
        let watchdog_releases = release_files.clone();
        let watchdog = thread::spawn(move || {
            if watchdog_rx.recv_timeout(Duration::from_secs(8)).is_err() {
                for release in watchdog_releases {
                    let _ = fs::write(release, "release");
                }
            }
        });

        let create_draft = |name: &str| {
            let body = json!({"name": name, "cwd": workspace.to_string_lossy()}).to_string();
            api_json_request(&host, Method::POST, "/api/sessions", &body, true)
        };
        let (status, base) = round_trip_json(&router, create_draft("base")).await;
        assert_eq!(status, StatusCode::CREATED, "{base}");
        let base_draft = base["id"].as_str().unwrap().to_string();
        let start = Instant::now();
        let (status, receipt) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{base_draft}/submit"),
                r#"{"request_id":1,"prompt":"BASE"}"#,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
        assert!(start.elapsed() < Duration::from_secs(1));
        let base_id = wait_for_fixture_id(&fixture_dir, "BASE").await;
        wait_for_receipt(&host, &router, &base_id, 1).await;

        let (status, failed) = round_trip_json(&router, create_draft("failed-start")).await;
        assert_eq!(status, StatusCode::CREATED, "{failed}");
        let failed_draft = failed["id"].as_str().unwrap().to_string();
        let (status, failed_acceptance) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{failed_draft}/submit"),
                r#"{"request_id":1,"prompt":"FAIL-START"}"#,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{failed_acceptance}");
        let failed_snapshot = wait_for_receipt(&host, &router, &failed_draft, 1).await;
        assert_eq!(failed_snapshot["last_submission"]["status"], "incomplete");
        assert_eq!(failed_snapshot["high_water"], 1);
        let (status, failed_replay) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{failed_draft}/submit"),
                r#"{"request_id":1,"prompt":"FAIL-START"}"#,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{failed_replay}");
        assert_eq!(failed_replay["duplicate"], true);
        assert_eq!(
            fs::read_to_string(&log_path)
                .unwrap()
                .lines()
                .filter(|line| line.ends_with("|FAIL-START"))
                .count(),
            1
        );

        let (status, failed_before_trail) =
            round_trip_json(&router, create_draft("failed-before-trail")).await;
        assert_eq!(status, StatusCode::CREATED, "{failed_before_trail}");
        let failed_draft = failed_before_trail["id"].as_str().unwrap().to_string();
        let (status, accepted_failure) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{failed_draft}/submit"),
                r#"{"request_id":1,"prompt":"FAIL-BEFORE-TRAIL"}"#,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted_failure}");
        let failed_snapshot = wait_for_receipt(&host, &router, &failed_draft, 1).await;
        assert_eq!(failed_snapshot["last_submission"]["status"], "incomplete");
        assert_eq!(
            failed_snapshot["last_submission"]["session_id"],
            failed_draft
        );
        let aliases = host.state.inner.durable.read(|data| {
            data.aliases
                .iter()
                .filter(|(_, ledger_id)| *ledger_id == &failed_draft)
                .map(|(session_id, _)| session_id.clone())
                .collect::<Vec<_>>()
        });
        assert!(
            aliases.is_empty(),
            "failed start left ghost aliases: {aliases:?}"
        );

        let (status, retry_acceptance) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{failed_draft}/submit"),
                r#"{"request_id":2,"prompt":"RETRY-AFTER-FAIL"}"#,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{retry_acceptance}");
        let retry_id = wait_for_fixture_id(&fixture_dir, "RETRY-AFTER-FAIL").await;
        let retry_snapshot = wait_for_receipt(&host, &router, &retry_id, 2).await;
        assert_eq!(retry_snapshot["last_submission"]["session_id"], retry_id);
        let aliases = host.state.inner.durable.read(|data| {
            data.aliases
                .iter()
                .filter(|(_, ledger_id)| *ledger_id == &failed_draft)
                .map(|(session_id, _)| session_id.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(aliases, vec![retry_id.clone()]);
        let (status, draft_retry_snapshot) = round_trip_json(
            &router,
            api_request(&host, &format!("/api/sessions/{failed_draft}/snapshot")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{draft_retry_snapshot}");
        assert_eq!(draft_retry_snapshot["session"]["id"], retry_id);

        let (status, held) = round_trip_json(&router, create_draft("held-A")).await;
        assert_eq!(status, StatusCode::CREATED, "{held}");
        let held_draft = held["id"].as_str().unwrap().to_string();
        let start = Instant::now();
        let (status, accepted_a) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{held_draft}/submit"),
                r#"{"request_id":1,"prompt":"HOLD-A"}"#,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted_a}");
        assert_eq!(accepted_a["session_id"], held_draft);
        assert!(start.elapsed() < Duration::from_secs(1));
        let held_id = wait_for_fixture_id(&fixture_dir, "HOLD-A").await;

        let (status, workspace_busy) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::PUT,
                &format!("/api/sessions/{held_draft}/workspace"),
                &json!({"cwd": workspace.to_string_lossy()}).to_string(),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{workspace_busy}");
        assert_eq!(workspace_busy["error"], "session_busy");

        let start = Instant::now();
        let (status, list) = round_trip_json(&router, api_request(&host, "/api/sessions")).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert!(start.elapsed() < Duration::from_secs(1));
        let start = Instant::now();
        let (status, held_snapshot) = round_trip_json(
            &router,
            api_request(&host, &format!("/api/sessions/{held_draft}/snapshot")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{held_snapshot}");
        assert!(start.elapsed() < Duration::from_secs(1));

        let (status, duplicate) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{held_id}/submit"),
                r#"{"request_id":1,"prompt":"HOLD-A"}"#,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{duplicate}");
        assert_eq!(duplicate["duplicate"], true);
        let (status, draft_duplicate) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{held_draft}/submit"),
                r#"{"request_id":1,"prompt":"HOLD-A"}"#,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{draft_duplicate}");
        assert_eq!(draft_duplicate["duplicate"], true);
        let (status, conflict) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{held_id}/submit"),
                r#"{"request_id":1,"prompt":"different prompt"}"#,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict["error"], "submission_id_conflict");

        for alias in [&held_draft, &held_id] {
            for (request_id, prompt, expected_error) in [
                (0, "stale alias request", "submission_id_stale"),
                (2, "busy alias request", "session_busy"),
                (3, "unexpected alias request", "submission_id_unexpected"),
                (1, "conflicting alias request", "submission_id_conflict"),
            ] {
                let body = json!({"request_id": request_id, "prompt": prompt}).to_string();
                let (status, rejected) = round_trip_json(
                    &router,
                    api_json_request(
                        &host,
                        Method::POST,
                        &format!("/api/sessions/{alias}/submit"),
                        &body,
                        true,
                    ),
                )
                .await;
                assert_eq!(status, StatusCode::CONFLICT, "{alias}: {rejected}");
                assert_eq!(rejected["error"], expected_error, "{alias}: {rejected}");
            }
        }

        let (status, draft_c) = round_trip_json(&router, create_draft("independent-C")).await;
        assert_eq!(status, StatusCode::CREATED, "{draft_c}");
        let independent_draft = draft_c["id"].as_str().unwrap().to_string();
        let start = Instant::now();
        let (status, accepted_c) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{independent_draft}/submit"),
                r#"{"request_id":1,"prompt":"QUICK-C"}"#,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted_c}");
        assert_eq!(accepted_c["session_id"], independent_draft);
        assert!(start.elapsed() < Duration::from_secs(1));

        let start = Instant::now();
        let (status, accepted_b) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{base_id}/submit"),
                r#"{"request_id":2,"prompt":"B-ONCE"}"#,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted_b}");
        assert!(start.elapsed() < Duration::from_secs(1));
        let bound_snapshot = wait_for_receipt(&host, &router, &base_id, 2).await;
        let bound_receipt = &bound_snapshot["last_submission"];
        let log = fs::read_to_string(&log_path).unwrap();
        assert_eq!(
            log.lines().filter(|line| line.ends_with("|B-ONCE")).count(),
            1,
            "bound session B must execute one exchange: status={} outcome={}\n{log}",
            bound_receipt["status"],
            bound_receipt["outcome"]
        );

        fs::write(&release_files[0], "release").unwrap();
        wait_for_receipt(&host, &router, &held_id, 1).await;
        let (status, rebound_snapshot) = round_trip_json(
            &router,
            api_request(&host, &format!("/api/sessions/{held_draft}/snapshot")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{rebound_snapshot}");
        assert_eq!(rebound_snapshot["session"]["id"], held_id);
        let mut alias_stop = api_request(&host, &format!("/api/sessions/{held_draft}/stop"));
        *alias_stop.method_mut() = Method::POST;
        let (status, stopped_alias) = round_trip_json(&router, alias_stop).await;
        assert_eq!(status, StatusCode::OK, "{stopped_alias}");
        let rebound_events = router
            .clone()
            .oneshot(api_request(
                &host,
                &format!("/api/sessions/{held_draft}/events?after=0"),
            ))
            .await
            .unwrap();
        assert_eq!(rebound_events.status(), StatusCode::OK);
        drop(rebound_events);
        let independent_id = wait_for_fixture_id(&fixture_dir, "QUICK-C").await;
        wait_for_receipt(&host, &router, &independent_id, 1).await;

        let (status, held_d) = round_trip_json(&router, create_draft("held-D-stop")).await;
        assert_eq!(status, StatusCode::CREATED, "{held_d}");
        let stopped_draft = held_d["id"].as_str().unwrap().to_string();
        let (status, accepted_d) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{stopped_draft}/submit"),
                r#"{"request_id":1,"prompt":"HOLD-D"}"#,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted_d}");
        let stopped_id = wait_for_fixture_id(&fixture_dir, "HOLD-D").await;
        let mut stop_request = api_request(&host, &format!("/api/sessions/{stopped_id}/stop"));
        *stop_request.method_mut() = Method::POST;
        let (status, stop) = round_trip_json(&router, stop_request).await;
        assert_eq!(status, StatusCode::OK, "{stop}");
        assert_eq!(stop["status"], "stop_requested");
        let stopped_snapshot = wait_for_receipt(&host, &router, &stopped_draft, 1).await;
        assert!(matches!(
            stopped_snapshot["last_submission"]["status"].as_str(),
            Some("stopped" | "incomplete")
        ));
        assert!(stopped_snapshot["active"].is_null());
        assert_eq!(
            stopped_snapshot["last_submission"]["session_id"],
            stopped_draft
        );

        let (status, pending_stop_draft_value) =
            round_trip_json(&router, create_draft("pending-stop")).await;
        assert_eq!(status, StatusCode::CREATED, "{pending_stop_draft_value}");
        let pending_stop_draft = pending_stop_draft_value["id"].as_str().unwrap();
        let pending_stop_session = host.state.inner.catalog.allocate_new_session_id().unwrap();
        let pending_stop = PendingStop::new();
        pending_stop.stop().unwrap();
        let mut pending_turn = host
            .state
            .start_turn(
                pending_stop_draft,
                "HOLD-PENDING-STOP",
                None,
                None,
                Some(&pending_stop_session),
            )
            .unwrap();
        let _ = wait_for_fixture_id(&fixture_dir, "HOLD-PENDING-STOP").await;
        pending_stop.attach(pending_turn.stop_handle());
        let pending_outcome = pending_turn.wait().unwrap();
        assert!(
            matches!(pending_outcome, TurnOutcome::Stopped { .. }),
            "pending Stop completed with {pending_outcome:?}"
        );
        assert!(
            !fixture_dir.join("HOLD-PENDING-STOP.finished").exists(),
            "a run stopped before handle attachment executed its prompt"
        );

        let (status, cancelled_draft_value) =
            round_trip_json(&router, create_draft("cancelled-acceptance")).await;
        assert_eq!(status, StatusCode::CREATED, "{cancelled_draft_value}");
        let cancelled_draft = cancelled_draft_value["id"].as_str().unwrap().to_string();
        let (pause_entered_tx, pause_entered_rx) = std::sync::mpsc::channel();
        let (pause_release_tx, pause_release_rx) = std::sync::mpsc::channel();
        *lock(&host.state.inner.test_hooks.pause_after_durable_receipt) = Some(AcceptancePause {
            entered: pause_entered_tx,
            release: Mutex::new(pause_release_rx),
        });
        let first_request = api_json_request(
            &host,
            Method::POST,
            &format!("/api/sessions/{cancelled_draft}/submit"),
            r#"{"request_id":1,"prompt":"HOLD-CANCELLED"}"#,
            true,
        );
        let first_router = router.clone();
        let cancelled_submit =
            tokio::spawn(async move { round_trip_json(&first_router, first_request).await });
        tokio::task::spawn_blocking(move || {
            pause_entered_rx
                .recv()
                .expect("acceptance paused after durable receipt creation");
        })
        .await
        .unwrap();
        cancelled_submit.abort();
        assert!(cancelled_submit.await.unwrap_err().is_cancelled());

        let acceptance_gate = host.state.acceptance_gate(&cancelled_draft);
        assert!(
            acceptance_gate.try_lock().is_err(),
            "cancelled HTTP future released the acceptance gate"
        );
        let (status, paused_snapshot) = round_trip_json(
            &router,
            api_request(&host, &format!("/api/sessions/{cancelled_draft}/snapshot")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{paused_snapshot}");
        assert_eq!(paused_snapshot["high_water"], 1);
        assert_eq!(paused_snapshot["last_submission"]["request_id"], 1);
        assert_eq!(paused_snapshot["last_submission"]["status"], "accepted");
        assert!(paused_snapshot["active"].is_null());

        let (gate_attempt_tx, mut gate_attempt_rx) = tokio::sync::mpsc::unbounded_channel();
        *lock(&host.state.inner.test_hooks.gate_attempts) = Some(gate_attempt_tx);
        let second_request = api_json_request(
            &host,
            Method::POST,
            &format!("/api/sessions/{cancelled_draft}/submit"),
            r#"{"request_id":2,"prompt":"SECOND"}"#,
            true,
        );
        let second_router = router.clone();
        let second_submit =
            tokio::spawn(async move { round_trip_json(&second_router, second_request).await });
        assert_eq!(gate_attempt_rx.recv().await, Some("submit"));

        let workspace_body = json!({"cwd": workspace.to_string_lossy()}).to_string();
        let workspace_request = api_json_request(
            &host,
            Method::PUT,
            &format!("/api/sessions/{cancelled_draft}/workspace"),
            &workspace_body,
            true,
        );
        let workspace_router = router.clone();
        let workspace_change =
            tokio::spawn(
                async move { round_trip_json(&workspace_router, workspace_request).await },
            );
        assert_eq!(gate_attempt_rx.recv().await, Some("workspace"));

        let mut stop_request = api_request(&host, &format!("/api/sessions/{cancelled_draft}/stop"));
        *stop_request.method_mut() = Method::POST;
        let stop_router = router.clone();
        let stop = tokio::spawn(async move { round_trip_json(&stop_router, stop_request).await });
        assert_eq!(gate_attempt_rx.recv().await, Some("stop"));

        assert!(!second_submit.is_finished());
        assert!(!workspace_change.is_finished());
        assert!(!stop.is_finished());
        let durable_receipts = host.state.inner.durable.read(|data| {
            let ledger = data.sessions.get(&cancelled_draft).unwrap();
            (ledger.high_water, ledger.receipts.len())
        });
        assert_eq!(durable_receipts, (1, 1));
        let first_turn_id = paused_snapshot["last_submission"]["turn_id"]
            .as_str()
            .unwrap()
            .to_string();

        // The parked stop is dropped: a stop that lands before the exchange
        // starts cancels the turn instead of stopping a running exchange, and
        // which of the two happens is a scheduling race. The turn is stopped
        // below, once the exchange has started.
        stop.abort();
        pause_release_tx.send(()).unwrap();
        let (status, busy) = second_submit.await.unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{busy}");
        assert_eq!(busy["error"], "session_busy");
        let (status, workspace_busy) = workspace_change.await.unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{workspace_busy}");
        assert_eq!(workspace_busy["error"], "session_busy");
        let _ = wait_for_fixture_id(&fixture_dir, "HOLD-CANCELLED").await;
        let mut stop_request = api_request(&host, &format!("/api/sessions/{cancelled_draft}/stop"));
        *stop_request.method_mut() = Method::POST;
        let (status, stopped) = round_trip_json(&router, stop_request).await;
        assert_eq!(status, StatusCode::OK, "{stopped}");
        assert_eq!(stopped["status"], "stop_requested");
        assert_eq!(stopped["turn_id"], first_turn_id);

        let (status, after_acceptance) = round_trip_json(
            &router,
            api_request(&host, &format!("/api/sessions/{cancelled_draft}/snapshot")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{after_acceptance}");
        assert_eq!(after_acceptance["high_water"], 1);
        assert_eq!(after_acceptance["last_submission"]["request_id"], 1);
        assert_eq!(
            after_acceptance["last_submission"]["turn_id"],
            first_turn_id
        );
        let (status, replay) = round_trip_json(
            &router,
            api_json_request(
                &host,
                Method::POST,
                &format!("/api/sessions/{cancelled_draft}/submit"),
                r#"{"request_id":1,"prompt":"HOLD-CANCELLED"}"#,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay["duplicate"], true);
        assert_eq!(replay["turn_id"], first_turn_id);

        fs::write(&release_files[2], "release").unwrap();
        wait_for_receipt(&host, &router, &cancelled_draft, 1).await;
        let log = fs::read_to_string(&log_path).unwrap();
        assert_eq!(
            log.lines()
                .filter(|line| line.ends_with("|HOLD-CANCELLED"))
                .count(),
            1,
            "same-ID replay started another execution: {log}"
        );

        host.state.shutdown();
        let _ = watchdog_tx.send(());
        watchdog.join().unwrap();
    }

    #[cfg(unix)]
    async fn wait_for_fixture_id(fixture_dir: &Path, prompt: &str) -> String {
        let path = fixture_dir.join(format!("{prompt}.id"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            // The fixture creates the file before it writes the ID.
            if let Ok(id) = fs::read_to_string(&path)
                && !id.is_empty()
            {
                return id;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fixture did not start {prompt}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[cfg(unix)]
    async fn wait_for_receipt(
        host: &Host,
        router: &Router,
        session_id: &str,
        request_id: u64,
    ) -> Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let (status, snapshot) = round_trip_json(
                router,
                api_request(host, &format!("/api/sessions/{session_id}/snapshot")),
            )
            .await;
            if status == StatusCode::OK
                && snapshot["last_submission"]["request_id"].as_u64() == Some(request_id)
                && matches!(
                    snapshot["last_submission"]["status"].as_str(),
                    Some("succeeded" | "failed" | "stopped" | "incomplete")
                )
                // The worker writes the terminal receipt before clearing the live run.
                && snapshot["active"].is_null()
            {
                return snapshot;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{}",
                receipt_timeout_message(host, session_id, request_id, status, &snapshot)
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[cfg(unix)]
    fn receipt_timeout_message(
        host: &Host,
        session_id: &str,
        request_id: u64,
        status: StatusCode,
        snapshot: &Value,
    ) -> String {
        format!(
            "receipt did not finish: session={session_id:?} request={request_id} \
             status={status} snapshot={snapshot}\n{}",
            fixture_logs(host)
        )
    }

    /// The logs that the native fixtures write, labelled by file name.
    #[cfg(unix)]
    fn fixture_logs(host: &Host) -> String {
        let fixture_dir = host.inner_state_dir().join("workspace").join("fixture");
        let logs = [
            "turns.log",
            "input.log",
            "image-input.log",
            "retry-input.json",
        ]
        .into_iter()
        .filter_map(|name| {
            let bytes = fs::read(fixture_dir.join(name)).ok()?;
            Some(format!("{name}:\n{}", String::from_utf8_lossy(&bytes)))
        })
        .collect::<Vec<_>>();
        if logs.is_empty() {
            return format!("no fixture log in {}", fixture_dir.display());
        }
        logs.join("\n")
    }

    #[cfg(unix)]
    #[test]
    fn receipt_timeout_names_the_session_the_request_and_each_fixture_log() {
        let (host, _temp) = test_host();
        let message = || {
            receipt_timeout_message(
                &host,
                "",
                7,
                StatusCode::NOT_FOUND,
                &json!({"error": "session_not_found"}),
            )
        };
        let fixture_dir = host.inner_state_dir().join("workspace").join("fixture");
        let without_logs = message();
        for part in [
            "session=\"\"",
            "request=7",
            "status=404",
            "session_not_found",
            &format!("no fixture log in {}", fixture_dir.display()),
        ] {
            assert!(without_logs.contains(part), "{part}: {without_logs}");
        }

        fs::create_dir_all(&fixture_dir).unwrap();
        let logs = [
            "turns.log",
            "input.log",
            "image-input.log",
            "retry-input.json",
        ];
        for name in logs {
            fs::write(fixture_dir.join(name), format!("content of {name}")).unwrap();
        }
        let with_logs = message();
        for name in logs {
            let part = format!("\n{name}:\ncontent of {name}");
            assert!(with_logs.contains(&part), "{part}: {with_logs}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fixture_id_wait_ignores_a_file_that_is_still_empty() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("SLOW.id");
        fs::write(&path, "").unwrap();
        let writer = thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(50));
            fs::write(path, "sess-1-2-3").unwrap();
        });
        assert_eq!(wait_for_fixture_id(temp.path(), "SLOW").await, "sess-1-2-3");
        writer.join().unwrap();
    }

    impl Host {
        fn inner_sessions(&self) -> Vec<CatalogSession> {
            self.state.inner.catalog.list().unwrap()
        }

        fn inner_state_dir(&self) -> &Path {
            self.state.inner.catalog.state_dir()
        }
    }
}
