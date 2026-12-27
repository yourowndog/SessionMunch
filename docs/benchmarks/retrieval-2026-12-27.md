# What the retrieval tests measure

December 27, 2026 · [Source used for the JEV test](https://github.com/yourowndog/SessionMunch/tree/0c4f77cf1b3a13b4f582882da799112e9d154517) · [Return to the README](../../README.md)

## Finding a known page in a live project

We chose 20 specific pages from 49 results in one project, then wrote two search terms based on each title before running the queries. Success required the exact target path. We ran both terms together (`AND`) and either term (`OR`) with a five-result limit. Both produced the same ranks within that cutoff.

| Measure | AND | OR |
| --- | ---: | ---: |
| Target first | 15/20 | 15/20 |
| Target in first five | 19/20 | 19/20 |
| Mean reciprocal rank at five | 0.833 | 0.833 |

Ranks in query order, with 0 for a miss within five, were `1 1 1 1 1 1 0 3 1 1 3 1 1 2 1 1 2 1 1 1`. Mean reciprocal rank averages 1/rank across all twenty queries, giving a miss zero credit.

The missed page concerned backfill and reindexing. Requiring both terms returned no rows. Expanding the OR query to twenty results found it at rank six. This is a known-page lookup with strong title clues and selection bias. It does not measure open-ended question answering, semantic search, or success on unseen tasks. The private corpus and paths are withheld. To repeat the method on another project, fix your target paths and terms first, then compare the returned paths from `sessionmunch search '"term1" AND "term2"' -n 5 --json` and the equivalent OR query.

## Timing the CLI

A Linux client queried a separate self-hosted server reporting v0.1.0. The whole service held 12,668 sessions, 12,479 latest pages and 88,224 observations at the status check. The queries used one project. The service counts are context, not the size of the query scope. The installed build's exact revision was not established.

We warmed up each of 12 terms once, then ran five rounds sequentially. Each timed call starts a fresh CLI process, requests up to five FTS5 hits over HTTP and decodes the JSON. There were **60 successful calls, 29.84 ms median and 51.62 ms nearest-rank p95**. Ten calls returned empty lists. A successful response says nothing about relevance.

Run [the timing script](search_latency.py) with Python 3 in a configured project directory. It prints elapsed milliseconds and result counts only. Compare [the original samples](search_latency.json) with your own results. This measures the interactive path under a light load, not server throughput.

## Reranking a supplied shortlist

The [ten-question fixture](../../evals/jev-real-query-v1.json) uses real questions with manually written candidates and starting order. The target started second, third or fourth in every case. The local scorer placed it first in all ten. MRR went from 0.375 to 1.000 against that authored order. A comparison with the live search baseline would require running both rankers on the same retrieved candidates.

```sh
cargo test --locked -p sessionmunch-llm jev_real_query_eval -- --nocapture
cargo test --locked -p sessionmunch-store -- fts_drift_status
cargo test --locked -p sessionmunch-cli derived_mismatched_rows
```

The last two commands cover index integrity and CLI reporting. They do not grade search relevance. See [the engineering note](../search-integrity.md) for the failure examples.
