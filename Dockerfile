FROM rust:1-bookworm AS builder

WORKDIR /src

RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config \
    && rm -rf /var/lib/apt/lists/*

# Cache third-party dependency compilation and downloaded ONNX Runtime archives
# independently from application source edits.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src/bin \
    && printf 'pub fn _stub() {}\n' > src/lib.rs \
    && printf 'fn main() {}\n' > src/main.rs \
    && printf 'fn main() {}\n' > src/bin/mark_mcp.rs \
    && cargo build --release --locked --bins \
    && rm -rf src target/release/deps/mark* target/release/deps/libmark* \
              target/release/mark target/release/mark-mcp

COPY web ./web
COPY model_pricing.json ./
COPY src ./src
RUN cargo build --release --locked --bins

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl libstdc++6 \
    && rm -rf /var/lib/apt/lists/*

ENV MARK_HOST=0.0.0.0 \
    MARK_DATA_DIR=/app/data \
    FASTEMBED_CACHE_PATH=/app/data/.fastembed \
    HF_HOME=/app/data/.hf

WORKDIR /app

COPY --from=builder /src/target/release/mark /usr/local/bin/mark
COPY --from=builder /src/target/release/mark-mcp /usr/local/bin/mark-mcp

RUN useradd -m -u 1000 mark && mkdir -p /app/data && chown -R mark:mark /app
# Pin HOME so Path.home() is deterministic (/home/mark). Source auto-detection
# resolves the read-only mounts the compose file lands under the app user's home.
ENV HOME=/home/mark
USER mark

VOLUME ["/app/data"]
EXPOSE 8765

HEALTHCHECK --interval=30s --timeout=4s --start-period=20s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8765/api/status >/dev/null || exit 1

CMD ["mark"]
