# Dev sandbox image

Debian (trixie-slim) image for the persistent plain-SSH development sandboxes in
`apps/dev-sandbox` (one per worker node, Kata runtime class). It runs OpenSSH as
root in the foreground and drops to the non-root `dev` user (UID/GID `1000`,
passwordless `sudo`) per connection. It deliberately contains no personal
credentials, Kubernetes configuration, Git configuration, or SSH host keys.

The image provides OpenSSH (public-key auth only, no passwords or root login),
Git, GnuPG (pinentry-curses), zsh (the `dev` login shell), Homebrew build prerequisites, Python and uv, Node.js, kubectl, Kustomize, Helm, and Ansible. `/etc/dev-sandbox` marks the image for the personal dotfiles, and `/home/linuxbrew` is mounted from a persistent hostPath so Linuxbrew survives pod restarts. kubectl,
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
