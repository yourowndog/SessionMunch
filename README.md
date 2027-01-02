<p align="center">
  <img alt="SessionMunch — Stop pasting handoff prompts" src="docs/sessionmunch-hero.webp" width="920">
</p>

# SessionMunch

**Pick up in Codex where you left off in Claude Code.**

[**Download v0.3.0**](https://github.com/yourowndog/SessionMunch/releases/tag/v0.3.0) · Linux, macOS and Windows · Experimental · [What changed](#whats-new-in-v030)

A new agent can read your diff. What it can't see is the hour you spent ruling out the obvious fix.

SessionMunch makes your coding sessions searchable across tools and machines. Connect an agent or import past sessions, then ask the next one:

> What did we already try? Show me the command that failed and the test that finally passed.

The agent can search project notes with `memory_query`, then use `memory_search_events` to check the recorded commands and errors behind a decision. What it can find depends on what you captured or imported.

[Quickstart](docs/quickstart.md) · [Supported agents](#supported-agent-harnesses) · [Retrieval tests](#how-we-test-retrieval) · [Privacy](docs/privacy-security.md) · [Releases](https://github.com/yourowndog/SessionMunch/releases)

**Runs locally.** One Rust binary, Markdown files you can read, and SQLite for history and search. Full-text search works without an API key. Connect clients over MCP or HTTP, or search from the terminal.

## Built on ai-memory, and what this project adds

SessionMunch started from Fabio Akita's [ai-memory](https://github.com/akitaonrails/ai-memory) v2.2.1 (MIT). The storage core, the wiki, most agent integrations and the managed-session launcher come from there. These parts were built here:

| Added | What it does | Code |
| --- | --- | --- |
| Session event history | Keeps each session's prompts, commands and errors as searchable events, so an agent can check what happened | [`session_events.rs`](crates/sessionmunch-store/src/session_events.rs) |
| Past session import | Copies sessions out of each tool's own files without changing them, and can be repeated safely | [`history_import.rs`](crates/sessionmunch-workstream/src/history_import.rs), [`snapshot.rs`](crates/sessionmunch-workstream/src/snapshot.rs) |
| Session cards | Builds a short factual summary with no AI model. Every fact points back to its event | [`digest.rs`](crates/sessionmunch-workstream/src/digest.rs) |
| Checked AI summaries | Optional. Each claim must cite an event, and claims that contradict the record are removed | [`session_summary.rs`](crates/sessionmunch-consolidate/src/session_summary.rs) |
| Several machines, one history | Queues events while the server is unreachable and sends them later without duplicates | [`spool.rs`](crates/sessionmunch-workstream/src/spool.rs), [`drain.rs`](crates/sessionmunch-workstream/src/drain.rs) |
| Evidence storage | Compresses large tool output, names it by its hash and checks it on every read | [`artifact.rs`](crates/sessionmunch-workstream/src/artifact.rs) |
| Hermes Agent plugin | Lets Hermes use SessionMunch as its memory | [`companions/hermes-sessionmunch`](companions/hermes-sessionmunch) |

It also changed passage search to drop outdated notes before ranking. See [how we test retrieval](#how-we-test-retrieval) and the full [acknowledgements](docs/acknowledgements.md).

## What's new in v0.3.0

- **Setup works from a plain download.** `install-hooks` used to fail unless you also had the hook scripts. They are now inside the binary.
- **Fewer secrets on disk.** Passwords in JSON, `curl` and `mysql` commands, and tokens for npm, PyPI, GitLab, Docker, Hugging Face and SendGrid are now removed before anything is stored. Notes saved by older versions are not rewritten.
- **History that says what ran.** Live capture records the tool's name and the command, with secrets removed first. Repositories that set `ignore_paths` keep the old, shorter record. [See what is stored](docs/privacy-security.md).
- **Gemini web chats.** Import them from a Google Takeout export, or capture them live with the browser extension. Live capture is experimental and has only been tested on sample pages so far.
- **Better search across projects.** Results from several projects are ranked together, so one project's weak match no longer ties with another's best.
- **No more stuck server.** Some long pages could stop all saving until a restart. That is fixed.

[Full list of changes](CHANGELOG.md) · [Compare with v0.2.1](https://github.com/yourowndog/SessionMunch/compare/v0.2.1...v0.3.0) · [Retrieval tests and limits](#how-we-test-retrieval)

## Install

[Download v0.3.0 and its SHA-256 checksums](https://github.com/yourowndog/SessionMunch/releases/tag/v0.3.0). Choose Linux or macOS for x86_64 or ARM64, or the Windows x86_64 ZIP. The [Linux and macOS installer](https://github.com/yourowndog/SessionMunch/blob/v0.3.0/install.sh) verifies the archive before installation.

Already using SessionMunch? Back up your data first. If several clients share one server, update and restart that server to get the search fixes. Updating a client alone leaves server-side search unchanged.

To build the current development branch on Linux with Rust 1.95 or later:

```sh
git clone https://github.com/yourowndog/SessionMunch.git
cd SessionMunch
cargo build --locked --release --bin sessionmunch
install -Dm755 target/release/sessionmunch ~/.local/bin/sessionmunch
```

<details>
<summary>Docker, Arch Linux and other installation options</summary>

Build the container from the repository root:

```sh
docker build -f docker/Dockerfile -t sessionmunch:local .
docker run -d --name sessionmunch -p 127.0.0.1:49374:49374 -v sessionmunch-data:/data sessionmunch:local
```

The [Arch packaging files](packaging/aur/) are release templates with placeholder checksums. Use a verified binary or a source build for a local install. See the [installation guide](docs/install.md) for more options.

</details>

## Quick Start

Initialize the local store and start the daemon (binds to `127.0.0.1:49374` by default):

```sh
sessionmunch init
sessionmunch serve --transport http --bind 127.0.0.1:49374
```

Leave the server running. In another terminal, run the pair for your client, then restart the client. The commands below change its configuration.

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

Once connected, try asking the agent to look up a decision from a previous session.

- `memory_query` retrieves curated project knowledge and passage-level evidence.
- `memory_search_events` searches recorded session events across harnesses and machines.
- Startup hooks inject a bounded handoff brief at the start of each new session.

## How we test retrieval

**Can an old decision come back as current?** In a sample of 31 searches, 84 of 155 returned passages came from superseded, retired or expired pages. Replaying the recorded candidates with a current-version filter left 0 of 154 such hits. The replay was limited to the top 100 candidates per search. It was not a live deployment test.

Both keyword and vector passage search now filter versions before applying the result limit. [Six regression tests](crates/sessionmunch-store/tests/suite/passage_currency.rs) cover stale results, expiry, retirement and project isolation. A decision on a different page can still contradict the current one.

**Did the right page actually turn up?** The [evaluation test](crates/sessionmunch-store/tests/suite/passage_index_eval.rs) checks the expected page's rank and gives misses zero credit. Returning an unrelated result used to earn credit.

| Check | Result | Scope |
| --- | --- | --- |
| Find a known page | 15 of 20 first, 19 of 20 in the top five | Two title terms per page, one live project |
| Time a CLI search | 29.84 ms median, 51.62 ms p95 | 60 warm requests including process startup and network time |

The title clues make this easier than an open-ended question. [Read the method and the miss](docs/benchmarks/retrieval-2026-12-27.md) or see [how equal row counts can hide a broken search index](docs/search-integrity.md).

## Architecture

- **Capture.** Hooks, managed sessions and explicit imports collect different kinds of evidence. A hook record can be shorter than the original conversation.
- **Storage.** SQLite tracks events and page versions. Markdown holds readable project notes. Large artifacts live separately.
- **Retrieval.** Page search can use graph signals and optional reranking. Passage search combines full-text matches with vector results when embeddings are available. Event search lets the agent check the underlying records.
- **Access.** Run on localhost or connect multiple clients to a self-hosted server. The [architecture guide](docs/ARCHITECTURE.md) describes the data flow and storage rules.

![SessionMunch project view](docs/web-project-view.png)

## Known limits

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
- **Local embeddings (default):** Runs `nomic-embed-text-v1.5` in-process with no API key. The first start downloads the model (about 522 MB) from Hugging Face in the background. Backends are pluggable; `embedding_provider = "none"` skips the download and uses lexical and graph retrieval only.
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
- Zero telemetry or analytics. The only default network request is the embedding model download described above.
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

## Acknowledgements

The upstream MIT license and copyright are retained. The name and approach to indexing were inspired by jCodeMunch and jDocMunch. Other influences are credited in [`docs/acknowledgements.md`](docs/acknowledgements.md).

## License

MIT License — see [`LICENSE`](LICENSE).
