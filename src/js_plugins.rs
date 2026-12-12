// JS/TS plugin runtime via deno_core (V8 isolate).
// Feature-gated behind `js-plugins` — not compiled by default.
// Plugins are .ts/.js files that call registerPlugin({ pre_request, prompt_filter, post_response }).
//
// V8 isolates are !Send (Rc internally). We run them on a dedicated OS thread
// and communicate via std::sync::mpsc with oneshot reply channels.

#![cfg(feature = "js-plugins")]

use deno_core::serde_v8;
use deno_core::v8;
use deno_core::JsRuntime;
use deno_core::RuntimeOptions;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::mpsc::{channel, Sender};
use std::sync::Barrier;
use std::thread;

/// Commands sent to the JS thread. Each carries a reply sender.
enum JsCommand {
    PreRequest {
        model: String,
        routing: String,
        messages: Vec<Value>,
        reply: std::sync::mpsc::Sender<String>, // serialized result or error
    },
    PromptFilter {
        messages: Vec<Value>,
        model: String,
        reply: std::sync::mpsc::Sender<String>,
    },
    PostResponse {
        model: String,
        response: Value,
        cost_usd: f64,
        elapsed_ms: u64,
        reply: std::sync::mpsc::Sender<String>,
    },
    IsEmpty {
        reply: std::sync::mpsc::Sender<bool>,
    },
    Shutdown,
}

struct JsPlugin {
    name: String,
    runtime: JsRuntime,
}

/// Public API. Send + Sync (the Sender is Send + Sync).
pub struct JsPlugins {
    tx: Sender<JsCommand>,
    handle: Option<thread::JoinHandle<()>>,
}

// Sender<T: Send> is Send + Sync. JsCommand contains only Send types.
unsafe impl Sync for JsPlugins {}

const RUNTIME_JS: &str = r#"
globalThis.__stoke_hooks = { pre_request: [], prompt_filter: [], post_response: [] };

function registerPlugin(hooks) {
  if (hooks.pre_request) globalThis.__stoke_hooks.pre_request.push(hooks.pre_request);
  if (hooks.prompt_filter) globalThis.__stoke_hooks.prompt_filter.push(hooks.prompt_filter);
  if (hooks.post_response) globalThis.__stoke_hooks.post_response.push(hooks.post_response);
}

globalThis.__stoke_run = function(hookType, dataJson) {
  const hooks = globalThis.__stoke_hooks[hookType];
  let data = JSON.parse(dataJson);
  for (const hook of hooks) {
    try {
      const result = hook(data);
      if (result && typeof result.then === 'function') {
        throw new Error('Asynchronous JS policy hooks are not supported');
      }
      if (result && result.block) {
        return JSON.stringify({ __blocked: true, reason: result.block });
      }
      if (result) {
        data = { ...data, ...result };
      }
    } catch (e) {
      return JSON.stringify({ __error: (e && e.message) || String(e) });
    }
  }
  return JSON.stringify(data);
};
"#;

impl JsPlugins {
    pub fn load(paths: &[String]) -> Result<Self, String> {
        let (tx, rx) = channel::<JsCommand>();

        // Pre-read plugin files on the main thread.
        let mut plugin_codes: Vec<(String, String)> = Vec::new();
        for path in paths {
            if path.is_empty() {
                return Err("Configured JS plugin path is empty".to_string());
            }
            let code = std::fs::read_to_string(path)
                .map_err(|e| format!("Failed to read JS plugin {}: {}", path, e))?;
            let name = Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("plugin")
                .to_string();
            plugin_codes.push((name, code));
        }

        // Barrier ensures the thread has finished loading before is_empty() returns.
        let barrier = std::sync::Arc::new(Barrier::new(2));
        let barrier_clone = barrier.clone();
        let (startup_tx, startup_rx) = channel::<Result<(), String>>();

        let handle = thread::spawn(move || {
            let mut plugins: Vec<JsPlugin> = Vec::new();

            for (name, user_code) in &plugin_codes {
                match Self::create_plugin(name, user_code) {
                    Ok(p) => {
                        tracing::info!("Loaded JS plugin: {}", name);
                        plugins.push(p);
                    }
                    Err(e) => {
                        let _ = startup_tx.send(Err(e));
                        barrier_clone.wait();
                        return;
                    }
                }
            }

            let _ = startup_tx.send(Ok(()));
            // Signal that loading is complete.
            barrier_clone.wait();

            while let Ok(cmd) = rx.recv() {
                match cmd {
                    JsCommand::Shutdown => break,
                    JsCommand::IsEmpty { reply } => {
                        let _ = reply.send(plugins.is_empty());
                    }
                    JsCommand::PreRequest {
                        model,
                        routing,
                        messages,
                        reply,
                    } => {
                        let result =
                            Self::handle_pre_request(&mut plugins, &model, &routing, &messages, "");
                        let _ = reply.send(
                            serde_json::to_string(&Self::encode_pre_request(result))
                                .unwrap_or_default(),
                        );
                    }
                    JsCommand::PromptFilter {
                        messages,
                        model,
                        reply,
                    } => {
                        let result =
                            Self::handle_prompt_filter(&mut plugins, &messages, &model, "");
                        let _ = reply.send(
                            serde_json::to_string(&Self::encode_prompt_filter(result))
                                .unwrap_or_default(),
                        );
                    }
                    JsCommand::PostResponse {
                        model,
                        response,
                        cost_usd,
                        elapsed_ms,
                        reply,
                    } => {
                        let result = Self::handle_post_response(
                            &mut plugins,
                            &model,
                            &response,
                            cost_usd,
                            elapsed_ms,
                            "",
                        );
                        let _ = reply.send(
                            serde_json::to_string(&Self::encode_post_response(result))
                                .unwrap_or_default(),
                        );
                    }
                }
            }

            // V8 isolates are entered on creation and must be dropped LIFO.
            while let Some(plugin) = plugins.pop() {
                drop(plugin);
            }
        });

        // Wait for the JS thread to finish loading plugins before returning.
        barrier.wait();

        match startup_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let _ = handle.join();
                return Err(error);
            }
            Err(error) => {
                let _ = handle.join();
                return Err(format!("JS plugin startup channel error: {error}"));
            }
        }

        Ok(Self {
            tx,
            handle: Some(handle),
        })
    }

    fn create_plugin(name: &str, user_code: &str) -> Result<JsPlugin, String> {
        // V8's default platform uses memory protection keys on PKU-capable
        // Linux hosts: every thread that uses V8 must descend from the thread
        // that initialized it. Production has exactly one JS thread, but each
        // test spawns its own from a libtest worker, and those threads are
        // siblings, so a later isolate faults (SIGSEGV). Tests therefore
        // initialize the unprotected platform first; later calls are no-ops.
        #[cfg(test)]
        JsRuntime::init_platform(
            Some(v8::new_unprotected_default_platform(0, false).make_shared()),
            false,
        );
        let mut runtime = JsRuntime::new(RuntimeOptions {
            ..Default::default()
        });

        runtime
            .execute_script("runtime.js", RUNTIME_JS.to_string())
            .map_err(|e| format!("Failed to init JS runtime: {}", e))?;

        let wrapper = format!(
            r#"
(function() {{
  const module = {{ exports: {{}} }};
  {}
  if (module.exports && Object.keys(module.exports).length > 0) {{
    registerPlugin(module.exports);
  }}
}})();
"#,
            user_code
        );

        runtime
            .execute_script("plugin.js", wrapper)
            .map_err(|e| format!("Failed to load JS plugin {}: {}", name, e))?;

        let hook_check = runtime
            .execute_script(
                "plugin-validation.js",
                "JSON.stringify(globalThis.__stoke_hooks.pre_request.length > 0 || globalThis.__stoke_hooks.prompt_filter.length > 0 || globalThis.__stoke_hooks.post_response.length > 0);".to_string(),
            )
            .map_err(|e| format!("Failed to validate JS plugin {}: {}", name, e))?;
        let hook_check = {
            let context = runtime.main_context();
            let mut scope = runtime.handle_scope();
            let context_local = v8::Local::new(&mut scope, context);
            let mut cs = v8::ContextScope::new(&mut scope, context_local);
            v8::Local::new(&mut cs, hook_check)
                .to_string(&mut cs)
                .ok_or_else(|| format!("Failed to validate JS plugin {} hooks", name))?
                .to_rust_string_lossy(&mut cs)
        };
        if hook_check != "true" {
            return Err(format!(
                "JS plugin {} must register at least one supported hook",
                name
            ));
        }

        Ok(JsPlugin {
            name: name.to_string(),
            runtime,
        })
    }

    fn run_hook(plugin: &mut JsPlugin, hook_type: &str, input: &Value) -> Result<String, String> {
        let input_json = serde_json::to_string(input)
            .map_err(|e| format!("Failed to serialize plugin input: {}", e))?;

        let escaped_json = input_json
            .replace('\\', "\\\\")
            .replace('\'', "\\'")
            .replace('\n', "\\n");
        let code = format!(
            "globalThis.__stoke_run('{}', '{}');",
            hook_type, escaped_json
        );

        let global = plugin
            .runtime
            .execute_script("hook.js", code)
            .map_err(|e| format!("JS plugin {} execution failed: {}", plugin.name, e))?;

        let context = plugin.runtime.main_context();
        let mut scope = plugin.runtime.handle_scope();
        let context_local = v8::Local::new(&mut scope, context);
        let mut cs = v8::ContextScope::new(&mut scope, context_local);
        let local = v8::Local::new(&mut cs, global);
        let local_str = local
            .to_string(&mut cs)
            .ok_or_else(|| format!("JS plugin {} returned non-string", plugin.name))?;
        Ok(local_str.to_rust_string_lossy(&mut cs))
    }

    // --- Internal handlers (run on JS thread) ---

    fn handle_pre_request(
        plugins: &mut [JsPlugin],
        model: &str,
        routing: &str,
        messages: &[Value],
        _api_key: &str,
    ) -> Result<
        (
            Option<String>,
            Option<String>,
            Option<Vec<String>>,
            Option<String>,
        ),
        String,
    > {
        let original_model = model.to_string();
        let original_routing = routing.to_string();
        let mut input = json!({ "model": model, "routing": routing, "messages": messages });
        for plugin in plugins {
            let result_str = Self::run_hook(plugin, "pre_request", &input)?;
            let result: Value = serde_json::from_str(&result_str)
                .map_err(|e| format!("JS plugin returned invalid JSON: {}", e))?;
            if let Some(error) = result.get("__error").and_then(Value::as_str) {
                return Err(format!("JS plugin hook failed: {error}"));
            }
            if result.get("__blocked").and_then(Value::as_bool) == Some(true) {
                let reason = result
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("blocked");
                return Ok((None, None, None, Some(reason.to_string())));
            }
            input = result;
        }
        Ok((
            input
                .get("model")
                .and_then(Value::as_str)
                .filter(|v| *v != original_model)
                .map(str::to_owned),
            input
                .get("routing")
                .and_then(Value::as_str)
                .filter(|v| *v != original_routing)
                .map(str::to_owned),
            input.get("vote_models").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            }),
            input
                .get("block")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ))
    }

    fn handle_prompt_filter(
        plugins: &mut [JsPlugin],
        messages: &[Value],
        model: &str,
        _api_key: &str,
    ) -> Result<(Option<Vec<Value>>, Option<String>), String> {
        let original = json!(messages);
        let mut input = json!({ "messages": messages, "model": model });
        for plugin in plugins {
            let result_str = Self::run_hook(plugin, "prompt_filter", &input)?;
            let result: Value = serde_json::from_str(&result_str)
                .map_err(|e| format!("JS plugin returned invalid JSON: {}", e))?;
            if let Some(error) = result.get("__error").and_then(Value::as_str) {
                return Err(format!("JS plugin hook failed: {error}"));
            }
            if result.get("__blocked").and_then(Value::as_bool) == Some(true) {
                let reason = result
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("blocked");
                return Ok((
                    input.get("messages").and_then(Value::as_array).cloned(),
                    Some(reason.to_string()),
                ));
            }
            if let Some(block) = result.get("block").and_then(Value::as_str) {
                return Ok((
                    input.get("messages").and_then(Value::as_array).cloned(),
                    Some(block.to_string()),
                ));
            }
            input = result;
        }
        let changed = input.get("messages") != Some(&original);
        Ok((
            input
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .filter(|_| changed),
            None,
        ))
    }

    fn handle_post_response(
        plugins: &mut [JsPlugin],
        model: &str,
        response: &Value,
        cost_usd: f64,
        elapsed_ms: u64,
        _api_key: &str,
    ) -> Result<Option<Value>, String> {
        let mut input = json!({ "model": model, "response": response, "cost_usd": cost_usd, "elapsed_ms": elapsed_ms });
        for plugin in plugins {
            let result_str = Self::run_hook(plugin, "post_response", &input)?;
            let result: Value = serde_json::from_str(&result_str)
                .map_err(|e| format!("JS plugin returned invalid JSON: {}", e))?;
            if let Some(error) = result.get("__error").and_then(Value::as_str) {
                return Err(format!("JS plugin hook failed: {error}"));
            }
            if result.get("__blocked").and_then(Value::as_bool) == Some(true) {
                return Err("post_response blocked by required JS policy".to_string());
            }
            input = result;
        }
        Ok(input.get("response").filter(|v| *v != response).cloned())
    }

    // --- Encoders for channel serialization ---

    fn encode_pre_request(
        r: Result<
            (
                Option<String>,
                Option<String>,
                Option<Vec<String>>,
                Option<String>,
            ),
            String,
        >,
    ) -> Value {
        match r {
            Ok((model, routing, vote_models, block)) => json!({
                "ok": true,
                "model": model,
                "routing": routing,
                "vote_models": vote_models,
                "block": block,
            }),
            Err(e) => json!({ "ok": false, "error": e }),
        }
    }

    fn encode_prompt_filter(r: Result<(Option<Vec<Value>>, Option<String>), String>) -> Value {
        match r {
            Ok((messages, block)) => json!({
                "ok": true,
                "messages": messages,
                "block": block,
            }),
            Err(e) => json!({ "ok": false, "error": e }),
        }
    }

    fn encode_post_response(r: Result<Option<Value>, String>) -> Value {
        match r {
            Ok(Some(response)) => json!({ "ok": true, "response": response }),
            Ok(None) => json!({ "ok": true }),
            Err(e) => json!({ "ok": false, "error": e }),
        }
    }

    // --- Public API (Send + Sync, communicates via channels) ---

    pub fn is_empty(&self) -> bool {
        let (tx, rx) = channel();
        if self.tx.send(JsCommand::IsEmpty { reply: tx }).is_err() {
            return false; // unavailable required policies are not an empty configuration
        }
        rx.recv().unwrap_or(false)
    }

    pub fn pre_request(
        &self,
        model: &str,
        routing: &str,
        messages: &[Value],
        api_key: &str,
    ) -> Result<
        (
            Option<String>,
            Option<String>,
            Option<Vec<String>>,
            Option<String>,
        ),
        String,
    > {
        let (tx, rx) = channel();
        self.tx
            .send(JsCommand::PreRequest {
                model: model.to_string(),
                routing: routing.to_string(),
                messages: messages.to_vec(),
                reply: tx,
            })
            .map_err(|e| format!("JS thread channel error: {}", e))?;

        let result_str = rx
            .recv()
            .map_err(|e| format!("JS thread reply error: {}", e))?;
        let result: Value =
            serde_json::from_str(&result_str).map_err(|e| format!("Invalid reply: {}", e))?;

        if result.get("ok").and_then(|v| v.as_bool()) == Some(false) {
            return Err(result
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string());
        }

        Ok((
            result
                .get("model")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            result
                .get("routing")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            result
                .get("vote_models")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                }),
            result
                .get("block")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
        ))
    }

    pub fn prompt_filter(
        &self,
        messages: &[Value],
        model: &str,
        api_key: &str,
    ) -> Result<(Option<Vec<Value>>, Option<String>), String> {
        let (tx, rx) = channel();
        self.tx
            .send(JsCommand::PromptFilter {
                messages: messages.to_vec(),
                model: model.to_string(),
                reply: tx,
            })
            .map_err(|e| format!("JS thread channel error: {}", e))?;

        let result_str = rx
            .recv()
            .map_err(|e| format!("JS thread reply error: {}", e))?;
        let result: Value =
            serde_json::from_str(&result_str).map_err(|e| format!("Invalid reply: {}", e))?;

        if result.get("ok").and_then(|v| v.as_bool()) == Some(false) {
            return Err(result
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string());
        }

        Ok((
            result
                .get("messages")
                .and_then(|v| v.as_array())
                .map(|a| a.clone()),
            result
                .get("block")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
        ))
    }

    pub fn post_response(
        &self,
        model: &str,
        response: &Value,
        cost_usd: f64,
        elapsed_ms: u64,
        api_key: &str,
    ) -> Result<Option<Value>, String> {
        let (tx, rx) = channel();
        self.tx
            .send(JsCommand::PostResponse {
                model: model.to_string(),
                response: response.clone(),
                cost_usd,
                elapsed_ms,
                reply: tx,
            })
            .map_err(|e| format!("JS thread channel error: {}", e))?;

        let result_str = rx
            .recv()
            .map_err(|e| format!("JS thread reply error: {}", e))?;
        let result: Value =
            serde_json::from_str(&result_str).map_err(|e| format!("Invalid reply: {}", e))?;

        if result.get("ok").and_then(|v| v.as_bool()) == Some(false) {
            return Err(result
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string());
        }

        Ok(result.get("response").cloned())
    }
}

impl Drop for JsPlugins {
    fn drop(&mut self) {
        let _ = self.tx.send(JsCommand::Shutdown);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_PLUGIN_TEST: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn test_load_empty() {
        let plugins = JsPlugins::load(&[]);
        assert!(plugins.is_ok());
        assert!(plugins.unwrap().is_empty());
    }

    fn load_plugins(codes: &[&str]) -> JsPlugins {
        let id = NEXT_PLUGIN_TEST.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("stoke-js-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let paths: Vec<String> = codes
            .iter()
            .enumerate()
            .map(|(i, code)| {
                let p = base.join(format!("{i}.js"));
                std::fs::write(&p, code).unwrap();
                p.to_string_lossy().into_owned()
            })
            .collect();
        let result = JsPlugins::load(&paths).unwrap();
        for p in paths {
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_dir(base);
        result
    }

    #[test]
    fn two_plugins_compose_each_hook() {
        let p=load_plugins(&[
            "module.exports={pre_request:()=>({model:'one'}),prompt_filter:c=>({messages:[...c.messages,{content:'one'}]}),post_response:c=>({response:{...c.response,one:true}})};",
            "module.exports={pre_request:c=>({routing:c.model,vote_models:[c.model]}),prompt_filter:c=>({messages:[...c.messages,{content:c.messages[0].content}]}),post_response:c=>({response:{...c.response,two:c.response.one}})};"
        ]);
        let r = p
            .pre_request("original", "route", &[], "gateway-secret")
            .unwrap();
        assert_eq!(r.0.as_deref(), Some("one"));
        assert_eq!(r.1.as_deref(), Some("one"));
        assert_eq!(r.2, Some(vec!["one".into()]));
        let (m, b) = p.prompt_filter(&[], "m", "gateway-secret").unwrap();
        assert_eq!(b, None);
        assert_eq!(m.unwrap().len(), 2);
        let out = p
            .post_response("m", &json!({}), 0.0, 1, "gateway-secret")
            .unwrap()
            .unwrap();
        assert_eq!(out["two"], true);
    }

    #[test]
    fn gateway_key_is_not_in_js_context() {
        let p = load_plugins(&[
            "module.exports={pre_request:c=>('api_key' in c?{block:'leaked'}:{model:'safe'})};",
        ]);
        assert_eq!(
            p.pre_request("m", "r", &[], "gateway-secret").unwrap().3,
            None
        );
    }

    #[test]
    fn block_reason_stops_pre_request_and_prompt_filter_chains() {
        let p = load_plugins(&[
            "module.exports={pre_request:()=>({block:'pre blocked'}),prompt_filter:()=>({block:'prompt blocked'})};",
            "module.exports={pre_request:()=>({model:'too late'}),prompt_filter:c=>({messages:[...c.messages,{content:'too late'}]})};",
        ]);

        assert_eq!(
            p.pre_request("m", "r", &[], "gateway-secret")
                .unwrap()
                .3
                .as_deref(),
            Some("pre blocked")
        );
        let (messages, block) = p.prompt_filter(&[], "m", "gateway-secret").unwrap();
        assert_eq!(messages, Some(vec![]));
        assert_eq!(block.as_deref(), Some("prompt blocked"));
    }
}


#[cfg(test)]
mod security_regression_tests {
    use super::*;
    use std::sync::Mutex;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_load_empty() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let plugins = JsPlugins::load(&[]);
        assert!(plugins.is_ok());
        assert!(plugins.unwrap().is_empty());
    }

    fn write_plugin(source: &str) -> String {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("stoke-js-plugin-{stamp}.js"));
        std::fs::write(&path, source).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn configured_plugin_without_supported_hook_is_an_error() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sources = [
            "",
            "   \n\t",
            "module.exports = {};",
            "const helper = 1;",
            "module.exports = { unknown(input) { return input; } };",
        ];

        for source in sources {
            let path = write_plugin(source);
            let result = JsPlugins::load(&[path.clone()]);
            let _ = std::fs::remove_file(&path);
            assert!(
                result.is_err(),
                "configured plugin without a supported hook must fail: {source:?}"
            );
        }
    }

    #[test]
    fn second_plugin_can_block_after_first_plugin_updates_input() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let first = write_plugin(
            r#"module.exports = {
                pre_request(input) { return { ...input, model: "first-model" }; }
            };"#,
        );
        let second = write_plugin(
            r#"module.exports = {
                pre_request(input) { return { ...input, block: "explicit deny" }; }
            };"#,
        );
        let plugins = JsPlugins::load(&[first.clone(), second.clone()]).unwrap();
        let result = plugins
            .pre_request("original", "single", &[], "key")
            .unwrap();
        assert_eq!(result.0.as_deref(), None);
        assert_eq!(result.3.as_deref(), Some("explicit deny"));
        let _ = std::fs::remove_file(first);
        let _ = std::fs::remove_file(second);
    }

    #[test]
    fn later_identity_plugin_preserves_prior_prompt_redaction() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let redact = write_plugin(
            r#"module.exports = {
                prompt_filter(input) {
                    return { ...input, messages: input.messages.map(m => ({ ...m, content: "[REDACTED]" })) };
                }
            };"#,
        );
        let identity = write_plugin(
            r#"module.exports = {
                prompt_filter(input) { return input; }
            };"#,
        );
        let plugins = JsPlugins::load(&[redact.clone(), identity.clone()]).unwrap();
        let messages = vec![json!({"role":"user", "content":"email@example.com"})];
        let result = plugins.prompt_filter(&messages, "model", "key").unwrap();
        assert_eq!(result.0.unwrap()[0]["content"], "[REDACTED]");
        let _ = std::fs::remove_file(redact);
        let _ = std::fs::remove_file(identity);
    }

    #[test]
    fn hook_exceptions_fail_closed_for_every_policy_stage() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let throwing = write_plugin(
            r#"module.exports = {
                pre_request(_input) { throw new Error("pre failure"); },
                prompt_filter(_input) { throw new Error("filter failure"); },
                post_response(_input) { throw new Error("post failure"); }
            };"#,
        );
        let later = write_plugin(
            r#"module.exports = {
                pre_request(input) { return { ...input, model: "after-error" }; },
                prompt_filter(input) { return input; },
                post_response(input) { return input; }
            };"#,
        );
        let plugins = JsPlugins::load(&[throwing.clone(), later.clone()]).unwrap();
        assert!(plugins.pre_request("original", "single", &[], "key").is_err());
        assert!(plugins.prompt_filter(&[], "original", "key").is_err());
        assert!(plugins.post_response("original", &json!({}), 0.0, 0, "key").is_err());
        let _ = std::fs::remove_file(throwing);
        let _ = std::fs::remove_file(later);
    }

    #[test]
    fn closed_policy_worker_is_not_reported_as_empty() {
        let (tx, rx) = channel();
        drop(rx);
        let plugins = JsPlugins { tx, handle: None };
        assert!(!plugins.is_empty(), "worker failure must not bypass required hooks");
        assert!(plugins.pre_request("original", "single", &[], "key").is_err());
    }

    #[test]
    fn asynchronous_policy_hooks_are_refused_instead_of_silently_ignored() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = write_plugin(
            r#"module.exports = {
                async pre_request(_input) { return { block: "deny" }; },
                async prompt_filter(_input) { return { block: "deny" }; },
                async post_response(_input) { return { block: "deny" }; }
            };"#,
        );
        let plugins = JsPlugins::load(&[path.clone()]).unwrap();
        assert!(plugins.pre_request("original", "single", &[], "key").is_err());
        assert!(plugins.prompt_filter(&[], "original", "key").is_err());
        assert!(plugins.post_response("original", &json!({}), 0.0, 0, "key").is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn partial_hook_overrides_preserve_context_for_later_policies() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let first = write_plugin(
            r#"module.exports = {
                pre_request(_input) { return { model: "guarded" }; },
                prompt_filter(_input) { return { messages: [{role: "user", content: "clean"}] }; },
                post_response(_input) { return { response: {safe: true} }; }
            };"#,
        );
        let second = write_plugin(
            r#"module.exports = {
                pre_request(input) {
                    if (input.messages && input.messages[0].content === "secret") return {block: "context deny"};
                    return input;
                },
                prompt_filter(input) {
                    if (input.model === "guarded") return {block: "model deny"};
                    return input;
                },
                post_response(input) {
                    if (input.model === "guarded") return {block: "response deny"};
                    return input;
                }
            };"#,
        );
        let plugins = JsPlugins::load(&[first.clone(), second.clone()]).unwrap();
        let messages = vec![json!({"role": "user", "content": "secret"})];
        let pre = plugins.pre_request("original", "single", &messages, "key").unwrap();
        assert_eq!(pre.3.as_deref(), Some("context deny"));
        let filter = plugins.prompt_filter(&messages, "guarded", "key").unwrap();
        assert_eq!(filter.1.as_deref(), Some("model deny"));
        assert!(plugins.post_response("guarded", &json!({}), 0.0, 0, "key").is_err());
        let _ = std::fs::remove_file(first);
        let _ = std::fs::remove_file(second);
    }

    #[test]
    fn empty_configured_plugin_path_is_an_error_not_an_empty_policy_set() {
        assert!(JsPlugins::load(&[String::new()]).is_err());
    }

    #[test]
    fn plugin_load_error_is_returned_to_the_caller() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let invalid = write_plugin("module.exports = { pre_request(;");
        let result = JsPlugins::load(&[invalid.clone()]);
        assert!(result.is_err(), "invalid configured plugin must not disappear");
        let _ = std::fs::remove_file(invalid);
    }

    #[test]
    fn pre_only_plugin_preserves_absent_public_post_response() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = write_plugin(
            r#"module.exports = {
                pre_request(input) { return input; }
            };"#,
        );
        let plugins = JsPlugins::load(&[path.clone()]).unwrap();
        let response = json!({"id": "response-1", "content": "unchanged"});
        assert_eq!(
            plugins
                .post_response("model", &response, 0.0, 1, "key")
                .unwrap(),
            None
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn identity_post_plugin_preserves_absent_public_post_response() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = write_plugin(
            r#"module.exports = {
                post_response(input) { return input; }
            };"#,
        );
        let plugins = JsPlugins::load(&[path.clone()]).unwrap();
        let response = json!({"id": "response-2", "content": "unchanged"});
        assert_eq!(
            plugins
                .post_response("model", &response, 0.0, 1, "key")
                .unwrap(),
            None
        );
        let _ = std::fs::remove_file(path);
    }
}