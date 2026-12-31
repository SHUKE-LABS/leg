mod attachments;
mod commands;
mod editor;
mod files;
mod host_attachments;
mod provider_settings;
mod sanitize;
mod transcript;

use std::collections::HashMap;
use std::env;
use std::error::Error;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};

use attachments::{ClipboardImageSource, NativeClipboard, is_image_marker};
use commands::{CommandAction, ParsedCommand};
use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use editor::{ComposerEditor, normalize_paste};
use files::{FileList, FileSource};
use host_attachments::HostAttachmentInbox;
use leg_ui_client::{
    AttachmentRef, CatalogRunState, CatalogSession, CatalogTurn, ContentBlock, DirectoryAddition,
    DraftBlock, DraftImage, ImageSource, RetryIntent, SessionCatalog, SessionCatalogConfig,
    SessionInterface, StreamEvent, SubmissionClaim, SubmissionResolution, TrailOutcome,
    TurnOutcome, TurnStopHandle, draft_fingerprint, draft_images, draft_prompt,
};
use provider_settings::{ProviderDraft, ProviderField, ProviderState};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use signal_hook::SigId;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::flag;
use signal_hook::low_level::unregister;
use transcript::{TranscriptBlockKind, TranscriptSourceId, TranscriptTurn, failure_detail};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const WARNING: &str = "Leg can run shell commands and modify files as your OS user. The workspace is its working directory, not a sandbox.";
/// Footer hint while Esc stops the viewed turn.
const ESC_STOPS_TURN: &str = "Esc stops the turn";
/// Footer for a failed start; the conversation area shows the whole reason.
const START_ERROR_STATUS: &str = "Turn not started; the reason is above.";
const WARNING_ACK_KEY: &str = "tui_first_run_warning_acknowledged";
const MIN_TERMINAL_COLUMNS: u16 = 48;
const MIN_TERMINAL_ROWS: u16 = 24;
/// From 80 columns the height may be 22 rows.
const MIN_WIDE_TERMINAL_ROWS: u16 = 22;
/// Narrower frames use the one-column layout with full-frame dialogs.
const WIDE_LAYOUT_MIN_COLUMNS: u16 = 80;
const MAX_NARROW_FOOTER_ROWS: usize = 3;
const NARROW_PALETTE_NOTICE_ROWS: usize = 2;
const MAX_NARROW_LABEL_ROWS: usize = 3;
const MAX_NARROW_PATH_ROWS: usize = 8;
const SESSION_RAIL_WIDTH: u16 = 25;
const SESSION_RAIL_MIN_COLUMNS: u16 = 105;
const MIN_DOCKED_CONVERSATION_WIDTH: u16 = 60;
const MIN_DOCKED_INSPECTOR_WIDTH: u16 = 36;
const MAX_COMPOSER_CONTENT_ROWS: usize = 4;
const MAX_TURN_MESSAGES_PER_CYCLE: usize = 64;
const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(30);
const MIN_RENDER_INTERVAL: Duration = Duration::from_millis(34);
const ACTIVE_CLOCK_INTERVAL: Duration = Duration::from_secs(1);
const ADD_DIR_COMMAND: &str = "/add-dir";
const ADD_DIR_USAGE: &str =
    "Usage: /add-dir <path> (relative paths start at the primary workspace)";
const MODEL_USAGE: &str = "Usage: /model <name>, or /model default to reset it";
/// The `/model` argument that removes the choice.
const DEFAULT_MODEL_ARGUMENT: &str = "default";
const MAX_STARTUP_ERROR_CHARS: usize = 240;
/// Leaves room for the rest of the message in an 80-column footer.
const MAX_UNKNOWN_COMMAND_WIDTH: usize = 14;
const MAX_FILE_LIST_ROWS: usize = 8;
static EXPORT_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static REQUEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct Args {
    leg_bin: Option<PathBuf>,
    supervisor_bin: Option<PathBuf>,
}

enum ParsedArgs {
    Run(Args),
    Help,
    Version,
}

fn main() {
    if let Err(error) = entry() {
        eprintln!("leg-tui: {error}");
        process::exit(1);
    }
}

fn entry() -> Result<(), Box<dyn Error>> {
    match parse_args()? {
        ParsedArgs::Help => {
            print_help();
            Ok(())
        }
        ParsedArgs::Version => {
            println!("leg-tui {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        ParsedArgs::Run(args) => run(args),
    }
}

fn parse_args() -> Result<ParsedArgs, String> {
    let mut leg_bin = None;
    let mut supervisor_bin = None;
    let mut args = env::args_os().skip(1);
    while let Some(argument) = args.next() {
        match argument.to_str() {
            Some("--help" | "-h") => return Ok(ParsedArgs::Help),
            Some("--version" | "-V") => return Ok(ParsedArgs::Version),
            Some("--leg-bin") => {
                leg_bin = Some(
                    args.next()
                        .map(PathBuf::from)
                        .ok_or_else(|| "--leg-bin requires a path".to_string())?,
                );
            }
            Some("--supervisor-bin") => {
                supervisor_bin = Some(
                    args.next()
                        .map(PathBuf::from)
                        .ok_or_else(|| "--supervisor-bin requires a path".to_string())?,
                );
            }
            _ => return Err(format!("unknown argument {argument:?}; use --help")),
        }
    }
    Ok(ParsedArgs::Run(Args {
        leg_bin,
        supervisor_bin,
    }))
}

fn print_help() {
    println!(
        "leg-tui — experimental terminal interface for leg\n\n\
         Usage: leg-tui [--leg-bin PATH] [--supervisor-bin PATH]\n\n\
         --version prints the package version and exits.\n\n\
         New sessions use the directory leg-tui was launched from as their workspace.\n\
         Review the first-run warning, then compose a prompt. `/add-dir <path>` adds a\n\
         directory to the session's workspace context for later turns; `/` lists every\n\
         command, and `@` lists the files of the workspace.\n\
         Enter sends. Alt-Enter/Ctrl-J insert a newline. Esc stops a running turn.\n\
         Up brings back the last prompt. `?` in an empty composer shows the keys.\n\
         Ctrl-C stops a running turn or exits when idle.\n\
         Leg can run shell commands and modify files as your OS user. The workspace is its working directory, not a sandbox."
    );
}

fn run(args: Args) -> Result<(), Box<dyn Error>> {
    require_interactive_terminal()?;
    let signals = ProcessSignals::install()?;
    let _terminal_guard = TerminalGuard::enter()?;
    // The first poll registers crossterm's SIGWINCH handler. Without it, a resize
    // before the main loop polls is lost and the first screen keeps the old size.
    // An event found here stays queued for the main loop.
    event::poll(Duration::ZERO)?;
    let catalog = SessionCatalog::open(SessionCatalogConfig {
        leg_bin: args.leg_bin,
        supervisor_bin: args.supervisor_bin,
        ..SessionCatalogConfig::default()
    })?;
    let mut app = App::new(catalog);
    app.host_attachments = HostAttachmentInbox::from_env();
    app.refresh_sessions();
    app.open_initial_screen(resolve_launch_directory(env::current_dir()));
    // Nothing else supplies a credential, so the key is asked for on screen
    // before the first turn.
    app.begin_provider_setup();
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let area = terminal.size()?;
    app.set_terminal_size(area.width, area.height);
    let started = Instant::now();
    let mut redraw = RedrawScheduler::default();
    redraw.request();

    while !app.quit {
        app.begin_turn_message_cycle();
        let received_turn_messages = app.receive_turn_messages(MAX_TURN_MESSAGES_PER_CYCLE);
        if received_turn_messages > 0 {
            redraw.request();
        }
        if app.file_list.as_mut().is_some_and(FileList::receive) {
            redraw.request();
        }
        if let Some(signal) = signals.take() {
            app.handle_external_signal(signal);
            redraw.request();
        }
        if app.quit {
            break;
        }

        let now = started.elapsed();
        redraw.update_clock(now, app.turn_status.is_active());
        if redraw.is_due_after_batch(now, app.turn_messages_this_cycle) {
            let area = terminal.size()?;
            app.set_terminal_size(area.width, area.height);
            draw_terminal(&mut terminal, &mut app)?;
            redraw.mark_drawn(now);
            continue;
        }

        if event::poll(redraw.poll_timeout(now))? {
            let changed = match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    app.handle_key(key);
                    true
                }
                Event::Paste(text) => {
                    app.handle_paste(&text);
                    true
                }
                Event::Resize(columns, rows) => {
                    app.set_terminal_size(columns, rows);
                    true
                }
                _ => false,
            };
            if changed {
                redraw.request();
            }
        }
    }
    app.persist_all_drafts()?;
    Ok(())
}

fn draw_terminal<B: Backend>(terminal: &mut Terminal<B>, app: &mut App) -> io::Result<()> {
    terminal.draw(|frame| draw(frame, app))?;
    app.render_counters.draws = app.render_counters.draws.saturating_add(1);
    Ok(())
}

/// The canonical directory leg-tui was launched from, or a bounded error.
fn resolve_launch_directory(current: io::Result<PathBuf>) -> Result<PathBuf, String> {
    let resolved = current
        .map_err(|error| format!("Could not read the launch directory: {error}"))
        .and_then(|directory| {
            fs::canonicalize(&directory).map_err(|error| {
                format!(
                    "Could not resolve the launch directory {}: {error}",
                    directory.display()
                )
            })
        })
        .and_then(|directory| {
            if directory.is_dir() {
                Ok(directory)
            } else {
                Err(format!(
                    "The launch directory {} is not a directory",
                    directory.display()
                ))
            }
        });
    resolved.map_err(|error| truncate_to_width(&error, MAX_STARTUP_ERROR_CHARS))
}

/// The path argument of an exact `/add-dir <path>` command. `None` means the
/// draft is not the command; `Some(Err)` is a malformed command.
fn add_dir_argument(draft: &str) -> Option<Result<&str, &'static str>> {
    // Only horizontal padding is trimmed, so line breaks reach the
    // single-line check below instead of being silently dropped.
    let horizontal = |character: char| character == ' ' || character == '\t';
    let rest = draft
        .trim_matches(horizontal)
        .strip_prefix(ADD_DIR_COMMAND)?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let path = rest.trim_matches(horizontal);
    if path.is_empty() {
        return Some(Err(ADD_DIR_USAGE));
    }
    if path.chars().any(is_image_marker) {
        return Some(Err(
            "/add-dir takes a path only; remove attached images first",
        ));
    }
    if path.chars().any(char::is_control) {
        return Some(Err("/add-dir takes a single-line path"));
    }
    Some(Ok(path))
}

fn require_interactive_terminal() -> io::Result<()> {
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::NotConnected,
        "leg-tui requires a terminal for both stdin and stdout; run it in a terminal or use --help for usage",
    ))
}

fn should_use_color(no_color: Option<&OsStr>, term: Option<&OsStr>) -> bool {
    no_color.is_none_or(|value| value.is_empty()) && term != Some(OsStr::new("dumb"))
}

fn terminal_color_enabled() -> bool {
    let no_color = env::var_os("NO_COLOR");
    let term = env::var_os("TERM");
    should_use_color(no_color.as_deref(), term.as_deref())
}

#[derive(Clone, Copy)]
enum ExternalSignal {
    Interrupt,
    Terminate,
}

struct ProcessSignals {
    interrupt: Arc<AtomicBool>,
    terminate: Arc<AtomicBool>,
    registrations: Vec<SigId>,
}

impl ProcessSignals {
    fn install() -> io::Result<Self> {
        let interrupt = Arc::new(AtomicBool::new(false));
        let terminate = Arc::new(AtomicBool::new(false));
        let interrupt_id = flag::register(SIGINT, Arc::clone(&interrupt))?;
        let terminate_id = match flag::register(SIGTERM, Arc::clone(&terminate)) {
            Ok(id) => id,
            Err(error) => {
                unregister(interrupt_id);
                return Err(error);
            }
        };
        Ok(Self {
            interrupt,
            terminate,
            registrations: vec![interrupt_id, terminate_id],
        })
    }

    fn take(&self) -> Option<ExternalSignal> {
        if self.terminate.swap(false, Ordering::Relaxed) {
            Some(ExternalSignal::Terminate)
        } else if self.interrupt.swap(false, Ordering::Relaxed) {
            Some(ExternalSignal::Interrupt)
        } else {
            None
        }
    }
}

impl Drop for ProcessSignals {
    fn drop(&mut self) {
        for id in self.registrations.drain(..) {
            unregister(id);
        }
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            Hide
        )?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        let _ = execute!(io::stdout(), Show, LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Workspace,
    Warning,
    Conversation,
    SessionPicker,
    Search,
    Rename,
    Export,
    CopyFallback,
    AttachFile,
    ProviderSettings,
}

#[derive(Clone)]
enum WorkspaceFlow {
    Initial,
    NewSession,
    ReplaceSession(String),
}

enum TurnMessage {
    Event {
        owner: String,
        event: StreamEvent,
    },
    Finished {
        owner: String,
        result: Result<TurnOutcome, String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PaletteAction {
    Sessions,
    NewConversation,
    Rename,
    Workspace,
    Search,
    Inspect,
    CopyField,
    SaveField,
    Export,
    Retry,
    ToggleRail,
    Stop,
    Help,
    Exit,
    AttachImage,
    PasteImage,
    RemoveImage,
    ProviderSettings,
}

struct PaletteEntry {
    action: PaletteAction,
    label: String,
    shortcut: &'static str,
    disabled_reason: Option<String>,
}

struct PaletteState {
    query: String,
    selected: usize,
    notice: Option<String>,
}

struct App {
    catalog: SessionCatalog,
    /// Canonical launch directory; the workspace for newly created sessions.
    launch_dir: Option<PathBuf>,
    screen: Screen,
    workspace_flow: WorkspaceFlow,
    warning_acknowledged: bool,
    workspace_input: String,
    /// The screen the workspace screen returns to when Esc leaves it.
    workspace_return: Screen,
    view: ConversationState,
    views: HashMap<String, ConversationState>,
    view_aliases: HashMap<String, String>,
    sessions: Vec<CatalogSession>,
    picker_index: usize,
    session_filter: String,
    picker_searching: bool,
    dialog_input: String,
    dialog_target: Option<String>,
    search_query: String,
    search_entries: Vec<SearchEntry>,
    search_hits: Vec<SearchHit>,
    search_index: usize,
    inspector_open: bool,
    inspector_turn: usize,
    inspector_field: usize,
    inspector_scroll: usize,
    inspector_scroll_step: usize,
    focused_tool: Option<TranscriptAnchor>,
    overwrite_export: Option<PathBuf>,
    copy_text: Option<String>,
    /// The provider settings of this machine: the file, the environment and
    /// what the file holds.
    provider_state: ProviderState,
    /// The provider settings on the screen.
    provider_draft: ProviderDraft,
    /// The row the person is typing in.
    provider_field: ProviderField,
    /// The screen the provider settings screen returns to.
    provider_return: Screen,
    /// The last refusal or note the provider settings screen shows.
    provider_notice: String,
    /// The status the provider settings screen replaced, so that the reason it
    /// opened is not lost.
    provider_previous_status: String,
    terminal_columns: u16,
    terminal_rows: u16,
    rail_requested_visible: bool,
    use_color: bool,
    show_help: bool,
    info: Option<InfoDialog>,
    /// The first row of the help that is on the screen, and the rows of a
    /// page of it.
    help_scroll: usize,
    help_page_rows: usize,
    palette: Option<PaletteState>,
    /// The selected row of the command list, while it is open. The composer
    /// text is its filter.
    command_list: Option<usize>,
    /// The list of workspace files, while `@` has it open. The draft from the
    /// `@` to the cursor is its filter.
    file_list: Option<FileList>,
    file_source: FileSource,
    stop_chooser_open: bool,
    stop_targets: Vec<StopTarget>,
    stop_picker_index: usize,
    attachment_chooser: Option<usize>,
    clipboard: Box<dyn ClipboardImageSource>,
    /// The native host's image handoff, when the host named one.
    host_attachments: Option<HostAttachmentInbox>,
    quit: bool,
    exit_after_turn: bool,
    render_counters: RenderCounters,
    turn_messages_this_cycle: usize,
    turn_tx: Sender<TurnMessage>,
    turn_rx: Receiver<TurnMessage>,
}

#[derive(Default)]
struct RenderCounters {
    draws: u64,
    turn_messages: u64,
    transcript_turn_rebuilds: u64,
    transcript_rows_built: u64,
}

#[derive(Default)]
struct CachedTranscriptTurn {
    revision: Option<u64>,
    width: usize,
    use_color: bool,
    row_start: usize,
    build_count: u64,
    rows: Vec<TranscriptRow>,
}

#[derive(Default)]
struct TranscriptRowsCache {
    turns: Vec<CachedTranscriptTurn>,
    total_rows: usize,
}

#[derive(Default)]
struct RedrawScheduler {
    requested: bool,
    deferred_full_batch: bool,
    last_draw: Option<Duration>,
    next_clock_tick: Option<Duration>,
    draws: u64,
}

impl RedrawScheduler {
    fn request(&mut self) {
        self.requested = true;
    }

    fn update_clock(&mut self, now: Duration, active: bool) {
        if !active {
            self.next_clock_tick = None;
            return;
        }
        let Some(next_tick) = self.next_clock_tick else {
            self.next_clock_tick = Some(now + ACTIVE_CLOCK_INTERVAL);
            return;
        };
        if now >= next_tick {
            self.request();
            let missed_ticks = now.saturating_sub(next_tick).as_secs().saturating_add(1);
            self.next_clock_tick = Some(next_tick + Duration::from_secs(missed_ticks));
        }
    }

    fn poll_timeout(&self, now: Duration) -> Duration {
        let mut timeout = EVENT_POLL_INTERVAL;
        if let Some(next_tick) = self.next_clock_tick {
            timeout = timeout.min(next_tick.saturating_sub(now));
        }
        if self.requested {
            if let Some(last_draw) = self.last_draw {
                let until_frame = MIN_RENDER_INTERVAL.saturating_sub(now.saturating_sub(last_draw));
                timeout = timeout.min(until_frame);
            } else {
                return Duration::ZERO;
            }
        }
        timeout
    }

    fn is_due(&self, now: Duration) -> bool {
        self.requested
            && self
                .last_draw
                .is_none_or(|last_draw| now.saturating_sub(last_draw) >= MIN_RENDER_INTERVAL)
    }

    fn is_due_after_batch(&mut self, now: Duration, received: usize) -> bool {
        if !self.is_due(now) {
            return false;
        }
        if received >= MAX_TURN_MESSAGES_PER_CYCLE && !self.deferred_full_batch {
            self.deferred_full_batch = true;
            return false;
        }
        true
    }

    fn mark_drawn(&mut self, now: Duration) {
        self.requested = false;
        self.deferred_full_batch = false;
        self.last_draw = Some(now);
        self.draws = self.draws.saturating_add(1);
    }
}

/// The overlay that `/status` or `/model` opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InfoDialog {
    Status,
    Model,
}

/// Where the model of the next turn comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelSource {
    Conversation,
    Environment,
    ProviderFile,
    Default,
}

impl ModelSource {
    fn label(self) -> &'static str {
        match self {
            Self::Conversation => "this conversation",
            Self::Environment => "LEG_MODEL",
            Self::ProviderFile => "the provider file",
            Self::Default => "the default",
        }
    }
}

/// The model of the next turn, by the order leg follows: the choice of the
/// conversation, `LEG_MODEL`, the provider file, the default. The name is
/// `None` for a provider without a default model.
fn configured_model(
    chosen: Option<&str>,
    settings: &ProviderState,
    lookup: impl Fn(&str) -> Option<String>,
) -> (Option<String>, ModelSource) {
    let set = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
    if let Some(model) = chosen {
        return (Some(model.to_string()), ModelSource::Conversation);
    }
    if let Some(model) = set("LEG_MODEL") {
        return (Some(model), ModelSource::Environment);
    }
    let saved = settings
        .saved_settings()
        .filter(|_| !settings.environment_decides);
    if let Some(model) = saved.and_then(|saved| saved.model.clone()) {
        return (Some(model), ModelSource::ProviderFile);
    }
    let provider = saved
        .map(|saved| saved.provider.clone())
        .or_else(|| set("LEG_PROVIDER"))
        .unwrap_or_else(|| "anthropic".to_string());
    let model = leg_user_config::default_model(&provider).map(str::to_string);
    (model, ModelSource::Default)
}

struct ConversationState {
    state_key: String,
    workspace: Option<PathBuf>,
    /// Ordered `/add-dir` directories; the primary workspace stays the cwd.
    additional_directories: Vec<PathBuf>,
    draft_id: Option<String>,
    session_id: Option<String>,
    composer: ComposerEditor,
    /// The turn whose prompt Up/Down brought back, and where that left the
    /// cursor.
    recalled: Option<(usize, usize)>,
    /// Draft images keyed by their composer marker. Entries outlive their
    /// marker so a failed send can restore the submitted draft.
    draft_images: HashMap<char, DraftImage>,
    next_image_marker: u32,
    /// The recorded send of this view's draft, settled when its turn ends.
    submission: Option<ViewSubmission>,
    transcript: Vec<TranscriptTurn>,
    transcript_rows_cache: TranscriptRowsCache,
    status: String,
    /// Copy of `status` when it was set as a blocked reason; any plain reassignment de-blocks.
    blocking_status: Option<String>,
    /// Why the latest send did not start a turn, shown after the transcript
    /// until the next send.
    start_error: Option<String>,
    active_tool: Option<String>,
    turn_status: TurnStatus,
    started_at: Option<Instant>,
    last_elapsed: Duration,
    terminal_detail: Option<String>,
    active_prompt: Option<String>,
    active_draft_edited: bool,
    retry_confirmation: Option<RetryIntent>,
    transcript_follow_tail: bool,
    transcript_anchor: Option<TranscriptAnchor>,
    transcript_scroll: usize,
    transcript_max_scroll: usize,
    transcript_page_rows: usize,
    transcript_new_content: bool,
    /// The provider of the latest turn, empty before the first one.
    provider: String,
    /// The model shown in the status line: the configured one before a turn, then
    /// `provider/model` for the model that serves the turn.
    model: String,
    /// The `/model` choice of this conversation.
    chosen_model: Option<String>,
    /// What `model` becomes when the running turn ends, after a `/model`
    /// during that turn.
    model_after_turn: Option<String>,
    stop_handle: Option<TurnStopHandle>,
    read_only: bool,
    recovered: bool,
    /// Percentage left after the last call, unknown until usage arrives.
    context_left: Option<u64>,
}

struct SearchHit {
    session_id: String,
    turn_index: Option<usize>,
    anchor: Option<TranscriptAnchor>,
    label: String,
    excerpt: String,
}

struct SearchEntry {
    session_id: String,
    turn_index: Option<usize>,
    label: String,
    text: String,
    sources: Vec<SearchSourceSpan>,
}

#[derive(Clone, Debug)]
struct TranscriptAnchor {
    turn_index: usize,
    source_id: TranscriptSourceId,
    source_order: usize,
    byte_offset: usize,
}

struct SearchSourceSpan {
    start: usize,
    end: usize,
    source_id: TranscriptSourceId,
    source_order: usize,
}

#[derive(Clone)]
struct StopTarget {
    state_key: String,
    record_id: String,
    title: String,
    status: String,
    turn_index: Option<u64>,
}

struct ActionDisabledInputs {
    current_busy: bool,
    current_owner_unverified: bool,
    current_read_only: bool,
    workspace_available: bool,
    has_any_active_session: bool,
    has_unverified_session_owner: bool,
    background_stop_targets: Vec<StopTarget>,
}

impl ConversationState {
    fn set_blocking_status(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.blocking_status = Some(message.clone());
        self.status = message;
    }

    fn status_is_blocking(&self) -> bool {
        self.blocking_status.as_deref() == Some(self.status.as_str())
    }

    fn empty() -> Self {
        Self {
            state_key: String::new(),
            workspace: None,
            additional_directories: Vec::new(),
            draft_id: None,
            session_id: None,
            composer: ComposerEditor::default(),
            recalled: None,
            draft_images: HashMap::new(),
            next_image_marker: 0,
            submission: None,
            transcript: Vec::new(),
            transcript_rows_cache: TranscriptRowsCache::default(),
            status: "Choose a workspace".to_string(),
            blocking_status: None,
            start_error: None,
            active_tool: None,
            turn_status: TurnStatus::Idle,
            started_at: None,
            last_elapsed: Duration::ZERO,
            terminal_detail: None,
            active_prompt: None,
            active_draft_edited: false,
            retry_confirmation: None,
            transcript_follow_tail: true,
            transcript_anchor: None,
            transcript_scroll: 0,
            transcript_max_scroll: 0,
            transcript_page_rows: 1,
            transcript_new_content: false,
            provider: String::new(),
            model: env::var("LEG_MODEL").unwrap_or_else(|_| "not set".to_string()),
            chosen_model: None,
            model_after_turn: None,
            stop_handle: None,
            read_only: false,
            recovered: false,
            context_left: None,
        }
    }

    fn from_catalog(session: &CatalogSession) -> Self {
        let is_draft = session.id.starts_with("draft-");
        let mut state = Self::empty();
        state.state_key = session.id.clone();
        state.workspace = session.cwd.clone();
        state.additional_directories = session.additional_directories.clone();
        state.chosen_model = session.model.clone();
        if let Some(model) = &session.model {
            state.model = model.clone();
        }
        state.draft_id = Some(session.id.clone());
        state.session_id = (!is_draft).then(|| session.id.clone());
        match session.draft_blocks.get(&SessionInterface::Tui) {
            Some(blocks) => state.load_draft(blocks),
            None => state.composer.set_text(
                session
                    .drafts
                    .get(&SessionInterface::Tui)
                    .cloned()
                    .unwrap_or_default(),
            ),
        }
        let persisted_warnings = session
            .display
            .get("tui_completion_warnings")
            .and_then(serde_json::Value::as_object);
        state.transcript = session
            .turns
            .iter()
            .map(|turn| {
                let mut transcript = TranscriptTurn::from_trail(turn);
                if let Some(warning) = persisted_warnings
                    .and_then(|warnings| warnings.get(&turn.turn_index.to_string()))
                    .and_then(serde_json::Value::as_str)
                {
                    transcript.set_completion_warning(warning);
                }
                transcript
            })
            .collect();
        state.read_only = session.read_only;
        state.recovered = session.recovered;
        state.transcript_follow_tail = true;
        state.transcript_scroll = 0;
        match session_action_status(session) {
            (status, true) => state.set_blocking_status(status),
            (status, false) => state.status = status,
        }
        state
    }
}

struct ViewSubmission {
    request_id: String,
    fingerprint: String,
    /// Records that may hold the submission: a new session's draft record is
    /// rebound to its native session id while the turn runs.
    record_ids: Vec<String>,
}

impl ConversationState {
    /// The ordered text/image draft, split at the composer's image markers.
    fn draft_blocks(&self) -> Vec<DraftBlock> {
        let mut blocks = Vec::new();
        let mut text = String::new();
        for character in self.composer.text().chars() {
            if let Some(image) = self.draft_images.get(&character) {
                if !text.is_empty() {
                    blocks.push(DraftBlock::text(std::mem::take(&mut text)));
                }
                blocks.push(DraftBlock::Image(image.clone()));
            } else if !is_image_marker(character) {
                text.push(character);
            }
        }
        if !text.is_empty() {
            blocks.push(DraftBlock::text(text));
        }
        blocks
    }

    fn load_draft(&mut self, blocks: &[DraftBlock]) {
        let mut text = String::new();
        for block in blocks {
            match block {
                DraftBlock::Text { text: segment } => text.extend(
                    segment
                        .chars()
                        .filter(|character| !is_image_marker(*character)),
                ),
                DraftBlock::Image(image) => {
                    if let Some(marker) = self.register_draft_image(image.clone()) {
                        text.push(marker);
                    }
                }
            }
        }
        self.composer.set_text(text);
    }

    fn register_draft_image(&mut self, image: DraftImage) -> Option<char> {
        let marker = attachments::image_marker(self.next_image_marker)?;
        self.next_image_marker += 1;
        self.draft_images.insert(marker, image);
        Some(marker)
    }

    /// Draft images in composer order.
    fn draft_image_entries(&self) -> Vec<(char, &DraftImage)> {
        self.composer
            .text()
            .chars()
            .filter_map(|character| {
                self.draft_images
                    .get(&character)
                    .map(|image| (character, image))
            })
            .collect()
    }

    fn draft_has_text(&self) -> bool {
        self.composer
            .text()
            .chars()
            .any(|character| !character.is_whitespace() && !is_image_marker(character))
    }

    /// What the composer shows for an image marker.
    fn composer_display(&self) -> impl Fn(&str) -> Option<String> + use<> {
        let labels = self
            .draft_image_entries()
            .into_iter()
            .enumerate()
            .map(|(index, (marker, _))| (marker, format!("[image {}]", index + 1)))
            .collect::<HashMap<_, _>>();
        move |grapheme| {
            let marker = grapheme.chars().next()?;
            is_image_marker(marker).then(|| {
                labels
                    .get(&marker)
                    .cloned()
                    .unwrap_or_else(|| "[image]".to_string())
            })
        }
    }

    fn composer_layout(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        self.composer.layout_with(width, self.composer_display())
    }

    /// The turn whose prompt the composer holds unedited. The newest turn also
    /// counts when its end put the prompt back.
    fn recalled_turn(&self) -> Option<usize> {
        let text = self.composer.text();
        if text.is_empty() {
            return None;
        }
        self.recalled
            .map(|(turn, _)| turn)
            .into_iter()
            .chain(self.transcript.len().checked_sub(1))
            .find(|turn| {
                self.transcript
                    .get(*turn)
                    .is_some_and(|turn| turn.prompt_text() == text)
            })
    }

    /// Up/Down in the composer: another row of the draft, or another prompt of
    /// this conversation. Only an empty draft or an unedited prompt is replaced.
    fn move_composer(&mut self, down: bool, width: usize) {
        let recalled = self.recalled_turn();
        // Right after a recall the keys go on through the prompts, also when
        // the one shown has several rows.
        let browsing = recalled.is_some()
            && self.recalled == recalled.map(|turn| (turn, self.composer.cursor()));
        let display = self.composer_display();
        if !browsing && self.composer.move_row(down, width, display) {
            return;
        }
        let from = match recalled {
            Some(turn) => turn,
            None if !down && self.composer.text().is_empty() => self.transcript.len(),
            None => return,
        };
        let another = |turn: &usize| {
            let prompt = self.transcript[*turn].prompt_text();
            !prompt.is_empty() && prompt != self.composer.text()
        };
        let next = if down {
            (from + 1..self.transcript.len()).find(another)
        } else {
            (0..from).rev().find(another)
        };
        match next {
            Some(turn) => {
                let prompt = self.transcript[turn].prompt_text().to_string();
                self.composer.set_text(prompt);
                self.recalled = Some((turn, self.composer.cursor()));
            }
            None if down => {
                self.composer.clear();
                self.recalled = None;
            }
            None => return,
        }
        // The end of a turn puts its prompt back only into an empty composer.
        if self.turn_status.is_active() {
            self.active_draft_edited = !self.composer.text().is_empty();
        }
        self.status = "Ready".to_string();
    }
}

impl Deref for App {
    type Target = ConversationState;

    fn deref(&self) -> &Self::Target {
        &self.view
    }
}

impl DerefMut for App {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.view
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TurnStatus {
    Idle,
    Starting,
    Running,
    Stopping,
    Succeeded,
    Failed,
    Interrupted,
    Incomplete { forced: bool },
    Capped,
    Truncated,
}

impl TurnStatus {
    fn is_active(&self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Stopping)
    }

    fn is_stopping(&self) -> bool {
        matches!(self, Self::Stopping)
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Starting => "Starting",
            Self::Running => "Running",
            Self::Stopping => "Stopping",
            Self::Succeeded => "Succeeded",
            Self::Failed => "Failed",
            Self::Interrupted => "Interrupted",
            Self::Incomplete { .. } => "Incomplete",
            Self::Capped => "Capped",
            Self::Truncated => "Succeeded (truncated)",
        }
    }

    fn display(&self) -> String {
        match self {
            Self::Incomplete { forced: true } => "Incomplete (forced cleanup)".to_string(),
            _ => self.label().to_string(),
        }
    }

    fn mark_running_unless_stopping(&mut self) {
        if !self.is_stopping() {
            *self = Self::Running;
        }
    }
}

impl App {
    fn new(catalog: SessionCatalog) -> Self {
        let (turn_tx, turn_rx) = mpsc::channel();
        Self {
            catalog,
            launch_dir: None,
            screen: Screen::Workspace,
            workspace_flow: WorkspaceFlow::Initial,
            warning_acknowledged: false,
            workspace_input: String::new(),
            workspace_return: Screen::Conversation,
            view: ConversationState::empty(),
            views: HashMap::new(),
            view_aliases: HashMap::new(),
            sessions: Vec::new(),
            picker_index: 0,
            session_filter: String::new(),
            picker_searching: false,
            dialog_input: String::new(),
            dialog_target: None,
            search_query: String::new(),
            search_entries: Vec::new(),
            search_hits: Vec::new(),
            search_index: 0,
            inspector_open: false,
            inspector_turn: 0,
            inspector_field: 0,
            inspector_scroll: 0,
            inspector_scroll_step: 1,
            focused_tool: None,
            overwrite_export: None,
            copy_text: None,
            provider_state: ProviderState::current(),
            provider_draft: ProviderDraft::default(),
            provider_field: ProviderField::ApiKey,
            provider_return: Screen::Conversation,
            provider_notice: String::new(),
            provider_previous_status: String::new(),
            terminal_columns: MIN_TERMINAL_COLUMNS,
            terminal_rows: MIN_TERMINAL_ROWS,
            rail_requested_visible: true,
            use_color: terminal_color_enabled(),
            show_help: false,
            info: None,
            help_scroll: 0,
            help_page_rows: 1,
            palette: None,
            command_list: None,
            file_list: None,
            file_source: Arc::new(files::scan),
            stop_chooser_open: false,
            stop_targets: Vec::new(),
            stop_picker_index: 0,
            attachment_chooser: None,
            clipboard: Box::new(NativeClipboard),
            host_attachments: None,
            quit: false,
            exit_after_turn: false,
            render_counters: RenderCounters::default(),
            turn_messages_this_cycle: 0,
            turn_tx,
            turn_rx,
        }
    }

    fn refresh_sessions(&mut self) {
        match self.catalog.list() {
            Ok(sessions) => {
                self.sessions = sessions;
                self.warning_acknowledged |= self.sessions.iter().any(|session| {
                    session
                        .display
                        .get(WARNING_ACK_KEY)
                        .and_then(serde_json::Value::as_bool)
                        == Some(true)
                });
                if let Some(session_id) = self.session_id.as_ref() {
                    self.view_aliases
                        .insert(session_id.clone(), self.state_key.clone());
                }
                self.rebuild_search_entries();
            }
            Err(error) => {
                self.set_blocking_status(format!("Could not read session catalog: {error}"))
            }
        }
    }

    fn session_rail_visible(&self) -> bool {
        self.rail_requested_visible && self.terminal_columns >= SESSION_RAIL_MIN_COLUMNS
    }

    fn toggle_session_rail(&mut self) {
        if self.terminal_columns < SESSION_RAIL_MIN_COLUMNS {
            self.status = format!(
                "Session rail is available at {SESSION_RAIL_MIN_COLUMNS} columns and wider"
            );
            return;
        }
        self.rail_requested_visible = !self.rail_requested_visible;
        self.status = if self.rail_requested_visible {
            "Session rail shown".to_string()
        } else {
            "Session rail hidden".to_string()
        };
    }

    fn session_title_for_view(&self, key: &str, view: &ConversationState) -> String {
        let record_id = view
            .session_id
            .as_deref()
            .or(view.draft_id.as_deref())
            .unwrap_or(key);
        self.sessions
            .iter()
            .find(|session| session.id == record_id || session.id == key)
            .and_then(|session| session.name.as_deref())
            .filter(|name| !name.trim().is_empty())
            .map(sanitize::terminal_safe_text)
            .unwrap_or_else(|| "Untitled conversation".to_string())
    }

    fn background_stop_targets(&self) -> Vec<StopTarget> {
        let mut targets = self
            .views
            .iter()
            .filter(|(_, view)| view.turn_status.is_active())
            .map(|(state_key, view)| {
                let record_id = view
                    .session_id
                    .as_deref()
                    .or(view.draft_id.as_deref())
                    .unwrap_or(state_key);
                StopTarget {
                    state_key: state_key.clone(),
                    record_id: record_id.to_string(),
                    title: self.session_title_for_view(state_key, view),
                    status: view.turn_status.display(),
                    turn_index: view.transcript.last().and_then(TranscriptTurn::turn_index),
                }
            })
            .collect::<Vec<_>>();
        targets.sort_by(|left, right| {
            left.title
                .to_lowercase()
                .cmp(&right.title.to_lowercase())
                .then_with(|| left.record_id.cmp(&right.record_id))
        });
        targets
    }

    fn background_activity_text(&self) -> String {
        self.background_stop_targets()
            .iter()
            .map(|target| format!("{} ({})", target.title, target.status))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn rebuild_search_entries(&mut self) {
        let mut entries = Vec::new();
        for session in &self.sessions {
            let title = session
                .name
                .as_deref()
                .filter(|name| !name.trim().is_empty());
            if let Some(title) = title {
                entries.push(SearchEntry {
                    session_id: session.id.clone(),
                    turn_index: None,
                    label: format!("Title · {title}"),
                    text: sanitize::terminal_safe_text(title),
                    sources: Vec::new(),
                });
            }
            for (index, turn) in session.turns.iter().enumerate() {
                let transcript = TranscriptTurn::from_trail(turn);
                let mut text = String::new();
                let mut sources = Vec::new();
                for (source_order, (source_id, source_text)) in
                    transcript.searchable_sources().into_iter().enumerate()
                {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    let start = text.len();
                    text.push_str(&source_text);
                    sources.push(SearchSourceSpan {
                        start,
                        end: text.len(),
                        source_id,
                        source_order,
                    });
                }
                entries.push(SearchEntry {
                    session_id: session.id.clone(),
                    turn_index: Some(index),
                    label: format!(
                        "{} · turn {}",
                        title.unwrap_or("Conversation"),
                        turn.turn_index + 1
                    ),
                    text,
                    sources,
                });
            }
        }
        self.search_entries = entries;
    }

    fn update_search(&mut self) {
        let query = self.search_query.trim().to_lowercase();
        self.search_hits.clear();
        if query.is_empty() {
            self.search_index = 0;
            return;
        }
        self.search_hits = self
            .search_entries
            .iter()
            .filter_map(|entry| {
                let match_offset = find_case_insensitive(&entry.text, &query)?;
                let source = entry
                    .sources
                    .iter()
                    .find(|source| source.start <= match_offset && match_offset < source.end)
                    .or_else(|| entry.sources.last());
                let anchor =
                    entry
                        .turn_index
                        .zip(source)
                        .map(|(turn_index, source)| TranscriptAnchor {
                            turn_index,
                            source_id: source.source_id.clone(),
                            source_order: source.source_order,
                            byte_offset: match_offset
                                .saturating_sub(source.start)
                                .min(source.end.saturating_sub(source.start)),
                        });
                Some(SearchHit {
                    session_id: entry.session_id.clone(),
                    turn_index: entry.turn_index,
                    anchor,
                    label: entry.label.clone(),
                    excerpt: search_excerpt(&entry.text, &query),
                })
            })
            .collect();
        self.search_index = self
            .search_index
            .min(self.search_hits.len().saturating_sub(1));
    }

    fn open_session(
        &mut self,
        session_id: &str,
        turn_index: Option<usize>,
        anchor: Option<TranscriptAnchor>,
    ) -> bool {
        let Some(session) = self
            .sessions
            .iter()
            .find(|entry| entry.id == session_id)
            .cloned()
        else {
            match self.catalog.get(session_id) {
                Ok(session) => self.sessions.push(session),
                Err(error) => {
                    self.set_blocking_status(format!("Could not reopen session: {error}"));
                    return false;
                }
            }
            self.rebuild_search_entries();
            return self.open_session(session_id, turn_index, anchor);
        };
        let target_key = self
            .view_aliases
            .get(session_id)
            .cloned()
            .unwrap_or_else(|| session_id.to_string());
        if target_key == self.state_key {
            if let Some(index) = turn_index {
                let turn_index = index.min(self.transcript.len().saturating_sub(1));
                let anchor = anchor.unwrap_or(TranscriptAnchor {
                    turn_index,
                    source_id: TranscriptSourceId::Prompt,
                    source_order: 0,
                    byte_offset: 0,
                });
                self.open_inspector_at_anchor(turn_index, anchor);
            } else {
                self.focused_tool = None;
            }
            self.screen = Screen::Conversation;
            return true;
        }
        if let Err(error) = self.persist_draft() {
            self.set_blocking_status(format!("Could not save the current draft: {error}"));
            self.screen = Screen::Conversation;
            return false;
        }
        let (incoming, from_catalog) = if let Some(saved) = self.views.remove(&target_key) {
            (saved, false)
        } else {
            (ConversationState::from_catalog(&session), true)
        };
        self.view_aliases
            .insert(session.id.clone(), incoming.state_key.clone());
        let outgoing = std::mem::replace(&mut self.view, incoming);
        self.views.insert(outgoing.state_key.clone(), outgoing);
        self.screen = Screen::Conversation;
        self.show_help = false;
        self.palette = None;
        self.inspector_open = turn_index.is_some();
        if let Some(index) = turn_index {
            let turn_index = index.min(self.transcript.len().saturating_sub(1));
            let anchor = anchor.unwrap_or(TranscriptAnchor {
                turn_index,
                source_id: TranscriptSourceId::Prompt,
                source_order: 0,
                byte_offset: 0,
            });
            self.open_inspector_at_anchor(turn_index, anchor);
        } else {
            self.focused_tool = None;
        }
        if self.turn_status.is_active() {
            self.status =
                "This session's turn is still running in the background; its stream continues here."
                    .to_string();
        } else {
            match session_action_status(&session) {
                (status, true) => self.set_blocking_status(status),
                (status, false) => self.status = status,
            }
            if from_catalog {
                self.reconcile_submission(&session);
            }
        }
        true
    }

    fn open_inspector_at_anchor(&mut self, turn_index: usize, anchor: TranscriptAnchor) {
        self.inspector_open = true;
        self.inspector_turn = turn_index.min(self.transcript.len().saturating_sub(1));
        self.transcript_follow_tail = false;
        self.transcript_anchor = Some(anchor.clone());
        self.transcript_new_content = false;
        self.focused_tool =
            matches!(&anchor.source_id, TranscriptSourceId::Tool { .. }).then_some(anchor);
        self.inspector_field = self
            .focused_tool
            .as_ref()
            .and_then(|focused| match &focused.source_id {
                TranscriptSourceId::Tool {
                    round_index,
                    tool_use_id,
                } => self
                    .transcript
                    .get(self.inspector_turn)
                    .and_then(|turn| turn.tool_detail_field_index(*round_index, tool_use_id)),
                _ => None,
            })
            .unwrap_or(0);
        self.inspector_scroll = 0;
        self.inspector_scroll_step = 1;
    }

    fn focus_tool_row(&mut self, direction: isize) {
        let tools = self
            .transcript
            .iter()
            .enumerate()
            .filter(|(_, turn)| turn.has_tool_rows())
            .flat_map(|(turn_index, turn)| {
                turn.source_blocks().into_iter().enumerate().filter_map(
                    move |(source_order, block)| {
                        matches!(&block.source_id, TranscriptSourceId::Tool { .. }).then_some(
                            TranscriptAnchor {
                                turn_index,
                                source_id: block.source_id,
                                source_order,
                                byte_offset: 0,
                            },
                        )
                    },
                )
            })
            .collect::<Vec<_>>();
        if tools.is_empty() {
            self.status = "No tool rows in this conversation".to_string();
            return;
        }

        let current_index = self.focused_tool.as_ref().and_then(|focused| {
            tools
                .iter()
                .position(|candidate| same_tool_anchor(candidate, focused))
        });
        let target_index = if let Some(current_index) = current_index {
            if direction < 0 {
                current_index.checked_sub(1)
            } else {
                (current_index + 1 < tools.len()).then_some(current_index + 1)
            }
        } else if direction < 0 {
            let current = self.transcript_anchor.as_ref();
            tools.iter().rposition(|candidate| {
                current.is_none_or(|anchor| anchor_precedes(candidate, anchor))
            })
        } else {
            let current = self.transcript_anchor.as_ref();
            tools.iter().position(|candidate| {
                current.is_none_or(|anchor| anchor_precedes(anchor, candidate))
            })
        };
        let Some(target) = target_index.and_then(|index| tools.get(index)).cloned() else {
            self.status = if direction < 0 {
                "No earlier tool rows".to_string()
            } else {
                "No later tool rows".to_string()
            };
            return;
        };
        self.inspector_open = false;
        self.focused_tool = Some(target.clone());
        self.transcript_follow_tail = false;
        self.transcript_anchor = Some(target);
        self.transcript_new_content = false;
        self.status = "Tool row focused · Ctrl-Up/Down move · F4 inspect".to_string();
    }

    /// Opens the session picker when a session has something to choose;
    /// otherwise starts the first draft in the launch directory, or asks for a
    /// workspace when the launch directory could not be resolved.
    fn open_initial_screen(&mut self, launch: Result<PathBuf, String>) {
        let launch_error = match launch {
            Ok(directory) => {
                self.launch_dir = Some(directory);
                None
            }
            Err(error) => Some(error),
        };
        if self.sessions.iter().any(|session| !is_empty_draft(session)) {
            self.screen = Screen::SessionPicker;
            self.status = match launch_error {
                Some(error) => {
                    format!("{error}. New sessions use the viewed workspace or ask for one.")
                }
                None => "Choose an existing session or create a new one".to_string(),
            };
            return;
        }
        let Some(launch_dir) = self.launch_dir.clone() else {
            self.screen = Screen::Workspace;
            self.workspace_return = Screen::Warning;
            self.set_blocking_status(format!(
                "{}. Enter an existing workspace path.",
                launch_error.unwrap_or_default()
            ));
            return;
        };
        // The empty draft of the launch folder is taken again, so a second
        // start does not leave a second draft behind. A draft with a model of
        // its own is not taken: that choice is for its conversation only.
        let session = match self
            .sessions
            .iter()
            .find(|session| {
                is_empty_draft(session)
                    && session.model.is_none()
                    && session
                        .name
                        .as_deref()
                        .is_none_or(|name| name.trim().is_empty())
                    && session.cwd.as_deref() == Some(launch_dir.as_path())
            })
            .cloned()
        {
            Some(session) => session,
            None => match self
                .catalog
                .create_draft(SessionInterface::Tui, None, Some(&launch_dir))
            {
                Ok(session) => session,
                Err(error) => {
                    self.screen = Screen::Workspace;
                    self.workspace_return = Screen::Warning;
                    self.set_blocking_status(format!("Could not create a session draft: {error}"));
                    return;
                }
            },
        };
        let draft_id = session.id.clone();
        self.activate_new_session(session);
        if !self.warning_acknowledged {
            // Esc on the warning re-targets this draft instead of leaving an
            // unused launch-directory draft behind.
            self.workspace_flow = WorkspaceFlow::ReplaceSession(draft_id);
        }
    }

    fn create_session(&mut self) {
        let Some(workspace) = self.launch_dir.clone().or_else(|| self.workspace.clone()) else {
            self.workspace_input.clear();
            self.workspace_flow = WorkspaceFlow::NewSession;
            self.screen = Screen::Workspace;
            self.workspace_return = Screen::Conversation;
            self.status = "Choose a workspace for the new session".to_string();
            return;
        };
        if let Err(error) = self.persist_draft() {
            self.set_blocking_status(format!("Could not save the current draft: {error}"));
            self.screen = Screen::Conversation;
            return;
        }
        match self
            .catalog
            .create_draft(SessionInterface::Tui, None, Some(&workspace))
        {
            Ok(session) => self.activate_new_session(session),
            Err(error) => self.set_blocking_status(format!("Could not create a session: {error}")),
        }
    }

    fn activate_new_session(&mut self, session: CatalogSession) {
        let mut incoming = ConversationState::from_catalog(&session);
        incoming.state_key = session.id.clone();
        let outgoing = std::mem::replace(&mut self.view, incoming);
        if let Some(session_id) = outgoing.session_id.as_ref() {
            self.view_aliases
                .insert(session_id.clone(), outgoing.state_key.clone());
        }
        self.views.insert(outgoing.state_key.clone(), outgoing);
        self.workspace_flow = WorkspaceFlow::Initial;
        self.screen = if self.warning_acknowledged {
            Screen::Conversation
        } else {
            Screen::Warning
        };
        self.inspector_open = false;
        self.refresh_sessions();
        self.status = if self.warning_acknowledged {
            "Ready".to_string()
        } else {
            "Review and acknowledge the first-run warning".to_string()
        };
    }

    fn visible_session_indices(&self) -> Vec<usize> {
        let filter = self.session_filter.trim().to_lowercase();
        self.sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| {
                filter.is_empty()
                    || session
                        .name
                        .as_deref()
                        .unwrap_or(&session.id)
                        .to_lowercase()
                        .contains(&filter)
            })
            .map(|(index, _)| index)
            .collect()
    }

    fn selected_session(&self) -> Option<&CatalogSession> {
        let visible = self.visible_session_indices();
        visible
            .get(self.picker_index)
            .and_then(|index| self.sessions.get(*index))
    }

    fn begin_rename_selected(&mut self) {
        let Some((id, name)) = self
            .selected_session()
            .map(|session| (session.id.clone(), session.name.clone()))
        else {
            self.status = "Choose a session to rename".to_string();
            return;
        };
        self.dialog_target = Some(id);
        self.dialog_input = name.unwrap_or_default();
        self.screen = Screen::Rename;
    }

    fn begin_workspace_replacement(&mut self, session_id: &str) {
        if !self.open_session(session_id, None, None) {
            return;
        }
        if let Some(session) = self
            .sessions
            .iter()
            .find(|session| session.id == session_id)
        {
            self.workspace_input = session
                .cwd
                .as_deref()
                .map(Path::display)
                .map(|path| path.to_string())
                .unwrap_or_default();
        } else {
            self.workspace_input.clear();
        }
        self.workspace_flow = WorkspaceFlow::ReplaceSession(session_id.to_string());
        self.screen = Screen::Workspace;
        self.workspace_return = Screen::Conversation;
        self.status = "Choose an existing replacement workspace, then press Enter".to_string();
    }

    fn begin_session_picker(&mut self) {
        self.refresh_sessions();
        self.session_filter.clear();
        self.picker_searching = false;
        self.picker_index = self
            .sessions
            .iter()
            .position(|session| {
                session.id == self.session_id.as_deref().unwrap_or_default()
                    || session.id == self.draft_id.as_deref().unwrap_or_default()
            })
            .unwrap_or(0);
        self.screen = Screen::SessionPicker;
    }

    fn begin_search(&mut self) {
        self.refresh_sessions();
        self.search_query.clear();
        self.search_hits.clear();
        self.search_index = 0;
        self.screen = Screen::Search;
    }

    fn begin_export(&mut self) {
        if self.transcript.is_empty() {
            self.status = "There is no transcript to export".to_string();
            return;
        }
        self.dialog_input = "leg-transcript.json".to_string();
        self.overwrite_export = None;
        self.screen = Screen::Export;
    }

    fn begin_attach_file(&mut self) {
        if self.current_record_id().is_none() {
            self.set_blocking_status("Choose a workspace before attaching an image");
            return;
        }
        self.palette = None;
        self.dialog_input.clear();
        self.overwrite_export = None;
        self.screen = Screen::AttachFile;
        self.status = "JPEG, PNG, GIF, or WebP; 10 MB per image, 32 MB per turn".to_string();
    }

    /// Opens the provider settings screen with the saved values.
    fn begin_provider_settings(&mut self) {
        // The file may have changed since the program started.
        self.provider_state.refresh();
        self.provider_draft = self
            .provider_state
            .saved_settings()
            .map(ProviderDraft::from_saved)
            .unwrap_or_default();
        // The key is the one thing a newcomer has, so the cursor starts there.
        self.provider_field = ProviderField::ApiKey;
        self.provider_notice = String::new();
        self.provider_return = self.screen;
        self.provider_previous_status =
            std::mem::replace(&mut self.status, "Provider settings".to_string());
        self.screen = Screen::ProviderSettings;
    }

    /// Shows the provider settings screen before the first turn, when nothing
    /// else supplies a credential.
    fn begin_provider_setup(&mut self) {
        if !self.provider_state.needs_setup() {
            return;
        }
        self.provider_draft = ProviderDraft::default();
        // The key is the one thing a newcomer has, so the cursor starts there.
        self.provider_field = ProviderField::ApiKey;
        self.provider_notice = String::new();
        self.provider_return = self.screen;
        self.provider_previous_status = std::mem::replace(
            &mut self.status,
            "Set the provider key to start".to_string(),
        );
        self.screen = Screen::ProviderSettings;
    }

    /// The status the provider settings screen replaced, with the new one in
    /// front of it.
    fn take_previous_status(&mut self, message: &str) -> String {
        let previous = std::mem::take(&mut self.provider_previous_status);
        if previous.is_empty() {
            message.to_string()
        } else {
            format!("{previous} · {message}")
        }
    }

    /// Leaves the provider settings screen without saving.
    fn close_provider_settings(&mut self) {
        self.screen = self.provider_return;
        self.provider_notice.clear();
        self.status = self.take_previous_status("Provider settings were not saved");
    }

    /// Saves the provider settings in the per-user file.
    fn save_provider_settings(&mut self) {
        let saved = self.provider_state.saved_settings().cloned();
        let path = self.provider_state.path.clone();
        match provider_settings::save(&self.provider_draft, saved.as_ref(), path.as_deref()) {
            Ok((path, settings)) => {
                self.provider_state.saved = Ok(Some(settings.clone()));
                // The typed key leaves the draft with the screen.
                self.provider_draft = ProviderDraft::from_saved(&settings);
                self.screen = self.provider_return;
                self.provider_notice.clear();
                let message = format!("Provider settings saved to {}", path.display());
                self.status = self.take_previous_status(&message);
            }
            Err(error) => {
                self.provider_notice = error;
            }
        }
    }

    /// Changes the provider and clears the message of the last refused save,
    /// which belonged to the provider that was refused.
    fn change_provider(&mut self, up: bool) {
        let before = self.provider_draft.provider;
        if up {
            self.provider_draft.previous_provider();
        } else {
            self.provider_draft.next_provider();
        }
        if self.provider_draft.provider != before {
            self.provider_notice.clear();
        }
    }

    /// The key handling of the provider settings screen.
    fn handle_provider_settings_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('u') {
            self.provider_draft.clear(self.provider_field);
            return;
        }
        match key.code {
            KeyCode::Esc => self.close_provider_settings(),
            KeyCode::Enter => self.save_provider_settings(),
            KeyCode::Tab => self.provider_field = self.provider_field.next(),
            KeyCode::BackTab => self.provider_field = self.provider_field.previous(),
            KeyCode::Up => self.change_provider(true),
            KeyCode::Down => self.change_provider(false),
            KeyCode::Backspace => self.provider_draft.pop(self.provider_field),
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !character.is_control() =>
            {
                self.provider_draft.push(self.provider_field, character);
            }
            _ => {}
        }
    }

    fn handle_attach_file_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('u') {
            self.dialog_input.clear();
            return;
        }
        match key.code {
            KeyCode::Esc => {
                self.screen = Screen::Conversation;
                self.status = "Attachment cancelled".to_string();
            }
            KeyCode::Enter if self.dialog_input.trim().is_empty() => {
                self.status = "Enter an image file path".to_string();
            }
            KeyCode::Enter => {
                let path = self.resolve_output_path();
                self.screen = Screen::Conversation;
                let acquired = attachments::read_image_file(&path);
                self.attach_acquired_image(acquired);
            }
            KeyCode::Backspace => {
                self.dialog_input.pop();
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !character.is_control() =>
            {
                self.dialog_input.push(character);
            }
            _ => {}
        }
    }

    /// Attaches an image the native host announced at the composer cursor.
    /// A notice never becomes prompt text: when the composer cannot take the
    /// image, its handoff file is discarded and the status says why.
    fn attach_host_image(&mut self, notice: Result<host_attachments::HostNotice, String>) {
        let notice = match notice {
            Ok(notice) => notice,
            Err(message) => {
                self.set_blocking_status(message);
                return;
            }
        };
        let blocked = if self.screen != Screen::Conversation
            || self.show_help
            || self.palette.is_some()
            || self.retry_confirmation.is_some()
            || self.attachment_chooser.is_some()
        {
            Some("Close the open dialog first.".to_string())
        } else {
            self.action_disabled_reason(PaletteAction::AttachImage)
        };
        let Some(inbox) = self.host_attachments.as_ref() else {
            return;
        };
        if let Some(reason) = blocked {
            inbox.discard(&notice);
            self.set_blocking_status(format!("Image not attached: {reason}"));
            return;
        }
        let acquired = inbox.take(&notice);
        self.attach_acquired_image(acquired);
    }

    fn paste_clipboard_image(&mut self) {
        if self.current_record_id().is_none() {
            self.set_blocking_status("Choose a workspace before attaching an image");
            return;
        }
        let acquired = attachments::clipboard_image(self.clipboard.as_mut());
        self.attach_acquired_image(acquired);
    }

    /// Stages validated bytes and records the image in the saved draft at the
    /// composer cursor. Nothing is staged when validation fails, and a staged
    /// image whose draft cannot be saved is discarded.
    fn attach_acquired_image(&mut self, acquired: Result<attachments::AcquiredImage, String>) {
        let image = match acquired {
            Ok(image) => image,
            Err(message) => {
                if message.ends_with("cancelled") {
                    self.status = message;
                } else {
                    self.set_blocking_status(message);
                }
                return;
            }
        };
        let existing = self
            .draft_image_entries()
            .into_iter()
            .map(|(_, image)| image.attachment.clone())
            .collect::<Vec<AttachmentRef>>();
        let staged = match self.catalog.stage_draft_image(
            &image.bytes,
            image.declared_media_type,
            &image.label,
            &existing,
        ) {
            Ok(staged) => staged,
            Err(error) => {
                self.set_blocking_status(error.to_string());
                return;
            }
        };
        if image
            .expected_sha256
            .as_deref()
            .is_some_and(|expected| expected != staged.attachment.sha256)
        {
            let _ = self.catalog.discard_draft_image(&staged.attachment);
            self.set_blocking_status(format!(
                "{}: changed during the handoff; attach it again",
                staged.label
            ));
            return;
        }
        let Some(marker) = self.register_draft_image(staged.clone()) else {
            let _ = self.catalog.discard_draft_image(&staged.attachment);
            self.set_blocking_status("This draft cannot hold more images");
            return;
        };
        self.composer.insert_image_marker(marker);
        if let Err(error) = self.persist_draft() {
            self.composer.remove_image_marker(marker);
            self.draft_images.remove(&marker);
            let _ = self.catalog.discard_draft_image(&staged.attachment);
            self.set_blocking_status(format!("Could not save the image draft: {error}"));
            return;
        }
        self.mark_active_draft_edited(true);
        self.status = format!(
            "Attached {} · {} · {}",
            staged.label,
            staged.attachment.media_type,
            attachments::format_byte_size(staged.attachment.byte_len)
        );
    }

    fn begin_attachment_chooser(&mut self) {
        if self.draft_image_entries().is_empty() {
            self.status = "No draft images to remove".to_string();
            return;
        }
        self.palette = None;
        self.attachment_chooser = Some(0);
        self.status = "Choose a draft image to remove".to_string();
    }

    fn handle_attachment_chooser_key(&mut self, key: KeyEvent) {
        let entries = self
            .draft_image_entries()
            .into_iter()
            .map(|(marker, _)| marker)
            .collect::<Vec<_>>();
        let selected = self
            .attachment_chooser
            .unwrap_or_default()
            .min(entries.len().saturating_sub(1));
        match key.code {
            KeyCode::Esc => {
                self.attachment_chooser = None;
                self.status = "Image removal cancelled".to_string();
            }
            KeyCode::Up => self.attachment_chooser = Some(selected.saturating_sub(1)),
            KeyCode::Down => {
                self.attachment_chooser = Some((selected + 1).min(entries.len().saturating_sub(1)));
            }
            KeyCode::Enter | KeyCode::Delete => {
                self.attachment_chooser = None;
                if let Some(marker) = entries.get(selected).copied() {
                    self.remove_draft_image(marker);
                }
            }
            _ => {}
        }
    }

    /// Removes one image from the draft. Saving the draft without it releases
    /// its staged bytes unless a pending submission still owns them.
    fn remove_draft_image(&mut self, marker: char) {
        let label = self
            .draft_images
            .get(&marker)
            .map(|image| image.label.clone())
            .unwrap_or_default();
        if !self.composer.remove_image_marker(marker) {
            return;
        }
        self.mark_active_draft_edited(true);
        self.status = match self.persist_draft() {
            Ok(()) => format!("Removed {label} from the draft"),
            Err(error) => format!("Removed {label}; the draft could not be saved: {error}"),
        };
    }

    fn current_record_id(&self) -> Option<&str> {
        self.session_id.as_deref().or(self.draft_id.as_deref())
    }

    fn current_catalog_session(&self) -> Option<&CatalogSession> {
        let id = self.current_record_id()?;
        self.sessions.iter().find(|session| session.id == id)
    }

    fn current_session_title(&self) -> String {
        self.current_catalog_session()
            .and_then(|session| session.name.as_deref())
            .filter(|name| !name.trim().is_empty())
            .map(sanitize::terminal_safe_text)
            .unwrap_or_else(|| "Untitled conversation".to_string())
    }

    fn has_any_active_session(&self) -> bool {
        self.turn_status.is_active()
            || self.views.values().any(|view| view.turn_status.is_active())
            || self
                .sessions
                .iter()
                .any(|session| session.run_state == CatalogRunState::Active)
    }

    fn has_unverified_session_owner(&self) -> bool {
        self.sessions
            .iter()
            .any(|session| session.run_state == CatalogRunState::Unknown)
    }

    fn action_disabled_inputs(&self) -> ActionDisabledInputs {
        let current_session = self.current_catalog_session();
        ActionDisabledInputs {
            current_busy: self.turn_status.is_active()
                || current_session
                    .is_some_and(|session| session.run_state == CatalogRunState::Active),
            current_owner_unverified: current_session
                .is_some_and(|session| session.run_state == CatalogRunState::Unknown),
            current_read_only: self.read_only
                || current_session.is_some_and(|session| session.read_only),
            workspace_available: self.workspace.as_ref().is_some_and(|path| path.is_dir()),
            has_any_active_session: self.has_any_active_session(),
            has_unverified_session_owner: self.has_unverified_session_owner(),
            background_stop_targets: self.background_stop_targets(),
        }
    }

    fn action_disabled_reason(&self, action: PaletteAction) -> Option<String> {
        let inputs = self.action_disabled_inputs();
        self.action_disabled_reason_with_inputs(action, &inputs)
    }

    /// The reason at this moment: a bounded batch of turn messages and the
    /// ownership are read first, so a stale state decides nothing.
    fn current_disabled_reason(&mut self, action: PaletteAction) -> Option<String> {
        self.receive_turn_messages(MAX_TURN_MESSAGES_PER_CYCLE);
        self.refresh_sessions();
        self.action_disabled_reason(action)
    }

    fn action_disabled_reason_with_inputs(
        &self,
        action: PaletteAction,
        inputs: &ActionDisabledInputs,
    ) -> Option<String> {
        match action {
            PaletteAction::Sessions if self.sessions.is_empty() => {
                Some("No sessions to browse.".to_string())
            }
            PaletteAction::Rename if self.current_record_id().is_none() => {
                Some("No session is open.".to_string())
            }
            PaletteAction::Rename if inputs.current_busy => {
                Some("Session has an active turn.".to_string())
            }
            PaletteAction::Rename if inputs.current_owner_unverified => {
                Some("Session ownership could not be verified.".to_string())
            }
            PaletteAction::Workspace if inputs.current_busy => {
                Some("Session has an active turn.".to_string())
            }
            PaletteAction::Workspace if inputs.current_owner_unverified => {
                Some("Session ownership could not be verified.".to_string())
            }
            PaletteAction::Search if self.sessions.is_empty() => {
                Some("No saved session data to search.".to_string())
            }
            PaletteAction::Inspect if self.transcript.is_empty() => {
                Some("No transcript fields to inspect.".to_string())
            }
            PaletteAction::CopyField
                if !self.inspector_open || self.selected_detail_field().is_none() =>
            {
                Some("Open the inspector and select a field.".to_string())
            }
            PaletteAction::SaveField
                if (!self.inspector_open || self.selected_detail_field().is_none())
                    && self.copy_text.is_none() =>
            {
                Some("Open the inspector or copy a field first.".to_string())
            }
            PaletteAction::Export if self.transcript.is_empty() => {
                Some("No transcript to export.".to_string())
            }
            PaletteAction::Retry if self.session_id.is_none() => {
                Some("No saved session to retry.".to_string())
            }
            PaletteAction::Retry if inputs.current_busy => {
                Some("Session has an active turn.".to_string())
            }
            PaletteAction::Retry if inputs.current_owner_unverified => {
                Some("Session ownership could not be verified.".to_string())
            }
            PaletteAction::Retry if inputs.current_read_only => {
                Some("Session is read-only.".to_string())
            }
            PaletteAction::Retry if !inputs.workspace_available => {
                Some("Recorded workspace is missing.".to_string())
            }
            PaletteAction::Retry
                if !self
                    .transcript
                    .last()
                    .is_some_and(TranscriptTurn::retryable) =>
            {
                Some("No eligible failed or incomplete latest turn.".to_string())
            }
            PaletteAction::ToggleRail if self.terminal_columns < SESSION_RAIL_MIN_COLUMNS => Some(
                format!("Available at {SESSION_RAIL_MIN_COLUMNS} columns and wider."),
            ),
            PaletteAction::Stop
                if inputs.current_owner_unverified
                    && !self.turn_status.is_active()
                    && inputs.background_stop_targets.is_empty() =>
            {
                Some("Session ownership could not be verified.".to_string())
            }
            PaletteAction::Stop if self.turn_status.is_stopping() => {
                Some("Current session is already stopping.".to_string())
            }
            PaletteAction::Stop if self.turn_status.is_active() && self.stop_handle.is_none() => {
                Some("Current session has no Stop control.".to_string())
            }
            PaletteAction::Stop
                if !self.turn_status.is_active()
                    && inputs.background_stop_targets.is_empty()
                    && self
                        .sessions
                        .iter()
                        .any(|session| session.run_state == CatalogRunState::Active) =>
            {
                Some("Active turn is owned by another interface.".to_string())
            }
            PaletteAction::Stop
                if !self.turn_status.is_active() && inputs.background_stop_targets.is_empty() =>
            {
                Some("No active TUI session to stop.".to_string())
            }
            PaletteAction::Exit if inputs.has_any_active_session => {
                let catalog_title = self
                    .sessions
                    .iter()
                    .find(|session| session.run_state == CatalogRunState::Active)
                    .and_then(|session| session.name.as_deref())
                    .filter(|name| !name.trim().is_empty())
                    .map(sanitize::terminal_safe_text);
                let active_title = catalog_title.unwrap_or_else(|| {
                    if self.turn_status.is_active() {
                        self.current_session_title()
                    } else {
                        inputs
                            .background_stop_targets
                            .first()
                            .map(|target| target.title.clone())
                            .unwrap_or_else(|| "session".to_string())
                    }
                });
                Some(format!("Active turn in {active_title}."))
            }
            PaletteAction::Exit if inputs.has_unverified_session_owner => {
                Some("Session ownership could not be verified.".to_string())
            }
            PaletteAction::AttachImage | PaletteAction::PasteImage
                if self.current_record_id().is_none() =>
            {
                Some("Choose a workspace first.".to_string())
            }
            PaletteAction::AttachImage | PaletteAction::PasteImage if inputs.current_read_only => {
                Some("Session is read-only.".to_string())
            }
            PaletteAction::RemoveImage if self.draft_image_entries().is_empty() => {
                Some("No draft images.".to_string())
            }
            _ => None,
        }
    }

    fn palette_entries(&self) -> Vec<PaletteEntry> {
        let inputs = self.action_disabled_inputs();
        let mut entries = vec![
            (
                PaletteAction::Sessions,
                "Browse/switch sessions".to_string(),
                "F3",
            ),
            (
                PaletteAction::NewConversation,
                "New conversation".to_string(),
                "F3 → N",
            ),
            (
                PaletteAction::Rename,
                "Rename current session".to_string(),
                "F3 → R",
            ),
            (
                PaletteAction::Workspace,
                "Choose/replace workspace".to_string(),
                "F3 → W",
            ),
            (
                PaletteAction::Search,
                "Search sessions and transcript".to_string(),
                "Ctrl-F",
            ),
            (
                PaletteAction::Inspect,
                "Inspect transcript".to_string(),
                "F4",
            ),
            (
                PaletteAction::CopyField,
                "Copy selected field".to_string(),
                "F5",
            ),
            (
                PaletteAction::SaveField,
                "Save selected field".to_string(),
                "F7",
            ),
            (PaletteAction::Export, "Export transcript".to_string(), "F6"),
            (
                PaletteAction::Retry,
                "Retry latest failed turn".to_string(),
                "Ctrl-R",
            ),
            (
                PaletteAction::ToggleRail,
                "Show/hide session rail".to_string(),
                "F8",
            ),
            (
                PaletteAction::Stop,
                if self.turn_status.is_active() {
                    format!("Stop {}", self.current_session_title())
                } else {
                    "Choose background session to stop".to_string()
                },
                "Ctrl-C",
            ),
            (
                PaletteAction::AttachImage,
                "Attach image file".to_string(),
                "F2",
            ),
            (
                PaletteAction::PasteImage,
                "Paste image from clipboard".to_string(),
                "F2",
            ),
            (
                PaletteAction::RemoveImage,
                "Remove draft image".to_string(),
                "F2",
            ),
            (
                PaletteAction::ProviderSettings,
                "Provider settings".to_string(),
                "F2",
            ),
            (PaletteAction::Help, "Keyboard help".to_string(), "F1"),
            (
                PaletteAction::Exit,
                "Exit and save drafts".to_string(),
                "Ctrl-C",
            ),
        ]
        .into_iter()
        .map(|(action, label, shortcut)| PaletteEntry {
            action,
            label,
            shortcut,
            disabled_reason: self.action_disabled_reason_with_inputs(action, &inputs),
        })
        .collect::<Vec<_>>();
        for entry in &mut entries {
            entry.label = sanitize::terminal_safe_text(&entry.label);
        }
        entries
    }

    fn filtered_palette_entries(&self) -> Vec<PaletteEntry> {
        let query = self
            .palette
            .as_ref()
            .map(|palette| palette.query.trim().to_lowercase())
            .unwrap_or_default();
        self.palette_entries()
            .into_iter()
            .filter(|entry| query.is_empty() || entry.label.to_lowercase().contains(&query))
            .collect()
    }

    fn begin_palette(&mut self) {
        self.refresh_sessions();
        self.palette = Some(PaletteState {
            query: String::new(),
            selected: 0,
            notice: None,
        });
        self.status = "Command palette open".to_string();
    }

    fn status_line(&self, width: usize) -> String {
        let (_, model) = status_provider_and_model(self);
        let model = if model == "not set" {
            "model not set".to_string()
        } else {
            format!("model: {}", sanitize::terminal_safe_text(&model))
        };
        let context = if self.transcript.is_empty() && self.turn_status == TurnStatus::Idle {
            "100%".to_string()
        } else {
            self.context_left
                .map(|n| format!("{n}%"))
                .unwrap_or_else(|| "unknown".to_string())
        };
        let middle = format!(" · {context} context left · ");
        let additions = match self.additional_directories.len() {
            0 => String::new(),
            count => format!(" +{count}"),
        };
        let workspace = self
            .workspace
            .as_deref()
            .map(|path| sanitize::terminal_safe_text(&path.display().to_string()))
            .unwrap_or_else(|| "(workspace not set)".to_string());
        let room = width.saturating_sub(UnicodeWidthStr::width(middle.as_str()) + additions.len());
        let model_width = room.saturating_sub(3);
        let name = if UnicodeWidthStr::width(model.as_str()) > model_width {
            model.strip_prefix("model: ").unwrap_or(&model)
        } else {
            &model
        };
        let model = truncate_to_width(name, model_width);
        let folder = tail_to_width(
            &workspace,
            room.saturating_sub(UnicodeWidthStr::width(model.as_str())),
        );
        format!("{model}{middle}{folder}{additions}")
    }

    /// Whether Esc stops the viewed turn now: anything open is closed first.
    fn esc_stops_turn(&self) -> bool {
        self.turn_status.is_active()
            && !self.turn_status.is_stopping()
            && !self.inspector_open
            && !self.show_help
            && self.info.is_none()
            && self.command_list.is_none()
            && self.file_list.is_none()
            && !self.stop_chooser_open
            && self.palette.is_none()
            && self.attachment_chooser.is_none()
            && self.retry_confirmation.is_none()
    }

    /// Keep the stop cue visible above the status line even with long notices.
    fn footer_rows(&self, width: usize) -> Vec<String> {
        let narrow = is_narrow(width.min(u16::MAX as usize) as u16);
        let message = self
            .footer_message()
            .map(|message| sanitize::terminal_safe_text(&message));
        let esc_stops_turn = self.esc_stops_turn();
        let mut rows = match message {
            Some(message) if narrow && esc_stops_turn => {
                let rows = wrap_phrases(&message, width);
                let mut rows = elide_rows(rows, MAX_NARROW_FOOTER_ROWS - 1, width);
                let fits = rows
                    .last_mut()
                    .is_some_and(|row| push_if_fits(row, " · ", ESC_STOPS_TURN, width));
                if !fits {
                    rows.push(ESC_STOPS_TURN.to_string());
                }
                rows
            }
            Some(message) if esc_stops_turn => {
                vec![truncate_to_width(
                    &format!("{ESC_STOPS_TURN} · {message}"),
                    width,
                )]
            }
            Some(message) if narrow => {
                elide_rows(wrap_phrases(&message, width), MAX_NARROW_FOOTER_ROWS, width)
            }
            Some(message) => vec![truncate_to_width(&message, width)],
            None if esc_stops_turn => vec![ESC_STOPS_TURN.to_string()],
            None => Vec::new(),
        };
        rows.push(self.status_line(width));
        rows
    }

    /// Notices and activity above the status line.
    fn footer_message(&self) -> Option<String> {
        if self.stop_chooser_open {
            return Some(
                "↑/↓ choose background session · Enter stop selected · Esc cancel".to_string(),
            );
        }
        if self.command_list.is_some() {
            return Some("↑/↓ move · Tab complete · Enter run · Esc close".to_string());
        }
        if self.file_list.is_some() {
            return Some("↑/↓ move · Tab/Enter insert · Esc close".to_string());
        }
        let detail = self
            .terminal_detail
            .as_deref()
            .or_else(|| (!self.status.is_empty()).then_some(self.status.as_str()))
            .unwrap_or_default();
        let blocked_reason = self.terminal_detail.is_some() || self.status_is_blocking();
        let background = self.background_activity_text();
        if blocked_reason {
            Some(detail.to_string())
        } else if !background.is_empty() && self.turn_status.is_active() {
            // Ctrl-C is for the viewed turn while it runs.
            Some(format!("Background: {background} · F3 sessions"))
        } else if !background.is_empty() {
            Some(format!(
                "Background: {background} · Ctrl-C choose Stop · F3 sessions"
            ))
        } else if !detail.is_empty() && detail != "Ready" {
            Some(detail.to_string())
        } else {
            None
        }
    }

    fn move_palette_selection(&mut self, direction: isize) {
        let count = self.filtered_palette_entries().len();
        let Some(palette) = self.palette.as_mut() else {
            return;
        };
        if count == 0 {
            palette.selected = 0;
        } else if direction < 0 {
            palette.selected = palette.selected.saturating_sub(1);
        } else {
            palette.selected = (palette.selected + 1).min(count - 1);
        }
        palette.notice = None;
    }

    fn normalize_palette_selection(&mut self) {
        let count = self.filtered_palette_entries().len();
        if let Some(palette) = self.palette.as_mut() {
            palette.selected = palette.selected.min(count.saturating_sub(1));
            if count == 0 {
                palette.selected = 0;
            }
        }
    }

    fn handle_palette_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('u') {
            if let Some(palette) = self.palette.as_mut() {
                palette.query.clear();
                palette.selected = 0;
                palette.notice = None;
            }
            return;
        }

        match key.code {
            KeyCode::Esc => {
                self.palette = None;
                self.status = "Composer focused".to_string();
            }
            KeyCode::Up => self.move_palette_selection(-1),
            KeyCode::Down => self.move_palette_selection(1),
            KeyCode::Enter => {
                let Some(action) = self
                    .filtered_palette_entries()
                    .get(self.palette.as_ref().map_or(0, |palette| palette.selected))
                    .map(|entry| entry.action)
                else {
                    return;
                };

                if let Some(reason) = self.current_disabled_reason(action) {
                    self.set_blocking_status(reason.clone());
                    if let Some(palette) = self.palette.as_mut() {
                        palette.notice = Some(reason);
                    }
                    self.normalize_palette_selection();
                    return;
                }
                self.palette = None;
                self.invoke_palette_action(action);
            }
            KeyCode::Backspace => {
                if let Some(palette) = self.palette.as_mut()
                    && let Some((start, _)) = palette.query.grapheme_indices(true).next_back()
                {
                    palette.query.truncate(start);
                    palette.selected = 0;
                    palette.notice = None;
                }
                self.normalize_palette_selection();
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !character.is_control() =>
            {
                if let Some(palette) = self.palette.as_mut() {
                    palette.query.push(character);
                    palette.selected = 0;
                    palette.notice = None;
                }
                self.normalize_palette_selection();
            }
            _ => {}
        }
    }

    fn invoke_palette_action(&mut self, action: PaletteAction) {
        match action {
            PaletteAction::Sessions => self.begin_session_picker(),
            PaletteAction::NewConversation => self.create_session(),
            PaletteAction::Rename => {
                self.begin_session_picker();
                self.begin_rename_selected();
            }
            PaletteAction::Workspace => {
                if let Some(session_id) = self.current_record_id().map(str::to_owned) {
                    self.begin_workspace_replacement(&session_id);
                } else {
                    self.workspace_flow = WorkspaceFlow::Initial;
                    self.workspace_input.clear();
                    self.screen = Screen::Workspace;
                    self.workspace_return = Screen::Conversation;
                    self.status = "Choose an existing workspace directory".to_string();
                }
            }
            PaletteAction::Search => self.begin_search(),
            PaletteAction::Inspect => self.toggle_inspector(),
            PaletteAction::CopyField => self.copy_selected_detail(),
            PaletteAction::SaveField => self.save_selected_field(),
            PaletteAction::Export => self.begin_export(),
            PaletteAction::Retry => {
                self.inspector_turn = self.transcript.len().saturating_sub(1);
                self.retry_selected_turn();
            }
            PaletteAction::ToggleRail => self.toggle_session_rail(),
            PaletteAction::Stop => self.stop_from_palette(),
            PaletteAction::Help => {
                self.show_help = true;
                self.help_scroll = 0;
            }
            PaletteAction::Exit => self.quit = true,
            PaletteAction::AttachImage => self.begin_attach_file(),
            PaletteAction::PasteImage => self.paste_clipboard_image(),
            PaletteAction::RemoveImage => self.begin_attachment_chooser(),
            PaletteAction::ProviderSettings => self.begin_provider_settings(),
        }
    }

    fn toggle_inspector(&mut self) {
        if self.inspector_open {
            self.inspector_open = false;
        } else if let Some(anchor) = self.focused_tool.clone() {
            self.open_inspector_at_anchor(anchor.turn_index, anchor);
        } else {
            self.inspector_open = true;
            self.inspector_turn = self.transcript.len().saturating_sub(1);
            self.inspector_field = 0;
            self.inspector_scroll = 0;
            self.inspector_scroll_step = 1;
        }
    }

    fn save_selected_field(&mut self) {
        if let Some((label, text)) = self.selected_detail_field() {
            self.copy_text = Some(text);
            self.begin_copy_fallback(&label);
        } else if self.copy_text.is_some() {
            self.begin_copy_fallback("selected transcript text");
        } else {
            self.status = "Open the inspector and select a transcript field first".to_string();
        }
    }

    fn selected_detail_field(&self) -> Option<(String, String)> {
        let turn = self.transcript.get(self.inspector_turn)?;
        let fields = turn.detail_fields();
        fields.get(self.inspector_field).cloned()
    }

    fn copy_selected_detail(&mut self) {
        if !self.inspector_open {
            self.status =
                "Open the per-turn inspector with F4, then select a field to copy".to_string();
            return;
        }
        let Some((label, text)) = self.selected_detail_field() else {
            self.status = "Open the inspector and select a transcript field first".to_string();
            return;
        };
        self.copy_to_clipboard(&label, text);
    }

    fn copy_to_clipboard(&mut self, label: &str, text: String) {
        self.copy_text = Some(text.clone());
        if text.len() > 100_000 || std::env::var("TERM").as_deref() == Ok("dumb") {
            self.begin_copy_fallback(label);
            return;
        }
        let sequence = osc52_sequence(&text);
        let result = io::stdout()
            .write_all(sequence.as_bytes())
            .and_then(|()| io::stdout().flush());
        match result {
            Ok(()) => {
                self.status = format!(
                    "Clipboard request sent for {label}. If blocked by the terminal, press F7 to save it to a file."
                );
            }
            Err(error) => {
                self.status =
                    format!("Clipboard failed: {error}; press F7 to save the selected text");
                self.begin_copy_fallback(label);
            }
        }
    }

    fn begin_copy_fallback(&mut self, label: &str) {
        self.dialog_input = "leg-copy.txt".to_string();
        self.overwrite_export = None;
        self.screen = Screen::CopyFallback;
        self.status = format!("Save selected text from {label} to a file");
    }

    fn export_text(&self) -> String {
        let turns = self
            .transcript
            .iter()
            .enumerate()
            .map(|(index, turn)| turn.export_value(index as u64))
            .collect::<Vec<_>>();
        serde_json::to_string_pretty(&serde_json::json!({
            "schema": "leg-tui.transcript/v1",
            "turns": turns,
        }))
        .unwrap_or_else(|_| "{\"schema\":\"leg-tui.transcript/v1\",\"turns\":[]}".to_string())
    }

    fn handle_session_picker_key(&mut self, key: KeyEvent) {
        if self.picker_searching {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('u') {
                self.session_filter.clear();
                self.picker_index = 0;
                return;
            }
            match key.code {
                KeyCode::Esc => {
                    self.picker_searching = false;
                    self.session_filter.clear();
                    self.picker_index = 0;
                }
                KeyCode::Enter => self.picker_searching = false,
                KeyCode::Backspace => {
                    self.session_filter.pop();
                    self.picker_index = 0;
                }
                KeyCode::Char(character)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !character.is_control() =>
                {
                    self.session_filter.push(character);
                    self.picker_index = 0;
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::F(3) => self.screen = Screen::Conversation,
            KeyCode::Up => self.picker_index = self.picker_index.saturating_sub(1),
            KeyCode::Down => {
                self.picker_index = (self.picker_index + 1)
                    .min(self.visible_session_indices().len().saturating_sub(1));
            }
            KeyCode::Enter => {
                if let Some(session_id) = self.selected_session().map(|session| session.id.clone())
                {
                    self.open_session(&session_id, None, None);
                }
            }
            KeyCode::Char('/') => self.picker_searching = true,
            KeyCode::Char('n' | 'N') => self.create_session(),
            KeyCode::Char('r' | 'R') => self.begin_rename_selected(),
            KeyCode::Char('w' | 'W') => {
                if let Some(session_id) = self.selected_session().map(|session| session.id.clone())
                {
                    self.begin_workspace_replacement(&session_id);
                }
            }
            KeyCode::Char('s' | 'S') => self.begin_search(),
            _ => {}
        }
    }

    fn handle_search_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.search_query.clear();
                self.search_hits.clear();
                self.screen = Screen::Conversation;
            }
            KeyCode::Up => self.search_index = self.search_index.saturating_sub(1),
            KeyCode::Down => {
                self.search_index =
                    (self.search_index + 1).min(self.search_hits.len().saturating_sub(1));
            }
            KeyCode::Enter => {
                if let Some(hit) = self.search_hits.get(self.search_index) {
                    let session_id = hit.session_id.clone();
                    let turn_index = hit.turn_index;
                    let anchor = hit.anchor.clone();
                    self.open_session(&session_id, turn_index, anchor);
                }
            }
            KeyCode::Backspace => {
                self.search_query.pop();
                self.update_search();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.search_query.clear();
                self.update_search();
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !character.is_control() =>
            {
                self.search_query.push(character);
                self.update_search();
            }
            _ => {}
        }
    }

    fn handle_rename_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('u') {
            self.dialog_input.clear();
            return;
        }
        match key.code {
            KeyCode::Esc => {
                self.dialog_target = None;
                self.screen = Screen::SessionPicker;
            }
            KeyCode::Enter => {
                let Some(session_id) = self.dialog_target.take() else {
                    self.screen = Screen::SessionPicker;
                    return;
                };
                let name = (!self.dialog_input.trim().is_empty())
                    .then(|| self.dialog_input.trim().to_string());
                match self.catalog.rename(&session_id, name) {
                    Ok(()) => {
                        self.refresh_sessions();
                        self.status = "Session renamed".to_string();
                        self.screen = Screen::SessionPicker;
                    }
                    Err(error) => {
                        self.set_blocking_status(format!("Could not rename session: {error}"))
                    }
                }
            }
            KeyCode::Backspace => {
                self.dialog_input.pop();
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !character.is_control() =>
            {
                self.dialog_input.push(character);
            }
            _ => {}
        }
    }

    fn handle_export_key(&mut self, key: KeyEvent) {
        if let Some(path) = self.overwrite_export.clone() {
            match key.code {
                KeyCode::Char('y' | 'Y') => {
                    self.overwrite_export = None;
                    self.finish_file_write(path, self.export_text(), true);
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                    self.overwrite_export = None;
                    self.screen = Screen::Conversation;
                    self.status = "Export cancelled".to_string();
                }
                _ => {}
            }
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('u') {
            self.dialog_input.clear();
            return;
        }
        match key.code {
            KeyCode::Esc => self.screen = Screen::Conversation,
            KeyCode::Enter => {
                let path = self.resolve_output_path();
                if path.exists() {
                    self.overwrite_export = Some(path.clone());
                    self.status = format!(
                        "{} exists. Replace it? Press Y to confirm, N to cancel.",
                        path.display()
                    );
                } else {
                    self.finish_file_write(path, self.export_text(), false);
                }
            }
            KeyCode::Backspace => {
                self.dialog_input.pop();
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !character.is_control() =>
            {
                self.dialog_input.push(character);
            }
            _ => {}
        }
    }

    fn handle_copy_fallback_key(&mut self, key: KeyEvent) {
        if let Some(path) = self.overwrite_export.clone() {
            match key.code {
                KeyCode::Char('y' | 'Y') => {
                    self.overwrite_export = None;
                    self.finish_file_write(path, self.copy_text.clone().unwrap_or_default(), true);
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                    self.overwrite_export = None;
                    self.screen = Screen::Conversation;
                    self.status = "Copy fallback cancelled".to_string();
                }
                _ => {}
            }
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('u') {
            self.dialog_input.clear();
            return;
        }
        match key.code {
            KeyCode::Esc => self.screen = Screen::Conversation,
            KeyCode::Enter => {
                let path = self.resolve_output_path();
                if path.exists() {
                    self.overwrite_export = Some(path.clone());
                    self.status = format!(
                        "{} exists. Replace it? Press Y to confirm, N to cancel.",
                        path.display()
                    );
                } else {
                    self.finish_file_write(path, self.copy_text.clone().unwrap_or_default(), false);
                }
            }
            KeyCode::Backspace => {
                self.dialog_input.pop();
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !character.is_control() =>
            {
                self.dialog_input.push(character);
            }
            _ => {}
        }
    }

    fn resolve_output_path(&self) -> PathBuf {
        let path = PathBuf::from(self.dialog_input.trim());
        if path.is_absolute() {
            path
        } else {
            self.workspace
                .as_ref()
                .map(|workspace| workspace.join(&path))
                .unwrap_or(path)
        }
    }

    fn finish_file_write(&mut self, path: PathBuf, content: String, replace: bool) {
        match write_export_file(&path, content.as_bytes(), replace) {
            Ok(()) => {
                self.status = format!("Saved {}", path.display());
                self.screen = Screen::Conversation;
            }
            Err(error) => {
                self.set_blocking_status(format!("Could not save {}: {error}", path.display()));
                self.overwrite_export = None;
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        let control_c =
            key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
        // While the terminal is too small the screen under the notice must
        // not act: only Ctrl-C still works.
        if self.terminal_too_small() && !control_c {
            return;
        }
        if self.stop_chooser_open {
            self.handle_stop_chooser_key(key);
            return;
        }
        if control_c {
            self.show_help = false;
            self.info = None;
            self.palette = None;
            self.command_list = None;
            self.file_list = None;
            self.attachment_chooser = None;
            self.handle_ctrl_c();
            return;
        }

        match self.screen {
            Screen::Workspace => self.handle_workspace_key(key),
            Screen::Warning => self.handle_warning_key(key),
            Screen::Conversation => self.handle_conversation_key(key),
            Screen::SessionPicker => self.handle_session_picker_key(key),
            Screen::Search => self.handle_search_key(key),
            Screen::Rename => self.handle_rename_key(key),
            Screen::Export => self.handle_export_key(key),
            Screen::CopyFallback => self.handle_copy_fallback_key(key),
            Screen::AttachFile => self.handle_attach_file_key(key),
            Screen::ProviderSettings => self.handle_provider_settings_key(key),
        }
    }

    fn handle_workspace_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => self.select_workspace(),
            KeyCode::Backspace => {
                self.workspace_input.pop();
                self.status = "Choose an existing directory".to_string();
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !character.is_control() =>
            {
                self.workspace_input.push(character);
                self.status = "Choose an existing directory".to_string();
            }
            KeyCode::Esc => self.leave_workspace(),
            _ => {}
        }
    }

    /// Esc leaves the workspace screen. A recorded folder stays the folder of
    /// the session, and the screen the workspace screen was opened from comes
    /// back. Without a recorded folder there is nowhere to go, so the screen
    /// stays and names Ctrl-C as the way out.
    fn leave_workspace(&mut self) {
        if self.workspace.is_none() {
            self.status = "No workspace yet. Press Ctrl-C to quit.".to_string();
            return;
        }
        self.workspace_input.clear();
        self.screen = self.workspace_return;
        if self.screen == Screen::Conversation {
            // A replacement that was left behind must not act on a later
            // choice of folder.
            self.workspace_flow = WorkspaceFlow::Initial;
        }
        self.status = "Workspace unchanged".to_string();
    }

    fn select_workspace(&mut self) {
        let candidate = PathBuf::from(self.workspace_input.trim());
        if !candidate.is_dir() {
            self.set_blocking_status(format!(
                "Workspace is not an existing directory: {}",
                candidate.display()
            ));
            return;
        }
        let canonical = match std::fs::canonicalize(&candidate) {
            Ok(path) => path,
            Err(error) => {
                self.set_blocking_status(format!("Could not open workspace: {error}"));
                return;
            }
        };
        let flow = self.workspace_flow.clone();
        if matches!(&flow, WorkspaceFlow::NewSession)
            && let Err(error) = self.persist_draft()
        {
            self.set_blocking_status(format!("Could not save the current draft: {error}"));
            return;
        }
        let result = match &flow {
            WorkspaceFlow::ReplaceSession(session_id) => self
                .catalog
                .set_workspace(session_id, canonical.as_path())
                .and_then(|()| self.catalog.get(session_id)),
            WorkspaceFlow::Initial | WorkspaceFlow::NewSession => {
                self.catalog
                    .create_draft(SessionInterface::Tui, None, Some(canonical.as_path()))
            }
        };
        match result {
            Ok(session) => match flow {
                WorkspaceFlow::Initial => self.activate_new_session(session),
                WorkspaceFlow::NewSession => self.activate_new_session(session),
                WorkspaceFlow::ReplaceSession(expected_id) => {
                    debug_assert_eq!(session.id, expected_id);
                    self.workspace = session.cwd.clone();
                    self.draft_id = Some(session.id.clone());
                    self.session_id =
                        (!session.id.starts_with("draft-")).then(|| session.id.clone());
                    self.read_only = session.read_only;
                    self.recovered = session.recovered;
                    self.view_aliases
                        .insert(session.id.clone(), self.state_key.clone());
                    self.workspace_flow = if self.warning_acknowledged {
                        WorkspaceFlow::Initial
                    } else {
                        WorkspaceFlow::ReplaceSession(expected_id)
                    };
                    self.screen = if self.warning_acknowledged {
                        Screen::Conversation
                    } else {
                        Screen::Warning
                    };
                    self.status = if self.warning_acknowledged {
                        "Replacement workspace selected".to_string()
                    } else {
                        "Review and acknowledge the first-run warning".to_string()
                    };
                    self.refresh_sessions();
                }
            },
            Err(error) => {
                self.set_blocking_status(format!("Could not create a session draft: {error}"))
            }
        }
    }

    fn handle_warning_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => self.acknowledge_warning(),
            KeyCode::Esc => {
                self.screen = Screen::Workspace;
                self.workspace_return = Screen::Warning;
                self.status = "Choose a workspace".to_string();
            }
            _ => {}
        }
    }

    fn acknowledge_warning(&mut self) {
        self.warning_acknowledged = true;
        self.workspace_flow = WorkspaceFlow::Initial;
        self.screen = Screen::Conversation;
        self.status = "Ready".to_string();
        let record_id = self
            .session_id
            .as_deref()
            .or(self.draft_id.as_deref())
            .map(str::to_owned);
        let Some(record_id) = record_id else {
            return;
        };
        match self.catalog.save_display_metadata(
            &record_id,
            WARNING_ACK_KEY.to_string(),
            serde_json::Value::Bool(true),
        ) {
            Ok(()) => self.refresh_sessions(),
            Err(error) => {
                self.status =
                    format!("Warning acknowledged for this run but could not be saved: {error}");
            }
        }
    }

    fn handle_conversation_key(&mut self, key: KeyEvent) {
        if self.retry_confirmation.is_some() {
            self.handle_retry_confirmation_key(key);
            return;
        }
        if self.attachment_chooser.is_some() {
            self.handle_attachment_chooser_key(key);
            return;
        }
        if self.show_help {
            match key.code {
                KeyCode::Esc | KeyCode::F(1) | KeyCode::Char('?') => {
                    self.show_help = false;
                    self.status = "Composer focused".to_string();
                }
                KeyCode::PageUp => {
                    self.help_scroll = self.help_scroll.saturating_sub(self.help_page_rows.max(1));
                }
                KeyCode::PageDown => {
                    self.help_scroll = self.help_scroll.saturating_add(self.help_page_rows.max(1));
                }
                _ => {}
            }
            return;
        }
        if self.info.is_some() {
            if key.code == KeyCode::Esc {
                self.info = None;
                self.status = "Composer focused".to_string();
            }
            return;
        }
        if self.palette.is_some() {
            self.handle_palette_key(key);
            return;
        }
        if self.command_list.is_some() && self.handle_command_list_key(key) {
            return;
        }
        if self.file_list.is_some() && self.handle_file_list_key(key) {
            return;
        }
        let opens_list = self.composer.text().is_empty() && key.code == KeyCode::Char('/');
        let filter = self.composer.text().to_string();
        let cursor = self.composer.cursor();
        self.handle_composer_key(key);
        if key.code == KeyCode::Char('@') && self.composer.cursor() == cursor + 1 {
            self.open_file_list(cursor);
        }
        self.filter_file_list();
        if opens_list && self.composer.text() == "/" {
            self.command_list = Some(0);
        } else if self.command_list.is_some() {
            let stays = self.screen == Screen::Conversation
                && !self.show_help
                && self.palette.is_none()
                && commands::is_partial_name(self.composer.text());
            if !stays {
                self.command_list = None;
            } else if self.composer.text() != filter {
                self.command_list = Some(0);
            }
        }
    }

    /// Handles the keys of the open command list. The other keys edit the
    /// draft, which filters it.
    fn handle_command_list_key(&mut self, key: KeyEvent) -> bool {
        if key.modifiers != KeyModifiers::NONE {
            return false;
        }
        let commands = commands::matching(self.composer.text());
        let selected = self.command_list.unwrap_or(0);
        let command = commands.get(selected).copied();
        match key.code {
            KeyCode::Esc => {
                self.command_list = None;
                self.status = "Composer focused".to_string();
            }
            KeyCode::Up => self.command_list = Some(selected.saturating_sub(1)),
            KeyCode::Down => {
                self.command_list = Some((selected + 1).min(commands.len().saturating_sub(1)));
            }
            KeyCode::Tab => {
                if let Some(command) = command {
                    self.complete_command(command);
                }
            }
            KeyCode::Enter => {
                self.command_list = None;
                match command {
                    Some(command) if !command.needs_argument() => self.run_command(command),
                    Some(command) => self.complete_command(command),
                    None => self.submit(),
                }
            }
            _ => return false,
        }
        true
    }

    /// Opens the file list for the `@` just typed at `start`, when that is the
    /// start of a word.
    fn open_file_list(&mut self, start: usize) {
        let starts_word = self.composer.text()[..start]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace);
        if starts_word && let Some(workspace) = self.workspace.clone() {
            let source = Arc::clone(&self.file_source);
            self.file_list = Some(FileList::open(start, workspace, source));
        }
    }

    /// Filters the file list by the draft, and closes it when the cursor left
    /// the word of the `@` or something else opened.
    fn filter_file_list(&mut self) {
        let Some(start) = self.file_list.as_ref().map(|list| list.start) else {
            return;
        };
        let query = self
            .composer
            .text()
            .get(start..self.composer.cursor())
            .and_then(|word| word.strip_prefix('@'))
            .filter(|query| !query.contains(char::is_whitespace))
            .map(str::to_string);
        let composing =
            self.screen == Screen::Conversation && !self.show_help && self.palette.is_none();
        match (query, self.file_list.as_mut()) {
            (Some(query), Some(list)) if composing => list.set_query(query),
            _ => self.file_list = None,
        }
    }

    /// Handles the keys of the open file list. The other keys edit the draft,
    /// which filters it.
    fn handle_file_list_key(&mut self, key: KeyEvent) -> bool {
        if key.modifiers != KeyModifiers::NONE {
            return false;
        }
        let Some(list) = self.file_list.as_mut() else {
            return false;
        };
        match key.code {
            KeyCode::Esc => {
                self.file_list = None;
                self.status = "Composer focused".to_string();
            }
            KeyCode::Up | KeyCode::Down => list.move_selection(key.code == KeyCode::Down),
            KeyCode::Tab | KeyCode::Enter => {
                if let Some(path) = list.selected_file() {
                    let mention = format!("{} ", files::mention(path));
                    let start = list.start;
                    self.file_list = None;
                    self.composer.replace_to_cursor(start, &mention);
                    self.mark_active_draft_edited(true);
                    self.status = "Ready".to_string();
                } else if key.code == KeyCode::Enter && !list.is_reading() {
                    // While the files are read, Enter would send half a path.
                    self.file_list = None;
                    self.submit();
                }
            }
            _ => return false,
        }
        true
    }

    /// Writes the name in the composer. A command with an argument waits for
    /// it there.
    fn complete_command(&mut self, command: &commands::Command) {
        if command.argument.is_empty() {
            self.composer.set_text(command.name.to_string());
            self.command_list = Some(0);
        } else {
            self.composer.set_text(format!("{} ", command.name));
            self.command_list = None;
            self.report_command(match command.action {
                CommandAction::Model => MODEL_USAGE,
                _ => ADD_DIR_USAGE,
            });
        }
    }

    /// Runs a command without an argument. When it cannot run, the draft
    /// stays and the footer says why.
    fn run_command(&mut self, command: &commands::Command) {
        match command.action {
            CommandAction::Palette(action) => {
                if let Some(reason) = self.current_disabled_reason(action) {
                    self.report_command(reason);
                    return;
                }
                self.clear_command();
                self.invoke_palette_action(action);
            }
            CommandAction::Status => {
                self.clear_command();
                self.provider_state.refresh();
                self.info = Some(InfoDialog::Status);
            }
            CommandAction::Model => {
                self.clear_command();
                self.provider_state.refresh();
                self.info = Some(InfoDialog::Model);
            }
            CommandAction::CopyAnswer => {
                // The answer of the running turn is not complete yet.
                let finished = self
                    .transcript
                    .len()
                    .saturating_sub(usize::from(self.turn_status.is_active()));
                let answer = self.transcript[..finished]
                    .iter()
                    .rev()
                    .find_map(TranscriptTurn::answer_text);
                let Some(answer) = answer else {
                    self.report_command("No answer to copy yet.");
                    return;
                };
                self.clear_command();
                self.copy_to_clipboard("the last answer", answer);
            }
            CommandAction::AddDirectory => self.report_command(ADD_DIR_USAGE),
        }
    }

    fn clear_command(&mut self) {
        self.composer.clear();
        self.mark_active_draft_edited(true);
        self.terminal_detail = None;
    }

    /// Shows why a command did not run. The footer prefers the detail of the
    /// last turn, which the conversation shows too, so that one goes.
    fn report_command(&mut self, message: impl Into<String>) {
        self.terminal_detail = None;
        self.set_blocking_status(message);
    }

    fn handle_composer_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('f') {
            self.begin_search();
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('p') {
            self.begin_palette();
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('z') {
            let changed = self.composer.undo();
            self.mark_active_draft_edited(changed);
            self.status = "Ready".to_string();
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('y') {
            let changed = self.composer.redo();
            self.mark_active_draft_edited(changed);
            self.status = "Ready".to_string();
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::End {
            self.scroll_to_newest();
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Up {
            self.focus_tool_row(-1);
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Down {
            self.focus_tool_row(1);
            return;
        }
        match key.code {
            KeyCode::Esc if self.inspector_open => self.inspector_open = false,
            // The lists leave the keys of a frame that is too small to show them.
            KeyCode::Esc if self.command_list.is_some() => self.command_list = None,
            KeyCode::Esc if self.file_list.is_some() => self.file_list = None,
            KeyCode::Esc => self.stop_with_esc(),
            KeyCode::F(1) => {
                self.show_help = true;
                self.help_scroll = 0;
            }
            KeyCode::F(2) => self.begin_palette(),
            KeyCode::F(3) => self.begin_session_picker(),
            KeyCode::F(4) => self.toggle_inspector(),
            KeyCode::F(5) => self.copy_selected_detail(),
            KeyCode::F(6) => self.begin_export(),
            KeyCode::F(7) => self.save_selected_field(),
            KeyCode::F(8) => self.toggle_session_rail(),
            KeyCode::Up if self.inspector_open => {
                self.inspector_field = self.inspector_field.saturating_sub(1);
                self.inspector_scroll = 0;
                self.inspector_scroll_step = 1;
            }
            KeyCode::Down if self.inspector_open => {
                let fields = self
                    .transcript
                    .get(self.inspector_turn)
                    .map(TranscriptTurn::detail_fields)
                    .unwrap_or_default();
                self.inspector_field =
                    (self.inspector_field + 1).min(fields.len().saturating_sub(1));
                self.inspector_scroll = 0;
                self.inspector_scroll_step = 1;
            }
            KeyCode::PageUp
                if self.inspector_open && key.modifiers.contains(KeyModifiers::SHIFT) =>
            {
                self.inspector_scroll = self
                    .inspector_scroll
                    .saturating_sub(self.inspector_scroll_step);
            }
            KeyCode::PageDown
                if self.inspector_open && key.modifiers.contains(KeyModifiers::SHIFT) =>
            {
                if let Some((_, value)) = self.selected_detail_field() {
                    self.inspector_scroll = next_inspector_scroll(
                        self.inspector_scroll,
                        self.inspector_scroll_step,
                        value.len(),
                    );
                }
            }
            KeyCode::Char('[') if self.inspector_open => {
                self.inspector_turn = self.inspector_turn.saturating_sub(1);
                self.inspector_field = 0;
                self.inspector_scroll = 0;
                self.inspector_scroll_step = 1;
            }
            KeyCode::Char(']') if self.inspector_open => {
                self.inspector_turn =
                    (self.inspector_turn + 1).min(self.transcript.len().saturating_sub(1));
                self.inspector_field = 0;
                self.inspector_scroll = 0;
                self.inspector_scroll_step = 1;
            }
            KeyCode::Char('r' | 'R')
                if self.inspector_open && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.retry_selected_turn();
            }
            KeyCode::Char('w' | 'W') if !self.has_workspace() && self.command_list.is_none() => {
                let id = self.session_id.clone().or_else(|| self.draft_id.clone());
                if let Some(id) = id {
                    self.begin_workspace_replacement(&id);
                } else {
                    self.screen = Screen::Workspace;
                    self.workspace_return = Screen::Conversation;
                }
            }
            KeyCode::PageUp => self.scroll_transcript_up(),
            KeyCode::PageDown => self.scroll_transcript_down(),
            KeyCode::Up | KeyCode::Down if key.modifiers.is_empty() => {
                let width = composer_width(self.terminal_columns);
                self.move_composer(key.code == KeyCode::Down, width);
            }
            KeyCode::Left => self.composer.move_left(),
            KeyCode::Right => self.composer.move_right(),
            KeyCode::Home => self.composer.move_home(),
            KeyCode::End => self.composer.move_end(),
            KeyCode::Backspace => {
                let changed = self.composer.backspace();
                self.mark_active_draft_edited(changed);
                self.status = "Ready".to_string();
            }
            KeyCode::Delete => {
                let changed = self.composer.delete();
                self.mark_active_draft_edited(changed);
                self.status = "Ready".to_string();
            }
            KeyCode::Enter if key.modifiers == KeyModifiers::NONE => self.submit(),
            KeyCode::Enter if key.modifiers == KeyModifiers::ALT => {
                let changed = self.composer.insert("\n");
                self.mark_active_draft_edited(changed);
                self.status = "Ready".to_string();
            }
            KeyCode::Char('j') if key.modifiers == KeyModifiers::CONTROL => {
                let changed = self.composer.insert("\n");
                self.mark_active_draft_edited(changed);
                self.status = "Ready".to_string();
            }
            KeyCode::Char('?')
                if self.composer.text().is_empty()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.show_help = true;
                self.help_scroll = 0;
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !character.is_control() =>
            {
                let changed = self.composer.insert(&character.to_string());
                self.mark_active_draft_edited(changed);
                self.status = "Ready".to_string();
            }
            _ => {}
        }
    }

    fn handle_paste(&mut self, pasted: &str) {
        // A notice of the native host goes through even when the terminal is
        // too small; every other paste is a key and must not act.
        let notice = self
            .host_attachments
            .is_some()
            .then(|| host_attachments::parse_notice(pasted))
            .flatten();
        if self.terminal_too_small() && notice.is_none() {
            return;
        }
        self.command_list = None;
        self.file_list = None;
        if let Some(notice) = notice {
            self.attach_host_image(notice);
            return;
        }
        if let Some(palette) = self.palette.as_mut() {
            palette.query.push_str(&normalize_paste(pasted));
            palette.selected = 0;
            palette.notice = None;
            self.normalize_palette_selection();
            return;
        }
        if self.screen == Screen::Search {
            self.search_query.push_str(&normalize_paste(pasted));
            self.update_search();
            return;
        }
        if self.screen == Screen::SessionPicker && self.picker_searching {
            self.session_filter.push_str(&normalize_paste(pasted));
            self.picker_index = 0;
            return;
        }
        if matches!(
            self.screen,
            Screen::Rename | Screen::Export | Screen::CopyFallback | Screen::AttachFile
        ) {
            self.dialog_input.push_str(&normalize_paste(pasted));
            return;
        }
        if self.screen == Screen::ProviderSettings {
            // A pasted key arrives whole; the space around it is trimmed when
            // the file is written.
            let text = normalize_paste(pasted);
            for character in text.chars() {
                self.provider_draft.push(self.provider_field, character);
            }
            return;
        }
        if self.screen != Screen::Conversation
            || self.show_help
            || self.info.is_some()
            || self.retry_confirmation.is_some()
            || self.attachment_chooser.is_some()
        {
            return;
        }
        let text = normalize_paste(pasted);
        let changed = self.composer.insert(&text);
        self.mark_active_draft_edited(changed);
        if changed {
            self.status = "Ready".to_string();
        }
    }

    fn mark_active_draft_edited(&mut self, changed: bool) {
        if self.turn_status.is_active() && changed {
            self.active_draft_edited = true;
        }
    }

    fn handle_ctrl_c(&mut self) {
        self.receive_turn_messages(MAX_TURN_MESSAGES_PER_CYCLE);
        if self.turn_status.is_active() {
            if self.turn_status.is_stopping() {
                return;
            }
            self.stop_current_session();
            return;
        }
        self.refresh_sessions();
        if self.open_background_stop_chooser() {
            return;
        }
        if self.has_any_active_session() {
            self.status = "Cannot exit while another interface owns an active session".to_string();
            return;
        }
        if self.has_unverified_session_owner() {
            self.status = "Cannot exit while session ownership is unverified".to_string();
            return;
        }
        self.quit = true;
    }

    /// Esc with nothing open: stops the viewed turn, and never exits.
    fn stop_with_esc(&mut self) {
        if !self.turn_status.is_active() {
            self.status = "Composer focused".to_string();
            return;
        }
        // The turn may have ended already.
        self.receive_turn_messages(MAX_TURN_MESSAGES_PER_CYCLE);
        if self.turn_status.is_active() {
            self.stop_current_session();
        }
    }

    fn stop_from_palette(&mut self) {
        self.receive_turn_messages(MAX_TURN_MESSAGES_PER_CYCLE);
        if self.turn_status.is_active() {
            self.stop_current_session();
            return;
        }
        self.refresh_sessions();
        if !self.open_background_stop_chooser() {
            self.status = "No active TUI session to stop".to_string();
        }
    }

    fn open_background_stop_chooser(&mut self) -> bool {
        self.stop_targets = self.background_stop_targets();
        if self.stop_targets.is_empty() {
            return false;
        }
        self.stop_picker_index = 0;
        self.stop_chooser_open = true;
        self.status = "Choose a background session to stop".to_string();
        true
    }

    fn stop_current_session(&mut self) {
        if self.turn_status.is_stopping() {
            return;
        }
        let Some(handle) = self.stop_handle.clone() else {
            self.status = "Active turn has no Stop control".to_string();
            return;
        };
        match handle.stop() {
            Ok(()) => {
                self.turn_status = TurnStatus::Stopping;
                self.status.clear();
            }
            Err(error) => self.set_blocking_status(format!("Stop failed: {error}")),
        }
    }

    fn handle_stop_chooser_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.stop_chooser_open = false;
                self.stop_targets.clear();
                self.status = "Background Stop cancelled".to_string();
            }
            KeyCode::Up => {
                self.stop_picker_index = self.stop_picker_index.saturating_sub(1);
            }
            KeyCode::Down => {
                self.stop_picker_index =
                    (self.stop_picker_index + 1).min(self.stop_targets.len().saturating_sub(1));
            }
            KeyCode::Enter => self.stop_selected_background(),
            _ => {}
        }
    }

    fn stop_selected_background(&mut self) {
        let Some(target) = self.stop_targets.get(self.stop_picker_index).cloned() else {
            self.stop_chooser_open = false;
            self.status = "No background Stop target is available".to_string();
            return;
        };
        let Some(view) = self.views.get(&target.state_key) else {
            self.close_stop_chooser(format!(
                "{} is no longer active; nothing was stopped",
                target.title
            ));
            return;
        };
        if !view.turn_status.is_active()
            || target.turn_index.is_some_and(|turn_index| {
                view.transcript.last().and_then(TranscriptTurn::turn_index) != Some(turn_index)
            })
        {
            self.close_stop_chooser(format!(
                "{} changed state; nothing was stopped",
                target.title
            ));
            return;
        }
        if view.turn_status.is_stopping() {
            self.close_stop_chooser(format!(
                "{} is already stopping; nothing was sent",
                target.title
            ));
            return;
        }
        let Some(handle) = view.stop_handle.clone() else {
            self.close_stop_chooser(format!(
                "{} has no Stop control; nothing was stopped",
                target.title
            ));
            return;
        };

        self.stop_chooser_open = false;
        self.stop_targets.clear();
        match handle.stop() {
            Ok(()) => {
                if let Some(view) = self.views.get_mut(&target.state_key) {
                    view.turn_status = TurnStatus::Stopping;
                }
                self.status = format!("Stopping {}", target.title);
            }
            Err(error) => {
                self.set_blocking_status(format!("Stop failed for {}: {error}", target.title));
            }
        }
    }

    fn close_stop_chooser(&mut self, message: String) {
        self.stop_chooser_open = false;
        self.stop_targets.clear();
        self.refresh_sessions();
        self.status = message;
    }

    fn set_terminal_size(&mut self, columns: u16, rows: u16) {
        self.terminal_columns = columns;
        self.terminal_rows = rows;
    }

    fn terminal_too_small(&self) -> bool {
        let (_, rows) = required_terminal_size(self.terminal_columns);
        self.terminal_columns < MIN_TERMINAL_COLUMNS || self.terminal_rows < rows
    }

    fn handle_external_signal(&mut self, signal: ExternalSignal) {
        self.exit_after_turn = true;
        if self.turn_status.is_active() {
            let name = match signal {
                ExternalSignal::Interrupt => "SIGINT",
                ExternalSignal::Terminate => "SIGTERM",
            };
            if self.turn_status.is_stopping() {
                self.status = format!("{name} received; waiting for turn cleanup");
            } else {
                match &self.stop_handle {
                    Some(handle) => match handle.stop() {
                        Ok(()) => {
                            self.turn_status = TurnStatus::Stopping;
                            self.status = format!("{name} received; waiting for turn cleanup");
                        }
                        Err(error) => {
                            self.status = format!(
                                "{name} received; stop request failed: {error}; waiting for turn cleanup"
                            );
                        }
                    },
                    None => {
                        self.status = format!("{name} received; waiting for turn cleanup");
                    }
                }
            }
            return;
        }
        self.quit = true;
    }

    fn submit(&mut self) {
        // `/add-dir` is handled locally, and also while a turn runs: the
        // directory joins later turns only.
        if let Some(argument) = add_dir_argument(self.composer.text()) {
            match argument {
                Ok(path) => {
                    let path = PathBuf::from(path);
                    self.add_directory(&path);
                }
                Err(message) => self.report_command(message),
            }
            return;
        }
        // The other commands are local too, and an unknown one is not sent.
        match commands::parse(self.composer.text()) {
            Some(ParsedCommand::Known { command, argument }) => {
                if argument.is_empty() {
                    self.run_command(command);
                } else if command.action == CommandAction::Model {
                    let argument = argument.to_string();
                    self.set_model(&argument);
                } else {
                    self.report_command(format!(
                        "{} takes no other text: not sent. Remove the text to run it.",
                        command.name
                    ));
                }
                return;
            }
            Some(ParsedCommand::Unknown(name)) => {
                let name = truncate_to_width(name, MAX_UNKNOWN_COMMAND_WIDTH);
                self.report_command(format!(
                    "Unknown command {name}: not sent. / on an empty line lists the commands."
                ));
                return;
            }
            None => {}
        }
        if self.turn_status.is_active() {
            self.set_blocking_status("Busy: wait for the active turn");
            return;
        }
        if !self.draft_has_text() {
            self.set_blocking_status("Blank prompts are not sent");
            return;
        }
        if self.draft_id.is_none() {
            self.set_blocking_status("Choose a workspace before sending");
            return;
        }
        if self.read_only {
            self.set_blocking_status(
                "This session is read-only. Review its catalog warning or press W to choose a workspace.",
            );
            return;
        }
        if !self.has_workspace() {
            self.set_blocking_status(
                "Recorded workspace is unavailable. Press W to choose a replacement.",
            );
            return;
        }
        let prompt = self.composer.text().to_string();
        let blocks = self.draft_blocks();
        // An unsupported-image failure is not retried; resending after a
        // model switch is a new explicit turn.
        let latest_retryable = !self
            .transcript
            .last()
            .is_some_and(TranscriptTurn::image_input_unsupported);
        if latest_retryable
            && let Some(session_id) = self.session_id.as_deref()
            && let Ok(intent) = self.catalog.prepare_retry(session_id)
            && intent.prompt() == draft_prompt(&blocks)
            && content_image_identity(intent.content()) == draft_image_identity(&blocks)
        {
            self.retry_confirmation = Some(intent);
            self.status.clear();
            return;
        }
        self.start_prompt(prompt, None);
    }

    fn configured_model(&self) -> (Option<String>, ModelSource) {
        configured_model(self.chosen_model.as_deref(), &self.provider_state, |name| {
            env::var(name).ok()
        })
    }

    /// Stores the model of this conversation, or removes the choice. A running
    /// turn keeps the model it started with.
    fn set_model(&mut self, name: &str) {
        let refused = |character: char| {
            character.is_whitespace() || character.is_control() || is_image_marker(character)
        };
        if name.contains(refused) {
            self.report_command(format!("A model name is one word. {MODEL_USAGE}"));
            return;
        }
        let Some(record_id) = self.current_record_id().map(str::to_owned) else {
            self.report_command("Choose a workspace before setting the model");
            return;
        };
        let choice = (name != DEFAULT_MODEL_ARGUMENT).then(|| name.to_string());
        if let Err(error) = self.catalog.set_model(&record_id, choice.as_deref()) {
            self.report_command(format!("Could not set the model: {error}"));
            return;
        }
        self.chosen_model = choice;
        self.clear_command();
        self.provider_state.refresh();
        let (model, source) = self.configured_model();
        let model = model.unwrap_or_else(|| "not set".to_string());
        // The name comes last, where a footer cuts it before the rest.
        let message = if self.turn_status.is_active() {
            self.model_after_turn = Some(model.clone());
            format!("Starts with the next turn: model {model}")
        } else {
            self.context_left = None;
            self.model = model.clone();
            format!("Model from {}: {model}", source.label())
        };
        self.refresh_sessions();
        match self.persist_draft() {
            // Set as a reason, so that background activity does not hide it.
            Ok(()) => self.set_blocking_status(message),
            Err(error) => {
                self.set_blocking_status(format!("Could not save the current draft: {error}"))
            }
        }
    }

    fn add_directory(&mut self, input: &Path) {
        self.terminal_detail = None;
        let Some(record_id) = self.current_record_id().map(str::to_owned) else {
            self.set_blocking_status("Choose a workspace before adding directories");
            return;
        };
        let addition = match self.catalog.add_directory(&record_id, input) {
            Ok(addition) => addition,
            Err(error) => {
                self.set_blocking_status(format!("Could not add directory: {error}"));
                return;
            }
        };
        self.composer.clear();
        self.mark_active_draft_edited(true);
        let status = match addition {
            DirectoryAddition::Added(directory) => {
                let status = format!(
                    "Added directory {}; later turns include it as workspace context.",
                    directory.display()
                );
                self.additional_directories.push(directory);
                status
            }
            DirectoryAddition::AlreadyAdded(directory) => format!(
                "{} is already in this session's workspace.",
                directory.display()
            ),
        };
        self.refresh_sessions();
        match self.persist_draft() {
            Ok(()) => self.status = status,
            Err(error) => {
                self.set_blocking_status(format!("Could not save the current draft: {error}"))
            }
        }
    }

    fn retry_selected_turn(&mut self) {
        let Some(session_id) = self.session_id.as_deref() else {
            self.status = "Only a saved failed turn can be retried".to_string();
            return;
        };
        let selected_is_latest = self.inspector_turn + 1 == self.transcript.len();
        let retryable = self
            .transcript
            .get(self.inspector_turn)
            .is_some_and(TranscriptTurn::retryable);
        if !selected_is_latest || !retryable {
            self.status =
                "Select the latest failed, interrupted, or incomplete turn to retry".to_string();
            return;
        }
        match self.catalog.prepare_retry(session_id) {
            Ok(intent) => {
                self.retry_confirmation = Some(intent);
                self.status.clear();
            }
            Err(error) => self.status = format!("Retry unavailable: {error}"),
        }
    }

    fn handle_retry_confirmation_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y' | 'Y')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if let Some(intent) = self.retry_confirmation.take() {
                    let prompt = intent.prompt().to_string();
                    self.start_prompt(prompt, Some(intent));
                }
            }
            KeyCode::Enter => {
                self.retry_confirmation = None;
                self.status = "Retry cancelled".to_string();
            }
            KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                self.retry_confirmation = None;
                self.status = "Retry cancelled".to_string();
            }
            _ => {}
        }
    }

    fn start_prompt(&mut self, prompt: String, retry: Option<RetryIntent>) {
        if !self.warning_acknowledged {
            self.retry_confirmation = None;
            self.screen = Screen::Warning;
            self.status = "Review and acknowledge the first-run warning".to_string();
            return;
        }
        let Some(draft_id) = self.draft_id.as_deref() else {
            self.set_blocking_status("Choose a workspace before sending");
            return;
        };
        let record_id = self
            .session_id
            .clone()
            .unwrap_or_else(|| draft_id.to_string());
        self.start_error = None;
        let is_retry = retry.is_some();
        let (started, display_prompt) = match retry {
            Some(intent) => (
                self.catalog.confirm_retry(&intent, SessionInterface::Tui),
                transcript::prompt_display(&prompt, intent.content()),
            ),
            None => {
                let blocks = self.draft_blocks();
                if let Err(error) = self.catalog.save_draft_content(
                    &record_id,
                    SessionInterface::Tui,
                    blocks.clone(),
                ) {
                    self.fail_start(format!("Could not save the prompt draft: {error}"));
                    return;
                }
                if !self.claim_submission(&record_id, &blocks) {
                    return;
                }
                let started =
                    self.catalog
                        .start_draft_turn(&record_id, SessionInterface::Tui, &blocks);
                if started.is_err() {
                    self.settle_submission();
                }
                (started, draft_display(&blocks))
            }
        };
        let turn = match started {
            Ok(turn) => turn,
            Err(error) => {
                self.fail_start(format!("Could not start the turn: {error}"));
                return;
            }
        };
        if let Some(session_id) = turn.session_id()
            && let Some(submission) = self.submission.as_mut()
            && !submission.record_ids.iter().any(|id| id == session_id)
        {
            submission.record_ids.push(session_id.to_string());
        }
        let stop_handle = turn.stop_handle();
        let owner = self.state_key.clone();
        match spawn_turn_reader(turn, self.turn_tx.clone(), owner) {
            Ok(()) => {
                self.transcript
                    .push(TranscriptTurn::new(&display_prompt).with_prompt_text(&prompt));
                self.recalled = None;
                self.note_transcript_change();
                self.stop_handle = Some(stop_handle);
                self.context_left = None;
                self.turn_status = TurnStatus::Starting;
                self.started_at = Some(Instant::now());
                self.last_elapsed = Duration::ZERO;
                self.terminal_detail = None;
                self.active_prompt = Some(prompt);
                self.active_draft_edited = is_retry;
                if !is_retry {
                    self.composer.clear();
                }
                self.status.clear();
                self.active_tool = None;
            }
            Err(error) => {
                let _ = stop_handle.stop();
                self.settle_submission();
                self.fail_start(format!("Could not observe the turn: {error}"));
            }
        }
    }

    /// Reports a send that started no turn: the whole reason goes after the
    /// transcript, and the footer points at it.
    fn fail_start(&mut self, reason: String) {
        self.start_error = Some(reason);
        self.scroll_to_newest();
        self.set_blocking_status(START_ERROR_STATUS);
    }

    /// Whether the view has a workspace directory that still exists.
    fn has_workspace(&self) -> bool {
        self.workspace.as_ref().is_some_and(|path| path.is_dir())
    }

    /// Records this draft send under a request identity. The identity is
    /// reused while the draft fingerprint is unchanged, so a send that was
    /// already recorded is not started a second time.
    fn claim_submission(&mut self, record_id: &str, blocks: &[DraftBlock]) -> bool {
        let fingerprint = draft_fingerprint(blocks);
        let request_id = match &self.submission {
            Some(submission) if submission.fingerprint == fingerprint => {
                submission.request_id.clone()
            }
            _ => new_request_id(),
        };
        let claim =
            self.catalog
                .claim_submission(record_id, SessionInterface::Tui, &request_id, blocks);
        let mut record_ids = vec![record_id.to_string()];
        if let Some(previous) = self.submission.take() {
            record_ids.extend(previous.record_ids.into_iter().filter(|id| id != record_id));
        }
        self.submission = Some(ViewSubmission {
            request_id,
            fingerprint,
            record_ids,
        });
        match claim {
            Ok(SubmissionClaim::Fresh) => true,
            Ok(SubmissionClaim::Replay) => {
                self.status = "This draft was already sent; its recorded result appears when that turn finishes.".to_string();
                false
            }
            Err(error) => {
                self.submission = None;
                self.fail_start(format!("Could not record the send: {error}"));
                false
            }
        }
    }

    /// Clears the recorded send; images only it still owned are released.
    fn settle_submission(&mut self) {
        let Some(submission) = self.submission.take() else {
            return;
        };
        for record_id in &submission.record_ids {
            let _ = self.catalog.settle_submission(
                record_id,
                SessionInterface::Tui,
                &submission.request_id,
            );
        }
    }

    /// Reconciles a send recorded before this view was opened against the
    /// authoritative trail.
    fn reconcile_submission(&mut self, session: &CatalogSession) {
        let Some(recorded) = session.submissions.get(&SessionInterface::Tui) else {
            return;
        };
        let fingerprint = recorded.fingerprint.clone();
        match self
            .catalog
            .resolve_submission(&session.id, SessionInterface::Tui)
        {
            Ok(SubmissionResolution::None) => {}
            Ok(SubmissionResolution::Pending { request_id }) => {
                self.submission = Some(ViewSubmission {
                    request_id,
                    fingerprint,
                    record_ids: vec![session.id.clone()],
                });
                self.status = "A previous send is still pending; sending this draft again reuses its request.".to_string();
            }
            Ok(SubmissionResolution::Accepted {
                turn_index,
                outcome,
                ..
            }) => {
                if outcome == TrailOutcome::Succeeded
                    && draft_fingerprint(&self.draft_blocks()) == fingerprint
                {
                    self.composer.clear();
                    let _ = self.persist_draft();
                }
                self.status = format!("The previous send was recorded as turn {}", turn_index + 1);
            }
            Ok(SubmissionResolution::NotAccepted { .. }) => {
                self.status =
                    "The previous send was not recorded; review the draft and send it again."
                        .to_string();
            }
            Err(error) => {
                self.status = format!("Could not check the previous send: {error}");
            }
        }
    }

    fn note_transcript_change(&mut self) {
        if !self.transcript_follow_tail {
            self.transcript_new_content = true;
        }
    }

    fn scroll_transcript_up(&mut self) {
        self.transcript_scroll = transcript_page_up_start(
            self.transcript_scroll,
            self.transcript_max_scroll,
            self.transcript_page_rows,
            self.transcript_follow_tail,
        );
        self.transcript_follow_tail = false;
        self.transcript_anchor = None;
    }

    fn scroll_transcript_down(&mut self) {
        if let Some(next) = transcript_page_down_start(
            self.transcript_scroll,
            self.transcript_max_scroll,
            self.transcript_page_rows,
        ) {
            self.transcript_follow_tail = false;
            self.transcript_scroll = next;
            self.transcript_anchor = None;
        } else {
            self.scroll_to_newest();
        }
    }

    fn scroll_to_newest(&mut self) {
        self.transcript_follow_tail = true;
        self.transcript_anchor = None;
        self.focused_tool = None;
        self.transcript_scroll = 0;
        self.transcript_new_content = false;
    }

    fn begin_turn_message_cycle(&mut self) {
        self.turn_messages_this_cycle = 0;
    }

    fn receive_turn_messages(&mut self, limit: usize) -> usize {
        let remaining = limit.saturating_sub(self.turn_messages_this_cycle);
        let mut received = 0;
        while received < remaining {
            match self.turn_rx.try_recv() {
                Ok(TurnMessage::Event { owner, event }) => {
                    self.with_conversation(&owner, |app| app.handle_stream_event(event));
                    received += 1;
                }
                Ok(TurnMessage::Finished { owner, result }) => {
                    self.with_conversation(&owner, |app| app.finish_turn(result));
                    self.refresh_sessions();
                    received += 1;
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        self.render_counters.turn_messages = self
            .render_counters
            .turn_messages
            .saturating_add(received as u64);
        self.turn_messages_this_cycle += received;
        received
    }

    fn with_conversation(&mut self, owner: &str, apply: impl FnOnce(&mut Self)) {
        if self.state_key == owner {
            apply(self);
            return;
        }
        let Some(saved) = self.views.remove(owner) else {
            return;
        };
        let current = std::mem::replace(&mut self.view, saved);
        apply(self);
        let updated = std::mem::replace(&mut self.view, current);
        self.views.insert(owner.to_string(), updated);
    }

    fn handle_stream_event(&mut self, event: StreamEvent) {
        let visible = self
            .transcript
            .last_mut()
            .is_some_and(|turn| turn.observe(&event));
        if visible {
            self.note_transcript_change();
        }
        if let StreamEvent::TurnStart { provider, .. } = &event {
            self.provider = provider.clone();
        }
        if let Some(model) = event.serving_model() {
            self.model = format!("{}/{model}", self.provider);
        }
        match event {
            StreamEvent::TurnStart {
                session_id,
                turn_index,
                ..
            } => {
                if let Some(turn_index) = turn_index
                    && let Some(turn) = self.transcript.last_mut()
                {
                    turn.set_turn_index(turn_index);
                }
                if let Some(session_id) = session_id {
                    self.view_aliases
                        .insert(session_id.clone(), self.state_key.clone());
                    self.session_id = Some(session_id);
                    self.draft_id = self.session_id.clone();
                }
                self.turn_status.mark_running_unless_stopping();
                self.status.clear();
            }
            StreamEvent::TextDelta { .. } => {
                self.turn_status.mark_running_unless_stopping();
            }
            StreamEvent::ToolCall { tool_name, .. } => {
                let name = sanitize::terminal_safe_text(&tool_name);
                self.active_tool = Some(name.clone());
                self.turn_status.mark_running_unless_stopping();
                if !self.turn_status.is_stopping() {
                    self.status = format!("Tool running: {name}");
                }
            }
            StreamEvent::ToolResult { .. } => {
                self.active_tool = None;
                self.turn_status.mark_running_unless_stopping();
                self.status.clear();
            }
            StreamEvent::ToolRound { .. } | StreamEvent::RouteSwitch { .. } => {
                self.turn_status.mark_running_unless_stopping();
            }
            StreamEvent::TurnEnd {
                response,
                last_call_context,
                ..
            } => {
                self.context_left = last_call_context.and_then(|(used, window)| {
                    (u128::from(window.saturating_sub(used)) * 100)
                        .checked_div(u128::from(window))
                        .map(|n| n as u64)
                });
                if response.get("kind").and_then(serde_json::Value::as_str) == Some("response")
                    && let Some(turn) = self.transcript.last_mut()
                {
                    turn.reconcile_final(&response);
                    self.note_transcript_change();
                }
            }
            StreamEvent::Unknown { .. } => {}
        }
    }

    fn finish_turn(&mut self, result: Result<TurnOutcome, String>) {
        let submitted_prompt = self.active_prompt.take();
        let draft_edited = self.active_draft_edited;
        self.active_draft_edited = false;
        self.stop_handle = None;
        self.active_tool = None;
        self.last_elapsed = self
            .started_at
            .take()
            .map(|started| started.elapsed())
            .unwrap_or(Duration::ZERO);
        if let Some(turn) = self.transcript.last_mut() {
            turn.finish_stream();
        }
        if !matches!(result, Ok(TurnOutcome::Succeeded { .. })) {
            self.context_left = None;
        }
        self.status.clear();
        if let Some(model) = self.model_after_turn.take() {
            self.context_left = None;
            self.model = model;
        }
        match result {
            Ok(TurnOutcome::Succeeded { response, capped }) => {
                let truncated = response_stop_reason(&response) == Some("max_tokens");
                self.turn_status = successful_status(capped, truncated);
                self.terminal_detail = match (capped, truncated) {
                    (true, true) => Some(
                        "Tool-round limit reached; reply also truncated at max tokens.".to_string(),
                    ),
                    (true, false) => Some("Tool-round limit reached.".to_string()),
                    (false, true) => Some("Reply truncated at max tokens.".to_string()),
                    (false, false) => None,
                };
                if let Some(warning) = self.terminal_detail.clone() {
                    if let Some(turn) = self.transcript.last_mut() {
                        turn.set_completion_warning(&warning);
                    }
                    self.persist_completion_warning(&warning);
                }
                if let Some(turn) = self.transcript.last_mut() {
                    turn.set_outcome("succeeded", None);
                }
            }
            Ok(TurnOutcome::Stopped { .. }) => {
                self.restore_unedited_prompt(submitted_prompt, draft_edited);
                self.turn_status = TurnStatus::Interrupted;
                self.terminal_detail = Some("Turn interrupted gracefully.".to_string());
                if let Some(turn) = self.transcript.last_mut() {
                    turn.set_outcome("interrupted", None);
                }
            }
            Ok(TurnOutcome::Failed { message, .. }) => {
                self.restore_unedited_prompt(submitted_prompt, draft_edited);
                self.turn_status = TurnStatus::Failed;
                self.terminal_detail =
                    Some(sanitize::terminal_safe_text(&failure_detail(&message)));
                if let Some(turn) = self.transcript.last_mut() {
                    turn.set_outcome("failed", Some(&message));
                }
            }
            Ok(TurnOutcome::Incomplete { message, forced }) => {
                self.restore_unedited_prompt(submitted_prompt, draft_edited);
                self.turn_status = TurnStatus::Incomplete { forced };
                self.terminal_detail = Some(sanitize::terminal_safe_text(&message));
                if let Some(turn) = self.transcript.last_mut() {
                    turn.set_outcome("incomplete", Some(&message));
                }
            }
            Err(message) => {
                self.restore_unedited_prompt(submitted_prompt, draft_edited);
                self.turn_status = TurnStatus::Incomplete { forced: false };
                self.terminal_detail = Some(sanitize::terminal_safe_text(&message));
                if let Some(turn) = self.transcript.last_mut() {
                    turn.set_outcome("incomplete", Some(&message));
                }
            }
        }
        let _ = self.persist_draft();
        self.settle_submission();
        if self.exit_after_turn {
            self.quit = true;
        }
    }

    fn restore_unedited_prompt(&mut self, prompt: Option<String>, draft_edited: bool) {
        let restored = restored_draft(self.composer.text(), prompt, draft_edited);
        if restored != self.composer.text() {
            self.composer.set_text(restored);
        }
    }

    fn elapsed(&self) -> Duration {
        self.started_at
            .map(|started| started.elapsed())
            .unwrap_or(self.last_elapsed)
    }

    fn persist_draft(&self) -> Result<(), Box<dyn Error>> {
        persist_view_draft(&self.catalog, &self.view)
    }

    fn persist_all_drafts(&self) -> Result<(), Box<dyn Error>> {
        self.persist_draft()?;
        for view in self.views.values() {
            persist_view_draft(&self.catalog, view)?;
        }
        Ok(())
    }

    fn persist_completion_warning(&self, warning: &str) {
        let Some(session_id) = self.session_id.as_deref() else {
            return;
        };
        let Some(turn_index) = self.transcript.last().and_then(TranscriptTurn::turn_index) else {
            return;
        };
        let mut warnings = self
            .catalog
            .get(session_id)
            .ok()
            .and_then(|session| {
                session
                    .display
                    .get("tui_completion_warnings")
                    .and_then(serde_json::Value::as_object)
                    .cloned()
            })
            .unwrap_or_default();
        warnings.insert(
            turn_index.to_string(),
            serde_json::Value::String(warning.to_string()),
        );
        let _ = self.catalog.save_display_metadata(
            session_id,
            "tui_completion_warnings".to_string(),
            serde_json::Value::Object(warnings),
        );
    }
}

fn spawn_turn_reader(
    mut turn: CatalogTurn,
    tx: Sender<TurnMessage>,
    owner: String,
) -> io::Result<()> {
    thread::Builder::new()
        .name("leg-tui-turn-reader".to_string())
        .spawn(move || {
            let result = loop {
                match turn.observe() {
                    Ok(Some(event)) => {
                        if tx
                            .send(TurnMessage::Event {
                                owner: owner.clone(),
                                event,
                            })
                            .is_err()
                        {
                            let _ = turn.stop();
                            let _ = turn.wait();
                            return;
                        }
                    }
                    Ok(None) => break turn.wait().map_err(|error| error.to_string()),
                    Err(error) => {
                        let _ = turn.stop();
                        break Err(error.to_string());
                    }
                }
            };
            let _ = tx.send(TurnMessage::Finished { owner, result });
        })
        .map(|_| ())
}

fn response_stop_reason(response: &serde_json::Value) -> Option<&str> {
    response
        .pointer("/exchange/exchange/outcome/stop_reason")
        .and_then(serde_json::Value::as_str)
}

fn successful_status(capped: bool, truncated: bool) -> TurnStatus {
    if capped {
        TurnStatus::Capped
    } else if truncated {
        TurnStatus::Truncated
    } else {
        TurnStatus::Succeeded
    }
}

fn format_duration(duration: Duration) -> String {
    let total_seconds = duration.as_secs();
    format!("{}:{:02}", total_seconds / 60, total_seconds % 60)
}

struct TranscriptRow {
    line: Line<'static>,
    anchor: TranscriptAnchor,
}

impl TranscriptRowsCache {
    fn refresh(
        &mut self,
        turns: &[TranscriptTurn],
        width: usize,
        use_color: bool,
    ) -> (usize, usize) {
        self.turns.truncate(turns.len());
        self.turns
            .resize_with(turns.len(), CachedTranscriptTurn::default);
        let mut rebuilt_turns = 0;
        let mut built_rows = 0;
        for (turn_index, turn) in turns.iter().enumerate() {
            let revision = turn.render_revision();
            let cached = &mut self.turns[turn_index];
            if cached.revision != Some(revision)
                || cached.width != width
                || cached.use_color != use_color
            {
                cached.rows = build_transcript_turn_rows(turn, turn_index, width, use_color);
                cached.revision = Some(revision);
                cached.width = width;
                cached.use_color = use_color;
                cached.build_count = cached.build_count.saturating_add(1);
                rebuilt_turns += 1;
                built_rows += cached.rows.len();
            }
        }
        let mut row_start = 0;
        for cached in &mut self.turns {
            cached.row_start = row_start;
            row_start = row_start.saturating_add(cached.rows.len());
        }
        self.total_rows = row_start;
        (rebuilt_turns, built_rows)
    }

    fn row_for_anchor(&self, anchor: &TranscriptAnchor) -> Option<usize> {
        let cached = self.turns.get(anchor.turn_index)?;
        find_transcript_anchor_row(&cached.rows, anchor)
            .map(|row_index| cached.row_start + row_index)
    }

    fn rows_in_range(&self, start: usize, end: usize) -> Vec<&TranscriptRow> {
        let start = start.min(self.total_rows);
        let end = end.min(self.total_rows).max(start);
        let mut rows = Vec::with_capacity(end - start);
        for cached in &self.turns {
            let cached_end = cached.row_start + cached.rows.len();
            let local_start = start
                .saturating_sub(cached.row_start)
                .min(cached.rows.len());
            let local_end = end.saturating_sub(cached.row_start).min(cached.rows.len());
            if start < cached_end && local_start < local_end {
                rows.extend(cached.rows[local_start..local_end].iter());
            }
        }
        rows
    }
}

fn build_transcript_turn_rows(
    turn: &TranscriptTurn,
    turn_index: usize,
    width: usize,
    use_color: bool,
) -> Vec<TranscriptRow> {
    let mut rows =
        build_transcript_rows_with_focus(std::slice::from_ref(turn), width, use_color, None);
    for row in &mut rows {
        row.anchor.turn_index = turn_index;
    }
    rows
}

fn transcript_row_line(
    row: &TranscriptRow,
    focused_tool: Option<&TranscriptAnchor>,
    width: usize,
    use_color: bool,
) -> Line<'static> {
    if !focused_tool.is_some_and(|focused| same_tool_anchor(&row.anchor, focused)) {
        return row.line.clone();
    }
    let style = transcript_style(TranscriptBlockKind::Tool, use_color);
    let summary = row
        .line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    Line::from(vec![
        Span::styled("› ", style.add_modifier(Modifier::REVERSED)),
        Span::styled(
            truncate_to_width(&summary, width.saturating_sub(2)),
            style.add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ),
    ])
}

fn same_tool_anchor(left: &TranscriptAnchor, right: &TranscriptAnchor) -> bool {
    left.turn_index == right.turn_index && left.source_id == right.source_id
}

fn anchor_precedes(left: &TranscriptAnchor, right: &TranscriptAnchor) -> bool {
    (left.turn_index, left.source_order) < (right.turn_index, right.source_order)
}

struct RenderRun {
    text: String,
    style: Style,
    source_offset: usize,
    tracks_source: bool,
}

#[cfg(test)]
fn build_transcript_rows(
    turns: &[TranscriptTurn],
    width: usize,
    use_color: bool,
) -> Vec<TranscriptRow> {
    build_transcript_rows_with_focus(turns, width, use_color, None)
}

fn build_transcript_rows_with_focus(
    turns: &[TranscriptTurn],
    width: usize,
    use_color: bool,
    focused_tool: Option<&TranscriptAnchor>,
) -> Vec<TranscriptRow> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for (turn_index, turn) in turns.iter().enumerate() {
        for (source_order, block) in turn.source_blocks().into_iter().enumerate() {
            let anchor = TranscriptAnchor {
                turn_index,
                source_id: block.source_id.clone(),
                source_order,
                byte_offset: 0,
            };
            match block.kind {
                TranscriptBlockKind::Prompt => {
                    push_wrapped_text_block(
                        &mut rows,
                        &block.text,
                        &anchor,
                        width,
                        Some(("You: ", transcript_style(block.kind, use_color))),
                        transcript_style(block.kind, use_color),
                    );
                }
                TranscriptBlockKind::Assistant => {
                    rows.push(TranscriptRow {
                        line: Line::from(Span::styled(
                            "Assistant",
                            transcript_style(block.kind, use_color),
                        )),
                        anchor: anchor.clone(),
                    });
                    for (line_offset, runs) in markdown_display_lines(&block.text, use_color) {
                        push_wrapped_runs(&mut rows, &runs, &anchor, line_offset, width);
                    }
                }
                TranscriptBlockKind::Tool => {
                    let focused = focused_tool
                        .is_some_and(|focused_tool| same_tool_anchor(&anchor, focused_tool));
                    let style = transcript_style(block.kind, use_color);
                    let summary_width = width.saturating_sub(if focused { 2 } else { 0 });
                    let summary = truncate_to_width(&block.text, summary_width);
                    let line = if focused {
                        Line::from(vec![
                            Span::styled("› ", style.add_modifier(Modifier::REVERSED)),
                            Span::styled(
                                summary,
                                style.add_modifier(Modifier::REVERSED | Modifier::BOLD),
                            ),
                        ])
                    } else {
                        Line::from(Span::styled(summary, style))
                    };
                    rows.push(TranscriptRow {
                        line,
                        anchor: anchor.clone(),
                    });
                }
                TranscriptBlockKind::Outcome if block.text == "succeeded" => continue,
                TranscriptBlockKind::Outcome => push_labeled_text_block(
                    &mut rows,
                    "",
                    match block.text.as_str() {
                        "interrupted" => "Stopped",
                        "failed" => "Failed",
                        "incomplete" => "Incomplete",
                        other => other,
                    },
                    &anchor,
                    width,
                    transcript_style(block.kind, use_color),
                ),
                TranscriptBlockKind::Error => push_labeled_text_block(
                    &mut rows,
                    "Error: ",
                    &block.text,
                    &anchor,
                    width,
                    transcript_style(block.kind, use_color),
                ),
                TranscriptBlockKind::Warning => push_labeled_text_block(
                    &mut rows,
                    "Warning: ",
                    &block.text,
                    &anchor,
                    width,
                    transcript_style(block.kind, use_color),
                ),
                TranscriptBlockKind::Notice => push_labeled_text_block(
                    &mut rows,
                    "Notice: ",
                    &block.text,
                    &anchor,
                    width,
                    transcript_style(block.kind, use_color),
                ),
            }
            if block.kind != TranscriptBlockKind::Tool {
                rows.push(TranscriptRow {
                    line: Line::from(""),
                    anchor: TranscriptAnchor {
                        byte_offset: block.text.len(),
                        ..anchor
                    },
                });
            }
        }
    }
    rows
}

fn transcript_style(kind: TranscriptBlockKind, use_color: bool) -> Style {
    let (color, modifier) = match kind {
        TranscriptBlockKind::Prompt => (Color::Blue, Modifier::BOLD),
        TranscriptBlockKind::Assistant => (Color::Green, Modifier::BOLD),
        TranscriptBlockKind::Tool => (Color::Yellow, Modifier::BOLD),
        TranscriptBlockKind::Outcome => (Color::Magenta, Modifier::BOLD),
        TranscriptBlockKind::Error => (Color::Red, Modifier::BOLD | Modifier::UNDERLINED),
        TranscriptBlockKind::Warning => (Color::Yellow, Modifier::BOLD | Modifier::UNDERLINED),
        TranscriptBlockKind::Notice => (Color::Cyan, Modifier::BOLD),
    };
    if use_color {
        Style::default().fg(color).add_modifier(modifier)
    } else {
        Style::default().add_modifier(modifier)
    }
}

fn markdown_style(use_color: bool, color: Color) -> Style {
    if use_color {
        Style::default().fg(color).add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    }
}

fn source_run(text: &str, style: Style, source_offset: usize) -> RenderRun {
    RenderRun {
        text: text.to_string(),
        style,
        source_offset,
        tracks_source: true,
    }
}

fn visual_run(text: &str, style: Style, source_offset: usize) -> RenderRun {
    RenderRun {
        text: text.to_string(),
        style,
        source_offset,
        tracks_source: false,
    }
}

fn push_labeled_text_block(
    rows: &mut Vec<TranscriptRow>,
    label: &str,
    text: &str,
    anchor: &TranscriptAnchor,
    width: usize,
    style: Style,
) {
    let mut offset = 0;
    for (line_index, logical_line) in text.split('\n').enumerate() {
        let mut runs = Vec::new();
        if line_index == 0 {
            runs.push(visual_run(label, style, offset));
        } else {
            runs.push(visual_run("  ", style, offset));
        }
        runs.push(source_run(logical_line, style, offset));
        push_wrapped_runs(rows, &runs, anchor, offset, width);
        offset += logical_line.len() + 1;
    }
}

fn push_wrapped_text_block(
    rows: &mut Vec<TranscriptRow>,
    text: &str,
    anchor: &TranscriptAnchor,
    width: usize,
    first_prefix: Option<(&str, Style)>,
    body_style: Style,
) {
    let mut offset = 0;
    for (line_index, logical_line) in text.split('\n').enumerate() {
        let mut runs = Vec::new();
        if line_index == 0 {
            if let Some((prefix, style)) = first_prefix {
                runs.push(visual_run(prefix, style, offset));
            }
        } else if first_prefix.is_some() {
            runs.push(visual_run("  ", body_style, offset));
        }
        runs.push(source_run(logical_line, body_style, offset));
        push_wrapped_runs(rows, &runs, anchor, offset, width);
        offset += logical_line.len() + 1;
    }
}

fn push_wrapped_runs(
    rows: &mut Vec<TranscriptRow>,
    runs: &[RenderRun],
    anchor: &TranscriptAnchor,
    fallback_offset: usize,
    width: usize,
) {
    let width = width.max(1);
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut row_width = 0_usize;
    let mut row_offset = None;
    for run in runs {
        for (relative_offset, grapheme) in
            UnicodeSegmentation::grapheme_indices(run.text.as_str(), true)
        {
            let grapheme_width = UnicodeWidthStr::width(grapheme);
            if row_width > 0 && row_width.saturating_add(grapheme_width) > width {
                rows.push(TranscriptRow {
                    line: Line::from(std::mem::take(&mut spans)),
                    anchor: TranscriptAnchor {
                        byte_offset: row_offset.unwrap_or(fallback_offset),
                        ..anchor.clone()
                    },
                });
                row_width = 0;
                row_offset = None;
            }
            if row_offset.is_none() {
                row_offset = Some(if run.tracks_source {
                    run.source_offset + relative_offset
                } else {
                    fallback_offset
                });
            }
            if let Some(last) = spans.last_mut()
                && last.style == run.style
            {
                last.content.to_mut().push_str(grapheme);
            } else {
                spans.push(Span::styled(grapheme.to_string(), run.style));
            }
            row_width = row_width.saturating_add(grapheme_width);
        }
    }
    rows.push(TranscriptRow {
        line: Line::from(spans),
        anchor: TranscriptAnchor {
            byte_offset: row_offset.unwrap_or(fallback_offset),
            ..anchor.clone()
        },
    });
}

fn markdown_display_lines(text: &str, use_color: bool) -> Vec<(usize, Vec<RenderRun>)> {
    let base_style = Style::default();
    let heading_style = markdown_style(use_color, Color::Cyan);
    let list_style = markdown_style(use_color, Color::Blue);
    let code_style = if use_color {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::UNDERLINED)
    };
    let lines = text
        .split('\n')
        .scan(0_usize, |offset, line| {
            let current = *offset;
            *offset += line.len() + 1;
            Some((current, line))
        })
        .collect::<Vec<_>>();
    let mut rendered = Vec::new();
    let mut fence: Option<(char, usize, String)> = None;

    for (line_offset, line) in lines {
        if let Some((marker, length, _)) = &fence {
            if is_closing_fence(line, *marker, *length) {
                fence = None;
                continue;
            }
            rendered.push((line_offset, vec![source_run(line, code_style, line_offset)]));
            continue;
        }
        if let Some((marker, length, language)) = opening_fence(line) {
            let label = if language.is_empty() {
                "Code block:".to_string()
            } else {
                format!("Code block ({language}):")
            };
            rendered.push((
                line_offset,
                vec![visual_run(&label, heading_style, line_offset)],
            ));
            fence = Some((marker, length, language));
            continue;
        }

        let (content_offset, content, style, prefix) =
            if let Some((level, offset)) = heading_content(line) {
                (
                    line_offset + offset,
                    &line[offset..],
                    heading_style,
                    format!("{} ", "#".repeat(level)),
                )
            } else if let Some((indent, marker_end)) = list_content(line) {
                let marker = if indent > 0 { "  • " } else { "• " };
                (
                    line_offset + marker_end,
                    &line[marker_end..],
                    list_style,
                    marker.to_string(),
                )
            } else {
                (line_offset, line, base_style, String::new())
            };
        let mut runs = Vec::new();
        if !prefix.is_empty() {
            runs.push(visual_run(&prefix, style, line_offset));
        }
        match inline_markdown_runs(content, content_offset, style, code_style, use_color) {
            Some(inline_runs) => runs.extend(inline_runs),
            None => runs.push(source_run(line, base_style, line_offset)),
        }
        rendered.push((line_offset, runs));
    }
    rendered
}

fn heading_content(line: &str) -> Option<(usize, usize)> {
    let indent = line.bytes().take_while(|byte| *byte == b' ').count();
    if indent > 3 {
        return None;
    }
    let bytes = line.as_bytes();
    let mut cursor = indent;
    while bytes.get(cursor) == Some(&b'#') && cursor - indent < 6 {
        cursor += 1;
    }
    let level = cursor - indent;
    if level == 0 || !matches!(bytes.get(cursor), Some(b' ' | b'\t')) {
        return None;
    }
    while matches!(bytes.get(cursor), Some(b' ' | b'\t')) {
        cursor += 1;
    }
    Some((level, cursor))
}

fn list_content(line: &str) -> Option<(usize, usize)> {
    let indent = line.bytes().take_while(|byte| *byte == b' ').count();
    if indent > 3 {
        return None;
    }
    let bytes = line.as_bytes();
    let marker_start = indent;
    let marker = *bytes.get(marker_start)?;
    if matches!(marker, b'-' | b'*' | b'+')
        && matches!(bytes.get(marker_start + 1), Some(b' ' | b'\t'))
    {
        let mut end = marker_start + 2;
        while matches!(bytes.get(end), Some(b' ' | b'\t')) {
            end += 1;
        }
        return Some((indent, end));
    }
    let mut end = marker_start;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    if end > marker_start
        && matches!(bytes.get(end), Some(b'.' | b')'))
        && matches!(bytes.get(end + 1), Some(b' ' | b'\t'))
    {
        end += 2;
        while matches!(bytes.get(end), Some(b' ' | b'\t')) {
            end += 1;
        }
        return Some((indent, end));
    }
    None
}

fn opening_fence(line: &str) -> Option<(char, usize, String)> {
    let indent = line.bytes().take_while(|byte| *byte == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let marker = rest.chars().next()?;
    if !matches!(marker, '`' | '~') {
        return None;
    }
    let length = rest
        .chars()
        .take_while(|character| *character == marker)
        .count();
    if length < 3 {
        return None;
    }
    let language = rest[length..].trim().to_string();
    if marker == '`' && language.contains('`') {
        return None;
    }
    Some((marker, length, language))
}

fn is_closing_fence(line: &str, marker: char, minimum_length: usize) -> bool {
    let indent = line.bytes().take_while(|byte| *byte == b' ').count();
    if indent > 3 {
        return false;
    }
    let rest = &line[indent..];
    let length = rest
        .chars()
        .take_while(|character| *character == marker)
        .count();
    length >= minimum_length && rest[length..].trim().is_empty()
}

fn inline_markdown_runs(
    text: &str,
    source_offset: usize,
    base_style: Style,
    code_style: Style,
    use_color: bool,
) -> Option<Vec<RenderRun>> {
    let mut runs = Vec::new();
    let mut cursor = 0_usize;
    let mut plain_start = 0_usize;
    while let Some(relative_start) = text[cursor..].find('`') {
        let start = cursor + relative_start;
        let delimiter_length = text[start..]
            .bytes()
            .take_while(|byte| *byte == b'`')
            .count();
        let content_start = start + delimiter_length;
        let mut search = content_start;
        let close = loop {
            let relative_close = text[search..].find('`')?;
            let close_start = search + relative_close;
            let close_length = text[close_start..]
                .bytes()
                .take_while(|byte| *byte == b'`')
                .count();
            if close_length == delimiter_length {
                break close_start;
            }
            search = close_start + close_length;
            if search >= text.len() {
                return None;
            }
        };
        if start > plain_start {
            runs.push(source_run(
                &text[plain_start..start],
                base_style,
                source_offset + plain_start,
            ));
        }
        if !use_color {
            runs.push(visual_run(
                &text[start..content_start],
                code_style,
                source_offset + start,
            ));
        }
        runs.push(source_run(
            &text[content_start..close],
            code_style,
            source_offset + content_start,
        ));
        if !use_color {
            let close_end = close + delimiter_length;
            runs.push(visual_run(
                &text[close..close_end],
                code_style,
                source_offset + close,
            ));
        }
        cursor = close + delimiter_length;
        plain_start = cursor;
    }
    if plain_start < text.len() {
        runs.push(source_run(
            &text[plain_start..],
            base_style,
            source_offset + plain_start,
        ));
    }
    Some(runs)
}

fn find_transcript_anchor_row(rows: &[TranscriptRow], anchor: &TranscriptAnchor) -> Option<usize> {
    let matches_exact_source = |row: &&TranscriptRow| {
        row.anchor.turn_index == anchor.turn_index
            && row.anchor.source_id == anchor.source_id
            && row.anchor.source_order == anchor.source_order
    };
    rows.iter()
        .enumerate()
        .filter(|(_, row)| matches_exact_source(row))
        .filter(|(_, row)| row.anchor.byte_offset <= anchor.byte_offset)
        .last()
        .or_else(|| {
            rows.iter()
                .enumerate()
                .filter(|(_, row)| matches_exact_source(row))
                .min_by_key(|(_, row)| row.anchor.byte_offset.abs_diff(anchor.byte_offset))
        })
        .or_else(|| {
            rows.iter()
                .enumerate()
                .filter(|(_, row)| {
                    row.anchor.turn_index == anchor.turn_index
                        && row.anchor.source_id == anchor.source_id
                })
                .min_by_key(|(_, row)| row.anchor.byte_offset.abs_diff(anchor.byte_offset))
        })
        .or_else(|| {
            rows.iter()
                .enumerate()
                .filter(|(_, row)| row.anchor.turn_index == anchor.turn_index)
                .min_by_key(|(_, row)| {
                    (
                        row.anchor.source_order.abs_diff(anchor.source_order),
                        row.anchor.byte_offset.abs_diff(anchor.byte_offset),
                    )
                })
        })
        .map(|(index, _)| index)
}

fn transcript_page_up_start(
    current: usize,
    max_scroll: usize,
    page_rows: usize,
    following_tail: bool,
) -> usize {
    if following_tail {
        max_scroll.saturating_sub(page_rows)
    } else {
        current.saturating_sub(page_rows)
    }
}

fn transcript_page_down_start(
    current: usize,
    max_scroll: usize,
    page_rows: usize,
) -> Option<usize> {
    let next = current.saturating_add(page_rows);
    (next < max_scroll).then_some(next)
}

fn wrap_transcript(text: &str, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for logical_line in text.split('\n') {
        let mut row = String::new();
        let mut row_width = 0_usize;
        for grapheme in UnicodeSegmentation::graphemes(logical_line, true) {
            let grapheme_width = UnicodeWidthStr::width(grapheme);
            if row_width > 0 && row_width.saturating_add(grapheme_width) > width {
                rows.push(std::mem::take(&mut row));
                row_width = 0;
            }
            row.push_str(grapheme);
            row_width = row_width.saturating_add(grapheme_width);
        }
        rows.push(row);
    }
    rows.into_iter().map(Line::from).collect()
}

fn byte_offset_after_wrapped_rows(text: &str, start: usize, width: usize, rows: usize) -> usize {
    let start = char_boundary_at_or_before(text, start);
    if rows == 0 || start >= text.len() {
        return start;
    }

    let width = width.max(1);
    let mut rows_used = 1;
    let mut row_width = 0_usize;
    for (relative_start, grapheme) in UnicodeSegmentation::grapheme_indices(&text[start..], true) {
        let absolute_start = start + relative_start;
        let grapheme_end = absolute_start + grapheme.len();
        if grapheme == "\n" {
            if rows_used >= rows {
                return grapheme_end;
            }
            rows_used += 1;
            row_width = 0;
            continue;
        }

        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if row_width > 0 && row_width.saturating_add(grapheme_width) > width {
            if rows_used >= rows {
                return absolute_start;
            }
            rows_used += 1;
            row_width = 0;
        }
        row_width = row_width.saturating_add(grapheme_width);
    }
    text.len()
}

fn persist_view_draft(
    catalog: &SessionCatalog,
    view: &ConversationState,
) -> Result<(), Box<dyn Error>> {
    if let Some(record_id) = view.session_id.as_deref().or(view.draft_id.as_deref()) {
        catalog.save_draft_content(record_id, SessionInterface::Tui, view.draft_blocks())?;
    }
    Ok(())
}

fn new_request_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let sequence = REQUEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("tui-{nanos:x}-{:x}-{sequence}", process::id())
}

/// The transcript prompt for a draft: text with an `[image: ...]` marker in
/// each image position.
fn draft_display(blocks: &[DraftBlock]) -> String {
    blocks
        .iter()
        .map(|block| match block {
            DraftBlock::Text { text } => text.clone(),
            DraftBlock::Image(image) => {
                transcript::image_label(&image.attachment.media_type, image.attachment.byte_len)
            }
        })
        .collect()
}

fn draft_image_identity(blocks: &[DraftBlock]) -> Vec<(String, u64, String)> {
    draft_images(blocks)
        .map(|image| {
            (
                image.attachment.media_type.clone(),
                image.attachment.byte_len,
                image.attachment.sha256.clone(),
            )
        })
        .collect()
}

fn content_image_identity(content: Option<&[ContentBlock]>) -> Vec<(String, u64, String)> {
    content
        .unwrap_or_default()
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Image {
                source:
                    ImageSource::Attachment {
                        media_type,
                        byte_len,
                        sha256,
                        ..
                    },
            } => Some((media_type.clone(), *byte_len, sha256.clone())),
            _ => None,
        })
        .collect()
}

fn restored_draft(current: &str, submitted: Option<String>, draft_edited: bool) -> String {
    if draft_edited {
        current.to_string()
    } else {
        submitted.unwrap_or_else(|| current.to_string())
    }
}

fn draw(frame: &mut Frame<'_>, app: &mut App) {
    if app.terminal_too_small() {
        draw_small_terminal(frame, app);
        return;
    }
    match app.screen {
        Screen::Workspace => draw_workspace(frame, app),
        Screen::Warning => draw_warning(frame, app),
        Screen::Conversation => draw_conversation(frame, app),
        Screen::SessionPicker => draw_session_picker(frame, app),
        Screen::Search => draw_search(frame, app),
        Screen::Rename => draw_text_dialog(frame, app, "Rename session", "New title:"),
        Screen::Export => draw_text_dialog(frame, app, "Export transcript", "Save transcript to:"),
        Screen::CopyFallback => {
            draw_text_dialog(frame, app, "Save selected text", "Save copied text to:")
        }
        Screen::AttachFile => draw_text_dialog(frame, app, "Attach image", "Image file path:"),
        Screen::ProviderSettings => draw_provider_settings(frame, app),
    }
}

fn draw_workspace(frame: &mut Frame<'_>, app: &App) {
    let frame_area = frame.area();
    let area = dialog_rect(88, 42, frame_area);
    let width = area.width.saturating_sub(2) as usize;
    let intro = [
        "Select an existing workspace directory before starting a turn.",
        "Enter a path and press Enter to select it.",
    ];
    let path = format!("Path: {}", app.workspace_input);
    let mut lines = Vec::new();
    let (path_row, path_column) = if is_narrow(frame_area.width) {
        for text in intro {
            lines.extend(wrap_phrases(text, width).into_iter().map(Line::from));
        }
        lines.push(Line::from(""));
        lines.extend(narrow_path_rows(&path, width));
        let column = lines.last().map(Line::width).unwrap_or_default();
        (lines.len(), column + 1)
    } else {
        lines.extend(intro.map(Line::from));
        lines.push(Line::from(""));
        let path_rows = wrapped_line_rows(&Line::from(path), width);
        let column = path_rows
            .last()
            .map(|line| line.width())
            .unwrap_or_default();
        lines.extend(path_rows);
        (lines.len(), column + 1)
    };
    lines.push(Line::from(""));
    lines.extend(wrapped_line_rows(
        &Line::from(sanitize::terminal_safe_text(&app.status)),
        width,
    ));
    lines.push(Line::from(""));
    // The keys of the screen in one line. Esc goes back only when a folder is
    // recorded, so the way out is Ctrl-C alone then.
    let keys = if app.workspace.is_some() {
        "Enter select · Esc back · Ctrl-C quit"
    } else {
        "Enter select · Ctrl-C quit"
    };
    lines.extend(wrapped_line_rows(&Line::from(keys), width));
    let area = dialog_box(frame_area, area, lines.len());
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .block(titled_block(frame_area, area, "Workspace"))
            .wrap(Wrap { trim: false }),
        area,
    );
    let x = area.x.saturating_add(path_column as u16);
    let y = area.y.saturating_add(path_row as u16);
    frame.set_cursor_position((
        x.min(area.right().saturating_sub(2)),
        y.min(area.bottom().saturating_sub(2)),
    ));
}

fn draw_warning(frame: &mut Frame<'_>, app: &App) {
    let frame_area = frame.area();
    let area = dialog_rect(96, 46, frame_area);
    let width = area.width.saturating_sub(2) as usize;
    let mut lines = wrapped_line_rows(&warning_line(app.use_color), width);
    lines.push(Line::from(""));
    lines.extend(warning_workspace_rows(app, width));
    lines.push(Line::from(""));
    lines.extend(wrapped_line_rows(
        &Line::from("Press Enter to acknowledge and open the composer."),
        width,
    ));
    lines.extend(wrapped_line_rows(
        &Line::from("Press Esc to choose another workspace."),
        width,
    ));
    let area = dialog_box(frame_area, area, lines.len());
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Before your first turn"),
            )
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// The workspace on at most two rows. A longer path keeps its end.
fn warning_workspace_rows(app: &App, width: usize) -> Vec<Line<'static>> {
    let label = "Workspace: ";
    let path = app
        .workspace
        .as_deref()
        .map(|path| sanitize::terminal_safe_text(&path.display().to_string()))
        .unwrap_or_else(|| "(not set)".to_string());
    // A row of wide characters can leave one column unused.
    let room = (width.saturating_sub(1) * 2).saturating_sub(label.len());
    wrap_transcript(&format!("{label}{}", tail_to_width(&path, room)), width)
}

fn warning_line(use_color: bool) -> Line<'static> {
    let line = Line::from(WARNING);
    if use_color {
        line.style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        line
    }
}

fn draw_small_terminal(frame: &mut Frame<'_>, app: &App) {
    let (columns, rows) = required_terminal_size(app.terminal_columns);
    let lines = vec![
        Line::from("Terminal too small"),
        Line::from(format!(
            "Minimum supported size: {columns} columns x {rows} rows."
        )),
        Line::from("Resize to continue. Draft and active-turn state are preserved."),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Resize terminal"),
            )
            .wrap(Wrap { trim: false }),
        frame.area(),
    );
}

const SESSION_PICKER_TITLE: &str = "Sessions · title · workspace · recent · status";

/// One-column session picker: the selected session is shown in full, the others
/// take two elided rows, and the key hints stay on screen.
fn draw_narrow_session_picker(frame: &mut Frame<'_>, app: &App) {
    let area = frame.area();
    let width = area.width.saturating_sub(2) as usize;
    let detail_width = width.saturating_sub(4);
    let visible = app.visible_session_indices();
    let cursor = if app.picker_searching { "▏" } else { "" };
    let mut lines = vec![Line::from(narrow_query_row(
        "Filter: ",
        &format!("{}{cursor}", app.session_filter),
        width,
    ))];
    let hints = [
        "/ filter · ↑/↓ select · Enter reopen · N new · R rename · W workspace",
        "S search transcript · F3/Esc back · browse is read-only and never sends",
    ]
    .iter()
    .flat_map(|text| wrap_phrases(text, width))
    .map(Line::from)
    .collect::<Vec<_>>();
    if visible.is_empty() {
        let text = if app.sessions.is_empty() {
            "No sessions yet. Press N to create one."
        } else {
            "No titles match. Press / to edit the filter or Esc to return."
        };
        lines.extend(wrap_phrases(text, width).into_iter().map(Line::from));
    }

    let mut room = (area.height as usize).saturating_sub(2 + lines.len() + 1 + hints.len());
    // The rest of the room keeps the state, age, and workspace in view.
    let title_limit = (room / 2).max(1);
    let active_id = app.session_id.as_deref().or(app.draft_id.as_deref());
    let session_rows = |position: usize| {
        let session = &app.sessions[visible[position]];
        let title = sanitize::terminal_safe_text(
            session
                .name
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or("Untitled conversation"),
        );
        let current = active_id == Some(session.id.as_str());
        let state = format!(
            "[{}]  {}",
            session_state_label(session),
            relative_time(session.updated_at_ms)
        );
        let workspace = sanitize::terminal_safe_text(
            &session
                .cwd
                .as_deref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "(workspace not set)".to_string()),
        );
        let additions = match session.additional_directories.len() {
            0 => String::new(),
            1 => " +1 dir".to_string(),
            count => format!(" +{count} dirs"),
        };
        let turns = format!("{additions} · {} turns", session.turns.len());
        if position != app.picker_index {
            let marker = if current { "*" } else { " " };
            let title_width = width.saturating_sub(4 + UnicodeWidthStr::width(state.as_str()));
            let path_width = detail_width.saturating_sub(UnicodeWidthStr::width(turns.as_str()));
            return vec![
                format!(
                    "{marker} {}  {state}",
                    truncate_to_width(&title, title_width)
                ),
                format!("    {}{turns}", truncate_to_width(&workspace, path_width)),
            ];
        }
        let mut details = vec![
            state,
            format!("{workspace}{turns}"),
            sanitize::terminal_safe_text(&session.id),
        ];
        if current {
            details.push(format!(
                "model: {}",
                sanitize::terminal_safe_text(&status_provider_and_model(app).1)
            ));
        }
        for directory in &session.additional_directories {
            let missing = if directory.is_dir() { "" } else { " (missing)" };
            details.push(sanitize::terminal_safe_text(&format!(
                "also: {}{missing}",
                directory.display()
            )));
        }
        let title_width = width.saturating_sub(2);
        elide_rows(wrap_phrases(&title, title_width), title_limit, title_width)
            .into_iter()
            .enumerate()
            .map(|(row, text)| format!("{} {text}", if row == 0 { ">" } else { " " }))
            .chain(
                details
                    .iter()
                    .flat_map(|detail| wrap_phrases(detail, detail_width))
                    .map(|text| format!("    {text}")),
            )
            .collect::<Vec<_>>()
    };

    if app.picker_index < visible.len() {
        let selected = elide_rows(session_rows(app.picker_index), room, width);
        room -= selected.len();
        let mut before = Vec::new();
        for position in (0..app.picker_index).rev() {
            let rows = session_rows(position);
            if rows.len() > room {
                break;
            }
            room -= rows.len();
            before.push(rows);
        }
        lines.extend(before.into_iter().rev().flatten().map(Line::from));
        for row in selected {
            let line = Line::from(row);
            lines.push(if app.use_color {
                line.style(
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                line
            });
        }
        for position in app.picker_index + 1..visible.len() {
            let rows = session_rows(position);
            if rows.len() > room {
                break;
            }
            room -= rows.len();
            lines.extend(rows.into_iter().map(Line::from));
        }
    }
    lines.push(Line::from(""));
    lines.extend(hints);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).block(titled_block(area, area, SESSION_PICKER_TITLE)),
        area,
    );
}

fn draw_session_picker(frame: &mut Frame<'_>, app: &App) {
    if is_narrow(frame.area().width) {
        draw_narrow_session_picker(frame, app);
        return;
    }
    let area = centered_rect(94, 90, frame.area());
    let width = area.width.saturating_sub(2) as usize;
    let visible = app.visible_session_indices();
    let hint_one =
        "/ filter titles  ·  ↑/↓ select  ·  Enter reopen  ·  N new  ·  R rename  ·  W workspace";
    let hint_two = "S search transcript  ·  F3/Esc back  ·  browse is read-only and never sends";
    let hint_rows = wrap_phrases(hint_one, width).len() + wrap_phrases(hint_two, width).len();
    let mut lines = vec![Line::from(format!(
        "Filter: {}{}",
        app.session_filter,
        if app.picker_searching { "▏" } else { "" }
    ))];
    if visible.is_empty() {
        lines.push(Line::from(if app.sessions.is_empty() {
            "No sessions yet. Press N to create one."
        } else {
            "No titles match. Press / to edit the filter or Esc to return."
        }));
    } else {
        // Two borders, the filter, a blank row and the hints.
        let room = (area.height as usize).saturating_sub(4 + hint_rows);
        let active_id = app.session_id.as_deref().or(app.draft_id.as_deref());
        // The rows of every session, so that the selected one and the hints
        // are both in the frame.
        let sessions: Vec<Vec<Line<'static>>> = visible
            .iter()
            .enumerate()
            .map(|(position, index)| {
                wide_picker_session_lines(
                    app,
                    *index,
                    width,
                    position == app.picker_index,
                    active_id,
                )
            })
            .collect();
        let selected = app.picker_index.min(sessions.len().saturating_sub(1));
        let mut start = selected;
        let mut used = sessions[selected].len();
        while start > 0 && used + sessions[start - 1].len() <= room {
            start -= 1;
            used += sessions[start].len();
        }
        let mut end = selected + 1;
        while end < sessions.len() && used + sessions[end].len() <= room {
            used += sessions[end].len();
            end += 1;
        }
        for session in &sessions[start..end] {
            lines.extend(session.iter().cloned());
        }
    }
    lines.push(Line::from(""));
    lines.extend(wrapped_line_rows(&Line::from(hint_one), width));
    lines.extend(wrapped_line_rows(&Line::from(hint_two), width));
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(SESSION_PICKER_TITLE),
            )
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// The lines of one session in the wide picker: the title with its state and
/// its age, the details, and the other directories of the selected session.
fn wide_picker_session_lines(
    app: &App,
    index: usize,
    width: usize,
    selected: bool,
    active_id: Option<&str>,
) -> Vec<Line<'static>> {
    let session = &app.sessions[index];
    let title = session
        .name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("Untitled conversation");
    let current = active_id == Some(session.id.as_str());
    let marker = if selected {
        ">"
    } else if current {
        "*"
    } else {
        " "
    };
    let first = format!(
        "{}  [{}]  {}",
        sanitize::terminal_safe_text(title),
        session_state_label(session),
        relative_time(session.updated_at_ms),
    );
    let workspace = session
        .cwd
        .as_deref()
        .map(Path::display)
        .map(|path| path.to_string())
        .unwrap_or_else(|| "(workspace not set)".to_string());
    let model = if current {
        format!(
            "  ·  model: {}",
            sanitize::terminal_safe_text(&status_provider_and_model(app).1)
        )
    } else {
        String::new()
    };
    let additions = match session.additional_directories.len() {
        0 => String::new(),
        1 => " +1 dir".to_string(),
        count => format!(" +{count} dirs"),
    };
    let second = format!(
        "{}{additions}  ·  {} turns  ·  {}{}",
        sanitize::terminal_safe_text(&workspace),
        session.turns.len(),
        sanitize::terminal_safe_text(&session.id),
        model,
    );
    // The marker is on the first row of the title only; the rows of a wrapped
    // title keep the column of the text.
    let style = if selected && app.use_color {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let mut lines = prefixed_rows(&first, &format!("{marker} "), "  ", width, style);
    lines.extend(prefixed_rows(
        &second,
        "    ",
        "    ",
        width,
        Style::default(),
    ));
    if selected && !session.additional_directories.is_empty() {
        let directories = session
            .additional_directories
            .iter()
            .map(|directory| {
                let missing = if directory.is_dir() { "" } else { " (missing)" };
                format!("{}{missing}", directory.display())
            })
            .collect::<Vec<_>>()
            .join("  ·  ");
        lines.extend(prefixed_rows(
            &format!("also: {}", sanitize::terminal_safe_text(&directories)),
            "    ",
            "    ",
            width,
            Style::default(),
        ));
    }
    lines
}

/// The rows of a line: the text is wrapped at the width without the prefix,
/// and every row starts with the prefix. The first row may carry another
/// prefix, so that a marker stays on the first row only.
fn prefixed_rows(
    text: &str,
    first_prefix: &str,
    rest_prefix: &str,
    width: usize,
    style: Style,
) -> Vec<Line<'static>> {
    let room = width.saturating_sub(first_prefix.chars().count());
    wrap_phrases(text, room)
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let prefix = if index == 0 {
                first_prefix
            } else {
                rest_prefix
            };
            Line::from(format!("{prefix}{row}")).style(style)
        })
        .collect()
}

fn draw_search(frame: &mut Frame<'_>, app: &App) {
    let area = dialog_rect(90, 82, frame.area());
    let narrow = is_narrow(frame.area().width);
    let width = area.width.saturating_sub(2) as usize;
    let query = format!("{}▏", app.search_query);
    let mut lines = vec![Line::from(if narrow {
        narrow_query_row("Search: ", &query, width)
    } else {
        format!("Search: {query}")
    })];
    if app.search_query.is_empty() {
        lines.push(Line::from(
            "Search titles and complete sanitized transcript source.",
        ));
        lines.push(Line::from(
            "Type to search; Ctrl-U clears; Up/Down select; Enter opens; Esc closes.",
        ));
    } else if app.search_hits.is_empty() {
        lines.push(Line::from(
            "No matches. Backspace edits the query; Ctrl-U clears it.",
        ));
    } else {
        let hint = format!(
            "Match {} of {} · Up/Down select · Enter opens · Ctrl-U clears · Esc closes",
            app.search_index + 1,
            app.search_hits.len()
        );
        lines.extend(wrap_phrases(&hint, width).into_iter().map(Line::from));
        lines.push(Line::from(""));
        // A hit takes two rows, the label and the excerpt.
        let page_size = ((area.height as usize).saturating_sub(2 + lines.len()) / 2).max(1);
        let start = app.search_index.saturating_sub(page_size.saturating_sub(1));
        for (index, hit) in app
            .search_hits
            .iter()
            .enumerate()
            .skip(start)
            .take(page_size)
        {
            let prefix = if index == app.search_index {
                "> "
            } else {
                "  "
            };
            let label = format!("{prefix}{}", sanitize::terminal_safe_text(&hit.label));
            let excerpt = format!("    {}", sanitize::terminal_safe_text(&hit.excerpt));
            lines.push(Line::from(truncate_to_width(&label, width)));
            lines.push(Line::from(truncate_to_width(&excerpt, width)));
        }
    }
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Search history"),
            )
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_text_dialog(frame: &mut Frame<'_>, app: &App, title: &str, prompt: &str) {
    let frame_area = frame.area();
    let area = dialog_rect(82, 40, frame_area);
    let narrow = is_narrow(frame_area.width);
    let width = area.width.saturating_sub(2) as usize;
    let path_lines = |path: String| {
        if narrow {
            narrow_path_rows(&path, width)
        } else {
            wrapped_line_rows(&Line::from(path), width)
        }
    };
    let confirming = app.overwrite_export.as_ref();
    let mut lines = Vec::new();
    if let Some(path) = confirming {
        lines.extend(path_lines(sanitize::terminal_safe_text(
            &path.display().to_string(),
        )));
        lines.push(Line::from("This file already exists."));
        lines.extend(wrapped_line_rows(
            &Line::from("Press Y to replace it after confirmation, N or Esc to cancel."),
            width,
        ));
    } else {
        lines.push(Line::from(prompt));
        lines.extend(path_lines(format!(
            "{}▏",
            sanitize::terminal_safe_text(&app.dialog_input)
        )));
        lines.push(Line::from("Enter confirms · Esc cancels"));
        lines.extend(wrapped_line_rows(
            &Line::from(sanitize::terminal_safe_text(&app.status)),
            width,
        ));
    }
    let area = dialog_box(frame_area, area, lines.len());
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .block(titled_block(frame_area, area, title))
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// The provider settings screen: the provider, the base URL, the model and
/// the API key, which is shown as dots and never as text.
fn draw_provider_settings(frame: &mut Frame<'_>, app: &App) {
    const LABEL: usize = 11;
    let frame_area = frame.area();
    let narrow = is_narrow(frame_area.width);
    // The width does not depend on the height, so the lines can be built
    // before the box that holds them is known.
    let box_width = if narrow {
        frame_area.width
    } else {
        frame_area.width * 90 / 100
    };
    let width = box_width.saturating_sub(2) as usize;
    let value_width = width.saturating_sub(LABEL).max(1);
    let mut lines = Vec::new();
    for (field, label) in [
        (ProviderField::Provider, "Provider"),
        (ProviderField::BaseUrl, "Base URL"),
        (ProviderField::Model, "Model"),
        (ProviderField::ApiKey, "API key"),
    ] {
        let raw = match field {
            ProviderField::ApiKey if app.provider_draft.api_key.is_empty() => {
                // The saved key is never held in the draft, so the row says
                // that one is there.
                if app.provider_state.saved_settings().is_some() {
                    "(saved)".to_string()
                } else {
                    String::new()
                }
            }
            ProviderField::ApiKey => app.provider_draft.masked_key(),
            _ => app.provider_draft.field(field).to_string(),
        };
        let text = sanitize::terminal_safe_text(&raw);
        let mut value = tail_to_width(&text, value_width.saturating_sub(1));
        if app.provider_field == field {
            value.push('▏');
        }
        // The narrow hint has no room for these keys.
        if narrow && field == ProviderField::Provider {
            value.push_str(" · ↑/↓ changes it");
        }
        lines.push(Line::from(format!(
            "{:<width$}{}",
            label,
            value,
            width = LABEL
        )));
    }
    // The groups come in the order they matter, so that a short frame drops
    // the standing notes before it drops the reason for a refusal.
    let mut groups: Vec<Vec<Line<'static>>> = Vec::new();
    if !app.provider_notice.is_empty() {
        groups.push(wrapped_lines(&app.provider_notice, width));
    }
    if let Some(error) = app.provider_state.read_error() {
        groups.push(wrapped_lines(error, width));
    }
    if let Some(path) = app.provider_state.path.as_ref() {
        let text = sanitize::terminal_safe_text(&path.display().to_string());
        let label = "Key file: ";
        let room = width.saturating_sub(label.len()).max(1);
        groups.push(vec![Line::from(format!(
            "{label}{}",
            tail_to_width(&text, room)
        ))]);
    }
    for note in provider_notices(app) {
        groups.push(wrapped_lines(&note, width));
    }
    let hint = if narrow {
        "Enter saves · Esc leaves · Tab next field"
    } else {
        "Enter saves · Esc leaves · Tab next field · ↑/↓ provider"
    };
    let hint_line = Line::from(truncate_to_width(hint, width));
    // The fields and the hint always fit; the groups fill what is left of
    // the frame.
    let room = frame_area.height.saturating_sub(2) as usize;
    let mut used = lines.len();
    let mut separated = false;
    for group in groups {
        let need = group.len() + usize::from(separated);
        if used + need + 1 > room {
            continue;
        }
        if !separated {
            lines.push(Line::from(""));
            used += 1;
            separated = true;
        }
        lines.extend(group);
        used += need;
    }
    lines.push(hint_line);
    // The box is as tall as the lines it holds.
    let box_height = ((lines.len() + 2) as u16).min(frame_area.height);
    let area = Rect {
        x: frame_area.x + (frame_area.width - box_width) / 2,
        y: frame_area.y + (frame_area.height - box_height) / 2,
        width: box_width,
        height: box_height,
    };
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .block(titled_block(frame.area(), area, "Provider settings"))
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// The lines of a note, wrapped to the width of the screen.
fn wrapped_lines(text: &str, width: usize) -> Vec<Line<'static>> {
    wrap_phrases(text, width)
        .into_iter()
        .map(Line::from)
        .collect()
}

/// The notes the provider settings screen shows under the fields: what is
/// wrong with the file and what the environment decides.
fn provider_notices(app: &App) -> Vec<String> {
    let mut notes = Vec::new();
    if app.provider_state.path.is_none() {
        notes.push(provider_settings::NO_CONFIG_FOLDER.to_string());
    }
    if app.provider_state.environment_decides {
        notes.push("The environment decides; this file is not in use now.".to_string());
    } else {
        notes.push("A key in the environment wins over this file.".to_string());
    }
    if app.provider_draft.base_url.trim().is_empty() {
        notes.push(format!(
            "A blank base URL is {}.",
            app.provider_draft.provider.default_base_url()
        ));
    }
    notes
}

/// The keyboard guide for narrow frames: each line fits 46 columns, and the
/// whole list fits the 22 rows a 24-row frame leaves inside its border.
const NARROW_HELP: [&str; 22] = [
    "Enter send · Alt-Enter/Ctrl-J newline",
    "/ on an empty line: commands · @ lists files",
    "Esc/Ctrl-C stop a turn · Ctrl-C exit when idle",
    "Up/Down draft line, or previous/next prompt",
    "PageUp/PageDown scroll · Ctrl-End newest",
    "Ctrl-Z/Y undo/redo · Ctrl-Up/Down tool row",
    "F2/Ctrl-P actions · attach or paste images",
    "F3 sessions: / filter · N new · R rename",
    "   W workspace · S search · Enter reopen",
    "Ctrl-F search titles and transcripts",
    "   Enter open · Ctrl-U clear · Esc close",
    "F4 inspect the tool row or the latest turn",
    "   Up/Down field · [/] turn",
    "   Shift-PageUp/PageDown scroll a field",
    "   Ctrl-R retry the latest failed turn",
    "F5 copy field · F7 save field to a file",
    "F6 export transcript; asks before replacing",
    "F8 session rail, at 105 columns and wider",
    "Viewing and searching never send.",
    "Retry asks first (Y): it sends the prompt",
    "again and may repeat tool side effects.",
    "?/F1 this help · Esc closes what is open.",
];

fn start_error_rows(app: &App, width: usize) -> Vec<Line<'static>> {
    let Some(reason) = &app.start_error else {
        return Vec::new();
    };
    let style = transcript_style(TranscriptBlockKind::Error, app.use_color);
    wrap_phrases(&sanitize::terminal_safe_text(reason), width)
        .into_iter()
        .map(|row| Line::styled(row, style))
        .collect()
}

fn draw_conversation(frame: &mut Frame<'_>, app: &mut App) {
    let frame_area = frame.area();
    let composer_width = composer_width(frame_area.width);
    let (composer_lines, (cursor_row, cursor_column)) = app.composer_layout(composer_width);
    let show_hint = app.composer.text().is_empty() && !app.read_only && app.has_workspace();
    let composer_content_rows = if show_hint {
        2
    } else {
        composer_lines.len().clamp(1, MAX_COMPOSER_CONTENT_ROWS)
    };
    let composer_panel_height = (composer_content_rows as u16).saturating_add(2);
    let image_lines = draft_image_lines(app, composer_width);
    let images_panel_height = if image_lines.is_empty() {
        0
    } else {
        (image_lines.len() as u16).saturating_add(2)
    };
    let narrow = is_narrow(frame_area.width);
    let footer_rows = app.footer_rows(frame_area.width as usize);
    let active_id = app.current_record_id();
    let title = app.current_session_title();
    let catalog_state = app
        .current_catalog_session()
        .filter(|session| {
            session.run_state != CatalogRunState::Active || !app.turn_status.is_active()
        })
        .map(session_state_label)
        .filter(|state| *state != "Ready");
    let width = frame_area.width as usize;
    let mut header_rows = vec![truncate_to_width(
        &format!("status: {}  |  {title}", app.turn_status.display()),
        width,
    )];
    let mut details = Vec::new();
    if let Some(state) = catalog_state {
        details.push(format!("catalog: {state}"));
    }
    if app.turn_status.is_active() {
        details.push(format_duration(app.elapsed()));
    }
    if let Some(tool) = &app.active_tool {
        details.push(format!("tool: {}", sanitize::terminal_safe_text(tool)));
    }
    if !details.is_empty() {
        header_rows.push(truncate_to_width(&details.join(" · "), width));
    }
    let mut chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_rows.len() as u16),
            Constraint::Min(1),
            Constraint::Length(images_panel_height),
            Constraint::Length(composer_panel_height),
            Constraint::Length(footer_rows.len() as u16),
        ])
        .split(frame_area)
        .to_vec();
    let images_area = chunks.remove(2);
    let header = Paragraph::new(header_rows.into_iter().map(Line::from).collect::<Vec<_>>());
    frame.render_widget(
        if app.use_color {
            header.style(Style::default().fg(Color::Cyan))
        } else {
            header
        },
        chunks[0],
    );

    let rail_visible = app.session_rail_visible();
    let rail_width = if rail_visible { SESSION_RAIL_WIDTH } else { 0 };
    let workbench_width = frame_area.width.saturating_sub(rail_width);
    let inspector_docked = app.inspector_open
        && workbench_width >= MIN_DOCKED_CONVERSATION_WIDTH + MIN_DOCKED_INSPECTOR_WIDTH;
    let mut body_constraints = Vec::new();
    if rail_visible {
        body_constraints.push(Constraint::Length(SESSION_RAIL_WIDTH));
    }
    if inspector_docked {
        body_constraints.push(Constraint::Min(MIN_DOCKED_CONVERSATION_WIDTH));
        body_constraints.push(Constraint::Length(MIN_DOCKED_INSPECTOR_WIDTH));
    } else {
        body_constraints.push(Constraint::Min(1));
    }
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(body_constraints)
        .split(chunks[1]);
    let transcript_index = if rail_visible { 1 } else { 0 };
    if rail_visible {
        let mut rail_lines = vec![
            Line::from("F3 picker · F8 hide"),
            Line::from(truncate_to_width(&title, (SESSION_RAIL_WIDTH - 2) as usize)),
            Line::from(""),
        ];
        for session in app.sessions.iter().take(4) {
            let name = session
                .name
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or("Untitled");
            let marker = if Some(session.id.as_str()) == active_id {
                "▶"
            } else {
                " "
            };
            rail_lines.push(Line::from(format!(
                "{marker} {}",
                truncate_to_width(
                    &sanitize::terminal_safe_text(name),
                    (SESSION_RAIL_WIDTH - 4) as usize,
                )
            )));
            rail_lines.push(Line::from(truncate_to_width(
                &format!("  {}", session_state_label(session)),
                (SESSION_RAIL_WIDTH - 2) as usize,
            )));
        }
        frame.render_widget(
            Paragraph::new(rail_lines)
                .block(Block::default().borders(Borders::ALL).title("Sessions")),
            body[0],
        );
    }

    let transcript_area = body[transcript_index];
    let transcript_width = transcript_area.width.max(1) as usize;
    let error_rows = start_error_rows(app, transcript_width);
    let (rebuilt_turns, built_rows, cached_rows) = {
        let view = &mut app.view;
        let transcript = &view.transcript;
        let (rebuilt_turns, built_rows) =
            view.transcript_rows_cache
                .refresh(transcript, transcript_width, app.use_color);
        (
            rebuilt_turns,
            built_rows,
            view.transcript_rows_cache.total_rows,
        )
    };
    app.render_counters.transcript_turn_rebuilds = app
        .render_counters
        .transcript_turn_rebuilds
        .saturating_add(rebuilt_turns as u64);
    app.render_counters.transcript_rows_built = app
        .render_counters
        .transcript_rows_built
        .saturating_add(built_rows as u64);
    // The start error scrolls with the transcript, as its last rows.
    let total_rows = cached_rows + error_rows.len();
    let show_position = total_rows > transcript_area.height as usize || app.transcript_new_content;
    let transcript_height = transcript_area
        .height
        .saturating_sub(u16::from(show_position))
        .max(1) as usize;
    let max_scroll = total_rows.saturating_sub(transcript_height);
    app.transcript_max_scroll = max_scroll;
    app.transcript_page_rows = transcript_height;
    let start_row = if app.transcript_follow_tail {
        max_scroll
    } else if let Some(anchor) = &app.transcript_anchor {
        app.view
            .transcript_rows_cache
            .row_for_anchor(anchor)
            .unwrap_or(app.transcript_scroll)
            .min(max_scroll)
    } else {
        app.transcript_scroll.min(max_scroll)
    };
    app.transcript_scroll = start_row;
    if app.transcript_follow_tail {
        app.transcript_anchor = None;
    } else {
        app.transcript_anchor = app
            .view
            .transcript_rows_cache
            .rows_in_range(start_row, start_row + 1)
            .first()
            .map(|row| row.anchor.clone());
    }
    app.inspector_turn = app
        .inspector_turn
        .min(app.transcript.len().saturating_sub(1));
    let end_row = (start_row + transcript_height).min(total_rows);
    let mut wrapped_transcript: Vec<Line> = if total_rows == 0 {
        if app.has_workspace() {
            vec![
                Line::from("What’s in this folder?"),
                Line::from("Find the largest files here."),
                Line::from("Create a notes file with a to-do list."),
            ]
        } else {
            vec![Line::from("Press W to choose a workspace.")]
        }
    } else {
        let visible_errors =
            start_row.saturating_sub(cached_rows)..end_row.saturating_sub(cached_rows);
        app.view
            .transcript_rows_cache
            .rows_in_range(start_row, end_row)
            .into_iter()
            .map(|row| {
                transcript_row_line(
                    row,
                    app.focused_tool.as_ref(),
                    transcript_width,
                    app.use_color,
                )
            })
            .chain(error_rows[visible_errors].iter().cloned())
            .collect()
    };
    if show_position {
        let cue = match (app.transcript_new_content, narrow) {
            (true, true) => " · new ↓ Ctrl-End",
            (true, false) => " · new content below (Ctrl-End)",
            _ => "",
        };
        wrapped_transcript.insert(
            0,
            Line::from(format!(
                "Rows {}-{} of {total_rows}{cue}",
                start_row + 1,
                end_row
            )),
        );
    }
    frame.render_widget(Paragraph::new(wrapped_transcript), transcript_area);
    if app.inspector_open {
        if inspector_docked {
            draw_inspector(frame, app, body[transcript_index + 1]);
        } else {
            // The composer and footer are drawn after this overlay, so a narrow
            // one stops above them; the footer also reports F5 and F7 results.
            let area = if narrow {
                chunks[0].union(chunks[1])
            } else {
                centered_rect(90, 72, frame_area)
            };
            frame.render_widget(Clear, area);
            draw_inspector(frame, app, area);
        }
    }

    let composer_title = if app.turn_status.is_active() {
        "Composer (turn active; Enter disabled)"
    } else if app.read_only {
        "Composer (read-only session)"
    } else {
        "Composer (Enter send)"
    };
    if !image_lines.is_empty() {
        frame.render_widget(
            Paragraph::new(image_lines).block(titled_block(
                frame_area,
                images_area,
                "Draft images · F2 → Remove draft image",
            )),
            images_area,
        );
    }
    let composer_height = chunks[2].height.saturating_sub(2).max(1) as usize;
    let composer_text = if show_hint {
        let style = if app.use_color {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default().add_modifier(Modifier::DIM)
        };
        vec![
            Line::styled("Ask leg to do anything", style),
            Line::styled("/ commands · @ files · ? keys", style),
        ]
    } else {
        composer_lines
            .into_iter()
            .map(|line| Line::from(sanitize::terminal_safe_text(&line)))
            .collect::<Vec<_>>()
    };
    let composer_scroll = cursor_row.saturating_sub(composer_height.saturating_sub(1));
    frame.render_widget(
        Paragraph::new(composer_text)
            .block(titled_block(frame_area, chunks[2], composer_title))
            .scroll((composer_scroll.min(u16::MAX as usize) as u16, 0)),
        chunks[2],
    );
    let footer = Text::from(footer_rows.join("\n"));
    frame.render_widget(Paragraph::new(footer), chunks[3]);

    if app.stop_chooser_open {
        draw_stop_chooser(frame, app);
    } else if let Some(selected) = app.attachment_chooser {
        draw_attachment_chooser(frame, app, selected);
    } else if app.retry_confirmation.is_some() {
        let area = dialog_rect(76, 28, frame_area);
        let width = area.width.saturating_sub(2) as usize;
        let warning = app
            .retry_confirmation
            .as_ref()
            .map(RetryIntent::warning)
            .unwrap_or_default();
        let mut lines = vec![Line::from("Explicit retry confirmation"), Line::from("")];
        lines.extend(wrapped_line_rows(
            &Line::from(sanitize::terminal_safe_text(warning)),
            width,
        ));
        lines.push(Line::from(""));
        lines.extend(wrapped_line_rows(
            &Line::from("Press Y to resend; Enter, N, or Esc to cancel."),
            width,
        ));
        let area = dialog_box(frame_area, area, lines.len());
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(lines)
                .block(titled_block(frame_area, area, "Retry"))
                .wrap(Wrap { trim: false }),
            area,
        );
    } else if app.show_help {
        let area = dialog_rect(96, 92, frame_area);
        let width = area.width.saturating_sub(2) as usize;
        let help = if narrow {
            NARROW_HELP.iter().copied().map(Line::from).collect()
        } else {
            vec![
                Line::from("Keyboard help"),
                Line::from(
                    "Enter sends · Alt-Enter/Ctrl-J insert newline · Esc stops a running turn · Ctrl-C stop/exit · / commands.",
                ),
                Line::from(
                    "Up/Down move by line; in an empty or recalled draft they show the previous/next prompt.",
                ),
                Line::from(
                    "Left/Right move · Home/End line · Backspace/Delete remove · Ctrl-Z/Y undo/redo · @ lists files.",
                ),
                Line::from(
                    "PageUp/Down browse transcript rows · Ctrl-End follows the tail · Esc closes the current overlay.",
                ),
                Line::from(
                    "Ctrl-Up/Down focuses the previous/next tool row without editing the composer.",
                ),
                Line::from(
                    "F1, or ? in an empty composer: help · F2/Ctrl-P actions · F3 sessions: / filter · N new · R rename · W workspace · Enter reopen.",
                ),
                Line::from("F8 shows or hides the session rail at 105 columns and wider."),
                Line::from(
                    "F2 → Attach image file / Paste image from clipboard adds JPEG, PNG, GIF, or WebP; pasted text stays text.",
                ),
                Line::from(
                    "F3 picker: S search · Ctrl-F searches titles and complete transcript source · Up/Down move through results.",
                ),
                Line::from(
                    "Search: Enter opens the match and matching tool details · Ctrl-U clears · Esc closes.",
                ),
                Line::from(
                    "F4 inspects the focused tool call; without a focused row, it toggles the latest turn inspector.",
                ),
                Line::from(
                    "Inspector: Up/Down fields · [/] previous/next turn · Shift-PageUp/Down scrolls long fields.",
                ),
                Line::from(
                    "F5 copies the selected prompt/reply/code/tool field through terminal OSC 52; it never runs it.",
                ),
                Line::from(
                    "If clipboard access is blocked, F7 saves the selected field to a file. F6 exports transcript data only.",
                ),
                Line::from(
                    "F6 asks before replacing an existing export. Viewing and searching never send.",
                ),
                Line::from(
                    "Ctrl-R in the inspector retries the latest failed turn only after this warning:",
                ),
                Line::from("Retry sends this prompt again and may repeat tool side effects."),
                Line::from("Press Y to retry; Enter, N, or Esc cancels without resending."),
            ]
        };
        // The rows of the help, wrapped to the width of the box.
        let mut rows: Vec<String> = Vec::new();
        for line in &help {
            let text: String = line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            rows.extend(wrap_phrases(&text, width));
        }
        // The hint row is there when the help does not fit in the box. The
        // narrow help is written for the narrow minimum height, so it is
        // shown whole and needs no hint.
        let content_rows = (area.height as usize).saturating_sub(2);
        let hint_rows = if narrow {
            0
        } else {
            usize::from(rows.len() > content_rows.saturating_sub(1))
        };
        let visible_rows = content_rows.saturating_sub(hint_rows);
        let scroll = app.help_scroll.min(rows.len().saturating_sub(visible_rows));
        app.help_scroll = scroll;
        app.help_page_rows = visible_rows.max(1);
        let mut lines: Vec<Line<'static>> = rows
            .iter()
            .skip(scroll)
            .take(visible_rows)
            .map(|row| Line::from(row.clone()))
            .collect();
        if hint_rows > 0 {
            lines.push(Line::from("PageUp/PageDown scroll · Esc closes"));
        }
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(lines)
                .block(titled_block(frame_area, area, "Help"))
                .wrap(Wrap { trim: false }),
            area,
        );
    } else if let Some(info) = app.info {
        draw_info(frame, app, info);
    } else if app.palette.is_some() {
        draw_command_palette(frame, app);
    } else {
        if let Some(selected) = app.command_list {
            draw_command_list(frame, app, selected, chunks[2]);
        }
        if let Some(list) = &app.file_list {
            draw_file_list(frame, app, list, chunks[2]);
        }
        let visible_row = cursor_row.saturating_sub(composer_scroll);
        let x = chunks[2]
            .x
            .saturating_add(1 + cursor_column.min(u16::MAX as usize) as u16)
            .min(chunks[2].right().saturating_sub(2));
        let y = chunks[2]
            .y
            .saturating_add(1 + visible_row.min(u16::MAX as usize) as u16)
            .min(chunks[2].bottom().saturating_sub(2));
        frame.set_cursor_position((x, y));
    }
}

/// One row per draft image: position, label, MIME, and size. Labels are
/// basenames or the clipboard marker, never paths.
fn draft_image_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let entries = app.draft_image_entries();
    let shown = if entries.len() > 3 { 2 } else { entries.len() };
    let mut lines = entries
        .iter()
        .take(shown)
        .enumerate()
        .map(|(index, (_, image))| {
            Line::from(truncate_to_width(
                &sanitize::terminal_safe_text(&draft_image_summary(index, image)),
                width,
            ))
        })
        .collect::<Vec<_>>();
    if entries.len() > shown {
        lines.push(Line::from(format!(
            "+{} more · F2 → Remove draft image lists all",
            entries.len() - shown
        )));
    }
    lines
}

fn draft_image_summary(index: usize, image: &DraftImage) -> String {
    format!(
        "[image {}] {} · {} · {}",
        index + 1,
        image.label,
        image.attachment.media_type,
        attachments::format_byte_size(image.attachment.byte_len)
    )
}

fn draw_attachment_chooser(frame: &mut Frame<'_>, app: &App, selected: usize) {
    let area = dialog_rect(78, 60, frame.area());
    let width = area.width.saturating_sub(4) as usize;
    let mut lines = wrapped_line_rows(&Line::from("Choose a draft image to remove"), width);
    lines.push(Line::from(""));
    let entries = app.draft_image_entries();
    // Two borders, the intro, a blank row and the hint.
    let hint = "↑/↓ select · Enter/Delete remove · Esc cancel";
    let available = (area.height as usize)
        .saturating_sub(2 + lines.len() + 1 + wrap_phrases(hint, width).len());
    let shown = chooser_window(available, selected, entries.len());
    for (index, (_, image)) in entries.iter().enumerate().take(shown.end).skip(shown.start) {
        let marker = if index == selected { ">" } else { " " };
        lines.push(Line::from(truncate_to_width(
            &sanitize::terminal_safe_text(&format!(
                "{marker} {}",
                draft_image_summary(index, image)
            )),
            width,
        )));
    }
    lines.push(Line::from(""));
    lines.extend(wrapped_line_rows(&Line::from(hint), width));
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .block(titled_block(frame.area(), area, "Remove draft image"))
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// The entries a chooser draws: the run around `selected` that fits the rows
/// that are free, so that the hints stay in the frame.
fn chooser_window(rows_available: usize, selected: usize, len: usize) -> std::ops::Range<usize> {
    let rows = rows_available.max(1);
    let start = selected
        .saturating_sub(rows.saturating_sub(1))
        .min(len.saturating_sub(rows));
    start..(start + rows).min(len)
}

/// The command list, on top of the conversation and against the composer.
fn draw_command_list(frame: &mut Frame<'_>, app: &App, selected: usize, composer: Rect) {
    let mut lines = commands::matching(app.composer.text())
        .into_iter()
        .enumerate()
        .map(|(index, command)| {
            let marker = if index == selected { ">" } else { " " };
            let name = format!("{} {}", command.name, command.argument);
            let line = Line::from(format!("{marker} {name:<16} {}", command.summary));
            if index == selected && app.use_color {
                line.style(
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                line
            }
        })
        .collect::<Vec<_>>();
    if lines.is_empty() {
        lines.push(Line::from("No command matches."));
    }
    let height = (lines.len() as u16 + 2).min(composer.y);
    let area = Rect {
        x: composer.x,
        y: composer.y - height,
        width: composer.width.min(MIN_TERMINAL_COLUMNS),
        height,
    };
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).block(titled_block(frame.area(), area, "Commands")),
        area,
    );
}

/// The file list, on top of the conversation and against the composer. A long
/// path keeps its end, where the name is.
fn draw_file_list(frame: &mut Frame<'_>, app: &App, list: &FileList, composer: Rect) {
    let notes = list.notes();
    let rows = (composer.y as usize)
        .saturating_sub(2 + notes.len())
        .clamp(1, MAX_FILE_LIST_ROWS);
    let first = (list.selected + 1).saturating_sub(rows);
    let width = composer.width.saturating_sub(4) as usize;
    let mut lines = (first..first + rows)
        .map_while(|row| Some((row, list.file(row)?)))
        .map(|(row, path)| {
            let marker = if row == list.selected { ">" } else { " " };
            let line = Line::from(format!("{marker} {}", tail_to_width(path, width)));
            if row == list.selected && app.use_color {
                line.style(
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                line
            }
        })
        .collect::<Vec<_>>();
    lines.extend(notes.into_iter().map(Line::from));
    let height = (lines.len() as u16 + 2).min(composer.y);
    let area = Rect {
        y: composer.y - height,
        height,
        ..composer
    };
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).block(titled_block(frame.area(), area, "Files")),
        area,
    );
}

/// The provider and the model of the latest turn. Before the first one, those
/// the settings name.
fn status_provider_and_model(app: &App) -> (String, String) {
    if !app.provider.is_empty() {
        return (app.provider.clone(), app.model.clone());
    }
    let set = |name| env::var(name).ok().filter(|value| !value.trim().is_empty());
    let saved = app
        .provider_state
        .saved_settings()
        .filter(|_| !app.provider_state.environment_decides);
    let provider = saved
        .map(|settings| settings.provider.clone())
        .or_else(|| set("LEG_PROVIDER"))
        .unwrap_or_else(|| "known after the first turn".to_string());
    let model = app
        .configured_model()
        .0
        .unwrap_or_else(|| "not set".to_string());
    (provider, model)
}

fn model_values(app: &App) -> Vec<String> {
    let (model, source) = app.configured_model();
    let mut values = vec![
        format!("Model: {}", model.as_deref().unwrap_or("not set")),
        format!("From: {}", source.label()),
    ];
    if app.model_after_turn.is_some() {
        values.push("It starts with the next turn.".to_string());
    }
    values.extend([
        String::new(),
        "/model <name> sets the model of this conversation.".to_string(),
        "/model default removes that choice.".to_string(),
    ]);
    values
}

fn status_values(app: &App) -> Vec<String> {
    let (provider, model) = status_provider_and_model(app);
    let folder = app
        .workspace
        .as_deref()
        .map_or_else(|| "not set".to_string(), |path| path.display().to_string());
    let mut values = vec![
        format!("Provider: {provider}"),
        format!("Model: {model}"),
        format!("Session: {}", app.current_record_id().unwrap_or("not set")),
        format!("Folder: {folder}"),
    ];
    match app.additional_directories.len() {
        0 => values.push("Added folders: none".to_string()),
        count => values.push(format!("Added folders: {count}")),
    }
    values.extend(
        app.additional_directories
            .iter()
            .map(|path| format!("  {}", path.display())),
    );
    values
}

fn draw_info(frame: &mut Frame<'_>, app: &App, info: InfoDialog) {
    let area = dialog_rect(80, 70, frame.area());
    let width = area.width.saturating_sub(2) as usize;
    let (title, values) = match info {
        InfoDialog::Status => ("Status", status_values(app)),
        InfoDialog::Model => ("Model", model_values(app)),
    };
    let rows = values
        .iter()
        .flat_map(|value| wrap_phrases(&sanitize::terminal_safe_text(value), width))
        .collect();
    // Two borders, a blank row and the hint.
    let mut rows = elide_rows(rows, area.height.saturating_sub(4) as usize, width);
    rows.extend([String::new(), "Esc close".to_string()]);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(rows.into_iter().map(Line::from).collect::<Vec<_>>()).block(titled_block(
            frame.area(),
            area,
            title,
        )),
        area,
    );
}

fn draw_command_palette(frame: &mut Frame<'_>, app: &App) {
    let Some(palette) = app.palette.as_ref() else {
        return;
    };
    let area = dialog_rect(98, 96, frame.area());
    let narrow = is_narrow(frame.area().width);
    let entries = app.filtered_palette_entries();
    let reserved_rows = if narrow {
        3 + NARROW_PALETTE_NOTICE_ROWS as u16
    } else {
        5
    };
    let page_rows = area.height.saturating_sub(reserved_rows).max(1) as usize;
    let start = palette
        .selected
        .saturating_sub(page_rows.saturating_sub(1))
        .min(entries.len().saturating_sub(page_rows));
    let end = (start + page_rows).min(entries.len());
    let width = area.width.saturating_sub(if narrow { 2 } else { 4 }) as usize;
    let query = format!("{}▏", sanitize::terminal_safe_text(&palette.query));
    let filter = if narrow {
        narrow_query_row("Filter: ", &query, width)
    } else {
        format!("Filter: {query}")
    };
    let filter_width = UnicodeWidthStr::width(filter.as_str()) as u16;
    let mut lines = vec![Line::from(filter)];
    if entries.is_empty() {
        lines.push(Line::from(
            "No actions match. Type more or press Ctrl-U to clear.",
        ));
    } else {
        for (index, entry) in entries.iter().enumerate().take(end).skip(start) {
            let marker = if index == palette.selected {
                ">"
            } else if entry.disabled_reason.is_some() {
                "×"
            } else {
                " "
            };
            let disabled = if entry.disabled_reason.is_some() {
                " · disabled"
            } else {
                ""
            };
            let line = if narrow {
                let label_width = width.saturating_sub(6 + UnicodeWidthStr::width(entry.shortcut));
                let label = sanitize::terminal_safe_text(&entry.label);
                Line::from(format!(
                    "{marker} {}  [{}]",
                    truncate_to_width(&label, label_width),
                    entry.shortcut
                ))
            } else {
                Line::from(truncate_to_width(
                    &sanitize::terminal_safe_text(&format!(
                        "{marker} {}  [{}]{disabled}",
                        entry.label, entry.shortcut
                    )),
                    width,
                ))
            };
            if index == palette.selected && app.use_color {
                lines.push(
                    line.style(
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                );
            } else if entry.disabled_reason.is_some() && app.use_color {
                lines.push(line.style(Style::default().fg(Color::DarkGray)));
            } else {
                lines.push(line);
            }
        }
    }
    let selected_reason = entries
        .get(palette.selected)
        .and_then(|entry| entry.disabled_reason.as_deref());
    let notice = palette.notice.as_deref().or(selected_reason);
    let notice = sanitize::terminal_safe_text(
        notice.unwrap_or("Enter invokes enabled · ↑/↓ select · Ctrl-U clear · Esc close"),
    );
    if narrow {
        let rows = elide_rows(
            wrap_phrases(&notice, width),
            NARROW_PALETTE_NOTICE_ROWS,
            width,
        );
        lines.extend(rows.into_iter().map(Line::from));
    } else {
        lines.push(Line::from(truncate_to_width(&notice, width)));
    }
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .block(titled_block(
                frame.area(),
                area,
                "Command palette · F2/Ctrl-P",
            ))
            .wrap(Wrap { trim: false }),
        area,
    );
    // The row ends in the one-column `▏`, which is where the cursor belongs.
    let cursor_x = area
        .x
        .saturating_add(filter_width)
        .min(area.right().saturating_sub(2));
    frame.set_cursor_position((cursor_x, area.y.saturating_add(1)));
}

fn draw_stop_chooser(frame: &mut Frame<'_>, app: &App) {
    let area = dialog_rect(78, 70, frame.area());
    let width = area.width.saturating_sub(4) as usize;
    let mut lines = wrapped_line_rows(&Line::from("Choose a background session to stop"), width);
    lines.extend(wrapped_line_rows(
        &Line::from("The selected run is rechecked before Stop is sent."),
        width,
    ));
    lines.push(Line::from(""));
    // Two borders, the intro, a blank row and the hint.
    let hint = "↑/↓ select · Enter stop only this run · Esc cancel";
    let available = (area.height as usize)
        .saturating_sub(2 + lines.len() + 1 + wrap_phrases(hint, width).len());
    let shown = chooser_window(available, app.stop_picker_index, app.stop_targets.len());
    for (index, target) in app
        .stop_targets
        .iter()
        .enumerate()
        .take(shown.end)
        .skip(shown.start)
    {
        let state = app
            .views
            .get(&target.state_key)
            .map(|view| {
                if view.turn_status.is_active() {
                    view.turn_status.display()
                } else {
                    "No longer active".to_string()
                }
            })
            .unwrap_or_else(|| "No longer available".to_string());
        let marker = if index == app.stop_picker_index {
            ">"
        } else {
            " "
        };
        lines.push(Line::from(truncate_to_width(
            &format!(
                "{marker} {} · {} · {}",
                target.title, state, target.record_id
            ),
            area.width.saturating_sub(4) as usize,
        )));
    }
    lines.push(Line::from(""));
    lines.extend(wrapped_line_rows(&Line::from(hint), width));
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .block(titled_block(frame.area(), area, "Stop background run"))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_inspector(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    let Some(turn) = app.transcript.get(app.inspector_turn) else {
        frame.render_widget(
            Paragraph::new("No turn selected").block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Tool inspector"),
            ),
            area,
        );
        return;
    };
    let fields = turn.detail_fields();
    if fields.is_empty() {
        frame.render_widget(
            Paragraph::new("No inspectable details").block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Tool inspector"),
            ),
            area,
        );
        return;
    }
    app.inspector_field = app.inspector_field.min(fields.len().saturating_sub(1));
    let (label, value) = &fields[app.inspector_field];
    let width = area.width.saturating_sub(2).max(1) as usize;
    let start = char_boundary_at_or_before(value, app.inspector_scroll.min(value.len()));
    app.inspector_scroll = start;
    let end = char_boundary_at_or_before(value, (start + 3_000).min(value.len()));
    let narrow = is_narrow(frame.area().width);
    let safe_label = sanitize::terminal_safe_text(label);
    let label_rows = if narrow {
        elide_rows(
            wrap_phrases(&safe_label, width),
            MAX_NARROW_LABEL_ROWS,
            width,
        )
    } else {
        vec![safe_label]
    };
    let visible_rows = (area.height as usize).saturating_sub(4 + label_rows.len());
    let page_rows = visible_rows.saturating_sub(2).max(1);
    let page_end = byte_offset_after_wrapped_rows(value, start, width, page_rows).min(end);
    app.inspector_scroll_step =
        inspector_page_step(app.inspector_scroll_step, start, page_end, value.len());
    let before = if start > 0 {
        format!("[… {} bytes above …]\n", start)
    } else {
        String::new()
    };
    let after = if page_end < value.len() {
        let hint = if narrow {
            "Shift-PageDown"
        } else {
            "Shift-PageDown to continue"
        };
        format!("\n[… {} bytes below; {hint} …]", value.len() - page_end)
    } else {
        String::new()
    };
    let display = format!("{before}{}{after}", &value[start..page_end]);
    let mut lines = vec![Line::from(format!(
        "Turn {} · field {} of {}",
        app.inspector_turn + 1,
        app.inspector_field + 1,
        fields.len()
    ))];
    lines.extend(label_rows.into_iter().map(Line::from));
    lines.push(Line::from(""));
    lines.extend(wrap_inspector_value(
        &display,
        width,
        transcript::is_tool_diff_label(label),
        app.use_color,
    ));
    frame.render_widget(
        Paragraph::new(lines)
            .block(titled_block(
                frame.area(),
                area,
                "Inspector · Up/Down field · F5 copy",
            ))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn wrap_inspector_value(
    value: &str,
    width: usize,
    is_edit_diff: bool,
    use_color: bool,
) -> Vec<Line<'static>> {
    let safe = sanitize::terminal_safe_text(value);
    let mut diff_started = false;
    let mut rows = Vec::new();
    for logical_line in safe.split('\n') {
        if is_edit_diff && logical_line.starts_with("--- ") {
            diff_started = true;
        }
        let style = if is_edit_diff && diff_started {
            edit_diff_line_style(logical_line, use_color)
        } else {
            Style::default()
        };
        for mut row in wrap_transcript(logical_line, width) {
            row.style = style;
            rows.push(row);
        }
    }
    rows
}

fn edit_diff_line_style(line: &str, use_color: bool) -> Style {
    let (color, modifier) = if line.starts_with("... [diff truncated:") {
        (Color::Yellow, Modifier::BOLD | Modifier::UNDERLINED)
    } else if line.starts_with("--- ") || line.starts_with("+++ ") || line.starts_with("@@") {
        (Color::Cyan, Modifier::BOLD)
    } else if line.starts_with('+') {
        (Color::Green, Modifier::BOLD)
    } else if line.starts_with('-') {
        (Color::Red, Modifier::UNDERLINED)
    } else if line.starts_with(' ') {
        (Color::Blue, Modifier::DIM)
    } else {
        (Color::Reset, Modifier::empty())
    };
    let style = if use_color {
        Style::default().fg(color)
    } else {
        Style::default()
    };
    style.add_modifier(modifier)
}

/// Whether the session is an empty draft: a draft id, an idle run, no pending
/// turn, and no text and no image in any interface. A session that is not an
/// empty draft has something to choose, so the session list opens for it.
fn is_empty_draft(session: &CatalogSession) -> bool {
    session.id.starts_with("draft-")
        && session.run_state == CatalogRunState::Idle
        && !session.pending_new_turn
        && !session.drafts.values().any(|text| !text.trim().is_empty())
        && !session
            .draft_blocks
            .values()
            .any(|blocks| !blocks.is_empty())
}

fn session_state_label(session: &CatalogSession) -> &'static str {
    match session.run_state {
        CatalogRunState::Active => "Busy",
        CatalogRunState::Unknown => "Ownership unknown",
        CatalogRunState::Idle if session.recovered => "Recovered",
        CatalogRunState::Idle if session.read_only => "Read-only",
        CatalogRunState::Idle if session.cwd.as_deref().is_some_and(|path| !path.is_dir()) => {
            "Workspace missing"
        }
        CatalogRunState::Idle if session.cwd.is_none() => "Workspace required",
        CatalogRunState::Idle => "Ready",
    }
}

/// Returns the status for a reopened session and whether it is a blocked reason.
fn session_action_status(session: &CatalogSession) -> (String, bool) {
    let status = match session.run_state {
        CatalogRunState::Active => {
            "Busy: another interface owns this session. Browse history or wait before sending."
                .to_string()
        }
        CatalogRunState::Unknown => {
            "Ownership could not be verified; this session is read-only until it can be checked."
                .to_string()
        }
        CatalogRunState::Idle if session.cwd.as_deref().is_none_or(|path| !path.is_dir()) => {
            "Workspace is missing. Press W to choose an existing replacement.".to_string()
        }
        CatalogRunState::Idle if session.recovered => {
            "Recovered history. Choose a workspace with W before continuing.".to_string()
        }
        CatalogRunState::Idle if session.read_only => session
            .warnings
            .first()
            .cloned()
            .unwrap_or_else(|| "This session is read-only.".to_string()),
        CatalogRunState::Idle => {
            let status = match session
                .additional_directories
                .iter()
                .find(|directory| !directory.is_dir())
            {
                Some(missing) => format!(
                    "Added directory {} is missing; restore it or /add-dir a replacement. The primary workspace is unchanged.",
                    missing.display()
                ),
                None => "Session reopened. History browsing did not start an exchange.".to_string(),
            };
            return (status, false);
        }
    };
    (status, true)
}

fn relative_time(timestamp_ms: u64) -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let seconds = now_ms.saturating_sub(timestamp_ms) / 1_000;
    if seconds < 60 {
        "just now".to_string()
    } else if seconds < 3_600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3_600)
    } else {
        format!("{}d ago", seconds / 86_400)
    }
}

fn find_case_insensitive(text: &str, query: &str) -> Option<usize> {
    let needle = query.to_lowercase();
    if needle.is_empty() {
        return None;
    }
    let mut lowered = String::with_capacity(text.len());
    let mut source_offsets = Vec::with_capacity(text.len());
    for (source_offset, character) in text.char_indices() {
        let lowered_character = character.to_lowercase().collect::<String>();
        source_offsets.extend(std::iter::repeat_n(source_offset, lowered_character.len()));
        lowered.push_str(&lowered_character);
    }
    lowered
        .find(&needle)
        .and_then(|offset| source_offsets.get(offset).copied())
}

fn search_excerpt(text: &str, query: &str) -> String {
    let query = query.to_lowercase().chars().collect::<Vec<_>>();
    let characters = text.chars().collect::<Vec<_>>();
    let lowered = text.to_lowercase().chars().collect::<Vec<_>>();
    let position = lowered
        .windows(query.len().max(1))
        .position(|window| window == query.as_slice())
        .unwrap_or(0);
    let start = position.saturating_sub(45);
    let end = (position + query.len() + 85).min(characters.len());
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < characters.len() { "…" } else { "" };
    format!(
        "{prefix}{}{suffix}",
        characters[start..end].iter().collect::<String>()
    )
}

fn osc52_sequence(text: &str) -> String {
    format!("\u{1b}]52;c;{}\u{7}", base64(text.as_bytes()))
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = *chunk.get(1).unwrap_or(&0);
        let c = *chunk.get(2).unwrap_or(&0);
        encoded.push(TABLE[(a >> 2) as usize] as char);
        encoded.push(TABLE[(((a & 0x03) << 4) | (b >> 4)) as usize] as char);
        encoded.push(if chunk.len() > 1 {
            TABLE[(((b & 0x0f) << 2) | (c >> 6)) as usize] as char
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            TABLE[(c & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    encoded
}

fn write_export_file(path: &Path, content: &[u8], replace: bool) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !parent.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("parent directory {} does not exist", parent.display()),
        ));
    }
    if path.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            "target is a directory",
        ));
    }
    if path.exists() && !replace {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "confirmation required before overwrite",
        ));
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let sequence = EXPORT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(".{name}.leg-tui-{}-{sequence}.tmp", process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let write_result = file.write_all(content).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    let result = if replace {
        fs::rename(&temporary, path)
    } else {
        fs::hard_link(&temporary, path).and_then(|()| fs::remove_file(&temporary))
    };
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn char_boundary_at_or_before(text: &str, mut offset: usize) -> usize {
    offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn inspector_page_step(
    previous_step: usize,
    start: usize,
    page_end: usize,
    value_len: usize,
) -> usize {
    let current_step = page_end.saturating_sub(start).max(1);
    if page_end >= value_len {
        previous_step.max(current_step)
    } else {
        current_step
    }
}

fn next_inspector_scroll(current: usize, step: usize, value_len: usize) -> usize {
    let next = current.saturating_add(step);
    if next >= value_len { current } else { next }
}

fn truncate_to_width(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= width {
        return text.to_string();
    }
    if width == 1 {
        return "…".to_string();
    }

    let content_width = width - 1;
    let mut result = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if used + grapheme_width > content_width {
            break;
        }
        result.push_str(grapheme);
        used += grapheme_width;
    }
    result.push('…');
    result
}

fn is_narrow(columns: u16) -> bool {
    columns < WIDE_LAYOUT_MIN_COLUMNS
}

/// The size the screen needs at this width: 48 columns by 24 rows below 80
/// columns, and 80 columns by 22 rows from 80 columns.
fn required_terminal_size(columns: u16) -> (u16, u16) {
    if columns >= WIDE_LAYOUT_MIN_COLUMNS {
        (WIDE_LAYOUT_MIN_COLUMNS, MIN_WIDE_TERMINAL_ROWS)
    } else {
        (MIN_TERMINAL_COLUMNS, MIN_TERMINAL_ROWS)
    }
}

/// The rows of a line, wrapped to the width, with the style of the line.
fn wrapped_line_rows(line: &Line<'_>, width: usize) -> Vec<Line<'static>> {
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    let style = line.style;
    wrap_phrases(&text, width)
        .into_iter()
        .map(|row| Line::from(row).style(style))
        .collect()
}

/// The box of a dialog that follows its lines: the height of the lines and
/// the two borders, centred in the frame. The narrow layout keeps the whole
/// frame, where the lines always fit.
fn dialog_box(frame_area: Rect, area: Rect, rows: usize) -> Rect {
    if is_narrow(frame_area.width) {
        return area;
    }
    let height = (rows as u16).saturating_add(2).min(frame_area.height);
    Rect {
        x: area.x,
        y: frame_area.y + frame_area.height.saturating_sub(height) / 2,
        width: area.width,
        height,
    }
}

/// The columns inside the composer's border.
fn composer_width(columns: u16) -> usize {
    columns.saturating_sub(2).max(1) as usize
}

/// Wraps `text` for a narrow frame. Rows break between ` · ` phrases, then
/// between words, and inside a word only when the word is wider than a row.
fn wrap_phrases(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for logical_line in text.split('\n') {
        let mut row = String::new();
        for phrase in logical_line.split(" · ") {
            if push_if_fits(&mut row, " · ", phrase, width) {
                continue;
            }
            if !row.is_empty() {
                rows.push(std::mem::take(&mut row));
            }
            for word in phrase.split(' ') {
                if push_if_fits(&mut row, " ", word, width) {
                    continue;
                }
                if !row.is_empty() {
                    rows.push(std::mem::take(&mut row));
                }
                let mut pieces = wrap_transcript(word, width);
                row = pieces
                    .pop()
                    .map(|piece| piece.to_string())
                    .unwrap_or_default();
                rows.extend(pieces.into_iter().map(|piece| piece.to_string()));
            }
        }
        rows.push(row);
    }
    rows
}

fn push_if_fits(row: &mut String, separator: &str, text: &str, width: usize) -> bool {
    let separator = if row.is_empty() { "" } else { separator };
    let used = UnicodeWidthStr::width(row.as_str())
        + UnicodeWidthStr::width(separator)
        + UnicodeWidthStr::width(text);
    if used > width {
        return false;
    }
    row.push_str(separator);
    row.push_str(text);
    true
}

/// The end of `text` that fits `width`, after a `…` if the start was cut. Input
/// is elided this way so the characters being typed stay visible.
fn tail_to_width(text: &str, width: usize) -> String {
    if UnicodeWidthStr::width(text) <= width {
        return text.to_string();
    }
    let mut used = 1;
    let mut start = text.len();
    for (offset, grapheme) in UnicodeSegmentation::grapheme_indices(text, true).rev() {
        used += UnicodeWidthStr::width(grapheme);
        if used > width {
            break;
        }
        start = offset;
    }
    format!("…{}", &text[start..])
}

/// A query on one row, so a long one cannot push results or hints off a frame.
fn narrow_query_row(label: &str, query: &str, width: usize) -> String {
    let room = width.saturating_sub(UnicodeWidthStr::width(label));
    format!("{label}{}", tail_to_width(query, room))
}

/// A path on at most `MAX_NARROW_PATH_ROWS` rows. A row of wide characters can
/// leave one column unused, so each row counts for one column less.
fn narrow_path_rows(path: &str, width: usize) -> Vec<Line<'static>> {
    let room = width.saturating_sub(1) * MAX_NARROW_PATH_ROWS;
    wrap_transcript(&tail_to_width(path, room), width)
}

/// Keeps at most `limit` rows and marks the last one with `…` if any were cut.
fn elide_rows(mut rows: Vec<String>, limit: usize, width: usize) -> Vec<String> {
    if rows.len() > limit {
        rows.truncate(limit);
        if let Some(last) = rows.last_mut() {
            last.push('…');
            *last = truncate_to_width(last, width);
        }
    }
    rows
}

/// A bordered block. A narrow frame elides a title that does not fit, because
/// ratatui would cut it without a mark.
fn titled_block(frame_area: Rect, area: Rect, title: &str) -> Block<'static> {
    let title = if is_narrow(frame_area.width) {
        truncate_to_width(title, area.width.saturating_sub(2) as usize)
    } else {
        title.to_string()
    };
    Block::default().borders(Borders::ALL).title(title)
}

/// The area of a dialog: a centered share of a wide frame, all of a narrow one.
fn dialog_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    if is_narrow(area.width) {
        area
    } else {
        centered_rect(percent_x, percent_y, area)
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

#[cfg(test)]
mod responsiveness_tests {
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use leg_ui_client::{StreamEvent, TurnOutcome};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;

    use super::{
        App, ConversationState, MAX_TURN_MESSAGES_PER_CYCLE, MIN_RENDER_INTERVAL, RedrawScheduler,
        Screen, SessionCatalog, SessionCatalogConfig, TranscriptTurn, TurnMessage, TurnStatus,
        draw_terminal,
    };

    fn test_app(name: &str) -> (App, PathBuf) {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_nanos();
        let state_dir =
            std::env::temp_dir().join(format!("leg-tui-{name}-{}-{unique}", std::process::id()));
        let catalog = SessionCatalog::open(SessionCatalogConfig {
            state_dir: Some(state_dir.clone()),
            ..SessionCatalogConfig::default()
        })
        .expect("temporary test catalog opens");
        let mut app = App::new(catalog);
        app.screen = Screen::Conversation;
        app.use_color = false;
        app.set_terminal_size(80, 24);
        (app, state_dir)
    }

    fn text_delta(seq: u64, block_index: u64, text: String) -> StreamEvent {
        StreamEvent::TextDelta {
            seq,
            round_index: 0,
            block_index,
            text,
        }
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn seeded_history_is_cached_and_stays_quiescent_for_thirty_seconds() {
        let (mut app, state_dir) = test_app("idle-cache");
        let base_reply = "r".repeat(4 * 1024);
        let mut turns = (0..1_000)
            .map(|index| {
                let mut turn = TranscriptTurn::new(&format!("prompt {index}"));
                assert!(turn.observe(&text_delta(0, 0, base_reply.clone())));
                turn
            })
            .collect::<Vec<_>>();
        let long_answer = (0..10_000)
            .map(|line| format!("answer line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(long_answer.lines().count(), 10_000);
        turns[998].observe(&text_delta(1, 1, long_answer));
        let tool_output = "t".repeat(1024 * 1024);
        assert_eq!(tool_output.len(), 1024 * 1024);
        turns[999].observe(&StreamEvent::ToolCall {
            seq: 0,
            round_index: 0,
            tool_use_id: "large-result".to_string(),
            tool_name: "bash".to_string(),
            input: json!({"command": "fixture"}),
        });
        turns[999].observe(&StreamEvent::ToolResult {
            seq: 1,
            round_index: 0,
            tool_use_id: "large-result".to_string(),
            tool_name: "bash".to_string(),
            status: "completed".to_string(),
            output: json!({"stdout": tool_output, "exit_code": 0}),
        });
        app.transcript = turns;

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal opens");
        let mut scheduler = RedrawScheduler::default();
        scheduler.request();
        assert!(scheduler.is_due(Duration::ZERO));
        draw_terminal(&mut terminal, &mut app).expect("initial headless draw succeeds");
        scheduler.mark_drawn(Duration::ZERO);
        assert_eq!(app.render_counters.draws, 1);
        assert_eq!(app.render_counters.transcript_turn_rebuilds, 1_000);
        assert!(app.view.transcript_rows_cache.turns[998].rows.len() >= 10_000);

        let build_counts = app
            .view
            .transcript_rows_cache
            .turns
            .iter()
            .map(|cached| cached.build_count)
            .collect::<Vec<_>>();
        let width = app.view.transcript_rows_cache.turns[0].width;
        for milliseconds in 1..=30_000 {
            let now = Duration::from_millis(milliseconds);
            scheduler.update_clock(now, false);
            assert!(!scheduler.is_due(now));
        }
        assert_eq!(scheduler.draws, 1);
        assert_eq!(app.render_counters.draws, 1);
        let unchanged_refresh = {
            let view = &mut app.view;
            let transcript = &view.transcript;
            view.transcript_rows_cache.refresh(transcript, width, false)
        };
        assert_eq!(unchanged_refresh, (0, 0));

        app.transcript[500].observe(&text_delta(2, 1, "changed row".to_string()));
        let changed_rebuilt_turns = {
            let view = &mut app.view;
            let transcript = &view.transcript;
            view.transcript_rows_cache
                .refresh(transcript, width, false)
                .0
        };
        assert_eq!(changed_rebuilt_turns, 1);
        for (index, cached) in app.view.transcript_rows_cache.turns.iter().enumerate() {
            assert_eq!(
                cached.build_count,
                build_counts[index] + u64::from(index == 500),
                "unexpected rebuild for turn {index}"
            );
        }
        drop(terminal);
        drop(app);
        std::fs::remove_dir_all(state_dir).expect("temporary test catalog is removed");
    }

    #[test]
    fn dual_stream_is_bounded_and_final_outcome_appears_on_first_due_draw() {
        let (mut app, state_dir) = test_app("stream-cache");
        app.view.state_key = "session-one".to_string();
        app.view.turn_status = TurnStatus::Running;
        let history_turns = (0..32)
            .map(|index| {
                let mut turn = TranscriptTurn::new(&format!("history {index}"));
                assert!(turn.observe(&text_delta(0, 0, "history reply".to_string())));
                turn
            })
            .collect::<Vec<_>>();
        let history_turn_count = history_turns.len();
        app.view.transcript = history_turns;
        app.view
            .transcript
            .push(TranscriptTurn::new("first stream"));
        let mut second_view = ConversationState::empty();
        second_view.state_key = "session-two".to_string();
        second_view.turn_status = TurnStatus::Running;
        second_view
            .transcript
            .push(TranscriptTurn::new("second stream"));
        app.views.insert("session-two".to_string(), second_view);

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal opens");
        draw_terminal(&mut terminal, &mut app).expect("initial headless draw succeeds");
        let mut scheduler = RedrawScheduler::default();
        scheduler.mark_drawn(Duration::ZERO);
        let history_build_counts = app.view.transcript_rows_cache.turns[..history_turn_count]
            .iter()
            .map(|cached| cached.build_count)
            .collect::<Vec<_>>();

        let total_chunks = 12_000_u64;
        let mut next_chunk = 1_u64;
        let mut emitted = 0;
        let mut received = 0;
        let mut completion_received_at = None;
        let mut first_completion_draw = None;
        for milliseconds in 1..=30_034 {
            let now = Duration::from_millis(milliseconds);
            let mut received_turn_messages = 0;
            while next_chunk <= total_chunks && Duration::from_micros(next_chunk * 2_500) <= now {
                let owner = if next_chunk % 2 == 0 {
                    "session-two"
                } else {
                    "session-one"
                };
                app.turn_tx
                    .send(TurnMessage::Event {
                        owner: owner.to_string(),
                        event: text_delta(next_chunk, 0, "x".repeat(32)),
                    })
                    .expect("stream receiver remains connected");
                emitted += 1;
                next_chunk += 1;
            }
            if milliseconds % 30 == 0 {
                if milliseconds == 30_000 {
                    app.turn_tx
                        .send(TurnMessage::Finished {
                            owner: "session-one".to_string(),
                            result: Ok(TurnOutcome::Succeeded {
                                response: json!({"body": "final response"}),
                                capped: false,
                            }),
                        })
                        .expect("stream receiver remains connected");
                    emitted += 1;
                }
                app.begin_turn_message_cycle();
                let batch = app.receive_turn_messages(MAX_TURN_MESSAGES_PER_CYCLE);
                assert!(batch <= MAX_TURN_MESSAGES_PER_CYCLE);
                received_turn_messages = batch;
                received += batch;
                if batch > 0 {
                    scheduler.request();
                }
                if milliseconds == 30_000 {
                    completion_received_at = Some(now);
                }
            }
            scheduler.update_clock(now, app.turn_status.is_active());
            if scheduler.is_due_after_batch(now, received_turn_messages) {
                assert!(
                    now.saturating_sub(scheduler.last_draw.expect("initial frame was drawn"))
                        >= MIN_RENDER_INTERVAL
                );
                draw_terminal(&mut terminal, &mut app)
                    .expect("headless stream frame draws successfully");
                if completion_received_at.is_some() && first_completion_draw.is_none() {
                    assert!(buffer_text(&terminal).contains("status: Succeeded"));
                    first_completion_draw = Some(now);
                }
                scheduler.mark_drawn(now);
            }
        }

        assert_eq!(emitted, total_chunks as usize + 1);
        assert_eq!(received, emitted);
        assert_eq!(app.render_counters.turn_messages, emitted as u64);
        assert_eq!(app.transcript.last().unwrap().render_revision(), 6_001);
        assert_eq!(
            app.views["session-two"].transcript[0].render_revision(),
            6_000
        );
        assert_eq!(app.render_counters.draws, scheduler.draws);
        assert!(app.render_counters.draws <= 900);
        for (index, cached) in app.view.transcript_rows_cache.turns[..history_turn_count]
            .iter()
            .enumerate()
        {
            assert_eq!(
                cached.build_count, history_build_counts[index],
                "unchanged offscreen turn {index} was rebuilt"
            );
        }
        let completion_received_at = completion_received_at.expect("completion was received");
        let first_completion_draw = first_completion_draw.expect("completion was drawn");
        assert!(first_completion_draw >= completion_received_at);
        assert!(first_completion_draw - completion_received_at <= Duration::from_millis(34));
        drop(terminal);
        drop(app);
        std::fs::remove_dir_all(state_dir).expect("temporary test catalog is removed");
    }

    #[test]
    fn each_message_receive_cycle_has_a_hard_bound_without_dropping_events() {
        let (mut app, state_dir) = test_app("message-bound");
        app.view.state_key = "session-one".to_string();
        app.view
            .transcript
            .push(TranscriptTurn::new("bounded stream"));
        for seq in 0..(MAX_TURN_MESSAGES_PER_CYCLE as u64 + 1) {
            app.turn_tx
                .send(TurnMessage::Event {
                    owner: "session-one".to_string(),
                    event: text_delta(seq, 0, "chunk".to_string()),
                })
                .expect("stream receiver remains connected");
        }
        app.begin_turn_message_cycle();
        assert_eq!(
            app.receive_turn_messages(MAX_TURN_MESSAGES_PER_CYCLE),
            MAX_TURN_MESSAGES_PER_CYCLE
        );
        assert_eq!(app.receive_turn_messages(MAX_TURN_MESSAGES_PER_CYCLE), 0);
        app.begin_turn_message_cycle();
        assert_eq!(app.receive_turn_messages(MAX_TURN_MESSAGES_PER_CYCLE), 1);
        assert_eq!(
            app.transcript[0].render_revision(),
            MAX_TURN_MESSAGES_PER_CYCLE as u64 + 1
        );
        assert_eq!(
            app.render_counters.turn_messages,
            MAX_TURN_MESSAGES_PER_CYCLE as u64 + 1
        );
        drop(app);
        std::fs::remove_dir_all(state_dir).expect("temporary test catalog is removed");
    }

    #[test]
    fn queued_outcome_is_rendered_after_a_full_message_batch() {
        let (mut app, state_dir) = test_app("outcome-message-bound");
        app.view.turn_status = TurnStatus::Running;
        app.transcript.push(TranscriptTurn::new("bounded stream"));
        for seq in 0..MAX_TURN_MESSAGES_PER_CYCLE as u64 {
            app.turn_tx
                .send(TurnMessage::Event {
                    owner: app.state_key.clone(),
                    event: text_delta(seq, 0, "chunk".to_string()),
                })
                .expect("stream receiver remains connected");
        }
        app.turn_tx
            .send(TurnMessage::Finished {
                owner: app.state_key.clone(),
                result: Ok(TurnOutcome::Succeeded {
                    response: json!({"body": "final response"}),
                    capped: false,
                }),
            })
            .expect("stream receiver remains connected");

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal opens");
        let mut scheduler = RedrawScheduler::default();
        draw_terminal(&mut terminal, &mut app).expect("initial headless draw succeeds");
        scheduler.mark_drawn(Duration::ZERO);

        let now = Duration::from_millis(34);
        app.begin_turn_message_cycle();
        let first_batch = app.receive_turn_messages(MAX_TURN_MESSAGES_PER_CYCLE / 2);
        assert_eq!(first_batch, MAX_TURN_MESSAGES_PER_CYCLE / 2);
        let second_batch = app.receive_turn_messages(MAX_TURN_MESSAGES_PER_CYCLE);
        assert_eq!(second_batch, MAX_TURN_MESSAGES_PER_CYCLE / 2);
        assert_eq!(app.turn_messages_this_cycle, MAX_TURN_MESSAGES_PER_CYCLE);
        scheduler.request();
        assert!(scheduler.is_due(now));
        assert!(!scheduler.is_due_after_batch(now, app.turn_messages_this_cycle));
        assert!(!buffer_text(&terminal).contains("status: Succeeded"));

        app.begin_turn_message_cycle();
        let completion_batch = app.receive_turn_messages(MAX_TURN_MESSAGES_PER_CYCLE);
        assert_eq!(completion_batch, 1);
        scheduler.request();
        assert!(scheduler.is_due_after_batch(now, app.turn_messages_this_cycle));
        draw_terminal(&mut terminal, &mut app)
            .expect("completed state draws on the headless backend");
        scheduler.mark_drawn(now);

        assert!(buffer_text(&terminal).contains("status: Succeeded"));
        assert_eq!(
            app.render_counters.turn_messages,
            MAX_TURN_MESSAGES_PER_CYCLE as u64 + 1
        );
        drop(terminal);
        drop(app);
        std::fs::remove_dir_all(state_dir).expect("temporary test catalog is removed");
    }

    #[test]
    fn repeated_full_message_batches_do_not_starve_due_draws() {
        let mut scheduler = RedrawScheduler::default();
        scheduler.mark_drawn(Duration::ZERO);
        scheduler.request();

        let first_due_frame = Duration::from_millis(34);
        assert!(!scheduler.is_due_after_batch(first_due_frame, MAX_TURN_MESSAGES_PER_CYCLE));
        assert!(scheduler.is_due_after_batch(first_due_frame, MAX_TURN_MESSAGES_PER_CYCLE));
        scheduler.mark_drawn(first_due_frame);

        scheduler.request();
        let second_due_frame = first_due_frame + MIN_RENDER_INTERVAL;
        assert!(!scheduler.is_due_after_batch(second_due_frame, MAX_TURN_MESSAGES_PER_CYCLE));
        assert!(scheduler.is_due_after_batch(second_due_frame, MAX_TURN_MESSAGES_PER_CYCLE));
    }

    fn insert_background_view(app: &mut App, turn_status: TurnStatus) {
        let mut view = ConversationState::empty();
        view.state_key = "session-two".to_string();
        view.turn_status = turn_status;
        view.transcript
            .push(TranscriptTurn::new("background stream"));
        app.views.insert("session-two".to_string(), view);
    }

    #[test]
    fn blocking_status_outranks_background_until_plain_status_replaces_it() {
        let (mut app, state_dir) = test_app("blocking-footer");
        insert_background_view(&mut app, TurnStatus::Running);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal opens");

        // No known prefix: blocking comes from the producing site, not the wording.
        app.set_blocking_status("Reworded rejection without a known prefix");
        draw_terminal(&mut terminal, &mut app).expect("headless draw succeeds");
        let screen = buffer_text(&terminal);
        assert!(screen.contains("Reworded rejection without a known prefix"));
        assert!(!screen.contains("Background:"));

        app.status = "Busy: plain status assignment".to_string();
        draw_terminal(&mut terminal, &mut app).expect("headless draw succeeds");
        let screen = buffer_text(&terminal);
        assert!(screen.contains("Background:"));
        assert!(!screen.contains("Busy: plain status assignment"));

        drop(terminal);
        drop(app);
        std::fs::remove_dir_all(state_dir).expect("temporary test catalog is removed");
    }

    #[test]
    fn background_stop_chooser_does_not_resend_stop_to_stopping_run() {
        let (mut app, state_dir) = test_app("stopping-chooser");
        // No Stop handle: reaching the handle would report "has no Stop control" instead.
        insert_background_view(&mut app, TurnStatus::Stopping);
        let targets = app.background_stop_targets();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].status, "Stopping");
        let title = targets[0].title.clone();
        app.stop_targets = targets;
        app.stop_picker_index = 0;
        app.stop_chooser_open = true;

        app.stop_selected_background();

        assert!(!app.stop_chooser_open);
        assert_eq!(
            app.status,
            format!("{title} is already stopping; nothing was sent")
        );
        assert_eq!(app.views["session-two"].turn_status, TurnStatus::Stopping);
        assert_eq!(app.background_stop_targets().len(), 1);
        assert!(app.background_activity_text().contains("Stopping"));
        drop(app);
        std::fs::remove_dir_all(state_dir).expect("temporary test catalog is removed");
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use crate::transcript::{TranscriptSourceId, TranscriptTurn};
    use leg_ui_client::StreamEvent;
    use serde_json::json;

    use super::{
        ActionDisabledInputs, App, PaletteAction, SessionCatalog, SessionCatalogConfig,
        TranscriptAnchor, TurnStatus, build_transcript_rows, build_transcript_rows_with_focus,
        find_case_insensitive, find_transcript_anchor_row, response_stop_reason, restored_draft,
        same_tool_anchor, should_use_color, successful_status, transcript_page_down_start,
        transcript_page_up_start, truncate_to_width,
    };
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn metadata_truncation_preserves_graphemes_and_display_width() {
        assert_eq!(truncate_to_width("Alpha", 3), "Al…");
        assert_eq!(truncate_to_width("中👩‍👩‍👧‍👦z", 4), "中…");
        assert_eq!(truncate_to_width("🙂", 2), "🙂");
        assert_eq!(truncate_to_width("anything", 0), "");
        assert!(UnicodeWidthStr::width(truncate_to_width("中👩‍👩‍👧‍👦z", 4).as_str()) <= 4);
    }

    #[test]
    fn color_policy_respects_no_color_and_dumb_term() {
        assert!(should_use_color(None, Some(OsStr::new("xterm-256color"))));
        assert!(!should_use_color(
            Some(OsStr::new("1")),
            Some(OsStr::new("xterm"))
        ));
        assert!(!should_use_color(None, Some(OsStr::new("dumb"))));
        assert!(should_use_color(
            Some(OsStr::new("")),
            Some(OsStr::new("xterm"))
        ));
    }

    #[test]
    fn queued_stream_events_cannot_replace_stopping_with_running() {
        let mut status = TurnStatus::Stopping;
        status.mark_running_unless_stopping();
        assert_eq!(status, TurnStatus::Stopping);
        status = TurnStatus::Starting;
        status.mark_running_unless_stopping();
        assert_eq!(status, TurnStatus::Running);
    }

    #[test]
    fn palette_stop_with_no_active_tui_run_never_exits() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_nanos();
        let state_dir = std::env::temp_dir().join(format!(
            "leg-tui-palette-stop-{}-{unique}",
            std::process::id()
        ));
        let catalog = SessionCatalog::open(SessionCatalogConfig {
            state_dir: Some(state_dir.clone()),
            ..SessionCatalogConfig::default()
        })
        .expect("temporary test catalog opens");
        let mut app = App::new(catalog);

        app.invoke_palette_action(PaletteAction::Stop);

        assert!(!app.quit);
        assert!(!app.stop_chooser_open);
        assert_eq!(app.status, "No active TUI session to stop");
        drop(app);
        std::fs::remove_dir_all(state_dir).expect("temporary test catalog is removed");
    }

    #[test]
    fn stop_is_refused_when_owner_is_unverified_and_no_local_control_exists() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_nanos();
        let state_dir = std::env::temp_dir().join(format!(
            "leg-tui-unverified-stop-{}-{unique}",
            std::process::id()
        ));
        let catalog = SessionCatalog::open(SessionCatalogConfig {
            state_dir: Some(state_dir.clone()),
            ..SessionCatalogConfig::default()
        })
        .expect("temporary test catalog opens");
        let app = App::new(catalog);
        let inputs = ActionDisabledInputs {
            current_busy: false,
            current_owner_unverified: true,
            current_read_only: false,
            workspace_available: true,
            has_any_active_session: false,
            has_unverified_session_owner: true,
            background_stop_targets: Vec::new(),
        };

        assert_eq!(
            app.action_disabled_reason_with_inputs(PaletteAction::Stop, &inputs)
                .as_deref(),
            Some("Session ownership could not be verified.")
        );

        drop(app);
        std::fs::remove_dir_all(state_dir).expect("temporary test catalog is removed");
    }

    #[test]
    fn lifecycle_and_completion_warnings_have_distinct_text_states() {
        assert_eq!(TurnStatus::Idle.label(), "Idle");
        assert_eq!(TurnStatus::Starting.label(), "Starting");
        assert_eq!(TurnStatus::Running.label(), "Running");
        assert_eq!(TurnStatus::Stopping.label(), "Stopping");
        assert_eq!(TurnStatus::Succeeded.label(), "Succeeded");
        assert_eq!(TurnStatus::Failed.label(), "Failed");
        assert_eq!(TurnStatus::Interrupted.label(), "Interrupted");
        assert_eq!(
            TurnStatus::Incomplete { forced: false }.display(),
            "Incomplete"
        );
        assert_eq!(
            TurnStatus::Incomplete { forced: true }.display(),
            "Incomplete (forced cleanup)"
        );
        assert_eq!(TurnStatus::Capped.label(), "Capped");

        assert_eq!(successful_status(false, false), TurnStatus::Succeeded);
        assert_eq!(successful_status(false, true), TurnStatus::Truncated);
        assert_eq!(successful_status(true, false), TurnStatus::Capped);
    }

    #[test]
    fn max_token_truncation_comes_from_the_authoritative_response() {
        let response = json!({
            "exchange": {"exchange": {"outcome": {"stop_reason": "max_tokens"}}}
        });
        assert_eq!(response_stop_reason(&response), Some("max_tokens"));
        assert_eq!(successful_status(false, true), TurnStatus::Truncated);
        assert_eq!(successful_status(true, false), TurnStatus::Capped);
        assert_eq!(successful_status(false, false), TurnStatus::Succeeded);
    }

    #[test]
    fn restoration_keeps_a_newer_editable_draft() {
        assert_eq!(
            restored_draft("", Some("failed prompt".into()), false),
            "failed prompt"
        );
        assert_eq!(
            restored_draft("newer draft", Some("failed prompt".into()), true),
            "newer draft"
        );
    }

    #[test]
    fn transcript_wrap_keeps_long_and_wide_graphemes_navigable() {
        let rows = super::wrap_transcript("ab界cd\n", 4);
        let rows = rows
            .into_iter()
            .map(|row| row.to_string())
            .collect::<Vec<_>>();
        assert_eq!(rows, ["ab界", "cd", ""]);
    }

    #[test]
    fn transcript_markdown_keeps_code_literal_and_malformed_source_readable() {
        let source = "## Heading\n- item with `inline`\n```rust\n  let value = `literal`;\n```\nopen `inline";
        let mut turn = TranscriptTurn::new("user question");
        turn.observe(&StreamEvent::TextDelta {
            seq: 1,
            round_index: 0,
            block_index: 0,
            text: source.to_string(),
        });
        let colored = build_transcript_rows(&[turn.clone()], 80, true)
            .iter()
            .map(|row| row.line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let monochrome = build_transcript_rows(&[turn], 80, false)
            .iter()
            .map(|row| row.line.to_string())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(colored.contains("You: user question"));
        assert!(colored.contains("Assistant"));
        assert!(colored.contains("## Heading"));
        assert!(colored.contains("• item with inline"));
        assert!(colored.contains("Code block (rust):\n  let value = `literal`;"));
        assert!(colored.contains("open `inline"));
        assert!(monochrome.contains("`inline`"));
        assert!(monochrome.contains("Code block (rust):"));
    }

    #[test]
    fn tool_calls_render_as_single_elided_rows_and_focus_has_a_text_marker() {
        let mut turn = TranscriptTurn::new("tool summary fixture");
        turn.observe(&StreamEvent::ToolRound {
            seq: 1,
            round_index: 0,
            content: json!([
                {"type":"tool_use","id":"hidden-read-id","name":"read","input":{"path":"src/非常长的路径.rs","offset":24,"limit":80}},
                {"type":"tool_use","id":"hidden-bash-id","name":"bash","input":{"description":"inspect fixture output","command":"echo ignored"}},
                {"type":"tool_use","id":"hidden-unknown-id","name":"lookup","input":{"query":"界".repeat(200)}}
            ]),
            model: None,
        });
        let rows = build_transcript_rows(&[turn.clone()], 78, false)
            .into_iter()
            .filter(|row| matches!(&row.anchor.source_id, TranscriptSourceId::Tool { .. }))
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 3);
        for row in &rows {
            let text = row.line.to_string();
            assert!(!text.contains('\n'));
            assert!(UnicodeWidthStr::width(text.as_str()) <= 78);
            assert!(!text.contains("hidden-"));
        }
        assert!(
            rows[0]
                .line
                .to_string()
                .contains("read · pending · src/非常长的路径.rs")
        );
        assert!(
            rows[1]
                .line
                .to_string()
                .contains("bash · pending · inspect fixture output")
        );
        assert!(rows[2].line.to_string().ends_with('…'));

        let focused = build_transcript_rows_with_focus(&[turn], 78, false, Some(&rows[1].anchor));
        let focused = focused
            .iter()
            .find(|row| same_tool_anchor(&row.anchor, &rows[1].anchor))
            .expect("focused tool row");
        let focused_text = focused.line.to_string();
        assert!(
            focused_text.starts_with("› bash · pending"),
            "{focused_text}"
        );
        assert!(UnicodeWidthStr::width(focused_text.as_str()) <= 78);
    }

    #[test]
    fn supplied_edit_diff_lines_keep_distinct_styles_without_color() {
        let diff = "Success\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+new\n context\n... [diff truncated: 2 more lines]";
        let colored = super::wrap_inspector_value(diff, 80, true, true);
        let removed = colored
            .iter()
            .find(|line| line.to_string() == "-old")
            .unwrap();
        let added = colored
            .iter()
            .find(|line| line.to_string() == "+new")
            .unwrap();
        let context = colored
            .iter()
            .find(|line| line.to_string() == " context")
            .unwrap();
        let truncated = colored
            .iter()
            .find(|line| line.to_string().starts_with("... [diff truncated:"))
            .unwrap();
        assert_eq!(removed.style.fg, Some(ratatui::style::Color::Red));
        assert_eq!(added.style.fg, Some(ratatui::style::Color::Green));
        assert_eq!(context.style.fg, Some(ratatui::style::Color::Blue));
        assert!(
            truncated
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::UNDERLINED)
        );

        let monochrome = super::wrap_inspector_value(diff, 80, true, false);
        let removed = monochrome
            .iter()
            .find(|line| line.to_string() == "-old")
            .unwrap();
        let added = monochrome
            .iter()
            .find(|line| line.to_string() == "+new")
            .unwrap();
        assert_ne!(removed.style.add_modifier, added.style.add_modifier);
    }

    #[test]
    fn timestamped_edit_diff_labels_keep_diff_styling() {
        let diff = "Success\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+new";
        let timestamped_label = "Tool edit · diff (Unix ms 123)";
        let result_label = "Tool edit · result (Unix ms 123)";

        assert!(super::transcript::is_tool_diff_label("Tool edit · diff"));
        assert!(super::transcript::is_tool_diff_label(timestamped_label));
        assert!(super::transcript::is_tool_diff_label(
            "Tool read · diff (Unix ms 123)"
        ));
        assert!(!super::transcript::is_tool_diff_label(result_label));
        assert!(!super::transcript::is_tool_diff_label(
            "Tool edit · diff (Unix ms 12x)"
        ));

        let timestamped_lines = super::wrap_inspector_value(
            diff,
            80,
            super::transcript::is_tool_diff_label(timestamped_label),
            false,
        );
        let removed = timestamped_lines
            .iter()
            .find(|line| line.to_string() == "-old")
            .unwrap();
        let added = timestamped_lines
            .iter()
            .find(|line| line.to_string() == "+new")
            .unwrap();
        assert_ne!(removed.style.add_modifier, added.style.add_modifier);

        let result_lines = super::wrap_inspector_value(
            diff,
            80,
            super::transcript::is_tool_diff_label(result_label),
            false,
        );
        let removed = result_lines
            .iter()
            .find(|line| line.to_string() == "-old")
            .unwrap();
        let added = result_lines
            .iter()
            .find(|line| line.to_string() == "+new")
            .unwrap();
        assert_eq!(removed.style.add_modifier, added.style.add_modifier);
    }

    #[test]
    fn ten_thousand_line_transcript_pages_and_searches_by_source_row() {
        let mut source = (1..=10_000)
            .map(|line| format!("{line:05}: payload {line} stays in its source block"))
            .collect::<Vec<_>>()
            .join("\n");
        let family = "👩‍👩‍👧‍👦";
        source.push('\n');
        source.push_str(&"中".repeat(36));
        source.push_str(&family.repeat(24));

        let mut turn = TranscriptTurn::new("long deterministic answer");
        turn.observe(&StreamEvent::TextDelta {
            seq: 1,
            round_index: 0,
            block_index: 0,
            text: source.clone(),
        });
        let rows = build_transcript_rows(&[turn.clone()], 48, false);
        let rendered = rows
            .iter()
            .map(|row| row.line.to_string())
            .collect::<Vec<_>>();
        assert!(
            rendered
                .iter()
                .any(|line| line.contains("00001: payload 1"))
        );
        assert!(
            rendered
                .iter()
                .any(|line| line.contains("10000: payload 10000"))
        );
        assert!(rendered.iter().any(|line| line.contains(family)));

        let match_offset = find_case_insensitive(&source, "05000: payload").unwrap();
        let anchor = TranscriptAnchor {
            turn_index: 0,
            source_id: TranscriptSourceId::Assistant {
                round_index: 0,
                block_index: 0,
            },
            source_order: 1,
            byte_offset: match_offset,
        };
        let middle_row = find_transcript_anchor_row(&rows, &anchor).unwrap();
        assert!(rendered[middle_row].contains("05000: payload"));

        let resized_rows = build_transcript_rows(&[turn], 24, false);
        let resized_middle_row = find_transcript_anchor_row(&resized_rows, &anchor).unwrap();
        assert_eq!(
            resized_rows[resized_middle_row].anchor.byte_offset,
            match_offset
        );
        let resized_line = resized_rows[resized_middle_row].line.to_string();
        assert!(resized_line.contains("05000: payload"), "{resized_line}");

        let page_rows = 18;
        let max_scroll = rows.len().saturating_sub(page_rows);
        let mut start = transcript_page_up_start(max_scroll, max_scroll, page_rows, true);
        assert_eq!(start, max_scroll.saturating_sub(page_rows));
        while let Some(next) = transcript_page_down_start(start, max_scroll, page_rows) {
            assert!(next > start);
            start = next;
        }
        start = max_scroll;
        assert!(
            rendered[start..start + page_rows]
                .iter()
                .any(|line| line.contains("10000: payload 10000"))
        );
        let previous_page = transcript_page_up_start(start, max_scroll, page_rows, true);
        assert!(previous_page < start);
        assert_eq!(transcript_page_up_start(0, max_scroll, page_rows, false), 0);
    }

    #[test]
    fn transcript_anchor_selects_the_row_containing_search_and_resize_offsets() {
        let source = (0..40)
            .map(|word| format!("w{word:02}xx"))
            .collect::<Vec<_>>()
            .join(" ");
        let mut turn = TranscriptTurn::new("anchor test");
        turn.observe(&StreamEvent::TextDelta {
            seq: 1,
            round_index: 0,
            block_index: 0,
            text: source.clone(),
        });
        let source_id = TranscriptSourceId::Assistant {
            round_index: 0,
            block_index: 0,
        };

        let search_offset = source.find("w02xx").unwrap();
        let search_anchor = TranscriptAnchor {
            turn_index: 0,
            source_id: source_id.clone(),
            source_order: 1,
            byte_offset: search_offset,
        };
        let search_rows = build_transcript_rows(&[turn.clone()], 20, false);
        let search_row = find_transcript_anchor_row(&search_rows, &search_anchor).unwrap();
        assert!(search_rows[search_row].line.to_string().contains("w02xx"));

        let old_width_rows = build_transcript_rows(&[turn.clone()], 16, false);
        let old_row_anchor = old_width_rows
            .iter()
            .map(|row| &row.anchor)
            .find(|row| {
                row.turn_index == 0
                    && row.source_id == source_id
                    && row.source_order == 1
                    && row.byte_offset == 16
            })
            .unwrap()
            .clone();
        let resized_rows = build_transcript_rows(&[turn], 26, false);
        let resized_row = find_transcript_anchor_row(&resized_rows, &old_row_anchor).unwrap();
        assert!(resized_rows[resized_row].line.to_string().contains("w03xx"));
    }

    #[test]
    fn inspector_pages_advance_by_visible_wrapped_rows() {
        let text = "ab界cd\nefghijk";
        let offset = super::byte_offset_after_wrapped_rows(text, 0, 4, 2);
        assert_eq!(&text[..offset], "ab界cd\n");

        let offset = super::byte_offset_after_wrapped_rows(text, offset, 4, 1);
        assert_eq!(&text[..offset], "ab界cd\nefgh");
    }

    #[test]
    fn inspector_final_page_keeps_a_full_step_for_page_up() {
        let step = super::inspector_page_step(1200, 3999, 4000, 4000);
        assert_eq!(step, 1200);
        assert_eq!(3999_usize.saturating_sub(step), 2799);

        assert_eq!(super::inspector_page_step(1200, 2400, 3200, 4000), 800);
    }

    #[test]
    fn inspector_page_down_stays_at_end_instead_of_showing_a_blank_page() {
        assert_eq!(super::next_inspector_scroll(0, 1200, 4000), 1200);
        assert_eq!(super::next_inspector_scroll(3600, 1200, 4000), 3600);
    }

    #[test]
    fn elapsed_time_is_rendered_as_minutes_and_seconds() {
        assert_eq!(super::format_duration(Duration::from_secs(0)), "0:00");
        assert_eq!(super::format_duration(Duration::from_secs(83)), "1:23");
    }
}

#[cfg(test)]
mod image_draft_tests {
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use leg_ui_client::{
        AttachmentRef, CatalogError, DraftBlock, DraftImage, RouteSwitch, SessionInterface,
        StreamEvent, SubmissionClaim, TurnOutcome, draft_fingerprint, draft_images,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;

    use super::attachments::{ClipboardError, ClipboardImageSource};
    use super::host_attachments::tests::notice_text;
    use super::{
        App, ConversationState, PaletteAction, Screen, SessionCatalog, SessionCatalogConfig,
        TranscriptTurn, TurnStatus, ViewSubmission, draw_terminal,
    };

    const JPEG: &[u8] = b"\xff\xd8\xff\xe0jpeg";
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\npng";
    const GIF: &[u8] = b"GIF89agif";
    const WEBP: &[u8] = b"RIFF\x04\0\0\0WEBPwebp";

    struct FixedClipboard(Option<Result<Vec<u8>, ClipboardError>>);

    impl ClipboardImageSource for FixedClipboard {
        fn read_image(&mut self) -> Result<Vec<u8>, ClipboardError> {
            self.0.take().expect("clipboard is read once")
        }
    }

    pub(super) struct Fixture {
        pub(super) app: App,
        root: PathBuf,
        pub(super) workspace: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn open_app(root: &Path) -> App {
        let catalog = SessionCatalog::open(SessionCatalogConfig {
            state_dir: Some(root.join("state")),
            ..SessionCatalogConfig::default()
        })
        .expect("temporary test catalog opens");
        let mut app = App::new(catalog);
        app.use_color = false;
        app.warning_acknowledged = true;
        app.set_terminal_size(80, 24);
        app
    }

    pub(super) fn fixture(name: &str) -> Fixture {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "leg-tui-image-{name}-{}-{unique}",
            std::process::id()
        ));
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace is created");
        let mut app = open_app(&root);
        let session = app
            .catalog
            .create_draft(SessionInterface::Tui, None, Some(&workspace))
            .expect("draft session is created");
        app.activate_new_session(session);
        assert!(app.screen == Screen::Conversation);
        Fixture {
            app,
            root,
            workspace,
        }
    }

    pub(super) fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn staged_count(app: &App) -> usize {
        std::fs::read_dir(app.catalog.state_dir().join("draft-attachments"))
            .map(|entries| entries.count())
            .unwrap_or_default()
    }

    fn attach_file(app: &mut App, name: &str) {
        app.invoke_palette_action(PaletteAction::AttachImage);
        assert!(app.screen == Screen::AttachFile);
        for character in name.chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(app.screen == Screen::Conversation);
    }

    fn rendered(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal opens");
        draw_terminal(&mut terminal, app).expect("headless draw succeeds");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|row| {
                (0..buffer.area.width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn media_types(app: &App) -> Vec<String> {
        draft_images(&app.draft_blocks())
            .map(|image| image.attachment.media_type.clone())
            .collect()
    }

    pub(super) fn write_retryable_trail(
        app: &App,
        id: &str,
        prompt: &str,
        failure_kind: Option<&str>,
    ) {
        let mut events = vec![
            json!({
                "schema": "baton.exchange/v1",
                "event": "session_start",
                "ts_ms": 1,
                "session_id": id
            }),
            json!({
                "schema": "baton.exchange/v1",
                "event": "request",
                "ts_ms": 2,
                "model": "m",
                "base_url": "local",
                "prompt": prompt,
                "session_id": id,
                "turn_index": 0
            }),
        ];
        if let Some(kind) = failure_kind {
            events.push(json!({
                "schema": "baton.exchange/v1",
                "event": "response_error",
                "ts_ms": 3,
                "kind": kind,
                "message": "retryable turn ended",
                "session_id": id,
                "turn_index": 0
            }));
        }
        std::fs::write(
            app.catalog.sessions_dir().join(format!("{id}.jsonl")),
            events
                .iter()
                .map(|event| event.to_string() + "\n")
                .collect::<String>(),
        )
        .unwrap();
    }

    #[test]
    fn composer_newline_bindings_insert_once_and_ctrl_s_is_inert() {
        let mut fixture = fixture("bindings");
        let app = &mut fixture.app;
        app.handle_paste("first");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(app.composer.text(), "first\n");
        app.handle_paste("second");
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        assert_eq!(app.composer.text(), "first\nsecond\n");

        let draft = app.composer.text().to_string();
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(app.composer.text(), draft);
        assert!(app.submission.is_none());
        assert!(app.transcript.is_empty());
    }

    #[test]
    fn the_status_model_follows_the_route_that_serves_the_turn() {
        let mut fixture = fixture("serving-model");
        let app = &mut fixture.app;
        app.transcript.push(TranscriptTurn::new("prompt"));
        let turn_start = || StreamEvent::TurnStart {
            seq: 0,
            request: json!({}),
            provider: "anthropic".into(),
            model: "primary".into(),
            session_id: None,
            turn_index: None,
        };
        app.handle_stream_event(turn_start());
        assert_eq!(app.model, "anthropic/primary");
        app.handle_stream_event(StreamEvent::RouteSwitch {
            seq: 1,
            switch: RouteSwitch {
                from_model: "primary".into(),
                to_model: "fallback".into(),
                reason: "empty_pool".into(),
                cooldown_until_ms: Some(1),
            },
        });
        assert_eq!(app.model, "anthropic/fallback");
        app.handle_stream_event(StreamEvent::ToolRound {
            seq: 2,
            round_index: 0,
            content: json!([]),
            model: Some("second-fallback".into()),
        });
        assert_eq!(app.model, "anthropic/second-fallback");
        app.handle_stream_event(StreamEvent::TurnEnd {
            last_call_context: None,
            seq: 3,
            response: json!({
                "kind": "response",
                "exchange": {"exchange": {"request": {"model": "final/model"}}},
            }),
            capped: false,
            session_id: None,
            turn_index: None,
        });
        assert_eq!(app.model, "anthropic/final/model");
        app.handle_stream_event(turn_start());
        assert_eq!(app.model, "anthropic/primary");
    }

    #[test]
    fn enter_rejects_a_blank_prompt_without_starting_a_turn() {
        let mut fixture = fixture("blank-enter");
        fixture
            .app
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(fixture.app.status, "Blank prompts are not sent");
        assert_eq!(fixture.app.turn_status, TurnStatus::Idle);
        assert!(fixture.app.submission.is_none());
        assert!(fixture.app.transcript.is_empty());
    }

    #[test]
    fn enter_opens_retry_confirmation_without_resending() {
        let mut fixture = fixture("retry-bindings");
        let id = "sess-123-456";
        let prompt = "retry this prompt";
        write_retryable_trail(&fixture.app, id, prompt, Some("provider_error"));
        fixture
            .app
            .catalog
            .set_workspace(id, &fixture.workspace)
            .unwrap();
        fixture.app.refresh_sessions();
        assert!(fixture.app.open_session(id, None, None));
        fixture.app.composer.set_text(prompt.to_string());
        fixture.app.handle_key(key(KeyCode::Enter));
        assert!(fixture.app.retry_confirmation.is_some());
        assert_eq!(fixture.app.turn_status, TurnStatus::Idle);
        let turn_count = fixture.app.transcript.len();

        fixture.app.handle_key(key(KeyCode::Enter));
        assert!(fixture.app.retry_confirmation.is_none());
        assert_eq!(fixture.app.transcript.len(), turn_count);
        assert_eq!(fixture.app.status, "Retry cancelled");

        fixture.app.handle_key(key(KeyCode::Enter));
        assert!(fixture.app.retry_confirmation.is_some());
        fixture.app.handle_key(key(KeyCode::Char('n')));
        assert!(fixture.app.retry_confirmation.is_none());

        fixture.app.handle_key(key(KeyCode::Enter));
        assert!(fixture.app.retry_confirmation.is_some());
        fixture.app.handle_key(key(KeyCode::Esc));
        assert!(fixture.app.retry_confirmation.is_none());
        assert_eq!(fixture.app.transcript.len(), turn_count);
    }

    fn enter_dismisses_retry_confirmation_for_outcome(name: &str, failure_kind: Option<&str>) {
        let mut fixture = fixture(name);
        let id = "sess-123-456";
        let prompt = "retry this prompt";
        write_retryable_trail(&fixture.app, id, prompt, failure_kind);
        fixture
            .app
            .catalog
            .set_workspace(id, &fixture.workspace)
            .unwrap();
        fixture.app.refresh_sessions();
        assert!(fixture.app.open_session(id, None, None));
        assert!(
            fixture
                .app
                .transcript
                .last()
                .is_some_and(TranscriptTurn::retryable)
        );
        fixture.app.composer.set_text(prompt.to_string());
        fixture.app.handle_key(key(KeyCode::Enter));
        assert!(fixture.app.retry_confirmation.is_some());
        let turn_count = fixture.app.transcript.len();

        fixture.app.handle_key(key(KeyCode::Enter));
        assert!(fixture.app.retry_confirmation.is_none());
        assert_eq!(fixture.app.transcript.len(), turn_count);
        assert_eq!(fixture.app.status, "Retry cancelled");
    }

    #[test]
    fn enter_dismisses_retry_confirmation_for_interrupted_turn() {
        enter_dismisses_retry_confirmation_for_outcome("retry-interrupted", Some("interrupted"));
    }

    #[test]
    fn enter_dismisses_retry_confirmation_for_incomplete_turn() {
        enter_dismisses_retry_confirmation_for_outcome("retry-incomplete", None);
    }

    #[test]
    fn supported_file_and_clipboard_images_build_an_ordered_rendered_draft() {
        let mut fixture = fixture("attach");
        for (name, bytes) in [
            ("a.jpg", JPEG),
            ("b.png", PNG),
            ("c.gif", GIF),
            ("d.webp", WEBP),
        ] {
            std::fs::write(fixture.workspace.join(name), bytes).unwrap();
        }
        let app = &mut fixture.app;
        app.handle_paste("before ");
        for name in ["a.jpg", "b.png", "c.gif", "d.webp"] {
            attach_file(app, name);
        }
        assert_eq!(app.status, "Attached d.webp · image/webp · 16 B");
        app.clipboard = Box::new(FixedClipboard(Some(Ok(PNG.to_vec()))));
        app.invoke_palette_action(PaletteAction::PasteImage);
        assert_eq!(app.status, "Attached clipboard image · image/png · 11 B");
        // Bracketed paste stays on the text path, and image markers cannot be
        // pasted or typed into the composer.
        app.handle_paste(" after\u{F0000}");
        app.handle_key(key(KeyCode::Char('\u{F0001}')));

        let blocks = app.draft_blocks();
        assert_eq!(blocks.len(), 7);
        assert_eq!(blocks[0], DraftBlock::text("before "));
        assert_eq!(blocks[6], DraftBlock::text(" after"));
        assert_eq!(
            media_types(app),
            [
                "image/jpeg",
                "image/png",
                "image/gif",
                "image/webp",
                "image/png"
            ]
        );
        let labels = draft_images(&blocks)
            .map(|image| image.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            labels,
            ["a.jpg", "b.png", "c.gif", "d.webp", "clipboard image"]
        );
        assert_eq!(staged_count(app), 5);
        app.persist_draft().unwrap();
        let record = app.current_record_id().unwrap().to_string();
        let saved = app.catalog.get(&record).unwrap();
        assert_eq!(
            saved.draft_blocks.get(&SessionInterface::Tui),
            Some(&blocks)
        );

        let screen = rendered(app);
        assert!(screen.contains("before [image 1][image 2]"), "{screen}");
        assert!(
            screen.contains("Draft images · F2 → Remove draft image"),
            "{screen}"
        );
        assert!(
            screen.contains("[image 1] a.jpg · image/jpeg · 8 B"),
            "{screen}"
        );
        assert!(screen.contains("+3 more"), "{screen}");
        app.invoke_palette_action(PaletteAction::RemoveImage);
        let chooser = rendered(app);
        for line in [
            "[image 3] c.gif · image/gif · 9 B",
            "[image 4] d.webp · image/webp · 16 B",
            "[image 5] clipboard image · image/png · 11 B",
            "Enter/Delete remove",
        ] {
            assert!(chooser.contains(line), "{line}: {chooser}");
        }
        let workspace = fixture.workspace.to_string_lossy().to_string();
        assert!(!screen.contains(&workspace) && !chooser.contains(&workspace));
    }

    #[test]
    fn invalid_images_fail_before_staging_with_bounded_errors() {
        let mut fixture = fixture("invalid");
        let workspace = fixture.workspace.clone();
        std::fs::write(workspace.join("notes.png"), b"plain text").unwrap();
        std::fs::write(workspace.join("photo.jpg"), PNG).unwrap();
        let mut oversized = PNG.to_vec();
        oversized.resize(7_500_001, 0);
        std::fs::write(workspace.join("huge.png"), &oversized).unwrap();
        let mut small = PNG.to_vec();
        small.resize(1_500_001, 0);
        std::fs::write(workspace.join("small.png"), &small).unwrap();
        let root = fixture.root.to_string_lossy().to_string();
        let app = &mut fixture.app;

        for (name, expected) in [
            (
                "notes.png",
                "notes.png: not a supported JPEG, PNG, GIF, or WebP image",
            ),
            (
                "photo.jpg",
                "photo.jpg: named as image/jpeg but the bytes are image/png",
            ),
            (
                "huge.png",
                "huge.png: exceeds the 10 MB per-image limit (base64-encoded)",
            ),
            ("missing.png", "missing.png: file not found"),
        ] {
            attach_file(app, name);
            assert_eq!(app.status, expected);
            assert!(app.status_is_blocking());
        }

        // Three images already at the per-image limit leave no room for a
        // fourth under the per-turn limit.
        for index in 0..3 {
            let marker = app
                .register_draft_image(DraftImage {
                    attachment: AttachmentRef::new(
                        format!("existing-{index}"),
                        "image/png",
                        7_500_000,
                        "0".repeat(64),
                    ),
                    label: "existing.png".into(),
                })
                .unwrap();
            app.composer.insert_image_marker(marker);
        }
        attach_file(app, "small.png");
        assert_eq!(
            app.status,
            "small.png: draft images would exceed the 32 MB per-turn limit (base64-encoded)"
        );

        app.invoke_palette_action(PaletteAction::AttachImage);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.status, "Attachment cancelled");
        for (result, expected) in [
            (
                ClipboardError::Unavailable("no supported clipboard on this host".into()),
                "Clipboard images are unavailable (no supported clipboard on this host). Attach a local file instead, or use Web/iOS.",
            ),
            (
                ClipboardError::Empty,
                "The clipboard has no image. Attach a local file instead, or use Web/iOS.",
            ),
            (ClipboardError::Cancelled, "Clipboard image paste cancelled"),
        ] {
            app.clipboard = Box::new(FixedClipboard(Some(Err(result))));
            app.invoke_palette_action(PaletteAction::PasteImage);
            assert_eq!(app.status, expected);
            assert!(!app.status.contains(&root));
        }

        assert_eq!(staged_count(app), 0);
        assert!(app.transcript.is_empty());
        assert_eq!(app.turn_status, TurnStatus::Idle);
        assert!(app.submission.is_none());
    }

    #[test]
    fn removing_an_image_changes_the_fingerprint_and_releases_its_bytes() {
        let mut fixture = fixture("remove");
        std::fs::write(fixture.workspace.join("a.png"), PNG).unwrap();
        std::fs::write(fixture.workspace.join("b.gif"), GIF).unwrap();
        let app = &mut fixture.app;
        app.handle_paste("look ");
        attach_file(app, "a.png");
        app.handle_paste(" and ");
        attach_file(app, "b.gif");
        let before = draft_fingerprint(&app.draft_blocks());
        assert_eq!(staged_count(app), 2);

        app.invoke_palette_action(PaletteAction::RemoveImage);
        assert_eq!(app.attachment_chooser, Some(0));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.attachment_chooser, None);
        assert_eq!(app.status, "Removed b.gif from the draft");
        assert_eq!(media_types(app), ["image/png"]);
        assert_ne!(draft_fingerprint(&app.draft_blocks()), before);
        assert_eq!(staged_count(app), 1);
        // Removal is not undoable: its bytes were released with the save.
        assert!(!app.composer.undo());

        app.invoke_palette_action(PaletteAction::RemoveImage);
        app.handle_key(key(KeyCode::Delete));
        assert_eq!(staged_count(app), 0);
        let inputs = app.action_disabled_inputs();
        assert_eq!(
            app.action_disabled_reason_with_inputs(PaletteAction::RemoveImage, &inputs)
                .as_deref(),
            Some("No draft images.")
        );
    }

    #[test]
    fn a_recorded_request_identity_is_replayed_without_a_second_start() {
        let mut fixture = fixture("replay");
        std::fs::write(fixture.workspace.join("a.png"), PNG).unwrap();
        let app = &mut fixture.app;
        app.handle_paste("describe ");
        attach_file(app, "a.png");
        let blocks = app.draft_blocks();
        let record = app.current_record_id().unwrap().to_string();
        assert_eq!(
            app.catalog
                .claim_submission(&record, SessionInterface::Tui, "tui-recorded", &blocks)
                .unwrap(),
            SubmissionClaim::Fresh
        );
        app.view.submission = Some(ViewSubmission {
            request_id: "tui-recorded".into(),
            fingerprint: draft_fingerprint(&blocks),
            record_ids: vec![record.clone()],
        });

        app.handle_key(key(KeyCode::Enter));
        assert!(app.status.contains("already sent"), "{}", app.status);
        assert!(app.transcript.is_empty());
        assert_eq!(app.turn_status, TurnStatus::Idle);
        let mut changed = blocks.clone();
        changed.push(DraftBlock::text("!"));
        assert!(matches!(
            app.catalog
                .claim_submission(&record, SessionInterface::Tui, "tui-recorded", &changed),
            Err(CatalogError::SubmissionConflict)
        ));
    }

    #[test]
    fn reopened_unrecorded_send_keeps_the_draft_for_an_explicit_resend() {
        let mut fixture = fixture("reopen");
        std::fs::write(fixture.workspace.join("a.png"), PNG).unwrap();
        let app = &mut fixture.app;
        app.handle_paste("describe ");
        attach_file(app, "a.png");
        let blocks = app.draft_blocks();
        let record = app.current_record_id().unwrap().to_string();
        app.catalog
            .claim_submission(&record, SessionInterface::Tui, "tui-crashed", &blocks)
            .unwrap();

        let mut reopened = open_app(&fixture.root);
        reopened.refresh_sessions();
        assert!(reopened.open_session(&record, None, None));
        assert_eq!(
            reopened.status,
            "The previous send was not recorded; review the draft and send it again."
        );
        assert_eq!(
            draft_fingerprint(&reopened.draft_blocks()),
            draft_fingerprint(&blocks)
        );
        assert_eq!(staged_count(&reopened), 1);
        let session = reopened.catalog.get(&record).unwrap();
        assert!(session.submissions.is_empty());
    }

    #[test]
    fn unsupported_image_failure_names_the_model_and_keeps_the_image() {
        let mut fixture = fixture("unsupported");
        std::fs::write(fixture.workspace.join("a.png"), PNG).unwrap();
        let app = &mut fixture.app;
        app.handle_paste("describe ");
        attach_file(app, "a.png");
        // The state start_prompt leaves behind for a running turn.
        app.active_prompt = Some(app.composer.text().to_string());
        let display = super::draft_display(&app.draft_blocks());
        app.transcript.push(TranscriptTurn::new(&display));
        app.composer.clear();
        app.turn_status = TurnStatus::Running;

        app.finish_turn(Ok(TurnOutcome::Failed {
            response: None,
            message:
                "image_input_unsupported: provider openai model o3-mini does not accept image input"
                    .into(),
        }));

        let detail = app.terminal_detail.clone().unwrap();
        assert!(detail.contains("provider openai model o3-mini"), "{detail}");
        assert!(
            detail.contains("Switch to an image-capable model (/model <name>) or remove the image"),
            "{detail}"
        );
        assert_eq!(media_types(app), ["image/png"]);
        assert_eq!(staged_count(app), 1);
        let latest = app.transcript.last().unwrap();
        assert!(latest.image_input_unsupported());
        assert!(!latest.retryable());
    }

    #[test]
    fn recorded_image_turns_render_their_image_identity_from_the_trail() {
        let fixture = fixture("trail");
        let id = "sess-image-trail";
        // Base64 of the PNG fixture bytes.
        let data = "iVBORw0KGgpwbmc=";
        let events = [
            json!({"schema":"baton.exchange/v1","event":"session_start","ts_ms":1,"session_id":id}),
            json!({"schema":"baton.exchange/v1","event":"request","ts_ms":2,"model":"m","base_url":"local","prompt":"describe ","content":[
                {"type":"text","text":"describe "},
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":data}}
            ],"session_id":id,"turn_index":0}),
            json!({"schema":"baton.exchange/v1","event":"response_error","ts_ms":3,"kind":"image_input_unsupported","message":"image_input_unsupported: provider anthropic model m does not accept image input","session_id":id,"turn_index":0}),
        ];
        std::fs::write(
            fixture
                .app
                .catalog
                .sessions_dir()
                .join(format!("{id}.jsonl")),
            events
                .iter()
                .map(|event| event.to_string() + "\n")
                .collect::<String>(),
        )
        .unwrap();
        let session = fixture.app.catalog.get(id).unwrap();
        let view = ConversationState::from_catalog(&session);
        let turn = &view.transcript[0];
        assert_eq!(
            turn.detail_fields()[0].1,
            "describe [image: image/png · 11 B]"
        );
        assert!(!turn.retryable());
        // A reopened turn shows the advice; the exported record stays as written.
        let recorded =
            "image_input_unsupported: provider anthropic model m does not accept image input";
        let searchable = turn.searchable_text();
        assert!(
            searchable.contains(&super::failure_detail(recorded)),
            "{searchable}"
        );
        assert_eq!(turn.export_value(0)["failure"], recorded);
        assert!(!searchable.contains("iVBORw0KGgp"));
    }

    /// A host handoff directory with the receiver open on it.
    fn host_inbox(fixture: &mut Fixture, generation: &str) -> PathBuf {
        let directory = fixture.root.join("handoff").join(generation);
        std::fs::create_dir_all(&directory).unwrap();
        fixture.app.host_attachments =
            Some(super::HostAttachmentInbox::open(directory.clone()).unwrap());
        directory
    }

    fn sha256_of(app: &App, bytes: &[u8]) -> String {
        let probe = app
            .catalog
            .stage_draft_image(bytes, None, "probe", &[])
            .unwrap();
        app.catalog.discard_draft_image(&probe.attachment).unwrap();
        probe.attachment.sha256
    }

    fn handoff_files(directory: &Path) -> Vec<String> {
        let mut names = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    #[test]
    fn a_host_handoff_builds_an_ordered_text_image_text_draft() {
        let mut fixture = fixture("host-handoff");
        let directory = host_inbox(&mut fixture, "gen-a");
        std::fs::write(directory.join("ios-1"), PNG).unwrap();
        let sha = sha256_of(&fixture.app, PNG);
        let app = &mut fixture.app;

        app.handle_paste("before ");
        app.handle_paste(&notice_text("gen-a", "ios-1", PNG, &sha));
        assert_eq!(
            app.status,
            "Attached Photos · IMG_0001.png · image/png · 11 B"
        );
        app.handle_paste(" after");

        let blocks = app.draft_blocks();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0], DraftBlock::text("before "));
        assert_eq!(blocks[2], DraftBlock::text(" after"));
        let image = draft_images(&blocks).next().unwrap();
        assert_eq!(image.attachment.sha256, sha);
        assert_eq!(image.attachment.media_type, "image/png");
        assert_eq!(image.attachment.byte_len, PNG.len() as u64);
        assert_eq!(image.label, "Photos · IMG_0001.png");
        // The handoff is taken once: its file is gone, the catalog owns a copy.
        assert_eq!(
            handoff_files(&directory),
            [super::host_attachments::READY_MARKER]
        );
        assert_eq!(staged_count(app), 1);

        // The same bytes attached any other way have the same send identity.
        std::fs::write(fixture.workspace.join("IMG_0001.png"), PNG).unwrap();
        let app = &mut fixture.app;
        let handed_off = draft_fingerprint(&blocks);
        app.composer.set_text(String::new());
        app.draft_images.clear();
        app.handle_paste("before ");
        attach_file(app, "IMG_0001.png");
        app.handle_paste(" after");
        assert_eq!(draft_fingerprint(&app.draft_blocks()), handed_off);

        let screen = rendered(app);
        let handoff = directory.to_string_lossy().to_string();
        assert!(!screen.contains(&handoff), "{screen}");
        assert!(!screen.contains("leghost-attachment"), "{screen}");
    }

    #[test]
    fn host_handoffs_that_cannot_attach_leave_no_bytes_and_no_text() {
        let mut fixture = fixture("host-reject");
        let directory = host_inbox(&mut fixture, "gen-b");
        let sha = sha256_of(&fixture.app, PNG);
        let marker = super::host_attachments::READY_MARKER;

        for (generation, id, contents, digest, expected) in [
            (
                "gen-old",
                "ios-stale",
                PNG,
                sha.clone(),
                "Photos · IMG_0001.png: belongs to an earlier host session; attach it again",
            ),
            (
                "gen-b",
                "ios-changed",
                PNG,
                "0".repeat(64),
                "Photos · IMG_0001.png: changed during the handoff; attach it again",
            ),
            (
                "gen-b",
                "ios-text",
                b"plain text".as_slice(),
                sha.clone(),
                "Photos · IMG_0001.png: not a supported JPEG, PNG, GIF, or WebP image",
            ),
            (
                "gen-b",
                "ios-jpeg",
                JPEG,
                sha.clone(),
                "Photos · IMG_0001.png: named as image/png but the bytes are image/jpeg",
            ),
        ] {
            std::fs::write(directory.join(id), contents).unwrap();
            let app = &mut fixture.app;
            app.handle_paste(&notice_text(generation, id, contents, &digest));
            assert_eq!(app.status, expected);
            assert!(app.status_is_blocking());
            if generation == "gen-b" {
                assert!(!directory.join(id).exists(), "{id} is consumed");
            } else {
                std::fs::remove_file(directory.join(id)).unwrap();
            }
        }
        let app = &mut fixture.app;
        app.handle_paste(&notice_text("gen-b", "ios-missing", PNG, &sha));
        assert_eq!(
            app.status,
            "Photos · IMG_0001.png: is no longer available; attach it again"
        );
        app.handle_paste("leghost-attachment/v1 {broken");
        assert_eq!(
            app.status,
            "The host sent an image notice this program cannot read"
        );

        // An open dialog does not take the image; its handoff is discarded.
        std::fs::write(directory.join("ios-palette"), PNG).unwrap();
        let app = &mut fixture.app;
        app.palette = Some(super::PaletteState {
            query: String::new(),
            selected: 0,
            notice: None,
        });
        app.handle_paste(&notice_text("gen-b", "ios-palette", PNG, &sha));
        assert_eq!(
            app.status,
            "Image not attached: Close the open dialog first."
        );
        assert_eq!(app.palette.as_ref().unwrap().query, "");
        app.palette = None;

        assert_eq!(handoff_files(&directory), [marker]);
        assert_eq!(staged_count(app), 0);
        assert!(app.draft_blocks().iter().all(|block| match block {
            DraftBlock::Text { text } => !text.contains("leghost"),
            DraftBlock::Image(_) => false,
        }));
    }

    #[test]
    fn without_a_host_receiver_a_notice_paste_stays_text() {
        let mut fixture = fixture("host-none");
        let app = &mut fixture.app;
        let text = notice_text("gen-c", "ios-1", PNG, &"a".repeat(64));
        app.handle_paste(&text);
        assert_eq!(app.draft_blocks(), [DraftBlock::text(text)]);
    }
}

#[cfg(test)]
mod workspace_directory_tests {
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use leg_ui_client::{
        DraftBlock, SessionCatalog, SessionCatalogConfig, SessionInterface, draft_images,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::{
        App, ConversationState, MAX_STARTUP_ERROR_CHARS, ProviderState, Screen, TurnStatus,
        add_dir_argument, draw_terminal, image_draft_tests::write_retryable_trail,
        resolve_launch_directory,
    };

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\npng";

    struct Root(PathBuf);

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn root(name: &str) -> Root {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "leg-tui-dirs-{name}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("fixture root is created");
        Root(root)
    }

    fn directory(root: &Root, name: &str) -> PathBuf {
        let path = root.0.join(name);
        std::fs::create_dir_all(&path).expect("fixture directory is created");
        std::fs::canonicalize(path).expect("fixture directory canonicalizes")
    }

    /// The provider state of a machine whose per-user folder is the root and
    /// whose environment names no credential.
    fn provider_state(root: &Root) -> ProviderState {
        let config = root.0.join("config");
        std::fs::create_dir_all(&config).expect("the config folder is created");
        ProviderState::with(|name| match name {
            "XDG_CONFIG_HOME" | "APPDATA" => Some(config.display().to_string()),
            _ => None,
        })
    }

    fn open_app(root: &Root) -> App {
        let catalog = SessionCatalog::open(SessionCatalogConfig {
            state_dir: Some(root.0.join("state")),
            ..SessionCatalogConfig::default()
        })
        .expect("temporary test catalog opens");
        let mut app = App::new(catalog);
        app.use_color = false;
        app.set_terminal_size(80, 24);
        app.provider_state = provider_state(root);
        app.refresh_sessions();
        app
    }

    /// Types text into the field that has the focus.
    fn type_text(app: &mut App, text: &str) {
        for character in text.chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
    }

    /// An acknowledged app viewing a new draft in `workspace`.
    fn draft_app(root: &Root, workspace: &Path) -> App {
        let mut app = open_app(root);
        app.warning_acknowledged = true;
        let session = app
            .catalog
            .create_draft(SessionInterface::Tui, None, Some(workspace))
            .expect("draft session is created");
        app.activate_new_session(session);
        assert!(app.screen == Screen::Conversation);
        app
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn submit_draft(app: &mut App, draft: &str) {
        app.composer.clear();
        app.handle_paste(draft);
        app.submit();
    }

    fn recorded_directories(app: &App) -> Vec<PathBuf> {
        let id = app.current_record_id().expect("view has a record");
        app.catalog
            .get(id)
            .expect("record loads")
            .additional_directories
    }

    fn rendered(app: &mut App, columns: u16, rows: u16) -> String {
        app.set_terminal_size(columns, rows);
        let mut terminal =
            Terminal::new(TestBackend::new(columns, rows)).expect("test terminal opens");
        draw_terminal(&mut terminal, app).expect("headless draw succeeds");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|row| {
                (0..buffer.area.width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The text without its border and without spaces, so that a phrase the
    /// screen wrapped in two is still one phrase.
    fn folded(text: &str) -> String {
        text.chars()
            .filter(|character| !character.is_whitespace() && *character != '│')
            .collect()
    }

    #[test]
    fn empty_catalog_launch_opens_the_warning_with_a_launch_directory_draft() {
        let root = root("launch");
        let launch = directory(&root, "launch dir");
        let mut app = open_app(&root);

        app.open_initial_screen(resolve_launch_directory(Ok(launch.join("."))));

        assert!(app.screen == Screen::Warning);
        assert!(app.workspace_input.is_empty());
        assert_eq!(app.launch_dir.as_deref(), Some(launch.as_path()));
        assert_eq!(app.workspace.as_deref(), Some(launch.as_path()));
        let sessions = app.catalog.list().expect("catalog lists");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].cwd.as_deref(), Some(launch.as_path()));
        assert_eq!(app.draft_id.as_deref(), Some(sessions[0].id.as_str()));

        // Choosing another workspace from the warning re-targets the same draft.
        let other = directory(&root, "other");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.screen == Screen::Workspace);
        for character in other.display().to_string().chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(app.screen == Screen::Warning, "{}", app.status);
        let sessions = app.catalog.list().expect("catalog lists");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].cwd.as_deref(), Some(other.as_path()));
    }

    #[test]
    fn esc_leaves_the_workspace_screen_with_the_folder_it_had() {
        let root = root("workspace-esc");
        let launch = directory(&root, "launch dir");
        let mut app = open_app(&root);
        app.open_initial_screen(resolve_launch_directory(Ok(launch.join("."))));

        assert!(app.screen == Screen::Warning);
        app.handle_key(key(KeyCode::Esc));
        assert!(app.screen == Screen::Workspace);
        // The keys of the screen are in one line.
        let screen = folded(&rendered(&mut app, 80, 24));
        assert!(
            screen.contains("Enterselect·Escback·Ctrl-Cquit"),
            "{screen}"
        );

        // A path that is typed but not chosen is given back.
        type_text(&mut app, "/no/such/folder");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.screen == Screen::Warning);
        assert!(app.workspace_input.is_empty());
        assert_eq!(app.workspace.as_deref(), Some(launch.as_path()));
        let screen = rendered(&mut app, 80, 24);
        assert!(screen.contains("Before your first turn"), "{screen}");
        assert!(!screen.contains("/no/such/folder"), "{screen}");
    }

    #[test]
    fn esc_stays_on_the_workspace_screen_without_a_folder() {
        let root = root("workspace-no-folder");
        let mut app = open_app(&root);
        // The start without a launch directory asks for a folder and has none.
        app.open_initial_screen(Err("Could not resolve the launch directory".to_string()));

        assert!(app.screen == Screen::Workspace);
        assert!(app.workspace.is_none());
        let screen = folded(&rendered(&mut app, 80, 24));
        assert!(screen.contains("Enterselect·Ctrl-Cquit"), "{screen}");
        assert!(!screen.contains("Escback"), "{screen}");

        // Esc has nowhere to go, and the way out is named.
        app.handle_key(key(KeyCode::Esc));
        assert!(app.screen == Screen::Workspace);
        let screen = folded(&rendered(&mut app, 80, 24));
        assert!(
            screen.contains("Noworkspaceyet.PressCtrl-Ctoquit."),
            "{screen}"
        );
    }

    #[test]
    fn esc_leaves_the_workspace_screen_of_a_session_whose_folder_is_gone() {
        let root = root("workspace-gone");
        let workspace = directory(&root, "workspace");
        let mut app = draft_app(&root, &workspace);
        // The recorded folder is gone, so the conversation asks for another.
        app.workspace = Some(root.0.join("gone"));
        app.handle_key(key(KeyCode::Char('w')));
        assert!(app.screen == Screen::Workspace);

        app.handle_key(key(KeyCode::Esc));
        assert!(app.screen == Screen::Conversation);
    }

    #[test]
    fn esc_leaves_the_workspace_screen_without_changing_another_session() {
        let root = root("workspace-other");
        let first = directory(&root, "first");
        let other = directory(&root, "other");
        let mut app = draft_app(&root, &first);
        let first_id = app
            .current_record_id()
            .expect("the draft has a record")
            .to_string();

        // A replacement that is left behind must not act on a later choice.
        app.begin_workspace_replacement(&first_id);
        assert!(app.screen == Screen::Workspace);
        app.handle_key(key(KeyCode::Esc));
        assert!(app.screen == Screen::Conversation);

        // The next choice of folder makes a session of its own, and the
        // folder of the first one stays as it was.
        app.screen = Screen::Warning;
        app.handle_key(key(KeyCode::Esc));
        assert!(app.screen == Screen::Workspace);
        for character in other.display().to_string().chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
        app.handle_key(key(KeyCode::Enter));
        let sessions = app.catalog.list().expect("catalog lists");
        assert_eq!(sessions.len(), 2);
        let first_session = sessions
            .iter()
            .find(|session| session.id == first_id)
            .expect("the first session is there");
        assert_eq!(first_session.cwd.as_deref(), Some(first.as_path()));
    }

    #[test]
    fn esc_from_the_workspace_screen_keeps_the_first_draft() {
        let root = root("workspace-draft");
        let launch = directory(&root, "launch dir");
        let other = directory(&root, "other");
        let mut app = open_app(&root);
        app.open_initial_screen(resolve_launch_directory(Ok(launch.join("."))));
        assert!(app.screen == Screen::Warning);

        // The warning goes to the workspace screen and back, and the draft of
        // the first start is the one that is re-targeted.
        app.handle_key(key(KeyCode::Esc));
        assert!(app.screen == Screen::Workspace);
        app.handle_key(key(KeyCode::Esc));
        assert!(app.screen == Screen::Warning);
        app.handle_key(key(KeyCode::Esc));
        assert!(app.screen == Screen::Workspace);
        for character in other.display().to_string().chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
        app.handle_key(key(KeyCode::Enter));
        let sessions = app.catalog.list().expect("catalog lists");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].cwd.as_deref(), Some(other.as_path()));
    }

    #[test]
    fn unresolved_launch_directory_shows_a_bounded_error_without_a_draft() {
        let root = root("launch-error");
        let missing = resolve_launch_directory(Ok(root.0.join("missing")))
            .expect_err("a missing launch directory is rejected");
        assert!(missing.starts_with("Could not resolve the launch directory"));
        let long = resolve_launch_directory(Err(std::io::Error::other("x".repeat(4_000))))
            .expect_err("current_dir failure is reported");
        assert!(long.chars().count() <= MAX_STARTUP_ERROR_CHARS);

        let mut app = open_app(&root);
        app.open_initial_screen(Err(long));

        assert!(app.screen == Screen::Workspace);
        assert!(app.status_is_blocking());
        assert!(
            app.status
                .starts_with("Could not read the launch directory")
        );
        assert!(app.launch_dir.is_none());
        assert!(app.catalog.list().expect("catalog lists").is_empty());
    }

    #[test]
    fn existing_sessions_keep_their_primary_and_new_sessions_use_the_launch_directory() {
        let root = root("picker");
        let saved = directory(&root, "saved");
        let launch = directory(&root, "launch");
        let mut app = open_app(&root);
        let session = app
            .catalog
            .create_draft(SessionInterface::Tui, None, Some(&saved))
            .expect("saved draft is created");
        // A draft with text has something to choose, so the list opens.
        app.catalog
            .save_draft_content(
                &session.id,
                SessionInterface::Tui,
                vec![DraftBlock::text("a draft with text")],
            )
            .expect("the draft text is saved");
        app.refresh_sessions();

        app.open_initial_screen(Ok(launch.clone()));
        assert!(app.screen == Screen::SessionPicker);
        app.handle_key(key(KeyCode::Char('n')));

        let sessions = app.catalog.list().expect("catalog lists");
        assert_eq!(sessions.len(), 2);
        let mut primaries = sessions
            .iter()
            .filter_map(|session| session.cwd.clone())
            .collect::<Vec<_>>();
        primaries.sort();
        let mut expected = vec![saved, launch.clone()];
        expected.sort();
        assert_eq!(primaries, expected);
        assert_eq!(app.workspace.as_deref(), Some(launch.as_path()));
    }

    #[test]
    fn a_second_start_goes_on_to_the_composer_and_keeps_one_draft() {
        let root = root("second-start");
        let launch = directory(&root, "launch");
        let mut app = open_app(&root);

        // The first start makes the draft of the launch folder.
        app.open_initial_screen(Ok(launch.clone()));
        assert!(app.screen == Screen::Warning);
        assert_eq!(app.catalog.list().expect("catalog lists").len(), 1);

        // The second start takes that draft again instead of making a new one.
        let mut app = open_app(&root);
        app.open_initial_screen(Ok(launch.clone()));
        assert!(app.screen == Screen::Warning);
        assert_eq!(app.catalog.list().expect("catalog lists").len(), 1);

        app.handle_key(key(KeyCode::Enter));
        assert!(app.screen == Screen::Conversation);
        assert_eq!(app.catalog.list().expect("catalog lists").len(), 1);
    }

    #[test]
    fn a_second_start_does_not_take_over_a_chosen_model() {
        let root = root("second-start-model");
        let launch = directory(&root, "launch");
        let mut app = open_app(&root);
        app.open_initial_screen(Ok(launch.clone()));
        app.handle_key(key(KeyCode::Enter));
        let first = app.current_record_id().expect("a draft").to_string();
        app.catalog
            .set_model(&first, Some("model-x"))
            .expect("the model is set");

        let mut app = open_app(&root);
        app.open_initial_screen(Ok(launch.clone()));
        assert!(app.screen == Screen::Conversation);
        assert_ne!(app.current_record_id(), Some(first.as_str()));
        assert_eq!(app.chosen_model, None);
        let kept = app.catalog.get(&first).expect("the first draft loads");
        assert_eq!(kept.model.as_deref(), Some("model-x"));
    }

    #[test]
    fn an_acknowledged_warning_goes_straight_to_the_composer() {
        let root = root("acknowledged");
        let launch = directory(&root, "launch");
        let mut app = open_app(&root);
        app.open_initial_screen(Ok(launch.clone()));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.screen == Screen::Conversation);

        let mut app = open_app(&root);
        app.open_initial_screen(Ok(launch.clone()));
        assert!(app.screen == Screen::Conversation);
        assert_eq!(app.catalog.list().expect("catalog lists").len(), 1);
    }

    #[test]
    fn a_session_with_a_turn_opens_the_session_list() {
        let root = root("with-turn");
        let launch = directory(&root, "launch");
        let mut app = open_app(&root);
        let id = "sess-turn-1";
        write_retryable_trail(&app, id, "hello", None);
        app.catalog
            .set_workspace(id, &launch)
            .expect("the workspace is set");
        app.refresh_sessions();

        app.open_initial_screen(Ok(launch.clone()));
        assert!(app.screen == Screen::SessionPicker);
    }

    #[test]
    fn an_image_only_draft_opens_the_list_and_keeps_its_image() {
        let root = root("image-draft");
        let launch = directory(&root, "launch");
        let mut app = open_app(&root);

        // A draft with an image and no text.
        let image = app
            .catalog
            .create_draft(SessionInterface::Tui, None, Some(&launch))
            .expect("the draft is created");
        let staged = app
            .catalog
            .stage_draft_image(PNG, None, "photo.png", &[])
            .expect("the image is staged");
        app.catalog
            .save_draft_content(
                &image.id,
                SessionInterface::Tui,
                vec![DraftBlock::Image(staged)],
            )
            .expect("the image is saved");

        // A draft of the web interface with text, beside it.
        let web = app
            .catalog
            .create_draft(SessionInterface::Web, None, Some(&launch))
            .expect("the web draft is created");
        app.catalog
            .save_draft_content(
                &web.id,
                SessionInterface::Web,
                vec![DraftBlock::text("from the web")],
            )
            .expect("the web text is saved");
        app.refresh_sessions();

        // There is something to choose, so the list opens.
        app.open_initial_screen(Ok(launch.clone()));
        assert!(app.screen == Screen::SessionPicker);

        // The image is still in the draft of the catalog.
        let kept = app.catalog.get(&image.id).expect("the draft loads");
        let blocks = kept
            .draft_blocks
            .get(&SessionInterface::Tui)
            .expect("the draft has blocks");
        assert_eq!(draft_images(blocks).count(), 1);
    }

    #[test]
    fn a_start_after_a_saved_key_reaches_the_warning_and_the_composer() {
        let root = root("key-then-start");
        let launch = directory(&root, "launch");

        // The first start asks for the key, and the user leaves it.
        let mut app = open_app(&root);
        app.open_initial_screen(Ok(launch.clone()));
        app.begin_provider_setup();
        assert!(app.screen == Screen::ProviderSettings);
        app.handle_key(key(KeyCode::Esc));
        assert!(app.screen == Screen::Warning);

        // The second start saves the key and goes on to the warning.
        let mut app = open_app(&root);
        app.open_initial_screen(Ok(launch.clone()));
        app.begin_provider_setup();
        assert!(app.screen == Screen::ProviderSettings);
        type_text(&mut app, "sk-saved-once");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.screen == Screen::Warning);
        assert_eq!(app.catalog.list().expect("catalog lists").len(), 1);

        // The warning is acknowledged, and the composer is there.
        app.handle_key(key(KeyCode::Enter));
        assert!(app.screen == Screen::Conversation);

        // A third start goes on to the composer right away.
        let mut app = open_app(&root);
        app.open_initial_screen(Ok(launch.clone()));
        assert!(app.screen == Screen::Conversation);
        assert_eq!(app.catalog.list().expect("catalog lists").len(), 1);
    }

    #[test]
    fn add_dir_persists_ordered_canonical_directories_without_starting_a_turn() {
        let root = root("add");
        let workspace = directory(&root, "workspace");
        let spaced = directory(&root, "workspace/extra dir");
        let second = directory(&root, "second");
        let mut app = draft_app(&root, &workspace);

        submit_draft(&mut app, "/add-dir extra dir");
        assert_eq!(
            app.status,
            format!(
                "Added directory {}; later turns include it as workspace context.",
                spaced.display()
            )
        );
        assert!(app.composer.text().is_empty());

        submit_draft(&mut app, "/add-dir .");
        assert_eq!(
            app.status,
            format!(
                "{} is already in this session's workspace.",
                workspace.display()
            )
        );
        submit_draft(&mut app, &format!("  /add-dir   {}  ", second.display()));
        submit_draft(&mut app, "/add-dir extra dir/../extra dir");
        assert!(
            app.status
                .ends_with("is already in this session's workspace.")
        );

        let expected = vec![spaced, second];
        assert_eq!(app.additional_directories, expected);
        assert_eq!(recorded_directories(&app), expected);
        assert!(app.composer.text().is_empty());
        assert!(app.transcript.is_empty(), "no provider turn was started");
        assert!(app.turn_status == TurnStatus::Idle);

        let id = app.current_record_id().expect("record").to_string();
        let reopened = ConversationState::from_catalog(&app.catalog.get(&id).expect("reloads"));
        assert_eq!(reopened.additional_directories, expected);
        assert_eq!(reopened.workspace.as_deref(), Some(workspace.as_path()));
        assert!(
            reopened.composer.text().is_empty(),
            "the cleared draft persisted"
        );
    }

    #[test]
    fn rejected_add_dir_keeps_the_draft_and_metadata() {
        let root = root("reject");
        let workspace = directory(&root, "workspace");
        std::fs::write(workspace.join("file.txt"), "not a directory").unwrap();
        directory(&root, "workspace/extra");
        let mut app = draft_app(&root, &workspace);

        for draft in [
            "/add-dir",
            "/add-dir   ",
            "/add-dir\nextra",
            "/add-dir extra\n",
            "/add-dir missing",
            "/add-dir file.txt",
        ] {
            submit_draft(&mut app, draft);
            assert!(app.status_is_blocking(), "{draft}: {}", app.status);
            assert_eq!(app.composer.text(), draft);
        }
        assert!(app.status.starts_with("Could not add directory:"));
        assert!(recorded_directories(&app).is_empty());
        assert!(app.transcript.is_empty(), "no provider turn was started");

        assert_eq!(add_dir_argument("/add-dirx"), None);
        assert_eq!(add_dir_argument("please /add-dir x"), None);
        assert_eq!(add_dir_argument("/add-dir  a b "), Some(Ok("a b")));
        assert!(matches!(add_dir_argument("/add-dir a\nb"), Some(Err(_))));
        assert!(matches!(add_dir_argument("/add-dir\na"), Some(Err(_))));
        assert!(matches!(add_dir_argument("/add-dir a\r\n"), Some(Err(_))));
        assert!(matches!(
            add_dir_argument("/add-dir a\u{F0000}"),
            Some(Err(_))
        ));
    }

    #[test]
    fn add_dir_is_accepted_while_a_turn_is_active() {
        let root = root("busy");
        let workspace = directory(&root, "workspace");
        let extra = directory(&root, "workspace/extra");
        let mut app = draft_app(&root, &workspace);
        app.turn_status = TurnStatus::Running;

        submit_draft(&mut app, "/add-dir extra");
        assert!(app.status.starts_with("Added directory"), "{}", app.status);
        assert_eq!(recorded_directories(&app), vec![extra]);

        submit_draft(&mut app, "next prompt");
        assert_eq!(app.status, "Busy: wait for the active turn");
        assert_eq!(app.composer.text(), "next prompt");
    }

    #[test]
    fn picker_and_status_line_show_directory_order_and_a_missing_directory() {
        let root = root("render");
        let workspace = directory(&root, "w");
        let first = directory(&root, "a");
        let gone = directory(&root, "b");
        let mut app = draft_app(&root, &workspace);
        submit_draft(&mut app, &format!("/add-dir {}", first.display()));
        submit_draft(&mut app, &format!("/add-dir {}", gone.display()));
        std::fs::remove_dir(&gone).unwrap();

        let screen = rendered(&mut app, 80, 24);
        assert!(
            screen.lines().last().unwrap().trim_end().ends_with(" +2"),
            "{screen}"
        );

        app.begin_session_picker();
        let picker = rendered(&mut app, 600, 40);
        assert!(picker.contains("+2 dirs"), "{picker}");
        let also = format!("also: {}  ·  {} (missing)", first.display(), gone.display());
        assert!(picker.contains(&also), "{picker}");

        let id = app.current_record_id().expect("record").to_string();
        let reopened = ConversationState::from_catalog(&app.catalog.get(&id).expect("reloads"));
        assert!(!reopened.status_is_blocking());
        assert!(
            reopened.status.starts_with(&format!(
                "Added directory {} is missing; restore it or /add-dir a replacement.",
                gone.display()
            )),
            "{}",
            reopened.status
        );
        assert_eq!(reopened.workspace.as_deref(), Some(workspace.as_path()));
    }
}

#[cfg(test)]
mod narrow_layout_tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use leg_ui_client::{AttachmentRef, DraftImage, SessionInterface, StreamEvent, TurnOutcome};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use unicode_width::UnicodeWidthStr;

    use super::image_draft_tests::{fixture, key, write_retryable_trail};
    use super::{
        App, InfoDialog, NARROW_HELP, SESSION_PICKER_TITLE, Screen, StopTarget,
        TranscriptBlockKind, TranscriptTurn, TurnStatus, WARNING, chooser_window, draw_terminal,
        elide_rows, titled_block, wrap_phrases,
    };

    fn rows(app: &mut App, columns: u16, rows: u16) -> Vec<String> {
        app.set_terminal_size(columns, rows);
        let mut terminal =
            Terminal::new(TestBackend::new(columns, rows)).expect("test terminal opens");
        draw_terminal(&mut terminal, app).expect("headless draw succeeds");
        let buffer = terminal.backend().buffer();
        (0..rows)
            .map(|row| {
                (0..columns)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    /// The 48x24 screen as one string: borders dropped, wrapped rows joined.
    fn flat(app: &mut App) -> String {
        flat_at(app, 48)
    }

    fn flat_at(app: &mut App, columns: u16) -> String {
        flat_size(app, columns, 24)
    }

    /// The screen of any size as one string: borders dropped, wrapped rows
    /// joined.
    fn flat_size(app: &mut App, columns: u16, height: u16) -> String {
        rows(app, columns, height)
            .join(" ")
            .replace(['│', '─', '┌', '┐', '└', '┘'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[track_caller]
    fn assert_shows(screen: &str, expected: &[&str]) {
        for text in expected {
            assert!(screen.contains(text), "missing {text:?} in {screen}");
        }
    }

    fn type_text(app: &mut App, text: &str) {
        for character in text.chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
    }

    fn answered_turn(prompt: &str, answer: &str) -> TranscriptTurn {
        let mut turn = TranscriptTurn::new(prompt);
        turn.observe(&StreamEvent::TextDelta {
            seq: 0,
            round_index: 0,
            block_index: 0,
            text: answer.to_string(),
        });
        turn
    }

    const CREDENTIAL_ERROR: &str = "Could not start the turn: error: configuration error: no Anthropic credential set: set one of ANTHROPIC_API_KEY, ANTHROPIC_AUTH_TOKEN, CLAUDE_CODE_OAUTH_TOKEN";

    #[test]
    fn conversation_states() {
        for (width, height) in [(80, 22), (120, 40)] {
            for (state, status) in [
                ("empty", TurnStatus::Idle),
                ("running", TurnStatus::Running),
                ("finished", TurnStatus::Succeeded),
                ("failed", TurnStatus::Failed),
                ("stopped", TurnStatus::Interrupted),
            ] {
                let mut fixture = fixture("conversation-states");
                let app = &mut fixture.app;
                app.workspace = Some(".".into());
                app.turn_status = status;
                if state != "empty" {
                    let mut turn = TranscriptTurn::new("What is in this folder?");
                    match state {
                        "finished" => {
                            turn = answered_turn(
                                "What is in this folder?",
                                "It contains a README and a src folder.",
                            );
                            turn.set_outcome("succeeded", None);
                        }
                        "failed" => turn.set_outcome("failed", Some("Connection lost")),
                        "stopped" => turn.set_outcome("interrupted", None),
                        _ => {}
                    }
                    app.transcript.push(turn);
                }
                let screen = rows(app, width, height).join("\n");
                let (_, body) = screen.split_once('\n').unwrap();
                assert_shows(
                    &screen,
                    &[
                        "Ask leg to do anything",
                        "/ commands · @ files · ? keys",
                        "context left · .",
                    ],
                );
                for hidden in [
                    "Turn 1",
                    "Outcome:",
                    "Conversation─",
                    "catalog: Ready",
                    "provider default",
                    "F1 help",
                ] {
                    assert!(!screen.contains(hidden), "{screen}");
                }
                if state != "running" {
                    assert!(!screen.contains("0:00"), "{screen}");
                }
                match state {
                    "empty" => {
                        let model = app
                            .configured_model()
                            .0
                            .unwrap_or_else(|| "model not set".into());
                        assert_shows(
                            &screen,
                            &[
                                &model,
                                "100% context left",
                                "What’s in this folder?",
                                "Find the largest files here.",
                                "Create a notes file with a to-do list.",
                            ],
                        );
                    }
                    "running" => assert_shows(
                        &screen,
                        &[
                            "status: Running",
                            "0:00",
                            "Composer (turn active; Enter disabled)",
                            super::ESC_STOPS_TURN,
                        ],
                    ),
                    "finished" => {
                        assert_shows(&screen, &["It contains a README", "unknown context left"])
                    }
                    "failed" => assert_shows(body, &["Failed", "Error: Connection lost"]),
                    "stopped" => assert_shows(body, &["Stopped"]),
                    _ => unreachable!(),
                }
            }
        }
    }

    #[test]
    fn running_with_four_draft_rows_and_a_catalog_problem() {
        let mut fixture = fixture("running-draft");
        let app = &mut fixture.app;
        app.sessions[0].read_only = true;
        app.turn_status = TurnStatus::Running;
        app.transcript
            .push(answered_turn("hello", "line\n".repeat(30).trim_end()));
        for _ in 0..3 {
            type_text(app, "draft");
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        }
        type_text(app, "draft");
        let screen = rows(app, 80, 22).join("\n");
        assert_shows(
            &screen,
            &["catalog: Read-only", "Rows ", super::ESC_STOPS_TURN, "0:00"],
        );
        assert_eq!(screen.matches("draft").count(), 4);
        assert!(screen.matches("line").count() >= 10, "{screen}");

        app.sessions[0].run_state = super::CatalogRunState::Active;
        assert!(!flat_size(app, 80, 22).contains("catalog: Busy"));
        app.turn_status = TurnStatus::Idle;
        assert_shows(&flat_size(app, 80, 22), &["catalog: Busy"]);
    }

    #[test]
    fn context_estimate_tracks_the_last_call_and_clears_after_a_stop() {
        let mut fixture = fixture("context");
        let app = &mut fixture.app;
        app.transcript.push(answered_turn("hello", "there"));
        for (last_call_context, expected) in [
            (Some((25, 100)), "75%"),
            (None, "unknown"),
            (Some((130, 100)), "0%"),
        ] {
            app.handle_stream_event(StreamEvent::TurnEnd {
                seq: 1,
                last_call_context,
                response: serde_json::json!({"kind":"response","body":"there"}),
                capped: false,
                session_id: None,
                turn_index: None,
            });
            assert!(
                app.status_line(80)
                    .contains(&format!("{expected} context left"))
            );
        }
        app.finish_turn(Ok(TurnOutcome::Stopped { response: None }));
        assert!(app.status_line(80).contains("unknown context left"));
    }

    #[test]
    fn the_first_screen_is_the_warning_the_workspace_and_two_choices() {
        let mut fixture = fixture("first-screen");
        let long = fixture.workspace.join("deep/".repeat(60)).join("the-end");
        let app = &mut fixture.app;
        app.screen = Screen::Warning;
        for columns in [80, 48] {
            app.workspace = Some("/work/project".into());
            let screen = flat_at(app, columns);
            assert_shows(
                &screen,
                &[
                    "Before your first turn",
                    WARNING,
                    "Workspace: /work/project",
                    "Press Enter to acknowledge and open the composer.",
                    "Press Esc to choose another workspace.",
                ],
            );
            for key in ["Ctrl", "Alt", "F1", "F2", "PageUp", "Composer"] {
                assert!(!screen.contains(key), "{key} in {screen}");
            }

            app.workspace = Some(long.clone());
            let screen = flat_at(app, columns);
            assert_shows(
                &screen,
                &[
                    "Workspace: …",
                    "the-end",
                    "Press Esc to choose another workspace.",
                ],
            );
        }
    }

    #[test]
    fn an_empty_conversation_says_what_to_do_now() {
        let mut fixture = fixture("empty-hint");
        let app = &mut fixture.app;
        let workspace = app.workspace.clone();
        for columns in [80, 48] {
            app.workspace = workspace.clone();
            let screen = flat_at(app, columns);
            assert_shows(&screen, &["Ask leg to do anything"]);
            assert!(!screen.contains("acknowledge"), "{screen}");
            assert!(!screen.contains("Choose a workspace"), "{screen}");
            for missing in [None, Some("/no/such/workspace".into())] {
                app.workspace = missing;
                let screen = flat_at(app, columns);
                assert_shows(&screen, &["Press W to choose a workspace."]);
                assert!(!screen.contains("What’s in this folder?"), "{screen}");
            }
        }
        app.handle_key(key(KeyCode::Char('w')));
        assert!(app.screen == Screen::Workspace);
    }

    #[test]
    fn a_start_error_is_shown_whole_until_the_next_send() {
        let mut fixture = fixture("start-error");
        let app = &mut fixture.app;
        type_text(app, "hello");
        app.fail_start(CREDENTIAL_ERROR.to_string());
        for columns in [80, 48] {
            let screen = flat_at(app, columns);
            assert_shows(
                &screen,
                &[
                    CREDENTIAL_ERROR,
                    "hello",
                    "Turn not started; the reason is above.",
                ],
            );
            assert!(!screen.contains("What’s in this folder?"), "{screen}");
        }

        app.transcript.push(answered_turn("earlier", "an answer"));
        app.transcript_follow_tail = false;
        app.fail_start(CREDENTIAL_ERROR.to_string());
        for columns in [80, 48] {
            assert_shows(
                &flat_at(app, columns),
                &["You: earlier", "an answer", CREDENTIAL_ERROR],
            );
        }

        // The next send replaces the reason; an unknown record fails before leg starts.
        app.draft_id = Some("draft-unknown".to_string());
        app.start_prompt("hello".to_string(), None);
        let screen = flat(app);
        assert_shows(&screen, &["Could not save the prompt draft: "]);
        assert!(!screen.contains(CREDENTIAL_ERROR), "{screen}");
    }

    /// The conversation's text with the frame and every space removed, because
    /// the conversation wraps inside words.
    fn unwrapped(app: &mut App, columns: u16) -> String {
        flat_at(app, columns).replace(' ', "")
    }

    fn finish_with(app: &mut App, outcome: Result<TurnOutcome, String>) {
        app.transcript = vec![TranscriptTurn::new("hello")];
        app.finish_turn(outcome);
    }

    #[test]
    fn a_failed_turn_shows_its_whole_advice_in_the_conversation() {
        let mut fixture = fixture("failure-advice");
        let app = &mut fixture.app;
        for (message, advice) in [
            (
                "authentication error: authentication_error: invalid x-api-key",
                "Open Provider settings (F2) to change the key.",
            ),
            (
                "image_input_unsupported: provider openai model o3-mini does not accept image input",
                "Switch to an image-capable model (/model <name>) or remove the image (F2 → Remove draft image), then send again.",
            ),
        ] {
            finish_with(
                app,
                Ok(TurnOutcome::Failed {
                    response: None,
                    message: message.into(),
                }),
            );
            let expected = format!("Error: {message}. {advice}").replace(' ', "");
            for columns in [80, 48] {
                assert_shows(&unwrapped(app, columns), &[&expected]);
            }
        }
    }

    #[test]
    fn a_missing_model_shows_the_whole_model_advice() {
        let mut fixture = fixture("failure-model");
        let app = &mut fixture.app;
        for message in [
            "provider error (404, not_found_error): model: claude-nope",
            "provider error (404, invalid_request_error): The model `gpt-nope` does not exist or you do not have access to it.",
            "provider error (400, invalid_request_error): The requested model 'gpt-nope' does not exist.",
            "provider error (404, model_not_found): no access",
            "provider error (404): model \"nope\" not found, try pulling it first",
            "provider error (404): models/nope is not found for API version v1beta",
            "provider error (400): nope is not a valid model ID",
        ] {
            finish_with(
                app,
                Ok(TurnOutcome::Failed {
                    response: None,
                    message: message.into(),
                }),
            );
            let expected = format!(
                "Error: {}. Use /model <name> to set another model.",
                message.trim_end_matches('.')
            )
            .replace(' ', "");
            for columns in [80, 48] {
                assert_shows(&unwrapped(app, columns), &[&expected]);
            }
        }
        for other in [
            "provider error (400, invalid_request_error): max_tokens is too large for this model",
            "provider error (400, invalid_request_error): temperature is not supported with this model",
            "provider error (404, not_found_error): Not found",
            "provider error (404, invalid_request_error): Previous response with id 'model-1' not found.",
            "provider error (400, invalid_request_error): model output must not be empty",
            "provider server error (500): model nope not found",
            "tool failed: model nope not found",
        ] {
            assert_eq!(super::failure_detail(other), other);
        }
    }

    #[test]
    fn other_failures_show_only_their_message_in_the_conversation() {
        let mut fixture = fixture("failure-plain");
        let app = &mut fixture.app;
        let auth = "authentication error: invalid x-api-key";
        for (message, outcome) in [
            (
                "rate limited: slow down",
                Ok(TurnOutcome::Failed {
                    response: None,
                    message: "rate limited: slow down".into(),
                }),
            ),
            (
                auth,
                Ok(TurnOutcome::Incomplete {
                    message: auth.into(),
                    forced: false,
                }),
            ),
            (auth, Err(auth.to_string())),
        ] {
            finish_with(app, outcome);
            let errors = app.transcript[0]
                .source_blocks()
                .into_iter()
                .filter(|block| block.kind == TranscriptBlockKind::Error)
                .map(|block| block.text)
                .collect::<Vec<_>>();
            assert_eq!(errors, [message]);
            let expected = format!("Error: {message}").replace(' ', "");
            for columns in [80, 48] {
                assert_shows(&unwrapped(app, columns), &[&expected]);
            }
        }
    }

    #[test]
    fn paging_reaches_every_word_of_a_long_start_error() {
        let mut fixture = fixture("start-error-paging");
        let app = &mut fixture.app;
        app.transcript.push(answered_turn("earlier", "an answer"));
        for line in ["one", "two", "three", "four"] {
            type_text(app, line);
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        }
        let words = (0..180)
            .map(|number| format!("w{number:03}"))
            .collect::<Vec<_>>();
        app.fail_start(words.join(" "));

        let tail = flat(app);
        assert_shows(&tail, &["w179"]);
        assert!(!tail.contains("w000"), "the error needs paging: {tail}");
        let mut seen = tail;
        while app.transcript_scroll > 0 {
            let before = app.transcript_scroll;
            app.handle_key(key(KeyCode::PageUp));
            seen.push_str(&flat(app));
            assert!(app.transcript_scroll < before, "PageUp did not move");
        }
        assert_shows(&seen, &["You: earlier", "an answer"]);
        for word in &words {
            assert!(seen.contains(word), "{word} was never on screen");
        }

        while !app.transcript_follow_tail {
            app.handle_key(key(KeyCode::PageDown));
            rows(app, 48, 24);
        }
        assert_shows(&flat(app), &["w179"]);
    }

    #[test]
    fn a_prompt_is_written_and_its_hints_fit() {
        let mut fixture = fixture("narrow-prompt");
        let app = &mut fixture.app;
        app.status = "Ready".to_string();
        type_text(app, "a prompt that is longer than one row of the composer");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        type_text(app, "second line");
        let screen = rows(app, 48, 24);
        assert!(screen[23].contains("100% context left"));
        assert!(
            screen[18].starts_with("┌Composer (Enter send)"),
            "{screen:?}"
        );
        assert!(screen[19].contains("a prompt that is longer than one row of the co"));
        assert!(screen[20].contains("mposer"));
        assert!(screen[21].contains("second line"));
    }

    #[test]
    fn the_answer_scrolls() {
        let mut fixture = fixture("narrow-scroll");
        let app = &mut fixture.app;
        let answer = (0..60)
            .map(|line| format!("answer line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.transcript = vec![answered_turn("question", &answer)];
        assert_shows(&flat(app), &["answer line 59"]);

        app.handle_key(key(KeyCode::PageUp));
        let screen = flat(app);
        assert!(!screen.contains("answer line 59"), "{screen}");
        assert_shows(&screen, &["answer line 40"]);

        app.transcript_new_content = true;
        assert_shows(&flat(app), &["· new ↓ Ctrl-End"]);
        app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
        assert_shows(&flat(app), &["answer line 59"]);
    }

    #[test]
    fn the_first_run_warning_is_whole_and_enter_acknowledges_it() {
        let mut fixture = fixture("narrow-warning");
        let app = &mut fixture.app;
        app.warning_acknowledged = false;
        app.screen = Screen::Warning;
        assert_shows(
            &flat(app),
            &[
                WARNING,
                "Press Enter to acknowledge and open the composer.",
                "Press Esc to choose another workspace.",
            ],
        );
        app.handle_key(key(KeyCode::Enter));
        assert!(app.warning_acknowledged);
        assert!(app.screen == Screen::Conversation);
    }

    #[test]
    fn the_retry_confirmation_is_whole_and_answered() {
        let mut fixture = fixture("narrow-retry");
        let id = "sess-123-456";
        write_retryable_trail(&fixture.app, id, "again", Some("provider_error"));
        let app = &mut fixture.app;
        app.catalog.set_workspace(id, &fixture.workspace).unwrap();
        app.refresh_sessions();
        assert!(app.open_session(id, None, None));
        app.composer.set_text("again".to_string());
        app.handle_key(key(KeyCode::Enter));
        assert_shows(
            &flat(app),
            &[
                "Retry sends this prompt again and may repeat tool side effects.",
                "Press Y to resend; Enter, N, or Esc to cancel.",
            ],
        );
        app.handle_key(key(KeyCode::Char('n')));
        assert!(app.retry_confirmation.is_none());
        assert_eq!(app.status, "Retry cancelled");
    }

    #[test]
    fn the_file_replacement_question_is_whole_and_answered() {
        let mut fixture = fixture("narrow-replace");
        let app = &mut fixture.app;
        app.transcript = vec![answered_turn("question", "exported answer")];
        let path = fixture.workspace.join("export.md");
        std::fs::write(&path, "old").unwrap();
        app.begin_export();
        app.dialog_input = path.display().to_string();
        assert_shows(&flat(app), &["Enter confirms · Esc cancels"]);
        app.handle_key(key(KeyCode::Enter));
        assert_shows(
            &flat(app),
            &[
                "This file already exists.",
                "Press Y to replace it after confirmation, N or Esc to cancel.",
            ],
        );
        app.handle_key(key(KeyCode::Char('y')));
        let exported = std::fs::read_to_string(&path).unwrap();
        assert!(exported.contains("\"question\""), "{exported}");
    }

    #[test]
    fn the_palette_shows_every_action_with_its_key_and_runs_one() {
        let mut fixture = fixture("narrow-palette");
        let app = &mut fixture.app;
        app.handle_key(key(KeyCode::F(2)));
        let entries = app.palette_entries();
        let screen = flat(app);
        for entry in &entries {
            let text = format!("{} [{}]", entry.label, entry.shortcut);
            assert_shows(&screen, &[&text]);
        }
        assert_shows(
            &screen,
            &[
                "Enter invokes enabled · ↑/↓ select",
                "Ctrl-U clear · Esc close",
            ],
        );

        type_text(app, "keyboard");
        assert_shows(&flat(app), &["Filter: keyboard▏", "> Keyboard help [F1]"]);
        app.handle_key(key(KeyCode::Enter));
        let screen = rows(app, 48, 24);
        for (row, line) in NARROW_HELP.iter().enumerate() {
            let shown = screen[row + 1].trim_matches('│').trim_end();
            assert_eq!(shown, *line);
        }
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.show_help);
    }

    #[test]
    fn a_long_palette_label_is_elided_before_its_key() {
        let mut fixture = fixture("narrow-palette-label");
        let app = &mut fixture.app;
        app.turn_status = TurnStatus::Running;
        let id = app.current_record_id().unwrap().to_string();
        app.catalog.rename(&id, Some("名".repeat(60))).unwrap();
        app.refresh_sessions();
        app.begin_palette();
        let screen = rows(app, 48, 24);
        let row = screen.iter().find(|row| row.contains("Stop 名")).unwrap();
        assert!(row.contains("…  [Ctrl-C]"), "{row}");
    }

    #[test]
    fn the_session_picker_keeps_its_hints_and_the_whole_selected_session() {
        let mut fixture = fixture("narrow-picker");
        let app = &mut fixture.app;
        for index in 0..20 {
            let name = format!("Session {index} with a title that needs more than one row");
            app.catalog
                .create_draft(SessionInterface::Tui, Some(name), Some(&fixture.workspace))
                .unwrap();
        }
        app.begin_session_picker();
        let count = app.visible_session_indices().len();
        for index in 0..count {
            app.picker_index = index;
            let title = app
                .selected_session()
                .and_then(|session| session.name.clone());
            let screen = flat(app);
            assert_shows(
                &screen,
                &[
                    title.as_deref().unwrap_or("Untitled conversation"),
                    SESSION_PICKER_TITLE,
                    "/ filter · ↑/↓ select · Enter reopen · N new",
                    "R rename · W workspace",
                    "S search transcript · F3/Esc back",
                    "browse is read-only and never sends",
                    "[Ready] just now",
                ],
            );
            assert!(screen.contains("… [Ready]"), "{screen}");
        }
    }

    #[test]
    fn search_keeps_the_selected_match_on_screen() {
        let mut fixture = fixture("narrow-search");
        let app = &mut fixture.app;
        for index in 0..20 {
            app.catalog
                .create_draft(
                    SessionInterface::Tui,
                    Some(format!("needle {index} {}", "long ".repeat(20))),
                    Some(&fixture.workspace),
                )
                .unwrap();
        }
        app.refresh_sessions();
        app.begin_search();
        assert_shows(
            &flat(app),
            &["Type to search; Ctrl-U clears; Up/Down select; Enter opens; Esc closes."],
        );
        type_text(app, "needle");
        assert!(app.search_hits.len() >= 20);
        for index in 0..app.search_hits.len() {
            app.search_index = index;
            let screen = rows(app, 48, 24);
            let selected = screen
                .iter()
                .find(|row| row.starts_with("│> "))
                .unwrap_or_else(|| panic!("match {index} is off screen: {screen:?}"));
            assert!(selected.contains('…'), "{selected}");
            assert_shows(
                &screen.join(" "),
                &[
                    "Up/Down select",
                    "Enter opens",
                    "Ctrl-U clears",
                    "Esc closes",
                ],
            );
        }
    }

    #[test]
    fn long_queries_leave_every_hint_on_screen() {
        for query in ["long-query-".repeat(200), "宽字".repeat(600)] {
            let query = format!("{query}END");
            let mut fixture = fixture("narrow-long-query");
            let app = &mut fixture.app;

            app.begin_session_picker();
            app.handle_key(key(KeyCode::Char('/')));
            type_text(app, &query);
            assert_shows(
                &flat(app),
                &[
                    "Filter: …",
                    "END▏",
                    "No titles match. Press / to edit the filter or Esc to return.",
                    "/ filter · ↑/↓ select · Enter reopen · N new",
                    "R rename · W workspace",
                    "S search transcript · F3/Esc back",
                    "browse is read-only and never sends",
                ],
            );
            // The filter row keeps its height when titles match too.
            let id = app.sessions[0].id.clone();
            app.catalog.rename(&id, Some(query.clone())).unwrap();
            app.refresh_sessions();
            assert_eq!(app.visible_session_indices().len(), 1);
            assert_shows(
                &flat(app),
                &[
                    "END▏",
                    "[Ready] just now",
                    "browse is read-only and never sends",
                ],
            );

            app.screen = Screen::Conversation;
            app.begin_search();
            type_text(app, &query);
            assert!(!app.search_hits.is_empty());
            assert_shows(
                &flat(app),
                &[
                    "Search: …",
                    "END▏",
                    "Up/Down select · Enter opens",
                    "Ctrl-U clears · Esc closes",
                    "> ",
                ],
            );
            type_text(app, "none");
            assert_shows(
                &flat(app),
                &["No matches. Backspace edits the query; Ctrl-U clears it."],
            );

            app.screen = Screen::Conversation;
            app.begin_palette();
            type_text(app, &query);
            assert_shows(
                &flat(app),
                &[
                    "Filter: …",
                    "END▏",
                    "No actions match. Type more or press Ctrl-U to clear.",
                    "Enter invokes enabled · ↑/↓ select",
                    "Ctrl-U clear · Esc close",
                ],
            );
        }
    }

    #[test]
    fn an_overlong_selected_title_leaves_its_state_and_age_on_screen() {
        for title in ["overlong title ".repeat(100), "宽字".repeat(500)] {
            let mut fixture = fixture("narrow-long-title");
            let app = &mut fixture.app;
            let id = app.current_record_id().unwrap().to_string();
            app.catalog.rename(&id, Some(title)).unwrap();
            app.begin_session_picker();
            let screen = flat(app);
            assert_shows(
                &screen,
                &[
                    "… [Ready] just now",
                    "0 turns",
                    "/ filter · ↑/↓ select · Enter reopen · N new",
                    "browse is read-only and never sends",
                ],
            );
        }
    }

    #[test]
    fn long_paths_and_labels_leave_the_answers_on_screen() {
        let mut fixture = fixture("narrow-long-path");
        let app = &mut fixture.app;
        app.transcript = vec![TranscriptTurn::new("question")];
        for path in ["/directory".repeat(200), "/宽字".repeat(400)] {
            let path = format!("{path}/END");
            app.begin_export();
            app.dialog_input = path.clone();
            assert_shows(&flat(app), &["/END▏", "Enter confirms · Esc cancels"]);
            app.overwrite_export = Some(path.clone().into());
            assert_shows(
                &flat(app),
                &[
                    "/END This file already exists.",
                    "Press Y to replace it after confirmation, N or Esc to cancel.",
                ],
            );
            app.overwrite_export = None;
            app.screen = Screen::Workspace;
            app.workspace_input = path;
            app.status = "Choose a workspace".to_string();
            assert_shows(&flat(app), &["/END Choose a workspace"]);
        }

        let mut turn = TranscriptTurn::new("question");
        turn.observe(&StreamEvent::ToolCall {
            seq: 0,
            round_index: 0,
            tool_use_id: "id".repeat(400),
            tool_name: "bash".to_string(),
            input: serde_json::json!({"command": "fixture command"}),
        });
        app.screen = Screen::Conversation;
        app.transcript = vec![turn];
        app.inspector_open = true;
        let fields = app.transcript[0].detail_fields();
        app.inspector_field = fields
            .iter()
            .position(|(label, _)| label.contains("idid"))
            .expect("a label names the tool id");
        let screen = rows(app, 48, 24);
        assert!(screen[4].contains('…'), "{screen:?}");
        assert_eq!(screen[5].trim_matches('│').trim(), "");
        assert!(!screen[6].trim_matches('│').trim().is_empty(), "{screen:?}");
    }

    #[test]
    fn the_workspace_cursor_follows_a_wrapped_path() {
        let mut fixture = fixture("narrow-workspace");
        let app = &mut fixture.app;
        app.screen = Screen::Workspace;
        app.workspace_input = format!("/{}", "p".repeat(59));
        app.set_terminal_size(48, 24);
        let mut terminal = Terminal::new(TestBackend::new(48, 24)).unwrap();
        draw_terminal(&mut terminal, app).unwrap();
        // Two intro rows, one more, a blank, then 66 columns of path on two rows.
        let cursor = terminal.get_cursor_position().unwrap();
        assert_eq!((cursor.x, cursor.y), (21, 6));
        assert_eq!(terminal.backend().buffer()[(20, 6)].symbol(), "p");
        assert_eq!(terminal.backend().buffer()[(21, 6)].symbol(), " ");
    }

    #[test]
    fn the_workspace_cursor_sits_after_the_path_in_the_wide_layout() {
        let mut fixture = fixture("wide-workspace-cursor");
        let app = &mut fixture.app;
        app.screen = Screen::Workspace;
        let short = "/tmp/abc".to_string();
        let long = format!("/{}", "p".repeat(60)) + "/tail-marker";
        for (columns, height) in [(80u16, 22u16), (80, 24), (120, 40)] {
            for path in [&short, &long] {
                app.workspace_input = path.clone();
                app.set_terminal_size(columns, height);
                let mut terminal = Terminal::new(TestBackend::new(columns, height)).unwrap();
                draw_terminal(&mut terminal, app).unwrap();
                let cursor = terminal.get_cursor_position().unwrap();
                let screen = rows(app, columns, height);
                // The cursor is right after the last character of the path,
                // in the row that holds it.
                let buffer = terminal.backend().buffer();
                let last = path.chars().last().expect("the path has a character");
                assert_eq!(
                    buffer[(cursor.x - 1, cursor.y)].symbol(),
                    last.to_string(),
                    "{screen:?}"
                );
                assert_eq!(buffer[(cursor.x, cursor.y)].symbol(), " ", "{screen:?}");
            }
        }
    }

    #[test]
    fn the_search_keeps_the_last_hit_and_its_excerpt_on_screen() {
        let mut fixture = fixture("wide-search");
        let app = &mut fixture.app;
        for index in 0..20 {
            app.catalog
                .create_draft(
                    SessionInterface::Tui,
                    Some(format!("needle {index} {}", "long ".repeat(20))),
                    Some(&fixture.workspace),
                )
                .unwrap();
        }
        app.refresh_sessions();
        app.begin_search();
        type_text(app, "needle");
        assert!(app.search_hits.len() >= 20);
        let last = app.search_hits.len() - 1;
        app.search_index = last;
        let label = app.search_hits[last].label.clone();
        for (columns, height) in [(80u16, 22u16), (80, 23), (80, 24)] {
            let screen = rows(app, columns, height);
            let selected = screen
                .iter()
                .position(|row| row.contains("│> "))
                .unwrap_or_else(|| panic!("the last hit is off screen: {screen:?}"));
            assert!(
                screen[selected].contains(&label[..12]),
                "{:?}",
                screen[selected]
            );
            // The excerpt of the hit is under it, and the hints are whole.
            let excerpt = screen
                .get(selected + 1)
                .unwrap_or_else(|| panic!("the excerpt is cut: {screen:?}"));
            assert!(excerpt.trim_matches('│').trim().len() > 4, "{excerpt}");
            assert_shows(
                &screen.join(" "),
                &[
                    "Up/Down select",
                    "Enter opens",
                    "Ctrl-U clears",
                    "Esc closes",
                ],
            );
        }
    }

    #[test]
    fn the_session_list_shows_the_selected_session() {
        let mut fixture = fixture("wide-picker");
        let app = &mut fixture.app;
        for index in 0..12 {
            app.catalog
                .create_draft(
                    SessionInterface::Tui,
                    Some(format!(
                        "session {index} with a title that needs more than one row"
                    )),
                    Some(&fixture.workspace),
                )
                .unwrap();
        }
        app.refresh_sessions();
        app.begin_session_picker();
        let visible = app.visible_session_indices();
        // The oldest of the new sessions, which is the last one of the list.
        let position = visible
            .iter()
            .position(|index| {
                app.sessions[*index]
                    .name
                    .as_deref()
                    .is_some_and(|name| name.starts_with("session 0 "))
            })
            .expect("the session is in the list");
        app.picker_index = position;
        let name = app.sessions[visible[position]]
            .name
            .clone()
            .unwrap_or_default();
        for (columns, height) in [(80u16, 22u16), (80, 24), (120, 40)] {
            let screen = rows(app, columns, height);
            let selected = screen
                .iter()
                .find(|row| row.contains("> "))
                .unwrap_or_else(|| panic!("the selected session is off screen: {screen:?}"));
            assert!(selected.contains(&name[..20]), "{selected}");
            // The rows of a session keep their indent, also when they wrap.
            let details = screen
                .iter()
                .find(|row| row.contains(" turns"))
                .unwrap_or_else(|| panic!("the details are shown: {screen:?}"));
            let border = details.find('│').expect("the row has a border");
            assert!(details[border..].starts_with("│    "), "{details}");
            assert_shows(
                &screen.join(" "),
                &[
                    "/ filter titles",
                    "↑/↓ select",
                    "Enter reopen",
                    "N new",
                    "R rename",
                    "W workspace",
                    "S search transcript",
                    "F3/Esc back",
                    "browse is read-only and never sends",
                ],
            );
        }
    }

    #[test]
    fn the_attachment_chooser_shows_the_selected_image() {
        let mut fixture = fixture("wide-attachments");
        let app = &mut fixture.app;
        for index in 0..8 {
            let marker = app
                .register_draft_image(DraftImage {
                    attachment: AttachmentRef::new(
                        format!("image-{index}"),
                        "image/png",
                        1024 + index as u64,
                        "a".repeat(64),
                    ),
                    label: format!("photo-{index}.png"),
                })
                .expect("the image is registered");
            app.composer.insert_image_marker(marker);
        }
        app.attachment_chooser = Some(7);
        for (columns, height) in [(80u16, 22u16), (80, 24)] {
            let screen = rows(app, columns, height);
            let selected = screen
                .iter()
                .find(|row| row.contains("> [image 8]"))
                .unwrap_or_else(|| panic!("the selected image is off screen: {screen:?}"));
            assert!(selected.contains("photo-7.png"), "{selected}");
            assert_shows(
                &screen.join(" "),
                &["↑/↓ select", "Enter/Delete remove", "Esc cancel"],
            );
        }
    }

    #[test]
    fn a_key_below_the_minimum_is_ignored_and_the_draft_survives_a_resize() {
        let mut fixture = fixture("wide-resize");
        let app = &mut fixture.app;
        type_text(app, "draft");
        rows(app, 80, 21);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.status, "Ready");
        // A width that needs the taller screen, and a height that is enough.
        rows(app, 79, 24);
        assert_eq!(app.status, "Ready");
        assert_eq!(app.composer.text(), "draft");
        assert_shows(&flat(app), &["Composer", "draft"]);
    }

    #[test]
    fn the_inspector_pages_through_a_long_field_without_a_cut() {
        let mut fixture = fixture("narrow-inspector");
        let app = &mut fixture.app;
        let prompt = (0..400).map(|word| format!("w{word} ")).collect::<String>();
        app.transcript = vec![answered_turn(&prompt, "answer")];
        app.handle_key(key(KeyCode::F(4)));
        app.status = "Ready".to_string();
        app.inspector_field = 0;
        app.inspector_scroll = 0;
        let mut seen = String::new();
        for _ in 0..20 {
            let screen = rows(app, 48, 24);
            assert!(screen[19].starts_with("┌Composer"), "{screen:?}");
            let body = screen[1..18]
                .iter()
                .map(|row| row.trim_matches('│'))
                .skip_while(|row| !row.trim().is_empty())
                .filter(|row| !row.trim().is_empty())
                .collect::<Vec<_>>();
            seen.extend(body.iter().filter(|row| !row.starts_with("[… ")).copied());
            let Some(marker) = body.iter().find(|row| row.contains("bytes below")) else {
                break;
            };
            assert!(
                marker.contains("bytes below; Shift-PageDown …]"),
                "{marker}"
            );
            app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::SHIFT));
        }
        assert_eq!(seen.trim_end(), prompt.trim_end());
    }

    #[test]
    fn choosers_keep_the_selection_and_the_hints_on_screen() {
        let mut fixture = fixture("narrow-chooser");
        let app = &mut fixture.app;
        app.stop_targets = (0..40)
            .map(|index| StopTarget {
                state_key: format!("key-{index}"),
                record_id: format!("record-{index}"),
                title: format!("run {index}"),
                status: "Running".to_string(),
                turn_index: Some(0),
            })
            .collect();
        app.stop_chooser_open = true;
        for index in 0..40 {
            app.stop_picker_index = index;
            assert_shows(
                &flat(app),
                &[
                    &format!("> run {index} ·"),
                    "↑/↓ select · Enter stop only this run",
                    "Esc cancel",
                ],
            );
        }
        // The window holds as many entries as fit, around the selected one.
        assert_eq!(chooser_window(40, 0, 40), 0..40);
        assert_eq!(chooser_window(10, 0, 40), 0..10);
        assert_eq!(chooser_window(10, 39, 40), 30..40);
    }

    #[test]
    fn footer_text_wraps_and_marks_what_it_drops() {
        let mut fixture = fixture("narrow-footer");
        let app = &mut fixture.app;
        app.status = "Tool row focused · Ctrl-Up/Down move · F4 inspect".to_string();
        let screen = rows(app, 48, 24);
        assert_eq!(
            screen[21].trim_end(),
            "Tool row focused · Ctrl-Up/Down move"
        );
        assert_eq!(screen[22].trim_end(), "F4 inspect");

        app.set_blocking_status("word ".repeat(80));
        let screen = rows(app, 48, 24);
        assert!(screen[19].starts_with('└'), "{screen:?}");
        assert!(screen[22].trim_end().ends_with('…'), "{screen:?}");
    }

    #[test]
    fn long_status_fields_keep_the_context_and_directory_count() {
        let mut fixture = fixture("long-status");
        let app = &mut fixture.app;
        app.chosen_model = Some("宽字".repeat(30));
        app.additional_directories = vec!["a".into(), "b".into()];
        let status = app.status_line(48);
        assert!(UnicodeWidthStr::width(status.as_str()) <= 48);
        assert_shows(&status, &["… · 100% context left · …", " +2"]);
    }

    #[test]
    fn block_titles_fit_or_end_in_a_mark() {
        let drawn = |columns: u16, title: &str| {
            let area = Rect::new(0, 0, columns, 3);
            let mut terminal = Terminal::new(TestBackend::new(columns, 3)).unwrap();
            terminal
                .draw(|frame| frame.render_widget(titled_block(area, area, title), area))
                .unwrap();
            (0..columns)
                .map(|column| terminal.backend().buffer()[(column, 0)].symbol())
                .collect::<String>()
        };
        for title in [
            "Workspace",
            "Before your first turn",
            SESSION_PICKER_TITLE,
            "Search history",
            "Save selected text",
            "Draft images · F2 → Remove draft image",
            "Composer (turn active; Enter disabled)",
            "Remove draft image",
            "Command palette · F2/Ctrl-P",
            "Stop background run",
            "Inspector · Up/Down field · F5 copy",
            "Rows 99990-99999 of 100000 · new ↓ Ctrl-End",
        ] {
            let row = drawn(48, title);
            assert!(row.contains(title), "{title:?} was cut: {row}");
        }
        let row = drawn(48, "Rows 1000000-1000014 of 2000000 · new ↓ Ctrl-End");
        assert!(row.ends_with("…┐"), "{row}");
        assert_eq!(UnicodeWidthStr::width(row.as_str()), 48);
        assert!(!drawn(80, &"t".repeat(100)).contains('…'));
    }

    #[test]
    fn no_key_acts_below_the_minimum_size() {
        let mut fixture = fixture("narrow-minimum");
        let app = &mut fixture.app;
        type_text(app, "draft");
        for (columns, height) in [(47, 24), (48, 23), (79, 23)] {
            rows(app, columns, height);
            app.handle_key(key(KeyCode::Enter));
            let screen = rows(app, columns, height).join("\n");
            assert_shows(
                &screen,
                &[
                    "Terminal too small",
                    "Minimum supported size: 48 columns x 24 rows.",
                ],
            );
            // The key is ignored, so nothing is sent and nothing is refused.
            assert_eq!(app.status, "Ready");
            assert_eq!(app.composer.text(), "draft");
            assert!(app.transcript.is_empty());
            assert_shows(&flat(app), &["Composer", "draft", "Enter send"]);
        }

        // From 80 columns the height may be 22 rows.
        rows(app, 80, 22);
        let screen = rows(app, 80, 22).join("\n");
        assert!(!screen.contains("Terminal too small"), "{screen}");
        assert_shows(&flat(app), &["Composer", "draft", "Enter send"]);
    }

    #[test]
    fn the_too_small_screen_names_the_size_of_the_width_of_the_moment() {
        let mut fixture = fixture("minimum-names");
        let app = &mut fixture.app;
        type_text(app, "draft");

        // At 80 columns the height of 22 rows is enough.
        rows(app, 80, 21);
        let screen = rows(app, 80, 21).join("\n");
        assert_shows(
            &screen,
            &[
                "Terminal too small",
                "Minimum supported size: 80 columns x 22 rows.",
            ],
        );

        // A resize to a width that needs the taller screen names that size.
        rows(app, 79, 23);
        let screen = rows(app, 79, 23).join("\n");
        assert_shows(
            &screen,
            &[
                "Terminal too small",
                "Minimum supported size: 48 columns x 24 rows.",
            ],
        );
    }

    #[test]
    fn every_screen_keeps_its_hints_at_eighty_by_twenty_two() {
        let mut fixture = fixture("wide-22");
        let app = &mut fixture.app;
        // Long names and long paths, so that the lists and the details wrap.
        for index in 0..20 {
            let name = format!("Session {index} with a title that needs more than one row");
            let folder = fixture
                .workspace
                .join(format!("a long folder name {index}"));
            std::fs::create_dir_all(&folder).expect("the folder is created");
            app.catalog
                .create_draft(SessionInterface::Tui, Some(name), Some(&folder))
                .expect("the draft is created");
        }
        app.refresh_sessions();
        let long = format!(
            "{}/a file name that does not fit in one row",
            fixture.workspace.display()
        );
        for (columns, height) in [(80u16, 22u16), (80, 24)] {
            // The conversation and its hints.
            type_text(app, "hello");
            app.screen = Screen::Conversation;
            assert_shows(
                &flat_size(app, columns, height),
                &["model:", "Enter send", "context left"],
            );

            // The warning and its two keys.
            app.screen = Screen::Warning;
            assert_shows(
                &flat_size(app, columns, height),
                &[
                    "Press Enter to acknowledge and open the composer.",
                    "Press Esc to choose another workspace.",
                ],
            );

            // The session list with long titles and long paths.
            app.begin_session_picker();
            assert_shows(
                &flat_size(app, columns, height),
                &[
                    SESSION_PICKER_TITLE,
                    "/ filter titles",
                    "↑/↓ select",
                    "Enter reopen",
                    "N new",
                    "R rename",
                    "W workspace",
                    "S search transcript",
                    "F3/Esc back",
                    "browse is read-only and never sends",
                ],
            );

            // The provider settings and their keys.
            app.screen = Screen::ProviderSettings;
            assert_shows(
                &flat_size(app, columns, height),
                &[
                    "Enter saves",
                    "Esc leaves",
                    "Tab next field",
                    "↑/↓ provider",
                ],
            );

            // The workspace with a long path.
            app.screen = Screen::Workspace;
            app.workspace_input = long.clone();
            assert_shows(
                &flat_size(app, columns, height),
                &[
                    "Select an existing workspace directory before starting a turn.",
                    "Enter a path and press Enter to select it.",
                ],
            );

            // The search and its keys.
            app.screen = Screen::Search;
            assert_shows(
                &flat_size(app, columns, height),
                &[
                    "Search titles and complete sanitized transcript source.",
                    "Type to search; Ctrl-U clears; Up/Down select; Enter opens; Esc closes.",
                ],
            );

            // The text dialogs and their keys.
            for screen in [
                Screen::Rename,
                Screen::Export,
                Screen::CopyFallback,
                Screen::AttachFile,
            ] {
                app.screen = screen;
                app.dialog_input = long.clone();
                assert_shows(
                    &flat_size(app, columns, height),
                    &["Enter confirms", "Esc cancels"],
                );
            }

            // The command palette and its keys.
            app.screen = Screen::Conversation;
            app.begin_palette();
            assert_shows(
                &flat_size(app, columns, height),
                &[
                    "Enter invokes enabled",
                    "↑/↓ select",
                    "Ctrl-U clear",
                    "Esc close",
                ],
            );
            app.palette = None;

            // The help, which scrolls, and the keys of the scroll.
            app.show_help = true;
            assert_shows(
                &flat_size(app, columns, height),
                &["PageUp/PageDown scroll", "Esc closes"],
            );
            app.show_help = false;
        }
    }

    #[test]
    fn every_overlay_keeps_its_hints_at_eighty_by_twenty_two() {
        let mut fixture = fixture("wide-22-overlays");
        let app = &mut fixture.app;

        // The retry confirmation and its keys.
        let id = "sess-retry-1";
        write_retryable_trail(app, id, "again", Some("provider_error"));
        app.catalog
            .set_workspace(id, &fixture.workspace)
            .expect("the workspace is set");
        app.refresh_sessions();
        assert!(app.open_session(id, None, None));
        app.composer.set_text("again".to_string());
        app.handle_key(key(KeyCode::Enter));
        for (columns, height) in [(80u16, 22u16), (80, 24)] {
            assert_shows(
                &flat_size(app, columns, height),
                &[
                    "Explicit retry confirmation",
                    "Retry sends this prompt again and may repeat tool side effects.",
                    "Press Y to resend; Enter, N, or Esc to cancel.",
                ],
            );
        }
        app.handle_key(key(KeyCode::Char('n')));

        // The model, its source, and the help of `/model`.
        app.info = Some(InfoDialog::Model);
        for (columns, height) in [(80u16, 22u16), (80, 24)] {
            assert_shows(
                &flat_size(app, columns, height),
                &["From: ", "/model default removes that choice.", "Esc close"],
            );
        }
        app.info = None;

        // The stop chooser and its keys, with more runs than the frame holds.
        app.stop_targets = (0..20)
            .map(|index| StopTarget {
                state_key: format!("key-{index}"),
                record_id: format!("record-{index}"),
                title: format!("run {index}"),
                status: "Running".to_string(),
                turn_index: Some(0),
            })
            .collect();
        app.stop_chooser_open = true;
        for (columns, height) in [(80u16, 22u16), (80, 24)] {
            assert_shows(
                &flat_size(app, columns, height),
                &["↑/↓ select", "Enter stop only this run", "Esc cancel"],
            );
        }
        app.stop_chooser_open = false;

        // The chooser of the draft images and its keys.
        app.attachment_chooser = Some(0);
        for (columns, height) in [(80u16, 22u16), (80, 24)] {
            assert_shows(
                &flat_size(app, columns, height),
                &["↑/↓ select", "Enter/Delete remove", "Esc cancel"],
            );
        }
        app.attachment_chooser = None;

        // The inspector, which pages through a long field.
        app.transcript = vec![answered_turn(&"word ".repeat(200), "answer")];
        app.handle_key(key(KeyCode::F(4)));
        for (columns, height) in [(80u16, 22u16), (80, 24)] {
            assert_shows(
                &flat_size(app, columns, height),
                &["Inspector", "Shift-PageDown to continue"],
            );
        }
    }

    #[test]
    fn the_status_line_fits_on_both_sides_of_the_width_boundary() {
        let mut fixture = fixture("narrow-boundary");
        for width in [79, 80] {
            let screen = rows(&mut fixture.app, width, 24);
            assert!(screen[1].starts_with("What’s in this folder?"));
            assert!(screen[23].contains("100% context left"));
        }
    }

    #[test]
    fn wrapping_breaks_at_phrases_then_words_then_columns() {
        assert_eq!(wrap_phrases("one two · three", 9), ["one two", "three"]);
        assert_eq!(wrap_phrases("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap_phrases("abcdefgh i", 5), ["abcde", "fgh i"]);
        assert_eq!(wrap_phrases("宽字宽字", 5), ["宽字", "宽字"]);
        assert_eq!(wrap_phrases("", 5), [""]);
        let rows = vec!["12345".to_string(), "12345".to_string()];
        assert_eq!(elide_rows(rows.clone(), 1, 5), ["1234…"]);
        assert_eq!(elide_rows(rows.clone(), 2, 5), rows);
    }
}

#[cfg(test)]
mod command_tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use leg_ui_client::{SessionInterface, StreamEvent, TurnOutcome};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::commands::COMMANDS;
    use super::image_draft_tests::{Fixture, fixture, key};
    use super::{
        ADD_DIR_USAGE, App, InfoDialog, MODEL_USAGE, ModelSource, PaletteAction, ProviderState,
        Screen, TranscriptTurn, TurnStatus, configured_model, draw_terminal,
    };

    pub(super) fn screen(app: &mut App, columns: u16) -> String {
        app.set_terminal_size(columns, 24);
        let mut terminal =
            Terminal::new(TestBackend::new(columns, 24)).expect("test terminal opens");
        draw_terminal(&mut terminal, app).expect("headless draw succeeds");
        let buffer = terminal.backend().buffer();
        (0..24)
            .map(|row| {
                (0..columns)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The screen with its wrapped rows joined.
    fn flat(app: &mut App, columns: u16) -> String {
        screen(app, columns)
            .replace(['│', '─', '┌', '┐', '└', '┘'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub(super) fn type_text(app: &mut App, text: &str) {
        for character in text.chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
    }

    fn enter(app: &mut App, text: &str) {
        type_text(app, text);
        app.handle_key(key(KeyCode::Enter));
    }

    fn turn(answer: &str) -> TranscriptTurn {
        let mut turn = TranscriptTurn::new("question");
        turn.observe(&StreamEvent::TextDelta {
            seq: 0,
            round_index: 0,
            block_index: 0,
            text: answer.to_string(),
        });
        turn
    }

    /// An app whose sends reach the catalog and then fail, so that a send is
    /// seen as `start_error` and no `leg` runs.
    pub(super) fn unstartable(name: &str) -> Fixture {
        let mut fixture = fixture(name);
        let missing = fixture.workspace.join("no-such-leg");
        fixture.app.catalog = super::SessionCatalog::open(super::SessionCatalogConfig {
            leg_bin: Some(missing.clone()),
            supervisor_bin: Some(missing),
            state_dir: Some(fixture.app.catalog.state_dir().to_path_buf()),
        })
        .expect("the catalog opens again");
        fixture
    }

    pub(super) fn assert_not_sent(app: &App) {
        assert!(app.transcript.is_empty() && app.start_error.is_none());
        assert!(!app.turn_status.is_active());
    }

    #[test]
    fn a_slash_in_an_empty_composer_lists_every_command() {
        let mut fixture = fixture("command-list");
        let app = &mut fixture.app;
        type_text(app, "/");
        for columns in [80, 48] {
            let shown = screen(app, columns);
            for command in &COMMANDS {
                let name = format!("{} {}", command.name, command.argument);
                let row = format!("{name:<16} {}", command.summary);
                assert!(shown.contains(&row), "{row:?} is not in\n{shown}");
            }
            for text in [
                "> /new",
                "Composer (Enter send)",
                "↑/↓ move · Tab complete · Enter run · Esc close",
            ] {
                assert!(shown.contains(text), "{text:?} is not in\n{shown}");
            }
            for alias in ["/clear", "/exit"] {
                assert!(!shown.contains(alias), "{alias} in\n{shown}");
            }
        }

        // A slash that is not the first character is text.
        app.handle_key(key(KeyCode::Esc));
        app.composer.set_text("a".to_string());
        type_text(app, "/");
        assert_eq!(app.command_list, None);
    }

    #[test]
    fn letters_filter_the_list_and_the_keys_choose() {
        let mut fixture = fixture("command-keys");
        let app = &mut fixture.app;
        type_text(app, "/re");
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.command_list, Some(0));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        let shown = screen(app, 48);
        assert!(shown.contains("> /rename"), "{shown}");
        assert!(!shown.contains("/status"), "{shown}");

        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.composer.text(), "/rename");
        assert_eq!(app.command_list, Some(0));

        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(app.composer.text(), "/renam");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.command_list, None);
        assert_eq!(app.composer.text(), "/renam");
        type_text(app, "e");
        assert_eq!(app.command_list, None, "Esc closes it for this text");

        app.composer.clear();
        type_text(app, "/tmp");
        assert!(screen(app, 48).contains("No command matches."));
        type_text(app, "/x");
        assert_eq!(app.command_list, None, "a path is not a command");

        // Without a workspace a bare W opens the workspace form, not here.
        app.composer.clear();
        app.workspace = None;
        type_text(app, "/new");
        assert!(app.screen == Screen::Conversation);
        assert_eq!(app.composer.text(), "/new");
    }

    #[test]
    fn every_command_runs_from_the_list() {
        for (row, command) in COMMANDS.iter().enumerate() {
            let mut fixture = fixture(&format!("command-run-{row}"));
            let app = &mut fixture.app;
            app.transcript.push(turn("the answer"));
            let session = app.state_key.clone();
            type_text(app, "/");
            for _ in 0..row {
                app.handle_key(key(KeyCode::Down));
            }
            app.handle_key(key(KeyCode::Enter));
            let ran = match command.name {
                "/new" => app.state_key != session && app.screen == Screen::Conversation,
                "/resume" => app.screen == Screen::SessionPicker,
                "/rename" => app.screen == Screen::Rename,
                "/status" => app.info == Some(InfoDialog::Status),
                "/model" => app.info == Some(InfoDialog::Model),
                "/copy" => app.copy_text.as_deref() == Some("the answer"),
                "/export" => app.screen == Screen::Export,
                "/settings" => app.screen == Screen::ProviderSettings,
                "/add-dir" => app.status == ADD_DIR_USAGE,
                "/help" => app.show_help,
                "/quit" => app.quit,
                other => panic!("{other} has no check"),
            };
            assert!(ran, "{} did not run: {}", command.name, app.status);
            let left = if command.name == "/add-dir" {
                "/add-dir "
            } else {
                ""
            };
            assert_eq!(app.composer.text(), left, "{}", command.name);
            assert_eq!(app.command_list, None);
        }
    }

    #[test]
    fn a_path_after_add_dir_from_the_list_adds_the_folder() {
        let mut fixture = fixture("command-add-dir");
        std::fs::create_dir(fixture.workspace.join("extra")).unwrap();
        let app = &mut fixture.app;
        enter(app, "/add");
        enter(app, "extra");
        assert!(app.status.starts_with("Added directory"), "{}", app.status);
        assert_eq!(app.additional_directories.len(), 1);
    }

    #[test]
    fn the_other_names_work_and_the_left_draft_is_empty() {
        let mut fixture = fixture("command-aliases");
        let app = &mut fixture.app;
        let first = app.state_key.clone();
        enter(app, "/clear");
        assert_ne!(app.state_key, first);
        assert_eq!(app.views[&first].composer.text(), "");
        let saved = app.catalog.get(&first).expect("the first session loads");
        assert_eq!(
            saved
                .drafts
                .get(&SessionInterface::Tui)
                .map_or("", |text| text),
            ""
        );
        enter(app, "/exit");
        assert!(app.quit);
    }

    #[test]
    fn an_unknown_command_is_named_and_not_sent() {
        let mut fixture = unstartable("command-unknown");
        let app = &mut fixture.app;
        // The detail of a failed turn does not hide the message.
        app.terminal_detail = Some("an earlier failure".to_string());
        for columns in [80, 48] {
            for paste in [false, true] {
                app.composer.clear();
                if paste {
                    app.handle_paste("/hepl");
                    app.handle_key(key(KeyCode::Enter));
                } else {
                    enter(app, "/hepl");
                }
                let shown = flat(app, columns);
                assert!(
                    shown.contains(
                        "Unknown command /hepl: not sent. / on an empty line lists the commands."
                    ),
                    "{shown}"
                );
                assert_eq!(app.composer.text(), "/hepl");
                assert_not_sent(app);
            }
        }
        app.composer.clear();
        enter(app, "/a-very-long-command-name with text");
        assert!(
            screen(app, 80)
                .contains("/a-very-long-…: not sent. / on an empty line lists the commands."),
            "{}",
            app.status
        );
    }

    #[test]
    fn a_command_with_other_text_says_why_it_did_not_run() {
        let mut fixture = unstartable("command-argument");
        let app = &mut fixture.app;
        enter(app, "/help me");
        assert!(flat(app, 48).contains("/help takes no other text: not sent."));
        assert_eq!(app.composer.text(), "/help me");
        assert!(!app.show_help);
        assert_not_sent(app);
    }

    #[test]
    fn prompts_that_start_with_a_slash_are_sent_unchanged() {
        for (index, prompt) in ["/tmp/x.md", "/home/a do this", "/help\nme", "/hepl\n"]
            .into_iter()
            .enumerate()
        {
            for paste in [false, true] {
                let mut fixture = unstartable(&format!("command-prompt-{index}-{paste}"));
                let app = &mut fixture.app;
                if paste {
                    app.handle_paste(prompt);
                    assert_eq!(app.command_list, None);
                } else {
                    for (line, text) in prompt.split('\n').enumerate() {
                        if line > 0 {
                            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
                        }
                        type_text(app, text);
                    }
                }
                app.handle_key(key(KeyCode::Enter));
                assert!(app.start_error.is_some(), "{prompt:?} was not sent");
                let id = app.current_record_id().unwrap().to_string();
                let sent = app.catalog.get(&id).expect("the session loads").drafts;
                assert_eq!(sent.get(&SessionInterface::Tui).unwrap(), prompt);
            }
        }
    }

    #[test]
    fn a_paste_never_opens_the_list_and_closes_an_open_one() {
        let mut fixture = fixture("command-paste");
        let app = &mut fixture.app;
        for pasted in ["/", "/help"] {
            app.composer.clear();
            app.handle_paste(pasted);
            assert_eq!(app.command_list, None);
        }
        app.composer.clear();
        type_text(app, "/");
        assert_eq!(app.command_list, Some(0));
        app.handle_paste("help");
        assert_eq!(app.command_list, None);
        app.handle_key(key(KeyCode::Enter));
        assert!(app.show_help, "a pasted command still runs");
    }

    #[test]
    fn commands_during_a_turn_do_what_the_palette_does() {
        let mut fixture = fixture("command-busy");
        std::fs::create_dir(fixture.workspace.join("extra")).unwrap();
        let app = &mut fixture.app;
        app.transcript.push(turn("finished answer"));
        app.transcript.push(turn("half of an ans"));
        app.turn_status = TurnStatus::Running;

        enter(app, "/status");
        assert_eq!(app.info, Some(InfoDialog::Status));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.info, None);
        enter(app, "/help");
        assert!(app.show_help);
        app.handle_key(key(KeyCode::Esc));
        enter(app, "/copy");
        assert_eq!(app.copy_text.as_deref(), Some("finished answer"));
        app.screen = Screen::Conversation;
        enter(app, "/add-dir extra");
        assert_eq!(app.additional_directories.len(), 1);

        for (command, action) in [
            ("/rename", PaletteAction::Rename),
            ("/quit", PaletteAction::Exit),
        ] {
            enter(app, command);
            assert_eq!(app.status, app.action_disabled_reason(action).unwrap());
            assert_eq!(app.composer.text(), command);
            assert!(screen(app, 80).contains(&app.status.clone()));
            assert!(app.screen == Screen::Conversation && !app.quit);
            app.composer.clear();
        }
        for (command, opened) in [
            ("/export", Screen::Export),
            ("/resume", Screen::SessionPicker),
            ("/settings", Screen::ProviderSettings),
        ] {
            enter(app, command);
            assert!(app.screen == opened, "{command}: {}", app.status);
            app.screen = Screen::Conversation;
        }
        let running = app.state_key.clone();
        enter(app, "/new");
        assert_ne!(app.state_key, running);
        assert!(app.views[&running].turn_status.is_active());
    }

    #[test]
    fn copy_without_a_finished_answer_says_so() {
        let mut fixture = fixture("command-copy-none");
        let app = &mut fixture.app;
        enter(app, "/copy");
        assert_eq!(app.status, "No answer to copy yet.");
        assert_eq!(app.composer.text(), "/copy");
        assert_eq!(app.copy_text, None);
    }

    #[test]
    fn status_shows_the_settings_and_the_whole_folders() {
        let mut fixture = fixture("command-status");
        let app = &mut fixture.app;
        let folder = "/work/".to_string() + &"deep/".repeat(12) + "the-end";
        app.workspace = Some(folder.clone().into());
        app.additional_directories = vec!["/work/first".into(), "/work/second".into()];
        app.provider_state = ProviderState::with(|_| None);
        app.provider_state.environment_decides = true;
        app.provider = "openai-responses".to_string();
        app.model = "openai-responses/gpt-6.2-sol".to_string();
        let id = app.current_record_id().unwrap().to_string();
        enter(app, "/status");
        for columns in [80, 48] {
            let shown = flat(app, columns);
            for text in [
                "Provider: openai-responses",
                "Model: openai-responses/gpt-6.2-sol",
                "Added folders: 2 /work/first /work/second Esc close",
            ] {
                assert!(shown.contains(text), "{text:?} is not in {shown}");
            }
            let joined = shown.replace(' ', "");
            assert!(joined.contains(&format!("Session:{id}")), "{shown}");
            assert!(joined.contains(&format!("Folder:{folder}")), "{shown}");
        }

        // Folders that do not fit leave the hint on the screen.
        app.additional_directories = vec!["/work/folder".into(); 40];
        let shown = flat(app, 48);
        assert!(shown.contains("… Esc close"), "{shown}");
        assert!(shown.contains("Added folders: 40"), "{shown}");

        // The text pasted under the overlay does not reach the draft.
        app.handle_paste("lost");
        assert_eq!(app.composer.text(), "");
    }

    #[test]
    fn status_before_the_first_turn_shows_the_saved_settings() {
        let mut fixture = fixture("command-status-first");
        let app = &mut fixture.app;
        let config = fixture.workspace.join("config");
        app.provider_state = ProviderState::with(|name| {
            (name == "XDG_CONFIG_HOME" || name == "APPDATA").then(|| config.display().to_string())
        });
        let path = app.provider_state.path.clone().expect("a folder resolves");
        let mut draft = super::ProviderDraft::default();
        draft.next_provider();
        for character in "not-a-real-key".chars() {
            draft.push(super::ProviderField::ApiKey, character);
        }
        super::provider_settings::save(&draft, None, Some(&path)).expect("the settings are saved");
        enter(app, "/status");
        let shown = flat(app, 80);
        assert!(shown.contains("Provider: openai-responses"), "{shown}");
        assert!(!shown.contains("not-a-real-key"), "{shown}");
    }

    /// The stored choice of the session in view.
    fn stored_model(app: &App) -> Option<String> {
        let id = app.current_record_id().expect("the view has a record");
        app.catalog.get(id).expect("the session loads").model
    }

    #[test]
    fn model_sets_this_conversation_only_and_stays_after_a_restart() {
        let mut fixture = fixture("command-model");
        let app = &mut fixture.app;
        let before = app.configured_model();
        let first = app.current_record_id().unwrap().to_string();
        enter(app, "/model vendor/model-x");
        assert_eq!(app.composer.text(), "");
        assert_eq!(stored_model(app).as_deref(), Some("vendor/model-x"));
        assert_not_sent(app);
        for columns in [80, 48] {
            let shown = screen(app, columns);
            let status = shown.lines().last().unwrap();
            assert!(status.contains("model: vendor/model-x"), "{shown}");
            assert!(shown.contains("Model from this conversation: "), "{shown}");
        }

        enter(app, "/new");
        assert_eq!(stored_model(app), None);
        assert_eq!(app.configured_model(), before);
        assert!(!screen(app, 80).contains("vendor/model-x"));

        let session = app.catalog.get(&first).expect("the first session loads");
        app.view = super::ConversationState::from_catalog(&session);
        assert!(screen(app, 80).contains("model: vendor/model-x"));

        enter(app, "/model default");
        assert_eq!(stored_model(app), None);
        assert_eq!(app.configured_model(), before);
        assert_eq!(Some(app.model.clone()), before.0);
    }

    #[test]
    fn model_alone_shows_the_model_its_source_and_the_help() {
        let mut fixture = unstartable("command-model-show");
        let app = &mut fixture.app;
        enter(app, "/model model-x");
        // The list is open here, and Enter runs the command from it.
        enter(app, "/model");
        for columns in [80, 48] {
            let shown = flat(app, columns);
            assert!(
                shown.contains(
                    "Model: model-x From: this conversation /model <name> sets the model of this conversation. /model default removes that choice. Esc close"
                ),
                "{shown}"
            );
        }
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.info, None);
        assert_not_sent(app);

        type_text(app, "/mod");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.composer.text(), "/model ");
        assert_eq!(app.status, MODEL_USAGE);
    }

    #[test]
    fn model_during_a_turn_starts_with_the_next_one() {
        let mut fixture = fixture("command-model-busy");
        let app = &mut fixture.app;
        app.transcript.push(turn("half of an ans"));
        app.model = "anthropic/model-a".to_string();
        app.turn_status = TurnStatus::Running;
        enter(app, "/model model-x");
        assert_eq!(stored_model(app).as_deref(), Some("model-x"));
        for columns in [80, 48] {
            let shown = screen(app, columns);
            assert!(
                shown.contains("Starts with the next turn: model model-x"),
                "{shown}"
            );
        }
        assert_eq!(app.model, "anthropic/model-a");
        enter(app, "/model");
        assert!(flat(app, 48).contains("It starts with the next turn."));
        app.handle_key(key(KeyCode::Esc));

        app.context_left = Some(85);
        app.finish_turn(Ok(TurnOutcome::Succeeded {
            response: serde_json::json!({}),
            capped: false,
        }));
        assert_eq!(app.model, "model-x");
        assert_eq!(app.context_left, None);
        enter(app, "/model");
        assert!(!flat(app, 48).contains("It starts with the next turn."));
    }

    #[test]
    fn a_model_name_of_two_words_is_refused() {
        let mut fixture = unstartable("command-model-refused");
        let app = &mut fixture.app;
        enter(app, "/model model x");
        assert!(flat(app, 48).contains("A model name is one word. Usage: /model <name>"));
        assert_eq!(app.composer.text(), "/model model x");
        assert_eq!(stored_model(app), None);
        assert_not_sent(app);
    }

    #[test]
    fn the_model_comes_from_the_first_place_that_names_one() {
        let fixture = fixture("command-model-source");
        let config = fixture.workspace.join("config").display().to_string();
        let state = |environment: &[(&str, &str)]| {
            ProviderState::with(|name| {
                environment
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
                    .or_else(|| {
                        (name == "XDG_CONFIG_HOME" || name == "APPDATA").then(|| config.clone())
                    })
            })
        };
        let save = |provider: &str, model: Option<&str>| {
            leg_user_config::write_provider_file(
                &state(&[]).path.expect("a folder resolves"),
                &leg_user_config::ProviderSettings {
                    provider: provider.into(),
                    api_key: "not-a-real-key".into(),
                    base_url: None,
                    model: model.map(str::to_string),
                    context_window_tokens: None,
                },
            )
            .expect("the settings are saved");
        };
        let check = |chosen, environment: &[(&str, &str)], model: Option<&str>, source| {
            let found = configured_model(chosen, &state(environment), |name| {
                environment
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            });
            assert_eq!(found, (model.map(str::to_string), source));
        };
        save("openai-responses", Some("file-model"));
        let variable = ("LEG_MODEL", "variable-model");
        check(
            Some("chosen"),
            &[variable],
            Some("chosen"),
            ModelSource::Conversation,
        );
        check(
            None,
            &[variable],
            Some("variable-model"),
            ModelSource::Environment,
        );
        check(
            None,
            &[("LEG_MODEL", " ")],
            Some("file-model"),
            ModelSource::ProviderFile,
        );
        // A provider in the environment keeps leg from reading the file.
        check(
            None,
            &[("LEG_PROVIDER", "anthropic")],
            Some(leg_user_config::DEFAULT_MODEL),
            ModelSource::Default,
        );
        check(
            None,
            &[("LEG_PROVIDER", "openai-chat-completions")],
            None,
            ModelSource::Default,
        );
        save("openai-responses", None);
        check(
            None,
            &[],
            Some(leg_user_config::DEFAULT_OPENAI_MODEL),
            ModelSource::Default,
        );
    }

    #[test]
    fn a_failed_turn_with_text_still_has_an_answer() {
        let mut fixture = fixture("command-copy-failed");
        let app = &mut fixture.app;
        app.transcript.push(turn("as far as it got"));
        app.finish_turn(Ok(TurnOutcome::Failed {
            response: None,
            message: "broken".to_string(),
        }));
        enter(app, "/copy");
        assert_eq!(app.copy_text.as_deref(), Some("as far as it got"));
    }
}

#[cfg(test)]
mod provider_settings_tests {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use leg_ui_client::{SessionCatalog, SessionCatalogConfig};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::{
        App, PaletteAction, ProviderField, ProviderState, Screen, draw_terminal, failure_detail,
    };

    struct Root(PathBuf);

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn root(name: &str) -> Root {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "leg-tui-provider-{name}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("fixture root is created");
        Root(root)
    }

    fn config_folder(root: &Root) -> PathBuf {
        let path = root.0.join("config");
        std::fs::create_dir_all(&path).expect("config folder is created");
        path
    }

    /// The provider state of a machine whose per-user folder is `root` and
    /// whose environment names no provider settings.
    fn state(root: &Root) -> ProviderState {
        let config = config_folder(root);
        ProviderState::with(|name| match name {
            "XDG_CONFIG_HOME" | "APPDATA" => Some(config.display().to_string()),
            _ => None,
        })
    }

    /// The provider state of a machine whose environment names a credential.
    fn state_with_credential(root: &Root) -> ProviderState {
        let config = config_folder(root);
        ProviderState::with(|name| match name {
            "XDG_CONFIG_HOME" | "APPDATA" => Some(config.display().to_string()),
            "ANTHROPIC_API_KEY" => Some("sk-present-in-the-environment".to_string()),
            _ => None,
        })
    }

    fn open_app(root: &Root) -> App {
        let catalog = SessionCatalog::open(SessionCatalogConfig {
            state_dir: Some(root.0.join("state")),
            ..SessionCatalogConfig::default()
        })
        .expect("temporary test catalog opens");
        let mut app = App::new(catalog);
        app.use_color = false;
        app.warning_acknowledged = true;
        app.set_terminal_size(80, 24);
        app.provider_state = state(root);
        app
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_text(app: &mut App, text: &str) {
        for character in text.chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
    }

    /// Moves the focus to the row the person is typing in.
    fn focus_field(app: &mut App, field: ProviderField) {
        for _ in 0..8 {
            if app.provider_field == field {
                return;
            }
            app.handle_key(key(KeyCode::Tab));
        }
        assert!(app.provider_field == field);
    }

    /// Moves the focus to the API key row.
    fn focus_key(app: &mut App) {
        focus_field(app, ProviderField::ApiKey);
    }

    fn rendered(app: &mut App, columns: u16, rows: u16) -> String {
        app.set_terminal_size(columns, rows);
        let mut terminal =
            Terminal::new(TestBackend::new(columns, rows)).expect("test terminal opens");
        draw_terminal(&mut terminal, app).expect("headless draw succeeds");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|row| {
                (0..buffer.area.width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The text without its border and without spaces, so that a phrase the
    /// screen wrapped in two is still one phrase.
    fn folded(text: &str) -> String {
        text.chars()
            .filter(|character| !character.is_whitespace() && *character != '│')
            .collect()
    }

    #[test]
    fn the_setup_screen_shows_only_without_a_credential() {
        let root = root("setup");
        let mut app = open_app(&root);
        assert!(app.provider_state.needs_setup());
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        assert!(app.screen == Screen::ProviderSettings);

        let mut with_credential = open_app(&root);
        with_credential.provider_state = state_with_credential(&root);
        assert!(!with_credential.provider_state.needs_setup());
        with_credential.screen = Screen::Conversation;
        with_credential.begin_provider_setup();
        assert!(with_credential.screen == Screen::Conversation);
    }

    #[test]
    fn the_second_start_shows_no_setup_screen() {
        let root = root("second-start");
        let mut app = open_app(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        assert!(app.screen == Screen::ProviderSettings);
        focus_key(&mut app);
        type_text(&mut app, "sk-saved-once");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.screen == Screen::Conversation);

        let mut second = open_app(&root);
        second.screen = Screen::Conversation;
        second.begin_provider_setup();
        assert!(second.screen == Screen::Conversation);
    }

    #[test]
    fn a_too_small_terminal_leaves_the_provider_form_alone() {
        let root = root("too-small");
        let mut app = open_app(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        assert!(app.screen == Screen::ProviderSettings);
        focus_key(&mut app);
        type_text(&mut app, "sk-written");
        let provider = app.provider_draft.provider.id();
        let field = app.provider_field;

        // The window is too small, so the screen under the notice must not
        // act on the form.
        app.set_terminal_size(47, 24);
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Char('x')));
        app.handle_key(key(KeyCode::Enter));

        // The window grows again, and the form is as it was.
        app.set_terminal_size(80, 24);
        assert!(app.screen == Screen::ProviderSettings);
        assert_eq!(app.provider_draft.provider.id(), provider);
        assert_eq!(app.provider_field, field);
        assert_eq!(app.provider_draft.api_key, "sk-written");
        let path = app
            .provider_state
            .path
            .clone()
            .expect("the file has a path");
        assert!(
            !path.exists(),
            "the key was written while the screen was too small"
        );

        // Ctrl-C still acts as before.
        app.set_terminal_size(47, 24);
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit);
    }

    #[test]
    fn the_key_is_never_drawn() {
        let root = root("masked");
        let mut app = open_app(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        focus_key(&mut app);
        type_text(&mut app, "sk-never-on-screen");
        let screen = rendered(&mut app, 80, 24);
        assert!(!screen.contains("sk-never-on-screen"), "{screen}");
        assert!(screen.contains("•••••••••••••••••"), "{screen}");
        assert!(screen.contains("API key"), "{screen}");
    }

    #[test]
    fn an_empty_key_is_refused_and_nothing_is_written() {
        let root = root("empty-key");
        let mut app = open_app(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        focus_key(&mut app);
        app.handle_key(key(KeyCode::Enter));
        assert!(app.screen == Screen::ProviderSettings);
        assert!(
            app.provider_notice.contains("API key"),
            "{}",
            app.provider_notice
        );
        let path = app
            .provider_state
            .path
            .clone()
            .expect("the file has a path");
        assert!(!path.exists());
    }

    #[test]
    fn a_base_url_that_is_not_absolute_is_refused_and_nothing_is_written() {
        let root = root("bad-url");
        let mut app = open_app(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        focus_field(&mut app, ProviderField::BaseUrl);
        type_text(&mut app, "https:///v1");
        focus_key(&mut app);
        type_text(&mut app, "sk-refused");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.screen == Screen::ProviderSettings);
        assert!(
            app.provider_notice.contains("base URL"),
            "{}",
            app.provider_notice
        );
        let path = app
            .provider_state
            .path
            .clone()
            .expect("the file has a path");
        assert!(!path.exists());
    }

    #[test]
    fn a_key_pasted_right_after_the_start_is_saved() {
        let root = root("paste-first");
        let mut app = open_app(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        // The cursor starts on the key, so a key pasted at once is kept.
        assert!(app.provider_field == ProviderField::ApiKey);
        app.handle_paste("sk-pasted-first\n");
        app.handle_key(key(KeyCode::Enter));
        assert!(
            app.screen == Screen::Conversation,
            "{}",
            app.provider_notice
        );
        let path = app
            .provider_state
            .path
            .clone()
            .expect("the file has a path");
        let text = std::fs::read_to_string(&path).expect("the file was written");
        assert!(text.contains("\"api_key\": \"sk-pasted-first\""), "{text}");
    }

    #[test]
    fn a_pasted_key_with_a_line_end_around_it_is_saved_trimmed() {
        let root = root("pasted-key");
        let mut app = open_app(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        focus_key(&mut app);
        app.handle_paste(" sk-pasted-with-a-line-end\n");
        app.handle_key(key(KeyCode::Enter));
        assert!(
            app.screen == Screen::Conversation,
            "{}",
            app.provider_notice
        );
        let path = app
            .provider_state
            .path
            .clone()
            .expect("the file has a path");
        let text = std::fs::read_to_string(&path).expect("the file was written");
        assert!(
            text.contains("\"api_key\": \"sk-pasted-with-a-line-end\""),
            "{text}"
        );
    }

    #[test]
    fn a_provider_change_clears_the_refusal() {
        let root = root("provider-change");
        let mut app = open_app(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        type_text(&mut app, "sk-another-server");
        focus_field(&mut app, ProviderField::Model);
        type_text(&mut app, " ");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.screen == Screen::ProviderSettings);
        assert!(
            app.provider_notice.contains("needs a model"),
            "{}",
            app.provider_notice
        );

        // Another server needs a model; going back to OpenAI takes the
        // message of that refused save away.
        app.handle_key(key(KeyCode::Up));
        assert!(app.provider_notice.is_empty(), "{}", app.provider_notice);
        let screen = rendered(&mut app, 80, 24);
        assert!(!screen.contains("needs a model"), "{screen}");
    }

    #[test]
    fn a_broken_provider_file_shows_its_error() {
        let root = root("broken-file");
        let mut app = open_app(&root);
        let path = app
            .provider_state
            .path
            .clone()
            .expect("the file has a path");
        std::fs::create_dir_all(path.parent().expect("the file has a folder"))
            .expect("the config folder is created");
        std::fs::write(&path, "{ not json").expect("the broken file is written");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("the file is private");
        }
        app.provider_state = state(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        assert!(app.screen == Screen::ProviderSettings);
        let read_error = app
            .provider_state
            .read_error()
            .expect("the file could not be read")
            .to_string();
        let screen = rendered(&mut app, 80, 24);
        assert!(folded(&screen).contains(&folded(&read_error)), "{screen}");
        assert!(folded(&screen).contains("provider.json"), "{screen}");
    }

    #[test]
    #[cfg(unix)]
    fn a_provider_file_other_users_can_read_shows_its_error() {
        let root = root("shared-file");
        let mut app = open_app(&root);
        let path = app
            .provider_state
            .path
            .clone()
            .expect("the file has a path");
        std::fs::create_dir_all(path.parent().expect("the file has a folder"))
            .expect("the config folder is created");
        std::fs::write(&path, "{}").expect("the file is written");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
                .expect("the file is shared");
        }
        app.provider_state = state(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        let read_error = app
            .provider_state
            .read_error()
            .expect("the file could not be read")
            .to_string();
        let screen = rendered(&mut app, 80, 24);
        assert!(folded(&screen).contains(&folded(&read_error)), "{screen}");
        assert!(folded(&screen).contains("chmod600"), "{screen}");
    }

    #[test]
    fn a_failed_save_shows_the_path_and_the_reason_and_keeps_the_values() {
        let root = root("failed-save");
        let mut app = open_app(&root);
        // A file where the folder belongs makes the save fail.
        let blocker = root.0.join("blocker");
        std::fs::write(&blocker, "not a folder").expect("the blocker is written");
        app.provider_state.path = Some(blocker.join("leg").join("provider.json"));
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        focus_key(&mut app);
        type_text(&mut app, "sk-kept-after-a-failed-save");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.screen == Screen::ProviderSettings);
        assert!(
            app.provider_notice.contains("provider.json"),
            "{}",
            app.provider_notice
        );
        assert_eq!(app.provider_draft.api_key, "sk-kept-after-a-failed-save");
        let screen = rendered(&mut app, 80, 24);
        assert!(!screen.contains("sk-kept-after-a-failed-save"), "{screen}");
    }

    #[test]
    fn the_palette_screen_holds_the_saved_values_without_the_key() {
        let root = root("saved-values");
        let mut app = open_app(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        focus_field(&mut app, ProviderField::BaseUrl);
        type_text(&mut app, "https://proxy.example");
        focus_field(&mut app, ProviderField::Model);
        type_text(&mut app, "some-model");
        focus_key(&mut app);
        type_text(&mut app, "sk-saved-value");
        app.handle_key(key(KeyCode::Enter));
        assert!(
            app.screen == Screen::Conversation,
            "{}",
            app.provider_notice
        );
        // The typed key leaves the draft with the screen.
        assert!(app.provider_draft.api_key.is_empty());

        let mut second = open_app(&root);
        second.screen = Screen::Conversation;
        second.invoke_palette_action(PaletteAction::ProviderSettings);
        assert!(second.screen == Screen::ProviderSettings);
        assert_eq!(second.provider_draft.base_url, "https://proxy.example");
        assert_eq!(second.provider_draft.model, "some-model");
        assert!(second.provider_draft.api_key.is_empty());
        // The row says that a key is there without showing it.
        let screen = rendered(&mut second, 80, 24);
        assert!(screen.contains("(saved)"), "{screen}");
        assert!(!screen.contains("sk-saved-value"), "{screen}");
    }

    #[test]
    fn the_palette_screen_reads_the_file_again() {
        let root = root("refresh");
        let mut app = open_app(&root);
        let path = app
            .provider_state
            .path
            .clone()
            .expect("the file has a path");
        std::fs::create_dir_all(path.parent().expect("the file has a folder"))
            .expect("the config folder is created");
        std::fs::write(
            &path,
            "{\"provider\":\"anthropic\",\"api_key\":\"sk-old\",\"model\":\"edited-model\"}",
        )
        .expect("the file is written");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("the file is private");
        }
        // The app was built before the file was written.
        app.screen = Screen::Conversation;
        app.invoke_palette_action(PaletteAction::ProviderSettings);
        assert!(app.screen == Screen::ProviderSettings);
        assert_eq!(app.provider_draft.model, "edited-model");
    }

    #[test]
    fn a_refusal_and_a_read_error_stay_on_the_screen() {
        let root = root("refusal");
        let mut app = open_app(&root);
        // A file where the folder belongs makes the save fail.
        let blocker = root.0.join("blocker");
        std::fs::write(&blocker, "not a folder").expect("the blocker is written");
        let path = blocker.join("leg").join("provider.json");
        app.provider_state.path = Some(path.clone());
        app.provider_state.saved = Err(format!(
            "provider file {} holds an API key and other users can access it; run: chmod 600 '{}'",
            path.display(),
            path.display()
        ));
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        focus_key(&mut app);
        type_text(&mut app, "sk-kept-after-a-failed-save");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.screen == Screen::ProviderSettings);
        let notice = app.provider_notice.clone();
        let read_error = app
            .provider_state
            .read_error()
            .expect("the file could not be read")
            .to_string();
        for (columns, rows) in [(48, 24), (80, 24)] {
            let screen = rendered(&mut app, columns, rows);
            let text = folded(&screen);
            assert!(
                text.contains(&folded(&notice)),
                "the reason must be on the screen: {columns}x{rows}: {screen}"
            );
            assert!(
                text.contains(&folded(&read_error)),
                "the read error must be on the screen: {columns}x{rows}: {screen}"
            );
            assert!(
                text.contains(&folded(&path.display().to_string())),
                "the path must be on the screen: {columns}x{rows}: {screen}"
            );
            assert!(
                text.contains("Entersaves"),
                "the hint must be on the screen: {columns}x{rows}: {screen}"
            );
            assert!(
                !screen.contains("sk-kept-after-a-failed-save"),
                "{columns}x{rows}: {screen}"
            );
        }
    }

    #[test]
    fn the_screen_fits_the_three_sizes() {
        let root = root("sizes");
        let mut app = open_app(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        focus_key(&mut app);
        type_text(&mut app, "sk-sized");
        for (columns, rows) in [(48, 24), (80, 24), (120, 40)] {
            let screen = rendered(&mut app, columns, rows);
            assert!(
                screen.contains("Provider settings"),
                "{columns}x{rows}: {screen}"
            );
            assert!(screen.contains("Base URL"), "{columns}x{rows}: {screen}");
            assert!(screen.contains("Enter saves"), "{columns}x{rows}: {screen}");
            assert!(!screen.contains("sk-sized"), "{columns}x{rows}: {screen}");
        }
    }

    #[test]
    fn one_press_of_down_selects_openai() {
        let root = root("down");
        let mut app = open_app(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        app.handle_key(key(KeyCode::Down));
        let screen = rendered(&mut app, 80, 24);
        assert!(screen.contains("Provider   OpenAI "), "{screen}");
        type_text(&mut app, "sk-openai-only");
        app.handle_key(key(KeyCode::Enter));
        assert!(
            app.screen == Screen::Conversation,
            "{}",
            app.provider_notice
        );
        let saved = app
            .provider_state
            .saved_settings()
            .expect("the settings were saved");
        assert_eq!(saved.provider, "openai-responses");
        assert_eq!(saved.model, None);
    }

    #[test]
    fn another_server_without_a_model_is_refused_and_nothing_is_written() {
        let root = root("no-model");
        let mut app = open_app(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        type_text(&mut app, "sk-another-server");
        focus_field(&mut app, ProviderField::Model);
        type_text(&mut app, " ");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.screen == Screen::ProviderSettings);
        for (columns, rows) in [(48, 24), (80, 24)] {
            let screen = rendered(&mut app, columns, rows);
            assert!(
                folded(&screen).contains("Anotherserverneedsamodel"),
                "{columns}x{rows}: {screen}"
            );
        }
        let path = app
            .provider_state
            .path
            .clone()
            .expect("the file has a path");
        assert!(!path.exists());

        type_text(&mut app, "their-model");
        app.handle_key(key(KeyCode::Enter));
        assert!(
            app.screen == Screen::Conversation,
            "{}",
            app.provider_notice
        );
        assert!(path.exists());
    }

    #[test]
    fn a_narrow_screen_names_the_keys_that_change_the_provider() {
        let root = root("narrow-provider");
        let mut app = open_app(&root);
        app.screen = Screen::Conversation;
        app.begin_provider_setup();
        focus_field(&mut app, ProviderField::Provider);
        for label in ["Anthropic", "OpenAI", "Another server"] {
            let screen = rendered(&mut app, 48, 24);
            for text in [
                format!("Provider   {label}▏ · ↑/↓ changes it").as_str(),
                "Base URL",
                "Model",
                "API key",
                "Enter saves · Esc leaves · Tab next field",
            ] {
                assert!(screen.contains(text), "{text}: {screen}");
            }
            app.handle_key(key(KeyCode::Down));
        }
    }

    #[test]
    fn the_palette_entry_opens_the_screen_with_the_saved_values() {
        let root = root("palette");
        let mut app = open_app(&root);
        app.screen = Screen::Conversation;
        app.invoke_palette_action(PaletteAction::ProviderSettings);
        assert!(app.screen == Screen::ProviderSettings);
        assert_eq!(app.provider_draft.base_url, "");
        assert!(app.provider_draft.api_key.is_empty());

        let mut with_environment = open_app(&root);
        with_environment.provider_state = state_with_credential(&root);
        with_environment.screen = Screen::Conversation;
        with_environment.invoke_palette_action(PaletteAction::ProviderSettings);
        assert!(with_environment.screen == Screen::ProviderSettings);
        let screen = rendered(&mut with_environment, 80, 24);
        assert!(
            folded(&screen).contains("notinusenow"),
            "the screen must say the file is not in use: {screen}"
        );
    }

    #[test]
    fn a_rejected_key_names_the_provider_settings() {
        let detail = failure_detail("authentication error: Incorrect key");
        assert!(detail.contains("Provider settings"), "{detail}");
        assert!(detail.contains("Incorrect key"), "{detail}");
        let other = failure_detail("rate limited: slow down");
        assert_eq!(other, "rate limited: slow down");
    }
}

#[cfg(test)]
mod composer_key_tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use leg_ui_client::TurnOutcome;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;

    use super::image_draft_tests::{fixture, key, write_retryable_trail};
    use super::{
        App, ConversationState, ESC_STOPS_TURN, InfoDialog, Screen, TranscriptTurn, TurnMessage,
        TurnStatus, draw_terminal,
    };

    const NO_STOP_CONTROL: &str = "Active turn has no Stop control";

    fn rows(app: &mut App, columns: u16) -> Vec<String> {
        app.set_terminal_size(columns, 24);
        let mut terminal =
            Terminal::new(TestBackend::new(columns, 24)).expect("test terminal opens");
        draw_terminal(&mut terminal, app).expect("headless draw succeeds");
        let buffer = terminal.backend().buffer();
        (0..24)
            .map(|row| {
                (0..columns)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key(key(code));
    }

    fn type_text(app: &mut App, text: &str) {
        for character in text.chars() {
            press(app, KeyCode::Char(character));
        }
    }

    fn send(app: &mut App, prompts: &[&str]) {
        for prompt in prompts {
            app.transcript.push(TranscriptTurn::new(prompt));
        }
    }

    /// The composer text after each key.
    fn shown(app: &mut App, keys: &[KeyCode]) -> Vec<String> {
        keys.iter()
            .map(|code| {
                press(app, *code);
                app.composer.text().to_string()
            })
            .collect()
    }

    use KeyCode::{Down, Esc, Up};

    #[test]
    fn up_and_down_walk_through_the_prompts() {
        let mut fixture = fixture("recall");
        let app = &mut fixture.app;
        send(app, &["one", "two\nof three\nrows", "two\nof three\nrows"]);

        // A repeated prompt counts once, and several rows do not hold the keys.
        assert_eq!(
            shown(app, &[Up, Up, Up, Down, Down, Down]),
            [
                "two\nof three\nrows",
                "one",
                "one",
                "two\nof three\nrows",
                "",
                ""
            ]
        );
    }

    #[test]
    fn prompts_come_back_after_the_conversation_is_reopened() {
        let mut fixture = fixture("recall-reopened");
        let app = &mut fixture.app;
        let id = "recall-session";
        write_retryable_trail(app, id, "first of the trail", Some("connection"));
        let path = app.catalog.sessions_dir().join(format!("{id}.jsonl"));
        let mut trail = std::fs::read_to_string(&path).unwrap();
        trail.push_str(
            &(json!({
                "schema": "baton.exchange/v1",
                "event": "request",
                "ts_ms": 4,
                "model": "m",
                "base_url": "local",
                "prompt": "second of the trail",
                "session_id": id,
                "turn_index": 1
            })
            .to_string()
                + "\n"),
        );
        std::fs::write(path, trail).unwrap();
        app.refresh_sessions();
        assert!(app.open_session(id, None, None));

        assert_eq!(
            shown(app, &[Up, Up, Down, Down]),
            [
                "second of the trail",
                "first of the trail",
                "second of the trail",
                ""
            ]
        );
    }

    #[test]
    fn an_edited_draft_is_never_replaced() {
        let mut fixture = fixture("recall-edited");
        let app = &mut fixture.app;
        send(app, &["one", "two"]);

        type_text(app, "draft");
        assert_eq!(shown(app, &[Up, Down]), ["draft", "draft"]);
        app.composer.clear();
        press(app, Up);
        type_text(app, "!");
        assert_eq!(shown(app, &[Up, Down]), ["two!", "two!"]);
        // Taking the edit back makes it the prompt of the history again.
        press(app, KeyCode::Backspace);
        assert_eq!(shown(app, &[Up]), ["one"]);
    }

    #[test]
    fn a_draft_with_an_image_is_never_replaced() {
        let mut fixture = fixture("recall-image");
        let app = &mut fixture.app;
        let marker = super::attachments::image_marker(0).unwrap();
        app.transcript.push(
            TranscriptTurn::new("look [image: image/png · 8 B]")
                .with_prompt_text(&format!("look {marker}")),
        );
        assert_eq!(shown(app, &[Up, Down]), ["look ", ""]);

        app.composer.insert_image_marker(marker);
        assert_eq!(shown(app, &[Up]), [marker.to_string()]);
    }

    #[test]
    fn up_goes_on_from_the_prompt_a_stopped_turn_put_back() {
        let mut fixture = fixture("recall-stopped");
        let app = &mut fixture.app;
        send(app, &["one", "two"]);
        app.turn_status = TurnStatus::Running;
        app.active_prompt = Some("two".to_string());
        // Looking through the prompts and back is not an edit.
        assert_eq!(shown(app, &[Up, Down]), ["two", ""]);
        app.finish_turn(Ok(TurnOutcome::Stopped { response: None }));
        assert_eq!(app.composer.text(), "two");
        assert_eq!(shown(app, &[Up, Down, Down]), ["one", "two", ""]);
    }

    #[test]
    fn a_prompt_recalled_during_a_turn_stays_when_the_turn_stops() {
        let mut fixture = fixture("recall-running");
        let app = &mut fixture.app;
        send(app, &["one", "two"]);
        app.turn_status = TurnStatus::Running;
        app.active_prompt = Some("two".to_string());
        assert_eq!(shown(app, &[Up, Up]), ["two", "one"]);
        app.finish_turn(Ok(TurnOutcome::Stopped { response: None }));
        assert_eq!(app.composer.text(), "one");
    }

    #[test]
    fn up_and_down_move_between_the_lines_of_a_draft() {
        let mut fixture = fixture("draft-lines");
        let app = &mut fixture.app;
        send(app, &["one"]);
        app.handle_paste("first line\nab\nthird line");
        let after_cursor = |app: &App| app.composer.text()[app.composer.cursor()..].to_string();
        for _ in 0..4 {
            press(app, KeyCode::Left);
        }

        press(app, Up);
        assert_eq!(after_cursor(app), "\nthird line");
        press(app, Up);
        assert_eq!(after_cursor(app), "line\nab\nthird line");
        press(app, Up);
        assert_eq!(after_cursor(app), "line\nab\nthird line");
        press(app, Down);
        press(app, Down);
        assert_eq!(after_cursor(app), "line");
        press(app, Down);
        assert_eq!(app.composer.text(), "first line\nab\nthird line");
    }

    #[test]
    fn rows_of_a_moved_recalled_prompt_come_before_the_next_prompt() {
        let mut fixture = fixture("recalled-lines");
        let app = &mut fixture.app;
        send(app, &["one", "two\nrows"]);
        assert_eq!(shown(app, &[Up]), ["two\nrows"]);
        press(app, KeyCode::Left);
        assert_eq!(shown(app, &[Up, Up]), ["two\nrows", "one"]);
    }

    #[test]
    fn a_question_mark_opens_the_help_only_in_an_empty_composer() {
        let mut fixture = fixture("question-mark");
        let app = &mut fixture.app;
        for close in [KeyCode::Char('?'), Esc, KeyCode::F(1)] {
            app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT));
            assert!(app.show_help);
            press(app, close);
            assert!(!app.show_help, "{close:?}");
            assert_eq!(app.composer.text(), "");
        }

        type_text(app, "why?");
        assert!(!app.show_help);
        assert_eq!(app.composer.text(), "why?");

        app.composer.clear();
        app.handle_paste("?");
        assert!(!app.show_help);
        assert_eq!(app.composer.text(), "?");
    }

    #[test]
    fn esc_closes_what_is_open_before_it_stops_the_turn() {
        let mut fixture = fixture("esc-order");
        let app = &mut fixture.app;
        send(app, &["one"]);
        app.turn_status = TurnStatus::Running;

        for open in [KeyCode::F(1), KeyCode::F(2), KeyCode::F(4)] {
            press(app, open);
            assert!(!app.esc_stops_turn(), "{open:?}");
            app.status.clear();
            press(app, Esc);
            assert!(!app.show_help && app.palette.is_none() && !app.inspector_open);
            assert_ne!(app.status, NO_STOP_CONTROL, "{open:?}");
            assert_eq!(app.turn_status, TurnStatus::Running);
        }

        // The command list, `/status` and `/model` are opened from the composer.
        for (keys, info) in [
            ("/", None),
            ("/status\n", Some(InfoDialog::Status)),
            ("/model\n", Some(InfoDialog::Model)),
        ] {
            for key in keys.chars() {
                press(
                    app,
                    if key == '\n' {
                        KeyCode::Enter
                    } else {
                        KeyCode::Char(key)
                    },
                );
            }
            assert_eq!(app.command_list.is_some(), info.is_none());
            assert_eq!(app.info, info);
            assert!(!app.esc_stops_turn(), "{keys:?}");
            for columns in [80, 48] {
                let last = rows(app, columns).pop().unwrap();
                assert!(!last.contains(ESC_STOPS_TURN), "{columns} {keys:?}: {last}");
            }
            app.status.clear();
            press(app, Esc);
            assert!(app.command_list.is_none() && app.info.is_none());
            assert_ne!(app.status, NO_STOP_CONTROL, "{keys:?}");
            assert_eq!(app.turn_status, TurnStatus::Running);
            app.composer.clear();
        }

        // Nothing is open: Esc reaches the stop, which this view has no handle for.
        press(app, Esc);
        assert_eq!(app.status, NO_STOP_CONTROL);

        app.turn_status = TurnStatus::Stopping;
        app.status.clear();
        press(app, Esc);
        assert_eq!(app.turn_status, TurnStatus::Stopping);
        assert_eq!(app.status, "");
        assert!(!app.quit);
    }

    #[test]
    fn up_and_down_belong_to_the_open_command_list() {
        let mut fixture = fixture("list-keys");
        let app = &mut fixture.app;
        send(app, &["one", "two"]);
        type_text(app, "/");
        assert_eq!(shown(app, &[Down, Up]), ["/", "/"]);
        press(app, Down);
        assert_eq!(app.command_list, Some(1));
        press(app, Esc);
        app.composer.clear();
        assert_eq!(shown(app, &[Up]), ["two"]);
        assert_eq!(app.command_list, None);
    }

    #[test]
    fn esc_after_the_turn_ended_changes_nothing() {
        let mut fixture = fixture("esc-ended");
        let app = &mut fixture.app;
        send(app, &["one"]);
        app.turn_status = TurnStatus::Running;
        let owner = app.state_key.clone();
        app.turn_tx
            .send(TurnMessage::Finished {
                owner,
                result: Ok(TurnOutcome::Succeeded {
                    response: json!({"kind": "response", "body": "done"}),
                    capped: false,
                }),
            })
            .unwrap();

        press(app, Esc);
        assert_eq!(app.turn_status, TurnStatus::Succeeded);
        assert_ne!(app.status, NO_STOP_CONTROL);
        press(app, Esc);
        assert!(!app.quit);
        assert!(app.screen == Screen::Conversation);
    }

    #[test]
    fn the_footer_says_that_esc_stops_the_turn() {
        let mut fixture = fixture("esc-footer");
        let app = &mut fixture.app;
        send(app, &["one"]);
        app.turn_status = TurnStatus::Running;
        let long = "word ".repeat(80);
        for columns in [80, 48] {
            for status in ["", "Ready", "Tool running: bash", &long] {
                app.status = status.to_string();
                let last = rows(app, columns)[22].clone();
                assert!(last.contains(ESC_STOPS_TURN), "{columns} {status}: {last}");
            }
        }

        let mut view = ConversationState::empty();
        view.state_key = "session-two".to_string();
        view.turn_status = TurnStatus::Running;
        app.views.insert("session-two".to_string(), view);
        app.status.clear();
        for columns in [80, 48] {
            let screen = rows(app, columns);
            assert!(screen[22].contains(ESC_STOPS_TURN), "{screen:?}");
            assert!(screen.concat().contains("Background: "), "{screen:?}");
            assert!(!screen.concat().contains("choose Stop"), "{screen:?}");
        }
        app.views.clear();

        // Where Esc does something else, or nothing, the line does not say it.
        app.inspector_open = true;
        assert!(!rows(app, 80).concat().contains(ESC_STOPS_TURN));
        app.inspector_open = false;
        for status in [TurnStatus::Stopping, TurnStatus::Succeeded] {
            app.turn_status = status;
            assert!(!rows(app, 80).concat().contains(ESC_STOPS_TURN));
        }
    }

    #[test]
    fn the_help_names_the_keys() {
        let mut fixture = fixture("help-keys");
        let app = &mut fixture.app;
        app.show_help = true;
        let wide = rows(app, 80).concat();
        for text in [
            "Esc stops a running turn",
            "Up/Down move by line",
            "? in an empty composer",
        ] {
            assert!(wide.contains(text), "{text:?} is not in {wide}");
        }
        let narrow = rows(app, 48).concat();
        for text in [
            "Esc/Ctrl-C stop a turn",
            "previous/next prompt",
            "?/F1 this help",
        ] {
            assert!(narrow.contains(text), "{text:?} is not in {narrow}");
        }
    }
}

#[cfg(test)]
mod file_list_tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    use crossterm::event::KeyCode;

    use super::command_tests::{assert_not_sent, screen, type_text, unstartable};
    use super::files::{FileList, FileScan};
    use super::image_draft_tests::{Fixture, fixture, key};
    use super::{App, ESC_STOPS_TURN, TurnStatus};

    /// A fixture whose workspace has these files, as the source gives them.
    fn listing(name: &str, files: &[&str]) -> Fixture {
        let mut fixture = unstartable(name);
        set_files(&mut fixture.app, files, true);
        fixture
    }

    fn set_files(app: &mut App, files: &[&str], complete: bool) {
        let files = files
            .iter()
            .map(|file| file.to_string())
            .collect::<Vec<_>>();
        app.file_source = Arc::new(move |_, _| FileScan {
            files: files.clone(),
            complete,
        });
    }

    /// Waits for the scan as the main loop does.
    fn receive(app: &mut App) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !app.file_list.as_mut().expect("the list is open").receive() {
            assert!(Instant::now() < deadline, "the scan did not end");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key(key(code));
    }

    fn selected(app: &App) -> Option<&str> {
        app.file_list.as_ref().and_then(FileList::selected_file)
    }

    #[test]
    fn a_file_of_the_workspace_is_listed_and_enter_puts_it_in_the_draft() {
        let mut fixture = unstartable("file-list");
        std::fs::create_dir(fixture.workspace.join("src")).unwrap();
        std::fs::write(fixture.workspace.join("src/main.rs"), "").unwrap();
        std::fs::write(fixture.workspace.join("other"), "").unwrap();
        let app = &mut fixture.app;
        type_text(app, "@mai");
        receive(app);
        for columns in [80, 48] {
            let shown = screen(app, columns);
            assert!(shown.contains("> src/main.rs"), "{shown}");
            assert!(!shown.contains("other"), "{shown}");
        }
        press(app, KeyCode::Enter);
        assert_eq!(app.composer.text(), "@src/main.rs ");
        assert!(app.file_list.is_none());
        assert_not_sent(app);

        // The path is one edit.
        app.composer.undo();
        assert_eq!(app.composer.text(), "@mai");
    }

    #[test]
    fn the_keys_choose_and_only_the_word_before_the_cursor_is_replaced() {
        let mut fixture = listing("file-keys", &["a b/one.txt", "two.txt"]);
        let app = &mut fixture.app;
        type_text(app, "read now");
        for _ in 0..3 {
            press(app, KeyCode::Left);
        }
        type_text(app, "@");
        receive(app);
        press(app, KeyCode::Up);
        assert_eq!(selected(app), Some("a b/one.txt"));
        press(app, KeyCode::Down);
        press(app, KeyCode::Down);
        assert_eq!(selected(app), Some("two.txt"));
        type_text(app, "ONE");
        press(app, KeyCode::Tab);
        assert_eq!(app.composer.text(), "read @\"a b/one.txt\" now");
        assert_not_sent(app);
    }

    #[test]
    fn only_an_at_sign_typed_at_the_start_of_a_word_opens_the_list() {
        let mut fixture = listing("file-open", &["b.c"]);
        let app = &mut fixture.app;
        type_text(app, "a@b.c");
        assert!(app.file_list.is_none());
        for pasted in ["@", " @b"] {
            app.composer.clear();
            app.handle_paste(pasted);
            assert!(app.file_list.is_none(), "{pasted:?}");
        }
        for before in ["", "see ", "line\n"] {
            app.composer.set_text(before.to_string());
            type_text(app, "@");
            assert!(app.file_list.is_some(), "{before:?}");
            app.handle_paste("b");
            assert!(app.file_list.is_none(), "a paste closes it");
        }
    }

    #[test]
    fn the_list_closes_when_the_cursor_leaves_the_word() {
        let mut fixture = listing("file-close", &["one"]);
        let app = &mut fixture.app;
        for code in [
            KeyCode::Char(' '),
            KeyCode::Backspace,
            KeyCode::Home,
            KeyCode::F(1),
            KeyCode::F(2),
            KeyCode::F(3),
        ] {
            let mut fixture = listing("file-close-key", &["one"]);
            let app = &mut fixture.app;
            type_text(app, "@");
            press(app, code);
            assert!(app.file_list.is_none(), "{code:?}");
        }

        type_text(app, "@on");
        press(app, KeyCode::Esc);
        assert!(app.file_list.is_none());
        assert_eq!(app.composer.text(), "@on");
        type_text(app, "e");
        assert!(app.file_list.is_none(), "Esc closes it for this word");
    }

    #[test]
    fn with_no_match_the_list_says_so_and_enter_sends() {
        let mut fixture = listing("file-no-match", &["one"]);
        let app = &mut fixture.app;
        type_text(app, "ask @bob");
        receive(app);
        for columns in [80, 48] {
            assert!(screen(app, columns).contains("No file matches."));
        }
        press(app, KeyCode::Tab);
        assert_eq!(app.composer.text(), "ask @bob");
        assert!(app.start_error.is_none());
        press(app, KeyCode::Enter);
        assert!(app.file_list.is_none());
        assert!(app.start_error.is_some(), "the prompt was sent");
    }

    #[test]
    fn typing_goes_on_during_a_slow_scan() {
        let mut fixture = unstartable("file-slow");
        let app = &mut fixture.app;
        let (finish, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        app.file_source = Arc::new(move |_: &Path, _: &dyn Fn() -> bool| {
            let _ = gate.lock().unwrap().recv();
            FileScan {
                files: (0..20_000).map(|file| format!("dir/{file}.txt")).collect(),
                complete: false,
            }
        });
        type_text(app, "@123");
        for columns in [80, 48] {
            let shown = screen(app, columns);
            assert!(shown.contains("@123"), "{shown}");
            assert!(shown.contains("not complete yet"), "{shown}");
        }
        // Enter does not send half a path.
        press(app, KeyCode::Enter);
        assert_eq!(app.composer.text(), "@123");
        assert!(app.file_list.is_some());
        assert_not_sent(app);

        type_text(app, "45");
        finish.send(()).unwrap();
        receive(app);
        for columns in [80, 48] {
            let shown = screen(app, columns);
            assert!(shown.contains("> dir/12345.txt"), "{shown}");
            let note = "Not complete: only the first 20000 files.";
            assert!(shown.contains(note), "{shown}");
        }
    }

    #[test]
    fn a_closed_list_ends_its_scan() {
        let mut fixture = fixture("file-cancel");
        let app = &mut fixture.app;
        let (sender, ended) = mpsc::channel();
        let sender = Mutex::new(sender);
        app.file_source = Arc::new(move |_: &Path, wanted: &dyn Fn() -> bool| {
            while wanted() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let _ = sender.lock().unwrap().send(());
            FileScan::default()
        });
        type_text(app, "@");
        press(app, KeyCode::Esc);
        ended
            .recv_timeout(Duration::from_secs(30))
            .expect("the scan ends");
    }

    #[test]
    fn the_selection_and_the_end_of_a_long_path_stay_on_the_screen() {
        let deep = "folder/".repeat(20);
        let files = (10..40)
            .map(|file| format!("{deep}{file}.txt"))
            .collect::<Vec<_>>();
        let files = files.iter().map(String::as_str).collect::<Vec<_>>();
        let mut fixture = listing("file-window", &files);
        let app = &mut fixture.app;
        set_files(app, &files, false);
        // The composer at its full height leaves the fewest rows.
        app.composer.set_text("one\ntwo\nthree\nfour\n".to_string());
        type_text(app, "@");
        receive(app);
        for file in 10..40 {
            for columns in [80, 48] {
                let shown = screen(app, columns);
                let row = shown
                    .lines()
                    .find(|row| row.contains("> "))
                    .unwrap_or_else(|| panic!("no selection in\n{shown}"));
                assert!(row.contains(&format!("/{file}.txt")), "{shown}");
                for text in ["Files", "Not complete: only", "Composer", "Esc close"] {
                    assert!(shown.contains(text), "{text:?} is not in\n{shown}");
                }
            }
            press(app, KeyCode::Down);
        }
    }

    #[test]
    fn during_a_turn_esc_closes_the_list_before_it_stops_the_turn() {
        let mut fixture = listing("file-turn", &["one"]);
        let app = &mut fixture.app;
        app.turn_status = TurnStatus::Running;
        type_text(app, "@");
        receive(app);
        assert!(!screen(app, 80).contains(ESC_STOPS_TURN));
        press(app, KeyCode::Esc);
        assert_eq!(app.turn_status, TurnStatus::Running);
        assert!(screen(app, 80).contains(ESC_STOPS_TURN));
        app.composer.clear();
        type_text(app, "@");
        receive(app);
        press(app, KeyCode::Enter);
        assert_eq!(app.composer.text(), "@one ");
        assert!(app.active_draft_edited);
    }

    #[test]
    fn the_help_names_the_at_sign() {
        let mut fixture = fixture("file-help");
        let app = &mut fixture.app;
        app.show_help = true;
        for columns in [120, 80, 48] {
            let shown = screen(app, columns);
            assert!(shown.contains("@ lists files"), "{shown}");
        }
    }
}
