FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    git \
    gnupg \
    nodejs \
    npm \
    openssh-client \
    python3 \
    tini \
    unzip \
    && mkdir -p -m 755 /etc/apt/keyrings \
    && curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg \
       -o /etc/apt/keyrings/githubcli-archive-keyring.gpg \
    && chmod go+r /etc/apt/keyrings/githubcli-archive-keyring.gpg \
    && echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main" \
       > /etc/apt/sources.list.d/github-cli.list \
    && apt-get update && apt-get install -y --no-install-recommends gh \
    && rm -rf /var/lib/apt/lists/*

RUN useradd -m -u 1000 -s /bin/bash agent \
    && mkdir -p /app /home/agent/.local/bin /home/agent/.monarr-assistant /home/agent/repo /home/agent/worktrees \
    && chown -R agent:agent /app /home/agent

ARG AGY_INSTALL_URL="https://antigravity.google/cli/install.sh"
ARG AGY_INSTALL_SHA256=""

ENV HOME=/home/agent
ENV PATH="/home/agent/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"

# Supply-chain hardening (REL-H7): never pipe unverified remote shell scripts to bash.
#Either pre-stage `agy` in the build context or pass a pinned 64-hex `AGY_INSTALL_SHA256`.
# Without the fleet guard (`agy-guard`), Antigravity stays unavailable while other backends still work.
COPY assistant_server.py ag[y] agy-guar[d] /tmp/assistant-ctx/
RUN set -eux; \
    if [ -f /tmp/assistant-ctx/agy ]; then \
      if [ -n "$AGY_INSTALL_SHA256" ]; then \
        printf '%s\n' "$AGY_INSTALL_SHA256" | grep -Eq '^[0-9a-f]{64}$'; \
        echo "${AGY_INSTALL_SHA256}  /tmp/assistant-ctx/agy" | sha256sum -c -; \
      fi; \
      install -m 0755 /tmp/assistant-ctx/agy /usr/local/bin/agy; \
    else \
      if ! printf '%s\n' "$AGY_INSTALL_SHA256" | grep -Eq '^[0-9a-f]{64}$'; then \
        echo "ERROR: AGY_INSTALL_SHA256 must be set to a 64-char lowercase SHA-256 digest (or pre-stage 'agy' in build context)" >&2; \
        exit 1; \
      fi; \
      curl -fsSL "$AGY_INSTALL_URL" -o /tmp/agy-install.sh; \
      echo "${AGY_INSTALL_SHA256}  /tmp/agy-install.sh" | sha256sum -c -; \
      chmod 0644 /tmp/agy-install.sh; \
      su -s /bin/bash agent -c "bash /tmp/agy-install.sh"; \
      rm -f /tmp/agy-install.sh; \
      install -m 0755 /home/agent/.local/bin/agy /usr/local/bin/agy; \
    fi; \
    if [ -f /tmp/assistant-ctx/agy-guard ]; then \
      install -m 0755 /tmp/assistant-ctx/agy-guard /usr/local/bin/agy-guard; \
    fi; \
    rm -rf /tmp/assistant-ctx /home/agent/.local/bin/agy; \
    mkdir -p /home/agent/.local/bin /home/agent/.monarr-assistant /home/agent/repo /home/agent/worktrees; \
    chown -R agent:agent /home/agent

USER agent
ENV PATH="/home/agent/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
ENV npm_config_prefix="/home/agent/.local"
ENV AGY_BIN="/usr/local/bin/agy-guard"
ENV PYTHONUNBUFFERED="1"
COPY --chown=agent:agent assistant_server.py /app/assistant_server.py

WORKDIR /home/agent
EXPOSE 8788

ENTRYPOINT ["/usr/bin/tini", "--"]
CMD ["python3", "-u", "/app/assistant_server.py"]
