//! Context-window projection helpers shared by the tool loop and resume path.

use crate::model::{ContentBlock, Message, Role};
use crate::tools::read::byte_limit_note;

/// Marker appended after a projected tool result exceeds its source cap.
pub const TOOL_RESULT_TRUNCATION_MARKER: &str = "\n[tool result truncated by leg]";

/// Maximum source characters of a tool result sent to a provider or summarizer.
pub const TOOL_RESULT_SOURCE_LIMIT: usize = 2_000;

/// Fixed ASCII characters charged for every image during context budgeting.
///
/// Twelve thousand characters is roughly 4,000 tokens at the `bytes / 3`
/// conversion, deliberately above the provider's worst-case vision cost for a
/// full-size image.
pub(crate) const IMAGE_BUDGET_ALLOWANCE_CHARS: usize = 12_000;

/// Conservative baseline from serialized request bytes to tokens.
pub(crate) fn baseline_tokens(serialized_bytes: usize) -> u64 {
    (serialized_bytes as u64).saturating_add(2) / 3
}

/// Applies a monotonic calibration factor to a baseline request estimate.
pub(crate) fn calibrated_tokens(baseline: u64, factor: f64) -> u64 {
    ((baseline as f64) * factor.max(1.0)).ceil() as u64
}

/// Clones the message projection, capping tool-result source text while
/// leaving the full messages available for append-only trail persistence.
pub(crate) fn project_tool_results(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .map(|message| {
            Message::with_model(
                message.role,
                project_blocks(&message.content),
                message.model.clone(),
            )
        })
        .collect()
}

fn project_blocks(blocks: &[ContentBlock]) -> Vec<ContentBlock> {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => ContentBlock::ToolResult {
                tool_use_id: tool_use_id.clone(),
                content: truncate_tool_result(content),
                is_error: *is_error,
            },
            other => other.clone(),
        })
        .collect()
}

/// Projects messages for context-budget estimation.
///
/// Tool results are capped exactly as in [`project_tool_results`], and every
/// image is replaced by a fixed-size text placeholder. Provider vision billing
/// scales with decoded pixels rather than base64 length, so the budget
/// estimate must not grow with the encoded payload. The provider-facing
/// projection keeps the original image blocks.
pub(crate) fn project_budget_messages(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .map(|message| {
            Message::with_model(
                message.role,
                project_budget_blocks(&message.content),
                message.model.clone(),
            )
        })
        .collect()
}

fn project_budget_blocks(blocks: &[ContentBlock]) -> Vec<ContentBlock> {
    project_blocks(blocks)
        .into_iter()
        .map(|block| match block {
            ContentBlock::Image { .. } => ContentBlock::text(image_budget_placeholder()),
            other => other,
        })
        .collect()
}

/// The fixed-size text charged for one image during context budgeting.
fn image_budget_placeholder() -> String {
    const FILLER: &str = "[image]";
    let mut text = String::with_capacity(IMAGE_BUDGET_ALLOWANCE_CHARS);
    while text.len() < IMAGE_BUDGET_ALLOWANCE_CHARS {
        text.push_str(FILLER);
    }
    text.truncate(IMAGE_BUDGET_ALLOWANCE_CHARS);
    text
}

/// Truncates by Unicode scalar values, then appends leg's exact marker.
///
/// A `read` result whose tail carries a continuation footer keeps that footer
/// after the marker, so the model still learns where to resume.
pub(crate) fn truncate_tool_result(content: &str) -> String {
    if content.chars().count() <= TOOL_RESULT_SOURCE_LIMIT {
        return content.to_string();
    }
    if let Some((body, footer)) = split_read_footer(content)
        && let Some(projected) = project_read_footer(body, &footer)
    {
        return projected;
    }
    let mut chars = content.chars();
    let prefix = chars
        .by_ref()
        .take(TOOL_RESULT_SOURCE_LIMIT)
        .collect::<String>();
    format!("{prefix}{TOOL_RESULT_TRUNCATION_MARKER}")
}

/// A `read` continuation footer recognised at the tail of a tool result.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReadFooter {
    /// `[Showing lines {first}-{last} of {total}{note}. Use offset={next} to continue.]`
    ShowingLines {
        first: usize,
        last: usize,
        total: usize,
        note: String,
    },
    /// `[{remaining} more lines in file. Use offset={next} to continue.]`, kept verbatim.
    MoreLines { text: String },
}

/// Splits a `read` result into its body and its trailing continuation footer.
///
/// Only the two shapes `read` emits are recognised; anything else falls back
/// to the plain prefix-plus-marker truncation.
fn split_read_footer(content: &str) -> Option<(&str, ReadFooter)> {
    let at = content.rfind("\n\n[")?;
    let tail = &content[at + 2..];
    let inner = tail.strip_prefix('[')?.strip_suffix(']')?;
    let footer = parse_read_footer(inner)?;
    Some((&content[..at], footer))
}

/// Parses the inner text of a `read` continuation footer.
fn parse_read_footer(inner: &str) -> Option<ReadFooter> {
    if let Some(rest) = inner.strip_prefix("Showing lines ") {
        let (head, next) = split_continue_suffix(rest)?;
        let (range, tail) = head.split_once(" of ")?;
        let (first, last) = range.split_once('-')?;
        let first = parse_canonical_usize(first)?;
        let last = parse_canonical_usize(last)?;
        let (total, note) = split_leading_usize(tail)?;
        let next = parse_canonical_usize(next)?;
        return canonical_showing_lines(first, last, total, note, next);
    }
    if let Some((head, tail)) = inner.split_once(" more lines in file. Use offset=") {
        let remaining = parse_canonical_usize(head)?;
        let next = tail.strip_suffix(" to continue.")?;
        let next = parse_canonical_usize(next)?;
        if remaining == 0 || next == 0 {
            return None;
        }
        return Some(ReadFooter::MoreLines {
            text: format!("[{inner}]"),
        });
    }
    None
}

/// Accepts a `Showing lines` footer only in the exact shape `read` emits.
///
/// The line numbers must be canonical (`read` counts from 1 and points the
/// next offset right after the last shown line) and the note must be the
/// byte-limit note or nothing at all. Anything else is unrelated output
/// that must keep the plain prefix-plus-marker truncation.
fn canonical_showing_lines(
    first: usize,
    last: usize,
    total: usize,
    note: &str,
    next: usize,
) -> Option<ReadFooter> {
    if first == 0 || last < first || total < last {
        return None;
    }
    if next != last.checked_add(1)? {
        return None;
    }
    if !note.is_empty() && note != byte_limit_note() {
        return None;
    }
    Some(ReadFooter::ShowingLines {
        first,
        last,
        total,
        note: note.to_string(),
    })
}

/// Splits `{head}. Use offset={next} to continue.` into its two parts.
fn split_continue_suffix(text: &str) -> Option<(&str, &str)> {
    let (head, tail) = text.split_once(". Use offset=")?;
    let next = tail.strip_suffix(" to continue.")?;
    Some((head, next))
}

/// Splits a leading decimal number from the text that follows it.
fn split_leading_usize(text: &str) -> Option<(usize, &str)> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    Some((parse_canonical_usize(&text[..end])?, &text[end..]))
}

/// Parses a decimal number in its canonical spelling.
///
/// `read` renders line numbers with `Display`, so a leading zero never
/// appears; a non-canonical spelling means the text is not a `read` footer.
fn parse_canonical_usize(text: &str) -> Option<usize> {
    let value: usize = text.parse().ok()?;
    (value.to_string() == text).then_some(value)
}

/// Rebuilds a projected result that keeps a `read` continuation footer.
///
/// The kept body, the marker and the footer together stay within the source
/// cap: the body is trimmed to complete lines and the footer is rebuilt from
/// the last kept line.
fn project_read_footer(body: &str, footer: &ReadFooter) -> Option<String> {
    match footer {
        ReadFooter::ShowingLines {
            first,
            last,
            total,
            note,
        } => {
            let lines: Vec<&str> = body.split('\n').collect();
            let lengths = cumulative_lengths(&lines);
            let max_lines = lines
                .len()
                .min(last.saturating_sub(*first).saturating_add(1));
            for kept in (1..=max_lines).rev() {
                let last_display = first.saturating_add(kept - 1);
                let text = showing_lines_footer(*first, last_display, *total, note);
                if lengths[kept - 1] + 1 + text.chars().count() <= TOOL_RESULT_SOURCE_LIMIT {
                    let kept_body = lines[..kept].join("\n");
                    return Some(format!(
                        "{kept_body}{TOOL_RESULT_TRUNCATION_MARKER}\n{text}"
                    ));
                }
            }
            // The first line alone fills the body budget, so no line is kept.
            // The footer names the first line instead of an inverted range.
            let text = format!("[Line {first} was truncated. Use offset={first} to continue.]");
            Some(format!("{TOOL_RESULT_TRUNCATION_MARKER}\n{text}"))
        }
        ReadFooter::MoreLines { text } => {
            let budget = TOOL_RESULT_SOURCE_LIMIT.checked_sub(1 + text.chars().count())?;
            let lines: Vec<&str> = body.split('\n').collect();
            let lengths = cumulative_lengths(&lines);
            let mut kept = 0;
            for (index, length) in lengths.iter().enumerate() {
                if *length > budget {
                    break;
                }
                kept = index + 1;
            }
            let kept_body = lines[..kept].join("\n");
            Some(format!(
                "{kept_body}{TOOL_RESULT_TRUNCATION_MARKER}\n{text}"
            ))
        }
    }
}

/// Renders the `Showing lines` footer in the shape `read` emits.
fn showing_lines_footer(first: usize, last: usize, total: usize, note: &str) -> String {
    format!(
        "[Showing lines {first}-{last} of {total}{note}. Use offset={} to continue.]",
        last.saturating_add(1)
    )
}

/// Scalar length of the first `k` lines of `lines`, counting joining newlines.
fn cumulative_lengths(lines: &[&str]) -> Vec<usize> {
    let mut lengths = Vec::with_capacity(lines.len());
    let mut running = 0;
    for (index, line) in lines.iter().enumerate() {
        running += line.chars().count();
        if index > 0 {
            running += 1;
        }
        lengths.push(running);
    }
    lengths
}

/// True for the user-side tool-result half of a provider tool exchange.
pub(crate) fn is_tool_result_message(message: &Message) -> bool {
    message.role == Role::User
        && !message.content.is_empty()
        && message
            .content
            .iter()
            .all(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

/// Starts of complete historical user-turn groups before `active_start`.
pub(crate) fn historical_group_starts(messages: &[Message], active_start: usize) -> Vec<usize> {
    messages[..active_start.min(messages.len())]
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            (message.role == Role::User && !is_tool_result_message(message)).then_some(index)
        })
        .collect()
}

/// Finds the first message after `groups_to_drop` complete user-turn groups.
pub(crate) fn cut_after_groups(
    messages: &[Message],
    active_start: usize,
    groups_to_drop: usize,
) -> Option<usize> {
    let starts = historical_group_starts(messages, active_start);
    if groups_to_drop == 0 {
        Some(0)
    } else if groups_to_drop < starts.len() {
        Some(starts[groups_to_drop])
    } else if groups_to_drop == starts.len() {
        Some(active_start.min(messages.len()))
    } else {
        None
    }
}

/// Number of complete user turns in the suffix preceding the active turn.
pub(crate) fn retained_group_count(messages: &[Message], active_start: usize, cut: usize) -> usize {
    historical_group_starts(messages, active_start)
        .into_iter()
        .filter(|start| *start >= cut)
        .count()
}

/// Starts of assistant tool-call rounds strictly inside the active span.
///
/// Cutting at one of these indexes keeps only complete tool-call/result
/// rounds in the suffix, so a split compaction never isolates a tool result
/// from its call. The active user message itself stays the anchor.
pub(crate) fn active_span_split_boundaries(
    messages: &[Message],
    active_start: usize,
) -> Vec<usize> {
    (active_start.saturating_add(1)..messages.len())
        .filter(|&index| {
            messages[index].role == Role::Assistant
                && messages[index]
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
        })
        .collect()
}

/// Adds a prior compaction summary as a system-context prefix.
pub(crate) fn system_prompt_with_summary(
    system_prompt: Option<&str>,
    summary: Option<&str>,
) -> Option<String> {
    match summary {
        Some(summary) if !summary.is_empty() => Some(match system_prompt {
            Some(system_prompt) if !system_prompt.is_empty() => {
                format!("Earlier conversation summary:\n{summary}\n\n{system_prompt}")
            }
            _ => format!("Earlier conversation summary:\n{summary}"),
        }),
        _ => system_prompt.map(str::to_string),
    }
}

/// Renders dropped history for a bounded internal summary request. Provider
/// reasoning and signatures are excluded; tool results use the same 2,000
/// character projection sent on ordinary provider requests.
pub(crate) fn summary_source(prior_summary: Option<&str>, messages: &[Message]) -> String {
    let mut output = String::new();
    if let Some(summary) = prior_summary.filter(|value| !value.is_empty()) {
        output.push_str("Previous summary:\n");
        output.push_str(summary);
        output.push_str("\n\nNewly dropped conversation:\n");
    }
    for message in messages {
        output.push_str(match message.role {
            Role::User => "User: ",
            Role::Assistant => "Assistant: ",
        });
        let mut first = true;
        for block in &message.content {
            let text = match block {
                ContentBlock::Text { text } => Some(text.clone()),
                ContentBlock::ToolUse { name, input, .. } => {
                    Some(format!("[tool call {name}: {input}]"))
                }
                ContentBlock::ToolResult { content, .. } => {
                    Some(format!("[tool result: {}]", truncate_tool_result(content)))
                }
                ContentBlock::Image { .. } => Some("[image content omitted]".to_string()),
                ContentBlock::Thinking { .. } => None,
            };
            if let Some(text) = text {
                if !first {
                    output.push(' ');
                }
                output.push_str(&text);
                first = false;
            }
        }
        output.push('\n');
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ImageSource;

    /// A user turn carrying one base64 image of the given encoded size.
    fn image_message(data_len: usize) -> Message {
        Message::new(
            Role::User,
            vec![ContentBlock::Image {
                source: ImageSource::Base64 {
                    media_type: "image/png".to_string(),
                    data: "A".repeat(data_len),
                },
            }],
        )
    }

    #[test]
    fn budget_projection_charges_every_image_the_same_allowance() {
        let small = project_budget_messages(&[image_message(100)]);
        let large = project_budget_messages(&[image_message(700_000)]);
        assert_eq!(
            small, large,
            "the budget projection ignores the base64 payload length"
        );

        let ContentBlock::Text { text } = &small[0].content[0] else {
            panic!("the budget projection replaces the image with text");
        };
        assert_eq!(text.chars().count(), IMAGE_BUDGET_ALLOWANCE_CHARS);
        assert!(text.is_ascii());
        assert!(
            baseline_tokens(text.len()) >= 4_000,
            "the allowance is a real budget, not a near-zero placeholder"
        );
    }

    #[test]
    fn provider_projection_keeps_the_original_image_block() {
        let projected = project_tool_results(&[image_message(100)]);
        assert!(
            matches!(projected[0].content[0], ContentBlock::Image { .. }),
            "the provider-facing projection carries the original image"
        );
    }

    #[test]
    fn tool_result_projection_caps_source_and_adds_exact_marker() {
        let source = format!("{}x", "a".repeat(TOOL_RESULT_SOURCE_LIMIT));
        let projected = truncate_tool_result(&source);
        assert_eq!(
            projected,
            format!("{}{TOOL_RESULT_TRUNCATION_MARKER}", "a".repeat(2_000))
        );
        assert_eq!(truncate_tool_result("short"), "short");
    }

    #[test]
    fn group_boundaries_keep_tool_result_chains_together() {
        let messages = vec![
            Message::user("old"),
            Message::assistant("reply"),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: "t".into(),
                    name: "read".into(),
                    input: serde_json::json!({}),
                }],
            ),
            Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: "t".into(),
                    content: "ok".into(),
                    is_error: None,
                }],
            ),
            Message::assistant("done"),
            Message::user("active"),
        ];
        assert_eq!(historical_group_starts(&messages, 5), [0]);
        assert_eq!(cut_after_groups(&messages, 5, 1), Some(5));
    }

    #[test]
    fn split_boundaries_are_assistant_tool_call_rounds_inside_the_span() {
        let messages = vec![
            Message::user("old"),
            Message::assistant("historical reply"),
            Message::user("active"),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: "t1".into(),
                    name: "read".into(),
                    input: serde_json::json!({}),
                }],
            ),
            Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: "t1".into(),
                    content: "ok".into(),
                    is_error: None,
                }],
            ),
            Message::assistant("plain assistant text"),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: "t2".into(),
                    name: "read".into(),
                    input: serde_json::json!({}),
                }],
            ),
        ];
        assert_eq!(active_span_split_boundaries(&messages, 2), [3, 6]);
        assert!(active_span_split_boundaries(&messages, 7).is_empty());
        assert!(active_span_split_boundaries(&messages, 6).is_empty());
    }

    /// Splits a projected result into its kept body and its trailing footer.
    fn split_projected(projected: &str) -> (&str, &str) {
        let (body, tail) = projected
            .split_once(TOOL_RESULT_TRUNCATION_MARKER)
            .expect("a truncated result carries the marker");
        (body, tail.trim_start_matches('\n'))
    }

    /// The displayed line range of a `Showing lines` footer, if it has one.
    fn displayed_range(text: &str) -> Option<(usize, usize)> {
        let at = text.find("Showing lines ")?;
        let rest = &text[at + "Showing lines ".len()..];
        let (range, _) = rest.split_once(" of ")?;
        let (first, last) = range.split_once('-')?;
        Some((first.parse().ok()?, last.parse().ok()?))
    }

    /// A `read` body of `count` lines, each `width` scalars wide.
    fn read_body(count: usize, width: usize) -> String {
        let line = "x".repeat(width);
        (0..count)
            .map(|_| line.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn read_showing_lines_footer_survives_truncation_with_the_exact_next_offset() {
        let content = format!(
            "{}\n\n[Showing lines 1-30 of 30. Use offset=31 to continue.]",
            read_body(30, 100)
        );
        let projected = truncate_tool_result(&content);
        let (kept, footer) = split_projected(&projected);
        let kept_lines = kept.lines().count();
        assert!(
            kept_lines > 0 && kept_lines < 30,
            "the body was cut: {kept_lines}"
        );
        assert!(kept.lines().all(|line| line == "x".repeat(100)));
        assert_eq!(
            footer,
            format!(
                "[Showing lines 1-{kept_lines} of 30. Use offset={} to continue.]",
                kept_lines + 1
            )
        );
        assert!(
            !footer.contains("offset=31"),
            "the stale offset is dropped: {footer}"
        );
        assert!(
            kept.chars().count() + footer.chars().count() < TOOL_RESULT_SOURCE_LIMIT,
            "the kept body and the footer share the source cap"
        );
    }

    #[test]
    fn read_showing_lines_footer_keeps_the_byte_limit_note() {
        let content = format!(
            "{}\n\n[Showing lines 1-30 of 1000 (50.0KB limit). Use offset=31 to continue.]",
            read_body(30, 100)
        );
        let projected = truncate_tool_result(&content);
        let (_, footer) = split_projected(&projected);
        assert!(footer.contains(" (50.0KB limit)"), "{footer}");
        assert!(footer.contains("Use offset="), "{footer}");
    }

    #[test]
    fn read_first_line_too_long_yields_no_inverted_range() {
        let content = format!(
            "{}\nsecond\n\n[Showing lines 1-3 of 3. Use offset=4 to continue.]",
            "y".repeat(2_500)
        );
        let projected = truncate_tool_result(&content);
        assert!(projected.contains(TOOL_RESULT_TRUNCATION_MARKER));
        let (_, footer) = split_projected(&projected);
        match displayed_range(&projected) {
            None => assert!(footer.contains("Use offset=1 to continue."), "{footer}"),
            Some((first, last)) => assert!(first <= last, "inverted range: {first}-{last}"),
        }
    }

    #[test]
    fn read_more_lines_footer_survives_truncation_verbatim() {
        let footer = "[3 more lines in file. Use offset=31 to continue.]";
        let content = format!("{}\n\n{footer}", read_body(30, 100));
        let projected = truncate_tool_result(&content);
        let (kept, kept_footer) = split_projected(&projected);
        assert_eq!(kept_footer, footer, "the original footer is kept verbatim");
        assert!(
            !kept_footer.contains("Showing lines"),
            "no line number is fabricated"
        );
        assert!(kept.lines().all(|line| line == "x".repeat(100)));
    }

    #[test]
    fn non_read_results_keep_the_exact_prefix_and_marker() {
        let source = "é".repeat(2_500);
        let projected = truncate_tool_result(&source);
        assert_eq!(
            projected,
            format!("{}{TOOL_RESULT_TRUNCATION_MARKER}", "é".repeat(2_000))
        );
        let near_miss = format!(
            "{}\n\n[Showing lines 1-30 of 30. Use offset=31 to continue",
            read_body(30, 100)
        );
        assert_eq!(
            truncate_tool_result(&near_miss),
            format!(
                "{}{TOOL_RESULT_TRUNCATION_MARKER}",
                near_miss.chars().take(2_000).collect::<String>()
            )
        );
    }

    #[test]
    fn a_malformed_note_is_not_read_as_a_continuation_footer() {
        let content = format!(
            "{}\n\n[Showing lines 1-2 of 2 unrelated text. Use offset=3 to continue.]",
            read_body(30, 100)
        );
        assert_eq!(
            truncate_tool_result(&content),
            format!(
                "{}{TOOL_RESULT_TRUNCATION_MARKER}",
                content.chars().take(2_000).collect::<String>()
            )
        );
    }

    #[test]
    fn overflowing_line_numbers_are_rejected_without_panicking() {
        let content = format!(
            "{}\n\n[Showing lines 1-18446744073709551615 of 18446744073709551615. Use \
             offset=18446744073709551615 to continue.]",
            read_body(30, 100)
        );
        assert_eq!(
            truncate_tool_result(&content),
            format!(
                "{}{TOOL_RESULT_TRUNCATION_MARKER}",
                content.chars().take(2_000).collect::<String>()
            )
        );
    }

    #[test]
    fn non_canonical_line_numbers_are_not_read_as_continuation_footers() {
        for footer in [
            "[Showing lines 01-02 of 02. Use offset=03 to continue.]",
            "[01 more lines in file. Use offset=03 to continue.]",
        ] {
            let content = format!("{}\n\n{footer}", read_body(30, 100));
            assert_eq!(
                truncate_tool_result(&content),
                format!(
                    "{}{TOOL_RESULT_TRUNCATION_MARKER}",
                    content.chars().take(2_000).collect::<String>()
                ),
                "{footer}"
            );
        }
    }

    #[test]
    fn results_within_the_cap_are_unchanged() {
        let content = "line one\nline two\n\n[Showing lines 1-2 of 2. Use offset=3 to continue.]";
        assert_eq!(truncate_tool_result(content), content);
    }

    #[test]
    fn projected_tool_results_keep_the_read_footer() {
        let content = format!(
            "{}\n\n[Showing lines 1-30 of 30. Use offset=31 to continue.]",
            read_body(30, 100)
        );
        let messages = vec![Message::new(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "t".into(),
                content: content.clone(),
                is_error: None,
            }],
        )];
        let projected = project_tool_results(&messages);
        let ContentBlock::ToolResult { content, .. } = &projected[0].content[0] else {
            panic!("the tool result is projected");
        };
        assert!(content.contains(TOOL_RESULT_TRUNCATION_MARKER));
        assert!(content.contains("Use offset="), "{content}");
        assert!(content.contains("to continue."), "{content}");
    }

    #[test]
    fn summary_source_omits_thinking_and_caps_tool_results() {
        let messages = vec![Message::new(
            Role::Assistant,
            vec![
                ContentBlock::Thinking {
                    thinking: "secret reasoning".into(),
                    signature: "signature".into(),
                },
                ContentBlock::ToolResult {
                    tool_use_id: "t".into(),
                    content: "x".repeat(2_001),
                    is_error: None,
                },
            ],
        )];
        let source = summary_source(None, &messages);
        assert!(!source.contains("secret reasoning"));
        assert!(!source.contains("signature"));
        assert!(source.contains(TOOL_RESULT_TRUNCATION_MARKER));
    }
}
