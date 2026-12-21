# Mark product review and backlog

**Review date:** 2026-12-20 | **Baseline:** `d1ba16b`

**Goal:** Help a developer recover a verified fix, understand why it worked,
and continue in another agent without rereading an entire conversation.
Keep the core workflow local, read-only against original sources, and usable
without an LLM.

Use the IDs below in issues and pull requests. Add an owner and issue link to
an item when work starts. Check it off when its acceptance criteria are met
and link the PR or validation evidence. The findings describe the baseline;
the proposed features and targets are not shipped capabilities.

## Suggested delivery order

| Phase | Outcome | Work |
| --- | --- | --- |
| 1. Trust | Results, filters and estimates are reliable. | [Reproduced issues](#reproduced-issues) and regression tests |
| 2. Recall | Find a verified answer or a successful command by error, file or project. | [Developer search and knowledge](#developer-search-and-knowledge) |
| 3. Continuity | Carry selected evidence into the next tool. | [Context packs and integrations](#context-packs-and-integrations) |
| 4. Intelligence | Understand decisions, activity and cost across sessions. | [Project and usage insights](#project-and-usage-insights) |
| 5. Ecosystem | Bring more history in and preserve user-owned knowledge. | [Sources and portability](#sources-and-portability) |

## Reproduced issues

The review used two isolated archives: six synthetic ChatGPT conversations and
two Copilot CLI event logs. All 12 Rust tests passed. Browser, HTTP and MCP
checks exposed the gaps below. Search tests used `builtin-hash`, with Ask
reranking disabled. Transformer relevance and Ollama generation were not
benchmarked. Reproduce with synthetic data, not a personal archive.

**Trust validation, 2026-12-20:** All 18 issues passed on synthetic data: four
critical, eight high and six medium. FIX-14 through FIX-18 address the follow-up
usage investigation. `make qa` passed with and without default features
(13 unit and 15 integration tests per build). All five tests in
`node --test tests/search-list.test.mjs` and the pricing registry check passed.
Browser, HTTP and stdio MCP checks used isolated archives. The BGE checks below
are fixture results, not a general relevance benchmark. The
[upgrade test](../tests/integration.rs#L1552) covers the one-time refresh,
including hidden status, manual tags and pins.

### Critical

- [x] **FIX-01: Allow search to return no relevant matches.** The invented term
  `zymovoltquadrant` returned all six conversations in hybrid search, with a top
  score of `1.0`. Ask's Find mode cited both unrelated CLI sessions. Preserve
  absolute retrieval signals, calibrate rejection by backend, and label relative
  rank separately from confidence. The absent-term fixture must return no
  matches or citations; keep related suggestions separate.
  **Verified:** Zero results and Find citations with `builtin-hash` and local
  BGE. The login paraphrase still found the OAuth session. MCP reported no
  conversations for the absent term and labeled relative rank on a match.
  [Search and Find tests](../tests/integration.rs#L759) / [BGE scores](../src/search.rs#L1814) / [Relevance filter](../src/search.rs#L300)
- [x] **FIX-02: Keep unrelated sessions out of smart collections.** Only one
  session contained `clockskewguard`, but its hybrid collection included six.
  Require relevance before applying the cap. Preview actual membership and
  verify that counts, costs and scoped Ask use the same set after pins and
  exclusions. Align the [previously documented cap](collections.md) of 500 with the
  [configured default](../src/config.rs#L21) of 2,000.
  **Verified:** One match before overrides. After a pin and exclusion the
  preview, saved member, $1.25 total and scoped Ask agreed. Empty and capped
  previews also passed. [Membership test](../tests/integration.rs#L1417) / [Shared resolver](../src/collections.rs#L275)
- [x] **FIX-14: Replay VS Code incremental edits.** Appending replacement
  snapshots duplicated text and attached updates to the wrong request.
  **Verified:** The final response replaces partial versions, unrelated arrays
  stay out of the answer, and truncated requests do not contribute tokens.
  [Replay regression](../tests/integration.rs#L161) / [Removals and cache counts](../tests/integration.rs#L195)
- [x] **FIX-15: Read VS Code models and token counters.** The adapter always
  estimated both counts and discarded model IDs.
  **Verified:** Resolved IDs override requested IDs. Final counters replace
  prior values, zero is preserved and only missing counters are estimated.
  [JSON and JSONL fixtures](../tests/integration.rs#L233)

### High

- [x] **FIX-03: Price Copilot CLI usage per model.** With 100,000 uncached input
  tokens each on `gpt-6-luna` and `gpt-6.3-astra`, Mark reported $1.60 instead
  of $0.81. Price each model's usage before summing. Changing the final model
  must not change the total. Test cache reads and writes as well.
  **Verified:** $0.81 uncached and $0.7263 with cache and output tokens,
  independent of the final model. [Per-model test](../src/sources/copilot_cli.rs#L1279) / [Late shutdown test](../tests/integration.rs#L1095)
- [x] **FIX-04: Honor pricing aliases at runtime.** `gpt-5.6` cost $0.125 for
  100,000 uncached input tokens instead of $0.50 at the reviewed rates. Resolve
  normalized aliases before broader family fallbacks. Test alias/canonical
  parity, more specific variants, unknown IDs and custom pricing overrides.
  **Verified:** `gpt-5.6` now costs $0.50 on this fixture; Luna keeps its
  specific rate. [Aliases, fallbacks and custom tables](../src/model_pricing.rs#L213)
- [x] **FIX-05: Prevent stale results while typing.** Delay a search for
  `clockskewguard`, then search for `Stylesheet`. The older response replaced
  the results under the newer heading. Only the latest request may update
  results, counts or errors, including after a filter change.
  **Verified:** The browser retained the Stylesheet heading, single result
  and count. [Delayed responses and errors](../tests/search-list.test.mjs) / [List search](../web/js/views/list.js#L20)
- [x] **FIX-06: Distinguish suggested and executed commands.** Commands only
  returned a proposed shell block but missed a successful tool invocation.
  Preserve both with source-turn links. Distinguish suggested, succeeded,
  failed and unknown outcomes where supported. Never infer success from a
  fenced block or run a command during indexing.
  **Verified:** The Library displayed all four outcomes and opened the
  successful command's original turn. Missing and conflicting results stayed
  unknown. [Provenance tests](../tests/integration.rs#L913) / [Command outcomes](library.md#command-outcomes)
- [x] **FIX-07: Preserve repository identity.** `north/core` and `south/core`
  became one `core` facet, and equal titles collapsed into one card. Retain
  qualified identities, fall back to a local path when needed, and verify
  separate filters, grouping, collections and cost totals for both projects.
  **Verified:** Two facets and cards, distinct collection totals ($0.50 and
  $0.80), and no merged matches for an ambiguous short name.
  [Repository test](../tests/integration.rs#L1183) / [Result grouping](../web/js/views/list.js#L96)
- [x] **FIX-16: Preserve multi-model pricing.** Session totals previously
  appeared under one display model even when usage could be split.
  **Verified:** A $0.81 session contributes $0.01 and $0.80 to its two models
  in both Usage and session detail. Rebuilding does not duplicate records.
  [Model split](../tests/integration.rs#L1137) / [Usage aggregation](../src/repositories/usage.rs#L52)
- [x] **FIX-17: Recover Cursor and Cline-family attribution.** Read explicit
  reply and request metadata without treating profile names as model IDs.
  **Verified:** Metadata-only edits refresh costs, refunds are excluded,
  reported totals win and ambiguous amounts stay unattributed.
  [Cline-family test](../tests/integration.rs#L496) / [Cursor test](../tests/integration.rs#L558)
- [x] **FIX-18: Explain usage coverage.** Unknown models previously combined
  conversations, memory records and uploads.
  **Verified:** The dashboard separates measured and estimated tokens, reported
  and calculated costs, requested-only and unattributed usage, and non-LLM
  records. The source table and trends worked at 320, 390, 716 and 1440px.
  [API regression](../tests/integration.rs#L432) / [UI regression](../tests/search-list.test.mjs#L127)

### Medium

- [x] **FIX-08: Make collection fields clearable.** A successful PATCH with
  `rule: null` and `description: null` retained both. Distinguish omitted fields
  from explicit nulls. Reloading after Clear must show a manual collection with
  its pins intact; renaming alone must preserve the rule.
  **Verified:** Rename preserved the rule. After Clear, Save and a browser
  reload, only the pinned OAuth session remained and the description was empty.
  [PATCH test](../tests/integration.rs#L1529) / [Nullable fields](../src/api/collections.rs#L34)
- [x] **FIX-09: Restore Show hidden only.** The browser sent `hidden=1` (HTTP
  400), while `hidden=true` worked. Cover hide, list and unhide through the UI,
  not just the [API test](../tests/integration.rs#L1018).
  **Verified:** Hide removed the card on Back. Hidden-only returned HTTP 200
  with one session; Unhide restored all six. Unhide also worked on an expanded
  duplicate. [Hidden-only regression](../tests/search-list.test.mjs#L69)
- [x] **FIX-10: Respect the Ask setting in empty states.** With Ask disabled,
  the first-run button was visible but did nothing. Check both the first-run
  and no-results screens with Ask on and off.
  **Verified:** Both actions stayed hidden when disabled and opened Ask when
  enabled, including after a delayed status response.
  [Empty-state regression](../tests/search-list.test.mjs#L85)
- [x] **FIX-11: Put results first in narrow windows.** With six sessions, the
  first result started at 136px on a 1440px-wide screen, 705px at 880px,
  756px at 716px and 1,129px at 390px. Search modes disappeared below 921px.
  Collapse filters, retain mode selection, and show the first result without
  scrolling at 390x820 and 716x851.
  **Verified:** With six sessions, the first card started at 260px (390x820),
  223px (716x851) and 135px (1440x900). All three modes worked, the whole
  first card fit and there was no horizontal overflow. Topic filtering and
  Escape to collapse passed. [Responsive layout](../web/styles.css#L907)
- [x] **FIX-12: Report event-only Copilot sources accurately.** Sources reported
  `missing` despite indexing two event logs without a session-store database.
  Show database and event-directory health separately and report usable inputs.
  **Verified:** Sources showed Scanned, two sessions, database missing and
  event directory present. Also checked database only, both, neither and an
  empty log. [Configured inputs](../tests/integration.rs#L1146) / [Event-only scan](../tests/integration.rs#L1219)
- [x] **FIX-13: Make the sort label match the results.** A nonempty keyword
  query for `deploy` put an older hit ahead of a newer one under Most recent.
  Offer explicit Relevance and Most recent modes. Apply the selected ordering
  before limiting results and test stable ordering across pages.
  **Verified:** Relevance placed Deploy history first and Most recent placed
  Release notes first. With 65 hits, all five sorts kept the first 50 in
  place after Load more, with no duplicates.
  [Page ordering](../tests/integration.rs#L1302) / [Selector regression](../tests/search-list.test.mjs#L100)

## Feature proposals

P0 is the core product, P1 extends daily workflows, and P2 follows evidence of
demand. Effort is relative, not a delivery estimate. Privacy controls apply
before any new agent integration ships.

### Developer search and knowledge

- [ ] **FEAT-01: Developer search (P0, medium).** Support literal identifiers,
  paths and errors plus `repo:`, `file:`, `model:`, `tool:`, `outcome:`,
  `after:`, `cost:`, `has:`, `is:verified` and `language:` filters. Show why
  each result matched, multiple passages, and shareable filter URLs. A file
  recorded only in `session_files`, such as the fixture's `src/skew_policy.rs`,
  must lead back to the session. [Search scope](../src/api/search.rs#L12) / [File records](../src/db/schema.rs#L100)
- [ ] **FEAT-02: Surface verified solutions (P0, medium).** A verified answer
  titled `Chronorescue` was found in the Library but not by global keyword
  search, the palette or MCP. Show verified matches with prerequisites, source
  health, last verification, test evidence and alternatives. Let users record
  whether a fix worked or was superseded. Respect the [independent-copy policy](library.md#ownership-and-privacy)
  and require explicit permission for agent access.
  [Solution metadata](../src/repositories/snippets.rs#L371) / [Palette search](../web/js/palette.js#L149)
- [ ] **FEAT-03: Reusable prompts (P2, low).** Save a successful prompt as a
  parameterized template, preview substitutions and link it to example inputs,
  original turns and verified outcomes.

### Context packs and integrations

- [ ] **FEAT-04: Portable context packs (P0, medium).** Generate a handoff with
  the objective, progress, decisions, failed attempts, files, validation,
  remaining questions and next steps. Let users select a token budget, inspect
  and redact the evidence, then copy or export Markdown with turn links.
  Require a deterministic offline path; local LLM synthesis is optional.
  [Context building](../src/ask.rs#L687) / [Passage search](../src/search.rs#L1053) / [Markdown export](../src/exporting.rs#L8)
- [ ] **FEAT-05: Selective MCP recall (P0, medium).** Start with
  `search_passages`, `search_solutions` and `get_context_pack`. Return structured,
  bounded evidence with session IDs, turns, dates, provenance and match reasons.
  Add `get_file_history`, `get_repo_context`, `get_decisions`,
  `get_failed_attempts` and `get_usage_summary` as their data becomes available.
  Retain the [three existing tools](../src/mcp.rs#L168) and test access scopes.
- [ ] **FEAT-06: Editor and terminal workflows (P1, medium).** From VS Code or
  the CLI, search selected text or an error, recall the active file's history,
  insert a verified solution, prepare a handoff or resume a supported session.
  A developer should not need to open the web UI for common recall tasks.

Example CLI interactions to design for (not implemented):

```bash
mark resume --here
mark context --repo billing-service --since 7d --tokens 4000
mark handoff --session <id> --format markdown
```

### Project and usage insights

- [ ] **FEAT-07: Repository workspace (P1, high).** After FIX-07, group recent
  work, open tasks, decisions, frequently changed files, solutions, cost and
  activity by project. Preserve branch and worktree context where available.
  Allow manual association of notes and imported conversations.
- [ ] **FEAT-08: Cost intelligence (P1, medium).** Build on the per-model
  breakdown in FIX-16 through FIX-18 by retaining cache counts, pricing
  revisions and historical estimates. Offer cache savings,
  budgets, expensive sessions, repeated failures, model comparisons and
  optional repricing without overwriting the original estimate.
  [Usage aggregation](../src/repositories/usage.rs#L52) / [Usage dashboard](../web/js/views/usage.js#L148)
- [ ] **FEAT-09: Developer journal (P1, medium).** Produce daily and weekly
  Markdown summaries of completed work, decisions, affected repositories and
  unresolved issues for standups and PRs. Link every claim to its evidence.
- [ ] **FEAT-10: Engineering timelines (P2, high).** Connect sessions across
  agents by project, file, commit and issue. Trace an investigation from the
  first failure to the validated fix, distinguishing inferred links from
  recorded facts.

### Sources and portability

- [ ] **FEAT-11: Additional sources (P1, medium).** Prioritize Codex CLI,
  Gemini CLI, OpenCode and Claude conversation exports. For each adapter, test
  discovery or import, incremental updates, deduplication, source attribution
  and missing metrics against a synthetic fixture.
  [Adapter interfaces](../src/sources/mod.rs#L63)
- [ ] **FEAT-12: Privacy and portability (cross-cutting).** Add repository
  exclusions, retention controls, export redaction previews and explicit MCP
  sharing scopes. Test backup and restore into an empty profile, including
  user-owned solutions, annotations, collections and attachments.

## Success criteria

Measure on a repeatable fixture set and opt-in usability sessions. Record the
backend, archive size and results alongside the evidence for each target.

- [ ] **KPI-01:** Recover a previously verified solution in under 10 seconds.
- [ ] **KPI-02:** Resume work in another agent in under 30 seconds.
- [ ] **KPI-03:** Return the expected result in the top three for at least 90% of curated developer queries.
- [ ] **KPI-04:** Return zero false positives on the deterministic absent-term exact-search suite.
- [ ] **KPI-05:** Match independently calculated costs on all supported multi-model and alias fixtures.
