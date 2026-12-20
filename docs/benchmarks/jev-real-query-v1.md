# JEV Real-Query Evaluation (v1)
Measured provider-free lexical JEV vs authored baseline order using a real-question fixture.

| Metric | Baseline | JEV |
|---|---|---|
| Hit@1 | 0.0000 | 1.0000 |
| Hit@3 | 0.7000 | 1.0000 |
| MRR | 0.3750 | 1.0000 |

## Per-Case Ranks
| Case | Baseline | JEV |
|---|---|---|
| ralph-loop | 2 | 1 |
| deepseek-stress | 3 | 1 |
| jev-live | 4 | 1 |
| watch-gyro | 2 | 1 |
| augustine-btc | 3 | 1 |
| kinds-filter | 4 | 1 |
| fts-drift | 2 | 1 |
| pr40-dryrun | 3 | 1 |
| artifact-read | 4 | 1 |
| troubleshooting-docs | 2 | 1 |

**Limits:** 10 cases, authored candidates, not LongMemEval, not prod/live, no paid endpoint.
**Reproduce:** `cargo test -p sessionmunch-llm jev_real_query_eval -- --nocapture`
