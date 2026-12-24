# Changelog

What changed in each version of the two packages, newest first.

- **fah-cachyos-tray**: the tray icon. Its version is in `tray/PKGBUILD`.
- **fah-cachyos-client**: the Folding@home client package. Its version is
  normally Folding@home's plus a package release number (`pkgrel`), which
  goes up when this repository changes the package but Folding@home's
  release stays the same. 8.5.6.1 is the exception: a snapshot of
  Folding@home's unreleased next version, 8.5.7.

To update, see [Updating](docs/INSTALL.md#8-updating).

## 2026-12-24: tray 0.5.1, client 8.5.6.1-2

### Client 8.5.6.1-2

- Only for moving from the AUR's `foldingathome`: the new `fah-client` user
  gets the number (UID) of the old one, so the client can open the identity,
  settings and work units it left behind. With another number it could not.
  If you have 8.5.6.1-1 installed, nothing changes for you; there is no need
  to rebuild.

### Tray 0.5.1

- **The fans are now kept right all the time, not just set.** Max sometimes
  did not come on, or the fans did not go back after a pause. In a test on
  the laptop where that happened, DAMX and the fans did what they were told
  every time, so most likely the tray had not told them: it waited 20, 30 or
  60 seconds in several cases, could take something else for a change of
  yours, and stood still while Plasma did not answer. Every 2 seconds it now
  compares what the fans should be with what they really do, and closes the
  difference:
  - **Faster**: up within a few seconds, also right after the tray starts or
    the charger is plugged in (it waited 20), and back 10 seconds after
    folding stops (it waited 60). After Finish, they go back once the last
    work unit is computed, not after its upload.
  - **"To auto" is always automatic**, also after you changed the fans while
    folding. "Back to how they were" still leaves your change alone.
  - "You changed the fans" is believed only when the app says so twice, and
    automatic only once the fans have slowed down: DAMX also says automatic
    when it could not read them.
  - **A safety net for other laptops:** it reads the **real speed** after
    every change, because DAMX only reports the last number it was given.
    Fans that do not follow get the setting again, 3 times; then a
    notification says so, and it is sent every 2 minutes. It also sets them
    again after the **thermal profile** was written (DAMX's window opening,
    KDE's power profiles, `game-performance`, the laptop's own key), in case
    that resets them. On the laptop it was tested on, neither was needed.
  - Why Max sometimes came on only when Settings was opened is still not
    known. If the fans should be up and nothing is sent for 5 seconds, the
    debug log now says why.
  - **Settings… → Fans → Right now** shows what the tray wants, what the app
    says and the real speed; the tooltip shows the real speed too, and the
    debug log why each thing was sent and the speeds before and after.
  - While the tray has the fans up, their speeds cannot be measured any more:
    pause folding first.
- **Plasma can no longer hold up the tray.** While Plasma's panel restarted,
  the whole tray waited for it, and the fans heard nothing meanwhile. The
  icon now has a thread of its own. ksni 0.3.9, the library for the icon,
  also fixes tooltips and icons that were not updated.
- **Fixed: after a few hours of folding the tray ran out of open files.**
  With NVIDIA driver 620.85.02, the GPU readings for auto-pause left open
  files ("eventfds") behind in NVIDIA's NVML library, about a thousand in a
  few hours, until the tray reached its limit of 1024 and Settings… failed
  with "Too many open files". The tray no longer loads NVIDIA's library at
  all: each reading is done by a short-lived helper, the tray's own program
  started as `fah-tray --read-gpu` (called `fah-tray-gpu` in `ps`), which
  prints the answer and exits, taking anything the library left behind with
  it. The GPU's power state is still checked first, from `/sys`, so no helper
  starts while the GPU sleeps. A helper that gives no answer, or takes more
  than 10 seconds (it is then stopped), counts as a failed reading, as before.
  What was measured: loading and unloading the library 50 times left 50
  eventfds open, and with the library kept loaded 2; all-smi, another GPU
  monitor, saw the same with driver 580.178.04
  ([its issue 489](https://github.com/lablup/all-smi/issues/489)). 20 readings
  with the helper took 0.351 seconds, 0.225 of them processor time. See
  [tray/README.md](tray/README.md#a-helper-process-for-each-reading).
- **Security fix in the battery check.** It runs as root, but Python loaded
  files from the home folder of the client's user, `/var/lib/fah-client`:
  whatever controlled that user (which has no other rights) could have run
  its own code as root. It now loads nothing from there.
- **Folding no longer goes on all night after a game.** If a schedule's
  window ended while you played and the laptop slept, the missed end was
  taken as done, and folding started again after the game.
- **Restarting the tray always leaves one running.** The new one gave up
  after 2 seconds, while the old one may take up to 15 to put the fans back.
- **The mouse wheel no longer changes settings** in the settings window and
  the schedule form when the mouse is over a list: it scrolls.
- **Less work when nothing happens.** The fans' memory file was written, and
  synced to the disk, every 2 seconds, about 43,000 times a day, even with
  the fans Off; now only when something changes. The fan sensors are read
  only after a change, every 10 seconds while the tray has the fans up, and
  while the settings window is open. DAMX is asked every 30 seconds, not
  every 2, while putting the fans back waits for its Quiet profile to end.
- **Auto-pause:** one failed GPU reading no longer ends your choice to fold
  while a game runs, and old readings and messages go away when readings
  stop. The rows under "Programs using the GPU now" keep their place, so a
  click on Ignore no longer gets lost, and it always ignores the program that
  was shown when you pressed the button.
- **Fans:** a clock that is set back no longer stops the checks (fans that
  were up stayed up), and DAMX starting late after a power cut no longer
  counts as "you changed them". Choosing another fan app and then the first
  one again, while that one still had to put the fans back, no longer turns
  them down while folding. A setting that an app took for one fan only is
  finished, not taken for yours.
- **Schedules:** a change that waits for the stopped client is checked
  against your schedules as they are when it is made. A Finish goes when you
  switch its schedule off or delete it (also if the tray crashed just then),
  but not when you give it another name or other times, and a start stays as
  long as any window is open. Finish as the answer to a missed start says
  that a paused client has nothing to finish. A missed Finish is no longer
  taken as done while one group still folds beside an auto-paused one.
- **Schedules, smaller things:** a mistake in the schedule file for a moment
  no longer folds over your pause or loses a question's answer, and an end
  during it counts as missed. Changing only a schedule's cause no longer
  starts folding. An answer given while the client is stopped is asked for
  again, not lost. What you change while the logged-out runner is still busy,
  just after logging in, now counts. Two schedules never get the same name
  ("Weekdays (2)"). Nothing is saved over a schedule file with a mistake any
  more, not by an answer to a question either, and a question's button never
  does something else than it says, also if the schedule was edited meanwhile.
- Waking up from sleep no longer drops the connection to the client for a
  second. "Start the tray at login" shows a change made in System Settings.
  While you are logged out, the journal no longer gets the same line about
  the fan app every minute.
- **`makepkg` builds the commit you have checked out**, also after switching
  branches and for a commit that is on no branch; before, it could go on
  building the first branch without a word.
- **A safety net for open files.** The debug log says how many files the
  tray has open, of how many it may have ("open files: 41 of 1024"): at
  start-up, every 10 minutes, and whenever the number has grown by 100. If
  it passes 80% of the limit, one notification says the tray is leaking
  open files, that restarting the tray clears it, and asks for a report
  with the debug log.
- **"Settings window did not open" says what went wrong.** Only a missing
  `qml6` suggests installing `qt6-declarative` ("qml6 is not installed").
  "Too many open files" now says to restart the tray, and any other problem
  is given as it is ("qml6 could not be started: …"). The schedule editor
  uses the same words.

## 2026-12-15: tray 0.5.0

### Tray 0.5.0

- **A settings window instead of the Settings menu.** On Plasma a tray menu
  closes after every click, and a tray app cannot keep it open (Plasma
  shows it as a plain Qt menu, which closes when an item is chosen), so
  changing several settings meant opening the menu again each time. Now
  **Settings…** in the tray menu opens one window with every setting and
  action the menu had, in the same groups (Auto-pause, Fans, General) and
  with the same one-line descriptions. It stays open until you close it,
  and each change applies at once, as in the menu. Typed values (Custom…,
  program names, commands, the CoolerControl token) apply when you press
  Set, Add or Save token, and the window says in red why one was not
  accepted. **Settings…** again brings the open window to the front. If it
  cannot open, a notification says why and the settings file opens
  instead. The kdialog dialogs for settings are gone; kdialog still asks
  before a schedule is deleted. See
  [tray/README.md](tray/README.md#the-settings-window).
- **The settings file is read again after a hand edit**, within a second
  or two, so a restart is no longer needed, and the settings window never
  writes an old value over it: it only sends what you just changed.
- **Delete debug log…** next to the Debug log setting: asks first, then
  deletes `debug.log` and `debug.log.old` (nothing else) and says so in a
  notification; with the debug log on, a new log starts right away.
- **Stop measuring fans** in the tray menu while the fan speeds are being
  measured, so measuring can be stopped without the window. **Measure
  now…** is greyed out, with the reason, while measuring cannot start (on
  battery, for example).
- **Fans while folding**: the tray can turn the laptop's fans up while the
  client folds, and put them back afterwards. New in the settings window,
  all under **Fans**: **Fans while folding** (off, Max, or a speed in RPM),
  **After folding, fans go** (back to how they were, or to auto), **Fan
  app** and **Measure fan speeds** (Measure now…). The tooltip says what
  the fans do, for example "Fans: 6,000 RPM (DAMX) until 5:00 PM", or "Fans: Max (DAMX)
  in a few seconds" while the tray waits after it starts, the laptop
  wakes or the charger changes. The debug log has a "fans:" line for
  each change and why, for measuring step by step, for what the tray
  tells the fan thread, and for the put-back when the tray quits. See
  [docs/INSTALL.md](docs/INSTALL.md#11-fans-while-folding).
- **Through a fan-control app** that already runs as a system service and
  needs no password: **DAMX** (tested with DAMX 1.0.2-h1 on an Acer Nitro
  ANV15-51 with the Linuwu-Sense driver), **NBFC-Linux**, **asusctl** and
  **CoolerControl** (built from their source and tested only against
  stand-ins, so marked untested), or **custom commands** of your own
  (untested too). Auto-detect picks the one
  that answers. The tray never writes to the fans itself and adds no
  password rule.
- **Speeds in RPM**: **Measure now…** (on AC power, after a
  warning; two or three minutes) finds out which RPM each fan level gives
  on your laptop. The tray then sets the level for the speed you chose,
  checks the real speed and corrects it a few times at most. Where the
  speed cannot be read, the settings window offers levels in percent
  instead.
- **Schedules** choose for each window: the general setting, Max, a speed,
  or leave the fans alone. A window's fans go back at its end time, even
  while Finish keeps folding.
- **Your own changes win**: if you change the fans yourself, the tray
  leaves them alone until nothing wants them up any more. Never on
  battery: the fans go back at once when you unplug, and up again when you
  plug in. DAMX's Quiet and Low-power profiles keep the fans quiet.
- **Safety**: the fans are put back when the tray quits (also when you log
  out or it is stopped with a signal). What the tray changed is remembered
  in `~/.local/state/fah-tray/fan-state.json` until it was put back, so
  after a crash or a reboot the tray, or the logged-out schedule runner,
  puts the fans back. A put-back that fails (DAMX's "Invalid argument" bug)
  is tried again, and you are told.
- **The schedule editor** has a Fans choice.
- The debug log now says "debug log turned off" as its last line when you
  turn it off, and "debug log turned on" only when it starts.
- A settings file that cannot be read (not UTF-8 text) is no longer
  replaced by the defaults at start-up: it counts as a mistake, like one
  with a typo, and is left for you to fix.
- **Docs:** why the laptop does not sleep while the client folds on AC
  power (the client's own Keep Awake setting, and where to turn it off);
  see [docs/INSTALL.md](docs/INSTALL.md#the-laptop-wont-sleep-while-folding).
- The tray now quits cleanly on SIGTERM, SIGINT and SIGHUP, like the
  menu's Quit (through a signal handler: programs the tray starts, such
  as the browser or kdialog, still get these signals as usual).
- A schedule's `fans` is written to `schedule.toml` only when it is not
  the general setting. Going back to tray 0.4.0 keeps your schedules only
  if no schedule has a `fans` key (0.4.0 refuses the whole file
  otherwise): set every schedule's Fans to the general setting in the
  editor (saving rewrites the file without the key; a hand-written
  `fans = "general"` must go too). And 0.4.0 does not put fans back: turn
  **Fans while folding** off first, then check in your fan app that the
  fans are back as they were (while a put-back still waits, the tooltip
  says it could not be put back yet), then go back.

## 2026-12-10: documentation, issue form

- **Docs:** the README says which systems the packages are for
  ([Works on](README.md#works-on)), and bugs are reported with a
  [form](https://github.com/Monkeygamer2010/fah-cachyos/issues/new?template=bug_report.yml)
  that asks for versions, the tray's tooltip and logs, and reminds you to
  leave out your passkey and other private details. No package changes.

## 2026-12-10: documentation

- **Docs:** [docs/INSTALL.md](docs/INSTALL.md#web-control-says-no-folding-machines-found)
  explains Web Control's "No folding machines found": the direct and
  account routes, checking the client, and what to allow in Firefox, Zen,
  Chrome and Brave. "Fold does nothing" now says that client 8.5.6.1 fixes
  the GPU wait. No package changes.

## 2026-12-09: client 8.5.6.1-1

### Client 8.5.6.1-1

- **Built from Folding@home's development version**, which already calls
  itself 8.5.7: fah-client-bastet `master` at `7c4363ae` (2026-10-18), with
  cbang `0a139593`. 8.5.6.1 is this package's own name for it. It sorts
  between 8.5.6 and 8.5.7, so the real 8.5.7 will install as an upgrade.
  See [client/README.md](client/README.md#8561-a-snapshot-of-upstream-master)
  for the exact commits, why these, and how the package goes back to
  release tags once 8.5.7 is out.
- **Why:** two fixes Folding@home has not released yet. A folding core that
  does not stop when the client pauses it (upstream issue #448, mostly
  after suspend) is now always killed after a minute, time asleep does not
  count towards that minute, and the work unit carries on from its last
  checkpoint instead of being dumped; a core that stops making progress is
  restarted. And Fold no longer does nothing while a GPU that is ticked in
  Web Control cannot be used: the client no longer waits for it.
- **What you may notice:** Web Control works only from an `https://`
  Folding@home address (such as https://v8-5.foldingathome.org/) or from the
  client's own port, `client.db` becomes readable by the client only, and
  the client checks the certificates of the servers it talks to. The full
  list is in upstream's changelog, installed as
  `/usr/share/doc/fah-cachyos-client/CHANGELOG.md`.
- Going back to 8.5.6 is safe (same database format).
- Still built against OpenSSL 3: the pinned cbang does not compile against
  OpenSSL 4 either.

## 2026-12-07: tray 0.4.0

### Tray 0.4.0

- **Schedules**: a new **Schedule** submenu folds only at the times you
  choose. One click adds "Every day, 6:00 AM to 11:00 PM, then Finish" or
  "Weekdays only, …"; **Fold until…** folds from now until a time you
  pick; **Add schedule…** opens a small form for days or a single date,
  one or more times a day, what happens at the end (**Finish**: the work
  unit in progress is the last; or **Pause**), and optionally a cause.
  **Next:** in the menu and the tooltip say what happens next. Kept in
  `~/.config/fah-tray/schedule.toml`. See
  [tray/README.md](tray/README.md#schedules).
- **Causes**: a schedule can fold for one cause (Alzheimer's, Cancer,
  COVID-19, …) and switches back afterwards. To list the causes, the
  schedule editor contacts api.foldingathome.org, the same server Web
  Control uses.
- **Missed schedules** (computer asleep or off, or you were logged out): a
  new setting decides what happens. By default a notification asks.
- **The tooltip says when the client waits without showing it**, in plain
  words and from the client's own state: a ticked GPU it cannot use (client
  8.5.6 then asks for no work at all, so Fold seems to do nothing), a
  dump waiting for its folding core or for the server, retries when asking
  for work, a wait after failed work units, Finish with nothing left, and a
  stop after too many failures. Troubleshooting in
  [docs/INSTALL.md](docs/INSTALL.md#10-troubleshooting) now covers a dump
  that does not go away, Fold doing nothing, and saving the client's log
  before restarting or reinstalling (Linux and Windows).
- **Run schedules when logged out** (off by default): a systemd timer of
  your own user makes the scheduled changes while nobody is logged in. It
  normally asks for no password, and turning it off cleans up after
  itself.
- Pause, Fold and Finish from the menu still win until the next scheduled
  change; auto-pause for games and the battery handling still win; a
  schedule never starts a stopped client.
- New dependencies: `curl`, `qt6-declarative` (`qml6`, which shows the
  schedule editor) and `qqc2-desktop-style` (its Plasma look).
- Fixed: building the package could fail in `check()` on a computer where
  the tray was not installed yet (every first install, and AUR builds):
  `turning_auto_pause_on_starts_the_gpu_monitor` asked the real systemd
  about the schedule timer and got that answer instead of a GPU reading.
  Every test now gets its App from one helper that replaces everything
  reaching the real system (systemd, the schedule lock, notifications,
  dialogs, the browser, the GPU, the battery marker).

## 2026-12-07: tray 0.3.0, client 8.5.6-5

### Tray 0.3.0

- **New setting "Start folding at boot"** in the Settings menu. It shows
  whether the client starts when the computer starts, and changes that
  (KDE asks for your password). Turning it off does not stop folding now.
  "Start the tray at login" only ever decided whether the *icon* starts;
  the client started at boot because the install guide enables it.
- **The battery handling and the network-online fix now come with the
  tray**, so they also work with the AUR's `foldingathome` client. Their
  files have new names (`fah-tray-battery.service`,
  `/usr/lib/fah-tray/fah-tray-battery`, `/run/fah-tray/`, …), so the tray
  and client packages never own the same file. The tray now depends on
  `foldingathome` (which `fah-cachyos-client` provides), `python` and
  `python-websocket-client`.
- Fixed: with a mistake in the settings file, "Start the tray at login"
  looked clickable but did nothing.
- Prepared for the AUR as `fah-tray` (`aur/fah-tray/PKGBUILD`); not
  published yet.

### Client 8.5.6-5

- The battery handling and the network-online fix moved to the tray
  package (see above). Update both packages; until both are updated, the
  old and the new battery check both run, which is harmless.

## 2026-12-02: tray 0.2.0, client 8.5.6-4

### Tray 0.2.0

- **New Settings menu** in the tray menu, just above About. Every setting
  has its own submenu with a short explanation, and changes apply at once,
  without restarting the tray and without losing a pause in progress:
  - auto-pause on or off (turning it off while it holds a pause folds again
    right away)
  - GPU threshold, Pause after and Resume after, from a list or as an exact
    value ("Custom…", checked before it is used)
  - ignored programs: remove one with a click, add one that is using the
    GPU right now, or add one by name
  - pause/resume notifications (a new setting; error messages always show)
  - debug log, with "Open debug log"
  - start the tray at login
  - open the settings file, and reset to defaults
- The settings file is now rewritten by the menu, with every setting
  explained in a comment. If the file has a mistake, the menu says so and
  only offers to open or reset it, so it is never overwritten by accident.
- New defaults: pause after 8% GPU use for 5 seconds (was 10% for 10
  seconds), because quiet scenes in some games stayed below 10%. Existing
  settings files keep their values.
- Without an NVIDIA GPU, the auto-pause settings show as unavailable, with
  the reason; everything else works.
- Fixed: a client that accepts the connection but never answers could leave
  the tray unable to reconnect; it now gives up after 5 seconds and tries
  again.
- `$XDG_CONFIG_HOME` and `$XDG_STATE_HOME` are only used when they hold an
  absolute path, as the standard says.
- Now depends on `kdialog`, for the Settings menu's dialogs.

### Client 8.5.6-4

- On battery, if the client did not answer within 60 seconds when asked for
  its "on battery" setting, the battery check gave up until the charger was
  plugged in again. It now checks again 2 minutes later.

## 2026-12-02: tray 0.1.2, client 8.5.6-3

### Tray 0.1.2

- **Fixed: folding sometimes never resumed after an auto-pause.** In
  particular:
  - Restarting the tray (or a crash, or a reboot) while auto-pause held a
    pause made the new tray think the pause was yours. The pause is now
    remembered in `~/.local/state/fah-tray/pause.json` and taken over, as
    long as nobody folded in between.
  - Short spikes of GPU use from other programs (a browser, Steam's web
    view) kept restarting the resume countdown. Now only the program that
    caused the pause, or a program that is busy steadily, keeps it going.
  - If the client did not follow the tray's Fold, nothing tried again. The
    tray now checks, asks up to three times, then tells you.
  - With several resource groups, folding one of them by hand made
    auto-pause forget the others.
- The tooltip says what keeps a pause going right now, with percentages,
  and counts down to folding again.
- A group set to Finish keeps that setting through an auto-pause.
- New: an optional debug log of what auto-pause sees and does.
- A mistake in the settings file is shown in the tooltip instead of only in
  a terminal.
- Restarting the tray quickly (`pkill`, then starting it again) no longer
  ends with no tray at all.

### Client 8.5.6-3

- The recording of a real client used by the tests no longer contains
  values that identify the test machine. The installed program is
  unchanged.

## 2026-12-01: tray 0.1.1, client 8.5.6-2

### Tray 0.1.1

- The tray no longer keeps a laptop's NVIDIA GPU awake: it only asks the GPU
  how busy it is while auto-pause needs the answer, and never while the GPU
  is asleep.
- The tooltip says "Stopped on battery" while the client package has
  stopped the client.
- Reconnects within a second or two when the client restarts, and no longer
  reports a normal client restart as an error.
- Clearer messages when NVIDIA's driver or its NVML library is missing.

### Client 8.5.6-2

- **Stops on battery.** If none of your resource groups may fold on
  battery, the client is stopped when you unplug the charger, so the NVIDIA
  GPU can sleep, and started again when you plug it back in. A client you
  start yourself is left running.
- **Faster Web Control at boot.** The client now starts once the network is
  up, so it logs in to your Folding@home account straight away instead of
  retrying for minutes.

## 2026-12-01: tray 0.1.0

- First release of the tray icon for KDE Plasma: status icon and tooltip,
  Fold, Pause, Finish, Web Control, starting and stopping the client, and
  auto-pause while another program needs the NVIDIA GPU.

## 2026-11-30: client 8.5.6-1

- First release: builds Folding@home's client 8.5.6 and cbang from the
  official release commits, checked against checksums, and installs the
  client, `fahctl`, the systemd service and the system user. The service is
  not started automatically.
- 2026-12-01, still as 8.5.6-1: other users can no longer read
  `/var/lib/fah-client`, which holds the client's private key.
