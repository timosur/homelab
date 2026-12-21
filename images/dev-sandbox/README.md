# Dev sandbox image

Debian (trixie-slim) image for the persistent plain-SSH development sandboxes in
`apps/dev-sandbox` (one per worker node, Kata runtime class). It runs OpenSSH as
root in the foreground and drops to the non-root `dev` user (UID/GID `1000`,
passwordless `sudo`) per connection. It deliberately contains no personal
credentials, Kubernetes configuration, Git configuration, or SSH host keys.

The image provides OpenSSH (public-key auth only, no passwords or root login),
Git, GnuPG (pinentry-curses), zsh (the `dev` login shell), Homebrew build prerequisites, Python and uv, Node.js, kubectl, Kustomize, Helm, Ansible, Podman, and kind. `/etc/dev-sandbox` marks the image for the personal dotfiles, and `/home/linuxbrew` is mounted from a persistent hostPath so Linuxbrew survives pod restarts. kubectl,
Kustomize and Helm are pinned by checksum, so the image is amd64-only.

SSH host keys are not baked in: the entrypoint (`entrypoint.sh`) generates an
ed25519 key on first start into `/etc/ssh/host-keys`, which the sandbox
manifests mount from a persistent per-node hostPath. The key is therefore
stable per node and unique across nodes. Authorized keys are mounted at
`/etc/ssh/authorized_keys/authorized_keys` and the home directory at `/home/dev`.

The build workflow (`.github/workflows/build-dev-sandbox.yml`) builds and
validates the image on pull requests (tooling, key-only SSH config, no
`ssh_host_*` files, host keys stable per volume and unique across volumes) and
publishes amd64 images to `ghcr.io/timosur/homelab/dev-sandbox` on `main`. After
a reviewed main-branch publish, copy the reported immutable digest into the
sandbox manifests; never deploy the mutable `latest` tag.


## Nested containers (Podman, kind)

With `DEV_SANDBOX_CONTAINERS=1` and a privileged pod (Kata with containerd
`privileged_without_host_devices`, so privilege stays inside the VM), the
entrypoint creates `/dev/loop*` and `/dev/kmsg`, loop-mounts an ext4 image
(`/var/lib/dev-sandbox/containers/storage.img`, sparse, size
`DEV_SANDBOX_CONTAINERS_SIZE`, default 30G) as Podman storage (overlayfs refuses
virtio-fs as an upper layer), delegates the cgroup v2 controllers, and starts a
rootful Podman API socket at `/run/podman/podman.sock` (group `dev`). zsh exports
`CONTAINER_HOST`, `DOCKER_HOST`, and `KIND_EXPERIMENTAL_PROVIDER=podman` when the
socket exists, so `podman`, testcontainers, and `kind` work as `dev`.

Delegating cgroups moves every process out of the container's root cgroup, which
makes `kubectl exec` fail with `EUCLEAN`; use SSH.

## Commit signing (gpg-agent forwarding)

sshd sets `StreamLocalBindUnlink yes`, so a client can forward its gpg-agent
with `RemoteForward /home/dev/.gnupg/S.gpg-agent <local agent-extra-socket>`
and replace a stale socket from an earlier session. The secret key stays on the
client; the personal dotfiles set `no-autostart` and import the public key in
the sandbox.
