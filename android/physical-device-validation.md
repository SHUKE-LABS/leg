# Physical device validation

The record of the runs of the [Android guide](README.md) on a physical phone: the
guest first, then [the LegHost app](#the-leghost-app). It names no serial number, no
account and no local path.

## The device and the versions

| What | Value |
| --- | --- |
| Date | 2026-12-29 (UTC) |
| Device | Pixel 2, `arm64-v8a`, not rooted, SELinux enforcing |
| Android | 11 (API 30), kernel 4.4.223 |
| Termux | 0.118.3 (version code 1002) from `https://f-droid.org/repo/com.termux_1002.apk`, 113880067 bytes |
| Termux APK SHA-256 | `e6265a57eb5ca363808488e3b01955958bed93bc0c8a0d281849b363b11027ec` |
| Termux signer SHA-256 | `228fb2cfe90831c1499ec3ccaf61e96e8e1ce70766b9474672ce427334d41c42` (F-Droid) |
| PRoot-Distro | 5.12.0, with proot 5.1.107.106, python 3.14.11, libtalloc 2.6.0 |
| Alpine | 3.20.3 aarch64, `041fa34a81788242df9e78fa69b97ab45b8ec47ddbf88864755610414a7bf3de` |
| leg | v0.56.13 `aarch64-unknown-linux-musl`, `c5648658130dd3fac8c0e624caa628e0527109c54e6059f989475d2674804df7` |
| bash in the guest | 5.2.26-r0 |

The phone had an older Termux. It was uninstalled, so this run began with no
Termux data. The APK was installed over adb. Play Protect blocked it as built for
an older Android version, and **Install anyway** was used for this one app.

## The network and the storage

| Source | Size |
| --- | --- |
| `packages-cf.termux.dev` | 617 kB of index and 13.2 MB of packages: 14 new, 2 upgraded (ncurses, openssl) |
| `dl-cdn.alpinelinux.org` | 3947906 bytes for the image, then bash and its 3 dependencies |
| `github.com` | 5790071 bytes for the leg archive |

| Storage | Size |
| --- | --- |
| All files of the Termux app after the setup | 224248 KB |
| Its `$PREFIX` before and after the setup | 97052 KB and 214596 KB |
| The PRoot-Distro directory with the guest, part of `$PREFIX` | 29880 KB |
| The two downloads in the cache | 9528 KB |

## The checklist

| Item | Result | The evidence of the run |
| --- | --- | --- |
| Offline, nothing installed | pass | exit 1, `missing package: proot-distro` |
| First install | pass | exit 0 in 42 s: architecture `aarch64`, Alpine `3.20.3`, both digests, four binaries `OK`, `leg 0.56.13`, bash ready |
| Repeat | pass | exit 0 in 6.5 s, no step done again and nothing downloaded |
| Isolation | pass | the guest has no `/data`, `/sdcard`, `/storage` or `/system`; a login without `--isolated` shows the Termux home and `/system` |
| A turn in `leg-tui` | pass | `TRIAL-TUI-MULTI-TOOL`: two Bash calls completed, the final text, `Outcome: succeeded` |
| The open keyboard | limit | the default font leaves about 17 rows and `leg-tui` asks for 48 by 24. A small font gave 133 columns by 40 rows, and the turn above completed with the keyboard open |
| Interrupt | pass | Ctrl-C during `sleep 600`: leg, bash and sleep were gone within 3 s, the UI stayed, `Outcome: interrupted` |
| Home screen, screen off, forced Doze | pass | `sleep 600` kept running for the 52 s watched, a ticker had no gap over 4 s, and HTTP requests to the internet and to the loopback still worked |
| Force stop and relaunch | pass | no process was left; the earlier turns were there, the stopped turn was `incomplete` and was not sent again |
| Reset | pass | `leg-alpine` was gone. The checksums of the Termux home, the list of Termux packages and the file list of a second guest were the same before and after. A second reset exits with 0, and `verify` exits with 1 |
| Offline, with the cache | pass | the guest and leg were installed, then exit 1, `missing package: bash` |
| Back online | pass | the same guest was finished in 10 s, exit 0 |
| Offline, without the cache | pass | exit 1, `missing artifact: alpine-minirootfs-3.20.3-aarch64.tar.gz` |

The checksums of the reset leave out the shell history and the log of the ticker,
which change by themselves.

## What this run does not show

- **Long background time.** Each window was about a minute. The phone was on its
  cable, and only the battery state was simulated, so the CPU may never have been
  suspended. The Termux wake lock was not tested.
- **Android 12 and later**, where the system can stop child processes of an app.
- **Other devices**, and vendors that stop background apps early.

## The Google Play build

Before the uninstall, the script also ran in the Play build
`googleplay.2026.10.09` on the same phone, with PRoot-Distro 5.3.0 and proot
5.1.107.80. The setup passed in 34 s and the repeat in 6 s, with no workaround,
and one turn with the `write` tool completed. The other items were not run there.

## The update to leg 0.58.0

The sections above are from the run with leg 0.56.13. 0.58.0 is the first release
with `leg-bridge` in the arm64 archive. This run covers the new pin only.

| What | Value |
| --- | --- |
| Date | 2026-12-30 (UTC) |
| Phone | the Pixel 2 above, with the same Termux, and the guest of that run with leg 0.56.13 and one session |
| leg | v0.58.0 `aarch64-unknown-linux-musl`, 6262990 bytes, `4d86e7e3e19838b4ee413eb442dc8808a48381a3e95b653b616a048dc4e6997c` |
| App | a debug build of `android/host` |

| Item | Result | The evidence of the run |
| --- | --- | --- |
| `pair` with the old pin | pass | exit 0, with the warning that the guest has no `leg-bridge` |
| `install` with the old pin | pass | exit 0 in 12 s with the download: `leg 0.58.0`, five binaries `OK`. The digests of the 7 files in the guest home, the session included, were the same before and after, and the pairing file was still there |
| `reset`, then `install` | pass | exit 0 in 13 s with both archives in the cache: `leg 0.58.0`, five binaries `OK` |
| `verify` | pass | exit 0, `leg-bridge: OK` |
| Repeat | pass | exit 0 in 7 s, no step done again |
| `pair` in the new guest | pass | exit 0, no warning |
| `media.search` from the new guest | pass | `ok`, `full`; with `limit` 1 the longest of three videos, 42 s |

## The LegHost app

| What | Value |
| --- | --- |
| Date | 2026-12-30 (UTC+13) |
| Phone | the Pixel 2 above, Android 11 (API 30), with the same Termux and guest |
| Emulator | the `android-36` Google APIs `arm64-v8a` image, Android 16, for what Android 11 does not have |
| App | the debug build of `android/host` of this change |
| Guest | `leg-bridge` of this change, built for `aarch64-unknown-linux-musl` |
| Library | three made videos of 5, 17 and 42 seconds; the phone had no other video |

"Guest" in the third column is the Alpine guest in Termux, paired with
`setup-guest.sh pair`. "adb" is the same `leg-bridge` binary, started from the adb
shell of the device, so that a script could also drive the screen.

| Case | Result | Where | Evidence |
| --- | --- | --- | --- |
| Pairing | pass | phone, guest | `pair` warned about the missing `leg-bridge`, and not after it was added; the code is in a file of mode 600, and the guest sees no `/sdcard` |
| First permission request | pass | phone, adb | the Android question; refused: `denied/user_refused`; asked again and allowed: `ok`, `full` |
| Limited permission | pass | emulator, adb | two of three videos chosen: `ok`, `limited`, and only these two |
| Longest video | pass | phone, both | 42 s, 17 s, 5 s, with all fields; with `limit` 1 `truncated`; the app showed 0 file bytes sent |
| Media export | pass | phone, guest | review, **Allow**, `ok`; the digest in the guest is the digest of the source |
| Unknown id | pass | phone, adb | `asset_not_found` |
| Import | pass | phone, both | equal digests, also for a file of 256 MiB; the call took 18.9 s, about 8 s of them to pick the file |
| Export | pass | phone, both | a video that was exported from the library to the guest and then to a folder kept its digest |
| The review of an export | pass | phone, adb | shown after the folder was picked, with its path (`0-leg-out/inner`); until **Allow** nothing was in the folder |
| Export of 256 MiB | limit | phone, adb | `ok` 9.5 and 12.3 s after the last tap, with an equal digest; in other runs 12 and 13 s were too short: `timeout`, and no file was left |
| Same name again | pass | phone, adb | `duplicate_destination`, without a review; the first file did not change |
| Over 256 MiB | pass | phone, adb | `size_limit` |
| Deny, back, **Cancel** | pass | phone, adb | `user_refused` and `cancelled`; no file in the guest or in the folder, also when a copy of 256 MiB was cancelled in the middle |
| The deadline | pass | phone, adb | `timeout` while the guest still sent its file; no file was left, and the token was `approval_unknown` |
| The guest goes away | pass | phone, both | after SIGTERM `cancelled`; after SIGKILL the screen and the notification were gone and no file was left |
| A refused export provider | pass | phone, adb | the test provider without delete: `invalid_selection`, and it was never asked to create a file |
| A bad import provider | pass | phone, adb | pipe: `ok`; endless: `size_limit`; deleted: `io_failure`; stalled: `timeout` |
| Relaunch | pass | phone, adb | a forced stop ends a running request with `host_crashed`, then `host_unreachable`; after the start the old id is `asset_not_found`, and a new search works |
| Service type | pass | emulator | in the foreground with the type `0x40000000`, `specialUse` |
| First notification request | pass | emulator | shown when the bridge starts the first time |
| Notifications refused | pass | emulator, adb | with the app closed, an export, an import and the first `media.search` were each `picker_unavailable` at once |
| Channel off | pass | emulator, adb | the same for an export and an import, 0.0 s |
| Notification tap | pass | phone, guest; emulator | tap, review, **Allow**, `ok` |

The app showed the review of `files.export` before the folder picker at first. After
that was turned around, these cases ran again on the phone from adb: allow, the same
name, deny, back from the review and from the picker, the test provider, 256 MiB, and
the deadline. The export runs from the guest and on the emulator are from before.

The 122 answers of the adb runs have no `content:`, `file:`, `/data/`, `/storage/` or
`/sdcard` in them.

**Do Not Disturb** was on on the phone and hid the notifications: the request ended in
`timeout`. With **Override Do Not Disturb** for the channel they were shown.

Not shown by these runs: Android 12 to 15, a phone with a large library, and the app in
the background for hours.
