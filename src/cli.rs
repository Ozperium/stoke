use std::os::unix::process::CommandExt;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();

    if args.len() < 2 {
        print_usage();
        return ExitCode::FAILURE;
    }

    match args[1].as_str() {
        "init" => cli_init(&args[2..]),
        "setup" => cli_setup(&args[2..]),
        "serve" => cli_serve(&args[2..]),
        "route" => cli_route(&args[2..]),
        "bench" => cli_bench(&args[2..]),
        "models" => cli_models(&args[2..]),
        "login-claude" => cli_login_claude(&args[2..]),
        "ledger" => stoke::ledger::cli_main(&args[2..]),
        "pricing" => cli_pricing(&args[2..]),
        "routes" => cli_routes(&args[2..]),
        "mcp" => cli_mcp(&args[2..]),
        "version" | "--version" | "-V" => {
            println!("stoke {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        "--help" | "-h" | "help" => {
            print_usage();
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("Unknown command: {}", args[1]);
            print_usage();
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    eprintln!(
        "Stoke — the firewall for AI agent spend.\n\
         Runaway-loop detection, rate limits, and local-first routing.\n\n\
         Usage: stoke <command> [options]\n\n\
         Commands:\n  \
           init     Generate stoke.toml config\n  \
           setup    Guided local setup (config + API key)\n  \
           serve    Start the Stoke proxy server\n  \
           route    Send a chat request through Stoke\n  \
           routes   List configured route profiles\n  \
           models   List available models\n  \
          login-claude  Sign in with your Claude subscription (or --status)\n  \
          ledger    Durable ledger: status, reconcile (crash recovery)\n  \
           pricing  Show model pricing\n  \
           mcp      MCP stdio server for agents (bridges to the gateway's /mcp)\n  \
           version  Show version\n\n\
         Quick start:\n  \
           stoke init          # generate config\n  \
           stoke serve          # start proxy on :8787\n  \
           stoke route -m <model> -p 'def add(a, b):'\n\n\
         Environment:\n  \
           STOKE_URL     Proxy URL (default: http://127.0.0.1:8787)\n  \
           STOKE_HOME    Path to Stoke project root\n  \
           STOKE_API_KEYS  Comma-separated API keys for auth\n  \
           STOKE_SEMANTIC_CACHE  Set to enable semantic cache\n\n\
         Full docs: https://github.com/Ozperium/stoke"
    );
}

/// `stoke-cli mcp`: an MCP stdio transport for the gateway's management
/// endpoint. Each newline-delimited JSON-RPC message from stdin is POSTed to
/// `/mcp` with the transport headers derived from the message itself, and the
/// reply is written to stdout. Both protocol eras pass through unchanged: the
/// gateway is the single implementation, so stdio and HTTP clients see the
/// same tools, auth and audit log. The admin key comes from STOKE_ADMIN_KEY
/// and is never written to stdout.
fn cli_mcp(args: &[String]) -> ExitCode {
    use std::io::{BufRead, Write};

    let mut url = std::env::var("STOKE_MCP_URL").unwrap_or_else(|_| format!("{}/mcp", proxy_url().trim_end_matches('/')));
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--url" if i + 1 < args.len() => {
                url = args[i + 1].clone();
                i += 2;
            }
            "--help" | "-h" => {
                eprintln!(
                    "Usage: stoke-cli mcp [--url URL]\n\n\
                     MCP stdio server (protocol 2026-07-28 and 2025-era initialize clients).\n\
                     Forwards to the running gateway's /mcp endpoint.\n\n\
                     Environment:\n  \
                       STOKE_ADMIN_KEY  admin credential (required; not an app key)\n  \
                       STOKE_MCP_URL    endpoint (default: $STOKE_URL/mcp or http://127.0.0.1:8787/mcp)"
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("stoke-cli mcp: unknown option {other}");
                return ExitCode::FAILURE;
            }
        }
    }
    let Some(key) = std::env::var("STOKE_ADMIN_KEY").ok().map(|k| k.trim().to_string()).filter(|k| !k.is_empty()) else {
        eprintln!("stoke-cli mcp: STOKE_ADMIN_KEY is not set");
        return ExitCode::FAILURE;
    };
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(120))
        .redirects(0)
        .build();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    // Legacy clients negotiate once via initialize; later requests carry no
    // per-request version, so the bridge mirrors the negotiated one.
    let mut negotiated: Option<String> = None;
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let msg: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                let err = serde_json::json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}});
                let _ = writeln!(stdout, "{err}");
                let _ = stdout.flush();
                continue;
            }
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|m| m.as_str()).map(str::to_string);
        let meta_version = msg
            .pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let mut request = agent
            .post(&url)
            .set("content-type", "application/json")
            .set("accept", "application/json, text/event-stream")
            .set("authorization", &format!("Bearer {key}"));
        if let Some(version) = meta_version.as_ref().or(negotiated.as_ref()) {
            if method.as_deref() != Some("initialize") {
                request = request.set("mcp-protocol-version", version);
            }
        }
        if let Some(m) = &method {
            request = request.set("mcp-method", m);
            if matches!(m.as_str(), "tools/call" | "prompts/get" | "resources/read") {
                let field = if m == "resources/read" { "uri" } else { "name" };
                if let Some(name) = msg.pointer(&format!("/params/{field}")).and_then(|v| v.as_str()) {
                    request = request.set("mcp-name", &mcp_header_value(name));
                }
            }
        }
        let (status, body) = match request.send_string(&line) {
            Ok(resp) => (resp.status(), resp.into_string().unwrap_or_default()),
            Err(ureq::Error::Status(code, resp)) => (code, resp.into_string().unwrap_or_default()),
            Err(e) => {
                if let Some(id) = id {
                    let err = serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603,
                        "message": format!("Stoke gateway unreachable at {url}: {}", e.kind())}});
                    let _ = writeln!(stdout, "{err}");
                    let _ = stdout.flush();
                }
                continue;
            }
        };
        let Some(id) = id else { continue }; // notification: nothing to relay
        let parsed: Option<serde_json::Value> = serde_json::from_str(&body).ok();
        let out = match parsed {
            Some(v) if v.get("jsonrpc").is_some() => {
                if method.as_deref() == Some("initialize") {
                    negotiated = v.pointer("/result/protocolVersion").and_then(|p| p.as_str()).map(str::to_string);
                }
                v
            }
            other => {
                let detail = other
                    .as_ref()
                    .and_then(|v| v.get("error"))
                    .and_then(|e| e.as_str())
                    .unwrap_or("unexpected response")
                    .to_string();
                serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603,
                    "message": format!("Stoke gateway returned HTTP {status}: {detail}")}})
            }
        };
        let _ = writeln!(stdout, "{out}");
        let _ = stdout.flush();
    }
    ExitCode::SUCCESS
}

/// MCP header value encoding: plain visible ASCII, else `=?base64?…?=`.
fn mcp_header_value(value: &str) -> String {
    use base64::Engine;
    let plain = !value.is_empty()
        && value.bytes().all(|b| (0x20..=0x7e).contains(&b))
        && value.trim() == value
        && !(value.starts_with("=?base64?") && value.ends_with("?="));
    if plain {
        value.to_string()
    } else {
        format!("=?base64?{}?=", base64::engine::general_purpose::STANDARD.encode(value.as_bytes()))
    }
}

fn proxy_url() -> String {
    std::env::var("STOKE_URL").unwrap_or_else(|_| "http://127.0.0.1:8787".to_string())
}

fn cli_route(args: &[String]) -> ExitCode {
    let mut model = String::new();
    let mut prompt = String::new();
    let mut routing = String::from("single");
    let mut vote_models = String::new();
    let mut temperature = 0.0f64;
    let mut max_tokens = 8192u32;
    let mut stream = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--model" | "-m" => {
                i += 1;
                if i < args.len() {
                    model = args[i].clone();
                }
            }
            "--prompt" | "-p" => {
                i += 1;
                if i < args.len() {
                    prompt = args[i].clone();
                }
            }
            "--routing" | "-r" => {
                i += 1;
                if i < args.len() {
                    routing = args[i].clone();
                }
            }
            "--vote-models" => {
                i += 1;
                if i < args.len() {
                    vote_models = args[i].clone();
                }
            }
            "--temperature" | "-t" => {
                i += 1;
                if i < args.len() {
                    temperature = args[i].parse().unwrap_or(0.0);
                }
            }
            "--max-tokens" => {
                i += 1;
                if i < args.len() {
                    max_tokens = args[i].parse().unwrap_or(8192);
                }
            }
            "--stream" | "-s" => {
                stream = true;
            }
            "--help" | "-h" => {
                eprintln!(
                    "stoke route — send a chat request through Stoke\n\n\
                     Options:\n  \
                       --model, -m       Model name (required)\n  \
                       --prompt, -p      Prompt text (required)\n  \
                       --routing, -r     Routing pattern: single, cascade, self_consistency\n  \
                       --vote-models     Comma-separated models for multi-model patterns\n  \
                       --temperature, -t Sampling temperature (default: 0.0)\n  \
                       --max-tokens      Max tokens to generate (default: 8192)\n  \
                       --stream, -s      Stream response (SSE)"
                );
                return ExitCode::SUCCESS;
            }
            _ => {
                eprintln!("Unknown option: {}", args[i]);
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    if model.is_empty() || prompt.is_empty() {
        eprintln!("Error: --model and --prompt are required");
        return ExitCode::FAILURE;
    }

    let url = format!("{}/v1/chat/completions", proxy_url());

    let mut payload = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "temperature": temperature,
        "max_tokens": max_tokens,
        "stream": stream,
    });

    if routing != "single" {
        payload["routing"] = serde_json::Value::String(routing.clone());
    }
    if !vote_models.is_empty() {
        payload["vote_models"] = serde_json::Value::Array(
            vote_models
                .split(',')
                .map(|s| serde_json::Value::String(s.trim().to_string()))
                .collect(),
        );
    }

    if stream {
        // For streaming, pipe SSE via curl with explicit args (no shell)
        let payload_str = payload.to_string();
        let _ = std::process::Command::new("curl")
            .arg("-s")
            .arg("-N")
            .arg(&url)
            .arg("-H")
            .arg("Content-Type: application/json")
            .arg("-d")
            .arg(&payload_str)
            .status();
    } else {
        match ureq::post(&url).send_json(payload) {
            Ok(resp) => {
                let body: serde_json::Value = resp.into_json().unwrap_or_default();
                if let Some(content) = body["choices"][0]["message"]["content"].as_str() {
                    println!("{}", content);
                } else {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&body).unwrap_or_default()
                    );
                }
                if let Some(cost) = body.get("stoke_cost") {
                    eprintln!(
                        "\n[Stoke] cost: ${:.6}",
                        cost["cost_usd"].as_f64().unwrap_or(0.0)
                    );
                }
            }
            Err(e) => {
                eprintln!("Error: {}", e);
                return ExitCode::FAILURE;
            }
        }
    }

    ExitCode::SUCCESS
}

fn cli_bench(args: &[String]) -> ExitCode {
    // Delegate to the Python benchmark script
    let script_path = std::env::var("STOKE_HOME")
        .map(|h| format!("{}/benchmarks/run_benchmark.py", h))
        .unwrap_or_else(|_| {
            // Try relative to the binary location
            let exe = std::env::current_exe().unwrap_or_default();
            let dir = exe.parent().unwrap_or(std::path::Path::new("."));
            format!("{}/../../benchmarks/run_benchmark.py", dir.display())
        });

    let py_args: Vec<String> = args
        .iter()
        .filter(|a| a.as_str() != "--help" && a.as_str() != "-h")
        .cloned()
        .collect();

    if args
        .iter()
        .any(|a| a.as_str() == "--help" || a.as_str() == "-h")
    {
        eprintln!(
            "stoke bench — run HumanEval benchmark\n\n\
             Delegates to benchmarks/run_benchmark.py. All arguments are forwarded.\n\n\
             Common options:\n  \
               --model         Model to test (required)\n  \
               --routing       Routing pattern (single, cascade, self_consistency, etc.)\n  \
               --limit         Number of problems (default 20, max 164)\n  \
               --dataset       humaneval or humanevalplus\n  \
               --vote-models   Comma-separated models for multi-model patterns\n  \
               --temperatures  Comma-separated temps for self_consistency\n  \
               --refine-rounds Refine rounds for best_of_n\n  \
               --output        Save results JSON to this path\n\n\
             Environment:\n  \
               STOKE_HOME   Path to Stoke project root (for finding benchmarks/)"
        );
        return ExitCode::SUCCESS;
    }

    let status = std::process::Command::new("python3")
        .arg(&script_path)
        .args(&py_args)
        .status();

    match status {
        Ok(s) if s.success() => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("Error: {}", e);
            ExitCode::FAILURE
        }
    }
}

fn cli_models(_args: &[String]) -> ExitCode {
    let url = format!("{}/v1/models", proxy_url());
    match ureq::get(&url).call() {
        Ok(resp) => {
            let body: serde_json::Value = resp.into_json().unwrap_or_default();
            if let Some(data) = body["data"].as_array() {
                for m in data {
                    println!(
                        "{}  ({})",
                        m["id"].as_str().unwrap_or("?"),
                        m["provider"].as_str().unwrap_or("?")
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Error: {}", e);
            ExitCode::FAILURE
        }
    }
}

fn cli_pricing(_args: &[String]) -> ExitCode {
    let url = format!("{}/v1/pricing", proxy_url());
    match ureq::get(&url).call() {
        Ok(resp) => {
            let body: serde_json::Value = resp.into_json().unwrap_or_default();
            if let Some(prices) = body["pricing"].as_array() {
                println!(
                    "{:<30} {:>12} {:>12} {}",
                    "MODEL", "IN/1M", "OUT/1M", "LOCAL"
                );
                println!("{}", "-".repeat(65));
                for p in prices {
                    let local = p["local"].as_bool().unwrap_or(false);
                    println!(
                        "{:<30} {:>12.4} {:>12.4} {}",
                        p["model"].as_str().unwrap_or("?"),
                        p["input_per_1m"].as_f64().unwrap_or(0.0),
                        p["output_per_1m"].as_f64().unwrap_or(0.0),
                        if local { "yes" } else { "no" }
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Error: {}", e);
            ExitCode::FAILURE
        }
    }
}

fn cli_routes(_args: &[String]) -> ExitCode {
    let url = format!("{}/v1/routes", proxy_url());
    match ureq::get(&url).call() {
        Ok(resp) => {
            let body: serde_json::Value = resp.into_json().unwrap_or_default();
            if let Some(routes) = body["routes"].as_array() {
                if routes.is_empty() {
                    println!("No route profiles configured. Use [[routes]] in stoke.toml.");
                    println!("Default endpoint: /v1/chat/completions (auto-route)");
                    return ExitCode::SUCCESS;
                }
                println!(
                    "{:<15} {:<30} {:<12} {:<20} {}",
                    "NAME", "PATH", "ROUTING", "MODEL", "BUILTINS"
                );
                println!("{}", "-".repeat(90));
                for r in routes {
                    let builtins = r["builtins"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str())
                                .collect::<Vec<_>>()
                                .join(",")
                        })
                        .unwrap_or_default();
                    println!(
                        "{:<15} {:<30} {:<12} {:<20} {}",
                        r["name"].as_str().unwrap_or("?"),
                        r["path"].as_str().unwrap_or("?"),
                        r["routing"].as_str().unwrap_or("?"),
                        r["model"].as_str().unwrap_or("auto"),
                        builtins,
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Error: {} (is the proxy running? try 'stoke serve')", e);
            ExitCode::FAILURE
        }
    }
}

fn discover_model_name(body: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get("models")?
        .as_array()?
        .first()?
        .get("name")?
        .as_str()
        .map(ToString::to_string)
}

fn discover_ollama_model(ollama_url: &str) -> Option<String> {
    let native = ollama_url.trim_end_matches('/').trim_end_matches("/v1");
    ureq::get(&format!("{}/api/tags", native))
        .timeout(std::time::Duration::from_secs(2))
        .call()
        .ok()
        .and_then(|response| response.into_string().ok())
        .and_then(|body| discover_model_name(&body))
}

fn prompt_line(label: &str, default: &str) -> String {
    use std::io::Write;

    if default.is_empty() {
        print!("{}: ", label);
    } else {
        print!("{} [{}]: ", label, default);
    }
    let _ = std::io::stdout().flush();

    let mut value = String::new();
    if std::io::stdin().read_line(&mut value).is_err() {
        return default.to_string();
    }
    let value = value.trim();
    if value.is_empty() {
        default.to_string()
    } else {
        value.to_string()
    }
}

fn render_setup_config(model: &str, ollama_url: &str, bind_all: bool) -> String {
    let host = if bind_all { "0.0.0.0" } else { "127.0.0.1" };
    let quote = |value: &str| value.replace('\\', "\\\\").replace('"', "\\\"");

    format!(
        r#"# Stoke — generated by `stoke setup`
# Load .env before starting: set -a; . ./.env; set +a
routing = "single"
default_model = "{}"

[server]
host = "{}"
port = 8787

[[providers]]
name = "ollama"
type = "openai_compatible"
base_url = "{}"
api_key = "ollama-local"
tier = "local"

[limits]
max_n_samples = 5
max_vote_models = 5
allow_caller_routing = false
assumed_max_output_tokens = 2048
"#,
        quote(model),
        host,
        quote(ollama_url),
    )
}


fn generate_api_key() -> Result<String, String> {
    use std::io::Read;

    let mut bytes = [0u8; 24];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|error| format!("could not generate API key: {}", error))?;
    Ok(hex::encode(bytes))
}

fn write_new_owner_file(path: &std::path::Path, content: &str) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)
        .map_err(|error| format!("could not create {}: {}", path.display(), error))?;
    if let Err(error) = file.write_all(content.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(format!("could not write {}: {}", path.display(), error));
    }
    Ok(())
}

fn write_setup_files(config_path: &std::path::Path, config: &str, env_path: &std::path::Path, env: &str, force: bool) -> Result<(), String> {
    if !force && (config_path.exists() || env_path.exists()) {
        return Err(format!(
            "{} or {} already exists; use --force to overwrite",
            config_path.display(),
            env_path.display()
        ));
    }
    let suffix = format!(".stoke-setup-{}", generate_api_key()?);
    let name = |p: &std::path::Path| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let ct = config_path.with_file_name(format!(".{}{}", name(config_path), suffix));
    let et = env_path.with_file_name(format!(".{}{}", name(env_path), suffix));
    write_new_owner_file(&ct, config)?;
    if let Err(e) = write_new_owner_file(&et, env) {
        let _ = std::fs::remove_file(&ct);
        return Err(e);
    }
    let cb = config_path.with_file_name(format!(".{}{}.bak", name(config_path), suffix));
    let eb = env_path.with_file_name(format!(".{}{}.bak", name(env_path), suffix));
    let mut bc = false; let mut be = false;
    let result = (|| -> Result<(), String> {
        if force && config_path.exists() {
            let _ = std::fs::remove_file(&cb);
            std::fs::rename(config_path, &cb).map_err(|e| e.to_string())?;
            bc = true;
        }
        if force && env_path.exists() {
            let _ = std::fs::remove_file(&eb);
            std::fs::rename(env_path, &eb).map_err(|e| e.to_string())?;
            be = true;
        }
        std::fs::rename(&ct, config_path).map_err(|e| e.to_string())?;
        std::fs::rename(&et, env_path).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_file(env_path);
        if bc { let _ = std::fs::rename(&cb, config_path); }
        if be { let _ = std::fs::rename(&eb, env_path); }
        let _ = std::fs::remove_file(&ct);
        let _ = std::fs::remove_file(&et);
        return Err(e);
    }
    let _ = std::fs::remove_file(cb);
    let _ = std::fs::remove_file(eb);
    Ok(())
}

fn cli_setup(args: &[String]) -> ExitCode {
    let mut ollama_url = String::new();
    let mut model = String::new();
    let mut output = "stoke.toml".to_string();
    let mut env_output = ".env".to_string();
    let mut bind_all = false;
    let mut force = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--ollama-url" => {
                i += 1;
                if i < args.len() {
                    ollama_url = args[i].clone();
                }
            }
            "--model" | "-m" => {
                i += 1;
                if i < args.len() {
                    model = args[i].clone();
                }
            }
            "--output" | "-o" => {
                i += 1;
                if i < args.len() {
                    output = args[i].clone();
                }
            }
            "--env-output" => {
                i += 1;
                if i < args.len() {
                    env_output = args[i].clone();
                }
            }
            "--bind-all" | "-b" => {
                bind_all = true;
            }
            "--force" => {
                force = true;
            }
            "--help" | "-h" => {
                eprintln!(
                    "stoke setup — guided local setup\n\n\
                     Detects a local Ollama model, writes stoke.toml, and creates\n\
                     a 0600 .env containing a random STOKE_API_KEYS value.\n\n\
                     Options:\n  \
                       --ollama-url   Ollama OpenAI URL (default: http://127.0.0.1:11434/v1)\n  \
                       --model, -m    Model name (otherwise first model discovered)\n  \
                       --output, -o   Config path (default: stoke.toml)\n  \
                       --env-output   Environment file (default: .env)\n  \
                       --bind-all     Bind to 0.0.0.0 instead of localhost\n  \
                       --force        Overwrite existing output files"
                );
                return ExitCode::SUCCESS;
            }
            _ => {
                eprintln!("Unknown option: {}", args[i]);
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    if ollama_url.is_empty() {
        ollama_url = prompt_line("Ollama URL", "http://127.0.0.1:11434/v1");
    }
    if model.is_empty() {
        if let Some(discovered) = discover_ollama_model(&ollama_url) {
            model = prompt_line("Model", &discovered);
            eprintln!("✓ Discovered {}", discovered);
        } else {
            model = prompt_line("Model", "");
        }
    }
    if model.is_empty() {
        eprintln!(
            "Error: no model selected and no model was discovered from {}",
            ollama_url
        );
        return ExitCode::FAILURE;
    }

    let config_path = std::path::Path::new(&output);
    let env_path = std::path::Path::new(&env_output);

    let api_key = match generate_api_key() {
        Ok(key) => key,
        Err(error) => {
            eprintln!("Error: {}", error);
            return ExitCode::FAILURE;
        }
    };
    let config = render_setup_config(&model, &ollama_url, bind_all);
    if let Err(error) = write_setup_files(config_path, &config, env_path, &format!("STOKE_API_KEYS={}\n", api_key), force) {
        eprintln!("Error: {}", error);
        return ExitCode::FAILURE;
    }

    println!("Generated {} and {}", output, env_output);

    println!("\nStart Stoke:");
    println!("  set -a; . {}; set +a; stoke serve", env_output);
    println!("\nTest it:");
    println!("  stoke route -m {} -p 'Hello!'", model);
    ExitCode::SUCCESS
}

fn cli_init(args: &[String]) -> ExitCode {
    let mut host = "127.0.0.1".to_string();
    let mut port = "8787".to_string();
    let mut ollama_url = "http://127.0.0.1:11434/v1".to_string();
    // No built-in model name: --model wins, else discovered from the user's
    // own Ollama at init time, else left for the user to fill in.
    let mut default_model = String::new();
    let mut output = "stoke.toml".to_string();
    let mut bind_all = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" => {
                i += 1;
                if i < args.len() {
                    host = args[i].clone();
                }
            }
            "--port" => {
                i += 1;
                if i < args.len() {
                    port = args[i].clone();
                }
            }
            "--ollama-url" => {
                i += 1;
                if i < args.len() {
                    ollama_url = args[i].clone();
                }
            }
            "--model" | "-m" => {
                i += 1;
                if i < args.len() {
                    default_model = args[i].clone();
                }
            }
            "--output" | "-o" => {
                i += 1;
                if i < args.len() {
                    output = args[i].clone();
                }
            }
            "--bind-all" | "-b" => {
                bind_all = true;
            }
            "--help" | "-h" => {
                eprintln!(
                    "stoke init — generate stoke.toml config\n\n\
                     Options:\n  \
                       --host         Listen address (default: 127.0.0.1)\n  \
                       --port         Listen port (default: 8787)\n  \
                       --bind-all     Bind to 0.0.0.0 (for serving over LAN)\n  \
                       --ollama-url   Ollama API URL (default: http://127.0.0.1:11434/v1)\n  \
                       --model, -m    Default model (default: first model discovered on your Ollama)\n  \
                       --output, -o   Output file (default: stoke.toml)\n\n\
                     Example:\n  \
                       stoke init --bind-all --model <your-model>"
                );
                return ExitCode::SUCCESS;
            }
            _ => {
                eprintln!("Unknown option: {}", args[i]);
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    if bind_all {
        host = "0.0.0.0".to_string();
    }

    // Discover a default model from the user's own Ollama when not given.
    if default_model.is_empty() {
        let native = ollama_url
            .trim_end_matches('/')
            .trim_end_matches("/v1")
            .to_string();
        default_model = ureq::get(&format!("{}/api/tags", native))
            .timeout(std::time::Duration::from_secs(2))
            .call()
            .ok()
            .and_then(|r| r.into_json::<serde_json::Value>().ok())
            .and_then(|v| {
                v.get("models")?
                    .as_array()?
                    .first()?
                    .get("name")?
                    .as_str()
                    .map(|s| s.to_string())
            })
            .unwrap_or_default();
        if default_model.is_empty() {
            eprintln!(
                "⚠ Could not discover a model from {} — set default_model in the \
                 generated config (or rerun with --model).",
                ollama_url
            );
            default_model = "<set-your-model>".to_string();
        } else {
            eprintln!(
                "✓ Discovered default model from your Ollama: {}",
                default_model
            );
        }
    }

    let config = format!(
        r#"# Stoke — generated by `stoke init`
# Docs: https://github.com/Ozperium/stoke
# Stoke rejects unauthenticated requests: set STOKE_API_KEYS (or STOKE_DEV=1 for local dev).

# Top-level defaults must sit above the first [section] header.
routing = "single"
default_model = "{default_model}"

[server]
host = "{host}"
port = {port}

# Local Ollama provider
[[providers]]
name = "ollama"
type = "openai_compatible"
base_url = "{ollama_url}"
api_key = "ollama-local"
tier = "local"

# Cloud fallback (uncomment and set API key env var).
# A cloud provider serves nothing until you price its models below: Stoke
# refuses spend it cannot meter, so `budget_usd` is never decorative.
# [[providers]]
# name = "openrouter"
# type = "openai_compatible"
# base_url = "https://openrouter.ai/api/v1"
# api_key_env = "OPENROUTER_API_KEY"
# tier = "cloud"
# models = ["<remote-model>"]

# Prices per 1M tokens, copied from your provider's pricing page. Required for
# every model a non-local provider serves. Local and remote tiers need none —
# your own hardware is not billed per token.
# [pricing.models."<remote-model>"]
# input_per_1m = 3.00
# output_per_1m = 15.00

# Ceilings on how far one request may fan out into billed provider calls, and
# how much output to assume when holding money for a request that names no
# max_tokens (a streamed request is charged only once it ends).
# [limits]
# max_n_samples = 5
# max_vote_models = 5
# allow_caller_routing = false
# assumed_max_output_tokens = 2048

# Built-in plugins (uncomment to enable)
# [builtins.prompt_harness]
# mode = "prepend"
# [builtins.prompt_harness.prompts]
# code = "You are an expert code generator. Write clean, idiomatic code."
# reasoning = "Think step by step. Show your reasoning before the final answer."

# [builtins.pii_redact]
# replacement = "[REDACTED]"

# [builtins.audit_log]
# path = "/tmp/stoke-audit.jsonl"
# log_body = false

# Route profiles (multi-endpoint routing)
# [[routes]]
# name = "code"
# path = "/v1/code/completions"
# routing = "single"
# model = "{default_model}"
# builtins = ["prompt_harness", "pii_redact", "audit_log"]
#
# [[routes]]
# name = "fast"
# path = "/v1/fast/completions"
# routing = "single"
# model = "{default_model}"
#
# [[routes]]
# name = "reasoning"
# path = "/v1/reasoning/completions"
# routing = "single"
# model = "{default_model}"
# builtins = ["prompt_harness"]
"#,
        host = host,
        port = port,
        default_model = default_model,
        ollama_url = ollama_url,
    );

    match std::fs::write(&output, &config) {
        Ok(_) => {
            // Restrict file permissions to owner-only (0600) — config may contain API keys
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o600));
            }
            println!(
                "Generated {} — edit it to add cloud providers, plugins, or routes.",
                output
            );
            println!("\nNext steps:");
            println!("  stoke serve     # start the proxy");
            println!("  stoke models     # list available models");
            println!("  stoke route -m {} -p 'Hello!'", default_model);
            println!(
                "\nSecurity: set STOKE_API_KEYS env var for auth, or STOKE_DEV=1 for local dev."
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Error writing {}: {}", output, e);
            ExitCode::FAILURE
        }
    }
}

fn cli_serve(args: &[String]) -> ExitCode {
    // Check for --help
    if args
        .iter()
        .any(|a| a.as_str() == "--help" || a.as_str() == "-h")
    {
        eprintln!(
            "stoke serve — start the Stoke proxy server\n\n\
             Options:\n  \
               --config, -c   Path to config file (default: ./stoke.toml)\n\n\
             The server reads stoke.toml from the current directory,\n\
             or ~/.config/stoke/stoke.toml as fallback.\n\n\
             Environment variables:\n  \
               STOKE_API_KEYS       Comma-separated API keys for auth\n  \
               STOKE_SEMANTIC_CACHE  Set to enable semantic cache\n  \
               OLLAMA_BASE_URL         Ollama URL for embeddings\n  \
               STOKE_EMBED_MODEL    Embedding model (no default; required when semantic cache is enabled)"
        );
        return ExitCode::SUCCESS;
    }

    // The server binary is `stoke` (not `stoke-cli`).
    // We exec it with the same args.
    let exe = std::env::current_exe().unwrap_or_default();
    let dir = exe.parent().unwrap_or(std::path::Path::new("."));
    let server_path = dir.join("stoke");

    if !server_path.exists() {
        eprintln!(
            "Error: server binary 'stoke' not found next to CLI at {}",
            dir.display()
        );
        eprintln!("Make sure both binaries are installed (cargo install --path . --bins)");
        return ExitCode::FAILURE;
    }

    // Pass --config if specified
    let mut server_args: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--config" || args[i] == "-c" {
            i += 1;
            if i < args.len() {
                // Set env var that Config::load() can read (TODO: add --config to server)
                // For now, we cd to the config's directory
                let config_path = std::path::PathBuf::from(&args[i]);
                if let Some(parent) = config_path.parent() {
                    if parent != std::path::Path::new("") {
                        eprintln!("[stoke] using config: {}", config_path.display());
                        let _ = std::env::set_current_dir(parent);
                    }
                }
            }
        }
        i += 1;
    }

    let err = std::process::Command::new(&server_path).exec();

    eprintln!("Error: {}", err);
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_first_ollama_model_name() {
        let body = r#"{"models":[{"name":"qwen2.5-coder:7b"},{"name":"llama3.2:3b"}]}"#;

        assert_eq!(
            discover_model_name(body),
            Some("qwen2.5-coder:7b".to_string())
        );
    }

    #[test]
    fn setup_config_uses_selected_model_and_server_defaults() {
        let config = render_setup_config("qwen2.5-coder:7b", "http://127.0.0.1:11434/v1", false);

        assert!(config.contains("default_model = \"qwen2.5-coder:7b\""));
        assert!(config.contains("host = \"127.0.0.1\""));
        assert!(config.contains("tier = \"local\""));
    }


    #[test]
    fn setup_write_failure_does_not_publish_first_file() {
        let root = std::env::temp_dir().join(format!("stoke-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let config = root.join("stoke.toml");
        let env = root.join("missing").join(".env");
        assert!(write_setup_files(&config, "config", &env, "secret", false).is_err());
        assert!(!config.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn setup_temp_write_refuses_symlinks() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("stoke-setup-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("captured-secret");
        let link = root.join("predictable-temp");
        std::fs::write(&target, "unchanged").unwrap();
        symlink(&target, &link).unwrap();
        assert!(write_new_owner_file(&link, "secret").is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "unchanged");
        let _ = std::fs::remove_dir_all(&root);
    }
}
/// `stoke login-claude` — interactive Anthropic OAuth login for the
/// claude_subscription upstream, and `--status` for a token-free check.
///
/// Never prints token material: only the authorize URL (safe, it contains no
/// secrets), success/failure, and, for --status, expiry time only.
fn cli_login_claude(args: &[String]) -> ExitCode {
    let store = stoke::anthropic_oauth::TokenStore::new();

    if args.iter().any(|a| a.as_str() == "--status") {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("Error: could not start async runtime: {}", error);
                return ExitCode::FAILURE;
            }
        };
        let status = runtime.block_on(store.status());
        if status.logged_in {
            match status.expires_at {
                Some(expires_at) => {
                    let secs = expires_at - chrono::Utc::now().timestamp();
                    if secs > 0 {
                        println!("logged in (access token expires in {} minutes)", secs / 60);
                    } else {
                        println!("logged in (access token expired; it will refresh on next use)");
                    }
                }
                None => println!("logged in"),
            }
        } else {
            println!("not logged in — run `stoke login-claude` to sign in");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    if args
        .iter()
        .any(|a| a.as_str() == "--help" || a.as_str() == "-h")
    {
        eprintln!(
            "stoke login-claude — sign in to Anthropic with your Claude subscription\n\n\
             Usage: stoke login-claude [--status]\n\n\
             Opens your browser at claude.ai to authorize Stoke as a Claude Code\n\
             client, then stores the token owner-only at ~/.stoke/anthropic_oauth.json.\n\
             The token is used only for claude_subscription providers and is never\n\
             logged, displayed, or sent anywhere but api.anthropic.com."
        );
        return ExitCode::SUCCESS;
    }

    eprintln!("Opening your browser to authorize with claude.ai…");
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Error: could not start async runtime: {}", error);
            return ExitCode::FAILURE;
        }
    };
    // Bind the callback listener first so the authorize URL (which embeds the
    // redirect port) can be printed before the browser is opened — if the
    // browser fails to open, the operator can paste the URL manually.
    let (listener, verifier, url) = match runtime.block_on(async { store.begin_login() }) {
        Ok(login) => login,
        Err(error) => {
            eprintln!("Login failed: {}", error);
            return ExitCode::FAILURE;
        }
    };
    println!("{}", url);
    if let Err(error) = stoke::anthropic_oauth::open_browser(&url) {
        eprintln!("Could not open a browser automatically ({}); open the URL above.", error);
    }
    match runtime.block_on(store.finish_login(listener, &verifier)) {
        Ok(()) => {
            println!("✓ Logged in. Stoke can now serve Claude models on your subscription.");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("Login failed: {}", error);
            ExitCode::FAILURE
        }
    }
}
