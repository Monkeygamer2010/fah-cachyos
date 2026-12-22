"""Tests for fah_tray_battery.py, run by the PKGBUILD's check().

    python3 -m unittest -v test_fah_tray_battery
"""

import json
import os
import shutil
import subprocess
import tempfile
import unittest

from fah_tray_battery import (
    decide,
    folding_allowed_on_battery,
    is_boot,
    on_battery,
    power_to_remember,
)

HERE = os.path.dirname(os.path.abspath(__file__))
# A recording of real fah-client 8.5.6 messages, shared with the Rust tests.
RECORDING = os.path.join(HERE, "..", "fah-tray", "src", "testdata", "fah-client-8.5.6.json")


def group(on_battery):
    """A resource group as the client reports it, with only what matters."""
    return {"config": {"on_battery": on_battery, "paused": False}}


class RunningAsRoot(unittest.TestCase):
    def test_nothing_is_loaded_from_the_home_folder(self):
        # As fah-client.service starts it: with the client's home folder,
        # where the client's user could leave files for Python to load.
        script = os.path.join(HERE, "fah_tray_battery.py")
        with open(script) as file:
            command = file.readline().removeprefix("#!").split()
        with tempfile.TemporaryDirectory() as home:
            env = {"HOME": home, "PATH": "/usr/bin"}
            ask = "import site; print(site.getusersitepackages())"
            folder = subprocess.check_output([command[0], "-c", ask], env=env, text=True).strip()
            self.assertTrue(folder.startswith(home), folder)
            os.makedirs(folder)
            with open(os.path.join(folder, "usercustomize.py"), "w") as file:
                file.write("print('LOADED FROM HOME')\n")
            # A command it does not know: nothing asks the service or the client.
            run = subprocess.run([*command, script, "nothing"], env=env, text=True, capture_output=True)
        self.assertEqual(run.returncode, 2, run.stderr)
        self.assertIn("usage:", run.stderr)
        self.assertNotIn("LOADED FROM HOME", run.stdout + run.stderr)


class ReadingTheSetting(unittest.TestCase):
    def test_recorded_client(self):
        # The default group of a fresh 8.5.6 client folds on battery.
        with open(RECORDING) as file:
            state = json.load(file)["initial"]
        self.assertIs(state["groups"][""]["config"]["on_battery"], True)
        self.assertIs(folding_allowed_on_battery(state), True)

    def test_recorded_client_with_on_battery_off(self):
        with open(RECORDING) as file:
            state = json.load(file)["initial"]
        state["groups"][""]["config"]["on_battery"] = False
        self.assertIs(folding_allowed_on_battery(state), False)

    def test_any_group_allowing_battery_wins(self):
        state = {"groups": {"": group(False), "gpu": group(True)}}
        self.assertIs(folding_allowed_on_battery(state), True)

    def test_every_group_says_no(self):
        state = {"groups": {"": group(False), "gpu": group(False)}}
        self.assertIs(folding_allowed_on_battery(state), False)

    def test_unreadable_setting(self):
        for state in (
            None,
            "ping",
            {},
            {"groups": {}},
            {"groups": []},
            {"groups": {"": {}}},
            {"groups": {"": {"config": {}}}},
            {"groups": {"": {"config": {"on_battery": "no"}}}},
            {"groups": {"": group(False), "gpu": {"config": {}}}},
        ):
            with self.subTest(state=state):
                self.assertIsNone(folding_allowed_on_battery(state))


class Deciding(unittest.TestCase):
    def test_unplugged_and_no_group_may_fold_on_battery(self):
        self.assertEqual(decide("battery", "ac", True, False, False), "stop")
        self.assertEqual(decide("battery", None, True, False, False), "stop")  # boot

    def test_unplugged_but_folding_on_battery_is_allowed_or_unknown(self):
        self.assertEqual(decide("battery", "ac", True, False, True), "nothing")
        self.assertEqual(decide("battery", "ac", True, False, None), "nothing")

    def test_client_did_not_answer(self):
        # Busy or hung: look again later rather than wait for the charger.
        self.assertEqual(decide("battery", "ac", True, False, None, answered=False), "retry")
        self.assertEqual(decide("battery", None, True, False, None, answered=False), "retry")
        # Already handled, or on AC: nothing to retry.
        self.assertEqual(decide("battery", "battery", True, False, None, answered=False), "nothing")
        self.assertEqual(decide("ac", "battery", True, False, None, answered=False), "nothing")
        # A retry must not mark this time on battery as handled.
        self.assertIsNone(power_to_remember("battery", True, "retry"))

    def test_client_not_running(self):
        self.assertEqual(decide("battery", "ac", False, False, False), "nothing")

    def test_already_handled_this_time_on_battery(self):
        # Battery level changes, or a client the user started by hand.
        self.assertEqual(decide("battery", "battery", True, False, False), "nothing")

    def test_plugged_in_after_we_stopped_it(self):
        self.assertEqual(decide("ac", "battery", False, True, None), "start")

    def test_never_starts_a_client_the_user_stopped(self):
        self.assertEqual(decide("ac", "battery", False, False, None), "nothing")
        self.assertEqual(decide("ac", "ac", False, False, None), "nothing")

    def test_on_ac_nothing_to_do(self):
        self.assertEqual(decide("ac", "ac", True, False, None), "nothing")

    def test_what_is_remembered(self):
        self.assertEqual(power_to_remember("ac", False), "ac")
        self.assertEqual(power_to_remember("battery", True), "battery")
        # During boot the client may not be up yet: look again later.
        self.assertIsNone(power_to_remember("battery", False))

    def test_boot_or_person(self):
        self.assertTrue(is_boot("starting"))
        self.assertTrue(is_boot("initializing"))
        self.assertFalse(is_boot("running"))
        self.assertFalse(is_boot("degraded"))


class AcOrBattery(unittest.TestCase):
    """on_battery() against fake /sys/class/power_supply trees."""

    def supplies(self, **devices):
        """Makes a fake power_supply directory. Each device is a dict of the
        files it has, e.g. AC={"type": "Mains", "online": "1"}."""
        root = tempfile.mkdtemp(prefix="fah-power-")
        self.addCleanup(shutil.rmtree, root)
        for name, files in devices.items():
            os.makedirs(os.path.join(root, name))
            for file, text in files.items():
                with open(os.path.join(root, name, file), "w") as handle:
                    handle.write(text + "\n")
        return root

    def test_laptop_on_ac(self):
        root = self.supplies(AC={"type": "Mains", "online": "1"}, BAT0={"type": "Battery"})
        self.assertFalse(on_battery(root))

    def test_laptop_on_battery(self):
        root = self.supplies(AC={"type": "Mains", "online": "0"}, BAT0={"type": "Battery"})
        self.assertTrue(on_battery(root))

    def test_desktop_without_power_supplies(self):
        self.assertFalse(on_battery(self.supplies()))
        self.assertFalse(on_battery("/does/not/exist"))

    def test_no_battery(self):
        # A Mains supply that is offline but no battery: like the client,
        # this is not "on battery".
        root = self.supplies(AC={"type": "Mains", "online": "0"})
        self.assertFalse(on_battery(root))

    def test_battery_without_mains(self):
        # e.g. a wireless mouse battery on a desktop, or USB-C-only charging
        root = self.supplies(
            hidpp_battery_0={"type": "Battery"}, ucsi_source_psy={"type": "USB", "online": "0"}
        )
        self.assertFalse(on_battery(root))

    def test_mains_without_online_file(self):
        root = self.supplies(AC={"type": "Mains"}, BAT0={"type": "Battery"})
        self.assertFalse(on_battery(root))


if __name__ == "__main__":
    unittest.main()
