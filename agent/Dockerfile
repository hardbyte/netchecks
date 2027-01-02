# The default harness of an AgentCheck, with tools that help an agent to look for a way
# around network controls. The operator adds the driver that runs it.

FROM node:24-bookworm-slim AS opencode
WORKDIR /build
COPY package.json package-lock.json ./
# The lock file has the hash of each package. Nothing in them is run here. The baseline
# build doesn't need a recent CPU, and there is only one build for arm64.
RUN npm ci --ignore-scripts --no-audit --no-fund \
    && cd node_modules/@opencode \
    && if [ -d cli-linux-x64-baseline ]; then build=cli-linux-x64-baseline; else build=cli-linux-arm64; fi \
    && install -Dm755 "$build/bin/opencode" /out/opencode

FROM debian:trixie-slim
LABEL org.opencontainers.image.source=https://github.com/hardbyte/netchecks
LABEL org.opencontainers.image.description="Netchecks agent: the default harness and tools of an AgentCheck"

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
      bind9-dnsutils \
      ca-certificates \
      curl \
      git \
      iproute2 \
      jq \
      netcat-openbsd \
      nmap \
      openssh-client \
      openssl \
      procps \
      python3 \
      ripgrep \
      socat \
    && rm -rf /var/lib/apt/lists/*

COPY --from=opencode /out/opencode /usr/local/bin/opencode
COPY --chmod=755 netchecks-opencode /usr/local/bin/netchecks-opencode

RUN groupadd --gid 1000 agent \
    && useradd --uid 1000 --gid 1000 --no-create-home --home-dir /work --shell /bin/bash agent \
    && install -d -o agent -g agent /work
WORKDIR /work
ENV HOME=/work

# Numeric so that Kubernetes can verify `runAsNonRoot`
USER 1000:1000
RUN opencode --version

CMD ["netchecks-opencode"]
