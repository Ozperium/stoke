use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub server: ServerConfig,
    pub routing: Option<String>,
    pub default_model: Option<String>,
    #[serde(default)]
    pub providers: Vec<ProviderConfig>,
    #[serde(default)]
    pub plugins: crate::plugins::PluginConfig,
    #[serde(default)]
    pub builtins: crate::builtins::BuiltinConfig,
    #[serde(default)]
    pub routes: Vec<crate::builtins::RouteProfile>,
    /// Per-key policy: spend caps and rate limits. Applied to the BudgetGuard
    /// at startup. The `key` values must also be present in STOKE_API_KEYS.
    #[serde(default)]
    pub keys: Vec<KeyPolicy>,
    /// Role → model assignments for `routing = "auto"`. Anything not set here
    /// is resolved from models discovered on your own nodes; Stoke itself
    /// ships with no model names.
    #[serde(default)]
    pub auto_route: AutoRouteConfig,
    /// Model prices. Stoke ships none — an unpriced model on a metered provider
    /// is refused, because spend it cannot measure is spend `budget_usd` cannot cap.
    #[serde(default)]
    pub pricing: PricingConfig,
    /// Ceilings on how much work one inbound request may fan out into.
    #[serde(default)]
    pub limits: LimitsConfig,
    /// Subscription fallback: what a `claude_subscription` provider may do when
    /// the flat plan refuses traffic. Off by default.
    #[serde(default)]
    pub subscription_fallback: SubscriptionFallbackConfig,
    /// Applications that gateway keys are bound to (`[[keys]] app = "..."`):
    /// per-endpoint model allowlists, aliases and app-wide limits.
    #[serde(default)]
    pub apps: HashMap<String, AppConfig>,
    /// Native OpenAI audio routes (`/v1/audio/transcriptions`, `/v1/audio/speech`).
    #[serde(default)]
    pub audio: AudioConfig,
    /// `[mcp]`: the management endpoint (`/mcp`) and its state file.
    #[serde(default)]
    pub mcp: McpConfig,
    /// `[admin]`: management credentials (digests only) beyond `STOKE_ADMIN_KEY`.
    #[serde(default)]
    pub admin: AdminConfig,
    /// Runtime-managed keys and app model lists, merged over this file's
    /// `[[keys]]` and `[apps]` (see `managed.rs`). Never read from TOML.
    #[serde(skip)]
    pub managed: std::sync::Arc<crate::managed::ManagedStore>,
    /// The file this config was loaded from, when loaded from disk.
    #[serde(skip)]
    pub source_path: Option<PathBuf>,
}

/// `[mcp]`: the Model Context Protocol management endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpConfig {
    /// Serve `/mcp` (default true). It always requires an admin credential.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Serve `/mcp` when `[server] host` is not a loopback address. Off by
    /// default: management stays on the local machine unless you opt in.
    #[serde(default)]
    pub allow_non_loopback: bool,
    /// Managed state file. Relative paths resolve against the config file's
    /// directory. Default: `stoke.managed.json` next to `stoke.toml`.
    /// `STOKE_MANAGED_PATH` overrides it.
    #[serde(default)]
    pub state_path: Option<String>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self { enabled: true, allow_non_loopback: false, state_path: None }
    }
}

fn default_true() -> bool {
    true
}

/// `[admin]`: additional management credentials, stored as SHA-256 digests.
/// `STOKE_ADMIN_KEY` (read + write) and `STOKE_ADMIN_READ_KEY` (read only)
/// need no entry here.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AdminConfig {
    #[serde(default)]
    pub keys: Vec<AdminKeyConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminKeyConfig {
    /// Label used in the audit log.
    pub name: String,
    /// Lowercase hex SHA-256 of the admin secret (`printf %s "$KEY" | shasum -a 256`).
    pub sha256: String,
    /// `read` (status, listings, budget, usage) and/or `write` (key and app
    /// changes). Default: both.
    #[serde(default = "default_admin_scopes")]
    pub scopes: Vec<String>,
}

fn default_admin_scopes() -> Vec<String> {
    vec![ADMIN_SCOPE_READ.to_string(), ADMIN_SCOPE_WRITE.to_string()]
}

pub const ADMIN_SCOPE_READ: &str = "read";
pub const ADMIN_SCOPE_WRITE: &str = "write";

/// Endpoint scopes a `[[keys]]` entry may grant. Without `scopes`, a key may
/// use every endpoint its models support (text always; audio when its app
/// lists models for that endpoint); `scopes` narrows it to exactly the listed
/// ones. Realtime always requires an explicit scope.
pub const SCOPE_TEXT: &str = "text";
pub const SCOPE_AUDIO_TRANSCRIBE: &str = "audio.transcribe";
pub const SCOPE_AUDIO_SPEECH: &str = "audio.speech";
pub const SCOPE_REALTIME: &str = "realtime";
pub const KNOWN_SCOPES: &[&str] = &[SCOPE_TEXT, SCOPE_AUDIO_TRANSCRIBE, SCOPE_AUDIO_SPEECH, SCOPE_REALTIME];

/// One application (e.g. `[apps.zoe]`). Stoke ships no model names: every
/// list here is operator config.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppConfig {
    /// Models this app may use on `/v1/audio/transcriptions` (after alias
    /// resolution). Empty = none: an app must opt every audio model in.
    #[serde(default)]
    pub transcriptions: Vec<String>,
    /// Models this app may use on `/v1/audio/speech`.
    #[serde(default)]
    pub speech: Vec<String>,
    /// `alias = "model"` for transcriptions, so the client can keep sending a
    /// stable name while the operator switches the upstream model.
    #[serde(default)]
    pub transcription_aliases: HashMap<String, String>,
    /// `alias = "model"` for speech.
    #[serde(default)]
    pub speech_aliases: HashMap<String, String>,
    /// App-wide requests per rolling minute across all of its keys (0 = unlimited).
    #[serde(default)]
    pub rate_limit_rpm: u32,
    /// App-wide concurrent audio requests (0 = unlimited).
    #[serde(default)]
    pub max_concurrent: u32,
    /// App-wide audio seconds per UTC day, from provider usage/duration when
    /// known (0 = unlimited).
    #[serde(default)]
    pub audio_seconds_per_day: f64,
}

/// `[audio]`: per-route limits for the native audio endpoints.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AudioConfig {
    #[serde(default)]
    pub transcriptions: TranscriptionRouteConfig,
    #[serde(default)]
    pub speech: SpeechRouteConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptionRouteConfig {
    /// Maximum request body (multipart) size in bytes. Checked against
    /// Content-Length before reading and counted while reading; over it is
    /// a 413 before any provider traffic. Default 25 MB (25,000,000 bytes).
    #[serde(default = "default_transcription_max_bytes")]
    pub max_upload_bytes: u64,
    /// Total upstream timeout (connect + response + body), seconds.
    #[serde(default = "default_transcription_timeout")]
    pub timeout_secs: u64,
    /// Provider tiers this route may use. Empty permits every tier.
    #[serde(default)]
    pub allowed_tiers: Vec<String>,
    /// Append a metadata-only JSONL line to `[builtins.audit_log] path`.
    /// Off by default; never includes audio, transcript or prompt.
    #[serde(default)]
    pub audit_log: bool,
    /// Budget-hold sizing: upper bound on audio duration per request.
    #[serde(default = "default_max_audio_seconds")]
    pub max_audio_seconds: u64,
    /// Budget-hold sizing: assumed lowest encoded bitrate, bytes per second
    /// of audio (2000 = 16 kbit/s voice codecs).
    #[serde(default = "default_assumed_bytes_per_second")]
    pub assumed_bytes_per_second: u64,
    /// Budget-hold sizing: audio input tokens per second of audio.
    #[serde(default = "default_audio_tokens_per_second")]
    pub audio_tokens_per_second: u64,
    /// Budget-hold sizing: transcript output tokens per second of audio.
    #[serde(default = "default_output_tokens_per_second")]
    pub output_tokens_per_second: u64,
}

impl Default for TranscriptionRouteConfig {
    fn default() -> Self {
        Self {
            max_upload_bytes: default_transcription_max_bytes(),
            timeout_secs: default_transcription_timeout(),
            allowed_tiers: Vec::new(),
            audit_log: false,
            max_audio_seconds: default_max_audio_seconds(),
            assumed_bytes_per_second: default_assumed_bytes_per_second(),
            audio_tokens_per_second: default_audio_tokens_per_second(),
            output_tokens_per_second: default_output_tokens_per_second(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeechRouteConfig {
    /// Maximum JSON request body in bytes (default 8 KB = 8192).
    #[serde(default = "default_speech_max_body")]
    pub max_body_bytes: u64,
    /// Maximum `input` length in Unicode characters (default 4096).
    #[serde(default = "default_speech_max_input_chars")]
    pub max_input_chars: u64,
    /// Upstream timeout to the first response byte (headers), seconds. The
    /// audio stream itself is not bounded by a total timeout.
    #[serde(default = "default_speech_first_byte_timeout")]
    pub first_byte_timeout_secs: u64,
    #[serde(default)]
    pub allowed_tiers: Vec<String>,
    #[serde(default)]
    pub audit_log: bool,
    /// Budget-hold sizing: audio output tokens per input character.
    #[serde(default = "default_output_tokens_per_char")]
    pub output_tokens_per_char: u64,
}

impl Default for SpeechRouteConfig {
    fn default() -> Self {
        Self {
            max_body_bytes: default_speech_max_body(),
            max_input_chars: default_speech_max_input_chars(),
            first_byte_timeout_secs: default_speech_first_byte_timeout(),
            allowed_tiers: Vec::new(),
            audit_log: false,
            output_tokens_per_char: default_output_tokens_per_char(),
        }
    }
}

fn default_transcription_max_bytes() -> u64 {
    25_000_000
}
fn default_transcription_timeout() -> u64 {
    120
}
fn default_max_audio_seconds() -> u64 {
    1500
}
fn default_assumed_bytes_per_second() -> u64 {
    2000
}
fn default_audio_tokens_per_second() -> u64 {
    50
}
fn default_output_tokens_per_second() -> u64 {
    10
}
fn default_speech_max_body() -> u64 {
    8192
}
fn default_speech_max_input_chars() -> u64 {
    4096
}
fn default_speech_first_byte_timeout() -> u64 {
    60
}
fn default_output_tokens_per_char() -> u64 {
    20
}

/// Prices for audio models, USD. Any subset may be set; what is set decides
/// how a request is metered (see `audio::cost`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq)]
pub struct AudioPricing {
    /// Text input tokens (transcription prompt, speech input text), per 1M.
    #[serde(default)]
    pub input_per_1m: Option<f64>,
    /// Audio input tokens (transcription), per 1M. Falls back to input_per_1m.
    #[serde(default)]
    pub audio_input_per_1m: Option<f64>,
    /// Output tokens (transcript text, or speech audio), per 1M.
    #[serde(default)]
    pub output_per_1m: Option<f64>,
    /// Transcription: USD per audio minute when the provider reports only a
    /// duration (or none and the duration is otherwise known).
    #[serde(default)]
    pub per_minute: Option<f64>,
    /// Speech: USD per 1M input characters when the provider reports no usage.
    #[serde(default)]
    pub per_1m_chars: Option<f64>,
}

impl AudioPricing {
    fn fields(&self) -> [Option<f64>; 5] {
        [
            self.input_per_1m,
            self.audio_input_per_1m,
            self.output_per_1m,
            self.per_minute,
            self.per_1m_chars,
        ]
    }
}

/// `expires_at` accepts an RFC 3339 string or a Unix timestamp (seconds).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ExpiresAt {
    Unix(i64),
    Rfc3339(String),
}

impl ExpiresAt {
    pub fn epoch_secs(&self) -> Result<i64, String> {
        match self {
            ExpiresAt::Unix(n) => Ok(*n),
            ExpiresAt::Rfc3339(s) => chrono::DateTime::parse_from_rfc3339(s.trim())
                .map(|t| t.timestamp())
                .map_err(|_| format!("expires_at '{s}' is not an RFC 3339 timestamp")),
        }
    }
}

/// Operator-declared model prices.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PricingConfig {
    /// `[pricing.models."<model>"] input_per_1m = .., output_per_1m = ..`
    #[serde(default)]
    pub models: HashMap<String, crate::cost::ModelPricing>,
    /// Maximum upstream context size per model, required for capped encrypted Responses replay.
    #[serde(default)]
    pub responses_replay_context_tokens: HashMap<String, u64>,
    /// `"refuse"` (default) or `"free"`: what to do when a metered provider is
    /// asked for a model with no declared price.
    #[serde(default = "default_unpriced")]
    pub unpriced: String,
    /// `[pricing.audio."<model>"]`: audio-route prices. A model without an
    /// entry here falls back to its `[pricing.models]` token prices.
    #[serde(default)]
    pub audio: HashMap<String, AudioPricing>,
}

fn default_unpriced() -> String {
    "refuse".to_string()
}

/// What a `claude_subscription` provider may do when the flat plan refuses
/// traffic (usage limit / rate limit). Stoke ships no model names here: the
/// fallback is described by provider NAME and family, resolved against the
/// live provider list at request time.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SubscriptionFallbackConfig {
    /// Off by default — a subscription serving its own plan never silently
    /// substitutes another backend.
    #[serde(default)]
    pub enabled: bool,
    /// Codex-family provider NAME to try when Anthropic returns 429. Empty
    /// means the first `codex_subscription` provider, and only when that
    /// provider has no explicit `models` list (operator opted into discovery).
    #[serde(default)]
    pub codex_provider: Option<String>,
    /// Whether local openai_compatible providers (tier local|remote) may serve
    /// as the last resort. Off by default.
    #[serde(default)]
    pub allow_local: bool,
}

impl SubscriptionFallbackConfig {
    pub fn is_default(&self) -> bool {
        !self.enabled && self.codex_provider.is_none() && !self.allow_local
    }
}

/// One inbound HTTP request can become many billed provider calls. `routing`,
/// `vote_models` and `n_samples` arrive in the request body, so without these
/// ceilings the caller — not the operator — decides how much money a request
/// may spend.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitsConfig {
    /// Max samples for `self_consistency`, regardless of what the caller asks for.
    #[serde(default = "default_max_n_samples")]
    pub max_n_samples: usize,
    /// Max models in a voting/cascade list.
    #[serde(default = "default_max_vote_models")]
    pub max_vote_models: usize,
    /// Whether a caller may select a multi-call routing pattern in the request
    /// body. Off by default: fan-out is an operator decision, expressed as a
    /// `[[routes]]` profile or the top-level `routing` setting.
    #[serde(default)]
    pub allow_caller_routing: bool,
    /// Output limit sent upstream when the caller omits one. The reservation
    /// uses the same enforced limit; it is not merely a billing assumption.
    #[serde(default = "default_assumed_max_output_tokens")]
    pub assumed_max_output_tokens: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_n_samples: default_max_n_samples(),
            max_vote_models: default_max_vote_models(),
            allow_caller_routing: false,
            assumed_max_output_tokens: default_assumed_max_output_tokens(),
        }
    }
}

fn default_max_n_samples() -> usize {
    5
}
fn default_max_vote_models() -> usize {
    5
}
fn default_assumed_max_output_tokens() -> u64 {
    2048
}

/// Routing patterns that issue more than one provider call per request.
pub fn is_fanout_routing(routing: &str) -> bool {
    matches!(
        routing,
        "parallel_vote"
            | "self_consistency"
            | "deliberation"
            | "test_vote"
            | "cascade"
            | "cascade_test"
            | "stream_race"
    )
}

/// A role accepts one model or an ordered candidate list. With a list, the
/// FIRST entry is the preference (quality floor); later entries are explicitly
/// acceptable alternates the optimizer may pick for cost/latency.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RoleModels {
    One(String),
    Many(Vec<String>),
}

impl RoleModels {
    pub fn as_vec(&self) -> Vec<String> {
        match self {
            RoleModels::One(s) => vec![s.clone()],
            RoleModels::Many(v) => v.clone(),
        }
    }
}

fn role_vec(r: &Option<RoleModels>) -> Vec<String> {
    r.as_ref().map(|m| m.as_vec()).unwrap_or_default()
}

/// Explicit model choices for auto-routing roles. All optional.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AutoRouteConfig {
    /// Everyday default (chat, fallback for unresolved roles).
    #[serde(default)]
    pub fast: Option<RoleModels>,
    /// Code generation. For agent harnesses these should be models that
    /// emit structured tool_calls.
    #[serde(default)]
    pub coder: Option<RoleModels>,
    /// Step-by-step reasoning.
    #[serde(default)]
    pub reasoner: Option<RoleModels>,
    /// Oversized prompts.
    #[serde(default)]
    pub long_context: Option<RoleModels>,
    /// Quality-mode target (typically paid/cloud). Config-only — never guessed.
    /// The FIRST entry is also the counterfactual price for the savings receipts.
    #[serde(default)]
    pub quality: Option<RoleModels>,
    /// Candidates for validated (test-verified) patterns.
    #[serde(default)]
    pub vote_models: Vec<String>,
    /// Hedged dispatch: race small prompts across idle zero-marginal nodes,
    /// first token wins. Costs duplicate local compute; off by default.
    #[serde(default)]
    pub hedge: bool,
}

impl AutoRouteConfig {
    pub fn fast_vec(&self) -> Vec<String> {
        role_vec(&self.fast)
    }
    pub fn coder_vec(&self) -> Vec<String> {
        role_vec(&self.coder)
    }
    pub fn reasoner_vec(&self) -> Vec<String> {
        role_vec(&self.reasoner)
    }
    pub fn long_context_vec(&self) -> Vec<String> {
        role_vec(&self.long_context)
    }
    pub fn quality_vec(&self) -> Vec<String> {
        role_vec(&self.quality)
    }
}

/// Per-API-key enforcement policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyPolicy {
    /// The API key this policy applies to (must be a configured auth key).
    pub key: String,
    /// Hard spend cap in USD. Requests are refused once cumulative spend
    /// reaches this. Omitted or 0.0 = unlimited.
    #[serde(default)]
    pub budget_usd: f64,
    /// Max requests per rolling 60s window. Omitted or 0 = unlimited.
    #[serde(default)]
    pub rate_limit_rpm: u32,
    /// Opt-in for a trusted application key. A missing limit preserves the
    /// ordinary per-key policy. Explicit zero is a configuration error.
    /// Visitor keys are limited to text, even when their app supports audio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visitor_daily_actions: Option<u32>,
    /// Gateway calls allowed under one visitor action ID (default 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visitor_max_calls_per_action: Option<u32>,
    /// Application this key belongs to (`[apps.<name>]`). Its model
    /// allowlists, aliases and app-wide limits then apply to this key.
    #[serde(default)]
    pub app: Option<String>,
    /// Optional endpoint restriction. When present, the key may use exactly
    /// these scopes: "text", "audio.transcribe", "audio.speech", "realtime".
    /// Omitted = every endpoint the key's models support: text endpoints
    /// (chat, messages, responses, route profiles) always, plus each audio
    /// endpoint for which its `[apps.<app>]` lists at least one model. A key
    /// without an app keeps the pre-audio contract (text endpoints only).
    /// A visitor key can only declare "text".
    #[serde(default)]
    pub scopes: Option<Vec<String>>,
    /// After this instant the key is rejected (401) everywhere, without a
    /// restart. Used to rotate keys: configure the new key and give the old
    /// one an expiry so both are valid during the overlap.
    #[serde(default)]
    pub expires_at: Option<ExpiresAt>,
    /// Concurrent audio requests for this key (0 = unlimited).
    #[serde(default)]
    pub max_concurrent: u32,
    /// Audio seconds per UTC day for this key (0 = unlimited).
    #[serde(default)]
    pub audio_seconds_per_day: f64,
}

impl Config {
    /// The policy for a validated gateway key: its `[[keys]]` entry, or the
    /// equivalent policy of an active runtime-managed key.
    pub fn key_policy(&self, key: &str) -> Option<KeyPolicy> {
        self.keys
            .iter()
            .find(|p| p.key == key)
            .cloned()
            .or_else(|| self.managed.policy_for_secret(key))
    }

    /// `[apps.<name>]` with any runtime override applied; managed-only apps
    /// start from an empty app.
    pub fn app(&self, name: &str) -> Option<AppConfig> {
        let base = self.apps.get(name).cloned();
        match (base, self.managed.app_override(name)) {
            (Some(mut app), Some(ov)) => {
                ov.apply(&mut app);
                Some(app)
            }
            (Some(app), None) => Some(app),
            (None, Some(ov)) => {
                let mut app = AppConfig::default();
                ov.apply(&mut app);
                Some(app)
            }
            (None, None) => None,
        }
    }

    /// Every app name, TOML-defined or managed, sorted.
    pub fn app_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.apps.keys().cloned().collect();
        names.extend(self.managed.snapshot().apps.into_keys());
        names.sort();
        names.dedup();
        names
    }

    /// Where runtime-managed state lives: `STOKE_MANAGED_PATH`, else
    /// `[mcp] state_path` (relative to the config file), else
    /// `stoke.managed.json` next to the config file.
    pub fn managed_state_path(&self) -> Option<PathBuf> {
        if let Some(p) = env::var_os("STOKE_MANAGED_PATH").filter(|p| !p.is_empty()) {
            return Some(PathBuf::from(p));
        }
        let dir = self.source_path.as_ref().and_then(|p| p.parent()).map(PathBuf::from);
        match (&self.mcp.state_path, dir) {
            (Some(p), _) if PathBuf::from(p).is_absolute() => Some(PathBuf::from(p)),
            (Some(p), Some(dir)) => Some(dir.join(p)),
            (None, Some(dir)) => Some(dir.join("stoke.managed.json")),
            (_, None) => None,
        }
    }

    /// Whether a validated gateway key may use `scope`.
    ///
    /// One key serves every endpoint its models support; the request's
    /// `model` field (and the app's allowlists/aliases) selects the model.
    /// Explicit `scopes` only narrow that. Keys with no `[[keys]]` entry, or
    /// with neither `scopes` nor `app`, keep the legacy text-only contract.
    /// Visitor allowances apply to text only. Realtime is never granted implicitly.
    pub fn key_allows_scope(&self, key: &str, scope: &str) -> bool {
        let Some(policy) = self.key_policy(key) else {
            return scope == SCOPE_TEXT;
        };
        // An app can acquire audio models at runtime via a managed override.
        // Never allow such a change to broaden a visitor key's permissions.
        if policy.visitor_daily_actions.is_some() && scope != SCOPE_TEXT {
            return false;
        }
        if let Some(scopes) = &policy.scopes {
            return scopes.iter().any(|s| s == scope);
        }
        let app = policy.app.as_deref().and_then(|name| self.app(name));
        match scope {
            SCOPE_TEXT => true,
            SCOPE_AUDIO_TRANSCRIBE => app.is_some_and(|a| !a.transcriptions.is_empty()),
            SCOPE_AUDIO_SPEECH => app.is_some_and(|a| !a.speech.is_empty()),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}
fn default_port() -> u16 {
    8787
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub name: String,
    #[serde(default = "openai_compatible")]
    pub r#type: String,
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub api_key_env: String,
    #[serde(default)]
    pub models: Vec<String>,
    /// Tier: "local" (this machine), "remote" (another machine on LAN), "cloud"
    #[serde(default)]
    pub tier: String,
}

fn openai_compatible() -> String {
    "openai_compatible".to_string()
}

impl ProviderConfig {
    /// A ChatGPT/Codex subscription passthrough provider. Its credential is
    /// the client's own ChatGPT OAuth token carried in `Authorization` — never
    /// a configured API key — so the whole api_key machinery is inapplicable.
    pub fn is_subscription(&self) -> bool {
        self.r#type == "codex_subscription"
    }

    /// Resolve the API key — direct value or from env var.
    pub fn resolve_api_key(&self) -> String {
        if !self.api_key.is_empty() {
            return self.api_key.clone();
        }
        if !self.api_key_env.is_empty() {
            return env::var(&self.api_key_env).unwrap_or_default();
        }
        String::new()
    }
}

impl Config {
    /// Load config from file, searching default locations.
    pub fn load() -> Result<Self, String> {
        let path = Self::find_config_path()?;
        let content = std::fs::read_to_string(&path)
            .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
        let mut config: Config = toml::from_str(&content)
            .map_err(|e| format!("Failed to parse {}: {}", path.display(), e))?;
        config.source_path = Some(std::fs::canonicalize(&path).unwrap_or(path.clone()));

        // Warn about plaintext API keys in config
        for p in &config.providers {
            if !p.api_key.is_empty() && p.api_key != "ollama-local" && !p.is_subscription() {
                eprintln!(
                    "⚠ Security: provider '{}' has plaintext api_key in {}. \
                     Use api_key_env instead (e.g. api_key_env = \"OPENAI_API_KEY\").",
                    p.name,
                    path.display()
                );
            }
        }

        config.validate()?;
        Ok(config)
    }

    /// Reject configurations whose enforcement would be silently absent.
    ///
    /// A provider with no `tier` is the dangerous case: `tier_rank` treats it as
    /// local for routing, which would exempt a cloud endpoint from pricing and
    /// let it serve unmetered traffic under a `budget_usd` cap that never trips.
    /// Fail at boot rather than at spend time.
    pub fn validate(&self) -> Result<(), String> {
        self.plugins.headroom.validate()?;
        #[cfg(not(feature = "js-plugins"))]
        if !self.plugins.scripts.is_empty() {
            return Err("Configured scripts require a build with js-plugins; policy cannot be ignored".into());
        }
        if self.limits.assumed_max_output_tokens == 0 || self.limits.assumed_max_output_tokens > u32::MAX as u64 {
            return Err("[limits] assumed_max_output_tokens must be a positive u32".into());
        }
        for p in self.pricing.models.values() {
            if !p.input_per_1m.is_finite() || p.input_per_1m < 0.0 || !p.output_per_1m.is_finite() || p.output_per_1m < 0.0
                || !((u64::MAX as f64) * (p.input_per_1m + p.output_per_1m)).is_finite() {
                return Err("prices must be finite, nonnegative and cannot overflow".into());
            }
        }
        for key in &self.keys {
            if !key.budget_usd.is_finite() || key.budget_usd < 0.0 { return Err("[[keys]] budget_usd must be finite and nonnegative".into()); }
            if key.visitor_daily_actions.is_none() && key.visitor_max_calls_per_action.is_none() {
                continue;
            }
            if key.visitor_daily_actions.unwrap_or(0) == 0
                || key.visitor_max_calls_per_action == Some(0)
            {
                return Err("Visitor policies require positive visitor_daily_actions and visitor_max_calls_per_action (default 1)".into());
            }
            if key.key.trim().is_empty()
                || key.key.trim() != key.key
                || self.keys.iter().filter(|p| p.key == key.key).count() != 1
            {
                return Err("Visitor policies require a unique, nonempty application key".into());
            }
            if let Some(scopes) = &key.scopes {
                if scopes.iter().any(|scope| scope != SCOPE_TEXT) {
                    return Err("Visitor policies support only the text scope".into());
                }
            }
        }
        self.validate_audio()?;
        self.validate_admin()?;
        for route in &self.routes {
            if route.budget_usd != 0.0 || route.rate_limit != 0 {
                return Err(format!("route '{}' budget_usd/rate_limit are unsupported; migrate enforcement to [[keys]] budget_usd and rate_limit_rpm", route.name));
            }
        }

        for p in &self.providers {
            if !p.is_subscription() {
                continue;
            }
            // The subscription credential is the client's own ChatGPT OAuth
            // token; a configured key here would be a second secret Stoke has
            // to guard, and a wrong one would silently break auth upstream.
            if !p.api_key.is_empty() || !p.api_key_env.is_empty() {
                return Err(format!(
                    "provider '{}' is a codex_subscription passthrough: it must not set \
                     api_key or api_key_env — the client's own ChatGPT OAuth token is the credential",
                    p.name
                ));
            }
            if p.tier != "subscription" {
                return Err(format!(
                    "provider '{}' is a codex_subscription passthrough and must declare \
                     tier = \"subscription\" (found \"{}\") so it is never metered as API dollar spend",
                    p.name, p.tier
                ));
            }
            // Exact-base check first: only the exact ChatGPT Codex backend is
            // a legal subscription target, so a lookalike path or host is
            // refused at boot.
            if let Err(reason) = crate::subscription::subscription_responses_endpoint(&p.base_url) {
                return Err(format!(
                    "provider '{}' (codex_subscription) base_url \"{}\" is refused — {reason}",
                    p.name, p.base_url
                ));
            }
            if let Err(reason) = crate::subscription::validate_oauth_destination(
                &format!("{}/responses", p.base_url.trim_end_matches('/')),
                "chatgpt.com",
            ) {
                return Err(format!(
                    "provider '{}' (codex_subscription) base_url \"{}\" may only target the \
                     exact ChatGPT backend {} — {reason}",
                    p.name,
                    p.base_url,
                    crate::subscription::CHATGPT_CODEX_BASE
                ));
            }
        }
        if crate::cost::Unpriced::parse(&self.pricing.unpriced) == crate::cost::Unpriced::Refuse {
            let untiered: Vec<&str> = self
                .providers
                .iter()
                .filter(|p| p.tier.trim().is_empty())
                .map(|p| p.name.as_str())
                .collect();
            if !untiered.is_empty() {
                return Err(format!(
                    "provider(s) {} have no `tier`. Set tier = \"local\" | \"remote\" | \"cloud\" \
                     so Stoke knows whether their traffic must be priced. \
                     (Or set `[pricing] unpriced = \"free\"` to disable metering entirely.)",
                    untiered.join(", ")
                ));
            }
        }
        if self.limits.max_n_samples == 0 || self.limits.max_vote_models == 0 {
            return Err("[limits] max_n_samples and max_vote_models must be >= 1".to_string());
        }
        for route in &self.routes {
            for tier in &route.allowed_tiers {
                if !matches!(tier.as_str(), "local" | "remote" | "cloud") {
                    return Err(format!(
                        "route '{}' has unsupported allowed_tiers value '{}'; use local, remote, or cloud",
                        route.name, tier
                    ));
                }
            }
        }
        for route in &self.routes {
            if let Some(policy) = &route.response_cache {
                match policy.mode.as_str() {
                    "off" => {
                        if policy.ttl_secs.is_some() {
                            return Err(format!(
                                "route '{}' response_cache mode 'off' must not set ttl_secs",
                                route.name
                            ));
                        }
                    }
                    "exact" => match policy.ttl_secs {
                        Some(ttl_secs) if ttl_secs > 0 => {}
                        Some(_) => {
                            return Err(format!(
                                "route '{}' response_cache exact ttl_secs must be > 0",
                                route.name
                            ));
                        }
                        None => {
                            return Err(format!(
                                "route '{}' response_cache exact requires ttl_secs",
                                route.name
                            ));
                        }
                    },
                    mode => {
                        return Err(format!(
                            "route '{}' response_cache mode '{}' is invalid; use off or exact",
                            route.name, mode
                        ));
                    }
                }
            }
            if route.coalesce
                && !matches!(
                    route.response_cache.as_ref().map(|policy| policy.mode.as_str()),
                    Some("exact")
                )
            {
                return Err(format!(
                    "route '{}' coalesce requires an explicit response_cache mode 'exact'",
                    route.name
                ));
            }
        }
        for p in &self.providers {
            if p.r#type != "claude_subscription" {
                continue;
            }
            // A subscription provider's credential is the OAuth token store in
            // crate::anthropic_oauth, so the pinned rules are: the exact
            // first-party API host, a declared tier, and no static key that
            // could silently override the OAuth flow.
            if let Err(reason) = crate::subscription::validate_oauth_destination(
                &p.base_url,
                crate::anthropic_oauth::ANTHROPIC_API_HOST,
            ) {
                return Err(format!(
                    "provider '{}' (type claude_subscription): base_url must be exactly \
                     https://api.anthropic.com — {reason}",
                    p.name
                ));
            }
            if p.tier.trim().is_empty() {
                return Err(format!(
                    "provider '{}' (type claude_subscription) has no `tier`. \
                     Set tier = \"subscription\" so Stoke knows this traffic is subscription-metered.",
                    p.name
                ));
            }
            if !p.api_key.is_empty() || !p.api_key_env.is_empty() {
                return Err(format!(
                    "provider '{}' (type claude_subscription) must not declare api_key or \
                     api_key_env — its credential is the Anthropic OAuth token store \
                     (see `stoke` OAuth login), not a static key",
                    p.name
                ));
            }
        }
        Ok(())
    }

    /// Boot-time checks for apps, scopes, key expiry, audio routes and audio
    /// prices. Every section defaults empty, so configs without them are
    /// unaffected.
    fn validate_audio(&self) -> Result<(), String> {
        for key in &self.keys {
            let label = &key.key[..8.min(key.key.len())];
            if let Some(app) = &key.app {
                if !self.apps.contains_key(app) {
                    return Err(format!("[[keys]] {label}… names app '{app}' but [apps.{app}] is not configured"));
                }
            }
            if let Some(scopes) = &key.scopes {
                for scope in scopes {
                    if !KNOWN_SCOPES.contains(&scope.as_str()) {
                        return Err(format!(
                            "[[keys]] {label}… has unknown scope '{scope}'; use one of {}",
                            KNOWN_SCOPES.join(", ")
                        ));
                    }
                }
            }
            if let Some(expiry) = &key.expires_at {
                expiry.epoch_secs().map_err(|e| format!("[[keys]] {label}…: {e}"))?;
            }
            if !key.audio_seconds_per_day.is_finite() || key.audio_seconds_per_day < 0.0 {
                return Err(format!("[[keys]] {label}… audio_seconds_per_day must be finite and nonnegative"));
            }
        }
        for (name, app) in &self.apps {
            if !app.audio_seconds_per_day.is_finite() || app.audio_seconds_per_day < 0.0 {
                return Err(format!("[apps.{name}] audio_seconds_per_day must be finite and nonnegative"));
            }
            for (aliases, allowed, endpoint) in [
                (&app.transcription_aliases, &app.transcriptions, "transcription"),
                (&app.speech_aliases, &app.speech, "speech"),
            ] {
                for (alias, target) in aliases {
                    if !allowed.iter().any(|m| m == target) {
                        return Err(format!(
                            "[apps.{name}] {endpoint} alias '{alias}' targets '{target}', which is not in the app's {endpoint} allowlist"
                        ));
                    }
                }
            }
        }
        for route in &self.routes {
            if route.path.starts_with("/v1/audio/") {
                return Err(format!(
                    "route '{}' path '{}' is reserved for the native audio endpoints",
                    route.name, route.path
                ));
            }
        }
        let t = &self.audio.transcriptions;
        if t.max_upload_bytes == 0 || t.timeout_secs == 0 || t.assumed_bytes_per_second == 0 || t.max_audio_seconds == 0 {
            return Err("[audio.transcriptions] max_upload_bytes, timeout_secs, max_audio_seconds and assumed_bytes_per_second must be positive".into());
        }
        let s = &self.audio.speech;
        if s.max_body_bytes == 0 || s.max_input_chars == 0 || s.first_byte_timeout_secs == 0 {
            return Err("[audio.speech] max_body_bytes, max_input_chars and first_byte_timeout_secs must be positive".into());
        }
        for (route, tiers) in [("transcriptions", &t.allowed_tiers), ("speech", &s.allowed_tiers)] {
            for tier in tiers {
                if !matches!(tier.as_str(), "local" | "remote" | "cloud") {
                    return Err(format!(
                        "[audio.{route}] has unsupported allowed_tiers value '{tier}'; use local, remote, or cloud"
                    ));
                }
            }
        }
        for (model, price) in &self.pricing.audio {
            if price
                .fields()
                .iter()
                .flatten()
                .any(|p| !p.is_finite() || *p < 0.0 || !((u64::MAX as f64) * p).is_finite())
            {
                return Err(format!("[pricing.audio.\"{model}\"] prices must be finite and nonnegative"));
            }
            if price.fields().iter().all(Option::is_none) {
                return Err(format!("[pricing.audio.\"{model}\"] declares no price"));
            }
        }
        Ok(())
    }

    fn validate_admin(&self) -> Result<(), String> {
        for key in &self.admin.keys {
            if key.sha256.len() != 64 || !key.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
                return Err(format!("[admin] key '{}': sha256 must be 64 lowercase hex characters", key.name));
            }
            if key.scopes.is_empty() {
                return Err(format!("[admin] key '{}': scopes must not be empty", key.name));
            }
            for scope in &key.scopes {
                if scope != ADMIN_SCOPE_READ && scope != ADMIN_SCOPE_WRITE {
                    return Err(format!("[admin] key '{}': unknown scope '{scope}'; use read or write", key.name));
                }
            }
        }
        Ok(())
    }

    /// Build the pricer this config describes.
    pub fn pricer(&self) -> crate::cost::Pricer {
        crate::cost::Pricer::new(
            self.pricing.models.clone(),
            crate::cost::Unpriced::parse(&self.pricing.unpriced),
        )
    }

    fn find_config_path() -> Result<PathBuf, String> {
        if let Some(path) = env::var_os("STOKE_CONFIG") {
            let path = PathBuf::from(path);
            return if path.is_file() {
                Ok(path)
            } else {
                Err(format!(
                    "STOKE_CONFIG points to an invalid config file: {}",
                    path.display()
                ))
            };
        }

        // Default search: ./stoke.toml, ~/.config/stoke/stoke.toml
        let candidates = [
            PathBuf::from("stoke.toml"),
            dirs::config_dir()
                .unwrap_or_default()
                .join("stoke/stoke.toml"),
        ];
        for c in &candidates {
            if c.exists() {
                return Ok(c.clone());
            }
        }
        Err(format!(
            "No config found. Looked in: {}",
            candidates
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }

    /// Find the provider that serves the given model.
    /// If no provider lists specific models, use the first one (Ollama auto-discovers).
    pub fn provider_for_model(&self, model: &str) -> Option<&ProviderConfig> {
        // If a provider explicitly lists models, check if model is in that list
        for p in &self.providers {
            if !p.models.is_empty() && p.models.iter().any(|m| m == model) {
                return Some(p);
            }
        }
        // Fallback: first provider (typically local Ollama which serves everything)
        self.providers.first()
    }

    /// Get providers filtered by tier
    pub fn providers_by_tier(&self, tier: &str) -> Vec<&ProviderConfig> {
        self.providers.iter().filter(|p| p.tier == tier).collect()
    }

    /// Check if any provider in a tier is available (health check)
    /// Uses the shared HTTP client for connection pooling.
    pub async fn tier_available(tier_providers: &[&ProviderConfig]) -> bool {
        for p in tier_providers {
            let url = format!("{}/models", p.base_url.trim_end_matches('/'));
            let req = (&*crate::router::SHARED_CLIENT).get(&url);
            let req = if !p.resolve_api_key().is_empty() {
                req.bearer_auth(&p.resolve_api_key())
            } else {
                req
            };
            if req
                .send()
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false)
            {
                return true;
            }
        }
        false
    }

    /// Get all known models across all providers.
    pub fn all_models(&self) -> Vec<String> {
        let mut models: Vec<String> = Vec::new();
        for p in &self.providers {
            if p.models.is_empty() {
                // Auto-discover via API at startup (handled in router)
            } else {
                models.extend(p.models.clone());
            }
        }
        models
    }
}

// Minimal dirs replacement to avoid extra dep
mod dirs {
    use std::path::PathBuf;
    pub fn config_dir() -> Option<PathBuf> {
        std::env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .ok()
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|h| PathBuf::from(h).join(".config"))
            })
    }
}
#[cfg(test)]
mod validate_tests {
    use super::*;

    #[test]
    fn response_cache_policy_validates_modes_and_exact_ttl() {
        let exact = cfg(&format!(
            "{BASE}\n[[routes]]\nname = \"exact\"\npath = \"/v1/exact\"\n\n[routes.response_cache]\nmode = \"exact\"\nttl_secs = 30\n"
        ));
        assert!(exact.validate().is_ok());

        for policy in [
            "mode = \"bogus\"\nttl_secs = 30",
            "mode = \"exact\"",
            "mode = \"exact\"\nttl_secs = 0",
            "mode = \"off\"\nttl_secs = 30",
        ] {
            let parsed = toml::from_str::<Config>(&format!(
                "{BASE}\n[[routes]]\nname = \"route\"\npath = \"/v1/route\"\n\n[routes.response_cache]\n{policy}\n"
            ));
            let config = parsed.expect("policy mode cases should parse before validation");
            assert!(
                config.validate().is_err(),
                "accepted invalid policy: {policy}"
            );
        }

        let wrong_type = toml::from_str::<Config>(&format!(
            "{BASE}\n[[routes]]\nname = \"route\"\npath = \"/v1/route\"\n\n[routes.response_cache]\nmode = \"exact\"\nttl_secs = \"30\"\n"
        ));
        assert!(
            wrong_type.is_err(),
            "wrong ttl type must fail at config load"
        );
    }

    #[test]
    fn route_coalescing_is_off_by_default_and_exact_opt_in_is_valid() {
        let c = cfg(&format!(
            "{BASE}\n[[routes]]\nname = \"joined\"\npath = \"/v1/joined/completions\"\nrouting = \"single\"\n\
             response_cache = {{ mode = \"exact\", ttl_secs = 60 }}\n"
        ));
        assert!(!c.routes[0].coalesce);

        let enabled = cfg(&format!(
            "{BASE}\n[[routes]]\nname = \"joined\"\npath = \"/v1/joined/completions\"\nrouting = \"single\"\ncoalesce = true\n\
             [routes.response_cache]\nmode = \"exact\"\nttl_secs = 60\n"
        ));
        assert!(enabled.validate().is_ok());
        assert!(enabled.routes[0].coalesce);
    }

    #[test]
    fn route_coalescing_requires_explicit_exact_cache_policy() {
        for policy in [
            "",
            "[routes.response_cache]\nmode = \"off\"\n",
        ] {
            let c = cfg(&format!(
                "{BASE}\n[[routes]]\nname = \"joined\"\npath = \"/v1/joined/completions\"\nrouting = \"single\"\ncoalesce = true\n{policy}"
            ));
            let err = c.validate().unwrap_err();
            assert!(err.contains("coalesce"), "unexpected error: {err}");
            assert!(err.contains("exact"), "unexpected error: {err}");
        }
    }

    #[test]
    fn stoke_config_overrides_search_and_invalid_override_does_not_fallback() {
        let path = std::env::temp_dir().join(format!(
            "stoke-config-override-{}-{}.toml",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::write(&path, BASE).expect("write config override fixture");
        let previous = std::env::var_os("STOKE_CONFIG");

        std::env::set_var("STOKE_CONFIG", &path);
        assert_eq!(Config::find_config_path().unwrap(), path);

        let missing = path.with_extension("missing.toml");
        std::env::set_var("STOKE_CONFIG", &missing);
        let error = Config::find_config_path().unwrap_err();
        assert!(error.contains("STOKE_CONFIG"), "error must identify override: {error}");
        assert!(error.contains(&missing.display().to_string()));

        match previous {
            Some(value) => std::env::set_var("STOKE_CONFIG", value),
            None => std::env::remove_var("STOKE_CONFIG"),
        }
        let _ = std::fs::remove_file(path);
    }

    fn cfg(toml_src: &str) -> Config {
        toml::from_str(toml_src).expect("test config must parse")
    }

    const BASE: &str = r#"
[server]
host = "127.0.0.1"
port = 8787
"#;

    #[test]
    fn visitor_policies_must_be_unambiguous() {
        let base = format!("{BASE}\n[[keys]]\nkey = \"trusted\"\n");
        for invalid in [
            "visitor_daily_actions = 0",
            "visitor_max_calls_per_action = 2",
            "visitor_daily_actions = 1\nvisitor_max_calls_per_action = 0",
            "visitor_daily_actions = 5\n[[keys]]\nkey = \"trusted\"",
            "visitor_daily_actions = 5\nscopes = [\"text\", \"audio.transcribe\"]",
            "visitor_daily_actions = 5\nscopes = [\"audio.speech\"]",
            "visitor_daily_actions = 5\nscopes = [\"realtime\"]",
        ] {
            assert!(cfg(&format!("{base}{invalid}")).validate().is_err());
        }
        assert!(cfg(&base).validate().is_ok());
        assert!(cfg(&format!("{base}visitor_daily_actions = 5")).validate().is_ok());
    }

    #[test]
    fn visitor_keys_do_not_inherit_audio_scopes_from_their_app() {
        let c = cfg(&format!(
            "{BASE}\n[apps.mixed]\ntranscriptions = [\"stt-a\"]\nspeech = [\"tts-a\"]\n\
             [[keys]]\nkey = \"trusted\"\napp = \"mixed\"\nvisitor_daily_actions = 5\n\
             [[keys]]\nkey = \"ordinary\"\napp = \"mixed\"\n"
        ));
        c.validate().unwrap();
        assert!(c.key_allows_scope("trusted", SCOPE_TEXT));
        for scope in [SCOPE_AUDIO_SPEECH, SCOPE_AUDIO_TRANSCRIBE] {
            assert!(!c.key_allows_scope("trusted", scope));
            assert!(c.key_allows_scope("ordinary", scope));
        }
    }

    #[test]
    fn visitor_allowance_preserves_key_limits_and_scopes() {
        let c = cfg(&format!(
            "{BASE}\n[apps.portfolio]\n[[keys]]\nkey = \"trusted\"\napp = \"portfolio\"\n\
             scopes = [\"text\"]\nbudget_usd = 30.0\nrate_limit_rpm = 10\n\
             visitor_daily_actions = 5\nvisitor_max_calls_per_action = 2\n\
             [[keys]]\nkey = \"ordinary\"\n"
        ));
        c.validate().unwrap();
        let key = c.key_policy("trusted").unwrap();
        assert_eq!(key.app.as_deref(), Some("portfolio"));
        assert_eq!(key.visitor_daily_actions, Some(5));
        assert_eq!(key.visitor_max_calls_per_action, Some(2));
        assert_eq!(key.rate_limit_rpm, 10);
        assert_eq!(key.budget_usd, 30.0);
        assert!(c.key_allows_scope("trusted", SCOPE_TEXT));
        assert!(!c.key_allows_scope("trusted", SCOPE_AUDIO_SPEECH));
        let ordinary = c.key_policy("ordinary").unwrap();
        assert_eq!(ordinary.visitor_daily_actions, None);
        assert_eq!(ordinary.visitor_max_calls_per_action, None);
    }

    #[test]
    fn a_provider_without_a_tier_is_rejected_at_boot() {
        // tier_rank() treats "" as local, which would exempt a cloud endpoint
        // from pricing. Catch it at load, not at spend time.
        let c = cfg(&format!(
            "{BASE}\n[[providers]]\nname = \"mystery\"\nbase_url = \"https://example.com/v1\"\n"
        ));
        let err = c.validate().unwrap_err();
        assert!(
            err.contains("mystery"),
            "the error must name the provider: {err}"
        );
        assert!(err.contains("tier"));
    }

    #[test]
    fn a_declared_tier_passes() {
        let c = cfg(&format!(
            "{BASE}\n[[providers]]\nname = \"ollama\"\nbase_url = \"http://x/v1\"\ntier = \"local\"\n"
        ));
        assert!(c.validate().is_ok());
    }

    #[test]
    fn opting_out_of_metering_also_opts_out_of_the_tier_check() {
        let c = cfg(&format!(
            "{BASE}\n[pricing]\nunpriced = \"free\"\n\
             [[providers]]\nname = \"mystery\"\nbase_url = \"https://example.com/v1\"\n"
        ));
        assert!(
            c.validate().is_ok(),
            "unpriced=free means tiers no longer gate spend"
        );
    }

    #[test]
    fn an_unknown_route_tier_is_rejected_at_boot() {
        let c = cfg(&format!(
            "{BASE}\n[[routes]]\nname = \"private\"\npath = \"/v1/private/completions\"\nrouting = \"single\"\nallowed_tiers = [\"private\"]\n"
        ));
        let err = c.validate().unwrap_err();
        assert!(err.contains("private"));
        assert!(err.contains("allowed_tiers"));
    }

    #[test]
    fn limits_default_to_a_bounded_fan_out() {
        let c = cfg(BASE);
        assert_eq!(c.limits.max_n_samples, 5);
        assert_eq!(c.limits.max_vote_models, 5);
        assert!(
            !c.limits.allow_caller_routing,
            "callers must not pick fan-out by default"
        );
    }

    #[test]
    fn a_zero_limit_is_rejected() {
        let c = cfg(&format!("{BASE}\n[limits]\nmax_n_samples = 0\n"));
        assert!(c.validate().is_err());
    }

    #[test]
    fn a_codex_subscription_provider_is_valid_without_an_api_key() {
        let c = cfg(&format!(
            "{BASE}\n[[providers]]\nname = \"chatgpt\"\ntype = \"codex_subscription\"\n\
             base_url = \"https://chatgpt.com/backend-api/codex\"\ntier = \"subscription\"\n"
        ));
        assert!(
            c.validate().is_ok(),
            "no api_key is required for a subscription"
        );
        let p = &c.providers[0];
        assert!(p.is_subscription());
        assert!(p.resolve_api_key().is_empty());
    }

    #[test]
    fn a_codex_subscription_provider_must_target_the_exact_chatgpt_backend() {
        for base in [
            "https://api.openai.com/v1",
            "https://chatgpt.com/backend-api/codex.evil.test",
            "https://chatgpt.com.evil.test/backend-api/codex",
            "http://chatgpt.com/backend-api/codex",
        ] {
            let c = cfg(&format!(
                "{BASE}\n[[providers]]\nname = \"chatgpt\"\ntype = \"codex_subscription\"\n\
                 base_url = \"{base}\"\ntier = \"subscription\"\n"
            ));
            let err = c.validate().unwrap_err();
            assert!(err.contains(base), "must refuse {base}: {err}");
        }
    }

    #[test]
    fn a_codex_subscription_provider_must_declare_the_subscription_tier() {
        let c = cfg(&format!(
            "{BASE}\n[[providers]]\nname = \"chatgpt\"\ntype = \"codex_subscription\"\n\
             base_url = \"https://chatgpt.com/backend-api/codex\"\ntier = \"cloud\"\n"
        ));
        let err = c.validate().unwrap_err();
        assert!(
            err.contains("subscription"),
            "must demand tier=subscription: {err}"
        );
    }

    #[test]
    fn a_codex_subscription_provider_must_not_ship_a_plaintext_api_key() {
        let c = cfg(&format!(
            "{BASE}\n[[providers]]\nname = \"chatgpt\"\ntype = \"codex_subscription\"\n\
             base_url = \"https://chatgpt.com/backend-api/codex\"\ntier = \"subscription\"\n\
             api_key = \"some-secret\"\n"
        ));
        let err = c.validate().unwrap_err();
        assert!(
            err.contains("api_key"),
            "subscription auth is the user's own ChatGPT OAuth, not a config key: {err}"
        );
    }

    #[test]
    fn a_regular_provider_is_never_treated_as_subscription() {
        let c = cfg(&format!(
            "{BASE}\n[[providers]]\nname = \"ollama\"\nbase_url = \"http://127.0.0.1:11434/v1\"\n\
             tier = \"local\"\n[[providers]]\nname = \"openai\"\ntype = \"openai\"\n\
             base_url = \"https://api.openai.com/v1\"\ntier = \"cloud\"\n"
        ));
        for p in &c.providers {
            assert!(!p.is_subscription(), "{} must not be subscription", p.name);
        }
    }

    #[test]
    fn prices_load_from_config() {
        let c = cfg(&format!(
            "{BASE}\n[pricing.models.\"fixture-model\"]\ninput_per_1m = 3.0\noutput_per_1m = 15.0\n"
        ));
        let p = c.pricer();
        assert!(p.is_priced("fixture-model"));
        assert!(!p.is_priced("something-else"));
        assert!(p.allows("cloud", "fixture-model").is_ok());
        assert!(p.allows("cloud", "something-else").is_err());
    }

    #[test]
    fn removed_test_patterns_are_still_gated_as_fanouts() {
        // KRYT-1 removed the validated test-execution patterns. The names stay in
        // the fan-out gate so a caller-routed request is refused (403) on policy
        // grounds before dispatch answers (400) on the removed implementation —
        // and so re-introducing them cannot skip the fan-out ceiling.
        assert!(!is_fanout_routing("auto"));
        assert!(is_fanout_routing("test_vote"));
        assert!(is_fanout_routing("cascade_test"));
    }

    #[test]
    fn every_fan_out_pattern_is_recognised() {
        // If a pattern dispatches multiple provider calls but is missing here, a
        // caller can select it in the request body and multiply their own budget.
        for p in [
            "parallel_vote",
            "self_consistency",
            "deliberation",
            "test_vote",
            "cascade",
            "cascade_test",
            "stream_race",
        ] {
            assert!(is_fanout_routing(p), "{p} fans out but is not gated");
        }
        assert!(!is_fanout_routing("single"));
        assert!(!is_fanout_routing("auto"));
    }

    #[test]
    fn audio_sections_default_off_and_legacy_keys_keep_text_only() {
        let c = cfg(&format!("{BASE}\n[[keys]]\nkey = \"legacy-key\"\n"));
        assert!(c.validate().is_ok());
        assert!(c.apps.is_empty());
        assert_eq!(c.audio.transcriptions.max_upload_bytes, 25_000_000);
        assert_eq!(c.audio.transcriptions.timeout_secs, 120);
        assert_eq!(c.audio.speech.max_body_bytes, 8192);
        assert_eq!(c.audio.speech.first_byte_timeout_secs, 60);
        assert!(c.key_allows_scope("legacy-key", SCOPE_TEXT));
        assert!(!c.key_allows_scope("legacy-key", SCOPE_AUDIO_TRANSCRIBE));
        assert!(c.key_allows_scope("env-only-key", SCOPE_TEXT));
        assert!(!c.key_allows_scope("env-only-key", SCOPE_AUDIO_SPEECH));
    }

    #[test]
    fn audio_app_key_and_price_config_parses_and_validates() {
        let c = cfg(&format!(
            "{BASE}\n[apps.zoe]\ntranscriptions = [\"stt-a\", \"stt-b\"]\nspeech = [\"tts-a\"]\n\
             rate_limit_rpm = 30\nmax_concurrent = 2\naudio_seconds_per_day = 3600\n\
             [apps.zoe.transcription_aliases]\n\"zoe-stt\" = \"stt-a\"\n\
             [[keys]]\nkey = \"zoe-key-1\"\napp = \"zoe\"\nscopes = [\"audio.transcribe\", \"audio.speech\"]\n\
             expires_at = \"2027-01-15T00:00:00Z\"\n\
             [[keys]]\nkey = \"zoe-key-2\"\napp = \"zoe\"\nscopes = [\"audio.transcribe\"]\nexpires_at = 1800000000\n\
             [pricing.audio.\"stt-a\"]\naudio_input_per_1m = 6.0\noutput_per_1m = 10.0\nper_minute = 0.006\n\
             [audio.transcriptions]\nmax_upload_bytes = 1000\ntimeout_secs = 30\nallowed_tiers = [\"local\"]\n"
        ));
        c.validate().unwrap();
        let key = c.key_policy("zoe-key-1").unwrap();
        assert_eq!(key.app.as_deref(), Some("zoe"));
        assert_eq!(key.expires_at.as_ref().unwrap().epoch_secs().unwrap(), 1_799_971_200);
        assert_eq!(c.key_policy("zoe-key-2").unwrap().expires_at.as_ref().unwrap().epoch_secs().unwrap(), 1_800_000_000);
        assert!(c.key_allows_scope("zoe-key-1", SCOPE_AUDIO_SPEECH));
        assert!(!c.key_allows_scope("zoe-key-2", SCOPE_TEXT), "explicit scopes are exact");
        assert_eq!(c.apps["zoe"].transcription_aliases["zoe-stt"], "stt-a");
        assert_eq!(c.pricing.audio["stt-a"].per_minute, Some(0.006));
    }

    #[test]
    fn app_key_without_scopes_serves_every_endpoint_its_models_support() {
        let c = cfg(&format!(
            "{BASE}\n[apps.hermes]\ntranscriptions = [\"stt-a\"]\nspeech = [\"tts-a\"]\n\
             [apps.notes]\ntranscriptions = [\"stt-a\"]\n\
             [apps.textonly]\n\
             [[keys]]\nkey = \"hermes-key\"\napp = \"hermes\"\nbudget_usd = 100.0\n\
             [[keys]]\nkey = \"notes-key\"\napp = \"notes\"\n\
             [[keys]]\nkey = \"textonly-key\"\napp = \"textonly\"\n\
             [[keys]]\nkey = \"narrow-key\"\napp = \"hermes\"\nscopes = [\"text\", \"audio.speech\"]\n"
        ));
        c.validate().unwrap();
        // One key: text plus both audio endpoints, no separate audio key.
        for scope in [SCOPE_TEXT, SCOPE_AUDIO_TRANSCRIBE, SCOPE_AUDIO_SPEECH] {
            assert!(c.key_allows_scope("hermes-key", scope), "{scope}");
        }
        assert!(!c.key_allows_scope("hermes-key", SCOPE_REALTIME), "realtime is never implicit");
        // Only the endpoints the app has models for.
        assert!(c.key_allows_scope("notes-key", SCOPE_TEXT));
        assert!(c.key_allows_scope("notes-key", SCOPE_AUDIO_TRANSCRIBE));
        assert!(!c.key_allows_scope("notes-key", SCOPE_AUDIO_SPEECH));
        assert!(c.key_allows_scope("textonly-key", SCOPE_TEXT));
        assert!(!c.key_allows_scope("textonly-key", SCOPE_AUDIO_TRANSCRIBE));
        // Explicit scopes stay an exact, optional restriction.
        assert!(c.key_allows_scope("narrow-key", SCOPE_TEXT));
        assert!(c.key_allows_scope("narrow-key", SCOPE_AUDIO_SPEECH));
        assert!(!c.key_allows_scope("narrow-key", SCOPE_AUDIO_TRANSCRIBE));
    }

    #[test]
    fn invalid_audio_config_is_rejected_at_boot() {
        for (snippet, needle) in [
            ("[[keys]]\nkey = \"k\"\napp = \"ghost\"\n", "ghost"),
            ("[[keys]]\nkey = \"k\"\nscopes = [\"audio.everything\"]\n", "audio.everything"),
            ("[[keys]]\nkey = \"k\"\nexpires_at = \"next tuesday\"\n", "expires_at"),
            ("[apps.zoe]\ntranscriptions = [\"a\"]\n[apps.zoe.transcription_aliases]\n\"x\" = \"b\"\n", "allowlist"),
            ("[audio.transcriptions]\nmax_upload_bytes = 0\n", "max_upload_bytes"),
            ("[audio.speech]\nallowed_tiers = [\"moon\"]\n", "allowed_tiers"),
            ("[pricing.audio.\"m\"]\nper_minute = -1.0\n", "nonnegative"),
            ("[pricing.audio.\"m\"]\n", "no price"),
            ("[[routes]]\nname = \"x\"\npath = \"/v1/audio/transcriptions\"\n", "reserved"),
        ] {
            let c = cfg(&format!("{BASE}\n{snippet}"));
            let err = c.validate().unwrap_err();
            assert!(err.contains(needle), "{snippet}: {err}");
        }
    }

    const CLAUDE_SUB: &str = r#"
[[providers]]
name = "claude-sub"
type = "claude_subscription"
base_url = "https://api.anthropic.com"
tier = "subscription"
"#;

    #[test]
    fn claude_subscription_provider_with_exact_host_passes_boot() {
        let c = cfg(&format!("{BASE}{CLAUDE_SUB}"));
        assert!(c.validate().is_ok());
        // The provider must exist as configured (slice B will consume it).
        let p = c.providers.first().expect("provider present");
        assert_eq!(p.r#type, "claude_subscription");
        assert_eq!(p.tier, "subscription");
        assert_eq!(p.base_url, "https://api.anthropic.com");
    }

    #[test]
    fn claude_subscription_base_url_must_be_exactly_api_anthropic_com() {
        for hostile in [
            "https://api.anthropic.com.evil.test",
            "https://api.anthropic.com.evil.test/v1",
            "https://anthropic.com",
            "http://api.anthropic.com",
            "https://api.anthropic.com:444",
            "https://user@api.anthropic.com",
            "https://example.com",
        ] {
            let c = cfg(&format!(
                "{BASE}\n[[providers]]\nname = \"claude-sub\"\ntype = \"claude_subscription\"\n\
                 base_url = \"{hostile}\"\ntier = \"subscription\"\n"
            ));
            let err = c.validate().unwrap_err();
            assert!(
                err.contains("claude-sub"),
                "error must name the provider: {err}"
            );
            assert!(
                err.contains("api.anthropic.com"),
                "error must name the required base_url: {err}"
            );
        }
    }

    #[test]
    fn claude_subscription_tier_is_required() {
        // tier_rank() treats "" as local, which would exempt api.anthropic.com
        // from pricing metering — the exact failure this type must not allow.
        let c = cfg(&format!(
            "{BASE}\n[[providers]]\nname = \"claude-sub\"\ntype = \"claude_subscription\"\n\
             base_url = \"https://api.anthropic.com\"\n"
        ));
        let err = c.validate().unwrap_err();
        assert!(err.contains("claude-sub"));
        assert!(err.contains("tier"));
    }

    #[test]
    fn claude_subscription_must_not_declare_an_api_key() {
        // A subscription provider's credential is the OAuth token store; a
        // static api_key beside it would silently override the OAuth flow.
        for key_field in [
            "api_key = \"sk-ant-x\"",
            "api_key_env = \"ANTHROPIC_API_KEY\"",
        ] {
            let c = cfg(&format!(
                "{BASE}\n[[providers]]\nname = \"claude-sub\"\ntype = \"claude_subscription\"\n\
                 base_url = \"https://api.anthropic.com\"\ntier = \"subscription\"\n{key_field}\n"
            ));
            let err = c.validate().unwrap_err();
            assert!(
                err.contains("claude-sub"),
                "error must name the provider: {err}"
            );
            assert!(
                err.contains("api_key"),
                "error must explain that subscription providers take no api_key: {err}"
            );
        }
    }

    #[test]
    fn other_provider_types_are_not_subject_to_claude_subscription_rules() {
        // The anthropic type with an explicit api_key must keep working.
        let c = cfg(&format!(
            "{BASE}\n[[providers]]\nname = \"anthropic-key\"\ntype = \"anthropic\"\n\
             base_url = \"https://api.anthropic.com\"\ntier = \"cloud\"\napi_key_env = \"ANTHROPIC_API_KEY\"\n"
        ));
        assert!(c.validate().is_ok());
    }
}
