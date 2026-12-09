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

USER agent
ENV HOME=/home/agent
ENV PATH="/home/agent/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"

RUN curl -fsSL https://antigravity.google/cli/install.sh | bash \
    && /home/agent/.local/bin/agy --version

USER root
# Copy optional local `agy-guard` (gitignored) when present; otherwise install a safe passthrough wrapper
# so `docker build docker/assistant` succeeds from a clean repository checkout.
COPY assistant_server.py agy-guar[d] /tmp/assistant-ctx/
RUN cp /home/agent/.local/bin/agy /usr/local/bin/agy \
    && if [ -f /tmp/assistant-ctx/agy-guard ]; then \
         cp /tmp/assistant-ctx/agy-guard /usr/local/bin/agy-guard; \
       else \
         printf '#!/usr/bin/env sh\nexec /usr/local/bin/agy "$@"\n' > /usr/local/bin/agy-guard; \
       fi \
    && rm -rf /tmp/assistant-ctx \
    && chmod 755 /usr/local/bin/agy /usr/local/bin/agy-guard \
    && rm -rf /home/agent/.local/bin/agy \
    && mkdir -p /home/agent/.local/bin /home/agent/.monarr-assistant /home/agent/repo /home/agent/worktrees \
    && chown -R agent:agent /home/agent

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
