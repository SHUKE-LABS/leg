# Physical device validation

The record of one run of the native iOS host on a physical iPhone: the device,
the build, the commands, and every item of the checklist with the evidence of
the run. The file names no credential, no device identifier and no team
identifier: the device and the team are placeholders, and the evidence is the
output of the commands and of the tests.

The bundle ID was `com.shukelabs.leg.ioshost` in every run recorded here. It is
`com.shukelabs.leg` since the first TestFlight candidate; use that one to run a
command again.

## The device and the build

| What | Value |
| --- | --- |
| Date | 2026-11-04 |
| Device | iPhone 12, iOS 18.6.2 |
| Build host | macOS 15.7.2 (Intel), Xcode 26.1.1 (build 17B100) |
| Commit | `10ffde3760197079a6bb4ea9d068d1ea70662fb2` (`chore(release): v0.43.5`) |
| Signing | automatic development signing, a personal team (the team id is not recorded here) |
| Configurations | Release for the install and the launch, Debug for the fixture runs |

The tree on the build host was that commit and nothing else: the commit was
shipped as a bundle, cloned on the host, and `git status --porcelain` in the
checkout was empty.

## The commands

### The build

The signing needs the GUI security session of the console user, because a plain
ssh session cannot use its login keychain and `codesign` fails with
`errSecInternalComponent`. The whole device build runs in that session, with
the complete command inside the wrapper:

```
u=$(id -u); n=$(id -un)
sudo -n launchctl asuser "$u" sudo -n -u "$n" env \
    DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer HOME="/Users/$n" \
    /bin/bash -c 'cd <repo> && xcodebuild -project ios/LegHost.xcodeproj -scheme LegHost \
        -sdk iphoneos -configuration Release -derivedDataPath build/dd-device \
        -destination "generic/platform=iOS" -allowProvisioningUpdates \
        DEVELOPMENT_TEAM=<team-id> build'
```

The install and the launch work from a plain ssh session.

### The install, the launch and the uninstall

```
export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
xcrun devicectl device install app --device <device> \
    build/dd-device/Build/Products/Release-iphoneos/LegHost.app
xcrun devicectl device process launch --device <device> com.shukelabs.leg.ioshost
xcrun devicectl device uninstall app --device <device> com.shukelabs.leg.ioshost
```

The launch controls of the host follow a `--`, or `devicectl` reads them as
options of its own:

```
xcrun devicectl device process launch --device <device> \
    com.shukelabs.leg.ioshost -- -leghost-fixture success -leghost-provider anthropic
```

### The tests on the device

The UI tests of the host drive the device the way a person drives the phone:
the touch, the software keyboard, the rotation, the on screen interrupt and the
turn against the loopback fixture.

```
export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
xcodebuild test -project ios/LegHost.xcodeproj -scheme LegHost \
    -destination 'platform=iOS,id=<device-udid>' \
    -derivedDataPath build/dd-device
```

### The stages that need a person

XCUITest does every step it can, the system prompts and pickers included. A
person does only the steps in this table:

| Step | Why a machine cannot do it |
| --- | --- |
| Unlock the phone, and enter the passcode at **Enable UI Automation** | iOS takes the passcode only from a person, and a locked phone blocks the session |

A step for a person has no timer and readable text, and its result is checked
before the next one shows. Dry-run a new step on the Simulator first.

The passcode at **Enable UI Automation** needs a retry loop around it, and the
loop has to run *before* the person is asked. An attempt of the test runner
gives up after 60 s, and the screen of the passcode stays up about 5 min 20 s,
so a passcode that is typed while no attempt runs may be lost with the screen.
The loop of the run of 2026-12-28 was:

```bash
# the same short test, over and over, until it gets past the passcode
while [ "$(date +%s)" -lt "$end" ]; do
    xcodebuild test-without-building -collect-test-diagnostics never \
        -xctestrun "$XCTESTRUN" -destination "platform=iOS,id=<device-udid>" \
        -only-testing:LegHostUITests/<the-short-test> > build/probe.log 2>&1
    grep -aqE "^Test Case.*passed" build/probe.log && break
done
```

The attempt that prints `Timed out while enabling automation mode.` says that
the screen is up and waiting for the person, when no old runner is alive. The
loop joins the open screen; the next attempt is the one that gets in.

The same message can also come from a test runner of an earlier session that is
still alive on the phone and holds the automation. Such a runner is a
`<Target>-Runner.app`, here `LegHostUITests-Runner.app`. A plain `Runner.app` is
the program of a Flutter app, so it can be an app of the owner: read the full
path, and never end that one.

```bash
# the test runners that are still alive on the phone
xcrun devicectl device info processes --device <device-udid> --search UITests-Runner
# end one of them, and wait until it is gone
xcrun devicectl device process terminate --device <device-udid> --pid <pid> --wait
```

The window of 2026-12-29 (UTC) for build 390 gave the message twice, with no test
runner alive. The person then entered the passcode on the phone, and the next
attempt attached at once. So the first thing to ask is whether the phone shows a
passcode screen, and the person stays near the phone until the first attach.

Ask the person only after an attempt of the current build has failed with that
message. A rebuilt runner does not always ask again: the runner of 22:31 on
2026-12-28 got in without a new entry, because the trust of the earlier one
was still good.

## The checklist

Every item was run on the device of the table above on the day of the table.

| Item | Result | The evidence of the run |
| --- | --- | --- |
| The device is attached | pass | `xcrun xctrace list devices` lists the iPhone 12 with its iOS version, and `xcrun devicectl list devices` shows it `connected` |
| The signed `iphoneos` build | pass | the build ends with `** BUILD SUCCEEDED **` and the exit code 0 |
| The install | pass | `devicectl device install app` reports `App installed: bundleID: com.shukelabs.leg.ioshost` and the exit code 0 |
| The launch | pass | `devicectl device process launch` reports `Launched application with com.shukelabs.leg.ioshost bundle identifier`, and `devicectl device info processes` lists the process of the app |
| The first boot imports the guest root | pass | the test `TheFirstLaunchImportsTheGuestRoot` passed on the device, and the container of the app holds `Library/Application Support/LegHost/roots/root.active` |
| Touch and the software keyboard reach the guest | pass | the test `TheTerminalTakesInputAndFollowsTheRotation` typed into the software keyboard of the device and the typed text showed up in the terminal of the guest |
| The terminal shows the output of the guest | pass | the same test and the fixture tests read the output of the guest out of the terminal, and the transcript of the run holds it in `Library/Application Support/LegHost/test-artifacts/terminal-transcript.log` |
| The orientation and the resize | pass | the test `TheTerminalTakesInputAndFollowsTheRotation` saw the size the guest was told about change with the rotation and change back with it |
| The on screen Ctrl-C | pass | the test `AnInterruptEndsTheGuestProgram` tapped the control of the screen and the guest program ended, with no hardware keyboard attached |
| A turn against the loopback HTTP fixture | pass | the test `TheSuccessScenarioCompletesOneTurn` passed: the fixture accepted two requests, both with the status 200, its validation passed, and the terminal holds the text, the tool result and the final response of the turn |
| The interruption and the trail | pass | the test `TheBackgroundInterruptsTheTurnAndKeepsTheTrail` passed: the host showed `IOS_SESSION_INTERRUPTED`, the trail of the stopped turn was kept, and the interrupted turn was not sent again |
| The relaunch keeps the data | pass | the test `TheRelaunchKeepsTheWorkspaceTheTrailAndTheRequests` passed on its own on the device: the relaunch reused the verified root, kept the workspace of the guest, the trail and the durable ledger of the requests, and the turn was not sent again. The container agrees: the session of the guest was still there after a relaunch |
| A runtime failure | pass | the test `TheRuntimeFailureScenarioReportsTheRuntimeDiagnostic` passed: `IOS_GUEST_RUNTIME_ERROR` showed in the terminal and in the status of the host, and no session and no request were made |
| The uninstall and the install clear the guest data | pass | the sessions of the guest catalog went from one to none over the uninstall and the install, and the root was imported again (a new `root.active`) |
| A Release build on a clean device stops at the provider boundary | pass | the container of the Release build holds no guest root: the host read the provider configuration first, found no item in the Keychain of the device, and provisioned nothing |

### The run of 2026-12-28

The run for [#310](https://github.com/SHUKE-LABS/leg/issues/310),
[#314](https://github.com/SHUKE-LABS/leg/issues/314) and
[#319](https://github.com/SHUKE-LABS/leg/issues/319), on one build:

| What | Value |
| --- | --- |
| Date | 2026-12-28 |
| Device | iPhone 12, iOS 27.3.1 |
| Build host | Mac mini (Apple M6), macOS 27.3, Xcode 27.3; the Intel MacBook Pro of the first run is the spare |
| Commit | `63595cc9397472d8fd930d19768f08297ffc5244` (`chore(release): v0.55.0`) |
| Guest | the pinned `v0.54.0` ios-mobile bundle |
| Configuration | Debug, automatic development signing, a company team |

The Mac mini keeps the signing identity in a keychain of its own. The build
unlocks it in the same ssh session, so it needs no GUI session.

XCUITest drove the whole run, the system prompts and pickers included. The
tests of the device rows are local and not in the repository. The same tests
passed first on a new iOS 27.3 simulator, except the rows it cannot cover:
iCloud Drive, the paste prompt and the device log.

The phone ran four times on this build. A number in a result names the run that
passed; a result without a number is from the first run.

| Run | Start | Why |
| --- | --- | --- |
| 1 | 09:04 | the suites below and all the rows |
| 2 | 09:56 | rows whose local tests did not find the labels of the phone, and three suite tests that notification banners had covered |
| 3 | 10:17 | the rows that still failed on their own preparation |
| 4 | 10:28 | the round trip of a file: run 3 had a download that Safari cut at 993120 of 1000003 bytes and saved as complete. LegHost got the 993120 bytes of that file and all 1000003 of a second download |

Set the phone to Do Not Disturb before a run, and compare a downloaded test file
with its source before a row depends on it.

| Suite | Result |
| --- | --- |
| `BridgeCapabilityUITests` | 12/12 (1 in the second run) |
| `ImageAttachmentUITests` | 3/3 |
| `LegHostUITests` | 9/9 |
| `SkillRelaunchUITests` | 1/1 |
| `LegHostFixtureUITests` | 11/11 (2 in the second run); the 5 provider settings tests and `testTheStoppedGuestCannotWriteAfterManyRetries` were not run |

The provider settings tests were left out because four of them clear the
provider item in the Keychain of the phone.

### Shortcut adapter validation for issue #258

Run for [#310](https://github.com/SHUKE-LABS/leg/issues/310) on the device and
the build of [The run of 2026-12-28](#the-run-of-2026-12-28).

| Item | Result | Evidence |
| --- | --- | --- |
| Register a name | pass | saved in the settings, kept after a relaunch, removed |
| Case-mismatched name | pass on `13ebb54` | `denied`/`shortcut_not_registered`, no alert; the same iPhone on 2026-12-27, not repeated in this run |
| Unknown name | pass | `denied`/`shortcut_not_registered` |
| Missing or empty input | pass on `13ebb54` | `error`/`invalid_input`, no alert; the same iPhone on 2026-12-27, not repeated in this run |
| Confirmation | pass | the first request gives `approval_required`; the second one, with the token, shows the alert of LegHost with the name of the Shortcut |
| Refusal | pass | **Deny** in the alert of LegHost gives `denied`/`user_refused` |
| JSON result, without leaving the app | pass | `testARealShortcutJSONResultCrossesTheHostAndGuestBoundary`, with the opener of the fixture |
| JSON result and text result through the Shortcuts app | pass (JSON: 1, text: 3) | the Shortcuts app comes to the front, asks once whether it may give its result to LegHost, and LegHost is back by itself with `ok` and the result |
| A Shortcut without output | pass (3) | `error`/`missing_result` |
| Cancel in the Shortcuts app | pass (2) | `cancelled`/`cancelled` |
| Timeout | pass (2) | with a deadline of 15 s, the audit of the guest holds `error`/`timeout`; the session ended with the interruption notice |
| A registered name without a Shortcut | **fail** ([#402](https://github.com/SHUKE-LABS/leg/issues/402)) | `error`/`shortcut_failed` in place of `unavailable`/`shortcut_not_found` |
| Shortcuts app not available | not run | the app is installed on the device; the host tests cover the mapping |
| Foreground/background | pass | the result reaches the same session after the switch to the Shortcuts app and back; a run over its deadline is answered first, and then the session shows the interruption notice |

### The persistence boundaries on the device

The workspace catalog of the guest lives in the guest root, in the container of
the app. The count of its sessions was read out of the container of the device
over the three steps of the run:

| Step | The sessions of the guest |
| --- | --- |
| after a turn that the UI test drove on the device | 1 |
| after a relaunch of the app | 1 |
| after an uninstall and an install | 0 |

### The provider configuration of the device

A build without the DEBUG controls reads the provider configuration from the
Keychain of the device, and the host has no UI to add the item yet (the
settings UI is a later slice). A device without that item therefore stops at
the configuration boundary with `IOS_PROVIDER_CONFIG_MISSING` before it
touches the guest root: nothing is provisioned, booted or started. The
checklist proves that boundary on the device, and it proves the guest path
with the DEBUG build and the loopback fixture, whose credential is the
sentinel `IOS_FIXTURE_CREDENTIAL_SENTINEL` and never leaves the device.

## The tests of the run

The whole UI suite of the host ran on the device, twice:

| Run | `LegHostUITests` | `LegHostFixtureUITests` |
| --- | --- | --- |
| The first run | 5 of 5 passed | 9 of 12 passed |
| The second run | 5 of 5 passed | 11 of 12 passed |

The tests that failed in a run passed when they ran on their own on the
device:

| Test | On its own | In the first run | In the second run |
| --- | --- | --- | --- |
| `testTheProviderErrorScenarioReportsAServerError` | passed | failed | passed |
| `testTheRelaunchKeepsTheWorkspaceTheTrailAndTheRequests` | passed | failed | failed |
| `testTheStoppedGuestCannotWriteAfterManyRetries` | passed | failed | passed |

The failures are the tests that wait for minutes without touching the screen.
In the first run the app was in the background while the test waited: the
hierarchy of the failure holds `IOS_SESSION_INTERRUPTED` and the retry
control, and the host publishes that diagnostic only when the app goes to the
background. The second run was slower on the device (the first test of the
class took 108 s instead of 16 s), and the guest did not reach the composer
within the deadline of the test. Neither is a fault of the guest path: every
one of the tests passed on the device when it ran on its own.

## The checks of the host on the build host

The checks that already existed for the host ran on the build host, against the
same commit:

| Check | Result |
| --- | --- |
| `ios/tests/run-host-tests.sh` (the fixtures of the provisioner) | pass |
| `ios/tests/run-provider-tests.sh` (the fixtures of the provider configuration) | 26 checks, 0 failures |
| `ios/tests/run-lifecycle-tests.sh` (the lifecycle and the preflight tests) | 20 tests, 0 failures |
| `ios/tests/run-fixture-tests.sh` (the fixture UI tests in the simulator) | 11 of 12 passed |

The fixture test that failed in the simulator is
`testTheStoppedGuestCannotWriteAfterManyRetries`, and it failed there with the
accessibility server of the simulator giving up ("failed to get list of
active..."), also when it ran on its own after the simulator was booted again.
The same test passed on the physical device three times: in both runs of the
suite and on its own.

## What the run does not cover

- A turn against a real provider on the device. Every turn of the run went to
  the loopback fixture, because the provider configuration of the device is
  read from the Keychain and the host has no UI to write it yet.
- A device that is locked, or a device without Developer Mode. The run used a
  device that was paired, unlocked and in Developer Mode.
- The signing of a team that is not a personal one. The profiles of a personal
  team expire after seven days, so the build has to be signed again after
  that.
- The behaviour of the host when the device is out of space or when the
  pinned runtime files are broken. The faults of the device are induced by the
  controls of the fixture, and they were checked on the device.

## The capability bridge on the device

The run for [#314](https://github.com/SHUKE-LABS/leg/issues/314), on the
device and the build of [The run of 2026-12-28](#the-run-of-2026-12-28). A
script in the guest sent the requests through the pinned `leg-bridge`;
XCUITest answered the system prompts and the pickers.

| Item | Result | Evidence |
| --- | --- | --- |
| Photos: not determined, then full access | pass | the system prompt, then `ok` with `full` access and the assets |
| Photos: limited access | pass | `ok` with `limited` access and only the selected assets (none selected: a count of 0); the next request does not ask again |
| Photos: denied | pass | `photos.search` gives `denied`/`user_refused` and no asset, on the first request and on the next one |
| Photos: restricted | not run | needs a device under parental or management limits; `PhotosAdapterTests` covers the mapping |
| Photos: access revoked during a session | not run | iOS ends the app when its Photos permission changes, so no session is left to answer; `PhotosAdapterTests` covers the recheck |
| The longest video | pass | two searches sorted by duration give the same first asset |
| Photos export to the workspace and to the Files picker | pass | the shortest video; the SHA-256 of the copy in the workspace is the one the bridge reports, and the export to On My iPhone reports the same |
| Files import and export | pass (4) | a file of 1000003 bytes keeps its SHA-256 over import, export and import back; a second export to the same name gives `denied`/`duplicate_destination` |
| A file over 256 MiB | pass (3) | `error`/`size_limit`, no file left in the workspace |
| A file outside the picked scope | not run | the system picker only returns what the person picked; `FilesAdapterTests` covers `denied`/`invalid_selection` |
| A symlinked parent | waived | an iOS Files provider cannot hold one; fixture-only (`FilesAdapterTests`) |
| A cancelled picker | pass | `cancelled`/`cancelled`, no file in the workspace |
| A stopped session | pass | the session went to the background with the picker open: `bridge=closed`, no socket and no staging left |
| The Skill | pass | `SkillRelaunchUITests`: discovered by the agent and kept across a relaunch |
| The device log | pass for LegHost | the lines LegHost writes hold no token, no path, no file name and no media data; iOS itself logs the path of a file picked in Files (`com.apple.foundation.filecoordination`), from inside the process of LegHost |

## Image attachments on the device

The run for [#319](https://github.com/SHUKE-LABS/leg/issues/319), on the
device and the build of [The run of 2026-12-28](#the-run-of-2026-12-28).

| Item | Result | Evidence |
| --- | --- | --- |
| Photos picker | pass (3) | PNG and JPEG stay as they are, HEIC becomes JPEG; the same with limited access |
| Photos picker while Photos access is denied | pass | the picker opens; **Cancel** leaves the tray empty |
| Files picker | pass (3) | a PNG from On My iPhone and one from iCloud Drive |
| A file whose provider revoked access | not run | no provider on the device revokes access on request; `ImageAttachmentsTests` covers `permission_revoked` |
| Clipboard | pass (text: 1, picture: 3) | **Don’t Allow Paste** is reported and adds nothing, **Allow Paste** adds the picture, and a clipboard with text only is reported |
| Rejections | pass (3) | a file that is no image, one over 10 MB, one whose content does not match its type, and a fourth 7 MB picture over the 32 MB of a turn; each says why, and the tray keeps what it had |
| Cancel | pass | closing the Files picker and the Photos picker leaves the tray and the draft unchanged |
| Ordered turn | pass | `testAnInsertedImageReachesTheProviderAsOneOrderedTurn`: one request with text/image/text, and the fixture matched the SHA-256 of the image |
| Receiver exit | pass | after `leg-tui` ended under a shell, **Insert** reports that the session cannot receive images, and the image stays in the tray |
| Unsupported model | **fail**, fixed in [#409](https://github.com/SHUKE-LABS/leg/issues/409); simulator only since then | in this run the turn stayed on `Running`, with no refusal, and the draft lost the image. With the fix, `ImageAttachmentUITests.testTheImageOfAModelThatTakesNoImageIsRefusedAndTheDraftIsKept` passes on the simulator in CI: the refusal shows, and the draft keeps its text and its image. Not repeated on a phone |
| Cleanup | pass | both attachment directories are empty 8 s after the app went to the background, after a relaunch, and after a relaunch that followed a killed host |
| The device log | pass for LegHost | as in [The capability bridge on the device](#the-capability-bridge-on-the-device) |

## The file handoff to a Shortcut on the device

The run for [#312](https://github.com/SHUKE-LABS/leg/issues/312), on the
build of the commit `4a7fa70` of #424, before it was squashed. The tests of
these rows are local and not in the repository. The guest sends the requests
through the pinned `leg-bridge`; XCUITest answers the system prompts and the
pickers.

The rows of the device come from the iPhone 12 (iOS 27.3.1) of the run of
2026-12-28 and of the window of 2026-12-29 (18:52 to 18:58 UTC). An earlier
window gave no row, because the runner did not attach. The rows of the simulator
come from the iOS Simulator (iOS 27.3) with the same build of the host. The rows
of the item of the pasteboard come from a local build with the log of the item
on top of it, on the phone and on the simulator, and that log is the evidence
of the rows.

### The rows of the device

| Item | Result | Evidence |
| --- | --- | --- |
| The registration takes the File kind | pass | the form shows `Accepted input, File`, and the saved row shows "Get Details of Files 7", "File", "File". The same row on the simulator: "the kind=Accepted input, File" |
| The import of the file | pass | `import=ok`: the copy of the picked file is in the workspace of the guest with its SHA-256 and its size. The same row on the simulator: the terminal of the guest holds `ROW import=ok` |
| The item on the pasteboard | pass | the log of the item of the phone of 2026-12-28: the item is written, the load handler of the item is called in the second of the write, and the provider answered the 10044 bytes of the file |
| The paste prompt | pass | iOS showed no paste permission in the round trip of 2026-12-29: the harness writes down the name of every paste prompt it sees, and wrote `["none"]`. The question that came was "Allow Once", whether the Shortcut may give its result to LegHost, and the harness answered it |
| The round trip of the file | pass | `ROW import=ok`, `ROW run=ok`, and the answer holds the size of the file in KB: the Shortcut `legtest-312`, made by the harness with the detail "File Size" and the input "Shortcut Input", read the file. The audit of the guest holds `files.import` `ok`, then `shortcuts.invoke` `approval_required`, then `ok` with `approved` true. First run, no repeat |
| The cancellation of the run | simulator only | the row is below |
| The timeout of the run | simulator only | the row is below |

The test Shortcut, the test file, the test build and the runner were removed from
the phone after the window. The Keychain entry of an app survives its uninstall:
the old host was removed with its data before this window, and the new install
started the guest without asking for a provider.

### The rows of the simulator

| Item | Result | Evidence |
| --- | --- | --- |
| The registration takes the File kind | pass | "the kind=Accepted input, File". The same row on the device of 2026-12-28 |
| The import of the file | pass | the terminal of the guest holds `ROW import=ok`. The same row on the device of 2026-12-28 |
| The item on the pasteboard | pass | the log of the item of the simulator: the item is written, the load handler of the item is called in the second of the write, and the provider answered the 10044 bytes of the file. At the end of the run that ended ok the count of the pasteboard still held and the host cleared the item; in the run that ran out of time the count had moved, so the item had left the pasteboard with the deadline |
| The paste prompt | pass | iOS asked for no paste permission: no "Allow Paste" appeared while the Shortcuts app was in front. The question that came was "Allow Once", whether the Shortcut may give its result to LegHost, and the harness answered it: "left=true asked=true paste=false back=true" |
| The file reaches the Shortcut | pass | `ROW run=ok` and `VALUE 10 KB`: the Shortcut "Get Details of Files" with the detail "File Size" and the input "Shortcut Input" read the 10044 bytes of the file, and the Shortcuts app formats the size. The Shortcut sees the item, not the name of the file: with the detail "Name" it answers "Clipboard 29 Dec 2026 at 3.24 AM" |
| The control: a file of the Files app | `error`/`missing_result` | a file copied by hand in the Files app, and the host writing nothing to the clipboard, gave `error`/`missing_result` ("the Shortcut completed without a result"); the cause is not known |
| The cancellation of the run | pass | the guest interrupts the bridge while it waits for the Shortcut: `ROW run=cancelled:cancelled`, and the audit of the guest holds `cancelled`/`cancelled`. The same with `legtest-312 wait`, a Shortcut of eleven actions that is slow by itself: `ROW run=cancelled`, and the audit holds `cancelled`/`cancelled` after 5958 ms with `approved` true |
| The timeout of the run | pass | with the confirmation of the run unanswered, a deadline of 1500 ms ends with `ROW run=error:timeout` in the terminal. With the confirmation answered (the tap is logged at 19:29:39, and the Shortcuts app comes to the front) and nothing else answered, the Shortcut was still running when the deadline of 10 s passed, and the answer is the same: `ROW run=error:timeout`. That run recorded no alert in the Shortcuts app, so what held the Shortcut is not known. The audit of the guest holds `error`/`timeout` with the duration of the deadline in both cases; its `approved` says only that the token was good, so the tap and the Shortcuts app in the front are the proof that the confirmation was answered. With `legtest-312 wait`, which is slow by itself, and the confirmation answered, a deadline of 8 s gives the same: `ROW run=error:timeout`, and the audit holds `error`/`timeout` after 8007 ms |
