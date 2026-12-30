FROM rust:1-bookworm AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY migrations ./migrations
COPY src ./src

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    cargo build --release --locked \
    && cp /app/target/release/everyctl /usr/local/bin/everyctl \
    && strip /usr/local/bin/everyctl

FROM gcr.io/distroless/cc-debian12:nonroot

COPY --from=builder /usr/local/bin/everyctl /usr/local/bin/everyctl

ENTRYPOINT ["/usr/local/bin/everyctl"]
