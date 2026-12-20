# Mark (Rust rewrite)

Drop-in Rust implementation of Mark (`mark` HTTP server + `mark-mcp` stdio server) that shares the exact same SQLite schema (`~/.mark/mark.db`), REST API, and embedded web UI ([mark/web](../mark/web)) as the Python implementation.

## Highlights

- **Single native binaries:** `mark` and `mark-mcp` embed all web assets from [mark/web](../mark/web) (override at runtime with `MARK_WEB_DIR`) and model pricing from [mark/model_pricing.json](../mark/model_pricing.json).
- **Drop-in `~/.mark/mark.db` compatibility:** Applies all schema migrations automatically and preserves manual tags, collections, tombstones, curated solutions, and vector compatibility fingerprints.
- **Faster CPU hot paths:**
  - Parallel source parsing with `rayon` (`vscode`, `claude_code`, `cline`, `copilot_cli`, `copilot_memory`, `cursor`, plus `chatgpt` and `grok` export importers).
  - Native CommonMark/GFM rendering (`comrak`) + CSS-classed syntax highlighting (`syntect`) + in-memory render cache.
  - Pooled SQLite WAL connections (`r2d2_sqlite`) and flat contiguous `Vec<f32>` vector matrix with per-session index spans.
  - Parallel built-in feature-hashing embedder (`blake2b`, byte-compatible fingerprint with Python's `builtin-hash`) plus optional local ONNX embeddings and cross-encoder reranking via `--features semantic` (`fastembed`).
  - Pure-Rust PDF text extraction (`lopdf`) with bounded page/character caps.

## Quick start

```bash
# Run QA (clippy -D warnings, tests, rustfmt check)
make rust-qa

# Build optimized release binaries
make rust-release

# Run the HTTP server on http://127.0.0.1:8765
make rust-run

# Optional: build with ONNX transformer embeddings + cross-encoder reranker
make rust-release RUST_FEATURES=semantic

# Run the MCP stdio server
make rust-mcp
```

All `MARK_*` environment variables and `~/.mark/sources.toml` overrides match the Python configuration reference in [docs/configuration.md](../docs/configuration.md).
