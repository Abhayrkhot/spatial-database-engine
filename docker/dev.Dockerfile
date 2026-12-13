# Toolchain image for development, tests and benchmarks (scripts/dev.sh).
FROM rust:1.100.1-slim-bookworm

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates curl git jq postgresql-client procps python3 \
 && rm -rf /var/lib/apt/lists/* \
 && rustup component add clippy rustfmt

# The registry cache is bind-mounted from the host at /cargo (see scripts/dev.sh), so the
# toolchain binaries stay on PATH from /usr/local/cargo/bin while downloads persist.
ENV CARGO_HOME=/cargo \
    PATH=/usr/local/cargo/bin:$PATH \
    CARGO_TERM_COLOR=never
