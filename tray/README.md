# fah-tray

A KDE Plasma system tray icon for the Folding@home v8 client, written in
Rust. On Windows the client draws its own tray icon; on Linux it has none.
This replaces it, and adds one thing: folding pauses by itself while a game
(or anything else) needs the NVIDIA GPU, and resumes afterwards.

It talks to the client that runs as the `fah-client` systemd service from
[`../client`](../client). The package is `fah-cachyos-tray`.

## What it shows

| Icon | Meaning |
| --- | --- |
| ![](icons/fah-tray-folding.svg) green, curved strand | Folding |
| ![](icons/fah-tray-paused.svg) amber, two bars | Paused, or not folding yet (waiting for work, on battery, …) |
| ![](icons/fah-tray-error.svg) red, exclamation mark | A work unit is retrying after an error, or the client paused a group after too many failed work units |
| ![](icons/fah-tray-stopped.svg) grey, square | The client is not running |

The first three are the same states as the Windows tray (folding, inactive,
failure). The icons are original drawings, not Folding@home's logo.

Hover over the icon for the tooltip:
- the state, for example "Folding" or "Pausing on battery"
- "Auto-paused: *program* is using the GPU", while auto-pause holds a pause
- progress of each work unit ("CPU work unit: 42.4%")
- points per day, when the client reports them
- "Stopped on battery" while the client package has stopped the client
  because the laptop runs on battery (see the client's README); it starts
  again when you plug in. This is only shown in the tooltip, never as a
  notification.

## The menu

Left or right click opens it.

| Item | What it does |
| --- | --- |
| Web Control | Opens https://v8-5.foldingathome.org/ with `xdg-open` |
| Fold | Folds in all resource groups (like `fahctl fold`) |
| Pause | Pauses all groups (like `fahctl pause`) |
| Finish | Finishes the current work units, then stops (like `fahctl finish`). On a paused client it sends Fold first, since "finish" alone does not unpause. |
| About | A notification with the tray and client versions |
| Quit and stop folding | Runs `systemctl stop fah-client` (KDE asks for your password), then closes the tray. If you cancel the password dialog, folding and the tray keep running. |
| Close tray only | Closes the tray; folding keeps running |

While the client is not running, Fold, Pause, Finish and "Quit and stop
folding" are replaced by **Start folding**, which runs `systemctl start
fah-client` (again with KDE's password dialog). No polkit rule is installed to
skip the password.

## Auto-pause

On by default. It works for GPU folding on an NVIDIA GPU: every 2 seconds,
while it matters, the tray asks NVIDIA's NVML library (`libnvidia-ml.so` from
`nvidia-utils`) which processes use the GPU and how busy each keeps it.

**When it asks.** Only while a work unit is running on an NVIDIA GPU (a game
could start), or while auto-pause holds a pause and waits for the GPU to be
free. Never while you have paused, the client is stopped or not connected,
the client waits for work, or it folds on the CPU only. On a CPU-only setup
auto-pause has nothing to do.

- **What counts:** any process that keeps the GPU more than 10% busy for 10
  seconds in a row. No list of games is needed, so Steam, Lutris, Heroic,
  emulators and anything else are all covered.
- **What never counts:** the folding cores (`FahCore_*`) and the desktop
  (`kwin_wayland`, `kwin_x11`, `Xwayland`, `Xorg`, `plasmashell`), plus
  anything in your ignore list. On a hybrid laptop the desktop moves onto
  the NVIDIA GPU when an external monitor is plugged into it, so this alone
  never pauses folding.
- **Pausing:** the tray pauses the groups that are folding, and a
  notification and the tooltip name the program that caused it.
- **Resuming:** once nothing is above the threshold, it waits 30 seconds and
  folds again. It only resumes pauses that it made itself; a pause you made
  (tray, web control or `fahctl`) is never undone.
- **Your choice wins:** if you fold while a game is running, the tray accepts
  that and does not pause again until the GPU has been free once.
- **"Finish" survives:** a group that was set to Finish is set to Finish
  again when it resumes. The client clears that flag on every pause.
- **Laptop battery:** see [Leaving the GPU alone](#leaving-the-gpu-alone).
- Pausing on battery is a client setting (each group's `on_battery`, changed
  in the web control); the tray does not duplicate it.

Without an NVIDIA GPU (AMD or Intel only), the tray notices at start-up from
`/sys` and never loads NVML; the tooltip says "Auto-pause off: no NVIDIA GPU
found". Without `nvidia-utils` it says "Auto-pause off: NVIDIA's NVML library
is missing". Everything else works either way.

### Leaving the GPU alone

A laptop's NVIDIA GPU can switch itself off completely when nothing uses it
(the kernel calls this "runtime suspend"). It then uses almost no power. But
*anything* that talks to the GPU wakes it up, and that includes asking NVML
how busy it is. A tray that asked every 2 seconds would keep the GPU awake
all the time and quietly drain the battery.

So the tray only asks when the answer can change what it does (see "When it
asks" above), and before every NVML call it first reads the GPU's power state
from `/sys/bus/pci/devices/*/power/runtime_status`. Reading that file does not
wake the GPU. If it says `suspended`, nothing can be using the GPU, and the
tray does not call NVML at all.

The folding client itself is a bigger factor: while it runs, even paused, it
keeps the GPU's device files open, so the GPU cannot sleep. That is why the
client package can stop the client on battery (see the client's README).

### Settings

`~/.config/fah-tray/config.toml` is created with these defaults on first run.
Restart the tray after editing it.

```toml
auto_pause = true
gpu_threshold_percent = 10   # busier than this...
sustain_seconds = 10         # ...for this long counts as "needs the GPU"
resume_delay_seconds = 30    # fold again this long after the GPU is free
ignore = []                  # e.g. ["obs*", "blender"]
```

Names in `ignore` are process names as `ps -o comm= -p <pid>` shows them (at
most 15 characters). A trailing `*` matches every name that starts with the
rest. A misspelt setting is reported when the tray starts (run `fah-tray` in
a terminal to see it), and the defaults are used.

## Install

`fah-cachyos-client` must be installed first (see [`../client`](../client)).
Then, from this directory:

```bash
makepkg -si
```

makepkg clones this repository and builds **the last commit of the branch you
have checked out**, so commit any changes first. What gets installed is
always a commit you can point to.

The PKGBUILD finds the repository through its own location (`$startdir`).
That means plain `makepkg` works, but clean-chroot tools
(`extra-x86_64-build`, `makechrootpkg`) cannot see the repository and will
fail. `namcap PKGBUILD` reports the same thing as
`E: File referenced in $startdir`. Its other expected findings:
- "Missing Maintainer tag"
- `Unused shared library .../ld-linux-x86-64.so.2`, which is normal for Rust
  programs
- "Dependency included, but may not be needed" for `fah-cachyos-client`,
  `libnotify`, `systemd` and `xdg-utils`. The tray starts their programs
  (`systemctl`, `notify-send`, `xdg-open`) or talks to the client over the
  network, which namcap cannot see.

The package installs:

| Path | What |
| --- | --- |
| `/usr/bin/fah-tray` | The program |
| `/usr/share/applications/fah-tray.desktop` | "Folding@home Tray" in the app menu |
| `/etc/xdg/autostart/fah-tray.desktop` | Starts the tray when you log in to Plasma |
| `/usr/share/icons/hicolor/scalable/apps/fah-tray-*.svg` | The four icons |
| `/usr/share/doc/fah-cachyos-tray/` | This README and LEARNING.md |

The autostart entry has `OnlyShowIn=KDE;`, so it only starts in Plasma
sessions. To turn it off, open System Settings → Autostart and disable
"Folding@home Tray". Starting it twice is harmless; the second copy notices
the first and exits.

## Talking to the client

The tray opens the same connection as the client's `fahctl` script:
`ws://127.0.0.1:7396/api/websocket`, without an `Origin` header. The protocol,
as read from the fah-client 8.5.6 source and the official web control:

- After connecting, the client sends its whole state as one JSON object:
  `info`, `config`, `groups` (each with a `config` holding `paused` and
  `finish`) and `units` (each with `state`, `wu_progress` 0–1, `ppd`, and
  `pause_reason` while it may not run).
- After that, every change arrives as a JSON array: the path, then the new
  value, e.g. `["groups", "", "config", "paused", true]` or
  `["units", 0, "ppd", 19935]`. A `null` value deletes, and in lists `-1`
  appends and `-2` appends several.
- When idle, it sends the string `"ping"` every 15 seconds. If nothing at all
  arrives for 40 seconds, the tray reconnects.
- Commands are what fahctl sends: `{"cmd": "state", "state": "fold"}`
  (`pause`, `finish`), with `"group": "<name>"` to target one group.
- The client ignores a `state` command whose time, in whole seconds, is not
  later than the previous one's. The tray therefore keeps state commands at
  least 1.1 seconds apart.

If the client is not running or restarts, the tray tries again every second,
so it shows the client again within a second or two of it starting. A
client that stops or restarts is normal and is not logged as an error.

## Development

Layout of this directory:

| Path | What |
| --- | --- |
| `fah-tray/` | The Rust project (`Cargo.toml`, `Cargo.lock`, `src/`) |
| `icons/`, `*.desktop` | Installed by the PKGBUILD |
| `PKGBUILD` | The package |
| `LEARNING.md` | A guided tour of the code |

The Rust code lives in `fah-tray/` rather than next to the PKGBUILD because
makepkg uses `./src` as its build directory and empties it with `-C` or `-c`.
Next to the PKGBUILD, that would be the tray's own source code.

Run cargo inside `fah-tray/`:

```bash
cd fah-tray
```

```bash
cargo test
```

runs the unit tests: message parsing against a recording of real 8.5.6
messages (`src/testdata/fah-client-8.5.6.json`), the auto-pause rules with
fake GPU readings, the config file, the menu and tooltip.

With a running client,

```bash
cargo test -- --ignored --nocapture
```

also runs `live_client_state_fold_and_pause`. It connects, reads the state,
then sends Fold and Pause (or the other way round) and checks the client
follows. **This really changes the client's state**, so it may fetch a work
unit if the client can reach the internet.

To run your build without installing it, use `cargo run`. The icons only
show once they are installed under `/usr/share/icons` (or copied to
`~/.local/share/icons/hicolor/scalable/apps/`).

[LEARNING.md](LEARNING.md) walks through the code for Rust beginners.

## Known limits

- If you pause from the web control or `fahctl` *while* auto-pause already
  holds a pause, the tray cannot tell (the client was already paused) and
  will resume when the GPU is free. Pausing from the tray menu is fine.
- Auto-pause forgets its pause if the tray is restarted while it holds one;
  fold by hand in that case.
- In rare cases a command is dropped. For example, if the web control set the
  state within the same second on a computer whose clock is ahead, the client
  ignores the tray's command. Auto-pause notices that its pause did not
  happen and tries again 10 seconds later.
