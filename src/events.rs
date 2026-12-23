//! Structured exchange-record types shared by the peer-message envelope.
//!
//! [`ExchangeMeta`] is the replay-relevant metadata ([`model`](ExchangeMeta::model)
//! / [`base_url`](ExchangeMeta::base_url)) known before a provider call is made.
//! [`Exchange`] (paired with [`RequestRecord`]/[`Outcome`]) is the record of one
//! completed call — nested inside a [`crate::message::MessageEnvelope`] via
//! [`crate::message::WrappedExchange`] so a reply is observable in-band, in
//! memory, with no side trail.
//!
//! Baton's upstream module of the same name additionally owns a JSONL side
//! trail (`LEG_EVENT_LOG`, `BATON_EVENT_LOG` upstream) and its
//! `ExchangeEvent`/`EventSink` write path — ported here (leg#3), trimmed of
//! roles/A2A/mailbox framing, which are out of scope for `leg`. The read path
//! (parsing/formatting that trail back) lives in [`crate::log`], which
//! imports `Exchange`/`RequestRecord`/`Outcome` from here rather than
//! defining its own deserialize mirrors, since these types are already
//! `Deserialize`.

use std::io::{self, Write};

use serde::{Deserialize, Serialize};

use crate::model::{ContentBlock, as_single_text};
use crate::tools::ToolEvent;
use crate::transport::routes::RouteSwitchReason;

/// Schema discriminator stamped on the nested exchange record.
pub const SCHEMA: &str = "baton.exchange/v1";

/// Replay-relevant metadata about an exchange, known before the call is made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeMeta {
    /// Model id the request targets.
    pub model: String,
    /// Base URL the request is sent to.
    pub base_url: String,
}

/// One request paired with its single outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exchange {
    /// The recorded request (carries everything needed to replay it).
    pub request: RequestRecord,
    /// The recorded terminal outcome (success reply or failure).
    pub outcome: Outcome,
}

/// The replay-relevant fields of a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestRecord {
    /// Wall-clock emission time, Unix epoch milliseconds.
    pub ts_ms: u64,
    /// Model id the request targeted.
    pub model: String,
    /// Base URL the request was sent to.
    pub base_url: String,
    /// The user prompt text.
    pub prompt: String,
    /// The turn's content blocks when it is not a single text block (images,
    /// tool results, multiple blocks); absent for a text-only prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<ContentBlock>>,
    /// Session this turn belongs to; absent on single-turn `ask`/`exchange`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Monotonic turn number within the session; absent on `ask`/`exchange`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_index: Option<u64>,
}

/// The terminal outcome of an exchange.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event")]
pub enum Outcome {
    /// The call succeeded.
    #[serde(rename = "response_ok")]
    Ok {
        /// Wall-clock emission time, Unix epoch milliseconds.
        ts_ms: u64,
        /// Time spent in the provider call, milliseconds.
        duration_ms: u64,
        /// The assistant reply text.
        reply: String,
        /// The reply's content blocks when it is not a single text block
        /// (tool calls, multiple blocks); omitted for a text-only reply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<Vec<ContentBlock>>,
        /// Provider-reported input (prompt) tokens; omitted when unknown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        /// Provider-reported output (completion) tokens; omitted when unknown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u64>,
        /// Provider-reported terminal reason; omitted when unknown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<String>,
        /// Total provider attempts in this exchange; absent in older records.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempts: Option<u64>,
        /// Session this outcome belongs to; absent on `ask`/`exchange`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Monotonic turn number matching the session request; absent when
        /// `session_id` is absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_index: Option<u64>,
    },
    /// The call failed; `kind` is the stable machine class.
    #[serde(rename = "response_error")]
    Error {
        /// Wall-clock emission time, Unix epoch milliseconds.
        ts_ms: u64,
        /// Time spent before the failure resolved, milliseconds.
        duration_ms: u64,
        /// Stable machine-readable error class (mirrors [`crate::error::LegError::kind`]).
        kind: String,
        /// Human-readable error description.
        message: String,
        /// Provider terminal reason when a reply failed at its token limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<String>,
        /// Total provider attempts in this exchange; absent in older records.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempts: Option<u64>,
        /// Session this outcome belongs to; absent on `ask`/`exchange`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Monotonic turn number matching the session request; absent when
        /// `session_id` is absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_index: Option<u64>,
    },
}

/// The trail's `content` field for `blocks`: `None` for a text-only turn (one
/// text block, fully carried by `prompt`/`reply`), else the blocks verbatim.
///
/// Omitting the field for text-only turns keeps those trail lines
/// byte-identical to the pre-block format that baton also reads.
pub fn trail_content(blocks: &[ContentBlock]) -> Option<Vec<ContentBlock>> {
    match as_single_text(blocks) {
        Some(_) => None,
        None => Some(blocks.to_vec()),
    }
}

/// Current wall-clock time as Unix epoch milliseconds.
pub fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the Unix epoch")
        .as_millis() as u64
}

/// A single lifecycle event for the JSONL exchange trail (`LEG_EVENT_LOG`, or
/// a `--resume` session file).
///
/// Serialized as JSONL: the `event` tag selects the kind and `schema` carries
/// [`SCHEMA`]. Trimmed from baton's upstream `ExchangeEvent` — no role/A2A/
/// mailbox framing, which are out of scope for `leg`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ExchangeEvent {
    /// Emitted before the provider call. Carries enough to replay the exchange.
    Request {
        /// Schema discriminator ([`SCHEMA`]).
        schema: &'static str,
        /// Wall-clock emission time, Unix epoch milliseconds.
        ts_ms: u64,
        /// Model id the request targets.
        model: String,
        /// Base URL the request is sent to.
        base_url: String,
        /// The user prompt text.
        prompt: String,
        /// The turn's content blocks when it is not a single text block;
        /// omitted for a text-only prompt (see [`trail_content`]).
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<Vec<ContentBlock>>,
        /// Session this turn belongs to, when emitted from `leg session`.
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Monotonic turn number within the session, starting at 0.
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_index: Option<u64>,
    },
    /// Emitted when the provider call succeeds.
    ResponseOk {
        /// Schema discriminator ([`SCHEMA`]).
        schema: &'static str,
        /// Wall-clock emission time, Unix epoch milliseconds.
        ts_ms: u64,
        /// Time spent in the provider call, milliseconds.
        duration_ms: u64,
        /// The assistant reply text.
        reply: String,
        /// The reply's content blocks when it is not a single text block;
        /// omitted for a text-only reply (see [`trail_content`]).
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<Vec<ContentBlock>>,
        /// Provider-reported input (prompt) tokens; omitted when unknown.
        #[serde(skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        /// Provider-reported output (completion) tokens; omitted when unknown.
        #[serde(skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u64>,
        /// Provider-reported terminal reason; omitted when unknown.
        #[serde(skip_serializing_if = "Option::is_none")]
        stop_reason: Option<String>,
        /// Total provider attempts used by the exchange.
        #[serde(skip_serializing_if = "Option::is_none")]
        attempts: Option<u64>,
        /// Session this outcome belongs to, when emitted for a session turn.
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Monotonic turn number matching the session request.
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_index: Option<u64>,
    },
    /// Emitted when the provider call fails.
    ResponseError {
        /// Schema discriminator ([`SCHEMA`]).
        schema: &'static str,
        /// Wall-clock emission time, Unix epoch milliseconds.
        ts_ms: u64,
        /// Time spent before the failure resolved, milliseconds.
        duration_ms: u64,
        /// Stable machine-readable error class (see [`crate::error::LegError::kind`]).
        kind: String,
        /// Human-readable error description.
        message: String,
        /// Provider terminal reason when a reply failed at its token limit.
        #[serde(skip_serializing_if = "Option::is_none")]
        stop_reason: Option<String>,
        /// Total provider attempts used by the exchange.
        #[serde(skip_serializing_if = "Option::is_none")]
        attempts: Option<u64>,
        /// Session this outcome belongs to, when emitted for a session turn.
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Monotonic turn number matching the session request.
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_index: Option<u64>,
    },
    /// Emitted once per dispatched tool round, before that round's
    /// `tool_call` lines: the `tool_use` reply's full content blocks, so a
    /// resume can rebuild the round (its text and call grouping) verbatim.
    ToolRound {
        /// Schema discriminator ([`SCHEMA`]).
        schema: &'static str,
        /// Wall-clock emission time, Unix epoch milliseconds.
        ts_ms: u64,
        /// The `tool_use` reply's content blocks, in reply order.
        content: Vec<ContentBlock>,
        /// The model that served this round; absent when it is unknown or
        /// when the round was served by the configured primary.
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Session this round belongs to, when emitted for a session turn.
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Turn number of the session request this round runs within.
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_index: Option<u64>,
    },
    /// Emitted just before the tool loop dispatches one `tool_use` call,
    /// between the turn's `request` and its outcome.
    ToolCall {
        /// Schema discriminator ([`SCHEMA`]).
        schema: &'static str,
        /// Wall-clock emission time, Unix epoch milliseconds.
        ts_ms: u64,
        /// Provider-assigned call id, echoed by the matching `tool_result`.
        tool_use_id: String,
        /// The called tool's name.
        tool_name: String,
        /// The call's JSON arguments.
        input: serde_json::Value,
        /// Session this call belongs to, when emitted for a session turn.
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Turn number of the session request this call runs within.
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_index: Option<u64>,
    },
    /// Emitted exactly once per `tool_call`, when that call finishes.
    ToolResult {
        /// Schema discriminator ([`SCHEMA`]).
        schema: &'static str,
        /// Wall-clock emission time, Unix epoch milliseconds.
        ts_ms: u64,
        /// The `tool_call` this result answers.
        tool_use_id: String,
        /// The called tool's name.
        tool_name: String,
        /// Whether the call completed or failed; the only error signal.
        status: ToolStatus,
        /// The tool's output; present only when `completed`.
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<String>,
        /// The failure message; present only when `failed`.
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// Session this result belongs to, when emitted for a session turn.
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Turn number of the session request this call runs within.
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_index: Option<u64>,
    },
    /// Emitted once per route switch: the provider moved from one fallback
    /// route to another.
    ///
    /// The line names the models involved, the reason, and when the previous
    /// route becomes eligible again. It never carries a credential, a provider
    /// status, a response body, or an error message.
    RouteSwitch {
        /// Schema discriminator ([`SCHEMA`]).
        schema: &'static str,
        /// Wall-clock emission time, Unix epoch milliseconds.
        ts_ms: u64,
        /// The model that was serving before the switch.
        from_model: String,
        /// The model that serves after the switch.
        to_model: String,
        /// Why the switch happened.
        reason: RouteSwitchReason,
        /// When the previous route becomes eligible again, in epoch
        /// milliseconds; absent when the route is eligible again immediately.
        #[serde(skip_serializing_if = "Option::is_none")]
        cooldown_until_ms: Option<u64>,
        /// Session this switch belongs to, when emitted for a session turn.
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Turn number of the session request this switch runs within.
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_index: Option<u64>,
    },
    /// Emitted before a provider request that uses a compacted history.
    Compaction {
        /// Schema discriminator ([`SCHEMA`]).
        schema: &'static str,
        /// Wall-clock emission time, Unix epoch milliseconds.
        ts_ms: u64,
        /// Session that owns the compacted history.
        session_id: String,
        /// Turn whose provider request consumes this summary.
        turn_index: u64,
        /// First turn retained after the summarized prefix.
        retained_from_turn_index: u64,
        /// When the compaction split the active span, how many of that turn's
        /// leading tool rounds the summary replaces (relative to the
        /// still-kept chain; repeat splits sum per turn). `None` for a
        /// complete-turn compaction.
        #[serde(skip_serializing_if = "Option::is_none")]
        first_kept_tool_round: Option<u64>,
        /// Plain-text summary of the dropped history.
        summary: String,
    },
    /// Emitted once by `leg session` at the start of a run, before any turn.
    SessionStart {
        /// Schema discriminator ([`SCHEMA`]).
        schema: &'static str,
        /// Wall-clock emission time, Unix epoch milliseconds.
        ts_ms: u64,
        /// Stable id for this session run, carried by every turn's `request`.
        session_id: String,
    },
    /// Emitted once by `leg session` on a clean exit (EOF / `/exit`).
    SessionEnd {
        /// Schema discriminator ([`SCHEMA`]).
        schema: &'static str,
        /// Wall-clock emission time, Unix epoch milliseconds.
        ts_ms: u64,
        /// The session this closes; equals the matching `SessionStart.session_id`.
        session_id: String,
        /// Count of turns whose `request` was emitted in this session.
        turns: u64,
    },
}

/// The terminal status of a persisted `tool_result`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    /// The tool ran and returned output.
    Completed,
    /// The tool was unknown or its handler returned an error.
    Failed,
    /// The pre-tool hook vetoed the call before its handler ran.
    Denied,
}

/// Read-side mirror of a `tool_round` trail line.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ToolRoundRecord {
    /// The `tool_use` reply's content blocks, in reply order.
    pub content: Vec<ContentBlock>,
    /// The model that served the round; absent in older lines and when the
    /// round was served by the configured primary.
    #[serde(default)]
    pub model: Option<String>,
}

/// Read-side mirror of a `tool_call` trail line.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ToolCallRecord {
    /// Wall-clock emission time, Unix epoch milliseconds.
    pub ts_ms: u64,
    /// Provider-assigned call id.
    pub tool_use_id: String,
    /// The called tool's name; empty when a legacy line omits it.
    #[serde(default)]
    pub tool_name: String,
    /// The call's JSON arguments.
    #[serde(default)]
    pub input: serde_json::Value,
}

/// Read-side mirror of a `tool_result` trail line.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ToolResultRecord {
    /// Wall-clock emission time, Unix epoch milliseconds.
    pub ts_ms: u64,
    /// The `tool_call` this result answers.
    pub tool_use_id: String,
    /// The called tool's name; empty when a legacy line omits it.
    #[serde(default)]
    pub tool_name: String,
    /// Whether the call completed or failed.
    pub status: ToolStatus,
    /// The tool's output, when `completed`.
    #[serde(default)]
    pub result: Option<String>,
    /// The failure message, when `failed`.
    #[serde(default)]
    pub error: Option<String>,
}

/// Read-side record for a persisted context compaction event.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CompactionRecord {
    /// Wall-clock emission time, Unix epoch milliseconds.
    pub ts_ms: u64,
    /// Session that owns the compacted history.
    pub session_id: String,
    /// Turn whose provider request consumes this summary.
    pub turn_index: u64,
    /// First turn retained after the summarized prefix.
    pub retained_from_turn_index: u64,
    /// When the compaction split the active span, how many of that turn's
    /// leading tool rounds the summary replaces; trails written before
    /// active-span splitting lack the field. Repeat splits of one turn sum.
    #[serde(default)]
    pub first_kept_tool_round: Option<u64>,
    /// Plain-text summary of the dropped history.
    pub summary: String,
}

impl ExchangeEvent {
    /// Builds the append-only session compaction event.
    pub fn compaction(
        ts_ms: u64,
        session_id: &str,
        turn_index: u64,
        retained_from_turn_index: u64,
        first_kept_tool_round: Option<u64>,
        summary: &str,
    ) -> Self {
        ExchangeEvent::Compaction {
            schema: SCHEMA,
            ts_ms,
            session_id: session_id.to_string(),
            turn_index,
            retained_from_turn_index,
            first_kept_tool_round,
            summary: summary.to_string(),
        }
    }

    /// Builds the persisted form of a tool-loop [`ToolEvent`], stamped with
    /// the session turn's `(session_id, turn_index)` when there is one.
    pub fn from_tool_event(ts_ms: u64, event: ToolEvent<'_>, turn: Option<(&str, u64)>) -> Self {
        let session_id = turn.map(|(id, _)| id.to_string());
        let turn_index = turn.map(|(_, index)| index);
        match event {
            ToolEvent::Round { content, model } => ExchangeEvent::ToolRound {
                schema: SCHEMA,
                ts_ms,
                content: content.to_vec(),
                model: model.map(str::to_string),
                session_id,
                turn_index,
            },
            ToolEvent::Call { id, name, input } => ExchangeEvent::ToolCall {
                schema: SCHEMA,
                ts_ms,
                tool_use_id: id.to_string(),
                tool_name: name.to_string(),
                input: input.clone(),
                session_id,
                turn_index,
            },
            ToolEvent::Result {
                id,
                name,
                output,
                status,
            } => {
                let (result, error) = match status {
                    ToolStatus::Completed => (Some(output.to_string()), None),
                    ToolStatus::Failed | ToolStatus::Denied => (None, Some(output.to_string())),
                };
                ExchangeEvent::ToolResult {
                    schema: SCHEMA,
                    ts_ms,
                    tool_use_id: id.to_string(),
                    tool_name: name.to_string(),
                    status,
                    result,
                    error,
                    session_id,
                    turn_index,
                }
            }
            ToolEvent::RouteSwitch {
                from_model,
                to_model,
                reason,
                cooldown_until_ms,
            } => ExchangeEvent::RouteSwitch {
                schema: SCHEMA,
                ts_ms,
                from_model: from_model.to_string(),
                to_model: to_model.to_string(),
                reason,
                cooldown_until_ms,
                session_id,
                turn_index,
            },
        }
    }

    /// Builds the request event for a single-turn `ask`/`exchange` (no
    /// session framing).
    pub fn request(ts_ms: u64, meta: &ExchangeMeta, prompt: &str) -> Self {
        ExchangeEvent::Request {
            schema: SCHEMA,
            ts_ms,
            model: meta.model.clone(),
            base_url: meta.base_url.clone(),
            prompt: prompt.to_string(),
            content: None,
            session_id: None,
            turn_index: None,
        }
    }

    /// Builds a session turn's request event, stamped with the run's
    /// `session_id` and this turn's `turn_index`.
    pub fn session_request(
        ts_ms: u64,
        meta: &ExchangeMeta,
        prompt: &str,
        session_id: &str,
        turn_index: u64,
    ) -> Self {
        ExchangeEvent::Request {
            schema: SCHEMA,
            ts_ms,
            model: meta.model.clone(),
            base_url: meta.base_url.clone(),
            prompt: prompt.to_string(),
            content: None,
            session_id: Some(session_id.to_string()),
            turn_index: Some(turn_index),
        }
    }

    /// Builds the session-start marker stamping the run's `session_id`.
    pub fn session_start(ts_ms: u64, session_id: &str) -> Self {
        ExchangeEvent::SessionStart {
            schema: SCHEMA,
            ts_ms,
            session_id: session_id.to_string(),
        }
    }

    /// Builds the session-end marker, recording the run's `session_id` and the
    /// number of turns emitted.
    pub fn session_end(ts_ms: u64, session_id: &str, turns: u64) -> Self {
        ExchangeEvent::SessionEnd {
            schema: SCHEMA,
            ts_ms,
            session_id: session_id.to_string(),
            turns,
        }
    }

    /// Builds the success outcome event for a single-turn `ask`/`exchange`
    /// (no session framing).
    pub fn response_ok(
        ts_ms: u64,
        duration_ms: u64,
        reply: &str,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        stop_reason: Option<&str>,
    ) -> Self {
        Self::response_ok_inner(
            ts_ms,
            duration_ms,
            reply,
            input_tokens,
            output_tokens,
            stop_reason,
            None,
            None,
            None,
        )
    }

    /// Builds a success outcome for a session turn, carrying the same
    /// `session_id`/`turn_index` as its request.
    #[allow(clippy::too_many_arguments)]
    pub fn session_response_ok(
        ts_ms: u64,
        duration_ms: u64,
        reply: &str,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        stop_reason: Option<&str>,
        session_id: &str,
        turn_index: u64,
    ) -> Self {
        Self::response_ok_inner(
            ts_ms,
            duration_ms,
            reply,
            input_tokens,
            output_tokens,
            stop_reason,
            None,
            Some(session_id),
            Some(turn_index),
        )
    }

    /// Builds a success outcome carrying the total provider-attempt count.
    #[allow(clippy::too_many_arguments)]
    pub fn response_ok_with_attempts(
        ts_ms: u64,
        duration_ms: u64,
        reply: &str,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        stop_reason: Option<&str>,
        attempts: u64,
    ) -> Self {
        Self::response_ok_inner(
            ts_ms,
            duration_ms,
            reply,
            input_tokens,
            output_tokens,
            stop_reason,
            Some(attempts),
            None,
            None,
        )
    }

    /// Builds a session success outcome carrying the total provider-attempt
    /// count.
    #[allow(clippy::too_many_arguments)]
    pub fn session_response_ok_with_attempts(
        ts_ms: u64,
        duration_ms: u64,
        reply: &str,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        stop_reason: Option<&str>,
        session_id: &str,
        turn_index: u64,
        attempts: u64,
    ) -> Self {
        Self::response_ok_inner(
            ts_ms,
            duration_ms,
            reply,
            input_tokens,
            output_tokens,
            stop_reason,
            Some(attempts),
            Some(session_id),
            Some(turn_index),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn response_ok_inner(
        ts_ms: u64,
        duration_ms: u64,
        reply: &str,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        stop_reason: Option<&str>,
        attempts: Option<u64>,
        session_id: Option<&str>,
        turn_index: Option<u64>,
    ) -> Self {
        ExchangeEvent::ResponseOk {
            schema: SCHEMA,
            ts_ms,
            duration_ms,
            reply: reply.to_string(),
            content: None,
            input_tokens,
            output_tokens,
            stop_reason: stop_reason.map(str::to_string),
            attempts,
            session_id: session_id.map(str::to_string),
            turn_index,
        }
    }

    /// Builds the failure outcome event for a single-turn `ask`/`exchange`
    /// (no session framing).
    pub fn response_error(ts_ms: u64, duration_ms: u64, err: &crate::error::LegError) -> Self {
        Self::response_error_inner(ts_ms, duration_ms, err, None, None, None)
    }

    /// Builds a failure outcome carrying the total provider-attempt count.
    pub fn response_error_with_attempts(
        ts_ms: u64,
        duration_ms: u64,
        err: &crate::error::LegError,
        attempts: u64,
    ) -> Self {
        Self::response_error_inner(ts_ms, duration_ms, err, Some(attempts), None, None)
    }

    /// Builds a failure outcome for a session turn, carrying the same
    /// `session_id`/`turn_index` as its request.
    pub fn session_response_error(
        ts_ms: u64,
        duration_ms: u64,
        err: &crate::error::LegError,
        session_id: &str,
        turn_index: u64,
    ) -> Self {
        Self::response_error_inner(
            ts_ms,
            duration_ms,
            err,
            None,
            Some(session_id),
            Some(turn_index),
        )
    }

    /// Builds a session failure outcome carrying the total provider-attempt
    /// count.
    pub fn session_response_error_with_attempts(
        ts_ms: u64,
        duration_ms: u64,
        err: &crate::error::LegError,
        session_id: &str,
        turn_index: u64,
        attempts: u64,
    ) -> Self {
        Self::response_error_inner(
            ts_ms,
            duration_ms,
            err,
            Some(attempts),
            Some(session_id),
            Some(turn_index),
        )
    }

    fn response_error_inner(
        ts_ms: u64,
        duration_ms: u64,
        err: &crate::error::LegError,
        attempts: Option<u64>,
        session_id: Option<&str>,
        turn_index: Option<u64>,
    ) -> Self {
        ExchangeEvent::ResponseError {
            schema: SCHEMA,
            ts_ms,
            duration_ms,
            kind: err.kind().to_string(),
            message: err.to_string(),
            stop_reason: err.stop_reason().map(str::to_string),
            attempts,
            session_id: session_id.map(str::to_string),
            turn_index,
        }
    }

    /// Attaches `blocks` as the `content` of a `request` or `response_ok`
    /// event, keeping the field absent when `blocks` is text-only (see
    /// [`trail_content`]). A no-op on every other event kind.
    pub fn with_content(mut self, blocks: &[ContentBlock]) -> Self {
        match &mut self {
            ExchangeEvent::Request { content, .. } | ExchangeEvent::ResponseOk { content, .. } => {
                *content = trail_content(blocks);
            }
            _ => {}
        }
        self
    }

    /// Mirrors an already-recorded [`RequestRecord`] (from a [`Participant`]'s
    /// in-band [`Exchange`]) onto the flat JSONL trail, so `ask`/`exchange`'s
    /// single call through [`crate::participant::LocalParticipant`] and
    /// `session`'s direct calls emit exactly the same wire shape.
    ///
    /// [`Participant`]: crate::participant::Participant
    pub fn from_request_record(request: &RequestRecord) -> Self {
        ExchangeEvent::Request {
            schema: SCHEMA,
            ts_ms: request.ts_ms,
            model: request.model.clone(),
            base_url: request.base_url.clone(),
            prompt: request.prompt.clone(),
            content: request.content.clone(),
            session_id: request.session_id.clone(),
            turn_index: request.turn_index,
        }
    }

    /// Mirrors an already-recorded [`Outcome`] onto the flat JSONL trail; see
    /// [`ExchangeEvent::from_request_record`].
    pub fn from_outcome(outcome: &Outcome) -> Self {
        match outcome {
            Outcome::Ok {
                ts_ms,
                duration_ms,
                reply,
                content,
                input_tokens,
                output_tokens,
                stop_reason,
                attempts,
                session_id,
                turn_index,
            } => ExchangeEvent::ResponseOk {
                schema: SCHEMA,
                ts_ms: *ts_ms,
                duration_ms: *duration_ms,
                reply: reply.clone(),
                content: content.clone(),
                input_tokens: *input_tokens,
                output_tokens: *output_tokens,
                stop_reason: stop_reason.clone(),
                attempts: *attempts,
                session_id: session_id.clone(),
                turn_index: *turn_index,
            },
            Outcome::Error {
                ts_ms,
                duration_ms,
                kind,
                message,
                stop_reason,
                attempts,
                session_id,
                turn_index,
            } => ExchangeEvent::ResponseError {
                schema: SCHEMA,
                ts_ms: *ts_ms,
                duration_ms: *duration_ms,
                kind: kind.clone(),
                message: message.clone(),
                stop_reason: stop_reason.clone(),
                attempts: *attempts,
                session_id: session_id.clone(),
                turn_index: *turn_index,
            },
        }
    }
}

/// Sink for exchange events.
///
/// Implementations persist or discard events; the orchestration code is
/// written against this trait so recording can be toggled without branching
/// the exchange logic.
pub trait EventSink {
    /// Records a single event. Returns an error only if persistence failed;
    /// the caller decides whether that is fatal (it is not, on `leg`'s
    /// paths — a sink failure is downgraded to a stderr warning).
    fn record(&mut self, event: &ExchangeEvent) -> io::Result<()>;

    /// Names the model that served the turn, when it is only known after the
    /// provider call.
    ///
    /// Sinks that write each record as it happens ignore this; a sink that
    /// holds a turn's records until the model is known uses it to name the
    /// turn's request line.
    fn set_served_model(&mut self, _model: &str) {}

    /// Writes the records the sink is holding, in occurrence order.
    ///
    /// A sink that writes every record as it happens has nothing to flush; a
    /// sink that defers its records writes them here, so a session boundary
    /// is recorded before the sink is released.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A shared handle records through the sink it wraps, so one opened trail can
/// be written by both a driver and the tool loop's observer.
impl<S: EventSink + ?Sized> EventSink for std::rc::Rc<std::cell::RefCell<S>> {
    fn record(&mut self, event: &ExchangeEvent) -> io::Result<()> {
        self.borrow_mut().record(event)
    }

    fn set_served_model(&mut self, model: &str) {
        self.borrow_mut().set_served_model(model);
    }

    fn flush(&mut self) -> io::Result<()> {
        self.borrow_mut().flush()
    }
}

impl<S: EventSink + ?Sized> EventSink for Box<S> {
    fn record(&mut self, event: &ExchangeEvent) -> io::Result<()> {
        (**self).record(event)
    }

    fn set_served_model(&mut self, model: &str) {
        (**self).set_served_model(model);
    }

    fn flush(&mut self) -> io::Result<()> {
        (**self).flush()
    }
}

/// A sink that holds a turn's records until the model that served it is
/// known.
///
/// With fallback routes the serving model is only resolved once the provider
/// call has returned, so the turn's request line cannot name it when it is
/// written. This sink holds the turn's records and writes them in occurrence
/// order when the turn's terminal outcome arrives: the request line first,
/// naming the resolved model, followed by the intermediate records.
///
/// Without fallback routes the records are written as they happen, keeping
/// the pre-call request line and its torn-request behavior.
pub struct DeferredSink {
    inner: Box<dyn EventSink>,
    served_model: Option<String>,
    records: Vec<ExchangeEvent>,
}

impl DeferredSink {
    /// Creates a deferred sink over `inner`.
    pub fn new(inner: Box<dyn EventSink>) -> Self {
        Self {
            inner,
            served_model: None,
            records: Vec::new(),
        }
    }

    /// Writes the held records, naming the served model on the request line.
    fn flush_records(&mut self) -> io::Result<()> {
        let served_model = self.served_model.clone();
        for mut event in std::mem::take(&mut self.records) {
            if let ExchangeEvent::Request { model, .. } = &mut event
                && let Some(served_model) = &served_model
            {
                *model = served_model.clone();
            }
            self.inner.record(&event)?;
        }
        Ok(())
    }
}

impl EventSink for DeferredSink {
    fn record(&mut self, event: &ExchangeEvent) -> io::Result<()> {
        self.records.push(event.clone());
        if matches!(
            event,
            ExchangeEvent::ResponseOk { .. } | ExchangeEvent::ResponseError { .. }
        ) {
            self.flush_records()?;
        }
        Ok(())
    }

    fn set_served_model(&mut self, model: &str) {
        self.served_model = Some(model.to_string());
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_records()
    }
}

/// An [`EventSink`] that discards everything. Used when recording is disabled.
pub struct NoopSink;

impl EventSink for NoopSink {
    fn record(&mut self, _event: &ExchangeEvent) -> io::Result<()> {
        Ok(())
    }
}

/// An [`EventSink`] that writes one JSON object per line to a [`Write`].
///
/// Each event is flushed immediately so a consumer tailing the sink sees the
/// request line before the (possibly slow) response line.
pub struct WriterSink<W: Write> {
    writer: W,
}

impl<W: Write> WriterSink<W> {
    /// Creates a sink that writes JSONL to `writer`.
    pub fn new(writer: W) -> Self {
        Self { writer }
    }
}

impl<W: Write> EventSink for WriterSink<W> {
    fn record(&mut self, event: &ExchangeEvent) -> io::Result<()> {
        let line = serde_json::to_string(event).map_err(io::Error::other)?;
        self.writer.write_all(line.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn meta() -> ExchangeMeta {
        ExchangeMeta {
            model: "claude-test-model".to_string(),
            base_url: "https://api.anthropic.com".to_string(),
        }
    }

    #[test]
    fn request_event_serializes_with_schema_and_replay_fields() {
        let event = ExchangeEvent::request(1_700_000_000_000, &meta(), "hello");
        let value: Value = serde_json::to_value(&event).expect("serializes");
        assert_eq!(value["event"], "request");
        assert_eq!(value["schema"], SCHEMA);
        assert_eq!(value["ts_ms"], 1_700_000_000_000u64);
        assert_eq!(value["model"], "claude-test-model");
        assert_eq!(value["base_url"], "https://api.anthropic.com");
        assert_eq!(value["prompt"], "hello");
        assert!(value.get("session_id").is_none());
        assert!(value.get("turn_index").is_none());
    }

    #[test]
    fn session_request_event_carries_session_framing() {
        let event = ExchangeEvent::session_request(1, &meta(), "hi", "sess-1", 2);
        let value: Value = serde_json::to_value(&event).expect("serializes");
        assert_eq!(value["session_id"], "sess-1");
        assert_eq!(value["turn_index"], 2);
    }

    #[test]
    fn response_ok_event_omits_absent_optional_fields() {
        let event = ExchangeEvent::response_ok(1, 2, "hi", None, None, None);
        let value: Value = serde_json::to_value(&event).expect("serializes");
        assert_eq!(value["event"], "response_ok");
        assert!(value.get("input_tokens").is_none());
        assert!(value.get("output_tokens").is_none());
        assert!(value.get("stop_reason").is_none());
        assert!(value.get("session_id").is_none());
    }

    #[test]
    fn session_start_and_end_serialize_with_session_id() {
        let start = ExchangeEvent::session_start(1, "sess-1");
        let value: Value = serde_json::to_value(&start).expect("serializes");
        assert_eq!(value["event"], "session_start");
        assert_eq!(value["session_id"], "sess-1");

        let end = ExchangeEvent::session_end(2, "sess-1", 3);
        let value: Value = serde_json::to_value(&end).expect("serializes");
        assert_eq!(value["event"], "session_end");
        assert_eq!(value["turns"], 3);
    }

    #[test]
    fn compaction_event_serializes_the_resume_boundary() {
        let event =
            ExchangeEvent::compaction(11, "sess-1", 5, 3, Some(2), "keep the user's constraints");
        let value = serde_json::to_value(event).expect("serializes");
        assert_eq!(value["schema"], SCHEMA);
        assert_eq!(value["event"], "compaction");
        assert_eq!(value["ts_ms"], 11);
        assert_eq!(value["session_id"], "sess-1");
        assert_eq!(value["turn_index"], 5);
        assert_eq!(value["retained_from_turn_index"], 3);
        assert_eq!(value["first_kept_tool_round"], 2);
        assert_eq!(value["summary"], "keep the user's constraints");

        let complete = ExchangeEvent::compaction(12, "sess-1", 6, 6, None, "history only");
        let value = serde_json::to_value(complete).expect("serializes");
        assert!(value.get("first_kept_tool_round").is_none());
    }

    #[test]
    fn response_error_event_serializes_kind_and_message() {
        let err = crate::error::LegError::Auth("bad credentials".to_string());
        let event = ExchangeEvent::response_error(1, 2, &err);
        let value: Value = serde_json::to_value(&event).expect("serializes");
        assert_eq!(value["event"], "response_error");
        assert_eq!(value["kind"], "auth");
        assert_eq!(value["message"], err.to_string());
        assert!(value.get("stop_reason").is_none());
    }

    #[test]
    fn response_error_event_serializes_provider_stop_reason() {
        let err = crate::error::LegError::token_limit_reply(1024, "max_output_tokens");
        let event = ExchangeEvent::response_error(1, 2, &err);
        let value: Value = serde_json::to_value(&event).expect("serializes");

        assert_eq!(value["event"], "response_error");
        assert_eq!(value["kind"], "decode");
        assert_eq!(value["stop_reason"], "max_output_tokens");
    }

    #[test]
    fn response_error_mirrored_from_outcome_keeps_stop_reason() {
        let outcome = Outcome::Error {
            ts_ms: 2,
            duration_ms: 1,
            kind: "decode".to_string(),
            message: "response decode error".to_string(),
            stop_reason: Some("length".to_string()),
            attempts: Some(1),
            session_id: None,
            turn_index: None,
        };
        let event = ExchangeEvent::from_outcome(&outcome);
        let value: Value = serde_json::to_value(&event).expect("serializes");

        assert_eq!(value["stop_reason"], "length");
    }

    #[test]
    fn writer_sink_writes_one_json_line_per_event() {
        let mut buf = Vec::new();
        {
            let mut sink = WriterSink::new(&mut buf);
            sink.record(&ExchangeEvent::request(1, &meta(), "hello"))
                .expect("records");
            sink.record(&ExchangeEvent::response_ok(2, 1, "hi", None, None, None))
                .expect("records");
        }
        let text = String::from_utf8(buf).expect("utf8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: Value = serde_json::from_str(lines[0]).expect("json");
        assert_eq!(first["event"], "request");
        let second: Value = serde_json::from_str(lines[1]).expect("json");
        assert_eq!(second["event"], "response_ok");
    }

    #[test]
    fn tool_round_event_serializes_its_field_names() {
        let content = [
            ContentBlock::text("calling"),
            ContentBlock::ToolUse {
                id: "toolu_1".to_string(),
                name: "echo".to_string(),
                input: serde_json::json!({"text": "hi"}),
            },
        ];
        let event = ExchangeEvent::from_tool_event(
            4,
            ToolEvent::Round {
                content: &content,
                model: None,
            },
            Some(("sess-1", 3)),
        );
        assert_eq!(
            serde_json::to_value(&event).expect("serializes"),
            serde_json::json!({
                "event": "tool_round",
                "schema": SCHEMA,
                "ts_ms": 4,
                "content": [
                    {"type": "text", "text": "calling"},
                    {"type": "tool_use", "id": "toolu_1", "name": "echo", "input": {"text": "hi"}},
                ],
                "session_id": "sess-1",
                "turn_index": 3,
            })
        );
    }

    #[test]
    fn tool_call_event_serializes_its_field_names() {
        let input = serde_json::json!({"text": "hi"});
        let event = ExchangeEvent::from_tool_event(
            5,
            ToolEvent::Call {
                id: "toolu_1",
                name: "echo",
                input: &input,
            },
            None,
        );
        let value: Value = serde_json::to_value(&event).expect("serializes");
        assert_eq!(
            value,
            serde_json::json!({
                "event": "tool_call",
                "schema": SCHEMA,
                "ts_ms": 5,
                "tool_use_id": "toolu_1",
                "tool_name": "echo",
                "input": {"text": "hi"},
            })
        );
    }

    #[test]
    fn tool_result_event_serializes_completed_failed_and_denied_payloads() {
        let ok = ExchangeEvent::from_tool_event(
            6,
            ToolEvent::Result {
                id: "toolu_1",
                name: "echo",
                output: "echo: hi",
                status: ToolStatus::Completed,
            },
            Some(("sess-1", 2)),
        );
        assert_eq!(
            serde_json::to_value(&ok).expect("serializes"),
            serde_json::json!({
                "event": "tool_result",
                "schema": SCHEMA,
                "ts_ms": 6,
                "tool_use_id": "toolu_1",
                "tool_name": "echo",
                "status": "completed",
                "result": "echo: hi",
                "session_id": "sess-1",
                "turn_index": 2,
            })
        );

        let failed = ExchangeEvent::from_tool_event(
            7,
            ToolEvent::Result {
                id: "toolu_2",
                name: "missing",
                output: "unknown tool: missing",
                status: ToolStatus::Failed,
            },
            None,
        );
        assert_eq!(
            serde_json::to_value(&failed).expect("serializes"),
            serde_json::json!({
                "event": "tool_result",
                "schema": SCHEMA,
                "ts_ms": 7,
                "tool_use_id": "toolu_2",
                "tool_name": "missing",
                "status": "failed",
                "error": "unknown tool: missing",
            })
        );

        let denied = ExchangeEvent::from_tool_event(
            8,
            ToolEvent::Result {
                id: "toolu_3",
                name: "bash",
                output: "denied by pre-tool hook: role policy",
                status: ToolStatus::Denied,
            },
            None,
        );
        assert_eq!(
            serde_json::to_value(&denied).expect("serializes"),
            serde_json::json!({
                "event": "tool_result",
                "schema": SCHEMA,
                "ts_ms": 8,
                "tool_use_id": "toolu_3",
                "tool_name": "bash",
                "status": "denied",
                "error": "denied by pre-tool hook: role policy",
            })
        );
    }

    #[test]
    fn noop_sink_discards_events() {
        let mut sink = NoopSink;
        sink.record(&ExchangeEvent::request(1, &meta(), "hello"))
            .expect("noop never fails");
    }

    #[test]
    fn a_route_switch_event_names_only_the_models_the_reason_and_the_cooldown() {
        let event = ExchangeEvent::from_tool_event(
            7,
            ToolEvent::RouteSwitch {
                from_model: "primary-model",
                to_model: "fallback-model",
                reason: RouteSwitchReason::EmptyPool,
                cooldown_until_ms: Some(1_700_000_030_000),
            },
            Some(("sess-1", 3)),
        );
        let value: Value = serde_json::to_value(&event).expect("serializes");

        assert_eq!(
            value,
            serde_json::json!({
                "event": "route_switch",
                "schema": SCHEMA,
                "ts_ms": 7,
                "from_model": "primary-model",
                "to_model": "fallback-model",
                "reason": "empty_pool",
                "cooldown_until_ms": 1_700_000_030_000u64,
                "session_id": "sess-1",
                "turn_index": 3,
            })
        );
        // The record carries no credential, no provider status, and no body.
        let text = value.to_string();
        for forbidden in ["credential", "api_key", "status", "body", "error"] {
            assert!(
                !text.to_lowercase().contains(forbidden),
                "the route switch record must not carry {forbidden}: {text}"
            );
        }
    }

    #[test]
    fn a_route_switch_reason_serializes_in_snake_case() {
        for (reason, expected) in [
            (RouteSwitchReason::EmptyPool, "empty_pool"),
            (RouteSwitchReason::RateLimited, "rate_limited"),
            (RouteSwitchReason::CooldownActive, "cooldown_active"),
            (RouteSwitchReason::CooldownExpired, "cooldown_expired"),
            (RouteSwitchReason::ContextUnfit, "context_unfit"),
        ] {
            let event = ExchangeEvent::from_tool_event(
                1,
                ToolEvent::RouteSwitch {
                    from_model: "a",
                    to_model: "b",
                    reason,
                    cooldown_until_ms: None,
                },
                None,
            );
            let value: Value = serde_json::to_value(&event).expect("serializes");
            assert_eq!(value["reason"], expected);
            assert!(value.get("cooldown_until_ms").is_none());
        }
    }
}
