# Third party notices for the Leg iOS host

Everything under `ios/` is licensed under the GNU General Public License,
version 3 (see `LICENSE`), because it embeds and adapts iSH. This directory is
separate from the proprietary desktop code in the rest of the repository: no
proprietary leg source is compiled or linked into the iOS host.

## iSH

- Upstream: https://github.com/ish-app/ish
- Vendored revision: `de5ab2c4b1039551203c1106e75f715cd917544b`
- Vendored path: `vendor/ish` (the upstream tree at that commit, plus the
  added `ISH_REVISION` marker and the local changes listed in
  `vendor/ish/LOCAL_CHANGES.md`)
- License: GPLv3, plus the additional terms in `LICENSE.IOS`. Contributions
  made upstream after commit `0e3a4144f93135c4fd618c8397d2cfd87194f69f` are
  additionally licensed under GPLv2; see `vendor/ish/LICENSE.md` for the full
  statement and the list of authors who agreed to the relicensing.

The vendored tree is copied from upstream at the pinned revision, so the
commit above identifies the exact material in this directory.

### Local changes

`vendor/ish/LOCAL_CHANGES.md` lists every change to the upstream tree with its
reason: the `ISH_REVISION` marker, instructions of the emulator, the socket of
the capability bridge, and fixes to the kernel and the file systems.

### Omitted upstream material

The upstream repository references three git submodules that are not vendored
here, because the iOS host does not build or link them:

- `deps/libapps` (iSH's file provider app extensions)
- `deps/linux` (the Linux kernel build used by iSH's alternative
  user-mode-linux runtime)

The iOS host builds the same runtime as upstream's `kernel=ish` meson
configuration, which uses none of them.

### Vendored libarchive

- Upstream: https://github.com/libarchive/libarchive
- Vendored revision: `fc6563f5130d8a7ee1fc27c0e55baef35119f26c` (libarchive
  3.4.3)
- Vendored path: `vendor/ish/deps/libarchive`
- License: BSD 2-Clause (`vendor/ish/deps/libarchive/LICENSE`)

The iOS SDK has no libarchive, and the guest root importer
(`vendor/ish/tools/fakefs.c`) needs one to read the pinned archives, so the
same submodule upstream vendors is vendored here. The upstream tree is copied
without its test suite and CMake build files. `vendor/ish/deps/libarchive/config.h`
is added by this host: it includes iSH's generated libarchive configuration and
turns the xar formats off, because xar needs libxml2, which iOS does not
have. The guest root importer only reads and writes tar archives.

### hterm

- Upstream: https://github.com/ish-app/libapps (the `hterm` submodule)
- Vendored build: `hterm/bin/mkdist` output (`hterm_all.js`) from
  `ish-app/libapps@b8cacae35e5b11d64bb736a053921c16ca7faf9e`
- Vendored path: `vendor/ish/app/terminal`
- License: MIT (`vendor/ish/app/terminal/hterm_all.js` carries the notice)

The terminal page (`term.html`, `term.js`, `term.css`) comes from the vendored
iSH app tree. `hterm_all.js` is a build artifact that upstream does not commit,
so it is built from the pinned libapps revision and vendored here. The host
writes the guest output into hterm and reads the guest input from it; no iSH
app code is compiled or linked.

## Guest programs

The app carries one pinned bundle with the programs `leg`, `leg-tui`,
`leg-web`, `leg-ui-supervisor` and `leg-bridge`. They are built from the source at the tag
of the pinned release and run inside the emulated guest as separate programs.
`GuestNotices/leg-THIRD_PARTY_NOTICES.txt` in the app lists the Rust crates in
them with their license texts. `ios/scripts/archive-release.sh` generates that
file from the pinned tag; a development build does not carry it.

## Alpine Linux packages

The guest root is the unmodified Alpine Linux 3.20.3 mini root filesystem for
x86. LegHost adds a `/usr/local/bin/bash` script that runs `/bin/busybox sh`.
The root holds these packages. The build recipe of a package, with the address
and the checksum of its source, is
`https://git.alpinelinux.org/aports/tree/main/<origin>?id=<commit>`.

| Package | Version | License | Origin | aports commit |
| --- | --- | --- | --- | --- |
| alpine-baselayout | 3.6.5-r0 | GPL-2.0-only | alpine-baselayout | `66187892e05b03a41d08e9acabd19b7576a1c875` |
| alpine-baselayout-data | 3.6.5-r0 | GPL-2.0-only | alpine-baselayout | `66187892e05b03a41d08e9acabd19b7576a1c875` |
| alpine-keys | 2.4-r1 | MIT | alpine-keys | `aab68f8c9ab434a46710de8e12fb3206e2930a59` |
| apk-tools | 2.14.4-r0 | GPL-2.0-only | apk-tools | `d435c805af8af4171438da3ec3429c094aac4c6e` |
| busybox | 1.36.1-r29 | GPL-2.0-only | busybox | `1747c01fb96905f101c25609011589d28e01cbb8` |
| busybox-binsh | 1.36.1-r29 | GPL-2.0-only | busybox | `1747c01fb96905f101c25609011589d28e01cbb8` |
| ca-certificates-bundle | 20240705-r0 | MPL-2.0 AND MIT | ca-certificates | `5d17fc7e5ae113319f201d781607ffe4bee95b61` |
| libcrypto3 | 3.3.2-r0 | Apache-2.0 | openssl | `f81b26d0708cf0a8149e2caf8e5bc3e7fda1225b` |
| libssl3 | 3.3.2-r0 | Apache-2.0 | openssl | `f81b26d0708cf0a8149e2caf8e5bc3e7fda1225b` |
| musl | 1.2.5-r0 | MIT | musl | `4fe5bdbe47b100daa6380f81c4c8ea3f99b61362` |
| musl-utils | 1.2.5-r0 | MIT AND BSD-2-Clause AND GPL-2.0-or-later | musl | `4fe5bdbe47b100daa6380f81c4c8ea3f99b61362` |
| scanelf | 1.3.7-r2 | GPL-2.0-only | pax-utils | `e65a4f2d0470e70d862ef2b5c412ecf2cb9ad0a6` |
| ssl_client | 1.36.1-r29 | GPL-2.0-only | busybox | `1747c01fb96905f101c25609011589d28e01cbb8` |
| zlib | 1.3.1-r1 | Zlib | zlib | `fad2d175bd85eb4c5566765375392a7394dfbcf2` |

`ALPINE_LICENSES.txt` holds the license texts and the copyright notices.

## Source offer

The complete source of this app, iSH with the local changes and the build
scripts included, is at https://github.com/SHUKE-LABS/leg under `ios/`, at the
commit named in the record of the release.

For the GPL programs in the app and in the guest root, SHUKE LABS offers for at
least three years after it last distributed this version to give anyone, for no
more than the cost of performing the distribution, a complete machine-readable
copy of the corresponding source. Write to dev@shukelabs.com and name the app
version and the build number from the About screen.

## Runtime build

`scripts/build-ish-runtime.sh` builds the vendored runtime with the stock
Xcode clang. The vDSO (`vendor/ish/vdso`) is an i386 ELF shared object and
needs an ELF-capable linker (`ld.lld`, or the `rust-lld` shipped with a rustup
toolchain); that is a build-host prerequisite, not vendored material. The same
script builds the vendored libarchive into `libarchive.a`, which the app links
next to the runtime.
