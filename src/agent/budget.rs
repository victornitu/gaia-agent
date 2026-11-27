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
//! and the [`TaskLedger`] are created once per task. The ledger is the one
//! place the task's estimated spend lives; the governor (model requests) and
//! the tools (secondary services) both admit their operations through it.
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
//!   `requests_without_usage`, charged at its projection (conservatively),
//!   and the estimate is marked incomplete. A response that reports only
//!   input or only output tokens is charged at the projection for the
//!   missing part and counted in `requests_with_partial_usage`.

use serde::{Deserialize, Serialize};
use std::sync::Mutex;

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
            missing.push(
                "model (no price: set AGENT_MODEL_INPUT_USD_PER_MTOK and \
                 AGENT_MODEL_OUTPUT_USD_PER_MTOK, or AGENT_MODEL_PRICING=catalog)",
            );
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

impl Service {
    fn index(self) -> usize {
        match self {
            Self::Search => 0,
            Self::Transcription => 1,
            Self::Video => 2,
        }
    }

    fn price(self, cost: &CostModel) -> Option<f64> {
        match self {
            Self::Search => cost.search,
            Self::Transcription => cost.transcription,
            Self::Video => cost.video,
        }
    }
}

/// A model request admitted by the ledger and not yet settled.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelReservation {
    /// Projected USD held for the request (0 when the model is unpriced).
    pub usd: f64,
    /// The projection the reservation was made from, used to price the
    /// parts of a response whose usage was not reported.
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Default)]
struct LedgerState {
    service_calls: [u32; 3],
    /// Estimated cost of attempted secondary calls (priced ones).
    service_usd: f64,
    service_unpriced: bool,
    /// Estimated cost of fully reported model usage.
    model_usd: f64,
    model_unpriced: bool,
    /// Conservative estimate for requests whose usage was missing or
    /// partial: the unreported part is charged at its projection.
    unreported_usd: f64,
    requests_without_usage: u32,
    requests_with_partial_usage: u32,
    /// Reservations of model requests awaiting a response.
    in_flight_usd: f64,
    /// Projected cost of the forced answer the task must still be able to
    /// afford; kept back from secondary services and further research.
    answer_reserve_usd: f64,
}

impl LedgerState {
    fn committed(&self) -> f64 {
        self.model_usd + self.unreported_usd + self.service_usd + self.in_flight_usd
    }
}

/// The single authority over one task's estimated spend (review finding
/// R2-P1-01). Every billable operation of the task is admitted here, under
/// one lock: each model request (research and forced answer, across every
/// attempt) and each secondary-service call (search, transcription, video).
/// Admission compares
///
/// ```text
/// known spend + unreported-usage estimate + in-flight reservations
///   + the operation's estimate + the forced-answer reserve  <=  task cap
/// ```
///
/// so no operation, concurrent or sequential, can be admitted against
/// capacity another one already holds. Invocation limits (calls per
/// service) are checked separately and must also hold.
///
/// It is an estimate: prices are list prices or operator estimates, and the
/// size of a model response is known only afterwards (see the module docs).
#[derive(Debug)]
pub struct TaskLedger {
    cap: Option<f64>,
    refuse_unknown: bool,
    limits: [u32; 3],
    cost: CostModel,
    state: Mutex<LedgerState>,
}

impl TaskLedger {
    pub fn new(cost: CostModel, limits: &Limits) -> Self {
        Self {
            cap: limits.max_cost_usd_per_task,
            refuse_unknown: refuses_unknown_cost(limits),
            limits: [
                limits.max_search_calls,
                limits.max_transcriptions,
                limits.max_video_calls,
            ],
            cost,
            state: Mutex::default(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LedgerState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn cost_model(&self) -> &CostModel {
        &self.cost
    }

    /// Admit one secondary-service call, or explain to the model why not.
    /// The call is charged when admitted, before the request is sent,
    /// because a request that fails may still be billed.
    pub fn acquire(&self, service: Service) -> Result<(), ToolError> {
        let mut state = self.lock();
        let index = service.index();
        let limit = self.limits[index];
        if state.service_calls[index] >= limit {
            return Err(ToolError::Refused(format!(
                "the per-task budget of {limit} {service:?} call(s) is spent; continue with the \
                 evidence you have"
            )));
        }
        let price = service.price(&self.cost);
        if let Some(cap) = self.cap {
            match price {
                Some(price) => {
                    let committed = state.committed() + state.answer_reserve_usd;
                    if committed + price > cap {
                        return Err(ToolError::Refused(format!(
                            "the task cost cap would be exceeded (${committed:.3} committed \
                             including the final-answer reserve, this {service:?} call ~${price:.3}, \
                             cap ${cap:.2}); continue with the evidence you have"
                        )));
                    }
                }
                None if self.refuse_unknown => {
                    return Err(ToolError::Refused(format!(
                        "{service:?} has no configured price, so its cost cannot be admitted under \
                         the task cost cap"
                    )));
                }
                None => {}
            }
        }
        state.service_calls[index] += 1;
        match price {
            Some(price) => state.service_usd += price,
            None => state.service_unpriced = true,
        }
        Ok(())
    }

    /// The cap decision for a model request projected at `next` (input,
    /// output tokens) with `reserve` kept for the forced answer after it.
    /// `None` for `next` means the model is unpriced.
    fn decide(
        &self,
        state: &LedgerState,
        next: Option<(u64, u64)>,
        reserve: Option<(u64, u64)>,
    ) -> Result<(f64, f64), String> {
        let next_usd = next.and_then(|(input, output)| self.cost.project(input, output));
        let reserve_usd = match reserve {
            None => Some(0.0),
            Some((input, output)) => self.cost.project(input, output),
        };
        if let Some(cap) = self.cap {
            match (next_usd, reserve_usd) {
                (Some(next), Some(reserve)) => {
                    let committed = state.committed();
                    if committed + next + reserve > cap {
                        return Err(format!(
                            "task cost cap: ${committed:.3} committed (model, secondary services, \
                             unreported usage), next request ~${next:.3}, forced-answer reserve \
                             ~${reserve:.3}, cap ${cap:.2}"
                        ));
                    }
                }
                _ if self.refuse_unknown => {
                    return Err("the task cost cannot be estimated (no model price)".to_owned());
                }
                _ => {}
            }
        }
        Ok((next_usd.unwrap_or(0.0), reserve_usd.unwrap_or(0.0)))
    }

    /// Whether a model request projected at `next` fits, without reserving.
    pub fn check_model(&self, next: Option<(u64, u64)>) -> Result<(), String> {
        let state = self.lock();
        self.decide(&state, next, None).map(|_| ())
    }

    /// Admit a model request and hold its projected cost until it is
    /// settled; keep `reserve` back for the forced answer after it.
    pub fn admit_model(
        &self,
        next: Option<(u64, u64)>,
        reserve: Option<(u64, u64)>,
    ) -> Result<ModelReservation, String> {
        let mut state = self.lock();
        let (usd, reserve_usd) = self.decide(&state, next, reserve)?;
        state.in_flight_usd += usd;
        state.answer_reserve_usd = reserve_usd;
        let (input_tokens, output_tokens) = next.unwrap_or((0, 0));
        Ok(ModelReservation {
            usd,
            input_tokens,
            output_tokens,
        })
    }

    /// Settle a model request from the usage its response reported. A
    /// missing input or output count is charged at the projection and the
    /// request is counted as partially reported.
    pub fn settle_model(
        &self,
        reservation: ModelReservation,
        usage: &rig::completion::Usage,
        pricing: Option<&rig::catalog::Pricing>,
    ) {
        let mut state = self.lock();
        state.in_flight_usd = (state.in_flight_usd - reservation.usd).max(0.0);
        let (input, output) = (usage.input_tokens, usage.output_tokens);
        match (input, output) {
            (None, None) => {
                state.requests_without_usage += 1;
                state.unreported_usd += reservation.usd;
                if pricing.is_none() {
                    state.model_unpriced = true;
                }
            }
            (Some(_), Some(_)) => match pricing.and_then(|pricing| pricing.cost(usage)) {
                Some(cost) if cost.is_complete() => state.model_usd += cost.total,
                Some(cost) => {
                    // A cache part without a listed price: keep what is known
                    // and flag the estimate.
                    state.model_usd += cost.total;
                    state.requests_with_partial_usage += 1;
                }
                None => state.model_unpriced = true,
            },
            _ => {
                state.requests_with_partial_usage += 1;
                let filled = (
                    input.unwrap_or(reservation.input_tokens),
                    output.unwrap_or(reservation.output_tokens),
                );
                match self.cost.project(filled.0, filled.1) {
                    Some(cost) => state.unreported_usd += cost,
                    None => state.model_unpriced = true,
                }
            }
        }
    }

    /// Settle a model request that produced no response (error, timeout,
    /// cancellation): it may have been billed, so its reservation is charged.
    pub fn settle_unanswered(&self, reservation: ModelReservation) {
        let mut state = self.lock();
        state.in_flight_usd = (state.in_flight_usd - reservation.usd).max(0.0);
        state.requests_without_usage += 1;
        state.unreported_usd += reservation.usd;
        if self.cost.model.is_none() {
            state.model_unpriced = true;
        }
    }

    /// Stop holding a forced-answer reserve (the forced answer is being
    /// admitted, or will not happen).
    pub fn release_answer_reserve(&self) {
        self.lock().answer_reserve_usd = 0.0;
    }

    /// Whether some cost of this task is not covered by a price.
    pub fn has_unknown_cost(&self) -> bool {
        let state = self.lock();
        state.model_unpriced || state.service_unpriced
    }

    /// Everything charged so far: reported usage, unreported estimates and
    /// secondary calls.
    pub fn committed_usd(&self) -> f64 {
        self.lock().committed()
    }

    pub fn calls(&self) -> ServiceCalls {
        let state = self.lock();
        ServiceCalls {
            search: state.service_calls[Service::Search.index()],
            transcription: state.service_calls[Service::Transcription.index()],
            video: state.service_calls[Service::Video.index()],
        }
    }

    /// The task's final accounting. Requests still in flight (abandoned
    /// without a settlement) are charged at their reservation.
    pub fn accounting(&self, model_requests: u32) -> Accounting {
        let state = self.lock();
        let calls = ServiceCalls {
            search: state.service_calls[Service::Search.index()],
            transcription: state.service_calls[Service::Transcription.index()],
            video: state.service_calls[Service::Video.index()],
        };
        Accounting {
            model_requests,
            requests_without_usage: state.requests_without_usage,
            requests_with_partial_usage: state.requests_with_partial_usage,
            service_calls: calls,
            model_cost_usd: (!state.model_unpriced).then_some(state.model_usd),
            service_cost_usd: (!state.service_unpriced).then_some(state.service_usd),
            unreported_cost_usd: state.unreported_usd + state.in_flight_usd,
            complete: state.requests_without_usage == 0
                && state.requests_with_partial_usage == 0
                && state.in_flight_usd == 0.0
                && !state.model_unpriced
                && !state.service_unpriced,
        }
    }
}

/// Whether the configuration refuses work whose cost cannot be estimated.
pub fn refuses_unknown_cost(limits: &Limits) -> bool {
    limits.unknown_cost == UnknownCostPolicy::Refuse
        && (limits.max_cost_usd_per_task.is_some() || limits.max_cost_usd_per_run.is_some())
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceCalls {
    pub search: u32,
    pub transcription: u32,
    pub video: u32,
}

/// Everything a task consumed, as far as the application can know. Produced
/// by the [`TaskLedger`] that admitted the operations, so the final figures
/// and the admission decisions come from the same records.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Accounting {
    /// Model requests the governor admitted (each may be billed).
    pub model_requests: u32,
    /// Admitted requests with no usage report: errors, timeouts,
    /// cancellations, or responses without usage. Charged at their
    /// projection in `unreported_cost_usd`.
    pub requests_without_usage: u32,
    /// Responses that reported only part of their usage (input or output
    /// missing, or an unpriced cache part).
    #[serde(default)]
    pub requests_with_partial_usage: u32,
    pub service_calls: ServiceCalls,
    /// Estimated model cost of the reported usage.
    pub model_cost_usd: Option<f64>,
    /// Estimated cost of secondary calls, from operator-supplied prices.
    pub service_cost_usd: Option<f64>,
    /// Conservative estimate for usage that was not reported (projections).
    #[serde(default)]
    pub unreported_cost_usd: f64,
    /// True only when every admitted request reported its full usage and
    /// every component has a price.
    pub complete: bool,
}

impl Accounting {
    /// Known estimated spend (model plus priced services).
    pub fn known_cost_usd(&self) -> f64 {
        self.model_cost_usd.unwrap_or(0.0) + self.service_cost_usd.unwrap_or(0.0)
    }

    /// What the run-level ledger charges for this attempt: known spend plus
    /// the conservative estimate for unreported usage.
    pub fn charged_usd(&self) -> f64 {
        self.known_cost_usd() + self.unreported_cost_usd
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

    fn ledger(cap: Option<f64>, search: Option<f64>, policy: UnknownCostPolicy) -> TaskLedger {
        let limits = Limits {
            max_cost_usd_per_task: cap,
            max_search_calls: 5,
            max_video_calls: 0,
            unknown_cost: policy,
            ..Limits::default()
        };
        let cost = CostModel {
            search,
            ..CostModel::new(Some(&sonnet()), &limits)
        };
        TaskLedger::new(cost, &limits)
    }

    #[test]
    fn invocation_limits_hold_independently_of_money() {
        let ledger = ledger(None, Some(0.01), UnknownCostPolicy::Refuse);
        for _ in 0..5 {
            assert!(ledger.acquire(Service::Search).is_ok());
        }
        assert!(ledger.acquire(Service::Search).is_err());
        assert!(ledger.acquire(Service::Video).is_err());
        assert_eq!(ledger.calls().search, 5);
        let accounting = ledger.accounting(0);
        assert_eq!(accounting.service_cost_usd, Some(0.05));
    }

    /// R2-P1-01: before the shared ledger, a search was admitted on its call
    /// count alone, whatever the model had already spent.
    #[test]
    fn secondary_calls_are_refused_when_model_spend_leaves_no_room() {
        let ledger = ledger(Some(0.10), Some(0.02), UnknownCostPolicy::Refuse);
        // A request projected at 20k in / 2k out ($0.05 + $0.02).
        let reservation = ledger
            .admit_model(Some((20_000, 2_000)), None)
            .expect("fits");
        let usage = rig::completion::Usage::new()
            .input_tokens(20_000)
            .output_tokens(2_000);
        ledger.settle_model(reservation, &usage, Some(&sonnet()));
        // $0.06 spent (20k x $2/M + 2k x $10/M); two searches fit, a third would not.
        assert!(ledger.acquire(Service::Search).is_ok());
        assert!(ledger.acquire(Service::Search).is_ok());
        let refused = ledger.acquire(Service::Search).expect_err("over the cap");
        assert!(refused.to_string().contains("task cost cap"), "{refused}");
        assert_eq!(ledger.calls().search, 2);
        assert!((ledger.committed_usd() - 0.10).abs() < 1e-9);
    }

    #[test]
    fn unpriced_services_follow_the_unknown_cost_policy() {
        let refuse = ledger(Some(1.0), None, UnknownCostPolicy::Refuse);
        assert!(refuse.acquire(Service::Search).is_err());
        let allow = ledger(Some(1.0), None, UnknownCostPolicy::Allow);
        assert!(allow.acquire(Service::Search).is_ok());
        let accounting = allow.accounting(0);
        assert_eq!(accounting.service_cost_usd, None);
        assert!(!accounting.complete);
    }

    #[test]
    fn partial_and_missing_usage_are_charged_at_the_projection() {
        let ledger = ledger(Some(1.0), Some(0.01), UnknownCostPolicy::Refuse);
        let first = ledger
            .admit_model(Some((10_000, 1_000)), None)
            .expect("fits");
        // Only input reported: output charged at the projected 1000 tokens.
        let usage = rig::completion::Usage::new().input_tokens(8_000);
        ledger.settle_model(first, &usage, Some(&sonnet()));
        let second = ledger
            .admit_model(Some((10_000, 1_000)), None)
            .expect("fits");
        ledger.settle_unanswered(second);
        let accounting = ledger.accounting(2);
        assert_eq!(accounting.requests_with_partial_usage, 1);
        assert_eq!(accounting.requests_without_usage, 1);
        assert!(!accounting.complete);
        // 8k x $2.5/M + 1k x $10/M, then 10k x $2.5/M + 1k x $10/M.
        let expected = 0.02 + 0.01 + 0.025 + 0.01;
        assert!(
            (accounting.unreported_cost_usd - expected).abs() < 1e-9,
            "{accounting:?}"
        );
        assert!((accounting.charged_usd() - ledger.committed_usd()).abs() < 1e-12);
    }

    /// R2-P1-01 tests 4 and 5 at the unit level: model admission and the
    /// forced-answer check see secondary spend, and transcription and video
    /// calls are held to the same cap as search.
    #[test]
    fn model_admission_and_the_forced_answer_count_secondary_spend() {
        let limits = Limits {
            max_cost_usd_per_task: Some(0.10),
            max_transcriptions: 5,
            max_video_calls: 5,
            ..Limits::default()
        };
        let cost = CostModel {
            transcription: Some(0.03),
            video: Some(0.05),
            ..CostModel::new(Some(&sonnet()), &limits)
        };
        let ledger = TaskLedger::new(cost, &limits);
        // 10k in / 1k out projects to $0.035.
        let request = Some((10_000, 1_000));
        assert!(ledger.check_model(request).is_ok());
        assert!(ledger.acquire(Service::Video).is_ok());
        assert!(ledger.check_model(request).is_ok(), "$0.05 + $0.035 fits");
        assert!(ledger.acquire(Service::Transcription).is_ok());
        let refused = ledger
            .check_model(request)
            .expect_err("$0.08 + $0.035 does not");
        assert!(refused.contains("secondary services"), "{refused}");
        assert!(ledger.admit_model(request, None).is_err());
        // Video and transcription cannot bypass the cap either.
        assert!(ledger.acquire(Service::Video).is_err());
        assert!(ledger.acquire(Service::Transcription).is_err());
        assert_eq!(ledger.calls().video, 1);
        assert_eq!(ledger.calls().transcription, 1);
    }

    /// While a request is in flight, its reservation and the forced-answer
    /// reserve are held back from secondary services.
    #[test]
    fn in_flight_reservations_and_the_answer_reserve_are_held() {
        let limits = Limits {
            max_cost_usd_per_task: Some(0.10),
            ..Limits::default()
        };
        let cost = CostModel {
            search: Some(0.02),
            ..CostModel::new(Some(&sonnet()), &limits)
        };
        let ledger = TaskLedger::new(cost, &limits);
        // $0.035 next + $0.035 reserve = $0.07 held.
        let reservation = ledger
            .admit_model(Some((10_000, 1_000)), Some((10_000, 1_000)))
            .expect("fits");
        assert!(ledger.acquire(Service::Search).is_ok(), "$0.09 <= $0.10");
        assert!(ledger.acquire(Service::Search).is_err(), "$0.11 > $0.10");
        ledger.settle_model(
            reservation,
            &rig::completion::Usage::new()
                .input_tokens(1_000)
                .output_tokens(100),
            Some(&sonnet()),
        );
        // Settled at $0.003; the answer reserve ($0.035) is still held.
        assert!(ledger.acquire(Service::Search).is_ok());
        ledger.release_answer_reserve();
        assert!(ledger.acquire(Service::Search).is_ok());
    }

    /// Concurrent callers cannot both take the last slot of capacity.
    #[test]
    fn concurrent_operations_cannot_reserve_the_same_capacity() {
        let ledger = std::sync::Arc::new(TaskLedger::new(
            CostModel {
                search: Some(0.03),
                ..CostModel::new(Some(&sonnet()), &Limits::default())
            },
            &Limits {
                max_cost_usd_per_task: Some(0.10),
                max_search_calls: 100,
                ..Limits::default()
            },
        ));
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let ledger = ledger.clone();
                std::thread::spawn(move || ledger.acquire(Service::Search).is_ok())
            })
            .collect();
        let admitted = threads
            .into_iter()
            .map(|thread| thread.join().expect("joins"))
            .filter(|ok| *ok)
            .count();
        assert_eq!(admitted, 3, "floor(0.10 / 0.03) calls fit");
        assert!(ledger.committed_usd() <= 0.10 + 1e-12);
    }
}
