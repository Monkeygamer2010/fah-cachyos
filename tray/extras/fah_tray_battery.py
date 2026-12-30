#!/usr/bin/python3 -I
"""Stop the Folding@home client on battery when its own setting says not to
fold on battery, and start it again when the charger is plugged back in.

Part of the fah-tray package. Installed as /usr/lib/fah-tray/fah-tray-battery
and run as root:

  check     by fah-tray-battery.service, which the udev rule starts when
            the charger is plugged in or out, and which fah-client.service
            starts once it is up (so booting on battery is handled too)
  starting  by fah-client.service just before the client starts, to notice
            that someone started it by hand
  status    by you, to see what it sees (no root needed)

The -I in the first line matters: fah-client.service starts this script as
root, but with the home folder of the fah-client user, and without -I Python
would load (and run as root) whatever that user put there.

The decisions are plain functions (on_battery, folding_allowed_on_battery,
decide) so test_fah_tray_battery.py can check them without a laptop. It works
with any package that installs the client as fah-client.service (the AUR's
foldingathome, or this repository's fah-cachyos-client).
"""

import json
import os
import subprocess
import sys
import time

POWER_SUPPLY_DIR = "/sys/class/power_supply"
STATE_DIR = "/run/fah-tray"
# Exists while the client is stopped because of the battery. The tray reads
# it too. /run is emptied at every boot.
MARKER = STATE_DIR + "/stopped-on-battery"
# "ac" or "battery": the power source the last check acted on.
LAST_POWER = STATE_DIR + "/power"
SERVICE = "fah-client.service"
# This script's own service, started again by a timer to retry (see check).
BATTERY_SERVICE = "fah-tray-battery.service"
# How long to wait before looking again at a client that did not answer.
RETRY_SECONDS = 120
CLIENT_URL = "ws://127.0.0.1:7396/api/websocket"
# How long to wait for a client that has just started to accept connections.
CLIENT_WAIT_SECONDS = 60


# --- Decisions ------------------------------------------------------------


def on_battery(power_supply_dir=POWER_SUPPLY_DIR):
    """True if the computer runs on battery, worked out exactly the way
    fah-client does it (cbang's LinPowerManagement), so the two agree:
    there must be a power supply of type "Battery", and the
    first power supply of type "Mains" must say online = 0. With no Mains
    supply (a desktop, or a laptop that only reports USB-C chargers) the
    client never thinks it is on battery, and neither do we."""
    if not os.path.isdir(power_supply_dir):
        return False
    if find_supply(power_supply_dir, "Battery") is None:
        return False
    mains = find_supply(power_supply_dir, "Mains")
    if mains is None:
        return False
    online = read_text(os.path.join(mains, "online"))
    return online == "0"


def find_supply(power_supply_dir, supply_type):
    """The first power supply of the given type, in directory order like the
    client (os.listdir does not sort, just as cbang does not), or None."""
    for name in os.listdir(power_supply_dir):
        path = os.path.join(power_supply_dir, name)
        if read_text(os.path.join(path, "type")) == supply_type:
            return path
    return None


def folding_allowed_on_battery(state):
    """Reads the client's "on battery" setting from its state (the first
    message on its WebSocket). Each resource group has its own, at
    groups.<name>.config.on_battery. Returns True if any group may fold on
    battery, False if every group says no, and None if the setting cannot
    be read (then nothing should be done)."""
    if not isinstance(state, dict):
        return None
    groups = state.get("groups")
    if not isinstance(groups, dict) or not groups:
        return None
    answers = []
    for group in groups.values():
        config = group.get("config") if isinstance(group, dict) else None
        value = config.get("on_battery") if isinstance(config, dict) else None
        if not isinstance(value, bool):
            return None
        answers.append(value)
    return any(answers)


def decide(power, last_power, client_running, marker, allowed, answered=True):
    """What to do now: "stop", "start", "retry" or "nothing".

    power           "ac" or "battery", right now
    last_power      what the previous check acted on ("ac", "battery", None)
    client_running  fah-client.service is active
    marker          we stopped the client earlier because of the battery
    allowed         folding_allowed_on_battery() (True, False or None)
    answered        the running client answered when asked for its settings
    """
    if power == "ac":
        # Only restart a client that we stopped; never one the user stopped.
        return "start" if marker else "nothing"
    # On battery: act once per switch to battery, not on every event, so a
    # client the user starts by hand on battery keeps running.
    if last_power == "battery" or not client_running:
        return "nothing"
    if not answered:
        # It did not answer in time (busy starting, say): look again later
        # instead of giving up until the next time the charger is plugged.
        return "retry"
    if allowed is False:
        return "stop"
    return "nothing"  # some group folds on battery, or the setting is unknown


def power_to_remember(power, client_running, action="nothing"):
    """What to store as the last power state after a check, or None to leave
    it. On battery we only remember it once a running client has been looked
    at (and has answered); otherwise a client that starts later during boot,
    or answers later, would be skipped."""
    if action == "retry":
        return None
    if power == "ac" or client_running:
        return power
    return None


def is_boot(system_state):
    """True while the system is still booting, from the output of
    `systemctl is-system-running`. A client started then was started by the
    boot, not by a person."""
    return system_state in ("initializing", "starting")


# --- Talking to the system ------------------------------------------------


def read_text(path):
    """A small file's contents without surrounding white space, or None."""
    try:
        with open(path) as file:
            return file.read().strip()
    except OSError:
        return None


def write_text(path, text):
    """Writes a small file in STATE_DIR, creating the directory if needed."""
    os.makedirs(STATE_DIR, mode=0o755, exist_ok=True)
    with open(path, "w") as file:
        file.write(text + "\n")


def remove(path):
    """Deletes a file if it exists."""
    try:
        os.remove(path)
    except FileNotFoundError:
        pass


def systemctl(*args):
    """Runs systemctl and returns its output and exit code."""
    result = subprocess.run(["systemctl", *args], capture_output=True, text=True)
    return result.stdout.strip(), result.returncode


def client_running():
    """True if fah-client.service is active."""
    return systemctl("is-active", "--quiet", SERVICE)[1] == 0


def read_client_state():
    """Connects to the client like fahctl does (no Origin header) and returns
    its first message, the whole state. Waits up to CLIENT_WAIT_SECONDS for
    a client that has just started. Returns None if that fails."""
    from websocket import create_connection  # python-websocket-client

    deadline = time.monotonic() + CLIENT_WAIT_SECONDS
    while True:
        try:
            ws = create_connection(CLIENT_URL, timeout=10, suppress_origin=True)
            try:
                return json.loads(ws.recv())
            finally:
                ws.close()
        except Exception as error:  # refused, timed out, bad JSON...
            if time.monotonic() > deadline:
                print(f"cannot read the client's settings: {error}")
                return None
            time.sleep(2)


def retry_later():
    """Starts this check again in RETRY_SECONDS, with a one-off systemd
    timer for fah-tray-battery.service. If one is already waiting, that
    is fine: systemd-run then fails and nothing changes."""
    result = subprocess.run(
        [
            "systemd-run",
            f"--on-active={RETRY_SECONDS}",
            # Remove the timer once it has fired, so the next retry can
            # create it again.
            "--timer-property=RemainAfterElapse=no",
            f"--unit={BATTERY_SERVICE}",
        ],
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        print(f"no new retry timer: {result.stderr.strip()}")


def current_power():
    """ "battery" or "ac", right now."""
    return "battery" if on_battery() else "ac"


# --- Commands -------------------------------------------------------------


def check():
    """Looks at the power source and the client, and stops or starts it."""
    # Repeat if the charger was plugged in or out while we were working.
    for _ in range(3):
        power = current_power()
        last_power = read_text(LAST_POWER)
        running = client_running()
        marker = os.path.exists(MARKER)

        allowed = None
        answered = True
        if power == "battery" and last_power != "battery" and running:
            state = read_client_state()
            answered = state is not None
            allowed = folding_allowed_on_battery(state)

        action = decide(power, last_power, running, marker, allowed, answered)
        remember = power_to_remember(power, running, action)
        if remember:
            write_text(LAST_POWER, remember)

        if action == "stop":
            print("on battery and no resource group may fold on battery: stopping fah-client")
            write_text(MARKER, "fah-client was stopped because the computer is on battery")
            systemctl("stop", "--no-block", SERVICE)
        elif action == "start":
            print("back on AC power: starting fah-client again")
            remove(MARKER)
            systemctl("start", "--no-block", SERVICE)
        elif action == "retry":
            print(f"fah-client did not answer: checking again in {RETRY_SECONDS} s")
            retry_later()

        if current_power() == power:
            return


def starting():
    """Runs just before fah-client starts. If a person started it (not the
    boot), their choice wins: forget our battery stop, and note the current
    power source so the next battery event does not stop it again."""
    if is_boot(systemctl("is-system-running")[0]):
        return
    remove(MARKER)
    write_text(LAST_POWER, current_power())


def status():
    """Prints what this script sees."""
    print("power source:      ", current_power())
    print("last acted on:     ", read_text(LAST_POWER) or "nothing yet")
    print("client running:    ", client_running())
    print("stopped by battery:", os.path.exists(MARKER))
    if client_running():
        allowed = folding_allowed_on_battery(read_client_state())
        print("folds on battery:  ", {True: "yes", False: "no", None: "unknown"}[allowed])


def main():
    """Runs the command named on the command line."""
    commands = {"check": check, "starting": starting, "status": status}
    if len(sys.argv) != 2 or sys.argv[1] not in commands:
        print("usage: fah-tray-battery check|starting|status", file=sys.stderr)
        return 2
    commands[sys.argv[1]]()
    return 0


if __name__ == "__main__":
    sys.exit(main())
