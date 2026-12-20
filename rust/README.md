# Mark (Rust rewrite)

Drop-in Rust implementation of Mark (`mark` HTTP server + `mark-mcp` stdio server) that shares the exact same SQLite schema (`~/.mark/mark.db`), REST API, and embedded web UI ([mark/web](../mark/web)) as the Python implementation.

## Highlights

- **Single native binaries:** `mark` and `mark-mcp` embed all web assets from [mark/web](../mark/web) (override at runtime with `MARK_WEB_DIR`) and model pricing from [mark/model_pricing.json](../mark/model_pricing.json).
- **Drop-in `~/.mark/mark.db` compatibility:** Applies all schema migrations automatically and preserves manual tags, collections, tombstones, curated solutions, and vector compatibility fingerprints.
- **Faster CPU hot paths:**
  - Parallel source parsing with `rayon` (`vscode`, `claude_code`, `cline`, `copilot_cli`, `copilot_memory`, `cursor`, plus `chatgpt` and `grok` export importers).
  - Native CommonMark/GFM rendering (`comrak`) + CSS-classed syntax highlighting (`syntect`) + in-memory render cache.
  - Pooled SQLite WAL connections (`r2d2_sqlite`) and flat contiguous `Vec<f32>` vector matrix with per-session index spans.
  - Local ONNX transformer embeddings (`BAAI/bge-small-en-v1.5`) and cross-encoder reranking enabled by default via `fastembed` (models cached in `~/.mark/models`), plus a parallel `builtin-hash` fallback (`blake2b`, byte-compatible fingerprint with Python).
  - Pure-Rust PDF text extraction (`lopdf`) with bounded page/character caps.

## Quick start

```bash
# Run QA (clippy -D warnings, tests, rustfmt check)
make rust-qa

# Build optimized release binaries (includes ONNX transformer embeddings by default)
make rust-release

# Run the HTTP server on http://127.0.0.1:8765
make rust-run

# Optional: build without ONNX (hash vectorizer only)
cargo build --manifest-path rust/Cargo.toml --release --no-default-features

# Run the MCP stdio server
make rust-mcp
```

All `MARK_*` environment variables and `~/.mark/sources.toml` overrides match the Python configuration reference in [docs/configuration.md](../docs/configuration.md), with higher Rust defaults enabled by native performance:

| Variable | Rust default | Notes |
| --- | --- | --- |
| `MARK_MAX_HIGHLIGHT_CHARS` | `64000` | Syntax-highlighting cap per code block (`0` = unlimited) |
| `MARK_MAX_EMBED_CHUNKS_PER_SESSION` | `200` | Per-session semantic embedding cap (`0` = uncapped) |
| `MARK_EMBED_THREADS` | `cores/4` (1–4) | ONNX Runtime global intra-op thread cap (`0` = all cores; spin-wait disabled) |
| `MARK_EMBED_BATCH_SIZE` | `32` | Chunks embedded per sequential ONNX batch (up to `1024`) |
| `MARK_DETAIL_TURN_PAGE_SIZE` | `50` | Initial/paged turns per session request (up to `500`) |
| `MARK_DETAIL_INLINE_TURN_CHARS` | `1000000` | Inline turn render threshold (1 MB; deferred preview = 16 KB) |
| `MARK_DETAIL_FILE_LIMIT` / `LINK` / `ATTACHMENT` | `200` / `100` / `200` | Metadata sidebar initial page sizes (up to `5000`) |
| `MARK_COLLECTION_RANKED_LIMIT` | `2000` | Cap on ranked semantic/hybrid collection memberships |
| `MARK_MAX_UPLOAD_BYTES` | `100 MiB` | Upload cap (HTTP body limit scales automatically) |
| `MARK_MAX_ATTACHMENT_BYTES` | `2 MiB` | Captured agent-created attachment size limit |
| `MARK_SYNC_INTERVAL` | `5` (s) | Background source-change poll interval (min `1` s) |
