"""Durable, optimistic ownership for pod release and desktop suspension."""

import json
import uuid


class InterlockError(Exception):
    pass


class PermanentInterlockError(InterlockError):
    """A failure that retrying can never fix (for example lost ownership)."""


class Interlock:
    def __init__(self, client, namespace="wol-proxy", name="dark-factory-interlock"):
        self.client = client
        self.namespace = namespace
        self.name = name
        self.path = f"/api/v1/namespaces/{namespace}/configmaps/{name}"
        self.owner = uuid.uuid4().hex
        self.epoch = None
        self.anchor = None
        self.lost = False

    async def read(self):
        obj = await self.client._get(self.path)
        data, meta = obj.get("data"), obj.get("metadata")
        if not isinstance(data, dict) or not isinstance(meta, dict):
            raise InterlockError("interlock state is missing")
        epoch, owner, phase, http_active = data.get("epoch"), data.get("owner"), data.get("phase"), data.get("http_active")
        ssh_active = data.get("ssh_active", "0")
        revision, anchor = meta.get("resourceVersion"), meta.get("uid")
        if (
            not isinstance(epoch, str) or not epoch.isascii() or not epoch.isdigit()
            or not isinstance(http_active, str) or not http_active.isascii() or not http_active.isdigit()
            or not isinstance(ssh_active, str) or not ssh_active.isascii() or not ssh_active.isdigit()
            or not isinstance(owner, str) or phase not in ("idle", "releasing", "suspending")
            or not isinstance(revision, str) or not revision
            or not isinstance(anchor, str) or not anchor
        ):
            raise InterlockError("interlock state is invalid")
        try:
            coder_starts = json.loads(data.get("coder_starts", "[]"))
            if not isinstance(coder_starts, list) or any(
                not isinstance(value, str) or str(uuid.UUID(value)) != value for value in coder_starts
            ) or len(set(coder_starts)) != len(coder_starts):
                raise ValueError("invalid Coder reservations")
        except (TypeError, ValueError, AttributeError) as exc:
            raise InterlockError("Coder reservation state is invalid") from exc
        return {"epoch": int(epoch), "owner": owner, "phase": phase, "http_active": int(http_active),
                "ssh_active": int(ssh_active), "revision": revision, "anchor": anchor, "metadata": meta,
                "data": dict(data), "coder_starts": coder_starts}

    async def _replace(self, state, *, epoch, owner, phase, http_active=None, ssh_active=None):
        data = dict(state["data"])
        data.update(epoch=str(epoch), owner=owner, phase=phase,
                    http_active=str(state["http_active"] if http_active is None else http_active),
                    ssh_active=str(state["ssh_active"] if ssh_active is None else ssh_active))
        await self.client._put(self.path, {
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": state["metadata"],
            "data": data,
        })

    async def claim(self):
        if self.lost:
            raise InterlockError("ownership was lost")
        state = await self.read()
        if state["phase"] == "releasing":
            raise InterlockError("gate release outcome is uncertain; operator recovery required")
        if (state["http_active"] or state["ssh_active"]) and state["owner"] != self.owner:
            raise InterlockError("previous proxy requests or SSH sessions may still be active; operator recovery required")
        if self.epoch is not None:
            if state["owner"] != self.owner or state["epoch"] != self.epoch or state["anchor"] != self.anchor:
                self.lost = True
                raise InterlockError("ownership was lost")
            return state
        # A previous PUT response may have been lost. Reuse this process's claim.
        if state["owner"] == self.owner and state["epoch"] > 0:
            self.epoch = state["epoch"]
            self.anchor = state["anchor"]
            return state
        epoch = state["epoch"] + 1
        await self._replace(state, epoch=epoch, owner=self.owner, phase=state["phase"])
        self.epoch = epoch
        self.anchor = state["anchor"]
        state.update(epoch=epoch, owner=self.owner)
        return state

    async def transition(self, expected, target, *, allow_ssh=False):
        """Move phases; ``allow_ssh`` lets a partial suspend proceed past SSH sessions
        the caller keeps awake, while HTTP activity and Coder starts still block it."""
        state = await self.read()
        if self.epoch is None or state["owner"] != self.owner or state["epoch"] != self.epoch or state["anchor"] != self.anchor:
            self.lost = True
            raise InterlockError("ownership was lost")
        if state["phase"] != expected:
            raise InterlockError(f"interlock is {state['phase']}, not {expected}")
        if target == "suspending" and (state["http_active"] or state["coder_starts"]
                                       or (state["ssh_active"] and not allow_ssh)):
            raise InterlockError("proxy requests, Coder starts or SSH sessions are still active")
        await self._replace(state, epoch=self.epoch, owner=self.owner, phase=target)

    async def coder_reservation(self, workspace_id, *, reserve):
        """Persist a workspace start until its handoff is confirmed safe.

        The caller must verify safe release; an uncertain create must retain its
        reservation. Resource-version CAS serializes this with suspend and takeover.
        """
        try:
            if not isinstance(workspace_id, str) or str(uuid.UUID(workspace_id)) != workspace_id:
                raise ValueError("invalid workspace ID")
        except (TypeError, ValueError, AttributeError) as exc:
            raise InterlockError("invalid Coder workspace ID") from exc
        if type(reserve) is not bool:
            raise ValueError("reserve must be a boolean")
        state = await self.read()
        if self.epoch is None or state["owner"] != self.owner or state["epoch"] != self.epoch or state["anchor"] != self.anchor:
            self.lost = True
            raise InterlockError("ownership was lost")
        if state["phase"] != "idle":
            raise InterlockError("Coder reservation requires an idle interlock")
        starts = set(state["coder_starts"])
        if reserve:
            starts.add(workspace_id)
        else:
            starts.discard(workspace_id)
        if starts == set(state["coder_starts"]):
            return
        state["data"]["coder_starts"] = json.dumps(sorted(starts), separators=(",", ":"))
        await self._replace(state, epoch=self.epoch, owner=self.owner, phase=state["phase"])

    async def retire_suspend_epoch(self):
        """Fence a suspend request that might still be in transit after SSH ends."""
        state = await self.read()
        if self.epoch is None or state["owner"] != self.owner or state["epoch"] != self.epoch or state["anchor"] != self.anchor:
            self.lost = True
            raise InterlockError("ownership was lost")
        if state["phase"] != "suspending":
            raise InterlockError("no suspend to fence")
        next_epoch = self.epoch + 1
        await self._replace(state, epoch=next_epoch, owner=self.owner, phase="suspending")
        self.epoch = next_epoch

    async def http_change(self, amount):
        if amount not in (-1, 1):
            raise ValueError("invalid HTTP activity change")
        state = await self.read()
        if self.epoch is None or state["owner"] != self.owner or state["epoch"] != self.epoch or state["anchor"] != self.anchor:
            self.lost = True
            raise InterlockError("ownership was lost")
        if state["phase"] == "suspending" or state["http_active"] + amount < 0:
            raise InterlockError("HTTP activity cannot change in the current state")
        await self._replace(state, epoch=self.epoch, owner=self.owner, phase=state["phase"], http_active=state["http_active"] + amount)

    async def ssh_acquire(self):
        """Count an active SSH session, fencing a suspend request still in transit."""
        if self.epoch is None:
            await self.claim()
        state = await self.read()
        if state["owner"] != self.owner or state["epoch"] != self.epoch or state["anchor"] != self.anchor:
            self.lost = True
            raise PermanentInterlockError("ownership was lost")
        if state["phase"] == "releasing":
            raise InterlockError("gate release outcome is uncertain; operator recovery required")
        if state["phase"] == "suspending":
            # The connecting client must win over a suspend request in transit.
            await self.retire_suspend_epoch()
            state = await self.read()
        await self._replace(state, epoch=self.epoch, owner=self.owner, phase=state["phase"],
                            ssh_active=state["ssh_active"] + 1)

    async def ssh_release(self):
        """Drop one SSH session claim; cleanup is allowed in every phase."""
        state = await self.read()
        if self.epoch is None or state["owner"] != self.owner or state["epoch"] != self.epoch or state["anchor"] != self.anchor:
            self.lost = True
            raise PermanentInterlockError("ownership was lost")
        if state["ssh_active"] == 0:
            raise PermanentInterlockError("no SSH activity to release")
        await self._replace(state, epoch=self.epoch, owner=self.owner, phase=state["phase"],
                            ssh_active=state["ssh_active"] - 1)

    async def ssh_reconcile(self, expected):
        """Correct ``ssh_active`` to the number of sessions this proxy actually holds.

        Ambiguous acquire/release outcomes leave the durable counter skewed.
        ``expected`` is a callback evaluated after the state is read, with no
        await before the write: it returns the count of held sessions, or None
        when an interlock operation is in flight (skip). This process is the
        only writer of ``ssh_active`` (only ``ssh_acquire``/``ssh_release``
        change it, and takeover is refused while it is non-zero), and the write
        is a resourceVersion CAS, so a concurrent acquire/release cannot be
        overwritten. Returns ``(found, written)`` or None when skipped.
        """
        state = await self.read()
        if self.epoch is None or state["owner"] != self.owner or state["epoch"] != self.epoch or state["anchor"] != self.anchor:
            self.lost = True
            raise PermanentInterlockError("ownership was lost")
        wanted = expected()
        if wanted is None:
            return None
        if state["ssh_active"] != wanted:
            await self._replace(state, epoch=self.epoch, owner=self.owner, phase=state["phase"],
                                ssh_active=wanted)
        return state["ssh_active"], wanted
