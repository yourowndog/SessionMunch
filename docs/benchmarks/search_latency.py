"""Time sequential, project-scoped CLI searches. Emit only timings and counts."""

import json
import math
import statistics
import subprocess
import time

TERMS = (
    "reranker rowid Hermes backfill artifact passage hybrid contamination "
    "workstream reindex embeddings hooks"
).split()


def query(term):
    start = time.perf_counter()
    response = subprocess.run(
        ["sessionmunch", "search", term, "-n", "5", "--json"],
        capture_output=True,
        check=True,
        timeout=15,
    )
    hits = json.loads(response.stdout)
    return round(1000 * (time.perf_counter() - start), 2), len(hits)


def summarize(runs):
    times = sorted(elapsed for elapsed, _ in runs)
    return {
        "n": len(times),
        "median_ms": statistics.median(times),
        "p95_ms": times[math.ceil(0.95 * len(times)) - 1],
        "nonempty": sum(count > 0 for _, count in runs),
        "runs": runs,
    }


if __name__ == "__main__":
    for term in TERMS:
        query(term)
    print(json.dumps(summarize([query(term) for _ in range(5) for term in TERMS])))
