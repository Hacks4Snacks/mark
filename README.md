<p align="center"><img src="web/favicon.svg" width="72" alt="Mark logo" /></p>

# Mark: Multi-session Agent Recall Keeper

> Your searchable, private archive of every AI coding chat.
>
> Ships as standalone native Rust binaries (**`mark`** and **`mark-mcp`**).

<p align="center">
  <img alt="Rust" src="https://img.shields.io/badge/rust-2024-8b5cf6.svg" />
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-8b5cf6.svg" /></a>
  <img alt="Local by default" src="https://img.shields.io/badge/data-local%20by%20default-success.svg" />
</p>

<p align="center">
  <img src="docs/images/search.png" width="820" alt="Mark — searching your AI coding history" />
</p>

Mark turns the AI coding history already stored on your machine into a
**beautiful, searchable knowledge base**, so you never lose a useful
conversation again. It indexes several sources automatically:

- **VS Code chat:** the inline/agent chats under `workspaceStorage`.
- **Copilot CLI / SDK:** including SDK-backed VS Code chats, from
  `~/.copilot/session-store.db` and `~/.copilot/session-state` event logs.
- **Coding-agent extensions:** Cline, Zoo Code, Roo, Kilo, and other
  Cline-family task histories under `globalStorage` (auto-detected).

You can also drop in your own notes and files. Everything runs **100% locally**,
so your conversations never leave your machine.

## Contents

- [Why it's better than Ctrl-F](#why-its-better-than-ctrl-f)
- [Screenshots](#screenshots)
- [Quick start](#quick-start)
- [Requirements](#requirements)
- [Documentation](#documentation)
- [Run in Docker](#run-in-docker)
- [Search modes](#search-modes)
- [Semantic engine](#semantic-engine)
- [Configuration](#configuration)
- [Usage, duration & cost](#usage-duration--cost)
- [Use it from your agent (MCP server)](#use-it-from-your-agent-mcp-server)
- [Ask your history](#ask-your-history-off-by-default-local-llm)
- [Collections](#collections)
- [Snippet & command library](#snippet--command-library)
- [Manage your archive](#manage-your-archive)
- [Privacy](#privacy)
- [Contributing](#contributing)
- [License](#license)

## Why it's better than Ctrl-F

- **Semantic search:** find conversations *by meaning*, not just exact words
  ("how I fixed the auth timeout" finds the session even if you wrote "token
  expiry bug").
- **Hybrid ranking:** keyword (FTS5/BM25) + vector similarity, fused together.
- **Auto topics & summaries:** every session gets a short summary and topic
  tags, generated locally (no LLM, no API keys).
- **Faceted browse:** filter by repository, topic, source, and recency.
- **Files, code & tools:** see which files a session touched, the code blocks,
  and which tools ran.

## Screenshots

|                                                                           |                                                                                        |
|---------------------------------------------------------------------------|----------------------------------------------------------------------------------------|
| [![Search & library](docs/images/search.png)](docs/images/search.png)     | [![Semantic search](docs/images/semantic-search.png)](docs/images/semantic-search.png) |
| [![Usage & cost dashboard](docs/images/usage.png)](docs/images/usage.png) | [![Collections](docs/images/collections.png)](docs/images/collections.png)             |
| [![Conversation detail](docs/images/detail.png)](docs/images/detail.png)  | [![Ask your history](docs/images/ask.png)](docs/images/ask.png)                        |

## Quick start

Pick whichever fits you. All run **100% locally**:

```bash
# 1) Install `mark` and `mark-mcp` into ~/.cargo/bin
cargo install --path . --locked    # then just run:  mark

# 2) Build & run from a checkout
make run                           # or ./run.sh

# 3) Run in Docker (see below)
docker compose up --build -d
```

Then open <http://127.0.0.1:8765>. The first launch indexes your history in the
background (watch the banner). Click **⟳** any time to pick up new sessions.
Data lives in `~/.mark/` (override with `MARK_DATA_DIR`).

> ONNX transformer embeddings (`BAAI/bge-small-en-v1.5`), PDF extraction, and the
> `mark-mcp` stdio server are built in by default. To build without ONNX
> (offline hash vectorizer only), pass `--no-default-features` to `cargo`.

## Requirements

- **Rust toolchain** (Edition 2024 / Rust 1.85+) if building from source, or a
  prebuilt binary / Docker image
- One or more supported chat sources on your machine (VS Code chat, Copilot CLI,
  Cursor, Claude Code, or a Cline-family extension); Mark auto-discovers them
- Optional: a local [Ollama](https://ollama.com) server for natural-language
  *Ask*

## Documentation

Full guides live in [`docs/`](docs/README.md):

| Guide                                                  | Covers                                                |
|--------------------------------------------------------|-------------------------------------------------------|
| [Getting started](docs/getting-started.md)             | Install, first launch, the UI, where data lives       |
| [Searching & filtering](docs/searching.md)             | Search modes, facets, sorting, related sessions       |
| [Collections](docs/collections.md)                     | Auto-updating groups, pin/exclude, ask-a-collection   |
| [Usage & cost](docs/usage-and-cost.md)                 | Dashboards, real vs estimated metrics, custom pricing |
| [Ask your history](docs/ask.md)                        | Local Ask and opt-in GitHub Copilot chat              |
| [Snippet & command library](docs/library.md)           | Browse code and commands across sessions              |
| [Sources & syncing](docs/sources.md)                   | Supported sources, overrides, sync behaviour          |
| [Managing your archive](docs/managing-your-archive.md) | Notes, uploads, tags, hide, delete, export            |
| [MCP server](docs/mcp.md)                              | Expose your archive to agents                         |
| [Running in Docker](docs/docker.md)                    | Containerised setup                                   |
| [Configuration reference](docs/configuration.md)       | Every `MARK_*` variable                               |
| [FAQ & troubleshooting](docs/faq.md)                   | Privacy, performance, common fixes                    |

## Run in Docker

Your conversations stay on your machine: the container mounts them
**read-only** and only writes the derived index to a named volume.

```bash
docker compose up --build -d      # http://127.0.0.1:8765
```

The mounts land on the paths mark auto-detects inside the container, so **no
`MARK_*` path variables are needed**, giving the same "no config = discover
everything" behavior as a local install. The compose file is preset for macOS +
VS Code (stable); for Insiders, Linux, or Windows edit only the **host** (left)
side of each mount under `volumes:`. The server binds to `127.0.0.1` on the host
only.

Need finer control (disable a source, add a Cline-family label, or point at
extra roots)? Bind-mount a `sources.toml` (same format as a local
`~/.mark/sources.toml`; see [`sources.example.toml`](sources.example.toml)). The
compose file ships a commented mount line for it; use the **in-container** mount
targets for any `roots` you set.

## Search modes

| Mode                 | What it does                                      |
|----------------------|---------------------------------------------------|
| **Hybrid** (default) | Best of both: keyword precision + semantic recall |
| **Semantic**         | Pure "find by meaning" via embeddings             |
| **Keyword**          | Classic exact-term FTS5 search                    |

## Semantic engine

Mark ships with [`fastembed`](https://github.com/Anush008/fastembed-rs) (local
ONNX transformer, `BAAI/bge-small-en-v1.5`, cached under `~/.mark/models`)
enabled by default, plus a parallel built-in offline hashing vectorizer fallback
(`builtin-hash`).

Open **Sources** for the active/building backend, index coverage, per-source sync
results, and retry controls. See [Sources & syncing](docs/sources.md#inspecting-sources-in-the-app).

## Configuration

All optional, via environment variables:

| Variable                            | Default                  | Purpose                                                                                                             |
|-------------------------------------|--------------------------|---------------------------------------------------------------------------------------------------------------------|
| `MARK_PORT`                         | `8765`                   | Server port                                                                                                         |
| `MARK_HOST`                         | `127.0.0.1`              | Bind address (localhost only)                                                                                       |
| `MARK_DATA_DIR`                     | `~/.mark`                | Where the SQLite DB, models, and uploads live                                                                       |
| `MARK_EMBED_MODEL`                  | `BAAI/bge-small-en-v1.5` | fastembed ONNX model (`builtin-hash` selects the offline hash vectorizer)                                           |
| `MARK_EMBED_THREADS`                | `cores/4` (1–4)          | ONNX Runtime global intra-op thread cap (`0` = all cores; spin-wait disabled)                                       |
| `MARK_EMBED_BATCH_SIZE`             | `32`                     | Documents per sequential ONNX inference batch; lower values reduce peak memory                                      |
| `MARK_MAX_EMBED_CHUNKS_PER_SESSION` | `200`                    | Cap on *embedded* chunks per session (`0` = uncapped; keyword/FTS indexes all chunks)                               |
| `MARK_MAX_HIGHLIGHT_CHARS`          | `64000`                  | Syntax-highlighting cap per code block (`0` = unlimited)                                                            |
| `MARK_PRICING_FILE`                 | built-in table           | JSON of `{model: [in, out, cached]}` USD per 1M tokens                                                              |
| `MARK_RESUME_CMD`                   | `copilot --resume {id}`  | Resume command shown in the UI                                                                                      |

**Sources** (which chat stores to scan) are configured separately. By default
mark auto-discovers them; to override paths, enable/disable a source, or add
label overrides, use `~/.mark/sources.toml` (see
[`sources.example.toml`](sources.example.toml)) or the
`MARK_SOURCE_<NAME>_ENABLED` / `MARK_SOURCE_<NAME>_ROOTS` environment variables.

See the [full configuration reference](docs/configuration.md) for every variable.

## Usage, duration & cost

Mark reads Copilot CLI metrics from `events.jsonl` when available: model,
wall-clock duration, input/output/cache token counts, premium requests and AIU.
It estimates USD cost per model, accounting for cache reads and writes, then
sums the session total. The [price table](docs/usage-and-cost.md) recognizes
model aliases and can be replaced via `MARK_PRICING_FILE`. VS Code uses final
per-request model and token metadata, estimating only missing counters. The
[usage breakdown](docs/usage-and-cost.md#reading-the-breakdown) distinguishes
measured and estimated tokens, reported and calculated costs, requested-only
models, unattributed usage and non-LLM records.
Each session detail also shows its **session id** and a copyable
`copilot --resume <id>` command.

## Use it from your agent (MCP server)

Mark can expose your archive to any MCP-aware agent (Copilot CLI, Cline,
Claude Desktop) so an agent can **recall how you solved something before**.
Install (`cargo install --path . --locked` installs both `mark` and `mark-mcp`)
and register the stdio server:

```jsonc
// e.g. Claude Desktop / Copilot CLI MCP config
{
  "mcpServers": {
    "mark": { "command": "mark-mcp" }
  }
}
```

Tools exposed:

- **`search_history`:** find past conversations by meaning or keyword
  (filters: `mode`, `source`, `repo`).
- **`get_session`:** fetch a whole conversation as Markdown by id.
- **`list_recent`:** list your most recent conversations.

Everything runs locally over stdio: no network, no API keys.

## Ask your history (off by default, local LLM)

Ask is still being refined, so it's **disabled by default** — enable it with
`MARK_ENABLE_ASK=1`. The **✦ Ask** view answers natural-language questions over
your archive. Duration analysis is computed directly from stored metrics;
narrative lookups and summaries retrieve relevant conversations and use a local
[Ollama](https://ollama.com) model to synthesise a cited answer. Everything stays
on your machine with the default loopback Ollama URL, with no API keys. A custom
remote `MARK_OLLAMA_URL` receives the selected evidence.

```bash
export MARK_ENABLE_ASK=1   # Ask is disabled by default
ollama pull llama3.2       # any installed model works; mark auto-picks one
ollama serve
```

Override the model with `MARK_OLLAMA_MODEL` or the endpoint with
`MARK_OLLAMA_URL`. While Ask is disabled the **✦ Ask** button and view never
appear; when it's enabled but Ollama isn't reachable, duration analysis remains
available and the view shows setup guidance for narrative questions.

The [GitHub Copilot preview](docs/ask.md#github-copilot-preview) is a separate
opt-in build and provider. It supports multi-turn chat without Ollama. Sign-in
alone grants no access to your archive. Only messages in that chat and excerpts
you explicitly approve can be sent to Copilot.

## Collections

**Collections** group related conversations so a long-running effort (*"the
auth refactor"*, *"learning Rust"*, *"everything about repo X"*) reads as one
place instead of scattered sessions. They're **auto-updating**: a collection
follows a saved search and its filters (query, repo, topic, source, date), so
newly indexed sessions flow in on their own. You stay in control: pin a session
that the rule missed, or remove one it shouldn't include, and that choice
**sticks across re-syncs**.

- **Save as collection:** run any search or pick filters, then click *▦ Save as
  collection* to turn the current view into an auto-updating group.
- **＋ Collection:** on any conversation, add it to (or remove it from) a
  collection by hand.
- **Overview:** each collection rolls up its sessions: total spend, time, files
  touched, topics, and date span.
- **Ask this collection:** the optional local *Ask* (see below) can be scoped to
  just one collection, so answers are drawn only from those conversations.

Collections live in the same local SQLite database. Creating a collection does
not share its contents with an AI provider.

## Snippet & command library

The **Library** brings code blocks and recorded shell calls together. Filter
by language or text, or use **Commands only** to distinguish suggested commands
from tool calls that succeeded, failed or have an unknown outcome. Open the
source turn for context. Mark never runs archived commands. See the
[Snippet & command library](docs/library.md#command-outcomes).

## Manage your archive

Your archive is yours to curate. Add your own **notes** and **upload files** to
keep alongside indexed sessions, attach **tags**, **hide** noise from the default
view, or **delete** sessions for good. Agent-created files are snapshotted so you
can view and download them later, and any conversation can be **exported to
Markdown**. See [Managing your archive](docs/managing-your-archive.md).

## Privacy

Mark is built to keep your history yours:

- **Local by default:** no account or API key is required. Search, embeddings,
  archive summaries and topic tags are generated on-device.
- **Read-only sources:** your original chat stores are never modified; Mark only
  writes its own index under `~/.mark/`.
- **Localhost by default:** the server binds to `127.0.0.1`. Local Ask uses
  the configured Ollama endpoint. Enabling Copilot requires a separate build,
  explicit sign-in and separate approval for any history shared with GitHub.

To wipe everything, stop Mark and delete the data directory (`rm -rf ~/.mark`);
your source conversations are untouched.

## Contributing

```bash
git clone https://github.com/Hacks4Snacks/mark
cd mark
make run                         # builds release binary and launches

# lint, test, and format check
make qa
```

Issues and pull requests are welcome at
<https://github.com/Hacks4Snacks/mark>.

## License

[MIT](LICENSE) © 2026 Mark Dalton Gray.
