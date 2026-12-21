# fah-cachyos-client

An Arch Linux / CachyOS package for the [Folding@home](https://foldingathome.org/)
v8 client, `fah-client`. It builds from Folding@home's official source and
replaces the AUR `foldingathome` package (`provides`/`conflicts`).

Current version: **8.5.6.1** (package release 1). This is not a
Folding@home release: it is this package's name for a snapshot of
Folding@home's unreleased development version, which reports itself as
8.5.7. See [8.5.6.1: a snapshot of upstream master](#8561-a-snapshot-of-upstream-master).

This package is not uploaded to the AUR. Up to 8.5.6-5 it built the same two
commits as the AUR's `foldingathome`; 8.5.6.1 builds newer ones. It is for
building from source here, with three more differences: it builds against
OpenSSL 3 (cbang does not compile against Arch's OpenSSL 4 yet, see
[Notes on the build](#notes-on-the-build)), it creates its user and folders
with sysusers.d and tmpfiles.d, and it keeps `/var/lib/fah-client` private
(`0750`). The tray works with either package: it depends on
`foldingathome`, which this package provides.

## Sources

The PKGBUILD downloads only two things, both pinned to a commit and checked
against a checksum:

| Source | Commit | Release tag |
| --- | --- | --- |
| [cauldrondevelopmentllc/cbang](https://github.com/cauldrondevelopmentllc/cbang) (C++ library the client is built on) | `0a1395931f7edd234037affa2b563aa3daee9c7e` | none (on `master`) |
| [foldingathome/fah-client-bastet](https://github.com/foldingathome/fah-client-bastet) (the client) | `7c4363ae7981ece320047e26200fc244442a91bf` | none (head of `master`) |

Everything else the package installs is in this directory: the sysusers.d
and tmpfiles.d files and `fah-client.install` (messages only).

For a `#commit=` git source, makepkg's checksum is the sha256 of
`git archive` of that commit. You can reproduce the two values from any clone:

```bash
git -C cbang -c core.abbrev=no archive --format tar 0a1395931f7edd234037affa2b563aa3daee9c7e | sha256sum
```

```bash
git -C fah-client-bastet -c core.abbrev=no archive --format tar 7c4363ae7981ece320047e26200fc244442a91bf | sha256sum
```

The same method gives the values in the AUR `foldingathome` 8.5.6 PKGBUILD
for the 8.5.6 release commits, which were computed independently.

## 8.5.6.1: a snapshot of upstream master

**What it is.** Folding@home has fixed the problems below on its `master`
branch, but has not released them yet. 8.5.6.1 builds that `master`. The
version number is this package's own: upstream's `master` already calls
itself 8.5.7 (`fah-client --version` and Web Control show 8.5.7), and that
is left alone. 8.5.6.1 sorts after 8.5.6 and before 8.5.7, so pacman treats
it as an upgrade from 8.5.6 and the real 8.5.7 as an upgrade from it. pacman's
`vercmp` prints 1 when the first version is newer and -1 when it is older:

| Command | Prints |
| --- | --- |
| `vercmp 8.5.6.1 8.5.6` | `1` |
| `vercmp 8.5.6.1 8.5.7` | `-1` |
| `vercmp 8.5.6.1-1 8.5.6-5` | `1` |
| `vercmp 8.5.6.1-1 8.5.7-1` | `-1` |

**The commits.**

- fah-client-bastet `7c4363ae7981ece320047e26200fc244442a91bf`, "Fix credit
  migration in macOS install scripts (#466)", 2026-10-18. This was the head
  of `master` on 2026-12-09, 47 commits after `v8.5.6`. Its `CHANGELOG.md`
  lists them under `## v8.5.7`.
- cbang `0a1395931f7edd234037affa2b563aa3daee9c7e`, "Don't allow Windows
  path separator to escape FileHandler root on Windows", 2026-10-18.
  Upstream records which cbang a release was built with (the `bastet-v…`
  tag), but not for `master`: its README builds `master` against cbang's
  `master`. This is the newest commit on cbang's `master` when the client
  commit above was made (by commit date). cbang's `master` has moved on
  since (to `8c9468c1`, 2026-12-03), but those 26 commits (23 without
  merges) are left out. No client commit has been made against them yet,
  and some of them change behaviour the client relies on: bzip2 and LZ4
  decompression (used for cores and work units) now fail on data they used
  to accept, and the event loop the client's networking runs on was
  changed.

**Why.** Two of the fixes matter most on laptops that sleep a lot,
especially ones with hybrid graphics:

- A work unit that stays after Dump, or a core that keeps running after
  Pause (upstream issue
  [#448](https://github.com/FoldingAtHome/fah-client-bastet/issues/448),
  fixed in commit `28657d5`). 8.5.6 asks the core to stop and kills it a
  minute later, but only if the reason for stopping still holds then: Fold
  within that minute leaves a hung core in place until the next Pause.
  Time spent asleep counts towards the minute, and a killed core's work
  unit is dumped. 8.5.7 always kills it, does not count time asleep, lets
  the killed work unit carry on from its last checkpoint instead of dumping
  it, and restarts a core that stops making progress (after 10 minutes to
  an hour, depending on the work unit).
- Fold doing nothing. 8.5.6 asks for no work at all, not even for the CPU,
  while a GPU that is ticked in Web Control cannot be used, until the
  client restarts. On a laptop that can happen when the client starts
  before the NVIDIA driver is ready. 8.5.7 waits for GPUs only until it has
  looked for them once, and keeps looking for 5 minutes after it starts
  (commits `dd72b90`, `1522670` and `057a01f`).

**What else changes.** From upstream's `CHANGELOG.md`, the changes you may
notice:

- Web Control must come from an `https://` Folding@home address
  (`https://v8-5.foldingathome.org/` is), or from the client's own port
  (`http://127.0.0.1:7396`, `http://localhost:7396`). `http://` copies of
  Web Control and pages on other local ports are refused, and the client
  logs `Access denied by Origin`. Programs that send no `Origin` header,
  such as the tray, `fahctl` and the tray's battery check, are not
  affected. To allow another address, list it in `allowed-origins` in
  `/etc/fah-client/config.xml`.
- Connections from IPv6 addresses other than the computer's own (`::1`)
  are refused unless `allow` lists them.
- The client checks the certificate and host name of every server it
  connects to.
- Settings and Fold/Pause/Finish commands that carry an unreadable time,
  or one more than 65 minutes in the future (a browser with a wrong clock),
  are ignored. Commands without a time, like the tray's, are not affected.
- `client.db` (which holds the client's private key) becomes readable by
  the `fah-client` user only.
- The new group setting `pin_to_perf_cores` is off unless you turn it on.

GPU IDs keep their 8.5.6 form (`gpu:01:00:00`) on a computer with one PCI
domain, so GPUs ticked under 8.5.6 stay ticked.

**Tested here** (in an Arch chroot, with the real client and Folding@home's
servers, without an account): building in a folder that still held an
8.5.6-5 build; upgrading from 8.5.6-5 with a work unit in progress (8.5.7
carried on with it, kept the client's identity and settings, and set
`client.db` to `0600`); Web Control at `https://v8-5.foldingathome.org/` in
Chromium; `fahctl`; the tray's live tests; the tray's battery check and its
network-online drop-in; sysusers.d and tmpfiles.d; and going back to
8.5.6-5 (below). The two problems above, with the same steps on both
versions (a stopped core stands in for a hung one):

| Steps | 8.5.6 | 8.5.6.1 |
| --- | --- | --- |
| Core stopped; Pause; Fold 20 s later | Core not killed: still there 107 s after Fold; the next Pause killed it and dumped the work unit | Core killed 61 s after Pause; the work unit carried on from its checkpoint |
| Core stopped; Pause; Dump | Dumped 58 s after Dump | Dumped 61 s after Dump |
| Unusable GPU ticked when the client starts; Fold | No work unit 90 s after Fold | CPU work unit 3 s after Fold |
| Unusable GPU ticked while running; Fold | No work unit 72 s after Fold | CPU work unit 3 s after Fold |

A hung core still holds a dump for about a minute in 8.5.6.1; what changes
is that it is always killed. Not tested: a real suspend, a real GPU, and a
core that stops making progress while folding (for these work units the
client waits an hour before it restarts one).

**Going back to 8.5.6.** This is safe: the database format did not change,
and 8.5.6 carried on with a work unit that 8.5.7 had been running, with the
same identity and settings. In the folder you cloned, build the 8.5.6-5
PKGBUILD, with the one other file that has changed since, and put the
current ones back afterwards. `-C` starts from a clean `src/` folder; the
8.5.6-5 PKGBUILD does not clean it itself:

```bash
git checkout eacebf4 -- client/PKGBUILD client/fah-client.sysusers
```

```bash
cd client
```

```bash
makepkg -Csi
```

```bash
git checkout HEAD -- PKGBUILD fah-client.sysusers
```

pacman says `downgrading package fah-cachyos-client (8.5.6.1-2 =>
8.5.6-5)`. Then `sudo systemctl try-restart fah-client`. The next
`makepkg -si` of the current PKGBUILD upgrades again.

**If the download fails.** cbang's `master` history has been rewritten in
the past (the commits tagged `bastet-v8.5.6` and earlier are no longer on
it). If that happens again, the pinned cbang commit may no longer be
downloadable, and makepkg stops at "Retrieving sources" or "Extracting
sources" saying it cannot find the commit. It never builds something else:
the checksum would not match. Switch to the release once there is one (next
section).

### Going back to release tags

When upstream releases 8.5.7, both repositories get tags: `v8.5.7` in
fah-client-bastet and `bastet-v8.5.7` in cbang. Then follow
[Bumping to a new Folding@home release](#bumping-to-a-new-foldinghome-release)
as usual, plus:

- Set `pkgver=8.5.7` and `pkgrel=1`. pacman upgrades from 8.5.6.1, since
  8.5.7 sorts after it.
- Delete `_upstream_version` and make `check()` compare against `$pkgver`
  again.
- Remove the 8.5.6.1 paragraphs from the PKGBUILD's header and above
  `_cbang_commit`, and this section.
- Read what changed between the commits pinned here and the release
  commits (`git log --stat 7c4363ae..v8.5.7` and, in cbang,
  `git log --stat 0a139593..bastet-v8.5.7`), as for any release.

### What is not built from source

`fah-client` is only the manager. The science itself runs in **FahCore**
binaries that the client downloads at run time from Folding@home's servers
into `/var/lib/fah-client/cores/`. They are prebuilt and closed-source.
Before unpacking a core, the client checks its SHA-256 and Folding@home's
certificate signature (`Core::downloadResponse` in `src/fah/client/Core.cpp`).
This package cannot change that. It only makes the client itself
auditable.

## What gets installed where

| Path | What |
| --- | --- |
| `/usr/bin/fah-client` | The client, built from `fah-client-bastet` with `cbang` linked statically |
| `/usr/bin/fahctl` | Upstream's `scripts/fahctl`, a command-line remote (`fahctl fold`, `pause`, `finish`, `state`, `groups`) |
| `/usr/lib/systemd/system/fah-client.service` | Upstream's `install/lin/fah-client.service`, unchanged. Runs as `fah-client`. |
| `/usr/share/polkit-1/rules.d/10-fah-client.rules` | Upstream's `install/lin/10-fah-client.rules`. Lets `fah-client` block sleep while folding. |
| `/usr/lib/sysusers.d/fah-client.conf` | Creates the `fah-client` system user and group, and adds the user to `video` and `render` |
| `/usr/lib/tmpfiles.d/fah-client.conf` | Makes `fah-client` the owner of `/var/lib/fah-client` and `/var/log/fah-client` |
| `/etc/fah-client/config.xml` | `<config/>`. A pacman `backup` file, so your edits survive upgrades. |
| `/var/lib/fah-client/` | Working directory: `client.db` (settings and the client's private key), work units, cores |
| `/var/log/fah-client/` | `log.txt` and rotated logs |
| `/usr/share/doc/fah-cachyos-client/` | Upstream `README.md` and `CHANGELOG.md` |
| `/usr/share/licenses/fah-cachyos-client/` | License texts of fah-client, cbang, and the libraries cbang compiles into the binary (boost, libevent, re2, readerwriterqueue) |

Ownership:

- The user and group come from **sysusers.d**, and directory ownership from
  **tmpfiles.d**. pacman's systemd hooks apply both on install and upgrade.
  There is no `useradd` or `chown` in an install script.
- `/var/lib/fah-client` is in the package as `root:root 0750` and
  `/var/log/fah-client` as `root:root 0755`. tmpfiles.d then hands both to
  `fah-client` with the same modes, and pacman leaves that owner alone on
  upgrades. `pacman -Qkk fah-cachyos-client` will report a UID/GID mismatch
  on those two directories. That is expected.
- `0750` keeps other users out of `/var/lib/fah-client`, which holds
  `client.db` with the client's private key. Logs stay readable to everyone.
- Upgrading from a package that shipped `/var/lib/fah-client` as `0755` prints
  `directory permissions differ ... filesystem: 755 package: 750` once.
  tmpfiles.d then sets `0750`, and later upgrades are silent.
- `/etc/fah-client` and `config.xml` stay `root:root`, `0644`. Upstream's
  Debian package hands them to `fah-client`, but the client only reads
  `config.xml` and never writes it. Settings changed in the web UI go to
  `client.db`. The service's `ProtectSystem=full` makes `/etc` read-only to
  it anyway.

`fah-client.install` only prints messages. It does **not** enable or start the
service.

## Build and install

You need `base-devel` and `git`. makepkg installs everything else that is
missing.

```bash
cd client
```

```bash
makepkg -si
```

`-s` installs the dependencies (`scons` to build, `python` and
`python-websocket-client` for `fahctl`). `-i` installs the built package.

Then start the client, now and at every boot:

```bash
sudo systemctl enable --now fah-client
```

`enable` is what makes it start at boot, whether or not the tray runs. The
tray's settings window (Settings… in its menu) has "Start folding at boot"
to change that later.

Open <https://v8-5.foldingathome.org/> in a browser on the same machine to
sign in and configure folding. `fahctl` works too:

```bash
fahctl state
```

Right after the service starts, `fahctl` may say "Connection refused" for a
second or two. `systemctl start` returns as soon as the program is launched,
and the client only starts listening on port 7396 once it has opened its
database and loaded its settings. Try again a moment later.

### GPU folding

GPU folding needs an OpenCL driver (the `opencl-driver` optional dependency)
plus the OpenCL loader `ocl-icd`. The client `dlopen`s `libOpenCL.so.1`, and
`opencl-nvidia` does not pull the loader in. On NVIDIA:

```bash
sudo pacman -S --needed opencl-nvidia ocl-icd
```

CUDA needs nothing extra: `libcuda.so` comes with `nvidia-utils`. The
`fah-client` user is already in the `video` and `render` groups, so it can
open the GPU device nodes. Restart the client after installing the driver.

### Notes on the build

- `build()` runs the same scons build as the AUR package:
  `scons -C cbang`, then `scons -C fah-client-bastet` with
  `CBANG_HOME` pointing at cbang.
- cbang's SConstruct uses its own release flags (`-O3`, PIE,
  `-fstack-protector-strong`, `_FORTIFY_SOURCE=2`, full RELRO, `--as-needed`,
  stripped at link time). Your `makepkg.conf` `CFLAGS`/`LDFLAGS` (including
  CachyOS's `-march`) are not used. The client is not where the compute
  happens (the FahCores are), so this only affects the manager process.
- **OpenSSL 3, not 4.** Arch's `openssl` package is now OpenSSL 4, and cbang
  does not compile against it: OpenSSL 4's X509 getters return `const`
  pointers. The pinned cbang commit has this problem (three of its OpenSSL
  files fail to compile against OpenSSL 4.1), and so does cbang's master as
  of December 2026.
  `build()` therefore points cbang at Arch's `openssl-3` package (3.5 LTS)
  through `OPENSSL_INCLUDE`/`OPENSSL_LIBPATH`, and the package depends on
  `openssl-3`. When a future cbang release builds against OpenSSL 4, drop
  those two lines and switch the dependency back to `openssl`.
- **Bundled libevent and re2.** cbang picks up some optional libraries from
  whatever is installed on the build machine. With system `libevent` and `re2`
  both present (common on desktops), it links the system `libre2.so`
  dynamically, which is probably why the AUR package depends on `re2`.
  `build()` passes `force_local="libevent re2"` so cbang always uses its
  bundled copies, linked statically. Everything else (zlib, bzip2, lz4, expat,
  sqlite, OpenSSL, libsystemd) comes from the system libraries in `depends`.
- **`prepare()`** runs `git clean` in both source trees. makepkg keeps
  `src/` between builds, and scons keeps its state there; state from a
  build of other commits made the first 8.5.6.1 build fail in a folder
  that had built 8.5.6.
- **`check()`** fails the build if:
  - `fah-client --version` does not print `_upstream_version` (8.5.7 for
    8.5.6.1; for a release it is the same as `pkgver`),
  - `fahctl --help` cannot import `websocket`, or
  - the binary needs a shared library that `depends` does not cover. This
    guards against libraries that cbang finds on your machine.

  Don't skip it with `--nocheck`.

### Battery handling and Web Control at boot

Up to 8.5.6-4 this package also stopped the client on battery and started it
after the network was up. Since 8.5.6-5 both come with the tray package
instead (`fah-cachyos-tray` here, `fah-tray` in the AUR), so that they also
work with the AUR's `foldingathome`. See
[tray/README.md](../tray/README.md#battery-and-network-extras).

### Migrating from the AUR `foldingathome` package

You don't have to: the tray works with the AUR package too. If you switch,
`makepkg -si` offers to remove `foldingathome`. Then:

- Removing the AUR package deletes the `fah-client` user. This package makes
  it again with the same number (UID), the one that owns
  `/var/lib/fah-client`, so the client can still open its files.
- `/var/lib/fah-client` (your identity, settings and work units) is not
  touched.
- If you had edited `/etc/fah-client/config.xml`, pacman saves your copy as
  `/etc/fah-client/config.xml.pacsave` and installs a fresh `<config/>`.
  Move your copy back:

  ```bash
  sudo mv /etc/fah-client/config.xml.pacsave /etc/fah-client/config.xml
  ```

- The AUR package `chown`ed `/etc/fah-client` to `fah-client`, and pacman
  does not re-own an existing directory. Give it back to root to match a
  fresh install. This is optional: the service cannot write to `/etc` anyway.

  ```bash
  sudo chown -R root:root /etc/fah-client
  ```

- The AUR package owned `/var/log/fah-client/log.txt`, so removing it deletes
  the current log file. Rotated logs in the same directory are kept.
- Restart the client:

  ```bash
  sudo systemctl restart fah-client
  ```

## Uninstall

```bash
sudo systemctl disable --now fah-client
```

```bash
sudo pacman -R fah-cachyos-client
```

pacman removes `/var/lib/fah-client` and `/var/log/fah-client` only if they
are empty, which they won't be once the client has run. Those directories and
the `fah-client` user are left in place, as is usual on Arch. Delete them by
hand if you want them gone.

## Bumping to a new Folding@home release

1. **Find the release.** In `fah-client-bastet`, a release is a tag `vX.Y.Z`,
   with a matching `## vX.Y.Z` section at the top of `CHANGELOG.md` and
   `"version": "X.Y.Z"` in `package.json`. The cbang commit it was built with
   is tagged `bastet-vX.Y.Z`. Both are lightweight tags pointing straight at
   commits:

   ```bash
   git ls-remote https://github.com/foldingathome/fah-client-bastet refs/tags/vX.Y.Z
   ```

   ```bash
   git ls-remote https://github.com/cauldrondevelopmentllc/cbang refs/tags/bastet-vX.Y.Z
   ```

   If either tag is missing, stop. An untagged `master`, even one whose
   `package.json` says the new version, is not a release. (8.5.6.1 is a
   deliberate exception, see
   [8.5.6.1: a snapshot of upstream master](#8561-a-snapshot-of-upstream-master).)
   If a future tag is
   annotated, `git ls-remote` prints a second line ending in `^{}`. That
   line's hash is the commit to pin.

2. **Review what changed.** This is the audit step. In clones of both repos:

   ```bash
   git -C fah-client-bastet log --stat OLD_COMMIT..NEW_COMMIT
   ```

   ```bash
   git -C cbang log --stat OLD_COMMIT..NEW_COMMIT
   ```

   Read the diffs. Look closely at `install/lin/` (the service and polkit
   rule this package installs), `install/debian/preinst` and `postinst.in`
   (users, groups and directories that sysusers.d and tmpfiles.d copy),
   `scripts/fahctl` (its Python dependencies), the SConstruct files, and
   cbang's `config/` (which libraries are linked).

3. **Edit `PKGBUILD`:** set `pkgver`, reset `pkgrel=1`, set
   `_cbang_commit` and `_client_commit`, and update the tag names in the
   comment above them. Update the release table at the top of this README.

4. **Update the checksums.** Either use `updpkgsums` from `pacman-contrib`,
   which downloads the sources and rewrites `sha256sums`, or compute the
   two git values with the `git archive | sha256sum` commands above. The
   other entries only change if you edit those files.

5. **Build and test:**

   ```bash
   makepkg -sCf
   ```

   ```bash
   namcap PKGBUILD fah-cachyos-client-*.pkg.tar.zst
   ```

   `check()` fails the build if the binary does not report the new version,
   or if it links a library missing from `depends`. If the new release links
   a new library on purpose, add it to both `depends` and the list in
   `check()`. namcap shows the same thing from the package side. Expect these
   harmless namcap warnings:
   - "Missing Maintainer tag"
   - `var/lib/fah-client` is empty (it is shipped empty on purpose)
   - `var/log/fah-client` is empty (likewise)
   - `var/lib/fah-client` does not have the world readable and world
     executable bits set (it is `0750` on purpose, see above)
   - `python3` is an "uninstalled dependency" (`/usr/bin/python3` belongs to
     `python`)

   Then install, restart the service and check
   `/var/log/fah-client/log.txt`.

   To try a new cbang against OpenSSL 4, do three things. Remove the two
   `OPENSSL_*` exports in `build()`, change `openssl-3` to `openssl` in
   `depends`, and update the `libssl`/`libcrypto` sonames in `check()`. If
   the build then fails in `src/cbang/openssl/`, put them back.

For a packaging-only change, with no new upstream release, bump `pkgrel`
instead and leave the commits alone.
