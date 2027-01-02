# The driver of an AgentCheck. An init container copies it into the agent's container,
# which can have any image, so it has to be static.
FROM --platform=$BUILDPLATFORM rust:1-alpine AS driver
ARG TARGETARCH
# Compiles for the other platform without emulation, which would be very slow
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
WORKDIR /build
COPY agent-driver/Cargo.toml agent-driver/Cargo.lock ./
COPY agent-driver/src src
RUN case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-musl ;; \
      arm64) target=aarch64-unknown-linux-musl ;; \
      *) echo "unsupported platform: $TARGETARCH" >&2; exit 1 ;; \
    esac \
    && rustup target add "$target" \
    && cargo build --release --locked --target "$target" \
    && install -Dm755 "target/$target/release/netcheck-agent-driver" /out/netcheck-agent-driver

FROM ghcr.io/astral-sh/uv:python3.12-bookworm-slim AS build

ENV UV_LINK_MODE=copy \
    UV_COMPILE_BYTECODE=1

# Sync dependencies using UV, but don't install the project yet
# Mount pyproject.toml and uv.lock to install dependencies
WORKDIR /app
RUN --mount=type=cache,target=/root/.cache \
    --mount=type=bind,source=uv.lock,target=uv.lock \
    --mount=type=bind,source=pyproject.toml,target=pyproject.toml \
    uv sync --frozen --no-dev --no-install-project

# Copy the application code to the build stage
ADD . /app

RUN --mount=type=cache,target=/root/.cache \
    uv sync --frozen --no-dev

# Runtime Stage
FROM python:3.12-slim-bookworm
LABEL org.opencontainers.image.source=https://github.com/hardbyte/netchecks

# Set environment variables for Python
ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    VIRTUAL_ENV=/app/.venv \
    PATH="/app/.venv/bin:$PATH"

RUN groupadd --gid 1000 netchecks \
    && useradd --uid 1000 --gid 1000 --no-create-home --home-dir / --shell /usr/sbin/nologin netchecks

# Copy the virtual environment and application from the build stage
COPY --from=build /app /app
COPY --from=driver /out/netcheck-agent-driver /usr/local/bin/netcheck-agent-driver

# Numeric so that Kubernetes can verify `runAsNonRoot`
USER 1000:1000

# Fail the build if the application isn't readable by an unprivileged user
RUN netcheck --version

ENTRYPOINT ["netcheck"]
CMD ["http", "-v"]
