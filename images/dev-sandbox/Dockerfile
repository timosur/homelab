# syntax=docker/dockerfile:1

# Persistent plain-SSH Kata development sandbox image (one sandbox per worker
# node; see openspec/changes/replace-coder-with-ssh-dev-sandboxes). Keep the
# toolchain bases pinned so published image digests are reproducible.
FROM node:24-trixie-slim@sha256:83079001d4ca6bf276035aa1c7b819b9542fc87a858a4fdc52ccc014bbf92143 AS node
FROM ghcr.io/astral-sh/uv:0.9.25@sha256:13e233d08517abdafac4ead26c16d881cd77504a2c40c38c905cf3a0d70131a6 AS uv

FROM debian:trixie-slim

ARG TARGETARCH

USER root

COPY --from=node /usr/local /usr/local
COPY --from=uv /uv /uvx /usr/local/bin/

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ansible \
        build-essential \
        ca-certificates \
        curl \
        file \
        git \
        gnupg \
        locales \
        openssh-client \
        openssh-server \
        pinentry-curses \
        procps \
        python3 \
        python3-venv \
        sudo \
        zsh \
    && rm -rf /var/lib/apt/lists/* \
    && sed -i 's/^# *en_US.UTF-8/en_US.UTF-8/' /etc/locale.gen && locale-gen \
    # Personal dotfiles (chezmoi) detect the sandbox by this marker and pick
    # their dev-sandbox profile. Linuxbrew lives at its default prefix, which
    # the sandbox manifests mount from a persistent hostPath.
    && echo dev-sandbox > /etc/dev-sandbox \
    && install --directory --mode=0755 /home/linuxbrew \
    # openssh-server's postinst generates host keys; baking them into a public
    # image would share one identity across every sandbox. The entrypoint
    # generates a per-node key on a persistent hostPath instead.
    && rm -f /etc/ssh/ssh_host_* \
    && test "$TARGETARCH" = amd64 \
    && curl --fail --location --silent --show-error \
        --output /usr/local/bin/kubectl \
        https://dl.k8s.io/release/v1.36.1/bin/linux/amd64/kubectl \
    && echo '629d3f410e09bf49b64ae7079f7f0bda1191efed311f7d37fdbab0ad5b0ec2b7  /usr/local/bin/kubectl' | sha256sum --check \
    && chmod 0755 /usr/local/bin/kubectl \
    && curl --fail --location --silent --show-error \
        --output /tmp/kustomize.tar.gz \
        https://github.com/kubernetes-sigs/kustomize/releases/download/kustomize/v5.8.3/kustomize_v5.8.3_linux_amd64.tar.gz \
    && echo 'cb9e31198d3f63b44848bd0afc4c8efc56e6cfef9c93a4a39a211940e6decd61  /tmp/kustomize.tar.gz' | sha256sum --check \
    && tar --extract --gzip --file /tmp/kustomize.tar.gz --directory /usr/local/bin kustomize \
    && rm /tmp/kustomize.tar.gz \
    && chmod 0755 /usr/local/bin/kustomize \
    && curl --fail --location --silent --show-error \
        --output /tmp/helm.tar.gz \
        https://get.helm.sh/helm-v4.3.1-linux-amd64.tar.gz \
    && echo '0403a88ae20913d11b10a2467b50087721fea7581736da6b9d3992f5357fe54b  /tmp/helm.tar.gz' | sha256sum --check \
    && tar --extract --gzip --file /tmp/helm.tar.gz --strip-components=1 --directory /usr/local/bin linux-amd64/helm \
    && rm /tmp/helm.tar.gz \
    && groupadd --gid 1000 dev \
    && useradd --uid 1000 --gid 1000 --create-home --shell /usr/bin/zsh dev \
    && usermod --password '*' dev \
    && echo 'dev ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/dev \
    && chmod 0440 /etc/sudoers.d/dev \
    && install --directory --owner=dev --group=dev --mode=0755 /home/dev /etc/ssh/authorized_keys \
    && install --directory --mode=0755 /run/sshd \
    && printf '%s\n' \
        'PasswordAuthentication no' \
        'KbdInteractiveAuthentication no' \
        'PermitRootLogin no' \
        'PubkeyAuthentication yes' \
        'AllowUsers dev' \
        'AuthorizedKeysFile none' \
        'AuthorizedKeysCommand /usr/bin/cat /etc/ssh/authorized_keys/authorized_keys' \
        'AuthorizedKeysCommandUser nobody' \
        'HostKey /etc/ssh/host-keys/ssh_host_ed25519_key' \
        'UsePAM no' \
        'X11Forwarding no' \
        > /etc/ssh/sshd_config.d/dev-sandbox.conf \
    && chmod 0644 /etc/ssh/sshd_config.d/dev-sandbox.conf

# useradd leaves the dev password locked ("!"); with UsePAM no, sshd rejects a
# locked account even for key auth, so it is set to "*" (no password login, but
# not locked). Keys are read through AuthorizedKeysCommand because the kubelet
# mounts the ConfigMap in a world-writable directory, which StrictModes rejects
# for an AuthorizedKeysFile; AllowUsers limits those keys to dev.
#
# The container runs as root so sshd can bind port 22 and drop privileges per
# connection. The entrypoint generates the SSH host key on first start into
# /etc/ssh/host-keys (a persistent per-node hostPath, so the key is stable and
# unique per node), fixes ownership of the hostPath home mount (the kubelet
# creates it root-owned), and runs sshd in the foreground.
COPY --chmod=0755 entrypoint.sh /usr/local/bin/dev-sandbox-entrypoint
ENTRYPOINT ["/usr/local/bin/dev-sandbox-entrypoint"]
WORKDIR /home/dev
