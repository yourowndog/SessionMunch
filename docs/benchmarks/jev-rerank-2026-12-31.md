# Hosted JEV and the local `jev` scorer on LongMemEval-S

December 31, 2026 · [LongMemEval harness](../../evals/README.md)

The name `jev` covers two different things. `reranker = "jev"` in SessionMunch
is a local scorer that counts query words in a result's title and snippet.
[JEV by TypeSafe](https://openrouter.ai/typesafe/jev-1.14) is a hosted decision
model, now available as `reranker = "jev-hosted"`.

Both reordered the same candidates: up to 30 per question, from zero-LLM word
search without embeddings, on all 470 scored questions. The answer was among
the candidates for 72.3% of questions, which caps every row.

| Order | hit@1 | hit@3 | hit@5 | hit@10 | MRR |
| --- | ---: | ---: | ---: | ---: | ---: |
| Current (no reranker) | 0.532 | 0.645 | 0.666 | 0.694 | 0.595 |
| Local `jev` word scorer | 0.411 | 0.570 | 0.623 | 0.670 | 0.505 |
| Hosted JEV 1.14, title and snippet | 0.536 | 0.645 | 0.668 | 0.704 | 0.598 |
| Hosted JEV 1.14, up to 4,000 characters of the page | 0.628 | 0.702 | 0.719 | 0.723 | 0.667 |

Change in hit@1 against the current order, with a paired bootstrap 95% interval:

- Local scorer: -12.1 points (-16.2 to -8.1).
- Hosted JEV with snippets: +0.4 points (-3.8 to +4.9).
- Hosted JEV with page text: +9.6 points (+5.7 to +13.6).

The local-scorer row is recomputed from the saved candidates. The same scorer
running inside the server gave hit@1 0.409.

Hosted JEV took 0.31 seconds per request at the median and 0.43 at p95 with
page text, ten pages per request, 16 requests at a time. The page-text run cost
$0.19. Prompts were fixed before the run and not tuned.

## The shipped setting

January 2, 2027. `reranker = "jev-hosted"` words the question for any page, not
only sessions, and requires zero-retention, no-data-collection routing. With
that request on the same candidates and page text, hit@1 was 0.621 and hit@3
0.696, within one point of the table above, at 0.28 seconds median and $0.19
for all 470 questions.

## Limits

These are public chat histories, not real SessionMunch questions. The run used
no embeddings, so it does not describe an install with the local embedding
model enabled.

To repeat it, run `sessionmunch-eval retrieval`; each run directory contains
`candidates.jsonl` with the ranked titles and snippets.
