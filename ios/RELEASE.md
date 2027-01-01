# Release a TestFlight build

One command archives, exports and inspects a candidate from a clean checkout.
Upload is a separate choice. Whether Apple accepts a build in beta review or App
Review is Apple's decision, not a property of a build that passes here.

## What you need

- macOS with Xcode, and `DEVELOPER_DIR` when it is not
  `/Applications/Xcode.app`.
- `ld.lld` in `PATH` (Homebrew `llvm@18` or `lld`), `cargo` and `node`. The last
  two generate the notices of the guest programs.
- A full clone with its tags. The build number is the commit count, and the
  notices come from the tag of the pinned guest.
- Network access, for the pinned inputs and the crate metadata.
- For a signed build: an `Apple Distribution` identity in an unlocked keychain
  and an App Store profile for `com.shukelabs.leg`.
- For an upload: an App Store Connect API key, its `AuthKey_<key id>.p8` in
  `~/.appstoreconnect/private_keys`, and an app record for the bundle ID. The
  API cannot create the record; do that once on the App Store Connect site.

None of these belongs in the repository. The script reads them from the
environment and replaces the team ID, the key ID and the issuer ID in its
output and logs.

## Build and upload

CI does not run the iOS jobs on a push to `main`. Before a build, run them there
with `gh workflow run ci.yml --ref main` and wait for the result.

Before an upload, the build has to pass the
[trial](#trial-before-the-upload).

```
git clone https://github.com/SHUKE-LABS/leg.git && cd leg
export LEGHOST_TEAM_ID=<team-id> LEGHOST_PROFILE='<profile name>'
export LEGHOST_KEYCHAIN=<path>       # only when the identity is not in the default keychain
ios/scripts/archive-release.sh
```

Add `--upload`, with `LEGHOST_ASC_KEY_ID` and `LEGHOST_ASC_ISSUER_ID` set, to
send the inspected IPA to App Store Connect. `--unsigned` builds and inspects an
archive on a machine without signing inputs; it makes no IPA.

`build/release/` then holds the archive, the IPA, the logs and
`build-record.txt`. The script stops on a dirty or shallow checkout and never
overwrites an older result.

The version is `MARKETING_VERSION` of the `LegHost` target. App Store Connect
refuses a build number it has seen for that version, so every upload needs a new
commit. The same commit gives the same sources, guest and notices; the signature
and the timestamps differ between two runs.

`ios/scripts/inspect-archive.sh` checks the bundle ID, version, build, iOS
version, architecture, signing identity, profile type, entitlements, usage
descriptions, privacy manifest, notices, the pinned digests of the guest, and
that the app holds no DEBUG control, key file or credential.
`ios/tests/run-archive-inspection-tests.sh --build <number> <ipa>` damages
copies of a good build and checks that each one is refused.

## What the build declares

| What | Value |
| --- | --- |
| Bundle ID | `com.shukelabs.leg` |
| Devices | iPhone and iPad, iOS 16.0 or later, `arm64` |
| Entitlements | only those the App Store profile grants every app |
| Permissions | Photo library, local network |
| Privacy manifest | no tracking, no collected data; `UserDefaults` CA92.1, file timestamps C617.1 and 3B52.1, disk space E174.1 |

Add a permission, an entitlement or an API reason only with the feature that
uses it, and change the inspection with it.

## Size

[#482](https://github.com/SHUKE-LABS/leg/issues/482) moved the guest from
v0.54.0 to v0.66.0 and added `leg-web` to it. Measured on the app in the
`--unsigned` archive:

| | Before (`ea1fbd5`) | After (`3ce882a`) | Change |
| --- | --- | --- | --- |
| Files of the app | 12,633,600 bytes | 14,752,219 bytes | +2.1 MB |
| The same, as a zip | 9,159,248 bytes | 11,253,488 bytes | +2.1 MB |

## Trial before the upload

Earlier builds passed every check and still failed the first person who tried
them. So each build is first used the way a new user would use it, in the
simulator. **A build that fails a step is not uploaded.** A step also fails when
it gives the right result but a new user would not know what to do next. File a
ticket for it, and start the whole trial again on the build with the fix.

Use a Release build of the commit to upload, and a real provider by host name,
not a local server. Never open the terminal.

Prepare a simulator with at least two videos of different length and a photo
(`xcrun simctl addmedia <device> <file>...`), a file in **On My iPhone**, and one
Shortcut that returns a result, made in its Shortcuts app. On a simulator that
had Leg before, uninstall it and run `xcrun simctl keychain <device> reset`: an
uninstall keeps the saved provider, and the setup form then does not open.

| Step | Expected |
| --- | --- |
| Install fresh and open | The provider form opens |
| Add a provider key, the base URL and a model, then save | The chat opens and leg starts |
| Ask for the longest video and allow Photos | The reply names the longest one |
| Say "show it to me" | The chat shows that video, and a tap plays it |
| Ask to import a file, and keep the file picker open for more than 30 seconds before you pick one | The picker stays open, and the reply names the picked file |
| In the same chat, ask for something else from Photos, such as the newest photo | The reply names it, and no step is refused |
| Register the Shortcut with **Add Shortcut**, tap its example, send it and allow the run | The app comes back by itself, and the reply has the result of the Shortcut |
| Turn on airplane mode and send a prompt | The turn fails, and the card says that there is no network |
| Turn it off and tap **Retry** | The same prompt gets its reply, without typing it again |

The simulator has no airplane mode. Cut the Mac off from the provider instead,
for each address of its host name, IPv4 and IPv6:

```
sudo route -n add -inet -host <address> -reject 127.0.0.1
sudo route -n add -inet6 -host <address> -reject ::1
sudo route -n delete -inet -host <address>      # and -inet6, to end it
```

The name still resolves then, so only a phone shows real airplane mode. The cut
affects the whole Mac, so check that nobody else uses that provider there.

Paste the key. A UI test that types it writes it to its log. Delete the simulator
and the test results afterwards: its Keychain holds the key. In the pictures of a
UI test the key field looks empty; `xcrun simctl io <device> screenshot` shows
the dots.

Record the build number, the commit and the result of each step on the issue of
the release.

## Device checklist

Run it on a phone with no earlier install, from the TestFlight build when there
is one. Remove a development build with the old bundle ID
`com.shukelabs.leg.ioshost` too: it can take the Shortcuts callback. Record the
result of each row, the iOS version and the build with the release.

| Step | Expected |
| --- | --- |
| Install and open | The provider form opens. **About** shows the version and build, the notices and the privacy text |
| Save an empty key, then a valid provider | The field names the problem; the valid form starts the guest |
| Send one prompt | The turn completes |
| Send one prompt to a provider by host name, such as `https://api.anthropic.com`, on Wi-Fi; then turn Wi-Fi off and send another on cellular, without a restart | Both turns get an answer of the provider; its authentication error counts |
| Send one prompt with a wrong key | The error of the provider shows, without the key |
| Ask for a video and deny Photos | The guest gets `denied` and says that Photos access was refused |
| Allow limited Photos access and ask again | Only the selected items are found |
| Import a file, then cancel an import and an export | The file arrives; each cancel is reported and leaves no file |
| **About → Reset guest**, close the app, open it | `imported root` shows, old guest files are gone, the provider is kept |
| Close the app and open it again | `reused verified root` shows and the session is still there |
| Read the device log of the run | Outside the test tools, no process logs a key, prompt, file content or media bytes; LegHost also logs no file name and no asset ID |

## Manual steps in App Store Connect

1. **Export compliance.** Each build needs the answer before a tester can get it:
   standard encryption algorithms in addition to those of Apple's operating
   system (OpenSSL and rustls, for TLS to the provider), no proprietary
   algorithm, not distributed on the App Store in France. Apple asks for no
   document for that; in the API it is `usesNonExemptEncryption: false`. Keep
   France out of the store availability until a French encryption declaration
   exists, and answer again when the cryptography changes.
2. **App Privacy.** Answer from [`PRIVACY.md`](PRIVACY.md) and its public URL.
   SHUKE LABS collects nothing; the user's own provider receives the turns.
3. **Beta review notes.** Say that the app runs the open-source iSH emulator,
   that the Linux programs are bundled and pinned by digest, that a provider key
   is needed, and give a test key through the review form, never in this
   repository.
4. **Testers.** Internal testers need no review. External testers wait for beta
   review.

## Known limits of the candidate

- iOS stops the guest when the app leaves the foreground.
- The provider has to speak the Anthropic Messages protocol.

## Releases

| Version (build) | Commit | Uploaded | Device run |
| --- | --- | --- | --- |
| 0.1.0 (373) | `57e03cd` | 2026-12-28 21:47 UTC, `VALID` | not run; use a later build with [#435](https://github.com/SHUKE-LABS/leg/issues/435) |
| 0.1.0 (387) | `1440423` | 2026-12-29 14:52 UTC, `VALID` | not run, not for the phone; use a later build with [#444](https://github.com/SHUKE-LABS/leg/issues/444) |
| 0.1.0 (390) | `51e4ed4` | 2026-12-29 16:00 UTC, `VALID` | phone rows and device log passed |

### 0.1.0 (373)

The simulator rows ran on 2026-12-29 on a Release build of the same commit, on
an iPhone 17 simulator with iOS 27.3, against a local server that speaks the
Anthropic Messages protocol. They are no proof for a phone.

| Step | Simulator | Phone |
| --- | --- | --- |
| Install and open, About | passed: 0.1.0 (373), notices and privacy text | not run |
| Empty key, then a valid provider | passed: `Enter an API key.`, then `imported root` | not run |
| One prompt | passed | not run |
| One prompt with a wrong key | passed: `invalid x-api-key`, no key on the screen | not run |
| Deny Photos | passed: `denied`, `user_refused` | not run |
| Limited Photos access | passed: only the selected video was found, and its copy has the same SHA-256 | not run |
| Import a file, cancel an import and an export | passed: the copy has the same SHA-256; each cancel gives `cancelled` and leaves no file | not run |
| Reset guest | passed: `imported root`, the old guest file and the copies are gone, the provider is kept | not run |
| Close and open again | passed: `reused verified root`, the session is in the list | not run |
| Device log | not run | not run |

This build writes the path of an imported file to the log, which
[#435](https://github.com/SHUKE-LABS/leg/issues/435) fixed after the upload.

### 0.1.0 (387)

This build has the fix of #435. It lacks the fix of
[#444](https://github.com/SHUKE-LABS/leg/issues/444), a crash of the app when a
guest reads `/proc/<pid>/exe` of a process that ends. It is therefore not for the
phone; the phone rows run on a later build.

The simulator rows ran on 2026-12-29 (UTC) in the same way as for build 373: a Release
build of the same commit, an iPhone 17 simulator with iOS 27.3 and a local
server.

| Step | Simulator | Phone |
| --- | --- | --- |
| Install and open, About | passed: 0.1.0 (387), notices and privacy text; second run, see below | not run |
| Empty key, then a valid provider | passed: `Enter an API key.`, then `imported root`; second run, see below | not run |
| One prompt | passed | not run |
| One prompt with a wrong key | passed: `invalid x-api-key`, no key on the screen | not run |
| Deny Photos | passed: `denied`, `user_refused` | not run |
| Limited Photos access | passed: only the selected video was found, and its copy has the same SHA-256 | not run |
| Import a file, cancel an import and an export | passed: the copy has the same SHA-256; each cancel gives `cancelled` and leaves no file | not run |
| Reset guest | passed: `imported root`, the old guest file and the copies are gone, the provider is kept | not run |
| Close and open again | passed: `reused verified root`, the session is in the list | not run |
| Device log | first search, see below; no still picture | not run |

The first two rows were repeated because of the test setup: the simulator still
had the provider of build 373 in its Keychain, which an uninstall keeps, so the
form did not open. They passed after a Keychain reset and a new install.

A first search went through the simulator log, every process at the info and
debug levels, for the provider keys, the prompt, the name and content of the imported
file, and the asset ID, name and bytes of the video, as plain text, base64 and
hex. The lines of the UI test tool, which types these texts, do not count.
It did not cover a still picture attached to a prompt, so it says nothing about
the data of one. The build for the phone is searched for the name, asset ID and
bytes of such a picture too, on the simulator first.

| Found | In the lines of |
| --- | --- |
| Nothing | LegHost |
| Name of the imported file | the Files picker, `ThumbnailsAgent` and `fileindexerd` of iOS |
| Asset ID of the video | `PhotosPicker` of iOS |

The app cannot change the lines that iOS writes.

The search was proven on a copy of the same log with 47 planted lines. Each of
the seven texts had a line as plain text, two as hex (lower and upper case) and
three as base64, one for each alignment; the bytes of the video had the same
without the plain text. The search found all 47.

### 0.1.0 (390)

This build has the fixes of #435 and #444 and is the one for the phone. Its
export compliance was answered as above on 2026-12-29, and it is in the internal
tester group. The simulator rows ran on 2026-12-29 (UTC) in the same way as for
build 387, all in one run on a clean install.

| Step | Simulator | Phone |
| --- | --- | --- |
| Install and open, About | passed: 0.1.0 (390), notices and privacy text | passed: 0.1.0 (390), notices and privacy text |
| Empty key, then a valid provider | passed: `Enter an API key.`, then `imported root` | passed: `Enter an API key.`, then `imported root` |
| One prompt | passed; a second one with a still picture passed too, and the server received the same bytes | passed, see the local network note below; a second one with a still picture passed too, and the server received the same bytes |
| One prompt with a wrong key | passed: `invalid x-api-key`, no key on the screen | simulator only |
| Deny Photos | passed: `denied`, `user_refused` | simulator only |
| Limited Photos access | passed: only the selected video was found, and its copy has the same SHA-256 | passed: only the test video was found, and its copy has the same SHA-256 |
| Import a file, cancel an import and an export | passed: the copy has the same SHA-256; each cancel gives `cancelled` and leaves no file | import passed: the copy has the same SHA-256; the cancels are simulator only |
| Reset guest | passed: `imported root`, the old guest file and the copies are gone, the provider is kept | simulator only |
| Close and open again | passed: `reused verified root`, the session is in the list | simulator only |
| Device log | rehearsed, see below | passed, see below |

The phone rows ran on 2026-12-29 (18:38 to 18:42 UTC) on an iPhone 12 with iOS
27.3.1. The owner installed the build from TestFlight and was asked not to
open it. A separately signed UI test runner made the first launch and did every
step, by bundle ID, so the installed app stayed as TestFlight delivered it.

- **Local network.** The provider of the test is on the local network, so the
  first prompt made iOS ask for that access. That prompt did not finish within
  60 s; after the access was allowed and the prompt was sent again, it passed.
- **Device log.** `log collect` needs the phone on a USB cable; over Wi-Fi alone
  it fails with `Device not configured`. `xcrun devicectl device sysdiagnose`
  works over Wi-Fi, but it holds much more private data of the phone's owner:
  ask for their yes first, and delete it after the search. Take either one soon
  after the rows, because iOS keeps info and debug lines in memory only.
- **Clean install.** A check of the phone before the install found no app with
  this bundle ID. The older test build had another bundle ID, `com.shukelabs.leg.ioshost`,
  and this build has no shared Keychain group, so it could not read that saved
  provider and there was nothing to clear. The empty-key row began on the empty
  provider form, which opens only when no provider is saved.
- **After this run.** iOS keeps the Keychain after an uninstall, so the next
  install of Leg on that phone starts with the provider of the test. Clear the
  provider in the app before another clean run.

**Simulator log.** The log search of build 387 ran again, now also for the name,
asset ID and bytes of the still picture. It found all 64 planted lines. No
process logged a key, a prompt, the content of the file, or bytes of the video
or the picture. A simulator also shows the values that iOS marks as private; the
phone wrote `<private>` for those.

| Found | In the lines of | Marked public by iOS |
| --- | --- | --- |
| Asset ID of the picture | LegHost: 1 line that Foundation writes when it reads the picked picture | no |
| Name of the imported file | the Files picker | in some lines |
| Name of the imported file | `ThumbnailsAgent`, `fileindexerd` | no |
| Asset ID of the picture | `PhotosPicker`, `PhotosFileProvider` | in some lines |
| Asset ID of the picture | `fileproviderd`, `mediaanalysisd` | no |
| Asset ID of the video | `PhotosPicker` | in some lines |
| Name of the picture | `PhotosPicker`, `PhotosFileProvider` | no |

**Phone log.** The log was taken over Wi-Fi with `xcrun devicectl device
sysdiagnose`. Its `system_logs.logarchive` was cut with `log show --info --debug`
to the phone rows, 18:38:32 to 18:42:04 UTC: 451083 lines of all processes, with
lines of LegHost in every minute from 18:38 to 18:41. The same search ran on it
and found all 58 planted lines; the simulator had 64 because it also ran the
wrong-key row, and that key has six lines.

No process outside the test tools logged a key, a prompt, the content of the
file, or bytes of the video or the picture. LegHost logged no file name and no
asset ID. These processes of iOS logged an asset ID:

| Found | In the lines of | Lines |
| --- | --- | --- |
| Asset ID of the picture | `PhotosFileProvider` | 31 |
| Asset ID of the picture | `PhotosPicker` | 16 |
| Asset ID of the picture | `assetsd` | 1 |
| Asset ID of the video | `assetsd` | 2 |
| Asset ID of the video | `kernel`, for file access that the sandbox denied | 3 |

The test tools type or create these texts themselves, so their lines do not
count: `testmanagerd` has the file name 3 times and the prompt 9 times, and the
test runner has each asset ID once.

The log was taken 98 minutes after the run, so some info and debug lines may
have been gone by then. The simulator runs cover those levels. The sysdiagnose
and the log were deleted after the search.
