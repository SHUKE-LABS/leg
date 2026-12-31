//! The opt-in `leg exchange --stream-json` wire format.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::Write;
use std::rc::Rc;
use std::time::Instant;

use serde_json::{Map, Value, json};

use super::*;
use crate::config::Provider;
use crate::events::{RequestRecord, trail_content};
use crate::image_input::{cleanup_staged_content, resolve_content, resolve_messages};
use crate::tools::{ContextTurn, OwnedToolEvent};
use crate::transport::Transport;

const STREAM_SCHEMA: &str = "leg.exchange.stream/v1";

pub(super) fn execute_exchange_stream_json(
    in_path: Option<&str>,
    session: Option<ExchangeSession>,
    session_id_out: Option<&str>,
) -> Result<()> {
    match session {
        None => execute_cold_exchange(in_path),
        Some(session) => execute_session_exchange(in_path, session, session_id_out),
    }
}

fn execute_cold_exchange(in_path: Option<&str>) -> Result<()> {
    let mut config = LegConfig::from_env()?;
    config.system_prompt = system_prompt_for_turn(config.system_prompt.as_deref())?;
    let provider = config.provider;
    let meta = exchange_meta(&config);
    let raw = read_exchange_input(in_path)?;
    let (request, _) = parse_exchange_request(&raw)?;
    let fallback = !config.fallback_routes.is_empty();
    let transport = build_transport(config);
    let mut sink = deferred_sink(open_event_sink(), fallback);
    let stdout = std::io::stdout();
    let writer = Rc::new(RefCell::new(StreamJsonWriter::new(stdout.lock())));
    let stderr = std::io::stderr();
    let mut warning = stderr.lock();

    execute_cold_exchange_core(
        &transport,
        &meta,
        provider,
        &request,
        sink.as_mut(),
        &mut warning,
        &writer,
    )
}

fn execute_session_exchange(
    in_path: Option<&str>,
    session: ExchangeSession,
    session_id_out: Option<&str>,
) -> Result<()> {
    // The configuration is read before the session is opened: it decides
    // whether the resumed history keeps its per-model provenance.
    let mut config = LegConfig::from_env()?;
    config.resolve_context_budget()?;
    let fallback = !config.fallback_routes.is_empty();
    let store_dir = session_store_dir()?;
    let (mut resumed, session_path, create_new) = match session {
        ExchangeSession::Existing(session_id) => {
            let path = exchange_session_path(&store_dir, &session_id)
                .ok_or_else(|| LegError::SessionNotFound(session_id.clone()))?;
            let resumed = load_exchange_session(&path, &session_id, fallback)?;
            (resumed, path, false)
        }
        ExchangeSession::New => {
            let session_id = new_session_id();
            let path = exchange_session_path(&store_dir, &session_id)
                .ok_or_else(|| LegError::Config("generated an invalid session id".to_string()))?;
            (
                ResumedSession {
                    session_id,
                    conversation: Conversation::new(),
                    prior_turns: 0,
                    next_turn_index: 0,
                    summary: None,
                    history_turn_indices: Vec::new(),
                },
                path,
                true,
            )
        }
        ExchangeSession::NewWithId(session_id) => {
            let path = exchange_session_path(&store_dir, &session_id)
                .ok_or_else(|| LegError::Config("invalid preallocated session id".to_string()))?;
            (
                ResumedSession {
                    session_id,
                    conversation: Conversation::new(),
                    prior_turns: 0,
                    next_turn_index: 0,
                    summary: None,
                    history_turn_indices: Vec::new(),
                },
                path,
                true,
            )
        }
    };

    let base_system_prompt = config.system_prompt.clone();
    let provider = config.provider;
    let meta = exchange_meta(&config);
    let raw = read_exchange_input(in_path)?;
    let (request, _) = parse_exchange_request(&raw)?;

    if create_new {
        std::fs::create_dir_all(&store_dir).map_err(|err| {
            LegError::Io(format!(
                "failed to create session store {:?}: {err}",
                store_dir
            ))
        })?;
    }

    let SessionEventSink {
        sink,
        session_write_error,
    } = open_session_event_sink(&session_path, create_new)?;
    // With fallback routes the serving model is only known once the provider
    // call has returned, so the turn's request line waits for it.
    let mut sink = deferred_sink(sink, fallback);
    let transport = build_transport(config);
    transport.set_context_summary(resumed.summary.clone());
    transport.set_context_history_turn_indices(resumed.history_turn_indices.clone());
    let stdout = std::io::stdout();
    let writer = Rc::new(RefCell::new(StreamJsonWriter::new(stdout.lock())));
    let result = execute_session_exchange_core(
        &transport,
        &meta,
        provider,
        &request,
        sink.as_mut(),
        &mut resumed,
        Rc::clone(&session_write_error),
        &writer,
        base_system_prompt.as_deref(),
    );

    if let Some(path) = session_id_out {
        write_session_id_out(path, &resumed.session_id)?;
    }
    interrupt::check()?;
    match (result, session_write_error.borrow().clone()) {
        (Ok(()), Some(error)) => Err(LegError::Io(format!(
            "failed to record session trail: {error}"
        ))),
        (result, _) => result,
    }
}

fn execute_cold_exchange_core<T: Transport, W: Write>(
    transport: &ToolLoop<T>,
    meta: &ExchangeMeta,
    provider: Provider,
    request: &MessageEnvelope,
    sink: &mut dyn EventSink,
    warning: &mut dyn Write,
    writer: &Rc<RefCell<StreamJsonWriter<W>>>,
) -> Result<()> {
    write_turn_start(writer, request, meta, provider, None)?;
    let request_ts_ms = now_ms();
    emit(
        sink,
        &ExchangeEvent::request(request_ts_ms, meta, &request.body)
            .with_content(&request.content_blocks()),
    );

    let start = Instant::now();
    let request_content = request.content_blocks();
    let call = match resolve_content(&request_content, None) {
        Ok(content) => run_streaming_turn(
            transport,
            &[Message::new(
                Role::User,
                crate::model::content_with_prompt(&request.body, &content),
            )],
            sink,
            None,
            writer,
        ),
        Err(error) => TransportCall::completed(Err(error), 0),
    };
    let duration_ms = start.elapsed().as_millis() as u64;
    sink.set_served_model(&call.trace.request_model(&meta.model));
    let result = match interrupt::error() {
        Some(error) => Err(error),
        None => call.result,
    };
    if let Ok(turn) = &result {
        write_turn_warnings(turn, transport.max_tool_rounds(), warning);
    }
    let attempts = Some(call.attempts);
    let last_call_context = result.as_ref().ok().and_then(|turn| turn.last_call_context);
    let outcome_ts_ms = now_ms();
    let mut turn_error = None;
    let (kind, body, outcome, capped) = match result {
        Ok(turn) => {
            let outcome = Outcome::Ok {
                ts_ms: outcome_ts_ms,
                duration_ms,
                reply: turn.reply.text.clone(),
                content: trail_content(&turn.reply.content),
                input_tokens: turn.reply.usage.input_tokens,
                output_tokens: turn.reply.usage.output_tokens,
                stop_reason: turn
                    .reply
                    .stop_reason
                    .as_ref()
                    .map(|reason| reason.as_str().to_string()),
                attempts,
                session_id: None,
                turn_index: None,
            };
            (MessageKind::Response, turn.reply.text, outcome, turn.capped)
        }
        Err(error) => {
            let is_interrupted = matches!(error, LegError::Interrupted { .. });
            let outcome = Outcome::Error {
                ts_ms: outcome_ts_ms,
                duration_ms,
                kind: error.kind().to_string(),
                message: error.to_string(),
                stop_reason: error.stop_reason().map(str::to_string),
                attempts,
                session_id: None,
                turn_index: None,
            };
            if is_interrupted {
                turn_error = Some(error);
            }
            (
                MessageKind::Error,
                outcome_message(&outcome),
                outcome,
                false,
            )
        }
    };
    let request_record = RequestRecord {
        ts_ms: request_ts_ms,
        // The record names the model that served the turn, which with
        // fallback routes may be a route other than the configured primary.
        model: call.trace.request_model(&meta.model),
        base_url: meta.base_url.clone(),
        prompt: request.body.clone(),
        content: trail_content(&request.content_blocks()),
        session_id: None,
        turn_index: None,
    };
    let response = build_response_envelope(
        request,
        request_record,
        kind,
        body,
        outcome_ts_ms,
        outcome.clone(),
    );
    emit(sink, &ExchangeEvent::from_outcome(&outcome));

    let terminal = write_turn_end(
        writer,
        &response,
        capped,
        last_call_context,
        None,
        turn_error.is_some(),
    );
    if let Some(error) = turn_error {
        let _ = terminal;
        return Err(error);
    }
    terminal?;
    if response.kind == MessageKind::Error {
        return Err(delivered_turn_failure(&response));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn execute_session_exchange_core<T: Transport, W: Write>(
    transport: &ToolLoop<T>,
    meta: &ExchangeMeta,
    provider: Provider,
    request: &MessageEnvelope,
    sink: &mut dyn EventSink,
    resumed: &mut ResumedSession,
    session_write_error: Rc<RefCell<Option<String>>>,
    writer: &Rc<RefCell<StreamJsonWriter<W>>>,
    base_system_prompt: Option<&str>,
) -> Result<()> {
    let session_id = resumed.session_id.clone();
    let turn_index = resumed.next_turn_index;
    let system_prompt = crate::message::with_workspace_context(
        system_prompt_for_turn(base_system_prompt)?,
        request.workspace_context.as_ref(),
    );
    let request_content = request.content_blocks();
    let resolved_content = resolve_content(&request_content, Some(&session_id));
    let provider_request_content = match &resolved_content {
        Ok(content) => crate::model::content_with_prompt(&request.body, content),
        Err(_) => crate::model::content_with_prompt(&request.body, &request_content),
    };
    let trail_request_content = match &resolved_content {
        Ok(content) => content.as_slice(),
        Err(_) => request_content.as_slice(),
    };
    let user_message = Message::new(Role::User, provider_request_content.clone());
    write_turn_start(
        writer,
        request,
        meta,
        provider,
        Some((&session_id, turn_index)),
    )?;

    let request_ts_ms = now_ms();
    resumed.conversation.push(user_message);
    let start = Instant::now();
    let stderr = std::io::stderr();
    let mut warning = stderr.lock();
    let counters = StreamRoundCounters::default();
    let call = timed_session_exchange(
        sink,
        TimedSessionExchangeContext {
            meta,
            prompt: &request.body,
            trail_content: trail_request_content,
            session_id: &session_id,
            turn_index,
            max_tool_rounds: transport.max_tool_rounds(),
        },
        &mut warning,
        |sink| {
            let sink = RefCell::new(sink);
            let writer_for_tools = Rc::clone(writer);
            let counters_for_tools = &counters;
            let mut observe_tool = |event: OwnedToolEvent| {
                let trail_event = event.as_tool_event();
                emit(
                    &mut **sink.borrow_mut(),
                    &ExchangeEvent::from_tool_event(
                        now_ms(),
                        trail_event,
                        Some((session_id.as_str(), turn_index)),
                    ),
                );
                write_tool_event(&writer_for_tools, counters_for_tools, event)
            };
            let mut observe_compaction = |compaction: crate::tools::ContextCompaction| {
                emit(
                    &mut **sink.borrow_mut(),
                    &ExchangeEvent::compaction(
                        now_ms(),
                        &session_id,
                        turn_index,
                        compaction.retained_from_turn_index,
                        compaction.split_first_kept_round,
                        &compaction.summary,
                    ),
                );
            };
            let writer_for_text = Rc::clone(writer);
            let counters_for_text = &counters;
            let mut observe_stream =
                |event| write_stream_event(&writer_for_text, counters_for_text, event);
            match resolve_messages(resumed.conversation.messages(), Some(&session_id)) {
                Ok(provider_messages) => {
                    resumed
                        .conversation
                        .replace_messages(provider_messages.clone());
                    transport
                        .run_streaming_observed_fallible_with_system_prompt_and_context_with_attempts(
                        &provider_messages,
                        system_prompt.as_deref(),
                        ContextTurn::new(&session_id, turn_index),
                        &mut observe_tool,
                        &mut observe_compaction,
                        &mut observe_stream,
                    )
                }
                Err(error) => TransportCall::completed(Err(error), 0),
            }
        },
    );
    let duration_ms = start.elapsed().as_millis() as u64;
    let attempts = Some(call.attempts);
    resumed.next_turn_index += 1;

    let persistence_error = session_write_error.borrow().clone();
    let mut result = call.result;
    let mut persistence_failure = false;
    if result.is_ok()
        && let Some(error) = persistence_error
    {
        let error = LegError::Io(format!("failed to record session trail: {error}"));
        persistence_failure = true;
        result = Err(error);
    }

    let last_call_context = result.as_ref().ok().and_then(|turn| turn.last_call_context);
    let outcome_ts_ms = now_ms();
    let is_interrupted = matches!(&result, Err(LegError::Interrupted { .. }));
    let (kind, body, outcome, capped, terminal_error) = match result {
        Ok(turn) => {
            for message in turn.transcript {
                resumed.conversation.push(message);
            }
            resumed.conversation.push(session_reply_message(
                turn.reply.content.clone(),
                turn.capped,
                reply_model(transport, &call.trace),
            ));
            let outcome = Outcome::Ok {
                ts_ms: outcome_ts_ms,
                duration_ms,
                reply: turn.reply.text.clone(),
                content: trail_content(&turn.reply.content),
                input_tokens: turn.reply.usage.input_tokens,
                output_tokens: turn.reply.usage.output_tokens,
                stop_reason: turn
                    .reply
                    .stop_reason
                    .as_ref()
                    .map(|reason| reason.as_str().to_string()),
                attempts,
                session_id: Some(session_id.clone()),
                turn_index: Some(turn_index),
            };
            (
                MessageKind::Response,
                turn.reply.text,
                outcome,
                turn.capped,
                None,
            )
        }
        Err(error) => {
            resumed.conversation.pop();
            let body = error.to_string();
            let outcome = Outcome::Error {
                ts_ms: outcome_ts_ms,
                duration_ms,
                kind: error.kind().to_string(),
                message: body.clone(),
                stop_reason: error.stop_reason().map(str::to_string),
                attempts,
                session_id: Some(session_id.clone()),
                turn_index: Some(turn_index),
            };
            (MessageKind::Error, body, outcome, false, Some(error))
        }
    };
    let request_record = RequestRecord {
        ts_ms: request_ts_ms,
        // The record names the model that served the turn, which with
        // fallback routes may be a route other than the configured primary.
        model: call.trace.request_model(&meta.model),
        base_url: meta.base_url.clone(),
        prompt: request.body.clone(),
        // The private session trail carries resolved provider content; the
        // client-facing terminal envelope stays on the opaque-ref boundary.
        content: trail_content(&request_content),
        session_id: Some(session_id.clone()),
        turn_index: Some(turn_index),
    };
    let response = build_response_envelope(
        request,
        request_record,
        kind,
        body,
        outcome_ts_ms,
        outcome.clone(),
    );
    let terminal = write_turn_end(
        writer,
        &response,
        capped,
        last_call_context,
        Some((&session_id, turn_index)),
        is_interrupted,
    );

    cleanup_staged_content(&request_content, &session_id);

    if is_interrupted {
        let _ = terminal;
        return Err(terminal_error.expect("interrupted turns retain their signal error"));
    }
    terminal?;
    if persistence_failure {
        return Err(terminal_error.expect("session persistence failure is an error outcome"));
    }
    if response.kind == MessageKind::Error {
        return Err(delivered_turn_failure(&response));
    }
    Ok(())
}

fn run_streaming_turn<T: Transport, W: Write>(
    transport: &ToolLoop<T>,
    history: &[Message],
    sink: &mut dyn EventSink,
    session: Option<(&str, u64)>,
    writer: &Rc<RefCell<StreamJsonWriter<W>>>,
) -> TransportCall<TurnOutcome> {
    let counters = StreamRoundCounters::default();
    let writer_for_tools = Rc::clone(writer);
    let mut observe_tool = |event: OwnedToolEvent| {
        let trail_event = event.as_tool_event();
        emit(
            sink,
            &ExchangeEvent::from_tool_event(now_ms(), trail_event, session),
        );
        write_tool_event(&writer_for_tools, &counters, event)
    };
    let writer_for_text = Rc::clone(writer);
    let mut observe_stream = |event| write_stream_event(&writer_for_text, &counters, event);
    transport.run_streaming_observed_fallible_with_attempts(
        history,
        &mut observe_tool,
        &mut observe_stream,
    )
}

#[derive(Default)]
struct StreamRoundCounters {
    provider_round: Cell<u64>,
    tool_round: Cell<u64>,
    block_kinds: RefCell<BTreeMap<(u64, u64), bool>>,
    reasoning_blocks: RefCell<BTreeMap<(u64, u64), ReasoningBlockState>>,
}

#[derive(Default)]
struct ReasoningBlockState {
    text_emitted: bool,
    marker_emitted: bool,
}

fn write_tool_event<W: Write>(
    writer: &Rc<RefCell<StreamJsonWriter<W>>>,
    counters: &StreamRoundCounters,
    event: OwnedToolEvent,
) -> Result<()> {
    match event {
        OwnedToolEvent::Round { content, model } => {
            let round_index = counters.provider_round.get();
            counters.tool_round.set(round_index);
            counters.provider_round.set(round_index.saturating_add(1));
            let mut fields = json!({"round_index": round_index, "content": content});
            if let Some(model) = model {
                fields["model"] = json!(model);
            }
            writer.borrow_mut().write_event("tool_round", fields)
        }
        OwnedToolEvent::Call { id, name, input } => writer.borrow_mut().write_event(
            "tool_call",
            json!({
                "round_index": counters.tool_round.get(),
                "tool_use_id": id,
                "tool_name": name,
                "input": input,
            }),
        ),
        OwnedToolEvent::RouteSwitch {
            from_model,
            to_model,
            reason,
            cooldown_until_ms,
        } => writer.borrow_mut().write_event(
            "route_switch",
            json!({
                "from_model": from_model,
                "to_model": to_model,
                "reason": reason,
                "cooldown_until_ms": cooldown_until_ms,
            }),
        ),
        OwnedToolEvent::Result {
            id,
            name,
            output,
            status,
        } => {
            let fields = json!({
                "round_index": counters.tool_round.get(),
                "tool_use_id": id,
                "tool_name": name,
                "status": status,
                "output": output,
            });
            if status == crate::events::ToolStatus::Failed && interrupt::error().is_some() {
                writer
                    .borrow_mut()
                    .write_event_best_effort("tool_result", fields)
            } else {
                writer.borrow_mut().write_event("tool_result", fields)
            }
        }
    }
}

fn write_stream_event<W: Write>(
    writer: &Rc<RefCell<StreamJsonWriter<W>>>,
    counters: &StreamRoundCounters,
    event: StreamEvent,
) -> Result<()> {
    match event {
        StreamEvent::ContentBlockStart {
            index,
            content_block,
        } => {
            let key = (counters.provider_round.get(), index as u64);
            let reasoning = is_reasoning_block(&content_block);
            counters.block_kinds.borrow_mut().insert(key, reasoning);
            if !reasoning {
                counters.reasoning_blocks.borrow_mut().remove(&key);
                return Ok(());
            }
            let emit_marker = {
                let mut blocks = counters.reasoning_blocks.borrow_mut();
                let state = blocks.entry(key).or_default();
                if is_textless_reasoning_block(&content_block) {
                    state.marker_emitted = true;
                    true
                } else {
                    *state = ReasoningBlockState::default();
                    false
                }
            };
            if emit_marker {
                writer.borrow_mut().write_event(
                    "thinking",
                    json!({
                        "round_index": key.0,
                        "block_index": key.1,
                    }),
                )?;
            }
            Ok(())
        }
        StreamEvent::ContentBlockDelta { index, delta } => {
            let round_index = counters.provider_round.get();
            let key = (round_index, index as u64);
            let block_kind = counters.block_kinds.borrow().get(&key).copied();
            let mut reasoning_block = counters.reasoning_blocks.borrow().contains_key(&key);
            if block_kind != Some(false)
                && let Some(reasoning) = stream_delta_thinking(&delta)
            {
                let text = match reasoning {
                    ReasoningDelta::Text(text) => text,
                    ReasoningDelta::Marker => String::new(),
                };
                if !text.is_empty() {
                    counters
                        .reasoning_blocks
                        .borrow_mut()
                        .entry(key)
                        .or_default()
                        .text_emitted = true;
                    writer.borrow_mut().write_event(
                        "thinking_delta",
                        json!({
                            "round_index": round_index,
                            "block_index": index,
                            "text": text,
                        }),
                    )?;
                } else {
                    counters
                        .reasoning_blocks
                        .borrow_mut()
                        .entry(key)
                        .or_default();
                }
                reasoning_block = true;
            }

            if !reasoning_block
                && let Some(text) = stream_delta_text(&delta)
                && !text.is_empty()
            {
                writer.borrow_mut().write_event(
                    "text_delta",
                    json!({
                        "round_index": round_index,
                        "block_index": index,
                        "text": text,
                    }),
                )?;
            }
            Ok(())
        }
        StreamEvent::ContentBlockStop { index } => {
            let key = (counters.provider_round.get(), index as u64);
            let emit_marker = {
                let mut blocks = counters.reasoning_blocks.borrow_mut();
                let Some(state) = blocks.get_mut(&key) else {
                    return Ok(());
                };
                if state.text_emitted || state.marker_emitted {
                    false
                } else {
                    state.marker_emitted = true;
                    true
                }
            };
            if emit_marker {
                writer.borrow_mut().write_event(
                    "thinking",
                    json!({
                        "round_index": key.0,
                        "block_index": key.1,
                    }),
                )?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

enum ReasoningDelta {
    Text(String),
    Marker,
}

fn is_reasoning_block(content_block: &Value) -> bool {
    matches!(
        content_block.get("type").and_then(Value::as_str),
        Some(
            "thinking"
                | "redacted_thinking"
                | "reasoning"
                | "reasoning_summary"
                | "reasoning_content"
                | "encrypted_reasoning"
        )
    ) || content_block
        .get("encrypted_content")
        .is_some_and(|value| !value.is_null())
}

fn is_textless_reasoning_block(content_block: &Value) -> bool {
    matches!(
        content_block.get("type").and_then(Value::as_str),
        Some("redacted_thinking" | "encrypted_reasoning")
    ) || content_block
        .get("encrypted_content")
        .is_some_and(|value| !value.is_null())
        || content_block
            .get("redacted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

fn stream_delta_thinking(delta: &Value) -> Option<ReasoningDelta> {
    let delta_type = delta.get("type").and_then(Value::as_str);
    match delta_type {
        Some("thinking_delta") => Some(ReasoningDelta::Text(
            delta
                .get("thinking")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        )),
        Some(
            "reasoning_delta"
            | "reasoning_content_delta"
            | "reasoning_summary_delta"
            | "response.reasoning_text.delta"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary.delta",
        ) => Some(reasoning_delta_value(delta)),
        Some(event_type)
            if event_type.starts_with("response.reasoning") && event_type.ends_with(".delta") =>
        {
            Some(reasoning_delta_value(delta))
        }
        _ => chat_reasoning_delta(delta),
    }
}

fn reasoning_delta_value(delta: &Value) -> ReasoningDelta {
    let mut text = String::new();
    for field in ["thinking", "text", "delta", "reasoning", "summary"] {
        if let Some(value) = delta.get(field) {
            append_reasoning_text(&mut text, value);
        }
    }
    if text.is_empty() {
        ReasoningDelta::Marker
    } else {
        ReasoningDelta::Text(text)
    }
}

fn chat_reasoning_delta(delta: &Value) -> Option<ReasoningDelta> {
    let delta = delta.pointer("/choices/0/delta")?;
    let mut found = false;
    let mut text = String::new();
    for field in [
        "reasoning_content",
        "reasoning",
        "reasoning_summary",
        "reasoning_details",
    ] {
        let Some(value) = delta.get(field) else {
            continue;
        };
        if value.is_null() || (value.is_array() && value.as_array().is_some_and(Vec::is_empty)) {
            continue;
        }
        found = true;
        append_reasoning_text(&mut text, value);
    }
    if !found {
        return None;
    }
    if text.is_empty() {
        Some(ReasoningDelta::Marker)
    } else {
        Some(ReasoningDelta::Text(text))
    }
}

fn append_reasoning_text(output: &mut String, value: &Value) {
    match value {
        Value::String(text) => output.push_str(text),
        Value::Array(values) => {
            for value in values {
                append_reasoning_text(output, value);
            }
        }
        Value::Object(object) => {
            for field in [
                "text",
                "content",
                "summary",
                "delta",
                "reasoning",
                "reasoning_content",
            ] {
                if let Some(value) = object.get(field) {
                    append_reasoning_text(output, value);
                }
            }
        }
        _ => {}
    }
}

fn stream_delta_text(delta: &Value) -> Option<&str> {
    let delta_type = delta.get("type").and_then(Value::as_str);
    let text = match delta_type {
        Some("text_delta") => delta.get("text").and_then(Value::as_str),
        Some("response.output_text.delta" | "response.refusal.delta") => {
            delta.get("delta").and_then(Value::as_str)
        }
        _ => delta
            .pointer("/choices/0/delta/content")
            .and_then(Value::as_str)
            .or_else(|| {
                delta
                    .pointer("/choices/0/delta/refusal")
                    .and_then(Value::as_str)
            }),
    }?;
    Some(text)
}

fn write_turn_start<W: Write>(
    writer: &Rc<RefCell<StreamJsonWriter<W>>>,
    request: &MessageEnvelope,
    meta: &ExchangeMeta,
    provider: Provider,
    session: Option<(&str, u64)>,
) -> Result<()> {
    let mut fields = Map::new();
    fields.insert(
        "request".to_string(),
        serde_json::to_value(request).expect("request serializes"),
    );
    fields.insert(
        "provider".to_string(),
        Value::String(provider_name(provider).to_string()),
    );
    fields.insert("model".to_string(), Value::String(meta.model.clone()));
    insert_session_coordinates(&mut fields, session);
    writer
        .borrow_mut()
        .write_event("turn_start", Value::Object(fields))
}

fn write_turn_end<W: Write>(
    writer: &Rc<RefCell<StreamJsonWriter<W>>>,
    response: &MessageEnvelope,
    capped: bool,
    last_call_context: Option<(u64, u64)>,
    session: Option<(&str, u64)>,
    interrupted: bool,
) -> Result<()> {
    let mut fields = Map::new();
    fields.insert(
        "response".to_string(),
        serde_json::to_value(response).expect("response serializes"),
    );
    fields.insert("capped".to_string(), Value::Bool(capped));
    if let Some((used, window)) = last_call_context {
        fields.insert("last_call_tokens".into(), used.into());
        fields.insert("context_window_tokens".into(), window.into());
    }
    insert_session_coordinates(&mut fields, session);
    if interrupted {
        writer
            .borrow_mut()
            .write_event_best_effort("turn_end", Value::Object(fields))
    } else {
        writer
            .borrow_mut()
            .write_event("turn_end", Value::Object(fields))
    }
}

fn insert_session_coordinates(fields: &mut Map<String, Value>, session: Option<(&str, u64)>) {
    if let Some((session_id, turn_index)) = session {
        fields.insert(
            "session_id".to_string(),
            Value::String(session_id.to_string()),
        );
        fields.insert("turn_index".to_string(), Value::from(turn_index));
    }
}

fn provider_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Anthropic => "anthropic",
        Provider::OpenAiChatCompletions => "openai-chat-completions",
        Provider::OpenAiResponses => "openai-responses",
    }
}

fn outcome_message(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Ok { reply, .. } => reply.clone(),
        Outcome::Error { message, .. } => message.clone(),
    }
}

struct StreamJsonWriter<W: Write> {
    output: W,
    seq: u64,
    failed: bool,
    ended: bool,
}

impl<W: Write> StreamJsonWriter<W> {
    fn new(output: W) -> Self {
        Self {
            output,
            seq: 0,
            failed: false,
            ended: false,
        }
    }

    fn write_event(&mut self, event: &str, fields: Value) -> Result<()> {
        self.write_record(event, fields, false)
    }

    fn write_event_best_effort(&mut self, event: &str, fields: Value) -> Result<()> {
        self.write_record(event, fields, true)
    }

    fn write_record(&mut self, event: &str, fields: Value, ignore_interrupt: bool) -> Result<()> {
        if self.failed {
            return Err(LegError::Io(
                "stream output is no longer writable".to_string(),
            ));
        }
        if self.ended {
            return Err(LegError::Io(
                "stream record attempted after turn_end".to_string(),
            ));
        }
        if !ignore_interrupt {
            interrupt::check()?;
        }
        let mut record = match fields {
            Value::Object(fields) => fields,
            _ => unreachable!("stream event fields must be an object"),
        };
        record.insert(
            "schema".to_string(),
            Value::String(STREAM_SCHEMA.to_string()),
        );
        record.insert("event".to_string(), Value::String(event.to_string()));
        record.insert("seq".to_string(), Value::from(self.seq));
        let mut bytes =
            serde_json::to_vec(&Value::Object(record)).expect("JSON values always serialize");
        bytes.push(b'\n');
        let result = self
            .output
            .write_all(&bytes)
            .and_then(|()| self.output.flush());
        if let Err(error) = result {
            self.failed = true;
            return Err(io_err(error));
        }
        self.seq = self.seq.saturating_add(1);
        self.ended = event == "turn_end";
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    use crate::model::{AssistantReply, ContentBlock, ImageSource};
    use crate::transport::Transport;

    struct BufferedTransport {
        reply: Result<AssistantReply>,
        calls: Rc<Cell<usize>>,
        histories: Rc<RefCell<Vec<Vec<Message>>>>,
    }

    impl Transport for BufferedTransport {
        fn send_conversation(&self, _messages: &[Message]) -> Result<AssistantReply> {
            self.calls.set(self.calls.get() + 1);
            self.histories.borrow_mut().push(_messages.to_vec());
            match &self.reply {
                Ok(reply) => Ok(reply.clone()),
                Err(error) => Err(LegError::Transport(error.to_string())),
            }
        }
    }

    struct FailingSink;

    impl EventSink for FailingSink {
        fn record(&mut self, _event: &ExchangeEvent) -> io::Result<()> {
            Err(io::Error::other("session disk full"))
        }
    }

    fn request(body: &str) -> MessageEnvelope {
        MessageEnvelope::new("m-1", "c-1", "user", "leg", MessageKind::Request, body, 1)
    }

    fn parse_records(bytes: &[u8]) -> Vec<Value> {
        String::from_utf8(bytes.to_vec())
            .expect("UTF-8 output")
            .lines()
            .map(|line| serde_json::from_str(line).expect("NDJSON record"))
            .collect()
    }

    fn stream_records(events: impl IntoIterator<Item = StreamEvent>) -> Vec<Value> {
        let counters = StreamRoundCounters::default();
        let mut bytes = Vec::new();
        {
            let writer = Rc::new(RefCell::new(StreamJsonWriter::new(&mut bytes)));
            for event in events {
                write_stream_event(&writer, &counters, event).expect("stream event writes");
            }
        }
        parse_records(&bytes)
    }

    fn jsonl_code_block(source: &str) -> Vec<Value> {
        let mut inside = false;
        let mut records = Vec::new();
        for line in source.lines() {
            if line.trim() == "```jsonl" {
                inside = true;
                continue;
            }
            if inside && line.trim() == "```" {
                break;
            }
            if inside {
                records.push(serde_json::from_str(line).expect("JSONL example record"));
            }
        }
        assert!(!records.is_empty(), "source must include a jsonl block");
        records
    }

    fn assert_sequence(records: &[Value]) {
        for (seq, record) in records.iter().enumerate() {
            assert_eq!(record["schema"], STREAM_SCHEMA);
            assert_eq!(record["seq"], seq as u64);
            assert!(record["event"].is_string());
        }
    }

    #[test]
    fn anthropic_thinking_deltas_precede_following_text() {
        let records = stream_records([
            StreamEvent::ContentBlockStart {
                index: 0,
                content_block: json!({"type": "thinking", "thinking": ""}),
            },
            StreamEvent::ContentBlockDelta {
                index: 0,
                delta: json!({"type": "thinking_delta", "thinking": "private "}),
            },
            StreamEvent::ContentBlockDelta {
                index: 0,
                delta: json!({"type": "thinking_delta", "thinking": "plan"}),
            },
            StreamEvent::ContentBlockStop { index: 0 },
            StreamEvent::ContentBlockStart {
                index: 1,
                content_block: json!({"type": "text", "text": ""}),
            },
            StreamEvent::ContentBlockDelta {
                index: 1,
                delta: json!({"type": "text_delta", "text": "answer"}),
            },
            StreamEvent::ContentBlockStop { index: 1 },
        ]);

        assert_eq!(
            records
                .iter()
                .map(|record| record["event"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["thinking_delta", "thinking_delta", "text_delta"]
        );
        assert_eq!(records[0]["round_index"], 0);
        assert_eq!(records[0]["block_index"], 0);
        assert_eq!(records[0]["text"], "private ");
        assert_eq!(records[1]["text"], "plan");
        assert_eq!(records[2]["block_index"], 1);
    }

    #[test]
    fn textless_reasoning_blocks_emit_one_marker_each() {
        let records = stream_records([
            StreamEvent::ContentBlockStart {
                index: 0,
                content_block: json!({"type": "redacted_thinking", "data": "cipher"}),
            },
            StreamEvent::ContentBlockStop { index: 0 },
            StreamEvent::ContentBlockStart {
                index: 1,
                content_block: json!({
                    "type": "reasoning",
                    "encrypted_content": "ciphertext"
                }),
            },
            StreamEvent::ContentBlockStop { index: 1 },
        ]);

        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["event"], "thinking");
        assert_eq!(records[0]["round_index"], 0);
        assert_eq!(records[0]["block_index"], 0);
        assert!(!records[0].as_object().unwrap().contains_key("text"));
        assert_eq!(records[1]["event"], "thinking");
        assert_eq!(records[1]["block_index"], 1);
        assert!(!records[1].as_object().unwrap().contains_key("text"));
    }

    #[test]
    fn openai_reasoning_and_summary_deltas_use_thinking_delta_records() {
        let records = stream_records([
            StreamEvent::ContentBlockStart {
                index: 0,
                content_block: json!({"type": "reasoning"}),
            },
            StreamEvent::ContentBlockDelta {
                index: 0,
                delta: json!({
                    "choices": [{"delta": {"reasoning_content": "chat plan"}}]
                }),
            },
            StreamEvent::ContentBlockStop { index: 0 },
            StreamEvent::ContentBlockStart {
                index: 1,
                content_block: json!({"type": "reasoning"}),
            },
            StreamEvent::ContentBlockDelta {
                index: 1,
                delta: json!({
                    "type": "response.reasoning_summary_text.delta",
                    "delta": "summary"
                }),
            },
            StreamEvent::ContentBlockStop { index: 1 },
        ]);

        assert_eq!(
            records
                .iter()
                .map(|record| record["event"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["thinking_delta", "thinking_delta"]
        );
        assert_eq!(records[0]["block_index"], 0);
        assert_eq!(records[0]["text"], "chat plan");
        assert_eq!(records[1]["block_index"], 1);
        assert_eq!(records[1]["text"], "summary");
    }

    #[test]
    fn chat_reasoning_and_text_in_one_chunk_are_not_duplicated() {
        let chunk = json!({
            "choices": [{
                "delta": {
                    "reasoning_content": "plan",
                    "content": "answer"
                }
            }]
        });
        let records = stream_records([
            StreamEvent::ContentBlockStart {
                index: 0,
                content_block: json!({"type": "reasoning"}),
            },
            StreamEvent::ContentBlockStart {
                index: 1,
                content_block: json!({"type": "text", "text": ""}),
            },
            StreamEvent::ContentBlockDelta {
                index: 0,
                delta: chunk.clone(),
            },
            StreamEvent::ContentBlockDelta {
                index: 1,
                delta: chunk,
            },
            StreamEvent::ContentBlockStop { index: 0 },
            StreamEvent::ContentBlockStop { index: 1 },
        ]);

        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["event"], "thinking_delta");
        assert_eq!(records[0]["block_index"], 0);
        assert_eq!(records[1]["event"], "text_delta");
        assert_eq!(records[1]["block_index"], 1);
    }

    #[test]
    fn buffered_transport_emits_start_and_authoritative_terminal_envelope() {
        let calls = Rc::new(Cell::new(0));
        let histories = Rc::new(RefCell::new(Vec::new()));
        let transport = ToolLoop::new(
            BufferedTransport {
                reply: Ok(AssistantReply::new("hello")),
                calls: Rc::clone(&calls),
                histories: Rc::clone(&histories),
            },
            ToolRegistry::new(),
            None,
        );
        let mut bytes = Vec::new();
        let writer = Rc::new(RefCell::new(StreamJsonWriter::new(&mut bytes)));
        let mut sink = NoopSink;
        let (request, _) = parse_exchange_request("line one\nline two\n").unwrap();
        execute_cold_exchange_core(
            &transport,
            &ExchangeMeta {
                model: "test-model".to_string(),
                base_url: "https://provider.test".to_string(),
            },
            Provider::Anthropic,
            &request,
            &mut sink,
            &mut Vec::new(),
            &writer,
        )
        .expect("exchange succeeds");
        drop(writer);

        let records = parse_records(&bytes);
        assert_eq!(calls.get(), 1);
        assert_eq!(
            histories.borrow()[0][0].content,
            [ContentBlock::text("line one\nline two")]
        );
        assert_eq!(records.len(), 2, "buffered transport has no text deltas");
        assert_eq!(records[0]["schema"], STREAM_SCHEMA);
        assert_eq!(records[0]["event"], "turn_start");
        assert_eq!(records[0]["seq"], 0);
        assert_eq!(records[0]["request"]["body"], "line one\nline two");
        assert_eq!(records[0]["provider"], "anthropic");
        assert_eq!(records[1]["event"], "turn_end");
        assert_eq!(records[1]["seq"], 1);
        assert_eq!(records[1]["capped"], false);
        assert_eq!(records[1]["response"]["body"], "hello");
        assert_eq!(
            records[1]["response"]["in_reply_to"],
            records[0]["request"]["message_id"]
        );
    }

    #[test]
    fn cold_stream_exchange_does_not_duplicate_interleaved_prompt_content() {
        let calls = Rc::new(Cell::new(0));
        let histories = Rc::new(RefCell::new(Vec::new()));
        let transport = ToolLoop::new(
            BufferedTransport {
                reply: Ok(AssistantReply::new("answer")),
                calls: Rc::clone(&calls),
                histories: Rc::clone(&histories),
            },
            ToolRegistry::new(),
            None,
        );
        let content = vec![
            ContentBlock::text("des"),
            ContentBlock::Image {
                source: ImageSource::Base64 {
                    media_type: "image/png".to_string(),
                    data: "iVBORw0KGgo=".to_string(),
                },
            },
            ContentBlock::text("cribe"),
        ];
        let mut request = request("describe");
        request.content = Some(content.clone());
        let mut bytes = Vec::new();
        let writer = Rc::new(RefCell::new(StreamJsonWriter::new(&mut bytes)));
        let mut sink = NoopSink;
        execute_cold_exchange_core(
            &transport,
            &ExchangeMeta {
                model: "test-model".to_string(),
                base_url: "https://provider.test".to_string(),
            },
            Provider::Anthropic,
            &request,
            &mut sink,
            &mut Vec::new(),
            &writer,
        )
        .expect("stream exchange succeeds");
        drop(writer);

        assert_eq!(calls.get(), 1);
        assert_eq!(
            histories.borrow()[0],
            vec![Message::new(Role::User, content)],
            "the streaming provider receives the ordered content once"
        );
    }

    #[test]
    fn provider_failure_emits_one_error_terminal_record() {
        let calls = Rc::new(Cell::new(0));
        let transport = ToolLoop::new(
            BufferedTransport {
                reply: Err(LegError::Auth("bad key".to_string())),
                calls: Rc::clone(&calls),
                histories: Rc::new(RefCell::new(Vec::new())),
            },
            ToolRegistry::new(),
            None,
        );
        let mut bytes = Vec::new();
        let writer = Rc::new(RefCell::new(StreamJsonWriter::new(&mut bytes)));
        let mut sink = NoopSink;
        let error = execute_cold_exchange_core(
            &transport,
            &ExchangeMeta {
                model: "test-model".to_string(),
                base_url: "https://provider.test".to_string(),
            },
            Provider::Anthropic,
            &request("hello"),
            &mut sink,
            &mut Vec::new(),
            &writer,
        )
        .unwrap_err();
        drop(writer);

        let records = parse_records(&bytes);
        assert_eq!(calls.get(), 1);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["event"], "turn_start");
        assert_eq!(records[1]["event"], "turn_end");
        assert_eq!(records[1]["response"]["kind"], "error");
        assert_eq!(
            records[1]["response"]["exchange"]["exchange"]["outcome"]["event"],
            "response_error"
        );
        assert_eq!(error.kind(), "turn_failure");
    }

    #[test]
    fn attachment_resolution_failure_emits_terminal_error_without_provider_call() {
        let calls = Rc::new(Cell::new(0));
        let transport = ToolLoop::new(
            BufferedTransport {
                reply: Ok(AssistantReply::new("should not be used")),
                calls: Rc::clone(&calls),
                histories: Rc::new(RefCell::new(Vec::new())),
            },
            ToolRegistry::new(),
            None,
        );
        let mut request = request("describe");
        request.content = Some(vec![ContentBlock::Image {
            source: ImageSource::Attachment {
                id: "upload-1".to_string(),
                media_type: "image/png".to_string(),
                byte_len: 8,
                sha256: "0".repeat(64),
            },
        }]);
        let mut bytes = Vec::new();
        let writer = Rc::new(RefCell::new(StreamJsonWriter::new(&mut bytes)));
        let mut sink = NoopSink;
        let error = execute_cold_exchange_core(
            &transport,
            &ExchangeMeta {
                model: "test-model".to_string(),
                base_url: "https://provider.test".to_string(),
            },
            Provider::Anthropic,
            &request,
            &mut sink,
            &mut Vec::new(),
            &writer,
        )
        .unwrap_err();
        drop(writer);

        let records = parse_records(&bytes);
        assert_eq!(calls.get(), 0);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["event"], "turn_start");
        assert_eq!(records[1]["event"], "turn_end");
        assert_eq!(records[1]["response"]["kind"], "error");
        assert_eq!(
            records[1]["response"]["exchange"]["exchange"]["outcome"]["kind"],
            "usage"
        );
        assert!(error.to_string().contains("managed exchange session"));
    }

    #[test]
    fn writer_refuses_records_after_turn_end() {
        let mut bytes = Vec::new();
        let mut writer = StreamJsonWriter::new(&mut bytes);
        writer
            .write_event("turn_end", json!({"capped": false}))
            .unwrap();
        assert!(
            writer
                .write_event("text_delta", json!({"text": "late"}))
                .is_err()
        );
    }

    #[test]
    fn readme_contract_and_help_examples_are_parsable_ndjson() {
        assert_sequence(&jsonl_code_block(include_str!("../../README.md")));
        assert_sequence(&jsonl_code_block(include_str!(
            "../../docs/exchange-stream.md"
        )));

        let help = help_text();
        let examples = help
            .split_once("Example NDJSON:\n")
            .expect("help has example heading")
            .1
            .lines()
            .take_while(|line| line.starts_with('{'))
            .map(|line| serde_json::from_str(line).expect("help example record"))
            .collect::<Vec<Value>>();
        assert_sequence(&examples);
    }

    /// Each provider call's system prompt and messages.
    type CapturedCalls = Rc<RefCell<Vec<(Option<String>, Vec<Message>)>>>;

    struct SystemCapturingTransport {
        replies: RefCell<std::collections::VecDeque<AssistantReply>>,
        calls: CapturedCalls,
    }

    impl Transport for SystemCapturingTransport {
        fn send_conversation(&self, messages: &[Message]) -> Result<AssistantReply> {
            self.send_conversation_with_system_prompt(messages, None)
                .result
        }

        fn send_conversation_with_system_prompt(
            &self,
            messages: &[Message],
            system_prompt: Option<&str>,
        ) -> TransportCall<AssistantReply> {
            self.calls
                .borrow_mut()
                .push((system_prompt.map(str::to_owned), messages.to_vec()));
            let reply = self
                .replies
                .borrow_mut()
                .pop_front()
                .expect("test queued enough replies");
            TransportCall::new(Ok(reply), 1)
        }

        fn send_conversation_streaming_with_system_prompt(
            &self,
            messages: &[Message],
            system_prompt: Option<&str>,
            _on_event: &mut dyn FnMut(crate::transport::StreamEvent) -> Result<()>,
        ) -> TransportCall<AssistantReply> {
            self.send_conversation_with_system_prompt(messages, system_prompt)
        }
    }

    #[test]
    fn workspace_context_is_a_system_block_on_every_call_and_never_user_text() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let transport = ToolLoop::new(
            SystemCapturingTransport {
                replies: RefCell::new(
                    vec![
                        crate::tools::tests::tool_use_reply("toolu_1", "echo"),
                        AssistantReply::new("done"),
                    ]
                    .into(),
                ),
                calls: Rc::clone(&calls),
            },
            crate::tools::tests::echo_registry(Rc::new(Cell::new(0))),
            None,
        );
        let session_write_error = Rc::new(RefCell::new(None));
        let mut sink = NoopSink;
        let mut resumed = ResumedSession {
            session_id: "sess-test".to_string(),
            conversation: Conversation::new(),
            prior_turns: 0,
            next_turn_index: 0,
            summary: None,
            history_turn_indices: Vec::new(),
        };
        let mut request = request("check both");
        request.workspace_context = Some(crate::message::WorkspaceContext {
            directories: vec!["/primary".to_string(), "/extra dir".to_string()],
        });
        let mut bytes = Vec::new();
        let writer = Rc::new(RefCell::new(StreamJsonWriter::new(&mut bytes)));
        execute_session_exchange_core(
            &transport,
            &ExchangeMeta {
                model: "test-model".to_string(),
                base_url: "https://provider.test".to_string(),
            },
            Provider::Anthropic,
            &request,
            &mut sink,
            &mut resumed,
            session_write_error,
            &writer,
            Some("base prompt"),
        )
        .expect("turn succeeds");
        drop(writer);

        let expected =
            "Workspace context (non-user):\n{\"directories\":[\"/primary\",\"/extra dir\"]}";
        let calls = calls.borrow();
        assert_eq!(calls.len(), 2, "initial call plus one tool continuation");
        for (system_prompt, messages) in calls.iter() {
            let system_prompt = system_prompt.as_deref().expect("system prompt is sent");
            assert!(system_prompt.starts_with("base prompt"));
            assert!(system_prompt.ends_with(expected));
            assert_eq!(system_prompt.matches("Workspace context").count(), 1);
            assert_eq!(messages[0].text(), "check both");
            assert!(
                messages
                    .iter()
                    .all(|message| !message.text().contains("Workspace context"))
            );
        }
        let records = parse_records(&bytes);
        assert_eq!(records[0]["request"]["body"], "check both");
        assert_eq!(
            records[0]["request"]["workspace_context"],
            json!({"directories": ["/primary", "/extra dir"]})
        );
        assert!(
            !records
                .last()
                .unwrap()
                .to_string()
                .contains("Workspace context")
        );
    }

    #[test]
    fn failed_required_session_recording_is_an_error_terminal_outcome() {
        let calls = Rc::new(Cell::new(0));
        let transport = ToolLoop::new(
            BufferedTransport {
                reply: Ok(AssistantReply::new("not committed")),
                calls: Rc::clone(&calls),
                histories: Rc::new(RefCell::new(Vec::new())),
            },
            ToolRegistry::new(),
            None,
        );
        let session_write_error = Rc::new(RefCell::new(None));
        let mut sink: Box<dyn EventSink> = Box::new(CompositeEventSink {
            session: Box::new(FailingSink),
            event_log: Box::new(NoopSink),
            session_write_error: Rc::clone(&session_write_error),
        });
        let mut resumed = ResumedSession {
            session_id: "sess-test".to_string(),
            conversation: Conversation::new(),
            prior_turns: 0,
            next_turn_index: 0,
            summary: None,
            history_turn_indices: Vec::new(),
        };
        let mut bytes = Vec::new();
        let writer = Rc::new(RefCell::new(StreamJsonWriter::new(&mut bytes)));
        let error = execute_session_exchange_core(
            &transport,
            &ExchangeMeta {
                model: "test-model".to_string(),
                base_url: "https://provider.test".to_string(),
            },
            Provider::Anthropic,
            &request("hello"),
            sink.as_mut(),
            &mut resumed,
            session_write_error,
            &writer,
            None,
        )
        .unwrap_err();
        drop(writer);

        let records = parse_records(&bytes);
        assert_eq!(calls.get(), 1);
        assert_eq!(records[0]["session_id"], "sess-test");
        assert_eq!(records[1]["event"], "turn_end");
        assert_eq!(records[1]["response"]["kind"], "error");
        assert_eq!(
            records[1]["response"]["body"],
            "io error: failed to record session trail: session disk full"
        );
        assert_eq!(
            records[1]["response"]["exchange"]["exchange"]["outcome"]["event"],
            "response_error"
        );
        assert!(resumed.conversation.messages().is_empty());
        assert!(matches!(error, LegError::Io(_)));
    }
}
