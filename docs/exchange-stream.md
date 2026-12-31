# `leg.exchange.stream/v1`

`leg exchange --stream-json` opts into an NDJSON stream on stdout. It accepts
the same plain-text or `baton.message/v1` input as `leg exchange`; `--in`,
`--session`, and `--new-session` keep their existing meanings. The
`--new-session-id <id>` option creates a session using a caller-reserved native
`sess-...` ID and refuses to overwrite an existing trail. The stream is
the complete stdout protocol for that invocation, so `--out` cannot be used.
`--session-id-out` remains valid with any session selection and still writes
the id plus a newline after the turn.

Without `--stream-json`, `leg exchange` keeps its existing one-response stdout
contract. Streaming uses the same provider, tool loop, session history, and
correlated response envelope.

## Records

Each line is one JSON object. Every record contains:

- `schema`: `leg.exchange.stream/v1`
- `event`: one of the events below
- `seq`: a zero-based, strictly increasing sequence number, scoped to one
  invocation

The event-specific fields are:

| Event | Fields |
| --- | --- |
| `turn_start` | `request`: full correlated `baton.message/v1` request envelope; `provider`; resolved `model`; optional `session_id` and `turn_index` |
| `text_delta` | `round_index`, `block_index`, and the UTF-8 `text` fragment |
| `thinking_delta` | `round_index`, `block_index`, and the UTF-8 visible reasoning `text` fragment |
| `thinking` | `round_index` and `block_index` for one reasoning block whose text is redacted or encrypted; this record has no `text` field |
| `tool_round` | `round_index` and the ordered `content` blocks from the provider's tool-use reply; optional `model` naming the model that served the round |
| `tool_call` | `round_index`, `tool_use_id`, `tool_name`, and JSON `input` |
| `tool_result` | `round_index`, `tool_use_id`, `tool_name`, `status`, and `output` |
| `route_switch` | `from_model`, `to_model`, `reason`, and `cooldown_until_ms` |
| `turn_end` | Full correlated `response` envelope, explicit boolean `capped`, and optional `session_id`, `turn_index`, `last_call_tokens` and `context_window_tokens` |

`provider` is `anthropic`, `openai-chat-completions`, or `openai-responses`.
Session coordinates are omitted on cold exchanges. A new session's id appears
in `turn_start`, even when the first provider turn fails.

Multimodal requests put an optional ordered `content` array on the correlated
request envelope. Companion image blocks carry only a managed `attachment`
identity (`id`, `media_type`, `byte_len`, and `sha256`); the native resolver
opens the session staging store immediately before the provider call. Resolved
base64 bytes are retained only in the private session trail needed for
resume/replay; stream records, catalog metadata, UI events, and diagnostics
redact them. Terminal cleanup removes the staged ref. The catalog retains
opaque refs only in its private retry state; catalog, export, and UI event
projections omit attachment ids and digests, and can re-stage their validated
bytes for an explicit retry after cleanup. Legacy text-only envelopes omit `content`
and retain their existing behavior. Supported image formats are JPEG, PNG, GIF,
and WebP. Every base64 image is limited to 10,000,000 encoded bytes, and the
combined image data in one request is limited to 32,000,000 encoded bytes.
The untrusted envelope boundary validates base64, MIME type, and image
signature before provider invocation; invalid content is rejected without a
provider call. A provider/model capability rejection is reported with the
stable `image_input_unsupported` error kind and is non-retryable; remove the
image or select an image-capable provider/model before sending again.

A session request may also carry an optional `workspace_context` object,
`{"directories":["<primary>","<additional>",...]}`, with the primary working
directory first. Leg appends it to that turn's system prompt as one non-user
block, `Workspace context (non-user):` followed by the compact JSON, for the
initial provider call and every tool continuation. `body`, user content, and
the session trail are unchanged, and tools still resolve relative paths against
the process working directory. Requests without additional directories omit the
field.

`round_index` counts provider calls in this user turn, starting at zero. A
`tool_round` identifies the provider call that requested the tools; its
`tool_call` and `tool_result` records use that same index. `block_index` is the
zero-based content-block index assigned by the provider stream assembler.
Multiple text blocks keep their separate indices. Text is emitted from stream
deltas only, never again from the final response. Visible reasoning is emitted
as `thinking_delta` in provider order before later content-block records. A
textless redacted or encrypted reasoning block emits exactly one `thinking`
marker. A buffered transport can therefore produce a start and terminal record
without any `text_delta` or `thinking_delta`.

Tool records preserve provider block order and call ids. `tool_round.content`
contains the complete ordered block list, including text and tool calls.
`tool_call` is written before dispatch. Its matching `tool_result` follows
dispatch and reports `completed`, `failed`, or `denied`, including an
interrupted active tool as `failed`.

## Fallback routes

With `LEG_FALLBACK_ROUTES` configured, one turn may be served by a route other
than the configured primary model. `turn_start.model` stays the configured
primary: it announces the run's model, not the one that happened to answer.
The model that served the turn appears in the nested
`turn_end.response.exchange.exchange.request.model` record, and a round served by
another route names it in the `tool_round` record's `model` field. Without
fallback routes no `model` field is emitted and the records keep their
existing shape.

A switch is emitted as one `route_switch` record, after the call that failed
and before the records of the call the new route serves. `reason` is
`empty_pool`, `rate_limited`, `cooldown_active`, `cooldown_expired`, or
`context_unfit` (the skipped route's own window cannot carry the request), and
`cooldown_until_ms` is the epoch millisecond at which the previous route
becomes eligible again (`null` when it is eligible immediately). A
`route_switch` record never carries a credential, a provider status, a
response body, or an error message.

A switch happens before any reply content is delivered: once a `text_delta`
or a `tool_round` is emitted, the turn stays on its route. A `429` that
survives its retries and an exhausted gateway pool (`503` with
`{"error":"all backends rate-limited"}`) move to the next route; a short
throttle on the same backend member (`503` with
`{"error":"backend throttled; same member"}`) does not.

## Ordering and completion

`turn_start` is flushed before the first provider call. Text and tool records
are flushed as they are observed. Normally completed exchanges emit exactly
one `turn_start` and one `turn_end`; provider failures and capped turns also
emit `turn_end`. The terminal response follows session outcome recording. If a
required session-trail write fails, the terminal response reports an error
instead of advertising the provider reply as committed.

`turn_end` may include two unsigned integers for estimating context left.
`last_call_tokens` counts input plus output tokens for the final provider
call, including a final tool request at the round limit. `context_window_tokens`
is the window of the route that served that call. The pair is omitted when
either usage count or the window is unavailable. Consumers can ignore a
missing or invalid pair. Usage in the response envelope still sums all calls
in the turn.

`turn_end.response` is authoritative. Deltas are provisional, including text
and reasoning emitted before a provider stream later fails. Consumers must
treat EOF without `turn_end` as an incomplete exchange, never as success. A
successful terminal record is the final record; no records follow it.

`capped` is true only when `LEG_MAX_TOOL_ROUNDS` ends the turn while the
provider still requests tools. In that case the final response envelope
contains the capped reply and does not claim the unanswered tool calls ran.

Failures before `turn_start` keep the existing stderr/nonzero behavior and
write no stream records. A provider failure after start ends with a correlated
error envelope. On Unix, signal handling and process-tree cleanup keep their
existing behavior; when stdout remains writable, leg makes a best-effort
attempt to emit an `interrupted` terminal envelope. A broken pipe stops further
tool dispatch and exits nonzero. Signal or pipe truncation may leave EOF
without a terminal record.

Unknown optional fields and event names may be ignored by consumers of this
version. Every record shown here is parsable NDJSON:

```jsonl
{"schema":"leg.exchange.stream/v1","event":"turn_start","seq":0,"provider":"anthropic","model":"claude-test","request":{"schema":"baton.message/v1","message_id":"m-1","conversation_id":"c-1","from":"external","to":"leg","in_reply_to":null,"kind":"request","body":"Inspect notes.txt","ts_ms":1,"exchange":null}}
{"schema":"leg.exchange.stream/v1","event":"text_delta","seq":1,"round_index":0,"block_index":0,"text":"I will inspect it. "}
{"schema":"leg.exchange.stream/v1","event":"tool_round","seq":2,"round_index":0,"content":[{"type":"text","text":"I will inspect it. "},{"type":"tool_use","id":"toolu_1","name":"read","input":{"path":"notes.txt"}}]}
{"schema":"leg.exchange.stream/v1","event":"tool_call","seq":3,"round_index":0,"tool_use_id":"toolu_1","tool_name":"read","input":{"path":"notes.txt"}}
{"schema":"leg.exchange.stream/v1","event":"tool_result","seq":4,"round_index":0,"tool_use_id":"toolu_1","tool_name":"read","status":"completed","output":"notes loaded"}
{"schema":"leg.exchange.stream/v1","event":"text_delta","seq":5,"round_index":1,"block_index":0,"text":"The note says hello."}
{"schema":"leg.exchange.stream/v1","event":"turn_end","seq":6,"capped":false,"response":{"schema":"baton.message/v1","message_id":"c-1-r-2-0","conversation_id":"c-1","from":"leg","to":"external","in_reply_to":"m-1","kind":"response","body":"The note says hello.","ts_ms":2,"exchange":{"schema":"baton.exchange/v1","exchange":{"request":{"ts_ms":1,"model":"claude-test","base_url":"https://api.anthropic.com","prompt":"Inspect notes.txt"},"outcome":{"event":"response_ok","ts_ms":2,"duration_ms":1,"reply":"The note says hello.","input_tokens":1,"output_tokens":1,"stop_reason":"end_turn","attempts":2}}}}}
```
