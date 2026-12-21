# Maintaining model pricing

Mark ships a versioned model catalog in [the pricing registry](../model_pricing.json). Runtime cost
calculation is fully local and deterministic; Mark never downloads model or
pricing data while starting, indexing, or serving requests.

## Authority order

Use sources in this order when changing the registry:

1. The provider's official pricing and model documentation.
2. Provider API model catalogs, when they are available without account-specific
   assumptions.
3. LiteLLM's model map as a discovery and cross-check source only.

Never copy a LiteLLM difference into the registry without confirming it against
the linked official provider page. Hosting channel, region, service tier, and
data-residency prices can differ from direct standard API rates.

## Registry fields

Top-level metadata controls maintenance policy:

- `revision` identifies one reviewed registry snapshot.
- `verified_at` is the last complete manual review date.
- `warn_after_days` and `fail_after_days` drive the CI freshness gate.
- `providers` records official source and audit URLs, pricing-section boundaries,
   required sentinels, normalized pricing snapshots, LiteLLM provider names, and
   model-family discovery prefixes.

Official source snapshots cover only provider-specific pricing content. The
audit fails closed when an expected section boundary, model identifier, or price
marker disappears, so a client-rendered shell cannot be accepted as a clean
source.

Each model records a canonical matching key, provider, lifecycle `status`,
prices, and optional aliases. Keep deprecated and retired entries so historical
sessions retain the price for the model they actually used.

Use `effective_from`, `effective_until`, and `review_after` for temporary or
scheduled prices. A due `review_after` date fails CI even when the overall
registry is otherwise fresh.

These dates are maintenance metadata, not automatic rate selection by session
timestamp. Keep a `notes` field for approval requirements, redirects, historical
tariffs, and announced replacement prices. Do not infer retirement from model age
or the word "legacy"; check the provider's direct-API lifecycle notices.

`audit: false` excludes fallback or intentionally unsupported entries from
tracked LiteLLM comparisons. `litellm_ignore_fields` records a reviewed,
field-specific disagreement where the official provider remains authoritative.

For xAI, the current `embedded` audit reads the raw
`globalThis.__XAI_PUBLIC_MODELS__` JSON assignment without executing JavaScript
or decoding HTML entities inside the script. It hashes language-model prices,
context thresholds, and aliases, ignores non-pricing metadata and media-only
clusters, and deduplicates identical regional records. The older RSC format is
still supported for existing snapshots. Malformed or incomplete data fails closed.
Cursor's pricing page now redirects to Grok Build. The audit reads the Markdown
**Included models** section up to **Third-party models**. It supplies Composer
prices only; Grok estimates still use direct API rates. Google's audit uses the
Google AI Studio pricing Markdown, with model-specific section markers.

## Latest completed review: 2026-12-20

Revision **2026-12-20.1** contains **134 canonical entries**. All 110 prior
keys remain. Two existing tariffs changed (USD per million tokens, Standard
short context):

| Model | Input | Output | Cached input | Cache write |
| --- | ---: | ---: | ---: | ---: |
| GPT-5.6 Sol | $5.00 | $30.00 | $0.50 | $6.25 (30m) |
| Gemini 4 Argon | $4.00 | $20.00 | $0.20 | $4.00 (input rate) |

OpenAI's current [Sol model page](https://developers.openai.com/api/docs/models/gpt-5.6-sol.md)
confirms the replacement prices but does not give an exact end date for the
promotion. Google's December 1 announcement confirms the end of introductory
pricing for both Carbon and Argon. The original Argon model shut down on
December 15; eligible requests now route to Carbon at the same rates.

The 24 additions cover Claude Fable and Mythos 5.2, Gemini Carbon, Neon,
Hydrogen and Helium, and 18 OpenAI text model IDs including GPT-6.3 Astra,
GPT-6.2 Astra and Sol, GPT-6.1 Terra, and specialized variants. For OpenAI,
`cache_write_5m` records the 30-minute rate where published. For example,
GPT-6 Astra has a $12.50 write rate; its Law and Healthcare configurations
have no separate write tariff and use the $10.00 input rate.

Historical rates remain for Sonnet 4.5, Grok Build 0.1, the six GPT-5 and o3
IDs retired December 11, and the original Gemini 2.5 Pro and Flash models.
Google redirects some old IDs, including Gemini 3.5 and 3.7 Flash. See the
registry notes for the replacement models. A recorded ID alone cannot
distinguish a historical request from a later redirect.

All five pricing snapshots were refreshed. Grok 4.20 aliases now agree with
the direct pricing table in LiteLLM; the previous field exclusions are no
longer needed. Missing Composer entries and omitted cache fields in LiteLLM
remain informational. See [Usage and cost](usage-and-cost.md) for examples
and limits of the estimates.

Evidence for the manual review:

| Provider | Pricing authority | Model identity / lifecycle evidence |
| --- | --- | --- |
| OpenAI | [Standard pricing](https://developers.openai.com/api/docs/pricing.md) | [Releases](https://developers.openai.com/api/docs/changelog.md), [deprecations](https://developers.openai.com/api/docs/deprecations.md) |
| Anthropic | [Model pricing](https://platform.claude.com/docs/en/about-claude/pricing.md) | [Releases](https://platform.claude.com/docs/en/release-notes/overview.md), [model IDs](https://platform.claude.com/docs/en/models/overview.md), [deprecations](https://platform.claude.com/docs/en/about-claude/model-deprecations.md) |
| Google | [Gemini API pricing](https://aistudio.google.com/docs/pricing) | [Releases](https://aistudio.google.com/docs/changelog), [redirects](https://aistudio.google.com/docs/deprecations), [cache writes](https://aistudio.google.com/docs/caching#gemini-4-caching-pricing-changes) |
| xAI | [Models and pricing](https://docs.grok.com/developers/models) | [Release notes](https://docs.grok.com/developers/release-notes.md), [Grok 4.5 aliases](https://docs.grok.com/developers/models/grok-4.5) |
| Cursor | [Grok Build pricing](https://docs.grok.com/build/agents-window/models-and-pricing) | Composer 2.5 and Composer 2.5 Fast |

Upcoming mandatory reviews:

| Date | Review |
| --- | --- |
| 2026-12-31 | Gemini 3.6 and 3.8 Flash prices (including the 3.7 redirect) change January 1. OpenAI promises Law, Healthcare and GPT-6 Rosalind promotional rates **at least through** December 31, with no fixed expiration. |
| 2027-01-12 | Gemini 4 implicit cache writes change to 1.25 times the input rate. |
| 2027-01-14 | GPT-4o, GPT-4.1 and their mini variants. |
| 2027-01-22 | Claude Opus 4.5. |
| 2027-02-01 | GPT-5.5 Cyber Preview. |
| 2027-04-01 | GPT-5.1, GPT-5.3 Codex and GPT-5.4 Nano. |
| 2027-05-07 | Earliest listed Gemini 3.1 Flash-Lite shutdown. |

## Local commands

Validate structure, freshness, and mandatory review dates without network
access:

```bash
python scripts/update_model_pricing.py --check
```

Run the live audit and write the same report used by automation:

```bash
python scripts/update_model_pricing.py \
  --audit \
  --report /tmp/model-pricing-audit.md
```

Exit codes are:

- `0`: valid registry, with no actionable source or tracked-price drift.
- `1`: invalid/expired registry or an unavailable upstream source.
- `2`: an official source changed or a tracked LiteLLM price conflicts.

Missing models, omitted LiteLLM price fields, and newly discovered models are
informational. They appear in the report for review, but do not open a pull
request by themselves. An omitted field is reported as unverifiable rather than
treated as agreement.

## Reviewing an update

The weekly `Model Pricing Audit` workflow first runs with read-only repository
permissions. Every run appends its report to the job summary and uploads the
report as an artifact, including clean and failed audits.

A separate write-enabled job runs only for clean or actionable results. It uses
the GitHub CLI to maintain a draft pull request on the
`automation/model-pricing-audit` branch when actionable drift appears. It forces
an existing review pull request back to draft, and closes the pull request and
deletes the branch when the baseline is clean again. Audit failures and unknown
exit codes fail the workflow without receiving write permissions.

For each report:

1. Open the linked official provider page and identify the real model or price
   change.
2. Update canonical models, aliases, lifecycle status, prices, and effective or
   review dates in `model_pricing.json`.
3. Increment `revision` and set `verified_at` to the completed review date.
4. After manually verifying every official page, accept their normalized
   snapshots:

   ```bash
   python scripts/update_model_pricing.py \
     --accept-source-snapshots \
     --verified-at YYYY-MM-DD
   ```

5. Run `--check`, the live `--audit`, focused cost tests, and the full suite.
6. Remove `.pricing-audit/model-pricing-audit.md` from the draft branch before
   merging the actual registry update.

Do not refresh source snapshots merely to clear the workflow. A changed snapshot
is the signal that the official source needs human review.

## Availability semantics

The registry is a known-model catalog, not an account-specific availability
claim. Model availability can vary by account, region, hosting channel, and
product. Unknown model IDs continue to use the configured fallback or a custom
`MARK_PRICING_FILE`; they are not blocked by the catalog.

## Repricing stored sessions

Updated registry prices apply to newly calculated metrics. A full rebuild
reprices unchanged watched-source sessions from their original usage records:

```bash
curl -X POST 'http://127.0.0.1:8765/api/reindex?rebuild=true'
```

Unchanged one-shot imports cannot currently be repriced because Mark does not
retain their original export bytes and complete cache-token breakdowns.
