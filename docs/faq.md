# FAQ & troubleshooting

Quick answers to common questions. If something here doesn't cover it, the
[other docs](README.md) go deeper per feature.

## Privacy & data

**Does anything leave my machine?**
Indexing and search run locally. Initial model downloads can use the network.
Local [Ask](ask.md) sends your question and context to the configured Ollama
endpoint, which defaults to localhost. The separate [GitHub Copilot preview](ask.md#github-copilot-preview)
sends your Copilot messages and any approved excerpts to GitHub. It is off by
default. Signing in alone does not grant access to Mark history.

**Does Mark modify my original chat history?**
No. Sources are read **read-only**; live databases are read as a consistent
snapshot. Mark only writes its own index under `~/.mark/`.

**Where is my data stored?**
In `~/.mark/` by default (`mark.db` and `uploads/`). Override with
`MARK_DATA_DIR`. See [Managing your archive](managing-your-archive.md#what-lives-where).

**How do I wipe everything and start over?**
Stop Mark and delete the data directory: `rm -rf ~/.mark` (or your
`MARK_DATA_DIR`). Your original chat stores are untouched.

## Setup & install

**`mark` isn't found after install.**
If you installed via `cargo install --path . --locked`, ensure `~/.cargo/bin`
is on your `PATH`. You can also run `./target/release/mark` directly after
`make release`.

**Do I need the `semantic` feature?**
It is enabled by default in release builds. You can build with
`cargo build --release --no-default-features` or set
`MARK_EMBED_MODEL=builtin-hash` to use the built-in offline vectorizer instead.
See [Searching → Semantic engine](searching.md#semantic-engine).

**Port 8765 is already in use.**
Set a different port: `MARK_PORT=9000 mark`.

## Indexing & syncing

**The first launch is slow / pegs my CPU.**
First-time indexing embeds your whole history. The transformer backend caps
itself at about a quarter of your cores (max 4) by default so it stays in the
background — raise it with `MARK_EMBED_THREADS` (or `0` for all cores) for maximum
speed. Search works on whatever is indexed so far and fills in as it goes.

**New sessions aren't showing up.**
Mark auto-syncs while running, but you can force it with the **⟳** button. If you
disabled syncing (`MARK_AUTO_SYNC=0`), Mark still scans once at startup, but ⟳
is the only trigger after that and failed scans are not retried automatically.
Confirm the source is enabled and its roots exist — see
[Sources & syncing](sources.md).

**A source isn't detected.**
Check that its path matches what Mark probes (different OSes and editor channels
use different paths). Override the roots in `~/.mark/sources.toml` or via
`MARK_SOURCE_<NAME>_ROOTS`. For Cline forks Mark doesn't recognise, add a label
override.

**I disabled a source but its sessions are still there.**
That's intentional — disabling stops scanning but never deletes indexed data. To
remove sessions, delete them explicitly. See
[Managing your archive](managing-your-archive.md#delete-a-session).

## Search

**Semantic search returns weak results.**
You may be on the built-in fallback vectorizer (`builtin-hash`). Ensure Mark was
built with default features (not `--no-default-features`) and check **Sources &
index health** for the active model or any model-download error.

**I want exact-string matching.**
Switch the mode toggle to **Keyword** for FTS5/BM25 exact-term search. See
[Searching & filtering](searching.md#search-modes).

## Cost numbers

**The costs look wrong.**
Check **Usage breakdown** for source-reported costs, calculated estimates,
measured tokens and text estimates. VS Code uses reported counters where
available. The totals are not a bill for your plan. Override prices with
`MARK_PRICING_FILE` — see
[Usage & cost](usage-and-cost.md#customising-prices).

**Why is some usage unattributed?**
A source can report tokens or cost without identifying a model. Automatic
selections and profile names are not evidence of the model that ran. Expand
**Unattributed usage by source** to see which adapters contributed. See
[Reading the breakdown](usage-and-cost.md#reading-the-breakdown).

## Ask

**I don't see the ✦ Ask button or view.**
Ask is **disabled by default** while it's being refined. Enable it by setting
`MARK_ENABLE_ASK=1` before starting Mark; the button, view, and its API routes
only appear when the flag is on.

**The Ask view says no local LLM was detected.**
Duration analysis still works directly from stored metrics. Narrative lookups
and summaries need a local [Ollama](https://ollama.com) server. Run `ollama
serve` and pull a model (`ollama pull llama3.2`). Point Mark elsewhere with
`MARK_OLLAMA_URL` / `MARK_OLLAMA_MODEL` if needed. See [Ask your history](ask.md).

## MCP

**My agent can't see my history.**
Ensure `mark-mcp` is built/installed (`cargo install --path . --locked` or
`make release`), register it as a stdio MCP server, and make sure it can read
the same `~/.mark/mark.db` (set `MARK_DATA_DIR` in the server's environment if
your data lives elsewhere). See [MCP server](mcp.md).
