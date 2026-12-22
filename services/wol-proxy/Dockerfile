# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS build
WORKDIR /src

# Cache dependencies first: the manifest and lock file alone trigger a
# re-build only when they change.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo "fn main() {}" > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src target/release/.fingerprint/wol-proxy-*

COPY src src
# Build for the target architecture; the image is built per arch (amd64, arm64).
# `touch`: the copied sources can be older than the stub build above, and cargo
# would then keep the empty stub. The check fails the build if that happens.
RUN touch src/main.rs \
    && cargo build --release --locked \
    && ./target/release/wol-proxy --help | grep -q validate

FROM debian:bookworm-slim

# openssh-client: ssh-relay wake method and the host power-guard SSH client.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates openssh-client python3 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 1000 --create-home wolproxy

# The host power guard stays Python for now (approved decision 5).
COPY --from=build /src/target/release/wol-proxy /usr/local/bin/wol-proxy
COPY host/power_guard.py /usr/local/bin/dark-factory-power-guard
COPY host/power_command.sh /usr/local/bin/dark-factory-power-command
RUN chmod 0755 /usr/local/bin/wol-proxy \
    && chmod 0755 /usr/local/bin/dark-factory-power-guard \
    && chmod 0755 /usr/local/bin/dark-factory-power-command

USER 1000:1000
ENTRYPOINT ["/usr/local/bin/wol-proxy"]
CMD ["serve", "--config", "/config/config.yaml"]