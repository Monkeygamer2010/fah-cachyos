# fah-tray

A KDE Plasma system tray icon for the Folding@home v8 client, written in
Rust. On Windows the client draws its own tray icon; on Linux it has none.
This replaces it, and adds three things: folding pauses by itself while a
game (or anything else) needs the NVIDIA GPU, and resumes afterwards;
[schedules](#schedules), so it folds only at the times you choose; and
[fans while folding](#fans-while-folding), which turns the laptop's fans up
through your fan-control app while it folds and puts them back afterwards.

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
  auto-pause off in the settings window while it holds a pause
- what the client waits for without showing it in Web Control, read from
  the client's own state (`waits.rs` says which part of the client each
  line comes from; see also
  [Troubleshooting](../docs/INSTALL.md#fold-does-nothing-no-work-unit-no-error)):
  - "Waiting for GPU …, which the client cannot use: no new work until the
    client restarts or the GPU is unticked in Web Control": client 8.5.6
    asks for no work at all while a ticked GPU is not usable
  - "Work unit 3 is being dumped, but its folding core has not stopped
    yet": the dump waits for the folding program to exit
  - "Work unit 5: sending the dump report failed 6 times; next try in
    45 s", and the same for asking for work, downloads and results
  - "3 work units failed: waiting 4 min before asking for new work"
  - "Finish is set and no work is left: choose Fold to get new work"
  - "The client stopped after too many failed work units; choose Fold to
    try again"
- progress of each work unit ("CPU work unit: 42.4%")
- points per day, when the client reports them
- "Stopped on battery" while the battery check has stopped the client
  because the laptop runs on battery (see [On battery](#on-battery)); it
  starts again when you plug in. This is only shown in the tooltip, never as a
  notification.
- the schedule in use (see [Schedules](#schedules)), for example
  "Scheduled: folding until 11:00 PM, then Finish", "Scheduled: folding for
  Cancer until 11:00 PM, then Pause" or "Scheduled: next fold at 6:00 PM";
  or what keeps it from folding: "Scheduled to fold until 11:00 PM, but the
  client is not running (schedules never start it)" or "Scheduled to fold
  until 11:00 PM, but paused: choose Fold to go on"
- the fans (see [Fans while folding](#fans-while-folding)): "Fans: 6,000 RPM
  (DAMX) until 5:00 PM: 6,050 and 5,900 RPM" or "Fans: Max (DAMX) while
  folding: 6,100 and 5,900 RPM" while the tray has them up, with their real
  speed; "Fans: Max sent to DAMX, but they run at 2,000 and 1,900 RPM;
  trying again" if they do not follow; or why they are not up: "Fans: not
  turned up on battery", "Fans: not turned up: DAMX is in its Quiet
  profile, which keeps the fans quiet", "Fans: not turned up: measure the
  fan speeds first (Settings… → Fans)", "Fans: you changed them, so the
  tray leaves them alone"; and "Fans: could not be put back (...); trying
  again"
- "Settings not used, defaults instead (line 2: ...)" if the settings file
  has a mistake; see [The settings file](#the-settings-file). The same for
  the schedule file: "Schedules not used: the schedule file has a mistake
  (...)"

## The menu

Left or right click opens it.

| Item | What it does |
| --- | --- |
| Web Control | Opens https://v8-5.foldingathome.org/ with `xdg-open` |
| Fold | Folds in all resource groups (like `fahctl fold`) |
| Pause | Pauses all groups (like `fahctl pause`) |
| Finish | Finishes the current work units, then stops (like `fahctl finish`). On a paused client it sends Fold first, since "finish" alone does not unpause. |
| Schedule | Fold at the times you choose; see [Schedules](#schedules) |
| Settings… | Opens the settings window: every setting, changed at once; see [The settings window](#the-settings-window) |
| Stop measuring fans | Only while the fan speeds are being measured: stops it, and the fans go back |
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
`nvidia-utils`) which processes use the GPU and how busy each keeps it. It
asks through a small helper process, so NVIDIA's library never runs inside
the tray (see [A helper process for each reading](#a-helper-process-for-each-reading)).

**When it asks.** Only while a work unit is running on an NVIDIA GPU (a game
could start), or while auto-pause holds a pause and waits for the GPU to be
free. Never while you have paused, the client is stopped or not connected,
the client waits for work, or it folds on the CPU only. On a CPU-only setup
auto-pause has nothing to do.

- **What counts:** any process that keeps the GPU more than 8% busy for 5
  seconds in a row (the defaults; see [The settings window](#the-settings-window)).
  No list of games is needed, so Steam, Lutris, Heroic, emulators and
  anything else are all covered. Quiet scenes in some games keep the GPU
  only 12-14% busy, which is why the defaults are this low.
- **Which GPU a game uses:** on a hybrid laptop, native Linux games run on
  the built-in GPU unless you set the Steam launch option `prime-run %command%`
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
  that and does not pause again until the GPU has been free once. A reading
  that failed does not count as free.
- **Turning it off** in the settings window while it holds a pause folds again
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

### A helper process for each reading

NVIDIA's library is not part of the tray, and anything it forgets to give
back stays in the program that loaded it. With driver 620.85.02, the
readings left open files ("eventfds") behind in the tray, about a thousand
in a few hours of folding, until it could not open any more: Settings…
failed with "Too many open files".

So the tray never loads NVIDIA's library itself. For each reading it starts
its own program again as `fah-tray --read-gpu` (a hidden option), which asks
NVML once, prints the answer and exits. Whatever the library left behind ends
with it. In `ps` and System Monitor the helper is called `fah-tray-gpu`; you
rarely see it, as it runs for a moment every 2 seconds, and only while the
tray needs readings. The power-state check above still comes first, in the
tray, so while the GPU sleeps no helper is started at all.

The helper may take 10 seconds. If it gives no answer (it failed or crashed)
or takes longer (it is then stopped), that reading counts as failed, as a failed NVML call always
did: the tooltip says "Auto-pause off: reading the GPU failed: …" until a
reading works again. (If readings keep failing during a pause, folding goes
on after the usual delay: better that than a pause that never ends.)

**What was measured.** With driver 620.85.02, loading NVIDIA's library,
starting it, shutting it down and unloading it 50 times left 50 eventfds
open; doing the same with the library kept loaded left 2. So each fresh
start of the library costs one, which nothing gives back. The author of
all-smi, another GPU monitor, saw the same with driver 580.178.04
([all-smi issue 489](https://github.com/lablup/all-smi/issues/489)).

20 readings with the helper took 0.351 seconds, 0.225 of them processor
time, on the laptop the tray was tried on. That is about 11 ms of processor
time every 2 seconds, which is why there is still one helper for each
reading, and not one that keeps running. To see what one reading costs on your
computer, time 20 of them while a work unit folds on the NVIDIA GPU (while
the GPU sleeps, each run ends at once). This needs tray 0.5.1 or newer (fish
and bash):

```bash
bash -c 'time (for i in $(seq 20); do fah-tray --read-gpu >/dev/null; done)'
```

Divide the times by 20. Each run prints the programs using the GPU as one
line of JSON; drop `>/dev/null` to see it.

## Schedules

Fold only at the times you choose: for example every day from 6 AM to
11 PM, only on weekdays, or just tonight until midnight. Everything is in
the **Schedule** submenu of the tray menu. Nothing is scheduled until you
add a schedule.

### The Schedule menu

Its title says whether schedules are in use: "Schedule: on", "Schedule:
off", or "Schedule: not used" when the schedule file has a mistake. It
starts with a reminder that Fold, Pause and Finish in the tray menu win
until the next scheduled change. Then, from top to bottom:

| Item | What it does |
| --- | --- |
| **Use schedules** | The switch for all schedules at once. Each schedule keeps its own on or off. |
| Next: … | What happens next, and when: "Next: Finish at 11:00 PM", "Next: start folding at 6:00 AM tomorrow", "Next: switch to Cancer at 8:00 PM", "Next: nothing within a week" |
| One submenu per schedule, e.g. **Weekdays: on** | The schedule in words ("Weekdays, 6:00 AM to 11:00 PM, then Finish"), its cause and its fans, then **On** (a checkbox), **Edit…** (opens the editor) and **Delete…** (asks first) |
| **Add schedule…** | Opens the editor for a new schedule |
| **Add "Every day, 6:00 AM to 11:00 PM, then Finish"** | Adds this schedule in one click |
| **Add "Weekdays only, 6:00 AM to 11:00 PM, then Finish"** | The same, Monday to Friday |
| **Fold until…** | Folds from now until the time you pick, then Finish or Pause. Picking a new time replaces the last "Fold until" that has run. |
| **If a schedule was missed** | What to do about a change that was missed; see [Missed schedules](#missed-schedules) |
| **Run schedules when logged out** | See [Running when logged out](#running-when-logged-out) |
| **Open schedule file** | Opens `schedule.toml` in your text editor |

Each choice under **If a schedule was missed** and **Run schedules when
logged out** has a line in the menu that explains it. A schedule you add
(with a preset, the editor or Fold until…) is switched on, and so is "Use
schedules". If it covers the present moment, folding starts right away.

If the schedule file has a mistake, the menu says what and where, and
offers only **Open schedule file** and **Start over without schedules…**
(asks first, then replaces the file with an empty one). No schedule runs
until the file is fixed, and the menu never writes over it meanwhile.

### The editor

**Add schedule…**, **Edit…** and **Fold until…** open one small window
(a QML form shown by Qt's `qml6`, in Plasma's look):

- **Name**: optional; left empty, it is named after the days, e.g.
  "Weekdays".
- **When**: the days it repeats on (with **Every day**, **Weekdays** and
  **Weekends** buttons), or **Once, on:** a date. A one-time schedule
  switches itself off after it has run.
- **Fold at these times**: one or more windows, each a start and an end
  time, with **Add another time** and **Remove**. An end at or before the
  start is on the next day ("10:00 PM to 2:00 AM").
- **When a window ends**: **Finish** (the work unit in progress is the
  last, then folding stops) or **Pause** (folding stops at once; the work
  unit waits).
- **Cause**: "My usual cause (whatever the client is set to)" or one of
  the causes (see [Causes](#causes)).
- **Fans**: "Use the general setting (…)", "Max", "This speed:" with a
  number in RPM (or "This level:" in percent where the fan speeds cannot be
  read), or "Don't change the fans" (see
  [Fans while folding](#fans-while-folding)).
- **This schedule is on** (when editing).
- Warnings, shown before you save: windows of this schedule, or of another
  schedule that is on, that overlap.

**Fold until…** shows a shorter form: "Fold from now (2:15 PM) until:" a
time, then Finish or Pause, the cause and the fans. **Cancel** or closing
the window changes nothing.

Times show as 12-hour (2:15 PM) or 24-hour (14:15) clock, as your language
setting has it.

### Causes

The client folds for one cause at a time: its "cause" setting, the same
one Web Control shows. "Any" lets Folding@home choose. A schedule can ask
for a cause while its windows last:

- The list is made the way Web Control makes it: from
  `https://api.foldingathome.org/project/cause` (the same server Web
  Control uses), without "unspecified", sorted, with "any" first. Today
  that is Any, Alzheimer's, Cancer, COVID-19, Diabetes, Huntington's,
  Influenza and Parkinson's.
- **The editor contacts api.foldingathome.org** each time it opens, with
  `curl`, and waits at most 1.5 seconds before it shows the form (an
  answer that comes later is still kept for next time). The answer is kept
  in `~/.cache/fah-tray/causes.json`. Without a network, the last answer or
  the built-in list is used. A cause added by Folding@home later shows by
  its raw name (e.g. "malaria").
- The tray only ever sends the client a cause from that list, with the
  client's own config command, so Web Control shows the change.
- **A cause applies from the next work unit**: the one in progress
  finishes for the cause it was fetched for.
- When the window ends, the cause goes back to what it was before, unless
  you changed it yourself meanwhile (in Web Control, say); then yours stays.

### What wins

- **You, until the next change.** Schedules act only at their changes: a
  window starting (Fold), ending (Finish or Pause) or switching cause.
  Pause, Fold or Finish from the tray menu (or Web Control, or `fahctl`)
  in between wins until the next scheduled change.
- **Auto-pause, inside a window.** A game still pauses folding, also when
  the window starts while the game runs, and auto-pause folds again once
  the game is done. If the window ends during the game, its end action
  still counts: with Finish, the work unit is finished after the game;
  with Pause, folding stays paused after the game.
- **The battery, on battery.** The battery check (and each group's "on
  battery" setting) still stops folding on battery; schedules never undo
  that.
- **A stopped client stays stopped.** Schedules never start the client;
  the tooltip says so: "Scheduled to fold until 11:00 PM, but the client
  is not running (schedules never start it)". Changes wait until it runs
  again. They are then checked against the schedules as they are by that
  time: a start still counts if any window is open, and an end if its
  schedule is still on. You may rename that schedule and change its times
  meanwhile. If you delete it, its end is dropped, unless another schedule
  that is on ends at the same moment: then that one's end is made. (Edited by
  hand in the file, do not change its name and its times at once: the tray
  then takes it for another one.) A one-time schedule stays on until its end
  was made.
- **Overlapping windows**, of one schedule or several, fold until the last
  of them ends, and that window's end action (Finish or Pause) is used.
  The editor warns about overlaps.
- **Switching a schedule off** (or deleting it, or turning off "Use
  schedules") during its window does not stop folding; choose Pause or
  Finish for that. Its cause is switched back.
- **A mistake in the schedule file** stops nothing and changes nothing: the
  schedules wait until it is fixed. What they missed meanwhile then counts as
  [missed](#missed-schedules).
- **Local time**, as the computer's clock shows it. On the days the clocks
  change for daylight saving time, a start in the hour that is skipped
  (2:30 AM when 2:00 becomes 3:00) happens at 3:00, and a time that comes
  twice (when 3:00 becomes 2:00 again) counts the first time.

### Missed schedules

A change is *missed* when nothing was running to make it: the computer was
asleep or off, or you were logged out (and "Run schedules when logged out"
was off). The tray notices when it next checks (after wake-up or login).
Only the latest missed change counts, and only if what it wants differs
from what the client is doing: a missed start while the client folds
anyway asks nothing.

**If a schedule was missed** decides what then happens:

| Choice | What happens |
| --- | --- |
| **Ask me** (default) | A notification asks "Missed the 6:00 AM start (schedule "Every day"). The client is paused. What now?" with the buttons **Apply (fold)**, **Pause**, **Finish** and **Skip**. It stays until you answer or close it; closing it leaves folding as it is. If the desktop's notifications cannot show buttons, a small kdialog window asks instead. |
| **Apply it** | Does what the schedule wants now, without asking |
| **Pause** | Pauses folding, without asking |
| **Finish** | Finishes the current work unit, then stops, without asking. A client that is paused has nothing to finish and stays paused. |
| **Skip** | Leaves folding as it is. A missed one-time schedule is deleted; a repeating one skips only that time. |

Afterwards a short notification always says what was done, e.g. "Missed
the 6:00 AM start: folding now" or "Missed the 11:00 PM Finish
(yesterday): skipped".

### Running when logged out

The tray icon runs only while you are logged in. **Run schedules when
logged out** (off by default) makes the schedules work the rest of the
time too, for example to start folding at 2 AM on a computer that sits at
the login screen.

- **How:** a systemd *user* timer, `fah-tray-schedule.timer`, starts
  `fah-tray --run-schedule` at the start of every minute. That run checks
  the same schedule file with the same code as the tray, tells the client
  what to do, and ends. Normally your timers stop when you log out;
  *lingering* (`loginctl enable-linger`) keeps them running from boot to
  shutdown. Nothing runs as root.
- **Turning it on** runs `systemctl --user enable --now
  fah-tray-schedule.timer`, then `loginctl enable-linger` if lingering is
  not on yet. **Turning it off** disables the timer again and turns
  lingering off, but only if the tray turned it on. If lingering cannot be
  turned on, the timer is disabled again; a notification says what went
  wrong.
- **Passwords:** none, normally. Turning lingering on or off for yourself
  is allowed by polkit's defaults
  (`org.freedesktop.login1.set-self-linger`). If your system's polkit
  rules differ, KDE shows its usual password dialog. The tray installs no
  polkit rule, and none that skips a password.
- **One at a time:** exactly one thing acts on the schedules. The tray
  takes a lock when it starts and keeps it while it runs; a timer run that
  finds it taken ends at once. When you close the tray, the timer takes
  over within a minute.
- **Changes on time** are made at their time, within a minute. **Missed
  changes** follow "If a schedule was missed", except that with "Ask me"
  the timer changes nothing and the tray asks at your next login. What the
  timer did about a missed change is shown as a notification then.
- The menu shows it as on only while both the timer is enabled and
  lingering is on; it checks every minute. If the timer is not installed
  or is masked, it says so and cannot be changed.

What the timer did (fish and bash):

```bash
journalctl --user -u fah-tray-schedule
```

It logs only the changes it made and problems, not every run. To turn it
off by hand, for example before uninstalling:

```bash
systemctl --user disable --now fah-tray-schedule.timer
```

```bash
loginctl disable-linger
```

(the second only if nothing else of yours needs lingering).

### The schedule file

`~/.config/fah-tray/schedule.toml` is created on first run. The menu and
the editor rewrite it (with an explanation at the top), the same way as
`config.toml`, so comments of your own in it get lost. You can edit it by
hand too: the tray notices within a few
seconds, without a restart. A mistake is shown with its line number, and
no schedule runs until it is fixed. For example:

```toml
on = true
if_missed = "ask"           # ask, apply, pause, finish or skip

[[schedule]]
name = "Weekdays"
on = true
days = ["mon", "tue", "wed", "thu", "fri"]
windows = [{ start = "06:00", end = "23:00" }]
end_action = "finish"       # or "pause"
cause = "usual"             # or e.g. "cancer"
fans = "max"                # or "6000 rpm", "70%", "leave"; left out: "general"

[[schedule]]
name = "Movie night"
on = true
date = "2026-12-24"         # instead of days: one date
windows = [{ start = "18:00", end = "02:00" }]
end_action = "pause"
cause = "usual"
fans = "leave"
```

Times are in 24-hour form in the file. `fans` may be left out: it is then
"general" (the setting **Fans while folding**), and the tray leaves it out
when it writes the file. Tray 0.4.0 refuses the whole file if any schedule
has a `fans` key: before going back to it, set every schedule's Fans to
the general setting in the editor (saving rewrites the file without the
key; remove a hand-written `fans = "general"` too), turn **Fans while
folding** off, and check in your fan app that the fans are back as they
were (0.4.0 does not put them back). What the tray remembers between
checks (the last check, the cause to switch back to, a change waiting to
be made) is in `~/.local/state/fah-tray/schedule-state.json`.

## Fans while folding

Folding keeps the processor and graphics card busy for hours, and a laptop
runs cooler (and throttles less) with its fans turned up. The tray can do
that for you: while the client folds, it asks your fan-control app to turn
the fans up, and puts them back when folding stops.

The tray never writes to the fans itself; that needs root. It asks an app
that already runs as a system service and lets normal users in, without a
password, the same way the app's own window does:

| Fan app | How the tray asks it | Tested |
| --- | --- | --- |
| [DAMX](https://github.com/PXDiv/Div-Acer-Manager-Max) (Acer, with its Div-Linuwu-Sense driver) | its daemon's socket, `/var/run/DAMX.sock` | yes, on an Acer Nitro ANV15-51 with DAMX 1.0.2-h1 |
| [NBFC-Linux](https://github.com/nbfc-linux/nbfc-linux) | its service's socket, `/run/nbfc_service.socket` | untested |
| [asusctl](https://gitlab.com/asus-linux/asusctl) (ASUS) | its command, `asusctl`: a flat fan curve on the active profile | untested |
| [CoolerControl](https://gitlab.com/coolercontrol/coolercontrol) | its web API on `localhost:11987`, with an access token you make once | untested |
| Custom commands | two commands of your own, for any other app | untested (only against stand-ins) |

"Untested" means built from the app's source code and tested against
stand-ins, not on a real computer. Apps that need a password every time,
or cannot set a level, are not built in; see
[docs/INSTALL.md](../docs/INSTALL.md#11-fans-while-folding).

**What the fans do.** Outside schedules, **Fans while folding** (in the
settings window, Settings… → Fans) decides: Off, Max (the app's Max mode), a speed in RPM, or, where
the fan speeds cannot be read, a level in percent. A schedule can choose
for its own windows (in the editor): the general setting, Max, a speed, or
"Don't change the fans". When windows overlap, the one that started last
decides, as for the cause.

- **Up** within a few seconds of folding starting, also when a schedule
  starts it, right after the tray starts, and when the charger is plugged
  in.
- **Back** about 10 seconds after folding stops: a pause, auto-pause, the
  client stopping, or Finish once the last work unit is computed (its
  upload does not count). A schedule's window puts them back at its end
  time, even when Finish keeps folding past it: a window from 8:00 AM to
  5:00 PM with Max turns them to Max at 8:00 AM and back at 5:00 PM. The
  general setting then waits until folding stops, or until you choose Fold
  again.
- **After folding, fans go** "back to how they were": what the app was set
  to before the tray turned them up, read and remembered first. If you
  changed the fans meanwhile, they stay as you set them. Or "to auto": the
  app's automatic mode, always, also if you changed them while folding.
- **Your own changes win while folding.** If the app shows something else
  than what the tray set, twice in a row, you changed the fans: the tray
  leaves them alone until nothing wants them up any more, or until you make
  a new choice under Fans while folding. Automatic counts only once the fans
  have really slowed down, because DAMX also says "automatic" when it could
  not read the fans. What the app shows right after the tray starts, the
  laptop wakes, the charger changes, the fan app's service restarts or the
  thermal profile is written is not taken as yours. (So if you choose
  automatic in the app and another thermal profile within half a minute, the
  fans go up again.)
- **Never on battery.** On battery the fans are not turned up, and fans the
  tray turned up go back at once; they go up again when the charger is
  back, if something still wants them up. (On a laptop that only reports
  USB-C chargers, the fans count as on battery unless a charger is online
  or the battery says it is charging or full.)
- **DAMX's Quiet and Low-power profiles** mean hands off: the fans are not
  turned up (DAMX hides Max and manual fan control in Quiet too), and the
  tooltip says so. When you leave the profile while the client still folds,
  they go up again.
- **Safety.** The tray puts the fans back when it quits, also at logout
  and shutdown, reading the app first so a change you made a moment ago
  stays (custom commands without a read command cannot tell, and just put
  back). Before it turns them up (and before measuring) it notes in
  `~/.local/state/fah-tray/fan-state.json` what to put back, so after a
  crash, logout or reboot the tray (or the logged-out runner, with "Run
  schedules when logged out" on) puts them back when nothing should hold
  them up any more. The record stays until putting back has worked, and
  belongs to the app that turned the fans up: after you switch apps, that
  app puts them back, never the new one.

**How the tray makes sure.** What a fan app says is not always what the fans
do: DAMX, for one, reports the last number it was given. So every 2 seconds
the tray asks itself what the fans should be now, looks at what they really
do, and closes the difference:

- **After every change it reads the real speed**, for Max and automatic too.
  Max must reach 85% of the measured Max speed within 12 seconds, a level
  must come close to its measured speed, and after a put-back each fan must
  leave the tray's speed within 20 seconds. Without a measured table it
  compares with what it saw before.
- **If they do not follow, it sends the setting again**, 3 times in all.
  Then a notification says so (once), and it is sent every 2 minutes until
  it works. The same if the app refuses the setting. (On a laptop at 60 °C
  or more, automatic may be as fast as the tray's setting: then it is only
  tried again, without a notification.)
- **While the fans are up**, it looks at their speed every 10 seconds and
  asks the app every 30 seconds.
- **Some laptops may reset the fans when the thermal profile is written**,
  without the app noticing. DAMX's window writes the profile when it opens,
  and so do KDE's power profiles, `game-performance` and the laptop's own
  key. The tray watches `/sys/firmware/acpi/platform_profile` and sends its
  setting again after each write. The same after sleep, a charger change or a
  restart of the fan app's service.
- **Some drivers set an old fan level again** when the charger changes: if
  that is the tray's own level and nothing wants the fans up, they go back.

Much of this is a safety net. On the one laptop measured so far (an Acer
Nitro V15, ANV15-51, with DAMX) the fans did what they were told every time:
Max took at most 5 seconds, automatic left it within 5 and needed half a
minute to calm down, and writing the Balanced or Performance profile changed
nothing. Quiet, the charger and sleep were not measured. Other laptops may
differ; all times and limits are in one place, `fah-tray/src/fans/limits.rs`.

**Settings… → Fans** shows all three under "Right now", while the window is
open: what the tray wants, what the app says, and the real speed.

**RPM, not percent.** Fan apps take a level in percent, and the same level
spins different laptops at different speeds. So the tray measures this
laptop once, with **Measure now…** (Settings… → Fans → Measure fan speeds):
only on AC power, not in DAMX's Quiet profile, and only after a warning, the
fans step from 10% to the top level for two or three minutes while the tray
reads their speed, finds the lowest level that still spins each fan, and
measures the app's Max mode separately. The fans go back to how they were
afterwards, also when you stop it. The table is kept in
`~/.local/state/fah-tray/fan-speeds.json`, and the settings window shows
each fan's top speed ("CPU fan up to 5,400 RPM (Max mode 6,100)").

One RPM target is for both fans; a fan that cannot spin that fast runs at
its own top speed. After setting the levels, the tray waits until the
speed settles, reads it, and nudges the levels at most three times to get
within 150 RPM or 4%; then it stops adjusting and remembers the levels that
worked. Without a table it asks once whether to measure now (it never
measures without asking) and leaves the fans alone meanwhile.

Measuring does not start while the tray has the fans up: pause folding
first.

The speed comes from the kernel's hwmon sensors
(`/sys/class/hwmon/hwmon*/fanN_input`, readable without root), as DAMX's own
window reads it. With DAMX's driver that is the device named "acer": fan1
is the CPU fan, fan2 the GPU fan. Without any fan sensor, the settings
window offers levels in percent instead and says why.

**What the tray sends to DAMX.** One JSON request per connection to
`/var/run/DAMX.sock`, waiting at most five seconds for each whole reply
before the next:
`{"command": "get_all_settings", "params": {}}` to read the fan levels
(`fan_speed`, which DAMX reports as text) and the thermal profile, and
`{"command": "set_fan_speed", "params": {"cpu": 70, "gpu": 70}}` to set
them (numbers, not text). 0,0 is automatic; 100,100 is the firmware's Max
mode, sent only for Max; levels and speeds in RPM stay between 1 and 99. Every reply's "success" is checked. DAMX
writes each request to its log, so while the tray has the fans up it asks
every 30 seconds (every 10 while the settings window is open), not more
often. The real speed comes from the sensors, without asking DAMX.

## The settings window

**Settings…** in the tray menu, just above About, opens one window with
every setting. It stays open until you close it, so you can change several
things in a row. (A Settings submenu had to be opened again for every
change: on Plasma a tray app's menu is a plain Qt menu, and Qt closes a
menu as soon as an item in it is chosen. A tray app cannot change that.)

Only one settings window opens at a time: **Settings…** again brings the
open one to the front (on Wayland, KWin may only highlight it in the task
bar). Like the schedule editor, it is a small QML file run by Qt's `qml6` in
Plasma's own style. If it cannot open, a notification says why and the
settings file opens in your text editor instead, so the settings are never
out of reach.

**Every change applies at once**, without a Save button and without
restarting the tray, and is saved in `~/.config/fah-tray/config.toml`; a
pause in progress goes on under the new settings. A choice from a list or
a ticked box applies the moment you make it. A typed value (Custom…, a
program name, a command, the access token) applies when you press the
button next to it (Set, Add, Save token) or Enter. If the tray does not
accept it, the window says why in red under the field and the setting
stays as it was. The window only ever sends what you just did, so a
setting changed some other way while it is open (in the settings file,
say) is never put back to an old value: the window shows the new value
within a second.

The window has three groups:

| Setting | What it does | Choices |
| --- | --- | --- |
| **Auto-pause** | | |
| Auto-pause | Pause folding while a game or another program needs the NVIDIA GPU, and fold again once it is done. | on (default), off |
| GPU threshold | A program counts as using the GPU when it keeps the GPU busier than this. | 3, 5, 6, **8**, 10, 15, 20 %, or Custom… (1-100) |
| Pause after | How long a program must stay above the threshold before folding pauses. | 2, 3, **5**, 10, 15 s, or Custom… (1-60) |
| Resume after | How long the GPU must be free before folding starts again. | 10 s, **30 s**, 1 min, 2 min, 5 min, or Custom… (5-3600 s) |
| Ignored programs | Programs that never pause folding; a name ending in * matches every name starting with the rest. | see below |
| **Fans** | Turn the laptop's fans up through your fan app while the client folds. | |
| Fans while folding | How fast the fans run while the client folds; schedules can choose their own. | **Off**, Max, speeds in RPM up to the measured top speed, or Custom speed… (500-20,000 RPM); levels in percent where the fan speeds cannot be read |
| After folding, fans go | Where the fans go about 10 seconds after folding stops. If you changed them meanwhile, "back to how they were" leaves them as they are, "to auto" does not. | **back to how they were** (what the app was set to before the tray turned them up), to auto (the app's automatic mode) |
| Fan app | The app the tray asks to change the fans; only DAMX has been tried on a real laptop. | **Auto-detect**, DAMX, Custom commands, and, marked untested: NBFC-Linux, asusctl, CoolerControl |
| Command to turn the fans up | Runs to turn the fans up; where it says {percent} or {rpm}, the level (1 to 100) or the target in RPM (or max) is filled in. | only shown with Custom commands chosen |
| Command to put the fans back | Runs to put the fans back, also when the tray quits. | the same |
| Command to read the fans | Optional: prints what the fans are set to now, so the tray can tell when you changed them yourself. | the same |
| Measure fan speeds | Spins the fans up and down for two or three minutes, on AC power, to learn which RPM each level gives. | Measure now… (asks first), Stop measuring |
| **General** | | |
| Pause/resume notifications | Show a notification when auto-pause pauses or resumes folding; error messages always show. | on (default), off |
| Debug log | Write what the tray sees and does (auto-pause, schedules, fans) to a log file, to find out why something happened. | off (default), on; **Open debug log** and **Delete debug log…** next to it |
| Start folding at boot | Start the Folding@home client when the computer starts; turning this off does not stop folding now, and the tray icon has its own setting, Start the tray at login. | on or off, as systemd has it (KDE asks for your password to change it) |
| Start the tray at login | Start this tray icon when you log in to Plasma; whether folding itself starts with the computer is the setting Start folding at boot. | on (default), off |

Defaults are in bold. At the bottom of the window: **Open settings file**
opens `config.toml` in your text editor, **Reset to defaults…** asks first,
then sets every setting above except "Start folding at boot" and "Start
the tray at login" back to its default, and **Close** closes the window.

- **Custom…**, the last entry of a list, opens a field under it with the
  allowed range; type a whole number and press **Set**. A number outside
  the range, or anything else, is refused with a message saying what is
  allowed. A custom value then shows in the list as e.g. "12% (custom)".
- **Ignored programs** lists the names in the list, each with **Remove**.
  **Programs using the GPU now** lists the programs in the last GPU
  reading by name, with how busy each kept the GPU, each with **Ignore**. The
  window never makes the tray read the GPU (that could wake it up), so this
  list is only filled while a work unit folds on the NVIDIA GPU. The field
  below takes a process name as `ps -o comm= -p <pid>` shows it (at most 15
  characters); **Add** adds it. The folding cores (`FahCore_*`) and the
  desktop (`kwin_wayland`, `kwin_x11`, `Xwayland`, `Xorg`, `plasmashell`)
  are always ignored.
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
- **Without an NVIDIA GPU** the auto-pause settings are greyed out with
  "Unavailable: no NVIDIA GPU found"; the others work. The whole window
  also works while the client is stopped.
- **Fan app** lists under it what auto-detect found ("DAMX: found (daemon
  0.5.2)", "NBFC-Linux (untested): not running (no service socket)").
  Auto-detect tries DAMX, NBFC-Linux, CoolerControl and asusctl, in that
  order; it never picks the custom commands by itself. With
  **CoolerControl** chosen, a password field takes its access token
  (**Save token**); the tray keeps it in
  `~/.config/fah-tray/coolercontrol-token`, readable only by you, never in
  `config.toml`, and the window never shows it again. With **Custom
  commands** chosen, the three commands (turn up, put back, and an
  optional one that reads) each have a field and **Set**; see
  [docs/INSTALL.md](../docs/INSTALL.md#custom-commands).
- **Measure now…** asks first, then measures (see
  [RPM, not percent](#fans-while-folding)). It is greyed out, with the
  reason under it, while measuring cannot start, for example on battery
  ("Cannot measure now: the laptop runs on battery: plug in the charger
  first"). While it measures, the window shows how far it got and **Stop
  measuring**; the tray menu then also has **Stop measuring fans**, so you
  can stop it without the window.
- **Delete debug log…** asks first ("The debug log, and the older copy the
  tray keeps (debug.log.old), will be deleted and cannot be brought
  back."), then deletes `debug.log` and `debug.log.old` in
  `~/.local/state/fah-tray/` and nothing else. A notification says what
  was deleted, or why it could not be. With Debug log on, a new log starts
  right away.

### The settings file

`~/.config/fah-tray/config.toml` is created on first run. Every change in
the settings window rewrites it, with each setting explained in a comment, so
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
fans_while_folding = "off"   # or "max", "6000 rpm", "70%"
fans_after_folding = "back"  # or "auto"
fan_app = "auto"             # or "damx", "nbfc", "asusctl", "coolercontrol", "custom"
fan_command_up = ""          # the last three: only for custom commands
fan_command_down = ""
fan_command_read = ""
```

You can also edit it by hand. Numbers must be whole numbers (`8`, not
`8.5`). No restart is needed: the tray notices within a second or two that
the file was saved, reads it again and uses it, and an open settings window
shows the new values.

If the file has a mistake, or cannot be read (it is not UTF-8 text, say), at
start-up or when you save it, the tray uses all the defaults, the tooltip
says where the mistake is (e.g. "Settings not used, defaults instead (line
2: invalid type: floating point `8.5`, expected u32)"), and the settings
window shows the same at the top and greys out every setting kept in that
file. **Open settings file** and **Reset to defaults…** still work, and so
do "Start folding at boot" and "Start the tray at login". That way a change
in the window never overwrites the file you are fixing.

### Debug log

To find out why auto-pause paused, or did not resume, what a schedule
did, or what the fans did and why, turn on **Debug log** in the settings
window (Settings… in the tray menu). The tray then writes one line per event to
`~/.local/state/fah-tray/debug.log`, each starting with the time in UTC:

- programs above the threshold, with their percentages
- pausing and why; spikes that were not counted, and why; the countdown
  starting, restarting (and which program restarted it) and running out
- Pause and Fold sent, the client confirming them, retries
- the pause file written, deleted, found and taken over (or not)
- GPU readings switched on and off, the client coming and going, a
  reading that failed ("cannot read the GPU: …", once until it changes)
- settings changed in the settings window (and the settings file read
  again after you saved it by hand), the window opened and closed
- schedules: each change made (Fold, Finish, Pause, the cause), missed
  changes and your answers, the schedule file saved or read again, the
  editor opened and closed, "Run schedules when logged out" switched
- fans (lines starting with "fans:"): what the tray tells the fan thread
  when it changes (the client folding or paused, the schedule window, a
  new fan setting), everything it sends and why, with the real speed
  before and after, what it did not take for your change, measuring step by
  step (each level and every fan's speed, the result and the put-back), and
  the put-back when the tray quits. If something keeps the tray from turning
  the fans up, or from setting them again, for 5 seconds, it says why
  ("nothing was sent for 6 s: …")
- "slow: the tray needed 2.4 s for one event (…)" if something held up the
  tray's main loop
- how many files the tray has open, of how many it may have ("open files:
  41 of 1024"): when the tray starts, every 10 minutes, and whenever the
  number has grown by 100 since the last such line. It should stay about
  the same however long the tray runs; see
  ["The tray is leaking open files"](#the-tray-is-leaking-open-files)

To read the last lines (fish and bash):

```bash
tail -n 50 ~/.local/state/fah-tray/debug.log
```

or `tail -f ~/.local/state/fah-tray/debug.log` to watch it live (Ctrl+C
stops), or press **Open debug log** in the settings window. Above 1 MB the
log is renamed to `debug.log.old` and a new one is started, so the two never
take more than about 2 MB. It holds program names, resource group names,
schedule names and what the tray did, nothing else. Program names can say
what you run, so look through it before you share it. Turn it off again
when you are done; **Delete debug log…** deletes it and its older copy.

### Files

| Path | What |
| --- | --- |
| `~/.config/fah-tray/config.toml` | Settings |
| `~/.config/fah-tray/schedule.toml` | [Schedules](#the-schedule-file) |
| `~/.local/state/fah-tray/schedule-state.json` | What the schedules remember between checks |
| `~/.cache/fah-tray/causes.json` | The list of causes, as api.foldingathome.org last gave it |
| `$XDG_RUNTIME_DIR/fah-tray-editor.qml` | Only while the schedule editor is open |
| `$XDG_RUNTIME_DIR/fah-tray-settings.qml`, `fah-tray-settings.json` | Only while the settings window is open: the window, and what it shows |
| `~/.local/state/fah-tray/pause.json` | Only while auto-pause holds a pause |
| `~/.local/state/fah-tray/debug.log`, `debug.log.old` | Only with the debug log on (until Delete debug log…) |
| `~/.local/state/fah-tray/fan-state.json` | What the tray did to the fans: whether it has them up, what to put back, a put-back still to do |
| `~/.local/state/fah-tray/fan-speeds.json` | The measured fan speeds (Measure fan speeds) |
| `~/.config/fah-tray/coolercontrol-token` | Only with CoolerControl: your access token, readable only by you |
| `~/.config/autostart/fah-tray.desktop` | Only while "Start the tray at login" is off |

`$XDG_CONFIG_HOME`, `$XDG_STATE_HOME` and `$XDG_CACHE_HOME` replace
`~/.config`, `~/.local/state` and `~/.cache` when they are set to an
absolute path. Without `$XDG_RUNTIME_DIR` (normally `/run/user/<uid>`),
the files listed under it go in `~/.local/state/fah-tray/`.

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

This builds **the commit you have checked out**, on a branch or not, so
commit any changes first. What gets installed is always a commit you can
point to.

The PKGBUILD finds the repository through its own location (`$startdir`).
That means plain `makepkg` works, but clean-chroot tools
(`extra-x86_64-build`, `makechrootpkg`) cannot see the repository and will
fail. `namcap PKGBUILD` reports the same thing as
`E: File referenced in $startdir`. Its other expected findings:
- "Missing Maintainer tag"
- `Unused shared library .../ld-linux-x86-64.so.2`, which is normal for Rust
  programs
- "Dependency included, but may not be needed" for `curl`,
  `foldingathome`, `kdialog`, `libnotify`, `qqc2-desktop-style`,
  `qt6-declarative`, `systemd` and `xdg-utils`. The tray starts their
  programs (`curl`, `kdialog`, `notify-send`, `qml6`, `systemctl`,
  `loginctl`, `xdg-open`), the settings window and the schedule editor use
  Plasma's QML style, and the tray talks to the client over the network,
  none of which namcap can see.
- `python3` is an "uninstalled dependency" of the battery check:
  `/usr/bin/python3` belongs to the `python` package, which is a
  dependency.

The package installs:

| Path | What |
| --- | --- |
| `/usr/bin/fah-tray` | The program |
| `/usr/share/applications/fah-tray.desktop` | "Folding@home Tray" in the app menu |
| `/etc/xdg/autostart/fah-tray.desktop` | Starts the tray when you log in to Plasma |
| `/usr/lib/systemd/user/fah-tray-schedule.timer`, `fah-tray-schedule.service` | [Running schedules when logged out](#running-when-logged-out); off until you turn it on |
| `/usr/share/icons/hicolor/scalable/apps/fah-tray-*.svg` | The four icons |
| `/usr/share/doc/fah-cachyos-tray/` | This README and LEARNING.md |
| The [battery and network extras](#battery-and-network-extras) | See that section |

The autostart entry has `OnlyShowIn=KDE;`, so it only starts in Plasma
sessions. To turn it off, use "Start the tray at login" in the settings
window (Settings… in the tray menu), or System Settings → Autostart. Starting it twice is harmless; the second copy notices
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
- A schedule's cause is set as Web Control sets it:
  `{"cmd": "config", "config": {"cause": "cancer"}}`. The client then shows
  it in `config.cause`, so Web Control shows the change too.
- The client ignores a `state` command whose time, in whole seconds, is not
  later than the previous one's, and remembers that time even across
  restarts. The tray therefore keeps state commands at least 1.1 seconds
  apart, also across reconnections.

If the client is not running or restarts, the tray tries again every second,
so it shows the client again within a second or two of it starting. A
client that stops or restarts is normal and is not logged as an error.

The [timer run](#running-when-logged-out) (`fah-tray --run-schedule`) opens
the same connection for a moment: it reads the state, sends what the
schedules want (state commands 1.1 seconds apart, as above), and closes it.

## Development

Layout of this directory:

| Path | What |
| --- | --- |
| `fah-tray/` | The Rust project (`Cargo.toml`, `Cargo.lock`, `src/`) |
| `icons/`, `*.desktop` | Installed by the PKGBUILD |
| `extras/` | The battery check (`fah_tray_battery.py` and its tests), its service, udev rule and drop-in, the network-online drop-in, and the schedule timer and its service |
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

runs all the tests. None needs a client, a GPU or a fan app, and none
reaches yours: they use a recording of real 8.5.6 messages
(`src/testdata/fah-client-8.5.6.json`, with the values that identify that
client replaced by placeholders), made-up GPU readings, time zones and
clocks, and stand-ins for the other programs. A few things to know:

- Where Qt's `qml6` is installed, three tests also run the settings window
  itself, offscreen. It chooses every setting as shown, and every one must
  come back unchanged. Without `qml6` they are skipped;
  `FAH_TRAY_QML_TESTS=1 cargo test` makes them fail instead, as the package
  build does.
- One test makes the GPU reader crash on purpose and prints a "panicked"
  message; that is expected.

- A random test runs a pretend laptop for hours of pretend time, with
  everything happening at random moments, and fails if the fans are ever
  wrong for longer than allowed (`src/fans/sim.rs`).
  `FAH_TRAY_LONG_TEST=100 cargo test at_random` runs more of it.

The battery check's tests (Python), from this directory:

```bash
cd extras
```

```bash
python3 -m unittest -v test_fah_tray_battery
```

One more test, inside `fah-tray/`, talks to a client that is running:

```bash
cargo test live_client -- --ignored --nocapture
```

It connects, reads the state, then sends Fold and Pause (or the other way
round) and checks the client follows. **This really changes the client's state**, so it may fetch a work
unit if the client can reach the internet.

To run your build without installing it, choose **Close tray only** in the
installed tray's menu, then use `cargo run`. The icons only
show once they are installed under `/usr/share/icons` (or copied to
`~/.local/share/icons/hicolor/scalable/apps/`).

[LEARNING.md](LEARNING.md) walks through the code for Rust beginners.

## Troubleshooting

The install guide has the [troubleshooting list](../docs/INSTALL.md#10-troubleshooting):
the settings window that does not open, games that do not pause folding,
schedules that did not fold, the fans, the client itself and more.

- <a id="the-tray-is-leaking-open-files"></a>**"Folding@home tray is leaking
  open files"**: a notification shown once when the tray has used up 80% of
  the files it may have open. Something in it does not give them back, and
  after a while windows and helpers can no longer start. Restarting the
  tray clears it (Close tray only, then start Folding@home Tray again from
  the application launcher). Please [report
  it](https://github.com/Monkeygamer2010/fah-cachyos/issues) with the debug
  log: turn on Debug log first if it was off, and the "open files" lines
  show how fast the number grows. To count them yourself (fish and bash;
  `-x` leaves out the tray's short-lived helpers, `fah-tray-gpu` and
  `fah-tray-sched`):

  ```bash
  ls /proc/$(pgrep -o -x fah-tray)/fd | wc -l
  ```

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
- The tray notices a hand edit of the settings file by its time, size or
  inode (a new file an editor renames into place). An edit that keeps the
  file's size, written in place within a few milliseconds of the tray's
  own save, could go unnoticed until the next one; no real edit is that
  quick.
- Schedules act within a second while the tray runs, and within a minute
  through the timer when you are logged out. A computer that is asleep or
  off makes no change at all; see [Missed schedules](#missed-schedules).
- The cause is one setting for the whole client. If you change it in Web
  Control during a window, the schedule leaves it; but a work unit already
  downloaded keeps the cause it was fetched for.
