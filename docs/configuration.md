# SessionMunch Configuration Reference

SessionMunch is configured via a TOML file (defaulting to `<data_dir>/config.toml`) or via environment variables prefixed with `SESSIONMUNCH_`.

All settings have sensible, privacy-conscious defaults designed for local-only, single-user operation.

---

## Configuration File Hierarchy

1. CLI flags (`--config <path>`, `--data-dir <path>`, `--bind <ip:port>`)
2. Environment variables (`SESSIONMUNCH_*`)
3. Configuration file (`<data_dir>/config.toml`)
4. Built-in defaults

---

## Network & Security

```toml
# HTTP bind address used by `sessionmunch serve`.
# Default: loopback only (127.0.0.1:49374).
bind = "127.0.0.1:49374"

# Host-header allowlist for DNS-rebinding defense.
# When binding to a LAN/remote address, add your hostnames/IPs here.
allowed_hosts = ["localhost", "127.0.0.1", "::1"]

# Tracing log level: error, warn, info, debug, trace.
log_level = "info"

# Strip root combinators (anyOf/oneOf/allOf) from MCP tool input schemas
# to maintain compatibility with strict model endpoints.
strip_root_combinators = false

# Collapse optional fields to single type + nullable for Google Vertex/Gemini compatibility.
gemini_safe_schemas = false
```

Environment variable overrides:
- `SESSIONMUNCH_BIND=0.0.0.0:49374`
- `SESSIONMUNCH_ALLOWED_HOSTS=localhost,127.0.0.1,homelab.local`
- `SESSIONMUNCH_LOG_LEVEL=info`
- `SESSIONMUNCH_STRIP_ROOT_COMBINATORS=true`
- `SESSIONMUNCH_GEMINI_SAFE_SCHEMAS=true`

---
## Embeddings & Vector Search

By default, SessionMunch uses **best-effort local embeddings** with Nomic Embed Text v1.5 in-process. If the local model cannot be fetched or loaded, the server degrades to the non-vector retrieval path rather than refusing to start. FTS5, entities, graph traversal, and passage retrieval remain available.

Set the provider explicitly when you want different behavior:

```toml
# Unset = best-effort local Nomic embeddings (default)
# embedding_provider = "local"   # require local embeddings; load failure is an error
# embedding_provider = "none"    # disable vector inference entirely
# embedding_provider = "openai"
# embedding_provider = "voyage"
# embedding_provider = "google"
# embedding_provider = "openai-compat"

# Model name matching your provider (hosted/self-hosted examples)
# embedding_model = "text-embedding-3-small"

# Embedding dimension (must match the configured model)
# embedding_dim = 1536

# Base URL for openai-compat (e.g. Ollama, vLLM, LM Studio)
# embedding_base_url = "http://127.0.0.1:11434/v1"
```

When vectors are active, Reciprocal Rank Fusion (RRF) combines semantic results with the lexical/entity/graph retrieval streams. Setting `embedding_provider = "none"` gives you a zero-inference retrieval path; it does **not** disable SessionMunch.

For hardware-specific recommendations and copy-paste profiles, consult [`docs/models.md`](models.md).

---

## Summarization & LLM Consolidation

SessionMunch compiles session observations into markdown wiki pages. Without an LLM, it uses deterministic rule-based compaction. Adding an LLM provider enables conversational distillation, gotcha/concept synthesis, and automated wiki maintenance.

```toml
# Options: "none" (default), "anthropic", "anthropic-oauth", "openai", "openai-oauth", "copilot", "google", "openai-compat"
summarizer_provider = "none"
# summarizer_model = "claude-haiku-4-5"
# summarizer_temperature = 0.3
# summarizer_max_output_tokens = 512

[consolidation]
max_input_tokens = 100000
max_output_tokens = 32000
```

### Session cards

Sessions with imported or managed transcript events get a deterministic card
as their `sessions/<id>.md` page; no LLM is involved. With an LLM provider
configured, a bounded maintenance tick also appends a labelled "AI summary"
section to each current card: outcome, decisions, retractions and next step,
every item citing the ledger events (`eN`) it rests on and naming the model.
Items a deterministic validator rejects are listed as not summarized. The card
itself is never changed, and consolidated or annotated pages are left alone.
Prompt sizes follow `[consolidation]`. Answers are cached, so an unchanged
session makes no further calls.

```toml
[session_cards]
# On by default when a provider is configured; has no effect without one.
ai_summary = true
# Cards built at once by the maintenance tick (deterministic; CPU and disk only).
card_lanes = 4
# Sessions sent to the provider at once. Match the provider's parallel slots
# (llama.cpp `--parallel N`); 1 keeps one request in flight. 0 leaves the
# summaries to the extra endpoints below.
summary_lanes = 1

# Optional: more endpoints share the summary backlog, each with its own lanes.
# Same fields as [[llm_fallbacks]]; the key is read from `api_key_env`.
[[session_cards.summary_endpoints]]
provider = "openai-compat"
model = "qwen3.8-flash-free"
base_url = "https://aihubmix.com/v1"
api_key_env = "AIHUBMIX_API_KEY"
lanes = 3
```

Every lane pulls the next due session from one shared queue, so faster
endpoints do more of the work. A lane that answers 429 hands its session to
another lane and rests until the next tick. Hosted endpoints receive the
session's transcript excerpts, so list only providers whose data terms you
accept.

While a backlog remains (a tick filled its batch), the card and summary ticks
run again after one second instead of a minute, so a large import or backfill
drains quickly. AI summaries wait until the card backlog is drained, since each
summary sits on a current card.

Set `SESSIONMUNCH_SESSION_CARDS__AI_SUMMARY=false` (or `ai_summary = false`)
to keep cards deterministic-only while still using a provider elsewhere.

The reverse also works. A provider normally also runs LLM consolidation at
every PreCompact / PostCompaction, which replaces that session's page with a
consolidated page that cards never overwrite. To use the provider only for
card summaries, set `SESSIONMUNCH_CONSOLIDATE_ON_COMPACT=false` (or top-level
`consolidate_on_compact = false`); compaction then writes the rule-based
checkpoint. Manual `memory_consolidate` is unaffected.

---

## Reranking

Reranking happens **after** SessionMunch has already retrieved and fused a bounded candidate set. It can improve the order of those results, but it never owns storage or baseline recall.

### v0.1: optional LLM reranking

```toml
# Off by default. Supported in the v0.1.0 release: "llm".
# reranker = "llm"
```

With `reranker = "llm"`, SessionMunch sends the bounded query plus candidate titles/snippets to the configured LLM provider for one final relevance pass. Any provider error, timeout, malformed response, or concurrency saturation preserves the normal pre-rerank order.

### Local reranking on main

The v0.2.0 source supports `reranker = "jev"`. JEV scores distinct query terms in candidate titles and snippets, giving more weight to title matches. It runs locally on an existing shortlist without a model call. On the public LongMemEval-S test it lowered first-place hits from 53% to 41%, so leave it off unless your own tests show a gain. It is not the hosted JEV model; see the [comparison](benchmarks/jev-rerank-2026-12-31.md). The v0.1.0 binaries support optional LLM reranking and predate JEV. See the [evaluation and limits](benchmarks/retrieval-2026-12-27.md).

### Hosted JEV reranking (sends text off the machine)

```toml
# Off by default. The key goes in the environment: OPENROUTER_API_KEY=...
# reranker = "jev-hosted"
```

`reranker = "jev-hosted"` asks TypeSafe's JEV model, through OpenRouter, how likely each page is to answer the query. On 470 public LongMemEval-S questions, using word search only, it raised first-place hits from 53% to 62% for about $0.0004 per search. See the [comparison](benchmarks/jev-rerank-2026-12-31.md).

- **What is sent:** the query (up to 1,000 bytes), and the title and up to 4,000 bytes of text from each of up to 30 pages found by the search. Titles and page text are redacted again first; the query is not. Page ids, paths and project names are not sent as fields, but can appear in the text.
- **Where it goes:** OpenRouter, with its zero-data-retention and no-data-collection routing both required. OpenRouter refuses the request if no such endpoint is available.
- **When it fails:** a request that takes over five seconds, an error or an incomplete answer keeps the normal order. The server refuses to start if the key is missing.
- **What is not reranked:** `global=true`, `as_of` and passage searches, and session evidence.


---

## Privacy, Sanitization & Retention

```toml
[sanitize]
# Additional regex patterns to redact before storage or export
extra_patterns = []

# Substrings that must never be redacted
allowlist = []

[decay]
# Exponential decay parameters for episodic memory pages
lambda = 0.02
sigma = 0.6
mu = 0.04
salience_default = 1.0
cold_threshold = 0.20
hard_delete_after_days = 180

# Raw observation retention (0 = preserve all observations indefinitely)
observation_retention_days = 0
observation_prune_batch = 5000
```

---

## Scoping & Project Markers (`.sessionmunch.toml`)

In addition to global server configuration, directory trees can declare workspace and project boundaries via `.sessionmunch.toml` marker files placed in project roots:

```toml
workspace = "work"
project = "api-backend"
project_strategy = "repo-root"

[capture]
ignore_paths = ["secret/", "*.key"]
```

See [`docs/marker-file.md`](marker-file.md) for marker inheritance and syntax.
