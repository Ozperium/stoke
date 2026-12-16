mod anthropic_oauth;
mod anthropic_translate;
mod audio;
mod auto_route;
mod budget;
mod builtins;
mod cache;
mod coalescing;
mod client_run;
mod config;
mod cost;
mod dashboard;
mod failover;
mod ledger;
mod managed;
mod mcp;
mod messages;
mod model_alias;
mod nodes;
mod plugins;
mod responses;
mod router;
mod security;
mod sse;
mod stream_fusion;
mod subscription;
mod ttft;
mod visitors;

#[cfg(feature = "js-plugins")]
mod js_plugins;

pub use config::Config;
pub use config::ProviderConfig;
pub use router::*;

use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{
        sse::{Event, KeepAlive, Sse},
        Html, IntoResponse, Json, Response,
    },
    routing::{get, post},
    Router,
};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tracing_subscriber;

use budget::{Auth, BudgetGuard};
use cache::ResponseCache;
use coalescing::{Claim, Coalescer};
use futures_util::StreamExt;
use router::{call_provider_hop_detailed, cascade, self_consistency, ProviderResult, SHARED_CLIENT};
use ttft::TtftTracker;

fn cache_control_bypasses_response_cache(headers: &axum::http::HeaderMap) -> bool {
    headers.get_all("cache-control").iter().any(|value| {
        let Ok(value) = value.to_str() else { return true };
        value.split(',').any(|directive| {
            let name = directive.split_once('=').map(|(name, _)| name).unwrap_or(directive);
            name.trim().eq_ignore_ascii_case("no-store")
                || name.trim().eq_ignore_ascii_case("no-cache")
        })
    })
}

fn response_is_cacheable_text_completion(response: &Value) -> bool {
    let Some(object) = response.as_object() else { return false };
    if object.contains_key("error") { return false; }
    let Some(choices) = object.get("choices").and_then(Value::as_array) else { return false; };
    !choices.is_empty() && choices.iter().all(|choice| {
        let Some(choice) = choice.as_object() else { return false; };
        if choice.get("finish_reason").and_then(Value::as_str) != Some("stop") { return false; }
        let Some(message) = choice.get("message").and_then(Value::as_object) else { return false; };
        message.get("role").and_then(Value::as_str) == Some("assistant")
            && message.get("content").and_then(Value::as_str).is_some()
            && !message.contains_key("function_call")
            && !message.contains_key("tool_calls")
    })
}

fn exact_cache_hit(cache: &ResponseCache, key: &str, ttl: Duration) -> Option<Value> {
    cache.get_exact_with_ttl(key, ttl)
}

fn record_coalesced_cache_hit(state: &AppState, model: &str, routing: &str) {
    record_decision(
        state,
        dashboard::Outcome::CacheHit,
        model,
        routing,
        "response cache",
        "Coalesced deterministic response reused",
        0.0,
        0,
    );
}

/// Claim only after the initial miss, then close the miss-to-claim race by
/// checking the exact cache before the caller reserves budget or dispatches.
fn claim_exact_or_cached(
    coalescer: &Coalescer,
    cache: &ResponseCache,
    key: &str,
    ttl: Duration,
) -> Result<Claim, Value> {
    match coalescer.claim(key) {
        Claim::Leader(guard) => match exact_cache_hit(cache, key, ttl) {
            Some(cached) => {
                drop(guard);
                Err(cached)
            }
            None => Ok(Claim::Leader(guard)),
        },
        claim => Ok(claim),
    }
}

#[derive(Clone)]
pub struct AppState {
    config: Arc<Config>,
    cache: Arc<ResponseCache>,
    coalescer: Arc<Coalescer>,
    ttft: Arc<TtftTracker>,
    auth: Arc<Auth>,
    budget: Arc<BudgetGuard>,
    dashboard: Arc<dashboard::Dashboard>,
    demo_gate: Arc<tokio::sync::Mutex<()>>,
    nodes: Arc<nodes::NodeRegistry>,
    plugins: Arc<plugins::Plugins>,
    builtins: Arc<builtins::Builtins>,
    /// Where `/v1/messages` gets its claude_subscription Bearer token. The
    /// production default reads `~/.stoke/anthropic_oauth.json`; tests swap in
    /// a canned resolver so no token material is ever needed on disk.
    subscription_token_resolver: crate::messages::SubscriptionTokenResolver,
    /// Per-process concurrency and app-rate state for the audio routes.
    audio: Arc<audio::AudioState>,
    /// Management endpoint state: admin credential digests and start time.
    mcp: Arc<mcp::McpState>,
    #[cfg(feature = "js-plugins")]
    js_plugins: Arc<js_plugins::JsPlugins>,
}

/// With no arguments `stoke` serves. The `run` subcommand launches supported
/// coding agents through that gateway; other arguments must not silently start
/// a daemon.
fn handle_flags() {
    let Some(arg) = std::env::args().nth(1) else {
        return;
    };
    match arg.as_str() {
        "run" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            std::process::exit(client_run::run(&args));
        }
        "--version" | "-V" => {
            println!("stoke {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        "--help" | "-h" => {
            eprintln!(
                "stoke {} — the gateway daemon.\n\n\
                 Usage: stoke\n       stoke run <claude|codex> [-- <args...>]\n\n\
                 Reads stoke.toml from the current directory or ~/.config/stoke/,\n\
                 then serves when invoked without arguments.\n\n\
                 Commands:\n  \
                   run              launch Claude Code or Codex through Stoke\n  \
                   ledger           durable budget ledger: status, reconcile\n\n\
                 Options:\n  \
                   -V, --version   print version and exit\n  \
                   -h, --help      print this help and exit\n\n\
                 Environment:\n  \
                   STOKE_API_KEYS  comma-separated keys; required unless STOKE_DEV=1\n  \
                   STOKE_DEV       set to 1 to allow unauthenticated local requests\n  \
                   STOKE_ADMIN_KEY admin credential for /ui and /mcp (not an app key)\n\n\
                 Docs: https://stokegate.com",
                env!("CARGO_PKG_VERSION")
            );
            std::process::exit(0);
        }
        other => {
            eprintln!("stoke: unknown option: {other}");
            eprintln!("Try 'stoke --help'. To manage config, use 'stoke-cli'.");
            std::process::exit(2);
        }
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        // `stoke ledger` — the durable-ledger operator surface (ADR 0001).
        // Handled before config load: reconciliation must work when the
        // gateway is down or its config is broken.
        Some("ledger") => {
            let code = ledger::cli_main(&args[1..]);
            if code == std::process::ExitCode::SUCCESS {
                std::process::exit(0);
            } else {
                std::process::exit(1);
            }
        }
        _ => {}
    }
    handle_flags();
    tracing_subscriber::fmt::init();

    let mut config = Config::load().unwrap_or_else(|e| {
        tracing::error!("Config error: {}", e);
        std::process::exit(1);
    });
    // Runtime-managed keys/app models (`/mcp`). A malformed state file fails
    // closed: starting with a silently different key set is worse than not
    // starting.
    if let Some(path) = config.managed_state_path() {
        match managed::ManagedStore::open(&path) {
            Ok(store) => config.managed = Arc::new(store),
            Err(e) => {
                tracing::error!("{e}");
                eprintln!("stoke: {e}");
                std::process::exit(1);
            }
        }
    }

    // Prices are operator config, never guessed. Publish them before the first
    // request can reach the dispatch gate in router::call_provider_hop.
    cost::init(config.pricer());
    if config.pricing.models.is_empty()
        && cost::Unpriced::parse(&config.pricing.unpriced) == cost::Unpriced::Refuse
        && config
            .providers
            .iter()
            .any(|p| !cost::is_free_tier(&p.tier))
    {
        tracing::warn!(
            "no [pricing.models] configured, so metered providers will refuse every model. \
             Declare prices, or set [pricing] unpriced = \"free\" to serve them unmetered."
        );
    }

    tracing::info!(
        "Stoke starting on {}:{} with {} provider(s)",
        config.server.host,
        config.server.port,
        config.providers.len()
    );

    let plugins_config = config.plugins.clone();
    let builtins_config = config.builtins.clone();

    #[cfg(feature = "js-plugins")]
    let js_plugins = {
        let script_paths = &config.plugins.scripts;
        if !script_paths.is_empty() {
            match js_plugins::JsPlugins::load(script_paths) {
                Ok(p) => {
                    tracing::info!("JS plugins loaded");
                    Arc::new(p)
                }
                Err(e) => {
                    tracing::error!("Failed to load JS plugins: {}", e);
                    std::process::exit(1);
                }
            }
        } else {
            Arc::new(js_plugins::JsPlugins::load(&[]).unwrap())
        }
    };

    // Apply per-key enforcement policy from [[keys]] config to the budget guard.
    let mut budget = BudgetGuard::new();
    budget.visitors = visitors::Visitors::load(&config.keys).unwrap_or_else(|e| {
        eprintln!("stoke: {e}");
        std::process::exit(1);
    });
    // Durable ledger (ADR 0001): spend, holds, rate window, and loop blocks
    // survive restart and crash. Unusable storage fails closed at boot — a
    // gateway that cannot persist its ledger must not pretend to enforce.
    let ledger = match ledger::ledger_path().and_then(|path| ledger::Ledger::open(&path)) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("{e}");
            eprintln!("stoke: {e}");
            std::process::exit(1);
        }
    };
    tracing::info!("ledger: durable budget enforcement active");
    budget.attach_ledger(std::sync::Arc::new(ledger));
    for policy in &config.keys {
        if policy.budget_usd > 0.0 {
            budget.set_budget(&policy.key, policy.budget_usd);
            tracing::info!(
                "policy: key {}… budget ${:.2}",
                &policy.key[..8.min(policy.key.len())],
                policy.budget_usd
            );
        }
        if policy.rate_limit_rpm > 0 {
            budget.set_rate_limit(&policy.key, policy.rate_limit_rpm);
            tracing::info!(
                "policy: key {}… rate {} rpm",
                &policy.key[..8.min(policy.key.len())],
                policy.rate_limit_rpm
            );
        }
    }

    // Start discovery only after the ledger has acquired its process lock and
    // validated its installation salt.
    let node_registry = Arc::new(nodes::NodeRegistry::from_config(&config));
    nodes::spawn_poller(node_registry.clone());

    // Key rotation: an `expires_at` key is rejected from that instant on, at
    // request time, so the old key stops working without a restart.
    let auth = Auth::new();
    auth.attach_managed(Arc::clone(&config.managed));
    let mcp_state = mcp::McpState::from_env(&config);
    if std::env::var("STOKE_ADMIN_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
        .is_some_and(|k| auth.is_inference_key(&k))
    {
        tracing::error!("STOKE_ADMIN_KEY is also an inference key; /mcp will refuse it (use a separate admin key)");
    }
    for policy in &config.keys {
        if let Some(expiry) = policy.expires_at.as_ref().and_then(|e| e.epoch_secs().ok()) {
            auth.set_expiry(&policy.key, expiry);
            tracing::info!(
                "policy: key {}… expires at {}",
                &policy.key[..8.min(policy.key.len())],
                expiry
            );
        }
    }

    let state = AppState {
        config: Arc::new(config),
        cache: Arc::new(ResponseCache::new(
            3600,
            0.92,
            std::env::var("STOKE_SEMANTIC_CACHE").is_ok(),
        )),
        coalescer: Arc::new(Coalescer::default()),
        ttft: Arc::new(TtftTracker::new()),
        auth: Arc::new(auth),
        budget: Arc::new(budget),
        dashboard: Arc::new(dashboard::Dashboard::new(100)),
        demo_gate: Arc::new(tokio::sync::Mutex::new(())),
        nodes: node_registry,
        plugins: Arc::new(plugins::Plugins::new(plugins_config)),
        builtins: Arc::new(builtins::Builtins::new(builtins_config)),
        subscription_token_resolver: crate::messages::default_subscription_token_resolver(),
        audio: Arc::new(audio::AudioState::default()),
        mcp: Arc::new(mcp_state),
        #[cfg(feature = "js-plugins")]
        js_plugins,
    };

    let addr = format!("{}:{}", state.config.server.host, state.config.server.port);
    tracing::info!("Listening on {}", addr);

    let app = build_router(state);

    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

/// The full HTTP surface: routes, dynamic route profiles, `/mcp` (loopback
/// binds unless opted in) and the fail-closed auth layer.
fn build_router(state: AppState) -> Router {
    {
        let base_router = Router::new()
            .route("/health", get(health))
            .route("/ui", get(ui_page))
            .route("/ui/summary", get(ui_summary))
            .route("/ui/events", get(ui_events))
            .route("/ui/demo", post(ui_demo))
            .route("/ui/dashboard.css", get(ui_css))
            .route("/ui/htmx.min.js", get(ui_htmx))
            .route("/ui/sse.js", get(ui_sse_js))
            .route("/v1/models", get(list_models))
            .route("/v1/pricing", get(list_pricing))
            .route("/v1/cache", get(cache_stats))
            .route("/v1/ttft", get(ttft_stats))
            .route("/v1/budget", get(budget_stats))
            .route("/v1/nodes", get(nodes_status))
            .route("/v1/chat/completions", post(chat_completions))
            .route("/v1/messages", post(messages::messages))
            .route("/v1/responses", post(responses::responses))
            .route(audio::TRANSCRIPTIONS_PATH, post(audio::transcriptions))
            .route(audio::SPEECH_PATH, post(audio::speech))
            .route("/v1/routes", get(list_routes));
        let base_router = if mcp::should_serve(&state.config) {
            base_router.route(mcp::PATH, axum::routing::any(mcp::endpoint))
        } else {
            if state.config.mcp.enabled {
                tracing::warn!(
                    "/mcp disabled: [server] host {} is not loopback; set [mcp] allow_non_loopback = true to serve it",
                    state.config.server.host
                );
            }
            base_router
        };

        // Register dynamic route profiles
        // Each profile with path="/v1/xxx/completions" gets its own endpoint
        let router = state
            .config
            .routes
            .iter()
            .fold(base_router, |acc, profile| {
                tracing::info!(
                    "Route profile: {} -> {} ({})",
                    profile.name,
                    profile.path,
                    profile.routing
                );
                acc.route(&profile.path, post(chat_completions))
            });

        // Fail-closed everywhere: every endpoint except /health requires auth
        // when keys are configured. Status endpoints leak model inventory and
        // load — they are part of the protected surface, not an exception.
        let router = router.layer(middleware::from_fn_with_state(state.clone(), require_auth));

        router.with_state(state)
    }
}

async fn health() -> Json<Value> {
    Json(json!({ "status": "ok", "service": "stoke" }))
}

async fn ui_page(State(state): State<AppState>) -> Response {
    match dashboard::render_page(&state.dashboard.snapshot()) {
        Ok(html) => Html(html).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Dashboard rendering failed: {error}"),
        )
            .into_response(),
    }
}

fn dashboard_snapshot(state: &AppState) -> dashboard::Snapshot {
    let (spend_usd, limit_usd, reserved_usd) = state.budget.stats().iter().fold(
        (0.0, 0.0, 0.0),
        |(spend, limit, reserved), (_, key_spend, key_limit, _, _, key_reserved)| {
            (
                spend + key_spend,
                limit + key_limit.max(0.0),
                reserved + key_reserved,
            )
        },
    );
    let node_snapshot = state.nodes.snapshot();
    let (healthy_nodes, total_nodes) = dashboard::node_counts(&node_snapshot);

    dashboard::Snapshot {
        summary: state.dashboard.summary(),
        spend_usd,
        limit_usd,
        reserved_usd,
        healthy_nodes,
        total_nodes,
    }
}

async fn ui_summary(State(state): State<AppState>) -> Response {
    match dashboard::render_summary(&dashboard_snapshot(&state)) {
        Ok(html) => Html(html).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Dashboard rendering failed: {error}"),
        )
            .into_response(),
    }
}

async fn ui_events(
    State(state): State<AppState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let receiver = state.dashboard.subscribe();
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        loop {
            match receiver.recv().await {
                Ok(event) => {
                    let html = dashboard::render_event(&event).unwrap_or_else(|_| {
                        "<div class=\"event event--failed\">Could not render event</div>".into()
                    });
                    return Some((Ok(Event::default().event("event").data(html)), receiver));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    )
}

async fn ui_demo(State(state): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    let model = state.config.default_model.clone().or_else(|| {
        state
            .nodes
            .snapshot()
            .get("nodes")
            .and_then(Value::as_array)
            .and_then(|nodes| nodes.first())
            .and_then(|node| node.get("models"))
            .and_then(Value::as_array)
            .and_then(|models| models.first())
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let Some(model) = model.filter(|model| !model.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            "Configure default_model or discover a provider model before running the demo",
        )
            .into_response();
    };
    let demo_permit = match state.demo_gate.clone().try_lock_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return (
                StatusCode::CONFLICT,
                "An enforcement demo is already running",
            )
                .into_response();
        }
    };

    let mut demo_headers = axum::http::HeaderMap::new();
    let Some(key) = headers.get("x-stoke-key").and_then(|v| v.to_str().ok()) else {
        return (
            StatusCode::BAD_REQUEST,
            "Demo requires an explicit x-stoke-key inference credential",
        )
            .into_response();
    };
    if state.auth.validate_gateway(Some(key), None).is_none() {
        return (StatusCode::UNAUTHORIZED, "Invalid demo inference credential").into_response();
    }
    demo_headers.insert("x-stoke-key", headers["x-stoke-key"].clone());

    tokio::spawn(async move {
        let _demo_permit = demo_permit;
        let uri: axum::http::Uri = "/v1/chat/completions".parse().unwrap();
        for _ in 0..5 {
            let request = ChatCompletionRequest {
                model: model.clone(),
                messages: vec![json!({
                    "role": "user",
                    "content": "Stoke enforcement demo: repeat this request"
                })],
                temperature: Some(0.0),
                max_tokens: Some(16),
                stream: Some(false),
                extra: serde_json::Map::new(),
            };
            let _ = chat_completions(
                State(state.clone()),
                demo_headers.clone(),
                uri.clone(),
                Json(request),
            )
            .await;
        }
    });

    (StatusCode::ACCEPTED, "Enforcement demo started").into_response()
}

async fn ui_css() -> impl IntoResponse {
    (
        [("content-type", "text/css; charset=utf-8")],
        include_str!("../assets/dashboard.css"),
    )
}

async fn ui_htmx() -> impl IntoResponse {
    (
        [("content-type", "text/javascript; charset=utf-8")],
        include_str!("../assets/htmx.min.js"),
    )
}

async fn ui_sse_js() -> impl IntoResponse {
    (
        [("content-type", "text/javascript; charset=utf-8")],
        include_str!("../assets/sse.js"),
    )
}

fn record_decision(
    state: &AppState,
    outcome: dashboard::Outcome,
    model: &str,
    route: &str,
    provider: &str,
    reason: impl Into<String>,
    cost_usd: f64,
    elapsed_ms: u64,
) {
    state.dashboard.record(dashboard::EventInput {
        outcome,
        model: model.to_string(),
        route: route.to_string(),
        provider: provider.to_string(),
        reason: reason.into(),
        cost_usd,
        elapsed_ms,
    });
}

/// Auth gate for every endpoint except /health (liveness probes stay open).
/// Mirrors the fail-closed rules of `Auth::validate`: no keys + no STOKE_DEV
/// rejects everything; configured keys require `x-stoke-key` or a matching
/// legacy Bearer token. Keeping the gateway key separate leaves Authorization
/// available for subscription credentials on the native provider endpoints.
async fn require_auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if path == "/health" {
        return next.run(req).await;
    }

    // Management: admin credential only — never app keys, never dev mode.
    if path == mcp::PATH {
        return mcp::authorize(&state, req, next).await;
    }

    if path.starts_with("/ui") {
        let dev_authorized = state.auth.validate(None).is_some();
        let basic_authorized = req
            .headers()
            .get("authorization")
            .and_then(|h| h.to_str().ok())
            .and_then(dashboard::api_key_from_basic)
            .map(|key| {
                std::env::var("STOKE_ADMIN_KEY")
                    .ok()
                    .filter(|admin| !admin.trim().is_empty())
                    .map_or(false, |admin| key == admin)
            })
            .unwrap_or(false);
        if dev_authorized || basic_authorized {
            return next.run(req).await;
        }
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header("www-authenticate", "Basic realm=\"Stoke control room\"")
            .body(axum::body::Body::from("Stoke operator key required"))
            .unwrap();
    }

    // Gateway identity, most-specific first: `x-stoke-key` is authoritative;
    // `Authorization` is the legacy form; `x-api-key` is accepted as an alias
    // so Anthropic-shape clients work without a custom header (Claude Desktop
    // 3P gateway mode sends its credential as x-api-key). The value must still
    // match a configured Stoke key, and `x-api-key` is stripped before any
    // upstream dispatch (regular paths re-derive the provider credential from
    // config; the subscription path sends only the store Bearer), so the
    // gateway key can never leak as a provider credential.
    match state.auth.validate_gateway_headers(req.headers()) {
        Some(key) => {
            mcp::ensure_managed_limits(&state, &key);
            // Endpoint scopes. Keys without `scopes` keep the legacy contract
            // (every text endpoint); audio routes check their own scope and
            // answer in the OpenAI error shape.
            if let Some(scope) = required_scope(req.method(), &path) {
                if !state.config.key_allows_scope(&key, scope) {
                    return (StatusCode::FORBIDDEN, "This key is not allowed to use this endpoint")
                        .into_response();
                }
            }
            let mut req = req;
            req.extensions_mut().insert(key);
            next.run(req).await
        }
        None if audio::Route::from_path(&path).is_some() => audio::unauthorized(&state, &path),
        None => (StatusCode::UNAUTHORIZED, "Invalid or missing API key").into_response(),
    }
}

/// The scope an inference request needs. Read-only status endpoints need
/// none beyond a valid key; audio routes enforce their scope in the handler.
fn required_scope(method: &axum::http::Method, path: &str) -> Option<&'static str> {
    if audio::is_audio_path(path) {
        None
    } else if path == "/v1/realtime" || path.starts_with("/v1/realtime/") {
        Some(config::SCOPE_REALTIME)
    } else if method == axum::http::Method::GET || method == axum::http::Method::HEAD {
        None
    } else {
        Some(config::SCOPE_TEXT)
    }
}

async fn cache_stats(State(state): State<AppState>) -> Json<Value> {
    let stats = state.cache.stats();
    Json(json!({
        "entries": stats.entries,
        "hits": stats.hits,
    }))
}

async fn ttft_stats(State(state): State<AppState>) -> Json<Value> {
    let stats = state.ttft.stats();
    let providers: Vec<Value> = stats.iter().map(|(name, (ms, errors))| {
        json!({"provider": name, "avg_ttft_ms": ms, "consecutive_errors": errors})
    }).collect();
    Json(json!({"providers": providers}))
}

async fn budget_stats(State(state): State<AppState>, headers: axum::http::HeaderMap) -> Json<Value> {
    // A client key sees ONLY its own durable snapshot (ADR 0001 / Task 2.4).
    // The all-tenants view is an operator concern (dashboard/CLI), not an API.
    let caller = crate::messages::validate_gateway_headers(&state.auth, &headers);
    let stats = state.budget.stats();
    let keys: Vec<Value> = stats
        .iter()
        .filter(|(key, _, _, _, _, _)| {
            caller
                .as_ref()
                .map(|k| k == key)
                .unwrap_or(true) // dev-mode (no auth): keep the legacy view
        })
        .map(|(key, spend, limit, recent_rpm, estimated, reserved)| {
            let key_id = state.budget.durable_key_id_for(key);
            json!({
                // Legacy 8-char prefix (not a raw secret) for consumers that
                // already key off `key`.
                "key": &key[..8.min(key.len())],
                // key_id — the stable ledger identity; raw secrets never
                // appear in operator-facing responses (prefix is not an id).
                "key_id": key_id,
                "spend_usd": spend,
                "limit_usd": limit,
                "recent_requests": recent_rpm,
                // The part of spend_usd that Stoke had to estimate because a metered
                // provider streamed without reporting usage. Counted against the cap.
                "estimated_usd": estimated,
                // Money held for requests still in flight. Not yet spent, but the cap
                // treats it as though it were — otherwise concurrent requests all pass.
                "reserved_usd": reserved,
                // Durable figures come from the ledger; the in-memory mirror
                // is per-process and may trail after a restart.
                "durable": key_id.is_some(),
            })
        })
        .collect();
    let auth_enabled = state.auth.is_auth_enabled();
    let (requests, zero_marginal, avoided) = state.budget.receipts();
    Json(json!({
        "auth_enabled": auth_enabled,
        "keys": keys,
        "receipts": if state.auth.validate(None).is_some() {
            Some(json!({
                "requests": requests,
                "zero_marginal_requests": zero_marginal,
                "zero_marginal_pct": if requests > 0 { (zero_marginal as f64 / requests as f64 * 100.0).round() } else { 0.0 },
                "cloud_listprice_avoided_usd_est": (avoided * 10_000.0).round() / 10_000.0,
            }))
        } else {
            None
        }
    }))
}

async fn nodes_status(State(state): State<AppState>) -> Json<Value> {
    Json(state.nodes.snapshot())
}

/// Configured providers, minus federation loops and any tiers a route disallows.
/// An empty tier list means the route permits every configured provider.
fn eligible_providers<'a>(
    config: &'a Config,
    exclude_stoke: bool,
    allowed_tiers: &[String],
) -> Vec<&'a ProviderConfig> {
    config
        .providers
        .iter()
        .filter(|p| !(exclude_stoke && p.r#type == "stoke"))
        .filter(|p| allowed_tiers.is_empty() || allowed_tiers.iter().any(|tier| tier == &p.tier))
        .collect()
}

/// `Config::provider_for_model` with hop-guard and route-tier filters applied.
fn provider_for_model_filtered<'a>(
    config: &'a Config,
    model: &str,
    exclude_stoke: bool,
    allowed_tiers: &[String],
) -> Option<&'a ProviderConfig> {
    let candidates = eligible_providers(config, exclude_stoke, allowed_tiers);
    candidates
        .iter()
        .find(|p| !p.models.is_empty() && p.models.iter().any(|m| m == model))
        .copied()
        .or_else(|| candidates.first().copied())
}

/// The most a request could cost, priced against the models that will actually run.
///
/// Scaling one model's price by a leg count is not enough: a vote pattern bills each
/// leg at *its own* model's price, and the base model is often only there to pick a
/// provider. Price it that way and an unpriced base yields a hold of zero while the
/// legs spend real dollars — no hold at all, on exactly the routes that spend most.
///
/// Only calls that generate tokens count. A failover attempt that never connects, or
/// a candidate that returns 4xx, produces nothing to bill.
fn hold_amount(
    pricer: &cost::Pricer,
    routing: &str,
    model: &str,
    vote_models: &[String],
    n_samples: usize,
    prompt_tokens: u64,
    max_output_tokens: u64,
) -> f64 {
    let one = |m: &str| pricer.max_cost(m, prompt_tokens, max_output_tokens);
    match routing {
        // One model, N samples, every one of them generated and billed.
        "self_consistency" => one(model) * n_samples.max(1) as f64,
        // Every candidate generates; the vote picks a winner afterwards.
        "parallel_vote" if !vote_models.is_empty() => {
            vote_models.iter().map(|m| one(m)).sum()
        }
        // First success wins and the losers never generated, but which model wins
        // decides the price. Hold for the dearest of them.
        "stream_race" if !vote_models.is_empty() => {
            vote_models.iter().map(|m| one(m)).fold(0.0, f64::max)
        }
        _ => one(model),
    }
}

/// Measures a live SSE stream: time-to-first-token (connect time already
/// includes prefill for Ollama; we add the delta to the first body chunk),
/// tokens/sec (SSE `data:` events ≈ tokens), and — for providers that charge —
/// the token usage they report on the final frame. Records into the registry and
/// the budget on Drop, which also fires on client disconnect, so a stream that is
/// abandoned halfway still teaches the predictor and still bills the caller.
/// Owns the in-flight guard for the stream's lifetime.
struct StreamMeter {
    _guard: Option<nodes::InflightGuard>,
    registry: Arc<nodes::NodeRegistry>,
    node: String,
    model: String,
    connect_ms: u64,
    started: std::time::Instant,
    first_chunk_ms: Option<f64>,
    last_chunk_ms: f64,
    events: u64,
    /// Reads the provider's usage report out of the stream as it passes.
    usage: sse::UsageScanner,
    /// Set only for providers whose tokens cost money. A free tier needs no
    /// accounting, and is never asked to report usage in the first place.
    billing: Option<StreamBilling>,
}

/// What the meter needs in order to charge for a stream once it ends.
struct StreamBilling {
    budget: Arc<BudgetGuard>,
    api_key: String,
    /// Fallback when the provider never reports usage. An estimate, and labelled one.
    prompt_tokens_est: u64,
    /// The hold taken on this key before the stream started. Dropped after the
    /// real cost is recorded, so the money is never counted twice — once as
    /// reserved and once as spent — and never leaks if the client vanishes.
    _reservation: Option<budget::SpendReservation>,
}

impl StreamMeter {
    fn new(
        guard: Option<nodes::InflightGuard>,
        registry: Arc<nodes::NodeRegistry>,
        node: String,
        model: String,
        connect_ms: u64,
        billing: Option<StreamBilling>,
    ) -> Self {
        Self {
            _guard: guard,
            registry,
            node,
            model,
            connect_ms,
            started: std::time::Instant::now(),
            first_chunk_ms: None,
            last_chunk_ms: 0.0,
            events: 0,
            usage: sse::UsageScanner::new(sse::Wire::OpenAi),
            billing,
        }
    }

    fn on_chunk(&mut self, bytes: &[u8]) {
        let now_ms = self.started.elapsed().as_secs_f64() * 1000.0;
        if self.first_chunk_ms.is_none() {
            self.first_chunk_ms = Some(now_ms);
        }
        self.last_chunk_ms = now_ms;
        self.events += bytes.windows(5).filter(|w| *w == &b"data:"[..]).count() as u64;
        if self.billing.is_some() {
            self.usage.feed(bytes);
        }
    }
}

impl Drop for StreamMeter {
    fn drop(&mut self) {
        if let Some(first) = self.first_chunk_ms {
            let ttft_ms = self.connect_ms as f64 + first;
            let gen_ms = (self.last_chunk_ms - first).max(0.0);
            // subtract the [DONE] terminator from the token approximation
            let tokens = self.events.saturating_sub(1);
            self.registry
                .record_stream_stats(&self.node, &self.model, ttft_ms, tokens, gen_ms);
        }

        let Some(mut billing) = self.billing.take() else {
            return;
        };

        let (usage, measured) = match self.usage.usage() {
            Some(u) => (u, true),
            None => {
                // No final tally: either the provider never reported, or the
                // stream ended before the frame carrying it. Recording $0 is the
                // exact bug this path exists to fix, so estimate — using whatever
                // partial truth the provider did give us, and label it a guess.
                let partial = self.usage.partial();
                (
                    sse::Usage {
                        prompt_tokens: partial
                            .map(|u| u.prompt_tokens)
                            .filter(|&t| t > 0)
                            .unwrap_or(billing.prompt_tokens_est),
                        completion_tokens: partial
                            .map(|u| u.completion_tokens)
                            .unwrap_or(0)
                            .max(self.usage.frames()),
                    },
                    false,
                )
            }
        };

        let cost = cost::global()
            .calculate(&self.model, Some(&usage.to_openai_json()))
            .cost_usd;

        let _ = security::settle(
            &billing.budget,
            &billing.api_key,
            billing._reservation.take(),
            cost,
            measured,
        )
        .map_err(|error| tracing::error!("stream settlement failed: {error}"));

        if measured {
            tracing::info!(
                "stream billed: model={} node={} tokens={}+{} cost=${:.6}",
                self.model,
                self.node,
                usage.prompt_tokens,
                usage.completion_tokens,
                cost
            );
        } else {
            tracing::warn!(
                "stream billed from an ESTIMATE: model={} node={} reported no usage; \
                 charged ${:.6} for ~{}+{} tokens{}. The cap is working from a guess for this key.",
                self.model,
                self.node,
                cost,
                usage.prompt_tokens,
                usage.completion_tokens,
                if self.usage.lost_data() {
                    "; a stream line exceeded the buffer"
                } else {
                    ""
                }
            );
        }
    }
}

async fn list_pricing() -> Json<Value> {
    let pricer = cost::global();
    let prices: Vec<Value> = pricer
        .all_prices()
        .iter()
        .map(|(model, p)| {
            json!({
                "model": model,
                "input_per_1m": p.input_per_1m,
                "output_per_1m": p.output_per_1m,
                "local": p.input_per_1m == 0.0 && p.output_per_1m == 0.0,
            })
        })
        .collect();
    Json(json!({ "pricing": prices }))
}

async fn list_models(State(state): State<AppState>) -> Json<Value> {
    // Discover each provider's current catalog. Static config is only the
    // fail-safe when discovery is unavailable. Explicit claude-stoke-* aliases
    // let Claude Desktop select non-Anthropic models without pretending those
    // models are Claude.
    let mut models: Vec<Value> = Vec::new();
    let mut claude_models: Option<Vec<String>> = None;
    let mut codex_models: Option<Vec<String>> = None;
    for provider in state.config.providers.iter() {
        let discovered = match provider.r#type.as_str() {
            "claude_subscription" => {
                if claude_models.is_none() {
                    claude_models = Some(fetch_claude_subscription_models().await);
                }
                claude_models.clone().unwrap_or_default()
            }
            "codex_subscription" => {
                if codex_models.is_none() {
                    codex_models = Some(fetch_codex_subscription_models().await);
                }
                codex_models.clone().unwrap_or_default()
            }
            "openai_compatible" if matches!(provider.tier.as_str(), "local" | "remote") => {
                fetch_openai_compatible_models(provider).await
            }
            _ => Vec::new(),
        };
        let effective = if discovered.is_empty() {
            if provider.models.is_empty() {
                vec![format!("{}:*", provider.name)]
            } else {
                provider.models.clone()
            }
        } else {
            discovered
        };

        for model in &effective {
            models.push(json!({ "id": model, "provider": provider.name }));
        }
        for alias in crate::model_alias::aliases_for_provider(
            &provider.name,
            &provider.r#type,
            &provider.tier,
            &effective,
            state
                .config
                .providers
                .iter()
                .filter(|p| p.r#type == "codex_subscription")
                .count(),
        ) {
            models.push(json!({ "id": alias, "provider": provider.name }));
        }
    }

    Json(json!({ "object": "list", "data": models }))
}

/// Live model discovery for the Claude subscription: GET api.anthropic.com
/// /v1/models with the store's OAuth token (the same token the subscription
/// path forwards). Empty on any failure — callers then use the config list.
/// Token material never leaves this function and nothing is logged.
async fn fetch_claude_subscription_models() -> Vec<String> {
    let resolver = crate::messages::default_subscription_token_resolver();
    let Ok(token) = resolver().await else {
        return Vec::new();
    };
    let Ok(resp) = (&*router::SHARED_CLIENT)
        .get("https://api.anthropic.com/v1/models?limit=100")
        .bearer_auth(&token)
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .await
    else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    #[derive(serde::Deserialize)]
    struct ModelEntry {
        id: String,
    }
    #[derive(serde::Deserialize)]
    struct ModelsResponse {
        data: Vec<ModelEntry>,
    }
    match resp.json::<ModelsResponse>().await {
        Ok(parsed) => parsed.data.into_iter().map(|m| m.id).collect(),
        Err(_) => Vec::new(),
    }
}

/// Live Codex catalog from the user's native Codex/ChatGPT app login.
/// Credentials are read owner-locally from ~/.codex/auth.json, sent only to
/// the exact chatgpt.com host with redirects disabled, and never logged.
/// Empty on stale/missing login or any upstream failure; callers then use the
/// operator's configured fallback list.
async fn fetch_codex_subscription_models() -> Vec<String> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let path = std::path::PathBuf::from(home).join(".codex/auth.json");
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(auth) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some((token, account_id)) = codex_auth_parts(&auth) else {
        return Vec::new();
    };

    let url = format!(
        "{}/models?client_version=1.0.0",
        crate::subscription::CHATGPT_CODEX_BASE
    );
    if crate::subscription::validate_oauth_destination(&url, "chatgpt.com").is_err() {
        return Vec::new();
    }
    let Ok(resp) = (&*crate::subscription::OAUTH_CLIENT)
        .get(url)
        .bearer_auth(token)
        .header("chatgpt-account-id", account_id)
        .header("originator", "codex_cli_rs")
        .send()
        .await
    else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(body) = resp.json::<Value>().await else {
        return Vec::new();
    };
    codex_model_ids(&body)
}

pub(crate) fn codex_auth_parts(auth: &Value) -> Option<(&str, &str)> {
    let tokens = auth.get("tokens")?;
    let token = tokens.get("access_token")?.as_str()?.trim();
    let account_id = tokens.get("account_id")?.as_str()?.trim();
    if token.is_empty() || account_id.is_empty() {
        return None;
    }
    Some((token, account_id))
}

fn codex_model_ids(body: &Value) -> Vec<String> {
    body.get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| model.get("slug").and_then(Value::as_str))
        .filter(|slug| !slug.is_empty())
        .map(str::to_string)
        .collect()
}

fn openai_model_ids(body: &Value) -> Vec<String> {
    body.get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| model.get("id").and_then(Value::as_str))
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect()
}

async fn fetch_openai_compatible_models(provider: &ProviderConfig) -> Vec<String> {
    let url = format!("{}/models", provider.base_url.trim_end_matches('/'));
    let mut request = (&*router::SHARED_CLIENT).get(url);
    let api_key = provider.resolve_api_key();
    if !api_key.is_empty() {
        request = request.bearer_auth(api_key);
    }
    let Ok(response) = request.send().await else {
        return Vec::new();
    };
    if !response.status().is_success() {
        return Vec::new();
    }
    match response.json::<Value>().await {
        Ok(body) => openai_model_ids(&body),
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
mod subscription_model_discovery_tests {
    use super::{codex_auth_parts, codex_model_ids, openai_model_ids};
    use serde_json::json;

    #[test]
    fn codex_catalog_uses_live_slugs_in_upstream_order() {
        let body = json!({
            "models": [
                {"slug": "future-primary", "display_name": "Future Primary"},
                {"slug": "future-fast"},
                {"id": "missing-slug"},
                {"slug": ""}
            ]
        });
        assert_eq!(
            codex_model_ids(&body),
            vec!["future-primary".to_string(), "future-fast".to_string()]
        );
    }

    #[test]
    fn openai_catalog_uses_live_ids_in_upstream_order() {
        let body = json!({
            "data": [
                {"id": "ornith:9b"},
                {"id": "future.model"},
                {"name": "missing-id"},
                {"id": ""}
            ]
        });
        assert_eq!(
            openai_model_ids(&body),
            vec!["ornith:9b".to_string(), "future.model".to_string()]
        );
    }

    #[test]
    fn codex_auth_requires_both_nonempty_parts() {
        let auth = json!({"tokens": {"access_token": " secret ", "account_id": " acct "}});
        assert_eq!(codex_auth_parts(&auth), Some(("secret", "acct")));
        assert!(codex_auth_parts(&json!({"tokens": {"access_token": "secret"}})).is_none());
        assert!(
            codex_auth_parts(&json!({"tokens": {"access_token": "", "account_id": "acct"}}))
                .is_none()
        );
    }
}

async fn list_routes(State(state): State<AppState>) -> Json<Value> {
    let routes: Vec<Value> = state
        .config
        .routes
        .iter()
        .map(|r| {
            json!({
                "name": r.name,
                "path": r.path,
                "routing": r.routing,
                "model": r.model,
                "vote_models": r.vote_models,
                "builtins": r.builtins,
                "allowed_tiers": r.allowed_tiers,
                "stream": r.stream,
                "coalesce": r.coalesce,
                "budget_usd": r.budget_usd,
                "rate_limit": r.rate_limit,
            })
        })
        .collect();
    Json(json!({ "routes": routes }))
}

async fn chat_completions(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    Json(req): Json<ChatCompletionRequest>,
) -> Response {
    let mut receipt = crate::visitors::Receipt::default();
    let response = serve_chat_completions(state, headers, uri, req, &mut receipt).await;
    receipt.attach(response)
}

async fn serve_chat_completions(
    state: AppState,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    mut req: ChatCompletionRequest,
    receipt: &mut crate::visitors::Receipt,
) -> Response {
    // Auth check: gateway identity via x-stoke-key / x-api-key alias, or the
    // legacy Bearer form — matching the global middleware gate above.
    let api_key = match state.auth.validate_gateway_headers(&headers) {
        Some(k) => k,
        None => {
            return (StatusCode::UNAUTHORIZED, "Invalid or missing API key").into_response();
        }
    };
    let cache_control_bypass = cache_control_bypasses_response_cache(&headers);

    // Compute prompt hash for loop detection (model + messages + temp)
    let prompt_text: String = req
        .messages
        .iter()
        .filter_map(|m| m.get("content").and_then(|c| c.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    let prompt_hash = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(req.model.as_bytes());
        hasher.update(prompt_text.as_bytes());
        hasher.update(req.temperature.unwrap_or(0.0).to_be_bytes());
        hex::encode(hasher.finalize())
    };

    // Budget + rate limit check + loop detection (exact + semantic)
    *receipt = match state.budget.visitors.admit(
        &state.budget, &api_key, &headers, &prompt_hash, &prompt_text,
        |reason| {
            record_decision(
                &state,
                dashboard::Outcome::Blocked,
                &req.model,
                "enforcement",
                "",
                reason.to_string(),
                0.0,
                0,
            );
        },
    ).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };

    // Federation hop count: >= 1 means this request already crossed a Stoke
    // gateway. Federated (type = "stoke") providers are then excluded from
    // every routing path so requests can never loop between gateways.
    let hop: u32 = headers
        .get("x-stoke-hop")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<u32>().ok())
        .map(|v| v.min(16)) // clamp: forged huge values must not overflow hop+1 math
        .unwrap_or(0);
    let exclude_stoke = hop >= 1;

    // Resolve route profile by path (multi-endpoint routing)
    let path = uri.path();
    let route_profile = state.config.routes.iter().find(|r| r.path == path);
    let allowed_tiers = route_profile
        .map(|profile| profile.allowed_tiers.as_slice())
        .unwrap_or(&[]);

    let mut model = req.model.clone();

    // Determine routing: route profile > request extra > config default.
    //
    // A fan-out pattern turns one inbound request into N billed provider calls,
    // so choosing one is an operator decision. Enforcement happens below, on the
    // *resolved* routing — `auto` names no fan-out here but can resolve into one.
    let mut routing_from_caller = false;
    let mut routing = if let Some(profile) = route_profile {
        profile.routing.clone()
    } else {
        match req.extra.get("routing").and_then(|v| v.as_str()) {
            Some(asked) => {
                routing_from_caller = true;
                asked.to_string()
            }
            None => state
                .config
                .routing
                .clone()
                .unwrap_or_else(|| "single".to_string()),
        }
    };

    // Determine vote_models: route profile > request extra
    let mut vote_models: Vec<String> = if let Some(profile) = route_profile {
        profile.vote_models.clone()
    } else {
        req.extra
            .get("vote_models")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    };

    // Apply route profile model if set
    if let Some(profile) = route_profile {
        if !profile.model.is_empty() {
            req.model = profile.model.clone();
            model = profile.model.clone();
        }
    }

    // Plugin: pre_request — can override model, routing, vote_models, or block
    let plugin_overrides = if state.plugins.has_pre_request() {
        match state
            .plugins
            .pre_request(&req.model, &routing, &req.messages, &api_key)
            .await
        {
            Ok(result) => {
                if let Some(ref m) = result.model {
                    if !m.is_empty() {
                        req.model = m.clone();
                        model = m.clone();
                    }
                }
                if let Some(ref r) = result.routing {
                    if !r.is_empty() {
                        routing = r.clone();
                    }
                }
                if let Some(ref vm) = result.vote_models {
                    vote_models = vm.clone();
                }
                true
            }
            Err(block_msg) => {
                return (StatusCode::FORBIDDEN, block_msg).into_response();
            }
        }
    } else {
        false
    };

    // JS plugin: pre_request — can override model, routing, vote_models, or block.
    // JsRuntime is !Send, so we must use spawn_blocking to avoid holding the mutex
    // across .await points (which would make the handler future !Send).
    #[cfg(feature = "js-plugins")]
    if !state.js_plugins.is_empty() {
        let js_result = tokio::task::spawn_blocking({
            let js_plugins = state.js_plugins.clone();
            let model = req.model.clone();
            let routing = routing.clone();
            let messages = req.messages.clone();
            let api_key = api_key.clone();
            move || js_plugins.pre_request(&model, &routing, &messages, &api_key)
        })
        .await
        .unwrap_or_else(|e| {
            tracing::error!("JS pre_request join error: {}", e);
            Err("JS plugin interrupted".to_string())
        });

        match js_result {
            Ok((js_model, js_routing, js_vote_models, js_block)) => {
                if let Some(reason) = js_block {
                    return (StatusCode::FORBIDDEN, reason).into_response();
                }
                if let Some(m) = js_model {
                    if !m.is_empty() {
                        req.model = m.clone();
                        model = m.clone();
                    }
                }
                if let Some(r) = js_routing {
                    if !r.is_empty() {
                        routing = r.clone();
                    }
                }
                if let Some(vm) = js_vote_models {
                    vote_models = vm.clone();
                }
            }
            Err(e) => {
                tracing::error!("JS pre_request plugin error: {}", e);
                return (StatusCode::FORBIDDEN, e).into_response();
            }
        }
    };

    // Built-in: pre_request (prompt harness) — inject system prompts
    if let Some(ref profile) = route_profile {
        if profile.builtins.contains(&"prompt_harness".to_string()) {
            if let Ok(Some(msgs)) = state
                .builtins
                .pre_request(&model, &routing, &req.messages, &api_key)
                .await
            {
                if let Some(arr) = msgs.as_array() {
                    req.messages = arr.clone();
                }
            }
        }
    }

    // Plugin: prompt_filter — can block or redact messages
    if state.plugins.has_prompt_filter() {
        match state
            .plugins
            .prompt_filter(&req.messages, &model, &api_key)
            .await
        {
            Ok(filtered) => {
                req.messages = filtered;
            }
            Err(block_msg) => {
                return (StatusCode::FORBIDDEN, block_msg).into_response();
            }
        }
    }

    // Built-in: prompt_filter (PII redaction) — strip secrets from messages
    if let Some(ref profile) = route_profile {
        if profile.builtins.contains(&"pii_redact".to_string()) {
            match state
                .builtins
                .prompt_filter(&req.messages, &model, &api_key)
                .await
            {
                Ok(Some(filtered)) => {
                    req.messages = filtered;
                    tracing::info!("pii_redact: redacted sensitive data from prompt");
                }
                Ok(None) => {}
                Err(error) => return (StatusCode::FORBIDDEN, error).into_response(),
            }
        }
    }

    // JS plugin: prompt_filter — can block or redact messages
    #[cfg(feature = "js-plugins")]
    if !state.js_plugins.is_empty() {
        let js_result = tokio::task::spawn_blocking({
            let js_plugins = state.js_plugins.clone();
            let messages = req.messages.clone();
            let model = model.clone();
            let api_key = api_key.clone();
            move || js_plugins.prompt_filter(&messages, &model, &api_key)
        })
        .await
        .unwrap_or_else(|e| {
            tracing::error!("JS prompt_filter join error: {}", e);
            Err("JS plugin interrupted".to_string())
        });

        match js_result {
            Ok((Some(filtered), None)) => {
                req.messages = filtered;
            }
            Ok((_, Some(block_reason))) => {
                return (StatusCode::FORBIDDEN, block_reason).into_response();
            }
            Ok((None, None)) => {}
            Err(e) => {
                tracing::error!("JS prompt_filter plugin error: {}", e);
                return (StatusCode::FORBIDDEN, e).into_response();
            }
        }
    }

    // For self_consistency: number of samples and temperature. The caller names a
    // number; the operator sets the ceiling. Unclamped, `n_samples` is a direct
    // multiplier on the bill (router.rs loops over it, one provider call each).
    let n_samples = (req
        .extra
        .get("n_samples")
        .and_then(|v| v.as_u64())
        .unwrap_or(5) as usize)
        .clamp(1, state.config.limits.max_n_samples);
    let sc_temperature = req
        .extra
        .get("temperature")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.7) as f32;

    // Validate caller-supplied multiplicity before routing cleanup removes
    // internal forwarding fields such as n_samples.
    for field in ["n", "n_samples", "best_of"] {
        if let Some(value) = req.extra.get(field) {
            let valid = value
                .as_u64()
                .is_some_and(|n| n > 0 && n <= state.config.limits.max_n_samples as u64);
            if !valid {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("{field} must be a positive integer <= {}", state.config.limits.max_n_samples),
                )
                    .into_response();
            }
        }
    }

    // Save extra fields for auto-routing before cleanup
    let original_extra = req.extra.clone();

    // Clean up our extra fields before forwarding to provider
    req.extra.remove("routing");
    req.extra.remove("vote_models");
    req.extra.remove("test_code");
    req.extra.remove("entry_point");
    req.extra.remove("n_samples");
    req.extra.remove("sc_temperature");

    // Auto-routing: classify prompt and pick best pattern + model
    // Auto v2: scorer receipts + counterfactual, carried into the response
    // and the savings ledger.
    let mut auto_note: Option<Value> = None;
    let mut auto_counterfactual_usd: f64 = 0.0;
    let mut auto_routed = false;

    // Array-aware prompt size (handles OpenAI content-parts form; the
    // loop-detection prompt_text only sees string content). Used by the auto
    // scorer and the hedge size gate — both must not undersize array prompts.
    let prompt_chars = auto_route::extract_text(&req.messages).len();

    if routing == "auto" {
        // Sync resolution: explicit [auto_route] config first, then models
        // discovered on the user's own nodes. No built-in names, no probing.
        let opts = auto_route::RouteOpts::resolve(&state.config, &state.nodes, &original_extra);
        let facts = auto_route::RequestFacts {
            prompt_tokens_est: (prompt_chars / 4) as u64,
            gen_tokens_est: req.max_tokens.map(|m| m.min(4096) as u64).unwrap_or(512),
            has_tools: req.extra.contains_key("tools"),
            mode: auto_route::Mode::from_model_name(&req.model),
        };
        let decision = auto_route::decide(
            &req.messages,
            &opts,
            &state.nodes.discovered(),
            cost::global(),
            &facts,
        );
        tracing::info!(
            "auto-route: class={:?} -> pattern={}, model={}, reason={}",
            decision.class,
            decision.pattern,
            decision.model,
            decision.reason
        );
        if decision.model.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                format!(
                    "auto routing could not resolve a model ({}). Set default_model or an \
                     [auto_route] section in stoke.toml, or ensure at least one model is \
                     discoverable on a configured node (see GET /v1/nodes).",
                    decision.reason
                ),
            )
                .into_response();
        }

        let cand_json = |c: &auto_route::ScoredCandidate| {
            json!({
                "model": c.model,
                "node": c.node,
                "warm": c.warm,
                "est_cost_usd": (c.est_cost_usd * 1e6).round() / 1e6,
                "predicted_ms": c.predicted_ms.round(),
                "excluded": c.excluded,
            })
        };
        auto_note = Some(json!({
            "mode": facts.mode.label(),
            "class": format!("{:?}", decision.class),
            "chosen": decision.chosen.as_ref().map(cand_json),
            "not_taken": decision.not_taken.iter().map(cand_json).collect::<Vec<_>>(),
            "counterfactual_usd_est": (decision.counterfactual_usd * 1e6).round() / 1e6,
        }));
        auto_counterfactual_usd = decision.counterfactual_usd;
        auto_routed = true;

        routing = decision.pattern.clone();
        model = decision.model.clone();
        req.model = decision.model.clone();
        if !decision.vote_models.is_empty() {
            vote_models = decision.vote_models.clone();
        }
    }

    // ─── Fan-out enforcement, on the RESOLVED routing ────────────────────────
    // Everything that can name a routing pattern has now spoken: the route
    // profile, the request body, the config default, the auto-router, and the
    // pre_request plugins. (The auto-router no longer resolves into the removed
    // test-execution patterns, but the gate stays on the resolved routing so a
    // caller can never name a fan-out through a pattern alias.)
    if config::is_fanout_routing(&routing)
        && routing_from_caller
        && !state.config.limits.allow_caller_routing
    {
        let reason = format!(
            "routing resolved to \"{routing}\", which issues multiple provider calls per \
             request, and the caller selected it. Pin it in a [[routes]] profile or the \
             top-level `routing` setting, or set [limits] allow_caller_routing = true."
        );
        record_decision(
            &state,
            dashboard::Outcome::Blocked,
            &model,
            &routing,
            "",
            reason.clone(),
            0.0,
            0,
        );
        return (StatusCode::FORBIDDEN, reason).into_response();
    }

    // Ceiling on the fan-out width, whatever its source — including the
    // auto-router, which reassigns vote_models wholesale from [auto_route].
    if vote_models.len() > state.config.limits.max_vote_models {
        tracing::warn!(
            "vote_models truncated from {} to the [limits] max_vote_models of {}",
            vote_models.len(),
            state.config.limits.max_vote_models
        );
        vote_models.truncate(state.config.limits.max_vote_models);
    }

    let finite = security::capped(&state.config, &api_key);
    let bounded_text = finite
        && cost::global().is_priced(&model)
        && eligible_providers(&state.config, exclude_stoke, allowed_tiers)
            .iter()
            .any(|p| cost::global().is_metered(&p.tier, &model));
    if finite && routing != "single" {
        return (
            StatusCode::FORBIDDEN,
            "Finite budgets support single routing only; multi-call billing cannot be bounded safely",
        )
            .into_response();
    }
    if req.stream.unwrap_or(false)
        && (!state.config.plugins.post_response.is_empty()
            || !state.config.plugins.scripts.is_empty()
            || route_profile.map_or(false, |p| p.builtins.contains(&"code_formatter".to_string())))
    {
        return (StatusCode::FORBIDDEN, "Streaming cannot enforce mandatory output policy").into_response();
    }
    let mut normalized = serde_json::to_value(&req).unwrap_or_default();
    for field in ["n", "n_samples", "best_of"] {
        if let Some(value) = req.extra.get(field) {
            let valid = value
                .as_u64()
                .is_some_and(|n| n > 0 && n <= state.config.limits.max_n_samples as u64);
            if !valid {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("{field} must be a positive integer <= {}", state.config.limits.max_n_samples),
                )
                    .into_response();
            }
        }
    }
    if let Some(object) = normalized.as_object_mut() {
        object.retain(|_, value| !value.is_null());
    }
    let (max_output, copies) = match security::normalize(
        &mut normalized,
        "max_tokens",
        state.config.limits.assumed_max_output_tokens,
        state.config.limits.max_n_samples,
        bounded_text,
    ) {
        Ok(values) => values,
        Err(error) => return (StatusCode::BAD_REQUEST, error).into_response(),
    };
    req = match serde_json::from_value(normalized) {
        Ok(request) => request,
        Err(error) => return (StatusCode::BAD_REQUEST, format!("Invalid normalized request: {error}")).into_response(),
    };
    let normalized = serde_json::to_value(&req).unwrap_or_default();

    tracing::info!(
        "Request: model={}, routing={}, vote_models={:?}",
        model,
        routing,
        vote_models
    );

    // A cache hit costs nothing and contacts no provider, so look it up before
    // holding money against the cap. Reserving first would refuse a free answer
    // whenever the key's remaining budget was smaller than a request it never made.
    // (`cache_key` is None for streams, so this is a no-op on the streaming path.)
    // Check cache for single routing at temp=0 (deterministic requests only)
    // Two-layer: exact match (hash) + semantic match (embedding similarity).
    // Scope both response caching and request coalescing to this visitor.
    let cache_scope = ResponseCache::scope_of(receipt.cache_scope.as_deref().unwrap_or(&api_key), path);
    let response_cache_policy = route_profile.and_then(|profile| profile.response_cache.as_ref());
    let cache_eligible = routing == "single"
        && !req.stream.unwrap_or(false)
        && !cache_control_bypass
        && !matches!(response_cache_policy.map(|p| p.mode.as_str()), Some("off"));
    let exact_route_ttl = response_cache_policy
        .and_then(|policy| (policy.mode == "exact").then(|| policy.ttl_secs).flatten())
        .map(|ttl_secs| state.cache.effective_ttl(ttl_secs));
    let exact_route = exact_route_ttl.is_some();
    let route_coalescing = route_profile.map(|profile| profile.coalesce).unwrap_or(false);
    let mut cache_key: Option<String> = None;
    let mut cache_prompt: Option<String> = None;
    let mut semantic_identity: Option<String> = None;
    if cache_eligible {
        let cache_request = serde_json::to_value(&req).unwrap_or_default();
        cache_key = ResponseCache::cache_key(&cache_scope, &model, &cache_request);
        if !exact_route {
            cache_prompt = Some(ResponseCache::extract_prompt(&req.messages));
            semantic_identity = ResponseCache::semantic_identity(&cache_scope, &model, &cache_request);
        }
    }
    if let Some(ref key) = cache_key {
        let cached = if let Some(ttl) = exact_route_ttl {
            exact_cache_hit(&state.cache, key, ttl)
        } else {
            state.cache.get_smart(key, &cache_scope, cache_prompt.as_deref().unwrap_or_default(), semantic_identity.as_deref()).await
                .map(|(_matched_key, response)| response)
        };
        if let Some(cached) = cached {
            tracing::info!("cache hit: key={}", &key[..8]);
            record_decision(
                &state,
                dashboard::Outcome::CacheHit,
                &model,
                &routing,
                "response cache",
                "Deterministic response reused",
                0.0,
                0,
            );
            return response_with_cache_marker(cached, "hit");
        }
    }

    // Coalescing is deliberately after auth/rate/loop admission and before the
    // budget reservation. Followers reserve nothing: they either reuse a valid
    // exact-cache entry after the bounded wait, or continue through one normal
    // dispatch of their own. The leader guard clears this registration on every
    // success, error, non-cacheable response, and cancellation path.
    let mut _coalescing_leader = None;
    if cache_eligible && exact_route && route_coalescing {
        if let (Some(key), Some(ttl)) = (cache_key.as_deref(), exact_route_ttl) {
            match claim_exact_or_cached(&state.coalescer, &state.cache, key, ttl) {
                Err(cached) => {
                    record_coalesced_cache_hit(&state, &model, &routing);
                    return response_with_cache_marker(cached, "coalesced");
                }
                Ok(Claim::Leader(guard)) => _coalescing_leader = Some(guard),
                Ok(Claim::Follower(waiter)) => {
                    if waiter.wait().await {
                        if let Some(cached) = exact_cache_hit(&state.cache, key, ttl) {
                            record_coalesced_cache_hit(&state, &model, &routing);
                            return response_with_cache_marker(cached, "coalesced");
                        }
                    }
                }
                Ok(Claim::Bypass) => {}
            }
        }
    }

    // ─── Hold the money this request could cost ──────────────────────────────
    // `check_with_prompt` admitted this request against what has already been
    // *charged*. A stream is charged when it ends, so without a hold, every
    // concurrent request on a nearly-exhausted key is admitted against a figure
    // that ignores all the others in flight. The hold is released by its guard —
    // on the early returns below, at the end of this handler, or when a stream
    // finishes or its client hangs up.
    let any_metered_provider = eligible_providers(
        &state.config,
        exclude_stoke,
        allowed_tiers,
    )
    .iter()
    .any(|provider| cost::global().is_metered(&provider.tier, &model));
    let hold = if any_metered_provider {
        hold_amount(
            cost::global(),
            &routing,
            &model,
            &vote_models,
            n_samples,
            security::input_bound(&normalized),
            max_output,
        ) * copies as f64
    } else {
        0.0
    };
    let mut reservation = match state.budget.try_reserve(&api_key, hold) {
        Ok(r) => r,
        Err(reason) => {
            record_decision(
                &state,
                dashboard::Outcome::Blocked,
                &model,
                &routing,
                "budget guard",
                reason.clone(),
                0.0,
                0,
            );
            return crate::visitors::refused(reason);
        }
    };
    security::dispatch(&mut reservation);

    // Only a proven single-upstream failure may carry upstream retry metadata.
    // Multi-provider/fusion and local policy errors remain generic.
    let mut upstream_error: Option<router::UpstreamErrorMetadata> = None;

    // Streaming: supported for single routing (direct passthrough) and stream_race.
    // Fusion patterns aggregate multiple responses and can't stream.
    // stream_race: race multiple providers/models, first to connect wins.
    if req.stream.unwrap_or(false) && (routing == "single" || routing == "stream_race") {
        let body = serde_json::to_value(&req).unwrap_or_default();

        // Each branch resolves to (guard, winning node, connect ms, response, the
        // model that actually served). The served model is not always the one the
        // caller named: a vote race rewrites it per leg, and the bill must be
        // priced against what ran, not against what was asked for.
        let race_result: Result<
            (
                Option<nodes::InflightGuard>,
                String,
                u64,
                reqwest::Response,
                String,
            ),
            (StatusCode, String),
        > = if routing == "stream_race" {
            // Race multiple models on the same provider (or across providers if vote_models given)
            if !vote_models.is_empty() {
                // always exclude federated gateways from races: stream_fusion
                // doesn't propagate x-stoke-hop, and racing a gateway amplifies load
                let provider =
                    provider_for_model_filtered(&state.config, &model, true, allowed_tiers)
                        .ok_or_else(|| {
                            (
                                StatusCode::NOT_FOUND,
                                format!("No provider for model: {}", model),
                            )
                        });
                match provider {
                    Ok(p) => stream_fusion::stream_race_models(p, &vote_models, &body)
                        .await
                        .map(|(pname, mname, resp)| {
                            tracing::info!("stream_race winner: {}/{}", pname, mname);
                            let guard = state.nodes.begin(&pname);
                            (guard, pname, 0, resp, mname)
                        })
                        .map_err(|e| (StatusCode::BAD_GATEWAY, e)),
                    Err(e) => Err(e),
                }
            } else {
                let providers: Vec<_> = eligible_providers(&state.config, true, allowed_tiers);
                stream_fusion::stream_race(providers, &body)
                    .await
                    .map(|(pname, resp)| {
                        let guard = state.nodes.begin(&pname);
                        (guard, pname, 0, resp, model.clone())
                    })
                    .map_err(|e| (StatusCode::BAD_GATEWAY, e))
            }
        } else {
            // Single routing with failover — candidates ordered by node placement
            // (warm > cold > unknown; ties by tier, in-flight, latency EWMA)
            let (mut ranked, explain) = state.nodes.rank_with_tiers(
                &model,
                &state.config.providers,
                exclude_stoke,
                allowed_tiers,
            );
            tracing::info!("stream placement: {}", explain.join("; "));
            if ranked.is_empty() {
                let code = if allowed_tiers.is_empty() {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::FORBIDDEN
                };
                let message = if allowed_tiers.is_empty() {
                    format!("No provider for model: {} ({})", model, explain.join("; "))
                } else {
                    format!(
                        "Route policy forbids every provider for model: {} ({})",
                        model,
                        explain.join("; ")
                    )
                };
                return (code, message).into_response();
            }
            // A finite key gets exactly one dispatched attempt. An uncertain
            // provider response must consume its own hold rather than retrying
            // another provider under the same reservation.
            if finite {
                ranked.truncate(1);
            }
            // Hedged dispatch (opt-in): small prompt + top-2 candidates both
            // zero-marginal and verifiably holding the model → race them,
            // first past prefill wins. Duplicate local compute buys tail latency.
            // Never hedge a finite request: it has one dispatch, not one winner.
            let hedge_pair = if !finite
                && state.config.auto_route.hedge
                && prompt_chars / 4 < 1500
                && ranked.len() >= 2
                && ranked[..2].iter().all(|p| !cost::global().is_metered(&p.tier, &model))
            {
                let discovered = state.nodes.discovered();
                let holds = |node: &str| {
                    discovered
                        .iter()
                        .any(|d| d.node == node && d.matches(&model))
                };
                (holds(&ranked[0].name) && holds(&ranked[1].name)).then(|| (ranked[0], ranked[1]))
            } else {
                None
            };
            let win = if let Some((a, b)) = hedge_pair {
                tracing::info!("hedging {} across {} + {}", model, a.name, b.name);
                failover::stream_hedged(a, b, &body, &state.nodes, hop)
                    .await
                    .map_err(|error| (StatusCode::BAD_GATEWAY, error))
            } else {
                let single_upstream = ranked.len() == 1;
                match failover::stream_with_failover_detailed(ranked, &body, &state.nodes, hop).await {
                    Ok(win) => Ok(win),
                    Err(error) => {
                        if single_upstream {
                            upstream_error = error.upstream.clone();
                        }
                        let status = if single_upstream {
                            error
                                .upstream
                                .as_ref()
                                .map(|upstream| upstream.status)
                                .unwrap_or(StatusCode::BAD_GATEWAY)
                        } else {
                            StatusCode::BAD_GATEWAY
                        };
                        Err((status, error.message))
                    }
                }
            };
            win.map(|w| {
                (
                    w.guard,
                    w.provider_name,
                    w.connect_ms,
                    w.response,
                    model.clone(),
                )
            })
        };

        match race_result {
            Ok((guard, node_name, connect_ms, provider_resp, served_model)) => {
                // Receipts at dispatch (streamed usage is estimated): zero-
                // marginal when the winning node isn't a cloud provider.
                let zero_marginal = state
                    .config
                    .providers
                    .iter()
                    .find(|p| p.name == node_name)
                    .map(|p| p.tier != "cloud")
                    .unwrap_or(false);
                state.budget.record_receipt(
                    zero_marginal,
                    if auto_routed && zero_marginal {
                        auto_counterfactual_usd
                    } else {
                        0.0
                    },
                );
                if let Some(note) = &auto_note {
                    tracing::info!("stoke_auto (stream): {}", note);
                }
                record_decision(
                    &state,
                    dashboard::Outcome::Allowed,
                    &served_model,
                    &routing,
                    &node_name,
                    "Stream opened",
                    0.0,
                    connect_ms,
                );
                // The meter owns the guard: it measures TTFT + tokens/sec into
                // the registry and keeps in-flight accurate for the stream's
                // whole life (client disconnect included).
                // Bill the stream only where tokens cost money. A provider on a
                // free tier is your own hardware: its usage report, if any, would
                // price at $0 anyway, and it was never asked for one.
                let serving_tier = state
                    .config
                    .providers
                    .iter()
                    .find(|p| p.name == node_name)
                    .map(|p| p.tier.clone())
                    .unwrap_or_default();
                let billing = cost::global().is_metered(&serving_tier, &served_model).then(|| StreamBilling {
                    budget: state.budget.clone(),
                    api_key: api_key.clone(),
                    // Only ever used if the provider reports nothing. ~4 chars/token.
                    prompt_tokens_est: (auto_route::extract_text(&req.messages).len() / 4) as u64,
                    // The stream outlives this handler, and so must its hold.
                    _reservation: reservation.take(),
                });

                let mut meter = StreamMeter::new(
                    guard,
                    state.nodes.clone(),
                    node_name,
                    served_model,
                    connect_ms,
                    billing,
                );
                let byte_stream = provider_resp.bytes_stream().map(move |chunk| {
                    if let Ok(bytes) = &chunk {
                        meter.on_chunk(bytes);
                    }
                    chunk
                });
                let body = axum::body::Body::from_stream(byte_stream);
                return Response::builder()
                    .header("Content-Type", "text/event-stream")
                    .header("Cache-Control", "no-cache")
                    .header("Connection", "keep-alive")
                    .body(body)
                    .unwrap();
            }
            Err((code, msg)) => {
                // Same policy-vs-upstream distinction as the non-streaming path.
                let code = if cost::is_unpriced_error(&msg) {
                    StatusCode::FORBIDDEN
                } else {
                    code
                };
                record_decision(
                    &state,
                    if code == StatusCode::FORBIDDEN {
                        dashboard::Outcome::Blocked
                    } else {
                        dashboard::Outcome::Failed
                    },
                    &model,
                    &routing,
                    "",
                    msg.clone(),
                    0.0,
                    0,
                );
                return response_with_upstream_hints(code, msg, upstream_error.as_ref());
            }
        }
    }

    // Placement decision detail for the response's stoke_route field (single routing)
    let mut route_note: Option<Value> = None;

    let result: Result<ProviderResult, (StatusCode, String)> = async {
        match routing.as_str() {
            "test_vote" | "cascade_test" => {
                // Validated test-execution patterns were removed: they ran
                // caller-supplied Python on the gateway host (the KRYT-1 RCE).
                // Refuse before any provider call; nothing spends, nothing runs.
                Err((
                    StatusCode::BAD_REQUEST,
                    format!(
                        "routing \"{routing}\" is not served: gateway-side execution of \
                         caller test code was removed for security. Use \
                         \"single\"/\"cascade\" client-side, or verify outside the gateway."
                    ),
                ))
            }
            "cascade" => {
                let providers: Vec<_> =
                    eligible_providers(&state.config, exclude_stoke, allowed_tiers);
                cascade(providers, &req)
                    .await
                    .map_err(|e| (StatusCode::BAD_GATEWAY, e))
            }
            "self_consistency" => {
                let provider = provider_for_model_filtered(
                    &state.config,
                    &model,
                    exclude_stoke,
                    allowed_tiers,
                )
                .ok_or_else(|| {
                    (
                        StatusCode::NOT_FOUND,
                        format!("No provider for model: {}", model),
                    )
                })?;
                self_consistency(provider, &model, &req, n_samples, sc_temperature)
                    .await
                    .map_err(|e| (StatusCode::BAD_GATEWAY, e))
            }
            _ => {
                // Node-aware placement: rank candidates (warm > cold > unknown;
                // ties by tier, in-flight count, latency EWMA), try best-first.
                let (mut ranked, explain) = state.nodes.rank_with_tiers(
                    &model,
                    &state.config.providers,
                    exclude_stoke,
                    allowed_tiers,
                );
                if ranked.is_empty() {
                    let code = if allowed_tiers.is_empty() {
                        StatusCode::NOT_FOUND
                    } else {
                        StatusCode::FORBIDDEN
                    };
                    let message = if allowed_tiers.is_empty() {
                        format!("No provider for model: {} ({})", model, explain.join("; "))
                    } else {
                        format!(
                            "Route policy forbids every provider for model: {} ({})",
                            model,
                            explain.join("; ")
                        )
                    };
                    return Err((code, message));
                }
                if finite {
                    ranked.truncate(1);
                }
                let mut last_err = (
                    StatusCode::BAD_GATEWAY,
                    "no candidate attempted".to_string(),
                );
                let mut outcome = None;
                for provider in ranked.iter().take(3) {
                    let _inflight = state.nodes.begin(&provider.name);
                    match call_provider_hop_detailed(provider, &req, hop).await {
                        Ok(r) => {
                            state.nodes.record_success(&provider.name, r.elapsed_ms);
                            route_note = Some(json!({
                                "node": provider.name,
                                "candidates": explain,
                            }));
                            outcome = Some(r);
                            break;
                        }
                        Err(e) => {
                            let client_error = e
                                .upstream
                                .as_ref()
                                .map(|upstream| upstream.status.is_client_error())
                                .unwrap_or(false);
                            // A pricing refusal says nothing about the node's health —
                            // it was never contacted. Counting it as an error would
                            // demote a perfectly good node for a config omission.
                            let policy_refusal = cost::is_unpriced_error(&e.message);
                            if !client_error && !policy_refusal {
                                state.nodes.record_error(&provider.name);
                            }
                            tracing::warn!("placement: {} failed: {}", provider.name, e.message);
                            if ranked.len() == 1 {
                                upstream_error = e.upstream.clone();
                            }
                            let error_status = if ranked.len() == 1 {
                                e.upstream
                                    .as_ref()
                                    .map(|upstream| upstream.status)
                                    .unwrap_or(StatusCode::BAD_GATEWAY)
                            } else {
                                StatusCode::BAD_GATEWAY
                            };
                            last_err = (error_status, e.message);
                            if client_error {
                                break; // deterministic client error — retrying elsewhere just replays it
                            }
                        }
                    }
                }
                outcome.ok_or(last_err)
            }
        }
    }
    .await;

    let result = match result {
        Ok(r) => r,
        Err((code, msg)) => {
            // The pricing gate refuses inside the router, where every failure
            // reads as a provider failure. It is not one — nothing upstream was
            // contacted. Answer 403 so an operator sees a policy refusal.
            let code = if cost::is_unpriced_error(&msg) {
                StatusCode::FORBIDDEN
            } else {
                code
            };
            record_decision(
                &state,
                if code == StatusCode::FORBIDDEN {
                    dashboard::Outcome::Blocked
                } else {
                    dashboard::Outcome::Failed
                },
                &model,
                &routing,
                "",
                msg.clone(),
                0.0,
                0,
            );
            return response_with_upstream_hints(code, msg, upstream_error.as_ref());
        }
    };

    tracing::info!(
        "Response: model={}, provider={} ({}ms) cost=${:.6}",
        model,
        result.provider_name,
        result.elapsed_ms,
        result.cost.cost_usd
    );
    record_decision(
        &state,
        dashboard::Outcome::Allowed,
        &model,
        &routing,
        &result.provider_name,
        "Provider call completed",
        result.cost.cost_usd,
        result.elapsed_ms,
    );

    let serving_is_free = state
        .config
        .providers
        .iter()
        .find(|provider| provider.name == result.provider_name)
        .map(|provider| !cost::global().is_metered(&provider.tier, &model))
        .unwrap_or(false);
    if let Err(error) = security::settle(
        &state.budget,
        &api_key,
        reservation.take(),
        if serving_is_free {
            0.0
        } else {
            result.cost.cost_usd
        },
        !result.cost_estimated,
    ) {
        tracing::error!("request settlement failed: {error}");
    }

    // Inject cost into the response (non-standard field, ignored by OpenAI clients)
    let mut response_json = serde_json::to_value(&result.response).unwrap();
    if let Some(obj) = response_json.as_object_mut() {
        obj.insert(
            "stoke_cost".into(),
            serde_json::to_value(&result.cost).unwrap(),
        );
        obj.insert("stoke_cost_estimated".into(), json!(result.cost_estimated));
        obj.insert("stoke_elapsed_ms".into(), json!(result.elapsed_ms));
        obj.insert("stoke_cache".into(), json!("miss"));
        if let Some(mut note) = route_note.take() {
            if let Some(auto) = auto_note.take() {
                note["auto"] = auto;
            }
            obj.insert("stoke_route".into(), note);
        } else if let Some(auto) = auto_note.take() {
            obj.insert("stoke_route".into(), json!({ "auto": auto }));
        }
    }

    // Plugin: post_response — audit or transform output
    if state.plugins.has_post_response() {
        response_json = match security::post_response(
            &state.config.plugins.post_response,
            &model,
            response_json,
            result.cost.cost_usd,
            result.elapsed_ms,
            &api_key,
        )
        .await
        {
            Ok(response) => response,
            Err(error) => return (StatusCode::BAD_GATEWAY, error).into_response(),
        };
    }

    // Built-in: post_response (code formatter + audit log)
    if let Some(ref profile) = route_profile {
        if profile.builtins.contains(&"code_formatter".to_string())
            || profile.builtins.contains(&"audit_log".to_string())
        {
            if let Some(transformed) = state
                .builtins
                .post_response(
                    &model,
                    &response_json,
                    result.cost.cost_usd,
                    result.elapsed_ms,
                    &api_key,
                )
                .await
            {
                response_json = transformed;
            }
        }
    }

    // JS plugin: post_response — audit or transform output
    #[cfg(feature = "js-plugins")]
    if !state.js_plugins.is_empty() {
        let js_result = tokio::task::spawn_blocking({
            let js_plugins = state.js_plugins.clone();
            let model = model.clone();
            let response = response_json.clone();
            let cost_usd = result.cost.cost_usd;
            let elapsed_ms = result.elapsed_ms;
            let api_key = api_key.clone();
            move || js_plugins.post_response(&model, &response, cost_usd, elapsed_ms, &api_key)
        })
        .await
        .unwrap_or_else(|e| {
            tracing::error!("JS post_response join error: {}", e);
            Err("JS plugin interrupted".to_string())
        });

        match js_result {
            Ok(Some(transformed)) => response_json = transformed,
            Ok(None) => {}
            Err(error) => return (StatusCode::FORBIDDEN, error).into_response(),
        }
    }

    // (spend was recorded above, before the response hooks could return early)

    // Receipts: zero-marginal is determined by the serving provider's tier
    // (not by cost_usd — an unpriced free-tier model prices at $0 and would lie here).
    let zero_marginal = state
        .config
        .providers
        .iter()
        .find(|p| p.name == result.provider_name)
        .map(|p| p.tier != "cloud")
        .unwrap_or(false);
    state.budget.record_receipt(
        zero_marginal,
        if auto_routed && zero_marginal {
            auto_counterfactual_usd
        } else {
            0.0
        },
    );

    if exact_route && !response_is_cacheable_text_completion(&response_json) {
        tracing::debug!("exact response cache: response is not a complete text completion");
    } else if let Some(ref key) = cache_key {
        if exact_route {
            state.cache.put_exact(key, &cache_scope, response_json.clone());
        } else {
            state.cache.put_with_embedding(key, &cache_scope, response_json.clone(), cache_prompt.as_deref().unwrap_or_default(), semantic_identity.as_deref()).await;
        }
    }

    Json(response_json).into_response()
}

fn response_with_upstream_hints(
    status: StatusCode,
    message: String,
    upstream: Option<&router::UpstreamErrorMetadata>,
) -> Response {
    let mut response = (status, message).into_response();
    if let Some(upstream) = upstream {
        if let Some(value) = &upstream.retry_after {
            response.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                value.parse().expect("validated Retry-After header"),
            );
        }
        if let Some(value) = &upstream.should_retry {
            response.headers_mut().insert(
                axum::http::HeaderName::from_static("x-should-retry"),
                value.parse().expect("validated x-should-retry header"),
            );
        }
    }
    response
}

#[cfg(test)]
mod upstream_hint_response_tests {
    use super::{response_with_upstream_hints, router::UpstreamErrorMetadata};
    use axum::body::to_bytes;
    use axum::http::StatusCode;

    #[tokio::test]
    async fn preserves_text_response_semantics_for_local_and_upstream_errors() {
        let local = response_with_upstream_hints(
            StatusCode::INTERNAL_SERVER_ERROR,
            "local failure".to_string(),
            None,
        );
        assert_eq!(local.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            local.headers().get("content-type").unwrap(),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            to_bytes(local.into_body(), 1024).await.unwrap().as_ref(),
            b"local failure"
        );

        let upstream = UpstreamErrorMetadata {
            status: StatusCode::SERVICE_UNAVAILABLE,
            retry_after: Some("Tue, 01 Jan 2030 00:00:00 GMT".to_string()),
            should_retry: Some("false".to_string()),
        };
        let hinted = response_with_upstream_hints(
            StatusCode::SERVICE_UNAVAILABLE,
            "upstream failure".to_string(),
            Some(&upstream),
        );
        assert_eq!(hinted.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            hinted.headers().get("content-type").unwrap(),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            hinted.headers().get("retry-after").unwrap(),
            "Tue, 01 Jan 2030 00:00:00 GMT"
        );
        assert_eq!(hinted.headers().get("x-should-retry").unwrap(), "false");
        assert_eq!(
            to_bytes(hinted.into_body(), 1024).await.unwrap().as_ref(),
            b"upstream failure"
        );
    }
}

fn response_with_cache_marker(mut response_json: Value, marker: &str) -> Response {
    if let Some(obj) = response_json.as_object_mut() {
        obj.insert("stoke_cache".into(), json!(marker));
    }
    Json(response_json).into_response()
}
#[cfg(test)]
mod hold_sizing_tests {
    use super::hold_amount;
    use crate::cost::{ModelPricing, Pricer, Unpriced};
    use std::collections::HashMap;

    /// cheap: $1/1M in, $1/1M out.  dear: $10/1M in, $10/1M out.  "router": unpriced.
    fn pricer() -> Pricer {
        let mut m = HashMap::new();
        m.insert(
            "cheap".to_string(),
            ModelPricing {
                input_per_1m: 1.0,
                output_per_1m: 1.0,
            },
        );
        m.insert(
            "dear".to_string(),
            ModelPricing {
                input_per_1m: 10.0,
                output_per_1m: 10.0,
            },
        );
        Pricer::new(m, Unpriced::Refuse)
    }

    // 1M prompt tokens + 1M output tokens, so a $1/1M model costs exactly $2.
    const P: u64 = 1_000_000;
    const O: u64 = 1_000_000;

    fn hold(routing: &str, model: &str, votes: &[&str], n: usize) -> f64 {
        let v: Vec<String> = votes.iter().map(|s| s.to_string()).collect();
        hold_amount(&pricer(), routing, model, &v, n, P, O)
    }

    #[test]
    fn a_single_call_holds_for_that_model() {
        assert!((hold("single", "cheap", &[], 1) - 2.0).abs() < 1e-9);
        assert!((hold("auto", "dear", &[], 1) - 20.0).abs() < 1e-9);
    }

    #[test]
    fn self_consistency_holds_for_every_sample() {
        assert!((hold("self_consistency", "cheap", &[], 5) - 10.0).abs() < 1e-9);
    }

    #[test]
    fn a_vote_pattern_holds_for_each_leg_at_that_legs_own_price() {
        // Scaling the base model's price by the leg count would hold $4; the legs
        // actually bill $2 + $20.
        assert!((hold("parallel_vote", "cheap", &["cheap", "dear"], 1) - 22.0).abs() < 1e-9);
    }

    #[test]
    fn an_unpriced_base_model_still_holds_for_its_priced_legs() {
        // Regression: the base model often exists only to pick a provider. Pricing
        // the hold against it yielded $0 — no hold at all — while the legs spent.
        assert!((hold("parallel_vote", "router", &["dear", "dear"], 1) - 40.0).abs() < 1e-9);
        assert_eq!(
            hold("single", "router", &[], 1),
            0.0,
            "an unpriced single call is refused at dispatch, not held"
        );
    }

    #[test]
    fn a_race_holds_for_the_dearest_candidate_since_one_of_them_wins() {
        assert!((hold("stream_race", "cheap", &["cheap", "dear"], 1) - 20.0).abs() < 1e-9);
    }

    #[test]
    fn an_empty_vote_list_falls_back_to_the_requested_model() {
        assert!((hold("test_vote", "dear", &[], 1) - 20.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn cache_fill_between_initial_miss_and_claim_returns_coalesced_without_dispatch() {
        use crate::cache::ResponseCache;
        use crate::coalescing::{Claim, Coalescer};
        use std::time::Duration;

        let cache = ResponseCache::new(60, 0.92, false);
        let coalescer = Coalescer::new(8, Duration::from_secs(1));
        let key = "cache-fill-race";
        let ttl = Duration::from_secs(60);
        assert!(super::exact_cache_hit(&cache, key, ttl).is_none());

        let cached = serde_json::json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"already filled"}}]});
        cache.put_exact(key, "test-scope", cached.clone());

        let (response, dispatches) =
            match super::claim_exact_or_cached(&coalescer, &cache, key, ttl) {
                Err(response) => (super::response_with_cache_marker(response, "coalesced"), 0),
                Ok(_) => panic!("a cache-filled race must not reach dispatch"),
            };
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], "already filled");
        assert_eq!(body["stoke_cache"], "coalesced");
        assert_eq!(dispatches, 0);
        assert!(matches!(coalescer.claim(key), Claim::Leader(_)));
    }

    #[test]
    fn response_cache_headers_bypass_all_duplicate_case_insensitive_directives() {
        let mut headers = axum::http::HeaderMap::new();
        headers.append("cache-control", "max-age=0".parse().unwrap());
        headers.append("cache-control", "No-Store".parse().unwrap());
        assert!(super::cache_control_bypasses_response_cache(&headers));
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("cache-control", "public, NO-CACHE".parse().unwrap());
        assert!(super::cache_control_bypasses_response_cache(&headers));
    }

    #[test]
    fn exact_policy_only_stores_complete_text_completions() {
        let complete = serde_json::json!({"choices": [{"finish_reason":"stop", "message":{"role":"assistant", "content":"ok"}}]});
        let truncated = serde_json::json!({"choices": [{"finish_reason":"length", "message":{"content":"partial"}}]});
        let tool_call = serde_json::json!({"choices": [{"finish_reason":"stop", "message":{"role":"assistant", "content":null,"tool_calls":[]}}]});
        assert!(super::response_is_cacheable_text_completion(&complete));
        assert!(!super::response_is_cacheable_text_completion(&truncated));
        assert!(!super::response_is_cacheable_text_completion(&tool_call));
    }

    #[test]
    fn exact_policy_rejects_missing_role() {
        let response = serde_json::json!({"choices": [{"finish_reason":"stop", "message":{"content":"ok"}}]});
        assert!(!super::response_is_cacheable_text_completion(&response));
    }

    #[test]
    fn exact_policy_rejects_non_assistant_role() {
        let response = serde_json::json!({"choices": [{"finish_reason":"stop", "message":{"role":"user", "content":"ok"}}]});
        assert!(!super::response_is_cacheable_text_completion(&response));
    }

    #[test]
    fn exact_policy_rejects_legacy_function_call() {
        let response = serde_json::json!({"choices": [{"finish_reason":"stop", "message":{"role":"assistant", "content":"ok", "function_call":{"name":"lookup","arguments":"{}"}}}]});
        assert!(!super::response_is_cacheable_text_completion(&response));
    }
}
