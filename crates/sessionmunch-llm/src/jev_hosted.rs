//! Reranking with TypeSafe's hosted JEV decision model, through OpenRouter.
//!
//! Unlike the in-process [`JevReranker`](crate::JevReranker), this sends the
//! query and page text to a third party, so it has its own setting name and
//! its own key. JEV answers yes/no questions with a probability; each page
//! becomes one question, and the probability is its relevance.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::future::try_join_all;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};

use crate::auth::ProviderAuth;
use crate::error::{LlmError, LlmResult};
use crate::reranker::{
    QUERY_BUDGET_BYTES, RerankCandidate, RerankScore, Reranker, TITLE_BUDGET_BYTES,
    truncate_prompt_value,
};
use crate::response::{provider_error_body, response_json_limited};

const DECISIONS_URL: &str = "https://openrouter.ai/api/v1/decisions";
const MODEL: &str = "typesafe/jev-1.14";
/// Page text sent per candidate. Search snippets gave no measurable gain;
/// this much page text did (`docs/benchmarks/jev-rerank-2026-12-31.md`).
const TEXT_BUDGET_BYTES: usize = 4_000;
/// Pages per request, as benchmarked. Requests for one query run together.
const PAGES_PER_REQUEST: usize = 10;
/// Typical answers take a third of a second, so a slow one is not worth
/// waiting for: the caller falls back to the normal order.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Reranker backed by the hosted JEV model. Sends text off the machine.
pub struct HostedJevReranker {
    client: reqwest::Client,
    api_key: SecretString,
    url: String,
}

impl HostedJevReranker {
    /// Build a reranker from a resolved OpenRouter key.
    ///
    /// # Errors
    /// Returns [`LlmError::NotConfigured`] without a key, or the HTTP client
    /// construction error.
    pub fn new(auth: &ProviderAuth) -> LlmResult<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .build()?,
            api_key: auth.require_api_key()?,
            url: DECISIONS_URL.into(),
        })
    }

    /// Override the endpoint URL.
    #[must_use]
    pub fn with_url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into();
        self
    }

    async fn score_batch(
        &self,
        query: &str,
        pages: &[RerankCandidate],
    ) -> LlmResult<Vec<RerankScore>> {
        let response = self
            .client
            .post(&self.url)
            .bearer_auth(self.api_key.expose_secret())
            .header("HTTP-Referer", crate::OPENROUTER_HTTP_REFERER)
            .header("X-Title", crate::OPENROUTER_X_TITLE)
            .json(&DecisionsRequest::new(query, pages))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(LlmError::Provider {
                status: response.status().as_u16(),
                body: provider_error_body(response).await,
            });
        }
        let DecisionsResponse { answers } = response_json_limited(response).await?;
        pages
            .iter()
            .enumerate()
            .map(|(idx, page)| {
                let key = page_key(idx);
                let relevance = answers.get(&key).and_then(|a| a.noul).ok_or_else(|| {
                    LlmError::UnexpectedShape(format!("JEV gave no score for page {key}"))
                })?;
                Ok(RerankScore {
                    id: page.id.clone(),
                    relevance,
                })
            })
            .collect()
    }
}

#[async_trait]
impl Reranker for HostedJevReranker {
    fn name(&self) -> &'static str {
        "jev-hosted"
    }

    fn model(&self) -> &str {
        MODEL
    }

    fn page_text_budget(&self) -> Option<usize> {
        Some(TEXT_BUDGET_BYTES)
    }

    async fn rerank(
        &self,
        query: &str,
        candidates: &[RerankCandidate],
    ) -> LlmResult<Vec<RerankScore>> {
        let batches = candidates
            .chunks(PAGES_PER_REQUEST)
            .map(|pages| self.score_batch(query, pages));
        Ok(try_join_all(batches).await?.concat())
    }
}

/// Name of a page within one request. Page ids never leave the machine.
fn page_key(idx: usize) -> String {
    format!("P{}", idx + 1)
}

#[derive(Serialize)]
struct DecisionsRequest {
    model: &'static str,
    state: String,
    questions: BTreeMap<String, Question>,
    provider: Routing,
}

#[derive(Serialize)]
struct Question {
    /// `noul` is JEV's yes/no question, answered with a probability.
    #[serde(rename = "type")]
    kind: &'static str,
    instructions: String,
}

/// OpenRouter refuses the request instead of routing it to an endpoint that
/// stores or trains on prompts.
#[derive(Serialize)]
struct Routing {
    zdr: bool,
    data_collection: &'static str,
}

impl DecisionsRequest {
    fn new(query: &str, pages: &[RerankCandidate]) -> Self {
        let query = truncate_prompt_value(query, QUERY_BUDGET_BYTES);
        let mut state = format!("Question: {query}\n\nPages:");
        let mut questions = BTreeMap::new();
        for (idx, page) in pages.iter().enumerate() {
            let key = page_key(idx);
            let title = truncate_prompt_value(&page.title, TITLE_BUDGET_BYTES);
            let text = truncate_prompt_value(&page.snippet, TEXT_BUDGET_BYTES);
            state.push_str(&format!("\n<page id=\"{key}\">\n{title}\n{text}\n</page>"));
            let instructions =
                format!("Page {key} contains information needed to answer the question.");
            questions.insert(
                key,
                Question {
                    kind: "noul",
                    instructions,
                },
            );
        }
        Self {
            model: MODEL,
            state,
            questions,
            provider: Routing {
                zdr: true,
                data_collection: "deny",
            },
        }
    }
}

#[derive(Deserialize)]
struct DecisionsResponse {
    answers: HashMap<String, Answer>,
}

#[derive(Deserialize)]
struct Answer {
    /// Absent when the model refused the question.
    noul: Option<f32>,
}
