//! `/mcp`: Model Context Protocol management endpoint (Streamable HTTP).
//!
//! Dual-era server on one endpoint:
//! - **2026-07-28** (modern, stateless): every request carries
//!   `_meta["io.modelcontextprotocol/protocolVersion"]`, mirrored in the
//!   `MCP-Protocol-Version`, `Mcp-Method` and (for `tools/call`) `Mcp-Name`
//!   headers; `server/discover` is implemented; results carry `resultType`.
//! - **2025-03-26 … 2025-11-25** (legacy): `initialize` handshake, then
//!   `tools/*` and `ping`. No session ids are minted; every POST is served on
//!   its own, so the same process can serve both eras concurrently.
//!
//! Only tools are offered. Every call requires an admin credential
//! (`STOKE_ADMIN_KEY`, `STOKE_ADMIN_READ_KEY` or `[admin] keys`); ordinary app
//! keys are refused with 403 before any JSON-RPC is parsed (see `authorize`).

use axum::{
    body::Bytes,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Extension,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::time::Instant;

use crate::config::{Config, ADMIN_SCOPE_WRITE, KNOWN_SCOPES};
use crate::managed::{self, ManagedKey};
use crate::AppState;

pub const PATH: &str = "/mcp";
pub const MODERN_VERSION: &str = "2026-07-28";
pub const LEGACY_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const HEADER_MISMATCH: i64 = -32020;
const UNSUPPORTED_VERSION: i64 = -32022;

const INSTRUCTIONS: &str = "Manage this Stoke gateway. Read tools: status, list_models, \
list_routes, budget, usage, list_apps_and_keys. Write tools: create_key (returns the secret \
once), revoke_key, set_app_models. Keys defined in stoke.toml or STOKE_API_KEYS are listed but \
read-only here. Usage and listings never contain secrets or request content.";

// ─── Admin credentials ───────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct AdminCredential {
    label: String,
    digest: [u8; 32],
    write: bool,
}

/// The authenticated management caller, inserted by `authorize`.
#[derive(Debug, Clone)]
pub struct AdminCaller {
    pub label: String,
    pub write: bool,
}

/// Process-wide MCP state: start time and admin credential digests.
#[derive(Debug)]
pub struct McpState {
    started: Instant,
    started_at: i64,
    admins: Vec<AdminCredential>,
}

fn digest(secret: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(secret.as_bytes()).into()
}

impl McpState {
    /// Read `STOKE_ADMIN_KEY` / `STOKE_ADMIN_READ_KEY` once, plus `[admin] keys`.
    pub fn from_env(config: &Config) -> Self {
        Self::new(
            config,
            std::env::var("STOKE_ADMIN_KEY").ok(),
            std::env::var("STOKE_ADMIN_READ_KEY").ok(),
        )
    }

    pub fn new(config: &Config, admin: Option<String>, read_only: Option<String>) -> Self {
        let mut admins = Vec::new();
        if let Some(key) = admin.map(|k| k.trim().to_string()).filter(|k| !k.is_empty()) {
            admins.push(AdminCredential { label: "env:STOKE_ADMIN_KEY".into(), digest: digest(&key), write: true });
        }
        if let Some(key) = read_only.map(|k| k.trim().to_string()).filter(|k| !k.is_empty()) {
            admins.push(AdminCredential { label: "env:STOKE_ADMIN_READ_KEY".into(), digest: digest(&key), write: false });
        }
        for key in &config.admin.keys {
            let Ok(bytes) = hex::decode(&key.sha256) else { continue };
            let Ok(digest) = <[u8; 32]>::try_from(bytes.as_slice()) else { continue };
            admins.push(AdminCredential {
                label: format!("toml:{}", key.name),
                digest,
                write: key.scopes.iter().any(|s| s == ADMIN_SCOPE_WRITE),
            });
        }
        Self { started: Instant::now(), started_at: chrono::Utc::now().timestamp(), admins }
    }

    pub fn configured(&self) -> bool {
        !self.admins.is_empty()
    }

    fn match_admin(&self, token: &str) -> Option<AdminCaller> {
        let d = digest(token.trim());
        self.admins
            .iter()
            .find(|a| managed::ct_eq(&a.digest, &d))
            .map(|a| AdminCaller { label: a.label.clone(), write: a.write })
    }
}

/// `/mcp` is served only on loopback binds unless `[mcp] allow_non_loopback`.
pub fn should_serve(config: &Config) -> bool {
    if !config.mcp.enabled {
        return false;
    }
    let host = config.server.host.trim_start_matches('[').trim_end_matches(']');
    let loopback = host == "localhost"
        || host.parse::<std::net::IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false);
    loopback || config.mcp.allow_non_loopback
}

fn admin_token(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("x-stoke-admin-key") {
        return v.to_str().ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    }
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// DNS-rebinding guard: a browser Origin must be a loopback origin.
fn origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get("origin") else { return true };
    let Ok(origin) = origin.to_str() else { return false };
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .unwrap_or("");
    let host = if let Some(v6) = rest.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        rest.split(':').next().unwrap_or("")
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

fn plain_error(status: StatusCode, message: &str) -> Response {
    let mut response = (status, axum::Json(json!({ "error": message }))).into_response();
    if status == StatusCode::UNAUTHORIZED {
        response
            .headers_mut()
            .insert("www-authenticate", HeaderValue::from_static("Bearer realm=\"stoke-mcp\""));
    }
    response
}

/// Auth gate for `/mcp`: origin check, then app keys → 403, then admin
/// credential → allowed, anything else → 401. Never consults dev mode.
pub async fn authorize(state: &AppState, mut req: Request, next: Next) -> Response {
    if !origin_allowed(req.headers()) {
        return plain_error(StatusCode::FORBIDDEN, "Origin not allowed");
    }
    let Some(token) = admin_token(req.headers()) else {
        return plain_error(StatusCode::UNAUTHORIZED, "Stoke admin key required");
    };
    if state.auth.is_inference_key(&token) {
        return plain_error(
            StatusCode::FORBIDDEN,
            "App keys cannot manage the gateway; use the admin key (STOKE_ADMIN_KEY)",
        );
    }
    match state.mcp.match_admin(&token) {
        Some(caller) => {
            req.extensions_mut().insert(caller);
            next.run(req).await
        }
        None if !state.mcp.configured() => plain_error(
            StatusCode::UNAUTHORIZED,
            "MCP management is disabled until STOKE_ADMIN_KEY (or [admin] keys) is configured",
        ),
        None => plain_error(StatusCode::UNAUTHORIZED, "Invalid admin key"),
    }
}

/// Apply a managed key's budget and rate limit to the in-process guard on
/// first use after start (only its digest is persisted, so the guard can't
/// be seeded at boot). Cheap and idempotent.
pub fn ensure_managed_limits(state: &AppState, key: &str) {
    if !key.starts_with(managed::MANAGED_KEY_PREFIX) {
        return;
    }
    if let Some(policy) = state.config.managed.policy_for_secret(key) {
        if policy.budget_usd > 0.0 {
            state.budget.set_budget(key, policy.budget_usd);
        }
        if policy.rate_limit_rpm > 0 {
            state.budget.set_rate_limit(key, policy.rate_limit_rpm);
        }
    }
}

// ─── JSON-RPC transport ──────────────────────────────────────────────────

fn rpc_error(id: Value, code: i64, message: impl Into<String>, data: Option<Value>) -> Value {
    let mut error = json!({ "code": code, "message": message.into() });
    if let Some(data) = data {
        error["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": error })
}

fn reply(status: StatusCode, body: Value) -> Response {
    let mut response = (status, axum::Json(body)).into_response();
    response.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    response
}

fn header(headers: &HeaderMap, name: &str) -> Result<Option<String>, ()> {
    match headers.get(name) {
        None => Ok(None),
        Some(v) => v.to_str().map(|s| Some(s.to_string())).map_err(|_| ()),
    }
}

/// Decode the `=?base64?…?=` sentinel used for non-ASCII header values.
fn decode_header_value(raw: &str) -> Option<String> {
    use base64::Engine;
    match raw.strip_prefix("=?base64?").and_then(|r| r.strip_suffix("?=")) {
        Some(b64) => base64::engine::general_purpose::STANDARD
            .decode(b64)
            .ok()
            .and_then(|b| String::from_utf8(b).ok()),
        None => Some(raw.to_string()),
    }
}

fn server_info() -> Value {
    json!({ "name": "stoke", "title": "Stoke gateway management", "version": env!("CARGO_PKG_VERSION") })
}

fn supported_versions() -> Vec<&'static str> {
    let mut v = vec![MODERN_VERSION];
    v.extend_from_slice(LEGACY_VERSIONS);
    v
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Era {
    Modern,
    Legacy,
}

/// The `/mcp` handler. Auth already ran (`authorize`).
pub async fn endpoint(
    State(state): State<AppState>,
    Extension(caller): Extension<AdminCaller>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        // No standalone SSE stream (modern revision: removed; legacy: optional).
        let mut response = StatusCode::METHOD_NOT_ALLOWED.into_response();
        response.headers_mut().insert("allow", HeaderValue::from_static("POST"));
        return response;
    }
    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return reply(StatusCode::BAD_REQUEST, rpc_error(Value::Null, PARSE_ERROR, "Parse error", None)),
    };
    let Some(obj) = msg.as_object() else {
        return reply(
            StatusCode::BAD_REQUEST,
            rpc_error(Value::Null, INVALID_REQUEST, "Expected a single JSON-RPC message (batches are not supported)", None),
        );
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return reply(StatusCode::BAD_REQUEST, rpc_error(Value::Null, INVALID_REQUEST, "jsonrpc must be \"2.0\"", None));
    }
    let Some(rpc_method) = obj.get("method").and_then(Value::as_str) else {
        return reply(
            StatusCode::BAD_REQUEST,
            rpc_error(obj.get("id").cloned().unwrap_or(Value::Null), INVALID_REQUEST, "Clients must not send responses", None),
        );
    };
    let Some(id) = obj.get("id").cloned() else {
        // Notifications (initialized, cancelled): accepted, nothing to do.
        return StatusCode::ACCEPTED.into_response();
    };
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return reply(StatusCode::BAD_REQUEST, rpc_error(Value::Null, INVALID_REQUEST, "id must be a string or integer", None));
    }
    let params = match obj.get("params") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return reply(StatusCode::OK, rpc_error(id, INVALID_PARAMS, "params must be an object", None)),
    };
    let meta = params.get("_meta").and_then(Value::as_object);
    let meta_version = meta.and_then(|m| m.get(META_VERSION)).and_then(Value::as_str).map(str::to_string);
    let Ok(header_version) = header(&headers, "mcp-protocol-version") else {
        return reply(StatusCode::BAD_REQUEST, rpc_error(id, HEADER_MISMATCH, "MCP-Protocol-Version header is malformed", None));
    };

    let era = if rpc_method == "initialize" {
        Era::Legacy
    } else if meta_version.is_some() {
        Era::Modern
    } else if header_version.as_deref().is_some_and(|v| !LEGACY_VERSIONS.contains(&v)) {
        // A modern-looking header without the body field it must mirror.
        return reply(
            StatusCode::BAD_REQUEST,
            rpc_error(id, HEADER_MISMATCH, format!("Header mismatch: request _meta is missing {META_VERSION}"), None),
        );
    } else {
        Era::Legacy
    };

    let client = meta
        .and_then(|m| m.get(META_CLIENT_INFO))
        .or_else(|| params.get("clientInfo"))
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(64)
        .collect::<String>();
    let ctx = CallCtx { caller, client };

    if era == Era::Modern {
        let requested = meta_version.unwrap_or_default();
        match header_version.as_deref() {
            None => {
                return reply(StatusCode::BAD_REQUEST, rpc_error(id, HEADER_MISMATCH, "Missing MCP-Protocol-Version header", None))
            }
            Some(h) if h != requested => {
                return reply(
                    StatusCode::BAD_REQUEST,
                    rpc_error(id, HEADER_MISMATCH, format!("Header mismatch: MCP-Protocol-Version '{h}' does not match body '{requested}'"), None),
                )
            }
            _ => {}
        }
        if requested != MODERN_VERSION {
            return reply(
                StatusCode::BAD_REQUEST,
                rpc_error(id, UNSUPPORTED_VERSION, "Unsupported protocol version",
                    Some(json!({ "supported": supported_versions(), "requested": requested }))),
            );
        }
        match header(&headers, "mcp-method") {
            Ok(Some(m)) if m == rpc_method => {}
            Ok(Some(m)) => {
                return reply(
                    StatusCode::BAD_REQUEST,
                    rpc_error(id, HEADER_MISMATCH, format!("Header mismatch: Mcp-Method '{m}' does not match body '{rpc_method}'"), None),
                )
            }
            _ => return reply(StatusCode::BAD_REQUEST, rpc_error(id, HEADER_MISMATCH, "Missing or malformed Mcp-Method header", None)),
        }
        if matches!(rpc_method, "tools/call" | "resources/read" | "prompts/get") {
            let body_name = params
                .get(if rpc_method == "resources/read" { "uri" } else { "name" })
                .and_then(Value::as_str)
                .unwrap_or("");
            match header(&headers, "mcp-name").map(|h| h.and_then(|v| decode_header_value(&v))) {
                Ok(Some(name)) if name == body_name => {}
                Ok(Some(name)) => {
                    return reply(
                        StatusCode::BAD_REQUEST,
                        rpc_error(id, HEADER_MISMATCH, format!("Header mismatch: Mcp-Name '{name}' does not match body '{body_name}'"), None),
                    )
                }
                _ => return reply(StatusCode::BAD_REQUEST, rpc_error(id, HEADER_MISMATCH, "Missing or malformed Mcp-Name header", None)),
            }
        }
        let result = match rpc_method {
            "server/discover" => Ok(json!({
                "supportedVersions": supported_versions(),
                "capabilities": { "tools": {} },
                "instructions": INSTRUCTIONS,
                "ttlMs": 60_000,
                "cacheScope": "private",
            })),
            "tools/list" => Ok(json!({ "tools": tool_definitions(), "ttlMs": 60_000, "cacheScope": "private" })),
            "tools/call" => call_tool(&state, &ctx, &params).await,
            _ => {
                return reply(StatusCode::NOT_FOUND, rpc_error(id, METHOD_NOT_FOUND, format!("Method not found: {rpc_method}"), None));
            }
        };
        return match result {
            Ok(mut result) => {
                result["resultType"] = json!("complete");
                result["_meta"] = json!({ META_SERVER_INFO: server_info() });
                reply(StatusCode::OK, json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
            Err((code, message)) => reply(StatusCode::OK, rpc_error(id, code, message, None)),
        };
    }

    // Legacy (initialize-based) era: every request is still served on its own.
    let result = match rpc_method {
        "initialize" => {
            let requested = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let negotiated = if LEGACY_VERSIONS.contains(&requested) { requested } else { LEGACY_VERSIONS[0] };
            Ok(json!({
                "protocolVersion": negotiated,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": server_info(),
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => call_tool(&state, &ctx, &params).await,
        _ => Err((METHOD_NOT_FOUND, format!("Method not found: {rpc_method}"))),
    };
    match result {
        Ok(result) => reply(StatusCode::OK, json!({ "jsonrpc": "2.0", "id": id, "result": result })),
        Err((code, message)) => reply(StatusCode::OK, rpc_error(id, code, message, None)),
    }
}

// ─── Tools ───────────────────────────────────────────────────────────────

struct CallCtx {
    caller: AdminCaller,
    client: String,
}

fn annotations(read_only: bool, destructive: bool, idempotent: bool) -> Value {
    json!({
        "readOnlyHint": read_only,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        "openWorldHint": false,
    })
}

fn empty_schema() -> Value {
    json!({ "type": "object", "properties": {}, "additionalProperties": false })
}

fn scope_schema() -> Value {
    json!({ "type": "array", "items": { "type": "string", "enum": KNOWN_SCOPES }, "uniqueItems": true, "maxItems": 4 })
}

fn name_schema(description: &str) -> Value {
    json!({ "type": "string", "minLength": 1, "maxLength": 64, "pattern": "^[A-Za-z0-9][A-Za-z0-9._-]*$", "description": description })
}

fn model_list_schema(description: &str) -> Value {
    json!({ "type": "array", "items": { "type": "string", "minLength": 1, "maxLength": 200 }, "maxItems": 64, "uniqueItems": true, "description": description })
}

fn alias_map_schema(description: &str) -> Value {
    json!({ "type": "object", "additionalProperties": { "type": "string", "minLength": 1, "maxLength": 200 }, "maxProperties": 64, "description": description })
}

/// Tool definitions, in a fixed order (cache-friendly per the spec).
pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "status",
            "title": "Gateway status",
            "description": "Version, uptime, listen address, provider and node health, key/app counts and where managed state is stored.",
            "inputSchema": empty_schema(),
            "annotations": annotations(true, false, true),
        }),
        json!({
            "name": "list_models",
            "title": "List models",
            "description": "Configured providers with their models, the default model, routing mode, priced text and audio models. Static configuration; no upstream calls.",
            "inputSchema": empty_schema(),
            "annotations": annotations(true, false, true),
        }),
        json!({
            "name": "list_routes",
            "title": "List routes",
            "description": "Built-in API endpoints and configured route profiles ([[routes]]).",
            "inputSchema": empty_schema(),
            "annotations": annotations(true, false, true),
        }),
        json!({
            "name": "budget",
            "title": "Budget caps and spend",
            "description": "Per key: USD cap (null = unlimited), durable spend, open holds and remaining budget; plus totals. Keys are shown by id only.",
            "inputSchema": empty_schema(),
            "annotations": annotations(true, false, true),
        }),
        json!({
            "name": "usage",
            "title": "Usage aggregates",
            "description": "Ledger aggregates over a time window: audio requests grouped by key/app/model/endpoint, and cumulative durable spend per key. No prompts, audio or transcripts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "since_hours": { "type": "integer", "minimum": 1, "maximum": 8760, "default": 24, "description": "Window length in hours (default 24)." },
                    "group_by": {
                        "type": "array",
                        "items": { "type": "string", "enum": ["key", "app", "model", "endpoint"] },
                        "uniqueItems": true,
                        "description": "Dimensions for the audio breakdown (default: all four)."
                    }
                },
                "additionalProperties": false
            },
            "annotations": annotations(true, false, true),
        }),
        json!({
            "name": "list_apps_and_keys",
            "title": "List apps and keys",
            "description": "Apps (model allowlists, aliases, source) and keys (id, name, app, scopes, caps, expiry, source, status). Secrets are never returned.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_revoked": { "type": "boolean", "default": false, "description": "Also list revoked managed keys." }
                },
                "additionalProperties": false
            },
            "annotations": annotations(true, false, true),
        }),
        json!({
            "name": "create_key",
            "title": "Create an app key",
            "description": "Create a runtime-managed gateway key for an existing app. Takes effect immediately, persists across restarts. The secret is returned exactly once; only its SHA-256 is stored. Requires an admin key with write scope.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app": name_schema("Existing app (see list_apps_and_keys)."),
                    "name": { "type": "string", "minLength": 1, "maxLength": 64, "description": "Human label, e.g. the client using the key." },
                    "budget_usd": { "type": "number", "minimum": 0, "maximum": 1000000, "description": "Hard spend cap in USD; 0 = unlimited." },
                    "rate_limit_rpm": { "type": "integer", "minimum": 0, "maximum": 100000, "default": 0, "description": "Requests per minute; 0 = unlimited." },
                    "scopes": scope_schema(),
                    "expires_at": { "type": "string", "format": "date-time", "description": "RFC 3339 expiry (exclusive with expires_in_days)." },
                    "expires_in_days": { "type": "integer", "minimum": 1, "maximum": 3650, "description": "Expiry relative to now (exclusive with expires_at)." }
                },
                "required": ["app", "name", "budget_usd"],
                "additionalProperties": false
            },
            "annotations": annotations(false, false, false),
        }),
        json!({
            "name": "revoke_key",
            "title": "Revoke an app key",
            "description": "Revoke a runtime-managed key by id (mk_…). The next request with it gets 401. Keys from stoke.toml/STOKE_API_KEYS cannot be revoked here. Requires write scope.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "minLength": 3, "maxLength": 64, "description": "Key id from list_apps_and_keys." }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": annotations(false, true, true),
        }),
        json!({
            "name": "set_app_models",
            "title": "Set app models",
            "description": "Replace an app's audio model allowlists and/or aliases (only the fields given). Creates a managed app if it does not exist. Models must be listed by a configured provider. Persists across restarts; stoke.toml is not modified. Requires write scope.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app": name_schema("App name."),
                    "transcriptions": model_list_schema("Models allowed on /v1/audio/transcriptions."),
                    "speech": model_list_schema("Models allowed on /v1/audio/speech."),
                    "transcription_aliases": alias_map_schema("alias → model for transcriptions; targets must be allowed."),
                    "speech_aliases": alias_map_schema("alias → model for speech; targets must be allowed.")
                },
                "required": ["app"],
                "additionalProperties": false,
                "minProperties": 2
            },
            "annotations": annotations(false, true, true),
        }),
    ]
}

type RpcResult = Result<Value, (i64, String)>;

fn tool_result(value: Value) -> Value {
    let text = serde_json::to_string_pretty(&value).unwrap_or_default();
    json!({ "content": [{ "type": "text", "text": text }], "structuredContent": value, "isError": false })
}

fn tool_error(message: impl Into<String>) -> Value {
    json!({ "content": [{ "type": "text", "text": message.into() }], "isError": true })
}

async fn call_tool(state: &AppState, ctx: &CallCtx, params: &Map<String, Value>) -> RpcResult {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or((INVALID_PARAMS, "tools/call requires a string name".to_string()))?;
    let args = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Ok(tool_error("arguments must be an object")),
    };
    let write = matches!(name, "create_key" | "revoke_key" | "set_app_models");
    if !tool_definitions().iter().any(|t| t["name"] == name) {
        return Err((INVALID_PARAMS, format!("Unknown tool: {name}")));
    }
    if write && !ctx.caller.write {
        return Ok(tool_error("This admin key is read-only; write tools need an admin key with the write scope"));
    }
    let outcome = match name {
        "status" => no_args(&args).map(|_| status(state)),
        "list_models" => no_args(&args).map(|_| list_models(state)),
        "list_routes" => no_args(&args).map(|_| list_routes(state)),
        "budget" => no_args(&args).map(|_| budget(state)),
        "usage" => usage(state, &args),
        "list_apps_and_keys" => list_apps_and_keys(state, &args),
        "create_key" => create_key(state, ctx, &args),
        "revoke_key" => revoke_key(state, ctx, &args),
        "set_app_models" => set_app_models(state, ctx, &args),
        _ => unreachable!("checked above"),
    };
    Ok(match outcome {
        Ok(value) => tool_result(value),
        Err(message) => {
            if write {
                audit(state, ctx, name, "refused", json!({ "reason": message }));
            }
            tool_error(message)
        }
    })
}

// ─── Argument validation ─────────────────────────────────────────────────

fn only(args: &Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    match args.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => Err(format!("unknown argument '{k}'")),
        None => Ok(()),
    }
}

fn no_args(args: &Map<String, Value>) -> Result<(), String> {
    only(args, &[])
}

fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| format!("'{key}' must be a string"))
}

fn opt_int(args: &Map<String, Value>, key: &str, min: u64, max: u64) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_u64() {
            Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
            _ => Err(format!("'{key}' must be an integer between {min} and {max}")),
        },
    }
}

fn opt_str_list(args: &Map<String, Value>, key: &str, max_items: usize) -> Result<Option<Vec<String>>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) if items.len() <= max_items => {
            let mut out: Vec<String> = Vec::new();
            for item in items {
                let s = item.as_str().ok_or_else(|| format!("'{key}' must contain strings"))?;
                if s.is_empty() || s.len() > 200 || s.chars().any(char::is_control) {
                    return Err(format!("'{key}' contains an invalid entry"));
                }
                if !out.iter().any(|o| o == s) {
                    out.push(s.to_string());
                }
            }
            Ok(Some(out))
        }
        _ => Err(format!("'{key}' must be an array of at most {max_items} strings")),
    }
}

fn opt_str_map(args: &Map<String, Value>, key: &str) -> Result<Option<BTreeMap<String, String>>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(m)) if m.len() <= 64 => {
            let mut out = BTreeMap::new();
            for (alias, target) in m {
                let target = target.as_str().ok_or_else(|| format!("'{key}' values must be strings"))?;
                for s in [alias.as_str(), target] {
                    if s.is_empty() || s.len() > 200 || s.chars().any(char::is_control) {
                        return Err(format!("'{key}' contains an invalid entry"));
                    }
                }
                out.insert(alias.clone(), target.to_string());
            }
            Ok(Some(out))
        }
        _ => Err(format!("'{key}' must be an object of at most 64 alias → model entries")),
    }
}

// ─── Key inventory (shared by listings, budget, usage) ───────────────────

/// One key as the management surface sees it — never the secret.
struct KeyView {
    id: String,
    source: &'static str,
    name: Option<String>,
    app: Option<String>,
    scopes: Option<Vec<String>>,
    budget_usd: f64,
    rate_limit_rpm: u32,
    expires_at: Option<i64>,
    status: &'static str,
    prefix: Option<String>,
    created_at: Option<i64>,
    revoked_at: Option<i64>,
    ledger_key_id: Option<String>,
    /// Plaintext only for static keys, kept in memory for spend lookups.
    secret: Option<String>,
}

fn key_inventory(state: &AppState, include_revoked: bool) -> Vec<KeyView> {
    let now = chrono::Utc::now().timestamp();
    let env_keys = state.auth.static_keys();
    let mut secrets: Vec<String> = state.config.keys.iter().map(|k| k.key.clone()).collect();
    for k in &env_keys {
        if !secrets.contains(k) {
            secrets.push(k.clone());
        }
    }
    let mut out = Vec::new();
    for secret in secrets {
        let policy = state.config.keys.iter().find(|p| p.key == secret);
        let expires_at = policy.and_then(|p| p.expires_at.as_ref()).and_then(|e| e.epoch_secs().ok());
        let status = if !env_keys.contains(&secret) {
            "not_in_STOKE_API_KEYS"
        } else if expires_at.is_some_and(|t| now >= t) {
            "expired"
        } else {
            "active"
        };
        out.push(KeyView {
            id: managed::static_key_id(&secret),
            source: if policy.is_some() { "toml" } else { "env" },
            name: None,
            app: policy.and_then(|p| p.app.clone()),
            scopes: policy.and_then(|p| p.scopes.clone()),
            budget_usd: policy.map_or(0.0, |p| p.budget_usd),
            rate_limit_rpm: policy.map_or(0, |p| p.rate_limit_rpm),
            expires_at,
            status,
            prefix: None,
            created_at: None,
            revoked_at: None,
            ledger_key_id: state.budget.durable_key_id_for(&secret),
            secret: Some(secret),
        });
    }
    for k in state.config.managed.snapshot().keys {
        if k.revoked_at.is_some() && !include_revoked {
            continue;
        }
        out.push(managed_view(&k, now));
    }
    out
}

fn managed_view(k: &ManagedKey, now: i64) -> KeyView {
    KeyView {
        id: k.id.clone(),
        source: "managed",
        name: Some(k.name.clone()),
        app: Some(k.app.clone()),
        scopes: k.scopes.clone(),
        budget_usd: k.budget_usd,
        rate_limit_rpm: k.rate_limit_rpm,
        expires_at: k.expires_at,
        status: if k.revoked_at.is_some() {
            "revoked"
        } else if k.expires_at.is_some_and(|t| now >= t) {
            "expired"
        } else {
            "active"
        },
        prefix: Some(k.prefix.clone()),
        created_at: Some(k.created_at),
        revoked_at: k.revoked_at,
        ledger_key_id: k.ledger_key_id.clone(),
        secret: None,
    }
}

fn rfc3339(epoch: Option<i64>) -> Value {
    epoch
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map(|t| json!(t.to_rfc3339()))
        .unwrap_or(Value::Null)
}

fn key_json(k: &KeyView) -> Value {
    json!({
        "id": k.id,
        "source": k.source,
        "name": k.name,
        "app": k.app,
        "scopes": k.scopes,
        "budget_usd": if k.budget_usd > 0.0 { json!(k.budget_usd) } else { Value::Null },
        "rate_limit_rpm": if k.rate_limit_rpm > 0 { json!(k.rate_limit_rpm) } else { Value::Null },
        "expires_at": rfc3339(k.expires_at),
        "status": k.status,
        "prefix": k.prefix,
        "created_at": rfc3339(k.created_at),
        "revoked_at": rfc3339(k.revoked_at),
    })
}

/// (spend, held) for a key: durable ledger figures when attached, else the
/// in-process guard (static keys only).
fn spend_held(state: &AppState, k: &KeyView) -> (f64, f64) {
    if let (Some(ledger), Some(id)) = (state.budget.ledger(), k.ledger_key_id.as_deref()) {
        return (ledger.spend(id).unwrap_or(0.0), ledger.held(id).unwrap_or(0.0));
    }
    match &k.secret {
        Some(secret) => (state.budget.get_spend(secret), state.budget.reserved_spend(secret)),
        None => (0.0, 0.0),
    }
}

fn round6(v: f64) -> f64 {
    (v * 1e6).round() / 1e6
}

// ─── Read tools ──────────────────────────────────────────────────────────

fn status(state: &AppState) -> Value {
    let keys = key_inventory(state, true);
    let count = |source: &str, status: &str| {
        keys.iter().filter(|k| (source.is_empty() || k.source == source) && k.status == status).count()
    };
    let providers: Vec<Value> = state
        .config
        .providers
        .iter()
        .map(|p| json!({ "name": p.name, "type": p.r#type, "tier": p.tier, "models": p.models.len() }))
        .collect();
    let nodes = state.nodes.snapshot();
    let healthy = nodes["nodes"].as_array().map_or(0, |n| n.iter().filter(|x| x["healthy"] == true).count());
    let total = nodes["nodes"].as_array().map_or(0, Vec::len);
    json!({
        "service": "stoke",
        "version": env!("CARGO_PKG_VERSION"),
        "started_at": rfc3339(Some(state.mcp.started_at)),
        "uptime_secs": state.mcp.started.elapsed().as_secs(),
        "listen": format!("{}:{}", state.config.server.host, state.config.server.port),
        "auth_enabled": state.auth.is_auth_enabled(),
        "ledger": { "durable": state.budget.ledger().is_some() },
        "providers": providers,
        "nodes": { "healthy": healthy, "total": total, "detail": nodes["nodes"] },
        "keys": {
            "active": count("", "active"),
            "toml_or_env": keys.iter().filter(|k| k.source != "managed").count(),
            "managed_active": count("managed", "active"),
            "managed_revoked": count("managed", "revoked"),
            "expired": count("", "expired"),
        },
        "apps": state.config.app_names().len(),
        "managed_state_path": state.config.managed.path().map(|p| p.display().to_string()),
        "mcp": { "endpoint": PATH, "protocol_versions": supported_versions() },
    })
}

fn list_models(state: &AppState) -> Value {
    let c = &state.config;
    let providers: Vec<Value> = c
        .providers
        .iter()
        .map(|p| json!({ "name": p.name, "type": p.r#type, "tier": p.tier, "models": p.models }))
        .collect();
    let mut text: Vec<Value> = c
        .pricing
        .models
        .iter()
        .map(|(m, p)| json!({ "model": m, "input_per_1m": p.input_per_1m, "output_per_1m": p.output_per_1m }))
        .collect();
    text.sort_by(|a, b| a["model"].as_str().cmp(&b["model"].as_str()));
    let mut audio: Vec<&String> = c.pricing.audio.keys().collect();
    audio.sort();
    json!({
        "default_model": c.default_model,
        "routing": c.routing,
        "providers": providers,
        "priced_text_models": text,
        "priced_audio_models": audio,
        "unpriced_policy": c.pricing.unpriced,
        "auto_route": {
            "fast": c.auto_route.fast_vec(),
            "coder": c.auto_route.coder_vec(),
            "reasoner": c.auto_route.reasoner_vec(),
            "long_context": c.auto_route.long_context_vec(),
            "quality": c.auto_route.quality_vec(),
        },
        "note": "Static configuration. GET /v1/models adds live discovery for local and subscription providers.",
    })
}

fn list_routes(state: &AppState) -> Value {
    let endpoints = [
        ("POST", "/v1/chat/completions"),
        ("POST", "/v1/messages"),
        ("POST", "/v1/responses"),
        ("POST", crate::audio::TRANSCRIPTIONS_PATH),
        ("POST", crate::audio::SPEECH_PATH),
        ("GET", "/v1/models"),
        ("GET", "/v1/pricing"),
        ("GET", "/v1/budget"),
        ("GET", "/v1/nodes"),
        ("GET", "/v1/routes"),
        ("GET", "/v1/cache"),
        ("GET", "/v1/ttft"),
        ("GET", "/health"),
        ("GET", "/ui"),
        ("POST", PATH),
    ];
    let profiles: Vec<Value> = state
        .config
        .routes
        .iter()
        .map(|r| json!({
            "name": r.name, "path": r.path, "routing": r.routing, "model": r.model,
            "vote_models": r.vote_models, "builtins": r.builtins, "allowed_tiers": r.allowed_tiers,
            "stream": r.stream, "coalesce": r.coalesce,
        }))
        .collect();
    json!({
        "endpoints": endpoints.iter().map(|(m, p)| json!({ "method": m, "path": p })).collect::<Vec<_>>(),
        "profiles": profiles,
    })
}

fn budget(state: &AppState) -> Value {
    let keys = key_inventory(state, false);
    let mut total_spend = 0.0;
    let mut total_held = 0.0;
    let mut total_cap = 0.0;
    let mut uncapped = 0;
    let rows: Vec<Value> = keys
        .iter()
        .map(|k| {
            let (spend, held) = spend_held(state, k);
            total_spend += spend;
            total_held += held;
            let (cap, remaining) = if k.budget_usd > 0.0 {
                total_cap += k.budget_usd;
                (json!(k.budget_usd), json!(round6((k.budget_usd - spend - held).max(0.0))))
            } else {
                uncapped += 1;
                (Value::Null, Value::Null)
            };
            json!({
                "id": k.id, "source": k.source, "name": k.name, "app": k.app, "status": k.status,
                "cap_usd": cap, "spend_usd": round6(spend), "held_usd": round6(held),
                "remaining_usd": remaining, "rate_limit_rpm": if k.rate_limit_rpm > 0 { json!(k.rate_limit_rpm) } else { Value::Null },
            })
        })
        .collect();
    json!({
        "durable": state.budget.ledger().is_some(),
        "keys": rows,
        "totals": {
            "spend_usd": round6(total_spend),
            "held_usd": round6(total_held),
            "capped_total_usd": round6(total_cap),
            "uncapped_keys": uncapped,
        },
    })
}

fn usage(state: &AppState, args: &Map<String, Value>) -> Result<Value, String> {
    only(args, &["since_hours", "group_by"])?;
    let hours = opt_int(args, "since_hours", 1, 8760)?.unwrap_or(24);
    let dims: Vec<String> = match args.get("group_by") {
        None | Some(Value::Null) => vec!["key".into(), "app".into(), "model".into(), "endpoint".into()],
        Some(Value::Array(items)) => {
            let mut out: Vec<String> = Vec::new();
            for i in items {
                match i.as_str() {
                    Some(d @ ("key" | "app" | "model" | "endpoint")) => {
                        if !out.iter().any(|o| o == d) {
                            out.push(d.to_string())
                        }
                    }
                    _ => return Err("'group_by' entries must be key, app, model or endpoint".into()),
                }
            }
            out
        }
        _ => return Err("'group_by' must be an array".into()),
    };
    let since = chrono::Utc::now().timestamp() - (hours as i64) * 3600;
    let keys = key_inventory(state, true);
    let by_ledger: std::collections::HashMap<&str, &KeyView> = keys
        .iter()
        .filter_map(|k| k.ledger_key_id.as_deref().map(|id| (id, k)))
        .collect();
    let display = |ledger_id: &str| -> String {
        match by_ledger.get(ledger_id) {
            Some(k) => k.id.clone(),
            None if ledger_id == "-" => "unauthenticated".into(),
            None => format!("ledger:{}", &ledger_id[..12.min(ledger_id.len())]),
        }
    };
    let Some(ledger) = state.budget.ledger() else {
        return Ok(json!({ "durable": false, "window": { "since": rfc3339(Some(since)), "hours": hours },
            "audio": { "group_by": dims, "rows": [] }, "spend_by_key": [],
            "notes": ["No durable ledger is attached; usage aggregates are unavailable."] }));
    };
    let rows = ledger.audio_usage_since(since)?;
    let mut groups: BTreeMap<Vec<String>, (u64, u64, f64, u64, u64, f64)> = BTreeMap::new();
    for r in rows {
        let key: Vec<String> = dims
            .iter()
            .map(|d| match d.as_str() {
                "key" => display(&r.key_id),
                "app" => r.app.clone().unwrap_or_else(|| "-".into()),
                "model" => r.model.clone().unwrap_or_else(|| "-".into()),
                _ => r.route.clone(),
            })
            .collect();
        let g = groups.entry(key).or_default();
        g.0 += r.requests;
        if r.status == "ok" {
            g.1 += r.requests;
        }
        g.2 += r.cost_usd;
        g.3 += r.input_tokens;
        g.4 += r.output_tokens;
        g.5 += r.audio_seconds;
    }
    let audio_rows: Vec<Value> = groups
        .into_iter()
        .map(|(key, (n, ok, cost, input, output, secs))| {
            let mut row = Map::new();
            for (d, v) in dims.iter().zip(key) {
                row.insert(d.clone(), json!(v));
            }
            row.insert("requests".into(), json!(n));
            row.insert("ok".into(), json!(ok));
            row.insert("cost_usd".into(), json!(round6(cost)));
            row.insert("input_tokens".into(), json!(input));
            row.insert("output_tokens".into(), json!(output));
            row.insert("audio_seconds".into(), json!(round6(secs)));
            Value::Object(row)
        })
        .collect();
    let spend: Vec<Value> = ledger
        .list_spend()?
        .into_iter()
        .map(|s| {
            let view = by_ledger.get(s.key_id.as_str());
            json!({
                "key": display(&s.key_id),
                "app": view.and_then(|k| k.app.clone()),
                "spend_usd": round6(s.spend_usd),
                "estimated_usd": round6(s.estimated_usd),
                "held_usd": round6(s.held_usd),
            })
        })
        .collect();
    Ok(json!({
        "durable": true,
        "window": { "since": rfc3339(Some(since)), "hours": hours },
        "audio": { "group_by": dims, "rows": audio_rows },
        "spend_by_key": spend,
        "notes": [
            "audio rows come from the ledger's per-request audio table (metadata only).",
            "spend_by_key is cumulative durable spend (all endpoints); the ledger keeps no per-request rows for text endpoints, so text usage has no model/endpoint/time breakdown.",
        ],
    }))
}

fn app_json(state: &AppState, name: &str) -> Value {
    let app = state.config.app(name).unwrap_or_default();
    let source = match (state.config.apps.contains_key(name), state.config.managed.app_override(name).is_some()) {
        (true, true) => "toml+managed",
        (true, false) => "toml",
        _ => "managed",
    };
    let sorted = |m: &std::collections::HashMap<String, String>| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect::<BTreeMap<_, _>>();
    json!({
        "name": name,
        "source": source,
        "transcriptions": app.transcriptions,
        "speech": app.speech,
        "transcription_aliases": sorted(&app.transcription_aliases),
        "speech_aliases": sorted(&app.speech_aliases),
        "rate_limit_rpm": app.rate_limit_rpm,
        "max_concurrent": app.max_concurrent,
        "audio_seconds_per_day": app.audio_seconds_per_day,
    })
}

fn list_apps_and_keys(state: &AppState, args: &Map<String, Value>) -> Result<Value, String> {
    only(args, &["include_revoked"])?;
    let include_revoked = match args.get("include_revoked") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("'include_revoked' must be a boolean".into()),
    };
    let apps: Vec<Value> = state.config.app_names().iter().map(|n| app_json(state, n)).collect();
    let keys: Vec<Value> = key_inventory(state, include_revoked).iter().map(key_json).collect();
    Ok(json!({
        "apps": apps,
        "keys": keys,
        "note": "Keys with source toml/env are defined in stoke.toml / STOKE_API_KEYS and are read-only here.",
    }))
}

// ─── Write tools ─────────────────────────────────────────────────────────

fn audit(state: &AppState, ctx: &CallCtx, tool: &str, outcome: &str, detail: Value) {
    state.config.managed.audit(&json!({
        "ts": chrono::Utc::now().to_rfc3339(),
        "event": "mcp.mutation",
        "tool": tool,
        "outcome": outcome,
        "admin": ctx.caller.label,
        "client": ctx.client,
        "detail": detail,
    }));
}

fn create_key(state: &AppState, ctx: &CallCtx, args: &Map<String, Value>) -> Result<Value, String> {
    only(args, &["app", "name", "budget_usd", "rate_limit_rpm", "scopes", "expires_at", "expires_in_days"])?;
    let app = req_str(args, "app")?.to_string();
    if !valid_name(&app) {
        return Err("'app' must be 1-64 characters: letters, digits, '.', '_' or '-'".into());
    }
    if state.config.app(&app).is_none() {
        return Err(format!("app '{app}' does not exist; define [apps.{app}] in stoke.toml or create it with set_app_models"));
    }
    let name = req_str(args, "name")?.trim().to_string();
    if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
        return Err("'name' must be 1-64 printable characters".into());
    }
    let budget_usd = args
        .get("budget_usd")
        .and_then(Value::as_f64)
        .filter(|b| b.is_finite() && *b >= 0.0 && *b <= 1_000_000.0)
        .ok_or("'budget_usd' is required: a number from 0 (unlimited) to 1000000")?;
    let rate_limit_rpm = opt_int(args, "rate_limit_rpm", 0, 100_000)?.unwrap_or(0) as u32;
    let scopes = opt_str_list(args, "scopes", 4)?;
    if let Some(scopes) = &scopes {
        if let Some(bad) = scopes.iter().find(|s| !KNOWN_SCOPES.contains(&s.as_str())) {
            return Err(format!("unknown scope '{bad}'; use {}", KNOWN_SCOPES.join(", ")));
        }
    }
    let now = chrono::Utc::now().timestamp();
    let expires_at = match (args.get("expires_at"), opt_int(args, "expires_in_days", 1, 3650)?) {
        (Some(_), Some(_)) => return Err("give expires_at or expires_in_days, not both".into()),
        (Some(v), None) => {
            let s = v.as_str().ok_or("'expires_at' must be an RFC 3339 string")?;
            let t = chrono::DateTime::parse_from_rfc3339(s.trim())
                .map_err(|_| "'expires_at' must be an RFC 3339 timestamp".to_string())?
                .timestamp();
            if t <= now {
                return Err("'expires_at' must be in the future".into());
            }
            Some(t)
        }
        (None, Some(days)) => Some(now + (days as i64) * 86_400),
        (None, None) => None,
    };
    let (id, secret) = managed::generate_secret()?;
    let key = ManagedKey {
        id: id.clone(),
        name: name.clone(),
        app: app.clone(),
        scopes: scopes.clone(),
        secret_sha256: managed::sha256_hex(&secret),
        prefix: secret[..managed::MANAGED_KEY_PREFIX.len() + 4].to_string(),
        created_at: now,
        expires_at,
        revoked_at: None,
        budget_usd,
        rate_limit_rpm,
        ledger_key_id: state.budget.durable_key_id_for(&secret),
    };
    let view = managed_view(&key, now);
    state.config.managed.mutate(|s| {
        s.keys.push(key);
        Ok(())
    })?;
    ensure_managed_limits(state, &secret);
    audit(state, ctx, "create_key", "ok", json!({
        "id": id, "app": app, "name": name, "budget_usd": budget_usd,
        "rate_limit_rpm": rate_limit_rpm, "scopes": scopes, "expires_at": rfc3339(expires_at),
    }));
    let mut out = key_json(&view);
    out["secret"] = json!(secret);
    out["notice"] = json!("Store this secret now: Stoke keeps only its SHA-256 and cannot show it again. Send it as x-stoke-key (or Authorization: Bearer).");
    Ok(out)
}

fn revoke_key(state: &AppState, ctx: &CallCtx, args: &Map<String, Value>) -> Result<Value, String> {
    only(args, &["id"])?;
    let id = req_str(args, "id")?.trim().to_string();
    if id.starts_with("cfg_") {
        return Err(format!(
            "key {id} is defined in stoke.toml / STOKE_API_KEYS and is read-only here; remove it there (or set expires_at) and restart"
        ));
    }
    let now = chrono::Utc::now().timestamp();
    let already = state.config.managed.mutate(|s| {
        let key = s.keys.iter_mut().find(|k| k.id == id).ok_or_else(|| format!("no managed key with id {id}"))?;
        if key.revoked_at.is_some() {
            return Ok(true);
        }
        key.revoked_at = Some(now);
        Ok(false)
    })?;
    if !already {
        audit(state, ctx, "revoke_key", "ok", json!({ "id": id }));
    }
    let snapshot = state.config.managed.snapshot();
    let key = snapshot.keys.iter().find(|k| k.id == id).expect("present after mutate");
    let mut out = key_json(&managed_view(key, now));
    out["already_revoked"] = json!(already);
    Ok(out)
}

fn set_app_models(state: &AppState, ctx: &CallCtx, args: &Map<String, Value>) -> Result<Value, String> {
    only(args, &["app", "transcriptions", "speech", "transcription_aliases", "speech_aliases"])?;
    let app = req_str(args, "app")?.to_string();
    if !valid_name(&app) {
        return Err("'app' must be 1-64 characters: letters, digits, '.', '_' or '-'".into());
    }
    let transcriptions = opt_str_list(args, "transcriptions", 64)?;
    let speech = opt_str_list(args, "speech", 64)?;
    let transcription_aliases = opt_str_map(args, "transcription_aliases")?;
    let speech_aliases = opt_str_map(args, "speech_aliases")?;
    if transcriptions.is_none() && speech.is_none() && transcription_aliases.is_none() && speech_aliases.is_none() {
        return Err("give at least one of transcriptions, speech, transcription_aliases, speech_aliases".into());
    }
    // Nothing is sent upstream for a model no provider lists, so refuse typos
    // up front instead of creating an allowlist that can never resolve.
    let served = |model: &str| {
        state.config.providers.iter().any(|p| {
            matches!(p.r#type.as_str(), "openai" | "openai_compatible" | "stoke") && p.models.iter().any(|m| m == model)
        })
    };
    for model in transcriptions.iter().chain(speech.iter()).flatten() {
        if !served(model) {
            return Err(format!("model '{model}' is not listed by any audio-capable provider ([[providers]] models)"));
        }
    }
    let now = chrono::Utc::now().timestamp();
    let previous = state.config.managed.app_override(&app);
    let mut next = previous.clone().unwrap_or_default();
    if transcriptions.is_some() { next.transcriptions = transcriptions.clone(); }
    if speech.is_some() { next.speech = speech.clone(); }
    if transcription_aliases.is_some() { next.transcription_aliases = transcription_aliases.clone(); }
    if speech_aliases.is_some() { next.speech_aliases = speech_aliases.clone(); }
    next.updated_at = now;
    // Check aliases against the merged (TOML + override) view.
    let mut merged = state.config.apps.get(&app).cloned().unwrap_or_default();
    next.apply(&mut merged);
    for (aliases, allowed, endpoint) in [
        (&merged.transcription_aliases, &merged.transcriptions, "transcription"),
        (&merged.speech_aliases, &merged.speech, "speech"),
    ] {
        for (alias, target) in aliases {
            if !allowed.contains(target) {
                return Err(format!(
                    "{endpoint} alias '{alias}' targets '{target}', which is not in the app's {endpoint} allowlist; update the aliases too"
                ));
            }
        }
    }
    let before = app_json(state, &app);
    let stored = next.clone();
    state.config.managed.mutate(|s| {
        s.apps.insert(app.clone(), stored);
        Ok(())
    })?;
    let after = app_json(state, &app);
    audit(state, ctx, "set_app_models", "ok", json!({
        "app": app,
        "before": { "transcriptions": before["transcriptions"], "speech": before["speech"],
                    "transcription_aliases": before["transcription_aliases"], "speech_aliases": before["speech_aliases"] },
        "after": { "transcriptions": after["transcriptions"], "speech": after["speech"],
                   "transcription_aliases": after["transcription_aliases"], "speech_aliases": after["speech_aliases"] },
    }));
    Ok(json!({ "app": after, "created": previous.is_none() && !state.config.apps.contains_key(&app) }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::{Auth, BudgetGuard};
    use crate::ledger::{AudioRequestRow, Ledger};
    use crate::managed::ManagedStore;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    const ADMIN: &str = "admin-secret-for-tests-0123456789";
    const READ: &str = "read-only-admin-secret-0123456789";
    const APP_KEY: &str = "app-key-toml-0123456789";

    const BASE: &str = r#"
[[providers]]
name = "audio"
type = "openai_compatible"
tier = "cloud"
base_url = "http://127.0.0.1:9/v1"
models = ["stt-a", "stt-b", "tts-a"]

[[keys]]
key = "app-key-toml-0123456789"
budget_usd = 100.0
rate_limit_rpm = 30
app = "zoe"

[apps.zoe]
transcriptions = ["stt-a"]
"#;

    fn temp_state_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stoke-mcp-{tag}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("stoke.managed.json")
    }

    fn config(extra: &str, state_path: Option<&Path>) -> Config {
        let mut c: Config =
            toml::from_str(&format!("[server]\nhost = \"127.0.0.1\"\nport = 1\n{BASE}\n{extra}")).unwrap();
        c.validate().unwrap();
        if let Some(p) = state_path {
            c.managed = Arc::new(ManagedStore::open(p).unwrap());
        }
        c
    }

    fn app_state(c: Config, ledger: Option<Arc<Ledger>>, admin: bool) -> AppState {
        let auth = Auth::with_keys(&[APP_KEY]);
        auth.attach_managed(Arc::clone(&c.managed));
        let mut budget = BudgetGuard::new();
        if let Some(l) = ledger {
            budget.attach_ledger(l);
        }
        for p in &c.keys {
            if p.budget_usd > 0.0 {
                budget.set_budget(&p.key, p.budget_usd);
            }
        }
        let mcp = if admin {
            McpState::new(&c, Some(ADMIN.into()), Some(READ.into()))
        } else {
            McpState::new(&c, None, None)
        };
        AppState {
            nodes: Arc::new(crate::nodes::NodeRegistry::from_config(&c)),
            plugins: Arc::new(crate::plugins::Plugins::new(c.plugins.clone())),
            builtins: Arc::new(crate::builtins::Builtins::new(c.builtins.clone())),
            config: Arc::new(c),
            cache: Arc::new(crate::cache::ResponseCache::new(60, 0.9, false)),
            coalescer: Arc::new(crate::coalescing::Coalescer::default()),
            ttft: Arc::new(crate::ttft::TtftTracker::new()),
            auth: Arc::new(auth),
            budget: Arc::new(budget),
            dashboard: Arc::new(crate::dashboard::Dashboard::new(8)),
            demo_gate: Arc::default(),
            subscription_token_resolver: crate::messages::default_subscription_token_resolver(),
            audio: Arc::new(crate::audio::AudioState::default()),
            mcp: Arc::new(mcp),
            #[cfg(feature = "js-plugins")]
            js_plugins: Arc::new(crate::js_plugins::JsPlugins::load(&[]).unwrap()),
        }
    }

    async fn serve(state: AppState) -> String {
        let app = crate::build_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    fn meta() -> Value {
        json!({
            META_VERSION: MODERN_VERSION,
            META_CLIENT_INFO: { "name": "stoke-tests", "version": "1" },
            "io.modelcontextprotocol/clientCapabilities": {}
        })
    }

    /// A correctly formed 2026-07-28 request.
    async fn modern(base: &str, key: Option<&str>, method: &str, mut params: Value) -> (u16, Value) {
        params["_meta"] = meta();
        let mut req = reqwest::Client::new()
            .post(format!("{base}/mcp"))
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", MODERN_VERSION)
            .header("mcp-method", method)
            .json(&json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params }));
        if let Some(name) = params.get("name").and_then(Value::as_str) {
            req = req.header("mcp-name", name);
        }
        if let Some(key) = key {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap_or(Value::Null))
    }

    async fn raw(base: &str, headers: &[(&str, &str)], body: Value) -> (u16, Value) {
        let mut req = reqwest::Client::new().post(format!("{base}/mcp")).json(&body);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap_or(Value::Null))
    }

    async fn call(base: &str, key: &str, tool: &str, args: Value) -> Value {
        let (status, body) = modern(base, Some(key), "tools/call", json!({ "name": tool, "arguments": args })).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["result"]["resultType"], "complete", "{body}");
        body["result"].clone()
    }

    fn ok(result: &Value) -> Value {
        assert_eq!(result["isError"], false, "{result}");
        result["structuredContent"].clone()
    }

    #[tokio::test]
    async fn modern_discover_list_and_call() {
        let base = serve(app_state(config("", None), None, true)).await;
        let (status, body) = modern(&base, Some(ADMIN), "server/discover", json!({})).await;
        assert_eq!(status, 200, "{body}");
        let r = &body["result"];
        assert_eq!(r["resultType"], "complete");
        assert!(r["supportedVersions"].as_array().unwrap().iter().any(|v| v == MODERN_VERSION));
        assert!(r["supportedVersions"].as_array().unwrap().iter().any(|v| v == "2025-06-18"));
        assert!(r["capabilities"]["tools"].is_object());
        assert_eq!(r["_meta"][META_SERVER_INFO]["name"], "stoke");
        assert!(r["ttlMs"].as_u64().is_some() && r["cacheScope"] == "private");

        let (status, body) = modern(&base, Some(ADMIN), "tools/list", json!({})).await;
        assert_eq!(status, 200);
        let tools = body["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["status", "list_models", "list_routes", "budget", "usage", "list_apps_and_keys", "create_key", "revoke_key", "set_app_models"]);
        for t in tools {
            assert_eq!(t["inputSchema"]["type"], "object");
            assert_eq!(t["inputSchema"]["additionalProperties"], false);
            let read_only = t["annotations"]["readOnlyHint"].as_bool().unwrap();
            let is_write = matches!(t["name"].as_str().unwrap(), "create_key" | "revoke_key" | "set_app_models");
            assert_eq!(read_only, !is_write, "{}", t["name"]);
        }
        let revoke = tools.iter().find(|t| t["name"] == "revoke_key").unwrap();
        assert_eq!(revoke["annotations"]["destructiveHint"], true);
        assert_eq!(body["result"]["resultType"], "complete");

        let status_out = ok(&call(&base, ADMIN, "status", json!({})).await);
        assert_eq!(status_out["version"], env!("CARGO_PKG_VERSION"));
        assert!(status_out["uptime_secs"].as_u64().is_some());
        assert_eq!(status_out["providers"][0]["name"], "audio");
        let models = ok(&call(&base, ADMIN, "list_models", json!({})).await);
        assert_eq!(models["providers"][0]["models"][0], "stt-a");
        let routes = ok(&call(&base, ADMIN, "list_routes", json!({})).await);
        assert!(routes["endpoints"].as_array().unwrap().iter().any(|e| e["path"] == "/v1/responses"));
    }

    #[tokio::test]
    async fn modern_transport_validation() {
        let base = serve(app_state(config("", None), None, true)).await;
        let auth = ("authorization", "Bearer admin-secret-for-tests-0123456789");
        let body = |method: &str| json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": { "_meta": meta() } });
        // Missing MCP-Protocol-Version header.
        let (s, b) = raw(&base, &[auth, ("mcp-method", "tools/list")], body("tools/list")).await;
        assert_eq!((s, b["error"]["code"].as_i64()), (400, Some(HEADER_MISMATCH)), "{b}");
        // Header/body version mismatch.
        let (s, b) = raw(&base, &[auth, ("mcp-protocol-version", "2025-11-25"), ("mcp-method", "tools/list")], body("tools/list")).await;
        assert_eq!((s, b["error"]["code"].as_i64()), (400, Some(HEADER_MISMATCH)), "{b}");
        // Missing / mismatched Mcp-Method.
        let (s, b) = raw(&base, &[auth, ("mcp-protocol-version", MODERN_VERSION)], body("tools/list")).await;
        assert_eq!((s, b["error"]["code"].as_i64()), (400, Some(HEADER_MISMATCH)), "{b}");
        let (s, b) = raw(&base, &[auth, ("mcp-protocol-version", MODERN_VERSION), ("mcp-method", "server/discover")], body("tools/list")).await;
        assert_eq!((s, b["error"]["code"].as_i64()), (400, Some(HEADER_MISMATCH)), "{b}");
        // Mcp-Name must match params.name (base64 sentinel decoded).
        let call_body = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "status", "arguments": {}, "_meta": meta() } });
        let h = [auth, ("mcp-protocol-version", MODERN_VERSION), ("mcp-method", "tools/call")];
        let (s, b) = raw(&base, &h, call_body.clone()).await;
        assert_eq!((s, b["error"]["code"].as_i64()), (400, Some(HEADER_MISMATCH)), "{b}");
        let (s, _) = raw(&base, &[h[0], h[1], h[2], ("mcp-name", "budget")], call_body.clone()).await;
        assert_eq!(s, 400);
        let (s, b) = raw(&base, &[h[0], h[1], h[2], ("mcp-name", "=?base64?c3RhdHVz?=")], call_body).await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(b["result"]["isError"], false);
        // Unsupported version lists what is supported.
        let mut unsupported = body("tools/list");
        unsupported["params"]["_meta"][META_VERSION] = json!("2099-01-01");
        let (s, b) = raw(&base, &[auth, ("mcp-protocol-version", "2099-01-01"), ("mcp-method", "tools/list")], unsupported).await;
        assert_eq!((s, b["error"]["code"].as_i64()), (400, Some(UNSUPPORTED_VERSION)), "{b}");
        assert_eq!(b["error"]["data"]["requested"], "2099-01-01");
        assert!(b["error"]["data"]["supported"].as_array().unwrap().iter().any(|v| v == MODERN_VERSION));
        // Removed / unknown methods: 404 + -32601. `ping` is gone in 2026-07-28.
        for method in ["ping", "logging/setLevel", "resources/list"] {
            let (s, b) = raw(&base, &[auth, ("mcp-protocol-version", MODERN_VERSION), ("mcp-method", method)], body(method)).await;
            assert_eq!((s, b["error"]["code"].as_i64()), (404, Some(METHOD_NOT_FOUND)), "{method}: {b}");
        }
        // Unknown tool is a JSON-RPC invalid-params error.
        let (s, b) = modern(&base, Some(ADMIN), "tools/call", json!({ "name": "nope", "arguments": {} })).await;
        assert_eq!((s, b["error"]["code"].as_i64()), (200, Some(INVALID_PARAMS)), "{b}");
        // Bad arguments are tool errors (isError), not protocol errors.
        let r = call(&base, ADMIN, "status", json!({ "unexpected": 1 })).await;
        assert_eq!(r["isError"], true);
        // Batches, malformed JSON, GET/DELETE.
        let (s, _) = raw(&base, &[auth], json!([body("tools/list")])).await;
        assert_eq!(s, 400);
        let resp = reqwest::Client::new().post(format!("{base}/mcp")).bearer_auth(ADMIN).body("{nope").send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 400);
        for m in [reqwest::Method::GET, reqwest::Method::DELETE] {
            let resp = reqwest::Client::new().request(m, format!("{base}/mcp")).bearer_auth(ADMIN).send().await.unwrap();
            assert_eq!(resp.status().as_u16(), 405);
        }
    }

    #[tokio::test]
    async fn legacy_initialize_era_is_served_on_the_same_endpoint() {
        let base = serve(app_state(config("", None), None, true)).await;
        let auth = ("authorization", "Bearer admin-secret-for-tests-0123456789");
        for (requested, expected) in [("2025-06-18", "2025-06-18"), ("2025-11-25", "2025-11-25"), ("2024-11-05", "2025-11-25")] {
            let (s, b) = raw(&base, &[auth], json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                "protocolVersion": requested, "capabilities": {}, "clientInfo": { "name": "legacy", "version": "1" } } })).await;
            assert_eq!(s, 200, "{b}");
            assert_eq!(b["result"]["protocolVersion"], expected);
            assert_eq!(b["result"]["serverInfo"]["name"], "stoke");
            assert!(b["result"]["capabilities"]["tools"].is_object());
            assert!(b["result"].get("resultType").is_none(), "legacy results keep the legacy shape");
        }
        let resp = reqwest::Client::new().post(format!("{base}/mcp")).bearer_auth(ADMIN)
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 202);
        assert!(resp.headers().get("mcp-session-id").is_none(), "no protocol-level sessions");
        let h = [auth, ("mcp-protocol-version", "2025-06-18")];
        let (s, b) = raw(&base, &h, json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" })).await;
        assert_eq!((s, b["result"].clone()), (200, json!({})));
        let (s, b) = raw(&base, &h, json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).await;
        assert_eq!(s, 200);
        assert_eq!(b["result"]["tools"].as_array().unwrap().len(), 9);
        let (s, b) = raw(&base, &h, json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "budget", "arguments": {} } })).await;
        assert_eq!(s, 200);
        assert_eq!(b["result"]["isError"], false, "{b}");
        // Pre-2025-06-18 clients send no version header at all.
        let (s, b) = raw(&base, &[auth], json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list" })).await;
        assert_eq!(s, 200, "{b}");
        let (s, b) = raw(&base, &h, json!({ "jsonrpc": "2.0", "id": 5, "method": "resources/list" })).await;
        assert_eq!((s, b["error"]["code"].as_i64()), (200, Some(METHOD_NOT_FOUND)));
    }

    #[tokio::test]
    async fn only_admin_credentials_reach_mcp() {
        let base = serve(app_state(config("", None), None, true)).await;
        let (s, _) = modern(&base, None, "server/discover", json!({})).await;
        assert_eq!(s, 401, "no key");
        let (s, _) = modern(&base, Some("wrong"), "server/discover", json!({})).await;
        assert_eq!(s, 401, "unknown key");
        let (s, b) = modern(&base, Some(APP_KEY), "server/discover", json!({})).await;
        assert_eq!(s, 403, "app key: {b}");
        // x-stoke-key carrying an app key is still an app key, not admin.
        let resp = reqwest::Client::new().post(format!("{base}/mcp")).header("x-stoke-admin-key", APP_KEY)
            .json(&json!({})).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 403);
        // Admin key via the dedicated header works.
        let resp = reqwest::Client::new().post(format!("{base}/mcp")).header("x-stoke-admin-key", ADMIN)
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" })).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        // DNS-rebinding guard.
        let resp = reqwest::Client::new().post(format!("{base}/mcp")).bearer_auth(ADMIN)
            .header("origin", "https://evil.example").json(&json!({})).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 403);
        let resp = reqwest::Client::new().post(format!("{base}/mcp")).bearer_auth(ADMIN)
            .header("origin", "http://localhost:3000").header("mcp-protocol-version", "2025-06-18")
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" })).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        // Read-only admin: reads work, writes are refused as tool errors.
        assert_eq!(call(&base, READ, "budget", json!({})).await["isError"], false);
        let r = call(&base, READ, "create_key", json!({ "app": "zoe", "name": "x", "budget_usd": 1 })).await;
        assert_eq!(r["isError"], true);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("read-only"));
        // App keys keep working on the inference surface, admin keys do not.
        let resp = reqwest::Client::new().get(format!("{base}/v1/budget")).header("x-stoke-key", APP_KEY).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let resp = reqwest::Client::new().get(format!("{base}/v1/budget")).header("x-stoke-key", ADMIN).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 401);
    }

    #[tokio::test]
    async fn without_an_admin_credential_mcp_stays_closed() {
        let base = serve(app_state(config("", None), None, false)).await;
        let (s, b) = modern(&base, Some("anything"), "server/discover", json!({})).await;
        assert_eq!(s, 401);
        assert!(b["error"].as_str().unwrap().contains("STOKE_ADMIN_KEY"));
        let (s, _) = modern(&base, Some(APP_KEY), "server/discover", json!({})).await;
        assert_eq!(s, 403);
    }

    #[test]
    fn mcp_is_loopback_only_unless_opted_in() {
        let mut c = config("", None);
        assert!(should_serve(&c));
        c.server.host = "0.0.0.0".into();
        assert!(!should_serve(&c));
        c.mcp.allow_non_loopback = true;
        assert!(should_serve(&c));
        c.server.host = "::1".into();
        c.mcp.allow_non_loopback = false;
        assert!(should_serve(&c));
        c.mcp.enabled = false;
        assert!(!should_serve(&c));
    }

    #[test]
    fn admin_keys_from_toml_are_digest_only_with_scopes() {
        let digest = managed::sha256_hex("toml-admin");
        let c = config(&format!("[admin]\nkeys = [{{ name = \"ops\", sha256 = \"{digest}\", scopes = [\"read\"] }}]\n"), None);
        let m = McpState::new(&c, None, None);
        let caller = m.match_admin("toml-admin").unwrap();
        assert_eq!((caller.label.as_str(), caller.write), ("toml:ops", false));
        assert!(m.match_admin("other").is_none());
        let bad: Config = toml::from_str("[server]\n[admin]\nkeys = [{ name = \"x\", sha256 = \"nothex\" }]\n").unwrap();
        assert!(bad.validate().is_err());
    }

    #[tokio::test]
    async fn key_lifecycle_persists_hot_reloads_and_never_leaks_secrets() {
        let path = temp_state_path("lifecycle");
        let ledger = Arc::new(Ledger::open_in_memory().unwrap());
        let state = app_state(config("", Some(&path)), Some(Arc::clone(&ledger)), true);
        let shared = state.clone();
        let base = serve(state).await;

        // Unknown app, missing budget, bad scope and past expiry are refused.
        for args in [
            json!({ "app": "nope", "name": "x", "budget_usd": 1 }),
            json!({ "app": "zoe", "name": "x" }),
            json!({ "app": "zoe", "name": "x", "budget_usd": 1, "scopes": ["admin"] }),
            json!({ "app": "zoe", "name": "x", "budget_usd": 1, "expires_at": "2001-01-01T00:00:00Z" }),
            json!({ "app": "zoe", "name": "x", "budget_usd": -1 }),
        ] {
            assert_eq!(call(&base, ADMIN, "create_key", args.clone()).await["isError"], true, "{args}");
        }
        assert!(!path.exists(), "refused calls write nothing");

        let created = ok(&call(&base, ADMIN, "create_key", json!({
            "app": "zoe", "name": "voice-notes", "budget_usd": 2.5, "rate_limit_rpm": 10,
            "scopes": ["text", "audio.transcribe"], "expires_in_days": 30
        })).await);
        let secret = created["secret"].as_str().unwrap().to_string();
        let id = created["id"].as_str().unwrap().to_string();
        assert!(secret.starts_with("sk-stoke-") && id.starts_with("mk_"));
        assert_eq!(created["budget_usd"], 2.5);

        // Hot: the new key authenticates on the inference surface immediately.
        let resp = reqwest::Client::new().get(format!("{base}/v1/budget")).header("x-stoke-key", &secret).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let view: Value = resp.json().await.unwrap();
        assert_eq!(view["keys"][0]["limit_usd"], 2.5, "managed cap applied to the guard: {view}");
        assert!(crate::security::capped(&shared.config, &secret), "managed caps count as capped");
        assert!(shared.config.key_allows_scope(&secret, crate::config::SCOPE_AUDIO_TRANSCRIBE));
        assert!(!shared.config.key_allows_scope(&secret, crate::config::SCOPE_AUDIO_SPEECH));
        // ...and is an app key, so it cannot manage the gateway.
        let (s, _) = modern(&base, Some(&secret), "server/discover", json!({})).await;
        assert_eq!(s, 403);

        // Persisted digest-only, owner-only, with an audit trail without secrets.
        let raw_state = std::fs::read_to_string(&path).unwrap();
        assert!(!raw_state.contains(&secret) && raw_state.contains(&managed::sha256_hex(&secret)));
        let audit = std::fs::read_to_string(shared.config.managed.audit_path().unwrap()).unwrap();
        assert!(audit.contains("create_key") && audit.contains(&id) && audit.contains("env:STOKE_ADMIN_KEY"));
        assert!(!audit.contains(&secret) && !audit.contains(APP_KEY) && !audit.contains(ADMIN));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&shared.config.managed.audit_path().unwrap()), 0o600);
        }

        // Listings are redacted: ids, never secrets (TOML key included).
        let listed = ok(&call(&base, ADMIN, "list_apps_and_keys", json!({})).await);
        let text = listed.to_string();
        assert!(!text.contains(&secret) && !text.contains(APP_KEY));
        let keys = listed["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 2);
        let toml_key = keys.iter().find(|k| k["source"] == "toml").unwrap();
        assert_eq!(toml_key["id"], managed::static_key_id(APP_KEY));
        assert_eq!(toml_key["budget_usd"], 100.0);
        let budget = ok(&call(&base, ADMIN, "budget", json!({})).await);
        assert!(!budget.to_string().contains(&secret));
        let toml_budget = budget["keys"].as_array().unwrap().iter().find(|k| k["source"] == "toml").unwrap();
        assert_eq!((toml_budget["cap_usd"].clone(), toml_budget["remaining_usd"].clone()), (json!(100.0), json!(100.0)));

        // A restart (fresh store from the same file) sees the same key.
        let reopened = ManagedStore::open(&path).unwrap();
        assert!(reopened.is_active_secret(&secret));

        // TOML keys are immutable here.
        let r = call(&base, ADMIN, "revoke_key", json!({ "id": managed::static_key_id(APP_KEY) })).await;
        assert_eq!(r["isError"], true);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("stoke.toml"));

        // Revoke: 401 on the next request, persisted, idempotent.
        let revoked = ok(&call(&base, ADMIN, "revoke_key", json!({ "id": id })).await);
        assert_eq!((revoked["status"].clone(), revoked["already_revoked"].clone()), (json!("revoked"), json!(false)));
        let resp = reqwest::Client::new().get(format!("{base}/v1/budget")).header("x-stoke-key", &secret).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 401);
        assert!(!ManagedStore::open(&path).unwrap().is_active_secret(&secret));
        let again = ok(&call(&base, ADMIN, "revoke_key", json!({ "id": id })).await);
        assert_eq!(again["already_revoked"], true);
        let listed = ok(&call(&base, ADMIN, "list_apps_and_keys", json!({ "include_revoked": true })).await);
        assert!(listed["keys"].as_array().unwrap().iter().any(|k| k["status"] == "revoked"));
        // The TOML key and the ledger are untouched by all of this.
        assert!(shared.auth.validate(Some(&format!("Bearer {APP_KEY}"))).is_some());
        assert_eq!(ledger.list_spend().unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn set_app_models_overrides_persist_and_validate() {
        let path = temp_state_path("apps");
        let state = app_state(config("", Some(&path)), None, true);
        let shared = state.clone();
        let base = serve(state).await;
        for args in [
            json!({ "app": "zoe" }),
            json!({ "app": "zoe", "speech": ["not-served"] }),
            json!({ "app": "zoe", "transcription_aliases": { "fast": "stt-b" } }),
            json!({ "app": "bad name!", "speech": ["tts-a"] }),
        ] {
            assert_eq!(call(&base, ADMIN, "set_app_models", args.clone()).await["isError"], true, "{args}");
        }
        let out = ok(&call(&base, ADMIN, "set_app_models", json!({
            "app": "zoe", "transcriptions": ["stt-a", "stt-b"], "transcription_aliases": { "fast": "stt-b" }, "speech": ["tts-a"]
        })).await);
        assert_eq!(out["app"]["source"], "toml+managed");
        assert_eq!(out["app"]["transcriptions"], json!(["stt-a", "stt-b"]));
        // Hot: the merged view used by the audio routes changes immediately.
        let zoe = shared.config.app("zoe").unwrap();
        assert_eq!(zoe.transcription_aliases.get("fast").map(String::as_str), Some("stt-b"));
        assert_eq!(zoe.speech, vec!["tts-a".to_string()]);
        // TOML-defined app key now also gets speech (scopes derive from the app).
        assert!(shared.config.key_allows_scope(APP_KEY, crate::config::SCOPE_AUDIO_SPEECH));
        // A brand-new managed app, then a key for it.
        let created = ok(&call(&base, ADMIN, "set_app_models", json!({ "app": "notes", "transcriptions": ["stt-a"] })).await);
        assert_eq!((created["created"].clone(), created["app"]["source"].clone()), (json!(true), json!("managed")));
        let key = ok(&call(&base, ADMIN, "create_key", json!({ "app": "notes", "name": "n", "budget_usd": 0 })).await);
        assert_eq!(key["budget_usd"], Value::Null, "0 = unlimited");
        // Persisted: a restart sees the overrides.
        let reopened = ManagedStore::open(&path).unwrap();
        assert_eq!(reopened.app_override("zoe").unwrap().speech, Some(vec!["tts-a".to_string()]));
        assert!(reopened.app_override("notes").is_some());
        let audit = std::fs::read_to_string(shared.config.managed.audit_path().unwrap()).unwrap();
        assert_eq!(audit.lines().filter(|l| l.contains("set_app_models") && l.contains("\"ok\"")).count(), 2);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn usage_aggregates_ledger_rows_by_key_app_model_endpoint() {
        let ledger = Arc::new(Ledger::open_in_memory().unwrap());
        let state = app_state(config("", None), Some(Arc::clone(&ledger)), true);
        let key_id = state.budget.durable_key_id_for(APP_KEY).unwrap();
        for (model, status, cost) in [("stt-a", "ok", 0.01), ("stt-a", "ok", 0.02), ("stt-a", "upstream_error", 0.0)] {
            ledger.record_audio_request(&AudioRequestRow {
                request_id: "r".into(), app: Some("zoe".into()), key_id: key_id.clone(),
                route: "audio.transcriptions".into(), model: Some(model.into()), provider: Some("audio".into()),
                status: status.into(), http_status: 200, error_code: None, input_tokens: Some(10),
                output_tokens: Some(5), audio_seconds: Some(3.0), input_chars: None, bytes_in: 100,
                mime: None, cost_usd: cost, estimated: false, latency_ms: 1,
            }).unwrap();
        }
        ledger.record_spend(&key_id, 0.03, false).unwrap();
        let base = serve(state).await;
        let u = ok(&call(&base, ADMIN, "usage", json!({ "since_hours": 1 })).await);
        let rows = u["audio"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{u}");
        assert_eq!(rows[0]["key"], managed::static_key_id(APP_KEY));
        assert_eq!((rows[0]["requests"].clone(), rows[0]["ok"].clone()), (json!(3), json!(2)));
        assert_eq!(rows[0]["cost_usd"], 0.03);
        assert_eq!(rows[0]["endpoint"], "audio.transcriptions");
        assert_eq!(u["spend_by_key"][0]["spend_usd"], 0.03);
        assert_eq!(u["spend_by_key"][0]["app"], "zoe");
        let by_app = ok(&call(&base, ADMIN, "usage", json!({ "group_by": ["app"] })).await);
        assert_eq!(by_app["audio"]["rows"][0], json!({ "app": "zoe", "requests": 3, "ok": 2, "cost_usd": 0.03,
            "input_tokens": 30, "output_tokens": 15, "audio_seconds": 9.0 }));
        assert_eq!(call(&base, ADMIN, "usage", json!({ "group_by": ["prompt"] })).await["isError"], true);
        assert!(!u.to_string().contains(APP_KEY));
        let budget = ok(&call(&base, ADMIN, "budget", json!({})).await);
        let row = &budget["keys"][0];
        assert_eq!((row["spend_usd"].clone(), row["remaining_usd"].clone()), (json!(0.03), json!(99.97)));
    }
}
