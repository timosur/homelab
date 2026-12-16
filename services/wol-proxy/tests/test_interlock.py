import asyncio
import copy
import unittest

from wol_proxy.interlock import Interlock, InterlockError, PermanentInterlockError


class FakeKubernetes:
    def __init__(self):
        self.data = {"epoch": "0", "owner": "", "phase": "idle", "http_active": "0"}
        self.uid = "12345678-1234-1234-1234-123456789abc"
        self.revision = 1
        self.metadata = {}

    async def _get(self, path):
        return {"metadata": {**copy.deepcopy(self.metadata), "resourceVersion": str(self.revision), "uid": self.uid}, "data": copy.deepcopy(self.data)}

    async def _put(self, path, body):
        if body["metadata"]["resourceVersion"] != str(self.revision):
            raise RuntimeError("conflict")
        self.metadata = copy.deepcopy(body["metadata"])
        self.data = copy.deepcopy(body["data"])
        self.revision += 1
        return {}


class InterlockTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.client = FakeKubernetes()
        self.first = Interlock(self.client)

    async def test_claim_and_release(self):
        state = await self.first.claim()
        self.assertEqual(state["epoch"], 1)
        await self.first.transition("idle", "releasing")
        await self.first.transition("releasing", "idle")
        self.assertEqual(self.client.data["phase"], "idle")

    async def test_writes_preserve_existing_metadata(self):
        metadata = {
            "name": "dark-factory-interlock", "namespace": "wol-proxy",
            "labels": {"app": "wol-proxy"}, "annotations": {"example": "value"},
            "ownerReferences": [{"apiVersion": "v1", "kind": "ConfigMap", "name": "owner", "uid": "owner-uid"}],
            "finalizers": ["example.com/finalizer"],
        }
        self.client.metadata = copy.deepcopy(metadata)
        await self.first.claim()
        await self.first.transition("idle", "releasing")
        for key, value in metadata.items():
            self.assertEqual(self.client.metadata[key], value)
        self.assertEqual(self.client.metadata["resourceVersion"], "2")

    async def test_takeover_cannot_pass_uncertain_release(self):
        await self.first.claim()
        await self.first.transition("idle", "releasing")
        second = Interlock(self.client)
        with self.assertRaises(InterlockError):
            await second.claim()

    async def test_new_owner_fences_stale_state_changes(self):
        await self.first.claim()
        second = Interlock(self.client)
        await second.claim()
        with self.assertRaises(InterlockError):
            await self.first.transition("idle", "suspending")
        self.assertEqual(second.epoch, 2)

    async def test_takeover_preserves_uncertain_suspend(self):
        await self.first.claim()
        await self.first.transition("idle", "suspending")
        second = Interlock(self.client)
        state = await second.claim()
        self.assertEqual(state["phase"], "suspending")
        self.assertEqual(second.epoch, 2)

    async def test_suspend_request_epoch_is_retired_before_recovery(self):
        await self.first.claim()
        await self.first.transition("idle", "suspending")
        await self.first.retire_suspend_epoch()
        self.assertEqual(self.first.epoch, 2)
        self.assertEqual(self.client.data["phase"], "suspending")

    async def test_recreated_configmap_invalidates_existing_owner(self):
        await self.first.claim()
        self.client.uid = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
        with self.assertRaises(InterlockError):
            await self.first.transition("idle", "releasing")

    async def test_takeover_waits_for_inflight_http(self):
        await self.first.claim()
        await self.first.http_change(1)
        second = Interlock(self.client)
        with self.assertRaises(InterlockError):
            await second.claim()
        await self.first.http_change(-1)
        await second.claim()

    async def test_http_activity_cannot_begin_during_suspend(self):
        await self.first.claim()
        await self.first.transition("idle", "suspending")
        with self.assertRaises(InterlockError):
            await self.first.http_change(1)

    async def test_legacy_state_without_ssh_active_reads_as_zero(self):
        state = await self.first.read()
        self.assertEqual(state["ssh_active"], 0)

    async def test_ssh_acquire_and_release_round_trip(self):
        await self.first.claim()
        await self.first.ssh_acquire()
        self.assertEqual(self.client.data["ssh_active"], "1")
        state = await self.first.read()
        self.assertEqual(state["ssh_active"], 1)
        await self.first.ssh_release()
        self.assertEqual(self.client.data["ssh_active"], "0")

    async def test_ssh_acquire_claims_when_unclaimed(self):
        await self.first.ssh_acquire()
        self.assertEqual(self.client.data["ssh_active"], "1")
        self.assertEqual(self.first.epoch, 1)

    async def test_ssh_acquire_fences_suspend_in_transit(self):
        await self.first.claim()
        await self.first.transition("idle", "suspending")
        await self.first.ssh_acquire()
        self.assertEqual(self.first.epoch, 2)
        self.assertEqual(self.client.data["phase"], "suspending")
        self.assertEqual(self.client.data["ssh_active"], "1")
        second = Interlock(self.client)
        with self.assertRaises(InterlockError):
            await second.claim()

    async def test_ssh_session_release_still_allowed_while_suspending(self):
        await self.first.claim()
        await self.first.transition("idle", "suspending")
        await self.first.ssh_acquire()
        await self.first.ssh_release()
        self.assertEqual(self.client.data["ssh_active"], "0")

    async def test_ssh_activity_blocks_suspend_transition(self):
        await self.first.claim()
        await self.first.ssh_acquire()
        with self.assertRaises(InterlockError):
            await self.first.transition("idle", "suspending")

    async def test_ssh_acquire_cannot_begin_during_uncertain_release(self):
        await self.first.claim()
        await self.first.transition("idle", "releasing")
        with self.assertRaises(InterlockError):
            await self.first.ssh_acquire()

    async def test_takeover_waits_for_active_ssh_sessions(self):
        await self.first.claim()
        await self.first.ssh_acquire()
        second = Interlock(self.client)
        with self.assertRaises(InterlockError):
            await second.claim()
        await self.first.ssh_release()
        await second.claim()

    async def test_ssh_release_without_activity_raises(self):
        await self.first.claim()
        with self.assertRaises(InterlockError):
            await self.first.ssh_release()

    async def test_ssh_release_failures_that_can_never_succeed_are_permanent(self):
        await self.first.claim()
        with self.assertRaises(PermanentInterlockError):
            await self.first.ssh_release()  # nothing left to release
        await self.first.ssh_acquire()
        self.client.uid = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"  # ConfigMap recreated
        with self.assertRaises(PermanentInterlockError):
            await self.first.ssh_release()

    async def test_ssh_reconcile_corrects_a_skewed_counter_as_owner(self):
        await self.first.claim()
        await self.first.ssh_acquire()
        await self.first.ssh_acquire()
        self.assertEqual(await self.first.ssh_reconcile(lambda: 1), (2, 1))
        self.assertEqual(self.client.data["ssh_active"], "1")
        self.assertEqual(await self.first.ssh_reconcile(lambda: 1), (1, 1))
        self.assertEqual(self.client.data["ssh_active"], "1")

    async def test_ssh_reconcile_can_raise_a_counter_that_lost_an_increment(self):
        await self.first.claim()
        self.assertEqual(await self.first.ssh_reconcile(lambda: 2), (0, 2))
        self.assertEqual(self.client.data["ssh_active"], "2")

    async def test_ssh_reconcile_skips_when_the_caller_declines(self):
        await self.first.claim()
        await self.first.ssh_acquire()
        self.assertIsNone(await self.first.ssh_reconcile(lambda: None))
        self.assertEqual(self.client.data["ssh_active"], "1")

    async def test_ssh_reconcile_never_writes_for_a_non_owner(self):
        await self.first.claim()
        await self.first.ssh_acquire()
        second = Interlock(self.client)
        with self.assertRaises(InterlockError):
            await second.ssh_reconcile(lambda: 0)
        self.assertEqual(self.client.data["ssh_active"], "1")

    async def test_coder_reservation_survives_takeover_and_blocks_suspend(self):
        workspace = "11111111-1111-1111-1111-111111111111"
        await self.first.claim()
        await self.first.coder_reservation(workspace, reserve=True)
        await self.first.coder_reservation(workspace, reserve=True)
        with self.assertRaises(InterlockError):
            await self.first.transition("idle", "suspending")
        second = Interlock(self.client)
        state = await second.claim()
        self.assertEqual(state["coder_starts"], [workspace])
        with self.assertRaises(InterlockError):
            await second.transition("idle", "suspending")
        await second.coder_reservation(workspace, reserve=False)
        await second.transition("idle", "suspending")

    async def test_coder_reservation_cannot_begin_during_suspend(self):
        await self.first.claim()
        await self.first.transition("idle", "suspending")
        with self.assertRaises(InterlockError):
            await self.first.coder_reservation("11111111-1111-1111-1111-111111111111", reserve=True)

    async def test_invalid_coder_reservations_fail_closed(self):
        await self.first.claim()
        for value in ("not-json", "{}", '["not-a-uuid"]', '["11111111-1111-1111-1111-111111111111", "11111111-1111-1111-1111-111111111111"]'):
            with self.subTest(value=value):
                self.client.data["coder_starts"] = value
                with self.assertRaises(InterlockError):
                    await self.first.transition("idle", "suspending")

    async def test_coder_reservation_rejects_invalid_identity_and_stale_owner(self):
        await self.first.claim()
        with self.assertRaises(InterlockError):
            await self.first.coder_reservation("invalid", reserve=True)
        second = Interlock(self.client)
        await second.claim()
        with self.assertRaises(InterlockError):
            await self.first.coder_reservation("11111111-1111-1111-1111-111111111111", reserve=True)

    async def test_coder_reservation_and_suspend_cannot_both_win(self):
        await self.first.claim()
        original_get = self.client._get
        both_read = asyncio.Event()
        count = 0

        async def synchronized_get(path):
            nonlocal count
            snapshot = await original_get(path)
            count += 1
            if count == 2:
                both_read.set()
            await both_read.wait()
            return snapshot

        self.client._get = synchronized_get
        results = await asyncio.gather(
            self.first.coder_reservation("11111111-1111-1111-1111-111111111111", reserve=True),
            self.first.transition("idle", "suspending"), return_exceptions=True,
        )
        self.assertEqual(sum(isinstance(result, Exception) for result in results), 1)
        self.assertFalse(self.client.data["phase"] == "suspending" and self.client.data.get("coder_starts"))

    async def test_concurrent_claims_use_resource_version_as_cas(self):
        client = FakeKubernetes()
        original_get = client._get
        both_read = asyncio.Event()
        count = 0

        async def synchronized_get(path):
            nonlocal count
            snapshot = await original_get(path)
            count += 1
            if count == 2:
                both_read.set()
            await both_read.wait()
            return snapshot

        client._get = synchronized_get
        results = await asyncio.gather(Interlock(client).claim(), Interlock(client).claim(), return_exceptions=True)
        self.assertEqual(sum(isinstance(result, Exception) for result in results), 1)
        self.assertEqual(client.data["epoch"], "1")
