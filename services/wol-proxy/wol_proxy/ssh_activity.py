"""In-memory per-target SSH session state shared by the SSH listeners and the coordinator.

The interlock keeps one durable ``ssh_active`` counter that fences suspension
for every node. This tracker adds the per-target view so one node can sleep
while a session on the other node stays open, and so a node only sleeps once
the SSH idle threshold has elapsed since its last session.
"""

import contextlib
import time


class SshActivity:
    def __init__(self, clock=time.monotonic):
        self._clock = clock
        self._targets: dict[str, dict] = {}
        self._in_flight = 0

    def register(self, key: str, idle_seconds: float) -> None:
        """Track a target. The idle clock starts now so a restart waits a full threshold."""
        self._targets[key.lower()] = {
            "active": 0, "last_end": self._clock(), "idle_seconds": idle_seconds,
        }

    def started(self, key: str) -> None:
        self._targets[key.lower()]["active"] += 1

    def ended(self, key: str, at: float | None = None) -> None:
        """Record one session ending; ``at`` backdates an idle release to its last activity."""
        target = self._targets[key.lower()]
        target["active"] = max(0, target["active"] - 1)
        target["last_end"] = max(target["last_end"], self._clock() if at is None else at)

    def is_registered(self, key: str) -> bool:
        return key.lower() in self._targets

    def is_idle(self, key: str) -> bool:
        """True when no session is open and the idle threshold passed since the last one."""
        target = self._targets.get(key.lower())
        if target is None:
            return True
        return (target["active"] == 0
                and self._clock() - target["last_end"] >= target["idle_seconds"])

    def total_active(self) -> int:
        return sum(target["active"] for target in self._targets.values())

    @contextlib.contextmanager
    def in_flight(self):
        """Mark an interlock acquire/release as running (its outcome is not yet counted)."""
        self._in_flight += 1
        try:
            yield
        finally:
            self._in_flight -= 1

    def reconcile_count(self) -> int | None:
        """Held sessions the durable counter should equal, or None while a call is in flight."""
        return None if self._in_flight else self.total_active()
