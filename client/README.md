# fah-cachyos-client

An Arch Linux / CachyOS package for the [Folding@home](https://foldingathome.org/)
v8 client, `fah-client`. It builds from Folding@home's official source and
replaces the AUR `foldingathome` package (`provides`/`conflicts`).

Current release: **8.5.6**.

## Sources

The PKGBUILD downloads only two things, both pinned to a commit and checked
against a checksum:

| Source | Commit | Release tag |
| --- | --- | --- |
| [cauldrondevelopmentllc/cbang](https://github.com/cauldrondevelopmentllc/cbang) (C++ library the client is built on) | `20224041bbf5e5f1ed6a3e4cd1a9e10dd08b1f1d` | `bastet-v8.5.6` |
| [foldingathome/fah-client-bastet](https://github.com/foldingathome/fah-client-bastet) (the client) | `93b96817a82ade9769fba3571ac697788f13357a` | `v8.5.6` |

Everything else the package installs is in this directory: the sysusers.d
and tmpfiles.d files, `fah-client.install` (messages only), the systemd
drop-ins and the battery service, udev rule and script. So are the battery
script's tests (`test_fah_client_battery.py`) and the recording of a real
client they use (`fah-client-8.5.6.json`).

For a `#commit=` git source, makepkg's checksum is the sha256 of
`git archive` of that commit. You can reproduce the two values from any clone:

```bash
git -C cbang -c core.abbrev=no archive --format tar 20224041bbf5e5f1ed6a3e4cd1a9e10dd08b1f1d | sha256sum
```

```bash
git -C fah-client-bastet -c core.abbrev=no archive --format tar 93b96817a82ade9769fba3571ac697788f13357a | sha256sum
```

They match the AUR `foldingathome` 8.5.6 PKGBUILD, which was computed
independently.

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
| `/usr/lib/systemd/system/fah-client.service.d/10-network-online.conf` | Starts the client after the network is up (see [Web Control](#how-fast-web-control-sees-changes)) |
| `/usr/lib/systemd/system/fah-client.service.d/20-battery.conf` | Runs the battery check when the client starts (see [On battery](#on-battery)) |
| `/usr/lib/systemd/system/fah-client-battery.service` | Root one-shot service that stops or starts the client for the battery |
| `/usr/lib/udev/rules.d/90-fah-client-battery.rules` | Starts that service when the charger is plugged in or out |
| `/usr/lib/fah-cachyos-client/fah-client-battery` | The Python script that decides (`check`, `starting`, `status`) |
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

Then start the client:

```bash
sudo systemctl enable --now fah-client
```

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
  pointers. cbang's master branch has the same problem as of December 2026.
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
- **`check()`** fails the build if:
  - `fah-client --version` does not print `pkgver`,
  - `fahctl --help` cannot import `websocket`, or
  - the binary needs a shared library that `depends` does not cover. This
    guards against libraries that cbang finds on your machine.

  Don't skip it with `--nocheck`.

### On battery

**Why:** while the client runs, even when paused, it keeps the NVIDIA GPU's
device files (`/dev/nvidia0`, `nvidiactl`, `nvidia-uvm`) open. It opens CUDA
and OpenCL at start-up to find GPUs and keeps them until it exits, so a
laptop's GPU never powers down while the client runs. Pausing does not help;
only stopping the client does. This package therefore stops the client on
battery when the client's own setting says not to fold on battery.

**The setting:** each resource group has an "on battery" option in Web
Control (`groups.<name>.config.on_battery` in the client's state). A fresh
client allows folding on battery. To use this feature, turn it off for every
group.

**What happens:**

- **You unplug the charger** while the client runs, and no group allows
  folding on battery: the client is stopped, and a marker
  `/run/fah-cachyos-client/stopped-on-battery` records that this package
  stopped it. If any group allows folding on battery, or the setting cannot be
  read, nothing happens. If the client does not answer at all within 60
  seconds (busy starting, say), the check runs again 2 minutes later, until
  it answers.
- **You plug the charger back in:** if the marker is there, it is removed and
  the client is started again. A client you stopped yourself is never
  started.
- **The laptop boots on battery:** the same check runs once the client has
  started, and stops it if no group allows battery.
- **You start the client yourself** while on battery (`systemctl start`, the
  tray's "Start folding"): your choice wins. The marker is removed and the
  client keeps running until the next time you unplug.

AC versus battery is decided exactly as the client decides it (cbang's
`LinPowerManagement`). There must be a power supply of type `Battery`, and the
first one of type `Mains` must report `online` = 0. A desktop without a Mains
supply is never on battery, so nothing happens there.

**How it works:** a udev rule runs `systemctl --no-block start
fah-client-battery.service` when a Mains supply changes, and so does the
client's service once it has started. That root one-shot service runs
`fah-client-battery check`, which reads the setting from
`ws://127.0.0.1:7396/api/websocket` (like `fahctl`). It only acts on a
*switch* to battery, never on repeated events, and remembers the last power
source in `/run/fah-cachyos-client/power`. Just before the client starts,
`fah-client-battery starting` tells a start by a person from a start at boot
(`systemctl is-system-running` says `starting` during boot). There are no
polkit rules, and nothing skips a password.

See what it sees (no root needed):

```bash
/usr/lib/fah-cachyos-client/fah-client-battery status
```

See what it did:

```bash
journalctl -u fah-client-battery
```

Turn it off:

```bash
sudo systemctl mask fah-client-battery.service
```

### How fast Web Control sees changes

Web Control (https://v8-5.foldingathome.org) reaches your client in two
ways. Both are from reading the client and Web Control source:

1. **Directly**, from the browser to `ws://127.0.0.1:7396` on the same
   machine. Web Control tries this whenever the page is open, and after a
   lost connection it tries again every second. Pause and Fold from the tray,
   `fahctl` or the page show up at once this way, and a restarted client
   reappears about a second after it starts listening. Whether the browser
   lets a web page talk to `127.0.0.1` is up to the browser; if it blocks or
   asks about "local network access", only the second way is left.
2. **Through your Folding@home account.** The client logs in to an account
   server ("node") over the internet, and Web Control shows every machine
   linked to your account, even on other computers. Changes travel over this
   connection within a second as well. The catch is at start-up: if the
   client cannot reach the account servers, it waits 15 s, then 22 s, 34 s,
   51 s and so on, up to 4 minutes, before trying again. A client that
   started before the network was up can therefore take minutes to appear.

Upstream's service only waits for `network.target`, which does not mean the
network is connected. This package adds a drop-in that waits for
`network-online.target` instead, so at boot the first account login normally
works. What it cannot fix:

- **Wi-Fi that only connects after you log in.** If the Wi-Fi password is
  stored "for this user only" (in KWallet), there is no network until you log
  in, and the client's first attempts at boot still fail. Check a connection
  (use its name from `nmcli connection show`); an empty value means it
  connects for all users at boot:

  ```bash
  nmcli -g connection.permissions connection show "My Wi-Fi"
  ```

- **Waking from sleep or changing networks.** The account connection drops
  and the client starts again at the 15 s retry, so the machine can be gone
  from the account view for up to about a minute.
- **A brand-new client.** It is not linked to your account until a Web
  Control page that is signed in connects to it directly and links it
  ("Auto-linking client").

To see when your client reached the account servers, compare the times of
these lines with when it started:

```bash
grep -E "Opening Database|Logging into node account|Account websocket closed" /var/log/fah-client/log.txt
```

### Migrating from the AUR `foldingathome` package

`makepkg -si` offers to remove `foldingathome`. Then:

- The existing `fah-client` user is kept with the same UID. sysusers only
  adds it to `render`.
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
   `package.json` says the new version, is not a release. If a future tag is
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
