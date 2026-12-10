//! Postgres backend test suite (evmhot Postgres storage migration, decision
//! D6 from the eng review).
//!
//! Everything in this file is gated on Docker being available and skips
//! (with a printed message, not a failure) when it is not — so `cargo test`
//! in an environment without Docker still exercises the full SQLite arm
//! unmodified (see `src/db/sqlite.rs`'s own `#[cfg(test)]` module) and just
//! quietly misses the Postgres arm.
//!
//! Uses `testcontainers` + `testcontainers-modules` (`postgres:16-alpine`) to
//! spin up ephemeral, disposable Postgres instances — nothing here ever
//! touches a real database.
//!
//! All tests that mutate process-wide env vars (`DB_TLS_MODE`,
//! `DB_POOL_SIZE`, `EVM_MIGRATE_FROM_SQLITE`) take `ENV_GUARD` for their
//! entire body, so this file's tests never race each other even though
//! `cargo test` runs test functions on multiple threads by default.

use evmhot::db::{Db, WriteQueueError};
use rusqlite::Connection as RusqliteConnection;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;
use tempfile::NamedTempFile;
use testcontainers::clients::Cli;
use testcontainers::RunnableImage;
use testcontainers_modules::postgres::Postgres;

/// Serializes every test in this file that touches the process-wide
/// `DB_TLS_MODE` / `DB_POOL_SIZE` / `EVM_MIGRATE_FROM_SQLITE` env vars.
static ENV_GUARD: Mutex<()> = Mutex::new(());

/// `testcontainers` 0.15's `Container::get_host_port_ipv4` returns a port
/// mapping cached once at container creation. On this Docker setup (and
/// apparently only here -- not representative of a real RDS endpoint, whose
/// host/port never change across a failover), `docker start` after `docker
/// stop` reassigns a *new* ephemeral host port for a dynamically-published
/// container port, which the cached value goes stale against. Shell out to
/// `docker port` for a live answer instead.
fn live_host_port(container_id: &str, internal_port: u16) -> Option<u16> {
    let output = docker_output(&["port", container_id, &format!("{internal_port}/tcp")])?;
    if !output.status.success() {
        return None;
    }
    // e.g. "0.0.0.0:55024\n[::]:55024\n" -- take the first line's port.
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()?
        .rsplit(':')
        .next()?
        .trim()
        .parse()
        .ok()
}

/// How long one `docker` CLI call may take before it is killed.
const DOCKER_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Runs the `docker` CLI with a bound on its time: a daemon that is off or a
/// host short of memory must not leave calls hanging (on 10 Dec, hundreds of
/// unbounded `docker info` calls from these tests hung a laptop until its
/// watchdog panicked).
fn docker_output(args: &[&str]) -> Option<std::process::Output> {
    let mut child = Command::new("docker")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + DOCKER_CALL_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Whether a Docker daemon answers, probed once per test process: no socket
/// means no probe at all, and the probe itself is bounded.
fn docker_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let socket_present = std::env::var_os("DOCKER_HOST").is_some()
            || std::path::Path::new("/var/run/docker.sock").exists()
            || std::env::var_os("HOME").is_some_and(|h| {
                std::path::Path::new(&h)
                    .join(".docker/run/docker.sock")
                    .exists()
            });
        socket_present && docker_output(&["info"]).is_some_and(|o| o.status.success())
    })
}

/// Starts a disposable `postgres:16-alpine` container and returns its
/// connection URL plus the `Container` handle that must stay alive (in
/// scope, not dropped) for as long as the container should keep running.
fn start_postgres() -> (testcontainers::Container<'static, Postgres>, String) {
    // `Cli::default()` is cheap (no container yet); leaking it is fine since
    // these are short-lived test-process-only containers, and it lets us
    // return a `'static` `Container` without fighting the borrow checker
    // across the helper-function boundary.
    let docker: &'static Cli = Box::leak(Box::new(Cli::default()));
    // Overridable so environments with a restricted/slow image registry
    // proxy can point at whatever Postgres image tag they already have
    // cached locally; production/CI defaults to 16-alpine per the migration
    // plan.
    let tag = std::env::var("TEST_POSTGRES_IMAGE_TAG").unwrap_or_else(|_| "16-alpine".to_string());
    let image = RunnableImage::from(Postgres::default().with_host_auth()).with_tag(tag);
    let container = docker.run(image);
    let port = container.get_host_port_ipv4(5432);
    let url = format!("postgres://postgres@127.0.0.1:{port}/postgres");
    (container, url)
}

/// Sets the env knobs the Postgres backend reads at `Db::connect` time.
/// Caller must hold `ENV_GUARD`.
fn set_pg_env(tls_disable: bool, pool_size: Option<u32>, migrate_from_sqlite: Option<&str>) {
    if tls_disable {
        std::env::set_var("DB_TLS_MODE", "disable");
    } else {
        std::env::remove_var("DB_TLS_MODE");
    }
    match pool_size {
        Some(n) => std::env::set_var("DB_POOL_SIZE", n.to_string()),
        None => std::env::remove_var("DB_POOL_SIZE"),
    }
    match migrate_from_sqlite {
        Some(p) => std::env::set_var("EVM_MIGRATE_FROM_SQLITE", p),
        None => std::env::remove_var("EVM_MIGRATE_FROM_SQLITE"),
    }
}

/// Connects a `Db` against `url` with `DB_TLS_MODE=disable` (the dry-run/test
/// mode; real RDS connections use the default `verify-ca`). Caller must hold
/// `ENV_GUARD`.
fn connect_pg(url: &str, pool_size: Option<u32>, migrate_from_sqlite: Option<&str>) -> Db {
    set_pg_env(true, pool_size, migrate_from_sqlite);
    Db::new(url).expect("failed to connect Db against test Postgres container")
}

/// Writes a minimal-but-non-empty SQLite `wallet.db` (passes the
/// empty-source migration guard) and returns the temp file handle (keep it
/// alive for the duration of the test).
///
/// Seeds one representative row into *every* migrated table (not just
/// `accounts`/`state`) so the bootstrap-migration integration test proves
/// end-to-end correctness for `deposits`, `erc20_deposits`,
/// `token_metadata`, `sweep_meta`, `sweep_failures`, and
/// `webhook_deliveries` too -- previously only `accounts`/`state` were
/// exercised through the real migration path in an automated test.
fn seed_sqlite_source(next_index: i64, block_cursor: (&str, i64)) -> NamedTempFile {
    let tmp = NamedTempFile::new().unwrap();
    let mut conn = RusqliteConnection::open(tmp.path()).unwrap();
    evmhot::db::apply_pragmas_for_import(&conn).unwrap();
    evmhot::db::migrations().to_latest(&mut conn).unwrap();
    conn.execute(
        "INSERT INTO accounts (id, derivation_index, address, webhook_url)
         VALUES ('seed-user', 0, '0xseed', 'https://example.com/webhook')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO deposits (chain, tx_hash, account_id, amount, status, from_address)
         VALUES ('base', '0xdep1', 'seed-user', '100', 'detected', '0xsender-native')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO erc20_deposits
         (chain, tx_hash, log_index, account_id, amount, token_address, token_symbol, status,
          from_address)
         VALUES ('base', '0xerc1', 0, 'seed-user', '50', '0xtoken1', 'USDC', 'detected',
                 '0xsender-token')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sweeps
         (chain, tx_hash, log_index, sweep_tx_hash, sweep_block_number, sweep_block_hash,
          sweep_log_index, sweep_amount)
         VALUES ('base', '0xerc1', 0, '0xsweepA', 77, '0xblockA', 12, '50')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sweep_intents
         (chain, account_id, address, token_address, group_key, keys, part_index, amount, target,
          state, tx_hash, nonce, raw_tx, passes)
         VALUES ('base', 'seed-user', '0xseed', '0xtoken1', 'g', '[\"0xerc1:0\"]', 0, '50',
                 '0xtarget', 'succeeded', '0xsweepA', 5, '0xraw', 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO token_metadata (chain, token_address, symbol, decimals, name)
         VALUES ('base', '0xtoken1', 'USDC', 6, 'USD Coin')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sweep_meta (chain, tx_hash, log_index, sweep_tx_hash, zero_balance_retry_count)
         VALUES ('base', '0xdep1', 0, '0xsweep1', 2)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sweep_failures (chain, tx_hash, log_index, consecutive_failure_count)
         VALUES ('base', '0xdep1', 0, 3)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO webhook_deliveries
         (id, event, registration_id, webhook_url, payload, status, attempt_count,
          last_http_status, last_error, leased_until, updated_at)
         VALUES ('wh1', 'deposit.detected', 'seed-user', 'https://example.com/webhook',
                 '{\"foo\":\"bar\"}', 'pending', 1, 502, 'timeout', 1700000100, 1700000000)",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE state SET value = ?1 WHERE key = 'next_index'",
        rusqlite::params![next_index.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO state (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![
            format!("last_block:{}", block_cursor.0),
            block_cursor.1.to_string()
        ],
    )
    .unwrap();
    drop(conn);
    tmp
}

/// Opens a plain (no-TLS) raw `postgres::Client` against a test container's
/// URL, for asserting exact migrated row values with raw SQL -- the same
/// style `sqlite_import::verify_migration` uses -- independent of any
/// business-logic filtering the `Db` facade's higher-level methods apply
/// (e.g. status filters), so this is a direct proof of what actually landed
/// in the table.
fn raw_pg_client(url: &str) -> postgres::Client {
    postgres::Client::connect(url, postgres::NoTls)
        .expect("failed to open raw verification connection to test Postgres container")
}

/// Asserts that every row `seed_sqlite_source` wrote into `deposits`,
/// `erc20_deposits`, `token_metadata`, `sweep_meta`, `sweep_failures`, and
/// `webhook_deliveries` landed in Postgres with the exact values from the
/// SQLite source -- and that each table has exactly one row (proves a
/// second bootstrap-migration attempt against an already-populated
/// destination does not duplicate rows). `context` is included in panic
/// messages to identify which call site (first vs. second connect) failed.
fn assert_all_migrated_tables(url: &str, context: &str) {
    let mut client = raw_pg_client(url);

    let deposit = client
        .query_one(
            "SELECT account_id, amount, status FROM deposits WHERE chain = 'base' AND tx_hash = '0xdep1'",
            &[],
        )
        .unwrap_or_else(|e| panic!("{context}: deposits row missing or query failed: {e}"));
    assert_eq!(
        deposit.get::<_, String>(0),
        "seed-user",
        "{context}: deposits.account_id"
    );
    assert_eq!(
        deposit.get::<_, String>(1),
        "100",
        "{context}: deposits.amount"
    );
    assert_eq!(
        deposit.get::<_, String>(2),
        "detected",
        "{context}: deposits.status"
    );
    // F-002a: the sender and the sweep coordinates travel with the rows
    // (REQ-ST-2: a move to a new database carries every row).
    let senders: (Option<String>, Option<String>) = (
        client
            .query_one(
                "SELECT from_address FROM deposits WHERE chain = 'base' AND tx_hash = '0xdep1'",
                &[],
            )
            .unwrap()
            .get(0),
        client
            .query_one(
                "SELECT from_address FROM erc20_deposits WHERE chain = 'base' AND tx_hash = '0xerc1'",
                &[],
            )
            .unwrap()
            .get(0),
    );
    assert_eq!(
        senders,
        (
            Some("0xsender-native".to_string()),
            Some("0xsender-token".to_string())
        ),
        "{context}: from_address"
    );
    let sweep = client
        .query_one(
            "SELECT sweep_tx_hash, sweep_block_number, sweep_block_hash, sweep_log_index, sweep_amount
             FROM sweeps WHERE chain = 'base' AND tx_hash = '0xerc1' AND log_index = 0",
            &[],
        )
        .unwrap_or_else(|e| panic!("{context}: sweeps row missing or query failed: {e}"));
    assert_eq!(
        sweep.get::<_, String>(0),
        "0xsweepA",
        "{context}: sweeps.sweep_tx_hash"
    );
    assert_eq!(
        sweep.get::<_, i64>(1),
        77,
        "{context}: sweeps.sweep_block_number"
    );
    assert_eq!(
        sweep.get::<_, String>(2),
        "0xblockA",
        "{context}: sweeps.sweep_block_hash"
    );
    assert_eq!(
        sweep.get::<_, i64>(3),
        12,
        "{context}: sweeps.sweep_log_index"
    );
    assert_eq!(
        sweep.get::<_, String>(4),
        "50",
        "{context}: sweeps.sweep_amount"
    );
    let intent = client
        .query_one(
            "SELECT state, tx_hash, nonce, raw_tx FROM sweep_intents WHERE chain = 'base'",
            &[],
        )
        .unwrap_or_else(|e| panic!("{context}: sweep_intents row missing: {e}"));
    assert_eq!(
        intent.get::<_, String>(0),
        "succeeded",
        "{context}: intent state"
    );
    assert_eq!(
        intent.get::<_, Option<i64>>(2),
        Some(5),
        "{context}: intent nonce"
    );
    assert_eq!(
        intent.get::<_, Option<String>>(3).as_deref(),
        Some("0xraw"),
        "{context}: raw_tx"
    );
    let sweep_count: i64 = client
        .query_one("SELECT COUNT(*) FROM sweeps", &[])
        .unwrap()
        .get(0);
    assert_eq!(
        sweep_count, 1,
        "{context}: sweeps must not be duplicated by a re-run"
    );

    let deposit_count: i64 = client
        .query_one("SELECT COUNT(*) FROM deposits WHERE chain = 'base'", &[])
        .unwrap()
        .get(0);
    assert_eq!(
        deposit_count, 1,
        "{context}: deposits must not be duplicated by a re-run"
    );

    let erc20 = client
        .query_one(
            "SELECT account_id, amount, token_address, token_symbol, status
             FROM erc20_deposits WHERE chain = 'base' AND tx_hash = '0xerc1' AND log_index = 0",
            &[],
        )
        .unwrap_or_else(|e| panic!("{context}: erc20_deposits row missing or query failed: {e}"));
    assert_eq!(
        erc20.get::<_, String>(0),
        "seed-user",
        "{context}: erc20_deposits.account_id"
    );
    assert_eq!(
        erc20.get::<_, String>(1),
        "50",
        "{context}: erc20_deposits.amount"
    );
    assert_eq!(
        erc20.get::<_, String>(2),
        "0xtoken1",
        "{context}: erc20_deposits.token_address"
    );
    assert_eq!(
        erc20.get::<_, String>(3),
        "USDC",
        "{context}: erc20_deposits.token_symbol"
    );
    assert_eq!(
        erc20.get::<_, String>(4),
        "detected",
        "{context}: erc20_deposits.status"
    );

    let token = client
        .query_one(
            "SELECT symbol, decimals, name FROM token_metadata
             WHERE chain = 'base' AND token_address = '0xtoken1'",
            &[],
        )
        .unwrap_or_else(|e| panic!("{context}: token_metadata row missing or query failed: {e}"));
    assert_eq!(
        token.get::<_, String>(0),
        "USDC",
        "{context}: token_metadata.symbol"
    );
    assert_eq!(
        token.get::<_, i16>(1),
        6,
        "{context}: token_metadata.decimals"
    );
    assert_eq!(
        token.get::<_, String>(2),
        "USD Coin",
        "{context}: token_metadata.name"
    );

    let sweep_meta = client
        .query_one(
            "SELECT sweep_tx_hash, zero_balance_retry_count FROM sweep_meta
             WHERE chain = 'base' AND tx_hash = '0xdep1' AND log_index = 0",
            &[],
        )
        .unwrap_or_else(|e| panic!("{context}: sweep_meta row missing or query failed: {e}"));
    assert_eq!(
        sweep_meta.get::<_, String>(0),
        "0xsweep1",
        "{context}: sweep_meta.sweep_tx_hash"
    );
    assert_eq!(
        sweep_meta.get::<_, i64>(1),
        2,
        "{context}: sweep_meta.zero_balance_retry_count"
    );

    let sweep_failure = client
        .query_one(
            "SELECT consecutive_failure_count FROM sweep_failures
             WHERE chain = 'base' AND tx_hash = '0xdep1' AND log_index = 0",
            &[],
        )
        .unwrap_or_else(|e| panic!("{context}: sweep_failures row missing or query failed: {e}"));
    assert_eq!(
        sweep_failure.get::<_, i64>(0),
        3,
        "{context}: sweep_failures.consecutive_failure_count"
    );

    let webhook = client
        .query_one(
            "SELECT registration_id, webhook_url, payload, status, attempt_count,
                    last_http_status, last_error, leased_until, updated_at
             FROM webhook_deliveries WHERE id = 'wh1' AND event = 'deposit.detected'",
            &[],
        )
        .unwrap_or_else(|e| {
            panic!("{context}: webhook_deliveries row missing or query failed: {e}")
        });
    assert_eq!(
        webhook.get::<_, String>(0),
        "seed-user",
        "{context}: webhook_deliveries.registration_id"
    );
    assert_eq!(
        webhook.get::<_, String>(1),
        "https://example.com/webhook",
        "{context}: webhook_deliveries.webhook_url"
    );
    assert_eq!(
        webhook.get::<_, String>(2),
        "{\"foo\":\"bar\"}",
        "{context}: webhook_deliveries.payload"
    );
    assert_eq!(
        webhook.get::<_, String>(3),
        "pending",
        "{context}: webhook_deliveries.status"
    );
    assert_eq!(
        webhook.get::<_, i64>(4),
        1,
        "{context}: webhook_deliveries.attempt_count"
    );
    assert_eq!(
        webhook.get::<_, Option<i32>>(5),
        Some(502),
        "{context}: webhook_deliveries.last_http_status"
    );
    assert_eq!(
        webhook.get::<_, Option<String>>(6),
        Some("timeout".to_string()),
        "{context}: webhook_deliveries.last_error"
    );
    assert_eq!(
        webhook.get::<_, Option<i64>>(7),
        Some(1700000100),
        "{context}: webhook_deliveries.leased_until"
    );
    assert_eq!(
        webhook.get::<_, i64>(8),
        1700000000,
        "{context}: webhook_deliveries.updated_at"
    );
}

/// Shared behavior assertions run against a live `Db`, regardless of
/// backend. This is the drift guard for the intentionally-duplicated SQL
/// between `db/sqlite.rs` and `db/postgres.rs` (decision D6 from the
/// Postgres-migration eng review) -- every method exercised here must behave
/// identically on both backends.
fn assert_full_crud_cycle(db: &Db) {
    // Accounts / derivation index allocation.
    let (idx0, addr0, created0) = db
        .register_account_auto("acct-a", "https://hook.example/a", |i| {
            Ok(format!("0xaddr{i}"))
        })
        .unwrap();
    assert_eq!(idx0, 0);
    assert_eq!(addr0, "0xaddr0");
    assert!(created0);

    let (idx1, addr1, created1) = db
        .register_account_auto("acct-b", "https://hook.example/b", |i| {
            Ok(format!("0xaddr{i}"))
        })
        .unwrap();
    assert_eq!(idx1, 1);
    assert_eq!(addr1, "0xaddr1");
    assert!(created1);

    // Re-registering the same id is a no-op that returns the existing index.
    let (idx0_again, addr0_again, created_again) = db
        .register_account_auto("acct-a", "https://hook.example/a", |_| {
            panic!("derive_address must not be called for an already-registered id")
        })
        .unwrap();
    assert_eq!(idx0_again, 0);
    assert_eq!(addr0_again, "0xaddr0");
    assert!(!created_again);

    assert_eq!(
        db.get_registration_id_by_address("0xaddr1").unwrap(),
        Some("acct-b".to_string())
    );
    assert_eq!(
        db.get_account_by_id("acct-a").unwrap(),
        Some((
            0,
            "0xaddr0".to_string(),
            "https://hook.example/a".to_string()
        ))
    );
    assert_eq!(
        db.get_webhook_url("acct-b").unwrap(),
        Some("https://hook.example/b".to_string())
    );

    // Native deposits.
    assert!(db
        .record_deposit("base", "0xtx1", "acct-a", "1000")
        .unwrap());
    assert!(!db
        .record_deposit("base", "0xtx1", "acct-a", "1000")
        .unwrap()); // dup is a no-op
    let detected = db.get_detected_deposits("base").unwrap();
    assert_eq!(
        detected,
        vec![(
            "0xtx1".to_string(),
            "acct-a".to_string(),
            "1000".to_string()
        )]
    );

    db.mark_deposit_failed("base", "0xtx1").unwrap();
    assert!(db.retry_native_deposit("base", "0xtx1").unwrap());
    assert_eq!(db.get_detected_deposits("base").unwrap().len(), 1);
    db.mark_deposit_swept("base", "0xtx1").unwrap();
    assert_eq!(db.get_detected_deposits("base").unwrap().len(), 0);

    // Block cursors.
    assert_eq!(db.get_last_processed_block("base").unwrap(), 0);
    db.set_last_processed_block("base", 100).unwrap();
    assert_eq!(db.get_last_processed_block("base").unwrap(), 100);
    db.set_last_processed_block_priority("base", 150).unwrap();
    assert_eq!(db.get_last_processed_block("base").unwrap(), 150);

    // Token metadata.
    db.store_token_metadata("base", "0xtoken1", "USDC", 6, "USD Coin")
        .unwrap();
    assert_eq!(
        db.get_token_metadata("base", "0xtoken1").unwrap(),
        Some(("USDC".to_string(), 6, "USD Coin".to_string()))
    );

    // ERC20 deposits.
    assert!(db
        .record_erc20_deposit("base", "0xtx2", 0, "acct-a", "500", "0xtoken1", "USDC")
        .unwrap());
    assert!(!db
        .record_erc20_deposit("base", "0xtx2", 0, "acct-a", "500", "0xtoken1", "USDC")
        .unwrap());
    let erc20_detected = db.get_detected_erc20_deposits("base").unwrap();
    assert_eq!(erc20_detected.len(), 1);
    assert_eq!(erc20_detected[0].key, "0xtx2:0");
    assert_eq!(erc20_detected[0].amount, "500");

    let swept = db
        .mark_erc20_deposits_swept_for_account_token("base", "acct-a", "0xtoken1")
        .unwrap();
    assert_eq!(swept, vec![("0xtx2:0".to_string(), "500".to_string())]);
    assert_eq!(db.get_detected_erc20_deposits("base").unwrap().len(), 0);

    assert!(db
        .record_erc20_deposit("base", "0xtx3", 1, "acct-a", "200", "0xtoken1", "USDC")
        .unwrap());
    let failed = db
        .mark_erc20_deposits_failed_for_account_token("base", "acct-a", "0xtoken1")
        .unwrap();
    assert_eq!(failed, vec!["0xtx3:1".to_string()]);
    assert!(db.retry_erc20_deposit("base", "0xtx3", 1).unwrap());

    // Sweep bookkeeping.
    assert_eq!(
        db.increment_zero_balance_count("base", "0xtx3:1").unwrap(),
        1
    );
    assert_eq!(
        db.increment_zero_balance_count("base", "0xtx3:1").unwrap(),
        2
    );
    db.set_sweep_tx_hash_for_keys("base", &["0xtx3:1".to_string()], "0xsweep1")
        .unwrap();
    assert_eq!(
        db.increment_sweep_failure_count("base", "0xtx3:1").unwrap(),
        1
    );
    assert_eq!(db.get_sweep_failure_count("base", "0xtx3:1").unwrap(), 1);

    // Deposit queue counts reflect the current mix of detected/failed rows.
    let counts = db.deposit_queue_counts("base").unwrap();
    assert!(counts.has_pending());

    // Webhook delivery lifecycle.
    assert!(db
        .upsert_webhook_delivery("wh1", "deposit", "acct-a", "https://hook.example/a", "{}")
        .unwrap());
    assert!(db
        .upsert_webhook_delivery("wh1", "deposit", "acct-a", "https://hook.example/a", "{}")
        .unwrap()); // still pending -> treated as an update, not a duplicate insert
    let pending = db.get_pending_webhook_delivery_keys(5, 10).unwrap();
    assert!(pending.contains(&("wh1".to_string(), "deposit".to_string())));

    assert!(db
        .claim_webhook_delivery("wh1", "deposit", 9_999_999_999, 5)
        .unwrap());
    let attempts = db
        .record_webhook_attempt("wh1", "deposit", Some(500), Some("boom"), "failed")
        .unwrap();
    assert_eq!(attempts, 1);
    let record = db.get_webhook_delivery("wh1", "deposit").unwrap().unwrap();
    assert_eq!(record.status, "failed");
    assert_eq!(record.last_http_status, Some(500));

    assert!(db.retry_webhook_delivery("wh1", "deposit").unwrap());
    let record = db.get_webhook_delivery("wh1", "deposit").unwrap().unwrap();
    assert_eq!(record.status, "pending");
    assert_eq!(record.attempt_count, 0);
}

#[test]
fn sqlite_full_crud_cycle_regression_guard() {
    // No Docker/env dependency: always runs, proving the shared assertions
    // above are a faithful description of the (unchanged) SQLite backend
    // before we hold the Postgres arm to the same bar.
    let tmp = NamedTempFile::new().unwrap();
    let db = Db::new(tmp.path().to_str().unwrap()).unwrap();
    assert_full_crud_cycle(&db);
}

#[test]
fn postgres_full_crud_cycle_matches_sqlite() {
    if !docker_available() {
        eprintln!("skipping postgres_full_crud_cycle_matches_sqlite: Docker not available");
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    let db = connect_pg(&url, None, None);
    assert_full_crud_cycle(&db);
}

#[test]
fn postgres_concurrent_register_account_auto_allocates_distinct_sequential_indices() {
    if !docker_available() {
        eprintln!(
            "skipping postgres_concurrent_register_account_auto_allocates_distinct_sequential_indices: Docker not available"
        );
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    let db = connect_pg(&url, None, None);

    const N: usize = 16;
    let handles: Vec<_> = (0..N)
        .map(|i| {
            let db = db.clone();
            std::thread::spawn(move || {
                let (index, _address, created) = db
                    .register_account_auto(
                        &format!("concurrent-{i}"),
                        "https://hook.example",
                        |idx| Ok(format!("0xconcurrent{idx}")),
                    )
                    .unwrap();
                assert!(created);
                index
            })
        })
        .collect();

    let mut indices: Vec<u32> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    indices.sort_unstable();
    let expected: Vec<u32> = (0..N as u32).collect();
    assert_eq!(
        indices, expected,
        "N parallel register_account_auto calls must allocate N distinct sequential indices \
         (the atomicity guarantee the SQLite writer thread used to provide, now provided by \
         Postgres's row lock on the next_index UPDATE ... RETURNING)"
    );
}

#[test]
fn postgres_pool_exhaustion_maps_to_write_queue_error() {
    if !docker_available() {
        eprintln!(
            "skipping postgres_pool_exhaustion_maps_to_write_queue_error: Docker not available"
        );
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    // Pool of exactly 1: the first thread's in-flight transaction holds the
    // only connection while the second thread's call blocks on pool.get()
    // until r2d2's connection_timeout (5s, decision D9) fires.
    let db = connect_pg(&url, Some(1), None);

    // Must outlast the backend's fixed 5s pool-acquire timeout (decision D9)
    // so the contender actually times out waiting for the pool's one
    // connection, rather than just queueing behind it and succeeding late.
    let db_holder = db.clone();
    let holder = std::thread::spawn(move || {
        db_holder
            .register_account_auto("holder", "https://hook.example", |idx| {
                std::thread::sleep(Duration::from_secs(7));
                Ok(format!("0xholder{idx}"))
            })
            .unwrap();
    });

    // Give the holder thread a head start so it has acquired the pool's one
    // connection before we try to acquire a second one.
    std::thread::sleep(Duration::from_millis(500));

    let contender = db.register_account_auto("contender", "https://hook.example", |idx| {
        Ok(format!("0xcontender{idx}"))
    });

    holder.join().unwrap();

    let err = contender.expect_err(
        "a second concurrent write against a pool of size 1 must fail while the first \
         write's transaction is in flight",
    );
    let write_queue_err = err.downcast_ref::<WriteQueueError>().expect(
        "pool-exhaustion error must be a WriteQueueError (so api.rs's existing 503 \
                 mapping keeps working unchanged on the Postgres path)",
    );
    assert!(
        matches!(write_queue_err, WriteQueueError::Timeout(_)),
        "expected WriteQueueError::Timeout, got: {write_queue_err:?}"
    );
}

#[test]
fn postgres_health_check_reflects_container_availability() {
    if !docker_available() {
        eprintln!(
            "skipping postgres_health_check_reflects_container_availability: Docker not available"
        );
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (container, url) = start_postgres();
    let db = connect_pg(&url, None, None);

    assert!(
        db.writer_healthy(),
        "writer_healthy() must be true while the container is up"
    );

    container.stop();
    // The pool's acquire timeout (5s) plus a little slack is enough for an
    // in-flight or next `SELECT 1` to observe the outage; writer_healthy()
    // itself only waits up to its own 2s health-check timeout per call, so
    // poll briefly rather than sleeping for the full pool timeout.
    let became_unhealthy = (0..20).any(|_| {
        std::thread::sleep(Duration::from_millis(500));
        !db.writer_healthy()
    });
    assert!(
        became_unhealthy,
        "writer_healthy() must become false once the container is stopped"
    );

    container.start();
    // Docker (at least on Docker Desktop) can remap a dynamically-assigned
    // host port when restarting a stopped container, unlike a real RDS
    // endpoint/port surviving a failover -- so re-derive the URL from the
    // container rather than trusting the pre-outage one, and reconnect with
    // a fresh `Db` (the point being tested is "the service can become
    // healthy again once its target is reachable", i.e. decision D3's ALB
    // health-check semantics, not "this exact process's stale TCP socket
    // magically un-breaks").
    std::thread::sleep(Duration::from_millis(500));
    let became_healthy_again = (0..20).any(|_| {
        let Some(port) = live_host_port(container.id(), 5432) else {
            std::thread::sleep(Duration::from_millis(500));
            return false;
        };
        let recovered_url = format!("postgres://postgres@127.0.0.1:{port}/postgres");
        match Db::new(&recovered_url) {
            Ok(fresh_db) if fresh_db.writer_healthy() => true,
            _ => {
                std::thread::sleep(Duration::from_millis(500));
                false
            }
        }
    });
    assert!(
        became_healthy_again,
        "a fresh Db reconnecting after the container comes back up must observe writer_healthy() == true"
    );
}

#[test]
fn postgres_bootstrap_migration_runs_once_at_connect_and_is_idempotent() {
    if !docker_available() {
        eprintln!(
            "skipping postgres_bootstrap_migration_runs_once_at_connect_and_is_idempotent: Docker not available"
        );
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();

    let sqlite_source = seed_sqlite_source(7, ("base", 12345));
    let sqlite_path = sqlite_source.path().to_str().unwrap().to_string();

    // First connect: Postgres is empty and EVM_MIGRATE_FROM_SQLITE points at
    // a real snapshot -> bootstrap migration must run automatically.
    let db1 = connect_pg(&url, None, Some(&sqlite_path));
    assert_eq!(
        db1.get_account_by_id("seed-user").unwrap(),
        Some((
            0,
            "0xseed".to_string(),
            "https://example.com/webhook".to_string()
        ))
    );
    assert_eq!(db1.get_last_processed_block("base").unwrap(), 12345);
    assert_all_migrated_tables(&url, "after first (bootstrap) connect");

    // Registering a new account continues the migrated next_index counter
    // rather than restarting from 0 (the correctness-critical property: a
    // fresh start from 0 here would mean re-issuing derivation indices and
    // producing duplicate deposit addresses).
    let (next_idx, _addr, created) = db1
        .register_account_auto("post-migration-user", "https://hook.example", |idx| {
            Ok(format!("0xpm{idx}"))
        })
        .unwrap();
    assert!(created);
    assert_eq!(
        next_idx, 7,
        "next_index must continue from the migrated counter, not restart at 0"
    );

    // Second connect against the SAME (now-populated) Postgres instance,
    // with EVM_MIGRATE_FROM_SQLITE still set: must be a no-op (the
    // empty-destination guard skips migration once accounts/next_index
    // already exist), not a duplicate-insert or an overwrite.
    let db2 = connect_pg(&url, None, Some(&sqlite_path));
    assert_eq!(
        db2.get_account_by_id("post-migration-user")
            .unwrap()
            .map(|(idx, ..)| idx),
        Some(7),
        "re-running the bootstrap migration against an already-populated Postgres must not \
         disturb data written after the first migration"
    );
    let (idx_again, _addr, created_again) = db2
        .register_account_auto("post-migration-user", "https://hook.example", |_| {
            panic!("must not re-derive an address for an id already registered before the second connect")
        })
        .unwrap();
    assert_eq!(idx_again, 7);
    assert!(!created_again);

    // Re-running the bootstrap migration must be a true no-op for the other
    // six tables too: still exactly the one seeded row each, not duplicated
    // (which `ON CONFLICT DO NOTHING` should prevent) and not disturbed.
    assert_all_migrated_tables(&url, "after second (idempotent) connect");
}

#[test]
fn postgres_bootstrap_migration_skips_cleanly_when_source_file_missing() {
    if !docker_available() {
        eprintln!(
            "skipping postgres_bootstrap_migration_skips_cleanly_when_source_file_missing: Docker not available"
        );
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();

    // EVM_MIGRATE_FROM_SQLITE points at a file that doesn't exist: startup
    // must proceed normally (logged warning, not a hard failure), leaving a
    // freshly-seeded next_index=0 counter.
    let db = connect_pg(&url, None, Some("/nonexistent/path/wallet.db"));
    let (idx, _addr, created) = db
        .register_account_auto("fresh-user", "https://hook.example", |idx| {
            Ok(format!("0xfresh{idx}"))
        })
        .unwrap();
    assert!(created);
    assert_eq!(
        idx, 0,
        "with no source file present, next_index must start from the fresh seed (0)"
    );
}

#[test]
fn postgres_bootstrap_migration_skips_when_env_var_unset() {
    if !docker_available() {
        eprintln!(
            "skipping postgres_bootstrap_migration_skips_when_env_var_unset: Docker not available"
        );
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();

    // EVM_MIGRATE_FROM_SQLITE unset entirely (the default/non-cutover state):
    // no migration attempt at all.
    let db = connect_pg(&url, None, None);
    assert_eq!(db.get_account_by_id("seed-user").unwrap(), None);
}

#[test]
fn postgres_bootstrap_migration_rolls_back_on_empty_source_guard() {
    if !docker_available() {
        eprintln!(
            "skipping postgres_bootstrap_migration_rolls_back_on_empty_source_guard: Docker not available"
        );
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();

    // A freshly-migrated (schema-only, zero accounts) SQLite file must never
    // be allowed to "successfully" migrate zero rows into Postgres -- that
    // would silently let the service re-issue derivation indices from 0
    // against a Postgres that looks intentionally empty rather than
    // accidentally so. `sqlite_import`'s empty-source guard covers the
    // migration function directly (see its own #[cfg(test)] module); here we
    // confirm the end-to-end effect through the public Db surface: startup
    // must fail loudly, not silently proceed as an empty/legit boot.
    let empty_source = NamedTempFile::new().unwrap();
    {
        let mut conn = RusqliteConnection::open(empty_source.path()).unwrap();
        evmhot::db::apply_pragmas_for_import(&conn).unwrap();
        evmhot::db::migrations().to_latest(&mut conn).unwrap();
    }

    set_pg_env(true, None, Some(empty_source.path().to_str().unwrap()));
    let result = Db::new(&url);
    assert!(
        result.is_err(),
        "connecting with EVM_MIGRATE_FROM_SQLITE pointed at an empty/freshly-seeded source \
         must fail startup, not silently boot against an empty Postgres"
    );
}

/// REQ-RG-3: on an existing store with accounts but no counter row, the
/// counter is seeded above the highest stored derivation index (hashed
/// indices from older registrations can be large, even above 2^31), never at 0.
#[test]
fn postgres_counter_seed_starts_above_existing_hashed_index() {
    if !docker_available() {
        eprintln!(
            "skipping postgres_counter_seed_starts_above_existing_hashed_index: Docker not available"
        );
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();

    const HASHED_INDEX: i64 = 2_147_500_000; // synthetic, above 2^31

    // First connect creates the schema (and seeds an empty store at 0).
    drop(connect_pg(&url, None, None));

    // Simulate a store that has accounts but no counter row.
    {
        let mut client = raw_pg_client(&url);
        client
            .execute(
                "INSERT INTO accounts (id, derivation_index, address, webhook_url)
                 VALUES ('hashed-user', $1, '0xhashed', 'https://hook.example')",
                &[&HASHED_INDEX],
            )
            .unwrap();
        client
            .execute("DELETE FROM state WHERE key = 'next_index'", &[])
            .unwrap();
    }

    // Reconnect: the seed runs against the populated store.
    let db = connect_pg(&url, None, None);
    let (idx, _addr, created) = db
        .register_account_auto("after-seed-user", "https://hook.example", |idx| {
            Ok(format!("0xseed{idx}"))
        })
        .unwrap();
    assert!(created);
    assert!(
        i64::from(idx) > HASHED_INDEX,
        "the next registration must get an index strictly above the highest stored one, got {idx}"
    );
    assert_eq!(i64::from(idx), HASHED_INDEX + 1);
}

// ---------------------------------------------------------------- F-002a

fn f002a_outbox(id: &str, event: &str) -> evmhot::db::OutboxEntry {
    evmhot::db::OutboxEntry {
        id: id.to_string(),
        event: event.to_string(),
        registration_id: "acct-a".to_string(),
        webhook_url: "https://hook.example/a".to_string(),
        payload: format!("{{\"id\":\"{id}\",\"event\":\"{event}\"}}"),
    }
}

fn f002a_token_deposit(
    tx: &str,
    log_index: u64,
    from: Option<&str>,
) -> evmhot::db::NewErc20Deposit {
    evmhot::db::NewErc20Deposit {
        block_number: None,
        block_hash: None,
        chain: "base".to_string(),
        tx_hash: tx.to_string(),
        log_index,
        account_id: "acct-a".to_string(),
        amount: "10".to_string(),
        token_address: "0xtoken1".to_string(),
        token_symbol: "TKN".to_string(),
        from_address: from.map(str::to_string),
    }
}

/// REQ-CL-7 (amendment 0010) on a live `Db`, whichever backend: the stored
/// block, the decimals join, the status filter and insertion-order paging.
fn assert_held_client_list(db: &Db) {
    db.register_account(
        "held-1",
        9001,
        "0xheld1",
        "https://client.example.invalid/d",
    )
    .unwrap();
    db.store_token_metadata("base", "0xtoken1", "TKN", 6, "Token")
        .unwrap();
    for (tx, block) in [("0xh1", Some(77u64)), ("0xh2", None), ("0xh3", Some(78))] {
        let mut d = f002a_token_deposit(tx, 0, Some("0xs"));
        d.account_id = "held-1".to_string();
        d.block_number = block;
        d.block_hash = block.map(|b| format!("0xblock{b}"));
        assert!(db.record_erc20_deposit_atomic(&d, None).unwrap());
    }
    let ids = vec!["held-1".to_string()];
    let all = db
        .client_erc20_deposits(&ids, &["detected"], None, 0, 10)
        .unwrap();
    assert_eq!(
        all.iter().map(|r| r.tx_hash.as_str()).collect::<Vec<_>>(),
        vec!["0xh1", "0xh2", "0xh3"]
    );
    assert_eq!(all[0].block_number, Some(77));
    assert_eq!(all[0].block_hash.as_deref(), Some("0xblock77"));
    assert_eq!(all[1].block_number, None);
    assert_eq!(all[0].token_decimals, Some(6));
    assert_eq!(all[0].address, "0xheld1");
    let page = db
        .client_erc20_deposits(&ids, &["detected"], None, all[0].seq, 1)
        .unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].tx_hash, "0xh2");
    assert!(db
        .client_erc20_deposits(&ids, &["swept"], None, 0, 10)
        .unwrap()
        .is_empty());
    assert!(db.list_registration_urls().unwrap().contains(&(
        "held-1".to_string(),
        "https://client.example.invalid/d".to_string()
    )));
}

/// REQ-WH-7, REQ-WH-9, REQ-SW-10 on a live `Db`, whichever backend.
fn assert_f002a_store_cycle(db: &Db) {
    let native = evmhot::db::NewNativeDeposit {
        chain: "base".to_string(),
        tx_hash: "0xn1".to_string(),
        account_id: "acct-a".to_string(),
        amount: "5".to_string(),
        from_address: Some("0xsender-n".to_string()),
    };
    assert!(db
        .record_native_deposit_atomic(
            &native,
            Some(&f002a_outbox("base:0xn1", "deposit_detected"))
        )
        .unwrap());
    assert!(!db
        .record_native_deposit_atomic(
            &native,
            Some(&f002a_outbox("base:0xn1", "deposit_detected"))
        )
        .unwrap());
    assert_eq!(
        db.get_deposit_from_address("base", "0xn1")
            .unwrap()
            .as_deref(),
        Some("0xsender-n")
    );
    assert!(db
        .get_webhook_delivery("base:0xn1", "deposit_detected")
        .unwrap()
        .is_some());

    let token = f002a_token_deposit("0xt1", 3, Some("0xsender-t"));
    assert!(db
        .record_erc20_deposit_atomic(
            &token,
            Some(&f002a_outbox("base:0xt1:3", "deposit_detected"))
        )
        .unwrap());
    let detected = db.get_detected_erc20_deposits("base").unwrap();
    assert_eq!(detected.len(), 1);
    assert_eq!(detected[0].from_address.as_deref(), Some("0xsender-t"));

    let rec = |tx: &str, log: u64| evmhot::db::SweepRecord {
        sweep_tx_hash: tx.to_string(),
        sweep_block_number: 9,
        sweep_block_hash: "0xblock".to_string(),
        sweep_log_index: log,
        sweep_amount: "10".to_string(),
        sweep_target: Some("0xtarget".to_string()),
    };
    let keys = vec!["0xt1:3".to_string()];
    db.record_sweep("base", &keys, &rec("0xs1", 4)).unwrap();
    db.record_sweep("base", &keys, &rec("0xs2", 5)).unwrap();
    db.record_sweep("base", &keys, &rec("0xs1", 4)).unwrap();
    assert_eq!(
        db.get_sweeps("base", "0xt1:3").unwrap(),
        vec![rec("0xs1", 4), rec("0xs2", 5)]
    );

    let settlements = vec![evmhot::db::Erc20Settlement {
        key: "0xt1:3".to_string(),
        outbox: Some(f002a_outbox("base:0xt1:3", "deposit_swept")),
        notify: Some(evmhot::db::OutboxEntry {
            webhook_url: "https://swap.example/hook".to_string(),
            event: "deposit_swept:notify".to_string(),
            ..f002a_outbox("base:0xt1:3", "deposit_swept")
        }),
    }];
    // One row for the registration webhook, one for the target's notify_url.
    assert_eq!(db.complete_erc20_sweep("base", &settlements).unwrap(), 2);
    assert!(db.get_detected_erc20_deposits("base").unwrap().is_empty());
    assert!(db
        .get_webhook_delivery("base:0xt1:3", "deposit_swept")
        .unwrap()
        .is_some());
    // The copy for the target's notify_url is a separate row, same transaction.
    let note = db
        .get_webhook_delivery("base:0xt1:3", "deposit_swept:notify")
        .unwrap()
        .expect("notify row");
    assert_eq!(note.webhook_url, "https://swap.example/hook");
    assert!(db
        .complete_native_sweep(
            "base",
            "0xn1",
            Some(&f002a_outbox("base:0xn1", "deposit_swept"))
        )
        .unwrap());
    assert!(db.get_detected_deposits("base").unwrap().is_empty());
}

fn seed_account(db: &Db) {
    db.register_account("acct-a", 0, "0xaddr-a", "https://hook.example/a")
        .unwrap();
}

#[test]
fn sqlite_f002a_store_cycle() {
    let tmp = NamedTempFile::new().unwrap();
    let db = Db::new(tmp.path().to_str().unwrap()).unwrap();
    seed_account(&db);
    assert_f002a_store_cycle(&db);
    assert_held_client_list(&db);
}

#[test]
fn postgres_f002a_store_cycle_matches_sqlite() {
    if !docker_available() {
        eprintln!("skipping postgres_f002a_store_cycle_matches_sqlite: Docker not available");
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    let db = connect_pg(&url, None, None);
    seed_account(&db);
    assert_f002a_store_cycle(&db);
    assert_held_client_list(&db);
}

/// An older Postgres store (tables without the F-002a columns) gains them on
/// connect, and its old rows stay readable (nullable columns, no backfill).
#[test]
fn postgres_f002a_schema_upgrades_an_existing_store() {
    if !docker_available() {
        eprintln!(
            "skipping postgres_f002a_schema_upgrades_an_existing_store: Docker not available"
        );
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    {
        let mut client = raw_pg_client(&url);
        client
            .batch_execute(
                "CREATE TABLE erc20_deposits (
                   chain TEXT NOT NULL, tx_hash TEXT NOT NULL, log_index BIGINT NOT NULL,
                   account_id TEXT NOT NULL, amount TEXT NOT NULL, token_address TEXT NOT NULL,
                   token_symbol TEXT NOT NULL, status TEXT NOT NULL,
                   PRIMARY KEY (chain, tx_hash, log_index));
                 INSERT INTO erc20_deposits VALUES ('base', '0xold', 1, 'acct-a', '7', '0xtoken1', 'TKN', 'detected');",
            )
            .unwrap();
    }
    let db = connect_pg(&url, None, None);
    let detected = db.get_detected_erc20_deposits("base").unwrap();
    assert_eq!(detected.len(), 1);
    assert_eq!(detected[0].from_address, None);
}

/// REQ-WH-7 on Postgres: when the outbox write fails, the state change it
/// reports is rolled back with it.
#[test]
fn postgres_req_wh_7_failed_outbox_write_rolls_back_the_state_change() {
    if !docker_available() {
        eprintln!("skipping postgres_req_wh_7_failed_outbox_write_rolls_back_the_state_change: Docker not available");
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    let db = connect_pg(&url, None, None);
    seed_account(&db);
    let token = f002a_token_deposit("0xt1", 3, Some("0xsender-t"));
    db.record_erc20_deposit_atomic(&token, None).unwrap();
    db.record_native_deposit_atomic(
        &evmhot::db::NewNativeDeposit {
            chain: "base".to_string(),
            tx_hash: "0xn0".to_string(),
            account_id: "acct-a".to_string(),
            amount: "5".to_string(),
            from_address: None,
        },
        None,
    )
    .unwrap();

    let mut client = raw_pg_client(&url);
    client
        .batch_execute(
            "CREATE FUNCTION fail_outbox() RETURNS trigger AS $$
             BEGIN RAISE EXCEPTION 'outbox unavailable'; END $$ LANGUAGE plpgsql;
             CREATE TRIGGER fail_outbox BEFORE INSERT ON webhook_deliveries
             FOR EACH ROW EXECUTE FUNCTION fail_outbox();",
        )
        .unwrap();

    // Detection: nothing is stored.
    let fresh = f002a_token_deposit("0xt2", 4, Some("0xsender-t"));
    assert!(db
        .record_erc20_deposit_atomic(
            &fresh,
            Some(&f002a_outbox("base:0xt2:4", "deposit_detected"))
        )
        .is_err());
    assert!(db
        .record_native_deposit_atomic(
            &evmhot::db::NewNativeDeposit {
                chain: "base".to_string(),
                tx_hash: "0xn1".to_string(),
                account_id: "acct-a".to_string(),
                amount: "5".to_string(),
                from_address: None,
            },
            Some(&f002a_outbox("base:0xn1", "deposit_detected")),
        )
        .is_err());
    let detected = db.get_detected_erc20_deposits("base").unwrap();
    assert_eq!(
        detected.len(),
        1,
        "the failed detection left no deposit behind"
    );
    assert_eq!(detected[0].key, "0xt1:3");
    assert_eq!(db.get_detected_deposits("base").unwrap().len(), 1);

    // Sweep completion: nothing is marked swept.
    let settlements = vec![evmhot::db::Erc20Settlement {
        key: "0xt1:3".to_string(),
        outbox: Some(f002a_outbox("base:0xt1:3", "deposit_swept")),
        notify: None,
    }];
    assert!(db.complete_erc20_sweep("base", &settlements).is_err());
    assert!(db
        .complete_native_sweep(
            "base",
            "0xn0",
            Some(&f002a_outbox("base:0xn0", "deposit_swept"))
        )
        .is_err());
    assert_eq!(db.get_detected_erc20_deposits("base").unwrap().len(), 1);
    assert_eq!(db.get_detected_deposits("base").unwrap().len(), 1);

    client
        .batch_execute("DROP TRIGGER fail_outbox ON webhook_deliveries;")
        .unwrap();
    assert_eq!(db.complete_erc20_sweep("base", &settlements).unwrap(), 1);
    assert!(db.get_detected_erc20_deposits("base").unwrap().is_empty());
}

fn assert_registration_refused_at_the_ceiling(db: &Db, set_counter: impl Fn(u64)) {
    let derive = |i: u32| -> anyhow::Result<String> { Ok(format!("0xaddr{i}")) };
    // The last index, 2^32 - 1, is still issued, once.
    set_counter(u64::from(u32::MAX));
    let (index, _, created) = db
        .register_account_auto("last", "https://x", derive)
        .unwrap();
    assert_eq!((index, created), (u32::MAX, true));

    // The counter is now 2^32: refused, never wrapped.
    let err = db
        .register_account_auto("one-too-many", "https://x", derive)
        .unwrap_err();
    assert!(err.to_string().contains("REQ-RG-5"), "{err}");
    assert!(db.get_account_by_id("one-too-many").unwrap().is_none());
    // Refusing again is stable (the counter did not move).
    assert!(db
        .register_account_auto("one-too-many", "https://x", derive)
        .is_err());
    // A repeated registration of an existing id still answers.
    let (index, _, created) = db
        .register_account_auto("last", "https://x", derive)
        .unwrap();
    assert_eq!((index, created), (u32::MAX, false));
}

#[test]
fn sqlite_req_rg_5_registration_at_2_pow_32_is_refused() {
    let tmp = NamedTempFile::new().unwrap();
    let path = tmp.path().to_str().unwrap().to_string();
    let db = Db::new(&path).unwrap();
    assert_registration_refused_at_the_ceiling(&db, |value| {
        let conn = RusqliteConnection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO state (key, value) VALUES ('next_index', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [value.to_string()],
        )
        .unwrap();
    });
}

#[test]
fn postgres_req_rg_5_registration_at_2_pow_32_is_refused() {
    if !docker_available() {
        eprintln!(
            "skipping postgres_req_rg_5_registration_at_2_pow_32_is_refused: Docker not available"
        );
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    let db = connect_pg(&url, None, None);
    assert_registration_refused_at_the_ceiling(&db, |value| {
        let mut client = raw_pg_client(&url);
        client
            .execute(
                "UPDATE state SET value = $1 WHERE key = 'next_index'",
                &[&value.to_string()],
            )
            .unwrap();
    });
}

/// Detected deposits come back in insertion order (the first of a group keys
/// its counters), intents settle atomically, and the retry route moves
/// `needs_review` back to `detected`. Same on both backends.
fn assert_order_intents_and_review(db: &Db) {
    // Inserted in reverse hash order, so a primary-key order would differ.
    for (i, tx) in ["0xfff", "0xccc", "0xeee", "0xaaa", "0xddd"]
        .iter()
        .enumerate()
    {
        db.record_erc20_deposit_atomic(&f002a_token_deposit(tx, i as u64, Some("0xs")), None)
            .unwrap();
    }
    let keys: Vec<String> = db
        .get_detected_erc20_deposits("base")
        .unwrap()
        .into_iter()
        .map(|d| d.key)
        .collect();
    assert_eq!(
        keys,
        ["0xfff:0", "0xccc:1", "0xeee:2", "0xaaa:3", "0xddd:4"]
    );

    let group = vec!["0xfff:0".to_string(), "0xccc:1".to_string()];
    let id = db
        .create_sweep_intent(&evmhot::db::NewSweepIntent {
            chain: "base".to_string(),
            account_id: "acct-a".to_string(),
            address: "0xaddr-a".to_string(),
            token_address: "0xtoken1".to_string(),
            group_key: "gk".to_string(),
            keys: group.clone(),
            part_index: 0,
            amount: "20".to_string(),
            target: "0xtarget".to_string(),
        })
        .unwrap();
    assert!(db.pending_sweep_intents("base", &group).unwrap().len() == 1);
    assert!(db
        .pending_sweep_intents("base", &["0xaaa:3".to_string()])
        .unwrap()
        .is_empty());
    db.set_sweep_intent_tx(id, "0xhash").unwrap();
    assert_eq!(db.bump_sweep_intent_passes(id).unwrap(), 1);
    let pending = db.pending_sweep_intents("base", &group).unwrap();
    assert_eq!(pending[0].tx_hash.as_deref(), Some("0xhash"));
    assert_eq!(pending[0].keys, group);

    let rec = evmhot::db::SweepRecord {
        sweep_tx_hash: "0xhash".to_string(),
        sweep_block_number: 3,
        sweep_block_hash: "0xb".to_string(),
        sweep_log_index: 9,
        sweep_amount: "20".to_string(),
        sweep_target: Some("0xtarget".to_string()),
    };
    db.settle_sweep_intent("base", id, &group, &rec, &[])
        .unwrap();
    assert!(db.pending_sweep_intents("base", &group).unwrap().is_empty());
    assert_eq!(db.get_sweeps("base", "0xccc:1").unwrap(), vec![rec]);

    // F-002a review: the first block a nonce was seen used sticks; intents are
    // listed by state; a watched verdict moves on; a wrongly reviewed deposit is
    // released.
    let gid = db
        .create_sweep_intent(&evmhot::db::NewSweepIntent {
            chain: "base".to_string(),
            account_id: "acct-a".to_string(),
            address: "0xaddr-a".to_string(),
            token_address: "0xtoken1".to_string(),
            group_key: "g2".to_string(),
            keys: vec!["0xeee:2".to_string()],
            part_index: 0,
            amount: "1".to_string(),
            target: "0xtarget".to_string(),
        })
        .unwrap();
    assert_eq!(db.note_nonce_used_block(gid, 500).unwrap(), 500);
    assert_eq!(db.note_nonce_used_block(gid, 900).unwrap(), 500);
    db.finish_sweep_intent(gid, "review_gone").unwrap();
    assert_eq!(
        db.sweep_intents_in_state("base", "review_gone")
            .unwrap()
            .len(),
        1
    );
    assert!(db.all_pending_sweep_intents("base").unwrap().is_empty());
    db.mark_erc20_deposits_needs_review_for_keys("base", &["0xeee:2".to_string()], "sweep_review")
        .unwrap();
    assert_eq!(db.get_detected_erc20_deposits("base").unwrap().len(), 4);
    db.release_review_deposits_for_keys("base", &["0xeee:2".to_string()], false)
        .unwrap();
    assert_eq!(db.get_detected_erc20_deposits("base").unwrap().len(), 5);
    db.move_sweep_intent(gid, "review_gone", "review").unwrap();
    assert!(db
        .sweep_intents_in_state("base", "review_gone")
        .unwrap()
        .is_empty());

    // A watched sweep whose receipt turns up late: one transaction records it,
    // releases its deposit, and releases the address's balance_shortfall deposits
    // of the same token. The block of the verdict is where the watch starts.
    let wid = db
        .create_sweep_intent(&evmhot::db::NewSweepIntent {
            chain: "base".to_string(),
            account_id: "acct-a".to_string(),
            address: "0xaddr-a".to_string(),
            token_address: "0xtoken1".to_string(),
            group_key: "g3".to_string(),
            keys: vec!["0xddd:4".to_string()],
            part_index: 0,
            amount: "10".to_string(),
            target: "0xtarget".to_string(),
        })
        .unwrap();
    db.mark_review_gone(wid, 777).unwrap();
    let watched = db.sweep_intents_in_state("base", "review_gone").unwrap();
    assert_eq!((watched[0].gone_block, watched[0].reviewed), (777, true));
    db.mark_erc20_deposits_needs_review_for_keys("base", &["0xddd:4".to_string()], "sweep_review")
        .unwrap();
    db.mark_erc20_deposits_needs_review_for_keys(
        "base",
        &["0xfff:0".to_string()],
        "balance_shortfall",
    )
    .unwrap();
    let late = evmhot::db::SweepRecord {
        sweep_tx_hash: "0xlate".to_string(),
        sweep_block_number: 4,
        sweep_block_hash: "0xb2".to_string(),
        sweep_log_index: 1,
        sweep_amount: "10".to_string(),
        sweep_target: Some("0xtarget".to_string()),
    };
    let released = db
        .settle_reviewed_sweep_intent(
            "base",
            wid,
            &["0xddd:4".to_string()],
            &late,
            "acct-a",
            "0xtoken1",
        )
        .unwrap();
    assert_eq!(released, 1, "the shortfall deposit");
    assert!(db
        .sweep_intents_in_state("base", "review_gone")
        .unwrap()
        .is_empty());
    assert_eq!(db.get_review_kind("base", "0xddd:4").unwrap(), None);
    assert_eq!(db.get_review_kind("base", "0xfff:0").unwrap(), None);
    assert_eq!(db.get_sweeps("base", "0xddd:4").unwrap(), vec![late]);
    assert_eq!(db.get_detected_erc20_deposits("base").unwrap().len(), 5);

    // needs_review is out of the detected queue, counted, and retried only by
    // the retry call.
    let review = vec!["0xaaa:3".to_string()];
    db.mark_erc20_deposits_needs_review_for_keys("base", &review, "sweep_review")
        .unwrap();
    assert_eq!(
        db.get_review_kind("base", "0xaaa:3").unwrap().as_deref(),
        Some("sweep_review")
    );
    assert_eq!(
        db.deposit_queue_counts("base").unwrap().erc20_needs_review,
        1
    );
    assert_eq!(db.get_detected_erc20_deposits("base").unwrap().len(), 4);
    assert!(db.retry_erc20_deposit("base", "0xaaa", 3).unwrap());
    assert_eq!(db.get_detected_erc20_deposits("base").unwrap().len(), 5);
    assert_eq!(db.get_review_kind("base", "0xaaa:3").unwrap(), None);
}

#[test]
fn sqlite_detected_order_intents_and_review() {
    let tmp = NamedTempFile::new().unwrap();
    let db = Db::new(tmp.path().to_str().unwrap()).unwrap();
    seed_account(&db);
    assert_order_intents_and_review(&db);
}

#[test]
fn postgres_detected_order_is_stable() {
    if !docker_available() {
        eprintln!("skipping postgres_detected_order_is_stable: Docker not available");
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    let db = connect_pg(&url, None, None);
    seed_account(&db);
    assert_order_intents_and_review(&db);
}

/// `information_schema.columns` of the public schema, as a sortable snapshot.
fn column_snapshot(client: &mut postgres::Client) -> Vec<String> {
    client
        .query(
            "SELECT table_name || '.' || column_name || ':' || data_type || ':' ||
                    COALESCE(column_default, '-') || ':' || is_nullable
             FROM information_schema.columns WHERE table_schema = 'public'
             ORDER BY table_name, column_name",
            &[],
        )
        .unwrap()
        .into_iter()
        .map(|r| r.get(0))
        .collect()
}

/// The schema upgrade, from production's actual tables (read 2026-11-09), not
/// from an older evmhot schema: every row survives, the new columns are NULL or
/// defaulted, the new tables exist empty, and a second start changes nothing.
#[test]
fn postgres_f002a_upgrades_the_production_ledger_schema() {
    if !docker_available() {
        eprintln!(
            "skipping postgres_f002a_upgrades_the_production_ledger_schema: Docker not available"
        );
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    {
        let mut client = raw_pg_client(&url);
        client
            .batch_execute(include_str!("fixtures/prod_ledger_schema_2026-11-09.sql"))
            .unwrap();
        client
            .batch_execute(
                "INSERT INTO accounts VALUES ('acct-1', 5, '0xa1', 'https://hook.example/a');
                 INSERT INTO accounts VALUES ('acct-2', 2147500000, '0xa2', 'https://hook.example/b');
                 INSERT INTO deposits VALUES ('polygon', '0xnative1', 'acct-1', '1000', 'swept');
                 INSERT INTO erc20_deposits VALUES ('polygon', '0xerc1', 0, 'acct-1', '50', '0xtok', 'USDT', 'swept');
                 INSERT INTO erc20_deposits VALUES ('polygon', '0xerc2', 3, 'acct-2', '70', '0xtok', 'USDT', 'failed');
                 INSERT INTO state VALUES ('next_index', '6');
                 INSERT INTO state VALUES ('last_block:polygon', '123456');
                 INSERT INTO sweep_meta VALUES ('polygon', '0xerc1', 0, '0xsweep1', 2);
                 INSERT INTO token_metadata VALUES ('polygon', '0xtok', 'USDT', 6, 'Tether');
                 INSERT INTO webhook_deliveries VALUES ('polygon:0xerc1:0', 'deposit_swept', 'acct-1',
                   'https://hook.example/a', '{\"k\":1}', 'delivered', 1, 200, NULL, NULL, 1700000000);",
            )
            .unwrap();
    }

    // First start: the normal schema bootstrap.
    let db = connect_pg(&url, None, None);
    let mut client = raw_pg_client(&url);
    let after_first = column_snapshot(&mut client);
    let count = |client: &mut postgres::Client, table: &str| -> i64 {
        client
            .query_one(&format!("SELECT COUNT(*) FROM {table}"), &[])
            .unwrap()
            .get(0)
    };
    for (table, n) in [
        ("accounts", 2),
        ("deposits", 1),
        ("erc20_deposits", 2),
        ("state", 2),
        ("sweep_meta", 1),
        ("token_metadata", 1),
        ("webhook_deliveries", 1),
        // New tables, empty.
        ("sweeps", 0),
        ("sweep_intents", 0),
        ("sweep_alerts", 0),
        // F-005 (V6): the cctp_burn store, empty.
        ("deposit_routes", 0),
        ("sender_verdicts", 0),
        ("cctp_parts", 0),
        ("cctp_relay_intents", 0),
    ] {
        assert_eq!(count(&mut client, table), n, "{table} after the upgrade");
    }

    // Row values survived exactly; the new columns are NULL.
    let deposit = client
        .query_one(
            "SELECT account_id, amount, status, from_address, review_kind FROM deposits",
            &[],
        )
        .unwrap();
    assert_eq!(deposit.get::<_, String>(0), "acct-1");
    assert_eq!(deposit.get::<_, String>(1), "1000");
    assert_eq!(deposit.get::<_, String>(2), "swept");
    assert_eq!(deposit.get::<_, Option<String>>(3), None);
    assert_eq!(deposit.get::<_, Option<String>>(4), None);
    let erc = client
        .query(
            "SELECT tx_hash, amount, status, from_address, review_kind, seq
             FROM erc20_deposits ORDER BY tx_hash",
            &[],
        )
        .unwrap();
    assert_eq!(erc[0].get::<_, String>(2), "swept");
    assert_eq!(erc[1].get::<_, String>(2), "failed");
    for r in &erc {
        assert_eq!(r.get::<_, Option<String>>(3), None, "from_address NULL");
        assert_eq!(r.get::<_, Option<String>>(4), None, "review_kind NULL");
    }
    assert_ne!(
        erc[0].get::<_, i64>(5),
        erc[1].get::<_, i64>(5),
        "seq is filled in"
    );
    let meta = client
        .query_one(
            "SELECT sweep_tx_hash, zero_balance_retry_count FROM sweep_meta",
            &[],
        )
        .unwrap();
    assert_eq!(meta.get::<_, String>(0), "0xsweep1");
    assert_eq!(meta.get::<_, i64>(1), 2);
    let hook = client
        .query_one(
            "SELECT status, payload, updated_at FROM webhook_deliveries",
            &[],
        )
        .unwrap();
    assert_eq!(hook.get::<_, String>(0), "delivered");
    assert_eq!(hook.get::<_, i64>(2), 1700000000);

    // The store works on it: reads through the API, the counter continues, and a
    // new deposit records with its sender and the new columns.
    assert_eq!(db.get_account_by_id("acct-1").unwrap().unwrap().1, "0xa1");
    assert!(db
        .get_detected_erc20_deposits("polygon")
        .unwrap()
        .is_empty());
    let (index, _, created) = db
        .register_account_auto("acct-3", "https://hook.example/c", |i| {
            Ok(format!("0xnew{i}"))
        })
        .unwrap();
    assert_eq!((index, created), (6, true));
    db.record_erc20_deposit_atomic(&f002a_token_deposit("0xnew", 1, Some("0xs")), None)
        .unwrap();
    assert_eq!(db.get_detected_erc20_deposits("base").unwrap().len(), 1);
    // The upgraded tables took the unique index on open sweep intents too.
    let idx: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM pg_indexes WHERE indexname = 'uq_sweep_intents_open'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(idx, 1);
    drop(db);

    // Second start: a no-op (same columns, defaults, and rows).
    let before_rows: Vec<i64> = [
        "accounts",
        "deposits",
        "erc20_deposits",
        "state",
        "webhook_deliveries",
    ]
    .iter()
    .map(|t| count(&mut client, t))
    .collect();
    let after_columns_before = column_snapshot(&mut client);
    assert_eq!(after_first, after_columns_before);
    let db = connect_pg(&url, None, None);
    let after_rows: Vec<i64> = [
        "accounts",
        "deposits",
        "erc20_deposits",
        "state",
        "webhook_deliveries",
    ]
    .iter()
    .map(|t| count(&mut client, t))
    .collect();
    assert_eq!(before_rows, after_rows);
    assert_eq!(
        column_snapshot(&mut client),
        after_first,
        "a second start changes no column"
    );
    drop(db);
}

// ---------------------------------------------------------------- F-005

mod f005 {
    use super::*;
    use evmhot::cctp_routes::{plan_deposit_route, refuse_config_change};
    use evmhot::config::{parse_chains_toml, ChainConfig};
    use evmhot::db::{
        AttestationRecord, BurnRecord, CctpParams, DepositRoute, IntentTx, MintRecord, NewCctpPart,
        NewRelayIntent, NewSweepIntent, PartState, Route, RouteChange, SenderVerdict,
    };

    pub const BASE_USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
    const CLIENT: &str = "https://client.example.invalid/hooks/reserve";
    const STRANGER: &str = "https://client.example.invalid/hooks/third";

    fn chains(replace: &[(&str, &str)]) -> Vec<ChainConfig> {
        let mut toml = include_str!("fixtures/cctp_burn/valid.toml").to_string();
        for (from, to) in replace {
            assert!(toml.contains(from), "fixture lacks {from}");
            toml = toml.replace(from, to);
        }
        parse_chains_toml(&toml).unwrap()
    }

    /// The fixture with one more client listed: a change to `clients`.
    fn chains_with_more_clients() -> Vec<ChainConfig> {
        chains(&[(
            "clients = [\"https://client.example.invalid/hooks/reserve\"]",
            "clients = [\"https://client.example.invalid/hooks/reserve\", \
             \"https://client.example.invalid/hooks/other\"]",
        )])
    }

    fn usdc_deposit(db: &Db, tx: &str, log_index: u64) -> String {
        db.record_erc20_deposit_atomic(
            &evmhot::db::NewErc20Deposit {
                block_number: None,
                block_hash: None,
                chain: "base".to_string(),
                tx_hash: tx.to_string(),
                log_index,
                account_id: "acct-a".to_string(),
                amount: "30000000".to_string(),
                token_address: BASE_USDC.to_string(),
                token_symbol: "USDC".to_string(),
                from_address: Some("0xsender".to_string()),
            },
            None,
        )
        .unwrap();
        format!("{tx}:{log_index}")
    }

    /// A burn intent for a deposit; `n` keeps the address (and so the open-intent
    /// rule) apart between intents.
    fn burn_intent(db: &Db, key: &str, part_index: u64, n: u32) -> i64 {
        db.create_sweep_intent(&NewSweepIntent {
            chain: "base".to_string(),
            account_id: format!("acct-burn-{n}"),
            address: format!("0xdeposit-{n}"),
            token_address: BASE_USDC.to_string(),
            group_key: format!("g-{key}-{part_index}"),
            keys: vec![key.to_string()],
            part_index,
            amount: "10000000".to_string(),
            target: "0xminter".to_string(),
        })
        .unwrap()
    }

    fn params() -> CctpParams {
        CctpParams {
            token_messenger: "0x28b5a0e9c621a5badaa536219b3a228c8168cf5d".to_string(),
            message_transmitter: "0x81d40f21f12a8f0e3252bccb954d722d4c464b64".to_string(),
            destination: "polygon".to_string(),
            destination_token: "0x3c499c542cef5e3811e1192ce70d8cc03d5c3359".to_string(),
            mint_recipient: "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            source_domain: 6,
            destination_domain: 7,
            attestation_url: "https://attestation.example.invalid".to_string(),
            min_finality_threshold: 2000,
            max_fee: "0".to_string(),
        }
    }

    fn new_part(key: &str, part_index: u64, intent: i64) -> NewCctpPart {
        NewCctpPart {
            chain: "base".to_string(),
            deposit_key: key.to_string(),
            part_index,
            amount: "10000000".to_string(),
            burn_intent_id: intent,
            dest_head: 777_000,
            params: params(),
        }
    }

    fn burn() -> BurnRecord {
        BurnRecord {
            tx_hash: "0xburn".to_string(),
            block_number: 41,
            block_hash: "0xburnblock".to_string(),
            accepted_at: 1_700_000_000,
            message: "0xburnmessage".to_string(),
        }
    }

    fn attestation(nonce: &str, message: &str) -> AttestationRecord {
        AttestationRecord {
            message: message.to_string(),
            message_hash: format!("{message}-hash"),
            nonce: nonce.to_string(),
            expiration_block: 0,
            attestation: format!("{message}-att"),
        }
    }

    fn mint() -> MintRecord {
        MintRecord {
            tx_hash: "0xmint".to_string(),
            block_number: 9_000,
            block_hash: "0xmintblock".to_string(),
            log_index: 12,
            amount: "10000000".to_string(),
        }
    }

    fn tx(hash: &str) -> IntentTx {
        IntentTx {
            hash: hash.to_string(),
            raw: format!("0xraw{hash}"),
            max_fee: "100".to_string(),
            max_priority: "2".to_string(),
        }
    }

    /// REQ-SW-19: a route is stored when the first sweep is planned and stays.
    pub fn assert_routes_and_verdicts(db: &Db) {
        let key = usdc_deposit(db, "0xroute", 0);
        assert_eq!(db.get_deposit_route("base", &key).unwrap(), None);

        let reserve = DepositRoute::cctp_burn("{\"clients\":[\"a\"]}");
        let fix = db
            .fix_deposit_route("base", &key, BASE_USDC, &reserve)
            .unwrap();
        assert_eq!(
            (fix.effective.clone(), fix.change),
            (reserve.clone(), RouteChange::Recorded)
        );
        assert_eq!(
            db.get_deposit_route("base", &key).unwrap(),
            Some(reserve.clone())
        );
        let fix = db
            .fix_deposit_route("base", &key, BASE_USDC, &reserve)
            .unwrap();
        assert_eq!(fix.change, RouteChange::Unchanged);

        // No part was ever burned: the registration's current route applies.
        let fix = db
            .fix_deposit_route("base", &key, BASE_USDC, &DepositRoute::others())
            .unwrap();
        assert_eq!(
            fix.change,
            RouteChange::Replaced {
                from: reserve.clone()
            }
        );
        assert_eq!(fix.effective, DepositRoute::others());
        // An `others` route is never moved.
        let fix = db
            .fix_deposit_route("base", &key, BASE_USDC, &reserve)
            .unwrap();
        assert_eq!(fix.change, RouteChange::Kept);
        assert_eq!(fix.effective, DepositRoute::others());

        // A cctp_burn route with a part (burning or later) is fixed.
        let key2 = usdc_deposit(db, "0xroute", 1);
        db.fix_deposit_route("base", &key2, BASE_USDC, &reserve)
            .unwrap();
        let intent = burn_intent(db, &key2, 0, 1);
        let part = db.create_cctp_part(&new_part(&key2, 0, intent)).unwrap();
        let fix = db
            .fix_deposit_route("base", &key2, BASE_USDC, &DepositRoute::others())
            .unwrap();
        assert_eq!(fix.change, RouteChange::Kept);
        assert_eq!(fix.effective, reserve);
        // ... until the part is abandoned: then it never burned.
        assert!(db.abandon_cctp_part(part).unwrap());
        let fix = db
            .fix_deposit_route("base", &key2, BASE_USDC, &DepositRoute::others())
            .unwrap();
        assert!(matches!(fix.change, RouteChange::Replaced { .. }));

        // REQ-SW-17: one verdict per deposit, decided once.
        assert_eq!(db.get_sender_verdict("base", &key).unwrap(), None);
        assert_eq!(
            db.record_sender_verdict("base", &key, SenderVerdict::Delegation)
                .unwrap(),
            SenderVerdict::Delegation
        );
        assert_eq!(
            db.record_sender_verdict("base", &key, SenderVerdict::Contract)
                .unwrap(),
            SenderVerdict::Delegation,
            "the first verdict stands"
        );
        assert_eq!(
            db.get_sender_verdict("base", &key).unwrap(),
            Some(SenderVerdict::Delegation)
        );
        assert_eq!(db.get_sender_verdict("base", &key2).unwrap(), None);
        // Each verdict value round-trips; the key is the network and the deposit.
        assert_eq!(
            db.record_sender_verdict("base", &key2, SenderVerdict::Empty)
                .unwrap(),
            SenderVerdict::Empty
        );
        assert_eq!(
            db.record_sender_verdict("polygon", &key2, SenderVerdict::Contract)
                .unwrap(),
            SenderVerdict::Contract
        );
        assert!(!SenderVerdict::Contract.may_burn() && SenderVerdict::Empty.may_burn());
    }

    /// REQ-SW-16, REQ-SW-18: a part from its burn intent to its mint.
    pub fn assert_part_lifecycle(db: &Db) {
        let key = usdc_deposit(db, "0xpart", 0);
        let reserve = DepositRoute::cctp_burn("{}");
        db.fix_deposit_route("base", &key, BASE_USDC, &reserve)
            .unwrap();
        assert!(db.committed_cctp_deposits(None, None).unwrap().is_empty());

        let i0 = burn_intent(db, &key, 0, 10);
        let p0 = db.create_cctp_part(&new_part(&key, 0, i0)).unwrap();
        let part = db.get_cctp_part(p0).unwrap().unwrap();
        assert_eq!(part.state, PartState::Burning);
        assert_eq!((part.dest_head, part.part_index), (777_000, 0));
        assert_eq!(part.params, params());
        assert_eq!(
            (
                part.burn.clone(),
                part.attestation.clone(),
                part.mint.clone()
            ),
            (None, None, None)
        );
        assert!(!part.state.in_flight());
        // A burn that may be signed commits the deposit.
        let committed = db
            .committed_cctp_deposits(Some("base"), Some(BASE_USDC))
            .unwrap();
        assert_eq!(committed.len(), 1);
        assert_eq!(
            (&committed[0].deposit_key, &committed[0].target_snapshot),
            (&key, &"{}".to_string())
        );
        assert!(db
            .committed_cctp_deposits(Some("polygon"), None)
            .unwrap()
            .is_empty());
        assert!(db
            .committed_cctp_deposits(None, Some("0xother"))
            .unwrap()
            .is_empty());

        // One part per burn intent, one live part per (deposit, part index).
        assert!(db.create_cctp_part(&new_part(&key, 5, i0)).is_err());
        let i0b = burn_intent(db, &key, 0, 11);
        assert!(db.create_cctp_part(&new_part(&key, 0, i0b)).is_err());

        // States move in order only.
        let a = attestation("0xnonce0", "msg-1");
        assert!(
            !db.record_cctp_attestation(p0, &a).unwrap(),
            "not burned yet"
        );
        assert!(!db.record_cctp_mint(p0, &mint()).unwrap());
        assert!(db.mark_cctp_part_burned(p0, &burn()).unwrap());
        assert!(!db.mark_cctp_part_burned(p0, &burn()).unwrap(), "once");
        assert!(
            !db.abandon_cctp_part(p0).unwrap(),
            "a burned part is not abandoned"
        );
        let part = db.get_cctp_part(p0).unwrap().unwrap();
        assert_eq!((part.state, part.burn), (PartState::Burned, Some(burn())));
        assert!(part.state.in_flight());
        assert!(
            !db.record_cctp_mint(p0, &mint()).unwrap(),
            "mint needs the attestation"
        );

        assert!(db.record_cctp_attestation(p0, &a).unwrap());
        let part = db.get_cctp_part(p0).unwrap().unwrap();
        assert_eq!(part.state, PartState::Attested);
        assert_eq!(
            (part.attestation.clone(), part.reattestations),
            (Some(a.clone()), 0)
        );
        // A re-attestation replaces the message and counts.
        let again = AttestationRecord {
            expiration_block: 5_000,
            ..attestation("0xnonce0", "msg-2")
        };
        assert!(db.record_cctp_attestation(p0, &again).unwrap());
        let part = db.get_cctp_part(p0).unwrap().unwrap();
        assert_eq!(
            (part.attestation.clone(), part.reattestations),
            (Some(again), 1)
        );

        // A nonce belongs to one part.
        let i1 = burn_intent(db, &key, 1, 12);
        let p1 = db.create_cctp_part(&new_part(&key, 1, i1)).unwrap();
        assert!(db.mark_cctp_part_burned(p1, &burn()).unwrap());
        assert!(db
            .record_cctp_attestation(p1, &attestation("0xnonce0", "msg-x"))
            .is_err());
        assert!(db
            .record_cctp_attestation(p1, &attestation("0xnonce1", "msg-y"))
            .unwrap());

        assert_eq!(
            db.cctp_parts_in_state("base", PartState::Attested)
                .unwrap()
                .iter()
                .map(|p| p.id)
                .collect::<Vec<_>>(),
            [p0, p1]
        );
        assert_eq!(db.cctp_parts_for_deposit("base", &key).unwrap().len(), 2);

        // The mint settles a part; the deposit stays committed while parts are owed.
        assert!(db.record_cctp_mint(p0, &mint()).unwrap());
        assert!(!db.record_cctp_mint(p0, &mint()).unwrap());
        let part = db.get_cctp_part(p0).unwrap().unwrap();
        assert_eq!((part.state, part.mint), (PartState::Minted, Some(mint())));
        assert!(!part.state.in_flight());
        assert_eq!(db.committed_cctp_deposits(None, None).unwrap().len(), 1);
        // Once the deposit is swept (every part minted) it is committed no more.
        db.mark_erc20_deposits_swept_for_keys("base", std::slice::from_ref(&key))
            .unwrap();
        assert!(db.committed_cctp_deposits(None, None).unwrap().is_empty());

        // An abandoned part frees its index for the next burn.
        let key2 = usdc_deposit(db, "0xpart", 1);
        db.fix_deposit_route("base", &key2, BASE_USDC, &reserve)
            .unwrap();
        let ia = burn_intent(db, &key2, 0, 13);
        let pa = db.create_cctp_part(&new_part(&key2, 0, ia)).unwrap();
        assert!(db.abandon_cctp_part(pa).unwrap());
        assert!(db.committed_cctp_deposits(None, None).unwrap().is_empty());
        let ib = burn_intent(db, &key2, 0, 14);
        db.create_cctp_part(&new_part(&key2, 0, ib)).unwrap();
        assert_eq!(db.committed_cctp_deposits(None, None).unwrap().len(), 1);

        // INV-5: a burn that landed but failed its check is `landed`: committed,
        // never abandoned or accepted by the automatic paths, and its route is fixed.
        let key3 = usdc_deposit(db, "0xlanded", 2);
        db.fix_deposit_route("base", &key3, BASE_USDC, &reserve)
            .unwrap();
        let il = burn_intent(db, &key3, 0, 15);
        let pl = db.create_cctp_part(&new_part(&key3, 0, il)).unwrap();
        let landed = BurnRecord {
            message: String::new(),
            ..burn()
        };
        assert!(db.mark_cctp_part_landed(pl, &landed).unwrap());
        assert!(!db.mark_cctp_part_landed(pl, &landed).unwrap(), "once");
        assert!(!db.abandon_cctp_part(pl).unwrap());
        assert!(!db.mark_cctp_part_burned(pl, &burn()).unwrap());
        let part = db.get_cctp_part(pl).unwrap().unwrap();
        assert_eq!((part.state, part.burn), (PartState::Landed, Some(landed)));
        assert!(!part.state.in_flight());
        assert!(db.cctp_deposit_committed("base", &key3).unwrap());
        assert_eq!(
            db.fix_deposit_route("base", &key3, BASE_USDC, &DepositRoute::others())
                .unwrap()
                .change,
            RouteChange::Kept
        );
        assert_eq!(db.committed_cctp_deposits(None, None).unwrap().len(), 2);
        // A landed part, or a burning one, never makes a deposit `burned`.
        assert!(!db.mark_erc20_deposit_burned("base", &key3).unwrap());
        assert!(!db.mark_erc20_deposit_burned("base", &key2).unwrap());

        // Amendment 0008 A2: parts in flight, nothing left to burn: `burned`, once,
        // and still committed until its mints settle it.
        let key4 = usdc_deposit(db, "0xburned", 3);
        db.fix_deposit_route("base", &key4, BASE_USDC, &reserve)
            .unwrap();
        assert!(
            !db.mark_erc20_deposit_burned("base", &key4).unwrap(),
            "no part"
        );
        let i4 = burn_intent(db, &key4, 0, 16);
        let p4 = db.create_cctp_part(&new_part(&key4, 0, i4)).unwrap();
        assert!(db.mark_cctp_part_burned(p4, &burn()).unwrap());
        assert_eq!(
            db.get_erc20_deposit_status("base", &key4)
                .unwrap()
                .as_deref(),
            Some("detected")
        );
        assert!(db.mark_erc20_deposit_burned("base", &key4).unwrap());
        assert!(
            !db.mark_erc20_deposit_burned("base", &key4).unwrap(),
            "once"
        );
        assert_eq!(
            db.get_erc20_deposit_status("base", &key4)
                .unwrap()
                .as_deref(),
            Some("burned")
        );
        assert!(!db
            .get_detected_erc20_deposits("base")
            .unwrap()
            .iter()
            .any(|d| d.key == key4));
        assert!(db
            .committed_cctp_deposits(None, None)
            .unwrap()
            .iter()
            .any(|d| d.deposit_key == key4));
        // One read for several deposits' parts; the tokens that have parts.
        let batch = db
            .cctp_parts_for_deposits("base", &[key3.clone(), key4.clone(), "0xnone:9".into()])
            .unwrap();
        assert_eq!(
            batch.iter().map(|p| p.id).collect::<Vec<_>>(),
            [pl, p4],
            "oldest first"
        );
        assert!(db.cctp_parts_for_deposits("base", &[]).unwrap().is_empty());
        assert_eq!(
            db.tokens_with_cctp_parts("base").unwrap(),
            [BASE_USDC.to_lowercase()]
        );
        assert!(db.tokens_with_cctp_parts("polygon").unwrap().is_empty());
        // No other path moves a burned deposit: not to review, failed or swept.
        let keys4 = std::slice::from_ref(&key4);
        db.mark_erc20_deposits_needs_review_for_keys("base", keys4, "sweep_review")
            .unwrap();
        db.mark_erc20_deposits_failed_for_keys("base", keys4)
            .unwrap();
        db.mark_erc20_deposits_swept_for_keys("base", keys4)
            .unwrap();
        assert_eq!(
            db.get_erc20_deposit_status("base", &key4)
                .unwrap()
                .as_deref(),
            Some("burned")
        );
    }

    /// REQ-SW-18: relay intents never change their part; one open per destination.
    pub fn assert_relay_intents(db: &Db) {
        let key = usdc_deposit(db, "0xrelay", 0);
        let i0 = burn_intent(db, &key, 0, 20);
        let p0 = db.create_cctp_part(&new_part(&key, 0, i0)).unwrap();
        let i1 = burn_intent(db, &key, 1, 21);
        let p1 = db.create_cctp_part(&new_part(&key, 1, i1)).unwrap();
        let relayer = "0xrelayer";

        assert_eq!(db.open_cctp_relay_intent("polygon").unwrap(), None);
        let r0 = db
            .create_cctp_relay_intent(&NewRelayIntent {
                chain: "polygon".to_string(),
                part_id: p0,
                relayer: relayer.to_string(),
            })
            .unwrap();
        // The store refuses a second open relay intent on the destination.
        assert!(db
            .create_cctp_relay_intent(&NewRelayIntent {
                chain: "polygon".to_string(),
                part_id: p1,
                relayer: relayer.to_string(),
            })
            .is_err());
        // Another destination has its own relayer nonce.
        let other = db
            .create_cctp_relay_intent(&NewRelayIntent {
                chain: "othernet".to_string(),
                part_id: p1,
                relayer: relayer.to_string(),
            })
            .unwrap();
        assert!(db.close_cctp_relay_intent(other, "dropped").unwrap());

        let open = db.open_cctp_relay_intent("polygon").unwrap().unwrap();
        assert_eq!(
            (open.id, open.part_id, open.state.as_str()),
            (r0, p0, "pending")
        );
        assert_eq!(
            (open.nonce, open.tx_hash.clone(), open.txs.len()),
            (None, None, 0)
        );

        // Recorded before signing; re-signed at the same nonce for a repricing.
        db.set_cctp_relay_intent_signed(r0, 7, &tx("0xa")).unwrap();
        db.set_cctp_relay_intent_signed(r0, 9, &tx("0xb")).unwrap();
        let open = db.open_cctp_relay_intent("polygon").unwrap().unwrap();
        assert_eq!(open.nonce, Some(7), "the first nonce stays");
        assert_eq!(open.tx_hash.as_deref(), Some("0xb"));
        assert_eq!(open.raw_tx.as_deref(), Some("0xraw0xb"));
        assert_eq!(open.txs, vec![tx("0xa"), tx("0xb")]);

        assert!(db.close_cctp_relay_intent(r0, "pending").is_err());
        assert!(db.close_cctp_relay_intent(r0, "nonsense").is_err());
        assert!(db.close_cctp_relay_intent(r0, "failed").unwrap());
        assert!(
            !db.close_cctp_relay_intent(r0, "succeeded").unwrap(),
            "already closed"
        );
        assert_eq!(db.open_cctp_relay_intent("polygon").unwrap(), None);

        // The next relay, for the same part or another, may open.
        let r1 = db
            .create_cctp_relay_intent(&NewRelayIntent {
                chain: "polygon".to_string(),
                part_id: p0,
                relayer: relayer.to_string(),
            })
            .unwrap();
        let for_part = db.cctp_relay_intents_for_part(p0).unwrap();
        assert_eq!(
            for_part
                .iter()
                .map(|r| (r.id, r.state.as_str()))
                .collect::<Vec<_>>(),
            [(r0, "failed"), (r1, "pending")]
        );
        assert_eq!(db.cctp_relay_intents_for_part(p1).unwrap().len(), 1);

        // T-005-09: what the relay loop reads and counts.
        assert!(db
            .attested_cctp_parts_for_destination("polygon")
            .unwrap()
            .is_empty());
        for (p, n) in [(p1, "0xrelaynonce1"), (p0, "0xrelaynonce0")] {
            assert!(db.mark_cctp_part_burned(p, &burn()).unwrap());
            assert!(db
                .record_cctp_attestation(p, &attestation(n, &format!("relay-{n}")))
                .unwrap());
        }
        assert_eq!(
            db.attested_cctp_parts_for_destination("polygon")
                .unwrap()
                .iter()
                .map(|p| p.id)
                .collect::<Vec<_>>(),
            [p0, p1],
            "oldest first"
        );
        assert!(db
            .attested_cctp_parts_for_destination("othernet")
            .unwrap()
            .is_empty());
        assert_eq!(db.highest_cctp_relay_nonce("polygon").unwrap(), Some(7));
        assert_eq!(db.highest_cctp_relay_nonce("nowhere").unwrap(), None);
        assert_eq!(db.bump_cctp_relay_intent_passes(r1).unwrap(), 1);
        assert_eq!(db.bump_cctp_relay_intent_passes(r1).unwrap(), 2);
        assert_eq!(db.note_cctp_relay_nonce_used_block(r1, 50).unwrap(), 50);
        assert_eq!(
            db.note_cctp_relay_nonce_used_block(r1, 60).unwrap(),
            50,
            "the first sighting stays"
        );
        let open = db.open_cctp_relay_intent("polygon").unwrap().unwrap();
        assert_eq!((open.passes, open.gone_block), (2, 50));
        db.set_cctp_relay_intent_signed(r1, 8, &tx("0xc")).unwrap();
        let open = db.open_cctp_relay_intent("polygon").unwrap().unwrap();
        assert_eq!(
            (open.passes, open.gone_block),
            (0, 0),
            "a new signature resets them"
        );
        assert_eq!(db.highest_cctp_relay_nonce("polygon").unwrap(), Some(8));
        // Minted parts are not the relayer's any more (and leave no attested
        // part behind for the tests that share this store).
        for p in [p0, p1] {
            assert!(db.record_cctp_mint(p, &mint()).unwrap());
        }
        assert!(db
            .attested_cctp_parts_for_destination("polygon")
            .unwrap()
            .is_empty());
    }

    /// REQ-SW-19: the startup check, over the store and the loaded config.
    pub fn assert_refuses_config_change(db: &Db) {
        let base = chains(&[]);
        // Plans a deposit's route as the sweeper will, from the configuration.
        let plan = |key: &str, url: &str, cfg: &[ChainConfig]| {
            let token_target = cfg[0].target_for_token(BASE_USDC);
            plan_deposit_route(db, "base", key, BASE_USDC, &token_target, url)
                .unwrap()
                .0
        };
        let msg = |r: anyhow::Result<()>| format!("{:#}", r.unwrap_err());

        // Nothing stored: any configuration starts.
        refuse_config_change(db, &base).unwrap();
        refuse_config_change(db, &[]).unwrap();

        // A listed client's deposit is planned: routed to cctp_burn, no part yet.
        let key = usdc_deposit(db, "0xcfg", 0);
        assert_eq!(plan(&key, CLIENT, &base), Some(Route::CctpBurn));
        // Another client's deposit is routed to `others`, which nothing guards.
        let stranger = usdc_deposit(db, "0xcfg", 1);
        assert_eq!(plan(&stranger, STRANGER, &base), Some(Route::Others));

        // No part ever burned: not committed. Clients may change, or the target go.
        let more = chains_with_more_clients();
        refuse_config_change(db, &more).unwrap();
        let mut dropped = chains(&[]);
        dropped[0].token_targets.clear();
        refuse_config_change(db, &dropped).unwrap();

        // A part in flight: committed, and the edit is refused.
        let intent = burn_intent(db, &key, 0, 30);
        let part = db.create_cctp_part(&new_part(&key, 0, intent)).unwrap();
        assert!(db.mark_cctp_part_burned(part, &burn()).unwrap());
        refuse_config_change(db, &base).unwrap();
        let err = msg(refuse_config_change(db, &more));
        assert!(err.contains("refusing to start"), "{err}");
        assert!(err.contains("changed: clients"), "{err}");
        assert!(err.contains(&key), "{err}");
        // Dropping the target, and dropping the whole network, are refused too.
        let err = msg(refuse_config_change(db, &dropped));
        assert!(err.contains("the target is dropped"), "{err}");
        let err = msg(refuse_config_change(db, &base[1..]));
        assert!(err.contains("the target is dropped"), "{err}");
        // So is any other key: here `others` and `attestation_url`.
        for (from, to, key_name) in [
            (
                "others = \"hold\"",
                "others = { kind = \"transfer\", address = \"0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\" }",
                "others",
            ),
            (
                "attestation_url = \"https://attestation.example.invalid\"",
                "attestation_url = \"https://attestation2.example.invalid\"",
                "attestation_url",
            ),
        ] {
            let err = msg(refuse_config_change(db, &chains(&[(from, to)])));
            assert!(err.contains(&format!("changed: {key_name}")), "{err}");
        }
        // The same deposit stays committed while attested, and while part-swept
        // with parts still owed (a minted part, the deposit not yet swept).
        assert!(db
            .record_cctp_attestation(part, &attestation("0xcfgnonce", "m"))
            .unwrap());
        assert!(refuse_config_change(db, &more).is_err());
        assert!(db.record_cctp_mint(part, &mint()).unwrap());
        assert!(refuse_config_change(db, &more).is_err());

        // Settled (the deposit is swept): nothing is committed, and it starts.
        db.mark_erc20_deposits_swept_for_keys("base", std::slice::from_ref(&key))
            .unwrap();
        refuse_config_change(db, &more).unwrap();
        refuse_config_change(db, &dropped).unwrap();
        refuse_config_change(db, &base[1..]).unwrap();
    }

    /// A snapshot stored by an earlier release lacks keys a later one adds: that is
    /// not a change, so boot is accepted; a key it has is still compared.
    pub fn assert_old_snapshot_is_accepted(db: &Db) {
        let base = chains(&[]);
        let key = usdc_deposit(db, "0xold", 0);
        let cctp = base[0].target_for_token(BASE_USDC).cctp.unwrap();
        let mut snapshot = evmhot::cctp_routes::target_snapshot(&cctp);
        snapshot.as_object_mut().unwrap().remove("max_fee");
        snapshot.as_object_mut().unwrap().remove("others");
        db.fix_deposit_route(
            "base",
            &key,
            BASE_USDC,
            &DepositRoute::cctp_burn(snapshot.to_string()),
        )
        .unwrap();
        let intent = burn_intent(db, &key, 0, 40);
        db.create_cctp_part(&new_part(&key, 0, intent)).unwrap();
        refuse_config_change(db, &base).unwrap();
        assert!(refuse_config_change(db, &chains_with_more_clients()).is_err());
    }

    /// Amendment A1a: a hold release goes to the stored route, but a stored
    /// cctp_burn route with no committing part yields to the registration's.
    pub fn assert_release_follows_commitment(db: &Db) {
        let base = chains(&[]);
        let target = base[0].target_for_token(BASE_USDC);
        let key = usdc_deposit(db, "0xrel", 0);
        let release = |url: &str| {
            evmhot::cctp_routes::release_deposit_target(db, "base", &key, &target, url)
                .unwrap()
                .0
        };
        assert_eq!(release(STRANGER), Some(Route::Others), "nothing stored");
        let wanted = evmhot::cctp_routes::wanted_route(&target, CLIENT).unwrap();
        db.fix_deposit_route("base", &key, BASE_USDC, &wanted)
            .unwrap();
        assert_eq!(release(STRANGER), Some(Route::Others), "no committing part");
        assert_eq!(release(CLIENT), Some(Route::CctpBurn));
        let intent = burn_intent(db, &key, 0, 41);
        let part = db.create_cctp_part(&new_part(&key, 0, intent)).unwrap();
        assert_eq!(release(STRANGER), Some(Route::CctpBurn), "committed: fixed");
        assert!(db.abandon_cctp_part(part).unwrap());
        assert_eq!(
            release(STRANGER),
            Some(Route::Others),
            "abandoned: free again"
        );
    }

    /// REQ-SW-16, REQ-WH-7, REQ-WH-12 (T-005-10): a `burned` deposit moves to
    /// `swept` with its `deposit_swept` rows in one transaction, only once every
    /// part not abandoned is minted, and only once. No transfer path settles it.
    pub fn assert_minted_deposit_settles_once(db: &Db) {
        let key = usdc_deposit(db, "0xsettle", 0);
        db.fix_deposit_route("base", &key, BASE_USDC, &DepositRoute::cctp_burn("{}"))
            .unwrap();
        let mut parts = Vec::new();
        for (i, n) in [(0u64, 40u32), (1, 41)] {
            let intent = burn_intent(db, &key, i, n);
            let p = db.create_cctp_part(&new_part(&key, i, intent)).unwrap();
            assert!(db.mark_cctp_part_burned(p, &burn()).unwrap());
            parts.push(p);
        }
        // A part whose burn never happened does not count, and does not block.
        let i2 = burn_intent(db, &key, 2, 42);
        let abandoned = db.create_cctp_part(&new_part(&key, 2, i2)).unwrap();
        assert!(db.abandon_cctp_part(abandoned).unwrap());
        assert!(db.mark_erc20_deposit_burned("base", &key).unwrap());

        let id = format!("base:{key}");
        let entry = |event: &str, url: &str| evmhot::db::OutboxEntry {
            id: id.clone(),
            event: event.to_string(),
            registration_id: "acct-a".to_string(),
            webhook_url: url.to_string(),
            payload: format!("{{\"id\":\"{id}\",\"event\":\"deposit_swept\"}}"),
        };
        let settlement = evmhot::db::Erc20Settlement {
            key: key.clone(),
            outbox: Some(entry("deposit_swept", "https://hook.example/a")),
            notify: Some(entry("deposit_swept:notify", "https://notify.example/n")),
        };
        let status = || {
            db.get_erc20_deposit_status("base", &key)
                .unwrap()
                .unwrap_or_default()
        };
        let rows = || {
            ["deposit_swept", "deposit_swept:notify"]
                .iter()
                .filter(|e| db.get_webhook_delivery(&id, e).unwrap().is_some())
                .count()
        };

        // Parts still in flight: nothing moves, nothing is queued.
        assert_eq!(
            db.settle_minted_cctp_deposit("base", &settlement, 2)
                .unwrap(),
            None
        );
        // No transfer path settles a burned deposit, or queues a body for it.
        assert!(db
            .complete_erc20_sweep("base", std::slice::from_ref(&settlement))
            .is_err());
        assert!(db.mark_erc20_deposit_swept("base", &key).is_err());
        assert!(db
            .settle_sweep_intent(
                "base",
                i2,
                &[],
                &evmhot::db::SweepRecord {
                    sweep_tx_hash: "0xnot".to_string(),
                    sweep_block_number: 1,
                    sweep_block_hash: "0xnotblock".to_string(),
                    sweep_log_index: 0,
                    sweep_amount: "1".to_string(),
                    sweep_target: None,
                },
                std::slice::from_ref(&settlement),
            )
            .is_err());
        // Nor does the old single-deposit failed marker fail it.
        assert!(db.mark_erc20_deposit_failed("base", &key).is_err());
        assert_eq!((status(), rows()), ("burned".to_string(), 0));

        // One part minted, the other attested: still nothing.
        for (n, p) in parts.iter().enumerate() {
            assert!(db
                .record_cctp_attestation(*p, &attestation(&format!("0xsettle-{n}"), "0xm"))
                .unwrap());
        }
        assert!(db.record_cctp_mint(parts[0], &mint()).unwrap());
        assert_eq!(
            db.settle_minted_cctp_deposit("base", &settlement, 1)
                .unwrap(),
            None
        );
        assert_eq!(
            db.settle_minted_cctp_deposit("base", &settlement, 2)
                .unwrap(),
            None
        );
        assert_eq!((status(), rows()), ("burned".to_string(), 0));

        // Every part minted: the count must be the store's own.
        assert!(db.record_cctp_mint(parts[1], &mint()).unwrap());
        assert_eq!(
            db.settle_minted_cctp_deposit("base", &settlement, 1)
                .unwrap(),
            None
        );
        assert_eq!(
            db.settle_minted_cctp_deposit("base", &settlement, 3)
                .unwrap(),
            None
        );
        assert_eq!(
            db.settle_minted_cctp_deposit("base", &settlement, 0)
                .unwrap(),
            None
        );
        assert_eq!(status(), "burned");
        assert_eq!(
            db.settle_minted_cctp_deposit("base", &settlement, 2)
                .unwrap(),
            Some(2)
        );
        assert_eq!((status(), rows()), ("swept".to_string(), 2));
        let reg = db
            .get_webhook_delivery(&id, "deposit_swept")
            .unwrap()
            .unwrap();
        let note = db
            .get_webhook_delivery(&id, "deposit_swept:notify")
            .unwrap()
            .unwrap();
        assert_eq!(reg.webhook_url, "https://hook.example/a");
        assert_eq!(note.webhook_url, "https://notify.example/n");
        assert_eq!(reg.payload, note.payload);
        // Once: a second call (another pass, a restart) writes nothing.
        assert_eq!(
            db.settle_minted_cctp_deposit("base", &settlement, 2)
                .unwrap(),
            None
        );
        assert_eq!((status(), rows()), ("swept".to_string(), 2));
        // Swept, it is no longer committed.
        assert!(!db
            .committed_cctp_deposits(None, None)
            .unwrap()
            .iter()
            .any(|d| d.deposit_key == key));

        // The old markers still work on a deposit that is not burned.
        let plain = usdc_deposit(db, "0xsettle-plain", 0);
        db.mark_erc20_deposit_failed("base", &plain).unwrap();
        assert_eq!(
            db.get_erc20_deposit_status("base", &plain)
                .unwrap()
                .as_deref(),
            Some("failed")
        );
        db.mark_erc20_deposit_swept("base", &plain).unwrap();
        assert_eq!(
            db.get_erc20_deposit_status("base", &plain)
                .unwrap()
                .as_deref(),
            Some("swept")
        );
        // A missing deposit is no error, as before.
        db.mark_erc20_deposit_failed("base", "0xnone:9").unwrap();

        // A landed part keeps a deposit from `burned`, so from `swept`.
        let key2 = usdc_deposit(db, "0xsettle-landed", 0);
        db.fix_deposit_route("base", &key2, BASE_USDC, &DepositRoute::cctp_burn("{}"))
            .unwrap();
        let i0 = burn_intent(db, &key2, 0, 43);
        let p0 = db.create_cctp_part(&new_part(&key2, 0, i0)).unwrap();
        assert!(db.mark_cctp_part_burned(p0, &burn()).unwrap());
        assert!(db
            .record_cctp_attestation(p0, &attestation("0xsettle-landed", "0xm"))
            .unwrap());
        assert!(db.record_cctp_mint(p0, &mint()).unwrap());
        let i1 = burn_intent(db, &key2, 1, 44);
        let p1 = db.create_cctp_part(&new_part(&key2, 1, i1)).unwrap();
        assert!(db.mark_cctp_part_landed(p1, &burn()).unwrap());
        assert!(!db.mark_erc20_deposit_burned("base", &key2).unwrap());
        let landed = evmhot::db::Erc20Settlement {
            key: key2.clone(),
            outbox: None,
            notify: None,
        };
        assert_eq!(
            db.settle_minted_cctp_deposit("base", &landed, 1).unwrap(),
            None
        );
        assert_eq!(
            db.get_erc20_deposit_status("base", &key2)
                .unwrap()
                .as_deref(),
            Some("detected")
        );
    }

    pub fn seed(db: &Db) {
        seed_account(db);
    }
}

#[test]
fn sqlite_f005_routes_and_verdicts() {
    let tmp = NamedTempFile::new().unwrap();
    let db = Db::new(tmp.path().to_str().unwrap()).unwrap();
    f005::seed(&db);
    f005::assert_routes_and_verdicts(&db);
}

#[test]
fn sqlite_f005_old_snapshot_and_release() {
    let tmp = NamedTempFile::new().unwrap();
    let db = Db::new(tmp.path().to_str().unwrap()).unwrap();
    f005::seed(&db);
    f005::assert_old_snapshot_is_accepted(&db);
    f005::assert_release_follows_commitment(&db);
}

#[test]
fn sqlite_f005_part_lifecycle() {
    let tmp = NamedTempFile::new().unwrap();
    let db = Db::new(tmp.path().to_str().unwrap()).unwrap();
    f005::seed(&db);
    f005::assert_part_lifecycle(&db);
    f005::assert_release_follows_commitment(&db);
    // Last: it leaves a committed deposit behind.
    f005::assert_old_snapshot_is_accepted(&db);
}

#[test]
fn sqlite_f005_relay_intents() {
    let tmp = NamedTempFile::new().unwrap();
    let db = Db::new(tmp.path().to_str().unwrap()).unwrap();
    f005::seed(&db);
    f005::assert_relay_intents(&db);
}

#[test]
fn sqlite_f005_refuses_a_config_change_while_committed() {
    let tmp = NamedTempFile::new().unwrap();
    let db = Db::new(tmp.path().to_str().unwrap()).unwrap();
    f005::seed(&db);
    f005::assert_refuses_config_change(&db);
}

#[test]
fn postgres_f005_store_matches_sqlite() {
    if !docker_available() {
        eprintln!("skipping postgres_f005_store_matches_sqlite: Docker not available");
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    let db = connect_pg(&url, None, None);
    f005::seed(&db);
    // One store for all four, so the order matters: the startup check needs a
    // store with nothing committed, and the part lifecycle leaves a part burning.
    f005::assert_refuses_config_change(&db);
    f005::assert_routes_and_verdicts(&db);
    f005::assert_relay_intents(&db);
    f005::assert_part_lifecycle(&db);
    f005::assert_minted_deposit_settles_once(&db);
}

#[test]
fn sqlite_f005_a_minted_deposit_settles_once() {
    let tmp = NamedTempFile::new().unwrap();
    let db = Db::new(tmp.path().to_str().unwrap()).unwrap();
    f005::seed(&db);
    f005::assert_minted_deposit_settles_once(&db);
}

/// What the schema itself enforces, over raw SQL: a part's parameters and a
/// relay intent's part never change, and the states and routes are closed sets.
/// `exec` runs one statement and says whether it was refused.
fn assert_f005_schema_guards(exec: &dyn Fn(&str) -> Result<(), String>) {
    exec(
        "INSERT INTO sweep_intents (chain, account_id, address, token_address, group_key, keys,
           part_index, amount, target, state)
         VALUES ('base', 'g', '0xg', '0xt', 'gk', '[]', 0, '1', '0xm', 'succeeded')",
    )
    .unwrap();
    let id: &str = "(SELECT MAX(id) FROM sweep_intents)";
    exec(&format!(
        "INSERT INTO cctp_parts (chain, deposit_key, part_index, amount, state, burn_intent_id, dest_head,
           token_messenger, message_transmitter, destination, destination_token, mint_recipient,
           source_domain, destination_domain, attestation_url, min_finality_threshold, max_fee)
         VALUES ('base', '0xk:0', 0, '1', 'burning', {id}, 5, '0xm', '0xt', 'polygon', '0xd', '0xr',
           6, 7, 'https://a.example.invalid', 2000, '0')"
    ))
    .unwrap();
    // The parameters never change; the progress columns do.
    for column in [
        "amount = '2'",
        "mint_recipient = '0xother'",
        "dest_head = 6",
        "destination = 'x'",
    ] {
        assert!(
            exec(&format!("UPDATE cctp_parts SET {column}")).is_err(),
            "{column} must be refused"
        );
    }
    exec("UPDATE cctp_parts SET state = 'burned', burn_tx_hash = '0xb'")
        .expect("progress columns update");
    assert!(exec("UPDATE cctp_parts SET state = 'bogus'").is_err());
    assert!(exec("INSERT INTO deposit_routes VALUES ('base', 'k', '0xt', 'bogus', NULL)").is_err());
    assert!(
        exec("INSERT INTO deposit_routes VALUES ('base', 'k', '0xt', 'cctp_burn', NULL)").is_err(),
        "a cctp_burn route has a snapshot"
    );
    assert!(
        exec("INSERT INTO deposit_routes VALUES ('base', 'k', '0xt', 'others', '{}')").is_err(),
        "an others route has none"
    );
    assert!(exec("INSERT INTO sender_verdicts VALUES ('base', 'k', 'bogus')").is_err());

    exec(
        "INSERT INTO cctp_relay_intents (chain, part_id, relayer, state)
          VALUES ('polygon', (SELECT MAX(id) FROM cctp_parts), '0xr', 'pending')",
    )
    .unwrap();
    assert!(
        exec(
            "INSERT INTO cctp_relay_intents (chain, part_id, relayer, state)
              VALUES ('polygon', (SELECT MAX(id) FROM cctp_parts), '0xr', 'pending')"
        )
        .is_err(),
        "one open relay intent per destination"
    );
    assert!(exec("UPDATE cctp_relay_intents SET part_id = part_id + 1").is_err());
    assert!(exec("UPDATE cctp_relay_intents SET relayer = '0xother'").is_err());
    exec("UPDATE cctp_relay_intents SET state = 'failed', nonce = 3").expect("progress updates");
}

#[test]
fn sqlite_f005_schema_guards() {
    let tmp = NamedTempFile::new().unwrap();
    let path = tmp.path().to_str().unwrap().to_string();
    drop(Db::new(&path).unwrap());
    let conn = RusqliteConnection::open(&path).unwrap();
    assert_f005_schema_guards(&|sql| conn.execute_batch(sql).map_err(|e| e.to_string()));
}

#[test]
fn postgres_f005_schema_guards() {
    if !docker_available() {
        eprintln!("skipping postgres_f005_schema_guards: Docker not available");
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    drop(connect_pg(&url, None, None));
    let client = std::cell::RefCell::new(raw_pg_client(&url));
    assert_f005_schema_guards(&|sql| {
        client
            .borrow_mut()
            .batch_execute(sql)
            .map_err(|e| e.to_string())
    });
}

/// V6 on an existing SQLite store: rows from before stay, the new tables are empty.
#[test]
fn sqlite_f005_migration_v6_keeps_existing_rows() {
    let tmp = NamedTempFile::new().unwrap();
    let mut conn = RusqliteConnection::open(tmp.path()).unwrap();
    evmhot::db::migrations().to_version(&mut conn, 5).unwrap();
    conn.execute_batch(
        "INSERT INTO accounts VALUES ('acct-1', 5, '0xa1', 'https://hook.example/a');
         INSERT INTO erc20_deposits (chain, tx_hash, log_index, account_id, amount, token_address,
           token_symbol, status) VALUES ('base', '0xold', 1, 'acct-1', '7', '0xtok', 'USDC', 'detected');
         INSERT INTO sweep_intents (chain, account_id, address, token_address, group_key, keys,
           part_index, amount, target, state)
         VALUES ('base', 'acct-1', '0xa1', '0xtok', 'g', '[\"0xold:1\"]', 0, '7', '0xt', 'pending');",
    )
    .unwrap();
    evmhot::db::migrations().to_latest(&mut conn).unwrap();
    let count = |table: &str| -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(
        (
            count("accounts"),
            count("erc20_deposits"),
            count("sweep_intents")
        ),
        (1, 1, 1)
    );
    for table in [
        "deposit_routes",
        "sender_verdicts",
        "cctp_parts",
        "cctp_relay_intents",
    ] {
        assert_eq!(count(table), 0, "{table} starts empty");
    }
    // The old intent can carry a part.
    conn.execute_batch(
        "INSERT INTO cctp_parts (chain, deposit_key, part_index, amount, state, burn_intent_id,
           dest_head, token_messenger, message_transmitter, destination, destination_token,
           mint_recipient, source_domain, destination_domain, attestation_url,
           min_finality_threshold, max_fee)
         VALUES ('base', '0xold:1', 0, '7', 'burning', 1, 1, 'a', 'b', 'c', 'd', 'e', 6, 7, 'u', 2000, '0')",
    )
    .unwrap();
}

// ------------------------------------------------ F-005: schema bootstrap

fn ensure_schema(url: &str) -> Result<(), String> {
    let mut client = postgres::Client::connect(url, postgres::NoTls).map_err(|e| e.to_string())?;
    evmhot::sqlite_import::ensure_postgres_schema(&mut client).map_err(|e| format!("{e:#}"))
}

/// Several connections bootstrap the schema at once (a rolling deploy): all succeed.
fn bootstrap_concurrently(url: &str, connections: usize) {
    let handles: Vec<_> = (0..connections)
        .map(|_| {
            let url = url.to_string();
            std::thread::spawn(move || ensure_schema(&url))
        })
        .collect();
    for h in handles {
        h.join().unwrap().expect("a concurrent bootstrap failed");
    }
}

#[test]
fn postgres_f005_bootstrap_twice_over_an_existing_v6_schema() {
    if !docker_available() {
        eprintln!("skipping postgres_f005_bootstrap_twice_over_an_existing_v6_schema: no Docker");
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    drop(connect_pg(&url, None, None));
    let mut client = raw_pg_client(&url);
    let before = column_snapshot(&mut client);
    ensure_schema(&url).unwrap();
    ensure_schema(&url).unwrap();
    assert_eq!(column_snapshot(&mut client), before);
    // The guards survive: one function and one trigger each, still enforcing.
    let n: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM pg_trigger WHERE tgname IN
             ('cctp_parts_fixed', 'cctp_relay_intents_part_fixed')",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(n, 2);
}

/// V7 (F-005 T-005-04, INV-5): a store whose cctp_parts still has V6's five-state CHECK
/// (and no `burn_message`) is widened to admit `landed` on the next start, keeping its
/// rows; a later start changes nothing.
#[test]
fn postgres_f005_v7_widens_a_v6_state_check_once() {
    if !docker_available() {
        eprintln!("skipping postgres_f005_v7_widens_a_v6_state_check_once: no Docker");
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    ensure_schema(&url).unwrap();
    let mut client = raw_pg_client(&url);
    // Back to V6's shape, with a part in it.
    client
        .batch_execute(
            "ALTER TABLE cctp_parts DROP CONSTRAINT cctp_parts_state_check;
             ALTER TABLE cctp_parts ADD CONSTRAINT cctp_parts_state_check
               CHECK (state IN ('burning', 'burned', 'attested', 'minted', 'abandoned'));
             ALTER TABLE cctp_parts DROP COLUMN burn_message;
             INSERT INTO sweep_intents (chain, account_id, address, token_address, group_key,
               keys, part_index, amount, target, state)
             VALUES ('base', 'acct', '0xa', '0xusdc', 'g', '[]', 0, '1', '0xm', 'succeeded');
             INSERT INTO cctp_parts (chain, deposit_key, part_index, amount, state,
               burn_intent_id, dest_head, token_messenger, message_transmitter, destination,
               destination_token, mint_recipient, source_domain, destination_domain,
               attestation_url, min_finality_threshold, max_fee)
             SELECT 'base', '0xd:1', 0, '1', 'burned', id, 100, '0xm', '0xt', 'polygon', '0xdt',
               '0xr', 6, 7, 'https://attestation.example.invalid', 2000, '0'
             FROM sweep_intents;",
        )
        .unwrap();
    let landed = "UPDATE cctp_parts SET state = 'landed' WHERE deposit_key = '0xd:1'";
    assert!(client.batch_execute(landed).is_err(), "V6 has five states");

    ensure_schema(&url).unwrap();
    let def = |client: &mut postgres::Client| -> (u32, String) {
        let row = client
            .query_one(
                "SELECT oid, pg_get_constraintdef(oid) FROM pg_constraint
                 WHERE conrelid = 'cctp_parts'::regclass AND conname = 'cctp_parts_state_check'",
                &[],
            )
            .unwrap();
        (row.get(0), row.get(1))
    };
    let (oid, text) = def(&mut client);
    assert!(text.contains("landed"), "{text}");
    client.batch_execute(landed).unwrap();
    assert!(client
        .batch_execute("UPDATE cctp_parts SET state = 'lost'")
        .is_err());
    let n: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM cctp_parts WHERE burn_message IS NULL",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(n, 1);
    ensure_schema(&url).unwrap();
    assert_eq!(
        def(&mut client).0,
        oid,
        "a later start leaves the CHECK alone"
    );
}

#[test]
fn postgres_f005_bootstrap_runs_concurrently() {
    if !docker_available() {
        eprintln!("skipping postgres_f005_bootstrap_runs_concurrently: no Docker");
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    // A fresh database, then a migrated one.
    bootstrap_concurrently(&url, 8);
    bootstrap_concurrently(&url, 8);
    bootstrap_concurrently(&url, 8);
    let db = connect_pg(&url, None, None);
    f005::seed(&db);
    f005::assert_relay_intents(&db);
}

/// A store at V5 (the schema without V6), with rows, gains the V6 tables on boot.
#[test]
fn postgres_f005_bootstrap_upgrades_a_v5_store() {
    if !docker_available() {
        eprintln!("skipping postgres_f005_bootstrap_upgrades_a_v5_store: no Docker");
        return;
    }
    let _guard = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let (_container, url) = start_postgres();
    let schema = evmhot::sqlite_import::POSTGRES_SCHEMA_SQL;
    let v6 = schema
        .find("-- F-005 (mirrors migrations/V6")
        .expect("the V6 section");
    let mut client = raw_pg_client(&url);
    client.batch_execute(&schema[..v6]).unwrap();
    client
        .batch_execute(
            "INSERT INTO accounts VALUES ('acct-a', 0, '0xaddr-a', 'https://hook.example/a');
             INSERT INTO state VALUES ('next_index', '1');
             INSERT INTO erc20_deposits (chain, tx_hash, log_index, account_id, amount, token_address,
               token_symbol, status) VALUES ('base', '0xold', 1, 'acct-a', '7', '0xtok', 'USDC', 'detected');
             INSERT INTO sweep_intents (chain, account_id, address, token_address, group_key, keys,
               part_index, amount, target, state)
             VALUES ('base', 'acct-a', '0xaddr-a', '0xtok', 'g', '[\"0xold:1\"]', 0, '7', '0xt', 'succeeded');",
        )
        .unwrap();
    let tables = |client: &mut postgres::Client| -> i64 {
        client
            .query_one(
                "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = 'public'
                   AND table_name IN ('deposit_routes', 'sender_verdicts', 'cctp_parts', 'cctp_relay_intents')",
                &[],
            )
            .unwrap()
            .get(0)
    };
    assert_eq!(tables(&mut client), 0);

    let db = connect_pg(&url, None, None);
    assert_eq!(tables(&mut client), 4);
    for table in ["accounts", "erc20_deposits", "sweep_intents"] {
        let n: i64 = client
            .query_one(&format!("SELECT COUNT(*) FROM {table}"), &[])
            .unwrap()
            .get(0);
        assert_eq!(n, 1, "{table} keeps its row");
    }
    for table in [
        "deposit_routes",
        "sender_verdicts",
        "cctp_parts",
        "cctp_relay_intents",
    ] {
        let n: i64 = client
            .query_one(&format!("SELECT COUNT(*) FROM {table}"), &[])
            .unwrap()
            .get(0);
        assert_eq!(n, 0, "{table} starts empty");
    }
    // The old intent can carry a part, through the store.
    let old_intent = db.sweep_intents_in_state("base", "succeeded").unwrap();
    assert_eq!(old_intent.len(), 1);
    drop(db);
}
