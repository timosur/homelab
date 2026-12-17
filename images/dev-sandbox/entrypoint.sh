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

exec /usr/sbin/sshd -D -e
