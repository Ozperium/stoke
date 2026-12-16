//! Runtime-managed keys and app model lists (the MCP management surface).
//!
//! `stoke.toml` stays the operator's file: Stoke never rewrites it. Keys and
//! app model lists changed at runtime (through `/mcp` or `stoke-cli mcp`) live
//! in a separate JSON state file next to it (`stoke.managed.json` by default)
//! and are merged over the TOML view:
//!
//! - managed keys are additional gateway keys. Only a SHA-256 digest of each
//!   secret is stored; the secret is returned once, at creation.
//! - TOML / `STOKE_API_KEYS` keys are read-only here: they can be listed
//!   (redacted) but not revoked or edited from MCP.
//! - an app override replaces only the fields it sets; an app that exists only
//!   in the state file is a managed app.
//!
//! Every mutation is serialized, written to a temp file in the same directory,
//! fsynced and renamed over the state file, and only then published in memory
//! — so a crash leaves either the old or the new state, never a torn one, and
//! a failed write changes nothing. The durable budget ledger is never touched.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};

use crate::config::{AppConfig, ExpiresAt, KeyPolicy, KNOWN_SCOPES};

pub const STATE_VERSION: u32 = 1;
pub const MANAGED_KEY_PREFIX: &str = "sk-stoke-";

/// Hex SHA-256 of a secret. Used as the lookup index for managed keys and as
/// the (truncated) public fingerprint of TOML/env keys.
pub fn sha256_hex(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

/// Stable, non-secret id for a TOML/env key: 12 hex chars of its digest.
pub fn static_key_id(secret: &str) -> String {
    format!("cfg_{}", &sha256_hex(secret)[..12])
}

/// Constant-time byte comparison (digests only; lengths are public).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    use std::io::Read;
    let mut bytes = [0u8; N];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("could not read randomness: {e}"))?;
    Ok(bytes)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ManagedKey {
    /// Public id (`mk_<hex>`), safe to log and show.
    pub id: String,
    pub name: String,
    pub app: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
    /// SHA-256 of the secret. The secret itself is never stored.
    pub secret_sha256: String,
    /// First characters of the secret, for recognising it in a client config.
    pub prefix: String,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<i64>,
    #[serde(default)]
    pub budget_usd: f64,
    #[serde(default)]
    pub rate_limit_rpm: u32,
    /// The durable ledger's salted key id for this secret, recorded at
    /// creation so spend can be reported without the secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger_key_id: Option<String>,
}

impl ManagedKey {
    pub fn is_active(&self, now: i64) -> bool {
        self.revoked_at.is_none() && self.expires_at.map_or(true, |t| now < t)
    }

    pub fn policy(&self, secret: &str) -> KeyPolicy {
        KeyPolicy {
            key: secret.to_string(),
            budget_usd: self.budget_usd,
            rate_limit_rpm: self.rate_limit_rpm,
            visitor_daily_actions: None,
            visitor_max_calls_per_action: None,
            app: Some(self.app.clone()),
            scopes: self.scopes.clone(),
            expires_at: self.expires_at.map(ExpiresAt::Unix),
            max_concurrent: 0,
            audio_seconds_per_day: 0.0,
        }
    }
}

/// Field-wise override of an `[apps.<name>]` entry. `None` = keep TOML value.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct AppOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcriptions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcription_aliases: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech_aliases: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub updated_at: i64,
}

impl AppOverride {
    pub fn apply(&self, base: &mut AppConfig) {
        if let Some(v) = &self.transcriptions {
            base.transcriptions = v.clone();
        }
        if let Some(v) = &self.speech {
            base.speech = v.clone();
        }
        if let Some(v) = &self.transcription_aliases {
            base.transcription_aliases = v.clone().into_iter().collect();
        }
        if let Some(v) = &self.speech_aliases {
            base.speech_aliases = v.clone().into_iter().collect();
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ManagedState {
    pub version: u32,
    #[serde(default)]
    pub keys: Vec<ManagedKey>,
    #[serde(default)]
    pub apps: BTreeMap<String, AppOverride>,
}

impl Default for ManagedState {
    fn default() -> Self {
        Self { version: STATE_VERSION, keys: Vec::new(), apps: BTreeMap::new() }
    }
}

/// Shared handle: the gateway's `Auth`, `Config` overlay and MCP tools all
/// read the same store, so a mutation is visible to the next request.
#[derive(Debug, Default)]
pub struct ManagedStore {
    path: Option<PathBuf>,
    state: RwLock<ManagedState>,
    /// Serializes read-modify-write cycles across concurrent MCP calls.
    write: Mutex<()>,
}

impl ManagedStore {
    /// In-memory store (tests, or configs loaded without a file path).
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Open the state file. A missing file is an empty state; an unreadable
    /// or malformed one is an error — the gateway must not start with a
    /// silently different key set than the operator last saved.
    pub fn open(path: &Path) -> Result<Self, String> {
        let state = match std::fs::read(path) {
            Ok(bytes) => {
                let state: ManagedState = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("managed state {}: {e}", path.display()))?;
                if state.version != STATE_VERSION {
                    return Err(format!(
                        "managed state {}: unsupported version {} (expected {STATE_VERSION})",
                        path.display(),
                        state.version
                    ));
                }
                validate_state(&state).map_err(|e| format!("managed state {}: {e}", path.display()))?;
                state
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ManagedState::default(),
            Err(e) => return Err(format!("managed state {}: {e}", path.display())),
        };
        Ok(Self { path: Some(path.to_path_buf()), state: RwLock::new(state), write: Mutex::new(()) })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Audit log next to the state file (`<state>.audit.jsonl`).
    pub fn audit_path(&self) -> Option<PathBuf> {
        self.path.as_ref().map(|p| {
            let mut s = p.as_os_str().to_owned();
            s.push(".audit.jsonl");
            PathBuf::from(s)
        })
    }

    pub fn snapshot(&self) -> ManagedState {
        self.state.read().unwrap().clone()
    }

    fn find_by_secret<'a>(state: &'a ManagedState, secret: &str) -> Option<&'a ManagedKey> {
        if !secret.starts_with(MANAGED_KEY_PREFIX) {
            return None;
        }
        let digest = sha256_hex(secret);
        state
            .keys
            .iter()
            .find(|k| ct_eq(k.secret_sha256.as_bytes(), digest.as_bytes()))
    }

    /// Whether `secret` is an active (not revoked, not expired) managed key.
    pub fn is_active_secret(&self, secret: &str) -> bool {
        let now = chrono::Utc::now().timestamp();
        Self::find_by_secret(&self.state.read().unwrap(), secret).is_some_and(|k| k.is_active(now))
    }

    /// Any managed key not revoked (expiry is checked per request).
    pub fn has_unrevoked_keys(&self) -> bool {
        self.state.read().unwrap().keys.iter().any(|k| k.revoked_at.is_none())
    }

    /// The `[[keys]]`-equivalent policy for an active managed secret.
    pub fn policy_for_secret(&self, secret: &str) -> Option<KeyPolicy> {
        let now = chrono::Utc::now().timestamp();
        Self::find_by_secret(&self.state.read().unwrap(), secret)
            .filter(|k| k.is_active(now))
            .map(|k| k.policy(secret))
    }

    pub fn app_override(&self, name: &str) -> Option<AppOverride> {
        self.state.read().unwrap().apps.get(name).cloned()
    }

    /// Apply `change` to a copy of the state, persist it atomically, then
    /// publish it. If `change` or the write fails, nothing changes.
    pub fn mutate<T>(
        &self,
        change: impl FnOnce(&mut ManagedState) -> Result<T, String>,
    ) -> Result<T, String> {
        let _guard = self.write.lock().unwrap();
        let mut next = self.state.read().unwrap().clone();
        let out = change(&mut next)?;
        validate_state(&next)?;
        if let Some(path) = &self.path {
            write_atomic(path, &next)?;
        }
        *self.state.write().unwrap() = next;
        Ok(out)
    }

    /// Append one JSON line to the audit log (never secrets). Best effort:
    /// the mutation has already been persisted; a failed audit write is
    /// reported in the gateway log.
    pub fn audit(&self, entry: &serde_json::Value) {
        tracing::warn!(target: "stoke::audit", "{}", entry);
        let Some(path) = self.audit_path() else { return };
        let line = format!("{entry}\n");
        let result = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&path)?;
            file.write_all(line.as_bytes())?;
            file.sync_data()
        })();
        if let Err(e) = result {
            tracing::error!("audit log {}: {e}", path.display());
        }
    }
}

/// Generate a new managed secret and its public id.
pub fn generate_secret() -> Result<(String, String), String> {
    let secret = format!("{MANAGED_KEY_PREFIX}{}", hex::encode(random_bytes::<32>()?));
    let id = format!("mk_{}", hex::encode(random_bytes::<8>()?));
    Ok((id, secret))
}

/// Structural checks shared by load and every mutation.
pub fn validate_state(state: &ManagedState) -> Result<(), String> {
    let mut ids = std::collections::HashSet::new();
    let mut digests = std::collections::HashSet::new();
    for k in &state.keys {
        if !ids.insert(&k.id) {
            return Err(format!("duplicate managed key id {}", k.id));
        }
        if k.secret_sha256.len() != 64 || !k.secret_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("managed key {} has an invalid secret digest", k.id));
        }
        if !digests.insert(&k.secret_sha256) {
            return Err(format!("managed key {} duplicates another key's secret", k.id));
        }
        if !k.budget_usd.is_finite() || k.budget_usd < 0.0 {
            return Err(format!("managed key {} budget_usd must be finite and nonnegative", k.id));
        }
        if let Some(scopes) = &k.scopes {
            for s in scopes {
                if !KNOWN_SCOPES.contains(&s.as_str()) {
                    return Err(format!("managed key {} has unknown scope '{s}'", k.id));
                }
            }
        }
    }
    for (name, app) in &state.apps {
        for (aliases, allowed, endpoint) in [
            (&app.transcription_aliases, &app.transcriptions, "transcription"),
            (&app.speech_aliases, &app.speech, "speech"),
        ] {
            // Cross-field alias checks against the merged view happen in the
            // tool; here only self-contained overrides can be checked.
            if let (Some(aliases), Some(allowed)) = (aliases, allowed) {
                for (alias, target) in aliases {
                    if !allowed.contains(target) {
                        return Err(format!(
                            "app '{name}' {endpoint} alias '{alias}' targets '{target}', which is not in its {endpoint} allowlist"
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Write `state` to `path` atomically with owner-only permissions.
fn write_atomic(path: &Path, state: &ManagedState) -> Result<(), String> {
    use std::io::Write;
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut bytes = serde_json::to_vec_pretty(state).map_err(|e| format!("managed state: {e}"))?;
    bytes.push(b'\n');
    let suffix = hex::encode(random_bytes::<6>()?);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("stoke.managed.json");
    let tmp = dir.join(format!(".{file_name}.{suffix}.tmp"));
    let result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("managed state {}: write failed: {e}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stoke-managed-{tag}-{}-{}",
            std::process::id(),
            hex::encode(random_bytes::<4>().unwrap())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn key(id: &str, secret: &str) -> ManagedKey {
        ManagedKey {
            id: id.into(),
            name: "test".into(),
            app: "app".into(),
            scopes: None,
            secret_sha256: sha256_hex(secret),
            prefix: secret[..13].into(),
            created_at: 1,
            expires_at: None,
            revoked_at: None,
            budget_usd: 1.0,
            rate_limit_rpm: 0,
            ledger_key_id: None,
        }
    }

    #[test]
    fn mutations_persist_atomically_with_owner_only_mode_and_reload() {
        let dir = temp_dir("persist");
        let path = dir.join("stoke.managed.json");
        let store = ManagedStore::open(&path).unwrap();
        assert!(store.snapshot().keys.is_empty(), "missing file is empty state");
        let (id, secret) = generate_secret().unwrap();
        store.mutate(|s| { s.keys.push(key(&id, &secret)); Ok(()) }).unwrap();
        assert!(store.is_active_secret(&secret));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains(&secret), "the secret itself is never written");
        // No temp files left behind.
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(leftovers.is_empty());
        let reopened = ManagedStore::open(&path).unwrap();
        assert!(reopened.is_active_secret(&secret));
        assert_eq!(reopened.policy_for_secret(&secret).unwrap().budget_usd, 1.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_change_leaves_memory_and_disk_untouched() {
        let dir = temp_dir("rollback");
        let path = dir.join("stoke.managed.json");
        let store = ManagedStore::open(&path).unwrap();
        let (id, secret) = generate_secret().unwrap();
        store.mutate(|s| { s.keys.push(key(&id, &secret)); Ok(()) }).unwrap();
        let before = std::fs::read(&path).unwrap();
        // A change that produces an invalid state (duplicate id) is refused.
        let err = store.mutate(|s| { let k = s.keys[0].clone(); s.keys.push(k); Ok(()) }).unwrap_err();
        assert!(err.contains("duplicate"), "{err}");
        let err = store.mutate(|_| Err::<(), _>("nope".to_string())).unwrap_err();
        assert_eq!(err, "nope");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(store.snapshot().keys.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revoked_and_expired_keys_are_inactive() {
        let store = ManagedStore::in_memory();
        let (id, secret) = generate_secret().unwrap();
        let (id2, secret2) = generate_secret().unwrap();
        store.mutate(|s| {
            s.keys.push(key(&id, &secret));
            let mut k = key(&id2, &secret2);
            k.expires_at = Some(chrono::Utc::now().timestamp() - 1);
            s.keys.push(k);
            Ok(())
        }).unwrap();
        assert!(store.is_active_secret(&secret));
        assert!(!store.is_active_secret(&secret2), "expired");
        assert!(store.policy_for_secret(&secret2).is_none());
        store.mutate(|s| { s.keys[0].revoked_at = Some(1); Ok(()) }).unwrap();
        assert!(!store.is_active_secret(&secret));
        assert!(!store.is_active_secret("not-a-managed-key"));
    }

    #[test]
    fn malformed_or_future_state_files_fail_closed() {
        let dir = temp_dir("bad");
        let path = dir.join("stoke.managed.json");
        std::fs::write(&path, "{not json").unwrap();
        assert!(ManagedStore::open(&path).is_err());
        std::fs::write(&path, r#"{"version": 99, "keys": []}"#).unwrap();
        assert!(ManagedStore::open(&path).unwrap_err().contains("unsupported version"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_override_replaces_only_the_fields_it_sets() {
        let mut base = AppConfig {
            transcriptions: vec!["stt-a".into()],
            speech: vec!["tts-a".into()],
            ..Default::default()
        };
        AppOverride { speech: Some(vec!["tts-b".into()]), ..Default::default() }.apply(&mut base);
        assert_eq!(base.transcriptions, vec!["stt-a".to_string()]);
        assert_eq!(base.speech, vec!["tts-b".to_string()]);
    }

    #[test]
    fn ids_and_fingerprints_are_stable_and_not_secret() {
        assert_eq!(static_key_id("abc"), static_key_id("abc"));
        assert!(!static_key_id("secret-value").contains("secret"));
        let (id, secret) = generate_secret().unwrap();
        assert!(id.starts_with("mk_") && secret.starts_with(MANAGED_KEY_PREFIX));
        assert_eq!(secret.len(), MANAGED_KEY_PREFIX.len() + 64);
        assert!(ct_eq(b"abc", b"abc") && !ct_eq(b"abc", b"abd") && !ct_eq(b"a", b"ab"));
    }
}
