# Configuration reference

Every setting is **optional**. With nothing configured, Mark auto-discovers your
sources, indexes them, and serves the UI on `127.0.0.1:8765`. Configure only what
you want to change.

Configuration comes from two places:

- **Environment variables** (`MARK_*`) — listed below.
- **`sources.toml`** — which chat stores to scan; see [Sources & syncing](sources.md).

Precedence for source settings is: built-in default < `sources.toml` < env vars.

## Server & data

| Variable           | Default                 | Purpose                                                  |
|--------------------|-------------------------|----------------------------------------------------------|
| `MARK_HOST`        | `127.0.0.1`             | Bind address. Keep on localhost — this is a personal app |
| `MARK_PORT`        | `8765`                  | Server port                                              |
| `MARK_DATA_DIR`    | `~/.mark`               | Base directory for the DB and uploads                    |
| `MARK_DB_PATH`     | `$DATA_DIR/mark.db`     | SQLite index location                                    |
| `MARK_UPLOADS_DIR` | `$DATA_DIR/uploads`     | Where uploaded files are stored                          |
| `MARK_RESUME_CMD`  | `copilot --resume {id}` | Resume command shown in the UI (`{id}` is substituted)   |

## Syncing

| Variable               | Default | Purpose                                                        |
|------------------------|---------|----------------------------------------------------------------|
| `MARK_AUTO_SYNC`       | `1`     | `0` keeps the startup scan but disables polling and auto-retry |
| `MARK_SYNC_INTERVAL`   | `20`    | Seconds between source-change checks (minimum 1)               |
| `MARK_SYNC_RETRY_BASE` | `5`     | Initial automatic retry delay in seconds                       |
| `MARK_SYNC_RETRY_MAX`  | `300`   | Maximum automatic retry delay in seconds                       |

## Sources

| Variable                     | Default                  | Purpose                                 |
|------------------------------|--------------------------|-----------------------------------------|
| `MARK_SOURCES_FILE`          | `$DATA_DIR/sources.toml` | Path to the source-config TOML          |
| `MARK_SOURCE_<NAME>_ENABLED` | per-source               | `0` disables a source for one run       |
| `MARK_SOURCE_<NAME>_ROOTS`   | per-source               | Override roots (`:`-separated)          |

`<NAME>` is the upper-cased source key, e.g. `VSCODE`, `COPILOT_CLI`, `CLINE`,
`CURSOR`. See [Sources & syncing](sources.md) for details.

## Search & embeddings

| Variable                            | Default                  | Purpose                                                                      |
|-------------------------------------|--------------------------|------------------------------------------------------------------------------|
| `MARK_EMBED_MODEL`                  | `BAAI/bge-small-en-v1.5` | fastembed ONNX model id (`builtin-hash` selects the offline hash vectorizer) |
| `MARK_EMBED_THREADS`                | a quarter, max 4         | ONNX Runtime global thread cap (`0` uses all cores; spin-wait disabled)      |
| `MARK_EMBED_BATCH_SIZE`             | `32`                     | Documents per sequential ONNX batch (up to `1024`)                           |
| `MARK_HASH_DIM`                     | `1024`                   | Dimension of the built-in offline hashing vectorizer fallback                |
| `MARK_MAX_CHUNK_CHARS`              | `2000`                   | Window size for splitting long turns into search chunks                      |
| `MARK_MAX_EMBED_CHUNKS_PER_SESSION` | `200`                    | Evenly sampled embedded chunks per session (`0` = uncapped; FTS indexes all) |
| `MARK_COLLECTION_RANKED_LIMIT`      | `2000`                   | Cap on ranked semantic/hybrid collection memberships                         |

## Conversation detail

| Variable                        | Default   | Purpose                                                              |
|---------------------------------|-----------|----------------------------------------------------------------------|
| `MARK_DETAIL_TURN_PAGE_SIZE`    | `50`      | Turns rendered in the initial detail response and each added page    |
| `MARK_DETAIL_INLINE_TURN_CHARS` | `1000000` | Larger turns are rendered only after **Load turn** is selected       |
| `MARK_DETAIL_SUMMARY_CHARS`     | `2000`    | Maximum summary characters returned by the conversation detail API   |
| `MARK_DETAIL_FILE_LIMIT`        | `200`     | File references returned per detail metadata page (up to `5000`)     |
| `MARK_DETAIL_LINK_LIMIT`        | `100`     | URL references returned per detail metadata page (up to `5000`)      |
| `MARK_DETAIL_ATTACHMENT_LIMIT`  | `200`     | Attachment metadata rows returned per page (up to `5000`)            |
| `MARK_MAX_HIGHLIGHT_CHARS`      | `64000`   | Syntax-highlighting cap per code block (`0` = unlimited)             |

## Cost & usage

| Variable            | Default        | Purpose                                                                             |
| ------------------- | -------------- | ----------------------------------------------------------------------------------- |
| `MARK_PRICING_FILE` | built-in table | JSON of `{model: [input, output, cached, write5m?, write1h?]}` in USD per 1M tokens |

See [Usage & cost analytics](usage-and-cost.md#customising-prices) for the file
format.

## Ask (local LLM)

Ask is **disabled by default** while it's being refined. Set `MARK_ENABLE_ASK=1`
to turn it on; until then the **✦ Ask** UI stays hidden and its API routes are
not mounted.

| Variable                          | Default                         | Purpose                                                                       |
|-----------------------------------|---------------------------------|-------------------------------------------------------------------------------|
| `MARK_ENABLE_ASK`                 | `0`                             | Master switch for the whole Ask feature (`1` enables it; off by default)      |
| `MARK_OLLAMA_URL`                 | `http://localhost:11434`        | Ollama endpoint                                                               |
| `MARK_OLLAMA_MODEL`               | *(auto-pick)*                   | Force a specific installed Ollama model                                       |
| `MARK_ASK_NUM_CTX_CAP`            | `16384`                         | Ceiling on the context window requested (clamped to the model's own length)   |
| `MARK_ASK_DEFAULT_NUM_CTX`        | `8192`                          | Fallback window when the model doesn't report a context length                |
| `MARK_ASK_RESERVE_OUTPUT_TOKENS`  | `1024`                          | Preferred answer-token reserve (clamped when the model window is smaller)     |
| `MARK_ASK_MAX_CANDIDATE_PASSAGES` | `80`                            | Passages retrieved (and reranked) before packing into the budget              |
| `MARK_ASK_PER_SESSION_PASSAGES`   | `2`                             | Max passages drawn from any one session (favours breadth across sessions)     |
| `MARK_ASK_NEIGHBOR_TURNS`         | `1`                             | Surrounding turns included on each side of a matched passage                  |
| `MARK_ASK_MAX_TURN_CHARS`         | `4000`                          | Cap on characters from the matched passage itself                             |
| `MARK_ASK_NEIGHBOR_CHARS`         | `800`                           | Cap on characters from each surrounding neighbour turn (drives breadth)       |
| `MARK_ASK_SOURCE_EXCERPT_CHARS`   | `320`                           | Bounded matched-passage excerpt retained in the API (UI shows exact prompt evidence) |
| `MARK_ASK_RECENT_SESSION_CANDIDATES` | `20`                         | Recent sessions considered as an extra lane for recency intent                |
| `MARK_ASK_AGGREGATE_SESSION_LIMIT` | `12`                            | Ranked sessions supplied to structured summary/duration analysis              |
| `MARK_ASK_RERANK`                 | `1`                             | Cross-encoder reranking of passages (needs `semantic` extra; `0` disables)    |
| `MARK_RERANK_MODEL`               | `Xenova/ms-marco-MiniLM-L-6-v2` | fastembed cross-encoder used for reranking                                    |
| `MARK_ASK_MIN_RERANK_SCORE`       | `-8.0`                          | Minimum cross-encoder score accepted as context; tune for custom rerank models |

The number of **sources** an answer cites is not a fixed setting: Ask packs as
many distinct sessions as fit the model's context window, so a larger
`MARK_ASK_NUM_CTX_CAP` (or a roomier model) yields more sources.

See [Ask your history](ask.md).

Numeric settings are validated at startup with named errors. In particular,
`MARK_MAX_CHUNK_CHARS` must exceed the 200-character chunk overlap,
per-session Ask passages cannot exceed the total candidate count, and reserved
answer tokens must be smaller than the configured context ceiling.

## GitHub Copilot preview

The [Copilot provider](ask.md#github-copilot-preview) requires a build with
`--features copilot`, `MARK_ENABLE_ASK=1` and a loopback listener. It is
independent of the Copilot CLI history source and MCP server.

| Variable | Default | Purpose |
| --- | --- | --- |
| `MARK_ENABLE_COPILOT` | `0` | Make GitHub Copilot available in Ask; does not sign in or share history |
| `MARK_COPILOT_CLIENT_ID` | unset | Public client ID of a GitHub App with device flow enabled |
| `MARK_COPILOT_RUNTIME` | unset | Absolute path to the trusted matching `copilot-runtime` executable |

## Uploads & attachments

| Variable                        | Default   | Purpose                                                          |
|---------------------------------|-----------|------------------------------------------------------------------|
| `MARK_MAX_UPLOAD_BYTES`         | `100 MiB` | Largest file accepted via **Add** (body limit scales to match)   |
| `MARK_MAX_ATTACHMENT_BYTES`     | `2 MiB`   | Captured agent-created attachment size limit                     |
| `MARK_MAX_EXTRACTED_TEXT_CHARS` | `5000000` | Maximum extracted text retained from an uploaded file            |
| `MARK_MAX_PDF_PAGES`            | `1000`    | Maximum pages inspected while extracting an uploaded PDF         |
| `MARK_PDF_EXTRACT_MEMORY_BYTES` | `512 MiB` | Memory ceiling for the isolated PDF extraction process          |
| `MARK_MAX_ATTACHMENT_BYTES` | `512 KiB` | Largest agent-created file snapshotted for later viewing/download |

See [Managing your archive](managing-your-archive.md).
