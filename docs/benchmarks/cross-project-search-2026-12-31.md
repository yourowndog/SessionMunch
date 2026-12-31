# Ranking results from several projects together

December 31, 2026 · [LongMemEval harness](../../evals/README.md)

`memory_query` with `scopes` used to compare each project's fused rank scores
directly. Every project's best page had nearly the same score, so weak matches
from unrelated projects crowded out the right one. It now ranks the text and
vector scores of all the projects' results together before fusing them.

Each question searched its own project plus 21 others chosen at random with a
fixed seed. Both builds read copies of the same stored data.

| Data | Build | hit@1 | hit@3 | hit@5 | hit@10 |
| --- | --- | ---: | ---: | ---: | ---: |
| Word search, 140 questions | Before | 0.014 | 0.071 | 0.093 | 0.250 |
| Word search, 140 questions | After | 0.200 | 0.279 | 0.321 | 0.443 |
| Word and vector search, 12 questions | Before | 0.167 | 0.333 | 0.500 | 0.750 |
| Word and vector search, 12 questions | After | 0.417 | 0.500 | 0.583 | 0.750 |

Searching only the right project gave the same results in both builds: hit@1
0.450 with word search. Cross-project search is still well below that. Query
time was unchanged.

The 12-question run had only 12 projects to search and is too small to
estimate the size of the gain with vectors.
