# Searching & filtering

Mark's whole reason to exist is finding the conversation you half-remember. This
page explains the three search modes, the sidebar facets, sorting, and related
sessions.

## Search modes

The toggle next to the search bar picks how a query is matched:

| Mode                 | What it does                                 | Reach for it when…                                     |
|----------------------|----------------------------------------------|--------------------------------------------------------|
| **Hybrid** (default) | Fuses keyword precision with semantic recall | Almost always — it's the best general default          |
| **Semantic**         | Pure "find by meaning" via vector embeddings | You remember the *idea* but not the words              |
| **Keyword**          | FTS5 prefix and phrase search with BM25      | You know an exact identifier, error string, or command |

**Hybrid** searches the original query by meaning. For unquoted multi-word
queries it also looks for keyword prefixes, ignoring common words like `how`,
`to` and `the` so they don't admit a result on their own. Use **Keyword** to
keep those words, or quote a phrase to require the words in order.

Semantic candidates must clear a minimum cosine similarity for the active
backend before ranking. For single terms, BGE also drops matches too far below
the best candidate. Mark combines the remaining hits and keyword matches with
**Reciprocal Rank Fusion (RRF)** and picks the best passage per session.
If neither finds a match, the result is empty. [Related sessions](#related-sessions)
are separate suggestions, not substitutes for search hits or Ask citations.

The result bar shows **relative rank within this search**, not confidence.
A score of `1` means the top-ranked hit, not a guaranteed answer. Changing the
query or filters starts a new ranking; late responses to earlier searches are
discarded.

An empty query is not an error — it becomes a **browse** of everything, ordered
by your chosen sort and narrowed by whatever facets are active.

### Exact phrase search

Wrap a phrase in double quotes to require those words together and in that
order. For example, `"repository evidence"` matches *repository evidence*, but
not *evidence from the repository* or *repository logs provide evidence*.

Quoted phrases use the complete keyword index and suppress semantic expansion,
even when **Hybrid** or **Semantic** mode is selected. This keeps every returned
session tied to a literal phrase match. Multiple quoted phrases are all
required. In a mixed query such as `rotation "repository evidence"`, the quoted
phrase is required and the unquoted text is matched as an additional keyword.
Without quotes, terms retain the normal keyword/semantic behavior described
above.

## The sidebar facets

Every filter is additive — combine as many as you like. The result count and an
"active filters" strip update live.

In narrow windows, open **Filters** to see the sidebar controls. Close them
again to see more results without losing your selections. The search modes
and sort selector stay visible when filters are collapsed.

- **Source** — VS Code, Copilot CLI, Cline-family agents, Cursor, ChatGPT, and
  your own notes/uploads. See [Sources](sources.md).
- **Repositories** — Mark keeps qualified names such as `north/core` and
  `south/core` distinct, even when sessions have identical titles. If no
  qualified name is available, Mark uses the local project path when known.
  A saved short name such as `core` matches a qualified name or path only when
  it identifies one repository. Select the full name to resolve ambiguity.
- **Topics** — the locally generated topic tags (a tag cloud). You can also add
  or remove tags by hand. Selecting multiple topics uses **match all** semantics:
  a conversation must contain every selected topic. See
  [Managing your archive](managing-your-archive.md#topics--tags).
- **Date range** — a from/to window on each session's activity.
- **Show hidden only** — review hidden sessions and choose **Unhide** on a
  result to restore it. Remove the **Hidden only** chip to return to the
  normal list.

Use **Clear filters** to reset all facets, including hidden-only mode, without
clearing the search text. The first-run and no-match screens offer **Ask**
only when [Ask is enabled](ask.md).

## Sorting

The **Sort** dropdown defaults to **Most recent** when browsing and
**Relevance** for a search. An explicit choice such as **Oldest** carries
over when you change the query or filters.

| Option | Behaviour |
| --- | --- |
| **Relevance** | Strongest matching passages first. Available only with a query. |
| **Most recent** | Newest activity first, even for a query. |
| **Oldest** | Earliest activity first. |
| **Longest** | Most turns first. |
| **Title A–Z** | Alphabetical by title. |

Activity uses the last update, falling back to creation time. Undated
sessions sort last in either date order. Mark sorts all matches before
limiting the page and breaks ties by session ID, so **Load more** preserves
the order of previous results in an unchanged archive. The rank bar still
shows relevance when you sort by another field.

## Reading a result

Click any result to open the **detail view**, which shows:

- The full conversation, turn by turn, with assistant *thinking* where captured.
- **Files touched**, **code blocks**, and **tools** that ran during the session.
- The **session id** and a copyable resume command (e.g. `copilot --resume <id>`),
  configurable via `MARK_RESUME_CMD`.
- A **reading-progress** bar as you scroll a long transcript.

### Jump to evidence

Search results open the turn containing their best-matching passage. Mark loads
only the page containing that turn, highlights matching text, and outlines the
selected turn. Use **Load previous turns** or **Load more** to expand its context.
Browse results and document-only records still open at the conversation/document
level when no turn target exists.

The sticky **Find in conversation** control searches all indexed user and
assistant messages, including turns that have not been loaded in the browser.
Press Enter or **Find** to search. Double quotes require a phrase, just as in
keyword search. The previous/next controls move between **matching turns**, not
individual word occurrences, and show your position in the complete match set.
Session titles, tags, attachments, and display-only reasoning are not part of
this transcript search. Semantic results can point to a relevant turn without
a literal highlight; Mark indicates that distinction instead of fabricating one.

An oversized target opens a bounded excerpt around the matched text, with at
most 4,000 characters per message/reasoning field. **Load full turn** remains an
explicit action. Finding or navigating evidence does not eagerly render the
whole conversation or change the archive.

Each turn has a **Copy turn link** button. A link such as
`#/session/example?turn=40&q=%22orbital%20evidence%22` identifies turn 40 and retains
the search query; the turn number in a URL is one-based. Reload and browser
back/forward preserve the target. A missing or invalid turn falls back to the
beginning with an explanatory message. These links refer to your local archive;
they are not public sharing links. They rely on source turn numbering rather
than regenerated chunk IDs and are not immutable snapshots of edited content.

### Evidence API

- Search responses include an additive `match` object containing `turn_index`,
  `source_type`, and `query`. Document matches have no turn target.
- Ranked results identify `score_kind` as `relative_rank`. For the selected
  passage, `keyword_bm25` is the raw FTS5 score (lower is better) and
  `semantic_similarity` is cosine similarity (higher is better). A signal is
  `null` if that ranker did not return the passage.
- `GET /api/sessions/{id}?turn_index=39` loads the normal-sized page containing
  that zero-based turn and reports `target_turn_found` plus `turns_offset`.
- `GET /api/sessions/{id}/matches?q=...` returns ordered, deduplicated
  `turn_indices`, `total`, `offset`, `limit`, and `has_more`. Pages are limited
  to 100 turns. An optional `turn_index` selects the matching page near a target;
  `target_position` reports how many matches precede it.
- `GET /api/sessions/{id}/turns/39?preview=true&q=...` returns a bounded rendered
  excerpt, marked `preview` when truncated. Omit `preview` to retain the existing
  explicit full-turn read. Evidence queries are limited to 2,000 characters.

Exact-ID evidence reads retain the same visibility behavior as conversation
detail reads, including access to a user-hidden conversation by its ID.

### Related sessions

Each conversation links to a handful of **related sessions** — found by semantic
similarity to the one you're reading — so you can follow a train of thought across
separate chats without searching again.

## Save a search

Run any query or set of filters, then click **▦ Save as collection** in the list
header to turn that exact view into an **auto-updating** group. New sessions that
match flow in on their own. See [Collections](collections.md).

## Semantic engine

Semantic search needs vectors. Mark ships with local ONNX transformer support
built in by default:

1. [`fastembed`](https://github.com/Anush008/fastembed-rs) — local ONNX
   transformer (`BAAI/bge-small-en-v1.5`, cached under `~/.mark/models`).
2. A **built-in parallel hashing vectorizer** (`builtin-hash`) that works
   completely offline if the binary is built with `--no-default-features`, if
   `MARK_EMBED_MODEL=builtin-hash` is set, or if model download is unavailable.

The **Sources & index health** view shows the active/building backend and eligible
chunk coverage, including built-in fallback or pending indexing. See
[Sources](sources.md#inspecting-sources-in-the-app).

### Tuning embeddings

| Variable                            | Default                  | Purpose                                                                      |
|-------------------------------------|--------------------------|------------------------------------------------------------------------------|
| `MARK_EMBED_MODEL`                  | `BAAI/bge-small-en-v1.5` | fastembed model id (`builtin-hash` forces offline fallback)                  |
| `MARK_EMBED_THREADS`                | a quarter, max 4         | ONNX Runtime global thread cap (`0` = all cores, fastest)                    |
| `MARK_EMBED_BATCH_SIZE`             | `32`                     | Chunks per sequential ONNX batch                                             |
| `MARK_MAX_EMBED_CHUNKS_PER_SESSION` | `200`                    | Cap on embedded chunks per session (`0` = uncapped)                          |

> **Keyword search always indexes every chunk** — nothing is lost from FTS. Only
> *embeddings* are capped per session, because semantic search loads vectors into
> memory and one giant agent transcript could otherwise dominate the set. Capped
> sessions are sampled evenly across their complete chunk sequence. Caps of two
> or more can preserve both speakers and evidence from the beginning to the end;
> a cap of one necessarily retains only the first chunk.

Automatic topics prioritize session titles and user intent, keep assistant text
bounded, and discard URL, path, host, filename, and injected-context noise. A
full reindex regenerates existing automatic topics and summaries; manual topics
are preserved.

See the full [configuration reference](configuration.md) for everything else.
