---
name: shortcuts
description: Run an existing user-registered iOS Shortcut through Leg's confirmed mobile bridge.
---

# Registered iOS Shortcuts

Use this Skill only when the user asks to run an existing iOS Shortcut. When you
talk to the user, call the workspace "leg's files".

1. Ask for the exact registered Shortcut name when the user has not supplied
   one. Ask for the missing text or JSON object when the
   registered Shortcut's input kind requires it. Do not invent a name.
2. Call the existing `bash` tool with one `leg-bridge` request whose
   capability is exactly `shortcuts.invoke` and whose input contains only the
   exact `name` and the `input` object. Never send a shell command,
   URL, host path, Shortcut source, or automation definition as input.
   Set `"timeout_ms":300000` on the request and a `timeout` of 330 seconds on
   the `bash` call: Leg Agent asks the user for the permission itself, and the
   user may take a moment. Once the user allowed it, the run has about 25
   seconds.
3. A Shortcut whose input kind is **File** takes a copy of a file in the
   workspace, never a path. Send the `copy_id` and the `relative_path` of a
   copy the workspace already holds, as
   `{"copy_id":"…","relative_path":"<copy_id>/<name>"}`. Get that copy with
   `files.import` or `photos.export`, which the `mobile-media-files` Skill
   covers; the user picks the file. A file over 256 MiB fails with
   `size_limit`, and a copy that is not in the workspace fails with
   `invalid_selection`.
4. The file passes through the clipboard: Leg Agent puts it there for the
   Shortcut and removes it when the run ends, and the clipboard of the user
   is overwritten while it is there. The question of Leg Agent says so too.
   The Shortcut receives the content of the file, not its name: iOS names the
   item of the pasteboard itself, so an action that asks for the name of a
   file answers `Clipboard <date>`.
5. Send one request per run and do not ask the user for a confirmation in the
   chat: Leg Agent shows the name and the input and asks. `denied` with reason
   `user_refused` means that the user did not allow it and no Shortcut ran; do
   not send it again unless the user asks. Report the final `ok`, `denied`,
   `cancelled`, `unavailable`, or `error` status plainly and do not claim
   success without an `ok` result.
6. If the bridge returns `denied` with reason
   `shortcut_not_registered`, tell the user to open Leg's Shortcuts settings,
   enter the exact existing Shortcut name, choose text, JSON, or file as its accepted input kind,
   save it, and retry. Do not fall back to a similarly named Shortcut.
7. If the bridge returns `error` with reason `pasteboard_failed`, the
   clipboard did not take the file and no Shortcut ran. Say that the run did
   not happen; do not retry it on your own.
8. Never claim that Leg can create, edit, enable, schedule, or silently run
   arbitrary time-, location-, or automation-triggered Shortcuts. Every real
   run is confirmed by the host and the host may need to foreground Apple's
   Shortcuts app.
