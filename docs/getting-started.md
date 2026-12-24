# Getting started

Mark turns the AI coding history already on your machine into a searchable
knowledge base. This guide gets you from zero to a running archive.

## Requirements

- **Rust toolchain** (Edition 2024 / Rust 1.85+) if building from source, or a
  prebuilt release binary / Docker image.
- A modern browser (the UI is embedded in the binary and served locally).
- *Optional:* [Ollama](https://ollama.com) for local narrative answers, or
  the separate [GitHub Copilot preview](ask.md#github-copilot-preview).

Local search does not require an account or API key.

## Install & run

Pick whichever fits your workflow — all run **100% locally**.

```bash
# 1) Install `mark` and `mark-mcp` from a checkout
cargo install --path . --locked    # then just run:  mark

# 2) Build & run directly from a checkout
make run                           # or ./run.sh

# 3) Optional: build without ONNX (built-in hash vectorizer only)
cargo build --release --no-default-features
```

ONNX transformer embeddings (`BAAI/bge-small-en-v1.5`), PDF extraction, and the
`mark-mcp` stdio server are all built in by default. See
[Searching](searching.md#semantic-engine) for semantic engine details.

### Running in Docker

Prefer a container? Mark ships a Docker Compose setup that mounts your chat
stores **read-only** and keeps the index in a named volume:

```bash
docker compose up --build -d      # http://127.0.0.1:8765
```

No `MARK_*` path variables are needed — the mounts land on the paths Mark
auto-detects inside the container. See [Running in Docker](docker.md) for
per-OS customisation and tuning.

## First launch

1. Start Mark, then open <http://127.0.0.1:8765>.
2. The first launch **indexes your history in the background** — watch the banner
   at the top. Large histories take a little while to embed; search works on what
   has been indexed so far and fills in as it goes.
3. Mark keeps itself current: it **auto-syncs** new and changed sessions while
   running. Click the **⟳** (re-scan) button any time to pick up changes
   immediately.

## Where your data lives

| Path                   | Contents                                                          |
|------------------------|-------------------------------------------------------------------|
| `~/.mark/mark.db`      | The SQLite index (sessions, turns, files, tags, cost, embeddings) |
| `~/.mark/uploads/`     | Files you add through the UI                                      |
| `~/.mark/sources.toml` | *Optional* source overrides (see [Sources](sources.md))           |

Override the base directory with `MARK_DATA_DIR`. Your original chat stores are
**never modified** — Mark only reads them, and for live databases it reads a
consistent read-only snapshot.

## The UI at a glance

- **Search bar** (top) with a **Hybrid / Semantic / Keyword** mode toggle.
- **Sidebar** with stat cards and facets: source, sort, date range, repositories,
  topics, plus a "show hidden only" toggle.
- **Top-bar actions:**
  - **Collections** — auto-updating groups of conversations.
  - **Library** — paged code blocks and commands with project/date filters, plus
    independently curated answers and snippets.
  - **Usage** — spend, duration and token analytics.
  - **Sources** — source paths, sync history, index coverage, and retry controls.
  - **Ask** — local analytics, Ollama or optional Copilot chat (off by default; needs `MARK_ENABLE_ASK=1`).
  - **Add** — drop in a note or file.
  - **⟳** — re-scan now.
  - **theme** — toggle light/dark.

Each result opens a **detail view** showing the full conversation, the files it
touched, code blocks, tools that ran, a session id, and a copyable resume
command. Deep links work: `#/session/<id>`, `#/collection/<id>`, `#/library`,
`#/usage`, `#/sources`, `#/ask`, `#/collections`.

## Next steps

- [Configure which sources are indexed](sources.md)
- [Learn the search modes and filters](searching.md)
- [Group long-running efforts into collections](collections.md)
- [Expose your archive to an AI agent](mcp.md)
