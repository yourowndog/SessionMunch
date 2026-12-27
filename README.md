<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/logo-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/logo-light.png">
    <img alt="SessionMunch" src="docs/logo-light.png" width="380">
  </picture>
</p>

<p align="center">
  <strong>Local-first persistent memory runtime for AI coding agents.</strong><br>
  One shared SQLite + Markdown memory service across sessions, agents, and machines.
</p>

<p align="center">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg"></a>
  <img alt="Rust 1.95+" src="https://img.shields.io/badge/rust-1.95%2B-orange.svg">
  <a href="docs/quickstart.md">Quickstart</a> •
  <a href="#install">Install</a> •
  <a href="#architecture">Architecture</a> •
  <a href="#evaluation--known-limits">Evaluation</a> •
  <a href="#supported-agent-harnesses">Integrations</a> •
  <a href="#project-lineage--acknowledgements">Lineage</a>
</p>

SessionMunch captures work from your coding agents, stores durable project knowledge as plain Markdown backed by a SQLite event ledger, and serves hybrid full-text + semantic retrieval over MCP, HTTP, and lifecycle hooks. Your data stays local on your machine unless you explicitly run it as a shared service on your own network.

<p align="center">
  <img alt="SessionMunch project view" src="docs/web-project-view.png" width="900">
</p>

## What it does

- **Versioned Markdown knowledge + SQLite ledger.** Curated notes, session cards, decisions, and handoffs live as ordinary human-readable Markdown files; SQLite holds the sanitized event ledger, version lineage (`is_latest`), FTS5 indexes, and embeddings.
- **Hybrid passage retrieval (FTS5 + local dense vectors + RRF).** Long pages are chunked across all Markdown block types (paragraphs, lists, code blocks, tables, blockquotes) and indexed with both SQLite FTS5 and local in-process `nomic-embed-text-v1.5` (768-dim) embeddings, fused via Reciprocal Rank Fusion.
- **Evidence-backed recall.** Every distilled note links back to sanitized session events (`memory_search_events`) so an agent can verify exact commands, errors, and timestamps instead of trusting a lossy summary.
- **Cross-agent continuity.** Connect Claude Code, OpenAI Codex, OpenCode, Hermes Agent, Muse Code, or any MCP client to the same memory store so switching tools does not reset project context.
- **No LLM required by default.** Capture, Markdown storage, FTS5 search, local embeddings, handoffs, and MCP/HTTP serving all work without a chat model. Adding a local or remote summarizer is strictly opt-in.
- **Self-hosted single binary.** Ships as one Rust binary (`sessionmunch`) with built-in web UI, MCP server, backup/restore, Git checkpoints, and native systemd/launchd/Docker/AUR packaging.

## Install

### Linux & macOS (prebuilt binary with SHA-256 verification)

```sh
curl -fsSL https://raw.githubusercontent.com/yourowndog/SessionMunch/main/install.sh | sh
```

### Arch Linux

Use the one-line installer above, or build a native Arch package directly from the included PKGBUILDs in [`packaging/aur/`](packaging/aur/):

```sh
cd packaging/aur && makepkg -si -p PKGBUILD-bin
```

*Note: Upstream AUR publishing (`sessionmunch-bin` / `sessionmunch`) is wired in CI and ready to go once AUR reopens new maintainer registrations.*

### Docker

```sh
docker run -d --name sessionmunch \
  -p 127.0.0.1:49374:49374 \
  -v sessionmunch-data:/data \
  yourowndog/sessionmunch:latest
```

### From source (Rust 1.95+) or Nix

```sh
git clone https://github.com/yourowndog/SessionMunch.git
cd SessionMunch
cargo build --locked --release --bin sessionmunch
install -Dm755 target/release/sessionmunch ~/.local/bin/sessionmunch
```

See [`docs/install.md`](docs/install.md) for Windows zips, Nix flakes, systemd/launchd services, and multi-machine LAN/VPN deployment.

## Quick Start

Initialize the local store and start the daemon (binds to `127.0.0.1:49374` by default):

```sh
sessionmunch init
sessionmunch serve --transport http --bind 127.0.0.1:49374
```

Register your coding agent(s):

```sh
# Claude Code
sessionmunch install-mcp --client claude-code --apply
sessionmunch install-hooks --agent claude-code --apply

# OpenAI Codex
sessionmunch install-mcp --client codex --apply
sessionmunch install-hooks --agent codex --apply

# OpenCode
sessionmunch install-mcp --client opencode --apply
sessionmunch install-hooks --agent opencode --apply
```

For **Hermes Agent**, install the opt-in native `MemoryProvider` plugin in [`companions/hermes-sessionmunch`](companions/hermes-sessionmunch) (see [`docs/hermes.md`](docs/hermes.md)). For **Muse Code**, run `sessionmunch install-mcp --client muse --apply` (see [`docs/mcp-install.md`](docs/mcp-install.md#muse-code)).

Once connected:
- `memory_query` retrieves curated project knowledge and passage-level evidence.
- `memory_search_events` searches raw preserved session history across harnesses and machines.
- Startup hooks inject a bounded handoff brief at the start of each new session.

## Architecture

```text
agent hooks / MCP / explicit history import
              │
              ▼
      sanitize & identify
              │
       durable client queue
              │
              ▼
       SQLite event ledger ───► content-addressed large artifacts
              │
              ├────► Markdown knowledge / session cards (is_latest versioning)
              │                     │
              ▼                     ▼
       event FTS5 search      passage chunking (FTS5 + local 768d vectors)
              │                     │
              └──────────┬──────────┘
                         ▼
              Reciprocal Rank Fusion (RRF)
                         │
              optional fail-open LLM reranker
                         │
                 MCP / HTTP / handoffs
```

- **Storage ownership:** Markdown keeps curated knowledge inspectable and greppable; SQLite keeps structured session history, version currency, and search indexes; content-addressed artifacts preserve oversized tool output. Back up all three (`sessionmunch backup`).
- **Fail-open retrieval:** FTS5, dense vectors, and graph signals are fused independently. Optional post-retrieval LLM reranking degrades cleanly to the base RRF ranking if the model times out or is offline.
- **Local by default, client/server when needed:** Run embedded on localhost for a single workstation, or point multiple machines at one self-hosted HTTP/MCP instance over a private LAN or VPN.

## Evaluation & Known Limits

Retrieval quality is measured on real production session corpora rather than synthetic toy prompts, using failure-driven regressions turned into automated tests and A/B benchmarks.

### Failure-driven retrieval fixes (verified on 121 real corpus pages, 27 held-out queries)

Auditing live retrieval surfaced two silent defects: passage search lacked the `pages.is_latest = 1` currency predicate (serving superseded versions), and Markdown passage chunking only captured `Paragraph` blocks (silently dropping bullet-list `## AI summary` sections). Fixing both plus cleaning superseded `page_sections` and boilerplate harness titles produced:

| Metric | Before | After | Scope |
| :--- | :---: | :---: | :--- |
| Non-current / stale passage hits | `84 / 155` | **`0 / 154`** | Live passage eval |
| AI summary bullet blocks indexed | `0 / 40` | **`40 / 40`** | Corpus chunker audit |
| Path@5 (controlled `nomic-embed-text-v1.5` + FTS5 + RRF) | `81.5%` (`22/27`) | **`100.0%`** (`27/27`) | 27 held-out queries |
| Evidence@5 / Evidence MRR (contextual + pool 15) | `77.8%` / `0.638` | **`85.2%`** / **`0.707`** | 27 held-out queries |
| Absent-fact abstention (local model end-to-end tasks) | `—` | **`12 / 12`** (`0` stale claims) | 30-task agent eval |

The workspace test suite covers 3,590+ unit and integration tests across storage, chunking, consolidation, MCP, and hooks. See [`docs/benchmarks/README.md`](docs/benchmarks/README.md) and [`evals/README.md`](evals/README.md) for benchmark harnesses and methodology.

### Known limits & active roadmap

- **Cross-page decision supersession:** Same-path updates supersede cleanly via `is_latest = 1`, but a newer decision written to a *different* page path does not yet automatically mark an older decision page `superseded`.
- **Wikilink graph density:** Unresolved wikilinks on existing pages limit graph-stream recall until link resolution and normalization run across the corpus.
- **Cross-repo workspace sessions:** Sessions launched from a home or meta-workspace directory still bucket under their starting `cwd` rather than tagging all touched repositories; workspace-wide attribution and first-class session metadata (`node`, `agent`, `platform`, token scale) are planned next.
- **Browser visible-turn capture:** Prototype status; tested on synthetic pages only.

## Supported Agent Harnesses

| Harness | Integration | Capabilities |
| :--- | :--- | :--- |
| **Claude Code** | MCP + lifecycle hooks | Automatic capture, summaries, startup handoffs, search |
| **OpenAI Codex** | MCP + lifecycle hooks | Automatic capture, summaries, startup handoffs, search |
| **OpenCode / OpenCode 2** | MCP + generated plugin | Lifecycle capture, recall, handoffs, awaited pre-compaction callback |
| **Hermes Agent** | Opt-in native `MemoryProvider` ([`companions/hermes-sessionmunch`](companions/hermes-sessionmunch)) | First-class Hermes memory backend + history import |
| **Muse Code** | Streamable-HTTP MCP ([setup](docs/mcp-install.md#muse-code)) | Explicit search, read, write, and handoffs (MCP-only) |
| **Any MCP client** | `sessionmunch install-mcp` | Search, read, write, and handoff tools |

See [`docs/support-matrix.md`](docs/support-matrix.md) for full harness coverage and version notes.

## Model Guide (No LLM Required)

SessionMunch separates **remembering** from **generating**:

- **Zero-LLM mode:** Capture, Markdown storage, FTS5 search, passage indexing, handoffs, and MCP/HTTP work with no model configured.
- **Local embeddings (default):** Runs `nomic-embed-text-v1.5` in-process with no API key; embedding backends are pluggable, or can be disabled for pure lexical/graph retrieval.
- **Opt-in summarization:** Point SessionMunch at any local OpenAI-compatible server (e.g., `llama.cpp`, Ollama) or hosted provider to distill long multi-segment sessions into structured summaries, per-segment breakdowns, and decision logs.

See [`docs/models.md`](docs/models.md) and [`docs/configuration.md`](docs/configuration.md).

## History Import, Backup & Recovery

Preview native coding-agent imports before writing anything:

```sh
sessionmunch import sessions --harness codex --since 5w --dry-run --json
```

Migrate from an existing `ai-memory` installation (non-destructive; source is untouched):

```sh
sessionmunch legacy-import --path /path/to/old/data
sessionmunch legacy-import --path /path/to/old/data --apply
```

Backup, restore, and reindex:

```sh
sessionmunch backup --to ~/sessionmunch-backup.tar.gz
sessionmunch restore --from ~/sessionmunch-backup.tar.gz
sessionmunch reindex
sessionmunch checkpoints
```

See [`docs/upgrade-backup.md`](docs/upgrade-backup.md) and [`docs/legacy-import.md`](docs/legacy-import.md).

## Privacy, Security, and Data Ownership

- Binds strictly to `127.0.0.1:49374` by default; remote deployment is an explicit operator choice.
- Zero telemetry or analytics.
- Built-in secret sanitization for common API keys, tokens, private keys, credential-bearing URLs, and sensitive paths.
- Assistant-output capture is separately opt-in.

No sanitizer is magic—treat any machine that can read your repositories accordingly. See [`docs/privacy-security.md`](docs/privacy-security.md) and [`SECURITY.md`](SECURITY.md).

## Documentation Suite

- **[Quickstart](docs/quickstart.md)** & **[Installation Cookbook](docs/install.md)**
- **[Architecture & Data Ownership](docs/architecture-and-data-ownership.md)**
- **[Configuration Reference](docs/configuration.md)** & **[Model Guide](docs/models.md)**
- **[MCP Reference](docs/mcp-reference.md)** & **[HTTP / Frontend API](docs/http-api.md)**
- **[Hermes Agent Integration](docs/hermes.md)** & **[Support Matrix](docs/support-matrix.md)**
- **[Service & Supervision](docs/service-supervision.md)** & **[Privacy & Threat Model](docs/privacy-security.md)**
- **[Benchmarks](docs/benchmarks/README.md)**, **[Upgrade & Backup](docs/upgrade-backup.md)**, & **[Troubleshooting](docs/troubleshooting.md)**

## Project Lineage & Acknowledgements

SessionMunch stands on the shoulders of open-source work that solved hard parts of this problem first:

- **[`akitaonrails/ai-memory`](https://github.com/akitaonrails/ai-memory) by Fabio Akita (AkitaOnRails):** SessionMunch directly descends from the `ai-memory` v2.2.1 lineage and retains the upstream MIT license and copyright attribution. Fabio Akita's architecture and implementation were the strongest foundation to build on, and we are deeply grateful to him and the `ai-memory` contributors for building the ground this project stands on.
- **jCodeMunch & jDocMunch:** We are big fans of the jCodeMunch and jDocMunch developers. Their clean, low-ceremony approach to indexing and retrieving dense technical knowledge directly inspired SessionMunch's name and retrieval philosophy—applying that same instinct to the session history, decisions, and debugging trail surrounding code and docs.

Additional influences and prior art (Karpathy LLM Wiki, `basic-memory`, `agentmemory`, `cognee`, Hermes Agent, JEV, A-MEM) are credited in [`docs/acknowledgements.md`](docs/acknowledgements.md).

## License

MIT License — see [`LICENSE`](LICENSE).
