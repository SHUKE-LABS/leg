# Physical device validation

The record of one run of the [Android guide](README.md) on a physical phone. It
names no serial number, no account and no local path.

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
