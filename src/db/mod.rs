//! Storage layer for evmhot.
//!
//! `Db` is a thin enum-dispatch facade (decision D1 from the Postgres-migration
//! eng review: enum over trait object — zero public-signature changes,
//! compiler-checked exhaustiveness) over two interchangeable backends:
//!
//! - [`sqlite`]: the original `rusqlite`-backed implementation (single-writer
//!   actor, priority lanes, WAL checkpoint logic). This is the rollback path
//!   and stays completely unexercised-but-present after a Postgres cutover.
//! - [`postgres`]: a `postgres` + `r2d2_postgres` backed implementation with
//!   no writer actor — Postgres handles concurrent writers natively via
//!   MVCC/row locking, which is the whole point of this migration (SQLite's
//!   WAL mode over a network filesystem has multi-second per-commit lock latency; Postgres
//!   does not).
//!
//! Every public method on `Db` is a two-armed `match` that delegates to
//! whichever backend was selected by [`is_postgres_url`] at construction
//! time, based on the `DATABASE_URL` scheme. Call sites elsewhere in the
//! crate (`lib.rs`, `monitor.rs`, `sweeper.rs`, `webhook.rs`, `api.rs`) are
//! completely unaware of which backend is live.
mod cctp;
mod postgres;
mod sqlite;

pub use cctp::{
    AttestationRecord, BurnRecord, CctpParams, CctpPart, CommittedDeposit, DepositRoute,
    MintRecord, NewCctpPart, NewRelayIntent, PartState, RelayIntent, Route, RouteChange, RouteFix,
    SenderVerdict,
};

use anyhow::Result;
use std::time::Duration;

pub use sqlite::{apply_pragmas_for_import, migrations, normalize_db_path, WriterConfig};

/// r2d2's own default read-pool size, kept as the `Db::new` default so
/// existing callers (in particular the SQLite test suite's direct `Db::new`
/// call sites) keep their current behavior.
const DEFAULT_READ_POOL_MAX_SIZE: u32 = 10;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DepositQueueCounts {
    pub native_detected: u64,
    pub native_failed: u64,
    /// Native deposits an operator must look at (`needs_review`).
    pub native_needs_review: u64,
    pub erc20_detected: u64,
    pub erc20_failed: u64,
    /// Token deposits an operator must look at (`needs_review`).
    pub erc20_needs_review: u64,
    /// Token deposits burned over CCTP and waiting for their mints
    /// (`burned`, amendment 0008 A2).
    pub erc20_burned: u64,
}

impl DepositQueueCounts {
    pub fn has_pending(&self) -> bool {
        self.native_detected > 0
            || self.native_failed > 0
            || self.native_needs_review > 0
            || self.erc20_detected > 0
            || self.erc20_failed > 0
            || self.erc20_needs_review > 0
            || self.erc20_burned > 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebhookDeliveryRecord {
    pub id: String,
    pub event: String,
    pub registration_id: String,
    pub webhook_url: String,
    pub payload: String,
    pub status: String,
    pub attempt_count: u64,
    pub last_http_status: Option<u16>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Erc20Deposit {
    pub key: String,
    pub account_id: String,
    pub amount: String,
    pub token_address: String,
    pub token_symbol: String,
    /// Sender of the inbound transfer (REQ-WH-9). `None` for rows recorded
    /// before the sender was stored.
    pub from_address: Option<String>,
}

/// A native deposit to record, with its sender (REQ-WH-9).
#[derive(Clone, Debug)]
pub struct NewNativeDeposit {
    pub chain: String,
    pub tx_hash: String,
    pub account_id: String,
    pub amount: String,
    pub from_address: Option<String>,
}

/// A token deposit to record, with its sender (REQ-WH-9).
#[derive(Clone, Debug)]
pub struct NewErc20Deposit {
    pub chain: String,
    pub tx_hash: String,
    pub log_index: u64,
    pub account_id: String,
    pub amount: String,
    pub token_address: String,
    pub token_symbol: String,
    pub from_address: Option<String>,
    /// The transfer's block (amendment 0010 A5); `None` when unknown.
    pub block_number: Option<u64>,
    pub block_hash: Option<String>,
}

/// A token deposit as listed to a held client (`REQ-CL-7`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientDepositRow {
    /// Insertion order: `seq` on Postgres, `rowid` on SQLite.
    pub seq: i64,
    pub chain: String,
    pub tx_hash: String,
    pub log_index: u64,
    pub account_id: String,
    pub address: String,
    pub amount: String,
    pub token_address: String,
    pub token_symbol: String,
    pub token_decimals: Option<u8>,
    pub status: String,
    pub review_kind: Option<String>,
    pub from_address: Option<String>,
    pub block_number: Option<u64>,
    pub block_hash: Option<String>,
    /// The deposit's release, if any (amendment 0010 A6).
    pub release: Option<Release>,
}

/// A held client's commanded sweep of one deposit (amendment 0010 A6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub client: String,
    pub operation_id: String,
    pub chain: String,
    /// `{tx_hash}:{log_index}`.
    pub deposit_key: String,
    pub registration_id: String,
    /// Lowercased `0x` address.
    pub to_address: String,
    pub amount: String,
    /// Unix seconds.
    pub requested_at: i64,
}

impl Release {
    /// Whether another request is the same operation: everything the client
    /// sent, compared field by field (`REQ-CL-8`).
    pub fn same_request(&self, other: &Release) -> bool {
        self.client == other.client
            && self.operation_id == other.operation_id
            && self.chain == other.chain
            && self.deposit_key == other.deposit_key
            && self.registration_id == other.registration_id
            && self.to_address == other.to_address
            && self.amount == other.amount
    }
}

/// What a release request is checked against (`REQ-CL-8`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepositBrief {
    pub account_id: String,
    pub amount: String,
    pub token_address: String,
    pub status: String,
    pub from_address: Option<String>,
}

/// What recording a release did (`REQ-CL-8`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleaseInsert {
    Inserted,
    /// The client already used this `operation_id`: the stored release.
    OperationExists(Release),
    /// The deposit already has a release under another `operation_id`.
    DepositReleased,
    /// The deposit is no longer `detected`.
    NotHeld,
}

/// One outbox row (`webhook_deliveries`), written in the same transaction as
/// the state change it reports (REQ-WH-7).
#[derive(Clone, Debug)]
pub struct OutboxEntry {
    pub id: String,
    pub event: String,
    pub registration_id: String,
    pub webhook_url: String,
    pub payload: String,
}

/// The sweep coordinate (REQ-SW-10): where the `Transfer` into the target sits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SweepRecord {
    pub sweep_tx_hash: String,
    pub sweep_block_number: u64,
    pub sweep_block_hash: String,
    /// Block-level log index of the `Transfer` into the target, from the receipt.
    pub sweep_log_index: u64,
    pub sweep_amount: String,
    /// The address the `Transfer` went to. `None` for sweeps recorded before
    /// the target was stored.
    pub sweep_target: Option<String>,
}

/// One signed transaction of an intent.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IntentTx {
    pub hash: String,
    /// `0x` hex of the signed bytes.
    pub raw: String,
    /// Fees as decimal strings (they exceed what JSON numbers carry).
    pub max_fee: String,
    pub max_priority: String,
}

/// What a native sweep settles: a deposit and its outbox row.
#[derive(Clone, Debug)]
pub struct NativeSettlement {
    pub tx_hash: String,
    pub outbox: Option<OutboxEntry>,
}

/// What is stored before a sweep part is signed.
#[derive(Clone, Debug)]
pub struct NewSweepIntent {
    pub chain: String,
    pub account_id: String,
    /// The deposit address: nonces are per address, so is the one-open-intent rule.
    pub address: String,
    pub token_address: String,
    pub group_key: String,
    pub keys: Vec<String>,
    pub part_index: u64,
    pub amount: String,
    pub target: String,
}

/// A sweep part that is about to be, or has been, sent. Persisted before the
/// transaction is signed so a part that lands unrecorded is found again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SweepIntent {
    pub id: i64,
    pub account_id: String,
    pub address: String,
    /// Every transaction signed for this intent's nonce, oldest first (a
    /// repricing signs another at the same nonce).
    pub txs: Vec<IntentTx>,
    /// Block at which the nonce was first seen used with no receipt of ours
    /// (0: not seen).
    pub gone_block: u64,
    pub token_address: String,
    pub group_key: String,
    pub keys: Vec<String>,
    pub part_index: u64,
    pub amount: String,
    pub target: String,
    pub tx_hash: Option<String>,
    /// Nonce the sweep was signed with. `None` until it is signed.
    pub nonce: Option<u64>,
    /// Hex of the signed raw transaction, kept so it can be rebroadcast.
    pub raw_tx: Option<String>,
    pub passes: u64,
    /// The intent had been given up on (review, watched, or closed by an
    /// operator): settling it releases its deposits instead of finishing a group.
    pub reviewed: bool,
}

/// A token deposit to mark swept, with the `deposit_swept` outbox row that
/// goes with it (none when the registration has no webhook URL).
#[derive(Clone, Debug)]
pub struct Erc20Settlement {
    pub key: String,
    pub outbox: Option<OutboxEntry>,
    /// The same event for the target's `notify_url`, written in the same
    /// transaction under its own outbox key.
    pub notify: Option<OutboxEntry>,
}

/// Typed errors for the write-queue fast paths, so HTTP layers can map
/// queue-full / timeout conditions to 503s instead of generic 500s.
///
/// Shared by both backends. Message text is deliberately backend-neutral
/// (decision D7 from the Postgres-migration eng review) — the SQLite arm
/// still means "the interactive writer-actor lane is full/timed out", and
/// the Postgres arm means "the r2d2 connection pool is exhausted/timed out
/// acquiring a connection" — so an incident responder reading logs on the
/// Postgres path is never pointed at writer-actor code that isn't running.
#[derive(Debug, thiserror::Error)]
pub enum WriteQueueError {
    /// The write path is at capacity; the caller should fail fast (HTTP 503)
    /// and let the client retry.
    #[error("database write capacity exhausted")]
    QueueFull,
    /// The write was submitted but no result arrived within the configured
    /// timeout. The command may still execute later (at-least-once); all
    /// interactive writes are idempotent, so a retry is safe.
    #[error("database write timed out after {0:?} (write may still complete)")]
    Timeout(Duration),
    /// The storage backend is not accepting writes (SQLite: the dedicated
    /// writer thread died; Postgres: unrecoverable pool/connection failure).
    /// In production this precedes a process abort; only reads can still be
    /// served.
    #[error("database writer is not running")]
    WriterGone,
}

fn is_postgres_url(database_url: &str) -> bool {
    database_url.starts_with("postgres://") || database_url.starts_with("postgresql://")
}

enum DbInner {
    Sqlite(sqlite::Db),
    Postgres(postgres::PostgresBackend),
}

/// `Db` clones are cheap regardless of backend: the whole enum lives behind
/// one `Arc`, so `Clone` is just an atomic refcount bump (matches the
/// pre-migration `Db`, whose own fields were already `Arc`-backed
/// internally).
#[derive(Clone)]
pub struct Db {
    inner: std::sync::Arc<DbInner>,
}

impl Db {
    pub fn new(database_url: &str) -> Result<Self> {
        Self::with_pool_size(database_url, DEFAULT_READ_POOL_MAX_SIZE)
    }

    /// `max_size` only governs the SQLite arm's read pool (`DB_READ_POOL_SIZE`);
    /// the Postgres arm sizes its single pool from `DB_POOL_SIZE` instead
    /// (decision D9 from eng review), since there is no separate read/write
    /// split once the writer-actor is gone.
    pub fn with_pool_size(database_url: &str, max_size: u32) -> Result<Self> {
        let inner = if is_postgres_url(database_url) {
            DbInner::Postgres(postgres::PostgresBackend::connect(database_url)?)
        } else {
            DbInner::Sqlite(sqlite::Db::with_pool_size(database_url, max_size)?)
        };
        Ok(Self {
            inner: std::sync::Arc::new(inner),
        })
    }

    /// False once the storage backend can no longer accept writes (SQLite:
    /// dedicated writer thread died; Postgres: `SELECT 1` through the pool
    /// failed/timed out — decision D3 from eng review).
    pub fn writer_healthy(&self) -> bool {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.writer_healthy(),
            DbInner::Postgres(p) => p.writer_healthy(),
        }
    }

    /// Runs a `Db` operation on Tokio's blocking thread pool. Every `Db`
    /// method (either backend) is synchronous, so calling them directly from
    /// an async fn risks stalling a Tokio worker thread. `Db` is a cheap
    /// `Clone` (an `Arc`), so this just moves a clone onto `spawn_blocking`.
    pub async fn blocking<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Db) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let db = self.clone();
        tokio::task::spawn_blocking(move || f(&db))
            .await
            .map_err(|e| anyhow::anyhow!("Db blocking task panicked or was cancelled: {e}"))?
    }

    #[allow(dead_code)]
    pub fn get_next_derivation_index(&self) -> Result<u32> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_next_derivation_index(),
            DbInner::Postgres(p) => p.get_next_derivation_index(),
        }
    }

    pub fn register_account(
        &self,
        id: &str,
        index: u32,
        address: &str,
        webhook_url: &str,
    ) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.register_account(id, index, address, webhook_url),
            DbInner::Postgres(p) => p.register_account(id, index, address, webhook_url),
        }
    }

    pub fn register_account_auto(
        &self,
        id: &str,
        webhook_url: &str,
        derive_address: impl Fn(u32) -> Result<String> + Send + 'static,
    ) -> Result<(u32, String, bool)> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.register_account_auto(id, webhook_url, derive_address),
            DbInner::Postgres(p) => p.register_account_auto(id, webhook_url, derive_address),
        }
    }

    pub fn get_registration_id_by_address(&self, address: &str) -> Result<Option<String>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_registration_id_by_address(address),
            DbInner::Postgres(p) => p.get_registration_id_by_address(address),
        }
    }

    pub fn get_account_by_address(&self, address: &str) -> Result<Option<String>> {
        self.get_registration_id_by_address(address)
    }

    pub fn get_account_by_id(&self, id: &str) -> Result<Option<(u32, String, String)>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_account_by_id(id),
            DbInner::Postgres(p) => p.get_account_by_id(id),
        }
    }

    /// `REQ-CL-8`: records a release in one transaction, refusing a reused
    /// `operation_id`, a second release of the deposit, and a deposit that is
    /// not `detected`.
    pub fn insert_release(&self, release: &Release) -> Result<ReleaseInsert> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.insert_release(release),
            DbInner::Postgres(p) => p.insert_release(release),
        }
    }

    /// A client's release by its `operation_id` (`REQ-CL-8`).
    pub fn get_release_by_operation(
        &self,
        client: &str,
        operation_id: &str,
    ) -> Result<Option<Release>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_release_by_operation(client, operation_id),
            DbInner::Postgres(p) => p.get_release_by_operation(client, operation_id),
        }
    }

    /// The fields of a token deposit a release is checked against.
    pub fn get_erc20_deposit_brief(
        &self,
        chain: &str,
        local_key: &str,
    ) -> Result<Option<DepositBrief>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_erc20_deposit_brief(chain, local_key),
            DbInner::Postgres(p) => p.get_erc20_deposit_brief(chain, local_key),
        }
    }

    /// The release of a deposit, if any (`REQ-CL-9`).
    pub fn get_release(&self, chain: &str, local_key: &str) -> Result<Option<Release>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_release(chain, local_key),
            DbInner::Postgres(p) => p.get_release(chain, local_key),
        }
    }

    /// Every registration as `(id, webhook_url)` (amendment 0010).
    pub fn list_registration_urls(&self) -> Result<Vec<(String, String)>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.list_registration_urls(),
            DbInner::Postgres(p) => p.list_registration_urls(),
        }
    }

    /// `REQ-CL-7`: a held client's token deposits, in insertion order.
    pub fn client_erc20_deposits(
        &self,
        account_ids: &[String],
        statuses: &[&str],
        released: Option<bool>,
        after: i64,
        limit: u32,
    ) -> Result<Vec<ClientDepositRow>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => {
                s.client_erc20_deposits(account_ids, statuses, released, after, limit)
            }
            DbInner::Postgres(p) => {
                p.client_erc20_deposits(account_ids, statuses, released, after, limit)
            }
        }
    }

    /// Every registration as `(id, derivation_index, address)`, in derivation
    /// order. Used by the offline gap scan.
    pub fn list_registrations(&self) -> Result<Vec<(String, u32, String)>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.list_registrations(),
            DbInner::Postgres(p) => p.list_registrations(),
        }
    }

    pub fn get_webhook_url(&self, account_id: &str) -> Result<Option<String>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_webhook_url(account_id),
            DbInner::Postgres(p) => p.get_webhook_url(account_id),
        }
    }

    pub fn record_deposit(
        &self,
        chain: &str,
        tx_hash: &str,
        account_id: &str,
        amount: &str,
    ) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.record_deposit(chain, tx_hash, account_id, amount),
            DbInner::Postgres(p) => p.record_deposit(chain, tx_hash, account_id, amount),
        }
    }

    pub fn mark_deposit_swept(&self, chain: &str, tx_hash: &str) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.mark_deposit_swept(chain, tx_hash),
            DbInner::Postgres(p) => p.mark_deposit_swept(chain, tx_hash),
        }
    }

    pub fn mark_deposit_failed(&self, chain: &str, tx_hash: &str) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.mark_deposit_failed(chain, tx_hash),
            DbInner::Postgres(p) => p.mark_deposit_failed(chain, tx_hash),
        }
    }

    pub fn get_detected_deposits(&self, chain: &str) -> Result<Vec<(String, String, String)>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_detected_deposits(chain),
            DbInner::Postgres(p) => p.get_detected_deposits(chain),
        }
    }

    pub fn get_last_processed_block(&self, chain: &str) -> Result<u64> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_last_processed_block(chain),
            DbInner::Postgres(p) => p.get_last_processed_block(chain),
        }
    }

    pub fn set_last_processed_block(&self, chain: &str, block: u64) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.set_last_processed_block(chain, block),
            DbInner::Postgres(p) => p.set_last_processed_block(chain, block),
        }
    }

    pub fn set_last_processed_block_priority(&self, chain: &str, block: u64) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.set_last_processed_block_priority(chain, block),
            DbInner::Postgres(p) => p.set_last_processed_block_priority(chain, block),
        }
    }

    pub fn store_token_metadata(
        &self,
        chain: &str,
        address: &str,
        symbol: &str,
        decimals: u8,
        name: &str,
    ) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.store_token_metadata(chain, address, symbol, decimals, name),
            DbInner::Postgres(p) => p.store_token_metadata(chain, address, symbol, decimals, name),
        }
    }

    pub fn get_token_metadata(
        &self,
        chain: &str,
        address: &str,
    ) -> Result<Option<(String, u8, String)>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_token_metadata(chain, address),
            DbInner::Postgres(p) => p.get_token_metadata(chain, address),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_erc20_deposit(
        &self,
        chain: &str,
        tx_hash: &str,
        log_index: u64,
        account_id: &str,
        amount: &str,
        token_address: &str,
        token_symbol: &str,
    ) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.record_erc20_deposit(
                chain,
                tx_hash,
                log_index,
                account_id,
                amount,
                token_address,
                token_symbol,
            ),
            DbInner::Postgres(p) => p.record_erc20_deposit(
                chain,
                tx_hash,
                log_index,
                account_id,
                amount,
                token_address,
                token_symbol,
            ),
        }
    }

    pub fn get_detected_erc20_deposits(&self, chain: &str) -> Result<Vec<Erc20Deposit>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_detected_erc20_deposits(chain),
            DbInner::Postgres(p) => p.get_detected_erc20_deposits(chain),
        }
    }

    /// Refuses a `burned` deposit (an error; nothing is written): only its
    /// mints settle it (`settle_minted_cctp_deposit`).
    pub fn mark_erc20_deposit_swept(&self, chain: &str, local_key: &str) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.mark_erc20_deposit_swept(chain, local_key),
            DbInner::Postgres(p) => p.mark_erc20_deposit_swept(chain, local_key),
        }
    }

    pub fn mark_erc20_deposits_swept_for_account_token(
        &self,
        chain: &str,
        account_id: &str,
        token_address: &str,
    ) -> Result<Vec<(String, String)>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => {
                s.mark_erc20_deposits_swept_for_account_token(chain, account_id, token_address)
            }
            DbInner::Postgres(p) => {
                p.mark_erc20_deposits_swept_for_account_token(chain, account_id, token_address)
            }
        }
    }

    pub fn increment_zero_balance_count(&self, chain: &str, local_key: &str) -> Result<u64> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.increment_zero_balance_count(chain, local_key),
            DbInner::Postgres(p) => p.increment_zero_balance_count(chain, local_key),
        }
    }

    #[allow(dead_code)]
    pub fn set_sweep_tx_hash(&self, chain: &str, local_key: &str, tx_hash: &str) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.set_sweep_tx_hash(chain, local_key, tx_hash),
            DbInner::Postgres(p) => p.set_sweep_tx_hash(chain, local_key, tx_hash),
        }
    }

    pub fn set_sweep_tx_hash_for_keys(
        &self,
        chain: &str,
        local_keys: &[String],
        tx_hash: &str,
    ) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.set_sweep_tx_hash_for_keys(chain, local_keys, tx_hash),
            DbInner::Postgres(p) => p.set_sweep_tx_hash_for_keys(chain, local_keys, tx_hash),
        }
    }

    #[allow(dead_code)]
    pub fn get_sweep_meta(&self, chain: &str, local_key: &str) -> Result<Option<(String, u64)>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_sweep_meta(chain, local_key),
            DbInner::Postgres(p) => p.get_sweep_meta(chain, local_key),
        }
    }

    pub fn increment_sweep_failure_count(&self, chain: &str, local_key: &str) -> Result<u64> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.increment_sweep_failure_count(chain, local_key),
            DbInner::Postgres(p) => p.increment_sweep_failure_count(chain, local_key),
        }
    }

    /// Refuses a `burned` deposit (an error; nothing is written): only its
    /// mints settle it (`settle_minted_cctp_deposit`).
    pub fn mark_erc20_deposit_failed(&self, chain: &str, local_key: &str) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.mark_erc20_deposit_failed(chain, local_key),
            DbInner::Postgres(p) => p.mark_erc20_deposit_failed(chain, local_key),
        }
    }

    pub fn mark_erc20_deposits_failed_for_account_token(
        &self,
        chain: &str,
        account_id: &str,
        token_address: &str,
    ) -> Result<Vec<String>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => {
                s.mark_erc20_deposits_failed_for_account_token(chain, account_id, token_address)
            }
            DbInner::Postgres(p) => {
                p.mark_erc20_deposits_failed_for_account_token(chain, account_id, token_address)
            }
        }
    }

    pub fn deposit_queue_counts(&self, chain: &str) -> Result<DepositQueueCounts> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.deposit_queue_counts(chain),
            DbInner::Postgres(p) => p.deposit_queue_counts(chain),
        }
    }

    pub fn retry_native_deposit(&self, chain: &str, tx_hash: &str) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.retry_native_deposit(chain, tx_hash),
            DbInner::Postgres(p) => p.retry_native_deposit(chain, tx_hash),
        }
    }

    pub fn retry_erc20_deposit(&self, chain: &str, tx_hash: &str, log_index: u64) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.retry_erc20_deposit(chain, tx_hash, log_index),
            DbInner::Postgres(p) => p.retry_erc20_deposit(chain, tx_hash, log_index),
        }
    }

    pub fn get_sweep_failure_count(&self, chain: &str, local_key: &str) -> Result<u64> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_sweep_failure_count(chain, local_key),
            DbInner::Postgres(p) => p.get_sweep_failure_count(chain, local_key),
        }
    }

    /// Records a native deposit and, when it is new, its `deposit_detected`
    /// outbox row, in one transaction (REQ-WH-7). Returns whether it was new.
    pub fn record_native_deposit_atomic(
        &self,
        deposit: &NewNativeDeposit,
        outbox: Option<&OutboxEntry>,
    ) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.record_native_deposit_atomic(deposit, outbox),
            DbInner::Postgres(p) => p.record_native_deposit_atomic(deposit, outbox),
        }
    }

    /// Records a token deposit and, when it is new, its `deposit_detected`
    /// outbox row, in one transaction (REQ-WH-7). Returns whether it was new.
    pub fn record_erc20_deposit_atomic(
        &self,
        deposit: &NewErc20Deposit,
        outbox: Option<&OutboxEntry>,
    ) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.record_erc20_deposit_atomic(deposit, outbox),
            DbInner::Postgres(p) => p.record_erc20_deposit_atomic(deposit, outbox),
        }
    }

    /// Marks a native deposit swept and enqueues its `deposit_swept` row in one
    /// transaction (REQ-WH-7). Returns whether an outbox row was written.
    pub fn complete_native_sweep(
        &self,
        chain: &str,
        tx_hash: &str,
        outbox: Option<&OutboxEntry>,
    ) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.complete_native_sweep(chain, tx_hash, outbox),
            DbInner::Postgres(p) => p.complete_native_sweep(chain, tx_hash, outbox),
        }
    }

    /// Marks token deposits swept and enqueues their `deposit_swept` rows in
    /// one transaction (REQ-WH-7). Returns how many outbox rows were written.
    /// A `burned` deposit is refused (only `settle_minted_cctp_deposit` settles one).
    pub fn complete_erc20_sweep(
        &self,
        chain: &str,
        settlements: &[Erc20Settlement],
    ) -> Result<usize> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.complete_erc20_sweep(chain, settlements),
            DbInner::Postgres(p) => p.complete_erc20_sweep(chain, settlements),
        }
    }

    /// Stores one sweep against each of the given deposit keys (REQ-SW-10).
    /// Idempotent per `(deposit, sweep tx, log index)`.
    pub fn record_sweep(&self, chain: &str, keys: &[String], record: &SweepRecord) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.record_sweep(chain, keys, record),
            DbInner::Postgres(p) => p.record_sweep(chain, keys, record),
        }
    }

    /// The sweeps recorded against a deposit, oldest first.
    pub fn get_sweeps(&self, chain: &str, local_key: &str) -> Result<Vec<SweepRecord>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_sweeps(chain, local_key),
            DbInner::Postgres(p) => p.get_sweeps(chain, local_key),
        }
    }

    /// Persists a pending sweep intent before the transaction is signed.
    pub fn create_sweep_intent(&self, new: &NewSweepIntent) -> Result<i64> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.create_sweep_intent(new),
            DbInner::Postgres(p) => p.create_sweep_intent(new),
        }
    }

    /// Every pending intent on the chain, whatever its deposits' status.
    pub fn all_pending_sweep_intents(&self, chain: &str) -> Result<Vec<SweepIntent>> {
        self.sweep_intents_in_state(chain, "pending")
    }

    /// State and newest transaction hash of every intent (any state) that
    /// touches any of the keys, oldest first.
    pub fn sweep_intent_history_for_keys(
        &self,
        chain: &str,
        keys: &[String],
    ) -> Result<Vec<(String, Option<String>)>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.sweep_intent_history_for_keys(chain, keys),
            DbInner::Postgres(p) => p.sweep_intent_history_for_keys(chain, keys),
        }
    }

    /// States of every intent (any state) that touches any of the keys.
    pub fn sweep_intent_states_for_keys(
        &self,
        chain: &str,
        keys: &[String],
    ) -> Result<Vec<String>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.sweep_intent_states_for_keys(chain, keys),
            DbInner::Postgres(p) => p.sweep_intent_states_for_keys(chain, keys),
        }
    }

    /// Deposits of this address and token that are `needs_review` or `failed`.
    pub fn blocking_erc20_deposits(
        &self,
        chain: &str,
        account_id: &str,
        token_address: &str,
    ) -> Result<Vec<Erc20Deposit>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.blocking_erc20_deposits(chain, account_id, token_address),
            DbInner::Postgres(p) => p.blocking_erc20_deposits(chain, account_id, token_address),
        }
    }

    // ---- cctp_burn store (amendment 0008, F-005) ----

    /// The route stored for a deposit, if its first sweep was planned.
    pub fn get_deposit_route(
        &self,
        chain: &str,
        deposit_key: &str,
    ) -> Result<Option<DepositRoute>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_deposit_route(chain, deposit_key),
            DbInner::Postgres(p) => p.get_deposit_route(chain, deposit_key),
        }
    }

    /// Stores a deposit's route when its first sweep is planned (`REQ-SW-19`).
    /// A stored route is fixed: it is replaced only when it is `cctp_burn` and no
    /// part of the deposit was ever burned (the part is `burning` or later).
    /// The result says which route stands and what happened.
    pub fn fix_deposit_route(
        &self,
        chain: &str,
        deposit_key: &str,
        token_address: &str,
        wanted: &DepositRoute,
    ) -> Result<RouteFix> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.fix_deposit_route(chain, deposit_key, token_address, wanted),
            DbInner::Postgres(p) => p.fix_deposit_route(chain, deposit_key, token_address, wanted),
        }
    }

    pub fn get_sender_verdict(
        &self,
        chain: &str,
        deposit_key: &str,
    ) -> Result<Option<SenderVerdict>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_sender_verdict(chain, deposit_key),
            DbInner::Postgres(p) => p.get_sender_verdict(chain, deposit_key),
        }
    }

    /// Stores a deposit's sender verdict, decided once (`REQ-SW-17`): a second
    /// call changes nothing and returns the verdict that stands.
    pub fn record_sender_verdict(
        &self,
        chain: &str,
        deposit_key: &str,
        verdict: SenderVerdict,
    ) -> Result<SenderVerdict> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.record_sender_verdict(chain, deposit_key, verdict),
            DbInner::Postgres(p) => p.record_sender_verdict(chain, deposit_key, verdict),
        }
    }

    /// Records a part (`burning`) with its burn intent and the destination head,
    /// before the burn is signed.
    pub fn create_cctp_part(&self, new: &NewCctpPart) -> Result<i64> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.create_cctp_part(new),
            DbInner::Postgres(p) => p.create_cctp_part(new),
        }
    }

    pub fn get_cctp_part(&self, id: i64) -> Result<Option<CctpPart>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_cctp_part(id),
            DbInner::Postgres(p) => p.get_cctp_part(id),
        }
    }

    /// Every part of these deposits (any state), oldest first, in one read.
    pub fn cctp_parts_for_deposits(
        &self,
        chain: &str,
        deposit_keys: &[String],
    ) -> Result<Vec<CctpPart>> {
        if deposit_keys.is_empty() {
            return Ok(Vec::new());
        }
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.cctp_parts_for_deposits(chain, deposit_keys),
            DbInner::Postgres(p) => p.cctp_parts_for_deposits(chain, deposit_keys),
        }
    }

    /// The tokens (lowercased) of a network's deposits that have a part not
    /// abandoned, through each deposit's stored route (a part is only ever
    /// created after its deposit's route is stored). One read; it tells the
    /// sweeper which tokens can have parts at all.
    pub fn tokens_with_cctp_parts(&self, chain: &str) -> Result<Vec<String>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.tokens_with_cctp_parts(chain),
            DbInner::Postgres(p) => p.tokens_with_cctp_parts(chain),
        }
    }

    /// Every part of a deposit (any state), oldest first.
    pub fn cctp_parts_for_deposit(&self, chain: &str, deposit_key: &str) -> Result<Vec<CctpPart>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.cctp_parts_for_deposit(chain, deposit_key),
            DbInner::Postgres(p) => p.cctp_parts_for_deposit(chain, deposit_key),
        }
    }

    /// Parts of a source network in one state, oldest first.
    pub fn cctp_parts_in_state(&self, chain: &str, state: PartState) -> Result<Vec<CctpPart>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.cctp_parts_in_state(chain, state),
            DbInner::Postgres(p) => p.cctp_parts_in_state(chain, state),
        }
    }

    /// Attested parts whose destination is this network, oldest first: what
    /// the relayer may relay (`REQ-SW-18`).
    pub fn attested_cctp_parts_for_destination(&self, destination: &str) -> Result<Vec<CctpPart>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.attested_cctp_parts_for_destination(destination),
            DbInner::Postgres(p) => p.attested_cctp_parts_for_destination(destination),
        }
    }

    /// `burning` -> `burned`: the burn is accepted. False when the part is not `burning`.
    pub fn mark_cctp_part_burned(&self, id: i64, burn: &BurnRecord) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.mark_cctp_part_burned(id, burn),
            DbInner::Postgres(p) => p.mark_cctp_part_burned(id, burn),
        }
    }

    /// `burning` -> `landed`: the burn's receipt is a success that fails the
    /// burn check (INV-5). `burn` names that transaction (its `message` is
    /// empty: nothing was accepted). False when the part is not `burning`.
    /// Nothing but an operator's resolution moves a part out of `landed`.
    pub fn mark_cctp_part_landed(&self, id: i64, burn: &BurnRecord) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.mark_cctp_part_landed(id, burn),
            DbInner::Postgres(p) => p.mark_cctp_part_landed(id, burn),
        }
    }

    /// `burning` -> `abandoned`: the burn never happened. False when the part is not `burning`.
    pub fn abandon_cctp_part(&self, id: i64) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.abandon_cctp_part(id),
            DbInner::Postgres(p) => p.abandon_cctp_part(id),
        }
    }

    /// `burned` -> `attested`, or a re-attestation of an `attested` part, which
    /// replaces its message and attestation and is counted. False from any other state.
    pub fn record_cctp_attestation(
        &self,
        id: i64,
        attestation: &AttestationRecord,
    ) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.record_cctp_attestation(id, attestation),
            DbInner::Postgres(p) => p.record_cctp_attestation(id, attestation),
        }
    }

    /// `attested` -> `minted`: the mint passed, with its coordinate. False from any other state.
    pub fn record_cctp_mint(&self, id: i64, mint: &MintRecord) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.record_cctp_mint(id, mint),
            DbInner::Postgres(p) => p.record_cctp_mint(id, mint),
        }
    }

    /// Deposits routed to a `cctp_burn` target that are unsettled and committed
    /// (`REQ-SW-19`): a part `burning`, burned or attested, or minted with the
    /// deposit not yet swept. Optionally for one network and token.
    pub fn committed_cctp_deposits(
        &self,
        chain: Option<&str>,
        token_address: Option<&str>,
    ) -> Result<Vec<CommittedDeposit>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.committed_cctp_deposits(chain, token_address),
            DbInner::Postgres(p) => p.committed_cctp_deposits(chain, token_address),
        }
    }

    /// Whether a deposit has a part that may have burned: any part not abandoned.
    pub fn cctp_deposit_committed(&self, chain: &str, deposit_key: &str) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.cctp_deposit_committed(chain, deposit_key),
            DbInner::Postgres(p) => p.cctp_deposit_committed(chain, deposit_key),
        }
    }

    /// Records a relay intent (`pending`) before it is signed. The store refuses a
    /// second open one on the destination.
    pub fn create_cctp_relay_intent(&self, new: &NewRelayIntent) -> Result<i64> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.create_cctp_relay_intent(new),
            DbInner::Postgres(p) => p.create_cctp_relay_intent(new),
        }
    }

    pub fn set_cctp_relay_intent_signed(&self, id: i64, nonce: u64, tx: &IntentTx) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.set_cctp_relay_intent_signed(id, nonce, tx),
            DbInner::Postgres(p) => p.set_cctp_relay_intent_signed(id, nonce, tx),
        }
    }

    /// Closes an open (`pending` or `review_gone`) relay intent in a final state.
    /// False when it was not open.
    pub fn close_cctp_relay_intent(&self, id: i64, state: &str) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.close_cctp_relay_intent(id, state),
            DbInner::Postgres(p) => p.close_cctp_relay_intent(id, state),
        }
    }

    /// Sends an open relay intent to review: it is watched for a late receipt
    /// (`review_gone`) from `block`. False when it was not open (`pending`).
    pub fn mark_cctp_relay_review_gone(&self, id: i64, block: u64) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.mark_cctp_relay_review_gone(id, block),
            DbInner::Postgres(p) => p.mark_cctp_relay_review_gone(id, block),
        }
    }

    /// The relay intents of a destination in one state, oldest first.
    pub fn cctp_relay_intents_in_state(
        &self,
        chain: &str,
        state: &str,
    ) -> Result<Vec<RelayIntent>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.cctp_relay_intents_in_state(chain, state),
            DbInner::Postgres(p) => p.cctp_relay_intents_in_state(chain, state),
        }
    }

    pub fn open_cctp_relay_intent(&self, chain: &str) -> Result<Option<RelayIntent>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.open_cctp_relay_intent(chain),
            DbInner::Postgres(p) => p.open_cctp_relay_intent(chain),
        }
    }

    pub fn cctp_relay_intents_for_part(&self, part_id: i64) -> Result<Vec<RelayIntent>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.cctp_relay_intents_for_part(part_id),
            DbInner::Postgres(p) => p.cctp_relay_intents_for_part(part_id),
        }
    }

    /// Counts one more pass that an open relay intent waited unmined, and
    /// returns the count (reset when it is signed again).
    pub fn bump_cctp_relay_intent_passes(&self, id: i64) -> Result<u64> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.bump_cctp_relay_intent_passes(id),
            DbInner::Postgres(p) => p.bump_cctp_relay_intent_passes(id),
        }
    }

    /// Records the destination block at which a relay intent's nonce was first
    /// seen used with no receipt of ours, and returns the first such block.
    pub fn note_cctp_relay_nonce_used_block(&self, id: i64, block: u64) -> Result<u64> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.note_cctp_relay_nonce_used_block(id, block),
            DbInner::Postgres(p) => p.note_cctp_relay_nonce_used_block(id, block),
        }
    }

    /// The highest nonce any relay intent on this destination was signed at.
    pub fn highest_cctp_relay_nonce(&self, chain: &str) -> Result<Option<u64>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.highest_cctp_relay_nonce(chain),
            DbInner::Postgres(p) => p.highest_cctp_relay_nonce(chain),
        }
    }

    /// Records that an alert marker was raised; true the first time only.
    pub fn alert_once(&self, chain: &str, deposit_key: &str, kind: &str) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.alert_once(chain, deposit_key, kind),
            DbInner::Postgres(p) => p.alert_once(chain, deposit_key, kind),
        }
    }

    /// Appends a signed transaction to the intent (before it is broadcast) and
    /// resets its wait counters. The first call fixes the intent's nonce.
    pub fn set_sweep_intent_signed(&self, id: i64, nonce: u64, tx: &IntentTx) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.set_sweep_intent_signed(id, nonce, tx),
            DbInner::Postgres(p) => p.set_sweep_intent_signed(id, nonce, tx),
        }
    }

    /// The one open intent of a deposit address, if any.
    pub fn open_sweep_intent(&self, chain: &str, account_id: &str) -> Result<Option<SweepIntent>> {
        Ok(self
            .all_pending_sweep_intents(chain)?
            .into_iter()
            .find(|i| i.account_id == account_id))
    }

    /// Records the block at which an intent's nonce was first seen used with no
    /// receipt of ours, and returns the first such block (this one if new).
    pub fn note_nonce_used_block(&self, id: i64, block: u64) -> Result<u64> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.note_nonce_used_block(id, block),
            DbInner::Postgres(p) => p.note_nonce_used_block(id, block),
        }
    }

    /// Intents in the given state (`review_gone` ones are watched for a late receipt).
    pub fn sweep_intents_in_state(&self, chain: &str, state: &str) -> Result<Vec<SweepIntent>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.sweep_intents_in_state(chain, state),
            DbInner::Postgres(p) => p.sweep_intents_in_state(chain, state),
        }
    }

    /// Moves an intent from one state to another (no-op if it is elsewhere).
    pub fn move_sweep_intent(&self, id: i64, from: &str, to: &str) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.move_sweep_intent(id, from, to),
            DbInner::Postgres(p) => p.move_sweep_intent(id, from, to),
        }
    }

    /// A reviewed ("nonce used") sweep turned out to have landed. One transaction:
    /// the intent succeeds, the sweep is recorded against its deposits, those
    /// deposits go back to `detected`, and the address's deposits of that token that
    /// were reviewed as `balance_shortfall` while the sweep's amount was wrongly
    /// still reserved are released too. Returns how many of those were released.
    pub fn settle_reviewed_sweep_intent(
        &self,
        chain: &str,
        id: i64,
        keys: &[String],
        record: &SweepRecord,
        account_id: &str,
        token_address: &str,
    ) -> Result<usize> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => {
                s.settle_reviewed_sweep_intent(chain, id, keys, record, account_id, token_address)
            }
            DbInner::Postgres(p) => {
                p.settle_reviewed_sweep_intent(chain, id, keys, record, account_id, token_address)
            }
        }
    }

    /// Starts the watch on a "nonce used" verdict at `block`.
    pub fn mark_review_gone(&self, id: i64, block: u64) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.mark_review_gone(id, block),
            DbInner::Postgres(p) => p.mark_review_gone(id, block),
        }
    }

    /// `(tx hash, amount)` of native deposits, whatever their status.
    pub fn native_deposit_amounts(
        &self,
        chain: &str,
        keys: &[String],
    ) -> Result<Vec<(String, String)>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.native_deposit_amounts(chain, keys),
            DbInner::Postgres(p) => p.native_deposit_amounts(chain, keys),
        }
    }

    /// Puts deposits that went to `needs_review` back to `detected` (their
    /// verdict turned out wrong).
    pub fn release_review_deposits_for_keys(
        &self,
        chain: &str,
        keys: &[String],
        native: bool,
    ) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.release_review_deposits_for_keys(chain, keys, native),
            DbInner::Postgres(p) => p.release_review_deposits_for_keys(chain, keys, native),
        }
    }

    /// Highest nonce of an intent that landed (succeeded, failed, review,
    /// review_gone or closed_by_operator):
    /// the next nonce is at least one above it even if a public RPC's pending
    /// count is stale.
    pub fn highest_landed_intent_nonce(
        &self,
        chain: &str,
        account_id: &str,
    ) -> Result<Option<u64>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.highest_landed_intent_nonce(chain, account_id),
            DbInner::Postgres(p) => p.highest_landed_intent_nonce(chain, account_id),
        }
    }

    /// One transaction: the intent succeeds, the native deposits are marked
    /// swept, and their `deposit_swept` rows are enqueued (REQ-WH-7). Returns
    /// how many outbox rows were written.
    pub fn settle_native_intent(
        &self,
        chain: &str,
        id: i64,
        settlements: &[NativeSettlement],
    ) -> Result<usize> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.settle_native_intent(chain, id, settlements),
            DbInner::Postgres(p) => p.settle_native_intent(chain, id, settlements),
        }
    }

    /// Moves native deposits to `needs_review`.
    pub fn mark_native_deposits_needs_review_for_keys(
        &self,
        chain: &str,
        keys: &[String],
        kind: &str,
    ) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.mark_native_deposits_needs_review_for_keys(chain, keys, kind),
            DbInner::Postgres(p) => p.mark_native_deposits_needs_review_for_keys(chain, keys, kind),
        }
    }

    /// Native deposits of this address that are `needs_review` or `failed`.
    pub fn blocking_native_deposits(&self, chain: &str, account_id: &str) -> Result<Vec<String>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.blocking_native_deposits(chain, account_id),
            DbInner::Postgres(p) => p.blocking_native_deposits(chain, account_id),
        }
    }

    pub fn set_sweep_intent_tx(&self, id: i64, tx_hash: &str) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.set_sweep_intent_tx(id, tx_hash),
            DbInner::Postgres(p) => p.set_sweep_intent_tx(id, tx_hash),
        }
    }

    /// Moves a pending intent to a terminal state (`failed`, `review`).
    pub fn finish_sweep_intent(&self, id: i64, state: &str) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.finish_sweep_intent(id, state),
            DbInner::Postgres(p) => p.finish_sweep_intent(id, state),
        }
    }

    /// Counts one more pass without a receipt and returns the total.
    pub fn bump_sweep_intent_passes(&self, id: i64) -> Result<u64> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.bump_sweep_intent_passes(id),
            DbInner::Postgres(p) => p.bump_sweep_intent_passes(id),
        }
    }

    /// Pending intents that touch any of the given deposit keys.
    pub fn pending_sweep_intents(&self, chain: &str, keys: &[String]) -> Result<Vec<SweepIntent>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.pending_sweep_intents(chain, keys),
            DbInner::Postgres(p) => p.pending_sweep_intents(chain, keys),
        }
    }

    /// One transaction: the intent becomes `succeeded`, its sweep is recorded
    /// against its deposits, and (for the last part) the deposits are marked
    /// swept with their `deposit_swept` outbox rows (REQ-WH-7). Returns how
    /// many outbox rows were written. A `burned` settlement is refused.
    pub fn settle_sweep_intent(
        &self,
        chain: &str,
        id: i64,
        keys: &[String],
        record: &SweepRecord,
        settlements: &[Erc20Settlement],
    ) -> Result<usize> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.settle_sweep_intent(chain, id, keys, record, settlements),
            DbInner::Postgres(p) => p.settle_sweep_intent(chain, id, keys, record, settlements),
        }
    }

    /// Moves token deposits to `needs_review` (never auto-settled or retried).
    pub fn mark_erc20_deposits_needs_review_for_keys(
        &self,
        chain: &str,
        keys: &[String],
        kind: &str,
    ) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.mark_erc20_deposits_needs_review_for_keys(chain, keys, kind),
            DbInner::Postgres(p) => p.mark_erc20_deposits_needs_review_for_keys(chain, keys, kind),
        }
    }

    /// A token deposit's status: `detected`, `swept`, `failed`, `needs_review`,
    /// or `burned` (amendment 0008 A2).
    pub fn get_erc20_deposit_status(&self, chain: &str, local_key: &str) -> Result<Option<String>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_erc20_deposit_status(chain, local_key),
            DbInner::Postgres(p) => p.get_erc20_deposit_status(chain, local_key),
        }
    }

    /// `detected` -> `burned` (amendment 0008 A2, `REQ-SW-16`): nothing is left
    /// to burn and every part not abandoned is in flight or minted. The store
    /// checks the parts itself: none `burning` or `landed`, at least one burned,
    /// attested or minted. The caller checks that the parts cover the amount.
    /// A burned deposit is not planned again; only its mints settle it. False
    /// when the deposit is not `detected` or its parts do not allow it.
    pub fn mark_erc20_deposit_burned(&self, chain: &str, local_key: &str) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.mark_erc20_deposit_burned(chain, local_key),
            DbInner::Postgres(p) => p.mark_erc20_deposit_burned(chain, local_key),
        }
    }

    /// Token deposits in `burned` (amendment 0008 A2), oldest first.
    pub fn get_burned_erc20_deposits(&self, chain: &str) -> Result<Vec<Erc20Deposit>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_burned_erc20_deposits(chain),
            DbInner::Postgres(p) => p.get_burned_erc20_deposits(chain),
        }
    }

    /// `burned` -> `swept` (`REQ-SW-16`, `REQ-WH-12`): a `cctp_burn` deposit
    /// whose every part not abandoned is minted, with its `deposit_swept`
    /// 1.1.0 outbox rows (registration webhook and notify URL) in the same
    /// transaction (`REQ-WH-7`). The store checks it itself: the deposit is
    /// still `burned`, exactly `minted_parts` of its parts are `minted`, every
    /// other part is `abandoned` (a `burning`, `burned`, `attested` or
    /// `landed` part blocks it), and it has no recorded sweep. `None` when the
    /// guard refused it (nothing is written); otherwise how many outbox rows
    /// were written. Once swept, the guard never passes again.
    pub fn settle_minted_cctp_deposit(
        &self,
        chain: &str,
        settlement: &Erc20Settlement,
        minted_parts: u64,
    ) -> Result<Option<usize>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.settle_minted_cctp_deposit(chain, settlement, minted_parts),
            DbInner::Postgres(p) => p.settle_minted_cctp_deposit(chain, settlement, minted_parts),
        }
    }

    pub fn get_review_kind(&self, chain: &str, local_key: &str) -> Result<Option<String>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_review_kind(chain, local_key),
            DbInner::Postgres(p) => p.get_review_kind(chain, local_key),
        }
    }

    /// Sender recorded for a native deposit (`None` for older rows).
    pub fn get_deposit_from_address(&self, chain: &str, tx_hash: &str) -> Result<Option<String>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_deposit_from_address(chain, tx_hash),
            DbInner::Postgres(p) => p.get_deposit_from_address(chain, tx_hash),
        }
    }

    /// Marks exactly these token deposits swept, with no sweep transaction (the
    /// bounded zero-balance rule, REQ-SW-3).
    pub fn mark_erc20_deposits_swept_for_keys(&self, chain: &str, keys: &[String]) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.mark_erc20_deposits_swept_for_keys(chain, keys),
            DbInner::Postgres(p) => p.mark_erc20_deposits_swept_for_keys(chain, keys),
        }
    }

    /// Marks exactly these token deposits failed (REQ-SW-4).
    pub fn mark_erc20_deposits_failed_for_keys(&self, chain: &str, keys: &[String]) -> Result<()> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.mark_erc20_deposits_failed_for_keys(chain, keys),
            DbInner::Postgres(p) => p.mark_erc20_deposits_failed_for_keys(chain, keys),
        }
    }

    pub fn upsert_webhook_delivery(
        &self,
        id: &str,
        event: &str,
        registration_id: &str,
        webhook_url: &str,
        payload: &str,
    ) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => {
                s.upsert_webhook_delivery(id, event, registration_id, webhook_url, payload)
            }
            DbInner::Postgres(p) => {
                p.upsert_webhook_delivery(id, event, registration_id, webhook_url, payload)
            }
        }
    }

    pub fn claim_webhook_delivery(
        &self,
        id: &str,
        event: &str,
        lease_until: i64,
        max_retries: u32,
    ) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.claim_webhook_delivery(id, event, lease_until, max_retries),
            DbInner::Postgres(p) => p.claim_webhook_delivery(id, event, lease_until, max_retries),
        }
    }

    pub fn record_webhook_attempt(
        &self,
        id: &str,
        event: &str,
        http_status: Option<u16>,
        error: Option<&str>,
        status: &str,
    ) -> Result<u64> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.record_webhook_attempt(id, event, http_status, error, status),
            DbInner::Postgres(p) => p.record_webhook_attempt(id, event, http_status, error, status),
        }
    }

    pub fn record_webhook_attempt_after(
        &self,
        id: &str,
        event: &str,
        http_status: Option<u16>,
        error: Option<&str>,
        status: &str,
        retry_after_secs: u64,
    ) -> Result<u64> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.record_webhook_attempt_after(
                id,
                event,
                http_status,
                error,
                status,
                retry_after_secs,
            ),
            DbInner::Postgres(p) => p.record_webhook_attempt_after(
                id,
                event,
                http_status,
                error,
                status,
                retry_after_secs,
            ),
        }
    }

    pub fn get_pending_webhook_delivery_keys_with_notify(
        &self,
        max_retries: u32,
        notify_max_retries: u32,
        batch_size: u32,
    ) -> Result<Vec<(String, String)>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_pending_webhook_delivery_keys_with_notify(
                max_retries,
                notify_max_retries,
                batch_size,
            ),
            DbInner::Postgres(p) => p.get_pending_webhook_delivery_keys_with_notify(
                max_retries,
                notify_max_retries,
                batch_size,
            ),
        }
    }

    pub fn get_pending_webhook_delivery_keys(
        &self,
        max_retries: u32,
        batch_size: u32,
    ) -> Result<Vec<(String, String)>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_pending_webhook_delivery_keys(max_retries, batch_size),
            DbInner::Postgres(p) => p.get_pending_webhook_delivery_keys(max_retries, batch_size),
        }
    }

    pub fn get_webhook_delivery(
        &self,
        id: &str,
        event: &str,
    ) -> Result<Option<WebhookDeliveryRecord>> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.get_webhook_delivery(id, event),
            DbInner::Postgres(p) => p.get_webhook_delivery(id, event),
        }
    }

    pub fn retry_webhook_delivery(&self, id: &str, event: &str) -> Result<bool> {
        match self.inner.as_ref() {
            DbInner::Sqlite(s) => s.retry_webhook_delivery(id, event),
            DbInner::Postgres(p) => p.retry_webhook_delivery(id, event),
        }
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;

    #[test]
    fn test_is_postgres_url_scheme_detection() {
        assert!(is_postgres_url("postgres://user:pass@host/db"));
        assert!(is_postgres_url("postgresql://user:pass@host/db"));
        assert!(!is_postgres_url("sqlite:wallet.db"));
        assert!(!is_postgres_url("/tmp/wallet.db"));
        assert!(!is_postgres_url("wallet.db"));
    }

    #[test]
    fn test_sqlite_url_still_routes_to_sqlite_backend() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let db = Db::new(tmp.path().to_str().unwrap()).unwrap();
        assert!(matches!(db.inner.as_ref(), DbInner::Sqlite(_)));
        db.register_account("u1", 0, "0x1", "https://example.com")
            .unwrap();
        assert_eq!(
            db.get_account_by_id("u1").unwrap().unwrap().1,
            "0x1".to_string()
        );
    }
}
