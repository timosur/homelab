import unittest

from wol_proxy.ssh_activity import SshActivity


class Clock:
    def __init__(self):
        self.now = 1000.0

    def __call__(self):
        return self.now


class SshActivityTests(unittest.TestCase):
    def setUp(self):
        self.clock = Clock()
        self.activity = SshActivity(clock=self.clock)
        self.activity.register("AA:BB", 1800)

    def test_unregistered_target_never_blocks(self):
        self.assertTrue(self.activity.is_idle("cc:dd"))

    def test_target_waits_the_idle_threshold_after_registration(self):
        self.assertFalse(self.activity.is_idle("aa:bb"))
        self.clock.now += 1800
        self.assertTrue(self.activity.is_idle("aa:bb"))

    def test_open_session_blocks_regardless_of_elapsed_time(self):
        self.clock.now += 5000
        self.activity.started("aa:bb")
        self.assertFalse(self.activity.is_idle("aa:bb"))

    def test_threshold_restarts_when_the_last_session_ends(self):
        self.activity.started("aa:bb")
        self.clock.now += 5000
        self.activity.ended("aa:bb")
        self.assertFalse(self.activity.is_idle("aa:bb"))
        self.clock.now += 1799
        self.assertFalse(self.activity.is_idle("aa:bb"))
        self.clock.now += 1
        self.assertTrue(self.activity.is_idle("aa:bb"))

    def test_idle_release_is_backdated_to_last_activity(self):
        self.activity.started("aa:bb")
        self.clock.now += 1800
        self.activity.ended("aa:bb", at=1000.0)
        self.assertTrue(self.activity.is_idle("aa:bb"))

    def test_total_active_sums_every_target(self):
        self.activity.register("cc:dd", 1800)
        self.activity.started("aa:bb")
        self.activity.started("cc:dd")
        self.activity.started("cc:dd")
        self.assertEqual(self.activity.total_active(), 3)

    def test_reconcile_count_is_withheld_while_an_interlock_call_is_in_flight(self):
        self.activity.started("aa:bb")
        self.assertEqual(self.activity.reconcile_count(), 1)
        with self.activity.in_flight():
            self.assertIsNone(self.activity.reconcile_count())
            with self.activity.in_flight():
                pass
            self.assertIsNone(self.activity.reconcile_count())
        self.assertEqual(self.activity.reconcile_count(), 1)

    def test_in_flight_is_cleared_when_the_call_raises(self):
        with self.assertRaises(RuntimeError):
            with self.activity.in_flight():
                raise RuntimeError("boom")
        self.assertEqual(self.activity.reconcile_count(), 0)

    def test_one_of_two_sessions_ending_keeps_target_busy(self):
        self.activity.started("aa:bb")
        self.activity.started("aa:bb")
        self.clock.now += 5000
        self.activity.ended("aa:bb")
        self.assertFalse(self.activity.is_idle("aa:bb"))
