---
name: mobile-media-files
description: Find videos in the iOS photo library, copy a photo or file into leg's files, and export a copy to the iOS Files app through leg-bridge. Use when the user asks to work with their phone's videos or files.
compatibility: Requires the Leg Agent iOS app, which serves the bridge; elsewhere every request answers unavailable.
metadata:
  owner: leg-ios-bundled
---

# Mobile media and files

This Skill uses the iOS host's four media and file capabilities through
`leg-bridge`. Each call is one
JSON line on standard input and one JSON line on standard output:

```sh
printf '%s\n' '{"version":1,"request_id":"r-search-1","capability":"photos.search","input":{"filter":{"media_type":"video"},"sort":"duration_desc","limit":1}}' | leg-bridge
```

The answer is `{"version":1,"request_id":…,"status":…,"result":…,"error":…}`.
Act on `status`: `ok` carries `result`; `denied`, `cancelled`, `unavailable`,
and `error` carry `error.reason` and `result` is `null`. Report a failure to
the user by its reason; do not retry a `denied` or `cancelled` answer unless
the user asks.

## Rules

- When you talk to the user, call the workspace "leg's files" and the app
  "Leg Agent". `guest_workspace` is only a value in a request; do not repeat it.
- Use a fresh `request_id` for every call: 1–128 characters of `A–Z a–z 0–9 . _ -`,
  for example `r-$(date +%s)-$$`. A reused id is refused.
- Send only the fields listed below. Unknown fields, at any depth, are refused.
- Never pass a host path. Workspace copies live in
  `~/.local/share/leg/bridge/<copy_id>/<name>`; refer to them by `copy_id` and
  `relative_path` (`<copy_id>/<name>`).
- A `filename` is a plain file name: 1–128 bytes, no `/`, `\`, or `:`, no
  control character, no leading or trailing space or dot, not `.` or `..`.
  A name that breaks these rules is refused, not corrected.
- Files are at most 256 MiB; a larger file fails with `size_limit`.
- A call ends at its deadline (`timeout_ms`, 5000 ms by default). Every call
  asks for at most 30000 ms, except the three that open a picker —
  `files.import`, `files.export`, and `photos.export` to `files_picker` —
  which may ask for up to 300000 ms. The person may still be choosing a file
  or a folder when it ends.
- The `bash` call that carries such a request needs a `timeout` of 330
  seconds. The `bash` tool stops a command after 120 seconds by default, and
  a command that ends first ends the request without an answer. Every other
  call keeps the default timeout.

## photos.search (no approval)

Input: `{"filter":{"media_type":"video","created_after"?:RFC3339,"created_before"?:RFC3339},"sort":"duration_desc"|"created_desc","limit"?:1..100}`
(`limit` defaults to 20; `created_after` must not be later than `created_before`).

Result: `{"authorization":"full"|"limited","assets":[{"asset_id","media_type":"video","duration_ms","created_at","width","height"}],"truncated":bool}`.
`truncated` is true when more matches exist beyond `limit`. With `limited`
authorization the user shared only some videos; say so when it matters.
Times are local: `created_at` has the offset the phone's time zone has at that
date, for example `2026-01-15T13:00:00+13:00`, and `date` shows the time of the
phone. Write `created_after` and `created_before` with an offset too, and with
its colon: `date +%z` prints `+1300`, a request needs `+13:00`. That is the
offset of today; for a date on the other side of a clock change, take the offset
from the `created_at` of a video near that date.
For "my longest video", use `"sort":"duration_desc","limit":1`.

## Show a photo or video in chat

Use `photos.export` (after approval) or `files.import` with
`"destination":"guest_workspace"`. Print the final successful bridge response
on its own line. Chat shows the photo or video automatically. No further
commands are needed.

## photos.export (approval required)

Input: `{"asset_id":…,"destination":"guest_workspace"|"files_picker","filename"?:…}`.
Result: `{"authorization","copy_id","relative_path","name","media_type":"video","size_bytes","sha256"}`;
`relative_path` is `null` for `files_picker`. Set `"timeout_ms":300000` for
`files_picker`, which opens a picker, and `"timeout_ms":30000` for
`guest_workspace`, which does not.

## files.import (no approval)

Input: `{"destination":"guest_workspace"}`. The user picks a file in the iOS
picker. Set `"timeout_ms":300000`: the picker is open until the user is done
with it. Result: `{"copy_id","relative_path","name","content_type","size_bytes","sha256"}`.

## files.export (approval required)

Input: `{"copy_id":…,"relative_path":"<copy_id>/<name>","destination":"files_picker","filename"?:…}`.
The user picks a folder; an existing file there is never replaced
(`duplicate_destination`). Set `"timeout_ms":300000`: the picker is open until
the user is done with it. Result: `{"export_id","name","content_type","size_bytes","sha256"}`.

## Approval

`photos.export` and `files.export` first answer `approval_required` with
`result.review` and `result.approval_token`. Nothing was done yet.

1. Keep the answer out of the transcript; show only the review:

   ```sh
   answer=$(mktemp)
   printf '%s\n' "$request" | leg-bridge > "$answer"
   sed 's/"approval_token":"[^"]*"/"approval_token":"<hidden>"/' "$answer"
   ```

2. Show the user what the review says will happen and ask for explicit
   confirmation. Without a clear yes, stop.
3. On yes, send the **same capability and the same input** with a **fresh
   `request_id`** and the token in the top-level `approval_token` field, read
   from the saved answer without printing it:

   ```sh
   token=$(sed -n 's/.*"approval_token":"\([^"]*\)".*/\1/p' "$answer")
   # The deadline follows the destination: 300000 for files_picker, 30000 for
   # guest_workspace.
   timeout_ms=300000
   printf '{"version":1,"request_id":"%s","capability":"photos.export","input":%s,"approval_token":"%s","timeout_ms":%s}\n' \
     "r-$(date +%s)-$$" "$input" "$token" "$timeout_ms" | leg-bridge
   rm -f "$answer"
   ```

Never print, log, or repeat an approval token. A token is good for one call
within ten minutes; an expired, used, or mismatched token is refused, so start
again from step 1.
