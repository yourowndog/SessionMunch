# When a healthy row count hides a missing result

A full-text index can lose a source record and gain an unrelated entry in the same operation. The source and index still have equal totals. A search for the original text returns nothing.

## Check identity before ranking

The [store tests](../crates/sessionmunch-store/tests/suite/fts_drift_status.rs) introduce this failure in temporary SQLite databases for both pages and observations. In the observation case a search for `bravo` stops matching. The source and index each contain one row. Comparing IDs in both directions reports two discrepancies, one missing ID and one orphan. This check cannot detect incorrect text stored under the right ID.

[PR #55](https://github.com/yourowndog/SessionMunch/pull/55) added these counters. [PR #59](https://github.com/yourowndog/SessionMunch/pull/59) fixed a second failure. The CLI previously dropped the server's counters when converting the response back to JSON. The [status test](../crates/sessionmunch-cli/src/commands/status.rs) checks that counts survive the round trip and that older responses still parse.

For a source build containing both fixes, inspect `sessionmunch status --json`. The fields are `pages_fts_mismatched_rows` and `observations_fts_mismatched_rows`. Human-readable output flags nonzero values. Older servers omit the fields and the new client defaults them to zero. Confirm server support before treating zero as evidence of a healthy index.

## Check ranking separately

An indexed item can still fall outside the results a caller sees. [PR #56](https://github.com/yourowndog/SessionMunch/pull/56) added a local reranker that weights query terms in titles more heavily than terms in snippets. A reranker can only move candidates it receives.

In the [live known-page check](benchmarks/retrieval-2026-12-27.md) one target was sixth for a five-result request using OR. The user-visible outcome resembled an indexing failure. Increasing the result limit exposed the difference.
