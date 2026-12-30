//! Ordered, same-provider fallback routes.
//!
//! A route is one credential/model pair behind the provider's shared endpoint.
//! When the gateway pool behind a route is exhausted, the next route in
//! configured order serves the same request; the failed route waits out its
//! cooldown before it is selected again, so a session returns to its primary
//! route by itself.
//!
//! The route list is fixed at configuration time: a route may swap the
//! credential and the model, never the provider, the base URL, or the wire
//! protocol.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{ContextBudget, Credential};
use crate::error::LegError;
use crate::model::Message;
use crate::thinking::ThinkingConfig;

/// The cooldown a route waits out when the gateway reported no usable
/// `Retry-After`.
pub const DEFAULT_ROUTE_COOLDOWN: Duration = Duration::from_secs(300);

/// The gateway's body marker for an exhausted pool: every backend behind the
/// route is rate-limited, so no member of this pool can serve the request.
pub const EMPTY_POOL_MARKER: &str = "all backends rate-limited";

/// The gateway's body marker for a short throttle on the same backend member:
/// the route stays usable, so the request must not change routes.
pub const SAME_MEMBER_MARKER: &str = "backend throttled; same member";

/// Why the serving route changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteSwitchReason {
    /// The gateway pool behind the previous route was exhausted.
    EmptyPool,
    /// The previous route kept answering `429` after its retries.
    RateLimited,
    /// The previous route was still cooling down.
    CooldownActive,
    /// A route whose cooldown had expired was selected again.
    CooldownExpired,
    /// The previous route's own context window could not carry the request.
    ContextUnfit,
}

/// One recorded route switch.
///
/// Carries no credential and no provider status, body, or error text: only the
/// models involved, the reason, and when the previous route becomes eligible
/// again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteSwitch {
    /// The model that was serving before the switch.
    pub from_model: String,
    /// The model that serves after the switch.
    pub to_model: String,
    /// Why the switch happened.
    pub reason: RouteSwitchReason,
    /// When the previous route becomes eligible again, in epoch milliseconds.
    pub cooldown_until_ms: Option<u64>,
}

/// The ordered trace of the provider calls behind one turn.
///
/// The model rule for a turn's request record is: the terminal successful
/// call, else the last successful call, else the last selected route, else
/// the configured primary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallTrace {
    /// The model that served the terminal (last) provider call, when it
    /// succeeded.
    pub serving_model: Option<String>,
    /// The model of the last successful provider call.
    pub last_successful_model: Option<String>,
    /// The model of the last route this turn selected.
    pub last_attempted_model: Option<String>,
    /// The route switches, in occurrence order.
    pub switches: Vec<RouteSwitch>,
}

impl CallTrace {
    /// Folds another call's trace into this one.
    ///
    /// The later call's successful model wins, and its switches are appended
    /// in occurrence order.
    pub(crate) fn merge(&mut self, other: &CallTrace) {
        if other.serving_model.is_some() {
            self.serving_model = other.serving_model.clone();
        }
        if other.last_successful_model.is_some() {
            self.last_successful_model = other.last_successful_model.clone();
        }
        if other.last_attempted_model.is_some() {
            self.last_attempted_model = other.last_attempted_model.clone();
        }
        self.switches.extend(other.switches.iter().cloned());
    }

    /// Folds another call's route switches into this one, without adopting
    /// its serving model.
    ///
    /// Used for internal calls, such as a context-compaction request, whose
    /// switches are real events but whose model does not serve the turn.
    pub(crate) fn merge_switches(&mut self, other: &CallTrace) {
        self.switches.extend(other.switches.iter().cloned());
    }

    /// The model a turn's request record names.
    pub(crate) fn request_model(&self, primary_model: &str) -> String {
        self.serving_model
            .as_deref()
            .or(self.last_successful_model.as_deref())
            .or(self.last_attempted_model.as_deref())
            .unwrap_or(primary_model)
            .to_string()
    }
}

/// A millisecond clock, injectable so cooldown behavior is testable.
#[derive(Clone)]
pub struct Clock(Arc<dyn Fn() -> u64 + Send + Sync>);

impl Clock {
    /// The wall clock.
    pub fn system() -> Self {
        Self(Arc::new(crate::events::now_ms))
    }

    /// A clock frozen at `now_ms`.
    pub fn fixed(now_ms: u64) -> Self {
        Self(Arc::new(move || now_ms))
    }

    /// The current time, in epoch milliseconds.
    pub fn now_ms(&self) -> u64 {
        (self.0)()
    }
}

/// A manually advanced clock, for tests that need a cooldown to expire.
#[derive(Debug, Clone)]
pub struct ManualClock {
    now_ms: Arc<AtomicU64>,
}

impl ManualClock {
    /// Creates a clock reading `now_ms`.
    pub fn new(now_ms: u64) -> Self {
        Self {
            now_ms: Arc::new(AtomicU64::new(now_ms)),
        }
    }

    /// A [`Clock`] reading this clock.
    pub fn clock(&self) -> Clock {
        let now_ms = self.now_ms.clone();
        Clock(Arc::new(move || now_ms.load(Ordering::SeqCst)))
    }

    /// Moves the clock forward.
    pub fn advance(&self, duration: Duration) {
        self.now_ms
            .fetch_add(duration.as_millis() as u64, Ordering::SeqCst);
    }

    /// Sets the clock's reading.
    pub fn set(&self, now_ms: u64) {
        self.now_ms.store(now_ms, Ordering::SeqCst);
    }
}

/// One configured route: the credential, model, and thinking it requests.
#[derive(Debug, Clone)]
pub(crate) struct Route {
    /// The model this route requests.
    pub model: String,
    /// The credential this route authenticates with.
    pub credential: Credential,
    /// The route's resolved thinking configuration.
    pub thinking: ThinkingConfig,
    /// The route's context policy: the budget it serves the request with.
    pub context: RouteContext,
}

/// The context policy of one route.
///
/// Every route carries its own window: the primary route's is the model's own
/// window, unless `LEG_CONTEXT_WINDOW_TOKENS` names one, and every fallback
/// route has the window its own configuration names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteContext {
    /// The route has no context policy: the request it serves is not
    /// budgeted against a window.
    Unmanaged,
    /// The route serves the request within this budget.
    Managed(ContextBudget),
    /// The route's own window cannot carry the shared context policy. The
    /// route stays loadable and is skipped before any request.
    Unfit {
        /// The route's own context window, in tokens.
        window_tokens: u64,
    },
}

/// One route offered to a caller's route planner.
#[derive(Debug, Clone, Copy)]
pub struct Candidate<'a> {
    /// The route's position in the transport's route list.
    pub index: usize,
    /// The model this route requests.
    pub model: &'a str,
    /// The route's context policy.
    pub context: RouteContext,
}

/// One request a route serves, before the wire body is built.
#[derive(Debug, Clone)]
pub enum RouteRequest {
    /// The serving request of the call.
    Serving {
        /// The conversation to send.
        messages: Arc<[Message]>,
        /// The system prompt the request uses.
        system_prompt: crate::transport::ServingPrompt,
        /// Whether the request is streamed.
        streaming: bool,
    },
    /// The bounded, tool-free internal summary request.
    Summary {
        /// The conversation to summarize.
        messages: Arc<[Message]>,
        /// The instruction that asks for the summary.
        system_prompt: Option<String>,
        /// The output limit of the summary.
        max_output_tokens: u32,
    },
}

/// One route's prepared wire request.
pub(crate) struct RouteCall {
    /// The serialized request, its headers, and its URL.
    pub prepared: PreparedRequest,
    /// Whether the request is streamed.
    pub streaming: bool,
    /// The output limit the request asks for.
    pub max_tokens: u32,
    /// Whether the request carries an image input.
    pub has_images: bool,
}

/// A planner that serves one fixed request on whichever route is selected.
///
/// The transports' plain send paths do not budget their context, so they
/// offer the same request to every candidate route.
pub(crate) struct FixedRequestPlanner {
    request: RouteRequest,
}

impl FixedRequestPlanner {
    /// Offers `request` to every candidate route.
    pub(crate) fn new(request: RouteRequest) -> Self {
        Self { request }
    }
}

impl RoutePlanner for FixedRequestPlanner {
    fn decide(&mut self, _candidate: &Candidate<'_>) -> Result<Decision, LegError> {
        Ok(Decision::Serve(self.request.clone()))
    }

    fn after_summary(&mut self, _reply: &dyn ReplyText) -> Result<Decision, LegError> {
        Err(LegError::Config(
            "an internal summary needs a context planner".to_string(),
        ))
    }

    fn commit(&mut self) {}

    fn discard(&mut self) {}
}

/// What the planner decides for one candidate route.
#[derive(Debug)]
pub enum Decision {
    /// The route cannot carry the context: skip it without any request.
    ///
    /// The reason names what did not fit, so a turn that no route can serve
    /// reports it.
    ContextUnfit {
        /// Why the route cannot carry the request.
        reason: String,
    },
    /// Serve this request on the route.
    Serve(RouteRequest),
    /// Send this summary request on the route first, then serve the
    /// follow-up request the planner builds from its reply.
    Summarize(RouteRequest),
}

/// The context work one candidate route needs before it can serve a call.
///
/// The transport owns the route transaction: it offers every candidate route
/// to the planner, sends the planner's requests on that one route, and
/// commits or discards the staged context around it.
pub trait RoutePlanner {
    /// Decides what the candidate route does, without making any request.
    ///
    /// A route that cannot carry the context answers
    /// [`Decision::ContextUnfit`]: the transaction skips it without a
    /// request, a switch, or any context side effect.
    fn decide(&mut self, candidate: &Candidate<'_>) -> Result<Decision, LegError>;

    /// Builds the next request after the summary the route returned.
    ///
    /// The answer is another summary request while the summary is still
    /// being assembled, and the serving request once it is complete.
    fn after_summary(&mut self, reply: &dyn ReplyText) -> Result<Decision, LegError>;

    /// Commits the staged context: the candidate serves the call.
    fn commit(&mut self);

    /// Discards the staged context: the candidate does not serve the call.
    fn discard(&mut self);

    /// Maps the failure of an internal summary request into the error the
    /// turn reports.
    ///
    /// The planner owns the compaction policy, so it decides whether a failed
    /// summary is a context-window failure of the turn. The default reports
    /// the provider's own error.
    fn summary_failed(&mut self, error: LegError) -> LegError {
        error
    }
}

/// A provider reply whose text an internal summary consumes.
pub trait ReplyText {
    /// The reply's text.
    fn summary_text(&self) -> &str;

    /// The input tokens the provider reported, when it reported any.
    fn reported_input_tokens(&self) -> Option<u64> {
        None
    }
}

impl ReplyText for crate::model::AssistantReply {
    fn summary_text(&self) -> &str {
        &self.text
    }

    fn reported_input_tokens(&self) -> Option<u64> {
        self.usage.input_tokens
    }
}

/// The ordered route list plus the cooldown state shared by every provider
/// call of one transport.
pub(crate) struct RouteState {
    routes: Vec<Route>,
    cooldown_until_ms: RefCell<Vec<Option<u64>>>,
    clock: Clock,
    last_error: RefCell<Option<LegError>>,
    last_selected_model: RefCell<Option<String>>,
    last_selected_index: RefCell<Option<usize>>,
}

impl RouteState {
    /// Creates the state for `routes`, using the wall clock.
    pub fn new(routes: Vec<Route>) -> Self {
        Self::with_clock(routes, Clock::system())
    }

    /// Creates the state for `routes`, using `clock`.
    pub fn with_clock(routes: Vec<Route>, clock: Clock) -> Self {
        let cooldowns = vec![None; routes.len()];
        Self {
            routes,
            cooldown_until_ms: RefCell::new(cooldowns),
            clock,
            last_error: RefCell::new(None),
            last_selected_model: RefCell::new(None),
            last_selected_index: RefCell::new(None),
        }
    }

    /// The configured routes, primary first.
    pub fn routes(&self) -> &[Route] {
        &self.routes
    }

    /// The clock this state reads.
    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    /// The first route whose cooldown has passed and which this call has not
    /// attempted yet.
    pub fn next_eligible(&self, attempted: &BTreeSet<usize>) -> Option<usize> {
        (0..self.routes.len()).find(|index| self.is_eligible(*index, attempted))
    }

    /// Whether a route after `index` could serve this call.
    pub fn has_eligible_after(&self, index: usize, attempted: &BTreeSet<usize>) -> bool {
        ((index + 1)..self.routes.len()).any(|candidate| self.is_eligible(candidate, attempted))
    }

    /// Whether this state has fallback routes beyond its primary one.
    pub fn has_fallback_routes(&self) -> bool {
        self.routes.len() > 1
    }

    /// Whether `index` may serve this call.
    fn is_eligible(&self, index: usize, attempted: &BTreeSet<usize>) -> bool {
        if attempted.contains(&index) {
            return false;
        }
        match self.cooldown_until_ms.borrow()[index] {
            Some(until) => self.clock.now_ms() >= until,
            None => true,
        }
    }

    /// When `index` becomes eligible again, in epoch milliseconds.
    pub fn cooldown_until_ms(&self, index: usize) -> Option<u64> {
        self.cooldown_until_ms.borrow()[index]
    }

    /// Holds `index` out until `until_ms`.
    pub fn set_cooldown(&self, index: usize, until_ms: u64) {
        self.cooldown_until_ms.borrow_mut()[index] = Some(until_ms);
    }

    /// Forgets `index`'s cooldown, so it is eligible again.
    pub fn clear_cooldown(&self, index: usize) {
        self.cooldown_until_ms.borrow_mut()[index] = None;
    }

    /// Remembers the last provider error, so a turn whose routes are all
    /// cooling down can report it instead of a bare failure.
    pub fn remember_error(&self, error: &LegError) {
        *self.last_error.borrow_mut() = Some(error.clone());
    }

    /// The remembered provider error, if any.
    ///
    /// The error is retained: a later call whose routes are all cooling
    /// reports the same provider failure instead of a bare message.
    pub fn last_error(&self) -> Option<LegError> {
        self.last_error.borrow().clone()
    }

    /// The model of the route selected last, across calls.
    pub fn last_selected_model(&self) -> Option<String> {
        self.last_selected_model.borrow().clone()
    }

    /// The index of the route selected last, across calls.
    ///
    /// The route index is the route's identity: two routes may share a model
    /// and differ only in their credential, and switching between them is
    /// still a switch.
    pub fn last_selected_index(&self) -> Option<usize> {
        *self.last_selected_index.borrow()
    }

    /// Records the route selected last, across calls.
    fn set_last_selected(&self, index: usize, model: &str) {
        *self.last_selected_model.borrow_mut() = Some(model.to_string());
        *self.last_selected_index.borrow_mut() = Some(index);
    }
}

/// Builds the ordered route list from a configuration.
///
/// The primary route comes first, so a session returns to it as soon as its
/// cooldown passes. Every later route shares the primary's provider and base
/// URL; only the credential, the model, and the thinking differ.
pub(crate) fn routes_from_config(config: &crate::config::LegConfig) -> Vec<Route> {
    let mut routes = Vec::with_capacity(config.fallback_routes.len() + 1);
    routes.push(Route {
        model: config.model.clone(),
        credential: config.credential.clone(),
        thinking: config.thinking.clone(),
        context: match config.context_budget {
            Some(budget) => RouteContext::Managed(budget),
            None => RouteContext::Unmanaged,
        },
    });
    routes.extend(config.fallback_routes.iter().map(|fallback| Route {
        model: fallback.model.clone(),
        credential: fallback.credential.clone(),
        thinking: fallback.thinking.clone(),
        context: fallback_context(config, fallback.context_window_tokens),
    }));
    routes
}

/// The context policy of one fallback route.
///
/// The route keeps its own window: a route whose window cannot carry the
/// shared reserve or keep-recent allowance is context-unfit, and is skipped
/// per call instead of failing the whole configuration.
fn fallback_context(config: &crate::config::LegConfig, window_tokens: u64) -> RouteContext {
    let Some(policy) = config.context_policy.as_ref() else {
        return RouteContext::Unmanaged;
    };
    match crate::config::route_context_budget(policy, window_tokens) {
        Some(budget) => RouteContext::Managed(budget),
        None => RouteContext::Unfit { window_tokens },
    }
}

/// A provider request prepared for one route.
pub(crate) struct PreparedRequest {
    /// The request URL.
    pub url: String,
    /// The request headers, in order.
    pub headers: Vec<(String, String)>,
    /// The serialized request body.
    pub body: String,
}

/// A failure another route may answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteFailure {
    /// The gateway pool behind the route was exhausted.
    EmptyPool {
        /// The gateway's `Retry-After`, when it sent one.
        retry_after: Option<String>,
    },
    /// The route kept answering `429`.
    RateLimited {
        /// The gateway's `Retry-After`, when it sent one.
        retry_after: Option<String>,
    },
}

/// One route attempt's outcome.
pub(crate) struct RouteAttempt<T> {
    /// The provider result: a reply, or the terminal error.
    pub result: crate::error::Result<T>,
    /// The HTTP attempts this attempt spent.
    pub attempts: u64,
    /// The switchable failure this attempt hit, when it had one.
    pub failure: Option<RouteFailure>,
    /// Whether reply content had already been delivered when the attempt
    /// failed. A route switch is refused after that point.
    pub content_started: bool,
}

/// True when the gateway reported that every backend behind the route is
/// rate-limited.
pub fn is_empty_pool_response(status: u16, body: &str) -> bool {
    status == 503 && body.contains(EMPTY_POOL_MARKER)
}

/// True when the gateway reported a short throttle on the same backend
/// member, which the route can serve once the throttle passes.
pub fn is_same_member_throttle(status: u16, body: &str) -> bool {
    status == 503 && body.contains(SAME_MEMBER_MARKER)
}

/// Classifies a failed response into a failure another route may answer.
///
/// An empty pool (`503` with the gateway's pool marker) and an exhausted `429`
/// may move to the next route. A short throttle on the same member, every
/// other status, and every transport failure stay on the current route.
pub fn classify_gateway_failure(
    status: u16,
    body: &str,
    retry_after: Option<String>,
) -> Option<RouteFailure> {
    if is_empty_pool_response(status, body) {
        return Some(RouteFailure::EmptyPool { retry_after });
    }
    if status == 429 {
        return Some(RouteFailure::RateLimited { retry_after });
    }
    None
}

/// Whether an error is a deterministic provider rejection no other route can
/// answer.
///
/// A model that does not accept image input rejects every request that carries
/// one, whichever credential or model the next route uses, so the failure
/// carries no route-switch metadata.
pub fn is_deterministic_rejection(error: &LegError) -> bool {
    matches!(error, LegError::ImageInputUnsupported { .. })
}

/// The route failure a provider response carries, when it has one.
///
/// A deterministic rejection is answered by no other route, so it carries no
/// failure metadata; every other failed status is classified by its body.
pub fn classify_route_failure(
    result: &crate::error::Result<crate::model::AssistantReply>,
    status: u16,
    body: &str,
    retry_after: Option<String>,
) -> Option<RouteFailure> {
    if let Err(error) = result
        && is_deterministic_rejection(error)
    {
        return None;
    }
    if (200..300).contains(&status) {
        return None;
    }
    classify_gateway_failure(status, body, retry_after)
}

/// The instant a failed route becomes eligible again, in epoch milliseconds.
///
/// The gateway's `Retry-After` wins when it is usable — in both its standard
/// seconds form and its HTTP-date form. An absent or unusable value falls back
/// to a five-minute cooldown.
pub fn cooldown_until_ms(retry_after: Option<&str>, now_ms: u64) -> u64 {
    let delay = retry_after
        .and_then(|value| super::retry::parse_retry_after_delay(value, now_ms))
        .unwrap_or(DEFAULT_ROUTE_COOLDOWN);
    now_ms.saturating_add(delay.as_millis() as u64)
}

/// Runs one provider call across the ordered routes.
///
/// The call is one route transaction: the planner prepares the context for
/// each candidate route, and the route that serves the call carries the
/// planner's internal summary as well as its serving request.
///
/// Each route is attempted at most once per call. A route whose own context
/// window cannot carry the request is skipped before any request, without a
/// switch and without a context side effect. An empty-pool response (or an
/// exhausted `429`) holds the failed route out for its cooldown and moves to
/// the next eligible route; every other failure ends the call on the route
/// that produced it. When no route is eligible any more, the call returns the
/// last provider error without making another request.
///
/// A switchable failure only cools a route down and moves on when fallback
/// routes are configured: with a single route the failure surfaces as it did
/// before fallback routes existed and the route stays eligible.
///
/// Every switch is reported to `on_switch` before the route that follows it is
/// tried, so a consumer sees the switch before the content that route
/// produces.
pub(crate) fn call_with_routes<T, Build, Send>(
    state: &RouteState,
    planner: &mut dyn RoutePlanner,
    mut build: Build,
    mut send: Send,
    on_switch: &mut dyn FnMut(&RouteSwitch) -> crate::error::Result<()>,
) -> crate::transport::TransportCall<T>
where
    T: ReplyText,
    Build: FnMut(&Route, &RouteRequest) -> Result<RouteCall, LegError>,
    Send: FnMut(&Route, &RouteCall, bool) -> RouteAttempt<T>,
{
    let mut attempted: BTreeSet<usize> = BTreeSet::new();
    let mut attempts = 0_u64;
    let mut trace = CallTrace::default();
    // The failure that sent us looking for another route, if any.
    let mut pending: Option<(RouteSwitchReason, Option<u64>)> = None;
    // The routes skipped because their own window could not carry the
    // request, with the model, the window, and the reason that failed.
    let mut unfit: Vec<UnfitRoute> = Vec::new();

    loop {
        let Some(index) = state.next_eligible(&attempted) else {
            // Every route is cooling or unfit: no request is made. The
            // aggregated context error names every route that could not
            // carry the context, but only when no route was ever tried: a
            // provider failure on another candidate is the turn's real
            // failure, and the retained provider error reports it.
            let error = if unfit.len() == state.routes.len() {
                context_window_error(&unfit)
            } else {
                // The retained provider error is reported instead of a bare
                // failure.
                state.last_error().unwrap_or_else(|| {
                    LegError::RateLimited(
                        "every configured fallback route is cooling down after a quota failure"
                            .to_string(),
                    )
                })
            };
            state.remember_error(&error);
            // The route this state selected last is the model the turn would
            // have been served by.
            trace.last_attempted_model = state.last_selected_model();
            return crate::transport::TransportCall {
                result: Err(error),
                attempts,
                trace,
            };
        };
        let route = &state.routes[index];
        let previous_index = state.last_selected_index();
        let previous_model = state.last_selected_model();
        let skipped_cooling = cooling_route_before(state, index, &attempted);
        let expired = state.cooldown_until_ms(index);

        // The preflight runs before any request and before any state change:
        // a route that cannot carry the context leaves no switch, no trace
        // entry, and no context side effect behind.
        let decision = match planner.decide(&Candidate {
            index,
            model: &route.model,
            context: route.context,
        }) {
            Ok(decision) => decision,
            Err(error) => {
                planner.discard();
                state.remember_error(&error);
                return crate::transport::TransportCall {
                    result: Err(error),
                    attempts,
                    trace,
                };
            }
        };
        let (mut request, mut is_summary) = match decision {
            Decision::ContextUnfit { reason } => {
                planner.discard();
                attempted.insert(index);
                unfit.push(UnfitRoute {
                    index,
                    model: route.model.clone(),
                    window_tokens: route_window(route),
                    reason,
                });
                continue;
            }
            Decision::Serve(request) => (request, false),
            Decision::Summarize(request) => (request, true),
        };

        // The route's identity decides whether a switch happened: two routes
        // may share a model and differ only in their credential.
        let switch = if let Some((reason, cooldown)) = pending.take() {
            (previous_index != Some(index)).then(|| RouteSwitch {
                from_model: previous_model
                    .clone()
                    .unwrap_or_else(|| route.model.clone()),
                to_model: route.model.clone(),
                reason,
                cooldown_until_ms: cooldown,
            })
        } else if let Some((skipped_index, skipped_model, cooldown_until)) = skipped_cooling {
            // The skipped route is the one that would have served the call.
            (skipped_index != index).then(|| RouteSwitch {
                from_model: skipped_model,
                to_model: route.model.clone(),
                reason: RouteSwitchReason::CooldownActive,
                cooldown_until_ms: cooldown_until,
            })
        } else if let Some(unfit_route) = unfit_route_before(&unfit, index) {
            // The skipped route could not carry the context: the switch names
            // the route the turn would have been served by. A route that
            // already serves the turn stays put, so no switch is emitted.
            (unfit_route.index != index && previous_index != Some(index)).then(|| RouteSwitch {
                from_model: previous_model
                    .clone()
                    .unwrap_or_else(|| unfit_route.model.clone()),
                to_model: route.model.clone(),
                reason: RouteSwitchReason::ContextUnfit,
                cooldown_until_ms: None,
            })
        } else if expired.is_some() && previous_index != Some(index) {
            Some(RouteSwitch {
                from_model: previous_model
                    .clone()
                    .unwrap_or_else(|| state.routes[0].model.clone()),
                to_model: route.model.clone(),
                reason: RouteSwitchReason::CooldownExpired,
                cooldown_until_ms: None,
            })
        } else {
            None
        };
        if let Some(switch) = switch {
            trace.switches.push(switch.clone());
            if let Err(error) = on_switch(&switch) {
                planner.discard();
                state.remember_error(&error);
                return crate::transport::TransportCall {
                    result: Err(error),
                    attempts,
                    trace,
                };
            }
        }
        state.set_last_selected(index, &route.model);
        state.clear_cooldown(index);
        trace.last_attempted_model = Some(route.model.clone());

        let another_available = state.has_eligible_after(index, &attempted);
        let mut committed = false;
        loop {
            let prepared = match build(route, &request) {
                Ok(prepared) => prepared,
                Err(error) => {
                    // The request could not be built: the candidate never
                    // reaches the provider, so its staged context is dropped
                    // and the next candidate sees the last committed history.
                    planner.discard();
                    state.remember_error(&error);
                    return crate::transport::TransportCall {
                        result: Err(error),
                        attempts,
                        trace,
                    };
                }
            };
            if !is_summary && !committed {
                // The candidate is accepted and its serving request is about
                // to be sent: the staged context becomes the committed one.
                planner.commit();
                committed = true;
            }
            let attempt = send(route, &prepared, another_available);
            attempts = attempts.saturating_add(attempt.attempts);

            match attempt.result {
                Ok(value) => {
                    if is_summary {
                        // The summary reply is not the serving reply: the
                        // planner turns it into the request that serves the
                        // route.
                        let next = match planner.after_summary(&value) {
                            Ok(next) => next,
                            Err(error) => {
                                planner.discard();
                                state.remember_error(&error);
                                return crate::transport::TransportCall {
                                    result: Err(error),
                                    attempts,
                                    trace,
                                };
                            }
                        };
                        match next {
                            Decision::Summarize(summary) => {
                                request = summary;
                                continue;
                            }
                            Decision::Serve(serving) => {
                                request = serving;
                                is_summary = false;
                                continue;
                            }
                            Decision::ContextUnfit { reason } => {
                                // The route cannot serve the request even
                                // with its summary: it is skipped, and the
                                // next candidate is tried from the last
                                // committed history.
                                planner.discard();
                                attempted.insert(index);
                                unfit.push(UnfitRoute {
                                    index,
                                    model: route.model.clone(),
                                    window_tokens: route_window(route),
                                    reason,
                                });
                                break;
                            }
                        }
                    }
                    trace.serving_model = Some(route.model.clone());
                    trace.last_successful_model = Some(route.model.clone());
                    return crate::transport::TransportCall {
                        result: Ok(value),
                        attempts,
                        trace,
                    };
                }
                Err(error) => {
                    planner.discard();
                    // A rejected internal summary is the compaction's own
                    // failure, not the serving request's: the planner maps it
                    // into the error the turn reports.
                    let error = if is_summary {
                        planner.summary_failed(error)
                    } else {
                        error
                    };
                    state.remember_error(&error);
                    let reason = match attempt.failure {
                        Some(RouteFailure::EmptyPool { retry_after }) => {
                            Some((RouteSwitchReason::EmptyPool, retry_after))
                        }
                        Some(RouteFailure::RateLimited { retry_after }) => {
                            Some((RouteSwitchReason::RateLimited, retry_after))
                        }
                        None => None,
                    };
                    let Some((reason, retry_after)) = reason else {
                        return crate::transport::TransportCall {
                            result: Err(error),
                            attempts,
                            trace,
                        };
                    };
                    if attempt.content_started {
                        // Reply content was already delivered: the turn cannot
                        // be answered by another route.
                        return crate::transport::TransportCall {
                            result: Err(error),
                            attempts,
                            trace,
                        };
                    }
                    if !state.has_fallback_routes() {
                        // No fallback route is configured: the failure surfaces
                        // as it did before fallback routes existed, and the
                        // route is not held out.
                        return crate::transport::TransportCall {
                            result: Err(error),
                            attempts,
                            trace,
                        };
                    }
                    let until_ms = cooldown_until_ms(retry_after.as_deref(), state.clock.now_ms());
                    state.set_cooldown(index, until_ms);
                    attempted.insert(index);
                    pending = Some((reason, Some(until_ms)));
                    break;
                }
            }
        }
    }
}

/// A route that could not carry the request within its own window.
struct UnfitRoute {
    /// The route's position in the route list.
    index: usize,
    /// The model the route requests.
    model: String,
    /// The route's own context window, in tokens.
    window_tokens: u64,
    /// Why the route could not carry the request.
    reason: String,
}

/// The window of one route, whether or not it carries a budget.
fn route_window(route: &Route) -> u64 {
    match route.context {
        RouteContext::Managed(budget) => budget.window_tokens,
        RouteContext::Unfit { window_tokens } => window_tokens,
        RouteContext::Unmanaged => 0,
    }
}

/// The first context-unfit route before `index`.
fn unfit_route_before(unfit: &[UnfitRoute], index: usize) -> Option<&UnfitRoute> {
    unfit.iter().find(|route| route.index < index)
}

/// The failure a turn reports when no route can carry its context.
///
/// The message names every route that could not fit, with its model and its
/// own window.
fn context_window_error(unfit: &[UnfitRoute]) -> LegError {
    let routes = unfit
        .iter()
        .map(|route| {
            let window = if route.window_tokens == 0 {
                "an unmanaged window".to_string()
            } else {
                format!("{} tokens", route.window_tokens)
            };
            format!("{} ({window}): {}", route.model, route.reason)
        })
        .collect::<Vec<_>>()
        .join("; ");
    if routes.is_empty() {
        return LegError::ContextWindow(
            "the request does not fit the context window of the selected route".to_string(),
        );
    }
    LegError::ContextWindow(format!(
        "no configured route can carry the request within its own context window: {routes}"
    ))
}

/// The first cooling route before `index`, with its model and the instant it
/// becomes eligible again.
fn cooling_route_before(
    state: &RouteState,
    index: usize,
    attempted: &BTreeSet<usize>,
) -> Option<(usize, String, Option<u64>)> {
    let now = state.clock().now_ms();
    (0..index).find_map(|candidate| {
        if attempted.contains(&candidate) {
            return None;
        }
        let until = state.cooldown_until_ms(candidate);
        match until {
            Some(until) if until > now => Some((
                candidate,
                state.routes[candidate].model.clone(),
                Some(until),
            )),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{LegError, Result};

    impl ReplyText for String {
        fn summary_text(&self) -> &str {
            self
        }
    }

    fn route(model: &str) -> Route {
        Route {
            model: model.to_string(),
            credential: Credential::ApiKey(format!("key-{model}")),
            thinking: ThinkingConfig::disabled(),
            context: RouteContext::Unmanaged,
        }
    }

    /// A route whose own window carries a budget.
    fn budgeted_route(model: &str, budget: ContextBudget) -> Route {
        Route {
            context: RouteContext::Managed(budget),
            ..route(model)
        }
    }

    fn prepared(route: &Route) -> Result<PreparedRequest> {
        Ok(PreparedRequest {
            url: "https://gateway.test/v1/messages".to_string(),
            headers: vec![("x-api-key".to_string(), route.model.clone())],
            body: route.model.clone(),
        })
    }

    /// A route attempt that fails with the given gateway failure.
    fn failed<T>(failure: RouteFailure, attempts: u64) -> RouteAttempt<T> {
        RouteAttempt {
            result: Err(LegError::RateLimited("gateway said no".to_string())),
            attempts,
            failure: Some(failure),
            content_started: false,
        }
    }

    /// A route attempt that fails without a switchable gateway failure.
    fn failed_plain<T>(attempts: u64) -> RouteAttempt<T> {
        RouteAttempt {
            result: Err(LegError::Transport("bad request".to_string())),
            attempts,
            failure: None,
            content_started: false,
        }
    }

    /// A route attempt that succeeds with the route's model as the reply.
    fn served(route: &Route, attempts: u64) -> RouteAttempt<String> {
        RouteAttempt {
            result: Ok(route.model.clone()),
            attempts,
            failure: None,
            content_started: false,
        }
    }

    /// Runs a call and collects the switches it reports.
    fn call_observing<T, Prepare, Send>(
        state: &RouteState,
        prepare: Prepare,
        send: Send,
        switches: &mut Vec<RouteSwitch>,
    ) -> crate::transport::TransportCall<T>
    where
        T: ReplyText,
        Prepare: FnMut(&Route) -> Result<PreparedRequest>,
        Send: FnMut(&Route, &PreparedRequest, bool) -> RouteAttempt<T>,
    {
        let mut prepare = prepare;
        let mut send = send;
        let mut observer = |switch: &RouteSwitch| {
            switches.push(switch.clone());
            Ok(())
        };
        let mut planner = FixedRequestPlanner::new(RouteRequest::Serving {
            messages: Arc::from(Vec::new()),
            system_prompt: crate::transport::ServingPrompt::Configured,
            streaming: false,
        });
        call_with_routes(
            state,
            &mut planner,
            |route, _request| {
                prepare(route).map(|prepared| RouteCall {
                    prepared,
                    streaming: false,
                    max_tokens: 0,
                    has_images: false,
                })
            },
            |route, call, stop_on_empty_pool| send(route, &call.prepared, stop_on_empty_pool),
            &mut observer,
        )
    }

    /// Runs a call without collecting its switches.
    fn call<T, Prepare, Send>(
        state: &RouteState,
        prepare: Prepare,
        send: Send,
    ) -> crate::transport::TransportCall<T>
    where
        T: ReplyText,
        Prepare: FnMut(&Route) -> Result<PreparedRequest>,
        Send: FnMut(&Route, &PreparedRequest, bool) -> RouteAttempt<T>,
    {
        call_observing(state, prepare, send, &mut Vec::new())
    }

    #[test]
    fn empty_pool_moves_to_the_next_route_and_records_the_switch() {
        let state = RouteState::with_clock(
            vec![route("primary"), route("fallback")],
            Clock::fixed(1_000),
        );
        let mut served_models = Vec::new();
        let mut switches = Vec::new();
        let call: crate::transport::TransportCall<String> = call_observing(
            &state,
            prepared,
            |route, _prepared, stop_on_empty_pool| {
                served_models.push((route.model.clone(), stop_on_empty_pool));
                if route.model == "primary" {
                    failed(
                        RouteFailure::EmptyPool {
                            retry_after: Some("30".to_string()),
                        },
                        1,
                    )
                } else {
                    served(route, 1)
                }
            },
            &mut switches,
        );

        assert_eq!(call.result.expect("served"), "fallback");
        assert_eq!(call.attempts, 2);
        assert_eq!(
            served_models,
            vec![
                ("primary".to_string(), true),
                ("fallback".to_string(), false)
            ]
        );
        assert_eq!(call.trace.serving_model.as_deref(), Some("fallback"));
        assert_eq!(call.trace.switches.len(), 1);
        let switch = &call.trace.switches[0];
        assert_eq!(switch.from_model, "primary");
        assert_eq!(switch.to_model, "fallback");
        assert_eq!(switch.reason, RouteSwitchReason::EmptyPool);
        assert_eq!(switch.cooldown_until_ms, Some(1_000 + 30_000));
        assert_eq!(switches.len(), 1);
        assert_eq!(switches[0], call.trace.switches[0]);
    }

    #[test]
    fn an_exhausted_rate_limit_moves_to_the_next_route() {
        let state =
            RouteState::with_clock(vec![route("primary"), route("fallback")], Clock::fixed(0));
        let mut switches = Vec::new();
        let call: crate::transport::TransportCall<String> = call_observing(
            &state,
            prepared,
            |route, _prepared, _stop| {
                if route.model == "primary" {
                    failed(
                        RouteFailure::RateLimited {
                            retry_after: Some("60".to_string()),
                        },
                        3,
                    )
                } else {
                    served(route, 1)
                }
            },
            &mut switches,
        );

        assert_eq!(call.result.expect("served"), "fallback");
        assert_eq!(call.attempts, 4);
        assert_eq!(
            call.trace.switches[0].reason,
            RouteSwitchReason::RateLimited
        );
        assert_eq!(call.trace.switches[0].cooldown_until_ms, Some(60_000));
        assert_eq!(switches.len(), 1);
    }

    #[test]
    fn a_non_switchable_failure_ends_the_call_on_its_route() {
        let state =
            RouteState::with_clock(vec![route("primary"), route("fallback")], Clock::fixed(0));
        let mut attempts = 0;
        let call: crate::transport::TransportCall<String> =
            call(&state, prepared, |_route, _prepared, _stop| {
                attempts += 1;
                failed_plain(1)
            });

        assert_eq!(attempts, 1);
        assert!(call.result.is_err());
        assert!(call.trace.switches.is_empty());
    }

    #[test]
    fn a_cooling_route_is_skipped_until_its_cooldown_passes() {
        let clock = ManualClock::new(1_000);
        let state =
            RouteState::with_clock(vec![route("primary"), route("fallback")], clock.clock());
        let mut switches = Vec::new();

        // The first call fails over and puts the primary on cooldown.
        let call: crate::transport::TransportCall<String> = call_observing(
            &state,
            prepared,
            |route, _prepared, _stop| {
                if route.model == "primary" {
                    failed(
                        RouteFailure::EmptyPool {
                            retry_after: Some("60".to_string()),
                        },
                        1,
                    )
                } else {
                    served(route, 1)
                }
            },
            &mut switches,
        );
        assert_eq!(call.result.expect("served"), "fallback");

        // The next call skips the cooling primary and names the switch.
        let call: crate::transport::TransportCall<String> = call_observing(
            &state,
            prepared,
            |route, _prepared, _stop| served(route, 1),
            &mut switches,
        );
        assert_eq!(call.result.expect("served"), "fallback");
        assert_eq!(
            call.trace.switches[0].reason,
            RouteSwitchReason::CooldownActive
        );
        assert_eq!(call.trace.switches[0].from_model, "primary");
        assert_eq!(call.trace.switches[0].to_model, "fallback");
        assert_eq!(call.trace.switches[0].cooldown_until_ms, Some(61_000));

        // Once the cooldown passes, the primary serves again.
        clock.advance(Duration::from_secs(60));
        let call: crate::transport::TransportCall<String> = call_observing(
            &state,
            prepared,
            |route, _prepared, _stop| served(route, 1),
            &mut switches,
        );
        assert_eq!(call.result.expect("served"), "primary");
        assert_eq!(
            call.trace.switches[0].reason,
            RouteSwitchReason::CooldownExpired
        );
        assert_eq!(call.trace.switches[0].to_model, "primary");
    }

    #[test]
    fn a_turn_with_every_route_cooling_reports_the_last_provider_error() {
        let state =
            RouteState::with_clock(vec![route("primary"), route("fallback")], Clock::fixed(0));
        let mut switches = Vec::new();
        let call: crate::transport::TransportCall<String> = call_observing(
            &state,
            prepared,
            |route, _prepared, _stop| {
                if route.model == "primary" {
                    failed(
                        RouteFailure::EmptyPool {
                            retry_after: Some("600".to_string()),
                        },
                        1,
                    )
                } else {
                    failed(
                        RouteFailure::RateLimited {
                            retry_after: Some("600".to_string()),
                        },
                        1,
                    )
                }
            },
            &mut switches,
        );
        assert!(call.result.is_err());

        // The next call has no eligible route and reports the remembered error
        // instead of making another request.
        let mut attempts = 0;
        let call: crate::transport::TransportCall<String> = call_observing(
            &state,
            prepared,
            |route, _prepared, _stop| {
                attempts += 1;
                served(route, 1)
            },
            &mut switches,
        );
        assert_eq!(attempts, 0);
        assert!(call.result.is_err());
        // The retained provider error survives the call, and the trace names
        // the route the turn would have been served by.
        assert!(state.last_error().is_some());
        assert_eq!(call.trace.last_attempted_model.as_deref(), Some("fallback"));
    }

    #[test]
    fn each_route_is_attempted_at_most_once_per_call() {
        let state = RouteState::with_clock(
            vec![route("primary"), route("fallback"), route("third")],
            Clock::fixed(0),
        );
        let mut attempts = Vec::new();
        let call: crate::transport::TransportCall<String> =
            call(&state, prepared, |route, _prepared, _stop| {
                attempts.push(route.model.clone());
                failed(
                    RouteFailure::EmptyPool {
                        retry_after: Some("60".to_string()),
                    },
                    1,
                )
            });

        assert_eq!(attempts, vec!["primary", "fallback", "third"]);
        assert!(call.result.is_err());
        assert_eq!(call.attempts, 3);
    }

    #[test]
    fn reply_content_that_already_started_refuses_a_route_switch() {
        let state =
            RouteState::with_clock(vec![route("primary"), route("fallback")], Clock::fixed(0));
        let mut attempts = 0;
        let mut switches = Vec::new();
        let call: crate::transport::TransportCall<String> = call_observing(
            &state,
            prepared,
            |_route, _prepared, _stop| {
                attempts += 1;
                RouteAttempt {
                    result: Err(LegError::Transport("stream broke".to_string())),
                    attempts: 1,
                    failure: Some(RouteFailure::EmptyPool { retry_after: None }),
                    content_started: true,
                }
            },
            &mut switches,
        );

        assert_eq!(attempts, 1);
        assert!(call.result.is_err());
        assert!(call.trace.switches.is_empty());
        assert!(switches.is_empty());
    }

    #[test]
    fn a_single_route_keeps_the_ordinary_failure_behavior() {
        let state = RouteState::with_clock(vec![route("primary")], Clock::fixed(0));
        let mut switches = Vec::new();
        let mut requests = 0;
        let call: crate::transport::TransportCall<String> = call_observing(
            &state,
            prepared,
            |_route, _prepared, stop_on_empty_pool| {
                requests += 1;
                // Without another route the ordinary retries still run.
                assert!(!stop_on_empty_pool);
                failed(
                    RouteFailure::EmptyPool {
                        retry_after: Some("60".to_string()),
                    },
                    1,
                )
            },
            &mut switches,
        );

        assert!(call.result.is_err());
        assert!(call.trace.switches.is_empty());
        assert!(switches.is_empty());
        // The sole route is not held out, so the next call reaches it again.
        assert_eq!(state.cooldown_until_ms(0), None);
        let mut requests = 0;
        let call: crate::transport::TransportCall<String> = call_observing(
            &state,
            prepared,
            |_route, _prepared, _stop| {
                requests += 1;
                failed_plain(1)
            },
            &mut switches,
        );
        assert_eq!(requests, 1);
        assert!(call.result.is_err());
        assert!(switches.is_empty());
    }

    #[test]
    fn two_routes_with_the_same_model_record_one_switch() {
        let mut first = route("shared-model");
        first.credential = Credential::ApiKey("key-a".to_string());
        let mut second = route("shared-model");
        second.credential = Credential::ApiKey("key-b".to_string());
        let state = RouteState::with_clock(vec![first, second], Clock::fixed(0));
        let mut switches = Vec::new();
        let call: crate::transport::TransportCall<String> = call_observing(
            &state,
            prepared,
            |route, _prepared, _stop| {
                if route.credential == Credential::ApiKey("key-a".to_string()) {
                    failed(
                        RouteFailure::EmptyPool {
                            retry_after: Some("60".to_string()),
                        },
                        1,
                    )
                } else {
                    served(route, 1)
                }
            },
            &mut switches,
        );

        assert_eq!(call.result.expect("served"), "shared-model");
        // The route identity changed even though the model did not.
        assert_eq!(switches.len(), 1);
        assert_eq!(switches[0].from_model, "shared-model");
        assert_eq!(switches[0].to_model, "shared-model");
        assert_eq!(switches[0].reason, RouteSwitchReason::EmptyPool);
        assert_eq!(call.trace.switches.len(), 1);
    }

    #[test]
    fn gateway_markers_choose_the_right_failure_class() {
        assert!(is_empty_pool_response(
            503,
            r#"{"error":"all backends rate-limited"}"#
        ));
        assert!(!is_empty_pool_response(429, "all backends rate-limited"));
        assert!(is_same_member_throttle(
            503,
            r#"{"error":"backend throttled; same member"}"#
        ));
        assert!(!is_same_member_throttle(
            503,
            r#"{"error":"all backends rate-limited"}"#
        ));

        assert_eq!(
            classify_gateway_failure(503, "all backends rate-limited", Some("5".to_string())),
            Some(RouteFailure::EmptyPool {
                retry_after: Some("5".to_string())
            })
        );
        assert_eq!(
            classify_gateway_failure(429, "slow down", None),
            Some(RouteFailure::RateLimited { retry_after: None })
        );
        // A short throttle on the same member leaves the route in place.
        assert_eq!(
            classify_gateway_failure(503, "backend throttled; same member", None),
            None
        );
        assert_eq!(classify_gateway_failure(500, "boom", None), None);
    }

    #[test]
    fn a_deterministic_rejection_carries_no_route_failure() {
        assert!(is_deterministic_rejection(
            &LegError::ImageInputUnsupported {
                provider: "anthropic".to_string(),
                model: "claude-test".to_string(),
            }
        ));
        assert!(!is_deterministic_rejection(&LegError::RateLimited(
            "gateway said no".to_string()
        )));
    }

    #[test]
    fn the_cooldown_follows_retry_after_and_falls_back_to_five_minutes() {
        assert_eq!(cooldown_until_ms(Some("30"), 1_000), 31_000);
        assert_eq!(cooldown_until_ms(None, 1_000), 1_000 + 300_000);
        assert_eq!(
            cooldown_until_ms(Some("not a delay"), 1_000),
            1_000 + 300_000
        );

        // An HTTP-date `Retry-After` is measured from the given instant.
        let now = 1_700_000_000_000_u64;
        let date = httpdate::fmt_http_date(
            std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(now / 1_000 + 45),
        );
        assert_eq!(cooldown_until_ms(Some(&date), now), now + 45_000);
    }

    #[test]
    fn the_trace_reports_the_terminal_serving_model() {
        let trace = CallTrace::default();
        assert_eq!(trace.request_model("primary"), "primary");

        let trace = CallTrace {
            last_attempted_model: Some("fallback".to_string()),
            ..CallTrace::default()
        };
        assert_eq!(trace.request_model("primary"), "fallback");

        let trace = CallTrace {
            last_successful_model: Some("fallback".to_string()),
            last_attempted_model: Some("third".to_string()),
            ..CallTrace::default()
        };
        assert_eq!(trace.request_model("primary"), "fallback");
    }

    #[test]
    fn the_state_forgets_a_route_once_its_cooldown_is_cleared() {
        let state = RouteState::with_clock(vec![route("primary")], Clock::fixed(0));
        state.set_cooldown(0, 10);
        assert_eq!(state.cooldown_until_ms(0), Some(10));
        state.clear_cooldown(0);
        assert_eq!(state.cooldown_until_ms(0), None);
    }

    #[test]
    fn the_last_selected_route_is_remembered_across_calls() {
        let state =
            RouteState::with_clock(vec![route("primary"), route("fallback")], Clock::fixed(0));
        state.set_last_selected(1, "fallback");
        assert_eq!(state.last_selected_model().as_deref(), Some("fallback"));
        assert_eq!(state.last_selected_index(), Some(1));
    }

    #[test]
    fn the_remembered_error_is_retained_across_calls() {
        let state = RouteState::with_clock(vec![route("primary")], Clock::fixed(0));
        assert!(state.last_error().is_none());
        state.remember_error(&LegError::RateLimited("no quota".to_string()));
        assert!(state.last_error().is_some());
        // The error is kept, so a later call can still report it.
        assert!(state.last_error().is_some());
    }

    #[test]
    fn a_prepare_failure_is_reported_without_a_request() {
        let state = RouteState::with_clock(vec![route("primary")], Clock::fixed(0));
        let mut attempts = 0;
        let call: crate::transport::TransportCall<String> = call(
            &state,
            |_route| Err(LegError::Config("bad body".to_string())),
            |_route, _prepared, _stop| {
                attempts += 1;
                unreachable!("no request is made when the body cannot be built")
            },
        );
        assert_eq!(attempts, 0);
        assert!(call.result.is_err());
    }

    #[test]
    fn the_failed_route_keeps_its_cooldown_after_the_call() {
        let state =
            RouteState::with_clock(vec![route("primary"), route("fallback")], Clock::fixed(0));
        let call: crate::transport::TransportCall<String> =
            call(&state, prepared, |route, _prepared, _stop| {
                if route.model == "primary" {
                    failed(
                        RouteFailure::EmptyPool {
                            retry_after: Some("60".to_string()),
                        },
                        1,
                    )
                } else {
                    served(route, 1)
                }
            });
        assert_eq!(call.result.expect("served"), "fallback");
        assert_eq!(state.cooldown_until_ms(0), Some(60_000));
        assert_eq!(state.cooldown_until_ms(1), None);
    }

    /// A route whose own window cannot carry the shared context policy.
    fn unfit_route(model: &str, window_tokens: u64) -> Route {
        Route {
            context: RouteContext::Unfit { window_tokens },
            ..route(model)
        }
    }

    /// A budget a route serves the request with.
    fn budget(window_tokens: u64) -> ContextBudget {
        ContextBudget {
            window_tokens,
            reserve_tokens: 32_000,
            keep_recent_tokens: 8_192,
        }
    }

    /// A planner that reports a route with an unfit window as unfit and
    /// serves every other route with the same request.
    struct WindowPlanner;

    impl RoutePlanner for WindowPlanner {
        fn decide(&mut self, candidate: &Candidate<'_>) -> Result<Decision> {
            match candidate.context {
                RouteContext::Unfit { window_tokens } => Ok(Decision::ContextUnfit {
                    reason: format!(
                        "its own context window of {window_tokens} tokens cannot carry the shared context policy"
                    ),
                }),
                _ => Ok(Decision::Serve(RouteRequest::Serving {
                    messages: Arc::from(Vec::new()),
                    system_prompt: crate::transport::ServingPrompt::Configured,
                    streaming: false,
                })),
            }
        }

        fn after_summary(&mut self, _reply: &dyn ReplyText) -> Result<Decision> {
            Err(LegError::Config(
                "this planner sends no internal summary".to_string(),
            ))
        }

        fn commit(&mut self) {}

        fn discard(&mut self) {}
    }

    /// Runs a call whose planner reports a route with an unfit window as
    /// unfit, collecting the switches it reports.
    fn call_windowed<T, Prepare, Send>(
        state: &RouteState,
        prepare: Prepare,
        send: Send,
        switches: &mut Vec<RouteSwitch>,
    ) -> crate::transport::TransportCall<T>
    where
        T: ReplyText,
        Prepare: FnMut(&Route) -> Result<PreparedRequest>,
        Send: FnMut(&Route, &PreparedRequest, bool) -> RouteAttempt<T>,
    {
        let mut prepare = prepare;
        let mut send = send;
        let mut observer = |switch: &RouteSwitch| {
            switches.push(switch.clone());
            Ok(())
        };
        let mut planner = WindowPlanner;
        call_with_routes(
            state,
            &mut planner,
            |route, _request| {
                prepare(route).map(|prepared| RouteCall {
                    prepared,
                    streaming: false,
                    max_tokens: 0,
                    has_images: false,
                })
            },
            |route, call, stop_on_empty_pool| send(route, &call.prepared, stop_on_empty_pool),
            &mut observer,
        )
    }

    #[test]
    fn an_unfit_route_is_skipped_without_a_request() {
        let state = RouteState::with_clock(
            vec![
                unfit_route("primary", 1_000_000),
                budgeted_route("fallback", budget(256_000)),
            ],
            Clock::fixed(0),
        );
        let mut served_models = Vec::new();
        let mut switches = Vec::new();
        let call: crate::transport::TransportCall<String> = call_windowed(
            &state,
            prepared,
            |route, _prepared, _stop| {
                served_models.push(route.model.clone());
                served(route, 1)
            },
            &mut switches,
        );

        assert_eq!(call.result.expect("served"), "fallback");
        // The skipped route never reached the provider.
        assert_eq!(served_models, vec!["fallback".to_string()]);
        assert_eq!(call.attempts, 1);
        // The skipped route is not the selected route and leaves no cooldown
        // behind.
        assert_eq!(state.last_selected_index(), Some(1));
        assert_eq!(state.cooldown_until_ms(0), None);
        // One switch names the skipped route and precedes its request.
        assert_eq!(call.trace.switches.len(), 1);
        let switch = &call.trace.switches[0];
        assert_eq!(switch.from_model, "primary");
        assert_eq!(switch.to_model, "fallback");
        assert_eq!(switch.reason, RouteSwitchReason::ContextUnfit);
        assert_eq!(switches.len(), 1);
    }

    #[test]
    fn a_route_that_already_serves_the_turn_emits_no_switch() {
        let state = RouteState::with_clock(
            vec![
                unfit_route("primary", 1_000_000),
                budgeted_route("fallback", budget(256_000)),
            ],
            Clock::fixed(0),
        );
        // The fallback served the previous call.
        state.set_last_selected(1, "fallback");
        let mut switches = Vec::new();
        let call: crate::transport::TransportCall<String> = call_windowed(
            &state,
            prepared,
            |route, _prepared, _stop| served(route, 1),
            &mut switches,
        );

        assert_eq!(call.result.expect("served"), "fallback");
        // The serving route did not change, so no switch is reported.
        assert!(switches.is_empty());
        assert!(call.trace.switches.is_empty());
    }

    #[test]
    fn no_route_that_fits_names_every_window() {
        let state = RouteState::with_clock(
            vec![
                unfit_route("primary", 1_000_000),
                unfit_route("fallback", 256_000),
            ],
            Clock::fixed(0),
        );
        let mut requests = 0;
        let call: crate::transport::TransportCall<String> = call_windowed(
            &state,
            prepared,
            |_route, _prepared, _stop| {
                requests += 1;
                unreachable!("no route can carry the request")
            },
            &mut Vec::new(),
        );

        assert_eq!(requests, 0);
        let error = call.result.expect_err("no route fits");
        assert!(matches!(error, LegError::ContextWindow(_)), "{error:?}");
        let message = error.to_string();
        assert!(message.contains("primary"), "{message}");
        assert!(message.contains("1000000 tokens"), "{message}");
        assert!(message.contains("fallback"), "{message}");
        assert!(message.contains("256000 tokens"), "{message}");
        // No route served, so no switch was reported.
        assert!(call.trace.switches.is_empty());
    }
}
