# Multi-stage production build for KlangDeck / VBAN-Bridge
FROM rust:1-bookworm AS builder

WORKDIR /build

# Cache dependency compilation separately from application source
COPY Cargo.toml Cargo.lock build.rs ./
RUN mkdir -p src migrations && echo "fn main() {}" > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src migrations

COPY migrations ./migrations
COPY src ./src
RUN touch src/main.rs && cargo build --release --locked

FROM debian:bookworm-slim AS runtime

ARG YTDLP_URL="https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp"

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        ffmpeg \
        python3 \
    && curl -fsSL "${YTDLP_URL}" -o /usr/local/bin/yt-dlp \
    && chmod 0755 /usr/local/bin/yt-dlp \
    && rm -rf /var/lib/apt/lists/*

RUN useradd --system --create-home --home-dir /app --shell /usr/sbin/nologin klangdeck

WORKDIR /app

COPY --from=builder /build/target/release/vban-bridge /usr/local/bin/klangdeck
COPY templates ./templates
COPY static ./static
COPY .env.example ./.env.example

RUN mkdir -p /app/data /app/uploads/mp3 /app/uploads/quarantine \
    && chown -R klangdeck:klangdeck /app

ENV WEB_HOST=0.0.0.0 \
    WEB_PORT=8000 \
    UDP_PORT=6981 \
    VBAN_DEST_PORT=6980 \
    VBAN_BASE_DIR=/app \
    UPLOAD_BASE=/app/uploads \
    RUST_LOG=info

USER klangdeck

EXPOSE 8000/tcp
EXPOSE 6981/udp

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${WEB_PORT:-8000}/health" || exit 1

STOPSIGNAL SIGTERM

ENTRYPOINT ["/usr/local/bin/klangdeck"]
