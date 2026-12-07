# fah-tray

A KDE Plasma system tray icon for the Folding@home v8 client, written in
Rust. On Windows the client draws its own tray icon; on Linux it has none.
This replaces it, and adds one thing: folding pauses by itself while a game
(or anything else) needs the NVIDIA GPU, and resumes afterwards.

It talks to the client that runs as the `fah-client` systemd service, from
the AUR's `foldingathome` package or this repository's
[`../client`](../client) (`fah-cachyos-tray` depends on `foldingathome`,
which both provide). It also brings the [battery and network
extras](#battery-and-network-extras): stopping the client on battery so the
NVIDIA GPU can sleep, and starting it once the network is up.

The package is `fah-cachyos-tray` when built from this repository
(`PKGBUILD` here) and will be `fah-tray` in the AUR
([`../aur/fah-tray/PKGBUILD`](../aur/fah-tray/PKGBUILD)). Both build the same
program; they conflict, so only one can be installed.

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
- while auto-pause holds a pause, what it is waiting for:
  - "Auto-paused: GPU in use by hl2_linux (34%)": the programs that keep
    the pause going right now, with how busy each keeps the GPU
  - "Auto-paused: GPU free, folding again in 25 s": the countdown
  - "Auto-paused: checking the GPU": no reading yet (just after the tray
    or the client started)
- "Auto-pause could not restart folding: choose Fold" if the client did not
  follow auto-pause's Fold (see [Resuming](#auto-pause))
- "Auto-pause turned off: folding again" for a minute after you turn
  auto-pause off in the Settings menu while it holds a pause
- progress of each work unit ("CPU work unit: 42.4%")
- points per day, when the client reports them
- "Stopped on battery" while the battery check has stopped the client
  because the laptop runs on battery (see [On battery](#on-battery)); it
  starts again when you plug in. This is only shown in the tooltip, never as a
  notification.
- "Settings not used, defaults instead (line 2: ...)" if the settings file
  has a mistake; see [The settings file](#the-settings-file)

## The menu

Left or right click opens it.

| Item | What it does |
| --- | --- |
| Web Control | Opens https://v8-5.foldingathome.org/ with `xdg-open` |
| Fold | Folds in all resource groups (like `fahctl fold`) |
| Pause | Pauses all groups (like `fahctl pause`) |
| Finish | Finishes the current work units, then stops (like `fahctl finish`). On a paused client it sends Fold first, since "finish" alone does not unpause. |
| Settings | Every setting, changed at once; see [The Settings menu](#the-settings-menu) |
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

- **What counts:** any process that keeps the GPU more than 8% busy for 5
  seconds in a row (the defaults; see [The Settings menu](#the-settings-menu)).
  No list of games is needed, so Steam, Lutris, Heroic, emulators and
  anything else are all covered. Quiet scenes in some games keep the GPU
  only 12-14% busy, which is why the defaults are this low.
- **Which GPU a game uses:** on a hybrid laptop, native Linux games run on
  the Intel GPU unless you set the Steam launch option `prime-run %command%`
  (game Properties → General → Launch options); Proton games pick the NVIDIA
  GPU on their own. Auto-pause only sees, and only needs to see, games on
  the NVIDIA GPU, since only those slow down folding.
- **What never counts:** the folding cores (`FahCore_*`) and the desktop
  (`kwin_wayland`, `kwin_x11`, `Xwayland`, `Xorg`, `plasmashell`), plus
  anything in your ignore list. On a hybrid laptop the desktop moves onto
  the NVIDIA GPU when an external monitor is plugged into it, so this alone
  never pauses folding.
- **Pausing:** the tray pauses the groups that are folding, and a
  notification and the tooltip name the program that caused it.
- **What keeps the pause going:** the program that caused the pause, every
  time it goes above the threshold again; any other program only if it is
  busy steadily, that is above the threshold in at least half of the
  readings of the last 10 seconds. Either one starts the resume countdown
  (30 seconds by default) again. A single short spike from a browser or Steam's web view does not.
  (Before 0.1.2 any single spike did, which could keep folding paused for
  good.) The trade-off: a game in a quiet scene still holds the pause,
  because it caused it; another program that is busy only now and then
  does not, and it could not have caused a pause either.
- **Resuming:** once nothing keeps the pause going for the resume time (30
  seconds by default), it folds again. It only resumes pauses that it made itself; a pause you made
  (tray, web control or `fahctl`) is never undone.
- **Checking that it worked:** after resuming, the tray watches for the
  client to fold. If it has not after 10 seconds, it sends Fold again, three
  times in all; then it tells you once (a notification and the tooltip) to
  choose Fold yourself.
- **Restarts:** while it holds a pause, the tray remembers it in
  `~/.local/state/fah-tray/pause.json`. If the tray is restarted, crashes or
  the computer reboots, the next tray takes the pause over and resumes it as
  usual. It does so only for groups that the client still shows paused and
  whose work units have not run since (the client adds to a unit's run time
  whenever it stops running); if someone folded in between, the pause is
  theirs and left alone. The file is deleted once folding resumes, or when
  you pause or fold from the tray.
- **Several resource groups:** auto-pause keeps track of each group it
  paused. If you fold one of them yourself, it still resumes the others.
- **Your choice wins:** if you fold while a game is running, the tray accepts
  that and does not pause again until the GPU has been free once.
- **Turning it off** in the Settings menu while it holds a pause folds again
  right away, and the tooltip says so.
- **"Finish" survives:** a group that was set to Finish, before the pause
  or during it (in the web control), is set to Finish again when it
  resumes. The client clears that flag on every pause and every fold.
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
tray package can stop the client on battery (see [On battery](#on-battery)).

## The Settings menu

**Settings** in the tray menu, just above About, has one submenu per
setting, titled with its name and current value, e.g. "GPU threshold: 8%".
Each starts with a line saying what the setting does, then the choices. A
change applies at once, without restarting the tray, and a pause in
progress goes on under the new settings. It is also saved in
`~/.config/fah-tray/config.toml`.

| Setting | What it does | Choices |
| --- | --- | --- |
| Auto-pause | Pause folding while a game or another program needs the NVIDIA GPU, and fold again once it is done. | on (default), off |
| GPU threshold | A program counts as using the GPU when it keeps the GPU busier than this. | 3, 5, 6, **8**, 10, 15, 20 %, or Custom… (1-100) |
| Pause after | How long a program must stay above the threshold before folding pauses. | 2, 3, **5**, 10, 15 s, or Custom… (1-60) |
| Resume after | How long the GPU must be free before folding starts again. | 10 s, **30 s**, 1 min, 2 min, 5 min, or Custom… (5-3600 s) |
| Ignored programs | Programs that never pause folding; a name ending in * matches every name starting with the rest. | see below |
| Pause/resume notifications | Show a notification when auto-pause pauses or resumes folding; error messages always show. | on (default), off |
| Debug log | Write what auto-pause sees and does to a log file, to find out why it paused or did not resume. | off (default), on; "Open debug log" while on |
| Start folding at boot | Start the Folding@home client when the computer starts; turning this off does not stop folding now, and the tray icon has its own setting, Start the tray at login. | on or off, as systemd has it (KDE asks for your password to change it) |
| Start the tray at login | Start this tray icon when you log in to Plasma; whether folding itself starts with the computer is the setting Start folding at boot. | on (default), off |

Defaults are in bold. Below them: **Open settings file** opens
`config.toml` in your text editor, and **Reset to defaults…** asks first,
then sets every setting above except "Start folding at boot" and "Start
the tray at login" back to its default.

- **Custom…** opens a small window (KDE's `kdialog`) that explains the
  setting and asks for a whole number. A number outside the range, or
  anything else, is refused with a message saying what is allowed. A
  custom value then shows in the menu as e.g. "12% (custom)".
- **Ignored programs** lists the names in the list; click one to remove it.
  **Add a program using the GPU now** lists the programs in the last GPU
  reading, with how busy each kept the GPU; click one to ignore it. The
  menu never reads the GPU itself (that could wake it up), so this list is
  only filled while a work unit folds on the NVIDIA GPU. **Add by name…**
  asks for a process name as `ps -o comm= -p <pid>` shows it (at most 15
  characters). The folding cores (`FahCore_*`) and the desktop
  (`kwin_wayland`, `kwin_x11`, `Xwayland`, `Xorg`, `plasmashell`) are
  always ignored.
- **Auto-pause** off while it holds a pause: folding starts again right
  away. On again when it was off at start: the GPU monitor starts then.
- **Start folding at boot** shows what `systemctl is-enabled fah-client`
  says (checked at start-up and every minute) and changes it with
  `systemctl enable` or `systemctl disable` (KDE asks for your password;
  no rule skips it). It never starts or stops folding right away. When
  the client's service is masked, or the client is not installed, it says
  so and cannot be changed. This is the setting that decides whether the
  client runs after a reboot: the install guide's
  `systemctl enable --now fah-client` turns it on, and "Start the tray at
  login" has nothing to do with it.
- **Start the tray at login** off writes
  `~/.config/autostart/fah-tray.desktop` with `Hidden=true`, which hides the
  package's `/etc/xdg/autostart/fah-tray.desktop`. That is what System
  Settings → Autostart does too, so the two always agree.
- **Without an NVIDIA GPU** the auto-pause settings say "unavailable: no
  NVIDIA GPU found"; the others work. The whole menu also works while the
  client is stopped.

### The settings file

`~/.config/fah-tray/config.toml` is created on first run. Every change in
the Settings menu rewrites it, with each setting explained in a comment, so
an older file also gets the current explanations. It is written to a
temporary file first and then renamed, so a crash never leaves half a file.
Defaults (they only apply to a new file and to Reset to defaults):

```toml
auto_pause = true
gpu_threshold_percent = 8
sustain_seconds = 5
resume_delay_seconds = 30
ignore = []                  # e.g. ["obs*", "blender"]
notifications = true
debug = false
```

You can also edit it by hand. Numbers must be whole numbers (`8`, not
`8.5`). Then restart the tray (fish and bash):

```bash
pkill -x fah-tray; setsid -f fah-tray >/dev/null 2>&1
```

A pause that auto-pause holds survives the restart (see "Restarts" above).

If the file has a mistake, the tray uses all the defaults, the tooltip says
where the mistake is (e.g. "Settings not used, defaults instead (line 2:
invalid type: floating point `8.5`, expected u32)"), and the Settings menu
shows the same and offers only **Open settings file** and **Reset to
defaults…**. That way a change in the menu never overwrites the file you
are fixing.

### Debug log

To find out why auto-pause paused, or did not resume, turn on Settings →
Debug log. The tray then writes one line per event to
`~/.local/state/fah-tray/debug.log`, each starting with the time in UTC:

- programs above the threshold, with their percentages
- pausing and why; spikes that were not counted, and why; the countdown
  starting, restarting (and which program restarted it) and running out
- Pause and Fold sent, the client confirming them, retries
- the pause file written, deleted, found and taken over (or not)
- GPU readings switched on and off, the client coming and going
- settings changed in the menu

To read the last lines (fish and bash):

```bash
tail -n 50 ~/.local/state/fah-tray/debug.log
```

or `tail -f ~/.local/state/fah-tray/debug.log` to watch it live (Ctrl+C
stops), or choose Settings → Debug log → Open debug log. Above 1 MB the log is renamed to `debug.log.old` and a new one is
started, so the two never take more than about 2 MB. It holds program names,
resource group names and what the tray did, nothing else. Program names can
say what you run, so look through it before you share it. Turn it off again
when you are done.

### Files

| Path | What |
| --- | --- |
| `~/.config/fah-tray/config.toml` | Settings |
| `~/.local/state/fah-tray/pause.json` | Only while auto-pause holds a pause |
| `~/.local/state/fah-tray/debug.log`, `debug.log.old` | Only with the debug log on |
| `~/.config/autostart/fah-tray.desktop` | Only while "Start the tray at login" is off |

`$XDG_CONFIG_HOME` and `$XDG_STATE_HOME` replace `~/.config` and
`~/.local/state` when they are set to an absolute path.

## Battery and network extras

Two things the tray package installs besides the icon. They are system
services, so they work whether or not the tray icon runs, with the AUR's
`foldingathome` as well as with this repository's `fah-cachyos-client`
(until 8.5.6-4, that package installed them itself, under other names).

| Path | What |
| --- | --- |
| `/usr/lib/udev/rules.d/90-fah-tray-battery.rules` | Starts the battery check when the charger is plugged in or out |
| `/usr/lib/systemd/system/fah-tray-battery.service` | Root one-shot service that runs the check |
| `/usr/lib/systemd/system/fah-client.service.d/20-fah-tray-battery.conf` | Runs the check when the client starts (booting on battery) |
| `/usr/lib/fah-tray/fah-tray-battery` | The Python script that decides (`check`, `starting`, `status`); source and tests in [`extras/`](extras/) |
| `/usr/lib/systemd/system/fah-client.service.d/10-fah-tray-network-online.conf` | Starts the client once the network is up (see [How fast Web Control sees changes](#how-fast-web-control-sees-changes)) |
| `/run/fah-tray/` | While running: the "stopped on battery" marker (the tooltip reads it) and the last power source |

### On battery

**Why:** while the client runs, even when paused, it keeps the NVIDIA GPU's
device files (`/dev/nvidia0`, `nvidiactl`, `nvidia-uvm`) open. It opens CUDA
and OpenCL at start-up to find GPUs and keeps them until it exits, so a
laptop's GPU never powers down while the client runs. Pausing does not help;
only stopping the client does. The tray package therefore stops the client on
battery when the client's own setting says not to fold on battery.

**The setting:** each resource group has an "on battery" option in Web
Control (`groups.<name>.config.on_battery` in the client's state). A fresh
client allows folding on battery. To use this feature, turn it off for every
group.

**What happens:**

- **You unplug the charger** while the client runs, and no group allows
  folding on battery: the client is stopped, and a marker
  `/run/fah-tray/stopped-on-battery` records that the battery check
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
fah-tray-battery.service` when a Mains supply changes, and so does the
client's service once it has started. That root one-shot service runs
`fah-tray-battery check`, which reads the setting from
`ws://127.0.0.1:7396/api/websocket` (like `fahctl`). It only acts on a
*switch* to battery, never on repeated events, and remembers the last power
source in `/run/fah-tray/power`. Just before the client starts,
`fah-tray-battery starting` tells a start by a person from a start at boot
(`systemctl is-system-running` says `starting` during boot). There are no
polkit rules, and nothing skips a password.

See what it sees (no root needed):

```bash
/usr/lib/fah-tray/fah-tray-battery status
```

See what it did:

```bash
journalctl -u fah-tray-battery
```

Turn it off:

```bash
sudo systemctl mask fah-tray-battery.service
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
network is connected. The tray package adds a drop-in that waits for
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

## Install

The client must be installed first: the AUR's `foldingathome`, or
`fah-cachyos-client` from [`../client`](../client). Then, from this
directory:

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
- "Dependency included, but may not be needed" for `foldingathome`,
  `kdialog`, `libnotify`, `systemd` and `xdg-utils`. The tray starts their
  programs (`kdialog`, `notify-send`, `systemctl`, `xdg-open`) and talks to
  the client over the network, which namcap cannot see.
- `python3` is an "uninstalled dependency" of the battery check:
  `/usr/bin/python3` belongs to the `python` package, which is a
  dependency.

The package installs:

| Path | What |
| --- | --- |
| `/usr/bin/fah-tray` | The program |
| `/usr/share/applications/fah-tray.desktop` | "Folding@home Tray" in the app menu |
| `/etc/xdg/autostart/fah-tray.desktop` | Starts the tray when you log in to Plasma |
| `/usr/share/icons/hicolor/scalable/apps/fah-tray-*.svg` | The four icons |
| `/usr/share/doc/fah-cachyos-tray/` | This README and LEARNING.md |
| The [battery and network extras](#battery-and-network-extras) | See that section |

The autostart entry has `OnlyShowIn=KDE;`, so it only starts in Plasma
sessions. To turn it off, use Settings → Start the tray at login in the
tray menu, or System Settings → Autostart. Starting it twice is harmless; the second copy notices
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
  later than the previous one's, and remembers that time even across
  restarts. The tray therefore keeps state commands at least 1.1 seconds
  apart, also across reconnections.

If the client is not running or restarts, the tray tries again every second,
so it shows the client again within a second or two of it starting. A
client that stops or restarts is normal and is not logged as an error.

## Development

Layout of this directory:

| Path | What |
| --- | --- |
| `fah-tray/` | The Rust project (`Cargo.toml`, `Cargo.lock`, `src/`) |
| `icons/`, `*.desktop` | Installed by the PKGBUILD |
| `extras/` | The battery check (`fah_tray_battery.py` and its tests), its service, udev rule and drop-in, and the network-online drop-in |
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
messages (`src/testdata/fah-client-8.5.6.json`, made in a test container,
with the values that identify that client replaced by placeholders), the
auto-pause rules with fake GPU readings and a pretend clock, the pause
file, the debug log, the config file, the Settings menu (its contents, the
value checks, the rewritten file, and changes applied live), the menu and
tooltip. One test makes
the GPU reader crash on purpose and prints a "panicked" message; that is
expected.

The battery check's tests (Python), from this directory:

```bash
cd extras
```

```bash
python3 -m unittest -v test_fah_tray_battery
```

With a running client, inside `fah-tray/`,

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

## Troubleshooting

- **A red line in the machine log** (Web Control → your machine → Log) like
  `HTTP_SERVICE_UNAVAILABLE ... Please wait (503)`: a Folding@home server is
  busy and asks the client to try again later. The client does that by
  itself; nothing is wrong on your computer.
- **"Cannot show the settings dialog: kdialog is not installed"**: install
  the `kdialog` package (the tray package depends on it), or edit the
  settings file instead.
- **A game does not pause folding:** check that it runs on the NVIDIA GPU
  (see "Which GPU a game uses" above), then turn on the debug log and look
  for "GPU above" lines while you play. A quiet game may need a lower GPU
  threshold.
- **Folding does not resume:** the tooltip says what holds the pause. If it
  is not a game, add the program in Settings → Ignored programs → Add a
  program using the GPU now.

## Known limits

- If you pause from the web control or `fahctl` *while* auto-pause already
  holds a pause (or while it is still sending Fold again because the client
  did not follow the first one), the tray cannot tell (the client was
  already paused) and will resume when the GPU is free. Pausing from the
  tray menu is fine.
- If someone folds and pauses a group again while no tray is running, a new
  tray can only tell from the work units' run times. A unit that never
  started running in between (still downloading, say) does not change its
  run time, so that pause would be taken for auto-pause's and resumed.
- In rare cases a command is dropped. For example, if the web control set the
  state on a computer whose clock is ahead, the client ignores the tray's
  commands until that time has passed. Auto-pause notices: it tries a pause
  again 10 seconds later, and a Fold up to three times, 10 seconds apart.
- The tooltip's countdown counts from the first free reading, and readings
  come every 2 seconds, so folding can resume up to 2 seconds later than the
  countdown says.
- The tray reads the settings file when it starts. If you edit it by hand
  while the tray runs, restart the tray: a change in the Settings menu
  rewrites the file from the settings in use, so hand edits made since the
  tray started would be lost.
