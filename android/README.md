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
| Native bridge | none yet | the iOS host answers [`leg-bridge`](../docs/capability-bridge.md) |

`leg guest bootstrap` is pinned to the i386 guest and refuses this one. Use the
script of this directory instead.

### What needs the Android native bridge

The guest sees its own files and the network. These need a native Android host
that answers `leg-bridge`, which does not exist yet
([#261](https://github.com/SHUKE-LABS/leg/issues/261)):

- search and export of the photos and videos on the device;
- import and export of files through the Android file picker;
- the share sheet, and any action in another app.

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
