//! End-to-end tests for the audio routes against an in-process mock
//! provider. The gateway router is the real one (auth middleware + handlers),
//! served on a loopback socket and driven with a real HTTP client.

use super::*;
use axum::{extract::DefaultBodyLimit, routing::post, Router};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};

const PHRASE: &str = "PRIVATE-TRANSCRIPT-PHRASE-7f3a";
const MARKER: &[u8] = b"AUDIO-MARKER-91c2";
const BOUNDARY: &str = "----stoke-test-boundary-5e1";

#[derive(Clone, Default)]
struct MockState {
    hits: Arc<AtomicUsize>,
    last: Arc<Mutex<Option<(HeaderMap, Vec<u8>, String)>>>,
    /// Text-endpoint traffic (path, model, upstream Authorization), kept
    /// apart from `hits` so audio assertions count audio requests only.
    text: Arc<Mutex<Vec<(String, String, String)>>>,
}

/// Minimal upstream for the real text handlers: Chat Completions, Responses
/// and Anthropic Messages, each answering with usage so metering settles.
async fn mock_text(
    State(m): State<MockState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let model = body["model"].as_str().unwrap_or_default().to_string();
    let auth = headers
        .get("authorization")
        .or_else(|| headers.get("x-api-key"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    m.text.lock().unwrap().push((uri.path().to_string(), model.clone(), auth));
    let reply = if uri.path().ends_with("/responses") {
        json!({"id": "resp_mock", "object": "response", "status": "completed", "model": model,
            "output": [{"type": "message", "id": "msg_mock", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": "text-ok", "annotations": []}]}],
            "usage": {"input_tokens": 5, "output_tokens": 2, "total_tokens": 7}})
    } else if uri.path().ends_with("/messages") {
        json!({"id": "msg_mock", "type": "message", "role": "assistant", "model": model,
            "content": [{"type": "text", "text": "text-ok"}], "stop_reason": "end_turn",
            "stop_sequence": null, "usage": {"input_tokens": 5, "output_tokens": 2}})
    } else {
        json!({"id": "chatcmpl-mock", "object": "chat.completion", "created": 0, "model": model,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "text-ok"},
                "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}})
    };
    axum::Json(reply).into_response()
}

async fn mock_handler(
    State(m): State<MockState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    m.hits.fetch_add(1, Ordering::SeqCst);
    *m.last.lock().unwrap() = Some((headers, body.to_vec(), uri.path().to_string()));
    let has = |needle: &[u8]| find(&body, needle, 0).is_some();
    if has(b"m-slow") {
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    if has(b"m-400") {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": {"type": "invalid_request_error", "code": "unsupported_format",
                "message": format!("the provider quoted user content: {PHRASE}")}})),
        )
            .into_response();
    }
    if has(b"m-500") {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("boom {PHRASE}")).into_response();
    }
    if has(b"m-badjson") {
        return ([(CONTENT_TYPE, "application/json")], "not json at all").into_response();
    }
    if uri.path().ends_with("/audio/speech") {
        let chunks = vec![b"ID3-chunk-1".to_vec(), b"-chunk-2".to_vec(), b"-chunk-3".to_vec()];
        let stream = futures_util::stream::iter(chunks).then(|c| async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            Ok::<_, Infallible>(Bytes::from(c))
        });
        return Response::builder()
            .header(CONTENT_TYPE, "audio/mpeg")
            .body(Body::from_stream(stream))
            .unwrap();
    }
    if has(b"m-stream") {
        let events = vec![
            "event: transcript.text.delta\ndata: {\"type\":\"transcript.text.delta\",\"delta\":\"one \"}\n\n".to_string(),
            "event: transcript.text.delta\ndata: {\"type\":\"transcript.text.delta\",\"delta\":\"two \"}\n\n".to_string(),
            format!("event: transcript.text.done\ndata: {{\"type\":\"transcript.text.done\",\"text\":\"one two {PHRASE}\",\"usage\":{{\"type\":\"tokens\",\"input_tokens\":120,\"input_token_details\":{{\"audio_tokens\":100,\"text_tokens\":20}},\"output_tokens\":7}}}}\n\n"),
        ];
        let stream = futures_util::stream::iter(events).then(|e| async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok::<_, Infallible>(Bytes::from(e))
        });
        return Response::builder()
            .header(CONTENT_TYPE, "text/event-stream")
            .body(Body::from_stream(stream))
            .unwrap();
    }
    (
        [(CONTENT_TYPE, "application/json")],
        json!({"text": format!("hello {PHRASE}"), "usage": {"type": "tokens", "input_tokens": 100,
            "input_token_details": {"audio_tokens": 90, "text_tokens": 10}, "output_tokens": 20}})
        .to_string(),
    )
        .into_response()
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn mock() -> (String, MockState) {
    let state = MockState::default();
    let app = Router::new()
        .route("/v1/audio/transcriptions", post(mock_handler))
        .route("/v1/audio/speech", post(mock_handler))
        .route("/v1/chat/completions", post(mock_text))
        .route("/v1/responses", post(mock_text))
        .route("/v1/messages", post(mock_text))
        .layer(DefaultBodyLimit::disable())
        .with_state(state.clone());
    (serve(app).await, state)
}

/// A free loopback port with nothing listening (connect is refused).
fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn config_toml(provider_url: &str, app_extra: &str, extra: &str) -> String {
    let dead = closed_port();
    format!(
        r#"
[server]

[[providers]]
name = "dead"
type = "openai"
base_url = "http://127.0.0.1:{dead}"
api_key = "dead-provider-key"
tier = "cloud"
models = ["m-failover"]

[[providers]]
name = "mock"
type = "openai"
base_url = "{provider_url}"
api_key = "provider-secret"
tier = "cloud"
models = ["m-ok", "m-400", "m-500", "m-slow", "m-stream", "m-badjson", "m-failover", "m-unpriced", "tts-model", "m-other"]

# Text models for the real chat/responses/messages handlers. Owned-hardware
# tier, so the process-wide pricer (unset in unit tests) is not consulted.
[[providers]]
name = "mock-text"
type = "openai_compatible"
base_url = "{provider_url}/v1"
api_key = "text-provider-secret"
tier = "local"
models = ["chat-model", "chat-model-b"]

[pricing.audio."m-ok"]
audio_input_per_1m = 6.0
input_per_1m = 2.5
output_per_1m = 10.0
per_minute = 0.006

[pricing.audio."m-400"]
per_minute = 0.006
[pricing.audio."m-500"]
per_minute = 0.006
[pricing.audio."m-slow"]
per_minute = 0.006
[pricing.audio."m-badjson"]
per_minute = 0.006
[pricing.audio."m-failover"]
per_minute = 0.006
[pricing.audio."m-other"]
per_minute = 0.006
[pricing.audio."m-stream"]
audio_input_per_1m = 6.0
input_per_1m = 2.5
output_per_1m = 10.0
[pricing.audio."tts-model"]
input_per_1m = 0.6
output_per_1m = 12.0
per_1m_chars = 15.0

[apps.zoe]
{app_extra}
transcriptions = ["m-ok", "m-400", "m-500", "m-slow", "m-stream", "m-badjson", "m-failover", "m-unpriced"]
speech = ["tts-model"]
[apps.zoe.transcription_aliases]
"zoe-stt" = "m-ok"
[apps.zoe.speech_aliases]
"zoe-tts" = "tts-model"

[[keys]]
key = "zoe-key"
app = "zoe"
scopes = ["audio.transcribe", "audio.speech"]

[[keys]]
key = "zoe-old"
app = "zoe"
scopes = ["audio.transcribe"]
expires_at = "2001-01-01T00:00:00Z"

[[keys]]
key = "zoe-next"
app = "zoe"
scopes = ["audio.transcribe"]
expires_at = "2999-01-01T00:00:00Z"

[[keys]]
key = "text-key"

[[keys]]
key = "speech-only"
app = "zoe"
scopes = ["audio.speech"]

[[keys]]
key = "tight-key"
app = "zoe"
scopes = ["audio.transcribe"]
budget_usd = 0.0000001

[[keys]]
key = "free-key"
scopes = ["audio.transcribe"]

# One app key, no scopes: every endpoint the app has models for.
[[keys]]
key = "one-key"
app = "zoe"
budget_usd = 100.0

[audio.transcriptions]
timeout_secs = 1
audit_log = true
{extra}
"#
    )
}

struct Harness {
    url: String,
    mock: MockState,
    ledger: Arc<crate::ledger::Ledger>,
    audit_path: std::path::PathBuf,
}

async fn harness_full(app_extra: &str, extra: &str) -> Harness {
    let (provider_url, mock) = mock().await;
    let audit_path = std::env::temp_dir().join(format!(
        "stoke-audio-audit-{}-{}.jsonl",
        std::process::id(),
        new_request_id()
    ));
    let toml_src = format!(
        "{}\n[builtins.audit_log]\npath = \"{}\"\nlog_body = true\n",
        config_toml(&provider_url, app_extra, extra),
        audit_path.display()
    );
    let config: crate::Config = toml::from_str(&toml_src).expect("test config parses");
    config.validate().expect("test config validates");
    let auth = crate::budget::Auth::with_keys(&[
        "zoe-key", "zoe-old", "zoe-next", "text-key", "speech-only", "tight-key", "free-key", "one-key",
    ]);
    for policy in &config.keys {
        if let Some(e) = &policy.expires_at {
            auth.set_expiry(&policy.key, e.epoch_secs().unwrap());
        }
    }
    let mut budget = crate::budget::BudgetGuard::new();
    let ledger = Arc::new(crate::ledger::Ledger::open_in_memory().unwrap());
    budget.attach_ledger(Arc::clone(&ledger));
    for policy in &config.keys {
        if policy.budget_usd > 0.0 {
            budget.set_budget(&policy.key, policy.budget_usd);
        }
        if policy.rate_limit_rpm > 0 {
            budget.set_rate_limit(&policy.key, policy.rate_limit_rpm);
        }
    }
    let state = AppState {
        nodes: Arc::new(crate::nodes::NodeRegistry::from_config(&config)),
        plugins: Arc::new(crate::plugins::Plugins::new(config.plugins.clone())),
        builtins: Arc::new(crate::builtins::Builtins::new(config.builtins.clone())),
        config: Arc::new(config),
        cache: Arc::new(crate::cache::ResponseCache::new(60, 0.9, false)),
        coalescer: Arc::new(crate::coalescing::Coalescer::default()),
        ttft: Arc::new(crate::ttft::TtftTracker::new()),
        auth: Arc::new(auth),
        budget: Arc::new(budget),
        dashboard: Arc::new(crate::dashboard::Dashboard::new(8)),
        demo_gate: Arc::default(),
        subscription_token_resolver: crate::messages::default_subscription_token_resolver(),
        audio: Arc::new(AudioState::default()),
        mcp: Arc::new(crate::mcp::McpState::new(&toml::from_str("[server]\n").unwrap(), None, None)),
        #[cfg(feature = "js-plugins")]
        js_plugins: Arc::new(crate::js_plugins::JsPlugins::load(&[]).unwrap()),
    };
    let app = Router::new()
        .route(TRANSCRIPTIONS_PATH, post(transcriptions))
        .route(SPEECH_PATH, post(speech))
        .route("/v1/chat/completions", post(crate::chat_completions))
        .route("/v1/responses", post(crate::responses::responses))
        .route("/v1/messages", post(crate::messages::messages))
        .layer(axum::middleware::from_fn_with_state(state.clone(), crate::require_auth))
        .with_state(state);
    Harness {
        url: serve(app).await,
        mock,
        ledger,
        audit_path,
    }
}

async fn harness_with(extra: &str) -> Harness {
    harness_full("", extra).await
}

async fn harness() -> Harness {
    harness_full("", "").await
}

/// A Zoe-shaped multipart body with a fixed boundary.
fn multipart(fields: &[(&str, &str)], file: Option<(&str, &str, &[u8])>) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some((filename, mime, bytes)) = file {
        out.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n"
            )
            .as_bytes(),
        );
        out.extend_from_slice(bytes);
        out.extend_from_slice(b"\r\n");
    }
    for (name, value) in fields {
        out.extend_from_slice(
            format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes(),
        );
    }
    out.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    out
}

fn audio_bytes() -> Vec<u8> {
    let mut v = b"OggS\x00\x02".to_vec();
    v.extend_from_slice(MARKER);
    v.extend((0..2048u32).map(|i| (i * 31 % 251) as u8));
    v
}

fn zoe_body(model: &str) -> Vec<u8> {
    multipart(
        &[("model", model), ("response_format", "json"), ("language", "pl")],
        Some(("media.ogg", "audio/ogg", &audio_bytes())),
    )
}

async fn post_multipart(h: &Harness, key: &str, body: Vec<u8>) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{}{TRANSCRIPTIONS_PATH}", h.url))
        .bearer_auth(key)
        .header(CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"))
        .body(body)
        .send()
        .await
        .unwrap()
}

async fn error_code(response: reqwest::Response) -> (u16, Value) {
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap();
    (status, body)
}

fn hits(h: &Harness) -> usize {
    h.mock.hits.load(Ordering::SeqCst)
}

async fn wait_for_rows(h: &Harness, n: i64) {
    for _ in 0..100 {
        if h.ledger.audio_request_count().unwrap() >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ─── Acceptance 1: Zoe-shaped request, byte-identical forwarding ────────

#[tokio::test]
async fn zoe_shaped_request_reaches_the_provider_byte_identical() {
    let h = harness().await;
    let body = zoe_body("m-ok");
    let response = post_multipart(&h, "zoe-key", body.clone()).await;
    assert_eq!(response.status(), 200);
    assert!(response.headers()["x-request-id"].to_str().unwrap().starts_with("req_"));
    assert_eq!(response.headers()["x-stoke-route"], "mock");
    assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
    let json: Value = response.json().await.unwrap();
    assert_eq!(json["text"], format!("hello {PHRASE}"));

    let (headers, received, path) = h.mock.last.lock().unwrap().clone().unwrap();
    assert_eq!(path, "/v1/audio/transcriptions");
    assert_eq!(received, body, "the multipart body must arrive unchanged");
    assert!(find(&received, b"filename=\"media.ogg\"", 0).is_some());
    assert_eq!(headers["authorization"], "Bearer provider-secret");
    assert_eq!(
        headers[CONTENT_TYPE],
        format!("multipart/form-data; boundary={BOUNDARY}").as_str()
    );
    assert!(
        !headers.iter().any(|(_, v)| v.to_str().unwrap_or("").contains("zoe-key")),
        "the Stoke key never travels upstream"
    );
    assert_eq!(hits(&h), 1);
}

#[tokio::test]
async fn large_upload_under_the_limit_is_not_capped_by_axum_default_body_limit() {
    let h = harness().await;
    let big = vec![7u8; 3 * 1024 * 1024];
    let body = multipart(&[("model", "m-ok")], Some(("big.wav", "audio/wav", &big)));
    let response = post_multipart(&h, "zoe-key", body.clone()).await;
    assert_eq!(response.status(), 200);
    let (_, received, _) = h.mock.last.lock().unwrap().clone().unwrap();
    assert_eq!(received.len(), body.len());
}

// ─── Acceptance 2: 413 before any provider traffic ──────────────────────

#[tokio::test]
async fn oversized_upload_is_413_with_zero_provider_requests_with_and_without_content_length() {
    let h = harness().await;
    let big = vec![1u8; 26 * 1024 * 1024];
    let body = multipart(&[("model", "m-ok")], Some(("big.ogg", "audio/ogg", &big)));

    // With Content-Length.
    let (status, json) = error_code(post_multipart(&h, "zoe-key", body.clone()).await).await;
    assert_eq!(status, 413);
    assert_eq!(json["error"]["code"], "file_too_large");

    // Chunked, no Content-Length: the byte counter must catch it.
    let chunks: Vec<Result<Vec<u8>, Infallible>> =
        body.chunks(1024 * 1024).map(|c| Ok(c.to_vec())).collect();
    let response = reqwest::Client::new()
        .post(format!("{}{TRANSCRIPTIONS_PATH}", h.url))
        .bearer_auth("zoe-key")
        .header(CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"))
        .body(reqwest::Body::wrap_stream(futures_util::stream::iter(chunks)))
        .send()
        .await
        .unwrap();
    let (status, json) = error_code(response).await;
    assert_eq!(status, 413);
    assert_eq!(json["error"]["code"], "file_too_large");
    assert_eq!(hits(&h), 0, "no request may reach the provider");
    let rows = h.ledger.audio_requests().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.http_status == 413));
}

// ─── Acceptance 3: allowlist and alias ──────────────────────────────────

#[tokio::test]
async fn model_outside_the_app_list_is_403_without_upstream_and_alias_switches_model() {
    let h = harness().await;
    let (status, json) = error_code(post_multipart(&h, "zoe-key", zoe_body("m-other")).await).await;
    assert_eq!(status, 403);
    assert_eq!(json["error"]["code"], "model_not_allowed");
    let (status, json) = error_code(post_multipart(&h, "zoe-key", zoe_body("not-configured")).await).await;
    assert_eq!(status, 403, "an app allowlist refuses before model lookup");
    assert_eq!(json["error"]["code"], "model_not_allowed");
    let (status, json) = error_code(post_multipart(&h, "free-key", zoe_body("not-configured")).await).await;
    assert_eq!(status, 400, "an unknown model without an app is a 400");
    assert_eq!(json["error"]["code"], "model_not_found");
    assert_eq!(hits(&h), 0);

    let response = post_multipart(&h, "zoe-key", zoe_body("zoe-stt")).await;
    assert_eq!(response.status(), 200);
    let (_, received, _) = h.mock.last.lock().unwrap().clone().unwrap();
    assert_eq!(
        received,
        zoe_body("m-ok"),
        "only the model part is re-encoded; everything else is byte-identical"
    );
    let rows = h.ledger.audio_requests().unwrap();
    assert_eq!(rows.last().unwrap().model.as_deref(), Some("m-ok"));
}

// ─── Acceptance 5: a ledger row for every request ───────────────────────

#[tokio::test]
async fn every_request_including_failures_gets_a_ledger_row_with_model_units_and_cost() {
    let h = harness().await;
    let cases: Vec<(&str, Vec<u8>, u16)> = vec![
        ("zoe-key", zoe_body("m-ok"), 200),
        ("zoe-key", zoe_body("m-400"), 400),
        ("zoe-key", zoe_body("m-500"), 502),
        ("zoe-key", zoe_body("m-other"), 403),
        ("nope", zoe_body("m-ok"), 401),
        ("zoe-key", multipart(&[("model", "m-ok")], None), 400),
        (
            "zoe-key",
            multipart(&[("model", "m-ok")], Some(("notes.txt", "text/plain", b"abc"))),
            415,
        ),
    ];
    for (key, body, expected) in &cases {
        let response = post_multipart(&h, key, body.clone()).await;
        assert_eq!(response.status().as_u16(), *expected, "{key}");
    }
    let rows = h.ledger.audio_requests().unwrap();
    assert_eq!(rows.len(), cases.len());
    for (row, (_, _, expected)) in rows.iter().zip(&cases) {
        assert_eq!(row.http_status, *expected);
        assert_eq!(row.route, "audio.transcriptions");
        assert!(row.request_id.starts_with("req_"));
        assert!(row.cost_usd >= 0.0);
    }
    let ok = &rows[0];
    assert_eq!(ok.model.as_deref(), Some("m-ok"));
    assert_eq!(ok.provider.as_deref(), Some("mock"));
    assert_eq!(ok.app.as_deref(), Some("zoe"));
    assert_eq!(ok.input_tokens, Some(100));
    assert_eq!(ok.output_tokens, Some(20));
    assert!(!ok.estimated);
    // 90 audio @ $6/1M + 10 text @ $2.5/1M + 20 out @ $10/1M
    let expected = (90.0 * 6.0 + 10.0 * 2.5 + 20.0 * 10.0) / 1_000_000.0;
    assert!((ok.cost_usd - expected).abs() < 1e-12, "{}", ok.cost_usd);
    assert_eq!(ok.mime.as_deref(), Some("audio/ogg"));
    assert_ne!(ok.key_id, "zoe-key", "key id, never the secret");
    assert_eq!(rows[1].error_code.as_deref(), Some("unsupported_format"));
    assert!(rows[1].cost_usd > 0.0, "dispatched failures keep a conservative estimate");
    assert!(rows[1].estimated);
    assert_eq!(rows[3].model.as_deref(), Some("m-other"));
    assert_eq!(rows[4].key_id, "-");
    assert_eq!(rows[6].error_code.as_deref(), Some("unsupported_media_type"));

    let audit = std::fs::read_to_string(&h.audit_path).unwrap();
    // The 401 is refused by the middleware before the route; it has a row too.
    assert_eq!(audit.lines().count(), cases.len(), "metadata audit line per request");
    assert!(!audit.contains(PHRASE));
    assert!(!audit.contains("zoe-key"));
    let _ = std::fs::remove_file(&h.audit_path);
}

// ─── Acceptance 6: SSE passthrough, provider order, incremental ─────────

#[tokio::test]
async fn stream_true_passes_sse_events_in_order_and_incrementally() {
    let h = harness().await;
    let body = multipart(
        &[("model", "m-stream"), ("stream", "true"), ("response_format", "json")],
        Some(("media.ogg", "audio/ogg", &audio_bytes())),
    );
    let response = post_multipart(&h, "zoe-key", body).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()[CONTENT_TYPE], "text/event-stream");
    let started = Instant::now();
    let mut stream = response.bytes_stream();
    let mut arrivals = Vec::new();
    let mut text = String::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.unwrap();
        arrivals.push(started.elapsed());
        text.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    let one = text.find("\"delta\":\"one \"").unwrap();
    let two = text.find("\"delta\":\"two \"").unwrap();
    let done = text.find("transcript.text.done").unwrap();
    assert!(one < two && two < done, "provider order preserved");
    assert!(arrivals.len() >= 3, "events flushed separately: {arrivals:?}");
    assert!(
        *arrivals.last().unwrap() - arrivals[0] >= Duration::from_millis(400),
        "first event must arrive well before the last: {arrivals:?}"
    );
    // The ledger row is written when the stream ends, from the final usage.
    wait_for_rows(&h, 1).await;
    let rows = h.ledger.audio_requests().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].input_tokens, Some(120));
    assert_eq!(rows[0].output_tokens, Some(7));
    assert!(!rows[0].estimated);
}

// ─── Acceptance 7: provider timeout / 400 / 5xx ─────────────────────────

#[tokio::test]
async fn provider_timeout_is_504_provider_400_keeps_code_and_5xx_is_502() {
    let h = harness().await;
    let (status, json) = error_code(post_multipart(&h, "zoe-key", zoe_body("m-slow")).await).await;
    assert_eq!(status, 504);
    assert_eq!(json["error"]["code"], "upstream_timeout");

    let response = post_multipart(&h, "zoe-key", zoe_body("m-400")).await;
    assert!(response.headers().contains_key("x-request-id"));
    let (status, json) = error_code(response).await;
    assert_eq!(status, 400);
    assert_eq!(json["error"]["code"], "unsupported_format");
    assert_eq!(json["error"]["type"], "invalid_request_error");
    assert!(!json.to_string().contains(PHRASE), "provider message text is never returned");

    let (status, json) = error_code(post_multipart(&h, "zoe-key", zoe_body("m-500")).await).await;
    assert_eq!(status, 502);
    assert_eq!(json["error"]["code"], "upstream_error");
    assert!(!json.to_string().contains(PHRASE));

    let (status, json) = error_code(post_multipart(&h, "zoe-key", zoe_body("m-badjson")).await).await;
    assert_eq!(status, 502);
    assert_eq!(json["error"]["code"], "upstream_error");
}

// ─── One key for every endpoint ─────────────────────────────────────────

/// A single app key without `scopes` calls Chat Completions, Responses,
/// Messages, transcriptions and speech; the request's `model` (resolved
/// through the app's aliases/allowlists on audio) picks the model and the
/// provider. Real handlers and the real auth middleware, mock upstream.
#[tokio::test]
async fn one_app_key_serves_text_and_audio_selected_by_model() {
    let h = harness().await;
    let client = reqwest::Client::new();
    let post_json = |path: &'static str, body: Value| {
        client
            .post(format!("{}{path}", h.url))
            .bearer_auth("one-key")
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
    };
    let user = json!([{"role": "user", "content": "hi"}]);

    let chat = post_json("/v1/chat/completions",
        json!({"model": "chat-model", "max_tokens": 16, "messages": user})).await.unwrap();
    let status = chat.status();
    let body = chat.text().await.unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["choices"][0]["message"]["content"], "text-ok");

    let responses = post_json("/v1/responses",
        json!({"model": "chat-model", "max_output_tokens": 16, "input": "hi"})).await.unwrap();
    assert_eq!(responses.status(), 200);
    assert_eq!(responses.json::<Value>().await.unwrap()["output"][0]["content"][0]["text"], "text-ok");

    let messages = post_json("/v1/messages",
        json!({"model": "chat-model-b", "max_tokens": 16, "messages": user})).await.unwrap();
    assert_eq!(messages.status(), 200);
    assert_eq!(messages.json::<Value>().await.unwrap()["content"][0]["text"], "text-ok");

    // Same key on both audio routes, model chosen by the alias in `model`.
    let stt = post_multipart(&h, "one-key", zoe_body("zoe-stt")).await;
    assert_eq!(stt.status(), 200);
    assert!(stt.json::<Value>().await.unwrap()["text"].as_str().unwrap().starts_with("hello "));
    let (_, received, path) = h.mock.last.lock().unwrap().clone().unwrap();
    assert_eq!(path, "/v1/audio/transcriptions");
    assert!(find(&received, b"m-ok", 0).is_some(), "alias resolved to the allowlisted model");
    let tts = post_json(SPEECH_PATH,
        json!({"model": "zoe-tts", "input": "Dzień dobry", "voice": "alloy"})).await.unwrap();
    assert_eq!(tts.status(), 200);
    assert_eq!(tts.bytes().await.unwrap().as_ref(), b"ID3-chunk-1-chunk-2-chunk-3");
    assert_eq!(hits(&h), 2, "two audio upstream requests");

    // Every text request reached the provider for the requested model with
    // the provider credential, never the gateway key.
    let text = h.mock.text.lock().unwrap().clone();
    let seen: Vec<(&str, &str)> = text.iter().map(|(p, m, _)| (p.as_str(), m.as_str())).collect();
    assert_eq!(
        seen,
        [
            ("/v1/chat/completions", "chat-model"),
            ("/v1/responses", "chat-model"),
            ("/v1/chat/completions", "chat-model-b"),
        ]
    );
    assert!(text.iter().all(|(_, _, auth)| !auth.contains("one-key")), "{text:?}");

    // The app allowlist still binds audio: a text model is not an audio model.
    let (status, json) = error_code(post_multipart(&h, "one-key", zoe_body("chat-model")).await).await;
    assert_eq!(status, 403);
    assert_eq!(json["error"]["code"], "model_not_allowed");
    assert_eq!(hits(&h), 2);
}

// ─── Acceptance 8: rotation, scopes, speech ─────────────────────────────

#[tokio::test]
async fn expired_rotated_key_is_401_and_overlapping_new_key_works() {
    let h = harness().await;
    let (status, json) = error_code(post_multipart(&h, "zoe-old", zoe_body("m-ok")).await).await;
    assert_eq!(status, 401);
    assert_eq!(json["error"]["code"], "invalid_api_key");
    let response = post_multipart(&h, "zoe-next", zoe_body("m-ok")).await;
    assert_eq!(response.status(), 200, "the not-yet-expired key stays valid");
    assert_eq!(hits(&h), 1);
}

#[tokio::test]
async fn scopes_gate_audio_and_text_endpoints() {
    let h = harness().await;
    // Legacy key (no scopes): no audio.
    let (status, json) = error_code(post_multipart(&h, "text-key", zoe_body("m-ok")).await).await;
    assert_eq!(status, 403);
    assert_eq!(json["error"]["code"], "insufficient_scope");
    // Speech-only key: no transcription.
    let (status, _) = error_code(post_multipart(&h, "speech-only", zoe_body("m-ok")).await).await;
    assert_eq!(status, 403);
    assert_eq!(hits(&h), 0);

    let client = reqwest::Client::new();
    let chat = |key: &'static str| {
        client
            .post(format!("{}/v1/chat/completions", h.url))
            .bearer_auth(key)
            .json(&json!({"model": "chat-model", "max_tokens": 16,
                "messages": [{"role": "user", "content": "hi"}]}))
            .send()
    };
    assert_eq!(chat("text-key").await.unwrap().status(), 200, "legacy keys keep text endpoints");
    assert_eq!(
        chat("zoe-key").await.unwrap().status(),
        403,
        "a key with explicit scopes but no 'text' cannot use text endpoints"
    );
}

#[tokio::test]
async fn speech_streams_provider_bytes_with_provider_content_type() {
    let h = harness().await;
    let response = reqwest::Client::new()
        .post(format!("{}{SPEECH_PATH}", h.url))
        .bearer_auth("zoe-key")
        .json(&json!({"model": "zoe-tts", "input": "Dzień dobry", "voice": "alloy", "response_format": "mp3"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()[CONTENT_TYPE], "audio/mpeg");
    assert!(response.headers().contains_key("x-request-id"));
    let started = Instant::now();
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    let mut arrivals = Vec::new();
    while let Some(chunk) = stream.next().await {
        body.extend_from_slice(&chunk.unwrap());
        arrivals.push(started.elapsed());
    }
    assert_eq!(body, b"ID3-chunk-1-chunk-2-chunk-3");
    assert!(arrivals.len() >= 2, "chunked, not buffered whole: {arrivals:?}");
    let (headers, received, path) = h.mock.last.lock().unwrap().clone().unwrap();
    assert_eq!(path, "/v1/audio/speech");
    assert_eq!(headers["authorization"], "Bearer provider-secret");
    let sent: Value = serde_json::from_slice(&received).unwrap();
    assert_eq!(sent["model"], "tts-model", "alias resolved by config");
    assert_eq!(sent["voice"], "alloy");
    wait_for_rows(&h, 1).await;
    let row = &h.ledger.audio_requests().unwrap()[0];
    assert_eq!(row.route, "audio.speech");
    assert_eq!(row.input_chars, Some(11));
    assert!((row.cost_usd - 11.0 * 15.0 / 1_000_000.0).abs() < 1e-12);
}

#[tokio::test]
async fn speech_validates_scope_model_and_input_length() {
    let h = harness_with("[audio.speech]\nmax_input_chars = 5\n").await;
    let client = reqwest::Client::new();
    let send = |key: &'static str, body: Value| {
        client
            .post(format!("{}{SPEECH_PATH}", h.url))
            .bearer_auth(key)
            .json(&body)
            .send()
    };
    let (status, json) =
        error_code(send("zoe-key", json!({"model": "zoe-tts", "input": "too long input"})).await.unwrap()).await;
    assert_eq!((status, json["error"]["code"].as_str()), (400, Some("input_too_long")));
    let (status, json) = error_code(send("zoe-key", json!({"model": "m-ok", "input": "hi"})).await.unwrap()).await;
    assert_eq!((status, json["error"]["code"].as_str()), (403, Some("model_not_allowed")));
    let (status, _) = error_code(send("zoe-next", json!({"model": "zoe-tts", "input": "hi"})).await.unwrap()).await;
    assert_eq!(status, 403, "transcribe-only key cannot use speech");
    let big = "x".repeat(9000);
    let (status, _) = error_code(send("zoe-key", json!({"model": "zoe-tts", "input": big})).await.unwrap()).await;
    assert_eq!(status, 413, "8 KB JSON body limit");
    assert_eq!(hits(&h), 0);
}

// ─── Foundations: failover, pricing gate, budget, limits ───────────────

#[tokio::test]
async fn connect_failure_fails_over_to_the_next_provider_for_the_same_model() {
    let h = harness().await;
    let response = post_multipart(&h, "zoe-key", zoe_body("m-failover")).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["x-stoke-route"], "mock");
    assert_eq!(hits(&h), 1);
}

#[tokio::test]
async fn unpriced_metered_model_is_refused_before_dispatch() {
    let h = harness().await;
    let (status, json) = error_code(post_multipart(&h, "zoe-key", zoe_body("m-unpriced")).await).await;
    assert_eq!(status, 403);
    assert_eq!(json["error"]["code"], "model_not_priced");
    assert_eq!(hits(&h), 0);
}

#[tokio::test]
async fn budget_hold_refuses_before_dispatch_with_retry_after() {
    let h = harness().await;
    let response = post_multipart(&h, "tight-key", zoe_body("m-ok")).await;
    assert!(response.headers().contains_key("retry-after"));
    let (status, json) = error_code(response).await;
    assert_eq!(status, 429);
    assert_eq!(json["error"]["code"], "budget_exceeded");
    assert_eq!(hits(&h), 0);
}

#[tokio::test]
async fn app_rate_limit_is_enforced() {
    let h = harness_full("rate_limit_rpm = 2", "").await;
    for _ in 0..2 {
        assert_eq!(post_multipart(&h, "zoe-key", zoe_body("m-ok")).await.status(), 200);
    }
    let response = post_multipart(&h, "zoe-key", zoe_body("m-ok")).await;
    assert!(response.headers().contains_key("retry-after"));
    let (status, json) = error_code(response).await;
    assert_eq!((status, json["error"]["code"].as_str()), (429, Some("rate_limited")));
    assert_eq!(hits(&h), 2);
}

#[tokio::test]
async fn app_concurrency_limit_is_enforced_and_released() {
    let h = harness_full("max_concurrent = 1", "").await;
    let url = h.url.clone();
    let slow = tokio::spawn(async move {
        reqwest::Client::new()
            .post(format!("{url}{TRANSCRIPTIONS_PATH}"))
            .bearer_auth("zoe-key")
            .header(CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"))
            .body(zoe_body("m-slow"))
            .send()
            .await
            .unwrap()
            .status()
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (status, json) = error_code(post_multipart(&h, "zoe-key", zoe_body("m-ok")).await).await;
    assert_eq!((status, json["error"]["code"].as_str()), (429, Some("rate_limited")));
    assert_eq!(slow.await.unwrap(), 504);
    assert_eq!(post_multipart(&h, "zoe-key", zoe_body("m-ok")).await.status(), 200, "slot released");
}

#[tokio::test]
async fn daily_audio_seconds_limit_is_enforced_from_the_ledger() {
    let h = harness_full("audio_seconds_per_day = 60", "").await;
    h.ledger
        .record_audio_request(&crate::ledger::AudioRequestRow {
            request_id: "req_seed".into(),
            app: Some("zoe".into()),
            key_id: "other".into(),
            route: "audio.transcriptions".into(),
            status: "ok".into(),
            http_status: 200,
            audio_seconds: Some(61.0),
            ..Default::default()
        })
        .unwrap();
    let response = post_multipart(&h, "zoe-key", zoe_body("m-ok")).await;
    assert!(response.headers().contains_key("retry-after"));
    let (status, json) = error_code(response).await;
    assert_eq!((status, json["error"]["code"].as_str()), (429, Some("rate_limited")));
    assert_eq!(hits(&h), 0);
}

#[tokio::test]
async fn federation_hop_guard_excludes_stoke_providers() {
    let (provider_url, mock) = mock().await;
    let toml_src = format!(
        "[server]\n[[providers]]\nname = \"peer\"\ntype = \"stoke\"\nbase_url = \"{provider_url}/v1\"\n\
         api_key = \"peer-key\"\ntier = \"remote\"\nmodels = [\"w\"]\n"
    );
    let config: crate::Config = toml::from_str(&toml_src).unwrap();
    match resolve(&config, Route::Transcriptions, "k", "w", true) {
        Resolution::NoProvider => {}
        _ => panic!("hop >= 1 must exclude stoke providers"),
    }
    match resolve(&config, Route::Transcriptions, "k", "w", false) {
        Resolution::Ok { candidates, .. } => {
            assert_eq!(upstream_url(candidates[0], Route::Transcriptions), format!("{provider_url}/v1/audio/transcriptions"));
        }
        _ => panic!("stoke providers serve audio at hop 0"),
    }
    assert_eq!(mock.hits.load(Ordering::SeqCst), 0);
}

#[test]
fn allowed_tiers_restrict_audio_candidates() {
    let toml_src = "[server]\n[[providers]]\nname = \"cloud\"\ntype = \"openai\"\nbase_url = \"http://x\"\ntier = \"cloud\"\nmodels = [\"w\"]\n\
                    [[providers]]\nname = \"local\"\ntype = \"openai_compatible\"\nbase_url = \"http://y/v1\"\ntier = \"local\"\nmodels = [\"w\"]\n\
                    [audio.transcriptions]\nallowed_tiers = [\"local\"]\n";
    let config: crate::Config = toml::from_str(toml_src).unwrap();
    config.validate().unwrap();
    match resolve(&config, Route::Transcriptions, "k", "w", false) {
        Resolution::Ok { candidates, .. } => {
            assert_eq!(candidates.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), vec!["local"]);
        }
        _ => panic!("local provider must remain"),
    }
}

// ─── Units, prices, parser ──────────────────────────────────────────────

#[test]
fn measured_cost_prefers_tokens_then_duration_then_none() {
    let price = AudioPricing {
        input_per_1m: Some(2.0),
        audio_input_per_1m: Some(6.0),
        output_per_1m: Some(10.0),
        per_minute: Some(0.006),
        per_1m_chars: Some(15.0),
    };
    let mut tokens = Units::default();
    tokens.merge_usage(&json!({"type":"tokens","input_tokens":1000,"output_tokens":100}));
    let close = |a: Option<f64>, b: f64| a.is_some_and(|a| (a - b).abs() < 1e-12);
    assert!(close(
        measured_cost(Route::Transcriptions, Some(&price), &tokens),
        (1000.0 * 6.0 + 100.0 * 10.0) / 1e6
    ));
    let mut duration = Units::default();
    duration.merge_usage(&json!({"type":"duration","seconds":90}));
    assert_eq!(duration.seconds, Some(90.0));
    assert!(close(measured_cost(Route::Transcriptions, Some(&price), &duration), 0.009));
    assert_eq!(measured_cost(Route::Transcriptions, Some(&price), &Units::default()), None);
    let chars = Units { chars: Some(1000), ..Units::default() };
    assert!(close(measured_cost(Route::Speech, Some(&price), &chars), 0.015));
    assert_eq!(measured_cost(Route::Speech, None, &chars), Some(0.0));
}

#[test]
fn transcription_hold_scales_with_file_size_and_is_capped() {
    let route = crate::config::TranscriptionRouteConfig::default();
    let price = AudioPricing { per_minute: Some(0.006), ..AudioPricing::default() };
    let (small, secs) = transcription_hold(Some(&price), &route, 20_000, 0);
    assert_eq!(secs, 10.0);
    assert!((small - 0.001).abs() < 1e-12);
    let (_, capped) = transcription_hold(Some(&price), &route, 25_000_000, 0);
    assert_eq!(capped, route.max_audio_seconds as f64);
    assert_eq!(transcription_hold(None, &route, 20_000, 0).0, 0.0);
}

#[test]
fn multipart_parser_handles_quoted_boundaries_filenames_and_rejects_garbage() {
    assert_eq!(
        multipart_boundary("multipart/form-data; boundary=\"abc def\"").as_deref(),
        Some("abc def")
    );
    assert_eq!(multipart_boundary("application/json"), None);
    let body = multipart(
        &[("model", "m"), ("timestamp_granularities[]", "word"), ("timestamp_granularities[]", "segment")],
        Some(("we;ird \\\"name\\\".ogg", "audio/ogg", b"\r\n--not-a-boundary\r\n")),
    );
    let parts = parse_multipart(&body, BOUNDARY).unwrap();
    assert_eq!(parts.len(), 4);
    assert_eq!(parts[0].filename.as_deref(), Some("we;ird \"name\".ogg"));
    assert_eq!(&body[parts[0].data.clone()], b"\r\n--not-a-boundary\r\n");
    assert_eq!(&body[parts[1].data.clone()], b"m");
    assert!(parse_multipart(b"garbage", BOUNDARY).is_err());
    let truncated = &body[..body.len() - 20];
    assert!(parse_multipart(truncated, BOUNDARY).is_err());
}

#[test]
fn media_type_is_judged_by_extension_or_mime() {
    assert!(supported_media(Some("media.ogg"), Some("audio/ogg")));
    assert!(supported_media(Some("voice"), Some("audio/ogg; codecs=opus")));
    assert!(supported_media(Some("a.M4A"), None));
    assert!(supported_media(None, Some("audio/x-wav")));
    assert!(!supported_media(Some("notes.txt"), Some("text/plain")));
    assert!(!supported_media(None, Some("application/octet-stream")));
}

#[test]
fn sse_usage_tap_survives_split_lines_and_keeps_only_usage() {
    let mut tap = UsageTap::default();
    let event = format!("data: {{\"type\":\"transcript.text.done\",\"text\":\"{PHRASE}\",\"usage\":{{\"input_tokens\":3,\"output_tokens\":4}}}}\n\n");
    let (a, b) = event.as_bytes().split_at(25);
    tap.feed(a);
    tap.feed(b);
    let usage = tap.usage.unwrap();
    assert_eq!(usage, json!({"input_tokens":3,"output_tokens":4}));
    assert!(!usage.to_string().contains(PHRASE));
}

#[test]
fn subtitle_duration_reads_the_last_cue_end() {
    let srt = "1\n00:00:00,000 --> 00:00:02,500\nhi\n\n2\n00:00:02,500 --> 00:01:05,250\nthere\n";
    assert_eq!(subtitle_duration(srt), Some(65.25));
    let vtt = "WEBVTT\n\n00:01.000 --> 00:04.000\nhi\n";
    assert_eq!(subtitle_duration(vtt), Some(4.0));
    assert_eq!(subtitle_duration("plain text"), None);
}

#[test]
fn provider_error_codes_drop_messages_and_non_identifier_codes() {
    let (t, c) = provider_error_codes(
        br#"{"error":{"type":"invalid_request_error","code":"bad_format","message":"secret"}}"#,
    );
    assert_eq!((t.as_deref(), c.as_deref()), (Some("invalid_request_error"), Some("bad_format")));
    let (_, c) = provider_error_codes(br#"{"error":{"type":"x","code":"has spaces and user words"}}"#);
    assert_eq!(c, None);
    assert_eq!(provider_error_codes(b"not json"), (None, None));
}

#[test]
fn required_scope_keeps_status_endpoints_open_and_gates_inference() {
    use axum::http::Method;
    assert_eq!(crate::required_scope(&Method::GET, "/v1/models"), None);
    assert_eq!(crate::required_scope(&Method::POST, "/v1/chat/completions"), Some("text"));
    assert_eq!(crate::required_scope(&Method::POST, "/v1/messages"), Some("text"));
    assert_eq!(crate::required_scope(&Method::POST, TRANSCRIPTIONS_PATH), None);
    assert_eq!(crate::required_scope(&Method::GET, "/v1/realtime"), Some("realtime"));
}
