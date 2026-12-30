# leg on Android with Termux and PRoot-Distro

This guide runs `leg` and `leg-tui` on an ARM64 Android device without root. The
released `aarch64-unknown-linux-musl` binaries run in an Alpine guest that
[PRoot-Distro](https://github.com/termux/proot-distro) manages inside the
[Termux](https://termux.dev) terminal.

The path was run on one physical device: a Pixel 2 with Android 11.
[`physical-device-validation.md`](physical-device-validation.md) is the record.
Other devices and Android versions are not tested.

## Android is not iSH

| | Android, this guide | iSH on iOS |
| --- | --- | --- |
| Binaries | `aarch64-unknown-linux-musl` | `i686-unknown-linux-musl` |
| Execution | the device's own CPU and kernel; PRoot translates paths and fakes root | an i386 emulator with its own kernel layer |
| Terminal | the Termux app | the iSH app, or the [native iOS host](../ios/README.md) |
| Guest setup | `android/setup-guest.sh` | `leg guest bootstrap` |
| Native bridge | the [LegHost app](#the-leghost-app) answers `leg-bridge` | the iOS host answers [`leg-bridge`](../docs/capability-bridge.md) |

`leg guest bootstrap` is pinned to the i386 guest and refuses this one. Use the
script of this directory instead.

### What needs the LegHost app

The guest sees its own files and the network. The [LegHost app](#the-leghost-app)
adds the search and the copy of videos, and the import and export of files. It
does not serve photos, music, the share sheet, or any action in another app.

## Install Termux

Install Termux 0.118.3 from F-Droid:
<https://f-droid.org/packages/com.termux/>. The record has the SHA-256 of the
APK. The Termux project recommends F-Droid or its GitHub builds over Google Play.
This guide uses F-Droid because its APK has a private signing key, while the
GitHub builds are signed with a shared test key. The APK also has a fixed public
URL and needs no Google account. It targets Android SDK 28, so Android lets it run
the programs it downloads.

- **Play Protect** may block the install with "Unsafe app blocked", because the
  app was built for an older Android version. To go on, tap **More details**,
  then **Install anyway**. That allows this one app; leave Play Protect on.
- **The Google Play build** (`googleplay.2026.10.09`) also passed the setup, with
  no workaround. Its versions change with the store, so it is not the reference.
- Termux builds from different sources have different signing keys. To change the
  source, uninstall Termux first, which **deletes everything in it**.

## Set up the guest

The first setup needs the network and about 130 MB of storage on top of Termux. In Termux:

```bash
curl -fLO https://raw.githubusercontent.com/SHUKE-LABS/leg/main/android/setup-guest.sh
bash setup-guest.sh install
```

| Host | What comes from it |
| --- | --- |
| a Termux package mirror | PRoot-Distro and its dependencies |
| `dl-cdn.alpinelinux.org` | the Alpine 3.20.3 image, and bash for the guest |
| `github.com` | the leg release archive |

The script pins the Alpine image and the leg archive by SHA-256 and stops when a
file differs. Bash and the Termux packages are not pinned: they come from their
signed repositories. The script first lists the Termux packages it adds or
upgrades. When an upgraded package has a new configuration file, yours stays.

`install` can run again at any time. It skips the finished steps, finishes an
interrupted setup and ends with `verify`, which checks the architecture, the
Alpine release, both digests, the binaries, `leg --version` and bash.

### Offline

The two downloads stay in `~/.cache/leg-android`. Without the network, a complete
guest still passes `install`, and a new guest gets as far as the cache allows.
The last error line then names what is missing:

| Line starts with | Missing |
| --- | --- |
| `error: missing package: proot-distro` | the Termux package |
| `error: missing artifact: <file>` | the Alpine image or the leg archive |
| `error: missing package: bash` | the Alpine package in the guest |

Connect and run `install` again.

### Reset

```bash
bash setup-guest.sh reset
```

This deletes the guest `leg-alpine` with **everything in it**, your sessions and
workspaces included. The Termux home, the Termux packages, other PRoot-Distro
guests and the downloads stay.

## Use leg

```bash
proot-distro login --isolated leg-alpine
```

Then set the provider and start `leg` or `leg-tui` as the
[main README](../README.md#usage) says.

- **Keep `--isolated`.** Without it, PRoot-Distro shows the guest the Termux home,
  the Android system directories and, when Termux has the permission, the shared
  storage. The Bash tool of leg could then change those files.
- **Isolation is not a security boundary.** PRoot runs the guest with the Android
  user and the network access of Termux.
- **The screen.** `leg-tui` needs 48 columns by 24 rows. With the default font on
  the Pixel 2, the open keyboard leaves too few rows. Pinch the terminal to make
  the font smaller, or hide the keyboard.
- **Interrupt.** Tap `CTRL` in the extra keys row, then `c`.

## The LegHost app

LegHost is a small Android app that answers `leg-bridge` in the guest. The
[contract](../docs/capability-bridge.md#android) has the requests, the results and
the reasons. The app was run on Android 11 and Android 16; it installs on Android
11 and later.

### Build and install

There is no release of the app. Build it with JDK 17 or 21 and the Android SDK:

```bash
cd android/host
ANDROID_HOME=<sdk> ./gradlew :app:assembleDebug
adb install app/build/outputs/apk/debug/app-debug.apk
```

The first build downloads Gradle, checked by its SHA-256, and the Android Gradle
plugin. The APK has the debug key of your computer. An APK from another computer
cannot update it: uninstall the app first.

### Pair the guest

1. Open LegHost and tap **Start the bridge**. Allow the notifications.
2. Tap **Copy the code**.
3. In Termux, run `bash setup-guest.sh pair`, paste the code, and press Enter. The
   code is not shown.
4. Log in to the guest again. The variable `LEG_BRIDGE_HOST_PAIRING` is set in a
   login shell only.

The leg version that `setup-guest.sh` pins has no `leg-bridge` yet
([#453](https://github.com/SHUKE-LABS/leg/issues/453)), and `pair` warns about it.
Download `leg-<version>-aarch64-unknown-linux-musl.tar.gz` of a
[release](https://github.com/SHUKE-LABS/leg/releases) after 0.57.0, and add it:

```bash
proot-distro login --isolated leg-alpine -- \
  tar xzof - -C /usr/local/bin leg-bridge < leg-<version>-aarch64-unknown-linux-musl.tar.gz
```

Test it in the guest. The longest video of the device comes first:

```bash
echo '{"version":1,"request_id":"r-1","capability":"media.search","timeout_ms":30000,"input":{"filter":{"media_type":"video"},"sort":"duration_desc","limit":1}}' | leg-bridge
```

`bash setup-guest.sh unpair` removes the code from the guest. **Make a new code** in
the app refuses every guest that has the old one. Copy the code only into your
guest: a program that has it can ask for your videos. It stays on the clipboard after
the paste, so copy something else.

### Permissions

| Permission | What it is for |
| --- | --- |
| `INTERNET` | the socket on 127.0.0.1. The app opens no other connection |
| `FOREGROUND_SERVICE`, `FOREGROUND_SERVICE_SPECIAL_USE` | the bridge goes on while Termux is on the screen |
| `POST_NOTIFICATIONS`, Android 13 and later | a request can ask for your answer. The app asks when the bridge starts |
| `READ_EXTERNAL_STORAGE`, up to Android 12 | the videos. The app asks at the first `media.search` |
| `READ_MEDIA_VIDEO`, Android 13 and later | the same |
| `READ_MEDIA_VISUAL_USER_SELECTED`, Android 14 and later | **Allow limited access**: only the videos you choose |

Files need no permission: the app gets what you pick in the Android picker. The app
does not ask for `MANAGE_EXTERNAL_STORAGE`, and it does not need root.

### The endpoint

The app listens on 127.0.0.1, on the port in the pairing code. The port is random
and stays the same until you make a new code. Both sides prove the secret of the
code, so another app on the device cannot send requests or pose as LegHost. The
guest keeps the code in `/root/.config/leg/bridge-pairing` with the mode `0600`.

### Limits

- **A request has at most 30 seconds**, with your answer and the copy. Ask with
  `"timeout_ms":30000`. A request that ends leaves no file, and the agent has to
  ask again.
- **A file has at most 256 MiB**, but a file of that size may not fit in the 30
  seconds. On the Pixel 2 the copy of 256 MiB into the guest took about 11 seconds
  after the pick. The copy to a folder took 9.5 and 12.3 seconds in two runs, and
  longer in others, which then ended in `timeout`.
- **LegHost can open a screen only while it is on the screen itself.** Else it posts
  a notification, and you tap it. With the notifications or the channel "Requests
  of the guest" off, such a request ends at once with `picker_unavailable`. This
  reason also covers a confirmation and a permission request, not only a picker.
- **Do Not Disturb** hides the notification, and Android does not tell the app. The
  request then ends in `timeout`. The app warns while Do Not Disturb is on; turn on
  **Override Do Not Disturb** for the channel to always see a request.
- **The export folder** must be on the storage of the device. Android does not offer
  its top level or the Download folder itself, but it offers folders inside
  Download. An existing file is never replaced.
- **The location in a video** is not copied: Android removes it, as the app does not
  ask for the location permission.
- **The bridge does not start by itself** after a restart of the device or a stop of
  the app; until you start it, `leg-bridge` answers `host_unreachable`. The ids of a
  search end with the app, so search again.
- **Android can stop the app** at any time. During an export this can leave a file
  `<name>.<random>.part` in the folder; delete it by hand.

## When Android stops Termux

Termux shows a notification while a session is open: it is a foreground service.
On the test device a running tool went on with the screen off and in forced Doze
for the short time of the test. This is **not** a promise of background work.
Android can stop Termux at any time, and some vendors do so early. Since Android
12 the system can also stop child processes of an app; that is not tested here.

When Termux is stopped, the running turn and its tools end. The history stays.
After a relaunch, `leg-tui` shows that turn as `incomplete` and does not send it
again.

## Device checklist

Run this on a device to check a change of the script, of a pin or of Termux.
**It deletes the guest.** Start with a new Termux install.

1. **Offline, nothing installed.** Turn the network off and run `install`. It
   exits with 1 and names `proot-distro`.
2. **First install.** Turn the network on and run `install`. It exits with 0 and
   every check says `ok` or `OK`.
3. **Repeat.** Run `install` again. It downloads nothing and exits with 0.
4. **A turn.** Copy `companions/trials/fake_provider.py` to the Termux home. Start
   it and give its settings to the guest. The two settings left out are a hook
   that is outside the guest and a limit on the tool rounds:

   ```bash
   python3 -u fake_provider.py --scenario trial --port 8765 > fixture.log 2>&1 &
   sleep 2
   sed -n '/^Bash/,/^PowerShell/p' fixture.log | grep '^export' \
     | grep -v -e PRETOOL_HOOK -e MAX_TOOL_ROUNDS \
     | proot-distro login --isolated leg-alpine -- sh -c 'cat > /root/trial.env'
   proot-distro login --isolated leg-alpine -- \
     bash -lc 'mkdir -p /root/work; cd /root/work; . /root/trial.env; leg-tui'
   ```

   Send `TRIAL-TUI-MULTI-TOOL`. Two Bash calls complete and the turn ends with
   `Outcome: succeeded`.
5. **Interrupt.** Send `TRIAL-STOP`, wait for the running `sleep 600`, and press
   Ctrl-C. The turn shows `interrupted`, and `ps` in a second Termux session
   shows no `sleep`.
6. **Background.** Send `TRIAL-STOP` again, go to the home screen and turn the
   screen off for a minute. The tool is still running, or the relaunch in the
   next step shows what was kept.
7. **Stop and relaunch.** Use **Force stop** in the Android settings of Termux.
   Open Termux, start the fixture and `leg-tui` again, and open the session. The
   earlier turns are there and the stopped one is `incomplete`.
8. **Reset.** Put a file in the Termux home and run `reset`. The guest is gone, the
   file and the downloads are there, and `verify` exits with 1.
9. **Offline, with the cache.** Turn the network off and run `install`. It installs
   the guest and leg, then names `bash`. Turn the network on and run it again: it
   exits with 0.
10. **Offline, without the cache.** Run `reset`, delete `~/.cache/leg-android`,
    turn the network off and run `install`. It names the Alpine image.

`bash android/tests/setup-guest-test.sh` checks the same paths of the script with
stand-ins for the Termux commands. It needs no device, and CI runs it.

### The LegHost app

Run this for a change of the app or of the transport. CI builds the app and runs
its unit tests and lint, but no device test. `:testprovider:assembleDebug` builds
an app with a file provider that misbehaves, for step 7; it is only for this test.

1. **First permission request.** Run the search above and refuse: `user_refused`.
   Run it again and allow: `ok`, `full`, the longest video first, and the app still
   shows 0 file bytes sent.
2. **Export a video.** Call `media.export` with an id, then again with the token.
   Check the review, tap **Allow**, and compare the SHA-256 with the source. An
   unknown id is `asset_not_found`.
3. **Import and export a file.** The review of the export comes after the folder
   picker and names the picked folder. Compare the digests. Export the same name
   again: `duplicate_destination`.
4. **Refuse and cancel.** Tap **Deny**, and go back from the review and from the
   picker. No file is in the guest or in the folder.
5. **The guest goes away.** Kill `leg-bridge` while a screen is open. The screen
   closes and no file is left.
6. **Too large, too late.** Import a file over 256 MiB: `size_limit`. Let a request
   run out during an export: `timeout`, and no `.part` file is left.
7. **A bad provider.** Pick the folder of the test provider: `invalid_selection`.
   Pick its files `gone` and `stalled`: `io_failure` and `timeout`.
8. **Relaunch.** Force stop the app: `host_unreachable`. Start it again and use the
   old id: `asset_not_found`.
9. **Android 14 or later.** Refuse the notifications and leave the app: a request
   with a screen is `picker_unavailable` at once. Allow them, turn the channel off:
   the same. Turn it on, tap the notification and allow. Choose
   **Allow limited access** for the videos: `limited`.
