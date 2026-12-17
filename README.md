<p align="center">
  <img alt="SessionMunch — Stop pasting handoff prompts" src="docs/sessionmunch-hero.webp" width="1000">
</p>

<p align="center">
  <strong>Your model is allowed to forget. Your project isn't.</strong><br>
  Local-first evidence and project memory for AI-assisted software development.
</p>

<p align="center">
  <a href="#what-is-sessionmunch">What it is</a> •
  <a href="#quick-start">Quick start</a> •
  <a href="#bring-your-existing-history">History import</a> •
  <a href="#managed-workstreams">Workstreams</a> •
  <a href="#how-it-works">Architecture</a> •
  <a href="#supported-agent-harnesses">Integrations</a> •
  <a href="#project-lineage">Credits</a>
</p>

> **v0.1.0 — experimental public release.** Released December 12, 2026. Core storage, hooks, MCP, native history import and backup/restore run in CI on Linux, macOS and Windows. [Download v0.1.0](https://github.com/yourowndog/SessionMunch/releases/tag/v0.1.0) or build from source. Browser capture is a prototype; Docker Hub and AUR packages are not published. See the [known limitations](CHANGELOG.md).

---

## What is SessionMunch?

Coding agents are excellent at working memory and strangely committed to waking up with amnesia.

A session produces more than code: decisions, dead ends, successful fixes, architectural conventions, tests, and the reason somebody added that extremely suspicious line at 2:13 AM. Switching models or closing a terminal should not erase all of that.

**SessionMunch is a local-first evidence and memory runtime that makes the history of AI-assisted work available across supported sessions, agents and machines.** It preserves the events supplied by supported capture and import paths, turns them into inspectable project knowledge, and exposes bounded retrieval over MCP and HTTP.

> **Stop pasting handoff prompts.** Chat history is evidence. Durable project knowledge is the product.

### What you can actually do with it

- **Investigate the past.** Find a command, failed attempt, test result or decision in the event ledger, with source and session provenance.
- **Recover existing work.** Import supported native agent histories, including archived Codex journals, rather than starting your memory from the day you installed it.
- **Resume across harnesses.** Use a shared project memory, or opt into managed workstreams that maintain a logical line of work while preserving distinct native sessions.
- **Run your own memory service.** Keep human-readable Markdown, structured SQLite history and large evidence artifacts on infrastructure you control. One service can receive authorized inputs from multiple machines.
- **Choose how much AI you want.** Deterministic session cards and lexical retrieval work without a generative LLM. Embeddings, summarization and reranking are optional layers, not an entrance fee.

### The problem in miniature

Imagine Claude Code investigated a recurring failure, Codex ran the migration, and an OpenCode session found the actual fix. Tomorrow Hermes asks what happened.

Instead of handing it a transcript and hoping for the best, a connected agent can retrieve a project note, search the underlying events, and inspect which session actually recorded the command or outcome. Coverage depends on what was captured or imported. Missing evidence is not magically reconstructed.

---

### Dogfooded, not just demonstrated

In a maintainer-operated six-machine deployment, the v0.1.0 rollout preserved the existing ledger. A live status check on December 17, 2026 reported **12,527 sessions and 14,288 current knowledge pages**. A separately configured Hermes installation retrieved real results through scoped, read-only MCP access.

These are maintainer-observed operational counts, not a performance benchmark, a claim of complete capture, or an indication that the private deployment is bundled with the public release.

---

## Quick Start

### 1. Get SessionMunch

Choose the appropriate binary from the [GitHub releases](https://github.com/yourowndog/SessionMunch/releases) (verify its provided SHA-256 checksum), or build locally with Rust:

```bash
git clone https://github.com/yourowndog/SessionMunch.git
cd SessionMunch
cargo build --locked --release --bin sessionmunch
install -Dm755 target/release/sessionmunch ~/.local/bin/sessionmunch
```

The source-build installation command above is for Linux; see the [platform matrix](docs/support-matrix.md) for macOS and Windows. GitHub-hosted binaries are the v0.1.0 distribution channel; Docker Hub and AUR publishing remain pending.

Initialize the store and start your local service:

```bash
sessionmunch init
sessionmunch serve --transport http --bind 127.0.0.1:49374
```

### 2. Connect an agent

In another terminal, install MCP and the lifecycle integration for an agent you use:

```bash
# Claude Code
sessionmunch install-mcp --client claude-code --apply
sessionmunch install-hooks --agent claude-code --apply

# OpenAI Codex
sessionmunch install-mcp --client codex --apply
sessionmunch install-hooks --agent codex --apply
```

Work in your project with the configured agent, then ask a connected agent a question about what it remembers. Example questions:

- *What did we learn about the auth-cookie failure?* — `memory_query` searches project knowledge.
- *When did we last run that migration?* — `memory_search_events` searches preserved evidence.
- *Where did we leave off?* — use the appropriate handoff tools or startup brief where the harness supports it.

See [integration coverage](#supported-agent-harnesses) before assuming automatic capture, handoff injection or native resume works identically everywhere.

---

## Bring your existing history

Memory should not begin at install time.

SessionMunch has read-only native transcript readers for supported harnesses. Preview a bounded import before sending anything to your configured destination:

```bash
sessionmunch import sessions --harness codex --since 5w --dry-run --json
```

- Import supported native session stores, including Zstandard-compressed and archived Codex journals.
- See counts, unsupported sources and unreadable transcripts in import reports; preview before applying. In v0.1.0, the specified time cutoff also filters individual events by recorded occurrence time; events without a usable timestamp are excluded by a bounded import.
- Sanitize before queuing or transferring events. Stable event identities and resumable local spooling allow retries and repeated imports without treating everything as new.
- Preserve sanitized native snapshots where supported, so history can be recovered after a harness removes its own journals.
- Search across the preserved event ledger by machine, harness, project and time.

### Hosted conversations are a separate source

Selected ChatGPT and Claude account exports have a distinct, explicit import path with account-scoped identity, dry-run reporting and visible-message filtering. It is tested against fixtures, not every real-world export variant.

A browser visible-turn collector and native capture host are also included as prototypes. The release has **not** established accepted live capture from real ChatGPT or Claude accounts. Installing an MCP connection to a hosted chatbot does not grant access to its account transcript history.

See the [hosted history guide](docs/hosted-chat-history.md) and [release limitations](CHANGELOG.md).

---

## Evidence before intelligence

Summaries are useful. A summary is also capable of forgetting the one thing you wanted it to remember.

For imported and managed transcript events, SessionMunch can build deterministic **session cards** without calling a generative LLM. Depending on available evidence, a card records:

- requests and the final recorded assistant response;
- observed tool actions and checks, including their outcomes;
- commits, push ranges and changed files;
- event-sequence citations and explicit gaps in what the ledger can establish.

Hook-only sessions use a rule-based summary path instead. A card cannot establish work the source never recorded.

An optional AI summary may extract decisions, outcomes, retractions and next steps, with citations to the input events. The validator checks citations and contradictions against the available facts; that is not a guarantee that every generated statement is correct. The evidence and deterministic card remain available beneath it.

**The receipts stay put even if you change the model.**

---

## Managed workstreams

A shared memory service is one thing. Returning to a line of work in the correct native session is another.

The opt-in `sessionmunch run` launcher maintains a logical *workstream* across supported harnesses. Direct agent launches retain their ordinary behavior.

```bash
cd /path/to/project

sessionmunch run claude
# Quit Claude Code, then continue the logical workstream in Codex:
sessionmunch run codex
# Return to Claude Code's own native session later:
sessionmunch run claude

sessionmunch workstreams --json
```

Different harnesses have different native transcripts. SessionMunch tracks their corresponding sessions and can deliver bounded, portable historical context and handoffs; it does not transplant one model's native context window into another model.

Stored historical instructions are untrusted evidence, not a new source of authority. The current project and session's instructions still govern the agent.

See [managed workstreams](docs/managed-workstreams.md) for supported harnesses, named workstreams, exact resume behavior and limitations.

---

## How It Works

Think of the model's context window as RAM: useful, fast and temporary. SessionMunch is the layer where somebody finally remembered to add a disk.

```mermaid
flowchart TD
    A[Native histories / supported lifecycle hooks] --> B[Sanitize + stable event identities]
    C[Managed workstream transcripts] --> B
    B --> D[Durable client spool]
    D --> E[SQLite event ledger]
    E --> F[Content-addressed large evidence]
    E --> G[Deterministic session cards]
    G --> H[Markdown project knowledge]
    H --> I[Lexical / passage / semantic retrieval]
    E --> J[Raw event search]
    I --> K[Bounded MCP / HTTP recall]
    J --> K
    K --> L[Next agent or session]
```

Authorized clients can feed a self-hosted hub, preserving the machine and harness provenance of imported events. The durable queue and stable identities support crash recovery and replay; oversized imported payloads can be stored as hash-verified artifacts and retrieved when the inline excerpt is not enough.

Three different kinds of durable data matter:

| Data | Purpose |
| :--- | :--- |
| **Markdown wiki** | Inspectable, editable and versionable project knowledge. |
| **SQLite database** | Authoritative session/event history, identities and operational state, alongside derived search indexes. |
| **Content-addressed artifacts and native snapshots** | Large evidence payloads and preserved sanitized source material. |

Reindexing derived knowledge indexes is not disaster recovery. Rebuilding search does not recreate the session ledger or lost evidence.

### Model Guide

**No generative LLM required. Really.**

- Full-text search (FTS5) retrieves exact commands, paths, symbols and error strings.
- Passage, entity and graph signals help find relevant knowledge; optional embeddings add semantic retrieval. Built-in local embeddings use Nomic Embed Text v1.5 where configured and available.
- Reciprocal Rank Fusion combines applicable ranking signals. Optional scoped LLM reranking works on a bounded candidate set and falls back to normal ranking when unavailable.
- Optional summarizers can distill the evidence into knowledge. Disable embeddings as well as generative inference if you want no model inference at all.

JEV is planned, not an enabled v0.1.0 reranker. [Model and hardware guide](docs/models.md) · [Configuration](docs/configuration.md)

---

## Supported Agent Harnesses

A connector is not the same thing as full transcript capture, and a transcript is not the same thing as native resume.

| Harness | Integration |
| :--- | :--- |
| Claude Code, Codex | MCP and lifecycle hooks; native history import and managed workstreams. Codex session finalization depends on CLI version. |
| OpenCode / OpenCode 2 beta | MCP and generated lifecycle plugin; native history and managed workstreams, with version-specific behavior. |
| Hermes Agent | Native [MemoryProvider companion](companions/hermes-sessionmunch), plus native history import. Capture uses its supported hook/import paths. |
| Muse Code | Native HTTP MCP; explicit memory operations, not automatic lifecycle capture. |
| Other supported harnesses | Additional hook, import and managed-run adapters, including Pi, Kimi Code, Kiro, Command Code and OMP. |
| Other MCP clients | Explicit memory operations depending on the client. No automatic transcript capture implied. |

The [full support matrix](docs/support-matrix.md) distinguishes integration types, beta adapters, manual finalization and limits. See [MCP reference](docs/mcp-reference.md) for the API and [Hermes setup](docs/hermes.md) for its native provider.

---

## Project Lineage

**The Munch philosophy:** code, documentation and the experience of working on them are three complementary kinds of knowledge.

- **jCodeMunch** — implementation: what the code does.
- **jDocMunch** — specification: what the documentation says.
- **SessionMunch** — experience: what happened, what was tried, what was learned, and what remains uncertain.

jCodeMunch and jDocMunch inspired the name and retrieval philosophy. They are not SessionMunch dependencies, and the projects are not one officially integrated product.

**Shared Munch** is a separate, partially piloted deployment concept: co-host complementary Munch services behind a shared self-hosted infrastructure rather than maintaining repetitive local copies on each machine. It is not a feature bundled with this release or required to run SessionMunch.

### Where the code came from

SessionMunch directly descends from **[akitaonrails/ai-memory](https://github.com/akitaonrails/ai-memory)** by **Fabio Akita (AkitaOnRails)**. This downstream project builds on the `ai-memory` v2.2.1 lineage, preserving its MIT license, copyright attribution and substantial architectural and implementation foundation.

The work here extends that foundation toward broader agent integration, distributed evidence ingestion, historical recovery, cited deterministic session cards, managed workstreams and a standalone multi-harness service.

A downstream evolution, not a new sticker on somebody else's work.

**Thank you to Fabio Akita and the upstream contributors.** See [acknowledgements and prior art](docs/acknowledgements.md).

---

## Privacy, Security, and Data Ownership

- Loopback-only HTTP by default; remote access is an explicit operator choice. Use authentication, scoped authorization and an appropriate encrypted transport for remote deployments.
- Local embeddings available without an API key; no generative summarizer configured by default.
- Capture sanitization for common credential patterns and sensitive paths. Assistant-output capture is separately opt-in where supported.
- User-enrolled/explicit imports only for supported hosted history paths.
- No product analytics or telemetry.

No sanitizer is magic. Treat the ledger, wiki, artifacts and backups as potentially sensitive. Review what you capture, restrict access and read the [security and threat model](docs/privacy-security.md).

## Migration, Backup, and Recovery

Detect existing `ai-memory` data without moving or deleting the source:

```bash
sessionmunch legacy-import --path /path/to/old/data
# Apply only after reviewing the preview:
sessionmunch legacy-import --path /path/to/old/data --apply
```

The v0.1.0 native archive includes SQLite, wiki, configuration and artifacts under the data directory. Preserve native snapshots, client outboxes and any external data roots separately; verify the complete recovery procedure before relying on it.

```bash
sessionmunch backup --to ~/sessionmunch-backup.tar.gz
# Stop the target server before restoring into an empty directory.
sessionmunch restore --from ~/sessionmunch-backup.tar.gz
```

[Upgrade, backup and recovery](docs/upgrade-backup.md) · [Legacy import](docs/legacy-import.md)

---

## Status and roadmap

| Area | v0.1.0 status |
| :--- | :--- |
| Local service, MCP, hooks and native history | Released, experimental; CI coverage, adapter-specific limits |
| Evidence ledger and deterministic cards | Implemented for supported ingestion paths |
| Managed workstreams | Implemented, opt-in, harness-specific |
| Hosted account export import | Fixture-tested; real-export compatibility still needs broader acceptance |
| Continuous hosted browser capture | Prototype; no accepted real-account capture in release |
| JEV reranker | Planned |
| Docker Hub / AUR distribution | Not published |
| Shared Munch bundle | Separately piloted; consolidated bundle not shipped |

The [changelog](CHANGELOG.md) records actual release contents and known limitations. The public release is intentionally narrower than private deployment and integration experiments.

## Documentation Suite

- [Architecture and data ownership](docs/architecture-and-data-ownership.md)
- [MCP reference](docs/mcp-reference.md) · [HTTP API](docs/http-api.md)
- [Managed workstreams](docs/managed-workstreams.md) · [Support matrix](docs/support-matrix.md)
- [Hosted history import](docs/hosted-chat-history.md)
- [Configuration](docs/configuration.md) · [Model guide](docs/models.md)
- [Service supervision](docs/service-supervision.md) · [Troubleshooting](docs/troubleshooting.md)
- [Security](docs/privacy-security.md) · [Backup and recovery](docs/upgrade-backup.md)
- [Acknowledgements](docs/acknowledgements.md)

## License

SessionMunch is open-source software licensed under the MIT License. See [LICENSE](LICENSE).
