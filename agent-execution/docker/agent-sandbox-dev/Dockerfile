FROM rust:1.100.0-slim-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
COPY schemas/ schemas/
RUN cargo build --locked --release -p agent-browserd -p agent-computerd -p agent-guest-ctl

FROM node:20.20.2-bookworm-slim AS node

# Playwright's Noble image contains the Chromium revision and system libraries
# used by the pinned agent-browser recipe.
FROM mcr.microsoft.com/playwright:v1.65.1-noble AS desktop
COPY --from=node /usr/local/bin/node /usr/local/bin/node
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates curl fonts-noto-core libcap2-bin nftables openbox python3 \
        util-linux xauth xclip xvfb \
    && useradd --create-home --user-group --shell /bin/bash user \
    && set -- /ms-playwright/chromium-*/chrome-*/chrome \
    && test "$#" -eq 1 && test -x "$1" \
    && install -d -m 0755 /opt/space-chromium \
    && cp -a "$(dirname -- "$1")"/. /opt/space-chromium/ \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/*

FROM desktop
COPY --from=builder /build/target/release/agent-browserd /build/target/release/agent-computerd /build/target/release/agent-guest-ctl /opt/agent-sandbox-files/bin/
COPY docker/agent-sandbox-dev/guest/ /opt/agent-sandbox-files/guest/
COPY docker/agent-sandbox-dev/entrypoint.sh docker/agent-sandbox-dev/agent-sandbox-service /opt/agent-sandbox-files/
RUN /bin/sh /opt/agent-sandbox-files/guest/install.sh docker \
    && install -m 0750 /opt/agent-sandbox-files/entrypoint.sh /usr/local/bin/agent-sandbox-entrypoint \
    && install -m 0750 /opt/agent-sandbox-files/agent-sandbox-service /usr/local/bin/agent-sandbox-service \
    && rm -rf /opt/agent-sandbox-files

EXPOSE 891 892
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=2s --timeout=4s --start-period=20s --retries=12 \
    CMD ["/usr/local/bin/agent-sandbox-service", "health"]
ENTRYPOINT ["/usr/local/bin/agent-sandbox-entrypoint"]
