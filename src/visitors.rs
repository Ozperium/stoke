//! Admission for an application with a server-owned key. A visitor is scoped
//! to the key. An action can pay for a bounded number of gateway calls, e.g.
//! an initial answer plus a second pass for evidence. Charge on admission, so
//! cancelling a stream does not replenish the gateway allowance.

use crate::budget::BudgetGuard;
use crate::config::KeyPolicy;
use axum::{
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

type Id = [u8; 32];
const MAX_EVENTS: usize = 100_000; // Bounds both memory and the daily journal.
const MAGIC: &[u8; 8] = b"STK-VIS1";

#[derive(Clone, Copy)]
struct Limits {
    actions: u32,
    calls: u32,
}

#[derive(Default)]
pub struct Visitors {
    policies: HashMap<String, Limits>,
    ledger: Arc<Mutex<Ledger>>,
}

#[derive(Default)]
pub struct Receipt {
    counts: Option<(u32, u32)>,
    pub cache_scope: Option<String>,
}

impl Receipt {
    pub fn attach(self, mut response: Response) -> Response {
        if let Some((limit, remaining)) = self.counts {
            let headers = response.headers_mut();
            headers.insert("x-stoke-visitor-limit", limit.into());
            headers.insert("x-stoke-visitor-remaining", remaining.into());
        }
        response
    }
}

// This marker is only issued before dispatch. A visitor balance alone also
// appears on upstream failures and cannot certify a zero-cost rejection.
pub fn refused(reason: impl Into<String>) -> Response {
    let mut response = (StatusCode::TOO_MANY_REQUESTS, reason.into()).into_response();
    response.headers_mut().insert("x-stoke-admission-denied", 1u32.into());
    response
}

fn today() -> i64 {
    chrono::Utc::now().timestamp().div_euclid(86_400)
}

// Scope visitor IDs independently of the durable key ledger. Its existing
// key identity must remain stable when a visitor policy is enabled.
fn scope(key: &str) -> String {
    format!("{}\0visitor", hex::encode(Sha256::digest(key.as_bytes())))
}

fn uuid(headers: &HeaderMap, name: &'static str) -> Option<String> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() || value.len() != 36
        || value == "00000000-0000-0000-0000-000000000000"
        || !value.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
    {
        return None;
    }
    Some(value.to_ascii_lowercase())
}

fn ids(headers: &HeaderMap, key: &str) -> Option<(Id, Id)> {
    // Accept the existing application alias. Reject ambiguous identities.
    let visitor = match (
        headers.contains_key("x-stoke-visitor"),
        headers.contains_key("x-ozperium-visitor"),
    ) {
        (true, false) => uuid(headers, "x-stoke-visitor")?,
        (false, true) => uuid(headers, "x-ozperium-visitor")?,
        _ => return None,
    };
    let action = uuid(headers, "x-stoke-action")?;
    let visitor: Id = Sha256::new()
        .chain_update(key).chain_update(visitor).finalize().into();
    let action = Sha256::new()
        .chain_update(visitor).chain_update(action).finalize().into();
    Some((visitor, action))
}

impl Visitors {
    pub fn load(keys: &[KeyPolicy]) -> Result<Self, &'static str> {
        let mut policies = HashMap::new();
        let auth = std::env::var("STOKE_API_KEYS").unwrap_or_default();
        for policy in keys {
            if let Some(actions) = policy.visitor_daily_actions {
                if !auth.split(',').any(|k| k.trim() == policy.key) {
                    return Err("Each visitor policy requires a matching key in STOKE_API_KEYS");
                }
                policies.insert(scope(&policy.key), Limits {
                    actions,
                    calls: policy.visitor_max_calls_per_action.unwrap_or(1),
                });
            }
        }
        let mut ledger = Ledger::default();
        if !policies.is_empty() {
            if let Some(path) = std::env::var_os("STOKE_VISITOR_LEDGER") {
                ledger = Ledger::open(Path::new(&path), today())
                    .map_err(|_| "Cannot open private STOKE_VISITOR_LEDGER, check path, permissions, lock and format")?;
            }
        }
        Ok(Self { policies, ledger: Arc::new(Mutex::new(ledger)) })
    }

    pub async fn admit(
        &self,
        budget: &BudgetGuard,
        key: &str,
        headers: &HeaderMap,
        prompt_hash: &str,
        prompt_text: &str,
        on_block: impl FnOnce(&str),
    ) -> Result<Receipt, Response> {
        let policy = if self.policies.is_empty() { None } else { self.policies.get(&scope(key)) };
        let ticket = if let Some(limits) = policy {
            let Some((visitor, action)) = ids(headers, &scope(key)) else {
                return Err((StatusCode::BAD_REQUEST, "Expected unique visitor and action UUID headers").into_response());
            };
            Some((visitor, action, *limits))
        } else {
            None
        };
        let cache_scope = ticket.map(|(visitor, _, _)| format!("{}\0visitor-cache", hex::encode(visitor)));
        if let Err(reason) = budget.check_scoped(key, cache_scope.as_deref(), prompt_hash, prompt_text).await {
            on_block(&reason);
            let rpm = reason.starts_with("Rate limit exceeded");
            let mut response = refused(reason);
            if rpm && ticket.is_some() {
                response.headers_mut().insert("x-stoke-rate-limited", 1u32.into());
            }
            return Err(response);
        }
        let Some((visitor, action, limits)) = ticket else {
            return Ok(Receipt::default());
        };
        // The lock spans only the debit and optional sync, never inference.
        // Never block a Tokio I/O thread on a filesystem or mutex.
        let ledger = self.ledger.clone();
        let charge = tokio::task::spawn_blocking(move || {
            ledger.lock().ok()?.charge(today(), visitor, action, limits)
        }).await.ok().flatten();
        let Some((allowed, remaining)) = charge else {
            return Err((StatusCode::SERVICE_UNAVAILABLE, "Visitor ledger unavailable").into_response());
        };
        let receipt = Receipt {
            counts: Some((limits.actions, remaining)),
            cache_scope,
        };
        if !allowed {
            return Err(receipt.attach(refused("Visitor action allowance exceeded")));
        }
        Ok(receipt)
    }
}

#[derive(Default)]
struct Ledger {
    day: i64,
    users: HashMap<Id, HashMap<Id, u32>>,
    events: usize,
    file: Option<File>,
    failed: bool,
}

impl Ledger {
    // One writer, one UTC day, one fixed-size digest pair per admission.
    // Failed or partial writes must never turn into an empty allowance.
    fn open(path: &Path, now: i64) -> io::Result<Self> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidData);
        if !path.is_absolute() || path.is_symlink() {
            return Err(invalid());
        }
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.read(true).write(true).create(true).truncate(false).open(path)?;
        file.try_lock()?;
        let meta = file.metadata()?;
        #[cfg(unix)]
        if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o077 != 0 {
            return Err(invalid());
        }
        if !meta.is_file() || meta.len() > (16 + 64 * MAX_EVENTS) as u64 {
            return Err(invalid());
        }
        let mut ledger = Ledger::default();
        if meta.len() > 0 {
            let mut header = [0; 16];
            file.read_exact(&mut header)?;
            if &header[..8] != MAGIC {
                return Err(invalid());
            }
            ledger.day = i64::from_be_bytes(header[8..].try_into().unwrap());
            if ledger.day == now {
                let mut records = Vec::new();
                file.read_to_end(&mut records)?;
                if records.len() % 64 != 0 {
                    return Err(invalid());
                }
                for record in records.chunks_exact(64) {
                    ledger.record(record[..32].try_into().unwrap(), record[32..].try_into().unwrap());
                }
            }
        }
        ledger.file = Some(file);
        ledger.roll(now)?;
        Ok(ledger)
    }

    fn roll(&mut self, now: i64) -> io::Result<()> {
        if now < self.day {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if now > self.day {
            if let Some(file) = &mut self.file {
                file.set_len(0)?;
                file.rewind()?;
                file.write_all(MAGIC)?;
                file.write_all(&now.to_be_bytes())?;
                file.sync_data()?;
            }
            self.users.clear();
            self.day = now;
            self.events = 0;
        }
        Ok(())
    }

    fn record(&mut self, visitor: Id, action: Id) {
        *self.users.entry(visitor).or_default().entry(action).or_default() += 1;
        self.events += 1;
    }

    fn charge(&mut self, now: i64, visitor: Id, action: Id, limits: Limits) -> Option<(bool, u32)> {
        if self.failed || self.roll(now).is_err() {
            self.failed = true;
            return None;
        }
        let actions = self.users.get(&visitor);
        let remaining = limits.actions.saturating_sub(actions.map_or(0, |a| a.len() as u32));
        let calls = actions.and_then(|a| a.get(&action)).copied().unwrap_or(0);
        if (calls == 0 && remaining == 0) || calls >= limits.calls {
            return Some((false, remaining));
        }
        if self.events >= MAX_EVENTS {
            return None;
        }
        if let Some(file) = &mut self.file {
            self.failed = true;
            file.write_all(&visitor).ok()?;
            file.write_all(&action).ok()?;
            file.sync_data().ok()?;
            self.failed = false;
        }
        self.record(visitor, action);
        Some((true, remaining - u32::from(calls == 0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    const USER: &str = "91e19c00-fb58-4076-8571-233a8b04ea76";
    const ACTION: &str = "12345678-9abc-4def-8123-456789abcdef";
    const POLICY: Limits = Limits { actions: 2, calls: 2 };

    fn headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("x-ozperium-visitor", USER.parse().unwrap());
        h.insert("x-stoke-action", ACTION.parse().unwrap());
        h
    }

    #[test]
    fn canonical_uuid_required_once_and_scoped_to_key() {
        let h = headers();
        let pair = ids(&h, "app").unwrap();
        assert_ne!(pair.0, ids(&h, "other").unwrap().0);
        let mut generic = h.clone();
        generic.insert("x-stoke-visitor", USER.parse().unwrap());
        assert!(ids(&generic, "app").is_none());
        generic.remove("x-ozperium-visitor");
        assert_eq!(ids(&generic, "app"), Some(pair));
        let mut upper = h.clone();
        upper.insert("x-ozperium-visitor", USER.to_uppercase().parse().unwrap());
        upper.insert("x-stoke-action", ACTION.to_uppercase().parse().unwrap());
        assert_eq!(ids(&upper, "app"), Some(pair));
        for name in ["x-ozperium-visitor", "x-stoke-action"] {
            let mut changed = h.clone();
            changed.append(name, USER.parse().unwrap());
            assert!(ids(&changed, "app").is_none());
            changed.remove(name);
            assert!(ids(&changed, "app").is_none());
            for bad in ["not-a-uuid", "00000000-0000-0000-0000-000000000000",
                        "91e19c00-fb58-4076-8571-233a8b04ea7Z"] {
                changed.insert(name, bad.parse().unwrap());
                assert!(ids(&changed, "app").is_none());
            }
        }
    }

    #[test]
    fn visitor_retains_one_follow_up_on_last_credit_and_resets_at_midnight() {
        let mut db = Ledger::default();
        let who = [1; 32];
        assert_eq!(db.charge(42, who, [1; 32], POLICY), Some((true, 1)));
        assert_eq!(db.charge(42, who, [2; 32], POLICY), Some((true, 0)));
        assert_eq!(db.charge(42, who, [3; 32], POLICY), Some((false, 0)));
        assert_eq!(db.charge(42, who, [2; 32], POLICY), Some((true, 0)));
        assert_eq!(db.charge(42, who, [2; 32], POLICY), Some((false, 0)));
        assert_eq!(db.events, 3);
        assert_eq!(db.charge(43, who, [2; 32], POLICY), Some((true, 1)));
        assert_eq!(db.events, 1);
        assert_eq!(db.charge(42, who, [3; 32], POLICY), None);
    }

    #[tokio::test]
    async fn concurrent_admissions_do_not_duplicate_the_last_action() {
        let key = "app".to_owned();
        let guard = Arc::new(Visitors {
            policies: HashMap::from([(scope(&key), POLICY)]),
            ledger: Arc::new(Mutex::new(Ledger::default())),
        });
        let budget = Arc::new(BudgetGuard::new());
        let mut tasks = vec![];
        for i in 0..20 {
            let mut h = headers();
            let action = format!("91e19c00-fb58-4076-8571-{i:012x}");
            h.insert("x-stoke-action", action.parse().unwrap());
            let (g, b, k) = (guard.clone(), budget.clone(), key.clone());
            tasks.push(tokio::spawn(async move {
                g.admit(&b, &k, &h, "", "", |_| {}).await
            }));
        }
        let mut ok = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(_) => ok += 1,
                Err(response) => {
                    assert_eq!(response.status(), 429);
                    assert_eq!(response.headers()["x-stoke-visitor-remaining"], "0");
                    assert_eq!(response.headers()["x-stoke-visitor-limit"], "2");
                }
            }
        }
        assert_eq!(ok, 2);
        let mut other = headers();
        other.insert("x-ozperium-visitor", ACTION.parse().unwrap());
        budget.set_rate_limit(&key, 1);
        assert!(guard.admit(&budget, &key, &other, "", "", |_| {}).await.is_ok());
        let rpm = guard.admit(&budget, &key, &other, "", "", |_| {}).await.err().unwrap();
        assert_eq!(rpm.status(), 429);
        assert_eq!(rpm.headers()["x-stoke-rate-limited"], "1");
        assert!(!rpm.headers().contains_key("x-stoke-visitor-remaining"));
    }

    #[test]
    fn private_file_reloads_digests_excludes_second_writer_and_rejects_torn_records() {
        let path = std::env::temp_dir().join(format!("stoke-visitors-{}-{}",
            std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let mut ledger = Ledger::open(&path, 42).unwrap();
        let (who, action) = ids(&headers(), &scope("secret-key")).unwrap();
        assert_eq!(ledger.charge(42, who, action, POLICY), Some((true, 1)));
        assert!(Ledger::open(&path, 42).is_err());
        drop(ledger);
        let raw = fs::read(&path).unwrap();
        for secret in [USER, ACTION, "secret-key"] {
            assert!(!raw.windows(secret.len()).any(|w| w == secret.as_bytes()));
        }
        let mut ledger = Ledger::open(&path, 42).unwrap();
        assert_eq!(ledger.charge(42, who, action, POLICY), Some((true, 1)));
        assert_eq!(ledger.charge(42, who, action, POLICY), Some((false, 1)));
        drop(ledger);
        OpenOptions::new().append(true).open(&path).unwrap().write_all(b"partial").unwrap();
        assert!(Ledger::open(&path, 42).is_err());
        let mut ledger = Ledger::open(&path, 43).unwrap();
        assert_eq!(ledger.charge(43, who, action, POLICY), Some((true, 1)));
        assert_eq!(fs::metadata(&path).unwrap().len(), 80);
        drop(ledger);
        fs::remove_file(path).unwrap();
    }
}
