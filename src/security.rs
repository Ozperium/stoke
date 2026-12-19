//! Shared fail-closed admission and reservation settlement for HTTP handlers.
use serde_json::Value;

pub fn capped(config: &crate::Config, key: &str) -> bool {
    // Runtime-managed keys count too: a capped managed key must get the same
    // single-routing and enforced-output treatment as a capped [[keys]] entry.
    config.key_policy(key).is_some_and(|p| p.budget_usd > 0.0)
}

pub fn native_policy(config: &crate::Config) -> Result<(), String> {
    let p = &config.plugins;
    if !p.pre_request.is_empty()
        || !p.prompt_filter.is_empty()
        || !p.post_response.is_empty()
        || !p.scripts.is_empty()
    {
        return Err("Native protocol cannot enforce configured global policy hooks; use nonstream Chat Completions or remove those hooks explicitly".into());
    }
    Ok(())
}

/// Validate numeric limits even for unlimited callers. For capped requests,
/// reject provider features whose bill cannot be bounded by text token prices.
pub fn normalize(
    body: &mut Value,
    output_field: &str,
    default: u64,
    max_n: usize,
    finite: bool,
) -> Result<(u64, u64), String> {
    let obj = body.as_object_mut().ok_or("request must be an object")?;
    let mut output = None;
    for field in ["max_tokens", "max_completion_tokens", "max_output_tokens"] {
        if let Some(v) = obj.get(field) {
            let n = v
                .as_u64()
                .filter(|n| *n > 0 && *n <= u32::MAX as u64)
                .ok_or_else(|| format!("{field} must be a positive integer <= {}", u32::MAX))?;
            if (output_field == "max_output_tokens" && field != "max_output_tokens")
                || (output_field == "max_tokens" && field == "max_output_tokens")
            {
                return Err(format!("{field} is unsupported on this endpoint"));
            }
            if output.is_some() {
                return Err("specify only one output token limit".into());
            }
            output = Some(n);
        }
    }
    let output = output.unwrap_or(default);
    if !obj.contains_key("max_tokens")
        && !obj.contains_key("max_completion_tokens")
        && !obj.contains_key("max_output_tokens")
    {
        obj.insert(output_field.into(), output.into());
    }
    let mut copies = 1;
    for field in ["n", "n_samples", "best_of"] {
        if let Some(v) = obj.get(field) {
            let n = v
                .as_u64()
                .filter(|n| *n > 0 && *n <= max_n as u64)
                .ok_or_else(|| format!("{field} must be a positive integer <= {max_n}"))?;
            if field == "n" {
                copies = n;
            }
            if finite && field == "best_of" {
                return Err("best_of is unsupported with a finite budget".into());
            }
        }
    }
    if finite {
        let allowed = [
            "model",
            "messages",
            "input",
            "instructions",
            "system",
            "tools",
            "tool_choice",
            "temperature",
            "top_p",
            "top_k",
            "stop",
            "stop_sequences",
            "max_tokens",
            "max_completion_tokens",
            "max_output_tokens",
            "n",
            "n_samples",
            "stream",
            "stream_options",
            "routing",
            "vote_models",
            "metadata",
            "user",
            "seed",
            "frequency_penalty",
            "presence_penalty",
            "response_format",
            "logprobs",
            "top_logprobs",
            "parallel_tool_calls",
            "store",
            "reasoning",
            "reasoning_effort",
        ];
        let responses = output_field == "max_output_tokens";
        if responses {
            if obj.get("include").is_some_and(|include| {
                !include.as_array().is_some_and(|items| {
                    items.is_empty()
                        || (items.len() == 1 && items[0] == "reasoning.encrypted_content")
                })
            }) {
                return Err(
                    "only reasoning.encrypted_content can be included with a finite budget".into(),
                );
            }
            if obj
                .get("prompt_cache_key")
                .is_some_and(|key| !key.is_string() && !key.is_null())
            {
                return Err("prompt_cache_key must be a string or null".into());
            }
        }
        // Responses `text` (structured output, verbosity) adds only input tokens, which
        // the serialized-body input bound already covers, and output stays capped.
        if let Some(k) = obj.keys().find(|k| {
            !(allowed.contains(&k.as_str())
                || (responses && matches!(k.as_str(), "include" | "prompt_cache_key" | "text")))
        }) {
            return Err(format!(
                "field '{k}' has no supported finite-budget billing bound"
            ));
        }
        fn text_only(v: &Value, responses: bool) -> bool {
            match v {
                Value::Array(a) => a.iter().all(|item| text_only(item, responses)),
                Value::Object(o) => {
                    if o.contains_key("image_url")
                        || o.contains_key("file_id")
                        || o.contains_key("file_url")
                        || o.contains_key("source")
                        || (responses && o.contains_key("prompt_cache_breakpoint"))
                    {
                        return false;
                    }
                    if let Some(t) = o.get("type").and_then(Value::as_str) {
                        if !matches!(
                            t,
                            "text"
                                | "input_text"
                                | "output_text"
                                | "message"
                                | "function"
                                | "function_call"
                                | "function_call_output"
                                | "tool_use"
                                | "tool_result"
                                | "json_object"
                                | "json_schema"
                                | "custom"
                        ) {
                            return false;
                        }
                    }
                    o.iter().all(|(k, v)| {
                        matches!(
                            k.as_str(),
                            "parameters" | "input_schema" | "schema" | "metadata"
                        ) || text_only(v, responses)
                    })
                }
                _ => true,
            }
        }
        let stateless = obj.get("store") == Some(&Value::Bool(false));
        let bounded_text = if responses {
            obj.iter().all(|(field, value)| {
                if field == "input" {
                    if let Some(items) = value.as_array() {
                        return items.iter().all(|item| {
                            if item.get("type").and_then(Value::as_str) == Some("reasoning") {
                                stateless && bounded_reasoning_item(item)
                            } else {
                                text_only(item, true)
                            }
                        });
                    }
                }
                field == "metadata" || text_only(value, true)
            })
        } else {
            text_only(body, false)
        };
        if !bounded_text {
            return Err(
                "media, remote content and hosted tools are unsupported with a finite budget"
                    .into(),
            );
        }
    }
    Ok((output, copies))
}

fn bounded_reasoning_item(item: &Value) -> bool {
    item.as_object().is_some_and(|fields| {
        fields.len() == 3
            && fields
                .get("encrypted_content")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            && fields
                .get("summary")
                .and_then(Value::as_array)
                .is_some_and(|parts| {
                    parts.iter().all(|part| {
                        part.as_object().is_some_and(|fields| {
                            fields.len() == 2
                                && fields.get("type").and_then(Value::as_str)
                                    == Some("summary_text")
                                && fields.get("text").is_some_and(Value::is_string)
                        })
                    })
                })
    })
}

/// UTF-8 bytes bound text tokens conservatively, including serialized tools,
/// schemas and metadata. Add per-message framing rather than dividing by four.
pub fn input_bound(body: &Value) -> u64 {
    let bytes = serde_json::to_vec(body)
        .map(|s| s.len() as u64)
        .unwrap_or(u64::MAX / 2);
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .map_or(1, |m| m.len() as u64);
    bytes
        .saturating_add(256)
        .saturating_add(messages.saturating_mul(64))
}

pub fn has_opaque_reasoning(body: &Value) -> bool {
    body.get("input")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some("reasoning"))
        })
}

/// `estimate` is a recorded or provider-counted input size for a replay. Without
/// one, encrypted content can expand far beyond its serialized length, so the
/// whole configured upstream context is reserved.
pub fn responses_input_bound(
    body: &Value,
    estimate: Option<u64>,
    replay_context_tokens: Option<u64>,
) -> Result<u64, &'static str> {
    if has_opaque_reasoning(body) {
        estimate
            .or(replay_context_tokens.filter(|n| *n > 0))
            .ok_or("finite-budget reasoning replay requires a configured upstream context bound")
    } else {
        Ok(input_bound(body))
    }
}

/// Reasoning tokens billed when each encrypted reasoning item was minted, keyed
/// by model and ciphertext. Replaying an item is billed as roughly that many
/// input tokens, so a remembered item needs no full-context reserve.
struct ReasoningMemo {
    tokens: std::collections::HashMap<String, u64>,
    order: std::collections::VecDeque<String>,
}

const REASONING_MEMO_CAPACITY: usize = 4096;
/// Per-item allowance over the minted count; measured replays add ~1 token.
const REASONING_ITEM_MARGIN: u64 = 16;

static REASONING_MEMO: once_cell::sync::Lazy<std::sync::Mutex<ReasoningMemo>> =
    once_cell::sync::Lazy::new(|| {
        std::sync::Mutex::new(ReasoningMemo {
            tokens: std::collections::HashMap::new(),
            order: std::collections::VecDeque::new(),
        })
    });

fn reasoning_key(model: &str, ciphertext: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(model.as_bytes());
    hash.update([0]);
    hash.update(ciphertext.as_bytes());
    hex::encode(hash.finalize())
}

fn reasoning_ciphertexts(items: &Value) -> Vec<&str> {
    items
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|item| item.get("type").and_then(Value::as_str) == Some("reasoning"))
                .filter_map(|item| item.get("encrypted_content").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default()
}

/// Record the encrypted reasoning items of a completed upstream response.
/// Each item is charged the response's whole reasoning count, which is
/// conservative when a response carries several items.
pub fn remember_reasoning(model: &str, response: &Value) {
    let Some(tokens) = response
        .pointer("/usage/output_tokens_details/reasoning_tokens")
        .and_then(Value::as_u64)
    else {
        return;
    };
    let ciphertexts = response.get("output").map(reasoning_ciphertexts).unwrap_or_default();
    let Ok(mut memo) = REASONING_MEMO.lock() else { return };
    for ciphertext in ciphertexts {
        let key = reasoning_key(model, ciphertext);
        if memo.tokens.insert(key.clone(), tokens).is_none() {
            memo.order.push_back(key);
        }
        while memo.order.len() > REASONING_MEMO_CAPACITY {
            if let Some(old) = memo.order.pop_front() {
                memo.tokens.remove(&old);
            }
        }
    }
}

/// Input bound for a replay whose every encrypted item was minted through this
/// gateway for `model`; `None` when any item is unknown.
pub fn remembered_replay_bound(model: &str, body: &Value) -> Option<u64> {
    let ciphertexts = body.get("input").map(reasoning_ciphertexts).unwrap_or_default();
    let memo = REASONING_MEMO.lock().ok()?;
    let mut replay = 0u64;
    for ciphertext in &ciphertexts {
        let tokens = *memo.tokens.get(&reasoning_key(model, ciphertext))?;
        replay = replay.saturating_add(tokens).saturating_add(REASONING_ITEM_MARGIN);
    }
    drop(memo);
    let mut stripped = body.clone();
    if let Some(items) = stripped.get_mut("input").and_then(Value::as_array_mut) {
        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("reasoning") {
                if let Some(content) = item.get_mut("encrypted_content") {
                    *content = Value::String(String::new());
                }
            }
        }
    }
    Some(input_bound(&stripped).saturating_add(replay))
}

pub fn usage(body: Option<&Value>, input: &str, output: &str) -> Option<Value> {
    let u = body?;
    let mut p = u.get(input)?.as_u64()?;
    let c = u.get(output)?.as_u64()?;
    if input == "input_tokens" {
        for k in ["cache_read_input_tokens", "cache_creation_input_tokens"] {
            if let Some(v) = u.get(k) {
                p = p.checked_add(v.as_u64()?)?;
            }
        }
    }
    p.checked_add(c)?;
    Some(serde_json::json!({"prompt_tokens":p,"completion_tokens":c}))
}

pub fn dispatch(reservation: &mut Option<crate::budget::SpendReservation>) {
    if let Some(r) = reservation {
        r.mark_dispatched();
    }
}

pub fn settle(
    budget: &crate::budget::BudgetGuard,
    key: &str,
    reservation: Option<crate::budget::SpendReservation>,
    cost: f64,
    measured: bool,
) -> Result<f64, String> {
    let charge = if measured {
        cost
    } else {
        cost.max(reservation.as_ref().map_or(0.0, |r| r.amount()))
    };
    if let Some(r) = reservation {
        r.settle(charge, !measured)?;
    } else if measured {
        budget.record_spend(key, charge);
    } else {
        budget.record_spend_estimated(key, charge);
    }
    Ok(charge)
}

/// The legacy Plugins::post_response API returns the original body on errors.
/// Mandatory output policy needs a Result, so handlers use this strict adapter.
pub async fn post_response(
    urls: &[String],
    model: &str,
    mut response: Value,
    cost_usd: f64,
    elapsed_ms: u64,
    api_key: &str,
) -> Result<Value, String> {
    for url in urls {
        let parsed = reqwest::Url::parse(url).map_err(|_| "Invalid output policy URL")?;
        let host = parsed.host_str().ok_or("Output policy URL needs a host")?;
        let forbidden = match host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(ip)) => {
                ip.is_unspecified()
                    || matches!(ip.octets(), [169, 254, 169, 254] | [169, 254, 170, 2])
            }
            Ok(std::net::IpAddr::V6(ip)) => {
                ip.is_unspecified() || ip.is_multicast() || ip.segments()[0] == 0xfd00
            }
            Err(_) => {
                host.eq_ignore_ascii_case("metadata")
                    || host.eq_ignore_ascii_case("metadata.google.internal")
            }
        };
        if !matches!(parsed.scheme(), "http" | "https") || forbidden {
            return Err("Forbidden output policy URL".into());
        }
        let ctx = crate::plugins::PostResponseContext {
            model,
            response: &response,
            cost_usd,
            elapsed_ms,
            key_id: crate::plugins::key_id(api_key),
        };
        let client = crate::plugins::webhook_client(url)
            .await
            .map_err(|_| "Required output policy unavailable")?;
        let reply = client
            .post(url)
            .json(&ctx)
            .send()
            .await
            .map_err(|_| "Required output policy unavailable")?;
        if !reply.status().is_success() {
            return Err("Required output policy returned an error".into());
        }
        let result = crate::plugins::webhook_json::<crate::plugins::PostResponseResult>(reply)
            .await
            .map_err(|_| "Invalid output policy response")?;
        if let Some(transformed) = result.response {
            response = transformed;
        }
    }
    Ok(response)
}

#[cfg(test)]
mod responses_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn capped_responses_preserves_stateless_reasoning_and_function_output() {
        let mut body = json!({
            "model": "fixture", "store": false, "stream": true, "max_output_tokens": 512,
            "include": ["reasoning.encrypted_content"], "prompt_cache_key": "fixture-key",
            "reasoning": {"effort": "low", "summary": "auto"},
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "reasoning", "encrypted_content": "provider-sealed-fixture",
                 "summary": [{"type": "summary_text", "text": "fixture"}]},
                {"type": "function_call", "name": "fixture", "arguments": "{}", "call_id": "call_fixture"},
                {"type": "function_call_output", "call_id": "call_fixture", "output": "fixture output"}
            ],
            "tools": [{"type": "function", "name": "fixture", "parameters": {"type": "object"}}]
        });
        let expected = body.clone();
        assert_eq!(
            normalize(&mut body, "max_output_tokens", 100, 1, true),
            Ok((512, 1))
        );
        assert_eq!(body, expected);
        let mut empty = json!({"input": "hi", "include": [], "prompt_cache_key": "fixture"});
        assert_eq!(
            normalize(&mut empty, "max_output_tokens", 100, 1, true),
            Ok((100, 1))
        );
    }

    #[test]
    fn reasoning_replay_reserves_the_configured_provider_bound() {
        let plain = json!({"input": [{"type": "message", "content": "fixture"}]});
        let replay =
            json!({"input": [{"type": "reasoning", "encrypted_content": "opaque", "summary": []}]});
        assert_eq!(responses_input_bound(&plain, None, None), Ok(input_bound(&plain)));
        assert!(responses_input_bound(&replay, None, None).is_err());
        assert!(responses_input_bound(&replay, None, Some(0)).is_err());
        assert_eq!(
            responses_input_bound(&replay, None, Some(1_000_000)),
            Ok(1_000_000)
        );
        // A recorded or provider-counted size replaces the full-context reserve.
        assert_eq!(responses_input_bound(&replay, Some(700), Some(1_000_000)), Ok(700));
        assert_eq!(responses_input_bound(&replay, Some(700), None), Ok(700));
        assert_eq!(responses_input_bound(&plain, Some(7), None), Ok(input_bound(&plain)));
    }

    #[test]
    fn remembered_replay_reserves_minted_reasoning_tokens() {
        let minted = json!({
            "output": [
                {"type": "reasoning", "encrypted_content": "memo-blob-a", "summary": []},
                {"type": "message", "content": [{"type": "output_text", "text": "x"}]}
            ],
            "usage": {"input_tokens": 9, "output_tokens": 710,
                      "output_tokens_details": {"reasoning_tokens": 700}}
        });
        remember_reasoning("memo-model", &minted);
        let replay = json!({"input": [
            {"type": "message", "content": "q"},
            {"type": "reasoning", "encrypted_content": "memo-blob-a", "summary": []}
        ]});
        let mut stripped = replay.clone();
        stripped["input"][1]["encrypted_content"] = json!("");
        assert_eq!(
            remembered_replay_bound("memo-model", &replay),
            Some(input_bound(&stripped) + 700 + 16)
        );
        // Ciphertext is sealed to its issuer and an unseen blob has no record.
        assert_eq!(remembered_replay_bound("other-model", &replay), None);
        let unseen = json!({"input": [
            {"type": "reasoning", "encrypted_content": "memo-blob-a", "summary": []},
            {"type": "reasoning", "encrypted_content": "memo-blob-unseen", "summary": []}
        ]});
        assert_eq!(remembered_replay_bound("memo-model", &unseen), None);
    }

    #[test]
    fn capped_responses_accept_structured_output() {
        let mut request = json!({"input": "hi", "instructions": "Reply in JSON.", "store": false, "max_output_tokens": 64,
            "text": {"format": {"type": "json_schema", "name": "reply", "strict": true,
                "schema": {"type": "object", "properties": {"reply": {"type": "string"}}, "required": ["reply"]}},
                "verbosity": "low"}});
        assert_eq!(normalize(&mut request, "max_output_tokens", 100, 1, true), Ok((64, 1)));
        let schema_bytes = serde_json::to_vec(&request["text"]).unwrap().len() as u64;
        assert!(input_bound(&request) > schema_bytes, "schema tokens are inside the input bound");
        let mut chat = json!({"messages": [], "text": {"format": {"type": "text"}}});
        assert!(normalize(&mut chat, "max_tokens", 100, 1, true).is_err(), "text is a Responses field only");
    }

    #[test]
    fn capped_responses_keeps_other_billable_features_closed() {
        for mut request in [
            json!({"input": "hi", "include": ["web_search_call.results"]}),
            json!({"input": "hi", "include": ["reasoning.encrypted_content", "reasoning.encrypted_content"]}),
            json!({"input": "hi", "include": "reasoning.encrypted_content"}),
            json!({"input": "hi", "prompt_cache_key": {"type": "web_search"}}),
            json!({"input": "hi", "prompt_cache_retention": "24h"}),
            json!({"input": [{"type": "message", "content": [{"type": "input_text", "text": "hi", "prompt_cache_breakpoint": {"ttl": "12h"}}]}]}),
            json!({"input": "hi", "previous_response_id": "resp_hidden"}),
            json!({"input": "hi", "tools": [{"type": "web_search"}]}),
            json!({"input": [{"type": "message", "content": [{"type": "input_image", "image_url": "https://example.test/a"}]}]}),
            json!({"store": true, "input": [{"type": "reasoning", "encrypted_content": "blob", "summary": []}]}),
            json!({"store": false, "input": [{"type": "reasoning", "encrypted_content": "blob", "summary": [], "id": "rs_hidden"}]}),
            json!({"store": false, "input": [{"type": "reasoning", "encrypted_content": "blob", "summary": [{"type": "input_file", "file_id": "file_hidden"}]}]}),
            json!({"store": false, "input": [{"type": "message", "content": [{"type": "reasoning", "encrypted_content": "blob", "summary": []}]}]}),
        ] {
            assert!(
                normalize(&mut request, "max_output_tokens", 100, 1, true).is_err(),
                "{request}"
            );
        }
        let mut chat = json!({"messages": [], "include": ["reasoning.encrypted_content"]});
        assert!(normalize(&mut chat, "max_tokens", 100, 1, true).is_err());
    }
}
