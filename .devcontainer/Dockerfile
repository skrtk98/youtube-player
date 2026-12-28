FROM rust:1.100-trixie
RUN apt-get update \
 && apt-get install -y --no-install-recommends jq python3 ripgrep shellcheck \
 && rm -rf /var/lib/apt/lists/*
RUN rustup component add clippy rustfmt
