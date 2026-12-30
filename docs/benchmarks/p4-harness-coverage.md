# History import coverage

A registered selector alone does not establish end-to-end coverage. The following checks use fixtures and temporary stores. They do not certify every upstream version.

| Source | Evidence or remaining gap |
| --- | --- |
| claude | Discovery outside the working directory and missing-store reporting |
| codex | Archived and compressed journals, identity, unreadable input and snapshot replay |
| opencode | Legacy SQLite session discovery |
| opencode2 | Mixed session_v2 and legacy stores, including corrupt input |
| pi | Registered. Needs a dedicated replay fixture |
| crush | Per-checkout history has no global discovery |
| omp | Registered. Needs a dedicated replay fixture |
| kimi | Registered. Needs a dedicated replay fixture |
| command-code | Registered. Needs a dedicated replay fixture |
| kiro | Registered. Needs a dedicated replay fixture |
| kiro-v3 | Registered. Needs a dedicated replay fixture |
| grok | Registered. Needs a dedicated replay fixture |
| antigravity | Capture via hooks. No historical protobuf import |
| Hermes | Separate per-profile reader, incremental export and unknown schema tests |
| Gemini web | Visible companion turns only. Separate from Gemini CLI hooks |

Run from the repository root with a Rust toolchain.

```sh
cargo test --locked -p sessionmunch-workstream --lib history_import::tests
cargo test --locked -p sessionmunch-workstream --lib hermes_history::tests
cargo test --locked -p sessionmunch-cli --test suite history_import_e2e::
```

For replay, check both the local queue and the hub. A hub that deduplicates every repeated event can still receive redundant artifact uploads.
