# Installing Folding@home on Arch Linux or CachyOS

This guide takes you from nothing to Folding@home running in the background,
with its icon in KDE Plasma's system tray. Every command works in both the
fish shell (CachyOS's default) and bash. Type them in a terminal (for example
Konsole).

1. [What you need](#1-what-you-need)
2. [Get the files](#2-get-the-files)
3. [Install the client](#3-install-the-client)
4. [Install the tray icon](#4-install-the-tray-icon)
5. [First-time setup in Web Control](#5-first-time-setup-in-web-control)
6. [Using the tray](#6-using-the-tray)
7. [Laptops](#7-laptops)
8. [Updating](#8-updating)
9. [Uninstalling](#9-uninstalling)
10. [Troubleshooting](#10-troubleshooting)
11. [Fans while folding](#11-fans-while-folding) (optional)

For the details behind each part, see [client/README.md](../client/README.md)
and [tray/README.md](../tray/README.md).

A few words you will meet: the **client** is the program that folds, in the
background. A **work unit** is one piece of work it fetches, computes and
sends back, usually within hours. **Web Control** is Folding@home's web page
for its settings.

**Two ways to install:**

- **From this repository** (sections 2 to 4): you build the client
  package `fah-cachyos-client` and the tray package `fah-cachyos-tray`
  yourself. This works today.
- **From the AUR**, once the tray is published there (it is not yet): the
  AUR's `foldingathome` (the client) plus `fah-tray` (the tray). See
  [Installing from the AUR](#installing-from-the-aur-instead).

Either way, the tray package also brings the battery handling (stopping the
client on battery so the NVIDIA GPU can sleep) and makes the client wait for
the network at boot.

## 1. What you need

- **Arch Linux or CachyOS** on a 64-bit PC (x86_64).
- **An up-to-date system.** Arch does not support installing new packages on
  an old system, and pacman may not find them. Update first, and restart if
  the kernel or the NVIDIA driver was updated:

  ```bash
  sudo pacman -Syu
  ```

- **The tools to build packages:**

  ```bash
  sudo pacman -S --needed base-devel git
  ```

- **KDE Plasma** for the tray icon. The client itself works on any desktop,
  or none.
- **A GPU driver**, if you want to fold on your graphics card (folding on
  the CPU needs nothing extra):
  - **NVIDIA:** the proprietary driver (`nvidia-utils`; CachyOS usually installs
    it for you on NVIDIA machines) plus OpenCL:

    ```bash
    sudo pacman -S --needed opencl-nvidia ocl-icd
    ```

    CUDA comes with `nvidia-utils`; nothing more to install.
  - **AMD:** an OpenCL driver such as `rocm-opencl-runtime`, plus `ocl-icd`.
    The client can also use AMD's HIP (part of ROCm) when that is installed.
    This project has not been tested on AMD.
  - **Intel:** with an OpenCL driver (`intel-compute-runtime` and `ocl-icd`)
    the client can see the GPU, but Folding@home decides which GPUs get work.
    Web Control shows whether yours is supported. This project has not been
    tested on Intel GPUs.
  - Auto-pause (pausing folding for games) works with **NVIDIA GPUs only**,
    because it asks NVIDIA's driver how busy the GPU is.
- **The tray works with either client package:** this repository's
  `fah-cachyos-client` or the AUR's `foldingathome` (the tray depends on
  `foldingathome`, and `fah-cachyos-client` provides it). If you already
  have the AUR package, you can keep it and only add the tray, or replace
  it with `fah-cachyos-client`, which keeps your settings (see
  [Migrating from the AUR package](../client/README.md#migrating-from-the-aur-foldingathome-package)).

## 2. Get the files

```bash
git clone https://github.com/Monkeygamer2010/fah-cachyos.git
```

```bash
cd fah-cachyos
```

Stay on the `main` branch. The tray package is built from the last commit of
whatever branch is checked out.

## 3. Install the client

```bash
cd client
```

```bash
makepkg -si
```

What this does:

- It downloads the source code of Folding@home's client and of cbang (the
  library it is built on) at exact commits, and checks them against
  checksums. The version, 8.5.6.1, is a snapshot of Folding@home's next
  version, so Web Control shows 8.5.7. It has two fixes that are not
  released yet; see
  [8.5.6.1: a snapshot of upstream master](../client/README.md#8561-a-snapshot-of-upstream-master),
  which also says how to go back to 8.5.6.
- `-s` installs what is needed to build (`scons`) and to run (for example
  `python-websocket-client` for the `fahctl` command).
- It compiles the client (this takes a few minutes), runs a few checks, and
  then `-i` installs the package. pacman asks for your password.
- If the AUR `foldingathome` package is installed, pacman asks whether to
  remove it. Answer yes.

The package does not start anything by itself. Start the client now and at
every boot:

```bash
sudo systemctl enable --now fah-client
```

Check that it runs:

```bash
fahctl state
```

It prints the client's whole state as one long block of text (JSON). That
means it is running. The text includes your settings, and your passkey once
you have set one, so don't paste it anywhere public. If it says "Connection
refused" instead, the client is still starting; try again a few seconds
later.

## 4. Install the tray icon

From the `client` folder:

```bash
cd ../tray
```

```bash
makepkg -si
```

This builds the tray from this repository (`-s` installs `cargo` to build
it, plus Qt's `qml6` for the settings window and the schedule editor,
`kdialog` for a few questions and Python for the battery check) and
installs it, together with the battery handling and the network-online fix
for the client.

Start it now, either from the application launcher ("Folding@home Tray") or
with:

```bash
setsid -f fah-tray >/dev/null 2>&1
```

From now on it starts by itself when you log in to Plasma. You can turn that
off later in its settings window (**Settings…** in the tray menu).

### Installing from the AUR instead

Once `fah-tray` is on the AUR (it is not yet), an AUR helper such as `paru`
or `yay` installs it together with the client, the AUR's `foldingathome`:

```bash
paru -S fah-tray
```

Then start the client, now and at every boot, and start the tray:

```bash
sudo systemctl enable --now fah-client
```

```bash
setsid -f fah-tray >/dev/null 2>&1
```

Things that differ from building it here:

- The AUR's `foldingathome` does not install `fahctl`. Check the client
  with `systemctl status fah-client` instead (press `q` to leave).
- If a client was installed before (for example this repository's
  `fah-cachyos-client`), installing `foldingathome` stops with
  "/var/log/fah-client/log.txt exists in filesystem". Move the old log
  out of the way first, then install again:

  ```bash
  sudo mv /var/log/fah-client/log.txt /var/log/fah-client/log.txt.old
  ```
- At the time of writing, `foldingathome` 1:8.5.6-1 fails to build on Arch
  because cbang (the client's library) does not compile against OpenSSL 4,
  which Arch now ships. Until that package is updated, build the client from
  this repository (section 3), which uses OpenSSL 3; the AUR's `fah-tray`
  works with it too.

## 5. First-time setup in Web Control

Folding@home's settings live in **Web Control**, a web page that talks to the
client on your computer. Click the tray icon and choose **Web Control**. It
opens https://v8-5.foldingathome.org/ in your browser. Do this on the same
computer the first time.

The first time, the page must reach the client directly on your computer.
If the browser asks whether the page may connect to apps and services on
your device (or devices on your local network), allow it: that is how the
page reaches the client. If the page says "No folding machines found", see
[Web Control says "No folding machines found"](#web-control-says-no-folding-machines-found).

Then set it up. The exact names of buttons and fields can differ a little
between Folding@home versions.

1. **Who gets the credit.** Either:
   - **Sign in** with a Folding@home account, or create one. While you are
     signed in, Web Control links this machine to your account, so you can
     check on it later from any browser; or
   - **set a name, team and passkey** in the machine's settings. The name is
     shown in Folding@home's public statistics. The team is a number (0 means
     no team). A passkey is a secret code that ties your work to your name;
     request your own with "Get Passkey" on Folding@home's
     statistics site (https://stats.foldingathome.org/tools; it is e-mailed
     to you), type it in yourself, and never post it anywhere.
2. **The GPU.** In the machine's settings, Web Control lists the GPUs the
   client found and whether Folding@home supports them. Turn on the ones you
   want to fold on. If your GPU is missing, see
   [GPU not detected](#the-gpu-is-not-detected).
3. **On battery** (laptops). Each resource group (most machines have only
   one) has an option to fold on battery. Turn it off, in every group, if you
   do not want folding on battery: the tray package's battery check then
   stops the client when you unplug and starts it again when you plug in
   (see [Laptops](#7-laptops)).
4. **Cause.** Choose the kind of research you would like to support, or leave
   it at "any".
5. Press **Fold**.

Your choices are saved by the client in `/var/lib/fah-client/client.db`.
`/etc/fah-client/config.xml` stays empty and does not need editing.

## 6. Using the tray

| Icon | Meaning |
| --- | --- |
| Green | Folding |
| Amber | Paused, or not folding yet (waiting for work, on battery, …) |
| Red | A work unit failed and is being retried, or the client gave up on a group after too many failures |
| Grey | The client is not running |

Hover over the icon to see what it is doing: the state, each work unit's
progress, points per day, and why auto-pause paused (for example "Auto-paused:
GPU in use by hl2_linux (34%)").

Click it (left or right) for the menu:

- **Web Control** opens Web Control.
- **Fold**, **Pause** and **Finish** (finish the current work, then stop).
- **Schedule**: fold only at the times you choose (see below).
- **Settings…** (see below).
- **About** shows the versions.
- **Quit and stop folding** stops the client (KDE asks for your password) and
  closes the tray. **Close tray only** closes just the tray.
- While the client is stopped, **Start folding** starts it.

**Auto-pause:** when a game or any other program keeps the NVIDIA GPU busier
than 8% for 5 seconds, folding pauses, and it resumes 30 seconds after the
GPU is free again (these are the defaults; change them in **Settings…**). It
only undoes pauses it made itself; when you pause, folding stays paused.

**Schedules:** to fold only at certain times, open **Schedule** in the
menu. The quickest way is one click on a ready-made schedule:

- **Add "Every day, 6:00 AM to 11:00 PM, then Finish"**
- **Add "Weekdays only, 6:00 AM to 11:00 PM, then Finish"**
- **Fold until…**: fold from now until a time you pick, for example
  tonight only.

**Add schedule…** opens a small form for your own: the days (or one date),
one or more times to fold ("6:00 AM to 12:00 PM" and "6:00 PM to 11:00
PM"), what happens at the end (**Finish**: the work unit in progress is the
last; **Pause**: stop at once), and optionally a cause such as Cancer.
Each schedule then has its own submenu to switch it off, edit or delete
it, and **Next:** in the menu says what happens next. To get the list of
causes, the form contacts api.foldingathome.org, the same server Web
Control uses.

Good to know:

- Pause, Fold or Finish from the menu always win until the next scheduled
  change, and auto-pause for games still works inside a scheduled time.
- Schedules never start a stopped client (the tooltip says so), and on a
  laptop the battery handling still stops folding on battery.
- **If a schedule was missed** (the computer was asleep or off, or you were
  logged out): by default a notification asks what to do. You can choose
  instead to apply it, pause, finish or skip.
- **Run schedules when logged out** (off by default) keeps the schedules
  working while nobody is logged in, through a small systemd timer of your
  own user. It normally asks for no password.

Everything about schedules is explained in
[tray/README.md](../tray/README.md#schedules).

**Settings…** in the tray menu opens the settings window. It stays open
until you close it, so you can change several things in a row; each change
applies at once, without a restart or a Save button, and is kept in
`~/.config/fah-tray/config.toml`. (Plasma closes a tray menu after every
click, so the settings are no longer in the menu itself.) It has three
groups:

- **Auto-pause**
  - **Auto-pause** on or off.
  - **GPU threshold**, **Pause after** and **Resume after**: pick a value,
    or choose **Custom…** and type one, then **Set**.
  - **Ignored programs**: programs that never pause folding. **Remove** one,
    **Ignore** one that is using the GPU right now, or type a name and
    **Add** it.
- **Fans**: everything about turning the fans up while folding (see
  [Fans while folding](#11-fans-while-folding)): **Fans while folding**,
  **After folding, fans go**, **Fan app** (with the CoolerControl token or
  the custom commands when one of those is chosen) and **Measure fan
  speeds** (**Measure now…**, and **Stop measuring** while it measures).
- **General**
  - **Pause/resume notifications**.
  - **Debug log**, with **Open debug log** and **Delete debug log…** (asks
    first; deletes the log and its older copy, nothing else).
  - **Start folding at boot**: whether the client starts when the computer
    starts. Changing it asks for your password. Turning it off does not
    stop folding now; it only means that after the next reboot the client
    stays off until you choose **Start folding**.
  - **Start the tray at login**: whether the tray icon starts when you log
    in. This does not decide whether folding starts; **Start folding at
    boot** does.
- At the bottom: **Open settings file**, **Reset to defaults…** (asks
  first) and **Close**.

Opening **Settings…** again brings the open window to the front (or, on
Wayland, may only make its taskbar entry ask for attention). A typed
value the tray does not accept is not used, and the window says why under
the field. The settings file can also be edited by hand; the tray reads it
again a second or two after you save it. Every setting is explained in the
window itself and in
[tray/README.md](../tray/README.md#the-settings-window).

## 7. Laptops

**Hybrid graphics.** Many laptops have two GPUs: a small one built into the
processor (Intel or AMD), which runs the desktop, and an NVIDIA GPU. The
NVIDIA GPU can switch itself off completely when nothing uses it, which saves
a lot of battery. Folding@home folds on the NVIDIA GPU.

**Games and the NVIDIA GPU.** On such a laptop, native Linux games run on the
built-in GPU unless you set the Steam launch option `prime-run %command%`
(right-click the game → Properties → General → Launch options). Proton
(Windows) games pick the NVIDIA GPU on their own. `prime-run` comes from the
`nvidia-prime` package:

```bash
sudo pacman -S --needed nvidia-prime
```

Auto-pause only sees, and only needs to see, games that run on the NVIDIA
GPU; a game on the built-in GPU does not slow folding down.

**On battery.** While the client runs, even when paused, it keeps the NVIDIA
GPU awake. So if you turned off folding on battery in Web Control (see
[First-time setup](#5-first-time-setup-in-web-control)), the tray package's
battery check stops the client when you unplug and starts it again when you
plug in. It is a system service, so it works even when the tray icon is not
running. The tray's tooltip then says "Stopped on battery". If you start the
client yourself while on battery (for example with **Start folding**), it
keeps running until the next time you unplug. Details:
[tray/README.md](../tray/README.md#on-battery).

**Letting the GPU sleep.** The tray never wakes the NVIDIA GPU by itself: it
only asks how busy it is while auto-pause needs to know, and first checks
whether the GPU is asleep. To check whether something else keeps it awake,
see [The NVIDIA GPU never sleeps](#the-nvidia-gpu-never-sleeps).

## 8. Updating

Go to the folder you cloned (in your home folder, if you followed section 2)
and fetch the changes:

```bash
cd ~/fah-cachyos
```

```bash
git pull
```

Then rebuild and reinstall both packages:

```bash
cd client
```

```bash
makepkg -si
```

```bash
sudo systemctl try-restart fah-client
```

```bash
cd ../tray
```

```bash
makepkg -si
```

```bash
pkill -x fah-tray; setsid -f fah-tray >/dev/null 2>&1
```

If makepkg says "A package has already been built, installing existing
package", you have built this version before, and it installs that build
again. After `git pull` that is fine: that package has not changed. To try
out another branch or your own commits, use `makepkg -sif`, which always
builds again: the version number may be the same. See
[CHANGELOG.md](../CHANGELOG.md) for what changed.

**Client 8.5.6.1** (a snapshot of Folding@home's next version, 8.5.7, see
section 3) only accepts Web Control from an `https://` Folding@home address,
such as https://v8-5.foldingathome.org/, or from the client's own port
(`http://127.0.0.1:7396`). The tray and `fahctl` are not affected. Going back
to 8.5.6 is safe; see
[Going back to 8.5.6](../client/README.md#8561-a-snapshot-of-upstream-master).

Installed from the AUR? Your AUR helper updates both, e.g. `paru -Syu`.

## 9. Uninstalling

If you turned on **Run schedules when logged out**, turn it off first
(Schedule menu), or run these two commands; the second only if nothing else
of yours needs "lingering":

```bash
systemctl --user disable --now fah-tray-schedule.timer
```

```bash
loginctl disable-linger
```

Then:

```bash
pkill -x fah-tray
```

```bash
sudo systemctl disable --now fah-client
```

```bash
sudo pacman -R fah-cachyos-tray fah-cachyos-client
```

Installed from the AUR? Then the packages are called differently:

```bash
sudo pacman -R fah-tray foldingathome
```

pacman leaves your data behind. Delete what you no longer want:

| Folder or file | What it holds | Delete with |
| --- | --- | --- |
| `/var/lib/fah-client` | The client's settings and identity, work in progress, downloaded science cores | `sudo rm -rf /var/lib/fah-client` |
| `/var/log/fah-client` | The client's logs | `sudo rm -rf /var/log/fah-client` |
| `~/.config/fah-tray` | The tray's settings and schedules | `rm -rf ~/.config/fah-tray` |
| `~/.local/state/fah-tray` | The tray's pause file, what the schedules remember, and the debug log | `rm -rf ~/.local/state/fah-tray` |
| `~/.cache/fah-tray` | The list of causes for the schedule editor | `rm -rf ~/.cache/fah-tray` |
| `~/.config/autostart/fah-tray.desktop` | Only there if you turned "Start the tray at login" off | `rm -f ~/.config/autostart/fah-tray.desktop` |

If you have set the XDG variables, each of the tray's folders follows its
own one, and only when it is an absolute path: `~/.config/fah-tray` is then
`$XDG_CONFIG_HOME/fah-tray`, `~/.local/state/fah-tray` is
`$XDG_STATE_HOME/fah-tray`, and `~/.cache/fah-tray` is
`$XDG_CACHE_HOME/fah-tray`. With an absolute `$XDG_CONFIG_HOME`, the
autostart file is `$XDG_CONFIG_HOME/autostart/fah-tray.desktop` instead;
remove that one rather than the path in the table.

Deleting `/var/lib/fah-client` also deletes the machine's identity: if you
install again later, it shows up as a new machine. With `fah-cachyos-client`
the `fah-client` system user is also left in place, which is usual on Arch
and harmless; the AUR's `foldingathome` deletes it.

## 10. Troubleshooting

### Folding starts after a reboot although I turned off "Start the tray at login"

That setting is only about the tray icon. The client starts at boot because
`sudo systemctl enable --now fah-client` enabled it. Turn off **Start
folding at boot** in the settings window (it asks for your password), or
run:

```bash
sudo systemctl disable fah-client
```

### Web Control says "No folding machines found"

Usually the client is fine and the browser is blocking the page from
reaching it.

**Two ways in.** Web Control can reach your client in two ways. To see
which one it uses, hover over the machine's name at the top of the
machine's page in Web Control:

- **Directly**, shown as "Direct client at 127.0.0.1:7396": the page in your
  browser talks to the client on your own computer. This works without an
  account, but only in a browser on that computer.
- **Through your account**, shown as "F@H ID" followed by the machine's ID:
  the client stays connected to Folding@home's servers, and the page reaches
  it through them. This works from any browser where you are signed in, but
  only for machines linked to your account, and only while both the client
  and the browser can reach Folding@home's servers.

A new client has a new identity and is not linked to your account yet, and
so is a reinstalled one whose `/var/lib/fah-client` was deleted. The first
time, Web Control must therefore reach it directly. When it does and you are
signed in, Web Control links the machine to your account by itself and says
"Auto-linking client".

**1. Check that the client answers.**

```bash
timeout 10 fahctl state | head -3
```

If this prints the first lines of the client's state, the client is running
and answering. If it prints an error or nothing, the client is the problem:
see `systemctl status fah-client` and
[Web Control does not show my machine](#web-control-does-not-show-my-machine).

**2. Check whether the browser reaches the client.** Watch the client's log:

```bash
tail -f /var/log/fah-client/log.txt
```

Reload Web Control, then look at the new lines. A line with `REQ` and
`GET /api/websocket` means the page reached the client. No new `REQ` line
means the browser never sent anything: it blocked the page. Press Ctrl+C to
stop watching.

**3. Allow Web Control in your browser.** Browsers now ask before a web page
may connect to programs on your own computer or to devices on your network.
If you said no, or the browser blocks it without asking, allow it for
`https://v8-5.foldingathome.org` only. Browsers rename and move these
settings often, so the steps below stick to what each browser's own pages
say; if your menus look different, follow the linked page.

- **Firefox and Firefox-based browsers such as Zen.** Firefox has two
  permissions. Web Control needs **Device apps and services** (apps and
  services on your own computer). **Local network devices** (other devices
  on your network) is not needed, because the client only listens on
  127.0.0.1. Mozilla explains both, and where to change them, in
  [Control personal device and local network permissions in Firefox](https://support.mozilla.org/kb/control-personal-device-local-network-permissions-firefox):
  in Firefox's settings, under **Privacy & Security**, **Permissions**, open
  the settings for **Device apps and services** and allow
  `v8-5.foldingathome.org`. Zen uses Firefox's permissions, but its menus
  can look different.
- **Chrome and Chromium.** Google's help page
  [Change site settings permissions](https://support.google.com/chrome/answer/114662?hl=en&co=GENIE.Platform%3DDesktop)
  calls this permission **Local network access** ("find and connect to any
  device on your local network or services on your local device"). To
  change it for Web Control only: on the Web Control page, select **View
  site information** to the left of the web address, then **Site
  settings**. Google's developer guide
  [Local Network Access](https://developer.chrome.com/docs/modern-web-guidance/guides/security/local-network-access)
  describes newer versions with two settings instead, **Local network** and
  **Loopback network**; Web Control needs **Loopback network**. Which names
  you see depends on your Chrome version.
- **Brave.** Web Control's own page says: "If you are using Brave browser,
  please use "Shields Down" for this site." Brave's own permission for this
  is called **localhost** ([Brave's announcement](https://brave.com/privacy-updates/27-localhost-permission/),
  2023: `brave://settings/content/localhostAccess`), and Brave's developers
  have said Brave is moving to Chrome's permission instead
  ([brave-browser issue 49608](https://github.com/brave/brave-browser/issues/49608)).
  Which one your version shows could not be checked here; look for both.

Ad blockers can block the page too: see the next section.

**4. Once the machine is linked.** After Web Control has linked the machine
to your account, it also finds it through your account. You can then block
the permission again if you prefer: the machine stays in the list, shown
as "F@H ID …". That way needs the internet: while your computer or
Folding@home's servers are offline, only the direct way works, and only
with the permission allowed. The tray is not affected by any of this. It is
a program on your computer, not a web page, and always connects to the
client directly.

### Web Control does not show my machine

- **Is the client running?** `systemctl status fah-client` should say
  "active (running)" (press `q` to leave).
- **The browser may block it.** See
  [Web Control says "No folding machines found"](#web-control-says-no-folding-machines-found).
  Ad blockers can block it too; for example uBlock Origin's filter list
  "Block Outsider Intrusion into LAN" does. Allow `v8-5.foldingathome.org`
  in your blocker.
- **The address of Web Control.** Since client 8.5.6.1 the client only
  answers Web Control at an `https://` Folding@home address (such as
  https://v8-5.foldingathome.org/) or at its own port
  (http://127.0.0.1:7396). It refuses `http://v8-5.foldingathome.org` and
  pages on other local ports, and says so in its log:

  ```bash
  grep "Access denied by Origin" /var/log/fah-client/log.txt
  ```

- **A brand-new machine** shows up in your Folding@home account only after a
  signed-in Web Control page on that computer has reached it once.
- **Right after booting** it can take a minute, longer if your Wi-Fi only
  connects after you log in. See
  [How fast Web Control sees changes](../tray/README.md#how-fast-web-control-sees-changes).

### A red "HTTP_SERVICE_UNAVAILABLE ... Please wait (503)" line in the log

A Folding@home server is busy and asks the client to try again later. The
client does that by itself. Nothing is wrong on your computer.

### "Connection refused" right after starting the client

The client needs a second or two after `systemctl start` before it accepts
connections. Wait a moment and try again.

### The GPU is not detected

- On NVIDIA, install OpenCL (`sudo pacman -S --needed opencl-nvidia
  ocl-icd`), then restart the client: `sudo systemctl restart fah-client`.
- In Web Control, check that the GPU is listed, supported, and turned on.
- The client's log says what it found:

  ```bash
  grep -i gpu /var/log/fah-client/log.txt
  ```

### The NVIDIA GPU never sleeps

- **The client itself keeps it awake** while it runs, even when paused.
  Only stopping the client lets the GPU sleep. That is what the battery
  feature does (see [Laptops](#7-laptops)).
- **Find out what holds the GPU:**

  ```bash
  sudo fuser -v /dev/nvidia*
  ```

  This lists every program that has the NVIDIA GPU open: besides
  `fah-client` and `FahCore_*`, often local AI apps, video tools, or a
  browser or game running on the NVIDIA GPU.
- **Check whether it is asleep** without waking it (don't use `nvidia-smi`
  for this: it wakes the GPU). First find the GPU:

  ```bash
  grep -l 0x10de /sys/bus/pci/devices/*.0/vendor
  ```

  It prints something like `/sys/bus/pci/devices/0000:01:00.0/vendor`. Use
  that folder:

  ```bash
  cat /sys/bus/pci/devices/0000:01:00.0/power/runtime_status
  ```

  `suspended` means asleep, `active` means awake.

### The laptop won't sleep while folding

That is the client's own setting, **Keep Awake**, not the tray. It is on by
default: while a work unit folds and the laptop runs on AC power, the client
asks systemd not to let the computer sleep. The client package's polkit
rule (`/usr/share/polkit-1/rules.d/10-fah-client.rules`, from Folding@home)
allows the client's own user to do that without a password. To see it:

```bash
systemd-inhibit --list
```

While the client holds it, the list has a line for `fah-client` with
"Prevent system sleep" (WHAT `sleep`, MODE `block`).

- **When it lets go:** the client checks every two seconds and allows sleep
  again about 30 seconds after nothing folds any more (you paused,
  auto-pause or a schedule paused, or the last work unit finished), or
  about 30 seconds after you unplug the charger. It only knows the laptop
  is on battery when Linux reports its charger as "Mains"
  (`/sys/class/power_supply/*/type`), as most laptops do; one that only
  reports USB-C chargers counts as never on battery, and stays awake
  while folding on battery too.
- **To let the laptop sleep while folding:** in Web Control, open your
  machine, click the cog ("Edit machine settings"), turn off **Keep
  Awake** under Scheduling, and press **Save**. It is a setting of each
  resource group: if you made more than one, unlock the advanced settings
  (the lock icon) to choose each group, and turn it off in each. `fahctl`
  cannot change it.

### Auto-pause does not pause for a game

- **Is folding running on the NVIDIA GPU?** Auto-pause only watches the GPU
  while a work unit folds on it.
- **Is the game on the NVIDIA GPU?** Native Linux games need
  `prime-run %command%` (see [Laptops](#7-laptops)).
- **Is the threshold too high?** Some games keep the GPU only 12-14% busy in
  quiet scenes. Lower **GPU threshold** in the settings window if needed.
- **Is the game in Ignored programs** (settings window, Auto-pause)?
- Turn on **Debug log** in the settings window, play for a minute, and
  look for lines starting with "GPU above":

  ```bash
  tail -n 50 ~/.local/state/fah-tray/debug.log
  ```

### Folding does not resume after a game

Hover over the tray icon: it says what keeps the pause going. If it is not a
game, press **Ignore** next to it under **Programs using the GPU now** in
the settings window (Settings… → Auto-pause → Ignored programs). If the
tooltip says "Auto-pause could not restart folding", choose
**Fold** in the menu.

### The tray icon does not appear

- The tray is made for KDE Plasma.
- Start it from the application launcher, or run `fah-tray` in a terminal to
  see its messages. "fah-tray is already running", after 20 seconds, means
  one is running already.

### The settings window or the schedule editor does not open ("qml6 is not installed")

When the settings window cannot open, a notification ("Settings window did
not open") says why, and the settings file opens in your text editor
instead: change it there and save, and the tray reads it again within a
second or two. For the schedule editor the notification is called "Schedule
not saved". If it says "qml6 is not installed": both windows need Qt's
`qml6` and Plasma's QML style:

```bash
sudo pacman -S --needed qt6-declarative qqc2-desktop-style
```

If it says "the tray has too many files open", nothing is missing: restart
the tray (Close tray only in the tray menu, then start Folding@home Tray
again from the application launcher) and see ["The tray is leaking open
files"](../tray/README.md#the-tray-is-leaking-open-files).

### "Cannot ask first: kdialog is not installed"

Deleting a schedule asks first in a small `kdialog` window:

```bash
sudo pacman -S --needed kdialog
```

### A schedule did not start folding

- Hover over the tray icon: it says what the schedule wants and what
  stands in the way, for example "the client is not running (schedules
  never start it)" or "paused: choose Fold to go on". A Pause from the
  menu wins until the next scheduled change.
- While you were logged out, schedules only run with **Run schedules when
  logged out** on. To see what that did:

  ```bash
  journalctl --user -u fah-tray-schedule
  ```

### A work unit does not go away when I dump it

Hover over the tray icon first: it says what the client waits for. Web
Control keeps showing "Paused" for a paused unit while the client dumps it.

- **"…its folding core has not stopped yet"**: the client sends the dump
  only once the folding program has exited. It asks it to stop, and kills
  it a minute later. A program stuck in the GPU driver (this can happen
  after the laptop wakes from sleep) may not even die then.
  [Save the log](#saving-the-clients-log), then restart the client:

  ```bash
  sudo systemctl restart fah-client
  ```

  If the unit is still there, reboot. After a restart the client sends the
  dump at once.
- **"…sending the dump report failed …; next try in …"**: the work server
  could not be reached, for example because Wi-Fi was not back yet after
  waking up. The client keeps trying, waiting longer each time (up to about
  8 minutes between tries, for about 6 hours). Nothing is lost by waiting.
  Once the network works, restarting the client sends it at once.

### Fold does nothing: no work unit, no error

Hover over the tray icon. On client 8.5.6, the most common cause is
**"Waiting for GPU …, which the client cannot use"**: a GPU is ticked in Web
Control, but the client could not use it when it started, for example
because it started while the NVIDIA driver was not ready yet. Client 8.5.6
then asks for no work at all, not even for the CPU, and shows nothing, until
it is restarted.

This package's client 8.5.6.1 (it reports 8.5.7) fixes this: it no longer
waits for a GPU it cannot use, and folds on the CPU meanwhile. `fah-client
--version` shows which one you have. The rest of this section is for 8.5.6,
which the AUR's `foldingathome` still builds. On 8.5.6,
[save the log](#saving-the-clients-log), then:

```bash
sudo systemctl restart fah-client
```

If the GPU is still not usable, see [The GPU is not detected](#the-gpu-is-not-detected),
or untick it in Web Control so the CPU folds meanwhile. Other waits the
tooltip names:

- **"N work units failed: waiting … before asking for new work"**: the
  client waits up to 17 minutes after failed units. Pause, then Fold, ends
  the wait.
- **"Asking for a work unit failed N times"**: usually no network; the
  client keeps trying.
- **"Finish is set and no work is left"**: choose Fold.

### The fans are not turned up while folding

Hover over the tray icon: a line starting with "Fans:" says why.

- **"no fan app found"**: open **Settings… → Fans → Fan app**. Under it, the
  window lists what was tried and why it cannot be used. For DAMX, check that
  its daemon runs (press `q` to leave):

  ```bash
  systemctl status damx-daemon
  ```

  If it does not, start it:

  ```bash
  sudo systemctl start damx-daemon
  ```

- **"measure the fan speeds first"**: a speed in RPM needs the table from
  **Settings… → Fans → Measure fan speeds** (see
  [Measuring](#measuring-the-fan-speeds)). Max works without it.
- **"on battery"**: the fans are never turned up on battery.
- **"DAMX is in its Quiet profile"**: choose another profile in DAMX
  (Balanced or Performance). In Quiet and Low-power the fans stay quiet.
- **"you changed them"**: you (or something else) changed the fans while
  the tray had them up, so the tray leaves them alone until folding stops.
  The next time folding starts, it turns them up again. To have them up
  now, choose something else under **Fans while folding**, then your usual
  choice again.
- **"sent to DAMX, but they run at …"**: the fan app took the setting, but
  the fans did not follow. The tray sends it again, three times at first
  and then every two minutes. Compare the three lines under **Settings… →
  Fans → Right now**: what the tray wants, what the app says and the real
  speed. If the fans are as fast as they get now (dust, an older laptop),
  measure them again.
- **Inside a schedule's window**, the window's own Fans choice counts, not
  the general setting. "Don't change the fans" means the tray does nothing.
- **None of these?** Turn on **Debug log** in Settings…. If something keeps
  the tray from turning the fans up for 5 seconds, it writes why. Press **Open
  debug log** there and look for "nothing was sent". Or in a terminal, if the
  log is in its usual place (`XDG_STATE_HOME` is not set):

  ```bash
  grep "nothing was sent" ~/.local/state/fah-tray/debug.log
  ```

To see the real fan speeds (what the tray measures):

```bash
find -L /sys/class/hwmon -maxdepth 2 -name 'fan*_input' -exec grep -H . {} +
```

No output means this computer has no fan speed sensor that Linux can read;
the tray then offers levels in percent instead of RPM.

### "Fans not put back" (DAMX and "Invalid argument")

DAMX 1.0.2-h1 sometimes fails to set the fans back to automatic on newer
kernels (CachyOS's 7.2 among them) with the error "Invalid argument". This
is a bug in DAMX's daemon, fixed on 16 November 2026 (pull request 261). The
fix is in the test version 1.1.0-pre of 17 December, but not in a stable
release yet. The tray tries three times, five seconds apart, then shows "Fans
not put back" and keeps trying every two minutes. The same notification comes
when DAMX says that the fans are back but they still run at the tray's speed.
Meanwhile:

- In DAMX, choose the **Quiet** profile, then your usual one again: in
  Quiet the driver puts the fans on automatic by itself.
- Or choose **Auto** in DAMX's fan settings (this can hit the same bug).
- A DAMX version with the fix ends the problem.

The tray remembers that the fans still have to go back
(`~/.local/state/fah-tray/fan-state.json`), also across a restart, until it
has worked.

### The fans went back too early, or stayed up too long

- They go back about 10 seconds after folding stops (pause, auto-pause, the
  client stopping, or the last work unit after Finish), not at once.
- A schedule's window puts them back at its end time, even while Finish
  keeps folding the last work unit.
- With **After folding, fans go: back to how they were**, they return to
  what the fan app was set to before the tray changed them, unless you
  changed them meanwhile. Choose **to auto** for automatic every time.
- The debug log (**Debug log** in the settings window) has a "fans:" line
  for every change and why.

### Saving the client's log

The client writes `/var/log/fah-client/log.txt`. Each start, and each new
day, moves the old one aside in the same folder, and the last 90 are kept.
pacman keeps them when the package is removed, but deleting that folder,
or reinstalling the system, loses them. Copy them before you do, and
before asking for help:

```bash
mkdir -p ~/fah-logs
```

```bash
sudo cp -r /var/log/fah-client/. ~/fah-logs/
```

```bash
sudo chown -R "$USER": ~/fah-logs
```

When the client started and stopped (also by the battery handling or a
schedule) is in systemd's journal:

```bash
journalctl -u fah-client --since "3 days ago" > ~/fah-logs/journal.txt
```

Before you share them, check that no passkey is in them. The client
writes it as `*****`, so this should show only stars:

```bash
grep -ri passkey ~/fah-logs
```

The logs also hold your Folding@home user name and team, and the
computer's name. With the client from this repository they also hold the
folder you built it in, and so your login name: look for "-ffile-prefix-map".

**On Windows** the log is `%APPDATA%\FAHClient\log.txt`, older ones are in
`%APPDATA%\FAHClient\logs` (or in the data folder you chose when
installing). In PowerShell:

```powershell
New-Item -ItemType Directory -Force "$HOME\Desktop\fah-logs"
Copy-Item "$env:APPDATA\FAHClient\log.txt", "$env:APPDATA\FAHClient\logs" "$HOME\Desktop\fah-logs" -Recurse
Get-ChildItem "$HOME\Desktop\fah-logs" -Recurse -File | Select-String passkey
```

When uninstalling on Windows, leave **Data** unticked: it deletes the
logs, work in progress and credits.

### More help

- [client/README.md](../client/README.md): how the client package works.
- [tray/README.md](../tray/README.md): every tray feature, its debug log,
  battery handling, Web Control timing and known limits.
- Still stuck?
  [Report a bug](https://github.com/Monkeygamer2010/fah-cachyos/issues/new?template=bug_report.yml).
  Please leave out your passkey, and anything else private, from logs and
  screenshots.

## 11. Fans while folding

Optional. While the client folds, the tray can turn the laptop's fans up
through your fan-control app (so the laptop runs cooler and slows down
less), and put them back when folding stops. It never raises them on
battery. See [tray/README.md](../tray/README.md#fans-while-folding) for every
rule.

The tray works with these apps. Only DAMX has been tried on a real laptop;
the others are built from their source code, tested only against
stand-ins, and marked "untested" in the settings window. Custom commands
are untested too.

| Fan app | Laptops | Set it up |
| --- | --- | --- |
| [DAMX](#damx) | Acer (Nitro, Predator) | nothing else |
| [NBFC-Linux](#nbfc-linux) (untested) | many laptops | its service runs, with a model config |
| [asusctl](#asusctl) (untested) | ASUS | your user is in the `wheel` (or `users`) group |
| [CoolerControl](#coolercontrol) (untested) | many computers | an access token |
| [Custom commands](#custom-commands) (untested) | anything else | two commands of your own |

Other popular apps are not built in, because a normal user cannot set a
fan level with them without typing a password each time
(LenovoLegionLinux, CoreCtrl, fan2go, thinkfan), because they have no fan
level to set (TUXEDO Control Center, fw-fanctrl and system76-power switch
whole profiles; LACT only sets graphics cards' fans), or because they write
raw embedded-controller addresses that depend on the model (MControlCenter).
Some of them can still be used through [custom commands](#custom-commands).

To start:

Open **Settings…** in the tray menu; everything below is in the window's
**Fans** group.

1. **Fan app**: leave it on **Auto-detect**, or choose your app. The lines
   under it show what was found.
2. **Measure fan speeds → Measure now…**, with the charger plugged in (see
   [Measuring](#measuring-the-fan-speeds)). On battery the button is greyed
   out and says why.
3. **Fans while folding**: choose Max or a speed in RPM.
4. Optional: in the [schedule editor](#6-using-the-tray), a schedule's
   **Fans** choice: the general setting, Max, a speed, or "Don't change the
   fans".

Hover over the tray icon while it folds: "Fans: 6,000 RPM (DAMX) until
5:00 PM: 6,050 and 5,900 RPM". The last two are the real speeds.

### DAMX

[DAMX](https://github.com/PXDiv/Div-Acer-Manager-Max) with its
Div-Linuwu-Sense driver, for Acer laptops. Tested with DAMX 1.0.2-h1 (its
daemon reports 0.5.2) on an Acer Nitro ANV15-51. Install DAMX as its own
instructions say; the tray needs nothing more. It talks to DAMX's daemon
the way DAMX's own window does, through `/var/run/DAMX.sock`, which needs no
password.

Check that the daemon runs and that DAMX offers fan control (in DAMX's
window, the fan speed controls show):

```bash
systemctl status damx-daemon
```

Max is DAMX's Max mode, which can spin the fans faster than any level in
its custom mode; levels and speeds in RPM stay at 99% or below, so only
Max uses Max mode. In DAMX's **Quiet** and **Low-power** profiles the tray does
not turn the fans up, as DAMX itself hides fan control there. If you change
the fans in DAMX while the tray has them up, the tray leaves them alone. If
putting the fans back fails with "Invalid argument", see
[Fans not put back](#fans-not-put-back-damx-and-invalid-argument).

DAMX reports the last fan level it was given, whatever the fans do. On the
laptop above the fans did what DAMX said every time. Other laptops may not:
opening DAMX's window, KDE's power profiles, `game-performance` and the
NitroSense (turbo) key write the laptop's thermal profile, and that could
change the fans without DAMX noticing. As a safety net the tray watches the
profile and the real speed, and sets the fans again when needed.

### NBFC-Linux

Untested. [NBFC-Linux](https://github.com/nbfc-linux/nbfc-linux) needs its
service running, with a config for your model (`sudo nbfc config --set
auto` picks one, as its own guide explains). Then check:

```bash
nbfc status
```

The tray talks to its service through `/run/nbfc_service.socket`, which
needs no password. NBFC has no Max mode of its own: Max is 100%.

### asusctl

Untested. [asusctl](https://gitlab.com/asus-linux/asusctl) (asusd) for ASUS
laptops. Its service lets members of the `wheel`, `users`, `sudo` and `adm`
groups change fan curves without a password. Check that your user is in
one of them and that your laptop has fan curves:

```bash
groups
```

```bash
asusctl fan-curve --get-enabled
```

ASUS laptops have no single fan level, so the tray gives every fan a flat
curve at the level it needs, on the active profile, and turns the curves
on; for automatic it turns them off. All curves are saved first, as
they are (switched on or off, flat or not, with their own temperatures),
and put back afterwards, to that profile by name. If you switch to
another profile while the tray has the fans up, the tray leaves that
profile's curves alone (they were never saved) and changes nothing until
you are back on the first. asusd keeps levels in steps of 1/255 and
shows them in percent, so a level can come back a percent off.

### CoolerControl

Untested. [CoolerControl](https://gitlab.com/coolercontrol/coolercontrol)
needs a login for every change. Make an access token once: in
CoolerControl, open the **Access** menu → **Access Tokens**, create one
with write access, and copy it. Then in the tray, open **Settings…**, choose
**CoolerControl** as the **Fan app**, paste the token into the **CoolerControl
access token** field that appears under it (a password field, shown only
while CoolerControl is chosen) and press **Save token**. The tray keeps it in
`~/.config/fah-tray/coolercontrol-token`, readable only by you.

The tray changes only CoolerControl channels named "fan…" that can be set
by hand, never pumps. CoolerControl's own Modes can also change those
channels; the tray then counts that as your change. A fan channel that
appears while the tray has the fans up is left alone, and the tray
changes nothing more until the fans go back; "automatic" afterwards
means the channels the tray changed, not others. It sends the token
only to `localhost`, never through a proxy, and checks just before each
request that the program listening on that port runs as root, so the
token is not sent to a program of an ordinary user. (It cannot tell
CoolerControl from another root service on that port. And the check and
the request are two steps: a program that took the port in the moment
between them, while CoolerControl restarts, could still receive it.) A
new token saved in the settings window is used at once.

### Custom commands

For any other fan app: choose **Custom commands** as the **Fan app** in the
settings window (Settings… → Fans), then fill in the three command fields
that appear below it, pressing **Set** after each:

- **Command to turn the fans up**: where it says `{percent}`, the level (1
  to 100) is filled in; where it says `{rpm}`, the target speed in RPM (or
  `max`). Use one of them, not both. A command with `{rpm}` gets the speed
  directly, so no measuring is needed for it. Keep the commands in the
  foreground: something a command starts that keeps its output open is
  stopped after 15 seconds if it is still in the command's process group,
  and the command counts as failed either way; something started in the
  background with its output elsewhere, or that left the group with
  `setsid`, is not stopped.
- **Command to put the fans back**: also run when the tray quits.
- **Command to read the fans** (optional): it should print what the fans
  are set to now. Without it, the tray cannot tell whether you changed the
  fans yourself, and putting back always runs the command above.

They run with `sh -c`, as you, so they must not need a password. Examples
(untested; check the commands in your app's own documentation):

| App | Turn up | Put back |
| --- | --- | --- |
| fw-fanctrl (Framework) | `fw-fanctrl use deaf` | `fw-fanctrl reset` |
| TUXEDO Control Center | `busctl call com.tuxedocomputers.tccd /com/tuxedocomputers/tccd com.tuxedocomputers.tccd SetTempProfileById s ID` with the ID of a profile you made for folding | the same with your usual profile's ID |

### Measuring the fan speeds

Fan apps take a level in percent, but the same level spins different
laptops at different speeds. **Measure now…** (Settings… → Fans → Measure
fan speeds) finds out which speed each level gives on this laptop:

- Plug in the charger first: measuring only runs on AC power, and
  unplugging stops it. (On a laptop that only reports USB-C chargers, the
  battery must say it is charging or full.)
- Not in a profile that keeps the fans quiet (DAMX's Quiet): measuring
  does not start then, and choosing Quiet meanwhile stops it; the profile
  then has the fans.
- Not while the tray has the fans up: pause folding first.
- After a warning, the fans spin up and down, loudly, for two or three
  minutes. Folding goes on meanwhile.
- **Stop measuring** in the settings window, or **Stop measuring fans** in
  the tray menu, stops it. Either way the fans go back to how they were. If
  a fan's speed sensor stops answering, measuring stops too, rather than
  saving a wrong speed.

Afterwards the settings window shows each fan's top speed ("CPU fan up to
5,400 RPM (Max mode 6,100)"), and **Fans while folding** offers speeds up to
it. The tray then turns a speed into levels, checks the real speed, and adjusts at
most three times. Measure again after changing the fan app or cleaning the
fans.

If the tray wants a speed in RPM before you measured, it asks once whether
to measure now. It never measures without asking.

### Safety

- The tray puts the fans back when it quits, at logout and at shutdown. It
  reads the fan app first: a change you made a moment ago stays (custom
  commands without a read command cannot tell, and just put back).
- Before it turns the fans up, and before measuring, it notes in
  `~/.local/state/fah-tray/fan-state.json` what to put back. If it crashed
  or the laptop lost power meanwhile, it puts the fans back at the next
  start, or within a minute while you are logged out if **Run schedules
  when logged out** is on. A put-back that fails stays noted until it
  works.
- If you switch fan apps while a put-back is waiting, it is done with the
  app that turned the fans up, never with the new one.
- On a laptop that only reports USB-C chargers, the fans count as on
  battery unless a charger is online or the battery says it is charging
  or full.
- To put them back by hand at any time: choose Auto in your fan app.
