#!/bin/sh
# Start sshd for the dev sandbox with a stable, per-node host key.
#
# The image ships no SSH host keys (shared keys in a public image would let
# anyone impersonate a sandbox). The sandbox manifests mount a per-node hostPath
# directory at /etc/ssh/host-keys, so the key generated on first start survives
# sandbox recreation and node reboots, and differs between nodes.
set -eu

key_dir=/etc/ssh/host-keys
key="$key_dir/ssh_host_ed25519_key"

install --directory --owner=root --group=root --mode=0700 "$key_dir"

# The private key is moved into place last, so an interrupted first start leaves
# no usable half-written key and the next start regenerates it.
if [ ! -s "$key" ]; then
    rm -f "$key" "$key.pub" "$key_dir/.new" "$key_dir/.new.pub"
    ssh-keygen -q -t ed25519 -N '' -C "dev-sandbox" -f "$key_dir/.new"
    mv "$key_dir/.new.pub" "$key.pub"
    mv "$key_dir/.new" "$key"
fi
chmod 0600 "$key"
chmod 0644 "$key.pub"

# The kubelet creates the hostPath home root-owned.
chown dev:dev /home/dev
# Linuxbrew's persistent hostPath prefix, also created root-owned.
chown dev:dev /home/linuxbrew

# Nested containers (Podman, kind), only in sandboxes whose manifest sets
# DEV_SANDBOX_CONTAINERS=1 and runs the pod privileged. Privileged applies to the
# Kata VM only (containerd privileged_without_host_devices), so /dev is the
# guest's minimal set and the devices Podman and kind need are created here.
if [ "${DEV_SANDBOX_CONTAINERS:-}" = 1 ]; then
    [ -e /dev/loop-control ] || mknod /dev/loop-control c 10 237
    for i in 0 1 2 3 4 5 6 7; do
        [ -e "/dev/loop$i" ] || mknod "/dev/loop$i" b 7 "$i"
    done
    [ -e /dev/kmsg ] || mknod /dev/kmsg c 1 11
    # kind bind-mounts /lib/modules; the Kata guest kernel has its modules built in.
    mkdir -p /lib/modules /run/podman /var/lib/containers/storage

    # The hostPath is virtio-fs, which overlayfs refuses as an upper layer, so
    # container storage lives in an ext4 image file on it. Built under a temporary
    # name so an interrupted first start leaves no half-formatted image.
    img_dir=/var/lib/dev-sandbox/containers
    img="$img_dir/storage.img"
    if [ ! -s "$img" ]; then
        rm -f "$img_dir/.new.img"
        truncate -s "${DEV_SANDBOX_CONTAINERS_SIZE:-30G}" "$img_dir/.new.img"
        mkfs.ext4 -q "$img_dir/.new.img"
        mv "$img_dir/.new.img" "$img"
    fi
    mountpoint -q /var/lib/containers/storage || mount -o loop "$img" /var/lib/containers/storage

    # cgroup v2 only delegates controllers from a cgroup without processes, so
    # move everything into a leaf first. This makes `kubectl exec` fail (the Kata
    # agent attaches exec'd processes to the root); the sandbox is SSH-only.
    cg=/sys/fs/cgroup
    mkdir -p "$cg/init"
    for _ in $(seq 1 20); do
        xargs -rn1 < "$cg/cgroup.procs" > "$cg/init/cgroup.procs" 2>/dev/null || true
        sed -e 's/ / +/g' -e 's/^/+/' "$cg/cgroup.controllers" > "$cg/cgroup.subtree_control" 2>/dev/null && break
    done
    # Fail the start (not hang) when delegation is impossible, e.g. an unprivileged pod.
    grep -q memory "$cg/cgroup.subtree_control"

    # Rootful Podman API for dev (kind, testcontainers): the VM is the isolation
    # boundary and dev already has passwordless sudo.
    sock=/run/podman/podman.sock
    podman system service --time=0 "unix://$sock" &
    for _ in $(seq 1 50); do [ -S "$sock" ] && break; sleep 0.1; done
    chgrp dev "$sock"
    chmod 0660 "$sock"
fi

exec /usr/sbin/sshd -D -e
