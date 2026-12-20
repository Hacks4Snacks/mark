# Usage & cost analytics

The **Usage** view turns your archive into a spend-and-effort dashboard: how much
your AI coding sessions cost, how long they ran, how many tokens they burned, and
where that effort went — all computed locally from data already on disk.

Open it from the **Usage** button in the top bar (or the `#/usage` deep link).

## What you get

The dashboard rolls up totals and breaks them down several ways:

- **Totals** — sessions, estimated USD cost, premium requests, input/output
  tokens, total duration, and AIU (AI units).
- **By day** — a timeline of sessions, cost, and premium requests.
- **By model** — totals grouped by the session's display model (top 12).
- **By repository** — where the spend landed (top 12).
- **By source** — VS Code vs Copilot CLI vs agents vs your notes.

Hidden sessions are excluded from every total, so the numbers reflect what you
actually care about. See [Managing your archive](managing-your-archive.md#hide-a-session).

## Where the numbers come from

### Real metrics (Copilot CLI)

Mark reads model names, duration, token counts, premium requests and AIU from
`events.jsonl` when available. For sessions that switch models, Mark prices
each model's reported input, output, cache reads and cache writes separately,
then sums the costs and rounds once. A later shutdown event can update the
estimate even if no new messages arrived.

For example, 100,000 uncached input tokens on GPT-6 Luna cost $0.01 and the
same number on GPT-6.3 Astra cost $0.80 at the reviewed rates. The total is
**$0.81** whichever model was selected last. The dashboard still groups that
session under one display model; it does not split it into separate usage rows.

### Estimated metrics (VS Code & others)

Sources that don't log token usage (such as VS Code chat) fall back to a
**text-based estimate**: tokens are approximated from message length (~4 chars
per token) and duration from the first/last turn timestamps. These sessions are
**flagged as estimated** so you can tell them apart from measured ones.

## How cost is computed

Mark prices token counts against a built-in **public list-price table** (USD per
1M tokens). The longest matching model name or alias wins, ignoring case and
treating `.`, `_` and `-` alike. For example, `gpt-5.6` maps to GPT-5.6 Sol,
while `gpt-5.6-luna` keeps its own rate. The table was
last verified on **December 20, 2026** against the official
[OpenAI](https://developers.openai.com/api/docs/pricing),
[Anthropic](https://platform.claude.com/docs/en/about-claude/pricing),
[Google](https://aistudio.google.com/docs/pricing), and
[xAI](https://docs.grok.com/developers/models) pricing pages, plus
[Cursor / Grok Build](https://docs.grok.com/build/agents-window/models-and-pricing) for explicit Composer 2.5 variants.
The registry has **134 canonical entries**, including historical models and
fallbacks; it is not a claim that every model is available to your account.
The calculation is careful
not to over-count long agent sessions:

- **Fresh input**, **cache reads**, and **cache writes** are each priced
  separately. Cache reads are generally far cheaper than fresh input; cache
  writes use the model's published rate where one exists.
- Token-reporting conventions differ by source — the Copilot CLI reports input
  tokens *inclusive* of cache, while Cline-family agents report them *exclusive*.
  Mark normalises both so neither is overcharged.
- Explicit **Composer 2.5** and **Composer 2.5 Fast** IDs use Cursor's published
  rates. Unspecified legacy `composer`, `gpt-oss`, and `llama` IDs retain the
  existing **zero** fallback. That is an estimation convention, not a claim that
  hosted usage or local compute is free.

> All costs are **estimates**. They depend on public list prices and won't
> reflect your specific plan, discounts, or included quota.

The built-in values are standard text API rates. For models with request-level
long-context pricing, Mark uses the base rate because imported session totals do
not preserve each request's prompt size. Batch, flex, fast/priority/ultrafast processing,
regional/data residency, cache-storage, and tool-call charges are excluded unless
an explicitly priced model variant identifies that tariff (Composer 2.5 Fast).
Cursor-specific third-party charges and
subscription usage pools are not modeled; third-party names use direct-provider
standard estimates. Copilot premium requests and AIU remain source-reported
counters, not conversions from this price table.

### December 2026 pricing highlights

All figures are **USD per million tokens** at the standard, shortest-context
text rate. For the full catalog and historical variants, see
[the registry](../model_pricing.json).

| Model | Input | Output | Cached input |
| --- | ---: | ---: | ---: |
| GPT-6.3 Astra / GPT-6.2 Astra | $8.00 | $40.00 | $0.40 |
| GPT-6.2 Sol / GPT-6.1 Sol | $2.00 | $10.00 | $0.10 |
| GPT-6.1 Terra | $1.00 | $5.00 | $0.05 |
| GPT-6 Astra | $10.00 | $50.00 | $1.00 |
| GPT-6 Sol | $2.00 | $10.00 | $0.20 |
| GPT-6 Luna | $0.10 | $0.50 | $0.01 |
| GPT-5.6 Sol | $5.00 | $30.00 | $0.50 |
| GPT-5.6 Terra | $2.00 | $12.00 | $0.20 |
| GPT-5.6 Luna | $0.20 | $1.20 | $0.02 |
| Claude Fable 5.2 / Mythos 5.2 | $8.00 | $40.00 | $0.20 |
| Claude Fable 5.1 / Mythos 5.1 | $10.00 | $50.00 | $0.25 |
| Claude Opus 5.5 | $4.00 | $20.00 | $0.20 |
| Claude Opus 5 | $5.00 | $25.00 | $0.50 |
| Claude Sonnet 5.5 | $2.00 | $10.00 | $0.10 |
| Claude Sonnet 5 | $2.00 | $10.00 | $0.20 |
| Claude Haiku 5.5 (up to 100k prompt tokens) | $0.10 | $0.50 | $0.01 |
| Gemini Carbon / Gemini 4 Argon | $4.00 | $20.00 | $0.20 |
| Gemini Neon | $3.00 | $15.00 | $0.15 |
| Gemini Hydrogen / Gemini Helium | $1.50 | $7.50 | $0.075 |
| Gemini 3.6 / 3.7 / 3.8 Flash | $0.75 | $3.75 | $0.075 |
| Gemini 3.5 Flash-Lite | $0.30 | $2.50 | $0.03 |
| Grok 4.6 / 4.7 | $2.00 | $6.00 | $0.50 |
| Grok 4.5 | $2.00 | $6.00 | $0.30 |
| Composer 2.5 | $0.50 | $2.50 | $0.20 |
| Composer 2.5 Fast | $3.00 | $15.00 | $0.50 |

- **Sonnet 5.5:** cache reads dropped from $0.20 to $0.10 on October 7;
  input, output, and cache-write prices did not change. Sonnet 5 retains its
  separate $0.20 cache-read rate.
- **Haiku 5.5:** the table's rates apply to prompts up to 100,000 tokens.
  Larger prompts cost $0.50 input, $2.50 output, and $0.05 cached input.
  Mark cannot choose that tier from aggregated session token counts.
- **Gemini 4:** Carbon and Argon introductory prices ended November 30. Since
  December 15, existing projects using Argon route to Carbon at Carbon rates.
  Google announced a [cache-write change](https://aistudio.google.com/docs/caching#gemini-4-caching-pricing-changes)
  for **January 12, 2027**: writes will cost 1.25 times the input rate instead
  of the ordinary input rate. This applies to Helium as well.
- **GPT-5.6 Sol:** the Standard rates above replace the earlier promotion.
  A 30-minute cache write costs $6.25 per million tokens.
- **OpenAI variants:** Law, Healthcare and GPT-6 Rosalind promotional prices
  are available at least through **December 31, 2026**. Some variants have
  different cache-write prices from the corresponding base model.
- **Gemini 3.6–3.8 Flash:** current prices run through **December 31, 2026**.
  Announced January 1, 2027 rates are $1.50 input, $7.50 output, and $0.15 cached
  input. A December 31 review gate records the required update.
- **Redirects:** Mark keeps historical rates for older IDs such as Gemini 2.5
  Pro and Gemini 3.5 Flash. If a source logs the requested ID rather than the
  replacement model, the estimate can differ from the provider's bill.
- **Mythos**, **Daybreak**, and **Rosalind** entries can require approval.
  Catalog inclusion does not grant model access.

Review dates are maintenance/CI gates, not automatic runtime tariff changes.

Maintainers should follow [Maintaining model pricing](model-pricing-maintenance.md)
for the checked-in registry, scheduled audit, source authority, and review-date
workflow.

## Customising prices

The built-in table covers common Claude, GPT, Gemini, and Grok tiers. A valid
`MARK_PRICING_FILE` replaces the whole table, including built-in aliases. Add
keys for any aliases you want to price separately:

```json
{
  "claude-sonnet-5": [2.0, 10.0, 0.20, 2.50, 4.0],
  "gpt-6-astra":    [10.0, 50.0, 1.0, 12.50],
  "my-local-model": [0.0, 0.0, 0.0],
  "_default":      [3.0, 15.0, 0.30]
}
```

Each value is `[input, output, cached_input]` or
`[input, output, cached_input, cache_write_5m, cache_write_1h]` in **USD per 1
million tokens**. The fourth and fifth values are optional; omitting them uses
1.25 and 2 times input, respectively. Keys are matched by normalised substring
against the model name, with the longest match winning, so `gpt-5.5` takes
precedence over `gpt-5`. `_default` is the fallback for anything unmatched.

The fourth value is the generic cache-creation rate under a historical
`cache_write_5m` field name. For GPT-5.6 and GPT-6 it stores the **30-minute**
cache-write tariff where published, not the optional 12-hour price.
Anthropic retains distinct five-minute and one-hour write rates. When a provider
publishes no separate cache-write tariff, built-in entries use ordinary input
pricing for reported creation tokens, not an extra surcharge. A missing cache
discount is not treated as free input.

```bash
export MARK_PRICING_FILE=~/.mark/pricing.json
mark
```

The file is re-read when it changes. If it's missing or malformed, Mark logs a
warning and falls back to the built-in table — a typo never silently produces
wrong-but-plausible costs.

Costs are stored with each indexed session. After changing a custom pricing file
or installing a release with new built-in prices, request one full rebuild to
reprice unchanged **watched-source** sessions from their original metrics:

```bash
curl -X POST 'http://127.0.0.1:8765/api/reindex?rebuild=true'
```

Regular re-scans skip unchanged sessions, except for a [one-time watched-source
refresh](sources.md#how-syncing-works) on this archive upgrade. One-shot ChatGPT,
Grok and similar imports are not retained as source files by Mark, so unchanged
imported sessions cannot currently be repriced. A refresh or rebuild uses the
**current catalog**, not historical effective dates. Provider aliases that now
redirect to a different model may give a different estimate for older usage.

## Per-session cost

Every conversation's detail view shows its own metrics — model, duration, token
counts, and estimated cost — alongside its session id and resume command. Group
spend across a whole effort with [Collections](collections.md#collection-overview).
