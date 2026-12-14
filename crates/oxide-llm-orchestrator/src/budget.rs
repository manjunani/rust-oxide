//! Budget + rate-limit guard for [`LlmClient`].
//!
//! Wrap any concrete client in [`BudgetGuard`] to enforce three orthogonal
//! caps:
//!
//! * **Dollars.** Each completion contributes a cost calculated from
//!   the configured [`Pricing`] table and its token usage.
//! * **Tokens.** Hard cap on cumulative prompt + completion tokens.
//! * **Requests-per-minute.** Sliding 60-second window.
//!
//! The guard fails closed:
//!
//! * **Streaming calls are counted.** The stream returned by
//!   `complete_stream` records its usage when it ends or is dropped,
//!   whichever comes first. It uses the provider-reported usage when the
//!   client supplies it (see
//!   [`LlmClient::complete_stream_metered`]) and an estimate otherwise.
//! * **Missing usage is estimated**, for streaming and non-streaming calls,
//!   as one token per [`ESTIMATE_CHARS_PER_TOKEN`] characters of request and
//!   reply text, rounded up. This leans high for ordinary text.
//! * **Unknown models are refused when a dollar cap is set.** If
//!   [`BudgetCaps::max_dollars`] is `Some` and the requested model has no
//!   entry in [`Pricing`], the call is rejected before it is sent, because
//!   its cost could not be counted. Cost is priced at the model the provider
//!   reports, or at the requested model's rate if the reported name is not in
//!   the table (routers and dated snapshots rename models).
//!
//! Caps are checked before each call, so one call can overshoot a cap; the
//! next call is then refused. A stream's cost is recorded only once it ends
//! or is dropped.
//!
//! The guard is built around the [`LlmClient`] trait, so it composes with the
//! [`OpenAiClient`](crate::client::OpenAiClient), the
//! [`AnthropicClient`](crate::anthropic::AnthropicClient), the
//! [`MockLlmClient`](crate::client::MockLlmClient), or any future
//! implementation without churn.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::Stream;

use crate::client::{
    ChatRequest, ChatResponse, CompletionStream, LlmClient, MeteredStream, Usage, UsageHandle,
};
use crate::error::{LlmError, Result};

/// Characters counted as one token when the provider reports no usage.
/// Real tokenisers average about four characters per token on English text,
/// so three overestimates on purpose.
pub const ESTIMATE_CHARS_PER_TOKEN: usize = 3;

/// Per-model pricing in US dollars per million tokens. Add entries for
/// every model the budget guard should track. With a dollar cap set, calls
/// to a model that has no entry are refused.
#[derive(Debug, Clone, Default)]
pub struct Pricing {
    rates: std::collections::HashMap<String, ModelRate>,
}

/// Per-million-token input + output rate.
#[derive(Debug, Clone, Copy)]
pub struct ModelRate {
    /// USD per 1M prompt tokens.
    pub input_per_million: f64,
    /// USD per 1M completion tokens.
    pub output_per_million: f64,
}

impl Pricing {
    /// Empty pricing table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Builder helper.
    #[must_use]
    pub fn with_model(
        mut self,
        model: impl Into<String>,
        input_per_million: f64,
        output_per_million: f64,
    ) -> Self {
        self.rates.insert(
            model.into(),
            ModelRate {
                input_per_million,
                output_per_million,
            },
        );
        self
    }

    /// Add Anthropic's list prices for the current Claude models, in USD per
    /// million tokens, as published at
    /// `https://platform.claude.com/docs/en/about-claude/pricing` on
    /// 2026-12-12. Prices change: check that page, and override any entry
    /// with [`Self::with_model`].
    ///
    /// | model | input | output |
    /// |---|---|---|
    /// | `claude-fable-5-2` | 8.00 | 40.00 |
    /// | `claude-opus-5-5` | 4.00 | 20.00 |
    /// | `claude-sonnet-5-5` | 2.00 | 10.00 |
    /// | `claude-haiku-5-5` | 0.50 | 2.50 |
    ///
    /// `claude-haiku-5-5` costs 0.10 / 0.50 for prompts up to 100,000 tokens
    /// and 0.50 / 2.50 above that. One rate per model fits here, so the
    /// table holds the higher one and the guard counts high for short
    /// prompts. Batch, fast-mode, data-residency and cloud-platform prices
    /// differ and are not covered.
    #[must_use]
    pub fn with_claude_models(self) -> Self {
        self.with_model("claude-fable-5-2", 8.0, 40.0)
            .with_model("claude-opus-5-5", 4.0, 20.0)
            .with_model("claude-sonnet-5-5", 2.0, 10.0)
            .with_model("claude-haiku-5-5", 0.5, 2.5)
    }

    /// Cost of `usage`, priced at `model`'s rate or else at `fallback_model`'s.
    fn cost(&self, model: &str, fallback_model: &str, usage: &Usage) -> Option<f64> {
        let rate = self
            .rates
            .get(model)
            .or_else(|| self.rates.get(fallback_model))?;
        let prompt = usage.prompt_tokens as f64 * rate.input_per_million / 1_000_000.0;
        let completion = usage.completion_tokens as f64 * rate.output_per_million / 1_000_000.0;
        Some(prompt + completion)
    }
}

/// Caps applied by [`BudgetGuard`]. Any field left as `None` means "no cap".
#[derive(Debug, Clone, Default)]
pub struct BudgetCaps {
    /// Maximum cumulative dollars (USD) across all calls. When set, every
    /// model called must have a rate in [`Pricing`].
    pub max_dollars: Option<f64>,
    /// Maximum cumulative prompt+completion tokens.
    pub max_tokens: Option<u64>,
    /// Maximum requests within the trailing 60 seconds.
    pub max_rpm: Option<u32>,
}

/// Running counters owned by the guard.
#[derive(Debug, Clone, Default)]
pub struct BudgetState {
    /// Dollars spent so far.
    pub dollars_spent: f64,
    /// Tokens spent so far.
    pub tokens_spent: u64,
    /// Total request count.
    pub requests: u64,
    /// Total responses that were rejected pre-flight.
    pub rejected: u64,
}

struct GuardInner {
    caps: BudgetCaps,
    pricing: Pricing,
    state: BudgetState,
    request_window: VecDeque<Instant>,
}

/// [`LlmClient`] wrapper that enforces budgets before delegating to an inner
/// client. Cheaply cloneable.
#[derive(Clone)]
pub struct BudgetGuard {
    inner_client: Arc<dyn LlmClient>,
    // A std mutex (never held across an await) so a dropped stream can settle
    // its cost from `Drop`.
    inner: Arc<Mutex<GuardInner>>,
}

/// Tokens for `chars` characters at [`ESTIMATE_CHARS_PER_TOKEN`], rounded up.
fn estimate_tokens(chars: usize) -> u32 {
    u32::try_from(chars.div_ceil(ESTIMATE_CHARS_PER_TOKEN)).unwrap_or(u32::MAX)
}

fn estimate_usage(prompt_chars: usize, completion_chars: usize) -> Usage {
    let prompt_tokens = estimate_tokens(prompt_chars);
    let completion_tokens = estimate_tokens(completion_chars);
    Usage {
        prompt_tokens,
        completion_tokens,
        total_tokens: prompt_tokens.saturating_add(completion_tokens),
    }
}

/// Characters the request sends: message bodies plus tool definitions.
fn prompt_chars(request: &ChatRequest) -> usize {
    let messages: usize = request
        .messages
        .iter()
        .map(|m| m.content.chars().count())
        .sum();
    let tools: usize = request
        .tools
        .iter()
        .map(|t| t.name.len() + t.description.len() + t.parameters.to_string().len())
        .sum();
    messages + tools
}

impl BudgetGuard {
    /// Build a guard.
    pub fn new(client: Arc<dyn LlmClient>, caps: BudgetCaps, pricing: Pricing) -> Self {
        Self {
            inner_client: client,
            inner: Arc::new(Mutex::new(GuardInner {
                caps,
                pricing,
                state: BudgetState::default(),
                request_window: VecDeque::new(),
            })),
        }
    }

    /// Snapshot of the running state.
    pub async fn state(&self) -> BudgetState {
        self.inner.lock().unwrap().state.clone()
    }

    /// Pre-flight check + RPM bookkeeping. Returns `Err(BudgetExceeded)`
    /// if any cap is already past or the call could not be priced, otherwise
    /// records the request timestamp.
    fn check_in(&self, model: &str) -> Result<()> {
        let mut guard = self.inner.lock().unwrap();

        // Trim window.
        let cutoff = Instant::now() - Duration::from_secs(60);
        while let Some(front) = guard.request_window.front() {
            if *front < cutoff {
                guard.request_window.pop_front();
            } else {
                break;
            }
        }

        if let Some(cap) = guard.caps.max_rpm {
            if guard.request_window.len() as u32 >= cap {
                guard.state.rejected += 1;
                return Err(LlmError::Other(anyhow::anyhow!(
                    "budget exceeded: rpm cap {} reached",
                    cap
                )));
            }
        }
        if let Some(cap) = guard.caps.max_dollars {
            if guard.state.dollars_spent >= cap {
                guard.state.rejected += 1;
                return Err(LlmError::Other(anyhow::anyhow!(
                    "budget exceeded (dollars): ${:.4} >= ${:.4} cap",
                    guard.state.dollars_spent,
                    cap
                )));
            }
            if !guard.pricing.rates.contains_key(model) {
                guard.state.rejected += 1;
                return Err(LlmError::Other(anyhow::anyhow!(
                    "budget guard: model `{model}` has no price in the pricing table, so its \
                     cost cannot be counted against the dollars cap; add it with \
                     Pricing::with_model"
                )));
            }
        }
        if let Some(cap) = guard.caps.max_tokens {
            if guard.state.tokens_spent >= cap {
                guard.state.rejected += 1;
                return Err(LlmError::Other(anyhow::anyhow!(
                    "budget exceeded: {} >= {} tokens",
                    guard.state.tokens_spent,
                    cap
                )));
            }
        }

        guard.request_window.push_back(Instant::now());
        guard.state.requests += 1;
        Ok(())
    }

    /// Post-flight bookkeeping — increment dollar / token counters.
    /// `model` is the model the provider reported, `requested_model` the one
    /// asked for (used for the price when the reported name is unknown).
    fn check_out(&self, model: &str, requested_model: &str, usage: &Usage) {
        let mut guard = self.inner.lock().unwrap();
        let total = usage
            .total_tokens
            .max(usage.prompt_tokens.saturating_add(usage.completion_tokens));
        guard.state.tokens_spent += u64::from(total);
        if let Some(cost) = guard.pricing.cost(model, requested_model, usage) {
            guard.state.dollars_spent += cost;
        }
    }
}

#[async_trait]
impl LlmClient for BudgetGuard {
    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse> {
        self.check_in(&request.model)?;
        let requested_model = request.model.clone();
        let prompt_chars = prompt_chars(&request);
        let response = self.inner_client.complete(request).await?;
        let usage = response.usage.unwrap_or_else(|| {
            let reply_chars = response.content.chars().count()
                + response
                    .tool_calls
                    .iter()
                    .map(|t| t.name.len() + t.arguments.len())
                    .sum::<usize>();
            tracing::warn!(
                target: "oxide_llm_orchestrator::budget",
                model = %response.model,
                "provider returned no usage info; charging an estimate"
            );
            estimate_usage(prompt_chars, reply_chars)
        });
        self.check_out(&response.model, &requested_model, &usage);
        Ok(response)
    }

    async fn complete_stream(&self, request: ChatRequest) -> Result<CompletionStream> {
        Ok(self.complete_stream_metered(request).await?.stream)
    }

    async fn complete_stream_metered(&self, request: ChatRequest) -> Result<MeteredStream> {
        self.check_in(&request.model)?;
        let model = request.model.clone();
        let prompt_chars = prompt_chars(&request);
        let MeteredStream { stream, usage } =
            self.inner_client.complete_stream_metered(request).await?;
        let counted = CountedStream {
            inner: stream,
            guard: self.clone(),
            model,
            prompt_chars,
            completion_chars: 0,
            usage: usage.clone(),
            settled: false,
        };
        Ok(MeteredStream {
            stream: Box::pin(counted),
            usage,
        })
    }
}

/// Stream wrapper that charges the guard exactly once: when the inner stream
/// ends, or when the wrapper is dropped before that.
struct CountedStream {
    inner: CompletionStream,
    guard: BudgetGuard,
    model: String,
    prompt_chars: usize,
    completion_chars: usize,
    usage: UsageHandle,
    settled: bool,
}

impl CountedStream {
    fn settle(&mut self) {
        if self.settled {
            return;
        }
        self.settled = true;
        let usage = self
            .usage
            .get()
            .unwrap_or_else(|| estimate_usage(self.prompt_chars, self.completion_chars));
        self.guard.check_out(&self.model, &self.model, &usage);
    }
}

impl Stream for CountedStream {
    type Item = Result<String>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        if this.settled {
            return Poll::Ready(None);
        }
        let item = this.inner.as_mut().poll_next(cx);
        match &item {
            Poll::Ready(Some(Ok(chunk))) => this.completion_chars += chunk.chars().count(),
            Poll::Ready(None) => this.settle(),
            _ => {}
        }
        item
    }
}

impl Drop for CountedStream {
    fn drop(&mut self) {
        self.settle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{ChatResponse, MockLlmClient};

    fn mk_response(content: &str, total_tokens: u32) -> ChatResponse {
        ChatResponse {
            content: content.into(),
            tool_calls: Vec::new(),
            model: "test-model".into(),
            usage: Some(Usage {
                prompt_tokens: total_tokens / 2,
                completion_tokens: total_tokens - (total_tokens / 2),
                total_tokens,
            }),
        }
    }

    #[tokio::test]
    async fn dollars_cap_rejects_after_threshold() {
        let mock: Arc<dyn LlmClient> = Arc::new(MockLlmClient::new(vec![
            mk_response("a", 1_000_000),
            mk_response("b", 1_000_000),
        ]));
        let guard = BudgetGuard::new(
            mock,
            BudgetCaps {
                max_dollars: Some(2.0),
                ..Default::default()
            },
            Pricing::new().with_model("test-model", 1.0, 1.0),
        );
        // 1M tokens × $1/1M = $1 per call → first OK, second still under,
        // third blocked.
        guard
            .complete(ChatRequest::simple("test-model", "x"))
            .await
            .unwrap();
        let state = guard.state().await;
        assert!((state.dollars_spent - 1.0).abs() < 1e-9);
        guard
            .complete(ChatRequest::simple("test-model", "y"))
            .await
            .unwrap();
        let err = guard
            .complete(ChatRequest::simple("test-model", "z"))
            .await
            .unwrap_err();
        assert!(format!("{err}").contains("dollars"));
    }

    #[tokio::test]
    async fn tokens_cap_rejects_after_threshold() {
        let mock: Arc<dyn LlmClient> = Arc::new(MockLlmClient::new(vec![
            mk_response("x", 500),
            mk_response("y", 500),
        ]));
        let guard = BudgetGuard::new(
            mock,
            BudgetCaps {
                max_tokens: Some(800),
                ..Default::default()
            },
            Pricing::new(),
        );
        guard.complete(ChatRequest::simple("m", "a")).await.unwrap();
        guard.complete(ChatRequest::simple("m", "b")).await.unwrap();
        let err = guard
            .complete(ChatRequest::simple("m", "c"))
            .await
            .unwrap_err();
        assert!(format!("{err}").contains("tokens"));
    }

    #[tokio::test]
    async fn rpm_cap_rejects_after_threshold() {
        let mock: Arc<dyn LlmClient> = Arc::new(MockLlmClient::new(vec![
            mk_response("a", 10),
            mk_response("b", 10),
            mk_response("c", 10),
        ]));
        let guard = BudgetGuard::new(
            mock,
            BudgetCaps {
                max_rpm: Some(2),
                ..Default::default()
            },
            Pricing::new(),
        );
        guard.complete(ChatRequest::simple("m", "a")).await.unwrap();
        guard.complete(ChatRequest::simple("m", "b")).await.unwrap();
        let err = guard
            .complete(ChatRequest::simple("m", "c"))
            .await
            .unwrap_err();
        assert!(format!("{err}").contains("rpm"));
        let state = guard.state().await;
        assert_eq!(state.rejected, 1);
    }

    fn no_usage(content: &str, model: &str) -> ChatResponse {
        ChatResponse {
            content: content.into(),
            tool_calls: Vec::new(),
            model: model.into(),
            usage: None,
        }
    }

    /// Streams fixed chunks; optionally reports usage through the handle the
    /// way a provider's final chunk would.
    struct StreamingMock {
        chunks: Vec<&'static str>,
        reported: Option<Usage>,
    }

    #[async_trait]
    impl LlmClient for StreamingMock {
        async fn complete(&self, _request: ChatRequest) -> Result<ChatResponse> {
            Err(LlmError::EmptyCompletion)
        }

        async fn complete_stream(&self, _request: ChatRequest) -> Result<CompletionStream> {
            let chunks: Vec<Result<String>> =
                self.chunks.iter().map(|c| Ok((*c).to_string())).collect();
            Ok(Box::pin(futures::stream::iter(chunks)))
        }

        async fn complete_stream_metered(&self, request: ChatRequest) -> Result<MeteredStream> {
            let usage = UsageHandle::default();
            if let Some(reported) = self.reported {
                usage.set(reported);
            }
            Ok(MeteredStream {
                stream: self.complete_stream(request).await?,
                usage,
            })
        }
    }

    fn streaming_guard(reported: Option<Usage>, caps: BudgetCaps) -> BudgetGuard {
        BudgetGuard::new(
            Arc::new(StreamingMock {
                chunks: vec!["abcdef", "ghi"],
                reported,
            }),
            caps,
            Pricing::new().with_model("m", 1.0, 2.0),
        )
    }

    #[tokio::test]
    async fn streaming_counts_reported_usage() {
        use futures::StreamExt;
        let guard = streaming_guard(
            Some(Usage {
                prompt_tokens: 1_000_000,
                completion_tokens: 500_000,
                total_tokens: 1_500_000,
            }),
            BudgetCaps {
                max_dollars: Some(1.5),
                ..Default::default()
            },
        );
        let stream = guard
            .complete_stream(ChatRequest::simple("m", "hello"))
            .await
            .unwrap();
        // Nothing is charged until the stream has run.
        assert_eq!(guard.state().await.tokens_spent, 0);
        let chunks: Vec<_> = stream.collect().await;
        assert_eq!(chunks.len(), 2);
        let state = guard.state().await;
        assert_eq!(state.tokens_spent, 1_500_000);
        assert!((state.dollars_spent - 2.0).abs() < 1e-9);
        // The dollars cap now trips for streaming callers too.
        let err = guard
            .complete_stream(ChatRequest::simple("m", "again"))
            .await
            .err()
            .unwrap();
        assert!(format!("{err}").contains("dollars"));
    }

    #[tokio::test]
    async fn streaming_without_reported_usage_is_estimated() {
        use futures::StreamExt;
        let guard = streaming_guard(None, BudgetCaps::default());
        let mut stream = guard
            .complete_stream(ChatRequest::simple("m", "123456"))
            .await
            .unwrap();
        while stream.next().await.is_some() {}
        // Polling a finished stream again must not charge twice.
        assert!(stream.next().await.is_none());
        drop(stream);
        let state = guard.state().await;
        // 6 prompt chars -> 2 tokens, 9 reply chars -> 3 tokens.
        assert_eq!(state.tokens_spent, 5);
        assert!((state.dollars_spent - (2.0 * 1.0 + 3.0 * 2.0) / 1e6).abs() < 1e-12);
    }

    #[tokio::test]
    async fn dropped_stream_is_still_charged() {
        use futures::StreamExt;
        let guard = streaming_guard(None, BudgetCaps::default());
        let mut stream = guard
            .complete_stream(ChatRequest::simple("m", "123456"))
            .await
            .unwrap();
        assert_eq!(stream.next().await.unwrap().unwrap(), "abcdef");
        drop(stream);
        // 2 prompt tokens + 2 tokens for the one chunk that was read.
        assert_eq!(guard.state().await.tokens_spent, 4);
    }

    #[tokio::test]
    async fn default_stream_impl_is_counted_through_the_guard() {
        use futures::StreamExt;
        // MockLlmClient has no native streaming and no usage handle.
        let mock: Arc<dyn LlmClient> = Arc::new(MockLlmClient::single("123456789"));
        let guard = BudgetGuard::new(mock, BudgetCaps::default(), Pricing::new());
        let stream = guard
            .complete_stream(ChatRequest::simple("mock", "abc"))
            .await
            .unwrap();
        let _: Vec<_> = stream.collect().await;
        assert_eq!(guard.state().await.tokens_spent, 4);
    }

    #[tokio::test]
    async fn missing_usage_is_estimated_not_free() {
        let mock: Arc<dyn LlmClient> = Arc::new(MockLlmClient::new(vec![no_usage("123456", "m")]));
        let guard = BudgetGuard::new(
            mock,
            BudgetCaps::default(),
            Pricing::new().with_model("m", 3.0, 3.0),
        );
        guard
            .complete(ChatRequest::simple("m", "abc"))
            .await
            .unwrap();
        let state = guard.state().await;
        assert_eq!(state.tokens_spent, 3);
        assert!(state.dollars_spent > 0.0);
    }

    #[tokio::test]
    async fn unknown_model_is_refused_when_a_dollar_cap_is_set() {
        let mock = Arc::new(MockLlmClient::new(vec![mk_response("a", 10)]));
        let guard = BudgetGuard::new(
            mock.clone(),
            BudgetCaps {
                max_dollars: Some(1.0),
                ..Default::default()
            },
            Pricing::new().with_model("priced", 1.0, 1.0),
        );
        let err = guard
            .complete(ChatRequest::simple("unpriced", "x"))
            .await
            .unwrap_err();
        assert!(format!("{err}").contains("no price"), "{err}");
        assert!(guard
            .complete_stream(ChatRequest::simple("unpriced", "x"))
            .await
            .is_err());
        // Refused before the provider was called.
        assert!(mock.calls().is_empty());
        assert_eq!(guard.state().await.rejected, 2);
    }

    #[tokio::test]
    async fn renamed_model_is_priced_at_the_requested_models_rate() {
        // Provider answers as `test-model` although `alias` was requested.
        let mock: Arc<dyn LlmClient> =
            Arc::new(MockLlmClient::new(vec![mk_response("a", 1_000_000)]));
        let guard = BudgetGuard::new(
            mock,
            BudgetCaps {
                max_dollars: Some(10.0),
                ..Default::default()
            },
            Pricing::new().with_model("alias", 2.0, 2.0),
        );
        guard
            .complete(ChatRequest::simple("alias", "x"))
            .await
            .unwrap();
        assert!((guard.state().await.dollars_spent - 2.0).abs() < 1e-9);
    }
}
