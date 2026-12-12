//! The durable budget ledger (ADR 0001).
//!
//! SQLite-backed, in-process, zero runtime dependencies (bundled). Everything
//! here is keyed by `key_id` — raw secrets never touch the database. Any DB
//! failure must surface as `Err` so the metered path fails closed before the
//! provider call; the gateway never degrades to memory-only enforcement.
//!
//! Crash semantics ("hard cap"): a reservation row is written before the
//! provider call; completion atomically converts it into spend; after a crash
//! an unresolved reservation stays open and keeps counting against the key's
//! committed total until the operator reconciles it. Auto-expiring holds is
//! rejected — it re-opens the over-cap window after every crash.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};

/// The ledger. One connection per gateway process; SQLite serializes writers.
/// The Mutex<Connection> is read by every operation; the field-level "never
/// read" lint is a false positive until all operations are exercised.
#[allow(dead_code)]
pub struct Ledger {
    // Drop the SQLite connection before releasing the process lock.
    conn: std::sync::Mutex<Connection>,
    install_salt: [u8; 32],
    access: Option<(Access, File)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Shared,
    Reconcile,
}

/// A single unresolved reservation row (post-crash reconciliation input).
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub struct Unresolved {
    pub key_id: String,
    pub amount_usd: f64,
    pub created_at: i64,
}

/// One key's durable snapshot as printed by `stoke ledger status`.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyStatus {
    pub key_id: String,
    pub spend_usd: f64,
    pub estimated_usd: f64,
    pub held_usd: f64,
}

// The CLI operator surface (`stoke ledger status|reconcile`) lives in
// `cli_main` below, shared by both binaries.
#[allow(dead_code)]
impl Ledger {
    /// Open (creating if needed) the ledger database and ensure the schema.
    /// Fails closed: an unusable path returns `Err` and the caller must refuse
    /// metered traffic rather than silently run without durable enforcement.
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_with_access(path, Access::Shared)
    }

    fn open_for_reconcile(path: &Path) -> Result<Self, String> {
        Self::open_with_access(path, Access::Reconcile)
    }

    fn open_with_access(path: &Path, access: Access) -> Result<Self, String> {
        let path = canonical_ledger_path(path, access)?;
        let mut lock_path = path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("ledger: cannot open coordination lock: {e}"))?;
        let locked = match access {
            Access::Shared => lock.try_lock_shared(),
            Access::Reconcile => lock.try_lock(),
        };
        match locked {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let message = match access {
                    Access::Shared => {
                        "ledger: offline reconciliation in progress; try again after it exits"
                    }
                    Access::Reconcile => {
                        "ledger: in use; stop every gateway using this ledger before reconciling"
                    }
                };
                return Err(message.into());
            }
            Err(TryLockError::Error(e)) => {
                return Err(format!("ledger: coordination lock failed: {e}"));
            }
        }
        // Only the opener that atomically creates a new file may seed its
        // identity. An empty schema in a pre-existing file is not proof of a
        // fresh ledger. A competing first startup can fail closed and retry.
        let fresh = if access == Access::Shared {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => true,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(e) => return Err(format!("ledger: cannot create {}: {e}", path.display())),
            }
        } else {
            false
        };
        let mut conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|e| format!("ledger: cannot open {}: {e}", path.display()))?;
        // WAL keeps concurrent readers consistent with the single writer;
        // FULL gives the durable-reserve guarantee the ADR promises.
        conn.busy_timeout(std::time::Duration::from_millis(5000))
            .map_err(|e| format!("ledger: busy timeout: {e}"))?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.pragma_update(None, "synchronous", "FULL");
        let install_salt = Self::migrate(&mut conn, fresh)?;
        Ok(Self {
            conn: std::sync::Mutex::new(conn),
            install_salt,
            access: Some((access, lock)),
        })
    }

    /// Open over an in-memory database (tests).
    pub fn open_in_memory() -> Result<Self, String> {
        let mut conn = Connection::open_in_memory()
            .map_err(|e| format!("ledger: cannot open memory db: {e}"))?;
        let install_salt = Self::migrate(&mut conn, true)?;
        Ok(Self {
            conn: std::sync::Mutex::new(conn),
            install_salt,
            access: None,
        })
    }

    fn migrate(conn: &mut Connection, fresh: bool) -> Result<[u8; 32], String> {
        // Serialize seeding and validation. Never replace a missing salt on
        // an existing database; its rows could have a different identity.
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("ledger: schema transaction: {e}"))?;
        tx.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS spend (
                key_id TEXT PRIMARY KEY,
                spend_usd REAL NOT NULL DEFAULT 0,
                estimated_usd REAL NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS reservations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                key_id TEXT NOT NULL,
                amount_usd REAL NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS reservations_key ON reservations(key_id);
            CREATE TABLE IF NOT EXISTS rate_window (
                key_id TEXT PRIMARY KEY,
                hits_60s INTEGER NOT NULL DEFAULT 0,
                window_epoch_min INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS loop_blocks (
                key_id TEXT PRIMARY KEY,
                blocked_until_epoch_secs INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS install_salt (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                salt BLOB NOT NULL
            );
            CREATE TABLE IF NOT EXISTS audio_requests (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                request_id TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                app TEXT,
                key_id TEXT NOT NULL,
                route TEXT NOT NULL,
                model TEXT,
                provider TEXT,
                status TEXT NOT NULL,
                http_status INTEGER NOT NULL,
                error_code TEXT,
                input_tokens INTEGER,
                output_tokens INTEGER,
                audio_seconds REAL,
                input_chars INTEGER,
                bytes_in INTEGER NOT NULL DEFAULT 0,
                mime TEXT,
                cost_usd REAL NOT NULL DEFAULT 0,
                estimated INTEGER NOT NULL DEFAULT 0,
                latency_ms INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS audio_requests_key_day ON audio_requests(key_id, created_at);
            CREATE INDEX IF NOT EXISTS audio_requests_app_day ON audio_requests(app, created_at);
            "#,
        )
        .map_err(|e| format!("ledger: schema: {e}"))?;
        if fresh {
            tx.execute(
                "INSERT INTO install_salt (id, salt) VALUES (1, randomblob(32))",
                [],
            )
            .map_err(|e| format!("ledger: salt seed: {e}"))?;
        }
        let salt: Vec<u8> = tx
            .query_row("SELECT salt FROM install_salt WHERE id = 1", [], |r| r.get(0))
            .map_err(|e| format!("ledger: install salt read failed: {e}"))?;
        let salt = salt
            .try_into()
            .map_err(|_| "ledger: install salt must be a 32-byte blob".to_string())?;
        tx.commit().map_err(|e| format!("ledger: schema commit: {e}"))?;
        Ok(salt)
    }

    /// Keep the deployed derivation so existing spend remains reachable.
    /// The installation salt is validated before the ledger can be used.
    pub fn key_id(&self, key: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.install_salt);
        hasher.update(key.as_bytes());
        hex::encode(hasher.finalize())
    }

    /// Durable take-a-hold. Written BEFORE the provider call; survives crash.
    pub fn reserve(&self, key_id: &str, amount: f64) -> Result<(), String> {
        if !(amount > 0.0) {
            return Ok(()); // nothing to protect
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("ledger: tx: {e}"))?;
        tx.execute(
            "INSERT INTO reservations (key_id, amount_usd, created_at) VALUES (?1, ?2, ?3)",
            params![key_id, amount, unix_now()],
        )
        .map_err(|e| format!("ledger: reserve: {e}"))?;
        tx.commit().map_err(|e| format!("ledger: commit: {e}"))
    }

    /// Atomically admit a request against durable spend and open holds, then
    /// create and return its owned reservation id. `None` means the request
    /// would cross the supplied cap; database errors are returned so callers
    /// fail closed.
    pub fn reserve_if_fits(
        &self,
        key_id: &str,
        amount: f64,
        limit: f64,
    ) -> Result<Option<i64>, String> {
        if !(amount > 0.0) {
            return Ok(None);
        }
        if !amount.is_finite() || !limit.is_finite() || limit <= 0.0 {
            return Err("ledger: invalid reservation amount or limit".to_string());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("ledger: tx: {e}"))?;
        let spent: f64 = tx
            .query_row(
                "SELECT COALESCE((SELECT spend_usd FROM spend WHERE key_id = ?1), 0.0)",
                params![key_id],
                |r| r.get(0),
            )
            .map_err(|e| format!("ledger: spend read: {e}"))?;
        let held: f64 = tx
            .query_row(
                "SELECT COALESCE(SUM(amount_usd), 0.0) FROM reservations WHERE key_id = ?1",
                params![key_id],
                |r| r.get(0),
            )
            .map_err(|e| format!("ledger: held read: {e}"))?;
        if spent + held + amount > limit {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO reservations (key_id, amount_usd, created_at) VALUES (?1, ?2, ?3)",
            params![key_id, amount, unix_now()],
        )
        .map_err(|e| format!("ledger: reserve: {e}"))?;
        let id = tx.last_insert_rowid();
        tx.commit().map_err(|e| format!("ledger: commit: {e}"))?;
        Ok(Some(id))
    }

    /// Atomically convert `amount` into durable spend and drop the exact
    /// reservation owned by `reservation_id`. No other hold is touched.
    pub fn settle_reservation(
        &self,
        reservation_id: i64,
        amount: f64,
        estimated: bool,
    ) -> Result<(), String> {
        if !(amount >= 0.0) || !amount.is_finite() {
            return Err("ledger: invalid settlement amount".to_string());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("ledger: tx: {e}"))?;
        let key_id: String = tx
            .query_row(
                "SELECT key_id FROM reservations WHERE id = ?1",
                params![reservation_id],
                |r| r.get(0),
            )
            .map_err(|e| format!("ledger: settle reservation: {e}"))?;
        let estimated_amount = if estimated { amount } else { 0.0 };
        tx.execute(
            "INSERT INTO spend (key_id, spend_usd, estimated_usd) VALUES (?1, ?2, ?3)
             ON CONFLICT(key_id) DO UPDATE SET
                 spend_usd = spend_usd + ?2,
                 estimated_usd = estimated_usd + ?3",
            params![key_id, amount, estimated_amount],
        )
        .map_err(|e| format!("ledger: settle charge: {e}"))?;
        tx.execute(
            "DELETE FROM reservations WHERE id = ?1",
            params![reservation_id],
        )
        .map_err(|e| format!("ledger: settle reservation: {e}"))?;
        tx.commit().map_err(|e| format!("ledger: commit: {e}"))
    }

    /// Record plain spend without consuming any reservation. Legacy callers
    /// use this for unreserved charges; production reservation settlement must
    /// use `settle_reservation` with its request-owned id.
    pub fn record_spend(&self, key_id: &str, amount: f64, estimated: bool) -> Result<(), String> {
        if !(amount >= 0.0) || !amount.is_finite() {
            return Err("ledger: invalid spend amount".to_string());
        }
        let estimated_amount = if estimated { amount } else { 0.0 };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO spend (key_id, spend_usd, estimated_usd) VALUES (?1, ?2, ?3)
             ON CONFLICT(key_id) DO UPDATE SET
                 spend_usd = spend_usd + ?2,
                 estimated_usd = estimated_usd + ?3",
            params![key_id, amount, estimated_amount],
        )
        .map_err(|e| format!("ledger: spend: {e}"))?;
        Ok(())
    }

    /// Cancel the exact request-owned reservation. No other hold is touched.
    pub fn cancel_reservation(&self, reservation_id: i64) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let deleted = conn
            .execute(
                "DELETE FROM reservations WHERE id = ?1",
                params![reservation_id],
            )
            .map_err(|e| format!("ledger: cancel reservation: {e}"))?;
        if deleted == 1 {
            Ok(())
        } else {
            Err(format!("ledger: reservation {reservation_id} is missing"))
        }
    }

    /// Legacy compatibility API: atomically charge `amount` and consume the
    /// oldest holds for this key. Production request paths must not use this
    /// aggregate release because it cannot identify the request that owns a
    /// hold; use `settle_reservation` instead.
    pub fn charge_and_release(&self, key_id: &str, amount: f64) -> Result<(), String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("ledger: tx: {e}"))?;
        tx.execute(
            "INSERT INTO spend (key_id, spend_usd, estimated_usd) VALUES (?1, ?2, 0)
             ON CONFLICT(key_id) DO UPDATE SET spend_usd = spend_usd + ?2",
            params![key_id, amount],
        )
        .map_err(|e| format!("ledger: charge: {e}"))?;
        release_amount(&tx, key_id, amount)?;
        tx.commit().map_err(|e| format!("ledger: commit: {e}"))?;
        Ok(())
    }

    /// Legacy compatibility API: return `amount` from the oldest holds for
    /// this key. Production request paths must cancel their exact reservation
    /// id instead.
    pub fn release(&self, key_id: &str, amount: f64) -> Result<(), String> {
        if !(amount > 0.0) {
            return Ok(());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("ledger: tx: {e}"))?;
        release_amount(&tx, key_id, amount)?;
        tx.commit().map_err(|e| format!("ledger: commit: {e}"))?;
        Ok(())
    }

    /// Durable cumulative spend for a key (charged dollars only). Absent row
    /// means zero — reading for a key with no history is not an error.
    pub fn spend(&self, key_id: &str) -> Result<f64, String> {
        let conn = self.conn.lock().unwrap();
        let v: Option<f64> = conn
            .query_row(
                "SELECT spend_usd FROM spend WHERE key_id = ?1",
                params![key_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("ledger: spend read: {e}"))?;
        Ok(v.unwrap_or(0.0))
    }

    /// Sum of open (unresolved) reservation rows for a key.
    pub fn held(&self, key_id: &str) -> Result<f64, String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COALESCE(SUM(amount_usd), 0) FROM reservations WHERE key_id = ?1",
            params![key_id],
            |r| r.get(0),
        )
        .map_err(|e| format!("ledger: held read: {e}"))
    }

    /// All unresolved reservations — the crash-reconciliation input.
    pub fn list_unresolved(&self) -> Result<Vec<Unresolved>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT key_id, amount_usd, created_at FROM reservations
                 ORDER BY created_at ASC",
            )
            .map_err(|e| format!("ledger: list: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(Unresolved {
                    key_id: r.get(0)?,
                    amount_usd: r.get(1)?,
                    created_at: r.get(2)?,
                })
            })
            .map_err(|e| format!("ledger: list: {e}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| format!("ledger: row: {e}"))?);
        }
        Ok(out)
    }

    /// Per-key durable snapshot (spend + open holds) for every key the ledger
    /// knows about — the `stoke ledger status` view.
    pub fn list_spend(&self) -> Result<Vec<KeyStatus>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT key_id, spend_usd, estimated_usd FROM spend
                 UNION
                 SELECT key_id, 0, 0 FROM reservations
                 WHERE key_id NOT IN (SELECT key_id FROM spend)",
            )
            .map_err(|e| format!("ledger: status list: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(KeyStatus {
                    key_id: r.get(0)?,
                    spend_usd: r.get(1)?,
                    estimated_usd: r.get(2)?,
                    held_usd: 0.0,
                })
            })
            .map_err(|e| format!("ledger: status list: {e}"))?;
        let mut out: Vec<KeyStatus> = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| format!("ledger: status row: {e}"))?);
        }
        // Fill in open holds per key; a crash may leave holds with no spend row.
        let mut stmt = conn
            .prepare(
                "SELECT key_id, COALESCE(SUM(amount_usd), 0) FROM reservations
                 GROUP BY key_id",
            )
            .map_err(|e| format!("ledger: status holds: {e}"))?;
        let holds = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))
            .map_err(|e| format!("ledger: status holds: {e}"))?;
        for row in holds {
            let (key_id, held) = row.map_err(|e| format!("ledger: status row: {e}"))?;
            match out.iter_mut().find(|k| k.key_id == key_id) {
                Some(entry) => entry.held_usd = held,
                None => out.push(KeyStatus {
                    key_id,
                    spend_usd: 0.0,
                    estimated_usd: 0.0,
                    held_usd: held,
                }),
            }
        }
        out.sort_by(|a, b| a.key_id.cmp(&b.key_id));
        Ok(out)
    }

    /// Operator-facing plaintext status for the whole ledger. Never prints raw
    /// secrets — the rows only ever contain key ids.
    pub fn status_text(&self) -> Result<String, String> {
        let keys = self.list_spend()?;
        let mut out = String::new();
        if keys.is_empty() {
            out.push_str("ledger: no spend recorded, no open holds\n");
            return Ok(out);
        }
        out.push_str(&format!(
            "{:<64} {:>12} {:>12} {:>12}\n",
            "key_id", "spend_usd", "held_usd", "estimated"
        ));
        for k in &keys {
            out.push_str(&format!(
                "{:<64} {:>12.4} {:>12.4} {:>12.4}\n",
                k.key_id,
                k.spend_usd,
                k.held_usd,
                k.estimated_usd
            ));
        }
        Ok(out)
    }


    /// Operator reconciliation after a crash: count a key's unresolved holds
    /// as real spend (the request may have reached the provider before dying).
    /// Returns the reconciled total.
    fn operator_reconcile(&self, key_id: &str) -> Result<f64, String> {
        if !matches!(self.access.as_ref(), Some((Access::Reconcile, _))) {
            return Err("ledger: reconciliation requires exclusive offline access".into());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("ledger: tx: {e}"))?;
        let sum: f64 = tx
            .query_row(
                "SELECT COALESCE(SUM(amount_usd), 0) FROM reservations WHERE key_id = ?1",
                params![key_id],
                |r| r.get(0),
            )
            .map_err(|e| format!("ledger: reconcile sum: {e}"))?;
        if sum > 0.0 {
            tx.execute(
                "INSERT INTO spend (key_id, spend_usd, estimated_usd) VALUES (?1, ?2, 0)
                 ON CONFLICT(key_id) DO UPDATE SET spend_usd = spend_usd + ?2",
                params![key_id, sum],
            )
            .map_err(|e| format!("ledger: reconcile charge: {e}"))?;
            tx.execute(
                "DELETE FROM reservations WHERE key_id = ?1",
                params![key_id],
            )
            .map_err(|e| format!("ledger: reconcile clear: {e}"))?;
        }
        tx.commit().map_err(|e| format!("ledger: commit: {e}"))?;
        Ok(sum)
    }

    /// Zero a key's durable spend (operator-initiated period reset only).
    pub fn reset_period(&self, key_id: &str) -> Result<(), String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("ledger: tx: {e}"))?;
        tx.execute("DELETE FROM spend WHERE key_id = ?1", params![key_id])
            .map_err(|e| format!("ledger: reset: {e}"))?;
        tx.commit().map_err(|e| format!("ledger: commit: {e}"))?;
        Ok(())
    }

    /// Durable rate-limit bucket. Records this minute's hit and returns the
    /// count inside the trailing 60s bucket (per key_id).
    pub fn record_rate_hit(&self, key_id: &str) -> Result<i64, String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("ledger: tx: {e}"))?;
        let now_min = epoch_min_now();
        let (count, stored_min): (i64, i64) = tx
            .query_row(
                "SELECT hits_60s, window_epoch_min FROM rate_window WHERE key_id = ?1",
                params![key_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| format!("ledger: rate read: {e}"))?
            .unwrap_or((0, now_min));
        let count = if stored_min == now_min { count + 1 } else { 1 };
        tx.execute(
            "INSERT INTO rate_window (key_id, hits_60s, window_epoch_min) VALUES (?1, ?2, ?3)
             ON CONFLICT(key_id) DO UPDATE SET hits_60s = ?2, window_epoch_min = ?3",
            params![key_id, count, now_min],
        )
        .map_err(|e| format!("ledger: rate write: {e}"))?;
        tx.commit().map_err(|e| format!("ledger: commit: {e}"))?;
        Ok(count)
    }

    /// Durable loop-block read. `None` when not blocked or the block expired;
    /// expired rows are pruned on read.
    pub fn loop_blocked_until(&self, key_id: &str) -> Result<Option<i64>, String> {
        let conn = self.conn.lock().unwrap();
        let until: Option<i64> = conn
            .query_row(
                "SELECT blocked_until_epoch_secs FROM loop_blocks WHERE key_id = ?1",
                params![key_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("ledger: loop read: {e}"))?;
        Ok(until.filter(|u| *u > unix_now()))
    }

    pub fn set_loop_block(&self, key_id: &str, until_epoch_secs: i64) -> Result<(), String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("ledger: tx: {e}"))?;
        tx.execute(
            "INSERT INTO loop_blocks (key_id, blocked_until_epoch_secs) VALUES (?1, ?2)
             ON CONFLICT(key_id) DO UPDATE SET blocked_until_epoch_secs = ?2",
            params![key_id, until_epoch_secs],
        )
        .map_err(|e| format!("ledger: loop write: {e}"))?;
        tx.commit().map_err(|e| format!("ledger: commit: {e}"))?;
        Ok(())
    }
}

/// One metered audio request. Metadata only: the schema has no column that
/// could hold audio, a transcript, a prompt or speech input text.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioRequestRow {
    pub request_id: String,
    pub app: Option<String>,
    /// Salted key id (`Ledger::key_id`), never the secret; "-" when the
    /// request failed authentication.
    pub key_id: String,
    pub route: String,
    pub model: Option<String>,
    pub provider: Option<String>,
    /// "ok", "rejected" (refused before dispatch), "upstream_error", ...
    pub status: String,
    pub http_status: u16,
    pub error_code: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub audio_seconds: Option<f64>,
    pub input_chars: Option<u64>,
    pub bytes_in: u64,
    pub mime: Option<String>,
    pub cost_usd: f64,
    pub estimated: bool,
    pub latency_ms: u64,
}

/// One `audio_usage_since` group.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioUsageRow {
    pub key_id: String,
    pub app: Option<String>,
    pub route: String,
    pub model: Option<String>,
    pub status: String,
    pub requests: u64,
    pub cost_usd: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub audio_seconds: f64,
}

#[allow(dead_code)]
impl Ledger {
    /// Append one audio request row (every request, including refusals).
    pub fn record_audio_request(&self, row: &AudioRequestRow) -> Result<(), String> {
        let to_i64 = |v: Option<u64>| v.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO audio_requests (request_id, created_at, app, key_id, route, model, provider,
                 status, http_status, error_code, input_tokens, output_tokens, audio_seconds,
                 input_chars, bytes_in, mime, cost_usd, estimated, latency_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
            params![
                row.request_id,
                unix_now(),
                row.app,
                row.key_id,
                row.route,
                row.model,
                row.provider,
                row.status,
                row.http_status,
                row.error_code,
                to_i64(row.input_tokens),
                to_i64(row.output_tokens),
                row.audio_seconds,
                to_i64(row.input_chars),
                i64::try_from(row.bytes_in).unwrap_or(i64::MAX),
                row.mime,
                if row.cost_usd.is_finite() { row.cost_usd } else { 0.0 },
                row.estimated,
                i64::try_from(row.latency_ms).unwrap_or(i64::MAX),
            ],
        )
        .map_err(|e| format!("ledger: audio request row: {e}"))?;
        Ok(())
    }

    /// Audio seconds metered since `since_epoch` for a key id and/or an app
    /// (both filters apply when both are given).
    pub fn audio_seconds_since(
        &self,
        key_id: Option<&str>,
        app: Option<&str>,
        since_epoch: i64,
    ) -> Result<f64, String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COALESCE(SUM(audio_seconds), 0) FROM audio_requests
             WHERE created_at >= ?1 AND (?2 IS NULL OR key_id = ?2) AND (?3 IS NULL OR app = ?3)",
            params![since_epoch, key_id, app],
            |r| r.get(0),
        )
        .map_err(|e| format!("ledger: audio seconds read: {e}"))
    }

    /// Read-only aggregate of audio request rows since `since_epoch`, grouped
    /// by key id, app, route, model and status (management `usage` tool).
    /// Never returns request content: the table holds none.
    pub fn audio_usage_since(&self, since_epoch: i64) -> Result<Vec<AudioUsageRow>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT key_id, app, route, model, status, COUNT(*), COALESCE(SUM(cost_usd), 0),
                        COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0),
                        COALESCE(SUM(audio_seconds), 0)
                 FROM audio_requests WHERE created_at >= ?1
                 GROUP BY key_id, app, route, model, status
                 ORDER BY key_id, app, route, model, status",
            )
            .map_err(|e| format!("ledger: audio usage: {e}"))?;
        let rows = stmt
            .query_map(params![since_epoch], |r| {
                Ok(AudioUsageRow {
                    key_id: r.get(0)?,
                    app: r.get(1)?,
                    route: r.get(2)?,
                    model: r.get(3)?,
                    status: r.get(4)?,
                    requests: r.get::<_, i64>(5)?.max(0) as u64,
                    cost_usd: r.get(6)?,
                    input_tokens: r.get::<_, i64>(7)?.max(0) as u64,
                    output_tokens: r.get::<_, i64>(8)?.max(0) as u64,
                    audio_seconds: r.get(9)?,
                })
            })
            .map_err(|e| format!("ledger: audio usage: {e}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| format!("ledger: audio usage row: {e}"))?);
        }
        Ok(out)
    }

    /// Number of audio request rows (tests and operator checks).
    pub fn audio_request_count(&self) -> Result<i64, String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(*) FROM audio_requests", [], |r| r.get(0))
            .map_err(|e| format!("ledger: audio count: {e}"))
    }

    /// Audio request rows, oldest first (tests and operator checks).
    pub fn audio_requests(&self) -> Result<Vec<AudioRequestRow>, String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT request_id, app, key_id, route, model, provider, status, http_status,
                        error_code, input_tokens, output_tokens, audio_seconds, input_chars,
                        bytes_in, mime, cost_usd, estimated, latency_ms
                 FROM audio_requests ORDER BY id ASC",
            )
            .map_err(|e| format!("ledger: audio list: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                let u = |v: Option<i64>| v.map(|n| n.max(0) as u64);
                Ok(AudioRequestRow {
                    request_id: r.get(0)?,
                    app: r.get(1)?,
                    key_id: r.get(2)?,
                    route: r.get(3)?,
                    model: r.get(4)?,
                    provider: r.get(5)?,
                    status: r.get(6)?,
                    http_status: r.get(7)?,
                    error_code: r.get(8)?,
                    input_tokens: u(r.get(9)?),
                    output_tokens: u(r.get(10)?),
                    audio_seconds: r.get(11)?,
                    input_chars: u(r.get(12)?),
                    bytes_in: r.get::<_, i64>(13)?.max(0) as u64,
                    mime: r.get(14)?,
                    cost_usd: r.get(15)?,
                    estimated: r.get(16)?,
                    latency_ms: r.get::<_, i64>(17)?.max(0) as u64,
                })
            })
            .map_err(|e| format!("ledger: audio list: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("ledger: audio row: {e}"))
    }
}

/// Delete reservation rows for `key_id` until their summed amount covers
/// `amount`. Oldest rows go first so `created_at` ordering stays meaningful
/// for reconciliation output.
fn release_amount(tx: &rusqlite::Transaction, key_id: &str, mut amount: f64) -> Result<(), String> {
    let mut stmt = tx
        .prepare("SELECT id, amount_usd FROM reservations WHERE key_id = ?1 ORDER BY id ASC")
        .map_err(|e| format!("ledger: release read: {e}"))?;
    let rows: Vec<(i64, f64)> = stmt
        .query_map(params![key_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| format!("ledger: release read: {e}"))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("ledger: release row: {e}"))?;
    drop(stmt);
    let mut to_delete: Vec<i64> = Vec::new();
    for (id, row_amount) in rows {
        if amount <= 0.0 {
            break;
        }
        to_delete.push(id);
        amount -= row_amount;
    }
    let _ = &mut amount;
    let mut stmt = tx
        .prepare("DELETE FROM reservations WHERE id = ?1")
        .map_err(|e| format!("ledger: release delete: {e}"))?;
    for id in to_delete {
        stmt.execute(params![id])
            .map_err(|e| format!("ledger: release delete: {e}"))?;
    }
    Ok(())
}

fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn epoch_min_now() -> i64 {
    unix_now() / 60
}

/// The `stoke ledger` operator commands (ADR 0001). Shared by both binaries:
/// the daemon accepts `ledger` as a subcommand before it serves, and
/// `stoke-cli ledger` forwards here. Takes the ledger path from
/// STOKE_LEDGER_PATH, falling back to ~/.stoke/ledger.db — the same path the
/// gateway uses, so the operator inspects exactly what the gateway enforces.
pub fn cli_main(args: &[String]) -> std::process::ExitCode {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let path = ledger_path();
    match sub {
        "status" => {
            let ledger = match path.and_then(|path| Ledger::open(&path)) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("{e}");
                    return std::process::ExitCode::FAILURE;
                }
            };
            match ledger.status_text() {
                Ok(text) => {
                    print!("{text}");
                    std::process::ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{e}");
                    std::process::ExitCode::FAILURE
                }
            }
        }
        "reconcile" => {
            let mut key_id = String::new();
            for a in args.iter().skip(1) {
                if a == "--key" {
                    continue;
                }
                if !a.starts_with('-') {
                    key_id = a.clone();
                }
            }
            if key_id.is_empty() {
                eprintln!("usage: stoke ledger reconcile <key_id>");
                return std::process::ExitCode::FAILURE;
            }
            let ledger = match path.and_then(|path| Ledger::open_for_reconcile(&path)) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("{e}");
                    return std::process::ExitCode::FAILURE;
                }
            };
            match ledger.operator_reconcile(&key_id) {
                Ok(charged) => {
                    println!("reconciled {key_id}: charged ${charged:.4} of unresolved holds");
                    std::process::ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{e}");
                    std::process::ExitCode::FAILURE
                }
            }
        }
        "--help" | "-h" | "help" | "" => {
            eprintln!(
                "stoke ledger — durable budget ledger operator surface (ADR 0001)\n\n\
                 Usage: stoke ledger <command>\n\n\
                 Commands:\n  \
                   status                per-key durable spend, holds, and estimates\n  \
                   reconcile <key_id>    charge a key's unresolved crash holds (gateways stopped)\n\n\
                 The ledger path follows the gateway's: STOKE_LEDGER_PATH, else ~/.stoke/ledger.db.\n\
                 Unresolved holds keep counting against the key until reconciled — that is\n\
                 the documented \"hard cap\" crash semantics, never auto-forgiven."
            );
            std::process::ExitCode::SUCCESS
        }
        other => {
            eprintln!("unknown ledger command: {other} (try 'stoke ledger --help')");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Same resolution order the gateway uses at boot (src/main.rs).
pub fn ledger_path() -> Result<PathBuf, String> {
    match std::env::var("STOKE_LEDGER_PATH") {
        Ok(p) if !p.is_empty() => Ok(PathBuf::from(p)),
        Ok(_) | Err(std::env::VarError::NotPresent) => {
            let home = match std::env::var("HOME") {
                Ok(home) => home,
                Err(std::env::VarError::NotPresent) => String::new(),
                Err(std::env::VarError::NotUnicode(_)) => {
                    return Err("ledger: HOME is not valid UTF-8; set STOKE_LEDGER_PATH".into());
                }
            };
            Ok(PathBuf::from(home).join(".stoke").join("ledger.db"))
        }
        Err(std::env::VarError::NotUnicode(_)) => {
            Err("ledger: STOKE_LEDGER_PATH must be valid UTF-8".into())
        }
    }
}

fn canonical_ledger_path(path: &Path, access: Access) -> Result<PathBuf, String> {
    let path_error = |e| format!("ledger: cannot resolve {}: {e}", path.display());
    match path.canonicalize() {
        Ok(path) => return Ok(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && access == Access::Shared => {}
        Err(e) => return Err(path_error(e)),
    }
    let name = path
        .file_name()
        .ok_or_else(|| "ledger: missing database filename".to_string())?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(path_error)?;
    // Resolve an alias before opening SQLite. A dangling symlink is an error.
    match path.symlink_metadata() {
        Ok(_) => path.canonicalize().map_err(path_error),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(parent.canonicalize().map_err(path_error)?.join(name))
        }
        Err(e) => Err(path_error(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_limited_reserves_admit_exactly_the_durable_cap() {
        use std::sync::{Arc, Barrier};
        let ledger = Arc::new(l());
        let barrier = Arc::new(Barrier::new(32));
        let mut handles = Vec::new();
        for _ in 0..32 {
            let ledger = Arc::clone(&ledger);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                ledger
                    .reserve_if_fits("k", 0.01, 0.08)
                    .unwrap()
            }));
        }
        let accepted = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|accepted| accepted.is_some())
            .count();
        assert_eq!(accepted, 8);
        assert!((ledger.held("k").unwrap() - 0.08).abs() < 1e-9);
    }

    fn l() -> Ledger {
        Ledger::open_in_memory().unwrap()
    }

    #[test]
    fn spend_and_holds_survive_via_the_ledger_rows() {
        let ledger = l();
        ledger.reserve("k1", 0.25).unwrap();
        assert_eq!(ledger.held("k1").unwrap(), 0.25);
        assert_eq!(ledger.spend("k1").unwrap(), 0.0);
        ledger.charge_and_release("k1", 0.25).unwrap();
        assert_eq!(ledger.spend("k1").unwrap(), 0.25);
        assert_eq!(ledger.held("k1").unwrap(), 0.0);
    }

    #[test]
    fn status_reports_spend_and_open_holds_per_key() {
        let ledger = l();
        ledger.reserve("k1", 0.25).unwrap();
        ledger.charge_and_release("k1", 0.25).unwrap();
        ledger.reserve("k2", 0.40).unwrap(); // unresolved crash hold
        let text = ledger.status_text().unwrap();
        // The spend row and the hold row are both visible, keyed by id only.
        assert!(text.contains("key_id"), "{text}");
        assert!(text.contains("spend_usd"), "{text}");
        assert!(text.contains("held_usd"), "{text}");
        let keys = ledger.list_spend().unwrap();
        let k1 = keys.iter().find(|k| k.key_id == "k1").unwrap();
        assert_eq!(k1.spend_usd, 0.25);
        assert_eq!(k1.held_usd, 0.0);
        // k2 has no spend row but its hold must still appear — this is the
        // post-crash state the operator needs to see before reconciling.
        let k2 = keys.iter().find(|k| k.key_id == "k2").unwrap();
        assert_eq!(k2.spend_usd, 0.0);
        assert_eq!(k2.held_usd, 0.40);
    }

    #[test]
    fn status_on_an_empty_ledger_is_not_an_error() {
        let text = l().status_text().unwrap();
        assert!(text.contains("no spend recorded"), "{text}");
    }

    #[test]
    fn a_reservation_survives_reopening_the_database() {
        let dir = std::env::temp_dir().join(format!(
            "stoke-ledger-test-{}",
            std::process::id()
        ));
        let path = dir.join("ledger.db");
        let _ = std::fs::remove_dir_all(&dir);
        {
            let ledger = Ledger::open(&path).unwrap();
            ledger.reserve("k1", 0.10).unwrap();
        }
        {
            // "Restart": a fresh Ledger over the same file.
            let ledger = Ledger::open_for_reconcile(&path).unwrap();
            assert_eq!(ledger.held("k1").unwrap(), 0.10);
            // Reconciliation charges it and clears the hold.
            let charged = ledger.operator_reconcile("k1").unwrap();
            assert_eq!(charged, 0.10);
            assert_eq!(ledger.spend("k1").unwrap(), 0.10);
            assert_eq!(ledger.held("k1").unwrap(), 0.0);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unusable_ledger_path_fails_closed() {
        // A path whose parent is a FILE cannot host the DB — open must Err,
        // which the gateway turns into a refusal before any provider call.
        let bogus = std::env::temp_dir().join("stoke-ledger-test-bogus");
        std::fs::write(&bogus, b"not a directory").unwrap();
        let path = bogus.join("nested").join("ledger.db");
        assert!(Ledger::open(&path).is_err());
        let _ = std::fs::remove_file(&bogus);
    }

    #[test]
    fn raw_secrets_never_enter_the_database() {
        let ledger = l();
        ledger.reserve("anything", 0.01).unwrap();
        // The only rows are keyed by caller-provided key_id (a hash upstream);
        // no ledger API even accepts a "secret" concept. Assert no table
        // column can hold one by checking the schema is id-keyed only.
        let conn = ledger.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .unwrap();
        let mut names = Vec::new();
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
        for r in rows {
            names.push(r.unwrap());
        }
        assert!(names.contains(&"spend".to_string()));
        assert!(!names.iter().any(|n| n.contains("secret")));
    }

    #[test]
    fn charge_and_release_converts_the_hold_exactly_once() {
        let ledger = l();
        ledger.reserve("k", 0.30).unwrap();
        ledger.charge_and_release("k", 0.30).unwrap();
        assert_eq!(ledger.spend("k").unwrap(), 0.30);
        assert_eq!(ledger.held("k").unwrap(), 0.0);
        // A second charge with no hold still records spend.
        ledger.charge_and_release("k", 0.05).unwrap();
        assert_eq!(ledger.spend("k").unwrap(), 0.35);
        assert_eq!(ledger.held("k").unwrap(), 0.0);
    }

    #[test]
    fn release_gives_back_the_hold_without_spend() {
        let ledger = l();
        ledger.reserve("k", 0.20).unwrap();
        ledger.release("k", 0.20).unwrap();
        assert_eq!(ledger.held("k").unwrap(), 0.0);
        assert_eq!(ledger.spend("k").unwrap(), 0.0);
    }

    #[test]
    fn rate_window_and_loop_blocks_are_durable_rows() {
        let ledger = l();
        assert_eq!(ledger.record_rate_hit("k").unwrap(), 1);
        assert_eq!(ledger.record_rate_hit("k").unwrap(), 2);
        // Block and observe; expiry prunes on read.
        ledger.set_loop_block("k", unix_now() - 1).unwrap();
        assert!(ledger.loop_blocked_until("k").unwrap().is_none());
        ledger.set_loop_block("k", unix_now() + 60).unwrap();
        assert!(ledger.loop_blocked_until("k").unwrap().is_some());
    }

    #[test]
    fn durable_key_id_is_stable_across_reopen_and_compatible_with_existing_rows() {
        let dir = std::env::temp_dir().join(format!(
            "stoke-ledger-salt-{}",
            std::process::id()
        ));
        let path = dir.join("ledger.db");
        let _ = std::fs::remove_dir_all(&dir);
        let ledger = Ledger::open(&path).unwrap();
        let key = "fixture-key";
        let old_id = hex::encode(Sha256::digest(
            [ledger.install_salt.as_slice(), key.as_bytes()].concat(),
        ));
        assert_eq!(ledger.key_id(key), old_id);
        assert_ne!(ledger.key_id(key), ledger.key_id("other-fixture-key"));
        let other_installation = l();
        assert_ne!(ledger.key_id(key), other_installation.key_id(key));
        ledger.reserve(&old_id, 0.25).unwrap();
        assert!(ledger.status_text().unwrap().contains(&old_id));
        drop(ledger);
        let reopened = Ledger::open(&path).unwrap();
        assert_eq!(reopened.key_id(key), old_id);
        assert_eq!(reopened.held(&reopened.key_id(key)).unwrap(), 0.25);
        drop(reopened);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_ledger_with_missing_or_invalid_salt_cannot_open() {
        let dir = std::env::temp_dir().join(format!("stoke-ledger-bad-salt-{}", std::process::id()));
        let path = dir.join("ledger.db");
        let _ = std::fs::remove_dir_all(&dir);
        for change in [
            "DELETE FROM install_salt",
            "DROP TABLE install_salt",
            "UPDATE install_salt SET salt = X'00'",
            "UPDATE install_salt SET salt = 'not a blob'",
        ] {
            let ledger = Ledger::open(&path).unwrap();
            ledger.reserve("k", 0.25).unwrap();
            drop(ledger);
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(change).unwrap();
            drop(conn);

            assert!(Ledger::open(&path).is_err(), "opened after {change}");
            let conn = Connection::open(&path).unwrap();
            let held: f64 = conn
                .query_row("SELECT SUM(amount_usd) FROM reservations", [], |r| r.get(0))
                .unwrap();
            assert_eq!(held, 0.25);
            drop(conn);
            std::fs::remove_file(&path).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_empty_database_is_not_a_new_ledger() {
        let dir = std::env::temp_dir().join(format!("stoke-ledger-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ledger.db");
        File::create(&path).unwrap();
        assert!(Ledger::open(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_requires_exclusive_ledger_access() {
        let dir = std::env::temp_dir().join(format!("stoke-ledger-exclusive-{}", std::process::id()));
        let path = dir.join("ledger.db");
        let _ = std::fs::remove_dir_all(&dir);
        let gateway = Ledger::open(&path).unwrap();
        let second_gateway = Ledger::open(&path).unwrap();
        gateway.reserve("k", 0.25).unwrap();
        assert!(gateway.operator_reconcile("k").is_err());
        assert!(matches!(Ledger::open_for_reconcile(&path), Err(e) if e.contains("in use")));
        #[cfg(unix)]
        {
            let alias = dir.join("ledger-alias.db");
            std::os::unix::fs::symlink(&path, &alias).unwrap();
            assert!(matches!(Ledger::open_for_reconcile(&alias), Err(e) if e.contains("in use")));
        }
        assert_eq!(gateway.held("k").unwrap(), 0.25);
        assert_eq!(gateway.spend("k").unwrap(), 0.0);
        drop(gateway);
        assert!(Ledger::open_for_reconcile(&path).is_err());
        drop(second_gateway);
        let offline = Ledger::open_for_reconcile(&path).unwrap();
        assert!(matches!(Ledger::open(&path), Err(e) if e.contains("reconciliation in progress")));
        assert_eq!(offline.operator_reconcile("k").unwrap(), 0.25);
        assert_eq!(offline.operator_reconcile("k").unwrap(), 0.0);
        drop(offline);
        let gateway = Ledger::open(&path).unwrap();
        assert_eq!(gateway.held("k").unwrap(), 0.0);
        assert_eq!(gateway.spend("k").unwrap(), 0.25);
        drop(gateway);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_reserves_cannot_lose_a_row() {
        use std::sync::Arc;
        use std::sync::Barrier;
        let ledger = std::sync::Arc::new(l());
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let ledger = std::sync::Arc::clone(&ledger);
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                ledger.reserve("k", 0.01).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let held = ledger.held("k").unwrap();
        assert!((held - 0.08).abs() < 1e-9, "expected 8 holds of 0.01, got {held}");
    }

    #[test]
    fn durable_reserve_if_fits_is_atomic_across_connections() {
        use std::sync::{Arc, Barrier};
        let dir = std::env::temp_dir().join(format!(
            "stoke-ledger-atomic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("ledger.db");
        let first = Arc::new(Ledger::open(&path).unwrap());
        let second = Arc::new(Ledger::open(&path).unwrap());
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for ledger in [first, second] {
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                ledger.reserve_if_fits("k", 0.06, 0.10).unwrap()
            }));
        }
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_some()).count(), 1);
        let ledger = Ledger::open(&path).unwrap();
        assert!(ledger.held("k").unwrap() <= 0.10);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exact_settlement_is_out_of_order_and_preserves_other_holds() {
        let ledger = l();
        let first = ledger.reserve_if_fits("k", 0.40, 1.0).unwrap().unwrap();
        let second = ledger.reserve_if_fits("k", 0.30, 1.0).unwrap().unwrap();

        ledger.record_spend("k", 0.10, false).unwrap();
        assert_eq!(ledger.held("k").unwrap(), 0.70);

        ledger.settle_reservation(second, 0.50, true).unwrap();
        assert_eq!(ledger.spend("k").unwrap(), 0.60);
        assert_eq!(ledger.held("k").unwrap(), 0.40);
        assert_eq!(ledger.list_spend().unwrap()[0].estimated_usd, 0.50);

        ledger.settle_reservation(first, 0.20, false).unwrap();
        assert_eq!(ledger.spend("k").unwrap(), 0.80);
        assert_eq!(ledger.held("k").unwrap(), 0.0);
    }

    #[test]
    fn failed_settlement_keeps_existing_holds() {
        let ledger = l();
        let first = ledger.reserve_if_fits("k", 0.40, 1.0).unwrap().unwrap();
        let second = ledger.reserve_if_fits("k", 0.30, 1.0).unwrap().unwrap();

        assert!(ledger.settle_reservation(i64::MAX, 0.20, false).is_err());
        assert_eq!(ledger.held("k").unwrap(), 0.70);
        ledger.cancel_reservation(first).unwrap();
        ledger.cancel_reservation(second).unwrap();
        assert_eq!(ledger.held("k").unwrap(), 0.0);
    }

    #[test]
    fn plain_spend_does_not_consume_unrelated_holds() {
        let ledger = l();
        let _first = ledger.reserve_if_fits("k", 0.40, 1.0).unwrap().unwrap();
        let _second = ledger.reserve_if_fits("k", 0.30, 1.0).unwrap().unwrap();
        ledger.record_spend("k", 0.10, false).unwrap();
        assert_eq!(ledger.spend("k").unwrap(), 0.10);
        assert_eq!(ledger.held("k").unwrap(), 0.70);
    }

    #[test]
    fn audio_request_rows_round_trip_and_sum_seconds_per_key_and_app() {
        let ledger = l();
        let row = |key: &str, app: Option<&str>, secs: Option<f64>| AudioRequestRow {
            request_id: "req_x".into(),
            app: app.map(str::to_string),
            key_id: key.into(),
            route: "audio.transcriptions".into(),
            model: Some("m".into()),
            provider: Some("p".into()),
            status: "ok".into(),
            http_status: 200,
            input_tokens: Some(10),
            output_tokens: Some(2),
            audio_seconds: secs,
            bytes_in: 1234,
            mime: Some("audio/ogg".into()),
            cost_usd: 0.25,
            latency_ms: 7,
            ..Default::default()
        };
        ledger.record_audio_request(&row("k1", Some("zoe"), Some(30.0))).unwrap();
        ledger.record_audio_request(&row("k2", Some("zoe"), Some(12.5))).unwrap();
        ledger.record_audio_request(&row("k1", None, None)).unwrap();
        assert_eq!(ledger.audio_request_count().unwrap(), 3);
        assert_eq!(ledger.audio_requests().unwrap()[0], row("k1", Some("zoe"), Some(30.0)));
        assert_eq!(ledger.audio_seconds_since(Some("k1"), None, 0).unwrap(), 30.0);
        assert_eq!(ledger.audio_seconds_since(None, Some("zoe"), 0).unwrap(), 42.5);
        assert_eq!(ledger.audio_seconds_since(None, Some("zoe"), unix_now() + 60).unwrap(), 0.0);
        // Metadata-only schema: no column could carry audio or transcript text.
        let conn = ledger.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT name FROM pragma_table_info('audio_requests')").unwrap();
        let columns: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for forbidden in ["text", "transcript", "prompt", "input", "body", "audio", "content", "key"] {
            assert!(!columns.iter().any(|c| c == forbidden), "{forbidden} column present: {columns:?}");
        }
    }

    #[test]
    fn reset_period_zeroes_only_the_named_key() {
        let ledger = l();
        ledger.charge_and_release("a", 0.50).unwrap();
        ledger.charge_and_release("b", 0.50).unwrap();
        ledger.reset_period("a").unwrap();
        assert_eq!(ledger.spend("a").unwrap(), 0.0);
        assert_eq!(ledger.spend("b").unwrap(), 0.50);
    }
}
