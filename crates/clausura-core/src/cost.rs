//! Per-invocation USD accounting. One lock protects
//! both ceilings. Never hold it while waiting for a provider or another shard.
use crate::pricing::{self, Quote, Rates};
use crate::types::{
    ChatResponse, IncompleteReason, Message, ModelPrice, ProviderError, ShardingMode, TaskContract,
    ToolDef, Usage, VendorConfig,
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

// A microdollar per million tokens is one picodollar per token. Convert at
// the boundary so repeated small charges and exact fits are deterministic.
const USD: f64 = 1e12;
const RATE: f64 = 1e6;

// Normalize floating-point noise around an integer, then round in the
// conservative direction for inputs finer than the supported precision.
fn scaled(value: f64, scale: f64) -> f64 {
    let v = value * scale;
    if (v - v.round()).abs() <= f64::EPSILON * v {
        v.round()
    } else {
        v
    }
}

fn cap_units(usd: f64) -> u128 {
    scaled(usd, USD).floor() as u128
}

fn token_price(rate: f64) -> u128 {
    scaled(rate, RATE).ceil() as u128
}

fn valid(value: f64, scale: f64) -> bool {
    value.is_finite() && value * scale >= 1.0 && value * scale < u64::MAX as f64
}

pub(crate) fn validate(task: &TaskContract) -> Result<(), String> {
    let sh = task.sharding.as_ref();
    for (field, value) in [
        ("task.max_cost_usd", task.max_cost_usd),
        (
            "task.sharding.max_total_cost_usd",
            sh.and_then(|s| s.max_total_cost_usd),
        ),
        (
            "task.sharding.per_shard.max_cost_usd",
            sh.and_then(|s| s.per_shard.max_cost_usd),
        ),
    ] {
        if value.is_some_and(|v| !valid(v, USD)) {
            return Err(format!(
                "{field} must be a finite positive USD amount in range"
            ));
        }
    }
    for (model, price) in &task.pricing {
        if model.trim().is_empty()
            || !valid(price.input_per_million, RATE)
            || !valid(price.output_per_million, RATE)
        {
            return Err(format!("task.pricing[{model:?}] requires finite positive input_per_million and output_per_million rates"));
        }
    }
    if !pricing::configured(task)?.is_empty() && task.max_output_tokens == Some(0) {
        return Err("task.max_output_tokens must be positive".into());
    }
    Ok(())
}

#[derive(Default)]
struct Account {
    spent: u128,
    held: u128,
    stopped: Option<IncompleteReason>,
}

#[derive(Default)]
struct Accounts {
    run: Account,
    shards: HashMap<usize, Account>,
}

struct Shared {
    accounts: Mutex<Accounts>,
    changed: Notify,
    total: Option<u128>,
    per_shard: Option<u128>,
    prices: BTreeMap<String, ModelPrice>,
    max_output: u32,
}

#[derive(Clone)]
pub(crate) struct Budget {
    shared: Arc<Shared>,
    shard: Option<usize>,
    provider: Option<&'static str>,
    // A request too large for the balance only ends this attempt. Smaller
    // siblings or a bisected retry may still fit the same shared accounts.
    denied: Arc<AtomicBool>,
}

// Request-scoped, including provider retries. Each concurrent future gets
// its own output ceiling without mutating the shared HTTP client.
tokio::task_local! {
    pub(crate) static ACTIVE_REQUEST: Request;
}

// The HTTP parser can see cache counters and gateway charges that are not
// part of the public, provider-independent Usage structure. Keep those data
// together with the reservation, scoped to only this future.
pub(crate) struct Request {
    budget: Budget,
    quote: Quote,
    estimate: u64,
    held: u128,
    output: u32,
    sent: Cell<DateTime<Utc>>,
    charge: Cell<Option<u128>>,
}

fn estimated_input(tokens: u64, rates: Rates) -> u128 {
    // The Messages client can request 5-minute cache writes. It never sets
    // the optional 1-hour cache TTL.
    let rate = rates
        .input
        .max(rates.write.unwrap_or(0.0))
        .max(rates.read.unwrap_or(0.0));
    tokens as u128 * token_price(rate)
}

impl Request {
    fn new(budget: Budget, quote: Quote, estimate: u64, held: u128, output: u32) -> Self {
        Self {
            budget,
            quote,
            estimate,
            held,
            output,
            sent: Cell::new(Utc::now()),
            charge: Cell::new(None),
        }
    }

    // A worker can cross a peak or price change while waiting for credit
    // or after a 429. Recheck the reserved amount at each dispatch.
    fn limit(&self, body: &mut Value, now: DateTime<Utc>) -> Result<(), ProviderError> {
        if let Some(reason) = self.budget.exhausted() {
            return Err(cost_error(reason));
        }
        let rates = self.quote.rates(self.estimate, now);
        let available = self
            .held
            .saturating_sub(estimated_input(self.estimate, rates));
        let affordable = (available / token_price(rates.output)).min(self.output as u128) as u64;
        let ceiling = body["max_tokens"]
            .as_u64()
            .or_else(|| body["max_completion_tokens"].as_u64())
            .map_or(affordable, |max| max.min(affordable));
        if ceiling == 0 {
            return Err(ProviderError::CostCap);
        }
        self.sent.set(now);
        if self.budget.provider == Some("openai") {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("max_tokens");
            }
            body["max_completion_tokens"] = ceiling.into();
        } else {
            body["max_tokens"] = ceiling.into();
        }
        if matches!(self.quote, Quote::Bundled("openrouter", _)) {
            // max_price uses USD per million tokens. Its "request" field
            // limits fixed request fees, not the total price of a turn.
            body["provider"]["max_price"] = serde_json::json!({
                "prompt": rates.input, "completion": rates.output, "request": 0
            });
        }
        Ok(())
    }

    pub(crate) fn record(&self, usage: &Usage, raw: &Value) -> Result<(), ProviderError> {
        self.charge
            .set(Some(bill(self.quote, usage, raw, self.sent.get())?));
        Ok(())
    }
}

fn counter(raw: &Value, key: &str) -> Result<Option<u64>, ProviderError> {
    raw.get(key)
        .map(|v| v.as_u64().ok_or(ProviderError::CostUnknown))
        .transpose()
}

fn bill(
    quote: Quote,
    usage: &Usage,
    raw: &Value,
    sent: DateTime<Utc>,
) -> Result<u128, ProviderError> {
    if usage.input_tokens == 0 && usage.output_tokens == 0 {
        return Err(ProviderError::CostUnknown);
    }
    let rates = quote.rates(usage.input_tokens, sent);
    let (read, write, hour) = match quote {
        Quote::Manual(_) => (0, 0, 0),
        Quote::Bundled("openrouter", _) => {
            // BYOK may bill the customer separately at an unknown upstream rate.
            if raw
                .get("is_byok")
                .is_some_and(|v| v.as_bool() != Some(false))
            {
                return Err(ProviderError::CostUnknown);
            }
            let cost = raw["cost"]
                .as_f64()
                .filter(|&v| v.is_finite() && v >= 0.0 && v * USD < u64::MAX as f64)
                .ok_or(ProviderError::CostUnknown)?;
            return Ok(scaled(cost, USD).ceil() as u128);
        }
        Quote::Bundled("anthropic", _) => {
            let read = counter(raw, "cache_read_input_tokens")?.unwrap_or(0);
            let writes = counter(raw, "cache_creation_input_tokens")?.unwrap_or(0);
            let split = &raw["cache_creation"];
            let hour = counter(split, "ephemeral_1h_input_tokens")?.unwrap_or(0);
            let short = writes.checked_sub(hour).ok_or(ProviderError::CostUnknown)?;
            if counter(split, "ephemeral_5m_input_tokens")?.is_some_and(|n| n != short) {
                return Err(ProviderError::CostUnknown);
            }
            (read, short, hour)
        }
        Quote::Bundled(provider, _) => {
            let details = &raw["prompt_tokens_details"];
            let cached = counter(details, "cached_tokens")?;
            let hits = if provider == "deepseek" {
                counter(raw, "prompt_cache_hit_tokens")?
            } else {
                None
            };
            if cached.zip(hits).is_some_and(|(a, b)| a != b) {
                return Err(ProviderError::CostUnknown);
            }
            (
                cached.or(hits).unwrap_or(0),
                counter(details, "cache_write_tokens")?.unwrap_or(0),
                0,
            )
        }
    };
    let ordinary = usage
        .input_tokens
        .checked_sub(read)
        .and_then(|n| n.checked_sub(write))
        .and_then(|n| n.checked_sub(hour))
        .ok_or(ProviderError::CostUnknown)?;
    let tokens = [
        (ordinary, rates.input),
        (usage.output_tokens, rates.output),
        (read, rates.read.unwrap_or(rates.input)),
        (write, rates.write.unwrap_or(rates.input)),
        (hour, rates.write_1h.unwrap_or(rates.input)),
    ];
    Ok(tokens.into_iter().fold(0u128, |sum, (n, rate)| {
        sum.saturating_add(n as u128 * token_price(rate))
    }))
}

#[cfg(test)]
pub(crate) fn test_request(budget: Budget) -> Request {
    let quote = Quote::Manual(ModelPrice {
        input_per_million: 1.0,
        output_per_million: 1.0,
    });
    Request::new(budget, quote, 0, token_price(1.0) * 42, 42)
}

fn cost_error(reason: IncompleteReason) -> ProviderError {
    match reason {
        IncompleteReason::CostUnknown => ProviderError::CostUnknown,
        _ => ProviderError::CostCap,
    }
}

/// Returns whether this HTTP request is subject to a USD budget.
pub(crate) fn prepare_dispatch(body: &mut Value) -> Result<bool, ProviderError> {
    match ACTIVE_REQUEST.try_with(|req| req.limit(body, Utc::now())) {
        Ok(result) => result.map(|()| true),
        Err(_) => Ok(false),
    }
}

impl Budget {
    pub(crate) fn new(task: &TaskContract) -> Result<Option<Self>, String> {
        validate(task)?;
        let sh = task
            .sharding
            .as_ref()
            .filter(|s| s.mode != ShardingMode::Off);
        let total = task
            .max_cost_usd
            .into_iter()
            .chain(sh.and_then(|s| s.max_total_cost_usd))
            .map(cap_units)
            .min();
        let per_shard = sh.and_then(|s| s.per_shard.max_cost_usd).map(cap_units);
        if total.is_none() && per_shard.is_none() {
            return Ok(None);
        }
        Ok(Some(Self {
            shared: Arc::new(Shared {
                accounts: Mutex::default(),
                changed: Notify::new(),
                total,
                per_shard,
                prices: task.pricing.clone(),
                max_output: task.max_output_tokens.unwrap_or(16384),
            }),
            shard: None,
            provider: pricing::endpoint(&task.vendor),
            denied: Arc::default(),
        }))
    }

    pub(crate) fn for_vendor(&self, vendor: &VendorConfig) -> Self {
        Self {
            provider: pricing::endpoint(vendor),
            ..self.clone()
        }
    }

    pub(crate) fn shard(&self, id: usize) -> Self {
        Self {
            shard: Some(id),
            ..self.retry()
        }
    }

    pub(crate) fn retry(&self) -> Self {
        Self {
            denied: Arc::default(),
            ..self.clone()
        }
    }

    pub(crate) fn spent(&self) -> f64 {
        let accounts = self.shared.accounts.lock().unwrap();
        let amount = match self.shard {
            Some(id) => accounts.shards.get(&id).map_or(0, |a| a.spent),
            None => accounts.run.spent,
        };
        amount as f64 / USD
    }

    /// A clean final response costing exactly the remaining amount is valid.
    /// No later request may start, even in a different worker.
    pub(crate) fn stopped(&self) -> Option<IncompleteReason> {
        let accounts = self.shared.accounts.lock().unwrap();
        accounts
            .run
            .stopped
            .or_else(|| match self.shard {
                Some(id) => accounts.shards.get(&id)?.stopped,
                // Pass-1 may have exceeded an individual limit even when
                // every subsequent review was served from cache.
                None => accounts.shards.values().find_map(|s| s.stopped),
            })
            .or_else(|| {
                self.denied
                    .load(Ordering::Relaxed)
                    .then_some(IncompleteReason::CostCap)
            })
    }

    pub(crate) fn exhausted(&self) -> Option<IncompleteReason> {
        let accounts = self.shared.accounts.lock().unwrap();
        let local = self.shard.and_then(|id| accounts.shards.get(&id));
        accounts
            .run
            .stopped
            .or_else(|| local.and_then(|a| a.stopped))
            .or_else(|| {
                let at_limit = self
                    .shared
                    .total
                    .is_some_and(|cap| accounts.run.spent >= cap)
                    || local
                        .is_some_and(|a| self.shared.per_shard.is_some_and(|cap| a.spent >= cap));
                at_limit.then_some(IncompleteReason::CostCap)
            })
    }

    // Wait when a concurrent call may return enough unused credit. A request
    // must fit at least its input estimate and one output token.
    async fn reserve(&self, input: u128, output_rate: u128) -> Result<Reservation, ProviderError> {
        let shared = &self.shared;
        loop {
            let changed = shared.changed.notified();
            {
                let mut accounts = shared.accounts.lock().unwrap();
                let mut remaining = u128::MAX;
                let mut balance_before_holds = u128::MAX;
                let Accounts { run, shards } = &mut *accounts;
                let local = self.shard.map(|id| shards.entry(id).or_default());
                for (account, limit) in
                    std::iter::once((run, shared.total)).chain(local.map(|a| (a, shared.per_shard)))
                {
                    if let Some(reason) = account.stopped {
                        return Err(cost_error(reason));
                    }
                    if let Some(cap) = limit {
                        let left = cap.saturating_sub(account.spent);
                        if self.denied.load(Ordering::Relaxed)
                            || left < input.saturating_add(output_rate)
                        {
                            self.denied.store(true, Ordering::Relaxed);
                            return Err(ProviderError::CostCap);
                        }
                        remaining = remaining.min(left.saturating_sub(account.held));
                        balance_before_holds = balance_before_holds.min(left);
                    }
                }
                let output = ((remaining.saturating_sub(input) / output_rate)
                    .min(shared.max_output as u128)) as u32;
                // Wait only if releasing reservations could increase this
                // request's output allowance. A tighter shard limit may
                // already determine it independently of the other workers.
                if output > 0 && (remaining == balance_before_holds || output == shared.max_output)
                {
                    let held = input + output as u128 * output_rate;
                    accounts.run.held += held;
                    if let Some(id) = self.shard {
                        accounts.shards.entry(id).or_default().held += held;
                    }
                    return Ok(Reservation {
                        budget: self.clone(),
                        held,
                        output,
                    });
                }
            }
            changed.await;
        }
    }

    pub(crate) async fn call(
        &self,
        model: &str,
        messages: &[Message],
        tools: &[ToolDef],
        request: impl Future<Output = Result<ChatResponse, ProviderError>>,
    ) -> Result<ChatResponse, ProviderError> {
        let quote = pricing::resolve(&self.shared.prices, self.provider, model)
            .map_err(ProviderError::BadRequest)?;
        // Include tool schemas, history and framing. Charge the real tier
        // after dispatch, as provider token counts can differ from this bound.
        let bytes = serde_json::to_vec(&(messages, tools))?.len();
        let estimate = (bytes + 64 + 32 * (messages.len() + tools.len())) as u64;
        let rates = quote.rates(estimate, Utc::now());
        let input = estimated_input(estimate, rates);
        let mut reservation = self.reserve(input, token_price(rates.output)).await?;
        let active = Request::new(
            self.clone(),
            quote,
            estimate,
            reservation.held,
            reservation.output,
        );
        let started = active.sent.get();
        let (result, charge) = ACTIVE_REQUEST
            .scope(active, async {
                let result = request.await;
                (result, ACTIVE_REQUEST.with(|r| r.charge.get()))
            })
            .await;
        match &result {
            Ok(reply) => {
                // In-process Provider implementations only return Usage.
                let cost = match charge {
                    Some(v) => v,
                    None => bill(quote, &reply.usage, &Value::Null, started)?,
                };
                reservation.finish(Some(cost));
            }
            Err(ProviderError::CostCap) => {
                self.denied.store(true, Ordering::Relaxed);
                reservation.finish(Some(0));
            }
            // Explicit rejections did not generate tokens. Ambiguous failures
            // and cancelled futures fail closed via the reservation guard.
            Err(
                ProviderError::RateLimited(_)
                | ProviderError::AuthError(_)
                | ProviderError::BadRequest(_),
            ) => reservation.finish(Some(0)),
            Err(_) => {}
        }
        result
    }
}

struct Reservation {
    budget: Budget,
    held: u128,
    output: u32,
}

impl Reservation {
    fn finish(&mut self, actual: Option<u128>) {
        let shared = &self.budget.shared;
        let mut accounts = shared.accounts.lock().unwrap();
        let Accounts { run, shards } = &mut *accounts;
        let local = self.budget.shard.map(|id| shards.entry(id).or_default());
        for (account, limit) in
            std::iter::once((run, shared.total)).chain(local.map(|a| (a, shared.per_shard)))
        {
            account.held -= self.held;
            if let Some(amount) = actual {
                account.spent = account.spent.saturating_add(amount);
                if limit.is_some_and(|cap| account.spent > cap) && account.stopped.is_none() {
                    account.stopped = Some(IncompleteReason::CostCap);
                }
            } else {
                account.stopped = Some(IncompleteReason::CostUnknown);
            }
        }
        self.held = 0;
        drop(accounts);
        shared.changed.notify_waiters();
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.held != 0 {
            self.finish(None);
        }
    }
}

#[cfg(test)]
pub(crate) fn test_budget(per_shard: Option<u128>) -> Budget {
    Budget {
        shared: Arc::new(Shared {
            accounts: Mutex::default(),
            changed: Notify::new(),
            total: Some(100),
            per_shard,
            prices: BTreeMap::new(),
            max_output: 10,
        }),
        shard: None,
        provider: None,
        denied: Arc::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_cap_handles_fractional_rates_and_exact_decimal_totals() {
        assert_eq!(
            token_price(0.125) * 2_000 + token_price(1.25) * 200,
            cap_units(0.0005)
        );
        assert_eq!(token_price(1.0000001), 1_000_001);
        assert_eq!(cap_units(0.0000000000019), 1);
    }

    #[test]
    fn pricing_rechecks_peak_prices_before_dispatch_and_counts_cache_hits_once() {
        use chrono::TimeZone;
        let quote = pricing::resolve(&BTreeMap::new(), Some("deepseek"), "deepseek-flash").unwrap();
        let off_peak = Utc.with_ymd_and_hms(2026, 12, 17, 0, 59, 59).unwrap();
        let peak = Utc.with_ymd_and_hms(2026, 12, 17, 1, 0, 0).unwrap();
        let mut req = Request::new(test_budget(None), quote, 100_000, cap_units(0.0312), 27_000);
        let mut body = serde_json::json!({});
        req.limit(&mut body, off_peak).unwrap();
        assert_eq!(body["max_tokens"], 27_000);
        req.limit(&mut body, peak).unwrap();
        assert_eq!(body["max_tokens"], 1_000);

        let usage = Usage {
            input_tokens: 100_000,
            output_tokens: 1_000,
            total_tokens: 101_000,
        };
        let mut raw = serde_json::json!({
            "prompt_cache_hit_tokens": 80_000,
            "prompt_tokens_details": {"cached_tokens": 80_000}
        });
        req.record(&usage, &raw).unwrap();
        // 20k misses, 80k hits and 1k output at peak prices.
        assert_eq!(req.charge.get(), Some(cap_units(0.00768)));
        raw["prompt_cache_hit_tokens"] = 1.into();
        assert!(matches!(
            req.record(&usage, &raw),
            Err(ProviderError::CostUnknown)
        ));
        req.held = cap_units(0.03);
        assert!(matches!(
            req.limit(&mut body, peak),
            Err(ProviderError::CostCap)
        ));
    }

    #[tokio::test]
    async fn cost_cap_cancels_pending_http_retries_after_an_ambiguous_call() {
        let budget = test_budget(None);
        let peer = budget.shard(1).reserve(15, 1).await.unwrap();
        ACTIVE_REQUEST
            .scope(test_request(budget.shard(0)), async {
                let mut body = serde_json::json!({});
                assert!(prepare_dispatch(&mut body).unwrap());
                drop(peer);
                assert!(matches!(
                    prepare_dispatch(&mut body),
                    Err(ProviderError::CostUnknown)
                ));
            })
            .await;
    }

    #[tokio::test]
    async fn cost_cap_allows_independent_shards_to_run_concurrently() {
        let budget = test_budget(Some(20));
        let _first = budget.shard(0).reserve(15, 1).await.unwrap();
        let other = budget.shard(1);
        tokio::select! {
            biased;
            second = other.reserve(15, 1) => assert_eq!(second.unwrap().output, 5),
            _ = std::future::ready(()) => panic!("independent shards should not wait"),
        }
    }

    #[tokio::test]
    async fn cost_cap_returns_unused_credit_and_stops_after_cancellation() {
        let budget = test_budget(None);
        let mut first = budget.reserve(90, 1).await.unwrap();
        let other = budget.shard(1);
        let waiting = other.reserve(30, 2);
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("a second call used reserved credit"),
            _ = std::future::ready(()) => {}
        }
        first.finish(Some(60));
        let second = waiting.await.unwrap();
        assert_eq!(second.output, 5);
        drop(second);
        assert!(matches!(
            budget.reserve(1, 1).await,
            Err(ProviderError::CostUnknown)
        ));
        assert_eq!(budget.spent(), 60.0 / USD);
    }
}
