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
//! # Reservations
//!
//! Before a call is sent, the guard reserves its worst case under one lock:
//! the prompt estimate (see above) plus [`ChatRequest::max_tokens`], or plus
//! [`DEFAULT_COMPLETION_RESERVE`] when the request sets none (change it with
//! [`BudgetGuard::with_completion_reserve`]), priced at the requested model's
//! rate. The call is refused unless spent + reserved + this reservation fits
//! every cap, so concurrent calls cannot all pass the check and overshoot
//! together. The request also takes its requests-per-minute slot then.
//!
//! When the call ends, its reservation is released and its usage charged:
//!
//! * **Success:** the provider-reported usage, or the estimate above.
//! * **Error:** nothing. [`LlmError`] carries no usage, so there is no
//!   provider figure to charge; the request still counts toward the
//!   requests-per-minute cap. A provider that bills a request it then fails
//!   is undercounted by that request.
//! * **Cancelled** (the caller's future is dropped mid-call, for example by a
//!   timeout): the whole reservation is charged, because the provider may
//!   have run the call and nothing reports what it cost.
//! * **Streams** hold their reservation until they end or are dropped, then
//!   are charged as described above.
//!
//! A call can still exceed its own reservation, when the prompt estimate is
//! low or the provider ignores `max_tokens`; the cap is then overshot by
//! that one call, and later calls are refused.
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

/// Completion tokens reserved for a request that sets no
/// [`ChatRequest::max_tokens`]. Matches the `max_tokens` the
/// [`AnthropicClient`](crate::anthropic::AnthropicClient) sends by default.
pub const DEFAULT_COMPLETION_RESERVE: u32 = crate::anthropic::DEFAULT_MAX_TOKENS;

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
    /// Worst-case dollars reserved by calls still in flight.
    pub dollars_reserved: f64,
    /// Worst-case tokens reserved by calls still in flight.
    pub tokens_reserved: u64,
}

struct GuardInner {
    caps: BudgetCaps,
    pricing: Pricing,
    state: BudgetState,
    request_window: VecDeque<Instant>,
    completion_reserve: u32,
    in_flight: u64,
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
                completion_reserve: DEFAULT_COMPLETION_RESERVE,
                in_flight: 0,
            })),
        }
    }

    /// Completion tokens to reserve for requests that set no
    /// [`ChatRequest::max_tokens`] (default [`DEFAULT_COMPLETION_RESERVE`]).
    /// Set it to the provider's default output limit.
    #[must_use]
    pub fn with_completion_reserve(self, tokens: u32) -> Self {
        self.inner.lock().unwrap().completion_reserve = tokens;
        self
    }

    /// Snapshot of the running state.
    pub async fn state(&self) -> BudgetState {
        self.inner.lock().unwrap().state.clone()
    }

    /// Pre-flight check. Under one lock: trims the RPM window, checks every
    /// cap against spent + reserved + this call's worst case, and, if all
    /// fit, records the request timestamp and adds the worst case to the
    /// reserved totals. Returns `Err` if any cap would be exceeded or the
    /// call could not be priced.
    fn reserve(&self, request: &ChatRequest, prompt_chars: usize) -> Result<Reservation> {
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

        let prompt_tokens = estimate_tokens(prompt_chars);
        let completion_tokens = request.max_tokens.unwrap_or(guard.completion_reserve);
        let worst = Usage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens.saturating_add(completion_tokens),
        };
        let tokens = u64::from(prompt_tokens) + u64::from(completion_tokens);
        let dollars = guard
            .pricing
            .cost(&request.model, &request.model, &worst)
            .unwrap_or(0.0);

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
            if !guard.pricing.rates.contains_key(&request.model) {
                guard.state.rejected += 1;
                return Err(LlmError::Other(anyhow::anyhow!(
                    "budget guard: model `{}` has no price in the pricing table, so its \
                     cost cannot be counted against the dollars cap; add it with \
                     Pricing::with_model",
                    request.model
                )));
            }
            let committed = guard.state.dollars_spent + guard.state.dollars_reserved;
            if committed + dollars > cap {
                guard.state.rejected += 1;
                return Err(LlmError::Other(anyhow::anyhow!(
                    "budget exceeded (dollars): ${:.4} spent + ${:.4} reserved + ${:.4} for \
                     this call > ${:.4} cap",
                    guard.state.dollars_spent,
                    guard.state.dollars_reserved,
                    dollars,
                    cap
                )));
            }
        }
        if let Some(cap) = guard.caps.max_tokens {
            let committed = guard.state.tokens_spent + guard.state.tokens_reserved;
            if committed.saturating_add(tokens) > cap {
                guard.state.rejected += 1;
                return Err(LlmError::Other(anyhow::anyhow!(
                    "budget exceeded: {} spent + {} reserved + {} for this call > {} tokens",
                    guard.state.tokens_spent,
                    guard.state.tokens_reserved,
                    tokens,
                    cap
                )));
            }
        }

        guard.request_window.push_back(Instant::now());
        guard.state.requests += 1;
        guard.state.tokens_reserved += tokens;
        guard.state.dollars_reserved += dollars;
        guard.in_flight += 1;
        Ok(Reservation {
            inner: self.inner.clone(),
            tokens,
            dollars,
            settled: false,
        })
    }
}

/// One call's worst case, held from [`BudgetGuard::reserve`] until the call
/// ends. Settles exactly once; dropped unsettled (the call was cancelled),
/// it charges the whole reservation.
struct Reservation {
    inner: Arc<Mutex<GuardInner>>,
    tokens: u64,
    dollars: f64,
    settled: bool,
}

impl Reservation {
    /// Release the reservation and charge `usage`. `model` is the model the
    /// provider reported, `requested_model` the one asked for (used for the
    /// price when the reported name is unknown).
    fn charge(&mut self, model: &str, requested_model: &str, usage: &Usage) {
        self.settle(|inner| {
            let total = usage
                .total_tokens
                .max(usage.prompt_tokens.saturating_add(usage.completion_tokens));
            inner.state.tokens_spent += u64::from(total);
            if let Some(cost) = inner.pricing.cost(model, requested_model, usage) {
                inner.state.dollars_spent += cost;
            }
        });
    }

    /// Release the reservation and charge nothing (the call failed).
    fn release(&mut self) {
        self.settle(|_| {});
    }

    fn settle(&mut self, charge: impl FnOnce(&mut GuardInner)) {
        if self.settled {
            return;
        }
        self.settled = true;
        // Never panic in `Drop`: recover the state from a poisoned lock.
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.in_flight = inner.in_flight.saturating_sub(1);
        if inner.in_flight == 0 {
            // Clear float rounding left by adding and subtracting.
            inner.state.tokens_reserved = 0;
            inner.state.dollars_reserved = 0.0;
        } else {
            inner.state.tokens_reserved = inner.state.tokens_reserved.saturating_sub(self.tokens);
            inner.state.dollars_reserved = (inner.state.dollars_reserved - self.dollars).max(0.0);
        }
        charge(&mut inner);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let (tokens, dollars) = (self.tokens, self.dollars);
        self.settle(|inner| {
            inner.state.tokens_spent += tokens;
            inner.state.dollars_spent += dollars;
        });
    }
}

#[async_trait]
impl LlmClient for BudgetGuard {
    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse> {
        let prompt_chars = prompt_chars(&request);
        let mut reservation = self.reserve(&request, prompt_chars)?;
        let requested_model = request.model.clone();
        let response = match self.inner_client.complete(request).await {
            Ok(response) => response,
            Err(e) => {
                reservation.release();
                return Err(e);
            }
        };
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
        reservation.charge(&response.model, &requested_model, &usage);
        Ok(response)
    }

    async fn complete_stream(&self, request: ChatRequest) -> Result<CompletionStream> {
        Ok(self.complete_stream_metered(request).await?.stream)
    }

    async fn complete_stream_metered(&self, request: ChatRequest) -> Result<MeteredStream> {
        let prompt_chars = prompt_chars(&request);
        let mut reservation = self.reserve(&request, prompt_chars)?;
        let model = request.model.clone();
        let MeteredStream { stream, usage } =
            match self.inner_client.complete_stream_metered(request).await {
                Ok(metered) => metered,
                Err(e) => {
                    reservation.release();
                    return Err(e);
                }
            };
        let counted = CountedStream {
            inner: stream,
            reservation,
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

/// Stream wrapper that holds the call's reservation and charges the guard
/// exactly once: when the inner stream ends, or when the wrapper is dropped
/// before that.
struct CountedStream {
    inner: CompletionStream,
    reservation: Reservation,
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
        self.reservation.charge(&self.model, &self.model, &usage);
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
        // Each call reserves 1 prompt + 100 completion tokens and is
        // charged the 500 the mock reports.
        guard.complete(req("m", "a", 100)).await.unwrap();
        guard.complete(req("m", "b", 100)).await.unwrap();
        let err = guard.complete(req("m", "c", 100)).await.unwrap_err();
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

    fn req(model: &str, text: &str, max_tokens: u32) -> ChatRequest {
        ChatRequest {
            max_tokens: Some(max_tokens),
            ..ChatRequest::simple(model, text)
        }
    }

    /// Takes `delay` to answer with fixed usage; a prompt of `fail` waits for
    /// `release` and then fails.
    struct SlowMock {
        delay: Duration,
        usage: Usage,
        calls: std::sync::atomic::AtomicUsize,
        release: tokio::sync::Notify,
    }

    impl SlowMock {
        fn new(delay: Duration, usage: Usage) -> Arc<Self> {
            Arc::new(Self {
                delay,
                usage,
                calls: std::sync::atomic::AtomicUsize::new(0),
                release: tokio::sync::Notify::new(),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl LlmClient for SlowMock {
        async fn complete(&self, request: ChatRequest) -> Result<ChatResponse> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if request.messages[0].content == "fail" {
                self.release.notified().await;
                return Err(LlmError::Provider {
                    status: 500,
                    body: "overloaded".into(),
                });
            }
            tokio::time::sleep(self.delay).await;
            Ok(ChatResponse {
                content: "ok".into(),
                tool_calls: Vec::new(),
                model: request.model,
                usage: Some(self.usage),
            })
        }
    }

    /// 1 prompt token (`x` estimates to 1) + 99 completion tokens: 100 tokens,
    /// the same as the reservation for `req("m", "x", 99)`.
    const HUNDRED: Usage = Usage {
        prompt_tokens: 1,
        completion_tokens: 99,
        total_tokens: 100,
    };

    async fn run_concurrently(guard: &BudgetGuard, n: usize) -> usize {
        let calls = (0..n).map(|_| guard.complete(req("m", "x", 99)));
        futures::future::join_all(calls)
            .await
            .into_iter()
            .filter(|r| r.is_ok())
            .count()
    }

    #[tokio::test]
    async fn concurrent_calls_cannot_overshoot_the_dollar_cap() {
        let mock = SlowMock::new(Duration::from_millis(20), HUNDRED);
        // $10,000 per million tokens: 100 tokens cost exactly $1, so $5
        // allows five calls.
        let guard = BudgetGuard::new(
            mock.clone(),
            BudgetCaps {
                max_dollars: Some(5.0),
                ..Default::default()
            },
            Pricing::new().with_model("m", 10_000.0, 10_000.0),
        );
        let ok = run_concurrently(&guard, 20).await;
        let state = guard.state().await;
        assert!(ok <= 5, "{ok} calls succeeded");
        assert_eq!(ok, 5);
        assert_eq!(mock.calls(), 5);
        assert!(state.dollars_spent <= 5.0, "spent {}", state.dollars_spent);
        assert_eq!(state.rejected, 15);
    }

    #[tokio::test]
    async fn concurrent_calls_cannot_overshoot_the_token_cap() {
        let mock = SlowMock::new(Duration::from_millis(20), HUNDRED);
        let guard = BudgetGuard::new(
            mock.clone(),
            BudgetCaps {
                max_tokens: Some(500),
                ..Default::default()
            },
            Pricing::new(),
        );
        let ok = run_concurrently(&guard, 20).await;
        let state = guard.state().await;
        assert!(ok <= 5, "{ok} calls succeeded");
        assert_eq!(mock.calls(), ok);
        assert!(state.tokens_spent <= 500, "spent {}", state.tokens_spent);
    }

    #[tokio::test]
    async fn rpm_cap_holds_under_concurrency() {
        let mock = SlowMock::new(Duration::from_millis(20), HUNDRED);
        let guard = BudgetGuard::new(
            mock.clone(),
            BudgetCaps {
                max_rpm: Some(5),
                ..Default::default()
            },
            Pricing::new(),
        );
        let ok = run_concurrently(&guard, 20).await;
        assert_eq!(ok, 5);
        assert_eq!(mock.calls(), 5);
        let state = guard.state().await;
        assert_eq!(state.requests, 5);
        assert_eq!(state.rejected, 15);
    }

    #[tokio::test]
    async fn failing_call_releases_its_reservation() {
        let mock = SlowMock::new(Duration::ZERO, HUNDRED);
        // Room for one 100-token reservation at a time.
        let guard = BudgetGuard::new(
            mock.clone(),
            BudgetCaps {
                max_tokens: Some(150),
                ..Default::default()
            },
            Pricing::new(),
        );
        let failing = tokio::spawn({
            let guard = guard.clone();
            async move { guard.complete(req("m", "fail", 99)).await }
        });
        while mock.calls() == 0 {
            tokio::task::yield_now().await;
        }
        // While the first call holds its reservation, a second one is refused.
        let err = guard.complete(req("m", "x", 99)).await.unwrap_err();
        assert!(format!("{err}").contains("tokens"), "{err}");
        mock.release.notify_one();
        let failed = failing.await.unwrap().unwrap_err();
        assert!(matches!(failed, LlmError::Provider { status: 500, .. }));
        // The failure released the reservation and charged nothing.
        assert_eq!(guard.state().await.tokens_spent, 0);
        guard.complete(req("m", "x", 99)).await.unwrap();
        assert_eq!(guard.state().await.tokens_spent, 100);
    }

    #[tokio::test]
    async fn cancelled_call_is_charged_its_reservation() {
        let mock = SlowMock::new(Duration::from_secs(60), HUNDRED);
        let guard = BudgetGuard::new(mock, BudgetCaps::default(), Pricing::new());
        let call = guard.complete(req("m", "x", 99));
        assert!(tokio::time::timeout(Duration::from_millis(10), call)
            .await
            .is_err());
        // The provider may have run it, so the worst case is kept as spent.
        assert_eq!(guard.state().await.tokens_spent, 100);
    }

    #[tokio::test]
    async fn open_stream_holds_its_reservation() {
        let guard = streaming_guard(
            None,
            BudgetCaps {
                max_tokens: Some(20),
                ..Default::default()
            },
        );
        // "123456" estimates to 2 prompt tokens; + 10 = 12 reserved.
        let first = guard.complete_stream(req("m", "123456", 10)).await.unwrap();
        let second = guard.complete_stream(req("m", "123456", 10)).await;
        assert!(format!("{}", second.err().unwrap()).contains("tokens"));
        // Dropped unread: charged 2 prompt tokens, reservation released.
        assert_eq!(guard.state().await.tokens_reserved, 12);
        drop(first);
        let state = guard.state().await;
        assert_eq!(state.tokens_spent, 2);
        assert_eq!(state.tokens_reserved, 0);
        let third = guard.complete_stream(req("m", "123456", 10)).await;
        assert!(third.is_ok());
    }
}
