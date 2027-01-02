//! `HostedJevReranker` against an in-process HTTP mock: what leaves the
//! machine, how answers map back to pages, and that anything but a full set of
//! answers is an error, which makes the server keep its normal order.

use secrecy::SecretString;
use serde_json::{Value, json};
use sessionmunch_llm::auth::ProviderAuth;
use sessionmunch_llm::{HostedJevReranker, LlmError, RerankCandidate, Reranker};
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn auth(key: Option<&str>) -> ProviderAuth {
    ProviderAuth::required_api_key_from_env("OPENROUTER_API_KEY", key.map(SecretString::from))
}

fn reranker(server: &MockServer) -> HostedJevReranker {
    HostedJevReranker::new(&auth(Some("test-key")))
        .expect("reranker builds")
        .with_url(server.uri())
}

fn pages(count: usize) -> Vec<RerankCandidate> {
    (0..count)
        .map(|idx| RerankCandidate {
            id: format!("secret-id-{idx}"),
            title: format!("Title {idx}"),
            snippet: format!("relevance=0.{idx:02}"),
        })
        .collect()
}

/// Score each page with the `relevance=` value in its own text.
fn answer_from_page_text(req: &Request) -> ResponseTemplate {
    let body: Value = req.body_json().unwrap();
    let state = body["state"].as_str().unwrap();
    let mut answers = json!({});
    for key in body["questions"].as_object().unwrap().keys() {
        let page = state.split(&format!("<page id=\"{key}\">")).nth(1).unwrap();
        let value = page.split("relevance=").nth(1).unwrap();
        let score: f64 = value.lines().next().unwrap().parse().unwrap();
        answers[key] = json!({"type": "noul", "noul": score, "confidence": 0.9});
    }
    ResponseTemplate::new(200).set_body_json(json!({"answers": answers}))
}

#[tokio::test]
async fn scores_every_page_across_batches_and_asks_for_no_retention() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(answer_from_page_text)
        .expect(3)
        .mount(&server)
        .await;

    let candidates = pages(23);
    let scores = reranker(&server)
        .rerank("where is it?", &candidates)
        .await
        .unwrap();

    assert_eq!(scores.len(), 23);
    for (idx, score) in scores.iter().enumerate() {
        assert_eq!(score.id, candidates[idx].id);
        assert!((score.relevance - idx as f32 / 100.0).abs() < 1e-6);
    }
    for request in server.received_requests().await.unwrap() {
        let body: Value = request.body_json().unwrap();
        assert_eq!(body["model"], "typesafe/jev-1.14");
        assert_eq!(
            body["provider"],
            json!({"zdr": true, "data_collection": "deny"})
        );
        assert!(body["questions"].as_object().unwrap().len() <= 10);
        let raw = String::from_utf8(request.body).unwrap();
        assert!(raw.contains("where is it?"));
        assert!(!raw.contains("secret-id"), "page ids must stay local");
    }
}

#[tokio::test]
async fn bounds_the_text_it_sends() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"answers": {"P1": {"noul": 0.5}}})),
        )
        .mount(&server)
        .await;
    let huge = "é".repeat(50_000);
    let page = RerankCandidate {
        id: "a".into(),
        title: huge.clone(),
        snippet: huge.clone(),
    };
    reranker(&server).rerank(&huge, &[page]).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    let body: Value = requests[0].body_json().unwrap();
    assert!(body["state"].as_str().unwrap().len() < 5_500);
}

#[tokio::test]
async fn incomplete_answers_and_provider_errors_fail_the_rerank() {
    for (status, body) in [
        (200, json!({"answers": {"P1": {"noul": 0.5}}})),
        (
            200,
            json!({"answers": {"P1": {"noul": 0.5}, "P2": {"type": "refusal"}}}),
        ),
        (200, json!({"unexpected": true})),
        (402, json!({"error": {"message": "no credits"}})),
        (429, json!({"error": {"message": "slow down"}})),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).set_body_json(&body))
            .mount(&server)
            .await;
        let result = reranker(&server).rerank("q", &pages(2)).await;
        assert!(result.is_err(), "{status} {body}");
    }
}

#[test]
fn refuses_to_build_without_a_key() {
    let err = HostedJevReranker::new(&auth(None)).err().unwrap();
    assert!(matches!(&err, LlmError::NotConfigured(msg) if msg.contains("OPENROUTER_API_KEY")));
}
