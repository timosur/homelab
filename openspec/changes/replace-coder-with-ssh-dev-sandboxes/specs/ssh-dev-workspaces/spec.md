# Spec Delta

## Purpose

Provide the single user with a persistent, plain-SSH development sandbox on each of the
demand-powered GPU and desktop workers, woken on connect through wol-proxy and suspended when
idle, so herdr and any plain-SSH client can use homelab compute without a Coder-style proxy.

## ADDED Requirements

### Requirement: Persistent development sandbox per worker
The system SHALL run exactly one persistent development sandbox on each of `homelab-gpu` and
`homelab-amd-desktop`, each pinned to its node, running with the Kata runtime class, and backed
by node-local persistent storage for its development home directory. The home directory SHALL
survive sandbox restarts and node suspend/resume cycles, and SHALL NOT be shared between the
two nodes.

#### Scenario: One sandbox per approved worker
- **WHEN** the sandbox workloads are reconciled
- **THEN** `homelab-gpu` and `homelab-amd-desktop` each run their own sandbox with the Kata
  runtime class, and no other node runs a development sandbox

#### Scenario: Home directory survives a sandbox restart
- **WHEN** a sandbox is deleted or crashes and is recreated on the same node
- **THEN** the development home directory contains its prior data

#### Scenario: Home directory survives suspend and resume
- **WHEN** a node suspends with an existing development home and later resumes
- **THEN** the home directory data is intact and readable

### Requirement: Plain-key SSH authentication
Each sandbox SHALL run an SSH server that authenticates connections only with SSH public keys
provisioned from a Kubernetes ConfigMap that holds public keys only. No password authentication, OIDC login, or proxy-issued
credentials SHALL be part of the access path, and the same authorized key set SHALL work from
the user's local machine, RWE machine, and private MacBook.

#### Scenario: Authorized key connects
- **WHEN** a client presents an authorized private key over the SSH entry point
- **THEN** the connection is established and lands in the sandbox development environment

#### Scenario: Unauthorized connection is refused
- **WHEN** a client without an authorized key reaches the SSH entry point
- **THEN** the SSH server rejects authentication and no sandbox session starts

### Requirement: Sandbox development environment
Each sandbox image SHALL provide a Debian/Ubuntu-based development environment containing an
OpenSSH server, Git, Python with uv, Node.js, and the repository tooling the user needs
(kubectl, Kustomize, Helm, Ansible). Herdr terminal sessions and AI coding agent processes
SHALL run inside the sandbox.

#### Scenario: Herdr drives a remote sandbox session
- **WHEN** the user connects with `herdr --remote` to a sandbox target
- **THEN** herdr manages persistent terminal sessions inside that sandbox over plain SSH

#### Scenario: Toolchain is available after connect
- **WHEN** the user opens a session in a sandbox
- **THEN** git, uv/Python, Node.js, and the repository tooling are usable without further
  installation

### Requirement: LAN-only wake-on-connect SSH entry
The system SHALL expose each sandbox target through a wol-proxy TCP listener reachable only on
the home (LAN) gateway, with one dedicated port per target node group. The system SHALL NOT
publish the SSH entry ports through Pangolin, Newt, or any other internet-facing route.

#### Scenario: LAN client connects to a target port
- **WHEN** a LAN client opens the SSH entry port assigned to a node group
- **THEN** wol-proxy accepts the connection and proxies it toward that node group's sandbox

#### Scenario: No internet exposure
- **WHEN** internet-facing route configuration is rendered
- **THEN** it contains no route that exposes the SSH entry ports

### Requirement: Demand-driven wake on connect
When an SSH connection arrives while the target node is asleep or powered off, the system SHALL
send a wake-on-LAN magic packet, wait for the node and its sandbox endpoint to become
reachable, and only then proxy the connection. If the endpoint does not become reachable within
a bounded wait, the system SHALL close the client connection with an error instead of hanging
indefinitely.

#### Scenario: Connect wakes a suspended node
- **WHEN** a client connects to a target whose node is suspended
- **THEN** the node is woken, the sandbox becomes reachable, and the client session completes

#### Scenario: Connect wakes a powered-off node
- **WHEN** a client connects after the whole lab was powered off
- **THEN** the node boots, its sandbox is (re)created by the cluster, and the client session
  completes once the endpoint is reachable

#### Scenario: Wake times out
- **WHEN** the target endpoint does not become reachable within the bounded wait
- **THEN** wol-proxy closes the client connection and reports the failure

### Requirement: Idle suspend with active-session protection
The system SHALL track active SSH proxy sessions per node group and SHALL NOT suspend a node
while a session is active or a wake is in progress. When a node group has had no SSH session
for the idle threshold, the system SHALL suspend the node through the existing power-guard
fence/suspend flow. Wake requests SHALL fence any pending suspension.

#### Scenario: Active session blocks suspension
- **WHEN** an SSH session is open on a node group and its idle threshold elapses
- **THEN** the node is not suspended

#### Scenario: Idle node suspends
- **WHEN** no SSH session has been open on a node group for the idle threshold
- **THEN** the node is suspended through the power guard

#### Scenario: Connect during suspension fences the suspend
- **WHEN** a client connects while a suspension of that node group is in progress
- **THEN** the wake fences the suspension and the connection proceeds once the node is ready

### Requirement: Session continuity across suspend
Suspension SHALL preserve the running sandbox state in memory so that terminal sessions and
processes survive the suspend/resume round trip. When a node is fully powered off instead, the
sandbox SHALL be recreated at boot and its persistent home data SHALL be available, accepting
that in-memory process state is lost.

#### Scenario: Herdr session survives suspend and resume
- **WHEN** a node with an open sandbox session suspends and is woken again
- **THEN** the sandbox resumes with its processes and session state intact

#### Scenario: Power-off cycle preserves files only
- **WHEN** a node is fully powered off and later woken
- **THEN** the sandbox is recreated at boot with its persistent home data, and prior process
  state is not expected