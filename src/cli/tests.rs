use super::*;
use crate::model::AssistantReply;
use crate::transport::Transport;
use crate::transport::claude::ClaudeClient;

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

fn config_with_bash_timeout(timeout_secs: u64) -> LegConfig {
    LegConfig::from_lookup(|key| match key {
        "ANTHROPIC_API_KEY" => Some("test-key".to_string()),
        "LEG_BASH_TIMEOUT_SECS" => Some(timeout_secs.to_string()),
        _ => None,
    })
    .expect("config loads")
}

fn bash_available() -> bool {
    let mut probe = std::process::Command::new("bash");
    #[cfg(windows)]
    if let Some(path) = std::env::var_os("PATH") {
        probe.env("PATH", path);
    }
    probe
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

struct FakeTransport(std::result::Result<AssistantReply, LegError>);

impl Transport for FakeTransport {
    fn send_conversation(&self, _messages: &[crate::model::Message]) -> Result<AssistantReply> {
        match &self.0 {
            Ok(reply) => Ok(reply.clone()),
            Err(LegError::Auth(msg)) => Err(LegError::Auth(msg.clone())),
            Err(LegError::Server {
                status,
                error_type,
                message,
            }) => Err(LegError::Server {
                status: *status,
                error_type: error_type.clone(),
                message: message.clone(),
            }),
            Err(other) => Err(LegError::Transport(other.to_string())),
        }
    }
}

/// A [`Transport`] that records every call's full message history and
/// answers from a queue of canned replies, in order — lets a test assert
/// exactly what history a later turn sent, not just its printed reply.
struct CapturingTransport {
    replies: std::cell::RefCell<std::collections::VecDeque<AssistantReply>>,
    calls: std::cell::RefCell<Vec<Vec<crate::model::Message>>>,
}

impl CapturingTransport {
    fn new(replies: Vec<AssistantReply>) -> Self {
        Self {
            replies: std::cell::RefCell::new(replies.into()),
            calls: std::cell::RefCell::new(Vec::new()),
        }
    }
}

impl Transport for CapturingTransport {
    fn send_conversation(&self, messages: &[crate::model::Message]) -> Result<AssistantReply> {
        self.calls.borrow_mut().push(messages.to_vec());
        Ok(self
            .replies
            .borrow_mut()
            .pop_front()
            .expect("test queued enough replies for every expected call"))
    }
}

/// Wraps a test transport in a tool loop with no registered tools.
fn looped<T: Transport>(transport: T) -> ToolLoop<T> {
    ToolLoop::new(transport, ToolRegistry::new(), None)
}

fn meta() -> ExchangeMeta {
    ExchangeMeta {
        model: "claude-test-model".to_string(),
        base_url: "https://api.anthropic.com".to_string(),
    }
}

#[test]
fn run_ask_prints_only_reply_text_on_success() {
    let participant =
        LocalParticipant::new(FakeTransport(Ok(AssistantReply::new("hi there"))), meta());
    let mut buf = Vec::new();
    let mut sink = NoopSink;
    run_ask(&participant, &meta(), "hello", &mut buf, &mut sink)
        .expect("infallible per Participant contract");
    assert_eq!(String::from_utf8(buf).unwrap(), "hi there\n");
}

#[test]
fn run_ask_propagates_delivery_failure_without_writing_stdout() {
    let participant = LocalParticipant::new(
        FakeTransport(Err(LegError::Server {
            status: 503,
            error_type: Some("api_error".to_string()),
            message: "overloaded".to_string(),
        })),
        meta(),
    );
    let mut buf = Vec::new();
    let mut sink = NoopSink;
    let err = run_ask(&participant, &meta(), "hello", &mut buf, &mut sink)
        .expect_err("delivered errors must fail the command");
    assert_eq!(err.kind(), "turn_failure");
    assert_eq!(
        err.to_string(),
        "turn failed (kind: error): provider server error (503, api_error): overloaded"
    );
    assert!(buf.is_empty(), "failed ask must leave stdout empty");
}

#[test]
fn run_ask_emits_request_and_response_ok_events_to_the_sink() {
    let participant =
        LocalParticipant::new(FakeTransport(Ok(AssistantReply::new("hi there"))), meta());
    let mut buf = Vec::new();
    let mut trail = Vec::new();
    {
        let mut sink = WriterSink::new(&mut trail);
        run_ask(&participant, &meta(), "hello", &mut buf, &mut sink)
            .expect("infallible per Participant contract");
    }
    let text = String::from_utf8(trail).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(first["event"], "request");
    assert_eq!(first["prompt"], "hello");
    let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(second["event"], "response_ok");
    assert_eq!(second["reply"], "hi there");
}

#[test]
fn run_ask_with_image_content_sends_and_records_the_full_user_turn() {
    let content = vec![
        ContentBlock::Image {
            source: crate::model::ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: "iVBORw==".to_string(),
            },
        },
        ContentBlock::text("describe"),
    ];
    let transport = CapturingTransport::new(vec![AssistantReply::new("answer")]);
    let participant = LocalParticipant::new(looped(&transport), meta());
    let mut trail = Vec::new();
    {
        let mut sink = WriterSink::new(&mut trail);
        run_ask_with_content(
            &participant,
            &meta(),
            "describe",
            &content,
            Vec::new(),
            &mut sink,
        )
        .expect("ask completes");
    }

    assert_eq!(
        transport.calls.borrow()[0],
        vec![Message::new(Role::User, content.clone())]
    );
    let report = crate::log::parse_jsonl(std::io::Cursor::new(trail)).expect("parses trail");
    assert_eq!(report.exchanges[0].request.prompt, "describe");
    assert_eq!(report.exchanges[0].request.content, Some(content));
}

/// A [`Transport`] that panics if called — proves `run_ask` records the
/// `request` event *before* invoking the provider (must be able to
/// observe a request line even if the call that follows never returns),
/// matching [`ExchangeEvent::Request`]'s documented ordering contract.
struct PanicTransport;

impl Transport for PanicTransport {
    fn send_conversation(&self, _messages: &[crate::model::Message]) -> Result<AssistantReply> {
        panic!("run_ask must not have called the transport yet");
    }
}

/// A sink that panics on its first `record` call whose event is not
/// `request` — proves the request line is the *first* thing recorded,
/// i.e. emitted before the provider call runs (which, for
/// [`PanicTransport`], never returns at all).
struct RequestFirstSink {
    seen_request: bool,
}

impl EventSink for RequestFirstSink {
    fn record(&mut self, event: &ExchangeEvent) -> std::io::Result<()> {
        match event {
            ExchangeEvent::Request { .. } if !self.seen_request => {
                self.seen_request = true;
                Ok(())
            }
            ExchangeEvent::Request { .. } => panic!("request recorded more than once"),
            _ => {
                assert!(self.seen_request, "outcome recorded before request");
                Ok(())
            }
        }
    }
}

#[test]
fn run_ask_records_the_request_event_before_invoking_the_transport() {
    // PanicTransport aborts the test the moment `run_ask` reaches the
    // provider call, so simply completing this call proves the request
    // line was recorded first (and RequestFirstSink additionally asserts
    // ordering for any outcome recorded, on the success path elsewhere).
    let participant = LocalParticipant::new(PanicTransport, meta());
    let mut buf = Vec::new();
    let mut sink = RequestFirstSink {
        seen_request: false,
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_ask(&participant, &meta(), "hello", &mut buf, &mut sink)
    }));
    assert!(
        result.is_err(),
        "PanicTransport should have been reached and panicked"
    );
    assert!(sink.seen_request, "request event must be recorded first");
}

/// Exercises the actual `run_ask` path (not just the `ExchangeEvent`
/// constructors) through a real [`WriterSink`], asserting the emitted
/// lines' field names/order/omissions match baton's own
/// `parses_valid_two_line_exchange` fixture (`baton/src/log.rs`) exactly
/// — everything except the wall-clock `ts_ms`/`duration_ms` values, which
/// neither `leg` nor baton makes deterministic in tests, so this
/// compares against a template built from the *actual* values `run_ask`
/// produced rather than fixed literals.
#[test]
fn run_ask_wire_lines_match_batons_field_order_and_omitted_fields() {
    let participant =
        LocalParticipant::new(FakeTransport(Ok(AssistantReply::new("hi there"))), meta());
    let mut buf = Vec::new();
    let mut trail = Vec::new();
    {
        let mut sink = WriterSink::new(&mut trail);
        run_ask(&participant, &meta(), "hello", &mut buf, &mut sink)
            .expect("infallible per Participant contract");
    }
    let text = String::from_utf8(trail).unwrap();
    let mut lines = text.lines();
    let request_line = lines.next().expect("request line");
    let response_line = lines.next().expect("response line");
    assert!(lines.next().is_none(), "exactly two lines for a plain ask");

    let request_value: serde_json::Value = serde_json::from_str(request_line).unwrap();
    let ts_ms = request_value["ts_ms"].as_u64().expect("ts_ms");
    assert_eq!(
        request_line,
        format!(
            r#"{{"event":"request","schema":"baton.exchange/v1","ts_ms":{ts_ms},"model":"claude-test-model","base_url":"https://api.anthropic.com","prompt":"hello"}}"#
        ),
    );

    let response_value: serde_json::Value = serde_json::from_str(response_line).unwrap();
    let r_ts_ms = response_value["ts_ms"].as_u64().expect("ts_ms");
    let duration_ms = response_value["duration_ms"].as_u64().expect("duration_ms");
    assert_eq!(
        response_line,
        format!(
            r#"{{"event":"response_ok","schema":"baton.exchange/v1","ts_ms":{r_ts_ms},"duration_ms":{duration_ms},"reply":"hi there","attempts":1}}"#
        ),
    );
}

#[test]
fn no_arguments_is_a_no_op() {
    assert_eq!(parse_args(&argv(&[])).unwrap(), None);
}

#[test]
fn version_flags_parse() {
    assert_eq!(
        parse_args(&argv(&["--version"])).unwrap(),
        Some(Command::Version)
    );
    assert_eq!(parse_args(&argv(&["-V"])).unwrap(), Some(Command::Version));
}

#[test]
fn help_flags_parse() {
    assert_eq!(parse_args(&argv(&["--help"])).unwrap(), Some(Command::Help));
    assert_eq!(parse_args(&argv(&["-h"])).unwrap(), Some(Command::Help));
}

#[test]
fn help_text_documents_usage_env_and_failure_contract() {
    let text = help_text();
    assert!(text.contains("leg ask [--model <model>] [--image <path> ...] <prompt>"));
    assert!(text.contains("JPEG, PNG, GIF, and WebP"));
    assert!(text.contains("ANTHROPIC_API_KEY"));
    assert!(text.contains("ANTHROPIC_AUTH_TOKEN is for bearer keys"));
    assert!(text.contains("LEG_PROVIDER"));
    assert!(text.contains("openai-chat-completions"));
    assert!(text.contains("OPENAI_API_KEY"));
    assert!(text.contains("OPENAI_BASE_URL"));
    assert!(text.contains("OPENAI_RESPONSES_URL"));
    assert!(text.contains("LEG_OPENAI_FLAVOR=api|chatgpt"));
    assert!(text.contains("store:false"));
    assert!(text.contains("Anthropic-compatible endpoints"));
    assert!(text.contains("Claude subscription OAuth tokens"));
    assert!(text.contains("`claude setup-token`"));
    assert!(text.contains("unsupported outside Claude Code"));
    assert!(text.contains("LEG_MODEL"));
    assert!(text.contains("LEG_BASH_TIMEOUT_SECS"));
    assert!(text.contains("LEG_MAX_TOOL_ROUNDS"));
    assert!(text.contains("LEG_MAX_RETRIES"));
    assert!(text.contains("LEG_RETRY_BASE_DELAY_MS"));
    assert!(text.contains("LEG_EVENT_LOG"));
    assert!(text.contains("`ask`, cold `exchange`"));
    assert!(text.contains("named exchange sessions always write their"));
    assert!(text.contains("headless entry point"));
    assert!(text.contains("exit non-zero"));
    assert!(text.contains("kind:\"error\""));
    assert!(text.contains("--session <id>"));
    assert!(text.contains("--new-session"));
    assert!(text.contains("--new-session-id <id>"));
    assert!(text.contains("--session-id-out"));
    assert!(text.contains("XDG_STATE_HOME/leg/sessions"));
}

#[test]
fn ask_parses_positional_prompt() {
    assert_eq!(
        parse_args(&argv(&["ask", "hello"])).unwrap(),
        Some(Command::Ask {
            prompt: "hello".to_string(),
            model: None,
            images: vec![],
        })
    );
}

#[test]
fn ask_parses_model_override_before_or_after_prompt() {
    assert_eq!(
        parse_args(&argv(&["ask", "--model", "claude-opus-4-8", "hello"])).unwrap(),
        Some(Command::Ask {
            prompt: "hello".to_string(),
            model: Some("claude-opus-4-8".to_string()),
            images: vec![],
        })
    );
    assert_eq!(
        parse_args(&argv(&["ask", "hello", "--model", "claude-opus-4-8"])).unwrap(),
        Some(Command::Ask {
            prompt: "hello".to_string(),
            model: Some("claude-opus-4-8".to_string()),
            images: vec![],
        })
    );
}

#[test]
fn ask_parses_repeatable_images_before_and_after_the_prompt() {
    assert_eq!(
        parse_args(&argv(&[
            "ask",
            "--image",
            "first.png",
            "describe",
            "--image",
            "second.jpg"
        ]))
        .unwrap(),
        Some(Command::Ask {
            prompt: "describe".to_string(),
            model: None,
            images: vec!["first.png".to_string(), "second.jpg".to_string()],
        })
    );
}

#[test]
fn ask_without_prompt_is_usage_error() {
    assert!(matches!(
        parse_args(&argv(&["ask"])).unwrap_err(),
        LegError::Usage(_)
    ));
}

#[test]
fn ask_with_blank_prompt_is_usage_error() {
    assert!(matches!(
        parse_args(&argv(&["ask", "   "])).unwrap_err(),
        LegError::Usage(_)
    ));
}

#[test]
fn ask_with_extra_positional_argument_is_usage_error() {
    assert!(matches!(
        parse_args(&argv(&["ask", "hello", "extra"])).unwrap_err(),
        LegError::Usage(_)
    ));
}

#[test]
fn model_flag_without_value_is_usage_error() {
    assert!(matches!(
        parse_args(&argv(&["ask", "--model"])).unwrap_err(),
        LegError::Usage(_)
    ));
}

#[test]
fn image_flag_without_path_is_usage_error() {
    assert!(matches!(
        parse_args(&argv(&["ask", "hello", "--image"])).unwrap_err(),
        LegError::Usage(_)
    ));
}

#[test]
fn unrecognised_argument_is_usage_error() {
    assert!(matches!(
        parse_args(&argv(&["bogus"])).unwrap_err(),
        LegError::Usage(_)
    ));
}

#[test]
fn session_bare_parses_with_no_resume() {
    assert_eq!(
        parse_args(&argv(&["session"])).unwrap(),
        Some(Command::Session { resume: None })
    );
}

#[test]
fn session_resume_parses_file_and_optional_session_id() {
    assert_eq!(
        parse_args(&argv(&["session", "--resume", "/tmp/x.jsonl"])).unwrap(),
        Some(Command::Session {
            resume: Some(ResumeArgs {
                file: "/tmp/x.jsonl".to_string(),
                session_id: None,
            })
        })
    );
    assert_eq!(
        parse_args(&argv(&[
            "session",
            "--resume",
            "/tmp/x.jsonl",
            "--session",
            "sess-1"
        ]))
        .unwrap(),
        Some(Command::Session {
            resume: Some(ResumeArgs {
                file: "/tmp/x.jsonl".to_string(),
                session_id: Some("sess-1".to_string()),
            })
        })
    );
}

#[test]
fn session_without_resume_rejects_bare_session_flag() {
    assert!(matches!(
        parse_args(&argv(&["session", "--session", "sess-1"])).unwrap_err(),
        LegError::Usage(_)
    ));
}

#[test]
fn log_show_parses_optional_file() {
    assert_eq!(
        parse_args(&argv(&["log", "show"])).unwrap(),
        Some(Command::LogShow { file: None })
    );
    assert_eq!(
        parse_args(&argv(&["log", "show", "--file", "/tmp/x.jsonl"])).unwrap(),
        Some(Command::LogShow {
            file: Some("/tmp/x.jsonl".to_string())
        })
    );
}

#[test]
fn log_replay_parses_optional_file_and_index() {
    assert_eq!(
        parse_args(&argv(&["log", "replay"])).unwrap(),
        Some(Command::LogReplay {
            file: None,
            index: None
        })
    );
    assert_eq!(
        parse_args(&argv(&[
            "log",
            "replay",
            "--index",
            "3",
            "--file",
            "/tmp/x.jsonl"
        ]))
        .unwrap(),
        Some(Command::LogReplay {
            file: Some("/tmp/x.jsonl".to_string()),
            index: Some(3),
        })
    );
}

#[test]
fn log_replay_rejects_zero_index() {
    assert!(matches!(
        parse_args(&argv(&["log", "replay", "--index", "0"])).unwrap_err(),
        LegError::Usage(_)
    ));
}

#[test]
fn log_show_rejects_index_flag() {
    assert!(matches!(
        parse_args(&argv(&["log", "show", "--index", "1"])).unwrap_err(),
        LegError::Usage(_)
    ));
}

#[test]
fn log_without_subcommand_is_usage_error() {
    assert!(matches!(
        parse_args(&argv(&["log"])).unwrap_err(),
        LegError::Usage(_)
    ));
}

#[test]
fn log_unknown_subcommand_is_usage_error() {
    assert!(matches!(
        parse_args(&argv(&["log", "bogus"])).unwrap_err(),
        LegError::Usage(_)
    ));
}

#[test]
fn execute_ask_propagates_config_error_without_calling_the_provider() {
    // SAFETY: this crate's tests run single-threaded w.r.t. process env
    // mutation is avoided entirely here — no ANTHROPIC_* var is read
    // through `execute_ask`'s `LegConfig::from_env`, which fails closed
    // when unset in this test process's environment. If some other test
    // or the outer environment happens to export a credential, or the
    // developer keeps a provider file, this test is skipped rather than
    // flaking on shared state.
    if std::env::var("ANTHROPIC_API_KEY").is_ok()
        || std::env::var("ANTHROPIC_AUTH_TOKEN").is_ok()
        || std::env::var("CLAUDE_CODE_OAUTH_TOKEN").is_ok()
        || leg_user_config::provider_file_path(|name| std::env::var(name).ok())
            .is_some_and(|path| path.exists())
    {
        return;
    }
    let mut buf = Vec::new();
    let err = execute_ask("hello", None, &mut buf).unwrap_err();
    assert!(matches!(err, LegError::Config(_)));
    assert!(buf.is_empty());
}

#[test]
fn open_append_sink_on_an_unopenable_path_falls_back_to_noop_without_erroring() {
    // A directory can never be opened as a file for appending — a stand-in
    // for any real-world open failure (bad permissions, missing parent).
    // Recording is additive: this must not propagate an error, only warn.
    let sink = open_append_sink(std::env::temp_dir().to_str().expect("utf8 path"));
    let mut sink = sink;
    let event = ExchangeEvent::request(1, &meta(), "hello");
    sink.record(&event).expect("NoopSink fallback never fails");
}

/// A temporary directory for one trail-repair test.
fn temp_trail_dir(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "leg-trail-repair-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&directory).expect("creates the temporary directory");
    directory
}

/// Captures the repair diagnostics of the production open path.
fn capture_repair_warnings() -> (
    std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    crate::events::RepairReporter,
) {
    let warnings = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let reporter = {
        let warnings = std::rc::Rc::clone(&warnings);
        std::rc::Rc::new(move |message: &str| warnings.borrow_mut().push(message.to_string()))
            as crate::events::RepairReporter
    };
    (warnings, reporter)
}

/// A trail whose last line was cut short takes two more turns, and stays
/// readable: the fragment is repaired before the first new record, so the new
/// records cannot merge with it.
#[test]
fn a_trail_ending_in_a_fragment_takes_two_more_turns_and_stays_readable() {
    let directory = temp_trail_dir("fragment");
    let path = directory.join("trail.jsonl");
    let earlier = [
        ExchangeEvent::request(1, &meta(), "earlier prompt"),
        ExchangeEvent::response_ok(2, 1, "earlier reply", None, None, None),
    ];
    let mut prefix = String::new();
    for event in &earlier {
        prefix.push_str(&serde_json::to_string(event).expect("serializes"));
        prefix.push('\n');
    }
    // The last record was cut short by a killed process.
    prefix.push_str("{\"event\":\"request\",\"schema\":\"baton.exchange/v1\",\"ts_ms\":3,\"mo");
    std::fs::write(&path, &prefix).expect("writes the trail");

    let (warnings, reporter) = capture_repair_warnings();
    let mut sink = open_append_sink_reporting(path.to_str().expect("utf8 path"), reporter);

    let transport = CapturingTransport::new(vec![
        AssistantReply::new("first reply"),
        AssistantReply::new("second reply"),
    ]);
    let participant = LocalParticipant::new(looped(&transport), meta());
    let mut output = Vec::new();
    run_ask(
        &participant,
        &meta(),
        "first prompt",
        &mut output,
        &mut sink,
    )
    .expect("the first turn succeeds");
    run_ask(
        &participant,
        &meta(),
        "second prompt",
        &mut output,
        &mut sink,
    )
    .expect("the second turn succeeds");

    assert_eq!(
        warnings.borrow().len(),
        1,
        "exactly one fragment-repair warning: {:?}",
        warnings.borrow()
    );
    assert!(warnings.borrow()[0].contains("truncated trailing record"));

    let report = read_log(Some(path.to_str().expect("utf8 path"))).expect("the trail reads");
    assert_eq!(
        report.exchanges.len(),
        3,
        "the earlier exchange and both new ones"
    );
    assert!(
        report.warnings.is_empty(),
        "no invalid line: {:?}",
        report.warnings
    );
    let mut rendered = Vec::new();
    execute_log_show(&report, &mut rendered).expect("renders the trail");
    let text = String::from_utf8(rendered).expect("utf8");
    for expected in [
        "earlier prompt",
        "earlier reply",
        "first prompt",
        "first reply",
        "second prompt",
        "second reply",
    ] {
        assert!(
            text.contains(expected),
            "the trail shows {expected:?}: {text}"
        );
    }

    std::fs::remove_dir_all(directory).expect("cleans up");
}

/// A resumed session trail that ends in a torn fragment keeps its earlier
/// records, drops the fragment, and starts the new session event on its own
/// line.
#[test]
fn an_existing_session_trail_ending_in_a_fragment_keeps_its_earlier_records() {
    let directory = temp_trail_dir("session-fragment");
    let path = directory.join("sess-12-34.jsonl");
    let earlier = serde_json::to_string(&ExchangeEvent::session_request(
        1,
        &meta(),
        "earlier prompt",
        "sess-12-34",
        0,
    ))
    .expect("serializes");
    // The last record was cut short by a killed process.
    let mut trail = format!("{earlier}\n");
    trail.push_str(
        "{\"event\":\"session_request\",\"schema\":\"baton.exchange/v1\",\"ts_ms\":2,\"mo",
    );
    std::fs::write(&path, &trail).expect("writes the trail");

    let (warnings, reporter) = capture_repair_warnings();
    let mut sink =
        open_session_event_sink_with(&path, false, reporter, None).expect("opens the trail");
    sink.sink
        .record(&ExchangeEvent::session_start(3, "sess-12-34"))
        .expect("records the session start");

    assert_eq!(
        warnings.borrow().len(),
        1,
        "exactly one fragment-repair warning: {:?}",
        warnings.borrow()
    );
    assert!(warnings.borrow()[0].contains("truncated trailing record"));

    let text = std::fs::read_to_string(&path).expect("reads the trail");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "the earlier record and the new one: {text}");
    assert_eq!(lines[0], earlier, "the earlier record is preserved");
    for line in &lines {
        serde_json::from_str::<serde_json::Value>(line).expect("every line is a whole record");
    }

    std::fs::remove_dir_all(directory).expect("cleans up");
}

/// A resumed session trail that ends in a whole record missing only its
/// newline keeps that record, and the new session event starts on its own
/// line.
#[test]
fn an_existing_session_trail_is_repaired_before_the_first_new_event() {
    let directory = temp_trail_dir("session");
    let path = directory.join("sess-12-34.jsonl");
    let record = serde_json::to_string(&ExchangeEvent::session_request(
        1,
        &meta(),
        "earlier prompt",
        "sess-12-34",
        0,
    ))
    .expect("serializes");
    // A whole record whose newline never landed.
    std::fs::write(&path, &record).expect("writes the trail");

    let mut sink = open_session_event_sink(&path, false).expect("opens the trail");
    sink.sink
        .record(&ExchangeEvent::session_start(2, "sess-12-34"))
        .expect("records the session start");

    let text = std::fs::read_to_string(&path).expect("reads the trail");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "the earlier record and the new one: {text}");
    assert_eq!(lines[0], record);
    for line in &lines {
        serde_json::from_str::<serde_json::Value>(line).expect("every line is a whole record");
    }

    std::fs::remove_dir_all(directory).expect("cleans up");
}

/// A regular file that can be opened for append but not for a separate
/// read/repair stays usable through the write-only sink, and the missing
/// repair is reported once.
#[cfg(unix)]
#[test]
fn a_write_only_trail_still_records_and_reports_the_unavailable_repair() {
    use std::os::unix::fs::PermissionsExt;

    let directory = temp_trail_dir("write-only");
    let path = directory.join("trail.jsonl");
    std::fs::write(&path, "{\"event\":\"request\"}\n").expect("writes the trail");
    // Write-only: the append open succeeds, the read/write repair open does not.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o200))
        .expect("makes the trail write-only");

    let (warnings, reporter) = capture_repair_warnings();
    let mut sink = open_append_sink_reporting(path.to_str().expect("utf8 path"), reporter);
    sink.record(&ExchangeEvent::request(1, &meta(), "hello"))
        .expect("the append handle still writes");

    assert_eq!(
        warnings.borrow().len(),
        1,
        "one repair-unavailable warning: {:?}",
        warnings.borrow()
    );
    assert!(warnings.borrow()[0].contains("repair unavailable"));

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("restores the trail permissions");
    let text = std::fs::read_to_string(&path).expect("reads the trail");
    assert!(text.contains("\"event\":\"request\""), "{text}");

    std::fs::remove_dir_all(directory).expect("cleans up");
}

/// A file-backed writer that stops accepting bytes once its budget is spent,
/// so a record can be torn the way a full disk tears it.
#[cfg(unix)]
struct TornWriter {
    file: File,
    state: std::rc::Rc<TornState>,
}

#[cfg(unix)]
#[derive(Default)]
struct TornState {
    /// Bytes still allowed to land; `None` means the writer is healthy.
    budget: std::cell::Cell<Option<usize>>,
    /// Bytes that landed so far.
    landed: std::cell::Cell<usize>,
}

#[cfg(unix)]
impl Write for TornWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let landed = self.state.landed.get();
        let allowed = match self.state.budget.get() {
            Some(budget) if landed >= budget => {
                return Err(std::io::Error::other("no space left on device"));
            }
            Some(budget) => budget - landed,
            None => buf.len(),
        };
        let count = allowed.min(buf.len());
        self.file.write_all(&buf[..count])?;
        self.state.landed.set(landed + count);
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// A write-only trail whose repair cannot run: once a write tears the tail,
/// the next record must fail closed instead of merging with the fragment.
#[cfg(unix)]
#[test]
fn a_write_only_trail_does_not_append_the_next_record_while_the_repair_is_unavailable() {
    use std::os::unix::fs::PermissionsExt;

    let directory = temp_trail_dir("write-only-dirty");
    let path = directory.join("trail.jsonl");
    std::fs::write(&path, "{\"event\":\"request\"}\n").expect("writes the trail");
    // Write-only: the append open succeeds, the read/write repair open does not.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o200))
        .expect("makes the trail write-only");

    let file = OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("opens the trail for appending");
    let repairable = is_repairable(&file);
    let state = std::rc::Rc::new(TornState::default());
    state.budget.set(Some(10));
    let (warnings, reporter) = capture_repair_warnings();
    let mut sink = append_sink(
        &path,
        reporter,
        repairable,
        Box::new(TornWriter {
            file,
            state: std::rc::Rc::clone(&state),
        }),
    );

    assert!(
        sink.record(&ExchangeEvent::request(1, &meta(), "hello"))
            .is_err(),
        "the write runs out of room"
    );

    // The repair cannot open the write-only trail, so the next record fails
    // closed rather than merging with the fragment the failed write left.
    state.budget.set(None);
    let landed = state.landed.get();
    assert!(
        sink.record(&ExchangeEvent::response_ok(2, 1, "hi", None, None, None))
            .is_err(),
        "the record fails while the repair is unavailable"
    );
    assert_eq!(
        state.landed.get(),
        landed,
        "the failed record was not appended"
    );
    assert_eq!(
        warnings.borrow().len(),
        1,
        "one repair-unavailable warning: {:?}",
        warnings.borrow()
    );
    assert!(warnings.borrow()[0].contains("repair unavailable"));

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("restores the trail permissions");
    let text = std::fs::read_to_string(&path).expect("reads the trail");
    assert!(
        !text.contains("response_ok"),
        "the failed record was not appended: {text}"
    );

    std::fs::remove_dir_all(directory).expect("cleans up");
}

/// The process's own stderr is only appended to — no read, no truncate, no
/// repair attempt — whether the test run's stderr is a stream or a file.
#[cfg(unix)]
#[test]
fn an_event_log_on_stderr_is_written_without_a_repair_attempt() {
    let (warnings, reporter) = capture_repair_warnings();
    let mut sink = open_append_sink_reporting("/dev/stderr", reporter);
    sink.record(&ExchangeEvent::request(1, &meta(), "hello"))
        .expect("the device accepts the write");

    assert!(
        warnings.borrow().is_empty(),
        "stderr is never repaired: {:?}",
        warnings.borrow()
    );
}

/// A network-free [`crate::transport::http::HttpClient`] fake that
/// captures the JSON body of the last request it served, via a shared
/// handle a test retains after the fake is moved into a [`ClaudeClient`].
struct RecordingHttp {
    captured_body: std::rc::Rc<std::cell::RefCell<Option<String>>>,
}

impl crate::transport::http::HttpClient for RecordingHttp {
    fn post_json(
        &self,
        _url: &str,
        _headers: &[(&str, &str)],
        body: &str,
    ) -> Result<crate::transport::http::HttpResponse> {
        *self.captured_body.borrow_mut() = Some(body.to_string());
        Ok(crate::transport::http::HttpResponse {
            status: 200,
            body: r#"{"content":[{"type":"text","text":"hi"}]}"#.to_string(),
            retry_after: None,
        })
    }
}

/// End-to-end (network-free): `--model` reaches `execute_ask`'s config
/// override, which is stamped onto the outgoing Claude Messages request.
#[test]
fn model_override_reaches_the_outgoing_claude_request() {
    let mut config =
        LegConfig::from_lookup(|key| (key == "ANTHROPIC_API_KEY").then(|| "secret".to_string()))
            .expect("config loads");
    apply_model_override(&mut config, Some("claude-opus-4-8".to_string()));
    let meta = ExchangeMeta {
        model: config.model.clone(),
        base_url: config.base_url.clone(),
    };

    let captured = std::rc::Rc::new(std::cell::RefCell::new(None));
    let http = RecordingHttp {
        captured_body: std::rc::Rc::clone(&captured),
    };
    let client = ClaudeClient::with_http(config, http);
    let participant = LocalParticipant::new(client, meta.clone());

    let mut buf = Vec::new();
    let mut sink = NoopSink;
    run_ask(&participant, &meta, "hello", &mut buf, &mut sink)
        .expect("infallible per Participant contract");

    let sent = captured.borrow().clone().expect("request body captured");
    let value: serde_json::Value = serde_json::from_str(&sent).expect("valid json");
    assert_eq!(value["model"], "claude-opus-4-8");
}

#[test]
fn configured_bash_timeout_flows_through_registry_to_spec_and_handler() {
    if !bash_available() {
        return;
    }

    let default_timeout_secs = if cfg!(windows) {
        let probe_config = config_with_bash_timeout(1);
        let probe_registry = build_tool_registry(
            &probe_config,
            crate::skills::SkillTurnState::new(probe_config.context_budget),
        );
        let probe_result = probe_registry.dispatch(
            "toolu_probe",
            "bash",
            &serde_json::json!({"command": "true", "timeout": 60}),
        );
        let ContentBlock::ToolResult {
            content,
            is_error: None,
            ..
        } = probe_result
        else {
            panic!("bash startup probe failed");
        };
        let probe: serde_json::Value = serde_json::from_str(&content).expect("probe returns JSON");
        assert_eq!(probe["status"], "exited");
        probe["wall_time_seconds"].as_f64().unwrap().ceil() as u64 + 3
    } else {
        1
    };
    let config = config_with_bash_timeout(default_timeout_secs);
    let registry = build_tool_registry(
        &config,
        crate::skills::SkillTurnState::new(config.context_budget),
    );
    let specs = registry.specs();
    assert!(specs.iter().any(|spec| spec.name == "activate_skill"));
    assert!(specs.iter().any(|spec| spec.name == "read_skill_resource"));
    let bash_spec = specs
        .into_iter()
        .find(|spec| spec.name == "bash")
        .expect("bash spec is registered");

    assert_eq!(
        bash_spec.input_schema["properties"]["timeout"]["default"],
        default_timeout_secs
    );
    let timeout_unit = if default_timeout_secs == 1 {
        "second"
    } else {
        "seconds"
    };
    assert!(
        bash_spec
            .description
            .contains(&format!("{default_timeout_secs} {timeout_unit} by default"))
    );
    assert_eq!(
        bash_spec.input_schema["properties"]["timeout"]["description"],
        format!("Maximum run time in seconds (default {default_timeout_secs})")
    );

    let command = format!("sleep {}", default_timeout_secs + 1);
    let result = registry.dispatch(
        "toolu_bash_timeout",
        "bash",
        &serde_json::json!({"command": command}),
    );
    let ContentBlock::ToolResult {
        content,
        is_error: None,
        ..
    } = result
    else {
        panic!("bash timeout call failed");
    };
    let output: serde_json::Value = serde_json::from_str(&content).expect("bash returns JSON");
    assert_eq!(output["status"], "timed_out");
    assert_eq!(output["exit_code"], 124);
}

#[test]
fn session_repl_accumulates_history_and_prints_replies() {
    let transport = FakeTransport(Ok(AssistantReply::new("reply-1")));
    let mut output = Vec::new();
    let mut warning = Vec::new();
    let mut sink = NoopSink;
    run_session_repl_with_warning(
        &looped(&transport),
        &mut sink,
        &meta(),
        std::io::Cursor::new(b"hello\n".to_vec()),
        &mut output,
        "sess-1".to_string(),
        Conversation::new(),
        0,
        &mut warning,
    )
    .expect("session loop completes");
    assert_eq!(String::from_utf8(output).unwrap(), "reply-1\n");
}

#[test]
fn session_repl_ignores_blank_lines_and_exits_on_exit_command() {
    let transport = FakeTransport(Ok(AssistantReply::new("reply-1")));
    let mut output = Vec::new();
    let mut warning = Vec::new();
    let mut sink = NoopSink;
    run_session_repl_with_warning(
        &looped(&transport),
        &mut sink,
        &meta(),
        std::io::Cursor::new(b"\nhello\n\n/exit\nnever sent\n".to_vec()),
        &mut output,
        "sess-1".to_string(),
        Conversation::new(),
        0,
        &mut warning,
    )
    .expect("session loop completes");
    assert_eq!(String::from_utf8(output).unwrap(), "reply-1\n");
}

#[test]
fn session_repl_rolls_back_failed_turn_and_continues() {
    let transport = FakeTransport(Err(LegError::Auth("bad credentials".to_string())));
    let mut output = Vec::new();
    let mut warning = Vec::new();
    let mut sink = NoopSink;
    run_session_repl_with_warning(
        &looped(&transport),
        &mut sink,
        &meta(),
        std::io::Cursor::new(b"hello\n".to_vec()),
        &mut output,
        "sess-1".to_string(),
        Conversation::new(),
        0,
        &mut warning,
    )
    .expect("session loop reports the error and continues");
    assert!(String::from_utf8(output).unwrap().is_empty());
}

#[test]
fn session_repl_emits_session_start_turn_and_end_events() {
    let transport = FakeTransport(Ok(AssistantReply::new("reply-1")));
    let mut output = Vec::new();
    let mut trail = Vec::new();
    {
        let mut sink = WriterSink::new(&mut trail);
        execute_session(
            &looped(&transport),
            &mut sink,
            &meta(),
            std::io::Cursor::new(b"hello\n".to_vec()),
            &mut output,
            "sess-1".to_string(),
        )
        .expect("session completes");
    }
    let text = String::from_utf8(trail).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{text}");
    let events: Vec<serde_json::Value> = lines
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events[0]["event"], "session_start");
    assert_eq!(events[1]["event"], "request");
    assert_eq!(events[1]["session_id"], "sess-1");
    assert_eq!(events[1]["turn_index"], 0);
    assert_eq!(events[2]["event"], "response_ok");
    assert_eq!(events[3]["event"], "session_end");
    assert_eq!(events[3]["turns"], 1);
}

#[test]
fn session_repl_sends_full_prior_history_on_a_later_turn() {
    let transport = CapturingTransport::new(vec![
        AssistantReply::new("reply-1"),
        AssistantReply::new("reply-2"),
    ]);
    let mut output = Vec::new();
    let mut warning = Vec::new();
    let mut sink = NoopSink;
    run_session_repl_with_warning(
        &looped(&transport),
        &mut sink,
        &meta(),
        std::io::Cursor::new(b"turn one\nturn two\n".to_vec()),
        &mut output,
        "sess-1".to_string(),
        Conversation::new(),
        0,
        &mut warning,
    )
    .expect("session loop completes");

    let calls = transport.calls.borrow();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], vec![crate::model::Message::user("turn one")]);
    assert_eq!(
        calls[1],
        vec![
            crate::model::Message::user("turn one"),
            crate::model::Message::assistant("reply-1"),
            crate::model::Message::user("turn two"),
        ],
        "the second call must carry the full prior history, not just the new turn"
    );
    assert_eq!(String::from_utf8(output).unwrap(), "reply-1\nreply-2\n");
}

/// End-to-end resume cycle: a first session run writes a real
/// [`WriterSink`] trail; that exact trail is re-parsed with
/// [`crate::log::parse_sessions`] and rehydrated with
/// [`select_and_rehydrate`] (no manually constructed [`SessionRecord`]);
/// the resumed run's next provider call must then carry the rehydrated
/// history plus the new turn, and its own trail must continue the same
/// `session_id` at the next `turn_index` with no fresh `session_start`.
#[test]
fn session_resume_round_trips_history_and_turn_index_through_a_real_trail() {
    let first_transport = CapturingTransport::new(vec![AssistantReply::new("reply-1")]);
    let mut first_output = Vec::new();
    let mut trail = Vec::new();
    {
        let mut sink = WriterSink::new(&mut trail);
        execute_session(
            &looped(&first_transport),
            &mut sink,
            &meta(),
            std::io::Cursor::new(b"hello\n".to_vec()),
            &mut first_output,
            "sess-1".to_string(),
        )
        .expect("first session run completes");
    }

    let report = crate::log::parse_sessions(std::io::Cursor::new(trail.clone())).expect("parses");
    let resumed = select_and_rehydrate(report.sessions, None, false).expect("rehydrates");
    assert_eq!(resumed.session_id, "sess-1");
    assert_eq!(resumed.next_turn_index, 1);
    assert_eq!(
        resumed.conversation.messages(),
        &[
            crate::model::Message::user("hello"),
            crate::model::Message::assistant("reply-1"),
        ]
    );

    let second_transport = CapturingTransport::new(vec![AssistantReply::new("reply-2")]);
    let mut second_output = Vec::new();
    let mut resumed_trail = Vec::new();
    {
        let mut sink = WriterSink::new(&mut resumed_trail);
        execute_session_resumed(
            &looped(&second_transport),
            &mut sink,
            &meta(),
            std::io::Cursor::new(b"again\n".to_vec()),
            &mut second_output,
            resumed,
        )
        .expect("resumed session run completes");
    }

    let calls = second_transport.calls.borrow();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0],
        vec![
            crate::model::Message::user("hello"),
            crate::model::Message::assistant("reply-1"),
            crate::model::Message::user("again"),
        ],
        "the resumed call must carry the rehydrated history plus the new turn"
    );
    assert_eq!(String::from_utf8(second_output).unwrap(), "reply-2\n");

    let resumed_text = String::from_utf8(resumed_trail).unwrap();
    let resumed_lines: Vec<&str> = resumed_text.lines().collect();
    assert_eq!(
        resumed_lines.len(),
        3,
        "resuming emits no fresh session_start: {resumed_text}"
    );
    let request_event: serde_json::Value = serde_json::from_str(resumed_lines[0]).unwrap();
    assert_eq!(request_event["event"], "request");
    assert_eq!(request_event["session_id"], "sess-1");
    assert_eq!(request_event["turn_index"], 1);
    let end_event: serde_json::Value = serde_json::from_str(resumed_lines[2]).unwrap();
    assert_eq!(end_event["event"], "session_end");
    assert_eq!(end_event["session_id"], "sess-1");
    assert_eq!(end_event["turns"], 2);
}

fn tool_use_block() -> ContentBlock {
    ContentBlock::ToolUse {
        id: "toolu_1".to_string(),
        name: "read".to_string(),
        input: serde_json::json!({"path": "a.txt"}),
    }
}

fn tool_result_block() -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: "toolu_1".to_string(),
        content: "hello".to_string(),
        is_error: None,
    }
}

#[test]
fn rehydrate_denied_tool_result_as_an_error() {
    let error = "denied by pre-tool hook: role policy".to_string();
    let turn = crate::log::SessionTurn {
        request: crate::events::RequestRecord {
            ts_ms: 0,
            model: String::new(),
            base_url: String::new(),
            prompt: String::new(),
            content: None,
            session_id: Some("sess-1".to_string()),
            turn_index: Some(0),
        },
        rounds: Vec::new(),
        tools: vec![crate::log::ToolPair {
            call: crate::events::ToolCallRecord {
                ts_ms: 1,
                tool_use_id: "toolu_1".to_string(),
                tool_name: "bash".to_string(),
                input: serde_json::json!({}),
            },
            result: Some(crate::events::ToolResultRecord {
                ts_ms: 2,
                tool_use_id: "toolu_1".to_string(),
                tool_name: "bash".to_string(),
                status: ToolStatus::Denied,
                result: None,
                error: Some(error.clone()),
            }),
        }],
        outcome: None,
    };

    assert_eq!(
        rehydrate_tool_result(&turn, "toolu_1"),
        Some(ContentBlock::ToolResult {
            tool_use_id: "toolu_1".to_string(),
            content: error,
            is_error: Some(true),
        })
    );
}

/// Runs one REPL turn per line of `input` against `transport`, returning
/// the trail and the warning stream.
fn run_repl(transport: &impl Transport, input: &[u8]) -> (String, String) {
    let (trail, warning, _) = run_repl_with(&looped(transport), input);
    (trail, warning)
}

/// Runs one REPL turn per line of `input` through `tool_loop`, returning
/// the trail, the warning stream, and stdout.
fn run_repl_with(tool_loop: &ToolLoop<impl Transport>, input: &[u8]) -> (String, String, String) {
    let mut trail = Vec::new();
    let mut warning = Vec::new();
    let mut output = Vec::new();
    {
        let mut sink = WriterSink::new(&mut trail);
        run_session_repl_with_warning(
            tool_loop,
            &mut sink,
            &meta(),
            std::io::Cursor::new(input.to_vec()),
            &mut output,
            "sess-1".to_string(),
            Conversation::new(),
            0,
            &mut warning,
        )
        .expect("session loop completes");
    }
    (
        String::from_utf8(trail).unwrap(),
        String::from_utf8(warning).unwrap(),
        String::from_utf8(output).unwrap(),
    )
}

/// A stub `echo` tool loop over `transport`, counting handler calls.
fn echo_looped<T: Transport>(transport: T) -> (ToolLoop<T>, std::rc::Rc<std::cell::Cell<usize>>) {
    let count = std::rc::Rc::new(std::cell::Cell::new(0));
    let registry = crate::tools::tests::echo_registry(count.clone());
    (
        ToolLoop::new(transport, registry, Some(TEST_TOOL_ROUND_LIMIT)),
        count,
    )
}

const TEST_TOOL_ROUND_LIMIT: usize = 3;

fn echo_result(id: &str) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: id.to_string(),
        content: "echo: hi".to_string(),
        is_error: None,
    }
}

#[test]
fn run_ask_iterates_tool_use_and_prints_only_the_final_text() {
    let transport = CapturingTransport::new(vec![
        crate::tools::tests::tool_use_reply("toolu_1", "echo"),
        AssistantReply::new("final answer"),
    ]);
    let (tool_loop, count) = echo_looped(&transport);
    let participant = LocalParticipant::new(tool_loop, meta());
    let mut buf = Vec::new();
    run_ask(&participant, &meta(), "hello", &mut buf, &mut NoopSink).expect("infallible");

    assert_eq!(String::from_utf8(buf).unwrap(), "final answer\n");
    assert_eq!(count.get(), 1);
    let calls = transport.calls.borrow();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[1][2],
        Message::new(Role::User, vec![echo_result("toolu_1")]),
        "the stub handler's output is fed back as tool_result"
    );
}

/// Records every event it is given, for trail-order assertions.
struct CollectingSink(std::rc::Rc<std::cell::RefCell<Vec<serde_json::Value>>>);

impl EventSink for CollectingSink {
    fn record(&mut self, event: &ExchangeEvent) -> std::io::Result<()> {
        self.0
            .borrow_mut()
            .push(serde_json::to_value(event).unwrap());
        Ok(())
    }
}

#[test]
fn run_ask_records_tool_events_between_request_and_outcome() {
    let transport = CapturingTransport::new(vec![
        crate::tools::tests::tool_use_reply("toolu_1", "echo"),
        AssistantReply::new("final answer"),
    ]);
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink: Box<dyn EventSink> = Box::new(CollectingSink(events.clone()));
    let mut sink = Rc::new(RefCell::new(sink));
    let (tool_loop, _) = echo_looped(&transport);
    let participant = LocalParticipant::new(
        tool_loop.with_observer(tool_trail_observer(sink.clone())),
        meta(),
    );
    let mut buf = Vec::new();
    run_ask(&participant, &meta(), "hello", &mut buf, &mut sink).expect("infallible");

    let events = events.borrow();
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "request",
            "tool_round",
            "tool_call",
            "tool_result",
            "response_ok"
        ]
    );
    assert_eq!(
        events[1]["content"],
        serde_json::to_value(crate::tools::tests::tool_use_reply("toolu_1", "echo").content)
            .unwrap()
    );
    assert_eq!(events[2]["tool_use_id"], "toolu_1");
    assert_eq!(events[2]["tool_name"], "echo");
    assert_eq!(events[2]["input"], serde_json::json!({"text": "hi"}));
    assert_eq!(events[3]["tool_use_id"], "toolu_1");
    assert_eq!(events[3]["status"], "completed");
    assert_eq!(events[3]["result"], "echo: hi");
    assert!(events[1].get("session_id").is_none());
    assert!(events[2].get("session_id").is_none());
}

#[test]
fn activated_skill_body_and_resource_are_not_written_to_the_tool_trail() {
    use crate::skills::{SkillTurnState, discover_skill_catalog};
    use crate::tools::{ActivateSkillTool, ReadSkillResourceTool, ToolRegistry};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tree = std::env::temp_dir().join(format!("leg-skill-trail-{}-{stamp}", std::process::id()));
    let cwd = tree.join("workspace");
    let package = cwd.join(".agents/skills/writer");
    fs::create_dir_all(&package).unwrap();
    fs::write(
        package.join("SKILL.md"),
        "---\nname: writer\ndescription: A writing Skill.\n---\nPRIVATE_TRAIL_BODY_MARKER",
    )
    .unwrap();
    fs::create_dir_all(package.join("references")).unwrap();
    fs::write(
        package.join("references/guide.md"),
        "PRIVATE_TRAIL_RESOURCE_MARKER",
    )
    .unwrap();
    let catalog = discover_skill_catalog(&cwd, None, None, usize::MAX);
    let snapshot_id = catalog.snapshot_id.clone();
    let state = SkillTurnState::new(None);
    state.use_catalog_for_next_turn(catalog);
    let activation_reply = AssistantReply::from_blocks(
        vec![crate::model::ContentBlock::ToolUse {
            id: "activate-trail".into(),
            name: "activate_skill".into(),
            input: serde_json::json!({"snapshot_id": snapshot_id, "name": "writer"}),
        }],
        crate::model::TokenUsage {
            input_tokens: Some(8),
            output_tokens: Some(4),
        },
        Some(crate::model::StopReason::ToolUse),
    );
    let resource_reply = AssistantReply::from_blocks(
        vec![crate::model::ContentBlock::ToolUse {
            id: "resource-trail".into(),
            name: "read_skill_resource".into(),
            input: serde_json::json!({
                "snapshot_id": snapshot_id,
                "name": "writer",
                "relative_path": "references/guide.md"
            }),
        }],
        crate::model::TokenUsage {
            input_tokens: Some(12),
            output_tokens: Some(4),
        },
        Some(crate::model::StopReason::ToolUse),
    );
    let transport = crate::tools::tests::BudgetTransport::new(vec![
        Ok(activation_reply),
        Ok(resource_reply),
        Ok(AssistantReply::new("done")),
    ]);
    let mut registry = ToolRegistry::new();
    registry.register(
        ActivateSkillTool::spec(),
        Box::new(ActivateSkillTool::new(state.clone())),
    );
    registry.register(
        ReadSkillResourceTool::spec(),
        Box::new(ReadSkillResourceTool::new(state.clone())),
    );
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut sink = Rc::new(RefCell::new(
        Box::new(CollectingSink(events.clone())) as Box<dyn EventSink>
    ));
    let tool_loop = ToolLoop::new(transport, registry, None)
        .with_skill_state(state)
        .with_observer(tool_trail_observer(sink.clone()));
    let participant = LocalParticipant::new(tool_loop, meta());
    let mut output = Vec::new();
    run_ask(&participant, &meta(), "Use writer", &mut output, &mut sink).unwrap();

    let events = events.borrow();
    let results: Vec<&serde_json::Value> = events
        .iter()
        .filter(|event| event["event"] == "tool_result")
        .collect();
    assert_eq!(results.len(), 2);
    assert!(results[0]["result"].as_str().unwrap().contains("activated"));
    assert!(results[1]["result"].as_str().unwrap().contains("loaded"));
    let trail = serde_json::to_string(&*events).unwrap();
    assert!(!trail.contains("PRIVATE_TRAIL_BODY_MARKER"));
    assert!(!trail.contains("PRIVATE_TRAIL_RESOURCE_MARKER"));
    drop(events);
    fs::remove_dir_all(tree).unwrap();
}

#[test]
fn session_repl_records_framed_tool_events_within_the_turn() {
    let transport = CapturingTransport::new(vec![
        crate::tools::tests::tool_use_reply("toolu_1", "missing"),
        AssistantReply::new("final answer"),
    ]);
    let (tool_loop, _) = echo_looped(&transport);
    let (trail, _, _) = run_repl_with(&tool_loop, b"go\n");

    let events: Vec<serde_json::Value> = trail
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "request",
            "tool_round",
            "tool_call",
            "tool_result",
            "response_ok",
            "session_end"
        ]
    );
    assert_eq!(events[1]["session_id"], "sess-1");
    assert_eq!(events[1]["turn_index"], 0);
    for tool_event in &events[2..4] {
        assert_eq!(tool_event["tool_use_id"], "toolu_1");
        assert_eq!(tool_event["tool_name"], "missing");
        assert_eq!(tool_event["session_id"], "sess-1");
        assert_eq!(tool_event["turn_index"], 0);
    }
    assert_eq!(events[3]["status"], "failed");
    assert_eq!(events[3]["error"], "unknown tool: missing");
    assert!(events[3].get("result").is_none());
}

#[test]
fn execute_exchange_core_runs_the_loop_inside_one_envelope() {
    let transport = CapturingTransport::new(vec![
        crate::tools::tests::tool_use_reply("toolu_1", "echo"),
        AssistantReply::new("final answer"),
    ]);
    let (tool_loop, count) = echo_looped(&transport);
    let participant = LocalParticipant::new(tool_loop, meta());
    let envelope = MessageEnvelope::new(
        "m-1",
        "c-1",
        "user",
        "assistant",
        MessageKind::Request,
        "hello",
        1_700_000_000_000,
    );
    let raw = serde_json::to_string(&envelope).unwrap();
    let mut buf = Vec::new();
    execute_exchange_core(&participant, &meta(), &raw, &mut buf, &mut NoopSink)
        .expect("infallible");

    let printed = String::from_utf8(buf).unwrap();
    assert_eq!(
        printed.lines().count(),
        1,
        "exactly one envelope: {printed}"
    );
    let value: serde_json::Value = serde_json::from_str(printed.trim()).unwrap();
    assert_eq!(value["kind"], "response");
    assert_eq!(value["body"], "final answer");
    assert_eq!(count.get(), 1);
    assert_eq!(transport.calls.borrow().len(), 2);
}

#[test]
fn execute_exchange_core_does_not_duplicate_interleaved_prompt_content() {
    let image = ContentBlock::Image {
        source: crate::model::ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "iVBORw0KGgo=".to_string(),
        },
    };
    let content = vec![
        ContentBlock::text("des"),
        image,
        ContentBlock::text("cribe"),
    ];
    let mut envelope = MessageEnvelope::new(
        "m-image-interleaved",
        "c-image-interleaved",
        "user",
        "assistant",
        MessageKind::Request,
        "describe",
        1_700_000_000_000,
    );
    envelope.content = Some(content.clone());

    let transport = CapturingTransport::new(vec![AssistantReply::new("answer")]);
    let participant = LocalParticipant::new(looped(&transport), meta());
    let raw = serde_json::to_string(&envelope).unwrap();
    execute_exchange_core(&participant, &meta(), &raw, &mut Vec::new(), &mut NoopSink)
        .expect("companion exchange succeeds");

    let calls = transport.calls.borrow();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0],
        vec![Message::new(Role::User, content)],
        "the provider receives the ordered content once"
    );
}

#[test]
fn session_repl_runs_the_tool_loop_and_keeps_its_rounds_in_history() {
    let tool_reply = AssistantReply::from_blocks(
        vec![ContentBlock::text("checking"), tool_use_block()],
        crate::model::TokenUsage::default(),
        Some(StopReason::ToolUse),
    );
    let transport = CapturingTransport::new(vec![
        tool_reply,
        AssistantReply::new("done"),
        AssistantReply::new("again"),
    ]);
    let (tool_loop, _) = echo_looped(&transport);
    let (trail, warning, output) = run_repl_with(&tool_loop, b"one\ntwo\n");

    assert_eq!(
        output, "done\nagain\n",
        "only each turn's final text prints"
    );
    assert_eq!(warning, "");
    let calls = transport.calls.borrow();
    assert_eq!(calls.len(), 3);
    let unknown_result = ContentBlock::ToolResult {
        tool_use_id: "toolu_1".to_string(),
        content: "unknown tool: read".to_string(),
        is_error: Some(true),
    };
    assert_eq!(
        calls[2],
        vec![
            Message::user("one"),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::text("checking"), tool_use_block()]
            ),
            Message::new(Role::User, vec![unknown_result]),
            Message::assistant("done"),
            Message::user("two"),
        ],
        "the next turn resends the prior turn's tool rounds"
    );

    // request, tool_round, tool_call, tool_result, then the turn's outcome.
    let response: serde_json::Value = serde_json::from_str(trail.lines().nth(4).unwrap()).unwrap();
    assert_eq!(response["event"], "response_ok");
    assert_eq!(response["reply"], "done");
    assert!(
        response.get("content").is_none(),
        "final reply is text-only"
    );
}

#[test]
fn session_repl_warns_and_drops_dangling_tool_use_when_capped() {
    let mut replies: Vec<AssistantReply> = (0..=TEST_TOOL_ROUND_LIMIT)
        .map(|i| crate::tools::tests::tool_use_reply(&format!("toolu_{i}"), "echo"))
        .collect();
    replies.push(AssistantReply::new("next"));
    let transport = CapturingTransport::new(replies);
    let (tool_loop, count) = echo_looped(&transport);
    let (_, warning, _) = run_repl_with(&tool_loop, b"go\nnext\n");

    assert_eq!(count.get(), TEST_TOOL_ROUND_LIMIT);
    assert_eq!(
        warning,
        format!("{}\n", tool_round_limit_warning(TEST_TOOL_ROUND_LIMIT))
    );
    let calls = transport.calls.borrow();
    assert_eq!(calls.len(), TEST_TOOL_ROUND_LIMIT + 2);
    let last = calls.last().unwrap();
    assert_eq!(
        last[last.len() - 2],
        Message::assistant("calling"),
        "the capped reply's unanswered tool_use is stripped from history"
    );
}

#[test]
fn session_reply_message_uses_placeholder_for_a_capped_tool_only_reply() {
    assert_eq!(
        session_reply_message(vec![tool_use_block()], true, None),
        Message::assistant(TOOL_ROUND_LIMIT_PLACEHOLDER)
    );
    assert_eq!(
        session_reply_message(vec![tool_use_block()], false, None),
        Message::new(Role::Assistant, vec![tool_use_block()])
    );
}

/// Runs `input` as REPL turns of session `session_id` through `tool_loop`,
/// appending the run's trail lines to `trail`.
fn append_session_run(
    tool_loop: &ToolLoop<impl Transport>,
    trail: &mut Vec<u8>,
    session_id: &str,
    input: &[u8],
) {
    let mut sink = WriterSink::new(trail);
    run_session_repl_with_warning(
        tool_loop,
        &mut sink,
        &meta(),
        std::io::Cursor::new(input.to_vec()),
        Vec::new(),
        session_id.to_string(),
        Conversation::new(),
        0,
        &mut Vec::new(),
    )
    .expect("session loop completes");
}

fn echo_use(id: &str, name: &str) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.to_string(),
        name: name.to_string(),
        input: serde_json::json!({"text": "hi"}),
    }
}

fn tool_reply(content: Vec<ContentBlock>) -> AssistantReply {
    AssistantReply::from_blocks(
        content,
        crate::model::TokenUsage::default(),
        Some(StopReason::ToolUse),
    )
}

/// A two-round tool turn (text beside two calls, one failing; then one
/// more call) followed by a text turn, all through the live REPL.
fn tool_session_replies() -> Vec<AssistantReply> {
    vec![
        tool_reply(vec![
            ContentBlock::text("checking"),
            echo_use("toolu_a", "echo"),
            echo_use("toolu_b", "missing"),
        ]),
        tool_reply(vec![echo_use("toolu_c", "echo")]),
        AssistantReply::new("done"),
        AssistantReply::new("ok"),
    ]
}

/// Resume rebuilds a tool turn exactly as the live REPL held it — each
/// round's reply, then one user turn with every result in `tool_use`
/// order — and the next turn continues at the next `turn_index`.
#[test]
fn session_resume_rehydrates_tool_rounds_exactly_as_the_live_history() {
    let live = CapturingTransport::new(tool_session_replies());
    let (tool_loop, _) = echo_looped(&live);
    let mut trail = Vec::new();
    append_session_run(&tool_loop, &mut trail, "sess-1", b"one\ntwo\n");

    let report = crate::log::parse_sessions(std::io::Cursor::new(trail)).expect("parses");
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let resumed = select_and_rehydrate(report.sessions, None, false).expect("rehydrates");

    // The live turn-two request is the whole prior history plus "two".
    let mut live_history = live.calls.borrow()[3].clone();
    assert_eq!(
        live_history[..4],
        [
            Message::user("one"),
            Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::text("checking"),
                    echo_use("toolu_a", "echo"),
                    echo_use("toolu_b", "missing"),
                ]
            ),
            Message::new(
                Role::User,
                vec![
                    echo_result("toolu_a"),
                    ContentBlock::ToolResult {
                        tool_use_id: "toolu_b".to_string(),
                        content: "unknown tool: missing".to_string(),
                        is_error: Some(true),
                    },
                ]
            ),
            Message::new(Role::Assistant, vec![echo_use("toolu_c", "echo")]),
        ]
    );
    live_history.push(Message::assistant("ok"));
    assert_eq!(resumed.conversation.messages(), &live_history[..]);
    assert_eq!(resumed.prior_turns, 2);
    assert_eq!(resumed.next_turn_index, 2);

    let next = CapturingTransport::new(vec![AssistantReply::new("three-reply")]);
    let mut resumed_trail = Vec::new();
    {
        let mut sink = WriterSink::new(&mut resumed_trail);
        execute_session_resumed(
            &echo_looped(&next).0,
            &mut sink,
            &meta(),
            std::io::Cursor::new(b"three\n".to_vec()),
            Vec::new(),
            resumed,
        )
        .expect("resumed run completes");
    }
    live_history.push(Message::user("three"));
    assert_eq!(next.calls.borrow()[0], live_history);
    let request: serde_json::Value = serde_json::from_str(
        String::from_utf8(resumed_trail)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(request["turn_index"], 2);
}

#[test]
fn session_resume_keeps_full_tool_result_in_trail_and_caps_its_provider_projection() {
    let full_result = "x".repeat(2_501);
    let first_transport = crate::tools::tests::BudgetTransport::new(vec![
        Ok(crate::tools::tests::tool_use_reply("toolu_large", "read")),
        Ok(AssistantReply::new("first done")),
    ]);
    let first_loop = ToolLoop::new(
        &first_transport,
        crate::tools::tests::large_result_registry(full_result.clone()),
        None,
    )
    .with_context_budget(Some(crate::tools::tests::context_budget(
        100_000, 1_000, 2_000,
    )));
    let mut trail = Vec::new();
    append_session_run(&first_loop, &mut trail, "sess-large-result", b"read file\n");

    let report = crate::log::parse_sessions(std::io::Cursor::new(trail))
        .expect("parses full tool result from the session trail");
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_eq!(
        report.sessions[0].turns[0].tools[0]
            .result
            .as_ref()
            .and_then(|result| result.result.as_deref()),
        Some(full_result.as_str())
    );
    let resumed = select_and_rehydrate(report.sessions, None, false).expect("rehydrates session");
    assert!(resumed.conversation.messages().iter().any(|message| {
        message.content.iter().any(|block| {
            matches!(block, ContentBlock::ToolResult { content, .. } if content == &full_result)
        })
    }));

    let next_transport =
        crate::tools::tests::BudgetTransport::new(vec![Ok(AssistantReply::new("next done"))]);
    let next_loop = ToolLoop::new(&next_transport, ToolRegistry::new(), None).with_context_budget(
        Some(crate::tools::tests::context_budget(100_000, 1_000, 2_000)),
    );
    let mut resumed_trail = Vec::new();
    {
        let mut sink = WriterSink::new(&mut resumed_trail);
        execute_session_resumed(
            &next_loop,
            &mut sink,
            &meta(),
            std::io::Cursor::new(b"next turn\n".to_vec()),
            Vec::new(),
            resumed,
        )
        .expect("resumed turn completes");
    }

    let requests = next_transport.requests.borrow();
    let projected_result = requests[0]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(content),
            _ => None,
        })
        .expect("resumed provider request carries the prior tool result");
    assert_eq!(
        projected_result,
        &format!(
            "{}{}",
            "x".repeat(2_000),
            crate::context::TOOL_RESULT_TRUNCATION_MARKER
        )
    );
}

#[test]
fn session_resume_echoes_thinking_signature_on_the_next_tool_continuation() {
    let first_thinking = ContentBlock::Thinking {
        thinking: "first private reasoning\npreserved exactly".to_string(),
        signature: "first-signature+/=".to_string(),
    };
    let first_tool_use = echo_use("toolu_before_resume", "echo");
    let first_transport = CapturingTransport::new(vec![
        tool_reply(vec![first_thinking.clone(), first_tool_use.clone()]),
        AssistantReply::new("first turn complete"),
    ]);
    let mut trail = Vec::new();
    append_session_run(
        &echo_looped(&first_transport).0,
        &mut trail,
        "sess-thinking",
        b"first turn\n",
    );

    let report = crate::log::parse_sessions(std::io::Cursor::new(trail)).expect("parses trail");
    let resumed = select_and_rehydrate(report.sessions, None, false).expect("rehydrates session");
    assert_eq!(
        resumed.conversation.messages()[1],
        Message::new(
            Role::Assistant,
            vec![first_thinking.clone(), first_tool_use.clone()]
        )
    );
    let prior_history = resumed.conversation.messages().to_vec();

    let second_thinking = ContentBlock::Thinking {
        thinking: "second round reasoning".to_string(),
        signature: "second-signature:=+/".to_string(),
    };
    let second_tool_use = echo_use("toolu_after_resume", "echo");
    let continued_transport = CapturingTransport::new(vec![
        tool_reply(vec![second_thinking.clone(), second_tool_use.clone()]),
        AssistantReply::new("second turn complete"),
    ]);
    let mut resumed_trail = Vec::new();
    {
        let mut sink = WriterSink::new(&mut resumed_trail);
        execute_session_resumed(
            &echo_looped(&continued_transport).0,
            &mut sink,
            &meta(),
            std::io::Cursor::new(b"second turn\n".to_vec()),
            Vec::new(),
            resumed,
        )
        .expect("resumed session completes");
    }

    let calls = continued_transport.calls.borrow();
    let mut expected_first_call = prior_history;
    expected_first_call.push(Message::user("second turn"));
    assert_eq!(calls[0], expected_first_call);

    let assistant_messages = calls[1]
        .iter()
        .filter(|message| message.role == Role::Assistant)
        .collect::<Vec<_>>();
    assert_eq!(assistant_messages.len(), 3);
    assert_eq!(
        assistant_messages[0].content,
        vec![first_thinking, first_tool_use]
    );
    assert_eq!(
        assistant_messages[1].content,
        vec![ContentBlock::text("first turn complete")]
    );
    assert_eq!(
        assistant_messages[2].content,
        vec![second_thinking, second_tool_use]
    );
}

/// A turn capped at the round limit resumes like the live history: every
/// round, then the capped reply without its unanswered `tool_use`.
#[test]
fn session_resume_strips_the_capped_replys_unanswered_tool_use() {
    let replies = (0..=TEST_TOOL_ROUND_LIMIT)
        .map(|i| crate::tools::tests::tool_use_reply(&format!("toolu_{i}"), "echo"))
        .collect();
    let (tool_loop, _) = echo_looped(CapturingTransport::new(replies));
    let mut trail = Vec::new();
    append_session_run(&tool_loop, &mut trail, "sess-1", b"go\n");

    let report = crate::log::parse_sessions(std::io::Cursor::new(trail)).expect("parses");
    let resumed = select_and_rehydrate(report.sessions, None, false).expect("rehydrates");
    let messages = resumed.conversation.messages();
    assert_eq!(messages.len(), 2 + 2 * TEST_TOOL_ROUND_LIMIT);
    assert_eq!(messages.last().unwrap(), &Message::assistant("calling"));
}

/// With several tool-bearing sessions on one trail, `--session` resumes
/// only the selected one's history.
#[test]
fn session_resume_selects_the_named_session_among_tool_sessions() {
    let mut trail = Vec::new();
    let first = CapturingTransport::new(tool_session_replies());
    append_session_run(&echo_looped(&first).0, &mut trail, "sess-1", b"one\ntwo\n");
    let second = CapturingTransport::new(vec![
        tool_reply(vec![echo_use("toolu_z", "echo")]),
        AssistantReply::new("z-done"),
    ]);
    append_session_run(&echo_looped(&second).0, &mut trail, "sess-2", b"zed\n");

    let report = crate::log::parse_sessions(std::io::Cursor::new(trail)).expect("parses");
    let resumed = select_and_rehydrate(report.sessions, Some("sess-2"), false).expect("rehydrates");
    assert_eq!(resumed.session_id, "sess-2");
    assert_eq!(resumed.next_turn_index, 1);
    assert_eq!(
        resumed.conversation.messages(),
        &[
            Message::user("zed"),
            Message::new(Role::Assistant, vec![echo_use("toolu_z", "echo")]),
            Message::new(Role::User, vec![echo_result("toolu_z")]),
            Message::assistant("z-done"),
        ]
    );
}

/// A tool-bearing trail written before `tool_round` existed carries no
/// round boundaries; it resumes as before — prompt and final reply only.
#[test]
fn session_resume_of_a_trail_without_tool_rounds_keeps_text_turns() {
    let live = CapturingTransport::new(tool_session_replies());
    let mut trail = Vec::new();
    append_session_run(&echo_looped(&live).0, &mut trail, "sess-1", b"one\ntwo\n");
    let legacy: String = String::from_utf8(trail)
        .unwrap()
        .lines()
        .filter(|line| !line.contains(r#""event":"tool_round""#))
        .map(|line| format!("{line}\n"))
        .collect();

    let report =
        crate::log::parse_sessions(std::io::Cursor::new(legacy.into_bytes())).expect("parses");
    let resumed = select_and_rehydrate(report.sessions, None, false).expect("rehydrates");
    assert_eq!(
        resumed.conversation.messages(),
        &[
            Message::user("one"),
            Message::assistant("done"),
            Message::user("two"),
            Message::assistant("ok"),
        ]
    );
    assert_eq!(resumed.next_turn_index, 2);
}

/// `log replay --index` selects a tool-bearing exchange by its global
/// trail index and reruns its request content through the current tool loop,
/// appending fresh request/tool/outcome events — the stored tool results
/// are never fed back.
#[test]
fn log_replay_reruns_a_tool_bearing_prompt_through_the_loop() {
    let recorded = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let record_ask = |replies: Vec<AssistantReply>, prompt: &str| {
        let sink: Box<dyn EventSink> = Box::new(CollectingSink(recorded.clone()));
        let mut sink = Rc::new(RefCell::new(sink));
        let (tool_loop, _) = echo_looped(CapturingTransport::new(replies));
        let participant = LocalParticipant::new(
            tool_loop.with_observer(tool_trail_observer(sink.clone())),
            meta(),
        );
        run_ask(&participant, &meta(), prompt, Vec::new(), &mut sink).expect("infallible");
    };
    let trail_text = |events: &[serde_json::Value]| -> Vec<u8> {
        events
            .iter()
            .map(|e| format!("{e}\n"))
            .collect::<String>()
            .into_bytes()
    };

    record_ask(
        vec![
            crate::tools::tests::tool_use_reply("toolu_1", "echo"),
            AssistantReply::new("first"),
        ],
        "use a tool",
    );
    let mut trail = trail_text(&recorded.borrow());
    let mut session = Vec::new();
    append_session_run(
        &looped(CapturingTransport::new(vec![AssistantReply::new("hi")])),
        &mut session,
        "sess-1",
        b"later\n",
    );
    trail.extend(session);

    let report = crate::log::parse_jsonl(std::io::Cursor::new(trail.clone())).expect("parses");
    assert_eq!(report.exchanges.len(), 2, "global indexing spans sessions");
    let (config, prompt, content) = replay_target(&report, Some(1), || {
        LegConfig::from_lookup(|key| (key == "ANTHROPIC_API_KEY").then(|| "secret".to_string()))
    })
    .expect("selects");
    assert_eq!(prompt, "use a tool");
    assert_eq!(content, vec![ContentBlock::text("use a tool")]);
    assert_eq!(config.model, "claude-test-model");
    assert_eq!(config.base_url, "https://api.anthropic.com");

    recorded.borrow_mut().clear();
    let rerun = CapturingTransport::new(vec![
        crate::tools::tests::tool_use_reply("toolu_9", "echo"),
        AssistantReply::new("rerun"),
    ]);
    {
        let sink: Box<dyn EventSink> = Box::new(CollectingSink(recorded.clone()));
        let mut sink = Rc::new(RefCell::new(sink));
        let (tool_loop, count) = echo_looped(&rerun);
        let participant = LocalParticipant::new(
            tool_loop.with_observer(tool_trail_observer(sink.clone())),
            meta(),
        );
        run_ask(&participant, &meta(), &prompt, Vec::new(), &mut sink).expect("infallible");
        assert_eq!(count.get(), 1, "the tool executes afresh");
    }
    assert_eq!(rerun.calls.borrow()[0], vec![Message::user("use a tool")]);

    trail.extend(trail_text(&recorded.borrow()));
    let report = crate::log::parse_jsonl(std::io::Cursor::new(trail)).expect("parses");
    assert_eq!(report.exchanges.len(), 3);
    assert_eq!(report.exchanges[2].request.prompt, "use a tool");
    assert_eq!(report.tools[2].len(), 1);
    assert_eq!(report.tools[2][0].call.tool_use_id, "toolu_9");
    assert!(report.tools[2][0].result.is_some());
}

#[test]
fn log_replay_preserves_image_blocks_in_the_provider_request_and_trail() {
    let image = ContentBlock::Image {
        source: crate::model::ImageSource::Base64 {
            media_type: "image/jpeg".to_string(),
            data: "AQID".to_string(),
        },
    };
    let content = vec![image, ContentBlock::text("describe this")];
    let report = crate::log::ParseReport {
        exchanges: vec![Exchange {
            request: crate::events::RequestRecord {
                ts_ms: 1,
                model: "recorded-model".to_string(),
                base_url: "https://recorded.example".to_string(),
                prompt: "describe this".to_string(),
                content: Some(content.clone()),
                session_id: None,
                turn_index: None,
            },
            outcome: Outcome::Ok {
                ts_ms: 2,
                duration_ms: 1,
                reply: "old answer".to_string(),
                content: None,
                input_tokens: None,
                output_tokens: None,
                stop_reason: None,
                attempts: None,
                session_id: None,
                turn_index: None,
            },
        }],
        tools: vec![Vec::new()],
        rounds: vec![Vec::new()],
        warnings: Vec::new(),
    };
    let (config, prompt, replay_content) = replay_target(&report, None, || {
        LegConfig::from_lookup(|key| (key == "ANTHROPIC_API_KEY").then(|| "secret".to_string()))
    })
    .expect("selects replay target");
    assert_eq!(replay_content, content);
    assert_eq!(config.model, "recorded-model");
    assert_eq!(config.base_url, "https://recorded.example");

    let transport = CapturingTransport::new(vec![AssistantReply::new("new answer")]);
    let meta = exchange_meta(&config);
    let participant = LocalParticipant::new(looped(&transport), meta.clone());
    let mut trail = Vec::new();
    {
        let mut sink = WriterSink::new(&mut trail);
        run_ask_with_content(
            &participant,
            &meta,
            &prompt,
            &replay_content,
            Vec::new(),
            &mut sink,
        )
        .expect("replays");
    }

    assert_eq!(
        transport.calls.borrow()[0],
        vec![Message::new(Role::User, content.clone())]
    );
    let replayed =
        crate::log::parse_jsonl(std::io::Cursor::new(trail)).expect("parses replay trail");
    assert_eq!(replayed.exchanges[0].request.content, Some(content));
}

/// A bad `--index` is reported as a usage error before the environment's
/// config is loaded, so a missing credential cannot mask it.
#[test]
fn replay_target_reports_a_bad_index_before_loading_config() {
    let report = crate::log::ParseReport::default();
    let err = replay_target(&report, Some(3), || {
        Err(LegError::Config("no credential".to_string()))
    })
    .unwrap_err();
    assert!(matches!(err, LegError::Usage(_)), "{err:?}");
}

#[test]
fn session_repl_warns_only_on_max_tokens() {
    let reply = |stop: StopReason| {
        AssistantReply::from_blocks(
            vec![ContentBlock::text("r")],
            crate::model::TokenUsage::default(),
            Some(stop),
        )
    };

    let transport = CapturingTransport::new(vec![reply(StopReason::EndTurn)]);
    let (_, warning) = run_repl(&transport, b"hi\n");
    assert_eq!(warning, "", "end_turn must not warn");

    let transport = CapturingTransport::new(vec![reply(StopReason::MaxTokens)]);
    let (_, warning) = run_repl(&transport, b"hi\n");
    assert_eq!(
        warning,
        "warning: reply truncated (stop_reason: max_tokens)\n"
    );
}

/// All three block kinds written to a real trail — a `tool_use` reply and a
/// `tool_result` follow-up request — are rehydrated verbatim by `--resume`.
#[test]
fn select_and_rehydrate_restores_tool_blocks_from_a_real_trail() {
    let mut trail = Vec::new();
    {
        let mut sink = WriterSink::new(&mut trail);
        let events = [
            ExchangeEvent::session_start(1, "sess-1"),
            ExchangeEvent::session_request(2, &meta(), "read a.txt", "sess-1", 0),
            ExchangeEvent::session_response_ok(3, 1, "", None, None, Some("tool_use"), "sess-1", 0)
                .with_content(&[tool_use_block()]),
            ExchangeEvent::session_request(4, &meta(), "", "sess-1", 1)
                .with_content(&[tool_result_block()]),
            ExchangeEvent::session_response_ok(
                5,
                1,
                "it says hello",
                None,
                None,
                None,
                "sess-1",
                1,
            )
            .with_content(&[ContentBlock::text("it says hello")]),
        ];
        for event in &events {
            sink.record(event).unwrap();
        }
    }

    let report = crate::log::parse_sessions(std::io::Cursor::new(trail)).expect("parses");
    let resumed = select_and_rehydrate(report.sessions, None, false).expect("rehydrates");
    assert_eq!(
        resumed.conversation.messages(),
        &[
            Message::user("read a.txt"),
            Message::new(Role::Assistant, vec![tool_use_block()]),
            Message::new(Role::User, vec![tool_result_block()]),
            Message::assistant("it says hello"),
        ]
    );
    assert_eq!(resumed.next_turn_index, 2);
}

#[test]
fn select_and_rehydrate_restores_conversation_and_next_turn_index() {
    let sessions = vec![crate::log::SessionRecord {
        session_id: "sess-1".to_string(),
        started: true,
        ended: true,
        declared_turns: Some(2),
        compactions: vec![],
        turns: vec![
            crate::log::SessionTurn {
                request: crate::events::RequestRecord {
                    ts_ms: 1,
                    model: "m".to_string(),
                    base_url: "u".to_string(),
                    prompt: "hi".to_string(),
                    content: None,
                    session_id: Some("sess-1".to_string()),
                    turn_index: Some(0),
                },
                rounds: vec![],
                tools: vec![],
                outcome: Some(Outcome::Ok {
                    ts_ms: 2,
                    duration_ms: 1,
                    reply: "hello".to_string(),
                    content: None,
                    input_tokens: None,
                    output_tokens: None,
                    stop_reason: None,
                    attempts: None,
                    session_id: Some("sess-1".to_string()),
                    turn_index: Some(0),
                }),
            },
            crate::log::SessionTurn {
                request: crate::events::RequestRecord {
                    ts_ms: 3,
                    model: "m".to_string(),
                    base_url: "u".to_string(),
                    prompt: "failed".to_string(),
                    content: None,
                    session_id: Some("sess-1".to_string()),
                    turn_index: Some(1),
                },
                rounds: vec![],
                tools: vec![],
                outcome: None,
            },
        ],
    }];

    let resumed = select_and_rehydrate(sessions, None, false).expect("rehydrates");
    assert_eq!(resumed.session_id, "sess-1");
    assert_eq!(resumed.next_turn_index, 2);
    assert_eq!(resumed.conversation.len(), 2);
    assert_eq!(resumed.prior_turns, 1);
}

#[test]
fn select_and_rehydrate_uses_latest_compaction_summary_and_retained_suffix() {
    let turn = |index: u64, prompt: &str, reply: &str| crate::log::SessionTurn {
        request: crate::events::RequestRecord {
            ts_ms: index * 10 + 1,
            model: "m".to_string(),
            base_url: "u".to_string(),
            prompt: prompt.to_string(),
            content: None,
            session_id: Some("sess-compact".to_string()),
            turn_index: Some(index),
        },
        rounds: vec![],
        tools: vec![],
        outcome: Some(Outcome::Ok {
            ts_ms: index * 10 + 2,
            duration_ms: 1,
            reply: reply.to_string(),
            content: None,
            input_tokens: None,
            output_tokens: None,
            stop_reason: None,
            attempts: None,
            session_id: Some("sess-compact".to_string()),
            turn_index: Some(index),
        }),
    };
    let resumed = select_and_rehydrate(
        vec![crate::log::SessionRecord {
            session_id: "sess-compact".to_string(),
            started: true,
            ended: false,
            declared_turns: None,
            turns: vec![turn(0, "discarded", "old"), turn(1, "retained", "kept")],
            compactions: vec![crate::events::CompactionRecord {
                ts_ms: 25,
                session_id: "sess-compact".to_string(),
                turn_index: 1,
                retained_from_turn_index: 1,
                first_kept_tool_round: None,
                summary: "summary of turn zero".to_string(),
            }],
        }],
        None,
        false,
    )
    .expect("resumes compacted session");

    assert_eq!(resumed.summary.as_deref(), Some("summary of turn zero"));
    assert_eq!(resumed.history_turn_indices, [1]);
    assert_eq!(resumed.next_turn_index, 2);
    assert_eq!(
        resumed.conversation.messages(),
        [Message::user("retained"), Message::assistant("kept")]
    );
}

#[test]
fn mid_turn_compaction_resume_keeps_tool_pairs_written_before_the_compaction_line() {
    let trail = concat!(
        "{\"event\":\"session_start\",\"ts_ms\":1,\"session_id\":\"sess-mid\"}\n",
        "{\"event\":\"request\",\"ts_ms\":2,\"model\":\"m\",\"base_url\":\"u\",\"prompt\":\"old\",\"session_id\":\"sess-mid\",\"turn_index\":0}\n",
        "{\"event\":\"response_ok\",\"ts_ms\":3,\"duration_ms\":1,\"reply\":\"old done\",\"session_id\":\"sess-mid\",\"turn_index\":0}\n",
        "{\"event\":\"request\",\"ts_ms\":4,\"model\":\"m\",\"base_url\":\"u\",\"prompt\":\"active\",\"session_id\":\"sess-mid\",\"turn_index\":1}\n",
        "{\"event\":\"tool_round\",\"ts_ms\":5,\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"read\",\"input\":{}}],\"session_id\":\"sess-mid\",\"turn_index\":1}\n",
        "{\"event\":\"tool_call\",\"ts_ms\":6,\"tool_use_id\":\"t1\",\"tool_name\":\"read\",\"input\":{},\"session_id\":\"sess-mid\",\"turn_index\":1}\n",
        "{\"event\":\"tool_result\",\"ts_ms\":7,\"tool_use_id\":\"t1\",\"tool_name\":\"read\",\"status\":\"completed\",\"result\":\"one\",\"session_id\":\"sess-mid\",\"turn_index\":1}\n",
        "{\"schema\":\"baton.exchange/v1\",\"event\":\"compaction\",\"ts_ms\":8,\"session_id\":\"sess-mid\",\"turn_index\":1,\"retained_from_turn_index\":1,\"summary\":\"earlier context\"}\n",
        "{\"event\":\"tool_round\",\"ts_ms\":9,\"content\":[{\"type\":\"tool_use\",\"id\":\"t2\",\"name\":\"read\",\"input\":{}}],\"session_id\":\"sess-mid\",\"turn_index\":1}\n",
        "{\"event\":\"tool_call\",\"ts_ms\":10,\"tool_use_id\":\"t2\",\"tool_name\":\"read\",\"input\":{},\"session_id\":\"sess-mid\",\"turn_index\":1}\n",
        "{\"event\":\"tool_result\",\"ts_ms\":11,\"tool_use_id\":\"t2\",\"tool_name\":\"read\",\"status\":\"completed\",\"result\":\"two\",\"session_id\":\"sess-mid\",\"turn_index\":1}\n",
        "{\"event\":\"response_ok\",\"ts_ms\":12,\"duration_ms\":1,\"reply\":\"done\",\"session_id\":\"sess-mid\",\"turn_index\":1}\n",
        "{\"event\":\"request\""
    );
    let report = crate::log::parse_sessions(std::io::Cursor::new(trail))
        .expect("parses complete turns before a partial tail");
    assert_eq!(report.warnings.len(), 1);
    let resumed =
        select_and_rehydrate(report.sessions, None, false).expect("rehydrates active turn");

    assert_eq!(resumed.history_turn_indices, [1]);
    assert_eq!(
        resumed.conversation.messages(),
        [
            Message::user("active"),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: "t1".to_string(),
                    name: "read".to_string(),
                    input: serde_json::json!({}),
                }]
            ),
            Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: "t1".to_string(),
                    content: "one".to_string(),
                    is_error: None,
                }]
            ),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: "t2".to_string(),
                    name: "read".to_string(),
                    input: serde_json::json!({}),
                }]
            ),
            Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: "t2".to_string(),
                    content: "two".to_string(),
                    is_error: None,
                }]
            ),
            Message::assistant("done"),
        ]
    );
}

#[test]
fn split_compaction_resume_drops_the_summarized_prefix_rounds() {
    let trail = concat!(
        "{\"event\":\"session_start\",\"ts_ms\":1,\"session_id\":\"sess-split\"}\n",
        "{\"event\":\"request\",\"ts_ms\":2,\"model\":\"m\",\"base_url\":\"u\",\"prompt\":\"old\",\"session_id\":\"sess-split\",\"turn_index\":0}\n",
        "{\"event\":\"response_ok\",\"ts_ms\":3,\"duration_ms\":1,\"reply\":\"old done\",\"session_id\":\"sess-split\",\"turn_index\":0}\n",
        "{\"event\":\"request\",\"ts_ms\":4,\"model\":\"m\",\"base_url\":\"u\",\"prompt\":\"active\",\"session_id\":\"sess-split\",\"turn_index\":1}\n",
        "{\"event\":\"tool_round\",\"ts_ms\":5,\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"read\",\"input\":{}}],\"session_id\":\"sess-split\",\"turn_index\":1}\n",
        "{\"event\":\"tool_call\",\"ts_ms\":6,\"tool_use_id\":\"t1\",\"tool_name\":\"read\",\"input\":{},\"session_id\":\"sess-split\",\"turn_index\":1}\n",
        "{\"event\":\"tool_result\",\"ts_ms\":7,\"tool_use_id\":\"t1\",\"tool_name\":\"read\",\"status\":\"completed\",\"result\":\"prefix result\",\"session_id\":\"sess-split\",\"turn_index\":1}\n",
        "{\"schema\":\"baton.exchange/v1\",\"event\":\"compaction\",\"ts_ms\":8,\"session_id\":\"sess-split\",\"turn_index\":1,\"retained_from_turn_index\":1,\"first_kept_tool_round\":1,\"summary\":\"prefix summarized\"}\n",
        "{\"event\":\"tool_round\",\"ts_ms\":9,\"content\":[{\"type\":\"tool_use\",\"id\":\"t2\",\"name\":\"read\",\"input\":{}}],\"session_id\":\"sess-split\",\"turn_index\":1}\n",
        "{\"event\":\"tool_call\",\"ts_ms\":10,\"tool_use_id\":\"t2\",\"tool_name\":\"read\",\"input\":{},\"session_id\":\"sess-split\",\"turn_index\":1}\n",
        "{\"event\":\"tool_result\",\"ts_ms\":11,\"tool_use_id\":\"t2\",\"tool_name\":\"read\",\"status\":\"completed\",\"result\":\"kept result\",\"session_id\":\"sess-split\",\"turn_index\":1}\n",
        "{\"event\":\"response_ok\",\"ts_ms\":12,\"duration_ms\":1,\"reply\":\"done\",\"session_id\":\"sess-split\",\"turn_index\":1}\n",
        "{\"event\":\"session_end\",\"ts_ms\":13,\"session_id\":\"sess-split\",\"turns\":2}\n"
    );
    let report = crate::log::parse_sessions(std::io::Cursor::new(trail)).expect("parses trail");
    assert!(report.warnings.is_empty());
    let resumed =
        select_and_rehydrate(report.sessions, None, false).expect("rehydrates split session");

    assert_eq!(resumed.summary.as_deref(), Some("prefix summarized"));
    assert_eq!(resumed.history_turn_indices, [1]);
    assert_eq!(
        resumed.conversation.messages(),
        [
            Message::user("active"),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: "t2".to_string(),
                    name: "read".to_string(),
                    input: serde_json::json!({}),
                }]
            ),
            Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: "t2".to_string(),
                    content: "kept result".to_string(),
                    is_error: None,
                }]
            ),
            Message::assistant("done"),
        ],
        "resume keeps the anchor, the kept round, and the reply — the summarized prefix never replays"
    );
}

#[test]
fn split_compaction_resume_sums_repeat_split_boundaries() {
    let round = |ts_ms: u64, id: &str, result: &str| {
        let mut lines = String::new();
        lines.push_str(&format!("{{\"event\":\"tool_round\",\"ts_ms\":{ts_ms},\"content\":[{{\"type\":\"tool_use\",\"id\":\"{id}\",\"name\":\"read\",\"input\":{{}}}}],\"session_id\":\"sess-again\",\"turn_index\":1}}\n"));
        lines.push_str(&format!("{{\"event\":\"tool_call\",\"ts_ms\":{},\"tool_use_id\":\"{id}\",\"tool_name\":\"read\",\"input\":{{}},\"session_id\":\"sess-again\",\"turn_index\":1}}\n", ts_ms + 1));
        lines.push_str(&format!("{{\"event\":\"tool_result\",\"ts_ms\":{},\"tool_use_id\":\"{id}\",\"tool_name\":\"read\",\"status\":\"completed\",\"result\":\"{result}\",\"session_id\":\"sess-again\",\"turn_index\":1}}\n", ts_ms + 2));
        lines
    };
    let compaction = |ts_ms: u64, kept_round: u64| {
        format!(
            "{{\"schema\":\"baton.exchange/v1\",\"event\":\"compaction\",\"ts_ms\":{ts_ms},\"session_id\":\"sess-again\",\"turn_index\":1,\"retained_from_turn_index\":1,\"first_kept_tool_round\":{kept_round},\"summary\":\"split\"}}\n"
        )
    };
    let trail = format!(
        concat!(
            "{{\"event\":\"session_start\",\"ts_ms\":1,\"session_id\":\"sess-again\"}}\n",
            "{{\"event\":\"request\",\"ts_ms\":2,\"model\":\"m\",\"base_url\":\"u\",\"prompt\":\"active\",\"session_id\":\"sess-again\",\"turn_index\":1}}\n",
            "{}{}{}{}{}",
            "{{\"event\":\"response_ok\",\"ts_ms\":30,\"duration_ms\":1,\"reply\":\"done\",\"session_id\":\"sess-again\",\"turn_index\":1}}\n",
            "{{\"event\":\"session_end\",\"ts_ms\":31,\"session_id\":\"sess-again\",\"turns\":2}}\n"
        ),
        round(3, "t1", "one"),
        compaction(10, 1),
        round(11, "t2", "two"),
        compaction(20, 1),
        round(21, "t3", "three"),
    );
    let report = crate::log::parse_sessions(std::io::Cursor::new(trail)).expect("parses trail");
    assert!(report.warnings.is_empty());
    let resumed = select_and_rehydrate(report.sessions, None, false).expect("rehydrates");

    assert_eq!(resumed.summary.as_deref(), Some("split"));
    assert_eq!(
        resumed.conversation.messages(),
        [
            Message::user("active"),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: "t3".to_string(),
                    name: "read".to_string(),
                    input: serde_json::json!({}),
                }]
            ),
            Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: "t3".to_string(),
                    content: "three".to_string(),
                    is_error: None,
                }]
            ),
            Message::assistant("done"),
        ],
        "repeat splits of one turn accumulate into the full skipped prefix"
    );
}

#[test]
fn session_compacts_before_a_normal_turn_without_an_extra_trail_pair_or_turn_index() {
    let transport =
        crate::tools::tests::BudgetTransport::new(vec![Ok(AssistantReply::new("current answer"))]);
    let tool_loop = ToolLoop::new(transport, ToolRegistry::new(), None)
        .with_context_budget(Some(crate::tools::tests::context_budget(2_000, 200, 200)));
    let mut trail = Vec::new();
    let mut warning = Vec::new();
    let mut history = Conversation::new();
    history.push_user("old context ".repeat(1_000));
    history.push_assistant("old answer");

    {
        let mut sink = WriterSink::new(&mut trail);
        run_session_repl_with_warning_and_system_prompt(
            &tool_loop,
            &mut sink,
            &meta(),
            std::io::Cursor::new("next turn\n/exit\n"),
            Vec::new(),
            "sess-summary".to_string(),
            history,
            1,
            &mut warning,
            None,
        )
        .expect("session turn completes after compaction");
    }

    let values = String::from_utf8(trail)
        .expect("trail is UTF-8")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("valid trail event"))
        .collect::<Vec<_>>();
    let requests = values
        .iter()
        .filter(|event| event["event"] == "request")
        .collect::<Vec<_>>();
    let responses = values
        .iter()
        .filter(|event| event["event"] == "response_ok")
        .collect::<Vec<_>>();
    let compactions = values
        .iter()
        .filter(|event| event["event"] == "compaction")
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 1);
    assert_eq!(responses.len(), 1);
    assert_eq!(compactions.len(), 1);
    assert_eq!(requests[0]["turn_index"], 1);
    assert_eq!(responses[0]["turn_index"], 1);
    assert_eq!(compactions[0]["turn_index"], 1);
    assert_eq!(values.last().unwrap()["turns"], 2);
    assert!(!values.iter().any(|event| event["turn_index"] == 2));
}

/// A trail written by a run with fallback routes records the model that
/// served each round and the model that served the turn's reply.
#[test]
fn a_fallback_trail_rehydrates_each_round_with_the_model_that_served_it() {
    let trail = concat!(
        "{\"event\":\"session_start\",\"ts_ms\":1,\"session_id\":\"sess-fb\"}
",
        "{\"event\":\"request\",\"ts_ms\":2,\"model\":\"fallback-model\",\"base_url\":\"u\",\"prompt\":\"go\",\"session_id\":\"sess-fb\",\"turn_index\":0}
",
        "{\"event\":\"tool_round\",\"ts_ms\":3,\"model\":\"primary-model\",\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"read\",\"input\":{}}],\"session_id\":\"sess-fb\",\"turn_index\":0}
",
        "{\"event\":\"tool_call\",\"ts_ms\":4,\"tool_use_id\":\"t1\",\"tool_name\":\"read\",\"input\":{},\"session_id\":\"sess-fb\",\"turn_index\":0}
",
        "{\"event\":\"tool_result\",\"ts_ms\":5,\"tool_use_id\":\"t1\",\"tool_name\":\"read\",\"status\":\"completed\",\"result\":\"one\",\"session_id\":\"sess-fb\",\"turn_index\":0}
",
        "{\"event\":\"response_ok\",\"ts_ms\":6,\"duration_ms\":1,\"reply\":\"done\",\"session_id\":\"sess-fb\",\"turn_index\":0}
",
    );

    let report = crate::log::parse_sessions(std::io::Cursor::new(trail)).expect("parses");
    let resumed = select_and_rehydrate(report.sessions, None, true).expect("rehydrates");
    let models: Vec<Option<&str>> = resumed
        .conversation
        .messages()
        .iter()
        .map(|message| message.model.as_deref())
        .collect();
    assert_eq!(
        models,
        vec![None, Some("primary-model"), None, Some("fallback-model")],
        "the round keeps the model that served it and the reply the turn's serving model"
    );
}

/// A fallback-enabled session writes its boundary before the sink is
/// released: a deferred sink holds the records until the turn ends.
#[test]
fn a_fallback_session_writes_its_session_boundary() {
    let transport = CapturingTransport::new(vec![AssistantReply::new("answer")]);
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut sink: Box<dyn EventSink> =
        Box::new(DeferredSink::new(Box::new(CollectingSink(events.clone()))));
    let tool_loop = ToolLoop::new(transport, ToolRegistry::new(), None);
    let mut input = std::io::Cursor::new(Vec::new());
    let mut output = Vec::new();

    execute_session_with_system_prompt(
        &tool_loop,
        sink.as_mut(),
        &meta(),
        &mut input,
        &mut output,
        "sess-fallback".to_string(),
        None,
    )
    .expect("the session ends cleanly");

    let kinds: Vec<String> = events
        .borrow()
        .iter()
        .map(|event| event["event"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(kinds, vec!["session_start", "session_end"]);
}

/// A session exchange names the model that served the turn: with fallback
/// routes that may be a route other than the configured primary.
#[test]
fn a_session_exchange_names_the_model_that_served_the_turn() {
    let transport = crate::tools::tests::FallbackTransport {
        replies: std::cell::RefCell::new(std::collections::VecDeque::from(vec![
            AssistantReply::new("answer"),
        ])),
        calls: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
        fallback: true,
        served: std::cell::Cell::new(0),
    };
    let tool_loop = ToolLoop::new(transport, ToolRegistry::new(), None);
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut sink: Box<dyn EventSink> = Box::new(CollectingSink(events.clone()));
    let mut resumed = ResumedSession {
        session_id: "sess-fallback".to_string(),
        conversation: Conversation::new(),
        prior_turns: 0,
        next_turn_index: 0,
        summary: None,
        history_turn_indices: Vec::new(),
    };
    let mut output = Vec::new();

    let request = crate::message::MessageEnvelope::new(
        "m-1",
        "c-1",
        "external",
        "leg",
        crate::message::MessageKind::Request,
        "hello",
        1,
    );
    let raw = serde_json::to_string(&request).expect("the request envelope serializes");

    execute_exchange_session_core(
        &tool_loop,
        &meta(),
        &raw,
        &mut output,
        sink.as_mut(),
        &mut resumed,
        None,
    )
    .expect("the turn runs");

    let response: serde_json::Value =
        serde_json::from_str(String::from_utf8(output).unwrap().trim())
            .expect("the envelope parses");
    assert_eq!(
        response["exchange"]["exchange"]["request"]["model"], "fallback-model",
        "the nested request record names the model that served the turn"
    );
}

/// The same trail without fallback routes rehydrates with no model at all.
#[test]
fn a_trail_without_fallback_routes_rehydrates_without_models() {
    let trail = concat!(
        "{\"event\":\"session_start\",\"ts_ms\":1,\"session_id\":\"sess-fb\"}
",
        "{\"event\":\"request\",\"ts_ms\":2,\"model\":\"fallback-model\",\"base_url\":\"u\",\"prompt\":\"go\",\"session_id\":\"sess-fb\",\"turn_index\":0}
",
        "{\"event\":\"tool_round\",\"ts_ms\":3,\"model\":\"primary-model\",\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"read\",\"input\":{}}],\"session_id\":\"sess-fb\",\"turn_index\":0}
",
        "{\"event\":\"tool_call\",\"ts_ms\":4,\"tool_use_id\":\"t1\",\"tool_name\":\"read\",\"input\":{},\"session_id\":\"sess-fb\",\"turn_index\":0}
",
        "{\"event\":\"tool_result\",\"ts_ms\":5,\"tool_use_id\":\"t1\",\"tool_name\":\"read\",\"status\":\"completed\",\"result\":\"one\",\"session_id\":\"sess-fb\",\"turn_index\":0}
",
        "{\"event\":\"response_ok\",\"ts_ms\":6,\"duration_ms\":1,\"reply\":\"done\",\"session_id\":\"sess-fb\",\"turn_index\":0}
",
    );

    let report = crate::log::parse_sessions(std::io::Cursor::new(trail)).expect("parses");
    let resumed = select_and_rehydrate(report.sessions, None, false).expect("rehydrates");
    let models: Vec<Option<&str>> = resumed
        .conversation
        .messages()
        .iter()
        .map(|message| message.model.as_deref())
        .collect();
    assert_eq!(models, vec![None, None, None, None]);
}

#[test]
fn select_and_rehydrate_requires_session_id_when_ambiguous() {
    let sessions = vec![
        crate::log::SessionRecord {
            session_id: "sess-1".to_string(),
            started: true,
            ended: true,
            declared_turns: Some(0),
            turns: vec![],
            compactions: vec![],
        },
        crate::log::SessionRecord {
            session_id: "sess-2".to_string(),
            started: true,
            ended: true,
            declared_turns: Some(0),
            turns: vec![],
            compactions: vec![],
        },
    ];
    assert!(matches!(
        select_and_rehydrate(sessions, None, false).unwrap_err(),
        LegError::Usage(_)
    ));
}

#[test]
fn select_and_rehydrate_errors_on_empty_trail() {
    assert!(matches!(
        select_and_rehydrate(vec![], None, false).unwrap_err(),
        LegError::Usage(_)
    ));
}

#[test]
fn execute_log_show_writes_a_block_per_exchange() {
    let exchanges = vec![Exchange {
        request: crate::events::RequestRecord {
            ts_ms: 1_700_000_000_000,
            model: "m".to_string(),
            base_url: "u".to_string(),
            prompt: "hello".to_string(),
            content: None,
            session_id: None,
            turn_index: None,
        },
        outcome: Outcome::Ok {
            ts_ms: 1_700_000_000_420,
            duration_ms: 418,
            reply: "hi there".to_string(),
            content: None,
            input_tokens: None,
            output_tokens: None,
            stop_reason: None,
            attempts: None,
            session_id: None,
            turn_index: None,
        },
    }];
    let report = crate::log::ParseReport {
        tools: vec![Vec::new()],
        rounds: vec![Vec::new()],
        exchanges,
        warnings: Vec::new(),
    };
    let mut buf = Vec::new();
    execute_log_show(&report, &mut buf).expect("writes");
    let text = String::from_utf8(buf).unwrap();
    assert!(text.contains("#1"));
    assert!(text.contains("hello"));
}

#[test]
fn execute_log_show_summarizes_tool_round_thinking_without_payloads() {
    let image_payload = "not-visible-image-payload";
    let round_content = vec![
        ContentBlock::Thinking {
            thinking: "reasoning from intermediate round".to_string(),
            signature: "hidden-thinking-signature".to_string(),
        },
        ContentBlock::Image {
            source: crate::model::ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: image_payload.to_string(),
            },
        },
        echo_use("toolu_round", "echo"),
    ];
    let events = [
        ExchangeEvent::session_request(1, &meta(), "inspect", "sess-log-show", 0),
        ExchangeEvent::ToolRound {
            schema: crate::events::SCHEMA,
            ts_ms: 2,
            content: round_content.clone(),
            model: None,
            session_id: Some("sess-log-show".to_string()),
            turn_index: Some(0),
        },
        ExchangeEvent::session_response_ok(3, 1, "done", None, None, None, "sess-log-show", 0),
    ];
    let mut trail = Vec::new();
    {
        let mut sink = WriterSink::new(&mut trail);
        for event in &events {
            sink.record(event).expect("writes event");
        }
    }

    let report = crate::log::parse_jsonl(std::io::Cursor::new(trail)).expect("parses trail");
    assert_eq!(
        report.rounds,
        vec![vec![crate::log::RoundRecord {
            content: round_content,
            model: None,
        }]]
    );

    let mut output = Vec::new();
    execute_log_show(&report, &mut output).expect("renders log");
    let rendered = String::from_utf8(output).unwrap();
    assert!(
        rendered.contains(
            "tool round 1 thinking: reasoning from intermediate round (signature retained)"
        )
    );
    assert!(rendered.contains("tool round 1 image: image/png"));
    assert!(!rendered.contains("hidden-thinking-signature"));
    assert!(!rendered.contains(image_payload));
}

#[test]
fn execute_log_show_on_empty_log_writes_nothing() {
    let mut buf = Vec::new();
    execute_log_show(&crate::log::ParseReport::default(), &mut buf).expect("writes");
    assert!(buf.is_empty());
}

#[test]
fn select_exchange_defaults_to_last_and_validates_range() {
    let exchanges = vec![
        Exchange {
            request: crate::events::RequestRecord {
                ts_ms: 1,
                model: "m".to_string(),
                base_url: "u".to_string(),
                prompt: "a".to_string(),
                content: None,
                session_id: None,
                turn_index: None,
            },
            outcome: Outcome::Ok {
                ts_ms: 2,
                duration_ms: 1,
                reply: "ra".to_string(),
                content: None,
                input_tokens: None,
                output_tokens: None,
                stop_reason: None,
                attempts: None,
                session_id: None,
                turn_index: None,
            },
        },
        Exchange {
            request: crate::events::RequestRecord {
                ts_ms: 3,
                model: "m".to_string(),
                base_url: "u".to_string(),
                prompt: "b".to_string(),
                content: None,
                session_id: None,
                turn_index: None,
            },
            outcome: Outcome::Ok {
                ts_ms: 4,
                duration_ms: 1,
                reply: "rb".to_string(),
                content: None,
                input_tokens: None,
                output_tokens: None,
                stop_reason: None,
                attempts: None,
                session_id: None,
                turn_index: None,
            },
        },
    ];
    assert_eq!(
        select_exchange(&exchanges, None).unwrap().request.prompt,
        "b"
    );
    assert_eq!(
        select_exchange(&exchanges, Some(1)).unwrap().request.prompt,
        "a"
    );
    assert!(select_exchange(&exchanges, Some(3)).is_err());
    assert!(select_exchange(&[], None).is_err());
}

// -- `leg exchange` --------------------------------------------------

#[test]
fn parse_args_exchange_bare_defaults_both_paths_to_none() {
    assert_eq!(
        parse_args(&argv(&["exchange"])).unwrap(),
        Some(Command::Exchange {
            in_path: None,
            out_path: None,
            session: None,
            session_id_out: None,
            stream_json: false,
        })
    );
}

#[test]
fn parse_args_exchange_accepts_in_and_out() {
    assert_eq!(
        parse_args(&argv(&["exchange", "--in", "/tmp/a", "--out", "/tmp/b"])).unwrap(),
        Some(Command::Exchange {
            in_path: Some("/tmp/a".to_string()),
            out_path: Some("/tmp/b".to_string()),
            session: None,
            session_id_out: None,
            stream_json: false,
        })
    );
}

#[test]
fn parse_args_exchange_accepts_session_flags_in_either_order() {
    assert_eq!(
        parse_args(&argv(&[
            "exchange",
            "--session-id-out",
            "/tmp/id",
            "--session",
            "sess-1",
        ]))
        .unwrap(),
        Some(Command::Exchange {
            in_path: None,
            out_path: None,
            session: Some(ExchangeSession::Existing("sess-1".to_string())),
            session_id_out: Some("/tmp/id".to_string()),
            stream_json: false,
        })
    );
    assert_eq!(
        parse_args(&argv(&[
            "exchange",
            "--new-session",
            "--session-id-out",
            "/tmp/id",
        ]))
        .unwrap(),
        Some(Command::Exchange {
            in_path: None,
            out_path: None,
            session: Some(ExchangeSession::New),
            session_id_out: Some("/tmp/id".to_string()),
            stream_json: false,
        })
    );
}

#[test]
fn parse_args_exchange_accepts_a_preallocated_native_session_id() {
    assert_eq!(
        parse_args(&argv(&[
            "exchange",
            "--session-id-out",
            "/tmp/id",
            "--new-session-id",
            "sess-12-34-5",
            "--stream-json",
        ]))
        .unwrap(),
        Some(Command::Exchange {
            in_path: None,
            out_path: None,
            session: Some(ExchangeSession::NewWithId("sess-12-34-5".to_string())),
            session_id_out: Some("/tmp/id".to_string()),
            stream_json: true,
        })
    );
}

#[test]
fn parse_args_exchange_rejects_invalid_or_conflicting_preallocated_ids() {
    for id in ["other-12-34", "sess-12", "sess-a-34", "sess-12-34/../x"] {
        assert!(
            parse_args(&argv(&["exchange", "--new-session-id", id])).is_err(),
            "accepted invalid preallocated id {id:?}"
        );
    }
    assert!(parse_args(&argv(&["exchange", "--new-session-id"])).is_err());
    assert!(
        parse_args(&argv(&[
            "exchange",
            "--new-session-id",
            "sess-12-34",
            "--new-session"
        ]))
        .is_err()
    );
    assert!(
        parse_args(&argv(&[
            "exchange",
            "--session",
            "sess-12-34",
            "--new-session-id",
            "sess-12-35"
        ]))
        .is_err()
    );
}

#[test]
fn parse_args_exchange_rejects_conflicting_or_incomplete_session_flags() {
    assert!(
        parse_args(&argv(
            &["exchange", "--session", "sess-1", "--new-session",]
        ))
        .is_err()
    );
    assert!(
        parse_args(&argv(
            &["exchange", "--new-session", "--session", "sess-1",]
        ))
        .is_err()
    );
    assert!(
        parse_args(&argv(&["exchange", "--session", "--new-session"])).is_err(),
        "--new-session must not be consumed as the --session id"
    );
    assert!(parse_args(&argv(&["exchange", "--session-id-out", "/tmp/id"])).is_err());
    assert!(parse_args(&argv(&["exchange", "--session"])).is_err());
    assert!(parse_args(&argv(&["exchange", "--session-id-out"])).is_err());
}

#[test]
fn parse_args_exchange_missing_in_value_is_usage_error() {
    assert!(parse_args(&argv(&["exchange", "--in"])).is_err());
}

#[test]
fn parse_args_exchange_accepts_stream_json_with_session_id_out() {
    assert_eq!(
        parse_args(&argv(&[
            "exchange",
            "--new-session",
            "--session-id-out",
            "/tmp/id",
            "--stream-json",
        ]))
        .unwrap(),
        Some(Command::Exchange {
            in_path: None,
            out_path: None,
            session: Some(ExchangeSession::New),
            session_id_out: Some("/tmp/id".to_string()),
            stream_json: true,
        })
    );
}

#[test]
fn parse_args_exchange_rejects_stream_json_with_out() {
    assert!(matches!(
        parse_args(&argv(&[
            "exchange",
            "--out",
            "/tmp/response",
            "--stream-json",
        ])),
        Err(LegError::Usage(message)) if message.contains("--stream-json")
    ));
}

#[test]
fn preallocated_session_trail_refuses_an_existing_file_without_overwriting_it() {
    let directory = std::env::temp_dir().join(format!(
        "leg-preallocated-session-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("sess-12-34.jsonl");
    std::fs::write(&path, "existing trail\n").unwrap();

    assert!(open_session_event_sink(&path, true).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "existing trail\n");
    std::fs::remove_dir_all(directory).unwrap();
}

#[cfg(unix)]
#[test]
fn resumed_session_skips_session_start_hook_but_runs_session_end_hook() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let directory = std::env::temp_dir().join(format!(
        "leg-session-hook-boundary-{}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&directory).expect("create temporary directory");
    let _cleanup = Cleanup(directory.clone());
    let trace = directory.join("events.jsonl");
    let quote = |path: &std::path::Path| format!("'{}'", path.display());
    let hook_path = directory.join("record-event");
    std::fs::write(
        &hook_path,
        format!(
            "#!/bin/sh\npayload=\"$(cat)\"\nprintf '%s\\n' \"$payload\" >> {}\n",
            quote(&trace)
        ),
    )
    .expect("write lifecycle hook");
    let mut permissions = std::fs::metadata(&hook_path)
        .expect("hook metadata")
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&hook_path, permissions).expect("make hook executable");

    let config_path = directory.join("hooks.json");
    let contents = serde_json::json!({
        "version": 1,
        "hooks": [
            { "id": "session-start", "event": "SessionStart", "command": hook_path },
            { "id": "turn-start", "event": "TurnStart", "command": hook_path },
            { "id": "turn-end", "event": "TurnEnd", "command": hook_path },
            { "id": "session-end", "event": "SessionEnd", "command": hook_path },
        ]
    })
    .to_string();
    let hooks = crate::hooks::load_hook_set(
        &crate::hooks::HookConfigPaths {
            explicit: Some(config_path.clone()),
            ..Default::default()
        },
        |path| {
            if path == config_path {
                Ok(contents.clone())
            } else {
                Err(std::io::ErrorKind::NotFound.into())
            }
        },
    )
    .expect("load lifecycle hook config");

    let make_loop = |reply: &str| {
        ToolLoop::new(
            FakeTransport(Ok(AssistantReply::new(reply))),
            ToolRegistry::new().with_hook_config(hooks.clone(), None),
            None,
        )
    };
    let mut sink = NoopSink;
    let mut output = Vec::new();
    execute_session(
        &make_loop("fresh reply"),
        &mut sink,
        &meta(),
        std::io::Cursor::new(b"fresh turn\n".to_vec()),
        &mut output,
        "sess-hooks".to_string(),
    )
    .expect("fresh session completes");

    let mut resumed_output = Vec::new();
    execute_session_resumed(
        &make_loop("resumed reply"),
        &mut sink,
        &meta(),
        std::io::Cursor::new(b"resumed turn\n".to_vec()),
        &mut resumed_output,
        ResumedSession {
            session_id: "sess-hooks".to_string(),
            conversation: Conversation::new(),
            prior_turns: 1,
            next_turn_index: 1,
            summary: None,
            history_turn_indices: Vec::new(),
        },
    )
    .expect("resumed session completes");

    let payloads: Vec<serde_json::Value> = std::fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        payloads
            .iter()
            .map(|payload| payload["hook_event_name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "SessionStart",
            "TurnStart",
            "TurnEnd",
            "SessionEnd",
            "TurnStart",
            "TurnEnd",
            "SessionEnd",
        ]
    );
    assert_eq!(payloads[0]["session_id"], "sess-hooks");
    assert_eq!(payloads[1]["turn_index"], 0);
    assert_eq!(payloads[4]["turn_index"], 1);
    assert_eq!(payloads[6]["turns"], 2);
}

#[test]
fn parse_args_exchange_unexpected_argument_is_usage_error() {
    assert!(parse_args(&argv(&["exchange", "--who"])).is_err());
}

#[test]
fn parse_exchange_request_valid_envelope_passes_through_unchanged() {
    let envelope = MessageEnvelope::new(
        "m-1",
        "c-1",
        "user",
        "assistant",
        MessageKind::Request,
        "hello",
        1_700_000_000_000,
    );
    let raw = serde_json::to_string(&envelope).unwrap();
    let (request, mode) = parse_exchange_request(&raw).unwrap();
    assert_eq!(mode, ExchangeMode::Envelope);
    assert_eq!(request, envelope);
}

#[test]
fn invalid_inline_image_is_rejected_before_provider_invocation() {
    let participant = LocalParticipant::new(PanicTransport, meta());
    let mut envelope = MessageEnvelope::new(
        "m-image-invalid",
        "c-image-invalid",
        "user",
        "assistant",
        MessageKind::Request,
        "describe",
        1_700_000_000_000,
    );
    envelope.content = Some(vec![ContentBlock::Image {
        source: crate::model::ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "aGVsbG8=".to_string(),
        },
    }]);
    let raw = serde_json::to_string(&envelope).unwrap();
    let mut output = Vec::new();

    let error = execute_exchange_core(&participant, &meta(), &raw, &mut output, &mut NoopSink)
        .expect_err("invalid inline image must fail at the envelope boundary");

    assert!(
        error
            .to_string()
            .contains("supported JPEG, PNG, GIF, or WebP")
    );
    assert!(output.is_empty());
}

#[test]
fn supported_mime_mismatch_is_rejected_before_provider_invocation() {
    let participant = LocalParticipant::new(PanicTransport, meta());
    let mut envelope = MessageEnvelope::new(
        "m-image-mismatch",
        "c-image-mismatch",
        "user",
        "assistant",
        MessageKind::Request,
        "describe",
        1_700_000_000_000,
    );
    envelope.content = Some(vec![ContentBlock::Image {
        source: crate::model::ImageSource::Base64 {
            media_type: "image/jpeg".to_string(),
            data: "iVBORw0KGgo=".to_string(),
        },
    }]);
    let raw = serde_json::to_string(&envelope).unwrap();
    let mut output = Vec::new();

    let error = execute_exchange_core(&participant, &meta(), &raw, &mut output, &mut NoopSink)
        .expect_err("declared MIME mismatch must fail at the envelope boundary");

    assert!(error.to_string().contains("MIME type does not match"));
    assert!(output.is_empty());
}

#[test]
fn parse_exchange_request_plain_text_synthesizes_a_request() {
    let (request, mode) = parse_exchange_request("hello there\n").unwrap();
    assert_eq!(mode, ExchangeMode::PlainText);
    assert_eq!(request.body, "hello there");
    assert_eq!(request.kind, MessageKind::Request);
}

#[test]
fn parse_exchange_request_trims_trailing_newline_only_preserves_trailing_spaces() {
    let (request, _) = parse_exchange_request("hello   \r\n").unwrap();
    assert_eq!(request.body, "hello   ");
}

#[test]
fn execute_exchange_core_envelope_mode_success_writes_full_response_envelope() {
    let participant =
        LocalParticipant::new(FakeTransport(Ok(AssistantReply::new("hi there"))), meta());
    let envelope = MessageEnvelope::new(
        "m-1",
        "c-1",
        "user",
        "assistant",
        MessageKind::Request,
        "hello",
        1_700_000_000_000,
    );
    let raw = serde_json::to_string(&envelope).unwrap();
    let mut buf = Vec::new();
    execute_exchange_core(&participant, &meta(), &raw, &mut buf, &mut NoopSink)
        .expect("infallible");
    let printed = String::from_utf8(buf).unwrap();
    let value: serde_json::Value = serde_json::from_str(printed.trim()).expect("valid json");
    assert_eq!(value["kind"], "response");
    assert_eq!(value["body"], "hi there");
    assert_eq!(value["exchange"]["schema"], crate::events::SCHEMA);
}

#[test]
fn execute_exchange_core_envelope_mode_error_still_writes_full_error_envelope() {
    let participant = LocalParticipant::new(
        FakeTransport(Err(LegError::Auth("bad credentials".to_string()))),
        meta(),
    );
    let envelope = MessageEnvelope::new(
        "m-1",
        "c-1",
        "user",
        "assistant",
        MessageKind::Request,
        "hello",
        1_700_000_000_000,
    );
    let raw = serde_json::to_string(&envelope).unwrap();
    let mut buf = Vec::new();
    let err = execute_exchange_core(&participant, &meta(), &raw, &mut buf, &mut NoopSink)
        .expect_err("delivered errors must fail the command");
    assert_eq!(err.kind(), "turn_failure");
    let printed = String::from_utf8(buf).unwrap();
    let value: serde_json::Value = serde_json::from_str(printed.trim()).expect("valid json");
    assert_eq!(value["kind"], "error");
    assert_eq!(value["body"], "authentication error: bad credentials");
}

#[test]
fn execute_exchange_core_plain_text_success_writes_only_the_reply_body() {
    let participant =
        LocalParticipant::new(FakeTransport(Ok(AssistantReply::new("hi there"))), meta());
    let mut buf = Vec::new();
    execute_exchange_core(&participant, &meta(), "hello", &mut buf, &mut NoopSink)
        .expect("infallible");
    assert_eq!(String::from_utf8(buf).unwrap(), "hi there\n");
}

#[test]
fn execute_exchange_core_plain_text_failure_writes_nothing_and_returns_error() {
    let participant = LocalParticipant::new(
        FakeTransport(Err(LegError::Auth("bad credentials".to_string()))),
        meta(),
    );
    let mut buf = Vec::new();
    let err = execute_exchange_core(&participant, &meta(), "hello", &mut buf, &mut NoopSink)
        .expect_err("delivered errors must fail the command");
    assert_eq!(err.kind(), "turn_failure");
    assert!(buf.is_empty(), "plain-text failure must leave stdout empty");
}

#[test]
fn install_parses_without_options() {
    assert_eq!(
        parse_args(&argv(&["install"])).unwrap(),
        Some(Command::Install {
            options: InstallOptions {
                destination: None,
                no_path: false,
            },
        })
    );
}

#[cfg(not(windows))]
#[test]
fn install_report_omits_the_unix_path_hint_when_destination_is_present() {
    let report = install::InstallReport {
        destination: PathBuf::from("/tmp/leg-bin"),
        installed: vec!["leg".to_string()],
        path_updated: false,
        path_already_present: true,
    };
    let mut output = Vec::new();

    write_install_report(&report, &mut output).expect("render install report");

    let output = String::from_utf8(output).expect("report is UTF-8");
    assert!(
        !output.contains("to your PATH"),
        "unexpected output: {output}"
    );
}

#[cfg(not(windows))]
#[test]
fn install_report_keeps_the_unix_path_hint_when_destination_is_absent() {
    let report = install::InstallReport {
        destination: PathBuf::from("/tmp/leg-bin"),
        installed: vec!["leg".to_string()],
        path_updated: false,
        path_already_present: false,
    };
    let mut output = Vec::new();

    write_install_report(&report, &mut output).expect("render install report");

    let output = String::from_utf8(output).expect("report is UTF-8");
    assert!(output.contains(
        "Add /tmp/leg-bin to your PATH to use them; leg install does not edit shell startup files."
    ));
}

#[test]
fn install_parses_the_destination_override_and_path_opt_out() {
    assert_eq!(
        parse_args(&argv(&["install", "--dest", "/tmp/leg-bin", "--no-path"])).unwrap(),
        Some(Command::Install {
            options: InstallOptions {
                destination: Some(PathBuf::from("/tmp/leg-bin")),
                no_path: true,
            },
        })
    );
}

#[test]
fn install_help_is_its_own_command() {
    assert_eq!(
        parse_args(&argv(&["install", "--help"])).unwrap(),
        Some(Command::InstallHelp)
    );
    assert_eq!(
        parse_args(&argv(&["install", "-h"])).unwrap(),
        Some(Command::InstallHelp)
    );
}

#[test]
fn install_rejects_a_destination_without_a_value() {
    let error = parse_args(&argv(&["install", "--dest"])).expect_err("a value is required");
    assert!(matches!(error, LegError::Usage(_)));
}

#[test]
fn install_rejects_a_blank_destination() {
    let error =
        parse_args(&argv(&["install", "--dest", "  "])).expect_err("a blank path is refused");
    assert!(matches!(error, LegError::Usage(_)));
}

#[test]
fn install_rejects_unknown_arguments() {
    let error = parse_args(&argv(&["install", "--force"])).expect_err("unknown flags are refused");
    assert!(matches!(error, LegError::Usage(_)));
}

#[test]
fn install_help_documents_the_destinations_and_the_windows_path_rules() {
    let text = install::help_text();
    assert!(text.contains("leg install"));
    assert!(text.contains("--dest <dir>"));
    assert!(text.contains("--no-path"));
    assert!(text.contains(r"%LOCALAPPDATA%\leg\bin"));
    assert!(text.contains("$XDG_BIN_HOME"));
    assert!(text.contains("$HOME/.local/bin"));
    assert!(text.contains("newly started shells"));
    assert!(text.contains("never edit shell startup files"));
}

#[test]
fn the_usage_summary_lists_the_install_command() {
    assert!(USAGE.contains("leg install [--dest <dir>] [--no-path]"));
    assert!(help_text().contains("`leg install`"));
}

#[test]
fn guest_bootstrap_parses_the_json_flag() {
    assert_eq!(
        parse_args(&argv(&["guest", "bootstrap", "--json"])).unwrap(),
        Some(Command::GuestBootstrap)
    );
}

#[test]
fn guest_bootstrap_requires_the_json_flag() {
    let error = parse_args(&argv(&["guest", "bootstrap"])).expect_err("the json flag is required");
    assert!(matches!(error, LegError::Usage(_)));
}

#[test]
fn guest_bootstrap_rejects_unknown_arguments() {
    let error = parse_args(&argv(&["guest", "bootstrap", "--json", "--force"]))
        .expect_err("unknown flags are refused");
    assert!(matches!(error, LegError::Usage(_)));
}

#[test]
fn guest_provision_parses_the_package_and_its_options() {
    assert_eq!(
        parse_args(&argv(&[
            "guest",
            "provision",
            "bash",
            "--json",
            "--approval-token",
            "abc123",
            "--storage-budget-bytes",
            "1048576"
        ]))
        .unwrap(),
        Some(Command::GuestProvision {
            package: "bash".to_string(),
            approval_token: Some("abc123".to_string()),
            storage_budget_bytes: Some(1_048_576),
        })
    );
}

#[test]
fn guest_provision_parses_a_package_without_options() {
    assert_eq!(
        parse_args(&argv(&["guest", "provision", "ripgrep", "--json"])).unwrap(),
        Some(Command::GuestProvision {
            package: "ripgrep".to_string(),
            approval_token: None,
            storage_budget_bytes: None,
        })
    );
}

#[test]
fn guest_provision_requires_a_package_name() {
    let error = parse_args(&argv(&["guest", "provision", "--json"]))
        .expect_err("a package name is required");
    assert!(matches!(error, LegError::Usage(_)));
}

#[test]
fn guest_provision_requires_the_json_flag() {
    let error =
        parse_args(&argv(&["guest", "provision", "bash"])).expect_err("the json flag is required");
    assert!(matches!(error, LegError::Usage(_)));
}

#[test]
fn guest_provision_rejects_a_budget_that_is_not_a_byte_count() {
    let error = parse_args(&argv(&[
        "guest",
        "provision",
        "bash",
        "--json",
        "--storage-budget-bytes",
        "lots",
    ]))
    .expect_err("the budget must be a number");
    assert!(matches!(error, LegError::Usage(_)));
}

#[test]
fn guest_provision_rejects_an_unknown_flag() {
    let error = parse_args(&argv(&["guest", "provision", "bash", "--json", "--force"]))
        .expect_err("unknown flags are refused");
    assert!(matches!(error, LegError::Usage(_)));
}

#[test]
fn guest_rejects_an_unknown_subcommand() {
    let error = parse_args(&argv(&["guest", "uninstall"])).expect_err("the subcommand is refused");
    assert!(matches!(error, LegError::Usage(_)));
}

#[test]
fn the_usage_summary_lists_the_guest_commands() {
    assert!(USAGE.contains("leg guest bootstrap --json"));
    assert!(USAGE.contains("leg guest provision <package> --json"));
    assert!(help_text().contains("`leg guest bootstrap --json`"));
    assert!(help_text().contains("256 MiB"));
}
