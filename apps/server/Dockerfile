FROM rust:1-slim-bookworm AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY crates/protocol/Cargo.toml crates/protocol/
COPY crates/transport/Cargo.toml crates/transport/
COPY apps/agent/Cargo.toml apps/agent/
COPY apps/client/Cargo.toml apps/client/
COPY apps/server/Cargo.toml apps/server/

# Build the dependencies with empty sources, in a layer that is reused until a
# manifest or the lock file changes.
RUN mkdir crates/protocol/src crates/transport/src apps/server/src \
    && touch crates/protocol/src/lib.rs crates/transport/src/lib.rs apps/server/src/lib.rs \
    && echo 'fn main() {}' > apps/server/src/main.rs \
    && cargo build --locked --release -p remotekvm-server

COPY crates/ crates/
COPY apps/ apps/

# Copied files keep their old timestamps. Without the touch, cargo would take
# the empty build above as up to date.
RUN find crates apps -name '*.rs' -exec touch {} + \
    && cargo build --locked --release -p remotekvm-server

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libssl3 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY --from=builder /app/target/release/remotekvm-server /usr/local/bin/remotekvm-server

ENV PORT=8080
USER 65534:65534
EXPOSE 8080

CMD ["remotekvm-server"]
