//! Native OpenAI Responses API endpoint (`/v1/responses`).

use axum::{
    body::Body,
    extract::State,
    http::{header::CONTENT_TYPE, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use futures_util::StreamExt;
use serde_json::Value;
use std::sync::Arc;
use std::time::Instant;

use crate::config::ProviderConfig;
use crate::router::SHARED_CLIENT;
use crate::AppState;

/// Stoke gateway auth for this endpoint, split from the upstream credential.
///
/// The inbound `x-stoke-key` header is the gateway identity and is
/// authoritative when present; `Authorization` carries the *provider*
/// credential (e.g. the client's ChatGPT OAuth token) and is only consulted as
/// legacy Stoke auth when `x-stoke-key` is absent. Header values are never
/// logged or echoed — only the validated key name flows back to the budget
/// meter.
pub fn validate_gateway_headers(auth: &crate::budget::Auth, headers: &HeaderMap) -> Option<String> {
    auth.validate_gateway_headers(headers)
}

/// Subscription admission bypass, decided once for the whole request.
///
/// A `codex_subscription` provider bills through the operator's flat ChatGPT
/// plan, so the dollar machinery does not apply to it: no pricing admission,
/// no spend reservation, no `record_spend`/`record_spend_estimated`, no stream
/// meter, and no `x-stoke-cost` response header. Everything else — auth,
/// budget check, rate limits, loop detection, OAuth destination pinning —
/// still runs exactly as for regular providers.
///
/// This is an explicit handler-level bypass, deliberately NOT expressed via
/// `cost::is_free_tier`: a subscription is not owned hardware, and classing it
/// as free would let stream_fusion treat subscription traffic as local.
pub fn subscription_bypasses_spend_accounting(provider: &ProviderConfig) -> bool {
    provider.is_subscription()
}

/// Whether a successful response for this provider carries `x-stoke-cost`.
///
/// Subscription responses bill zero API dollars, so reporting a dollar figure
/// would be a lie; regular responses keep the header.
pub fn response_emits_cost_header(provider: &ProviderConfig) -> bool {
    !subscription_bypasses_spend_accounting(provider)
}

/// The billing-mode header on successful subscription responses. Absent for
/// regular providers, which are metered in dollars and say so via
/// `x-stoke-cost`.
pub const BILLING_MODE_HEADER: &str = "x-stoke-billing-mode";
pub const SUBSCRIPTION_BILLING_MODE: &str = "chatgpt_subscription";

/// Cached and total input tokens of a Responses answer, when reported.
fn cached_input(response: &Value) -> Option<(u64, u64)> {
    let usage = response.get("usage")?;
    let cached = usage.get("input_tokens_details")?.get("cached_tokens")?.as_u64()?;
    Some((cached, usage.get("input_tokens")?.as_u64()?))
}

fn with_headroom_status(mut response: Response, status: crate::plugins::HeadroomStatus) -> Response {
    response.headers_mut().insert(
        "x-stoke-headroom",
        HeaderValue::from_static(status.as_str()),
    );
    response
}

/// Record a dashboard decision for a finished `/v1/responses` request.
///
/// `DashboardEvent.cost_usd` is a mandatory f64 that the dashboard renders as
/// dollar spend. Subscription traffic bills through the flat plan — its only
/// true cost figure would be $0.00, which must never be presented as API
/// spend — so until the event schema can express a non-dollar billing mode,
/// subscription requests get a zero-marginal receipt (request-count metadata)
/// and no dollar-valued decision event at all.
fn record_metered_decision(
    dashboard: &crate::dashboard::Dashboard,
    provider: &ProviderConfig,
    outcome: crate::dashboard::Outcome,
    model: &str,
    reason: impl Into<String>,
    cost_usd: f64,
    elapsed_ms: u64,
) {
    if subscription_bypasses_spend_accounting(provider) {
        return;
    }
    // Same event `crate::record_decision` would emit for this endpoint; the
    // dashboard handle is passed directly so the skip-decision branch above
    // is testable without a full AppState.
    dashboard.record(crate::dashboard::EventInput {
        outcome,
        model: model.to_string(),
        route: "responses".to_string(),
        provider: provider.name.clone(),
        reason: reason.into(),
        cost_usd,
        elapsed_ms,
    });
}

pub async fn responses(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut receipt = crate::visitors::Receipt::default();
    let response = serve_responses(state, headers, body, &mut receipt).await;
    receipt.attach(api_error(response).await)
}

/// Responses clients parse errors as `{"error": {...}}`. A plain-text refusal
/// produced by Stoke (or a plain-text upstream body) is wrapped in that shape;
/// a JSON error body is kept. Status and headers are unchanged.
async fn api_error(response: Response) -> Response {
    let status = response.status();
    let plain = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_none_or(|value| value.starts_with("text/plain"));
    if status.is_success() || !plain {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 64 * 1024).await.unwrap_or_default();
    let error = match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) if value.get("error").is_some() => value,
        _ => {
            let kind = match status.as_u16() {
                401 => "authentication_error",
                403 => "permission_error",
                429 => "rate_limit_error",
                400..=499 => "invalid_request_error",
                _ => "api_error",
            };
            serde_json::json!({"error": {
                "message": String::from_utf8_lossy(&bytes), "type": kind, "code": null, "param": null,
            }})
        }
    };
    parts.headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(error.to_string()))
}

async fn serve_responses(
    state: AppState,
    headers: HeaderMap,
    mut body: Value,
    receipt: &mut crate::visitors::Receipt,
) -> Response {
    let api_key = match validate_gateway_headers(&state.auth, &headers) {
        Some(key) => key,
        None => return (StatusCode::UNAUTHORIZED, "Invalid or missing API key").into_response(),
    };
    if let Err(error) = crate::security::native_policy(&state.config) {
        return (StatusCode::FORBIDDEN, error).into_response();
    }
    let (max_output_tokens, copies) = match crate::security::normalize(
        &mut body,
        "max_output_tokens",
        state.config.limits.assumed_max_output_tokens,
        state.config.limits.max_n_samples,
        false,
    ) {
        Ok(values) => values,
        Err(error) => return (StatusCode::BAD_REQUEST, error).into_response(),
    };

    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if model.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            "Responses request requires a model",
        )
            .into_response();
    }
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);

    let prompt_text = extract_prompt_text(&body);
    let prompt_hash = {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(model.as_bytes());
        hash.update(prompt_text.as_bytes());
        hex::encode(hash.finalize())
    };
    *receipt = match state.budget.visitors.admit(
        &state.budget, &api_key, &headers, &prompt_hash, &prompt_text,
        |_| {},
    ).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };

    let provider = match responses_provider_for_model(&state.config.providers, &model) {
        Some(provider) => provider,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                "No OpenAI-compatible provider configured for model",
            )
                .into_response()
        }
    };
    let capped_metered = crate::security::capped(&state.config, &api_key)
        && !subscription_bypasses_spend_accounting(provider)
        && crate::cost::global().is_metered(&provider.tier, &model)
        && crate::cost::global().is_priced(&model);
    let input_bound = if capped_metered {
        if let Err(error) = crate::security::normalize(
            &mut body,
            "max_output_tokens",
            state.config.limits.assumed_max_output_tokens,
            state.config.limits.max_n_samples,
            true,
        ) {
            return (StatusCode::BAD_REQUEST, error).into_response();
        }
        let replay_bound = state.config.pricing.responses_replay_context_tokens.get(&model).copied();
        let estimate = if crate::security::has_opaque_reasoning(&body) {
            match crate::security::remembered_replay_bound(&model, &body) {
                Some(bound) => Some(bound),
                None => count_input_tokens(provider, &body)
                    .await
                    .map(|n| n.saturating_add(n / 20).saturating_add(64)),
            }
        } else {
            None
        };
        match crate::security::responses_input_bound(&body, estimate, replay_bound) {
            Ok(bound) => bound,
            Err(error) => return (StatusCode::BAD_REQUEST, error).into_response(),
        }
    } else {
        crate::security::input_bound(&body)
    };
    // Price admission only gates metered dollar spend. A subscription provider
    // bills through the flat ChatGPT plan, so it is admitted without a price.
    if !subscription_bypasses_spend_accounting(provider) {
        if let Err(reason) = crate::cost::global().allows(&provider.tier, &model) {
            return (StatusCode::FORBIDDEN, reason).into_response();
        }
    }

    let max_output_tokens = body
        .get("max_output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(state.config.limits.assumed_max_output_tokens);
    let mut reservation = if subscription_bypasses_spend_accounting(provider)
        || !crate::cost::global().is_metered(&provider.tier, &model)
    {
        None
    } else {
        match state.budget.try_reserve(
            &api_key,
            crate::cost::global().max_cost(&model, input_bound, max_output_tokens) * copies as f64,
        ) {
            Ok(reservation) => reservation,
            Err(reason) => return crate::visitors::refused(reason),
        }
    };

    let codex_credential = if provider.is_subscription() {
        let url = match dispatch_url(provider) {
            Ok(url) => url,
            Err(reason) => return (StatusCode::FORBIDDEN, reason).into_response(),
        };
        if let Err(reason) = crate::subscription::validate_oauth_destination(&url, "chatgpt.com") {
            return (StatusCode::FORBIDDEN, reason).into_response();
        }
        match resolve_codex_credential(&api_key, &headers) {
            Ok(credential) => Some(credential),
            Err(reason) => return (StatusCode::SERVICE_UNAVAILABLE, reason).into_response(),
        }
    } else {
        None
    };

    if stream {
        return forward_stream(
            &state,
            &api_key,
            provider,
            &model,
            &body,
            &headers,
            reservation,
            codex_credential.as_ref(),
        )
        .await;
    }
    let started = Instant::now();
    let url = match dispatch_url(provider) {
        Ok(url) => url,
        Err(reason) => return (StatusCode::FORBIDDEN, reason).into_response(),
    };
    let headroom = state.plugins.headroom_filter(&body).await;
    let headroom_status = headroom.status;
    let body = headroom.body;
    let request = if provider.is_subscription() {
        if let Err(reason) = crate::subscription::validate_oauth_destination(&url, "chatgpt.com") {
            return (StatusCode::FORBIDDEN, reason).into_response();
        }
        build_codex_request(
            &url,
            &body,
            &headers,
            codex_credential.expect("subscription credential resolved before request"),
        )
    } else {
        openai_request(provider, &url, &body, &headers)
    };
    crate::security::dispatch(&mut reservation);
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => {
            record_metered_decision(
                &state.dashboard,
                provider,
                crate::dashboard::Outcome::Failed,
                &model,
                format!("Responses request failed: {error}"),
                0.0,
                started.elapsed().as_millis() as u64,
            );
            let output = (
                StatusCode::BAD_GATEWAY,
                format!("Responses request failed: {error}"),
            )
                .into_response();
            return with_headroom_status(output, headroom_status);
        }
    };
    let status = response.status();
    let response_body: Value = match response.json().await {
        Ok(value) => value,
        Err(error) => {
            let output = (
                StatusCode::BAD_GATEWAY,
                format!("Invalid Responses API response: {error}"),
            )
                .into_response();
            return with_headroom_status(output, headroom_status);
        }
    };
    let usage = crate::security::usage(response_body.get("usage"), "input_tokens", "output_tokens");
    if status.is_success() && usage.is_some() && !subscription_bypasses_spend_accounting(provider) {
        crate::security::remember_reasoning(&model, &response_body);
    }
    // Dollar accounting only applies to metered providers. Subscription
    // traffic bills through the flat plan — no spend recorded, no dollar
    // header; it announces its billing mode instead.
    let cost_usd = if subscription_bypasses_spend_accounting(provider) {
        0.0
    } else {
        let cost = if !crate::cost::global().is_metered(&provider.tier, &model) {
            0.0
        } else {
            crate::cost::global()
                .calculate(&model, usage.as_ref())
                .cost_usd
        };
        match crate::security::settle(
            &state.budget,
            &api_key,
            reservation.take(),
            if !crate::cost::global().is_metered(&provider.tier, &model) {
                0.0
            } else if usage.is_some() {
                cost
            } else {
                crate::cost::global().max_cost(&model, input_bound, max_output_tokens) * copies as f64
            },
            status.is_success() && usage.is_some(),
        ) {
            Ok(settled) => settled,
            Err(error) => return (StatusCode::SERVICE_UNAVAILABLE, error).into_response(),
        }
    };
    state
        .budget
        .record_receipt(subscription_bypasses_spend_accounting(provider), cost_usd);
    record_metered_decision(
        &state.dashboard,
        provider,
        if status.is_success() {
            crate::dashboard::Outcome::Allowed
        } else {
            crate::dashboard::Outcome::Failed
        },
        &model,
        match (status.is_success(), cached_input(&response_body)) {
            (true, Some((cached, input))) => format!("Responses API response · {cached} of {input} input tokens cached"),
            (true, None) => "Responses API response".to_string(),
            (false, _) => "Responses API upstream rejected the request".to_string(),
        },
        cost_usd,
        started.elapsed().as_millis() as u64,
    );

    let mut output = Json(response_body).into_response();
    *output.status_mut() = status;
    if response_emits_cost_header(provider) {
        if let Ok(value) = format!("{cost_usd:.6}").parse() {
            output.headers_mut().insert("x-stoke-cost", value);
        }
    } else if status.is_success() {
        if let Ok(value) = SUBSCRIPTION_BILLING_MODE.parse() {
            output.headers_mut().insert(BILLING_MODE_HEADER, value);
        }
    }
    if let Ok(value) = provider.name.parse() {
        output.headers_mut().insert("x-stoke-node", value);
    }
    output.headers_mut().insert(
        "x-stoke-headroom",
        HeaderValue::from_static(headroom_status.as_str()),
    );
    output
}

struct ResponsesStreamMeter {
    budget: Arc<crate::budget::BudgetGuard>,
    api_key: String,
    model: String,
    usage: crate::sse::UsageScanner,
    prompt_tokens_est: u64,
    _reservation: Option<crate::budget::SpendReservation>,
}

impl Drop for ResponsesStreamMeter {
    fn drop(&mut self) {
        let (usage, measured) = match self.usage.usage() {
            Some(usage) => {
                if let Some(minted) = self.usage.completed_reasoning() {
                    crate::security::remember_reasoning(&self.model, minted);
                }
                (usage, true)
            }
            None => (
                crate::sse::Usage {
                    prompt_tokens: self.prompt_tokens_est,
                    completion_tokens: self.usage.frames(),
                },
                false,
            ),
        };
        let cost = crate::cost::global()
            .calculate(&self.model, Some(&usage.to_openai_json()))
            .cost_usd;
        let _ = crate::security::settle(
            &self.budget,
            &self.api_key,
            self._reservation.take(),
            cost,
            measured,
        )
        .map_err(|error| tracing::error!("Responses stream settlement failed: {error}"));
    }
}

async fn forward_stream(
    state: &AppState,
    api_key: &str,
    provider: &ProviderConfig,
    model: &str,
    body: &Value,
    headers: &HeaderMap,
    mut reservation: Option<crate::budget::SpendReservation>,
    codex_credential: Option<&CodexCredential>,
) -> Response {
    let started = Instant::now();
    let url = match dispatch_url(provider) {
        Ok(url) => url,
        Err(reason) => return (StatusCode::FORBIDDEN, reason).into_response(),
    };
    if provider.is_subscription() {
        if let Err(reason) = crate::subscription::validate_oauth_destination(&url, "chatgpt.com") {
            record_metered_decision(
                &state.dashboard,
                provider,
                crate::dashboard::Outcome::Failed,
                model,
                format!("Responses stream refused: {reason}"),
                0.0,
                started.elapsed().as_millis() as u64,
            );
            return (StatusCode::FORBIDDEN, reason).into_response();
        }
    }
    let headroom = state.plugins.headroom_filter(body).await;
    let headroom_status = headroom.status;
    let body = headroom.body;
    let request = if provider.is_subscription() {
        build_codex_request(
            &url,
            &body,
            headers,
            codex_credential
                .expect("subscription credential resolved before stream")
                .clone(),
        )
    } else {
        openai_request(provider, &url, &body, headers)
    };
    crate::security::dispatch(&mut reservation);
    match request.send().await {
        Ok(response) if response.status().is_success() => {
            record_metered_decision(
                &state.dashboard,
                provider,
                crate::dashboard::Outcome::Allowed,
                model,
                "Responses API stream opened",
                0.0,
                started.elapsed().as_millis() as u64,
            );
            let mut reservation = reservation;
            // Subscription streams bill through the flat plan: no meter, no
            // reservation hold, no record_spend. The old `is_free_tier` gate
            // here is exactly what let stream_fusion race subscription as
            // local, so the bypass is stated explicitly instead.
            let mut meter =
                (!subscription_bypasses_spend_accounting(provider)).then(|| ResponsesStreamMeter {
                    budget: state.budget.clone(),
                    api_key: api_key.to_string(),
                    model: model.to_string(),
                    usage: crate::sse::UsageScanner::new(crate::sse::Wire::Responses),
                    prompt_tokens_est: (extract_prompt_text(&body).len() / 4) as u64,
                    _reservation: reservation.take(),
                });
            let upstream_content_type = response.headers().get(CONTENT_TYPE).cloned();
            let stream = response.bytes_stream().map(move |chunk| {
                if let (Ok(bytes), Some(meter)) = (&chunk, meter.as_mut()) {
                    meter.usage.feed(bytes);
                }
                chunk
            });
            let mut output = Response::builder()
                .header(
                    "content-type",
                    stream_content_type(provider.is_subscription(), upstream_content_type.as_ref()),
                )
                .header("cache-control", "no-cache")
                .header("x-stoke-headroom", headroom_status.as_str())
                .body(Body::from_stream(stream))
                .unwrap();
            output
                .headers_mut()
                .extend(successful_stream_disclosure_headers(provider));
            output
        }
        Ok(response) => {
            let status =
                StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let text = response.text().await.unwrap_or_default();
            record_metered_decision(
                &state.dashboard,
                provider,
                crate::dashboard::Outcome::Failed,
                model,
                format!("Responses API upstream returned {status}"),
                0.0,
                started.elapsed().as_millis() as u64,
            );
            let output = (status, text).into_response();
            with_headroom_status(output, headroom_status)
        }
        Err(error) => {
            record_metered_decision(
                &state.dashboard,
                provider,
                crate::dashboard::Outcome::Failed,
                model,
                format!("Responses API stream failed: {error}"),
                0.0,
                started.elapsed().as_millis() as u64,
            );
            let output = (
                StatusCode::BAD_GATEWAY,
                format!("Responses API stream failed: {error}"),
            )
                .into_response();
            with_headroom_status(output, headroom_status)
        }
    }
}

/// Size an encrypted-reasoning replay with the provider's billing-free
/// input-token counter. Reached only after auth, loop, rate and exhausted-budget
/// checks; any failure returns `None` and the full-context reserve applies.
async fn count_input_tokens(provider: &ProviderConfig, body: &Value) -> Option<u64> {
    if provider.is_subscription() {
        return None;
    }
    let fields = [
        "model",
        "input",
        "instructions",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "reasoning",
        "text",
    ];
    let request: serde_json::Map<String, Value> = fields
        .iter()
        .filter_map(|field| body.get(*field).map(|value| (field.to_string(), value.clone())))
        .collect();
    let response = (&*SHARED_CLIENT)
        .post(format!("{}/input_tokens", responses_url(provider)))
        .bearer_auth(provider.resolve_api_key())
        .timeout(std::time::Duration::from_secs(10))
        .json(&Value::Object(request))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json::<Value>().await.ok()?.get("input_tokens")?.as_u64()
}

/// Build the upstream request for a regular (API-key) provider.
///
/// The client's own credential and account identity never travel: the
/// Authorization header is replaced with the configured provider key and the
/// client's ChatGPT account header is dropped. Codex/OpenAI feature metadata
/// (openai-*, x-openai-*, x-codex-*, originator/version) is preserved.
fn openai_request(
    provider: &ProviderConfig,
    url: &str,
    body: &Value,
    inbound: &HeaderMap,
) -> reqwest::RequestBuilder {
    let mut request = (&*SHARED_CLIENT)
        .post(url)
        .bearer_auth(provider.resolve_api_key())
        .header("content-type", "application/json")
        .json(&cacheable_instructions(url, body));

    for (name, value) in inbound {
        let name = name.as_str();
        if name == "authorization" || name == "chatgpt-account-id" || name == "x-stoke-key" {
            continue;
        }
        if name.starts_with("openai-")
            || name.starts_with("x-openai-")
            || name.starts_with("x-codex-")
            || name == "originator"
            || name == "version"
        {
            request = request.header(name, value);
        }
    }
    request
}

/// OpenAI defines Responses `instructions` as a leading developer message, but
/// gpt-6.2-sol never serves that field from the prompt cache while the same
/// message is cached. For the OpenAI API, send them as that message, built the
/// same way every time, so an identical client prefix stays identical upstream.
/// Other OpenAI-compatible servers get the body unchanged.
fn cacheable_instructions(url: &str, body: &Value) -> Value {
    let openai = reqwest::Url::parse(url).is_ok_and(|url| url.host_str() == Some("api.openai.com"));
    let instructions = body.get("instructions").and_then(Value::as_str).filter(|text| !text.is_empty());
    let (true, Some(instructions), Some(fields)) = (openai, instructions, body.as_object()) else {
        return body.clone();
    };
    let developer = serde_json::json!({
        "role": "developer",
        "content": [{"type": "input_text", "text": instructions}],
    });
    let input = match body.get("input") {
        Some(Value::Array(items)) => std::iter::once(developer).chain(items.iter().cloned()).collect(),
        Some(text) => vec![developer, serde_json::json!({"role": "user", "content": text})],
        None => vec![developer],
    };
    let mut out = fields.clone();
    out.remove("instructions");
    out.insert("input".into(), Value::Array(input));
    Value::Object(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexAuthMode {
    GatewayOwned,
    ClientOAuth,
}

/// Select the upstream credential only from the already validated gateway
/// identity. This deliberately does not inspect token shape (JWT or otherwise).
fn select_codex_auth_mode(
    validated_gateway_key: &str,
    stoke_key: Option<&str>,
    authorization: Option<&str>,
) -> CodexAuthMode {
    let gateway_header_matches = stoke_key.map(str::trim) == Some(validated_gateway_key);
    let authorization_is_gateway = authorization
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        == Some(validated_gateway_key);
    if stoke_key.is_none() {
        if authorization_is_gateway {
            CodexAuthMode::GatewayOwned
        } else {
            CodexAuthMode::ClientOAuth
        }
    } else if gateway_header_matches && (authorization.is_none() || authorization_is_gateway) {
        CodexAuthMode::GatewayOwned
    } else {
        CodexAuthMode::ClientOAuth
    }
}

#[derive(Clone, PartialEq, Eq)]
enum CodexCredential {
    GatewayOwned {
        access_token: String,
        account_id: String,
    },
    ClientOAuth {
        authorization: String,
        account_id: Option<String>,
    },
}

fn resolve_codex_credential(
    validated_gateway_key: &str,
    inbound: &HeaderMap,
) -> Result<CodexCredential, String> {
    let stoke_key = inbound
        .get("x-stoke-key")
        .or_else(|| inbound.get("x-api-key"))
        .and_then(|value| value.to_str().ok());
    let authorization = inbound
        .get("authorization")
        .and_then(|value| value.to_str().ok());
    match select_codex_auth_mode(validated_gateway_key, stoke_key, authorization) {
        CodexAuthMode::GatewayOwned => {
            let (access_token, account_id) = crate::messages::load_codex_subscription_credential()?;
            Ok(CodexCredential::GatewayOwned {
                access_token,
                account_id,
            })
        }
        CodexAuthMode::ClientOAuth => Ok(CodexCredential::ClientOAuth {
            authorization: authorization
                .ok_or_else(|| "Codex OAuth credential is missing Authorization".to_string())?
                .to_string(),
            account_id: inbound
                .get("chatgpt-account-id")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
        }),
    }
}

fn build_codex_request(
    url: &str,
    body: &Value,
    inbound: &HeaderMap,
    credential: CodexCredential,
) -> reqwest::RequestBuilder {
    let mut request = (&*crate::subscription::OAUTH_CLIENT)
        .post(url)
        .header("content-type", "application/json")
        .json(body);
    match credential {
        CodexCredential::GatewayOwned {
            access_token,
            account_id,
        } => {
            request = request
                .bearer_auth(access_token)
                .header("chatgpt-account-id", account_id);
        }
        CodexCredential::ClientOAuth {
            authorization,
            account_id,
        } => {
            request = request.header("authorization", authorization);
            if let Some(account_id) = account_id {
                request = request.header("chatgpt-account-id", account_id);
            }
        }
    }
    for (name, value) in inbound {
        let name = name.as_str();
        if name == "authorization"
            || name == "chatgpt-account-id"
            || name == "x-stoke-key"
            || name == "x-api-key"
        {
            continue;
        }
        // session_id/conversation_id route the subscription backend's prompt cache.
        if name.starts_with("openai-")
            || name.starts_with("x-openai-")
            || name.starts_with("x-codex-")
            || name == "originator"
            || name == "version"
            || name == "session_id"
            || name == "conversation_id"
        {
            request = request.header(name, value);
        }
    }
    request
}

/// Select a Responses provider without pinning Stoke to a model catalog.
/// Explicit model declarations always win. A live-discovered Codex model may
/// be newer than the static config, so unclaimed GPT/Codex namespace IDs route
/// to codex_subscription. Everything else keeps the existing first-provider
/// fallback, excluding Anthropic-only providers.
fn responses_provider_for_model<'a>(
    providers: &'a [ProviderConfig],
    model: &str,
) -> Option<&'a ProviderConfig> {
    providers
        .iter()
        .find(|p| p.r#type != "anthropic" && p.models.iter().any(|m| m == model))
        .or_else(|| {
            if model.starts_with("gpt-") || model.starts_with("codex-") {
                providers.iter().find(|p| p.r#type == "codex_subscription")
            } else {
                None
            }
        })
        .or_else(|| providers.iter().find(|p| p.r#type != "anthropic"))
}

/// A `codex_subscription` provider may only target the exact ChatGPT Codex
/// backend; anything else is refused. Regular providers keep the generic
/// base-url logic.
fn dispatch_url(provider: &ProviderConfig) -> Result<String, String> {
    if provider.is_subscription() {
        crate::subscription::subscription_responses_endpoint(&provider.base_url)
    } else {
        Ok(responses_url(provider))
    }
}

/// The content-type for a proxied SSE stream. Subscription passthrough keeps
/// the upstream's own content type; regular providers keep the historical
/// fixed `text/event-stream`.
fn stream_content_type(is_subscription: bool, upstream: Option<&HeaderValue>) -> HeaderValue {
    if is_subscription {
        upstream
            .filter(|value| value.to_str().is_ok())
            .cloned()
            .unwrap_or_else(|| HeaderValue::from_static("text/event-stream"))
    } else {
        HeaderValue::from_static("text/event-stream")
    }
}

fn successful_stream_disclosure_headers(provider: &ProviderConfig) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Ok(value) = provider.name.parse() {
        headers.insert("x-stoke-node", value);
    }
    if !response_emits_cost_header(provider) {
        headers.insert(
            BILLING_MODE_HEADER,
            HeaderValue::from_static(SUBSCRIPTION_BILLING_MODE),
        );
    }
    headers
}

fn responses_url(provider: &ProviderConfig) -> String {
    let base = provider.base_url.trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{base}/responses")
    } else {
        format!("{base}/v1/responses")
    }
}

fn extract_prompt_text(body: &Value) -> String {
    fn collect(value: &Value, parts: &mut Vec<String>) {
        match value {
            Value::String(text) => parts.push(text.clone()),
            Value::Array(items) => {
                for item in items {
                    collect(item, parts);
                }
            }
            Value::Object(object) => {
                for key in ["text", "content", "output"] {
                    if let Some(value) = object.get(key) {
                        collect(value, parts);
                    }
                }
            }
            _ => {}
        }
    }

    let mut parts = Vec::new();
    if let Some(instructions) = body.get("instructions").and_then(Value::as_str) {
        parts.push(instructions.to_string());
    }
    if let Some(input) = body.get("input") {
        collect(input, &mut parts);
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue};
    use serde_json::json;

    fn provider(base_url: &str) -> ProviderConfig {
        ProviderConfig {
            name: "openai".into(),
            r#type: "openai".into(),
            base_url: base_url.into(),
            api_key: "upstream-key".into(),
            api_key_env: String::new(),
            models: vec!["gpt-test".into()],
            tier: "cloud".into(),
        }
    }

    #[test]
    fn url_appends_v1_responses_once() {
        assert_eq!(
            responses_url(&provider("https://api.openai.com")),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            responses_url(&provider("https://api.openai.com/v1")),
            "https://api.openai.com/v1/responses"
        );
    }

    #[test]
    fn codex_headers_reach_openai_without_client_authorization() {
        let mut inbound = HeaderMap::new();
        inbound.insert("authorization", "Bearer stoke-client-key".parse().unwrap());
        inbound.insert("openai-beta", "responses=experimental".parse().unwrap());
        inbound.insert("originator", "codex_cli_rs".parse().unwrap());
        inbound.insert("x-codex-turn-metadata", "turn-1".parse().unwrap());

        let request = openai_request(
            &provider("https://api.openai.com"),
            "https://api.openai.com/v1/responses",
            &json!({"model": "gpt-test", "input": "hello"}),
            &inbound,
        )
        .build()
        .unwrap();

        assert_eq!(request.headers()["authorization"], "Bearer upstream-key");
        assert_eq!(request.headers()["openai-beta"], "responses=experimental");
        assert_eq!(request.headers()["originator"], "codex_cli_rs");
        assert_eq!(request.headers()["x-codex-turn-metadata"], "turn-1");
    }

    fn sent(request: reqwest::Request) -> String {
        String::from_utf8(request.body().unwrap().as_bytes().unwrap().to_vec()).unwrap()
    }

    #[test]
    fn openai_instructions_reach_upstream_as_an_identical_cacheable_prefix() {
        let instructions = "You are ZOE. Keep answers short.\n".repeat(600);
        let schema = json!({"format": {"type": "json_schema", "name": "reply", "schema": {"type": "object"}}});
        let turn = |text: &str| json!({"role": "user", "content": [{"type": "input_text", "text": text}]});
        let developer = json!({"role": "developer", "content": [{"type": "input_text", "text": instructions}]});
        let url = "https://api.openai.com/v1/responses";
        let bodies: Vec<String> = ["What now?", "Hello, I did my walk after all!"]
            .iter()
            .map(|last| {
                let body = json!({"model": "gpt-test", "instructions": instructions, "store": false,
                    "input": [turn("Hi"), turn(last)], "text": schema, "prompt_cache_key": "zoe-brain"});
                sent(openai_request(&provider("https://api.openai.com"), url, &body, &HeaderMap::new()).build().unwrap())
            })
            .collect();
        for body in &bodies {
            let value: Value = serde_json::from_str(body).unwrap();
            assert!(value.get("instructions").is_none());
            assert_eq!(value["input"][0], developer);
            assert_eq!(value["input"][1], turn("Hi"));
            assert_eq!(value["text"], schema);
            assert_eq!(value["prompt_cache_key"], "zoe-brain");
        }
        // Byte-identical up to the message that differs: nothing per-request precedes it.
        let prefix = |body: &str, text: &str| body[..body.find(&format!("\"{text}\"")).unwrap()].to_string();
        let shared = prefix(&bodies[0], "What now?");
        assert!(shared.contains(&serde_json::to_string(&instructions).unwrap()));
        assert_eq!(prefix(&bodies[1], "Hello, I did my walk after all!"), shared);

        // A string input becomes the user message after the developer message.
        let string = cacheable_instructions(url, &json!({"instructions": "Be brief.", "input": "Hello"}));
        assert_eq!(string, json!({"input": [
            {"role": "developer", "content": [{"type": "input_text", "text": "Be brief."}]},
            {"role": "user", "content": "Hello"}]}));
        // Other OpenAI-compatible servers, and requests without instructions, are untouched.
        for (url, body) in [
            ("http://127.0.0.1:11434/v1/responses", json!({"instructions": "Be brief.", "input": "Hello"})),
            (url, json!({"input": "Hello"})),
            (url, json!({"instructions": "", "input": "Hello"})),
        ] {
            assert_eq!(cacheable_instructions(url, &body), body);
        }
    }

    #[tokio::test]
    async fn local_refusals_reach_responses_clients_as_api_errors() {
        let plain = (StatusCode::BAD_REQUEST, "field 'x' has no supported finite-budget billing bound").into_response();
        let wrapped = api_error(plain).await;
        assert_eq!(wrapped.status(), StatusCode::BAD_REQUEST);
        assert_eq!(wrapped.headers()[CONTENT_TYPE], "application/json");
        let body: Value = serde_json::from_slice(&axum::body::to_bytes(wrapped.into_body(), 1 << 16).await.unwrap()).unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(body["error"]["message"], "field 'x' has no supported finite-budget billing bound");

        let mut limited = crate::visitors::refused("Budget exceeded");
        limited.headers_mut().insert("x-stoke-node", HeaderValue::from_static("openai"));
        let limited = api_error(limited).await;
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(limited.headers().contains_key("x-stoke-admission-denied"));
        assert_eq!(limited.headers()["x-stoke-node"], "openai");
        let body: Value = serde_json::from_slice(&axum::body::to_bytes(limited.into_body(), 1 << 16).await.unwrap()).unwrap();
        assert_eq!(body["error"]["type"], "rate_limit_error");

        // An upstream JSON error forwarded as text keeps its body; JSON and successes are untouched.
        let upstream = r#"{"error":{"message":"bad","type":"invalid_request_error","code":"x"}}"#;
        let kept = api_error((StatusCode::BAD_REQUEST, upstream).into_response()).await;
        assert_eq!(kept.headers()[CONTENT_TYPE], "application/json");
        let body: Value = serde_json::from_slice(&axum::body::to_bytes(kept.into_body(), 1 << 16).await.unwrap()).unwrap();
        assert_eq!(body["error"]["code"], "x");
        let ok = api_error((StatusCode::OK, "fine").into_response()).await;
        assert!(ok.headers()[CONTENT_TYPE].to_str().unwrap().starts_with("text/plain"));
    }

    #[test]
    fn dashboard_reports_cached_input_tokens() {
        let body = json!({"usage": {"input_tokens": 7897, "input_tokens_details": {"cached_tokens": 7873}, "output_tokens": 9}});
        assert_eq!(cached_input(&body), Some((7873, 7897)));
        assert_eq!(cached_input(&json!({"usage": {"input_tokens": 5}})), None);
    }

    fn subscription_provider() -> ProviderConfig {
        ProviderConfig {
            name: "chatgpt-subscription".into(),
            r#type: "codex_subscription".into(),
            base_url: "https://chatgpt.com/backend-api/codex".into(),
            api_key: String::new(),
            api_key_env: String::new(),
            models: vec!["gpt-test".into()],
            tier: "subscription".into(),
        }
    }

    #[test]
    fn gateway_only_selection_uses_stored_credentials_for_both_header_forms() {
        assert_eq!(
            select_codex_auth_mode("gateway-key", None, Some("Bearer gateway-key")),
            CodexAuthMode::GatewayOwned
        );
        assert_eq!(
            select_codex_auth_mode("gateway-key", Some("gateway-key"), None),
            CodexAuthMode::GatewayOwned
        );
        assert_eq!(
            select_codex_auth_mode("gateway-key", None, Some("Bearer   gateway-key ")),
            CodexAuthMode::GatewayOwned
        );
    }

    #[test]
    fn gateway_owned_builder_ignores_spoofed_client_account_identity() {
        let mut inbound = HeaderMap::new();
        inbound.insert("x-stoke-key", "gateway-key".parse().unwrap());
        inbound.insert("authorization", "Bearer gateway-key".parse().unwrap());
        inbound.insert("chatgpt-account-id", "spoofed-account".parse().unwrap());
        let request = build_codex_request(
            "https://chatgpt.com/backend-api/codex/responses",
            &json!({"model":"gpt-test","input":"hello"}),
            &inbound,
            CodexCredential::GatewayOwned {
                access_token: "stored-access".into(),
                account_id: "stored-account".into(),
            },
        )
        .build()
        .unwrap();
        assert_eq!(request.headers()["authorization"], "Bearer stored-access");
        assert_eq!(request.headers()["chatgpt-account-id"], "stored-account");
        assert!(!request.headers().to_owned().iter().any(|(_, value)| value
            .to_str()
            .map(|value| value.contains("spoofed-account"))
            .unwrap_or(false)));
    }

    #[test]
    fn explicit_dual_credentials_preserve_client_oauth_passthrough() {
        let mut inbound = HeaderMap::new();
        inbound.insert("x-stoke-key", "gateway-key".parse().unwrap());
        inbound.insert("authorization", "Bearer client-oauth".parse().unwrap());
        inbound.insert("chatgpt-account-id", "client-account".parse().unwrap());
        assert_eq!(
            select_codex_auth_mode(
                "gateway-key",
                Some("gateway-key"),
                Some("Bearer client-oauth")
            ),
            CodexAuthMode::ClientOAuth
        );
        let request = build_codex_request(
            "https://chatgpt.com/backend-api/codex/responses",
            &json!({"model":"gpt-test","input":"hello"}),
            &inbound,
            CodexCredential::ClientOAuth {
                authorization: "Bearer client-oauth".into(),
                account_id: Some("client-account".into()),
            },
        )
        .build()
        .unwrap();
        assert_eq!(request.headers()["authorization"], "Bearer client-oauth");
        assert_eq!(request.headers()["chatgpt-account-id"], "client-account");
    }

    #[test]
    fn live_codex_models_route_to_subscription_but_explicit_models_win() {
        let local = provider("http://127.0.0.1:11434/v1");
        let subscription = subscription_provider();
        let providers = vec![local, subscription];

        assert_eq!(
            responses_provider_for_model(&providers, "gpt-future")
                .unwrap()
                .r#type,
            "codex_subscription"
        );
        assert_eq!(
            responses_provider_for_model(&providers, "codex-auto-review")
                .unwrap()
                .r#type,
            "codex_subscription"
        );
        assert_eq!(
            responses_provider_for_model(&providers, "gpt-test")
                .unwrap()
                .name,
            "openai"
        );
    }

    #[test]
    fn subscription_request_keeps_chatgpt_identity_and_never_leaks_gateway_key() {
        let mut inbound = HeaderMap::new();
        inbound.insert(
            "authorization",
            "Bearer chatgpt-oauth-token".parse().unwrap(),
        );
        inbound.insert("chatgpt-account-id", "acct-1".parse().unwrap());
        inbound.insert("x-stoke-key", "stk-gateway-key".parse().unwrap());
        inbound.insert("openai-beta", "responses=experimental".parse().unwrap());
        inbound.insert("x-openai-trace", "trace-1".parse().unwrap());
        inbound.insert("x-codex-turn-metadata", "turn-1".parse().unwrap());
        inbound.insert("originator", "codex_desktop".parse().unwrap());
        inbound.insert("version", "1.2.3".parse().unwrap());
        inbound.insert("session_id", "sess-1".parse().unwrap());
        inbound.insert("conversation_id", "conv-1".parse().unwrap());

        let request = build_codex_request(
            "https://chatgpt.com/backend-api/codex/responses",
            &json!({"model": "gpt-test", "input": "hello"}),
            &inbound,
            CodexCredential::ClientOAuth {
                authorization: "Bearer chatgpt-oauth-token".into(),
                account_id: Some("acct-1".into()),
            },
        )
        .build()
        .unwrap();

        let headers = request.headers();
        assert_eq!(headers["authorization"], "Bearer chatgpt-oauth-token");
        assert_eq!(headers["chatgpt-account-id"], "acct-1");
        assert_eq!(headers["originator"], "codex_desktop");
        assert_eq!(headers["version"], "1.2.3");
        assert_eq!(headers["openai-beta"], "responses=experimental");
        assert_eq!(headers["x-openai-trace"], "trace-1");
        assert_eq!(headers["x-codex-turn-metadata"], "turn-1");
        assert_eq!(headers["session_id"], "sess-1");
        assert_eq!(headers["conversation_id"], "conv-1");
        assert!(
            headers.get("x-stoke-key").is_none(),
            "the gateway key must never reach ChatGPT"
        );
        assert!(
            !headers
                .iter()
                .any(|(name, value)| name.as_str() != "authorization"
                    && value
                        .to_str()
                        .map(|v| v.contains("stk-gateway-key"))
                        .unwrap_or(false)),
            "the gateway key must not ride along under any other header name"
        );
    }

    #[test]
    fn subscription_dispatch_url_is_exact_or_refused() {
        assert_eq!(
            dispatch_url(&subscription_provider()).unwrap(),
            "https://chatgpt.com/backend-api/codex/responses"
        );

        let mut hostile = subscription_provider();
        for base in [
            "https://api.openai.com/v1",
            "https://chatgpt.com/backend-api/codex.evil.test",
            "https://chatgpt.com.evil.test/backend-api/codex",
        ] {
            hostile.base_url = base.into();
            assert!(dispatch_url(&hostile).is_err(), "must refuse {base}");
        }

        // Non-subscription providers keep the generic URL logic.
        assert_eq!(
            dispatch_url(&provider("https://api.openai.com/v1")).unwrap(),
            "https://api.openai.com/v1/responses"
        );
    }

    #[test]
    fn subscription_stream_preserves_the_upstream_content_type() {
        let upstream = HeaderValue::from_static("text/event-stream; charset=utf-8");
        assert_eq!(
            stream_content_type(true, Some(&upstream)),
            HeaderValue::from_static("text/event-stream; charset=utf-8")
        );
        assert_eq!(
            stream_content_type(true, None),
            HeaderValue::from_static("text/event-stream")
        );
        // Regular providers keep the historical fixed value, upstream or not.
        let other = HeaderValue::from_static("application/x-anything");
        assert_eq!(
            stream_content_type(false, Some(&other)),
            HeaderValue::from_static("text/event-stream")
        );
    }

    #[test]
    fn regular_provider_strips_client_auth_account_and_gateway_key() {
        let mut inbound = HeaderMap::new();
        inbound.insert("authorization", "Bearer stoke-client-key".parse().unwrap());
        inbound.insert("x-stoke-key", "stk-gateway-key".parse().unwrap());
        inbound.insert("chatgpt-account-id", "acct-1".parse().unwrap());

        let request = openai_request(
            &provider("https://api.openai.com"),
            "https://api.openai.com/v1/responses",
            &json!({"model": "gpt-test"}),
            &inbound,
        )
        .build()
        .unwrap();

        assert_eq!(request.headers()["authorization"], "Bearer upstream-key");
        assert!(request.headers().get("chatgpt-account-id").is_none());
        assert!(request.headers().get("x-stoke-key").is_none());
    }

    #[test]
    fn extracts_codex_instructions_and_input_text_for_loop_detection() {
        let body = json!({
            "instructions": "You are a coding agent",
            "input": [{
                "role": "user",
                "content": [{"type": "input_text", "text": "Fix the parser"}]
            }]
        });
        assert_eq!(
            extract_prompt_text(&body),
            "You are a coding agent\nFix the parser"
        );
    }

    fn auth_with_keys(keys: &str) -> crate::budget::Auth {
        // No process-global env mutation: `Auth::with_keys` seeds the private
        // key lock directly, so this cannot race concurrently running tests.
        crate::budget::Auth::with_keys(
            &keys
                .split(',')
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn malformed_explicit_gateway_headers_reject_valid_bearer() {
        let auth = auth_with_keys("gateway-key");
        for name in ["x-stoke-key", "x-api-key"] {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", "Bearer gateway-key".parse().unwrap());
            headers.insert(name, HeaderValue::from_bytes(b"\xff").unwrap());
            assert!(validate_gateway_headers(&auth, &headers).is_none());
        }
    }

    #[test]
    fn gateway_auth_reads_x_stoke_key_not_an_unrelated_authorization() {
        let auth = auth_with_keys("gateway-key");

        // A valid x-stoke-key is selected even though Authorization carries an
        // unrelated upstream credential (e.g. a ChatGPT OAuth token).
        let mut headers = HeaderMap::new();
        headers.insert("x-stoke-key", HeaderValue::from_static("gateway-key"));
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer upstream-subscription-token"),
        );
        assert_eq!(
            validate_gateway_headers(&auth, &headers).as_deref(),
            Some("gateway-key"),
            "the Stoke key must be selected over an unrelated Authorization"
        );
    }

    #[test]
    fn missing_or_invalid_x_stoke_key_never_falls_back_to_authorization() {
        let auth = auth_with_keys("gateway-key");

        // No x-stoke-key at all: the legacy Authorization path is consulted.
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer gateway-key"),
        );
        assert_eq!(
            validate_gateway_headers(&auth, &headers).as_deref(),
            Some("gateway-key")
        );

        // Missing x-stoke-key where Authorization is NOT a gateway key: reject.
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer upstream-subscription-token"),
        );
        assert!(
            validate_gateway_headers(&auth, &headers).is_none(),
            "an upstream credential must not authenticate as Stoke"
        );

        // An invalid x-stoke-key must never fall back to a valid Authorization.
        let mut headers = HeaderMap::new();
        headers.insert("x-stoke-key", HeaderValue::from_static("wrong-key"));
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer gateway-key"),
        );
        assert!(
            validate_gateway_headers(&auth, &headers).is_none(),
            "an explicit but invalid x-stoke-key must not fall back to Authorization"
        );
    }

    #[test]
    fn subscription_admission_bypasses_only_the_spend_machinery() {
        let sub = subscription_provider();
        let regular = provider("https://api.openai.com");

        assert!(subscription_bypasses_spend_accounting(&sub));
        assert!(!subscription_bypasses_spend_accounting(&regular));

        // The bypass must come from the provider kind, NOT the free-tier
        // shortcut — otherwise stream_fusion races subscription as local.
        assert!(!crate::cost::is_free_tier(&sub.tier));
        assert!(regular.tier != sub.tier || !crate::cost::is_free_tier(&regular.tier));

        // Unpriced models are refused on metered tiers but admitted on a
        // subscription provider, whose admission skips the pricing gate.
        assert!(crate::cost::global()
            .allows(&regular.tier, "unpriced-model")
            .is_err());
        assert!(
            crate::cost::global()
                .allows(&sub.tier, "unpriced-model")
                .is_err(),
            "the pricing gate itself stays strict; the bypass is handler-level"
        );
    }

    #[test]
    fn response_cost_header_policy_omits_it_for_subscription() {
        let sub = subscription_provider();
        let regular = provider("https://api.openai.com");

        assert!(
            !response_emits_cost_header(&sub),
            "a subscription bills no API dollars, so x-stoke-cost would be a lie"
        );
        assert!(response_emits_cost_header(&regular));
        assert_eq!(BILLING_MODE_HEADER, "x-stoke-billing-mode");
        assert_eq!(SUBSCRIPTION_BILLING_MODE, "chatgpt_subscription");
    }

    #[test]
    fn subscription_never_enters_the_dollar_decision_path() {
        let sub = subscription_provider();
        let regular = provider("https://api.openai.com");
        let dashboard = crate::dashboard::Dashboard::new(16);

        // Regular providers produce a dollar decision event; a subscription
        // must not — even on failure reasons that would carry only $0.00.
        for outcome in [
            crate::dashboard::Outcome::Allowed,
            crate::dashboard::Outcome::Failed,
        ] {
            assert!(
                metered_decision_for_test(&dashboard, &sub, outcome).is_none(),
                "subscription traffic must not be recorded as $0.00 API spend"
            );
            assert!(metered_decision_for_test(&dashboard, &regular, outcome).is_some());
        }

        let regular_event =
            metered_decision_for_test(&dashboard, &regular, crate::dashboard::Outcome::Allowed)
                .unwrap();
        assert_eq!(regular_event.route, "responses");
        assert_eq!(regular_event.provider, "openai");
        assert_eq!(regular_event.cost_usd, 0.25);
    }

    #[test]
    fn headroom_error_status_header_is_computed_not_client_supplied() {
        let response = with_headroom_status(
            (StatusCode::BAD_GATEWAY, "upstream failed").into_response(),
            crate::plugins::HeadroomStatus::Unavailable,
        );
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(response.headers()["x-stoke-headroom"], "unavailable");
    }

    #[test]
    fn streaming_success_discloses_node_and_subscription_billing_mode() {
        let sub = subscription_provider();
        let regular = provider("https://api.openai.com");

        let sub_headers = successful_stream_disclosure_headers(&sub);
        assert_eq!(sub_headers["x-stoke-node"], sub.name);
        assert_eq!(sub_headers[BILLING_MODE_HEADER], SUBSCRIPTION_BILLING_MODE);
        assert!(!sub_headers.contains_key("x-stoke-cost"));

        let regular_headers = successful_stream_disclosure_headers(&regular);
        assert_eq!(regular_headers["x-stoke-node"], regular.name);
        assert!(!regular_headers.contains_key(BILLING_MODE_HEADER));
        assert!(!regular_headers.contains_key("x-stoke-cost"));
    }

    fn metered_decision_for_test(
        dashboard: &crate::dashboard::Dashboard,
        provider: &ProviderConfig,
        outcome: crate::dashboard::Outcome,
    ) -> Option<crate::dashboard::DashboardEvent> {
        // Drive the helper with a real Dashboard so the assertion covers the
        // full path, not just which branch the helper takes. Only events added
        // by THIS call count: the dashboard accumulates across calls.
        let before = dashboard.snapshot().len();
        record_metered_decision(
            dashboard,
            provider,
            outcome,
            "gpt-test",
            format!("reason for {outcome:?}"),
            0.25,
            12,
        );
        let snapshot = dashboard.snapshot();
        assert_eq!(
            snapshot.len(),
            before + usize::from(!subscription_bypasses_spend_accounting(provider)),
            "regular providers record a decision; subscription does not"
        );
        snapshot.get(before).cloned()
    }
}
