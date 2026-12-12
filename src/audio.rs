//! Native OpenAI audio endpoints: `POST /v1/audio/transcriptions` (multipart)
//! and `POST /v1/audio/speech` (JSON in, audio bytes out).
//!
//! Voice notes are health data, so the privacy rules here are strict:
//!
//! - Audio, transcripts, prompts and speech input are held in memory only for
//!   the life of the request. Nothing here writes them to disk, logs them, or
//!   hashes them (no response cache, no coalescing, no loop detection).
//! - The inbound multipart body is forwarded byte-for-byte. Only when an app
//!   alias must be rewritten is the `model` part's value replaced; every other
//!   byte (including the file part and its filename) is untouched.
//! - Webhook / JS hooks never run on these routes; the built-in audit log only
//!   receives a metadata line when a route explicitly enables it.
//! - Provider error messages can quote user content, so they are never logged
//!   or returned: errors carry the provider's `type`/`code` and a generic message.
//! - The durable ledger gets one metadata row per request (including refusals):
//!   app, key id, route, model, provider, units, cost, status, timing.

use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::{header::CONTENT_TYPE, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::{AudioPricing, ProviderConfig, SCOPE_AUDIO_SPEECH, SCOPE_AUDIO_TRANSCRIBE};
use crate::AppState;

pub const TRANSCRIPTIONS_PATH: &str = "/v1/audio/transcriptions";
pub const SPEECH_PATH: &str = "/v1/audio/speech";

/// Formats accepted for transcription, judged by filename extension or MIME.
const AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "mp4", "mpeg", "mpga", "m4a", "ogg", "oga", "opus", "wav", "webm",
];

/// Largest provider error body read to extract its type/code.
const MAX_ERROR_BODY: usize = 64 * 1024;
/// A partial SSE line held by the usage tap must stay bounded.
const MAX_PARTIAL_LINE: usize = 256 * 1024;
/// Upper bound on multipart parts (array fields repeat their part).
const MAX_PARTS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Transcriptions,
    Speech,
}

impl Route {
    pub fn name(self) -> &'static str {
        match self {
            Route::Transcriptions => "audio.transcriptions",
            Route::Speech => "audio.speech",
        }
    }
    fn scope(self) -> &'static str {
        match self {
            Route::Transcriptions => SCOPE_AUDIO_TRANSCRIBE,
            Route::Speech => SCOPE_AUDIO_SPEECH,
        }
    }
    fn upstream_path(self) -> &'static str {
        match self {
            Route::Transcriptions => "/audio/transcriptions",
            Route::Speech => "/audio/speech",
        }
    }
    pub fn from_path(path: &str) -> Option<Self> {
        match path {
            TRANSCRIPTIONS_PATH => Some(Route::Transcriptions),
            SPEECH_PATH => Some(Route::Speech),
            _ => None,
        }
    }
}

/// Whether a request path belongs to the audio surface (OpenAI error shape).
pub fn is_audio_path(path: &str) -> bool {
    path.starts_with("/v1/audio/")
}

// ─── Errors ──────────────────────────────────────────────────────────────

/// OpenAI-shaped error with no user content.
pub fn error_response(
    status: StatusCode,
    error_type: &str,
    code: Option<&str>,
    message: &str,
    request_id: &str,
    retry_after: Option<u64>,
) -> Response {
    let body = json!({"error": {"type": error_type, "code": code, "message": message}});
    let mut response = (status, axum::Json(body)).into_response();
    if let Ok(value) = HeaderValue::from_str(request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    if let Some(secs) = retry_after {
        response
            .headers_mut()
            .insert("retry-after", HeaderValue::from(secs.max(1)));
    }
    response
}

/// A fresh opaque request id (no content, no key material).
pub fn new_request_id() -> String {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hash = Sha256::new();
    hash.update(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .to_le_bytes(),
    );
    hash.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    hash.update(std::process::id().to_le_bytes());
    format!("req_{}", &hex::encode(hash.finalize())[..24])
}

/// Called by the auth middleware for the audio routes: OpenAI-shaped 401 plus
/// a ledger row (key id "-": the presented credential is not recorded).
pub fn unauthorized(state: &AppState, path: &str) -> Response {
    let route = Route::from_path(path).unwrap_or(Route::Transcriptions);
    let ctx = Ctx::new(state.clone(), route);
    ctx.reject(
        StatusCode::UNAUTHORIZED,
        "authentication_error",
        "invalid_api_key",
        "Invalid or missing API key.",
        None,
    )
}

// ─── Concurrency and app-level rate limits ───────────────────────────────

/// In-memory, per-process limits that the durable ledger does not cover:
/// concurrent requests per key/app and requests-per-minute per app.
#[derive(Default)]
pub struct AudioState {
    inflight: Mutex<HashMap<String, u32>>,
    app_windows: Mutex<HashMap<String, VecDeque<Instant>>>,
}

/// RAII slot: decrements every counter it incremented when dropped (end of
/// handler, end of stream, or client disconnect).
pub struct InflightSlot {
    owner: Arc<AudioState>,
    names: Vec<String>,
}

impl Drop for InflightSlot {
    fn drop(&mut self) {
        let mut map = self.owner.inflight.lock().unwrap_or_else(|e| e.into_inner());
        for name in &self.names {
            if let Some(n) = map.get_mut(name) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    map.remove(name);
                }
            }
        }
    }
}

impl AudioState {
    /// Take one slot on every `(name, limit)` pair atomically, or none.
    fn try_acquire(self: &Arc<Self>, limits: &[(String, u32)]) -> Option<InflightSlot> {
        let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        for (name, limit) in limits {
            if *limit > 0 && map.get(name).copied().unwrap_or(0) >= *limit {
                return None;
            }
        }
        let mut names = Vec::new();
        for (name, _) in limits {
            *map.entry(name.clone()).or_insert(0) += 1;
            names.push(name.clone());
        }
        Some(InflightSlot {
            owner: Arc::clone(self),
            names,
        })
    }

    /// Sliding 60 s window per app. Counts the request when admitted.
    fn app_rate_ok(&self, app: &str, rpm: u32) -> bool {
        if rpm == 0 {
            return true;
        }
        let mut windows = self.app_windows.lock().unwrap_or_else(|e| e.into_inner());
        let window = windows.entry(app.to_string()).or_default();
        let now = Instant::now();
        while window
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
        {
            window.pop_front();
        }
        if window.len() >= rpm as usize {
            return false;
        }
        window.push_back(now);
        true
    }
}

// ─── Units, prices and cost ──────────────────────────────────────────────

/// What a request consumed, as far as it is known. Never content.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Units {
    pub input_tokens: Option<u64>,
    pub audio_input_tokens: Option<u64>,
    pub text_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub seconds: Option<f64>,
    pub chars: Option<u64>,
}

impl Units {
    /// Read an OpenAI audio `usage` object: token usage
    /// (`input_tokens`/`output_tokens`, optional `input_token_details`) or
    /// duration usage (`{"type":"duration","seconds":N}`).
    pub fn merge_usage(&mut self, usage: &Value) {
        let u = |v: Option<&Value>| v.and_then(Value::as_u64);
        if let Some(n) = u(usage.get("input_tokens")) {
            self.input_tokens = Some(n);
        }
        if let Some(n) = u(usage.get("output_tokens")) {
            self.output_tokens = Some(n);
        }
        if let Some(details) = usage.get("input_token_details") {
            if let Some(n) = u(details.get("audio_tokens")) {
                self.audio_input_tokens = Some(n);
            }
            if let Some(n) = u(details.get("text_tokens")) {
                self.text_input_tokens = Some(n);
            }
        }
        if usage.get("type").and_then(Value::as_str) == Some("duration") {
            if let Some(s) = usage.get("seconds").and_then(Value::as_f64) {
                if s.is_finite() && s >= 0.0 {
                    self.seconds = Some(s);
                }
            }
        }
    }

    fn has_tokens(&self) -> bool {
        self.input_tokens.is_some() || self.output_tokens.is_some()
    }
}

/// The audio price for a model: `[pricing.audio]`, else its `[pricing.models]`
/// token prices. `None` = unpriced.
pub fn audio_price(config: &crate::Config, model: &str) -> Option<AudioPricing> {
    if let Some(price) = config.pricing.audio.get(model) {
        return Some(*price);
    }
    config.pricing.models.get(model).map(|p| AudioPricing {
        input_per_1m: Some(p.input_per_1m),
        audio_input_per_1m: None,
        output_per_1m: Some(p.output_per_1m),
        per_minute: None,
        per_1m_chars: None,
    })
}

/// Measured cost of a request, or `None` when the units do not determine it
/// (the caller then settles the conservative estimate).
pub fn measured_cost(route: Route, price: Option<&AudioPricing>, units: &Units) -> Option<f64> {
    let Some(p) = price else { return Some(0.0) };
    let rate = |r: Option<f64>| r.unwrap_or(0.0) / 1_000_000.0;
    let token_priced =
        p.input_per_1m.is_some() || p.audio_input_per_1m.is_some() || p.output_per_1m.is_some();
    if units.has_tokens() && token_priced {
        let input = units.input_tokens.unwrap_or(0);
        let output = units.output_tokens.unwrap_or(0) as f64 * rate(p.output_per_1m);
        return Some(match route {
            Route::Transcriptions => {
                let (audio, text) = match (units.audio_input_tokens, units.text_input_tokens) {
                    (None, None) => (input, 0),
                    (audio, text) => {
                        let text = text.unwrap_or(0);
                        (audio.unwrap_or(input.saturating_sub(text)), text)
                    }
                };
                audio as f64 * rate(p.audio_input_per_1m.or(p.input_per_1m))
                    + text as f64 * rate(p.input_per_1m)
                    + output
            }
            Route::Speech => input as f64 * rate(p.input_per_1m) + output,
        });
    }
    match route {
        Route::Transcriptions => match (units.seconds, p.per_minute) {
            (Some(seconds), Some(per_minute)) => Some(seconds / 60.0 * per_minute),
            _ => None,
        },
        Route::Speech => match (units.chars, p.per_1m_chars) {
            (Some(chars), Some(per_1m)) => Some(chars as f64 * per_1m / 1_000_000.0),
            _ => None,
        },
    }
}

/// Transcription budget hold: estimated audio seconds from the file size
/// (bounded by the route's `max_audio_seconds`), priced every way the model
/// is priced; the dearest wins.
pub fn transcription_hold(
    price: Option<&AudioPricing>,
    route: &crate::config::TranscriptionRouteConfig,
    file_bytes: u64,
    prompt_bytes: u64,
) -> (f64, f64) {
    let seconds = (file_bytes.div_ceil(route.assumed_bytes_per_second.max(1)))
        .clamp(1, route.max_audio_seconds.max(1)) as f64;
    let Some(p) = price else { return (0.0, seconds) };
    let rate = |r: Option<f64>| r.unwrap_or(0.0) / 1_000_000.0;
    let by_minute = p.per_minute.map_or(0.0, |pm| seconds / 60.0 * pm);
    let by_tokens = seconds * route.audio_tokens_per_second as f64 * rate(p.audio_input_per_1m.or(p.input_per_1m))
        + prompt_bytes as f64 * rate(p.input_per_1m)
        + seconds * route.output_tokens_per_second as f64 * rate(p.output_per_1m);
    (by_minute.max(by_tokens), seconds)
}

/// Speech budget hold from the input length.
pub fn speech_hold(
    price: Option<&AudioPricing>,
    route: &crate::config::SpeechRouteConfig,
    input_chars: u64,
    extra_text_chars: u64,
) -> f64 {
    let Some(p) = price else { return 0.0 };
    let rate = |r: Option<f64>| r.unwrap_or(0.0) / 1_000_000.0;
    let chars = input_chars as f64;
    let by_chars = p.per_1m_chars.map_or(0.0, |pc| chars * pc / 1_000_000.0);
    let by_tokens = (chars + extra_text_chars as f64) * rate(p.input_per_1m)
        + chars * route.output_tokens_per_char as f64 * rate(p.output_per_1m);
    by_chars.max(by_tokens)
}

// ─── Request context, metering and the ledger row ────────────────────────

struct Ctx {
    state: AppState,
    route: Route,
    request_id: String,
    started: Instant,
    api_key: Option<String>,
    key_id: String,
    app: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    bytes_in: u64,
    mime: Option<String>,
    input_chars: Option<u64>,
}

impl Ctx {
    fn new(state: AppState, route: Route) -> Self {
        Self {
            state,
            route,
            request_id: new_request_id(),
            started: Instant::now(),
            api_key: None,
            key_id: "-".into(),
            app: None,
            model: None,
            provider: None,
            bytes_in: 0,
            mime: None,
            input_chars: None,
        }
    }

    fn set_key(&mut self, key: &str) {
        self.key_id = self
            .state
            .budget
            .durable_key_id_for(key)
            .unwrap_or_else(|| crate::plugins::key_id(key));
        self.app = self
            .state
            .config
            .key_policy(key)
            .and_then(|p| p.app);
        self.api_key = Some(key.to_string());
    }

    fn audit_enabled(&self) -> bool {
        match self.route {
            Route::Transcriptions => self.state.config.audio.transcriptions.audit_log,
            Route::Speech => self.state.config.audio.speech.audit_log,
        }
    }

    /// One metadata row per request: ledger, optional audit line, dashboard,
    /// and a tracing line. Never content, never provider error text.
    fn record(
        &self,
        http_status: u16,
        status: &str,
        error_code: Option<&str>,
        units: &Units,
        cost_usd: f64,
        estimated: bool,
    ) {
        let latency_ms = self.started.elapsed().as_millis() as u64;
        let row = crate::ledger::AudioRequestRow {
            request_id: self.request_id.clone(),
            app: self.app.clone(),
            key_id: self.key_id.clone(),
            route: self.route.name().into(),
            model: self.model.clone(),
            provider: self.provider.clone(),
            status: status.into(),
            http_status,
            error_code: error_code.map(str::to_string),
            input_tokens: units.input_tokens,
            output_tokens: units.output_tokens,
            audio_seconds: units.seconds,
            input_chars: units.chars.or(self.input_chars),
            bytes_in: self.bytes_in,
            mime: self.mime.clone(),
            cost_usd,
            estimated,
            latency_ms,
        };
        if let Some(ledger) = self.state.budget.ledger() {
            if let Err(e) = ledger.record_audio_request(&row) {
                tracing::error!(request_id = %self.request_id, "audio ledger row failed: {e}");
            }
        }
        if self.audit_enabled() {
            self.state.builtins.audit_metadata(&json!({
                "ts": chrono::Utc::now().to_rfc3339(),
                "request_id": row.request_id,
                "route": row.route,
                "app": row.app,
                "key_id": row.key_id,
                "model": row.model,
                "provider": row.provider,
                "status": row.status,
                "http_status": row.http_status,
                "error_code": row.error_code,
                "bytes_in": row.bytes_in,
                "mime": row.mime,
                "audio_seconds": row.audio_seconds,
                "input_tokens": row.input_tokens,
                "output_tokens": row.output_tokens,
                "input_chars": row.input_chars,
                "cost_usd": row.cost_usd,
                "estimated": row.estimated,
                "latency_ms": row.latency_ms,
            }));
        }
        crate::record_decision(
            &self.state,
            match status {
                "ok" => crate::dashboard::Outcome::Allowed,
                "rejected" => crate::dashboard::Outcome::Blocked,
                _ => crate::dashboard::Outcome::Failed,
            },
            self.model.as_deref().unwrap_or(""),
            self.route.name(),
            self.provider.as_deref().unwrap_or(""),
            format!("{} {}", http_status, error_code.unwrap_or(status)),
            cost_usd,
            latency_ms,
        );
        tracing::info!(
            request_id = %self.request_id,
            route = self.route.name(),
            app = self.app.as_deref().unwrap_or("-"),
            model = self.model.as_deref().unwrap_or("-"),
            provider = self.provider.as_deref().unwrap_or("-"),
            http_status,
            status,
            code = error_code.unwrap_or("-"),
            bytes_in = self.bytes_in,
            mime = self.mime.as_deref().unwrap_or("-"),
            audio_seconds = units.seconds.unwrap_or(-1.0),
            cost_usd,
            latency_ms,
            "audio request"
        );
    }

    /// Refuse before any provider traffic: row with zero cost, then the error.
    fn reject(
        &self,
        status: StatusCode,
        error_type: &str,
        code: &str,
        message: &str,
        retry_after: Option<u64>,
    ) -> Response {
        self.record(status.as_u16(), "rejected", Some(code), &Units::default(), 0.0, false);
        error_response(status, error_type, Some(code), message, &self.request_id, retry_after)
    }

    fn with_ids(&self, mut response: Response) -> Response {
        if let Ok(value) = HeaderValue::from_str(&self.request_id) {
            response.headers_mut().insert("x-request-id", value);
        }
        if let Some(provider) = &self.provider {
            if let Ok(value) = HeaderValue::from_str(provider) {
                response.headers_mut().insert("x-stoke-route", value);
            }
        }
        response
    }
}

/// Settlement for a dispatched request. `cost = Some` is a measurement;
/// `None` settles the conservative estimate (at least the hold), matching
/// the gateway's "dispatched errors retain the conservative hold" rule.
struct Billing {
    metered: bool,
    price: Option<AudioPricing>,
    estimate: f64,
    reservation: Option<crate::budget::SpendReservation>,
}

impl Billing {
    fn settle(&mut self, ctx: &Ctx, cost: Option<f64>) -> (f64, bool) {
        if !self.metered {
            return (0.0, false);
        }
        let (amount, measured) = match cost {
            Some(c) => (c, true),
            None => (self.estimate, false),
        };
        let Some(key) = ctx.api_key.as_deref() else {
            return (amount, !measured);
        };
        match crate::security::settle(&ctx.state.budget, key, self.reservation.take(), amount, measured) {
            Ok(charged) => (charged, !measured),
            Err(e) => {
                tracing::error!(request_id = %ctx.request_id, "audio settlement failed: {e}");
                (amount, !measured)
            }
        }
    }
}

// ─── Multipart (in memory, no temp files) ────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub name: String,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub data: std::ops::Range<usize>,
}

pub fn multipart_boundary(content_type: &str) -> Option<String> {
    let mut pieces = content_type.split(';');
    let mime = pieces.next()?.trim();
    if !mime.eq_ignore_ascii_case("multipart/form-data") {
        return None;
    }
    for param in pieces {
        let Some((name, value)) = param.split_once('=') else { continue };
        if name.trim().eq_ignore_ascii_case("boundary") {
            let value = value.trim().trim_matches('"');
            if (1..=70).contains(&value.len()) {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from > haystack.len() || haystack.len() - from < needle.len() {
        return None;
    }
    let last = haystack.len() - needle.len();
    let mut i = from;
    while i <= last {
        let offset = haystack[i..=last].iter().position(|b| *b == needle[0])?;
        let j = i + offset;
        if &haystack[j..j + needle.len()] == needle {
            return Some(j);
        }
        i = j + 1;
    }
    None
}

/// `form-data; name="file"; filename="a.ogg"` → params (quotes, escapes).
fn disposition_params(value: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut chars = value.chars().peekable();
    // Skip the disposition type.
    for c in chars.by_ref() {
        if c == ';' {
            break;
        }
    }
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace() || *c == ';') {
            chars.next();
        }
        let mut name = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' || c == ';' {
                break;
            }
            name.push(c);
            chars.next();
        }
        if name.is_empty() {
            break;
        }
        let mut val = String::new();
        if chars.peek() == Some(&'=') {
            chars.next();
            if chars.peek() == Some(&'"') {
                chars.next();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => {
                            if let Some(n) = chars.next() {
                                val.push(n);
                            }
                        }
                        '"' => break,
                        _ => val.push(c),
                    }
                }
            } else {
                while let Some(&c) = chars.peek() {
                    if c == ';' {
                        break;
                    }
                    val.push(c);
                    chars.next();
                }
            }
        }
        out.insert(name.trim().to_ascii_lowercase(), val.trim_end().to_string());
    }
    out
}

/// Parse a complete in-memory multipart/form-data body. Ranges index `body`.
pub fn parse_multipart(body: &[u8], boundary: &str) -> Result<Vec<Part>, &'static str> {
    let delimiter = format!("--{boundary}");
    let delimiter = delimiter.as_bytes();
    let crlf_delimiter = [b"\r\n".as_slice(), delimiter].concat();
    let mut pos = if body.starts_with(delimiter) {
        0
    } else {
        find(body, &crlf_delimiter, 0).ok_or("missing multipart boundary")? + 2
    };
    let mut parts = Vec::new();
    loop {
        let mut cur = pos + delimiter.len();
        if body.get(cur..cur + 2) == Some(b"--") {
            break;
        }
        while body.get(cur).is_some_and(|b| *b == b' ' || *b == b'\t') {
            cur += 1;
        }
        if body.get(cur..cur + 2) != Some(b"\r\n") {
            return Err("malformed multipart delimiter");
        }
        cur += 2;
        let (headers, data_start) = if body.get(cur..cur + 2) == Some(b"\r\n") {
            (&body[cur..cur], cur + 2)
        } else {
            let end = find(body, b"\r\n\r\n", cur).ok_or("unterminated part headers")?;
            (&body[cur..end], end + 4)
        };
        let data_end = find(body, &crlf_delimiter, data_start).ok_or("unterminated multipart part")?;
        let headers = String::from_utf8_lossy(headers);
        let mut name = None;
        let mut filename = None;
        let mut content_type = None;
        for line in headers.split("\r\n") {
            let Some((header, value)) = line.split_once(':') else { continue };
            let header = header.trim();
            if header.eq_ignore_ascii_case("content-disposition") {
                let params = disposition_params(value.trim());
                name = params.get("name").cloned();
                filename = params.get("filename").cloned();
            } else if header.eq_ignore_ascii_case("content-type") {
                content_type = Some(value.trim().to_string());
            }
        }
        let name = name.ok_or("multipart part without a name")?;
        parts.push(Part {
            name,
            filename,
            content_type,
            data: data_start..data_end,
        });
        if parts.len() > MAX_PARTS {
            return Err("too many multipart parts");
        }
        pos = data_end + 2;
    }
    Ok(parts)
}

fn supported_media(filename: Option<&str>, mime: Option<&str>) -> bool {
    let ext_ok = filename
        .and_then(|f| f.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .is_some_and(|ext| AUDIO_EXTENSIONS.contains(&ext.as_str()));
    let mime_ok = mime
        .map(|m| m.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .and_then(|m| m.split_once('/').map(|(t, s)| (t.to_string(), s.to_string())))
        .is_some_and(|(top, sub)| {
            let sub = sub.strip_prefix("x-").unwrap_or(&sub).to_string();
            (top == "audio"
                && (AUDIO_EXTENSIONS.contains(&sub.as_str())
                    || matches!(sub.as_str(), "wave" | "vnd.wave")))
                || (top == "video" && matches!(sub.as_str(), "mp4" | "webm" | "mpeg"))
        });
    ext_ok || mime_ok
}

// ─── Body reading with a hard byte limit ─────────────────────────────────

enum ReadError {
    TooLarge,
    Broken,
}

/// Read the whole body into memory, refusing past `limit` bytes. Nothing is
/// spilled to disk; the counter covers chunked bodies without Content-Length.
async fn read_limited(body: Body, limit: u64, hint: Option<u64>) -> Result<Bytes, ReadError> {
    let mut stream = body.into_data_stream();
    let mut out: Vec<u8> = Vec::with_capacity(hint.unwrap_or(0).min(limit) as usize);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| ReadError::Broken)?;
        if out.len() as u64 + chunk.len() as u64 > limit {
            return Err(ReadError::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(out))
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
}

// ─── Model resolution and provider selection ─────────────────────────────

const AUDIO_PROVIDER_TYPES: &[&str] = &["openai", "openai_compatible", "stoke"];

enum Resolution<'a> {
    Ok {
        model: String,
        candidates: Vec<&'a ProviderConfig>,
    },
    NotAllowed,
    Unknown,
    NoProvider,
}

/// Alias → allowlist → providers that explicitly list the model. Unknown
/// models never fall back to "the first provider": nothing is sent upstream
/// for a model the operator did not configure.
fn resolve<'a>(
    config: &'a crate::Config,
    route: Route,
    api_key: &str,
    requested: &str,
    exclude_stoke: bool,
) -> Resolution<'a> {
    let app = config
        .key_policy(api_key)
        .and_then(|p| p.app)
        .and_then(|name| config.app(&name));
    let model = match &app {
        Some(app) => {
            let (aliases, allowed) = match route {
                Route::Transcriptions => (&app.transcription_aliases, &app.transcriptions),
                Route::Speech => (&app.speech_aliases, &app.speech),
            };
            let model = aliases.get(requested).cloned().unwrap_or_else(|| requested.to_string());
            if !allowed.contains(&model) {
                return Resolution::NotAllowed;
            }
            model
        }
        None => requested.to_string(),
    };
    let listed: Vec<&ProviderConfig> = config
        .providers
        .iter()
        .filter(|p| AUDIO_PROVIDER_TYPES.contains(&p.r#type.as_str()))
        .filter(|p| p.models.contains(&model))
        .collect();
    if listed.is_empty() {
        return Resolution::Unknown;
    }
    let allowed_tiers = match route {
        Route::Transcriptions => &config.audio.transcriptions.allowed_tiers,
        Route::Speech => &config.audio.speech.allowed_tiers,
    };
    let candidates: Vec<&ProviderConfig> = listed
        .into_iter()
        .filter(|p| !(exclude_stoke && p.r#type == "stoke"))
        .filter(|p| allowed_tiers.is_empty() || allowed_tiers.contains(&p.tier))
        .collect();
    if candidates.is_empty() {
        return Resolution::NoProvider;
    }
    Resolution::Ok { model, candidates }
}

fn upstream_url(provider: &ProviderConfig, route: Route) -> String {
    let base = provider.base_url.trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{base}{}", route.upstream_path())
    } else {
        format!("{base}/v1{}", route.upstream_path())
    }
}

fn hop(headers: &HeaderMap) -> u32 {
    headers
        .get("x-stoke-hop")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<u32>().ok())
        .map(|v| v.min(16))
        .unwrap_or(0)
}

/// The upstream request. Only the provider credential, the body's own
/// content type and the federation hop travel; no client header is copied,
/// so the Stoke key can never reach a provider.
fn build_request(
    provider: &ProviderConfig,
    route: Route,
    content_type: &str,
    body: Bytes,
    hop: u32,
) -> reqwest::RequestBuilder {
    let mut request = crate::router::SHARED_CLIENT
        .post(upstream_url(provider, route))
        .header(CONTENT_TYPE, content_type)
        .header("x-stoke-hop", hop.saturating_add(1).to_string())
        .body(body);
    let key = provider.resolve_api_key();
    if !key.is_empty() {
        request = request.bearer_auth(key);
    }
    request
}

enum DispatchError {
    /// Every candidate refused the connection: no request byte left Stoke.
    Unreachable,
    Timeout,
    Failed,
}

/// Try candidates in order. Failover happens only on a connect failure, i.e.
/// before any byte of the request was sent upstream; anything after that is
/// final (a retry could bill the audio twice).
async fn dispatch<'a>(
    candidates: &[&'a ProviderConfig],
    route: Route,
    content_type: &str,
    body: &Bytes,
    hop: u32,
    total_timeout: Option<Duration>,
    first_byte_timeout: Option<Duration>,
) -> Result<(&'a ProviderConfig, reqwest::Response), (Option<&'a ProviderConfig>, DispatchError)> {
    for provider in candidates {
        let mut request = build_request(provider, route, content_type, body.clone(), hop);
        if let Some(total) = total_timeout {
            request = request.timeout(total);
        }
        let sent = match first_byte_timeout {
            Some(limit) => match tokio::time::timeout(limit, request.send()).await {
                Ok(result) => result,
                Err(_) => return Err((Some(*provider), DispatchError::Timeout)),
            },
            None => request.send().await,
        };
        match sent {
            Ok(response) => return Ok((*provider, response)),
            Err(e) if e.is_connect() => {
                tracing::warn!(provider = %provider.name, route = route.name(), "audio provider unreachable; trying next candidate");
                continue;
            }
            Err(e) if e.is_timeout() => return Err((Some(*provider), DispatchError::Timeout)),
            Err(_) => return Err((Some(*provider), DispatchError::Failed)),
        }
    }
    Err((None, DispatchError::Unreachable))
}

/// Provider error → OpenAI error with the provider's `type`/`code` (only when
/// they look like identifiers) and a generic message. The provider's message
/// can quote user content and is dropped unread.
fn provider_error_codes(body: &[u8]) -> (Option<String>, Option<String>) {
    let ident = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 64
                    && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
            })
            .map(str::to_string)
    };
    match serde_json::from_slice::<Value>(body) {
        Ok(v) => {
            let error = v.get("error").unwrap_or(&v);
            (ident(error.get("type")), ident(error.get("code")))
        }
        Err(_) => (None, None),
    }
}

async fn read_capped(response: reqwest::Response, cap: usize) -> Result<Vec<u8>, reqwest::Error> {
    let mut stream = response.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let room = cap.saturating_sub(out.len());
        out.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if out.len() >= cap {
            break;
        }
    }
    Ok(out)
}

fn retry_after_secs(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// Map a non-2xx provider response. 4xx keeps its status and the provider's
/// type/code; 5xx becomes 502 upstream_error.
async fn upstream_failure(
    ctx: &Ctx,
    billing: &mut Billing,
    response: reqwest::Response,
) -> Response {
    let status = response.status();
    let retry = retry_after_secs(response.headers());
    let body = read_capped(response, MAX_ERROR_BODY).await.unwrap_or_default();
    let (error_type, code) = provider_error_codes(&body);
    drop(body);
    let (cost, estimated) = billing.settle(ctx, None);
    if status.is_client_error() {
        let code_label = code.clone().unwrap_or_else(|| format!("provider_{}", status.as_u16()));
        ctx.record(status.as_u16(), "provider_error", Some(&code_label), &Units::default(), cost, estimated);
        let out_status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let response = error_response(
            out_status,
            error_type.as_deref().unwrap_or("invalid_request_error"),
            code.as_deref(),
            "The upstream provider rejected the request.",
            &ctx.request_id,
            retry.filter(|_| status.as_u16() == 429),
        );
        ctx.with_ids(response)
    } else {
        ctx.record(502, "upstream_error", Some("upstream_error"), &Units::default(), cost, estimated);
        let response = error_response(
            StatusCode::BAD_GATEWAY,
            "upstream_error",
            Some("upstream_error"),
            "The upstream provider failed.",
            &ctx.request_id,
            None,
        );
        ctx.with_ids(response)
    }
}

fn dispatch_failure(ctx: &Ctx, billing: &mut Billing, error: DispatchError) -> Response {
    match error {
        DispatchError::Unreachable => {
            // Nothing was sent: settle a measured zero so the hold is released.
            let (cost, estimated) = billing.settle(ctx, Some(0.0));
            ctx.record(503, "upstream_error", Some("no_provider_available"), &Units::default(), cost, estimated);
            ctx.with_ids(error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "upstream_error",
                Some("no_provider_available"),
                "No provider is available for this model.",
                &ctx.request_id,
                None,
            ))
        }
        DispatchError::Timeout => {
            let (cost, estimated) = billing.settle(ctx, None);
            ctx.record(504, "upstream_timeout", Some("upstream_timeout"), &Units::default(), cost, estimated);
            ctx.with_ids(error_response(
                StatusCode::GATEWAY_TIMEOUT,
                "upstream_error",
                Some("upstream_timeout"),
                "The upstream provider timed out.",
                &ctx.request_id,
                None,
            ))
        }
        DispatchError::Failed => {
            let (cost, estimated) = billing.settle(ctx, None);
            ctx.record(502, "upstream_error", Some("upstream_error"), &Units::default(), cost, estimated);
            ctx.with_ids(error_response(
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                Some("upstream_error"),
                "The upstream provider failed.",
                &ctx.request_id,
                None,
            ))
        }
    }
}

// ─── Shared admission (limits, pricing, budget) ──────────────────────────

fn utc_day_start() -> (i64, u64) {
    let now = chrono::Utc::now().timestamp();
    let start = now - now.rem_euclid(86_400);
    (start, (start + 86_400 - now).max(1) as u64)
}

struct Admitted {
    slot: InflightSlot,
}

/// Concurrency, app/key request rate, key budget state, and audio
/// seconds/day. Runs before any provider traffic.
async fn admit(ctx: &Ctx, api_key: &str) -> Result<Admitted, Response> {
    let state = &ctx.state;
    let policy = state.config.key_policy(api_key);
    let policy = policy.as_ref();
    let app_config = ctx.app.as_deref().and_then(|name| state.config.app(name).map(|a| (name, a)));
    let app = app_config.as_ref().map(|(name, a)| (*name, a));

    let mut limits = vec![(format!("key:{}", ctx.key_id), policy.map_or(0, |p| p.max_concurrent))];
    if let Some((name, app)) = app {
        limits.push((format!("app:{name}"), app.max_concurrent));
    }
    let Some(slot) = state.audio.try_acquire(&limits) else {
        return Err(ctx.reject(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "rate_limited",
            "Too many concurrent requests.",
            Some(1),
        ));
    };
    if let Some((name, app)) = app {
        if !state.audio.app_rate_ok(name, app.rate_limit_rpm) {
            return Err(ctx.reject(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "rate_limited",
                "Rate limit exceeded.",
                Some(60),
            ));
        }
    }
    // Key budget state and durable per-key RPM. No prompt hash: audio is
    // never hashed for loop detection.
    if let Err(reason) = state.budget.check(api_key).await {
        let (code, retry) = if reason.starts_with("Budget exceeded") {
            ("budget_exceeded", 3600)
        } else {
            ("rate_limited", 60)
        };
        return Err(ctx.reject(
            StatusCode::TOO_MANY_REQUESTS,
            if code == "budget_exceeded" { "insufficient_quota" } else { "rate_limit_error" },
            code,
            if code == "budget_exceeded" { "Budget exceeded for this key." } else { "Rate limit exceeded." },
            Some(retry),
        ));
    }
    let key_seconds = policy.map_or(0.0, |p| p.audio_seconds_per_day);
    let app_seconds = app.map_or(0.0, |(_, a)| a.audio_seconds_per_day);
    if key_seconds > 0.0 || app_seconds > 0.0 {
        let (since, retry) = utc_day_start();
        let ledger = state.budget.ledger();
        let used = |key_id: Option<&str>, app: Option<&str>| -> Result<f64, String> {
            match ledger {
                Some(l) => l.audio_seconds_since(key_id, app, since),
                None => Ok(0.0),
            }
        };
        let over = (key_seconds > 0.0
            && used(Some(&ctx.key_id), None).map_or(true, |s| s >= key_seconds))
            || (app_seconds > 0.0
                && used(None, app.map(|(n, _)| n)).map_or(true, |s| s >= app_seconds));
        if over {
            return Err(ctx.reject(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "rate_limited",
                "Daily audio limit reached.",
                Some(retry),
            ));
        }
    }
    Ok(Admitted { slot })
}

/// Pricing gate (`unpriced = "refuse"`) and the budget hold. The hold is
/// sized for the dearest candidate tier; it is released or settled exactly
/// once by `Billing`.
fn price_and_hold(
    ctx: &Ctx,
    api_key: &str,
    model: &str,
    candidates: &[&ProviderConfig],
    estimate: impl Fn(Option<&AudioPricing>) -> f64,
) -> Result<(Billing, Vec<ProviderConfig>), Response> {
    let state = &ctx.state;
    let price = audio_price(&state.config, model);
    let refuse = crate::cost::Unpriced::parse(&state.config.pricing.unpriced)
        == crate::cost::Unpriced::Refuse;
    // Unpriced models may only run on owned hardware unless the operator
    // opted out of metering; drop metered candidates that cannot be priced.
    let admitted: Vec<ProviderConfig> = candidates
        .iter()
        .filter(|p| price.is_some() || crate::cost::is_free_tier(&p.tier) || !refuse)
        .map(|p| (*p).clone())
        .collect();
    if admitted.is_empty() {
        return Err(ctx.reject(
            StatusCode::FORBIDDEN,
            "permission_error",
            "model_not_priced",
            "This model has no configured price, so its spend cannot be metered.",
            None,
        ));
    }
    let metered = price.is_some() || admitted.iter().any(|p| !crate::cost::is_free_tier(&p.tier));
    let estimate = if metered { estimate(price.as_ref()) } else { 0.0 };
    let reservation = if metered {
        match state.budget.try_reserve(api_key, estimate) {
            Ok(r) => r,
            Err(_) => {
                return Err(ctx.reject(
                    StatusCode::TOO_MANY_REQUESTS,
                    "insufficient_quota",
                    "budget_exceeded",
                    "Budget exceeded for this key.",
                    Some(3600),
                ))
            }
        }
    } else {
        None
    };
    Ok((
        Billing {
            metered,
            price,
            estimate,
            reservation,
        },
        admitted,
    ))
}

// ─── Usage tap for SSE streams ───────────────────────────────────────────

/// Watches SSE bytes go by and keeps only the last `usage` object seen. It
/// holds at most one partial line, never the stream.
#[derive(Default)]
struct UsageTap {
    partial: Vec<u8>,
    usage: Option<Value>,
}

impl UsageTap {
    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if b == b'\n' {
                let line = std::mem::take(&mut self.partial);
                self.line(&line);
            } else if self.partial.len() < MAX_PARTIAL_LINE {
                self.partial.push(b);
            }
        }
    }

    fn line(&mut self, line: &[u8]) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(data) = line.strip_prefix(b"data:") else { return };
        if find(data, b"\"usage\"", 0).is_none() {
            return;
        }
        if let Ok(value) = serde_json::from_slice::<Value>(data) {
            if let Some(usage) = value.get("usage").filter(|u| u.is_object()) {
                self.usage = Some(usage.clone());
            }
        }
    }
}

/// Owns everything a streamed response must finish: usage tap, billing,
/// concurrency slot, and the ledger row. Runs on drop — end of stream or
/// client disconnect.
struct StreamFinish {
    ctx: Ctx,
    billing: Billing,
    tap: Option<UsageTap>,
    base_units: Units,
    http_status: u16,
    errored: bool,
    _slot: InflightSlot,
}

impl Drop for StreamFinish {
    fn drop(&mut self) {
        let mut units = self.base_units.clone();
        if let Some(usage) = self.tap.as_ref().and_then(|t| t.usage.as_ref()) {
            units.merge_usage(usage);
        }
        let cost = if self.billing.metered {
            measured_cost(self.ctx.route, self.billing.price.as_ref(), &units)
        } else {
            Some(0.0)
        };
        let (cost, estimated) = self.billing.settle(&self.ctx, cost);
        let status = if self.errored { "stream_error" } else { "ok" };
        self.ctx.record(self.http_status, status, None, &units, cost, estimated);
    }
}

fn is_event_stream(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("text/event-stream"))
}

/// Pass the provider body through as it arrives, with the provider's
/// Content-Type, finishing metering when the stream ends.
fn stream_response(
    response: reqwest::Response,
    mut finish: StreamFinish,
) -> Response {
    let status = StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::OK);
    let content_type = response.headers().get(CONTENT_TYPE).cloned();
    if is_event_stream(response.headers()) {
        finish.tap = Some(UsageTap::default());
    }
    let request_id = finish.ctx.request_id.clone();
    let provider = finish.ctx.provider.clone();
    let mut finish = Some(finish);
    let stream = response.bytes_stream().map(move |chunk| {
        let mut ended = false;
        if let Some(f) = finish.as_mut() {
            match &chunk {
                Ok(bytes) => {
                    if let Some(tap) = f.tap.as_mut() {
                        tap.feed(bytes);
                    }
                }
                Err(_) => {
                    f.errored = true;
                    ended = true;
                }
            }
        }
        if ended {
            // Finish now: the stream is over for the client.
            finish = None;
        }
        chunk
    });
    let mut builder = Response::builder().status(status);
    if let Some(ct) = content_type {
        builder = builder.header(CONTENT_TYPE, ct);
    }
    builder = builder.header("x-request-id", request_id);
    if let Some(provider) = provider {
        if let Ok(value) = HeaderValue::from_str(&provider) {
            builder = builder.header("x-stoke-route", value);
        }
    }
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// ─── /v1/audio/transcriptions ────────────────────────────────────────────

/// Duration of an SRT/VTT transcript: the latest cue end time.
fn subtitle_duration(text: &str) -> Option<f64> {
    let parse = |ts: &str| -> Option<f64> {
        let ts = ts.trim().replace(',', ".");
        let fields: Vec<&str> = ts.split(':').collect();
        let (h, m, s) = match fields.as_slice() {
            [h, m, s] => (h.parse::<f64>().ok()?, m.parse::<f64>().ok()?, s.parse::<f64>().ok()?),
            [m, s] => (0.0, m.parse::<f64>().ok()?, s.parse::<f64>().ok()?),
            _ => return None,
        };
        Some(h * 3600.0 + m * 60.0 + s)
    };
    text.lines()
        .filter_map(|line| line.split_once("-->"))
        .filter_map(|(_, end)| end.split_whitespace().next().and_then(parse))
        .fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |a| a.max(v))))
}

pub async fn transcriptions(State(state): State<AppState>, request: Request) -> Response {
    let mut ctx = Ctx::new(state.clone(), Route::Transcriptions);
    let route_cfg = state.config.audio.transcriptions.clone();
    let (parts, body) = request.into_parts();
    let headers = parts.headers;

    let Some(api_key) = state.auth.validate_gateway_headers(&headers) else {
        return ctx.reject(StatusCode::UNAUTHORIZED, "authentication_error", "invalid_api_key", "Invalid or missing API key.", None);
    };
    ctx.set_key(&api_key);
    if !state.config.key_allows_scope(&api_key, Route::Transcriptions.scope()) {
        return ctx.reject(StatusCode::FORBIDDEN, "permission_error", "insufficient_scope", "This key is not allowed to use this endpoint.", None);
    }
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let Some(boundary) = multipart_boundary(&content_type) else {
        return ctx.reject(StatusCode::BAD_REQUEST, "invalid_request_error", "invalid_request", "Expected a multipart/form-data body.", None);
    };
    let declared = content_length(&headers);
    if declared.is_some_and(|n| n > route_cfg.max_upload_bytes) {
        ctx.bytes_in = declared.unwrap_or(0);
        return ctx.reject(StatusCode::PAYLOAD_TOO_LARGE, "invalid_request_error", "file_too_large", "The upload exceeds the size limit.", None);
    }
    let body = match read_limited(body, route_cfg.max_upload_bytes, declared).await {
        Ok(body) => body,
        Err(ReadError::TooLarge) => {
            return ctx.reject(StatusCode::PAYLOAD_TOO_LARGE, "invalid_request_error", "file_too_large", "The upload exceeds the size limit.", None)
        }
        Err(ReadError::Broken) => {
            return ctx.reject(StatusCode::BAD_REQUEST, "invalid_request_error", "invalid_request", "The request body could not be read.", None)
        }
    };
    ctx.bytes_in = body.len() as u64;
    let parts = match parse_multipart(&body, &boundary) {
        Ok(parts) => parts,
        Err(_) => {
            return ctx.reject(StatusCode::BAD_REQUEST, "invalid_request_error", "invalid_request", "Malformed multipart body.", None)
        }
    };
    let files: Vec<&Part> = parts.iter().filter(|p| p.name == "file").collect();
    let models: Vec<&Part> = parts.iter().filter(|p| p.name == "model").collect();
    let (file, model_part) = match (files.as_slice(), models.as_slice()) {
        ([file], [model]) if !file.data.is_empty() => (*file, *model),
        _ => {
            return ctx.reject(StatusCode::BAD_REQUEST, "invalid_request_error", "invalid_request", "Exactly one non-empty 'file' and one 'model' field are required.", None)
        }
    };
    ctx.mime = file
        .content_type
        .as_deref()
        .map(|m| m.split(';').next().unwrap_or("").trim().chars().take(100).collect());
    let requested = match std::str::from_utf8(&body[model_part.data.clone()]) {
        Ok(m) if !m.trim().is_empty() && m.len() <= 256 => m.trim().to_string(),
        _ => {
            return ctx.reject(StatusCode::BAD_REQUEST, "invalid_request_error", "invalid_request", "Invalid 'model' field.", None)
        }
    };
    ctx.model = Some(requested.clone());
    let hop = hop(&headers);
    let (model, candidates) = match resolve(&state.config, Route::Transcriptions, &api_key, &requested, hop >= 1) {
        Resolution::Ok { model, candidates } => (model, candidates),
        Resolution::NotAllowed => {
            return ctx.reject(StatusCode::FORBIDDEN, "permission_error", "model_not_allowed", "This model is not allowed for this key.", None)
        }
        Resolution::Unknown => {
            return ctx.reject(StatusCode::BAD_REQUEST, "invalid_request_error", "model_not_found", "Unknown model.", None)
        }
        Resolution::NoProvider => {
            return ctx.reject(StatusCode::SERVICE_UNAVAILABLE, "upstream_error", "no_provider_available", "No provider is available for this model.", None)
        }
    };
    ctx.model = Some(model.clone());
    if !supported_media(file.filename.as_deref(), file.content_type.as_deref()) {
        return ctx.reject(StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid_request_error", "unsupported_media_type", "Unsupported audio format.", None);
    }
    let field = |name: &str| {
        parts
            .iter()
            .find(|p| p.name == name)
            .and_then(|p| std::str::from_utf8(&body[p.data.clone()]).ok())
            .map(|s| s.trim().to_ascii_lowercase())
    };
    let response_format = field("response_format");
    let prompt_bytes = parts
        .iter()
        .find(|p| p.name == "prompt")
        .map_or(0, |p| p.data.len() as u64);
    let file_bytes = file.data.len() as u64;

    let admitted = match admit(&ctx, &api_key).await {
        Ok(a) => a,
        Err(response) => return response,
    };
    let (mut billing, providers) = match price_and_hold(&ctx, &api_key, &model, &candidates, |price| {
        transcription_hold(price, &route_cfg, file_bytes, prompt_bytes).0
    }) {
        Ok(v) => v,
        Err(response) => return response,
    };
    let provider_refs: Vec<&ProviderConfig> = providers.iter().collect();

    // Forward the original bytes; rewrite only the model part for an alias.
    let forward = if model == requested {
        body.clone()
    } else {
        let range = model_part.data.clone();
        let mut out = Vec::with_capacity(body.len() + model.len());
        out.extend_from_slice(&body[..range.start]);
        out.extend_from_slice(model.as_bytes());
        out.extend_from_slice(&body[range.end..]);
        Bytes::from(out)
    };
    drop(parts);
    drop(body);

    crate::security::dispatch(&mut billing.reservation);
    let sent = dispatch(
        &provider_refs,
        Route::Transcriptions,
        &content_type,
        &forward,
        hop,
        Some(Duration::from_secs(route_cfg.timeout_secs)),
        None,
    )
    .await;
    drop(forward);
    let (provider, response) = match sent {
        Ok(v) => v,
        Err((provider, error)) => {
            ctx.provider = provider.map(|p| p.name.clone());
            return dispatch_failure(&ctx, &mut billing, error);
        }
    };
    ctx.provider = Some(provider.name.clone());
    if !response.status().is_success() {
        return upstream_failure(&ctx, &mut billing, response).await;
    }
    if is_event_stream(response.headers()) {
        let finish = StreamFinish {
            ctx,
            billing,
            tap: None,
            base_units: Units::default(),
            http_status: response.status().as_u16(),
            errored: false,
            _slot: admitted.slot,
        };
        return stream_response(response, finish);
    }

    let status = response.status();
    let upstream_type = response.headers().get(CONTENT_TYPE).cloned();
    let bytes = match response.bytes().await {
        Ok(b) => b,
        Err(e) => {
            let error = if e.is_timeout() { DispatchError::Timeout } else { DispatchError::Failed };
            return dispatch_failure(&ctx, &mut billing, error);
        }
    };
    let ct = upstream_type
        .as_ref()
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut units = Units::default();
    if ct.contains("json") {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(v) => {
                if let Some(usage) = v.get("usage") {
                    units.merge_usage(usage);
                }
                if units.seconds.is_none() {
                    units.seconds = v.get("duration").and_then(Value::as_f64).filter(|d| d.is_finite() && *d >= 0.0);
                }
            }
            Err(_) => {
                let (cost, estimated) = billing.settle(&ctx, None);
                ctx.record(502, "upstream_error", Some("bad_upstream_format"), &units, cost, estimated);
                return ctx.with_ids(error_response(
                    StatusCode::BAD_GATEWAY,
                    "upstream_error",
                    Some("upstream_error"),
                    "The upstream provider returned an invalid response.",
                    &ctx.request_id,
                    None,
                ));
            }
        }
    } else if matches!(response_format.as_deref(), Some("srt" | "vtt")) || ct.contains("vtt") || ct.contains("srt") {
        units.seconds = std::str::from_utf8(&bytes).ok().and_then(subtitle_duration);
    }
    let cost = if billing.metered {
        measured_cost(Route::Transcriptions, billing.price.as_ref(), &units)
    } else {
        Some(0.0)
    };
    let (cost, estimated) = billing.settle(&ctx, cost);
    ctx.record(status.as_u16(), "ok", None, &units, cost, estimated);
    drop(admitted);

    let mut output = Response::builder().status(StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK));
    if let Some(ct) = upstream_type {
        output = output.header(CONTENT_TYPE, ct);
    }
    let output = output
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    ctx.with_ids(output)
}

// ─── /v1/audio/speech ────────────────────────────────────────────────────

pub async fn speech(State(state): State<AppState>, request: Request) -> Response {
    let mut ctx = Ctx::new(state.clone(), Route::Speech);
    let route_cfg = state.config.audio.speech.clone();
    let (parts, body) = request.into_parts();
    let headers = parts.headers;

    let Some(api_key) = state.auth.validate_gateway_headers(&headers) else {
        return ctx.reject(StatusCode::UNAUTHORIZED, "authentication_error", "invalid_api_key", "Invalid or missing API key.", None);
    };
    ctx.set_key(&api_key);
    if !state.config.key_allows_scope(&api_key, Route::Speech.scope()) {
        return ctx.reject(StatusCode::FORBIDDEN, "permission_error", "insufficient_scope", "This key is not allowed to use this endpoint.", None);
    }
    let declared = content_length(&headers);
    if declared.is_some_and(|n| n > route_cfg.max_body_bytes) {
        ctx.bytes_in = declared.unwrap_or(0);
        return ctx.reject(StatusCode::PAYLOAD_TOO_LARGE, "invalid_request_error", "request_too_large", "The request body exceeds the size limit.", None);
    }
    let body = match read_limited(body, route_cfg.max_body_bytes, declared).await {
        Ok(body) => body,
        Err(ReadError::TooLarge) => {
            return ctx.reject(StatusCode::PAYLOAD_TOO_LARGE, "invalid_request_error", "request_too_large", "The request body exceeds the size limit.", None)
        }
        Err(ReadError::Broken) => {
            return ctx.reject(StatusCode::BAD_REQUEST, "invalid_request_error", "invalid_request", "The request body could not be read.", None)
        }
    };
    ctx.bytes_in = body.len() as u64;
    let mut json: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return ctx.reject(StatusCode::BAD_REQUEST, "invalid_request_error", "invalid_request", "Expected a JSON object.", None),
    };
    let requested = match json.get("model").and_then(Value::as_str) {
        Some(m) if !m.trim().is_empty() && m.len() <= 256 => m.trim().to_string(),
        _ => return ctx.reject(StatusCode::BAD_REQUEST, "invalid_request_error", "invalid_request", "A 'model' field is required.", None),
    };
    ctx.model = Some(requested.clone());
    let input_chars = match json.get("input").and_then(Value::as_str) {
        Some(input) => input.chars().count() as u64,
        None => return ctx.reject(StatusCode::BAD_REQUEST, "invalid_request_error", "invalid_request", "An 'input' string is required.", None),
    };
    ctx.input_chars = Some(input_chars);
    if input_chars > route_cfg.max_input_chars {
        return ctx.reject(StatusCode::BAD_REQUEST, "invalid_request_error", "input_too_long", "The input exceeds the configured length limit.", None);
    }
    let instruction_chars = json
        .get("instructions")
        .and_then(Value::as_str)
        .map_or(0, |s| s.chars().count() as u64);
    let hop = hop(&headers);
    let (model, candidates) = match resolve(&state.config, Route::Speech, &api_key, &requested, hop >= 1) {
        Resolution::Ok { model, candidates } => (model, candidates),
        Resolution::NotAllowed => {
            return ctx.reject(StatusCode::FORBIDDEN, "permission_error", "model_not_allowed", "This model is not allowed for this key.", None)
        }
        Resolution::Unknown => return ctx.reject(StatusCode::BAD_REQUEST, "invalid_request_error", "model_not_found", "Unknown model.", None),
        Resolution::NoProvider => {
            return ctx.reject(StatusCode::SERVICE_UNAVAILABLE, "upstream_error", "no_provider_available", "No provider is available for this model.", None)
        }
    };
    ctx.model = Some(model.clone());

    let admitted = match admit(&ctx, &api_key).await {
        Ok(a) => a,
        Err(response) => return response,
    };
    let (mut billing, providers) = match price_and_hold(&ctx, &api_key, &model, &candidates, |price| {
        speech_hold(price, &route_cfg, input_chars, instruction_chars)
    }) {
        Ok(v) => v,
        Err(response) => return response,
    };
    let provider_refs: Vec<&ProviderConfig> = providers.iter().collect();
    let forward = if model == requested {
        body.clone()
    } else {
        json["model"] = Value::String(model.clone());
        match serde_json::to_vec(&json) {
            Ok(v) => Bytes::from(v),
            Err(_) => return ctx.reject(StatusCode::BAD_REQUEST, "invalid_request_error", "invalid_request", "Invalid request.", None),
        }
    };
    drop(json);
    drop(body);

    crate::security::dispatch(&mut billing.reservation);
    let sent = dispatch(
        &provider_refs,
        Route::Speech,
        "application/json",
        &forward,
        hop,
        None,
        Some(Duration::from_secs(route_cfg.first_byte_timeout_secs)),
    )
    .await;
    drop(forward);
    let (provider, response) = match sent {
        Ok(v) => v,
        Err((provider, error)) => {
            ctx.provider = provider.map(|p| p.name.clone());
            return dispatch_failure(&ctx, &mut billing, error);
        }
    };
    ctx.provider = Some(provider.name.clone());
    if !response.status().is_success() {
        return upstream_failure(&ctx, &mut billing, response).await;
    }
    let finish = StreamFinish {
        ctx,
        billing,
        tap: None,
        base_units: Units {
            chars: Some(input_chars),
            ..Units::default()
        },
        http_status: response.status().as_u16(),
        errored: false,
        _slot: admitted.slot,
    };
    stream_response(response, finish)
}

#[cfg(test)]
mod tests;
