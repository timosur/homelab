"""Serialize sandbox gate release with fenced desktop sleep."""

import logging
import time

from aiohttp import ClientResponseError

from .interlock import InterlockError
from .pool import PoolMonitor, PoolPowerClient
from .power_client import PowerClientError
from .workspace import WorkspaceBusy
from .coder_admission import GATE as CODER_GATE, workspace_id
from .admission import gates


log = logging.getLogger("wol-proxy")


def leases_advanced(previous, current):
    """Require a fresh lease from every worker in the fenced pool."""
    if isinstance(previous, str) and isinstance(current, str):
        return bool(previous and current and previous != current)
    if (
        not isinstance(previous, tuple) or not isinstance(current, tuple)
        or not previous or len(previous) != len(current)
        or not all(isinstance(value, str) and value for value in previous + current)
    ):
        raise ValueError("node lease revisions are unavailable or inconsistent")
    return all(old != new for old, new in zip(previous, current))


class SleepCoordinator:
    def __init__(self, proxy, monitor, interlock, power, wake, *, clock=time.monotonic,
                 ssh_activity=None, worker_keys=()):
        self.proxy, self.monitor, self.interlock, self.power, self.wake = proxy, monitor, interlock, power, wake
        # ``ssh_activity`` holds per-target SSH state; ``worker_keys`` names each worker
        # (its WoL MAC) in the order the monitor reports readiness. Without both, the
        # durable shared ``ssh_active`` counter blocks suspension of every worker.
        self.ssh_activity = ssh_activity
        self.worker_keys = tuple(worker_keys)
        self._fallback_warnings = set()
        self.clock = clock
        self.accepting = False
        self.fenced_epoch = None
        self.lease_revision = None
        self.last_wake = float("-inf")
        self.last_pool_sleep_attempt = float("-inf")
        self.needs_retire = False

    def _warn_once(self, reason):
        if reason not in self._fallback_warnings:
            self._fallback_warnings.add(reason)
            log.warning("SSH idle decisions fall back to the shared ssh_active counter "
                        "for every worker: %s", reason)

    def _ssh_idle(self, state, count):
        """Per worker: no SSH session open and the SSH idle threshold has passed."""
        if self.ssh_activity is None or len(self.worker_keys) != count:
            if self.ssh_activity is not None:
                self._warn_once(f"{len(self.worker_keys)} worker keys for {count} workers")
            elif state["ssh_active"]:
                self._warn_once("no per-target SSH state")
            return (not state["ssh_active"],) * count
        return tuple(self.ssh_activity.is_idle(key) for key in self.worker_keys)

    async def _wake_if_needed(self, demand):
        if demand and self.clock() - self.last_wake >= 15:
            self.last_wake = self.clock()
            await self.wake()

    async def _clear_observed_coder_reservations(self):
        """Transfer reservations to observed ungated pods while holding the activity lock."""
        for pod in await self.monitor.coder_pods():
            if not isinstance(pod, dict) or not isinstance(pod.get("spec"), dict):
                raise ValueError("invalid Coder pod")
            metadata = pod.get("metadata")
            if not isinstance(metadata, dict):
                raise ValueError("invalid Coder pod metadata")
            if not metadata.get("deletionTimestamp") and not any(gate.get("name") == CODER_GATE for gate in gates(pod)):
                await self.interlock.coder_reservation(workspace_id(pod), reserve=False)

    async def _sleep_pool(self, readiness):
        """Suspend eligible workers without opening gates for unavailable peers."""
        if not any(readiness) or self.clock() - self.last_pool_sleep_attempt < 60:
            return
        async with self.proxy._activity_lock:
            state = await self.interlock.claim()
            if (state["coder_starts"] or state["http_active"]
                    or self.proxy._active_requests or self.proxy._wake_requested
                    or self.proxy.idle_seconds < self.proxy.cfg.idle_timeout_minutes * 60):
                return
            # A worker with an open or recent SSH session stays awake; its peers may sleep.
            eligible = tuple(ready and idle for ready, idle
                             in zip(readiness, self._ssh_idle(state, len(readiness))))
            if not any(eligible):
                return
            starting = state["phase"] == "idle"
            if not starting and state["phase"] != "suspending":
                raise InterlockError("interlock is not idle or suspending")
            if starting:
                # The shared counter still covers the sessions that keep peers awake.
                await self.interlock.transition("idle", "suspending", allow_ssh=True)
            self.accepting = False
            self.fenced_epoch = None
            self.lease_revision = None
            await self.monitor.verify_admission()
            if await self.monitor.any_workload() or self.proxy._active_requests or self.proxy._wake_requested:
                if starting:
                    await self.interlock.transition("suspending", "idle")
                return

            self.needs_retire = True
            self.last_pool_sleep_attempt = self.clock()

        try:
            await self.power.suspend_ready(
                eligible, self.interlock.epoch, self.interlock.owner, self.interlock.anchor,
            )
        finally:
            await self.interlock.retire_suspend_epoch()
            self.needs_retire = False

    async def tick(self):
        try:
            await self._tick()
        except BaseException:
            # Unknown API/SSH outcomes never authorize pod release or suspension.
            self.accepting = False
            self.fenced_epoch = None
            self.lease_revision = None
            raise

    async def _tick(self):
        await self.monitor.verify_admission()
        state = await self.interlock.claim()
        if self.needs_retire:
            # The previous SSH request may still arrive at the desktop. Never
            # fence or reopen gates with the epoch that authorized that request.
            await self.interlock.retire_suspend_epoch()
            self.needs_retire = False
            state["epoch"] = self.interlock.epoch
        # A wake nobody renewed within the idle timeout is stale, e.g. a pool peer that
        # ignores WoL never lets the wake finish; it must not keep the other workers up.
        if self.proxy._wake_requested and self.proxy.idle_seconds >= self.proxy.cfg.idle_timeout_minutes * 60:
            self.proxy._wake_requested = False
        active = await self.monitor.any_workload() or bool(state["coder_starts"])
        demand = active or self.proxy._wake_requested or self.proxy._active_requests > 0
        if active:
            self.proxy.touch()

        if (isinstance(self.monitor, PoolMonitor) and isinstance(self.power, PoolPowerClient)
                and not demand and not state["http_active"]
                and self.proxy.idle_seconds >= self.proxy.cfg.idle_timeout_minutes * 60):
            readiness = await self.monitor.readiness()
            if not all(readiness):
                self.accepting = False
                self.fenced_epoch = None
                self.lease_revision = None
            await self._sleep_pool(readiness)
            return

        if not await self.monitor.node_ready():
            self.accepting = False
            self.fenced_epoch = None
            self.lease_revision = None
            await self._wake_if_needed(demand)
            return

        if self.fenced_epoch != self.interlock.epoch:
            self.accepting = False
            try:
                await self.power.call("fence", self.interlock.epoch, self.interlock.owner, self.interlock.anchor)
            except PowerClientError:
                await self._wake_if_needed(demand)
                raise
            self.fenced_epoch = self.interlock.epoch
            self.lease_revision = await self.monitor.node_lease_revision()
            return

        if not self.accepting:
            revision = await self.monitor.node_lease_revision()
            if not leases_advanced(self.lease_revision, revision):
                return
            if not await self.monitor.node_ready():
                self.fenced_epoch = None
                self.lease_revision = None
                return
            if state["phase"] == "suspending":
                await self.interlock.transition("suspending", "idle")
                state["phase"] = "idle"
            self.accepting = True
            self.proxy._wake_requested = False
            self.proxy.touch()

        if state["phase"] != "idle":
            raise InterlockError("interlock is not idle")

        if getattr(self.proxy.cfg, "coder_workspace_namespace", "") and state["coder_starts"]:
            async with self.proxy._activity_lock:
                await self._clear_observed_coder_reservations()

        if active and await self.monitor.has_gated_pods():
            async with self.proxy._activity_lock:
                await self.interlock.transition("idle", "releasing")
                try:
                    await self.monitor.release_gates(self.interlock.epoch, self.interlock.owner, self.interlock.anchor)
                except WorkspaceBusy:
                    # No PATCH was attempted for the busy workspace; retry on a later tick.
                    await self.interlock.transition("releasing", "idle")
                    return
                except ClientResponseError as exc:
                    # A definite rejection leaves no PATCH in flight. Uncertain outcomes
                    # must remain persisted until an operator fences the old request.
                    if 400 <= exc.status < 500 and exc.status not in (408, 429):
                        await self.interlock.transition("releasing", "idle")
                    raise
                await self.interlock.transition("releasing", "idle")
                if getattr(self.proxy.cfg, "coder_workspace_namespace", ""):
                    # A later create is gated too, so observation of this ungated
                    # pod safely transfers protection from the reservation to the pod.
                    await self._clear_observed_coder_reservations()
            return

        if active or self.proxy.idle_seconds < self.proxy.cfg.idle_timeout_minutes * 60:
            return

        async with self.proxy._activity_lock:
            if (
                self.proxy._active_requests or self.proxy._wake_requested
                or self.proxy.idle_seconds < self.proxy.cfg.idle_timeout_minutes * 60
            ):
                return
            if self.ssh_activity is not None and self.worker_keys and not all(
                self._ssh_idle(state, len(self.worker_keys))
            ):
                return  # An open or recent SSH session keeps this node awake.
            await self.interlock.transition("idle", "suspending")
            self.accepting = False
            # Once the phase is published no controller may release another gate.
            # An ungated, already-created pod or a new proxied request prevents sleep.
            await self.monitor.verify_admission()
            if await self.monitor.any_workload() or self.proxy._active_requests or self.proxy._wake_requested:
                await self.interlock.transition("suspending", "idle")
                self.accepting = True
                return

        self.fenced_epoch = None
        self.lease_revision = None
        self.needs_retire = True
        try:
            try:
                await self.power.call("suspend", self.interlock.epoch, self.interlock.owner, self.interlock.anchor)
            except PowerClientError:
                # An SSH error does not prove the host failed to enqueue the request.
                pass
        finally:
            # Retire even on unexpected SSH failures: a delayed request must not
            # become valid after we release gates. Restart also advances the epoch.
            await self.interlock.retire_suspend_epoch()
            self.needs_retire = False
