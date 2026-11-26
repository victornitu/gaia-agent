//! The execution-budget model: what is limited, at which scope, and how
//! strongly.
//!
//! # Scopes
//!
//! | Scope | Lifetime | Holds |
//! | --- | --- | --- |
//! | **Run** | one evaluation run, across resumes | the run cost cap; spend of every persisted attempt; reservations of running tasks |
//! | **Task** | one question, across retries and the forced answer | deadline, model-call, token, tool-call, secondary-service and cost limits |
//! | **Attempt** | one Rig conversation | the turn limit, duplicate-call detection, format retries |
//!
//! A transient provider error starts a new attempt (a fresh conversation),
//! but never a fresh task budget: the [`Governor`](super::governor::Governor)
//! and the [`ServiceMeter`] are created once per task.
//!
//! # Strength of each guarantee
//!
//! * **Enforced before execution** (exact): model requests, tool calls,
//!   secondary-service calls, retries, the task deadline (to the
//!   granularity of the async runtime and the sandbox tick).
//! * **Projected before, measured after** (approximate): tokens and
//!   estimated cost. A request's real size is known only from the
//!   provider's response, so the governor admits a request when the
//!   *projection* fits: the last request's input plus its output plus the
//!   new tool results (estimated at 4 characters per token, rounded up), plus
//!   the full `max_tokens` of output, plus a reserve for the forced answer.
//!   A projection error can overshoot the cap by at most one request.
//! * **Estimated money**: catalog list prices times reported usage. It is
//!   not an invoice. Discounts, surcharges, tokenizer differences and
//!   provider-side billing of failed or abandoned requests are outside the
//!   application's view; a provider-side spending limit is the only hard
//!   financial bound.
//! * **Unknown**: a request whose response never arrived (cancelled, timed
//!   out, failed in transit) may or may not be billed. It is counted in
//!   `requests_without_usage` and the estimate is marked incomplete.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::config::{Limits, UnknownCostPolicy};
use crate::tools::ToolError;

/// Conservative per-million-token prices for projections.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelPrices {
    /// The higher of uncached input and cache-write prices.
    pub input: f64,
    pub output: f64,
}

/// Prices known for this configuration.
#[derive(Clone, Debug, PartialEq)]
pub struct CostModel {
    pub model: Option<ModelPrices>,
    pub search: Option<f64>,
    pub transcription: Option<f64>,
    pub video: Option<f64>,
}

/// Which paid components a configuration uses.
#[derive(Clone, Copy, Debug, Default)]
pub struct EnabledServices {
    pub search: bool,
    pub transcription: bool,
    pub video: bool,
}

impl CostModel {
    pub fn new(pricing: Option<&rig::catalog::Pricing>, limits: &Limits) -> Self {
        Self {
            model: pricing.map(|pricing| ModelPrices {
                input: pricing.input.max(pricing.cache_write.unwrap_or(0.0)),
                output: pricing.output,
            }),
            search: limits.service_prices.search,
            transcription: limits.service_prices.transcription,
            video: limits.service_prices.video,
        }
    }

    /// Projected USD for a request of this size.
    pub fn project(&self, input_tokens: u64, output_tokens: u64) -> Option<f64> {
        let prices = self.model?;
        Some(
            (input_tokens as f64 * prices.input + output_tokens as f64 * prices.output)
                / 1_000_000.0,
        )
    }

    /// Components that are enabled, cost money, and have no price.
    pub fn unpriced(&self, enabled: EnabledServices) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.model.is_none() {
            missing.push("model (no catalog price)");
        }
        if enabled.search && self.search.is_none() {
            missing.push("web search (SEARCH_COST_USD_PER_CALL)");
        }
        if enabled.transcription && self.transcription.is_none() {
            missing.push("transcription (TRANSCRIPTION_COST_USD_PER_CALL)");
        }
        if enabled.video && self.video.is_none() {
            missing.push("video analysis (VIDEO_COST_USD_PER_CALL)");
        }
        missing
    }

    /// The most one task can cost, for run-level reservations: the task cap
    /// when there is one, otherwise every token at the input price plus all
    /// possible output at the output price plus every secondary call.
    pub fn task_ceiling(&self, limits: &Limits, max_output_tokens: u64) -> Option<f64> {
        if let Some(cap) = limits.max_cost_usd_per_task {
            return Some(cap);
        }
        let output =
            (u64::from(limits.max_model_calls) * max_output_tokens).min(limits.max_tokens_per_task);
        let model = self.project(limits.max_tokens_per_task, output)?;
        let secondary = f64::from(limits.max_search_calls) * self.search.unwrap_or(0.0)
            + f64::from(limits.max_transcriptions) * self.transcription.unwrap_or(0.0)
            + f64::from(limits.max_video_calls) * self.video.unwrap_or(0.0);
        Some(model + secondary)
    }

    /// Whether cost caps are active and something cannot be priced, under
    /// the refuse policy. The message names what is missing.
    pub fn refusal(&self, limits: &Limits, enabled: EnabledServices) -> Option<String> {
        let capped =
            limits.max_cost_usd_per_run.is_some() || limits.max_cost_usd_per_task.is_some();
        if !capped || limits.unknown_cost == UnknownCostPolicy::Allow {
            return None;
        }
        let missing = self.unpriced(enabled);
        (!missing.is_empty()).then(|| {
            format!(
                "a cost cap is set but these costs cannot be estimated: {}. Configure their \
                 prices, remove the caps, or set UNKNOWN_COST_POLICY=allow to proceed with an \
                 incomplete estimate",
                missing.join(", ")
            )
        })
    }
}

/// A secondary paid service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    Search,
    Transcription,
    Video,
}

/// Counts and caps secondary-service calls for one task. A call is counted
/// when it is *attempted*, before the request is sent, because a request
/// that fails may still be billed.
#[derive(Debug, Default)]
pub struct ServiceMeter {
    limits: [u32; 3],
    counts: [AtomicU32; 3],
}

impl ServiceMeter {
    pub fn new(limits: &Limits) -> Self {
        Self {
            limits: [
                limits.max_search_calls,
                limits.max_transcriptions,
                limits.max_video_calls,
            ],
            counts: Default::default(),
        }
    }

    fn index(service: Service) -> usize {
        match service {
            Service::Search => 0,
            Service::Transcription => 1,
            Service::Video => 2,
        }
    }

    /// Reserve one call, or explain to the model why not.
    pub fn acquire(&self, service: Service) -> Result<(), ToolError> {
        let index = Self::index(service);
        let limit = self.limits[index];
        self.counts[index]
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                (count < limit).then_some(count + 1)
            })
            .map(|_| ())
            .map_err(|_| {
                ToolError::Refused(format!(
                    "the per-task budget of {limit} {service:?} call(s) is spent; continue with the \
                     evidence you have"
                ))
            })
    }

    pub fn calls(&self) -> ServiceCalls {
        let count = |service| self.counts[Self::index(service)].load(Ordering::SeqCst);
        ServiceCalls {
            search: count(Service::Search),
            transcription: count(Service::Transcription),
            video: count(Service::Video),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceCalls {
    pub search: u32,
    pub transcription: u32,
    pub video: u32,
}

/// Everything a task consumed, as far as the application can know.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Accounting {
    /// Model requests the governor admitted (each may be billed).
    pub model_requests: u32,
    /// Admitted requests with no usage report: errors, timeouts,
    /// cancellations, or responses without usage. Their cost is unknown.
    pub requests_without_usage: u32,
    pub service_calls: ServiceCalls,
    /// Estimated model cost of the reported usage.
    pub model_cost_usd: Option<f64>,
    /// Estimated cost of secondary calls, from operator-supplied prices.
    pub service_cost_usd: Option<f64>,
    /// True only when every admitted request reported usage and every
    /// component has a price.
    pub complete: bool,
}

impl Accounting {
    /// Known estimated spend (model plus priced services).
    pub fn known_cost_usd(&self) -> f64 {
        self.model_cost_usd.unwrap_or(0.0) + self.service_cost_usd.unwrap_or(0.0)
    }
}

/// Estimated cost of secondary calls; `None` if a used service is unpriced.
pub fn service_cost(model: &CostModel, calls: ServiceCalls) -> Option<f64> {
    let part = |count: u32, price: Option<f64>| match (count, price) {
        (0, _) => Some(0.0),
        (count, Some(price)) => Some(f64::from(count) * price),
        (_, None) => None,
    };
    Some(
        part(calls.search, model.search)?
            + part(calls.transcription, model.transcription)?
            + part(calls.video, model.video)?,
    )
}

/// Rough tokens for `chars` characters of text, rounded up.
pub fn tokens_for_chars(chars: usize) -> u64 {
    (chars as u64).div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sonnet() -> rig::catalog::Pricing {
        rig::catalog::Pricing::new(2.0, 10.0).with_cache_write(2.5)
    }

    #[test]
    fn projections_use_the_conservative_input_price() {
        let model = CostModel::new(Some(&sonnet()), &Limits::default());
        let cost = model.project(1_000_000, 100_000).expect("priced");
        assert!((cost - (2.5 + 1.0)).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn the_task_ceiling_is_the_task_cap_or_the_token_bound() {
        let limits = Limits::default();
        let model = CostModel::new(Some(&sonnet()), &limits);
        assert_eq!(model.task_ceiling(&limits, 8_192), Some(1.0));
        let uncapped = Limits {
            max_cost_usd_per_task: None,
            max_tokens_per_task: 100_000,
            max_model_calls: 2,
            ..Limits::default()
        };
        // 100k tokens at $2.5/M + 2 x 1000 output tokens at $10/M.
        let ceiling = model.task_ceiling(&uncapped, 1_000).expect("priced");
        assert!((ceiling - (0.25 + 0.02)).abs() < 1e-9, "{ceiling}");
    }

    #[test]
    fn unknown_prices_are_refused_by_default() {
        let limits = Limits::default();
        let unpriced = CostModel::new(None, &limits);
        let enabled = EnabledServices {
            search: true,
            ..EnabledServices::default()
        };
        let refusal = unpriced.refusal(&limits, enabled).expect("refused");
        assert!(refusal.contains("model"), "{refusal}");
        assert!(refusal.contains("SEARCH_COST_USD_PER_CALL"), "{refusal}");
        let allow = Limits {
            unknown_cost: UnknownCostPolicy::Allow,
            ..limits.clone()
        };
        assert_eq!(unpriced.refusal(&allow, enabled), None);
        let uncapped = Limits {
            max_cost_usd_per_run: None,
            max_cost_usd_per_task: None,
            ..limits
        };
        assert_eq!(unpriced.refusal(&uncapped, enabled), None);
    }

    #[test]
    fn the_service_meter_counts_attempts_and_enforces_caps() {
        let meter = ServiceMeter::new(&Limits {
            max_search_calls: 2,
            max_video_calls: 0,
            ..Limits::default()
        });
        assert!(meter.acquire(Service::Search).is_ok());
        assert!(meter.acquire(Service::Search).is_ok());
        assert!(meter.acquire(Service::Search).is_err());
        assert!(meter.acquire(Service::Video).is_err());
        assert_eq!(meter.calls().search, 2);
        let model = CostModel::new(None, &Limits::default());
        assert_eq!(service_cost(&model, meter.calls()), None);
        let priced = CostModel {
            search: Some(0.01),
            ..model
        };
        assert_eq!(service_cost(&priced, meter.calls()), Some(0.02));
    }
}
