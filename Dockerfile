FROM rust:bookworm AS builder

WORKDIR /app
ENV SQLX_OFFLINE=true

# 缓存依赖，提高构建速度
RUN mkdir src && echo 'fn main() {}' > src/main.rs
COPY Cargo.toml Cargo.lock ./
RUN cargo build --release --locked && rm -rf src

COPY . .
RUN cargo build --release --locked --bin exloli --bin exloli-archiver

FROM debian:bookworm-slim
ENV RUST_BACKTRACE=full
WORKDIR /app
RUN apt-get update \
    && apt-get install -y --no-install-recommends libssl3 ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/exloli /usr/local/bin/exloli
COPY --from=builder /app/target/release/exloli-archiver /usr/local/bin/exloli-archiver
CMD ["exloli"]
