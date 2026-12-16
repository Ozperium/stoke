use axum::http::HeaderMap;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

/// Budget caps: track spend per API key, reject requests when over limit.
/// Also handles rate limiting (requests per minute per key).
/// Also detects agent loops (repeated identical OR semantically similar requests).

/// Loop detection: two layers.
/// 1. Exact: same prompt hash > threshold times in window → block.
/// 2. Semantic: prompts with embedding cosine similarity > threshold → count as "same".
/// This catches agent loops where an LLM retries with slightly different wording
/// or oscillates between similar reasoning states — the LoopGuard insight.

const DEFAULT_LOOP_THRESHOLD: usize = 5;
const DEFAULT_LOOP_WINDOW_SECS: u64 = 60;
const DEFAULT_LOOP_BLOCK_SECS: u64 = 120;
const DEFAULT_SEMANTIC_THRESHOLD: f32 = 0.85;

/// A tracked prompt entry for loop detection.
struct PromptEntry {
    visitor: Option<String>,
    hash: String,
    embedding: Vec<f32>,
    timestamp: Instant,
}

/// A hold on a key's budget for the lifetime of one request. Releases itself.
///
/// Drop runs on every exit path — the happy one, an early `return`, a panic, a
/// client that hung up mid-stream — which is the only way a hold can be trusted
/// not to leak and slowly strangle a key.
pub struct SpendReservation {
    budget: Arc<BudgetGuard>,
    key: String,
    amount: f64,
    /// Durable counterpart: the ledger reservation row written before the
    /// provider call (ADR 0001). `None` when no durable hold was taken
    /// (zero amount or unlimited key).
    ledger: Option<std::sync::Arc<crate::ledger::Ledger>>,
    reservation_id: Option<i64>,
    dispatched: bool,
    active: bool,
}

impl std::fmt::Debug for SpendReservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpendReservation")
            .field("key", &&self.key[..8.min(self.key.len())])
            .field("amount", &self.amount)
            .finish()
    }
}

impl SpendReservation {
    pub fn amount(&self) -> f64 {
        self.amount
    }

    /// Mark this request as having crossed the provider-dispatch boundary.
    /// Dropping it afterward retains its durable hold unless conservative full
    /// settlement succeeds.
    pub fn mark_dispatched(&mut self) {
        self.dispatched = true;
    }

    /// Settle this request's exact durable hold and consume the reservation.
    /// A failed settlement leaves the hold active; `Drop` then retains it (or
    /// conservatively settles the full hold as estimated).
    pub fn settle(mut self, cost_usd: f64, estimated: bool) -> Result<(), String> {
        if !(cost_usd >= 0.0) || !cost_usd.is_finite() {
            return Err("invalid settlement amount".to_string());
        }
        if let (Some(ledger), Some(reservation_id)) = (&self.ledger, self.reservation_id) {
            ledger.settle_reservation(reservation_id, cost_usd, estimated)?;
        }
        self.budget
            .record_spend_memory(&self.key, cost_usd, estimated);
        self.budget.release(&self.key, self.amount);
        self.reservation_id = None;
        self.active = false;
        Ok(())
    }
}

impl Drop for SpendReservation {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut resolved = false;
        if self.dispatched {
            if let (Some(ledger), Some(reservation_id)) = (&self.ledger, self.reservation_id) {
                match ledger.settle_reservation(reservation_id, self.amount, true) {
                    Ok(()) => {
                        self.budget
                            .record_spend_memory(&self.key, self.amount, true);
                        resolved = true;
                    }
                    Err(e) => tracing::error!(
                        "ledger: dispatched reservation {} could not be conservatively settled: {e}; hold retained",
                        reservation_id
                    ),
                }
            } else {
                self.budget
                    .record_spend_memory(&self.key, self.amount, true);
                resolved = true;
            }
        } else if let (Some(ledger), Some(reservation_id)) = (&self.ledger, self.reservation_id) {
            match ledger.cancel_reservation(reservation_id) {
                Ok(()) => resolved = true,
                Err(e) => tracing::error!(
                    "ledger: reservation {} cancel failed: {e}; hold retained",
                    reservation_id
                ),
            }
        } else {
            resolved = true;
        }
        if resolved {
            self.budget.release(&self.key, self.amount);
        }
    }
}

pub struct BudgetGuard {
    pub visitors: crate::visitors::Visitors,
    /// Durable ledger (ADR 0001). None = memory-only mode (tests); the
    /// gateway always wires one.
    ledger: Option<Arc<crate::ledger::Ledger>>,
    /// API key -> cumulative spend in USD
    spend: RwLock<HashMap<String, f64>>,
    /// The share of `spend` that Stoke estimated rather than read from a
    /// provider's usage report. Counted against the cap all the same — a
    /// provider that hides its usage must not thereby disable the cap — but
    /// surfaced separately so nobody mistakes an estimate for a measurement.
    estimated: RwLock<HashMap<String, f64>>,
    /// Money committed to requests that are still running. A stream is charged
    /// when it ends, which can be minutes after it was admitted; without a hold
    /// on the money it is about to cost, every concurrent request on a key is
    /// admitted against a spend figure that ignores all the others in flight.
    reserved: RwLock<HashMap<String, f64>>,
    /// API key -> budget limit in USD (0 = unlimited)
    limits: RwLock<HashMap<String, f64>>,
    /// API key -> list of request timestamps (for rate limiting)
    request_times: RwLock<HashMap<String, Vec<Instant>>>,
    /// API key -> max requests per minute (0 = unlimited)
    rate_limits: RwLock<HashMap<String, u32>>,
    /// Honest savings receipts: requests served, zero-marginal share, and the
    /// list-price counterfactual of the configured quality model (estimates).
    receipts: RwLock<ReceiptTotals>,
    /// Loop detection: API key -> list of prompt entries (hash + embedding + timestamp)
    request_history: RwLock<HashMap<String, Vec<PromptEntry>>>,
    /// Loop detection: API key -> blocked until this Instant
    loop_blocked: RwLock<HashMap<String, Instant>>,
    /// Loop detection config
    loop_threshold: usize,
    loop_window: Duration,
    loop_block_duration: Duration,
    /// Semantic loop detection: similarity threshold for "same" prompt
    semantic_threshold: f32,
    /// Whether semantic loop detection is enabled (requires embedding model)
    semantic_enabled: bool,
    /// Ollama base URL for embedding generation
    ollama_url: String,
    /// Embedding model name
    embedding_model: String,
}

impl BudgetGuard {
    pub fn new() -> Self {
        Self {
            visitors: crate::visitors::Visitors::default(),
            ledger: None,
            spend: RwLock::new(HashMap::new()),
            estimated: RwLock::new(HashMap::new()),
            reserved: RwLock::new(HashMap::new()),
            limits: RwLock::new(HashMap::new()),
            request_times: RwLock::new(HashMap::new()),
            rate_limits: RwLock::new(HashMap::new()),
            receipts: RwLock::new(ReceiptTotals::default()),
            request_history: RwLock::new(HashMap::new()),
            loop_blocked: RwLock::new(HashMap::new()),
            loop_threshold: DEFAULT_LOOP_THRESHOLD,
            loop_window: Duration::from_secs(DEFAULT_LOOP_WINDOW_SECS),
            loop_block_duration: Duration::from_secs(DEFAULT_LOOP_BLOCK_SECS),
            semantic_threshold: std::env::var("STOKE_LOOP_SEMANTIC_THRESHOLD")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(DEFAULT_SEMANTIC_THRESHOLD),
            // Semantic detection needs an explicit embedding model — Stoke
            // ships no model names. Enabled without one → disabled + warning.
            semantic_enabled: {
                let wanted = std::env::var("STOKE_SEMANTIC_CACHE").is_ok();
                let has_model = std::env::var("STOKE_EMBED_MODEL")
                    .map(|m| !m.is_empty())
                    .unwrap_or(false);
                if wanted && !has_model {
                    tracing::warn!(
                        "semantic loop detection disabled: STOKE_SEMANTIC_CACHE is set but \
                         STOKE_EMBED_MODEL is not. Set STOKE_EMBED_MODEL to an embedding \
                         model available on your Ollama."
                    );
                }
                wanted && has_model
            },
            ollama_url: std::env::var("OLLAMA_BASE_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:11434".to_string()),
            embedding_model: std::env::var("STOKE_EMBED_MODEL").unwrap_or_default(),
        }
    }

    /// Record a receipt for a completed request. `avoided_usd_est` is the
    /// list-price counterfactual of the user's configured quality model —
    /// accumulated only for auto-routed requests served at zero marginal cost,
    /// and always an estimate, never a quality-equivalence claim.
    pub fn record_receipt(&self, zero_marginal: bool, avoided_usd_est: f64) {
        let mut r = self.receipts.write().unwrap();
        r.requests += 1;
        if zero_marginal {
            r.zero_marginal += 1;
            r.avoided_usd_est += avoided_usd_est.max(0.0);
        }
    }

    /// (requests, zero_marginal_requests, avoided_usd_est)
    pub fn receipts(&self) -> (u64, u64, f64) {
        let r = self.receipts.read().unwrap();
        (r.requests, r.zero_marginal, r.avoided_usd_est)
    }

    /// Attach the durable ledger. Called once at boot, before any request.
    pub fn attach_ledger(&mut self, ledger: Arc<crate::ledger::Ledger>) {
        self.ledger = Some(ledger);
    }

    /// The attached durable ledger, if any (request-row metering).
    pub fn ledger(&self) -> Option<&Arc<crate::ledger::Ledger>> {
        self.ledger.as_ref()
    }

    /// Only a validated ledger can supply a durable identity.
    pub fn durable_key_id_for(&self, key: &str) -> Option<String> {
        self.ledger.as_ref().map(|ledger| ledger.key_id(key))
    }

    /// Set a budget limit for an API key. Applied at startup from [[keys]] config.
    pub fn set_budget(&self, key: &str, limit_usd: f64) {
        self.limits
            .write()
            .unwrap()
            .insert(key.to_string(), limit_usd);
    }

    /// Set a rate limit for an API key (requests per minute).
    pub fn set_rate_limit(&self, key: &str, rpm: u32) {
        self.rate_limits
            .write()
            .unwrap()
            .insert(key.to_string(), rpm);
    }

    /// Check if a request is allowed. Returns Ok(()) or Err(reason).
    /// Without loop detection (no prompt hash).
    pub async fn check(&self, key: &str) -> Result<(), String> {
        self.check_with_prompt(key, "", "").await
    }

    /// Check if a request is allowed, with loop detection.
    /// `prompt_hash` is a hash of the request prompt (model + messages + temp).
    /// `prompt_text` is the raw prompt text for embedding generation.
    /// If the same key sends the same prompt hash > threshold times in the window,
    /// the key is blocked for `loop_block_duration`.
    /// If semantic detection is enabled, also counts semantically similar prompts
    /// (cosine similarity > threshold) toward the loop counter.
    pub async fn check_with_prompt(
        &self,
        key: &str,
        prompt_hash: &str,
        prompt_text: &str,
    ) -> Result<(), String> {
        self.check_scoped(key, None, prompt_hash, prompt_text).await
    }

    // Visitors can legitimately use the same template. Keep the loop circuit
    // independent for each, while charging spend and RPM on the shared key.
    pub async fn check_scoped(
        &self,
        key: &str,
        visitor: Option<&str>,
        prompt_hash: &str,
        prompt_text: &str,
    ) -> Result<(), String> {
        let circuit = visitor.unwrap_or(key);
        if let (Some(_), Some(ledger)) = (visitor, &self.ledger) {
            let id = ledger.key_id(circuit);
            if ledger.loop_blocked_until(&id).map_err(|e| format!("ledger: loop check failed: {e}"))?.is_some() {
                return Err("Loop detected: visitor temporarily blocked".to_string());
            }
        }
        {
            let blocked = self.loop_blocked.read().unwrap();
            if let Some(until) = blocked.get(circuit) {
                if Instant::now() < *until {
                    let remaining = until.duration_since(Instant::now()).as_secs();
                    return Err(format!(
                        "Loop detected: key {} blocked for {}s (repeated similar requests). \
                         Review your agent's retry logic.",
                        &key[..8.min(key.len())],
                        remaining
                    ));
                }
            }
        }
        // Expired block — clean up
        {
            let mut blocked = self.loop_blocked.write().unwrap();
            blocked.retain(|_, until| Instant::now() < *until);
        }

        // Check budget + rate limit in a separate scope so guards are dropped
        // before any .await below (RwLock guards are !Send).
        {
            let limits = self.limits.read().unwrap();
            let limit = limits.get(key).copied().unwrap_or(0.0);
            if limit > 0.0 {
                 // Locks are always taken limits -> spend -> reserved, everywhere.
                let spend = self.spend.read().unwrap();
                let reserved = self.reserved.read().unwrap();
                let committed_base =
                     spend.get(key).copied().unwrap_or(0.0) + reserved.get(key).copied().unwrap_or(0.0);
                // When the ledger is attached, durable holds live in the ledger,
                // not in the in-memory map — the gate must count them or
                // concurrent streams overshoot the cap after a restart.
                let ledger_held = self.ledger.as_ref().and_then(|ledger| {
                    let key_id = ledger.key_id(key);
                    ledger.held(&key_id).ok()
                });
                let committed = match ledger_held {
                    Some(h) => committed_base.max(h),
                    None => committed_base,
                 };
                if committed >= limit {
                    return Err(format!(
                        "Budget exceeded: ${:.4}/${:.4} for key {}",
                        committed,
                        limit,
                         &key[..8.min(key.len())]
                     ));
                 }
             }
        }

        {
            let rate_limits = self.rate_limits.read().unwrap();
            let rpm = rate_limits.get(key).copied().unwrap_or(0);
            if rpm > 0 {
                // Durable bucket when the ledger is attached: the window
                // survives restart, so a crash cannot refresh the quota.
                if let Some(ledger) = &self.ledger {
                    let key_id = ledger.key_id(key);
                    match ledger.record_rate_hit(&key_id) {
                        Ok(count) => {
                            // record_rate_hit includes the current request.
                            if count > i64::from(rpm) {
                                return Err(format!(
                                    "Rate limit exceeded (durable ledger): {count}/{rpm} rpm for key {}",
                                    &key[..8.min(key.len())]
                                ));
                            }
                        }
                        Err(e) => return Err(format!("ledger: rate read failed: {e}")),
                    }
                }
                let mut times = self.request_times.write().unwrap();
                let entries = times.entry(key.to_string()).or_default();
                let now = Instant::now();
                entries.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
                if entries.len() >= rpm as usize {
                    return Err(format!(
                        "Rate limit exceeded: {}/{} rpm for key {}",
                        entries.len(),
                        rpm,
                        &key[..8.min(key.len())]
                    ));
                }
                entries.push(now);
            }
        }

        // Loop detection: track prompt frequency (exact + semantic)
        if !prompt_hash.is_empty() {
            // Generate embedding FIRST (before acquiring any locks) — the await
            // would make !Send RwLock guards cross an await point otherwise.
            let embedding = if self.semantic_enabled && !prompt_text.is_empty() {
                self.generate_embedding(prompt_text)
                    .await
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            // Now acquire the lock — no .await while holding it
            let mut history = self.request_history.write().unwrap();
            let entries = history.entry(key.to_string()).or_default();
            let now = Instant::now();

            // Prune entries outside the window
            entries.retain(|e| now.duration_since(e.timestamp) < self.loop_window);

            // Count occurrences: exact hash match OR semantic similarity match
            let mut similar_count = 0usize;
            for e in entries.iter() {
                if e.visitor.as_deref() != visitor {
                    continue;
                }
                if e.hash == prompt_hash {
                    similar_count += 1;
                } else if self.semantic_enabled && !embedding.is_empty() && !e.embedding.is_empty()
                {
                    let sim = cosine_similarity(&embedding, &e.embedding);
                    if sim > self.semantic_threshold {
                        similar_count += 1;
                    }
                }
            }

            // Record this request
            entries.push(PromptEntry {
                visitor: visitor.map(String::from),
                hash: prompt_hash.to_string(),
                embedding,
                timestamp: now,
            });

            if similar_count + 1 >= self.loop_threshold {
                // Trip the circuit breaker — durably first, then in memory,
                // so a crash right after tripping cannot lose the block.
                if let Some(ledger) = &self.ledger {
                    let key_id = ledger.key_id(circuit);
                    let until_epoch =
                        chrono::Utc::now().timestamp() + self.loop_block_duration.as_secs() as i64;
                    if let Err(e) = ledger.set_loop_block(&key_id, until_epoch) {
                        tracing::error!("ledger: durable loop block failed: {e}");
                    }
                }
                let mut blocked = self.loop_blocked.write().unwrap();
                blocked.insert(circuit.to_string(), now + self.loop_block_duration);

                // Prune this circuit only. Others may be using the same key.
                entries.retain(|entry| entry.visitor.as_deref() != visitor);

                tracing::warn!(
                    "Loop detected: key {} sent {} similar requests in {}s — blocking for {}s",
                    &key[..8.min(key.len())],
                    similar_count + 1,
                    self.loop_window.as_secs(),
                    self.loop_block_duration.as_secs()
                );

                return Err(format!(
                    "Loop detected: key {} sent {} similar requests within {}s. \
                     Blocked for {}s. Check your agent's retry logic — it may be stuck.",
                    &key[..8.min(key.len())],
                    similar_count + 1,
                    self.loop_window.as_secs(),
                    self.loop_block_duration.as_secs()
                ));
            }
        }

        Ok(())
    }

    /// Generate an embedding for a prompt using Ollama's embedding endpoint.
    /// Uses the shared HTTP client for connection pooling.
    async fn generate_embedding(&self, prompt: &str) -> Option<Vec<f32>> {
        let url = format!("{}/api/embeddings", self.ollama_url.trim_end_matches('/'));
        let body = json!({
            "model": self.embedding_model,
            "prompt": prompt,
        });

        let resp = (&*crate::router::SHARED_CLIENT)
            .post(&url)
            .json(&body)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .ok()?;

        if !resp.status().is_success() {
            tracing::debug!("loop detection embedding failed: {}", resp.status());
            return None;
        }

        let result: Value = resp.json().await.ok()?;
        result
            .get("embedding")
            .and_then(|e| e.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_f64().map(|f| f as f32))
                    .collect()
            })
    }

    /// Record a cost for an API key without consuming any reservation. A
    /// request-owned reservation must use `SpendReservation::settle` instead.
    pub fn record_spend(&self, key: &str, cost_usd: f64) {
        self.record_spend_memory(key, cost_usd, false);
        if let Some(ledger) = &self.ledger {
            let key_id = ledger.key_id(key);
            if let Err(e) = ledger.record_spend(&key_id, cost_usd, false) {
                tracing::error!(
                    "ledger: plain spend failed for key_id {}: {} — run `stoke ledger reconcile`",
                    &key_id[..12.min(key_id.len())],
                    e
                );
            }
        }
    }

    fn record_spend_memory(&self, key: &str, cost_usd: f64, estimated: bool) {
        {
            let mut spend = self.spend.write().unwrap();
            let entry = spend.entry(key.to_string()).or_insert(0.0);
            *entry += cost_usd;
        }
        if estimated {
            let mut est = self.estimated.write().unwrap();
            *est.entry(key.to_string()).or_insert(0.0) += cost_usd;
        }
    }

    /// Take a hold on the money a request is about to cost, refusing if the hold
    /// would carry the key past its cap.
    ///
    /// This is the difference between a ceiling and a hard stop. `check_with_prompt`
    /// admits a request against what has already been *charged*; a stream is charged
    /// only when it ends. Between those two moments the money is committed but
    /// invisible, so ten concurrent requests on a nearly-exhausted key would all be
    /// admitted. The returned guard releases the hold when it is dropped — including
    /// when the handler returns early, the stream ends, or the client disconnects.
    ///
    /// A zero amount takes no hold: a model with no configured price cannot be
    /// reserved against, and free-tier compute has nothing to reserve.
    pub fn try_reserve(
        self: &Arc<Self>,
        key: &str,
        amount: f64,
    ) -> Result<Option<SpendReservation>, String> {
        // With the ledger attached (the gateway always attaches one), the
        // durable path IS try_reserve: memory-only remains for tests only.
        match &self.ledger {
            Some(ledger) => self.try_reserve_durable(key, amount, Some(ledger)),
            None => self.try_reserve_durable(key, amount, None),
        }
    }

    /// The durable variant: when a ledger is wired, the admission figure and
    /// the hold are the LEDGER's (ADR 0001). The reservation row is written
    /// before the provider call and survives crash; on any ledger failure the
    /// request is refused (fail-closed) — the gateway never degrades to
    /// memory-only enforcement.
    pub fn try_reserve_durable(
        self: &Arc<Self>,
        key: &str,
        amount: f64,
        ledger: Option<&std::sync::Arc<crate::ledger::Ledger>>,
    ) -> Result<Option<SpendReservation>, String> {
        if !(amount > 0.0) {
            return Ok(None);
        }
        // Lock order is limits -> spend -> reserved, the same as check_with_prompt.
        let limit = self.limits.read().unwrap().get(key).copied().unwrap_or(0.0);
        if limit <= 0.0 {
            return Ok(None); // unlimited key: nothing to protect
        }
        if let Some(ledger) = ledger {
            let key_id = ledger.key_id(key);
            let reservation_id = ledger
                .reserve_if_fits(&key_id, amount, limit)?
                .ok_or_else(|| {
                    format!(
                        "Budget exceeded (durable ledger): request for ${:.4} exceeds ${:.4} for key_id {}",
                        amount,
                        limit,
                        &key_id[..12.min(key_id.len())]
                    )
                })?;
            return Ok(Some(SpendReservation {
                budget: Arc::clone(self),
                key: key.to_string(),
                amount,
                ledger: Some(std::sync::Arc::clone(ledger)),
                reservation_id: Some(reservation_id),
                dispatched: false,
                active: true,
            }));
        }
        // Hold the spend guard across the reserved write. Reading `spent` into a
        // temporary first would let two concurrent reserves each see the same stale
        // figure, both fit, and together cross the cap. Lock order is preserved:
        // spend before reserved, as everywhere else.
        let spend = self.spend.read().unwrap();
        let mut reserved = self.reserved.write().unwrap();
        let spent = spend.get(key).copied().unwrap_or(0.0);
        let held = reserved.entry(key.to_string()).or_insert(0.0);
        if spent + *held + amount > limit {
            return Err(format!(
                "Budget exceeded: ${:.4} spent + ${:.4} in flight + ${:.4} for this request exceeds ${:.4} for key {}",
                spent,
                *held,
                amount,
                limit,
                &key[..8.min(key.len())]
            ));
        }
        *held += amount;
        Ok(Some(SpendReservation {
            budget: Arc::clone(self),
            key: key.to_string(),
            amount,
            ledger: None,
            reservation_id: None,
            dispatched: false,
            active: true,
        }))
    }

    /// Give back a hold. Called by `SpendReservation::drop`.
    fn release(&self, key: &str, amount: f64) {
        let mut reserved = self.reserved.write().unwrap();
        if let Some(held) = reserved.get_mut(key) {
            *held = (*held - amount).max(0.0);
            if *held == 0.0 {
                reserved.remove(key);
            }
        }
    }

    /// Money currently committed to this key's in-flight requests.
    pub fn reserved_spend(&self, key: &str) -> f64 {
        self.reserved
            .read()
            .unwrap()
            .get(key)
            .copied()
            .unwrap_or(0.0)
    }

    /// Record spend Stoke had to estimate: a metered provider streamed a
    /// response and never reported its token usage. It counts against the cap,
    /// and it is also tallied separately so `/v1/budget` can admit it is a guess.
    pub fn record_spend_estimated(&self, key: &str, cost_usd: f64) {
        self.record_spend_memory(key, cost_usd, true);
        if let Some(ledger) = &self.ledger {
            let key_id = ledger.key_id(key);
            if let Err(e) = ledger.record_spend(&key_id, cost_usd, true) {
                tracing::error!(
                    "ledger: estimated spend failed for key_id {}: {} — run `stoke ledger reconcile`",
                    &key_id[..12.min(key_id.len())],
                    e
                );
            }
        }
    }

    /// Of a key's cumulative spend, how much was estimated rather than reported.
    pub fn estimated_spend(&self, key: &str) -> f64 {
        self.estimated
            .read()
            .unwrap()
            .get(key)
            .copied()
            .unwrap_or(0.0)
    }

    /// Get current spend for a key.
    pub fn get_spend(&self, key: &str) -> f64 {
        self.spend.read().unwrap().get(key).copied().unwrap_or(0.0)
    }

    /// Get stats for all keys.
    pub fn stats(&self) -> Vec<(String, f64, f64, u32, f64, f64)> {
        // Same order as everywhere else: limits -> spend -> reserved. These are all
        // read locks so they cannot deadlock each other today, but a writer queued
        // between two of them turns an inconsistent order into a real hazard.
        let limits = self.limits.read().unwrap();
        let spend = self.spend.read().unwrap();
        let reserved = self.reserved.read().unwrap();
        let estimated = self.estimated.read().unwrap();
        let rate_limits = self.rate_limits.read().unwrap();
        let times = self.request_times.read().unwrap();

        let keys: std::collections::HashSet<String> = spend
            .keys()
            .chain(limits.keys())
            .chain(rate_limits.keys())
            .cloned()
            .collect();

        keys.iter()
            .map(|k| {
                // Durable figures win when the ledger is attached: after a
                // restart the memory maps are empty but the cap must still
                // show the ledger's spend and open holds (ADR 0001).
                let (d_spend, d_held) = self
                    .ledger
                    .as_ref()
                    .and_then(|ledger| {
                        let key_id = ledger.key_id(k);
                        let s = ledger.spend(&key_id).ok()?;
                        let h = ledger.held(&key_id).ok()?;
                        Some((s, h))
                    })
                    .unwrap_or((0.0, 0.0));
                let s = spend.get(k).copied().unwrap_or(0.0).max(d_spend);
                let l = limits.get(k).copied().unwrap_or(0.0);
                let r = rate_limits.get(k).copied().unwrap_or(0);
                let recent = times.get(k).map(|v| v.len() as u32).unwrap_or(0);
                let e = estimated.get(k).copied().unwrap_or(0.0);
                let held = reserved.get(k).copied().unwrap_or(0.0).max(d_held);
                (k.clone(), s, l, recent, e, held)
            })
            .collect()
    }

    /// Check if a key is currently loop-blocked.
    pub fn is_loop_blocked(&self, key: &str) -> bool {
        let blocked = self.loop_blocked.read().unwrap();
        blocked
            .get(key)
            .map(|until| Instant::now() < *until)
            .unwrap_or(false)
    }

    /// Get loop detection config for introspection.
    pub fn loop_config(&self) -> (usize, u64, u64) {
        (
            self.loop_threshold,
            self.loop_window.as_secs(),
            self.loop_block_duration.as_secs(),
        )
    }
}

/// Cosine similarity between two vectors.
fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a * norm_b)
}

/// Aggregated request receipts (see `record_receipt`).
#[derive(Debug, Default)]
struct ReceiptTotals {
    requests: u64,
    zero_marginal: u64,
    avoided_usd_est: f64,
}

/// API key validation. If no keys are configured, all requests are allowed (dev mode).
/// If keys are configured, requests must send an Authorization Bearer header.
pub struct Auth {
    /// Valid API keys. Empty = no auth required.
    keys: RwLock<Vec<String>>,
    /// Key -> Unix second after which it is rejected (`[[keys]] expires_at`).
    /// Checked on every request, so a rotated key stops working at its expiry
    /// without a restart. Keys without an entry never expire.
    expiries: RwLock<HashMap<String, i64>>,
    /// Runtime-managed keys (`managed.rs`), checked after the static list.
    /// Revocation and expiry take effect on the next request.
    managed: std::sync::OnceLock<Arc<crate::managed::ManagedStore>>,
}

impl Auth {
    pub fn new() -> Self {
        let keys = std::env::var("STOKE_API_KEYS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        Self {
            keys: RwLock::new(keys),
            expiries: RwLock::new(HashMap::new()),
            managed: std::sync::OnceLock::new(),
        }
    }

    /// Accept active runtime-managed keys in addition to the static ones.
    pub fn attach_managed(&self, store: Arc<crate::managed::ManagedStore>) {
        let _ = self.managed.set(store);
    }

    fn managed_present(&self) -> bool {
        self.managed.get().is_some_and(|m| m.has_unrevoked_keys())
    }

    fn managed_active(&self, token: &str) -> bool {
        self.managed.get().is_some_and(|m| m.is_active_secret(token))
    }

    /// Whether `token` is a currently valid inference (gateway) key, static
    /// or managed — independent of dev mode. The management endpoint uses
    /// this to refuse ordinary app keys.
    pub fn is_inference_key(&self, token: &str) -> bool {
        let token = token.trim();
        !token.is_empty()
            && ((self.keys.read().unwrap().iter().any(|k| k == token) && !self.expired(token))
                || self.managed_active(token))
    }

    /// Static keys (from `STOKE_API_KEYS`) for redacted listings.
    pub fn static_keys(&self) -> Vec<String> {
        self.keys.read().unwrap().clone()
    }

    /// Reject `key` from `epoch_secs` on (applied at startup from `[[keys]]`).
    pub fn set_expiry(&self, key: &str, epoch_secs: i64) {
        self.expiries
            .write()
            .unwrap()
            .insert(key.to_string(), epoch_secs);
    }

    fn expired(&self, key: &str) -> bool {
        self.expiries
            .read()
            .unwrap()
            .get(key)
            .is_some_and(|until| chrono::Utc::now().timestamp() >= *until)
    }

    /// Validate an API key from the Authorization header.
    /// Returns the key if valid, None if invalid/missing.
    /// Auth is required by default. Set STOKE_DEV=1 to allow anonymous access.
    pub fn validate(&self, auth_header: Option<&str>) -> Option<String> {
        let keys = self.keys.read().unwrap();
        let dev_mode = std::env::var("STOKE_DEV").unwrap_or_default() == "1";

        if keys.is_empty() && !self.managed_present() {
            if dev_mode {
                return Some("anonymous".to_string());
            }
            tracing::warn!(
                "No STOKE_API_KEYS set and STOKE_DEV!=1. \
                 Set STOKE_API_KEYS=key1,key2 or STOKE_DEV=1 for local dev."
            );
            return None;
        }

        let token = auth_header
            .and_then(|h| h.strip_prefix("Bearer "))
            .map(|s| s.trim().to_string());

        match token {
            Some(t) if !t.is_empty() && keys.contains(&t) && !self.expired(&t) => Some(t),
            Some(t) if !t.is_empty() && self.managed_active(&t) => Some(t),
            _ => None,
        }
    }

    /// Validate Stoke separately from an upstream credential carried in
    /// `Authorization`. If `x-stoke-key` is present it is authoritative: an
    /// invalid gateway key must never fall back to treating the upstream token
    /// as a Stoke key.
    pub fn validate_gateway(
        &self,
        stoke_key: Option<&str>,
        authorization: Option<&str>,
    ) -> Option<String> {
        match stoke_key {
            Some(key) => self.validate(Some(&format!("Bearer {}", key.trim()))),
            None => self.validate(authorization),
        }
    }

    /// Validate gateway identity headers without treating malformed explicit
    /// gateway headers as absent. Authorization remains available for the
    /// native provider credential when a valid gateway header is sent.
    pub fn validate_gateway_headers(&self, headers: &HeaderMap) -> Option<String> {
        let stoke_key = match headers.get("x-stoke-key").or_else(|| headers.get("x-api-key")) {
            Some(value) => Some(value.to_str().ok()?),
            None => None,
        };
        let authorization = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok());
        self.validate_gateway(stoke_key, authorization)
    }

    pub fn is_auth_enabled(&self) -> bool {
        !self.keys.read().unwrap().is_empty()
            || self.managed_present()
            || std::env::var("STOKE_DEV").unwrap_or_default() != "1"
    }

    /// Test-only constructor that seeds the key store directly.
    ///
    /// `STOKE_API_KEYS` is process-global state, so tests that build an `Auth`
    /// from the environment (via `Auth::new`) must serialize on the budget
    /// test env lock — a lock other modules' tests cannot share. Seeding the
    /// private key lock instead needs no env mutation and cannot race any
    /// concurrently running test.
    #[cfg(test)]
    pub(crate) fn with_keys(keys: &[&str]) -> Self {
        Self {
            keys: RwLock::new(keys.iter().map(|s| s.to_string()).collect()),
            expiries: RwLock::new(HashMap::new()),
            managed: std::sync::OnceLock::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::http::HeaderMap;

    #[test]
    fn malformed_explicit_gateway_headers_never_fall_back_to_authorization() {
        let auth = Auth::with_keys(&["gateway-key"]);
        for name in ["x-stoke-key", "x-api-key"] {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", "Bearer gateway-key".parse().unwrap());
            headers.insert(name, axum::http::HeaderValue::from_bytes(b"\xff").unwrap());
            assert!(auth.validate_gateway_headers(&headers).is_none());
        }
    }

    /// `STOKE_DEV` / `STOKE_API_KEYS` are process-global, so the tests that
    /// mutate them must not run concurrently with each other.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[tokio::test]
    async fn durable_one_rpm_admits_the_first_request() {
        // Repeat with a fresh fixture if the wall clock crosses the minute.
        for _ in 0..3 {
            let mut first_guard = BudgetGuard::new();
            let ledger = Arc::new(crate::ledger::Ledger::open_in_memory().unwrap());
            first_guard.attach_ledger(Arc::clone(&ledger));
            first_guard.set_rate_limit("k", 1);
            // A second guard must see the stored count without local timestamps.
            let mut second_guard = BudgetGuard::new();
            second_guard.attach_ledger(ledger);
            second_guard.set_rate_limit("k", 1);
            let minute = chrono::Utc::now().timestamp() / 60;
            let first = first_guard.check("k").await;
            let subsequent = second_guard.check("k").await;
            if minute == chrono::Utc::now().timestamp() / 60 {
                first.expect("first request must fit at 1 RPM");
                let err = subsequent.unwrap_err();
                assert!(err.contains("Rate limit exceeded (durable ledger)"), "{err}");
                return;
            }
        }
        panic!("clock crossed the RPM window during every test attempt");
    }

        #[test]
    fn try_reserve_writes_the_durable_hold_when_a_ledger_is_attached() {
        let mut guard = BudgetGuard::new();
        guard.set_budget("k", 1.0);
        let ledger = std::sync::Arc::new(crate::ledger::Ledger::open_in_memory().unwrap());
        guard.attach_ledger(std::sync::Arc::clone(&ledger));
        let guard = std::sync::Arc::new(guard);
        let key_id = guard.durable_key_id_for("k").unwrap();
        let mut reservation = guard
            .try_reserve("k", 0.25)
            .unwrap()
            .expect("fits under the cap");
        // The durable row exists the moment the guard is handed out.
        assert_eq!(ledger.held(&key_id).unwrap(), 0.25);
        assert_eq!(ledger.spend(&key_id).unwrap(), 0.0);
        // Completion converts the hold to spend, durably, through the
        // request-owned settlement API.
        reservation.mark_dispatched();
        reservation.settle(0.25, false).unwrap();
        assert_eq!(ledger.spend(&key_id).unwrap(), 0.25);
        assert_eq!(ledger.held(&key_id).unwrap(), 0.0);
    }

    #[test]
    fn try_reserve_refuses_from_the_durable_figure_after_restart() {
        let dir = std::env::temp_dir().join(format!(
            "stoke-budget-durable-{}",
            std::process::id()
        ));
        let path = dir.join("ledger.db");
        let _ = std::fs::remove_dir_all(&dir);
        {
            let mut guard = BudgetGuard::new();
            guard.set_budget("k", 0.05);
            let ledger = std::sync::Arc::new(crate::ledger::Ledger::open(&path).unwrap());
            guard.attach_ledger(std::sync::Arc::clone(&ledger));
            let guard = std::sync::Arc::new(guard);
            guard
                .try_reserve("k", 0.03)
                .unwrap()
                .expect("fits");
            // "Request completes": durable spend $0.03.
            guard.record_spend("k", 0.03);
        }
        {
            // Restart: fresh guard, same ledger file, same key.
            let mut guard = BudgetGuard::new();
            guard.set_budget("k", 0.05);
            let ledger = std::sync::Arc::new(crate::ledger::Ledger::open(&path).unwrap());
            guard.attach_ledger(std::sync::Arc::clone(&ledger));
            let guard = std::sync::Arc::new(guard);
            // $0.03 spent durably; a $0.025 hold would total $0.055 > $0.05.
            let err = guard.try_reserve("k", 0.025).unwrap_err();
            assert!(err.contains("durable ledger"), "unexpected refusal: {err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_budget_tracking() {
        let guard = BudgetGuard::new();
        guard.set_budget("test-key", 1.0);

        assert!(guard.check("test-key").await.is_ok());
        guard.record_spend("test-key", 0.5);
        assert!(guard.check("test-key").await.is_ok());
        guard.record_spend("test-key", 0.6);
        assert!(guard.check("test-key").await.is_err()); // 1.1 > 1.0
    }

    #[tokio::test]
    async fn test_no_limit_allows_all() {
        let guard = BudgetGuard::new();
        // No limit set -> always allowed
        assert!(guard.check("any-key").await.is_ok());
        guard.record_spend("any-key", 100.0);
        assert!(guard.check("any-key").await.is_ok());
    }

    #[tokio::test]
    async fn test_rate_limit() {
        let guard = BudgetGuard::new();
        guard.set_rate_limit("test-key", 2);

        assert!(guard.check("test-key").await.is_ok());
        assert!(guard.check("test-key").await.is_ok());
        assert!(guard.check("test-key").await.is_err()); // 3rd request blocked
    }

    #[test]
    fn with_keys_seeds_the_key_store_without_env_mutation() {
        // Deliberately runs WITHOUT holding ENV_LOCK: this constructor must
        // not read or write STOKE_API_KEYS / STOKE_DEV, so it is safe to run
        // concurrently with the env-dependent auth tests.
        let auth = Auth::with_keys(&["gateway-key", "spare-key"]);
        assert_eq!(
            auth.validate(Some("Bearer gateway-key")),
            Some("gateway-key".to_string())
        );
        assert_eq!(auth.validate(Some("Bearer nope")), None);
        assert_eq!(
            auth.validate_gateway(Some("spare-key"), Some("Bearer gateway-key")),
            Some("spare-key".to_string()),
            "x-stoke-key stays authoritative"
        );
        assert_eq!(
            auth.validate_gateway(None, Some("Bearer gateway-key")),
            Some("gateway-key".to_string())
        );
        assert_eq!(auth.validate_gateway(None, None), None);
        assert!(
            auth.is_auth_enabled(),
            "keys are present even though the process env has none"
        );
    }

    #[test]
    fn expired_keys_are_rejected_at_request_time_on_every_auth_path() {
        let auth = Auth::with_keys(&["old-key", "new-key"]);
        let now = chrono::Utc::now().timestamp();
        auth.set_expiry("old-key", now + 3600);
        auth.set_expiry("new-key", now + 7200);
        // Overlap: both keys valid before the old key's expiry.
        assert_eq!(auth.validate(Some("Bearer old-key")).as_deref(), Some("old-key"));
        assert_eq!(auth.validate(Some("Bearer new-key")).as_deref(), Some("new-key"));
        // Expiry passes (no restart): the old key is refused everywhere.
        auth.set_expiry("old-key", now - 1);
        assert_eq!(auth.validate(Some("Bearer old-key")), None);
        assert_eq!(auth.validate_gateway(Some("old-key"), None), None);
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", "old-key".parse().unwrap());
        assert_eq!(auth.validate_gateway_headers(&headers), None);
        assert_eq!(auth.validate(Some("Bearer new-key")).as_deref(), Some("new-key"));
    }

    #[test]
    fn test_auth_dev_mode() {
        // STOKE_DEV=1 + no keys → anonymous access allowed
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("STOKE_API_KEYS");
        std::env::set_var("STOKE_DEV", "1");
        let auth = Auth::new();
        assert_eq!(auth.validate(None), Some("anonymous".to_string()));
        assert_eq!(
            auth.validate(Some("Bearer anything")),
            Some("anonymous".to_string())
        );
        std::env::remove_var("STOKE_DEV");
    }

    #[test]
    fn test_key_policy_caps_enforce() {
        let g = BudgetGuard::new();
        g.set_budget("k", 0.01);
        g.record_spend("k", 0.02); // over the cap
                                   // check() must now refuse this key
        let refused = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(g.check("k"))
            .is_err();
        assert!(refused, "spend over cap must be refused");
    }

    #[test]
    fn test_auth_rejects_by_default() {
        // No STOKE_DEV, no STOKE_API_KEYS → reject all
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("STOKE_DEV");
        std::env::remove_var("STOKE_API_KEYS");
        let auth = Auth::new();
        assert_eq!(auth.validate(None), None);
        assert_eq!(auth.validate(Some("Bearer anything")), None);
    }

    #[test]
    fn gateway_header_keeps_upstream_authorization_separate() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("STOKE_DEV");
        std::env::set_var("STOKE_API_KEYS", "gateway-key");
        let auth = Auth::new();

        assert_eq!(
            auth.validate_gateway(
                Some("gateway-key"),
                Some("Bearer upstream-subscription-token")
            ),
            Some("gateway-key".to_string())
        );
        assert_eq!(
            auth.validate_gateway(Some("wrong-gateway-key"), Some("Bearer gateway-key")),
            None,
            "an explicit but invalid x-stoke-key must not fall back to Authorization"
        );

        std::env::remove_var("STOKE_API_KEYS");
    }

    #[test]
    fn auth_trims_and_rejects_empty_gateway_credentials() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("STOKE_DEV");
        std::env::set_var("STOKE_API_KEYS", " ,valid-key");
        let auth = Auth::new();

        assert_eq!(auth.validate_gateway(Some(""), None), None);
        assert_eq!(auth.validate_gateway(Some("   "), None), None);
        assert_eq!(auth.validate(Some("Bearer ")), None);
        assert_eq!(
            auth.validate_gateway(Some(" valid-key "), None),
            Some("valid-key".to_string())
        );

        std::env::set_var("STOKE_API_KEYS", " 	,  ");
        let closed = Auth::new();
        assert_eq!(
            closed.validate(None),
            None,
            "whitespace-only env stays fail-closed"
        );

        std::env::remove_var("STOKE_API_KEYS");
    }

    #[tokio::test]
    async fn test_loop_detection() {
        let guard = BudgetGuard::new();
        let key = "loop-test-key";
        let prompt = "hash123";

        // First 4 requests: OK (threshold is 5)
        for i in 0..4 {
            assert!(
                guard.check_with_prompt(key, prompt, "").await.is_ok(),
                "request {} should pass",
                i
            );
        }

        // 5th request: trips the circuit breaker
        let result = guard.check_with_prompt(key, prompt, "").await;
        assert!(result.is_err(), "5th request should be blocked");
        let err = result.unwrap_err();
        assert!(
            err.contains("Loop detected"),
            "error should mention loop: {}",
            err
        );

        // Subsequent requests: blocked
        assert!(guard.check_with_prompt(key, prompt, "").await.is_err());
        assert!(guard
            .check_with_prompt(key, "different-hash", "")
            .await
            .is_err());
        assert!(guard.is_loop_blocked(key));
    }

    #[tokio::test]
    async fn repeated_templates_are_independent_but_rpm_is_shared() {
        let guard = BudgetGuard::new();
        let key = "test-key";
        guard.set_rate_limit(key, 6);
        for _ in 0..4 {
            assert!(guard.check_scoped(key, Some("A"), "template", "").await.is_ok());
        }
        assert!(guard.check_scoped(key, Some("A"), "template", "").await.is_err());
        assert!(guard.check_scoped(key, Some("B"), "template", "").await.is_ok());
        assert!(guard.check_scoped(key, Some("B"), "new", "").await.unwrap_err().starts_with("Rate limit exceeded"));
    }

    #[tokio::test]
    async fn test_loop_detection_different_prompts() {
        let guard = BudgetGuard::new();
        let key = "loop-diff-key";

        // Same key, different prompt hashes: should NOT trigger loop detection
        for i in 0..10 {
            let prompt = format!("hash-{}", i);
            assert!(
                guard.check_with_prompt(key, &prompt, "").await.is_ok(),
                "different prompts should not loop"
            );
        }
        assert!(!guard.is_loop_blocked(key));
    }

    #[tokio::test]
    async fn test_loop_detection_no_hash() {
        let guard = BudgetGuard::new();
        let key = "loop-nohash-key";

        // Empty prompt hash: loop detection not active, should never block
        for _ in 0..100 {
            assert!(guard.check_with_prompt(key, "", "").await.is_ok());
        }
        assert!(!guard.is_loop_blocked(key));
    }

    #[test]
    fn test_cosine_similarity() {
        // Identical vectors -> 1.0
        let a = vec![1.0, 2.0, 3.0];
        assert!((cosine_similarity(&a, &a) - 1.0).abs() < 0.001);

        // Orthogonal vectors -> 0.0
        let b = vec![1.0, 0.0, 0.0];
        let c = vec![0.0, 1.0, 0.0];
        assert!(cosine_similarity(&b, &c).abs() < 0.001);

        // Empty -> 0.0
        assert_eq!(cosine_similarity(&[], &[]), 0.0);

        // Different lengths -> 0.0
        assert_eq!(cosine_similarity(&[1.0], &[1.0, 2.0]), 0.0);
    }
}
#[cfg(test)]
mod reservation_tests {
    use super::*;

    fn guard_with_cap(key: &str, cap: f64) -> Arc<BudgetGuard> {
        let g = Arc::new(BudgetGuard::new());
        g.set_budget(key, cap);
        g
    }

    #[test]
    fn reservation_settle_owns_only_its_durable_hold() {
        let mut guard = BudgetGuard::new();
        guard.set_budget("k", 1.0);
        let ledger = std::sync::Arc::new(crate::ledger::Ledger::open_in_memory().unwrap());
        guard.attach_ledger(std::sync::Arc::clone(&ledger));
        let guard = std::sync::Arc::new(guard);
        let key_id = guard.durable_key_id_for("k").unwrap();
        let mut first = guard.try_reserve("k", 0.40).unwrap().unwrap();
        let second = guard.try_reserve("k", 0.30).unwrap().unwrap();

        first.mark_dispatched();
        first.settle(0.20, false).unwrap();

        assert_eq!(ledger.spend(&key_id).unwrap(), 0.20);
        assert_eq!(ledger.held(&key_id).unwrap(), 0.30);
        drop(second);
        assert_eq!(ledger.held(&key_id).unwrap(), 0.0);
    }

    #[test]
    fn dispatched_drop_conservatively_settles_only_its_own_hold() {
        let mut guard = BudgetGuard::new();
        guard.set_budget("k", 1.0);
        let ledger = std::sync::Arc::new(crate::ledger::Ledger::open_in_memory().unwrap());
        guard.attach_ledger(std::sync::Arc::clone(&ledger));
        let guard = std::sync::Arc::new(guard);
        let key_id = guard.durable_key_id_for("k").unwrap();
        let mut first = guard.try_reserve("k", 0.40).unwrap().unwrap();
        let second = guard.try_reserve("k", 0.30).unwrap().unwrap();
        first.mark_dispatched();
        drop(first);

        assert_eq!(ledger.spend(&key_id).unwrap(), 0.40);
        assert_eq!(ledger.held(&key_id).unwrap(), 0.30);
        assert_eq!(ledger.list_spend().unwrap()[0].estimated_usd, 0.40);
        drop(second);
        assert_eq!(ledger.held(&key_id).unwrap(), 0.0);
    }

    #[test]
    fn budget_admission_is_atomic_across_actual_sqlite_connections() {
        use std::sync::{Arc, Barrier};
        let dir = std::env::temp_dir().join(format!(
            "stoke-budget-atomic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("ledger.db");
        let seed = crate::ledger::Ledger::open(&path).unwrap();
        drop(seed);
        let barrier = Arc::new(Barrier::new(2));
        let after_reserve = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            let after_reserve = Arc::clone(&after_reserve);
            handles.push(std::thread::spawn(move || {
                let mut budget = BudgetGuard::new();
                budget.set_budget("k", 0.10);
                let ledger = Arc::new(crate::ledger::Ledger::open(&path).unwrap());
                budget.attach_ledger(Arc::clone(&ledger));
                let budget = Arc::new(budget);
                barrier.wait();
                let reservation = budget.try_reserve("k", 0.06);
                let admitted = reservation.is_ok();
                after_reserve.wait();
                drop(reservation);
                admitted
            }));
        }
        let admitted = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|admitted| *admitted)
            .count();
        assert_eq!(admitted, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hold_is_refused_when_it_would_cross_the_cap() {
        let g = guard_with_cap("k", 0.10);
        let _first = g.try_reserve("k", 0.06).unwrap().expect("fits");
        // 0.06 held + 0.06 more = 0.12 > 0.10
        let err = g.try_reserve("k", 0.06).unwrap_err();
        assert!(
            err.contains("in flight"),
            "the refusal must explain what is held: {err}"
        );
        assert_eq!(
            g.reserved_spend("k"),
            0.06,
            "a refused hold must not be taken"
        );
    }

    #[test]
    fn a_hold_is_released_when_its_guard_drops() {
        let g = guard_with_cap("k", 0.10);
        {
            let _hold = g.try_reserve("k", 0.09).unwrap().expect("fits");
            assert_eq!(g.reserved_spend("k"), 0.09);
            assert!(g.try_reserve("k", 0.05).is_err(), "no room while held");
        }
        assert_eq!(g.reserved_spend("k"), 0.0, "the hold must not leak");
        assert!(g.try_reserve("k", 0.05).is_ok(), "room again once released");
    }

    #[test]
    fn holds_stack_and_release_independently() {
        let g = guard_with_cap("k", 1.0);
        let a = g.try_reserve("k", 0.30).unwrap().unwrap();
        let b = g.try_reserve("k", 0.40).unwrap().unwrap();
        assert!((g.reserved_spend("k") - 0.70).abs() < 1e-9);
        drop(a);
        assert!((g.reserved_spend("k") - 0.40).abs() < 1e-9);
        drop(b);
        assert_eq!(g.reserved_spend("k"), 0.0);
    }

    #[test]
    fn spend_and_holds_are_counted_together() {
        let g = guard_with_cap("k", 0.10);
        g.record_spend("k", 0.06);
        assert!(
            g.try_reserve("k", 0.05).is_err(),
            "0.06 spent + 0.05 held > 0.10"
        );
        assert!(
            g.try_reserve("k", 0.04).is_ok(),
            "0.06 + 0.04 == 0.10 exactly"
        );
    }

    #[test]
    fn an_uncapped_key_is_never_held() {
        // Nothing to protect, so nothing to reserve — and no refusals.
        let g = Arc::new(BudgetGuard::new());
        assert!(g.try_reserve("no-cap", 999.0).unwrap().is_none());
        assert_eq!(g.reserved_spend("no-cap"), 0.0);
    }

    #[test]
    fn a_zero_cost_request_takes_no_hold() {
        // An unpriced model, or free-tier compute: there is nothing to reserve.
        let g = guard_with_cap("k", 0.10);
        assert!(g.try_reserve("k", 0.0).unwrap().is_none());
        assert_eq!(g.reserved_spend("k"), 0.0);
    }

    #[tokio::test]
    async fn admission_sees_money_held_by_requests_still_in_flight() {
        // The whole point: a stream is charged when it ends, so without the hold
        // a second request is admitted against a spend figure of $0.
        let g = guard_with_cap("k", 0.10);
        let _in_flight = g.try_reserve("k", 0.10).unwrap().expect("fits exactly");
        let verdict = g.check_with_prompt("k", "hash", "prompt").await;
        assert!(verdict.is_err(), "admission must see the in-flight hold");
        assert!(verdict.unwrap_err().contains("Budget exceeded"));
    }
}
