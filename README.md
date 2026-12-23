# fah-cachyos

[![License: GPL-3.0](https://img.shields.io/badge/license-GPL--3.0-blue)](LICENSE)
[![Arch Linux | CachyOS](https://img.shields.io/badge/Arch%20Linux%20%7C%20CachyOS-PKGBUILD-1793D1)](docs/INSTALL.md)
[![KDE Plasma](https://img.shields.io/badge/desktop-KDE%20Plasma-1D99F3)](tray/README.md)
[![Rust](https://img.shields.io/badge/tray-Rust-B7410E)](tray/fah-tray)

[Folding@home](https://foldingathome.org/) lets your computer help scientists
study diseases by simulating how proteins move. This repository packages the
Folding@home v8 client for **Arch Linux and CachyOS**, built from
Folding@home's official source code, and adds a **KDE Plasma tray icon**. The
icon shows what folding is doing, pauses it while a game needs the NVIDIA
GPU, can fold on a schedule, can turn the laptop's fans up while it folds,
and has a settings window. On laptops, the client stops on battery so the
NVIDIA GPU can sleep. See [Works on](#works-on) for which systems it is for.

If you run into a problem, especially with the tray icon, please
[report a bug](https://github.com/Monkeygamer2010/fah-cachyos/issues/new?template=bug_report.yml).

## Features

- **Built from official source.** The client package (`fah-cachyos-client`)
  builds Folding@home's `fah-client` and its `cbang` library from
  Folding@home's own source, at pinned commits, each checked against a
  checksum. No prebuilt client binary is downloaded. The current version,
  8.5.6.1, is a snapshot of Folding@home's next version (8.5.7), for fixes
  not released yet; see [client/README.md](client/README.md#8561-a-snapshot-of-upstream-master).
  It replaces the AUR `foldingathome` package, which builds the 8.5.6
  release and, at the time of writing, fails to build against Arch's
  OpenSSL 4.
- **A KDE Plasma tray icon** (`fah-cachyos-tray`, written in Rust; it will
  be `fah-tray` in the AUR), which works with either client package:
  - shows whether the client is folding, paused, failing or stopped, with
    progress and points per day in the tooltip
  - Fold, Pause, Finish, Web Control, and starting or stopping the client
  - **game-aware auto-pause**: when a game (or any other program) keeps the
    NVIDIA GPU busy, folding pauses, and it resumes once the GPU is free.
    No list of games needed. It never undoes a pause you made yourself.
  - **schedules**: fold only at the times you choose, for example every day
    from 6 AM to 11 PM, on weekdays only, or just "until 11 PM tonight",
    then Finish or Pause; optionally for a cause of your choice (Cancer,
    Alzheimer's, …). A simple form to set them up, and they can also run
    while you are logged out.
  - **fans while folding**: turns the laptop's fans up while it folds (Max,
    or a speed in RPM measured for your laptop), through a fan-control app
    such as DAMX, and puts them back afterwards. Never on battery, and a
    change you make yourself wins. See
    [Fans while folding](docs/INSTALL.md#11-fans-while-folding).
  - a **settings window** (Settings… in the tray menu) that stays open
    while you change several things, and where every change applies at
    once: auto-pause and its thresholds, ignored programs, the fans,
    notifications, a debug log (and deleting it), starting folding at
    boot, starting the tray at login
- **Battery-friendly on laptops.** If you tell Folding@home not to fold on
  battery, the tray package stops the client when you unplug and starts it
  again when you plug in, so the NVIDIA GPU can power down. This is a
  system service: it works even when the tray icon is not running. The tray
  itself leaves the GPU alone unless auto-pause needs to look.
- **Fast Web Control at boot.** The tray package makes the client wait for
  the network before it starts, so your machine shows up in Folding@home's
  Web Control right away instead of minutes later.

## Works on

| | |
| --- | --- |
| **Tested** | CachyOS with KDE Plasma, on an Acer Nitro ANV15-51 laptop with hybrid graphics (an NVIDIA GPU next to the built-in one), with DAMX 1.0.2-h1 for the fans. Everything else is untested. |
| **Arch Linux and distros that use Arch's repositories** (CachyOS, EndeavourOS, Garuda) | Should work: both packages are built with `makepkg` from Arch's packages. |
| **Manjaro** | Should work, untested. Its stable branch has every package both builds need, including `openssl-3` (the client needs OpenSSL 3, because cbang does not compile against OpenSSL 4); checked in December 2026. Manjaro's packages arrive later than Arch's, so a future version here may need one Manjaro does not have yet. |
| **Fedora, Ubuntu, openSUSE and others** | Not packaged here. Folding@home publishes its own client packages (`.deb` and `.rpm`) on its [download page](https://foldingathome.org/download). The tray is not packaged for them, and building it by hand is not documented or supported. |
| **systemd** | Required: the client runs as a systemd service, and the battery handling, **Start folding at boot**, the wait for the network at boot and running schedules while logged out all use systemd. |
| **Desktop** | Made for KDE Plasma. Elsewhere the icon needs a system tray that supports StatusNotifierItem (on GNOME, the "AppIndicator and KStatusNotifierItem Support" extension), the tray pulls in KDE parts (`kdialog`, and `qqc2-desktop-style` for the look of the settings window and schedule editor, which Qt's `qml6` shows), and password prompts need a polkit agent. Whether notifications show buttons depends on the desktop; if they cannot, a small `kdialog` window asks instead. |
| **GPU** | The client folds on NVIDIA GPUs, and on AMD and Intel GPUs that Folding@home supports (Web Control shows whether yours is); AMD and Intel are untested here. The tray's auto-pause for games needs an NVIDIA GPU (NVIDIA's NVML library) and turns itself off otherwise; everything else works. |
| **Laptops** | Stopping the client on battery works when the laptop reports its charger as a "Mains" power supply, as most do. A laptop that reports only USB-C chargers is never seen as on battery, by the client's own "on battery" setting either. While it folds on AC power, the client keeps the laptop from sleeping (its Keep Awake setting, on by default); see [The laptop won't sleep while folding](docs/INSTALL.md#the-laptop-wont-sleep-while-folding). |
| **Fan control** | Needs a fan-control app that works without a password. Tested with DAMX 1.0.2-h1 (daemon 0.5.2) on an Acer Nitro ANV15-51 with its Linuwu-Sense driver: measuring, turning the fans up to a speed in RPM and putting them back, your own change winning, quitting, battery and AC, DAMX's Quiet profile and recovery after a crash. Not tested yet: suspend (the client keeps the laptop awake while it folds). NBFC-Linux, asusctl, CoolerControl and custom commands are untested: built from their source and tested only against stand-ins. Without a fan app, the tray never touches the fans. |
| **Processor** | x86_64 only. |

## How it works

```mermaid
flowchart LR
    Browser["Web Control<br/>(in your browser)"]
    Servers["Folding@home servers"]
    subgraph PC["Your computer"]
        Tray["fah-tray<br/>tray icon"]
        Client["fah-client<br/>systemd service"]
        Battery["fah-tray-battery<br/>stops/starts on battery"]
        Timer["fah-tray-schedule.timer<br/>schedules while logged out"]
        Core["FahCore<br/>science program"]
        GPU["NVIDIA GPU"]
    end
    Tray <-->|"local WebSocket<br/>127.0.0.1:7396"| Client
    Browser <-->|"same local WebSocket,<br/>or through your account"| Client
    Client <-->|"work units, results,<br/>account"| Servers
    Client -->|"runs"| Core
    Core -->|"folds on"| GPU
    Tray -.->|"reads GPU use,<br/>only when needed"| GPU
    Battery -->|"systemctl stop / start"| Client
    Timer -->|"fold / finish / pause"| Client
    Tray -.->|"list of causes,<br/>in the schedule editor"| Servers
```

- **fah-client** runs in the background as a system service. It fetches work
  from Folding@home, runs the science program (a "FahCore") on your CPU and
  GPU, and sends the results back.
- **Web Control** is Folding@home's web page for settings and status. It
  talks to the client on your own computer.
- **fah-tray** talks to the client the same way, and watches the NVIDIA GPU
  to pause folding while something else needs it. It also makes the
  scheduled changes. Its schedule editor asks api.foldingathome.org, the
  same server Web Control uses, for the list of causes; the tray contacts
  no other server.
- **fah-tray-schedule.timer** makes the scheduled changes while you are
  logged out, if you turn that on. It is a timer of your own user, not a
  system service.
- **fah-tray-battery** runs when the charger is plugged in or out. It comes
  with the tray package.

## Screenshots

There are no screenshots yet. They belong in [`docs/images/`](docs/images/).
If you add one, please hide machine names, user names, team numbers and
passkeys first (see [`docs/images/README.md`](docs/images/README.md)).

## Quick start

On an up-to-date Arch Linux or CachyOS with KDE Plasma (these commands work
in fish and bash). Without an NVIDIA GPU, leave out `opencl-nvidia` but keep
`ocl-icd`; which driver an AMD or Intel GPU needs is in the
[installation guide](docs/INSTALL.md#1-what-you-need).

```bash
sudo pacman -S --needed base-devel git opencl-nvidia ocl-icd
git clone https://github.com/Monkeygamer2010/fah-cachyos.git
cd fah-cachyos/client
makepkg -si
sudo systemctl enable --now fah-client
cd ../tray
makepkg -si
setsid -f fah-tray >/dev/null 2>&1
```

Then click the tray icon and choose **Web Control** to set up folding. If
it says "No folding machines found", your browser is probably blocking it:
see [this troubleshooting section](docs/INSTALL.md#web-control-says-no-folding-machines-found).
The **[full installation guide](docs/INSTALL.md)** explains each step, GPU
drivers, first-time setup, laptops, updating, uninstalling and
troubleshooting, and how to install from the AUR instead (`foldingathome`
plus `fah-tray`) once the tray is published there.

## Documentation

| Document | What it covers |
| --- | --- |
| [docs/INSTALL.md](docs/INSTALL.md) | Step-by-step guide for users |
| [client/README.md](client/README.md) | The client package in detail: sources, files, the OpenSSL 3 build, updating to a new Folding@home release |
| [tray/README.md](tray/README.md) | The tray in detail: menu, schedules, Settings, auto-pause rules, debug log, battery handling, Web Control timing, files |
| [aur/fah-tray/PKGBUILD](aur/fah-tray/PKGBUILD) | The tray's package for the AUR (not published yet) |
| [tray/LEARNING.md](tray/LEARNING.md) | A guided tour of the tray's Rust code for beginners |
| [CHANGELOG.md](CHANGELOG.md) | What changed in each version |

## Credits

- The code, the packaging and the analysis behind them were written by
  Claude (Opus 5.5 and Opus 5.6) in Claude Code.
- [Monkeygamer2010](https://github.com/Monkeygamer2010) directed the project
  and tested it on real hardware: an Acer Nitro V15 (ANV15-51) laptop with
  hybrid graphics, running CachyOS and KDE Plasma.
- [Folding@home](https://foldingathome.org/) makes the client
  ([fah-client-bastet](https://github.com/foldingathome/fah-client-bastet)),
  the science cores and the research behind them.
- [Cauldron Development](https://github.com/cauldrondevelopmentllc/cbang)
  makes cbang, the C++ library the client is built on.

## Not affiliated

This is an independent community project. It is **not affiliated with,
endorsed by or supported by Folding@home or CachyOS**. "Folding@home" and
"CachyOS" are named only to say what this works with. The tray's icons are
original drawings, not Folding@home's logo.

## License

- This repository (the PKGBUILDs, scripts, the tray and the documentation)
  is licensed under the [GNU GPL, version 3 or later](LICENSE).
- The Folding@home client itself is also GPL-3.0-or-later. The client
  package installs its license and those of the libraries built into it
  under `/usr/share/licenses/fah-cachyos-client/`.
- The science cores (FahCore) are not part of this repository and not built
  here. The client downloads them from Folding@home while it runs; they are
  Folding@home's own prebuilt programs, and the client checks their
  checksum and Folding@home's signature before using them.
