# Stage 1: Build
FROM rust:1.93.1-bookworm AS builder

# Install clippy and rustfmt first to allow the persistent cache to cover them
RUN rustup component add clippy rustfmt

# Install build dependencies
RUN apt-get update && apt-get install -y \
    clang \
    pkg-config \
    libssl-dev \
    wget \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /usr/src/sashiko
COPY . .

## Download Linux kernel bundle (~2.5GB) during build time
## This makes the image large but ensures fast startup in Cloud Run
#RUN wget -c https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/clone.bundle -O /usr/src/sashiko/linux-kernel.bundle

# Build for release with persistent cache
# Note: some Docker versions could run into bugs when a later stage accesses a
# cached directory from previous stages, so copy the binaries into a separate
# directory first.
RUN --mount=type=cache,target=/usr/src/sashiko/target/ \
    --mount=type=cache,target=/usr/local/cargo/git/db/ \
    --mount=type=cache,target=/usr/local/cargo/registry/ \
    cargo build --release && \
    mkdir -p /app && \
    cd /usr/src/sashiko/target/release/ && \
    cp -a sashiko sashiko-cli /app

# Stage 2: Runtime
FROM debian:bookworm-slim

# Install runtime dependencies
RUN apt-get update && apt-get install -y \
    procps \
    tini \
    git \
    libssl3 \
    ca-certificates \
    wget \
    curl \
    && rm -rf /var/lib/apt/lists/*

# Install headless JRE and stock tla2tools.jar v1.8.0 (classfile major 55,
# Java 11; no CommunityModules) for the optional TLA+ stage (disabled by
# default in Settings.toml unless explicitly enabled).
RUN apt-get update && apt-get install -y --no-install-recommends \
    openjdk-17-jre-headless \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /opt/sashiko \
    && curl -fsSL \
        "https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar" \
        -o /opt/sashiko/tla2tools.jar \
    && echo "660e7b331afbf57249801377f8352d12d953c838bf94e1dedd6b4c42bc6766c8  /opt/sashiko/tla2tools.jar" \
        | sha256sum -c - \
    && chmod 0444 /opt/sashiko/tla2tools.jar

# Configure Git to rewrite git:// to https:// for hosts known to support Smart HTTP
RUN git config --global url."https://git.kernel.org/".insteadOf "git://git.kernel.org/" && \
    git config --global url."https://github.com/".insteadOf "git://github.com/" && \
    git config --global url."https://gitlab.com/".insteadOf "git://gitlab.com/" && \
    git config --global url."https://gitlab.freedesktop.org/".insteadOf "git://gitlab.freedesktop.org/"


WORKDIR /app

# Copy binaries from builder
COPY --from=builder /app /usr/local/bin

## Copy the pre-downloaded kernel bundle
#COPY --from=builder /usr/src/sashiko/linux-kernel.bundle /opt/linux-kernel.bundle

# Copy default settings and assets
COPY Settings.toml /app/Settings.toml
COPY projects /app/projects
RUN ln -s /app/projects/linux/mailing_lists.toml /app/email_policy.toml
COPY static /app/static

# Copy entrypoint script
COPY scripts/docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chmod +x /usr/local/bin/docker-entrypoint.sh

# Data directory for database, worktrees and logs
RUN mkdir -p /data/db /data/logs /tmp/sashiko_worktrees /app/third_party/linux

# Default environment variables
# Cap glibc per-thread malloc arenas so freed allocations from Tokio worker
# threads do not accumulate across hundreds of 64 MiB arenas in long-lived
# containers.
ENV MALLOC_ARENA_MAX=4 \
    SASHIKO__DATABASE__URL=/data/db/sashiko.db \
    SASHIKO__GIT__REPOSITORY_PATH=/app/third_party/linux \
    SASHIKO__REVIEW__WORKTREE_DIR=/tmp/sashiko_worktrees \
    SASHIKO__SERVER__HOST=0.0.0.0 \
    SASHIKO__SERVER__PORT=8080

EXPOSE 8080

ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/docker-entrypoint.sh"]
