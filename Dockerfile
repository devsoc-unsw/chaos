FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive

# Install essential linux commands
RUN apt update && apt install -y --no-install-recommends \
    ca-certificates \
    sudo \
    curl \
    git \
    openssh-client \
    less \
    vim \
    unzip \
    ripgrep \
    rustup \
    build-essential \
    libssl-dev \
    pkg-config \
    postgresql-client \
    && rm -rf /var/lib/apt/lists/*

# Generates the SpiceDB gRPC bindings. Keep in step with backend/Dockerfile.
ARG BUF_VERSION=1.73.0
RUN curl -fsSL "https://github.com/bufbuild/buf/releases/download/v${BUF_VERSION}/buf-Linux-$(uname -m)" \
    -o /usr/local/bin/buf && chmod +x /usr/local/bin/buf

# ubuntu:24.04 ships an `ubuntu` user at uid 1000. On a Linux host with another
# uid, .devcontainer/start.sh remaps `dev` to match when the container starts.
RUN usermod -l dev -d /home/dev -m ubuntu \
    && groupmod -n dev ubuntu \
    && echo "dev ALL=(ALL) NOPASSWD:ALL" > /etc/sudoers.d/dev \
    && chmod 0440 /etc/sudoers.d/dev

USER dev
ENV HOME=/home/dev
ENV BUN_INSTALL=/home/dev/.bun
ENV PATH="${BUN_INSTALL}/bin:/home/dev/.cargo/bin:${PATH}"

RUN curl -fsSL https://bun.sh/install | bash
# The minimal profile leaves out rust-docs, which is most of the default's size.
RUN rustup set profile minimal \
    && rustup default stable \
    && rustup component add clippy rustfmt rust-src
RUN cargo install sqlx-cli --no-default-features --features native-tls,postgres \
    && rm -rf /home/dev/.cargo/registry

# Set-up bashrc to have basic colours
RUN { \
    echo "alias ls='ls --color=auto'"; \
    echo "alias ll='ls -la --color=auto'"; \
    echo "alias grep='grep --color=auto'"; \
    echo "export PS1='\\[\\033[1;32m\\][dev-container]\\[\\033[0m\\] \\w \\$ '"; \
    echo "export BUN_INSTALL=\"\$HOME/.bun\""; \
    echo "export PATH=\"\$BUN_INSTALL/bin:\$HOME/.cargo/bin:\$PATH\""; \
} >> "$HOME/.bashrc"

RUN mkdir -p /home/dev/chaos
WORKDIR /home/dev/chaos
