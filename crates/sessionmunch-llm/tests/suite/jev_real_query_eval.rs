//! Fixed, provider-free real-query comparison against the authored candidate order.
use std::path::Path;

use sessionmunch_llm::reranker::{JevReranker, RerankCandidate, Reranker};

#[derive(Default)]
struct Metrics {
    hit_at_1: usize,
    hit_at_3: usize,
    reciprocal_rank_sum: f64,
}

impl Metrics {
    fn record(&mut self, rank: usize) {
        self.hit_at_1 += usize::from(rank == 1);
        self.hit_at_3 += usize::from(rank <= 3);
        self.reciprocal_rank_sum += 1.0 / rank as f64;
    }

    fn mrr(&self, count: usize) -> f64 {
        self.reciprocal_rank_sum / count as f64
    }

    fn json(&self, count: usize) -> String {
        format!(
            "{{\"hit_at_1\":{:.4},\"hit_at_3\":{:.4},\"mrr\":{:.4}}}",
            self.hit_at_1 as f64 / count as f64,
            self.hit_at_3 as f64 / count as f64,
            self.mrr(count)
        )
    }
}

#[tokio::test]
async fn jev_real_query_eval_baseline_vs_jev() {
    let fixture_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/jev-real-query-v1.json");
    let fixture: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture_path).expect("read eval fixture"))
            .expect("parse eval fixture");
    let cases = fixture["cases"].as_array().expect("cases array");
    let count = cases.len();
    let mut baseline = Metrics::default();
    let mut jev = Metrics::default();
    let reranker = JevReranker::new();

    for case in cases {
        let id = case["id"].as_str().expect("case id");
        let query = case["query"].as_str().expect("query");
        let expected_id = case["expected_id"].as_str().expect("expected id");
        let candidates: Vec<RerankCandidate> = case["candidates"]
            .as_array()
            .expect("candidates array")
            .iter()
            .map(|candidate| RerankCandidate {
                id: candidate["id"].as_str().expect("candidate id").to_owned(),
                title: candidate["title"].as_str().expect("title").to_owned(),
                snippet: candidate["snippet"].as_str().expect("snippet").to_owned(),
            })
            .collect();
        let baseline_rank = candidates
            .iter()
            .position(|candidate| candidate.id == expected_id)
            .expect("expected id in candidates")
            + 1;
        let scores = reranker
            .rerank(query, &candidates)
            .await
            .expect("Jev rerank");
        assert_eq!(scores.len(), candidates.len(), "case {id}: score count");
        let mut ranked: Vec<(usize, f32)> = candidates
            .iter()
            .enumerate()
            .map(|(index, candidate)| {
                let score = scores
                    .iter()
                    .find(|score| score.id == candidate.id)
                    .expect("candidate score");
                (index, score.relevance)
            })
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let jev_rank = ranked
            .iter()
            .position(|(index, _)| candidates[*index].id == expected_id)
            .expect("expected id ranked")
            + 1;
        println!("case={id} baseline_rank={baseline_rank} jev_rank={jev_rank}");
        baseline.record(baseline_rank);
        jev.record(jev_rank);
    }

    assert_eq!(count, 10, "expected ten fixed real-query cases");
    println!(
        "JEV_REAL_QUERY_EVAL {{\"cases\":{count},\"baseline\":{},\"jev\":{}}}",
        baseline.json(count),
        jev.json(count)
    );
    assert!(jev.mrr(count) >= baseline.mrr(count), "Jev MRR regressed");
    assert!(jev.hit_at_1 >= baseline.hit_at_1, "Jev hit@1 regressed");
}
