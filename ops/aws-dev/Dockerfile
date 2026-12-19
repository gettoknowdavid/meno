# syntax=docker/dockerfile:1
# Dev image: one build, two binaries (meno-api and meno-worker).
FROM rust:1-bookworm AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# Thin LTO keeps the link step inside 2 GiB RAM + swap on t4g.small.
ENV CARGO_PROFILE_RELEASE_LTO=thin

# Cache dependency compilation across source changes.
COPY Cargo.toml Cargo.lock ./
COPY apps/api/Cargo.toml apps/api/Cargo.toml
COPY crates/core/Cargo.toml crates/core/Cargo.toml
COPY crates/db/migrations crates/db/migrations
RUN mkdir -p apps/api/src crates/core/src \
    && printf 'fn main() {}\n' > apps/api/src/main.rs \
    && printf 'fn main() {}\n' > apps/api/src/worker.rs \
    && printf '\n' > apps/api/src/lib.rs \
    && printf '\n' > crates/core/src/lib.rs \
    && cargo build --release --locked --package meno-api --bin meno-api --bin meno-worker

COPY apps/api/src apps/api/src
COPY crates/core/src crates/core/src
# Force a rebuild: copied sources can have older mtimes than the dummy build.
RUN touch apps/api/src/main.rs apps/api/src/worker.rs apps/api/src/lib.rs crates/core/src/lib.rs \
    && cargo build --release --locked --package meno-api --bin meno-api --bin meno-worker

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl libgcc-s1 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --shell /usr/sbin/nologin meno

COPY --from=builder /src/target/release/meno-api /usr/local/bin/meno-api
COPY --from=builder /src/target/release/meno-worker /usr/local/bin/meno-worker

USER meno
EXPOSE 8080
CMD ["meno-api"]
