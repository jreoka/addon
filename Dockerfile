FROM rust:1-slim-bookworm AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY static ./static
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN useradd -r -u 10001 -s /usr/sbin/nologin addon
COPY --from=builder /app/target/release/play-addon /usr/local/bin/play-addon
USER addon
ENV PLAY_HOST=0.0.0.0
ENV PLAY_PORT=7070
EXPOSE 7070
CMD ["play-addon"]
