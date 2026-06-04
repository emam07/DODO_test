# ── Build stage ───────────────────────────────────────────────────────────────
FROM rust:slim-bookworm AS builder

RUN apt-get update \
    && apt-get install -y pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Copy everything — simpler, always correct.
# For faster CI iteration, commit Cargo.lock after first build.
COPY . .

RUN cargo build --release --bin invoice-service

# ── Runtime stage ──────────────────────────────────────────────────────────────
FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y ca-certificates libssl3 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/invoice-service /usr/local/bin/invoice-service

CMD ["invoice-service"]
