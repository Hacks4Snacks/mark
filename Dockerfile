FROM mcr.microsoft.com/azurelinux/base/rust:1 AS builder

WORKDIR /src

# Cache third-party dependency compilation and downloaded ONNX Runtime archives
# independently from application source edits.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src/bin \
    && printf 'pub fn _stub() {}\n' > src/lib.rs \
    && printf 'fn main() {}\n' > src/main.rs \
    && printf 'fn main() {}\n' > src/bin/mark_mcp.rs \
    && cargo build --release --locked --bin mark \
    && rm -rf src target/release/deps/mark* target/release/deps/libmark* \
              target/release/mark

COPY web ./web
COPY model_pricing.json ./
COPY src ./src
RUN cargo build --release --locked --bin mark

# Stage the single multicall binary (`mark` + `mark-mcp` symlink), the C++
# runtime required by statically linked ONNX Runtime, and non-root writable
# directories (UID/GID 1000 for compatibility with existing mark-data volumes).
RUN mkdir -p /rootfs/usr/local/bin /rootfs/usr/lib \
    && cp /src/target/release/mark /rootfs/usr/local/bin/mark \
    && ln -s mark /rootfs/usr/local/bin/mark-mcp \
    && cp -a /usr/lib/libstdc++.so.6* /rootfs/usr/lib/ \
    && install -d -o 1000 -g 1000 -m 0755 /rootfs/app /rootfs/app/data /rootfs/home/mark

FROM mcr.microsoft.com/azurelinux/distroless/base:3.0

ENV PATH="/usr/local/bin:/usr/bin:/bin" \
    MARK_HOST=0.0.0.0 \
    MARK_DATA_DIR=/app/data \
    FASTEMBED_CACHE_PATH=/app/data/.fastembed \
    HF_HOME=/app/data/.hf \
    HOME=/home/mark

WORKDIR /app

COPY --from=builder /rootfs/usr/local/bin/ /usr/local/bin/
COPY --from=builder /rootfs/usr/lib/ /usr/lib/
COPY --from=builder --chown=1000:1000 /rootfs/app/ /app/
COPY --from=builder --chown=1000:1000 /rootfs/home/mark/ /home/mark/

# Run as non-root UID/GID 1000; HOME=/home/mark keeps source auto-detection
# aligned with docker-compose read-only mounts and preserves volume ownership.
USER 1000:1000

VOLUME ["/app/data"]
EXPOSE 8765

HEALTHCHECK --interval=30s --timeout=4s --start-period=20s --retries=3 \
    CMD ["/usr/local/bin/mark", "--healthcheck"]

CMD ["/usr/local/bin/mark"]
