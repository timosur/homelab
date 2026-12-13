# Spike findings: Kata sandbox SSH reachability (task zero)

Status: BLOCKED on node hardware — both target workers are down and un-wakeable
(sections 1 and 7). Spike cannot run until the nodes are physically recovered.
Spike namespace for scratch resources: `dev-sandbox-spike` (nothing created yet).

## 1. homelab-gpu outage (BLOCKER for GPU verification — escalate to user)

`homelab-gpu` (192.168.2.47, WoL MAC `2c:f0:5d:05:9d:80`) has been unreachable
since **2026-12-12T09:25:20Z** (last kubelet heartbeat; Ready=Unknown since).

Evidence gathered 2026-12-12 ~21:33–21:45 UTC:

- 6+ WoL magic packets sent via the production relay path
  (`ssh timosur@192.168.2.100` → `wakeonlan -i 192.168.2.255 2c:f0:5d:05:9d:80`),
  over ~10 minutes: zero ICMP/ARP response.
- ARP entry on homelab-amd for 192.168.2.47: `FAILED` throughout.
- MAC is consistent across the full `apps/wol-proxy/configmap.yaml` history and
  `ansible/inventory.yml` (`gpu_workers`), so a wrong-MAC misconfig is unlikely.
- No IPMI/BMC management path exists in the repo/inventory — only SSH + WoL.
- The machine is most likely powered off, hung, or has NIC WoL disabled in
  firmware/OS settings. **Physical/user intervention required.** Per supervisor
  decision (2026-12-12): no further power intervention attempts on homelab-gpu;
  the user handles the hardware.

Consequence: the spike, sandbox Running verification, and end-to-end validation
run on `homelab-amd-desktop` only. The `homelab-gpu` AgentSandbox manifest is
committed but marked **UNVERIFIED**; its tasks.md checkbox stays unticked with a
pointer to this file.

## 2. homelab-amd-desktop: WoL and power path verified working

- WoL resume from suspend-to-RAM works: magic packet via the same relay path
  resumed the node; Ready in ~30–40 s.
- The pool coordinator (`wol-proxy` desktop node group) re-suspends the idle
  pool within ~60 s of a node becoming Ready (pool idle-timeout is 5 minutes
  and the idle clock was already expired). During tests the node must be kept
  awake with HTTP keepalive requests through the existing `desktop-proxy`
  (Host: docs.timosur.com) — each request touches the coordinator's idle clock.
- Manual node suspend for the wake test is done via `kubectl debug node`
  (`systemctl suspend` as root in the host mount); direct SSH as `timosur` to
  the worker from this laptop is not authorized (see topology below).
- Safety gate honored: before any suspend, confirmed no Dark Factory sandboxes
  (`kubectl get sandbox -A` empty, no `dark-factory-sandboxes` workload pods)
  and no Coder development-workspace pods; interlock `http_active=0`.

## 3. SSH topology from the work machine

- This laptop is on 192.168.1.0/24 (routed to 192.168.2.0/24).
- `ssh timosur@192.168.2.100` (homelab-amd control plane): **works** (key
  `~/.ssh/id_rsa`), and is the WoL relay host used by wol-proxy.
- `ssh timosur@192.168.2.241` (homelab-amd-desktop): **Permission denied
  (publickey,password)** — TCP to the node works (auth prompt reached), but the
  laptop key is not authorized on the worker. Node administration therefore
  goes through `kubectl` (debug node / exec), not direct SSH.
- In-cluster `kubectl` (context `home`) works; `kustomize` v5.8.3 available.
- Docker (OrbStack) available for local image builds; ghcr.io credentials are
  configured in `~/.docker/config.json`.

## 4. Home data disk facts (hostPath home)

- `homelab-amd-desktop`: `/home` is the dedicated data disk
  (`/dev/disk/by-id/ata-APPLE_HDD_TOSHIBA_MK5065GSXF_82LJC616T`, ansible
  `home_mount_device`, `roles/home-mount`). Sandbox home hostPath goes under
  `/home/dev-sandbox/desktop`.
- `homelab-gpu`: **no** `home_mount_device` in `ansible/inventory.yml` — its
  `/home` is expected to live on the root disk (unverifiable while the node is
  down). Deviation: the GPU manifest uses the same path convention
  (`/home/dev-sandbox/gpu`) on the root filesystem; data persistence across
  suspend is unaffected, persistence across a full power loss relies on the
  root disk. Flagged for review when the node returns.

## 5. Spike design (desktop adaptation of task group 1)

- Scratch Kata pod in `dev-sandbox-spike` on `homelab-amd-desktop`:
  `runtimeClassName: kata-dark-factory`, node pinned by
  `kubernetes.io/hostname`, hostPort 2222 → container sshd, hostPath home,
  tolerations for `node.kubernetes.io/unreachable`/`not-ready` (NoExecute,
  infinite) so the pod survives short node outages during suspend tests.
- 1.1: in-cluster client reaches the sshd banner via `192.168.2.241:2222`;
  laptop reaches the same endpoint directly (TCP confirmed reachable).
- 1.2: marker file in the hostPath home → suspend node → WoL → node Ready →
  pod still Running, banner reachable, marker file intact.
- Findings (including any hostPort → pod-IP fallback need) recorded below.

## 6. Results

- 1.1/1.2: **BLOCKED** — no target worker is reachable (sections 1 and 7); the
  banner and suspend/resume tests cannot run. What is verified so far: the WoL
  relay path worked (desktop resumed from S3 in ~30–40 s on 2026-12-12 21:44 UTC
  via `wakeonlan` from homelab-amd), laptop→node TCP reachability, and the
  coordinator's demand-driven wake chain (request → WoL → Ready).
- hostPort with Kata on these nodes remains **unverified** — this is still the
  key spike question and must be answered before the change can be considered
  working. If hostPort fails, the design fallback is pod-IP discovery.

## 7. homelab-amd-desktop outage (2026-12-13, independent of the coordinator)

- Kubelet heartbeat stopped **00:04:03Z**; unreachable taints added **00:07:42Z**.
- **No coordinator suspend request** appears in the wol-proxy logs since 23:00 UTC
  — the node did NOT go down via the power-guard suspend path. It went down on
  its own (crash or power loss).
- WoL (MAC `30:9c:23:8a:30:e3`) has been unanswered for hours, including 100+
  packets from the coordinator's demand-driven retry loop alone; ARP stays
  `INCOMPLETE` from homelab-amd. The same WoL path resumed the node successfully
  the previous evening, so the machine's power/NIC state changed at ~00:04 UTC.
- Both x86 workers are now down (gpu since 09:25Z on 12-12, desktop since
  00:04Z on 12-13) while homelab-amd and both ARM nodes stayed Ready. A shared
  power/UPS event is plausible. **User/hardware intervention required**; no
  further power or WoL intervention from the implementer.
- Consequence: groups 2–4.1 proceed as committed code/manifests with all
  node-dependent verification marked UNVERIFIED (supervisor decision on record).