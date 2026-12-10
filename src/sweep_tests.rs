//! F-002a tests: receipt check, sweep coordinates, senders, sweep targets,
//! atomic outbox, derivation ceiling and the symbol filter's withdrawal.
//!
//! Each test is named for the requirement it verifies. The RPC node is a
//! wiremock server; addresses are placeholders and the mnemonic is the
//! well-known development one.

use crate::config::{next_sweep_part, parse_chains_toml, SweepTarget, TargetKind};
use crate::db::{Db, NewErc20Deposit, NewNativeDeposit, OutboxEntry, SweepRecord};
use crate::faucet::Faucet;
use crate::monitor::Monitor;
use crate::sweeper::Sweeper;
use crate::test_support::{
    self, hash32, http_provider_boxed, receipt_json, test_config, test_webhook_deliverer,
    transfer_log_json, TEST_CHAIN, TEST_MNEMONIC, TEST_TREASURY,
};
use crate::tests::{body_json_contains, empty_block_rpc_response, native_tx_block_response};
use crate::wallet::Wallet;
use alloy::primitives::U256;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::NamedTempFile;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Placeholder token contracts (arbitrary addresses, not tied to any deployment).
const TOKEN: &str = "0x00000000000000000000000000000000000c0de1";
/// A second placeholder token.
const OTHER_TOKEN: &str = "0x00000000000000000000000000000000000c0de2";
/// Placeholder sweep targets.
const TARGET_A: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
/// Placeholder senders.
const SENDER_A: &str = "0x00000000000000000000000000000000000a11ce";
const SENDER_B: &str = "0x0000000000000000000000000000000000000b0b";
const UNREACHABLE_WEBHOOK: &str = "http://127.0.0.1:9/hook";

fn checksum(address: &str) -> String {
    use std::str::FromStr;
    alloy::primitives::Address::from_str(address)
        .unwrap()
        .to_string()
}

fn sweep_tx(n: u64) -> String {
    hash32(0xf000 + n)
}

/// A sweep receipt for `amount` tokens moved from `from` to `to`, with the
/// matching `Transfer` at block-level `log_index`.
fn ok_receipt(
    tx: &str,
    block: u64,
    log_index: u64,
    token: &str,
    from: &str,
    to: &str,
    amount: u128,
) -> Value {
    receipt_json(
        tx,
        block,
        2,
        from,
        token,
        true,
        vec![transfer_log_json(
            token, from, to, amount, log_index, tx, block, 2,
        )],
    )
}

struct Rpc {
    server: MockServer,
    /// What `balanceOf` answers, changeable between passes.
    balance: Arc<Mutex<u128>>,
    /// The address's latest (mined) nonce.
    latest_nonce: Arc<Mutex<u64>>,
    /// Real hashes of the distinct transactions the node accepted, in order.
    accepted: Arc<Mutex<Vec<String>>>,
    /// Broadcasts still to refuse (a failing public RPC).
    fail_sends: Arc<AtomicUsize>,
    /// Every `eth_sendRawTransaction` call, accepted or not.
    send_calls: Arc<AtomicUsize>,
    /// The base fee `eth_feeHistory` reports.
    base_fee: Arc<Mutex<u128>>,
    /// The block number `eth_blockNumber` reports.
    block: Arc<Mutex<u64>>,
    /// Seconds between blocks as `eth_getBlockByNumber` timestamps them (2 by default).
    secs_per_block: Arc<Mutex<u64>>,
    /// Numbered `eth_getBlockByNumber` reads served (`latest` is not counted).
    numbered_block_reads: Arc<AtomicUsize>,
    /// Numbered reads at or above this block answer null (`latest` still works),
    /// as a load-balanced node that has not got the head yet.
    null_from: Arc<Mutex<Option<u64>>>,
    /// While set, `eth_getBlockByNumber` answers with an error.
    fail_timestamps: Arc<std::sync::atomic::AtomicBool>,
    /// While set, receipts are not served (an indexer behind the nonce).
    hide_receipts: Arc<std::sync::atomic::AtomicBool>,
    /// While set, `eth_estimateGas` for a plain native transfer reverts.
    native_estimate_fails: Arc<std::sync::atomic::AtomicBool>,
}

impl Rpc {
    /// Standard node mocks for sweeping. Sweeps are signed locally, so their
    /// hashes are real: the node learns each distinct raw transaction's hash on
    /// first broadcast and maps it to the next name in `sends`; `receipts` are
    /// keyed by those names (or by a literal hash) and answered with the real
    /// hash. `hash(i)` is the real hash of the i-th accepted transaction.
    async fn start(balance: u128, sends: Vec<String>, receipts: Vec<(String, Value)>) -> Self {
        let server = MockServer::start().await;
        let balance = Arc::new(Mutex::new(balance));
        let latest_nonce = Arc::new(Mutex::new(0u64));
        let accepted: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let fail_sends = Arc::new(AtomicUsize::new(0));
        let send_calls = Arc::new(AtomicUsize::new(0));
        let learned: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));

        let bal = Arc::clone(&balance);
        Mock::given(method("POST"))
            .and(body_json_contains("eth_call"))
            .respond_with(move |_: &wiremock::Request| {
                let value = *bal.lock().unwrap();
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 1, "result": format!("0x{value:064x}")
                }))
            })
            .mount(&server)
            .await;
        let native_fails = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let nf = Arc::clone(&native_fails);
        Mock::given(method("POST"))
            .and(body_json_contains("eth_estimateGas"))
            .respond_with(move |req: &wiremock::Request| {
                let body = String::from_utf8_lossy(&req.body);
                let is_token_call = body.contains("\"input\"") || body.contains("\"data\"");
                if !is_token_call && nf.load(Ordering::SeqCst) {
                    return ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0", "id": 1,
                        "error": {"code": 3, "message": "execution reverted"}
                    }));
                }
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 1, "result": "0x186a0"
                }))
            })
            .mount(&server)
            .await;
        let block = Arc::new(Mutex::new(1000u64));
        let block_for_mock = Arc::clone(&block);
        Mock::given(method("POST"))
            .and(body_json_contains("eth_blockNumber"))
            .respond_with(move |_: &wiremock::Request| {
                let b = *block_for_mock.lock().unwrap();
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 1, "result": format!("0x{b:x}")
                }))
            })
            .mount(&server)
            .await;
        let secs_per_block = Arc::new(Mutex::new(2u64));
        let secs_for_mock = Arc::clone(&secs_per_block);
        let fail_timestamps = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_for_mock = Arc::clone(&fail_timestamps);
        let numbered_block_reads = Arc::new(AtomicUsize::new(0));
        let reads_for_mock = Arc::clone(&numbered_block_reads);
        let null_from: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
        let null_for_mock = Arc::clone(&null_from);
        let head_for_blocks = Arc::clone(&block);
        Mock::given(method("POST"))
            .and(body_json_contains("eth_getBlockByNumber"))
            .respond_with(move |req: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                if fail_for_mock.load(Ordering::SeqCst) {
                    return ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0", "id": body["id"],
                        "error": {"code": -32000, "message": "header not found"}
                    }));
                }
                let wanted = body["params"][0].as_str().unwrap();
                let n = if wanted == "latest" {
                    *head_for_blocks.lock().unwrap()
                } else {
                    let n = u64::from_str_radix(wanted.trim_start_matches("0x"), 16).unwrap();
                    reads_for_mock.fetch_add(1, Ordering::SeqCst);
                    if null_for_mock.lock().unwrap().is_some_and(|from| n >= from) {
                        return ResponseTemplate::new(200).set_body_json(
                            json!({"jsonrpc": "2.0", "id": body["id"], "result": Value::Null}),
                        );
                    }
                    n
                };
                let secs = *secs_for_mock.lock().unwrap();
                let mut block = crate::tests::empty_block_rpc_response()["result"].clone();
                block["number"] = json!(format!("0x{n:x}"));
                block["timestamp"] = json!(format!("0x{:x}", 1_700_000_000 + n * secs));
                ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": block}))
            })
            .mount(&server)
            .await;
        for (needle, result) in [
            ("eth_getBalance", json!("0x0DE0B6B3A7640000")),
            ("eth_chainId", json!("0x89")),
        ] {
            Mock::given(method("POST"))
                .and(body_json_contains(needle))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 1, "result": result
                })))
                .mount(&server)
                .await;
        }
        // The pending nonce counts the transactions the node accepted; the latest
        // (mined) nonce is settable.
        let acc_for_nonce = Arc::clone(&accepted);
        Mock::given(method("POST"))
            .and(body_json_contains("eth_getTransactionCount"))
            .and(body_json_contains("pending"))
            .respond_with(move |_: &wiremock::Request| {
                let n = acc_for_nonce.lock().unwrap().len();
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 1, "result": format!("0x{n:x}")
                }))
            })
            .mount(&server)
            .await;
        let latest = Arc::clone(&latest_nonce);
        Mock::given(method("POST"))
            .and(body_json_contains("eth_getTransactionCount"))
            .respond_with(move |_: &wiremock::Request| {
                let n = *latest.lock().unwrap();
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 1, "result": format!("0x{n:x}")
                }))
            })
            .mount(&server)
            .await;
        let base_fee = Arc::new(Mutex::new(1_000_000_000u128));
        let fee_for_mock = Arc::clone(&base_fee);
        Mock::given(method("POST"))
            .and(body_json_contains("eth_feeHistory"))
            .respond_with(move |_: &wiremock::Request| {
                let f = *fee_for_mock.lock().unwrap();
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 1,
                    "result": {
                        "baseFeePerGas": [format!("0x{f:x}"), format!("0x{f:x}")],
                        "gasUsedRatio": [0.5],
                        "oldestBlock": "0x9",
                        "reward": [["0x3B9ACA00"]]
                    }
                }))
            })
            .mount(&server)
            .await;

        let by_name_for_send: HashMap<String, Value> = receipts
            .iter()
            .map(|(hash, receipt)| (hash.to_lowercase(), receipt.clone()))
            .collect();
        let balance_for_send = Arc::clone(&balance);
        let (acc, fails, calls, learn) = (
            Arc::clone(&accepted),
            Arc::clone(&fail_sends),
            Arc::clone(&send_calls),
            Arc::clone(&learned),
        );
        Mock::given(method("POST"))
            .and(body_json_contains("eth_sendRawTransaction"))
            .respond_with(move |req: &wiremock::Request| {
                calls.fetch_add(1, Ordering::SeqCst);
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                let raw = body["params"][0].as_str().unwrap();
                let bytes = alloy::primitives::hex::decode(raw).unwrap();
                let real = alloy::primitives::keccak256(&bytes)
                    .to_string()
                    .to_lowercase();
                let mut learned = learn.lock().unwrap();
                if !learned.contains_key(&real) {
                    if fails
                        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                        .is_ok()
                    {
                        return ResponseTemplate::new(200).set_body_json(json!({
                            "jsonrpc": "2.0", "id": body["id"],
                            "error": {"code": -32005, "message": "rate limited"}
                        }));
                    }
                    let mut acc = acc.lock().unwrap();
                    let name = sends[acc.len().min(sends.len() - 1)].clone();
                    // A token sweep that will succeed takes its amount off the balance.
                    if let Ok(alloy::consensus::TxEnvelope::Eip1559(signed)) =
                        <alloy::consensus::TxEnvelope as alloy::eips::eip2718::Decodable2718>::decode_2718(
                            &mut &bytes[..],
                        )
                    {
                        let input = signed.tx().input.to_vec();
                        let ok = by_name_for_send
                            .get(&name.to_lowercase())
                            .map(|r| r["status"] == "0x1")
                            .unwrap_or(true);
                        if ok && input.len() == 4 + 64 {
                            let amount =
                                u128::from_be_bytes(input[4 + 32 + 16..4 + 64].try_into().unwrap());
                            let mut b = balance_for_send.lock().unwrap();
                            *b = b.saturating_sub(amount);
                        }
                    }
                    learned.insert(real.clone(), name);
                    acc.push(real.clone());
                }
                ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": real}))
            })
            .mount(&server)
            .await;

        let by_name: HashMap<String, Value> = receipts
            .into_iter()
            .map(|(hash, receipt)| (hash.to_lowercase(), receipt))
            .collect();
        let learn = Arc::clone(&learned);
        let hidden = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hidden_for_mock = Arc::clone(&hidden);
        Mock::given(method("POST"))
            .and(body_json_contains("eth_getTransactionReceipt"))
            .respond_with(move |req: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                if hidden_for_mock.load(Ordering::SeqCst) {
                    return ResponseTemplate::new(200).set_body_json(
                        json!({"jsonrpc": "2.0", "id": body["id"], "result": Value::Null}),
                    );
                }
                let wanted = body["params"][0].as_str().unwrap_or("").to_lowercase();
                let name = learn
                    .lock()
                    .unwrap()
                    .get(&wanted)
                    .cloned()
                    .unwrap_or_else(|| wanted.clone())
                    .to_lowercase();
                let result = by_name
                    .get(&name)
                    .cloned()
                    .map(|mut r| {
                        r["transactionHash"] = json!(wanted);
                        r
                    })
                    .unwrap_or(Value::Null);
                ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
            })
            .mount(&server)
            .await;

        Self {
            server,
            balance,
            latest_nonce,
            accepted,
            fail_sends,
            send_calls,
            base_fee,
            block,
            secs_per_block,
            numbered_block_reads,
            null_from,
            fail_timestamps,
            hide_receipts: hidden,
            native_estimate_fails: native_fails,
        }
    }

    /// Seconds per block in the timestamps; set before the run, since a
    /// block's timestamp is its number times this.
    fn set_secs_per_block(&self, secs: u64) {
        *self.secs_per_block.lock().unwrap() = secs;
    }

    /// Numbered block reads from this block up answer null; `latest` still works.
    fn null_numbered_from(&self, block: u64) {
        *self.null_from.lock().unwrap() = Some(block);
    }

    fn numbered_reads(&self) -> usize {
        self.numbered_block_reads.load(Ordering::SeqCst)
    }

    fn fail_timestamps(&self, fails: bool) {
        self.fail_timestamps.store(fails, Ordering::SeqCst);
    }

    fn set_block(&self, block: u64) {
        *self.block.lock().unwrap() = block;
    }

    fn hide_receipts(&self, hidden: bool) {
        self.hide_receipts.store(hidden, Ordering::SeqCst);
    }

    fn native_estimate_fails(&self, fails: bool) {
        self.native_estimate_fails.store(fails, Ordering::SeqCst);
    }

    fn set_base_fee(&self, wei: u128) {
        *self.base_fee.lock().unwrap() = wei;
    }

    fn set_balance(&self, value: u128) {
        *self.balance.lock().unwrap() = value;
    }

    fn set_latest_nonce(&self, value: u64) {
        *self.latest_nonce.lock().unwrap() = value;
    }

    fn fail_next_sends(&self, n: usize) {
        self.fail_sends.store(n, Ordering::SeqCst);
    }

    /// Distinct transactions the node accepted.
    fn sent(&self) -> usize {
        self.accepted.lock().unwrap().len()
    }

    /// Every broadcast call, accepted or refused.
    fn send_calls(&self) -> usize {
        self.send_calls.load(Ordering::SeqCst)
    }

    /// Real hash of the i-th accepted transaction.
    fn hash(&self, i: usize) -> String {
        self.accepted.lock().unwrap()[i].clone()
    }

    /// Calldata of every `eth_estimateGas` request (one per sweep part).
    async fn estimate_bodies(&self) -> Vec<String> {
        self.server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).to_lowercase())
            .filter(|b| b.contains("eth_estimategas"))
            .collect()
    }
}

struct Fixture {
    _db_file: NamedTempFile,
    db: Db,
    /// Deposit address of registration `user_1`.
    addr: String,
}

fn fixture() -> Fixture {
    let db_file = NamedTempFile::new().unwrap();
    let db = Db::new(db_file.path().to_str().unwrap()).unwrap();
    let wallet = Wallet::new(TEST_MNEMONIC.to_string());
    let addr = wallet.derive_address(0).unwrap().to_string();
    db.register_account("user_1", 0, &addr, UNREACHABLE_WEBHOOK)
        .unwrap();
    // The monitor looks metadata up by the checksummed address.
    db.store_token_metadata(TEST_CHAIN, &checksum(TOKEN), "USDT", 6, "Test token")
        .unwrap();
    Fixture {
        _db_file: db_file,
        db,
        addr,
    }
}

impl Fixture {
    fn token_deposit(&self, tx: &str, log_index: u64, amount: &str, from: Option<&str>) {
        self.token_deposit_of(TOKEN, tx, log_index, amount, from, "USDT");
    }

    fn token_deposit_of(
        &self,
        token: &str,
        tx: &str,
        log_index: u64,
        amount: &str,
        from: Option<&str>,
        symbol: &str,
    ) {
        let is_new = self
            .db
            .record_erc20_deposit_atomic(
                &NewErc20Deposit {
                    block_number: None,
                    block_hash: None,
                    chain: TEST_CHAIN.into(),
                    tx_hash: tx.into(),
                    log_index,
                    account_id: "user_1".into(),
                    amount: amount.into(),
                    token_address: token.into(),
                    token_symbol: symbol.into(),
                    from_address: from.map(String::from),
                },
                None,
            )
            .unwrap();
        assert!(is_new);
    }

    fn sweeper(
        &self,
        rpc: &Rpc,
        configure: impl FnOnce(&mut crate::config::ChainConfig),
    ) -> Sweeper {
        let mut config = test_config("unused", rpc.server.uri());
        configure(&mut config.chains[0]);
        let provider = http_provider_boxed(&rpc.server.uri());
        let faucet = Arc::new(
            Faucet::new(
                config.faucet_mnemonic.clone(),
                provider.clone(),
                &test_support::chain_existential(&config),
            )
            .unwrap(),
        );
        Sweeper::new(
            config.chains[0].clone(),
            test_webhook_deliverer(self.db.clone()),
            self.db.clone(),
            Wallet::new(TEST_MNEMONIC.to_string()),
            provider,
            faucet,
        )
    }

    fn swept_webhook(&self, deposit_key: &str) -> Option<Value> {
        self.db
            .get_webhook_delivery(&format!("{TEST_CHAIN}:{deposit_key}"), "deposit_swept")
            .unwrap()
            .map(|row| serde_json::from_str(&row.payload).unwrap())
    }

    fn detected(&self) -> usize {
        self.db
            .get_detected_erc20_deposits(TEST_CHAIN)
            .unwrap()
            .len()
    }
}

fn target_for(
    token: &str,
    build: impl FnOnce(&mut SweepTarget),
) -> impl FnOnce(&mut crate::config::ChainConfig) {
    let token = token.to_lowercase();
    move |chain| {
        let mut target = SweepTarget {
            kind: TargetKind::Transfer,
            address: Some(TARGET_A.to_string()),
            min: None,
            max: None,
            admits_only: false,
            per_sender: false,
            per_transfer: false,
            notify_url: None,
            notify_token_env: None,
            cctp: None,
        };
        build(&mut target);
        chain.token_targets.insert(token, target);
    }
}

// ---------------------------------------------------------------- REQ-SW-5

#[tokio::test]
async fn req_sw_5_reverted_sweep_is_not_marked_swept() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "1000", Some(SENDER_A));
    let tx = sweep_tx(1);
    let rpc = Rpc::start(
        1000,
        vec![tx.clone()],
        vec![(
            tx.clone(),
            receipt_json(&tx, 11, 2, &fx.addr, TOKEN, false, vec![]),
        )],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, |_| {});

    // One pass sends; the next reads the reverted receipt.
    sweeper.process_deposits_n(2).await.unwrap();

    // Not swept, no webhook, no sweep recorded, and the failure is counted.
    assert_eq!(fx.detected(), 1);
    assert!(fx.swept_webhook("0xaaa:1").is_none());
    assert!(fx.db.get_sweeps(TEST_CHAIN, "0xaaa:1").unwrap().is_empty());
    assert_eq!(
        fx.db
            .get_sweep_failure_count(TEST_CHAIN, "0xaaa:1")
            .unwrap(),
        1
    );

    // REQ-SW-4: five consecutive failures fail the deposit; still no webhook.
    sweeper.process_deposits_n(4).await.unwrap();
    assert_eq!(fx.detected(), 0);
    assert_eq!(
        fx.db.deposit_queue_counts(TEST_CHAIN).unwrap().erc20_failed,
        1
    );
    assert!(fx.swept_webhook("0xaaa:1").is_none());
}

#[tokio::test]
async fn req_sw_5_reverted_native_sweep_is_not_marked_swept() {
    let fx = fixture();
    fx.db
        .record_native_deposit_atomic(
            &NewNativeDeposit {
                chain: TEST_CHAIN.into(),
                tx_hash: "0xnative".into(),
                account_id: "user_1".into(),
                amount: "1000000000000000000".into(),
                from_address: Some(SENDER_A.into()),
            },
            None,
        )
        .unwrap();
    let tx = sweep_tx(2);
    let rpc = Rpc::start(
        0,
        vec![tx.clone()],
        vec![(
            tx.clone(),
            receipt_json(&tx, 11, 0, &fx.addr, TEST_TREASURY, false, vec![]),
        )],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, |_| {});

    sweeper.process_deposits_once().await.unwrap();

    assert_eq!(rpc.sent(), 1);
    assert_eq!(fx.db.get_detected_deposits(TEST_CHAIN).unwrap().len(), 1);
    assert!(fx
        .db
        .get_webhook_delivery(&format!("{TEST_CHAIN}:0xnative"), "deposit_swept")
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn req_sw_5_successful_native_sweep_sends_swept_webhook_with_from_address() {
    let fx = fixture();
    fx.db
        .record_native_deposit_atomic(
            &NewNativeDeposit {
                chain: TEST_CHAIN.into(),
                tx_hash: "0xnative".into(),
                account_id: "user_1".into(),
                amount: "1000000000000000000".into(),
                from_address: Some(SENDER_A.into()),
            },
            None,
        )
        .unwrap();
    let tx = sweep_tx(3);
    let rpc = Rpc::start(
        0,
        vec![tx.clone()],
        vec![(
            tx.clone(),
            receipt_json(&tx, 11, 0, &fx.addr, TEST_TREASURY, true, vec![]),
        )],
    )
    .await;
    fx.sweeper(&rpc, |_| {})
        .process_deposits_n(2)
        .await
        .unwrap();

    assert!(fx.db.get_detected_deposits(TEST_CHAIN).unwrap().is_empty());
    let row = fx
        .db
        .get_webhook_delivery(&format!("{TEST_CHAIN}:0xnative"), "deposit_swept")
        .unwrap()
        .expect("deposit_swept is in the outbox");
    let payload: Value = serde_json::from_str(&row.payload).unwrap();
    assert_eq!(payload["token_type"], "native");
    // REQ-WH-9, and REQ-WH-4: a native event carries no sweep fields.
    assert_eq!(payload["from_address"], SENDER_A);
    assert!(payload.get("sweeps").is_none());
    assert!(payload.get("sweep_tx_hash").is_none());
}

// --------------------------------------------------------------- REQ-SW-10

#[tokio::test]
async fn req_sw_10_coordinate_comes_from_receipt_log_index_not_tx_position() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "1000", Some(SENDER_A));
    let tx = sweep_tx(4);
    // Transaction index 2 in block 11; the Transfer into the target is log 17
    // of the block. An unrelated token's log and a same-token transfer to some
    // other address come first and must be ignored.
    let receipt = receipt_json(
        &tx,
        11,
        2,
        &fx.addr,
        TOKEN,
        true,
        vec![
            transfer_log_json(OTHER_TOKEN, &fx.addr, TARGET_A, 1000, 15, &tx, 11, 2),
            transfer_log_json(TOKEN, &fx.addr, SENDER_B, 1000, 16, &tx, 11, 2),
            transfer_log_json(TOKEN, &fx.addr, TARGET_A, 1000, 17, &tx, 11, 2),
        ],
    );
    let rpc = Rpc::start(1000, vec![tx.clone()], vec![(tx.clone(), receipt)]).await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));

    sweeper.process_deposits_n(2).await.unwrap();

    assert_eq!(fx.detected(), 0);
    let stored = fx.db.get_sweeps(TEST_CHAIN, "0xaaa:1").unwrap();
    assert_eq!(
        stored,
        vec![SweepRecord {
            sweep_tx_hash: rpc.hash(0),
            sweep_block_number: 11,
            sweep_block_hash: hash32(11),
            sweep_log_index: 17,
            sweep_amount: "1000".into(),
            sweep_target: Some(checksum(TARGET_A)),
        }]
    );
    let payload = fx.swept_webhook("0xaaa:1").expect("deposit_swept enqueued");
    assert_eq!(payload["sweep_tx_hash"], rpc.hash(0));
    assert_eq!(payload["sweeps"].as_array().unwrap().len(), 1);
    assert_eq!(payload["sweeps"][0]["sweep_tx_hash"], rpc.hash(0));
    assert_eq!(payload["sweeps"][0]["sweep_block_number"], 11);
    assert_eq!(payload["sweeps"][0]["sweep_block_hash"], hash32(11));
    assert_eq!(payload["sweeps"][0]["sweep_log_index"], 17);
    assert_eq!(payload["sweeps"][0]["sweep_amount"], "1000");
    assert_eq!(payload["sweeps"][0]["sweep_target"], checksum(TARGET_A));
    assert_eq!(payload["original_tx_hash"], "0xaaa");
    assert_eq!(payload["from_address"], SENDER_A);
}

#[tokio::test]
async fn req_sw_10_receipt_without_a_transfer_into_the_target_goes_to_review_with_an_alert() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "1000", Some(SENDER_A));
    let tx = sweep_tx(5);
    let rpc = Rpc::start(
        1000,
        vec![tx.clone()],
        vec![(
            tx.clone(),
            receipt_json(&tx, 11, 2, &fx.addr, TOKEN, true, vec![]),
        )],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, |_| {});

    sweeper.process_deposits_n(2).await.unwrap();

    // Not settled, not retried, no webhook: an operator looks.
    assert_eq!(fx.detected(), 0);
    assert_eq!(
        fx.db
            .get_review_kind(TEST_CHAIN, "0xaaa:1")
            .unwrap()
            .as_deref(),
        Some("sweep_review")
    );
    assert!(fx.swept_webhook("0xaaa:1").is_none());
    assert_eq!(
        fx.db
            .deposit_queue_counts(TEST_CHAIN)
            .unwrap()
            .erc20_needs_review,
        1
    );
    sweeper.process_deposits_n(2).await.unwrap();
    assert_eq!(rpc.sent(), 1, "a deposit in review is never swept again");
}

#[tokio::test]
async fn req_sw_10_matched_transfer_with_a_different_value_goes_to_review() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "1000", Some(SENDER_A));
    let tx = sweep_tx(6);
    // The Transfer into the target moved 900, not the planned 1000.
    let rpc = Rpc::start(
        1000,
        vec![tx.clone()],
        vec![(
            tx.clone(),
            ok_receipt(&tx, 11, 3, TOKEN, &fx.addr, TARGET_A, 900),
        )],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    sweeper.process_deposits_n(2).await.unwrap();
    assert_eq!(fx.detected(), 0);
    assert_eq!(
        fx.db
            .get_review_kind(TEST_CHAIN, "0xaaa:1")
            .unwrap()
            .as_deref(),
        Some("sweep_review")
    );
    assert!(fx.swept_webhook("0xaaa:1").is_none());
    assert!(fx.db.get_sweeps(TEST_CHAIN, "0xaaa:1").unwrap().is_empty());
}

#[tokio::test]
async fn req_sw_10_old_rows_without_coordinates_stay_valid() {
    // A deposit recorded by the old calls (no sender, no sweeps) still reads.
    let fx = fixture();
    fx.db
        .record_erc20_deposit(TEST_CHAIN, "0xold", 3, "user_1", "5", TOKEN, "USDT")
        .unwrap();
    let deposits = fx.db.get_detected_erc20_deposits(TEST_CHAIN).unwrap();
    assert_eq!(deposits.len(), 1);
    assert_eq!(deposits[0].from_address, None);
    assert!(fx.db.get_sweeps(TEST_CHAIN, "0xold:3").unwrap().is_empty());
}

// ---------------------------------------------------------------- REQ-WH-9

fn log_block_rpc_mocks_native_and_token(
    to_addr: &str,
    native_tx: &str,
    token_tx: &str,
) -> (Value, Value) {
    let block = native_tx_block_response(10, to_addr, native_tx);
    let logs = json!({
        "jsonrpc": "2.0", "id": 1,
        "result": [transfer_log_json(TOKEN, SENDER_A, to_addr, 2_000_000, 7, token_tx, 10, 1)]
    });
    (block, logs)
}

async fn monitor_rpc(block: Value, logs: Value, token_calls_fail: bool) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_json_contains("eth_blockNumber"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0", "id": 1, "result": "0xA"
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(body_json_contains("eth_getBlockByNumber"))
        .respond_with(ResponseTemplate::new(200).set_body_json(block))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(body_json_contains("eth_getLogs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(logs))
        .mount(&server)
        .await;
    if token_calls_fail {
        Mock::given(method("POST"))
            .and(body_json_contains("eth_call"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": 1,
                "error": {"code": 3, "message": "execution reverted"}
            })))
            .mount(&server)
            .await;
    }
    server
}

fn monitor_for(fx: &Fixture, server: &MockServer) -> Monitor {
    let mut config = test_config("unused", server.uri());
    config.chains[0].get_logs_max_retries = 1;
    config.chains[0].get_logs_delay_ms = 1;
    Monitor::new(
        config.chains[0].clone(),
        test_webhook_deliverer(fx.db.clone()),
        fx.db.clone(),
        http_provider_boxed(&server.uri()),
    )
}

/// Addresses the monitor derives are checksummed; compare ignoring case.
fn assert_addr(actual: &Value, expected: &str) {
    assert!(
        actual
            .as_str()
            .is_some_and(|a| a.eq_ignore_ascii_case(expected)),
        "{actual} != {expected}"
    );
}

#[tokio::test]
async fn req_wh_9_from_address_is_stored_and_sent_in_both_events() {
    let fx = fixture();
    let (block, logs) =
        log_block_rpc_mocks_native_and_token(&fx.addr, &hash32(0xa1), &hash32(0xa2));
    let server = monitor_rpc(block, logs, false).await;
    monitor_for(&fx, &server).catch_up_once().await.unwrap();

    // deposit_detected, token: sender is the Transfer's `from`.
    let token_id = format!("{TEST_CHAIN}:{}:7", hash32(0xa2));
    let row = fx
        .db
        .get_webhook_delivery(&token_id, "deposit_detected")
        .unwrap()
        .expect("token deposit_detected is in the outbox");
    let detected: Value = serde_json::from_str(&row.payload).unwrap();
    assert_addr(&detected["from_address"], SENDER_A);
    assert_eq!(detected["token_type"], "erc20");

    // deposit_detected, native: sender is the transaction's `from`.
    let native_id = format!("{TEST_CHAIN}:{}", hash32(0xa1));
    let row = fx
        .db
        .get_webhook_delivery(&native_id, "deposit_detected")
        .unwrap()
        .expect("native deposit_detected is in the outbox");
    let detected: Value = serde_json::from_str(&row.payload).unwrap();
    assert_addr(
        &detected["from_address"],
        "0x0000000000000000000000000000000000000001",
    );
    assert_eq!(
        fx.db
            .get_deposit_from_address(TEST_CHAIN, &hash32(0xa1))
            .unwrap()
            .as_deref(),
        Some("0x0000000000000000000000000000000000000001")
    );

    // deposit_swept, token: the stored sender comes back.
    let key = format!("{}:7", hash32(0xa2));
    let tx = sweep_tx(6);
    let rpc = Rpc::start(
        2_000_000,
        vec![tx.clone()],
        vec![(
            tx.clone(),
            ok_receipt(&tx, 11, 4, TOKEN, &fx.addr, TEST_TREASURY, 2_000_000),
        )],
    )
    .await;
    fx.sweeper(&rpc, |_| {})
        .process_deposits_n(2)
        .await
        .unwrap();
    let swept = fx.swept_webhook(&key).expect("token deposit_swept");
    assert_addr(&swept["from_address"], SENDER_A);
}

// ---------------------------------------------------------------- REQ-SW-6

#[tokio::test]
async fn req_sw_6_hold_detects_and_notifies_but_never_sweeps_then_releases() {
    let fx = fixture();
    let (block, logs) = (
        empty_block_rpc_response(),
        json!({
            "jsonrpc": "2.0", "id": 1,
            "result": [transfer_log_json(TOKEN, SENDER_A, &fx.addr, 900, 3, &hash32(0xb1), 10, 0)]
        }),
    );
    let server = monitor_rpc(block, logs, false).await;
    monitor_for(&fx, &server).catch_up_once().await.unwrap();

    // Detected and notified.
    assert_eq!(fx.detected(), 1);
    let id = format!("{TEST_CHAIN}:{}:3", hash32(0xb1));
    assert!(fx
        .db
        .get_webhook_delivery(&id, "deposit_detected")
        .unwrap()
        .is_some());

    // Held: any number of passes, nothing is sent, nothing is counted.
    let key = format!("{}:3", hash32(0xb1));
    let tx = sweep_tx(7);
    let rpc = Rpc::start(
        900,
        vec![tx.clone()],
        vec![(
            tx.clone(),
            ok_receipt(&tx, 11, 5, TOKEN, &fx.addr, TARGET_A, 900),
        )],
    )
    .await;
    let hold = |chain: &mut crate::config::ChainConfig| {
        chain.token_targets.insert(
            TOKEN.to_lowercase(),
            SweepTarget {
                kind: TargetKind::Hold,
                address: None,
                min: None,
                max: None,
                admits_only: false,
                per_sender: false,
                per_transfer: false,
                notify_url: None,
                notify_token_env: None,
                cctp: None,
            },
        );
    };
    let held = fx.sweeper(&rpc, hold);
    for _ in 0..3 {
        held.process_deposits_n(2).await.unwrap();
    }
    assert_eq!(rpc.sent(), 0);
    assert_eq!(fx.detected(), 1);
    assert_eq!(fx.db.get_sweep_failure_count(TEST_CHAIN, &key).unwrap(), 0);
    assert!(fx.swept_webhook(&key).is_none());

    // The kind changes: the held deposit is swept on the next pass.
    let released = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    released.process_deposits_n(2).await.unwrap();
    assert_eq!(rpc.sent(), 1);
    assert_eq!(fx.detected(), 0);
    let payload = fx.swept_webhook(&key).expect("released deposit is swept");
    assert_eq!(payload["sweeps"][0]["sweep_amount"], "900");
}

// ---------------------------------------------------------------- REQ-SW-7

#[tokio::test]
async fn req_sw_7_below_minimum_waits_until_later_deposits_reach_it() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "400", Some(SENDER_A));
    let tx = sweep_tx(8);
    let rpc = Rpc::start(
        400,
        vec![tx.clone()],
        vec![(
            tx.clone(),
            ok_receipt(&tx, 11, 1, TOKEN, &fx.addr, TARGET_A, 1100),
        )],
    )
    .await;
    let sweeper = fx.sweeper(
        &rpc,
        target_for(TOKEN, |t| t.min = Some(U256::from(1000u64))),
    );

    sweeper.process_deposits_n(2).await.unwrap();
    assert_eq!(rpc.sent(), 0, "below the minimum, nothing is swept");
    assert_eq!(fx.detected(), 1);
    assert_eq!(
        fx.db
            .get_sweep_failure_count(TEST_CHAIN, "0xaaa:1")
            .unwrap(),
        0
    );

    // More arrives; the balance reaches the minimum; it is swept whole.
    fx.token_deposit("0xbbb", 2, "700", Some(SENDER_B));
    rpc.set_balance(1100);
    sweeper.process_deposits_n(2).await.unwrap();
    assert_eq!(rpc.sent(), 1);
    assert_eq!(fx.detected(), 0);
    let first = fx.swept_webhook("0xaaa:1").unwrap();
    let second = fx.swept_webhook("0xbbb:2").unwrap();
    assert_eq!(first["sweeps"], second["sweeps"], "one sweep settled both");
    assert_eq!(first["sweeps"][0]["sweep_amount"], "1100");
}

#[tokio::test]
async fn req_sw_7_above_maximum_splits_into_sweeps_with_one_webhook() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "250", Some(SENDER_A));
    let (t1, t2, t3) = (sweep_tx(11), sweep_tx(12), sweep_tx(13));
    let rpc = Rpc::start(
        250,
        vec![t1.clone(), t2.clone(), t3.clone()],
        vec![
            (
                t1.clone(),
                ok_receipt(&t1, 20, 3, TOKEN, &fx.addr, TARGET_A, 100),
            ),
            (
                t2.clone(),
                ok_receipt(&t2, 21, 8, TOKEN, &fx.addr, TARGET_A, 100),
            ),
            (
                t3.clone(),
                ok_receipt(&t3, 22, 1, TOKEN, &fx.addr, TARGET_A, 50),
            ),
        ],
    )
    .await;
    let sweeper = fx.sweeper(
        &rpc,
        target_for(TOKEN, |t| t.max = Some(U256::from(100u64))),
    );

    sweeper.process_deposits_n(8).await.unwrap();

    assert_eq!(rpc.sent(), 3, "250 with a maximum of 100 is three sweeps");
    assert_eq!(fx.detected(), 0);
    let payload = fx.swept_webhook("0xaaa:1").expect("one deposit_swept");
    let sweeps = payload["sweeps"].as_array().unwrap();
    assert_eq!(sweeps.len(), 3);
    let amounts: Vec<&str> = sweeps
        .iter()
        .map(|s| s["sweep_amount"].as_str().unwrap())
        .collect();
    assert_eq!(amounts, ["100", "100", "50"]);
    let blocks: Vec<u64> = sweeps
        .iter()
        .map(|s| s["sweep_block_number"].as_u64().unwrap())
        .collect();
    assert_eq!(blocks, [20, 21, 22]);
    assert_eq!(
        payload["sweep_tx_hash"],
        rpc.hash(0),
        "top level is the first entry's"
    );
    assert_eq!(sweeps[0]["sweep_tx_hash"], rpc.hash(0));
    // One webhook for the deposit, not one per sweep.
    let rows = fx
        .db
        .get_pending_webhook_delivery_keys(5, 50)
        .unwrap()
        .into_iter()
        .filter(|(_, event)| event == "deposit_swept")
        .count();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn req_sw_7_split_waits_for_its_last_sweep_and_resumes_after_a_failure() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "250", Some(SENDER_A));
    let (t1, t2, t3, t4) = (sweep_tx(21), sweep_tx(22), sweep_tx(23), sweep_tx(24));
    let rpc = Rpc::start(
        250,
        vec![t1.clone(), t2.clone(), t3.clone(), t4.clone()],
        vec![
            (
                t1.clone(),
                ok_receipt(&t1, 20, 3, TOKEN, &fx.addr, TARGET_A, 100),
            ),
            // The second sweep reverts.
            (
                t2.clone(),
                receipt_json(&t2, 21, 0, &fx.addr, TOKEN, false, vec![]),
            ),
            (
                t3.clone(),
                ok_receipt(&t3, 22, 4, TOKEN, &fx.addr, TARGET_A, 100),
            ),
            (
                t4.clone(),
                ok_receipt(&t4, 23, 5, TOKEN, &fx.addr, TARGET_A, 50),
            ),
        ],
    )
    .await;
    let sweeper = fx.sweeper(
        &rpc,
        target_for(TOKEN, |t| t.max = Some(U256::from(100u64))),
    );

    // One part per pass: the first is sent, nothing is settled.
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(rpc.sent(), 1);
    assert_eq!(fx.detected(), 1);
    assert!(fx.swept_webhook("0xaaa:1").is_none());

    // Then: part 1 recorded and part 2 sent (it reverts), part 2 failed and
    // retried, part 3 recorded and the last 50 sent, then settled by the
    // recorded sweeps.
    sweeper.process_deposits_n(5).await.unwrap();
    assert_eq!(fx.detected(), 0);
    let payload = fx.swept_webhook("0xaaa:1").unwrap();
    let hashes: Vec<&str> = payload["sweeps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["sweep_tx_hash"].as_str().unwrap())
        .collect();
    assert_eq!(
        hashes,
        [
            rpc.hash(0).as_str(),
            rpc.hash(2).as_str(),
            rpc.hash(3).as_str()
        ]
    );
}

#[test]
fn req_sw_7_plan_sweep_parts_respects_both_bounds() {
    let u = |n: u64| Some(U256::from(n));
    let part = |amount: u64, min: Option<u64>, max: Option<u64>, even: bool| {
        next_sweep_part(U256::from(amount), min.and_then(u), max.and_then(u), even)
    };
    // No bounds: all of it. Zero: nothing.
    assert_eq!(part(250, None, None, false), u(250));
    assert_eq!(part(0, None, None, false), None);
    // Below the minimum waits.
    assert_eq!(part(99, Some(100), None, false), None);
    // At the maximum is one part; above it, parts of the maximum.
    assert_eq!(part(100, None, Some(100), false), u(100));
    assert_eq!(part(250, None, Some(100), false), u(100));
    // A tail under the minimum is avoided by cutting the part, when both fit.
    assert_eq!(part(130, Some(50), Some(100), false), u(80));
    // When both cannot fit, the part is the maximum and the tail is dust that waits.
    assert_eq!(part(110, Some(90), Some(100), false), u(100));
    // per_transfer splits evenly: parts near equal, never above the maximum.
    assert_eq!(part(250, None, Some(100), true), u(84));
    assert_eq!(part(1000, None, Some(100), true), u(100));
}

// ---------------------------------------------------------------- REQ-SW-8

fn chains_toml(extra_chain_lines: &str, default_target: &str) -> String {
    format!(
        r#"
[[chains]]
name = "polygon"
chain_id = 137
rpc_url = "http://localhost:8545"
treasury_address = "{default_target}"
faucet_address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
allowed_token_addresses = ["{TOKEN}", "{OTHER_TOKEN}"]
{extra_chain_lines}
"#
    )
}

#[test]
fn req_sw_8_admits_only_refused_when_another_token_routes_to_the_address() {
    let toml = chains_toml(
        &format!(
            r#"
[chains.token_treasuries]
"{OTHER_TOKEN}" = "{TARGET_A}"

[chains.token_targets."{TOKEN}"]
kind = "transfer"
address = "{TARGET_A}"
admits_only = true
"#
        ),
        TEST_TREASURY,
    );
    let err = parse_chains_toml(&toml).unwrap_err().to_string();
    assert!(err.contains("admits only"), "{err}");
    assert!(
        err.to_lowercase().contains(&OTHER_TOKEN.to_lowercase()),
        "{err}"
    );
}

#[test]
fn req_sw_8_admits_only_refused_when_a_token_target_table_shares_the_address() {
    let toml = chains_toml(
        &format!(
            r#"
[chains.token_targets."{TOKEN}"]
kind = "transfer"
address = "{TARGET_A}"
admits_only = true

[chains.token_targets."{OTHER_TOKEN}"]
kind = "transfer"
address = "{TARGET_A}"
"#
        ),
        TEST_TREASURY,
    );
    assert!(parse_chains_toml(&toml).is_err());
}

#[test]
fn req_sw_8_admits_only_refused_when_the_default_target_or_native_coin_routes_there() {
    let toml = chains_toml(
        &format!(
            r#"
[chains.token_targets."{TOKEN}"]
kind = "transfer"
address = "{TARGET_A}"
admits_only = true
"#
        ),
        // The network default target is also where the native coin goes.
        TARGET_A,
    );
    let err = parse_chains_toml(&toml).unwrap_err().to_string();
    assert!(err.contains("default target"), "{err}");
    assert!(err.contains("native coin"), "{err}");
}

#[test]
fn req_sw_8_admits_only_accepted_when_nothing_else_routes_there() {
    let toml = chains_toml(
        &format!(
            r#"
[chains.token_targets."{TOKEN}"]
kind = "transfer"
address = "{TARGET_A}"
admits_only = true
min = "1000000"
max = "50000000000"
per_sender = true
"#
        ),
        TEST_TREASURY,
    );
    let chains = parse_chains_toml(&toml).unwrap();
    let target = chains[0].target_for_token(TOKEN);
    assert_eq!(target.kind, TargetKind::Transfer);
    assert_eq!(target.address.as_deref(), Some(TARGET_A));
    assert_eq!(target.min, Some(U256::from(1_000_000u64)));
    assert_eq!(target.max, Some(U256::from(50_000_000_000u64)));
    assert!(target.admits_only && target.per_sender);
    // The other token still goes to the default target.
    let other = chains[0].target_for_token(OTHER_TOKEN);
    assert_eq!(other.address.as_deref(), Some(TEST_TREASURY));
    assert!(!other.admits_only);
}

#[test]
fn req_sw_6_existing_token_treasuries_map_keeps_working() {
    let toml = chains_toml(
        &format!(
            r#"
[chains.token_treasuries]
"{TOKEN}" = "{TARGET_A}"
"#
        ),
        TEST_TREASURY,
    );
    let chains = parse_chains_toml(&toml).unwrap();
    let target = chains[0].target_for_token(TOKEN);
    assert_eq!(target.kind, TargetKind::Transfer);
    assert_eq!(target.address.as_deref(), Some(TARGET_A));
    assert_eq!(chains[0].treasury_for_token(TOKEN), TARGET_A);
}

#[test]
fn req_sw_6_token_target_validation() {
    let table = |body: &str| {
        chains_toml(
            &format!("[chains.token_targets.\"{TOKEN}\"]\n{body}\n"),
            TEST_TREASURY,
        )
    };
    // hold parses and routes nowhere.
    let chains = parse_chains_toml(&table("kind = \"hold\"")).unwrap();
    let target = chains[0].target_for_token(TOKEN);
    assert_eq!(target.kind, TargetKind::Hold);
    assert_eq!(target.address, None);
    // directed_deposit is not built.
    assert!(parse_chains_toml(&table("kind = \"directed_deposit\"")).is_err());
    // transfer needs an address; hold takes no address or bounds.
    assert!(parse_chains_toml(&table("kind = \"transfer\"")).is_err());
    assert!(parse_chains_toml(&table(&format!(
        "kind = \"hold\"\naddress = \"{TARGET_A}\""
    )))
    .is_err());
    // Bounds: min must not exceed max; max must not be zero.
    let bounded = |bounds: &str| {
        table(&format!(
            "kind = \"transfer\"\naddress = \"{TARGET_A}\"\n{bounds}"
        ))
    };
    assert!(parse_chains_toml(&bounded("min = \"10\"\nmax = \"5\"")).is_err());
    assert!(parse_chains_toml(&bounded("max = \"0\"")).is_err());
    assert!(parse_chains_toml(&bounded("min = \"5\"\nmax = \"5\"")).is_ok());
    // A token is in token_treasuries or token_targets, not both.
    let both = chains_toml(
        &format!(
            "[chains.token_treasuries]\n\"{TOKEN}\" = \"{TARGET_A}\"\n[chains.token_targets.\"{TOKEN}\"]\nkind = \"hold\"\n"
        ),
        TEST_TREASURY,
    );
    assert!(parse_chains_toml(&both).is_err());
    // A target for a token that is not admitted is refused.
    let stranger = chains_toml(
        "[chains.token_targets.\"0x1111111111111111111111111111111111111111\"]\nkind = \"hold\"\n",
        TEST_TREASURY,
    );
    assert!(parse_chains_toml(&stranger).is_err());
}

// ---------------------------------------------------------------- REQ-SW-12

#[tokio::test]
async fn req_sw_12_per_sender_two_senders_get_two_sweeps_never_mixed() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "500", Some(SENDER_A));
    fx.token_deposit("0xbbb", 2, "300", Some(SENDER_B));
    let (t1, t2) = (sweep_tx(31), sweep_tx(32));
    // The address holds 800; each sweep must move only one sender's share.
    let rpc = Rpc::start(
        800,
        vec![t1.clone(), t2.clone()],
        vec![
            (
                t1.clone(),
                ok_receipt(&t1, 30, 2, TOKEN, &fx.addr, TARGET_A, 500),
            ),
            (
                t2.clone(),
                ok_receipt(&t2, 31, 6, TOKEN, &fx.addr, TARGET_A, 300),
            ),
        ],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |t| t.per_sender = true));

    sweeper.process_deposits_n(6).await.unwrap();

    assert_eq!(rpc.sent(), 2, "two senders, two sweeps");
    let calldata = rpc.estimate_bodies().await;
    let amount_hex = |n: u64| format!("{n:064x}");
    assert!(calldata.iter().any(|b| b.contains(&amount_hex(500))));
    assert!(calldata.iter().any(|b| b.contains(&amount_hex(300))));
    assert!(calldata.iter().all(|b| !b.contains(&amount_hex(800))));

    let a = fx.swept_webhook("0xaaa:1").unwrap();
    let b = fx.swept_webhook("0xbbb:2").unwrap();
    assert_eq!(a["sweeps"].as_array().unwrap().len(), 1);
    assert_eq!(b["sweeps"].as_array().unwrap().len(), 1);
    assert_eq!(a["sweeps"][0]["sweep_amount"], "500");
    assert_eq!(b["sweeps"][0]["sweep_amount"], "300");
    assert_ne!(a["sweep_tx_hash"], b["sweep_tx_hash"]);
    assert_eq!(a["from_address"], SENDER_A);
    assert_eq!(b["from_address"], SENDER_B);
}

#[tokio::test]
async fn req_sw_12_per_sender_deposits_of_one_sender_accumulate_to_the_minimum() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "400", Some(SENDER_A));
    fx.token_deposit("0xbbb", 2, "400", Some(SENDER_B));
    let t1 = sweep_tx(41);
    let rpc = Rpc::start(
        800,
        vec![t1.clone()],
        vec![(
            t1.clone(),
            ok_receipt(&t1, 40, 2, TOKEN, &fx.addr, TARGET_A, 600),
        )],
    )
    .await;
    let sweeper = fx.sweeper(
        &rpc,
        target_for(TOKEN, |t| {
            t.per_sender = true;
            t.min = Some(U256::from(500u64));
        }),
    );

    // 400 from each sender: both below the minimum, even though the address
    // holds 800 (more than the minimum). Nothing is swept.
    sweeper.process_deposits_n(2).await.unwrap();
    assert_eq!(rpc.sent(), 0);
    assert_eq!(fx.detected(), 2);

    // Sender A sends 200 more: A's 600 reaches the minimum; B's 400 still waits.
    fx.token_deposit("0xccc", 3, "200", Some(SENDER_A));
    rpc.set_balance(1000);
    sweeper.process_deposits_n(2).await.unwrap();
    assert_eq!(rpc.sent(), 1);
    assert_eq!(fx.detected(), 1, "sender B's deposit is still waiting");
    let first = fx.swept_webhook("0xaaa:1").unwrap();
    let third = fx.swept_webhook("0xccc:3").unwrap();
    assert_eq!(first["sweeps"], third["sweeps"]);
    assert_eq!(first["sweeps"][0]["sweep_amount"], "600");
    assert!(fx.swept_webhook("0xbbb:2").is_none());
}

#[tokio::test]
async fn no_sender_on_per_sender_target_goes_to_review() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", None);
    fx.token_deposit("0xbbb", 2, "200", Some(SENDER_A));
    let t1 = sweep_tx(51);
    let rpc = Rpc::start(
        300,
        vec![t1.clone()],
        vec![(
            t1.clone(),
            ok_receipt(&t1, 50, 1, TOKEN, &fx.addr, TARGET_A, 200),
        )],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |t| t.per_sender = true));
    sweeper.process_deposits_n(2).await.unwrap();
    // The sender-less deposit has no refund address: never swept, for an operator.
    assert_eq!(
        fx.db
            .get_review_kind(TEST_CHAIN, "0xaaa:1")
            .unwrap()
            .as_deref(),
        Some("no_sender")
    );
    assert!(fx.swept_webhook("0xaaa:1").is_none());
    // The sender that is known is still swept (its own 200 only).
    assert_eq!(rpc.sent(), 1);
    assert!(fx.swept_webhook("0xbbb:2").is_some());
}

#[tokio::test]
async fn req_sw_7_a_deposit_that_joined_after_the_sweeps_does_not_block_settling_the_others() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    // A sweep for the first deposit went out in an earlier pass (crash before settling).
    fx.db
        .record_sweep(
            TEST_CHAIN,
            &["0xaaa:1".to_string()],
            &SweepRecord {
                sweep_tx_hash: sweep_tx(90),
                sweep_block_number: 5,
                sweep_block_hash: hash32(5),
                sweep_log_index: 2,
                sweep_amount: "100".into(),
                sweep_target: None,
            },
        )
        .unwrap();
    // A second deposit arrived since; the address now holds nothing.
    fx.token_deposit("0xbbb", 2, "50", Some(SENDER_B));
    let rpc = Rpc::start(0, vec![sweep_tx(91)], vec![]).await;
    fx.sweeper(&rpc, |_| {})
        .process_deposits_once()
        .await
        .unwrap();

    assert!(
        fx.swept_webhook("0xaaa:1").is_some(),
        "the swept deposit is settled"
    );
    assert_eq!(fx.detected(), 1, "the newcomer waits for a later pass");
    assert!(fx.swept_webhook("0xbbb:2").is_none());
    assert_eq!(
        fx.db
            .get_sweep_failure_count(TEST_CHAIN, "0xaaa:1")
            .unwrap(),
        0
    );
}

// ---------------------------------------------------------------- REQ-SW-9

#[tokio::test]
async fn req_sw_9_each_sweep_is_a_single_transfer_into_the_target() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "250", Some(SENDER_A));
    let (t1, t2, t3) = (sweep_tx(61), sweep_tx(62), sweep_tx(63));
    let rpc = Rpc::start(
        250,
        vec![t1.clone(), t2.clone(), t3.clone()],
        vec![
            (
                t1.clone(),
                ok_receipt(&t1, 60, 1, TOKEN, &fx.addr, TARGET_A, 100),
            ),
            (
                t2.clone(),
                ok_receipt(&t2, 61, 1, TOKEN, &fx.addr, TARGET_A, 100),
            ),
            (
                t3.clone(),
                ok_receipt(&t3, 62, 1, TOKEN, &fx.addr, TARGET_A, 50),
            ),
        ],
    )
    .await;
    let sweeper = fx.sweeper(
        &rpc,
        target_for(TOKEN, |t| t.max = Some(U256::from(100u64))),
    );
    sweeper.process_deposits_n(8).await.unwrap();

    // One transaction and one `transfer(target, part)` per part, to the target.
    assert_eq!(rpc.sent(), 3);
    let calldata = rpc.estimate_bodies().await;
    assert_eq!(calldata.len(), 3);
    let selector = "a9059cbb"; // transfer(address,uint256)
    let target_word = format!("{:0>64}", TARGET_A.trim_start_matches("0x"));
    for body in &calldata {
        assert!(
            body.contains(selector) && body.contains(&target_word),
            "{body}"
        );
    }
}

// ---------------------------------------------------------------- REQ-SW-3

#[tokio::test]
async fn req_sw_3_zero_balance_deposit_is_marked_swept_after_ten_passes_without_a_webhook() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let rpc = Rpc::start(0, vec![sweep_tx(71)], vec![]).await;
    let sweeper = fx.sweeper(&rpc, |_| {});
    for _ in 0..9 {
        sweeper.process_deposits_once().await.unwrap();
    }
    assert_eq!(fx.detected(), 1);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(fx.detected(), 0);
    assert_eq!(rpc.sent(), 0);
    assert!(fx.swept_webhook("0xaaa:1").is_none());
}

// --------------------------------------------------------------- REQ-DT-10

#[tokio::test]
async fn req_dt_10_unknown_symbol_deposit_is_detected_and_really_swept() {
    let fx = fixture();
    // The token's metadata is not stored and `symbol()` reverts.
    let token = OTHER_TOKEN;
    let block = empty_block_rpc_response();
    let logs = json!({
        "jsonrpc": "2.0", "id": 1,
        "result": [transfer_log_json(token, SENDER_A, &fx.addr, 777, 2, &hash32(0xc1), 10, 0)]
    });
    let server = monitor_rpc(block, logs, true).await;
    monitor_for(&fx, &server).catch_up_once().await.unwrap();

    let deposits = fx.db.get_detected_erc20_deposits(TEST_CHAIN).unwrap();
    assert_eq!(
        deposits.len(),
        1,
        "an unreadable symbol no longer drops the deposit"
    );
    assert_eq!(deposits[0].token_symbol, "UNKNOWN");
    let key = deposits[0].key.clone();
    let id = format!("{TEST_CHAIN}:{key}");
    let detected: Value = serde_json::from_str(
        &fx.db
            .get_webhook_delivery(&id, "deposit_detected")
            .unwrap()
            .unwrap()
            .payload,
    )
    .unwrap();
    assert_eq!(detected["token_symbol"], "UNKNOWN");

    // And it is swept like any admitted token: a real sweep, a real coordinate.
    let tx = sweep_tx(81);
    let rpc = Rpc::start(
        777,
        vec![tx.clone()],
        vec![(
            tx.clone(),
            ok_receipt(&tx, 12, 9, token, &fx.addr, TEST_TREASURY, 777),
        )],
    )
    .await;
    fx.sweeper(&rpc, |_| {})
        .process_deposits_n(2)
        .await
        .unwrap();
    assert_eq!(rpc.sent(), 1);
    assert_eq!(fx.detected(), 0);
    let swept = fx
        .swept_webhook(&key)
        .expect("deposit_swept for UNKNOWN token");
    assert_eq!(swept["token_symbol"], "UNKNOWN");
    assert_eq!(swept["sweeps"][0]["sweep_tx_hash"], rpc.hash(0));
    assert_eq!(swept["sweeps"][0]["sweep_log_index"], 9);
}

#[tokio::test]
async fn req_dt_10_long_symbol_token_is_detected_and_swept() {
    let fx = fixture();
    fx.db
        .store_token_metadata(
            TEST_CHAIN,
            &checksum(TOKEN),
            "A_VERY_LONG_SYMBOL",
            6,
            "Long",
        )
        .unwrap();
    let logs = json!({
        "jsonrpc": "2.0", "id": 1,
        "result": [transfer_log_json(TOKEN, SENDER_A, &fx.addr, 55, 2, &hash32(0xc2), 10, 0)]
    });
    let server = monitor_rpc(empty_block_rpc_response(), logs, false).await;
    monitor_for(&fx, &server).catch_up_once().await.unwrap();
    let deposits = fx.db.get_detected_erc20_deposits(TEST_CHAIN).unwrap();
    assert_eq!(deposits.len(), 1);
    assert_eq!(deposits[0].token_symbol, "A_VERY_LONG_SYMBOL");

    let tx = sweep_tx(82);
    let rpc = Rpc::start(
        55,
        vec![tx.clone()],
        vec![(
            tx.clone(),
            ok_receipt(&tx, 12, 1, TOKEN, &fx.addr, TEST_TREASURY, 55),
        )],
    )
    .await;
    fx.sweeper(&rpc, |_| {})
        .process_deposits_n(2)
        .await
        .unwrap();
    assert_eq!(rpc.sent(), 1);
    assert_eq!(fx.detected(), 0);
}

// ---------------------------------------------------------------- REQ-WH-7

fn outbox(id: &str, event: &str) -> OutboxEntry {
    OutboxEntry {
        id: id.into(),
        event: event.into(),
        registration_id: "user_1".into(),
        webhook_url: UNREACHABLE_WEBHOOK.into(),
        payload: json!({"id": id, "event": event}).to_string(),
    }
}

/// Makes every insert into the outbox fail, on the same SQLite file.
fn break_outbox(path: &str) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_outbox BEFORE INSERT ON webhook_deliveries
         BEGIN SELECT RAISE(ABORT, 'outbox unavailable'); END;",
    )
    .unwrap();
}

fn repair_outbox(path: &str) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch("DROP TRIGGER fail_outbox;").unwrap();
}

#[test]
fn req_wh_7_failed_outbox_write_rolls_back_the_detected_deposit() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path().to_str().unwrap().to_string();
    let db = Db::new(&path).unwrap();
    db.register_account("user_1", 0, "0xaddr", UNREACHABLE_WEBHOOK)
        .unwrap();
    let native = NewNativeDeposit {
        chain: TEST_CHAIN.into(),
        tx_hash: "0xnative".into(),
        account_id: "user_1".into(),
        amount: "5".into(),
        from_address: Some(SENDER_A.into()),
    };
    let token = NewErc20Deposit {
        block_number: None,
        block_hash: None,
        chain: TEST_CHAIN.into(),
        tx_hash: "0xtoken".into(),
        log_index: 4,
        account_id: "user_1".into(),
        amount: "9".into(),
        token_address: TOKEN.into(),
        token_symbol: "USDT".into(),
        from_address: Some(SENDER_A.into()),
    };

    break_outbox(&path);
    assert!(db
        .record_native_deposit_atomic(&native, Some(&outbox("n", "deposit_detected")))
        .is_err());
    assert!(db
        .record_erc20_deposit_atomic(&token, Some(&outbox("t", "deposit_detected")))
        .is_err());
    // Neither deposit was stored: a stored deposit always has its webhook.
    assert!(db.get_detected_deposits(TEST_CHAIN).unwrap().is_empty());
    assert!(db
        .get_detected_erc20_deposits(TEST_CHAIN)
        .unwrap()
        .is_empty());

    // Once the outbox works the same deposits are recorded, with their rows.
    repair_outbox(&path);
    assert!(db
        .record_native_deposit_atomic(&native, Some(&outbox("n", "deposit_detected")))
        .unwrap());
    assert!(db
        .record_erc20_deposit_atomic(&token, Some(&outbox("t", "deposit_detected")))
        .unwrap());
    assert!(db
        .get_webhook_delivery("n", "deposit_detected")
        .unwrap()
        .is_some());
    assert!(db
        .get_webhook_delivery("t", "deposit_detected")
        .unwrap()
        .is_some());
    // Recording again is a no-op and writes no second row.
    assert!(!db
        .record_erc20_deposit_atomic(&token, Some(&outbox("t", "deposit_detected")))
        .unwrap());
}

#[test]
fn req_wh_7_failed_outbox_write_rolls_back_the_swept_mark() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path().to_str().unwrap().to_string();
    let db = Db::new(&path).unwrap();
    db.register_account("user_1", 0, "0xaddr", UNREACHABLE_WEBHOOK)
        .unwrap();
    db.record_native_deposit_atomic(
        &NewNativeDeposit {
            chain: TEST_CHAIN.into(),
            tx_hash: "0xnative".into(),
            account_id: "user_1".into(),
            amount: "5".into(),
            from_address: None,
        },
        None,
    )
    .unwrap();
    for (tx, idx) in [("0xt1", 1u64), ("0xt2", 2)] {
        db.record_erc20_deposit_atomic(
            &NewErc20Deposit {
                block_number: None,
                block_hash: None,
                chain: TEST_CHAIN.into(),
                tx_hash: tx.into(),
                log_index: idx,
                account_id: "user_1".into(),
                amount: "9".into(),
                token_address: TOKEN.into(),
                token_symbol: "USDT".into(),
                from_address: None,
            },
            None,
        )
        .unwrap();
    }
    let settlements = vec![
        crate::db::Erc20Settlement {
            key: "0xt1:1".into(),
            outbox: Some(outbox("c:0xt1:1", "deposit_swept")),
            notify: None,
        },
        crate::db::Erc20Settlement {
            key: "0xt2:2".into(),
            outbox: Some(outbox("c:0xt2:2", "deposit_swept")),
            notify: None,
        },
    ];

    break_outbox(&path);
    assert!(db
        .complete_native_sweep(
            TEST_CHAIN,
            "0xnative",
            Some(&outbox("c:n", "deposit_swept"))
        )
        .is_err());
    assert!(db.complete_erc20_sweep(TEST_CHAIN, &settlements).is_err());
    // Still detected: neither the swept marks nor any of the rows leaked.
    assert_eq!(db.get_detected_deposits(TEST_CHAIN).unwrap().len(), 1);
    assert_eq!(db.get_detected_erc20_deposits(TEST_CHAIN).unwrap().len(), 2);

    repair_outbox(&path);
    assert_eq!(
        db.complete_erc20_sweep(TEST_CHAIN, &settlements).unwrap(),
        2
    );
    assert!(db
        .complete_native_sweep(
            TEST_CHAIN,
            "0xnative",
            Some(&outbox("c:n", "deposit_swept"))
        )
        .unwrap());
    assert!(db.get_detected_deposits(TEST_CHAIN).unwrap().is_empty());
    assert!(db
        .get_detected_erc20_deposits(TEST_CHAIN)
        .unwrap()
        .is_empty());
    assert!(db
        .get_webhook_delivery("c:0xt2:2", "deposit_swept")
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn req_wh_7_monitor_stores_no_deposit_when_the_outbox_write_fails() {
    let fx = fixture();
    let path = fx._db_file.path().to_str().unwrap().to_string();
    let logs = json!({
        "jsonrpc": "2.0", "id": 1,
        "result": [transfer_log_json(TOKEN, SENDER_A, &fx.addr, 55, 2, &hash32(0xc3), 10, 0)]
    });
    let server = monitor_rpc(empty_block_rpc_response(), logs, false).await;
    break_outbox(&path);
    let monitor = monitor_for(&fx, &server);
    assert!(monitor.catch_up_once().await.is_err());
    assert_eq!(fx.detected(), 0);
    // The cursor did not advance past the block either (REQ-DT-1), so the
    // deposit is found again once the outbox is back.
    repair_outbox(&path);
    monitor.catch_up_once().await.unwrap();
    assert_eq!(fx.detected(), 1);
}

// ---------------------------------------------------------------- REQ-RG-5

#[test]
fn req_rg_5_registration_at_the_32_bit_ceiling_is_refused_on_sqlite() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path().to_str().unwrap().to_string();
    let db = Db::new(&path).unwrap();
    let derive = |i: u32| -> anyhow::Result<String> { Ok(format!("0xaddr{i}")) };

    // The last index, 2^32 - 1, is still issued, once.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO state (key, value) VALUES ('next_index', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [u32::MAX.to_string()],
    )
    .unwrap();
    let (index, _, created) = db
        .register_account_auto("last", "https://x", derive)
        .unwrap();
    assert_eq!((index, created), (u32::MAX, true));

    // The counter is now 2^32: refused, not wrapped, nothing written.
    let err = db
        .register_account_auto("one_too_many", "https://x", derive)
        .unwrap_err();
    assert!(err.to_string().contains("REQ-RG-5"), "{err}");
    assert!(db.get_account_by_id("one_too_many").unwrap().is_none());
    let counter: String = conn
        .query_row(
            "SELECT value FROM state WHERE key = 'next_index'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(counter, (1u64 << 32).to_string());

    // A repeated registration of an existing id still answers.
    let (index, _, created) = db
        .register_account_auto("last", "https://x", derive)
        .unwrap();
    assert_eq!((index, created), (u32::MAX, false));
}

// ------------------------------------------------------------------ store

#[test]
fn req_sw_10_store_records_sweeps_idempotently_and_in_order() {
    let file = NamedTempFile::new().unwrap();
    let db = Db::new(file.path().to_str().unwrap()).unwrap();
    let rec = |tx: &str, log: u64| SweepRecord {
        sweep_tx_hash: tx.into(),
        sweep_block_number: 7,
        sweep_block_hash: hash32(7),
        sweep_log_index: log,
        sweep_amount: "10".into(),
        sweep_target: Some(TARGET_A.into()),
    };
    let keys = vec!["0xd1:1".to_string(), "0xd2:2".to_string()];
    db.record_sweep(TEST_CHAIN, &keys, &rec("0xs1", 3)).unwrap();
    db.record_sweep(TEST_CHAIN, &keys, &rec("0xs2", 4)).unwrap();
    db.record_sweep(TEST_CHAIN, &keys, &rec("0xs1", 3)).unwrap();
    for key in &keys {
        let sweeps = db.get_sweeps(TEST_CHAIN, key).unwrap();
        assert_eq!(sweeps, vec![rec("0xs1", 3), rec("0xs2", 4)]);
    }
}

// ---------------------------------------------------------- review fixes

fn pending_intent(fx: &Fixture, key: &str, amount: &str, tx: Option<&str>) -> i64 {
    let id = fx
        .db
        .create_sweep_intent(&crate::db::NewSweepIntent {
            chain: TEST_CHAIN.into(),
            account_id: "user_1".into(),
            address: fx.addr.to_lowercase(),
            token_address: checksum(TOKEN),
            group_key: "gk".into(),
            keys: vec![key.to_string()],
            part_index: 0,
            amount: amount.into(),
            target: checksum(TARGET_A),
        })
        .unwrap();
    if let Some(tx) = tx {
        // A signed transaction at nonce 0 (the bytes are not a real transaction,
        // so a rebroadcast of them only logs).
        fx.db
            .set_sweep_intent_signed(
                id,
                0,
                &crate::db::IntentTx {
                    hash: tx.to_string(),
                    raw: "0x".into(),
                    max_fee: "1000000000".into(),
                    max_priority: "1000000000".into(),
                },
            )
            .unwrap();
    }
    id
}

#[tokio::test]
async fn review_landed_but_unrecorded_is_never_silently_settled() {
    // A sweep was sent (the intent has its signed tx) but the process stopped
    // before recording it. The address is now empty, so the zero-balance rule
    // would settle the deposit silently. It must wait for the receipt instead,
    // and never be dropped: the intent owns its nonce.
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let tx = sweep_tx(101);
    pending_intent(&fx, "0xaaa:1", "100", Some(&tx));
    let rpc = Rpc::start(0, vec![sweep_tx(102)], vec![]).await; // no receipt yet
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    for _ in 0..15 {
        sweeper.process_deposits_once().await.unwrap();
    }
    assert_eq!(fx.detected(), 1, "not settled by the zero-balance rule");
    assert!(fx.swept_webhook("0xaaa:1").is_none());
    assert!(fx
        .db
        .get_review_kind(TEST_CHAIN, "0xaaa:1")
        .unwrap()
        .is_none());
    assert_eq!(
        fx.db
            .pending_sweep_intents(TEST_CHAIN, &["0xaaa:1".to_string()])
            .unwrap()
            .len(),
        1,
        "still open: never dropped"
    );
    // Only when something else used the nonce does it go to review.
    let sent_before = rpc.sent();
    rpc.set_latest_nonce(1);
    sweeper.process_deposits_once().await.unwrap();
    rpc.set_block(1000 + 70);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(
        fx.db
            .get_review_kind(TEST_CHAIN, "0xaaa:1")
            .unwrap()
            .as_deref(),
        Some("sweep_review")
    );
    assert_eq!(rpc.sent(), sent_before, "nothing new was swept");
}

#[tokio::test]
async fn review_pending_intent_is_resolved_from_its_receipt_and_settled() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let tx = sweep_tx(103);
    pending_intent(&fx, "0xaaa:1", "100", Some(&tx));
    let rpc = Rpc::start(
        0,
        vec![sweep_tx(104)],
        vec![(
            tx.clone(),
            ok_receipt(&tx, 30, 6, TOKEN, &fx.addr, TARGET_A, 100),
        )],
    )
    .await;
    fx.sweeper(&rpc, target_for(TOKEN, |_| {}))
        .process_deposits_n(2)
        .await
        .unwrap();
    // Recovered: recorded from the receipt, settled by the recorded sweep, not re-sent.
    assert_eq!(rpc.sent(), 0);
    assert_eq!(fx.detected(), 0);
    let payload = fx.swept_webhook("0xaaa:1").expect("deposit_swept");
    assert_eq!(payload["sweeps"][0]["sweep_tx_hash"], tx);
    assert_eq!(payload["sweeps"][0]["sweep_log_index"], 6);
}

#[tokio::test]
async fn crash_before_sign_is_dropped_and_the_group_replans_without_review() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    // An intent with no nonce, hash or bytes: the process stopped before signing.
    pending_intent(&fx, "0xaaa:1", "100", None);
    let tx = sweep_tx(105);
    let rpc = Rpc::start(
        100,
        vec![tx.clone()],
        vec![(
            tx.clone(),
            ok_receipt(&tx, 30, 2, TOKEN, &fx.addr, TARGET_A, 100),
        )],
    )
    .await;
    fx.sweeper(&rpc, target_for(TOKEN, |_| {}))
        .process_deposits_n(3)
        .await
        .unwrap();
    // Nothing was ever signed, so no review: it is simply swept, once.
    assert_eq!(rpc.sent(), 1);
    assert_eq!(fx.detected(), 0);
    assert!(fx
        .db
        .get_review_kind(TEST_CHAIN, "0xaaa:1")
        .unwrap()
        .is_none());
    assert!(fx.swept_webhook("0xaaa:1").is_some());
}

#[tokio::test]
async fn review_a_sweep_leaves_a_succeeded_intent_and_a_sweep_row() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let tx = sweep_tx(106);
    let rpc = Rpc::start(
        100,
        vec![tx.clone()],
        vec![(
            tx.clone(),
            ok_receipt(&tx, 30, 6, TOKEN, &fx.addr, TARGET_A, 100),
        )],
    )
    .await;
    fx.sweeper(&rpc, target_for(TOKEN, |_| {}))
        .process_deposits_n(2)
        .await
        .unwrap();
    assert!(fx
        .db
        .pending_sweep_intents(TEST_CHAIN, &["0xaaa:1".to_string()])
        .unwrap()
        .is_empty());
    assert_eq!(fx.db.get_sweeps(TEST_CHAIN, "0xaaa:1").unwrap().len(), 1);
}

#[tokio::test]
async fn per_sender_never_spends_other_senders_funds() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "500", Some(SENDER_A));
    fx.token_deposit("0xbbb", 2, "300", Some(SENDER_B));
    // The address holds 600, less than the 800 owed to the two senders.
    let rpc = Rpc::start(600, vec![sweep_tx(111)], vec![]).await;
    fx.sweeper(&rpc, target_for(TOKEN, |t| t.per_sender = true))
        .process_deposits_once()
        .await
        .unwrap();
    assert_eq!(rpc.sent(), 0, "nothing is swept for the pair");
    for key in ["0xaaa:1", "0xbbb:2"] {
        assert_eq!(
            fx.db.get_review_kind(TEST_CHAIN, key).unwrap().as_deref(),
            Some("balance_shortfall")
        );
    }
}

#[tokio::test]
async fn split_plan_is_bounded_per_pass() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "1500", Some(SENDER_A));
    let hashes: Vec<String> = (0..15).map(|i| sweep_tx(200 + i)).collect();
    let receipts = hashes
        .iter()
        .enumerate()
        .map(|(i, h)| {
            (
                h.clone(),
                ok_receipt(h, 40 + i as u64, i as u64, TOKEN, &fx.addr, TARGET_A, 100),
            )
        })
        .collect();
    let rpc = Rpc::start(1500, hashes.clone(), receipts).await;
    let sweeper = fx.sweeper(
        &rpc,
        target_for(TOKEN, |t| t.max = Some(U256::from(100u64))),
    );
    // An address has one open intent at a time: a pass sends at most one part,
    // whatever the split, and the balance is read again for the next.
    let mut last = 0;
    for _ in 0..40 {
        sweeper.process_deposits_once().await.unwrap();
        let now = rpc.sent();
        assert!(now - last <= 1, "a pass sent {} transactions", now - last);
        last = now;
    }
    assert_eq!(rpc.sent(), 15);
    assert_eq!(fx.detected(), 0);
    let payload = fx.swept_webhook("0xaaa:1").unwrap();
    assert_eq!(payload["sweeps"].as_array().unwrap().len(), 15);
}

#[tokio::test]
async fn dust_after_a_split_stays_owed_and_is_lifted_by_a_later_deposit() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "110", Some(SENDER_A));
    let (t1, t2) = (sweep_tx(301), sweep_tx(302));
    let rpc = Rpc::start(
        110,
        vec![t1.clone(), t2.clone()],
        vec![
            (
                t1.clone(),
                ok_receipt(&t1, 50, 1, TOKEN, &fx.addr, TARGET_A, 100),
            ),
            (
                t2.clone(),
                ok_receipt(&t2, 51, 1, TOKEN, &fx.addr, TARGET_A, 100),
            ),
        ],
    )
    .await;
    let sweeper = fx.sweeper(
        &rpc,
        target_for(TOKEN, |t| {
            t.min = Some(U256::from(90u64));
            t.max = Some(U256::from(100u64));
        }),
    );
    sweeper.process_deposits_n(3).await.unwrap();
    // 100 went out; the 10 left is below the minimum: owed, not settled.
    assert_eq!(rpc.sent(), 1);
    assert_eq!(fx.detected(), 1);
    assert!(fx.swept_webhook("0xaaa:1").is_none());
    // The dust alert was raised once and recorded, not on every pass.
    assert!(!fx.db.alert_once(TEST_CHAIN, "0xaaa:1", "dust").unwrap());
    // A later deposit lifts the dust over the minimum; both are settled.
    fx.token_deposit("0xbbb", 2, "90", Some(SENDER_B));
    rpc.set_balance(100);
    sweeper.process_deposits_n(4).await.unwrap();
    assert_eq!(rpc.sent(), 2);
    assert_eq!(fx.detected(), 0);
    let first = fx.swept_webhook("0xaaa:1").unwrap();
    assert_eq!(first["sweeps"].as_array().unwrap().len(), 2);
}

#[test]
fn split_plan_is_computed_one_part_at_a_time_never_expanded() {
    // A tiny maximum on a huge amount is a single part, not a list.
    let huge = U256::from(10u64).pow(U256::from(30u64));
    assert_eq!(
        next_sweep_part(huge, None, Some(U256::from(1u64)), false),
        Some(U256::from(1u64))
    );
    let even = next_sweep_part(huge, None, Some(U256::from(1u64)), true);
    assert_eq!(even, Some(U256::from(1u64)));
}

#[test]
fn review_admin_retry_moves_needs_review_back_to_detected() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let id = pending_intent(&fx, "0xaaa:1", "100", None);
    fx.db.finish_sweep_intent(id, "review").unwrap();
    fx.db
        .mark_erc20_deposits_needs_review_for_keys(
            TEST_CHAIN,
            &["0xaaa:1".to_string()],
            "sweep_review",
        )
        .unwrap();
    assert_eq!(fx.detected(), 0);
    // Only the retry route (this call) moves it back.
    assert!(fx.db.retry_erc20_deposit(TEST_CHAIN, "0xaaa", 1).unwrap());
    assert_eq!(fx.detected(), 1);
    assert_eq!(fx.db.get_review_kind(TEST_CHAIN, "0xaaa:1").unwrap(), None);
    // A deposit that is not in review or failed is untouched.
    assert!(!fx.db.retry_erc20_deposit(TEST_CHAIN, "0xaaa", 1).unwrap());
}

#[tokio::test]
async fn review_deposits_are_not_picked_up_by_the_sweeper() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    fx.db
        .mark_erc20_deposits_needs_review_for_keys(TEST_CHAIN, &["0xaaa:1".to_string()], "dust")
        .unwrap();
    let rpc = Rpc::start(100, vec![sweep_tx(401)], vec![]).await;
    fx.sweeper(&rpc, |_| {})
        .process_deposits_once()
        .await
        .unwrap();
    assert_eq!(rpc.sent(), 0);
}

// ------------------------------------------------- broadcast failures

#[tokio::test]
async fn broadcast_error_then_next_pass_rebroadcasts_the_same_tx_and_settles() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let tx = sweep_tx(501);
    let rpc = Rpc::start(
        100,
        vec![tx.clone()],
        vec![(
            tx.clone(),
            ok_receipt(&tx, 60, 4, TOKEN, &fx.addr, TARGET_A, 100),
        )],
    )
    .await;
    rpc.fail_next_sends(1); // a rate-limited public RPC refuses the first broadcast
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));

    sweeper.process_deposits_once().await.unwrap();
    // Not sent, not in review, not failed-out: the signed tx is stored.
    assert_eq!(rpc.sent(), 0);
    assert_eq!(fx.detected(), 1);
    let pending = fx
        .db
        .pending_sweep_intents(TEST_CHAIN, &["0xaaa:1".to_string()])
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].tx_hash.is_some() && pending[0].raw_tx.is_some());
    assert_eq!(pending[0].nonce, Some(0));
    let signed_hash = pending[0].tx_hash.clone().unwrap();

    // Next pass: no receipt, nonce still free -> rebroadcast the same bytes.
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(rpc.sent(), 1);
    assert_eq!(rpc.hash(0), signed_hash, "same bytes, same hash");
    assert_eq!(fx.detected(), 1);
    // Then the receipt is there (the tokens have left the address) and it
    // settles; nothing was swept twice.
    rpc.set_balance(0);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(rpc.sent(), 1);
    assert_eq!(fx.detected(), 0);
    let payload = fx.swept_webhook("0xaaa:1").unwrap();
    assert_eq!(payload["sweeps"].as_array().unwrap().len(), 1);
    assert_eq!(payload["sweeps"][0]["sweep_tx_hash"], signed_hash);
}

#[tokio::test]
async fn nonce_consumed_by_another_tx_goes_to_review() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let rpc = Rpc::start(100, vec![sweep_tx(502)], vec![]).await;
    rpc.fail_next_sends(1);
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(fx.detected(), 1);
    // Something else used the nonce; none of our hashes has a receipt. Receipt
    // indexing can lag the nonce, so one pass is not enough to conclude it.
    rpc.set_latest_nonce(1);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(fx.detected(), 1, "not concluded on first sight");
    // The verdict is by elapsed blocks, not passes: many passes at one block
    // conclude nothing.
    sweeper.process_deposits_n(5).await.unwrap();
    assert_eq!(fx.detected(), 1);
    rpc.set_block(1000 + 70);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(fx.detected(), 0);
    assert_eq!(
        fx.db
            .get_review_kind(TEST_CHAIN, "0xaaa:1")
            .unwrap()
            .as_deref(),
        Some("sweep_review")
    );
    assert_eq!(rpc.sent(), 0);
    assert!(fx.swept_webhook("0xaaa:1").is_none());
}

#[tokio::test]
async fn unmined_intent_is_never_dropped_it_reprices_at_the_same_nonce() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let (t1, t2) = (sweep_tx(503), sweep_tx(504));
    // Only the repriced transaction lands.
    let rpc = Rpc::start(
        100,
        vec![t1.clone(), t2.clone()],
        vec![(
            t2.clone(),
            ok_receipt(&t2, 61, 1, TOKEN, &fx.addr, TARGET_A, 100),
        )],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(rpc.sent(), 1);
    // The network's fees rise; the held transaction no longer pays enough.
    rpc.set_base_fee(10_000_000_000);
    // It waits, and is sent again unchanged, for as many passes as it takes to
    // be worth repricing. It is never dropped or replaced by a new plan.
    for _ in 0..9 {
        sweeper.process_deposits_once().await.unwrap();
    }
    assert_eq!(rpc.sent(), 1, "the same bytes were rebroadcast");
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(
        rpc.sent(),
        2,
        "repriced: a second transaction at the same nonce"
    );

    let intent = fx
        .db
        .open_sweep_intent(TEST_CHAIN, "user_1")
        .unwrap()
        .expect("the intent is still open until its receipt is read");
    assert_eq!(intent.txs.len(), 2);
    let fee = |t: &crate::db::IntentTx| t.max_fee.parse::<u128>().unwrap();
    let prio = |t: &crate::db::IntentTx| t.max_priority.parse::<u128>().unwrap();
    assert!(fee(&intent.txs[1]) * 10 >= fee(&intent.txs[0]) * 11);
    assert!(prio(&intent.txs[1]) * 10 >= prio(&intent.txs[0]) * 11);
    assert_eq!(intent.nonce, Some(0));

    // The repriced one lands: settled by it alone, nothing swept twice.
    sweeper.process_deposits_n(2).await.unwrap();
    assert_eq!(rpc.sent(), 2);
    assert_eq!(fx.detected(), 0);
    let payload = fx.swept_webhook("0xaaa:1").unwrap();
    assert_eq!(payload["sweeps"].as_array().unwrap().len(), 1);
    assert_eq!(payload["sweeps"][0]["sweep_tx_hash"], rpc.hash(1));
}

#[tokio::test]
async fn retry_leaves_in_flight_intents_alone_and_names_the_tx() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let tx = sweep_tx(504);
    let id = pending_intent(&fx, "0xaaa:1", "100", Some(&tx));
    fx.db
        .mark_erc20_deposits_failed_for_keys(TEST_CHAIN, &["0xaaa:1".to_string()])
        .unwrap();
    // The sweep could still land: retry refuses, naming the transaction.
    let err = fx
        .db
        .retry_erc20_deposit(TEST_CHAIN, "0xaaa", 1)
        .unwrap_err();
    assert!(err.to_string().contains(&tx), "{err}");
    assert_eq!(fx.detected(), 0);
    assert_eq!(
        fx.db
            .pending_sweep_intents(TEST_CHAIN, &["0xaaa:1".to_string()])
            .unwrap()
            .len(),
        1,
        "the in-flight intent is untouched"
    );
    // Once the intent is resolved (here: review), retry releases the deposit.
    fx.db.finish_sweep_intent(id, "review").unwrap();
    assert!(fx.db.retry_erc20_deposit(TEST_CHAIN, "0xaaa", 1).unwrap());
    assert_eq!(fx.detected(), 1);
}

// ------------------------------------------------------------ per_transfer

#[tokio::test]
async fn per_transfer_two_deposits_from_the_same_sender_get_two_sweeps() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    fx.token_deposit("0xbbb", 2, "200", Some(SENDER_A));
    let (t1, t2) = (sweep_tx(601), sweep_tx(602));
    let rpc = Rpc::start(
        300,
        vec![t1.clone(), t2.clone()],
        vec![
            (
                t1.clone(),
                ok_receipt(&t1, 70, 1, TOKEN, &fx.addr, TARGET_A, 100),
            ),
            (
                t2.clone(),
                ok_receipt(&t2, 71, 1, TOKEN, &fx.addr, TARGET_A, 200),
            ),
        ],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |t| t.per_transfer = true));
    sweeper.process_deposits_n(6).await.unwrap();
    assert_eq!(
        rpc.sent(),
        2,
        "one sweep per inbound transfer, same sender or not"
    );
    let calldata = rpc.estimate_bodies().await;
    let amount_hex = |n: u64| format!("{n:064x}");
    assert!(calldata.iter().any(|b| b.contains(&amount_hex(100))));
    assert!(calldata.iter().any(|b| b.contains(&amount_hex(200))));
    assert!(calldata.iter().all(|b| !b.contains(&amount_hex(300))));
    let a = fx.swept_webhook("0xaaa:1").unwrap();
    let b = fx.swept_webhook("0xbbb:2").unwrap();
    assert_eq!(a["sweeps"].as_array().unwrap().len(), 1);
    assert_eq!(b["sweeps"].as_array().unwrap().len(), 1);
    assert_eq!(a["sweeps"][0]["sweep_amount"], "100");
    assert_eq!(b["sweeps"][0]["sweep_amount"], "200");
    assert_ne!(a["sweep_tx_hash"], b["sweep_tx_hash"]);
}

#[tokio::test]
async fn per_transfer_split_deposit_keeps_all_parts_for_that_deposit() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "250", Some(SENDER_A));
    fx.token_deposit("0xbbb", 2, "50", Some(SENDER_A));
    let hs: Vec<String> = (0..4).map(|i| sweep_tx(610 + i)).collect();
    // 250 with a maximum of 100 splits evenly (84, 83, 83), then the second deposit.
    let amounts = [84u128, 83, 83, 50];
    let receipts = hs
        .iter()
        .zip(amounts)
        .enumerate()
        .map(|(i, (h, a))| {
            (
                h.clone(),
                ok_receipt(h, 80 + i as u64, 1, TOKEN, &fx.addr, TARGET_A, a),
            )
        })
        .collect();
    let rpc = Rpc::start(300, hs, receipts).await;
    let sweeper = fx.sweeper(
        &rpc,
        target_for(TOKEN, |t| {
            t.per_transfer = true;
            t.max = Some(U256::from(100u64));
        }),
    );
    sweeper.process_deposits_n(14).await.unwrap();
    assert_eq!(rpc.sent(), 4);
    let first = fx.swept_webhook("0xaaa:1").unwrap();
    let second = fx.swept_webhook("0xbbb:2").unwrap();
    let amounts_of = |p: &Value| -> Vec<String> {
        p["sweeps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["sweep_amount"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(amounts_of(&first), ["84", "83", "83"]);
    assert_eq!(amounts_of(&second), ["50"]);
    assert_ne!(first["sweeps"][0], second["sweeps"][0]);
}

/// F-005 T-005-05 (REQ-SW-14, REQ-SW-15): a token whose target is not
/// `cctp_burn`, on a network whose store holds no part for it, never has its
/// deposits' `cctp_burn` parts read: not for what they are owed, not for the
/// reservation, not for the guard or for REQ-SW-3. A split sweep with a deposit
/// in review on the pair (so every owed read runs) makes no such read.
#[tokio::test]
async fn a_plain_token_never_reads_cctp_parts() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "250", Some(SENDER_A));
    fx.token_deposit("0xbbb", 2, "50", Some(SENDER_A));
    fx.db
        .mark_erc20_deposits_needs_review_for_keys(
            TEST_CHAIN,
            &["0xbbb:2".to_string()],
            "sweep_review",
        )
        .unwrap();
    let hs: Vec<String> = (0..3).map(|i| sweep_tx(640 + i)).collect();
    let amounts = [84u128, 83, 83];
    let receipts = hs
        .iter()
        .zip(amounts)
        .enumerate()
        .map(|(i, (h, a))| {
            (
                h.clone(),
                ok_receipt(h, 90 + i as u64, 1, TOKEN, &fx.addr, TARGET_A, a),
            )
        })
        .collect();
    let rpc = Rpc::start(300, hs, receipts).await;
    let sweeper = fx.sweeper(
        &rpc,
        target_for(TOKEN, |t| {
            t.per_transfer = true;
            t.max = Some(U256::from(100u64));
        }),
    );
    sweeper.process_deposits_n(10).await.unwrap();
    assert_eq!(rpc.sent(), 3);
    assert!(fx.swept_webhook("0xaaa:1").is_some());
    assert_eq!(sweeper.parts_reads(), 0);
    // REQ-SW-17: a plain token's sender is never checked.
    assert_eq!(sweeper.code_reads(), 0);
}

#[tokio::test]
async fn per_transfer_shortfall_goes_to_review() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    fx.token_deposit("0xbbb", 2, "200", Some(SENDER_A));
    let rpc = Rpc::start(100, vec![sweep_tx(620)], vec![]).await; // owes 300, holds 100
    fx.sweeper(&rpc, target_for(TOKEN, |t| t.per_transfer = true))
        .process_deposits_once()
        .await
        .unwrap();
    assert_eq!(rpc.sent(), 0);
    for key in ["0xaaa:1", "0xbbb:2"] {
        assert_eq!(
            fx.db.get_review_kind(TEST_CHAIN, key).unwrap().as_deref(),
            Some("balance_shortfall")
        );
    }
}

#[tokio::test]
async fn per_transfer_no_sender_goes_to_review() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", None);
    let rpc = Rpc::start(100, vec![sweep_tx(621)], vec![]).await;
    fx.sweeper(&rpc, target_for(TOKEN, |t| t.per_transfer = true))
        .process_deposits_once()
        .await
        .unwrap();
    assert_eq!(rpc.sent(), 0);
    assert_eq!(
        fx.db
            .get_review_kind(TEST_CHAIN, "0xaaa:1")
            .unwrap()
            .as_deref(),
        Some("no_sender")
    );
}

#[test]
fn per_transfer_min_above_the_detection_minimum_is_refused_at_load() {
    let cfg = |min_line: &str, detection: &str| {
        chains_toml(
            &format!(
                r#"
min_deposit_default = "{detection}"

[chains.token_targets."{TOKEN}"]
kind = "transfer"
address = "{TARGET_A}"
per_transfer = true
{min_line}
"#
            ),
            TEST_TREASURY,
        )
    };
    // A deposit of 500 would be stored but could never be swept alone.
    let err = parse_chains_toml(&cfg("min = \"1000\"", "500"))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("per_transfer") && err.contains("detection"),
        "{err}"
    );
    // At or below the detection minimum is fine, and so is no minimum.
    assert!(parse_chains_toml(&cfg("min = \"500\"", "500")).is_ok());
    assert!(parse_chains_toml(&cfg("", "0")).is_ok());
    // A per-token detection minimum counts too.
    let per_token = chains_toml(
        &format!(
            r#"
[chains.min_deposits]
"{TOKEN}" = "2000"

[chains.token_targets."{TOKEN}"]
kind = "transfer"
address = "{TARGET_A}"
per_transfer = true
min = "1500"
"#
        ),
        TEST_TREASURY,
    );
    let chains = parse_chains_toml(&per_token).unwrap();
    assert!(chains[0].target_for_token(TOKEN).per_transfer);
    // per_transfer and per_sender together are refused.
    let both = chains_toml(
        &format!(
            "[chains.token_targets.\"{TOKEN}\"]\nkind = \"transfer\"\naddress = \"{TARGET_A}\"\nper_transfer = true\nper_sender = true\n"
        ),
        TEST_TREASURY,
    );
    assert!(parse_chains_toml(&both).is_err());
}

// ------------------------------------------------ second review's findings

#[tokio::test]
async fn failed_deposit_with_a_pending_intent_still_has_it_resolved() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let tx = sweep_tx(701);
    pending_intent(&fx, "0xaaa:1", "100", Some(&tx));
    // The deposit went failed (say, a "deserializ" error) with the sweep in flight.
    fx.db
        .mark_erc20_deposits_failed_for_keys(TEST_CHAIN, &["0xaaa:1".to_string()])
        .unwrap();
    assert!(fx.db.retry_erc20_deposit(TEST_CHAIN, "0xaaa", 1).is_err());
    let rpc = Rpc::start(
        0,
        vec![sweep_tx(702)],
        vec![(
            tx.clone(),
            ok_receipt(&tx, 90, 3, TOKEN, &fx.addr, TARGET_A, 100),
        )],
    )
    .await;
    fx.sweeper(&rpc, target_for(TOKEN, |_| {}))
        .process_deposits_once()
        .await
        .unwrap();
    // Resolved although its deposit is not detected: the sweep is recorded and
    // the retry is no longer refused.
    assert_eq!(fx.db.get_sweeps(TEST_CHAIN, "0xaaa:1").unwrap().len(), 1);
    assert!(fx.db.retry_erc20_deposit(TEST_CHAIN, "0xaaa", 1).unwrap());
    fx.sweeper(&rpc, target_for(TOKEN, |_| {}))
        .process_deposits_once()
        .await
        .unwrap();
    assert!(
        fx.swept_webhook("0xaaa:1").is_some(),
        "settled by its recorded sweep"
    );
}

#[tokio::test]
async fn a_deposit_with_a_sweep_in_flight_is_not_failed_out_from_under_it() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let tx = sweep_tx(703);
    // In flight: hash but no receipt, and nothing to rebroadcast.
    pending_intent(&fx, "0xaaa:1", "100", Some(&tx));
    let rpc = Rpc::start(100, vec![sweep_tx(704)], vec![]).await;
    // The token is not on the allowlist, which would fail the deposit.
    let sweeper = fx.sweeper(&rpc, |c| {
        c.allowed_token_addresses.insert(OTHER_TOKEN.to_lowercase());
    });
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(
        fx.detected(),
        1,
        "left alone while its sweep may still land"
    );
}

#[tokio::test]
async fn whole_balance_pair_is_blocked_while_a_deposit_is_in_review() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    fx.db
        .mark_erc20_deposits_needs_review_for_keys(
            TEST_CHAIN,
            &["0xaaa:1".to_string()],
            "sweep_review",
        )
        .unwrap();
    // D1's tokens are still at the address when D3 arrives.
    fx.token_deposit("0xccc", 3, "50", Some(SENDER_B));
    let t = sweep_tx(711);
    let rpc = Rpc::start(
        150,
        vec![t.clone()],
        vec![(
            t.clone(),
            ok_receipt(&t, 91, 1, TOKEN, &fx.addr, TARGET_A, 150),
        )],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    sweeper.process_deposits_n(2).await.unwrap();
    sweeper.process_deposits_n(2).await.unwrap();
    assert_eq!(
        rpc.sent(),
        0,
        "nothing is swept on a pair with a deposit in review"
    );
    assert_eq!(fx.detected(), 1);
    // The alert naming the blocker was raised once.
    assert!(!fx
        .db
        .alert_once(TEST_CHAIN, "0xaaa:1", "pair_blocked")
        .unwrap());
    // After the operator's retry both are swept together.
    assert!(fx.db.retry_erc20_deposit(TEST_CHAIN, "0xaaa", 1).unwrap());
    sweeper.process_deposits_n(2).await.unwrap();
    assert_eq!(rpc.sent(), 1);
    assert!(fx.swept_webhook("0xaaa:1").is_some());
    assert!(fx.swept_webhook("0xccc:3").is_some());
}

#[tokio::test]
async fn per_transfer_reserves_a_blocked_deposits_funds_instead_of_blocking_the_pair() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    fx.token_deposit("0xbbb", 2, "200", Some(SENDER_A));
    fx.db
        .mark_erc20_deposits_failed_for_keys(TEST_CHAIN, &["0xaaa:1".to_string()])
        .unwrap();
    // 200 at the address: enough for the live deposit, but 100 of it is the
    // failed deposit's. The live one is reviewed, never swept with those funds.
    let rpc = Rpc::start(200, vec![sweep_tx(721)], vec![]).await;
    fx.sweeper(&rpc, target_for(TOKEN, |t| t.per_transfer = true))
        .process_deposits_n(2)
        .await
        .unwrap();
    assert_eq!(rpc.sent(), 0);
    assert_eq!(
        fx.db
            .get_review_kind(TEST_CHAIN, "0xbbb:2")
            .unwrap()
            .as_deref(),
        Some("balance_shortfall")
    );

    // With the balance covering both, the live deposit is swept for its own 200
    // only; the failed deposit's 100 stays untouched.
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    fx.token_deposit("0xbbb", 2, "200", Some(SENDER_A));
    fx.db
        .mark_erc20_deposits_failed_for_keys(TEST_CHAIN, &["0xaaa:1".to_string()])
        .unwrap();
    let t = sweep_tx(722);
    let rpc = Rpc::start(
        300,
        vec![t.clone()],
        vec![(
            t.clone(),
            ok_receipt(&t, 95, 2, TOKEN, &fx.addr, TARGET_A, 200),
        )],
    )
    .await;
    fx.sweeper(&rpc, target_for(TOKEN, |t| t.per_transfer = true))
        .process_deposits_n(3)
        .await
        .unwrap();
    assert_eq!(rpc.sent(), 1);
    let payload = fx
        .swept_webhook("0xbbb:2")
        .expect("the live deposit is swept");
    assert_eq!(payload["sweeps"][0]["sweep_amount"], "200");
    assert!(fx.swept_webhook("0xaaa:1").is_none());
}

#[tokio::test]
async fn retried_review_closes_its_intents_and_never_re_pends_them() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let tx = sweep_tx(731);
    let id = pending_intent(&fx, "0xaaa:1", "100", Some(&tx));
    fx.db.finish_sweep_intent(id, "review").unwrap();
    fx.db
        .mark_erc20_deposits_needs_review_for_keys(
            TEST_CHAIN,
            &["0xaaa:1".to_string()],
            "sweep_review",
        )
        .unwrap();
    // The operator retries. Its review intent is closed, not re-opened, so it
    // cannot go straight back to review.
    assert!(fx.db.retry_erc20_deposit(TEST_CHAIN, "0xaaa", 1).unwrap());
    assert!(fx
        .db
        .pending_sweep_intents(TEST_CHAIN, &["0xaaa:1".to_string()])
        .unwrap()
        .is_empty());
    assert_eq!(
        fx.db
            .sweep_intent_states_for_keys(TEST_CHAIN, &["0xaaa:1".to_string()])
            .unwrap(),
        vec!["closed_by_operator".to_string()]
    );
    // What is owed is computed from recorded sweeps alone. The funds really did
    // leave (the address is empty), no sweep is on record, and the operator has
    // vouched for the deposit: the zero-balance rule (REQ-SW-3) may settle it,
    // silently, after its 10 passes. That is the cost of retrying such a review.
    let rpc = Rpc::start(0, vec![sweep_tx(732)], vec![]).await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    sweeper.process_deposits_n(9).await.unwrap();
    assert_eq!(fx.detected(), 1);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(fx.detected(), 0);
    assert!(fx.swept_webhook("0xaaa:1").is_none());
    // Not silent: the alert for a settle with no sweep behind it was raised (and
    // recorded, so it is raised once).
    assert!(!fx
        .db
        .alert_once(TEST_CHAIN, "0xaaa:1", "settled_without_sweep")
        .unwrap());
}

#[tokio::test]
async fn zero_balance_rule_never_fires_when_an_intent_could_have_moved_funds() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    // A review intent without a hash (so retry could not re-check it): the
    // deposit is detected again, the address is empty, and 10+ passes must not
    // mark it swept.
    let id = pending_intent(&fx, "0xaaa:1", "100", None);
    fx.db.finish_sweep_intent(id, "review").unwrap();
    let rpc = Rpc::start(0, vec![sweep_tx(741)], vec![]).await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    for _ in 0..12 {
        sweeper.process_deposits_once().await.unwrap();
    }
    assert_eq!(fx.detected(), 1);
    assert!(fx.swept_webhook("0xaaa:1").is_none());
}

#[test]
fn split_plan_leaves_no_permanent_dust_at_the_part_limit() {
    // max=100, min=10, amount=1005: nine parts of 100, then 105 -> 95, then 10.
    let (min, max) = (Some(U256::from(10u64)), Some(U256::from(100u64)));
    let mut remaining = U256::from(1005u64);
    let mut parts = Vec::new();
    while let Some(p) = next_sweep_part(remaining, min, max, false) {
        parts.push(p);
        remaining -= p;
        assert!(parts.len() < 50);
    }
    assert!(remaining.is_zero(), "everything is swept, left {remaining}");
    let m = U256::from(10u64);
    assert!(parts.iter().all(|p| *p >= m && *p <= U256::from(100u64)));
    assert_eq!(parts.len(), 11);
}

// ------------------------------------------- the sending invariant (redesign)

fn native_deposit(fx: &Fixture, tx: &str) {
    fx.db
        .record_native_deposit_atomic(
            &NewNativeDeposit {
                chain: TEST_CHAIN.into(),
                tx_hash: tx.into(),
                account_id: "user_1".into(),
                amount: "1000000000000000000".into(),
                from_address: Some(SENDER_A.into()),
            },
            None,
        )
        .unwrap();
}

fn all_intents(fx: &Fixture) -> i64 {
    rusqlite::Connection::open(fx._db_file.path())
        .unwrap()
        .query_row("SELECT COUNT(*) FROM sweep_intents", [], |r| r.get(0))
        .unwrap()
}

#[tokio::test]
async fn one_open_intent_per_address_across_tokens_and_the_native_coin() {
    let fx = fixture();
    fx.db
        .store_token_metadata(TEST_CHAIN, &checksum(OTHER_TOKEN), "TWO", 6, "Second")
        .unwrap();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    fx.token_deposit_of(OTHER_TOKEN, "0xbbb", 2, "200", Some(SENDER_A), "TWO");
    native_deposit(&fx, "0xnative");
    let rpc = Rpc::start(
        100,
        vec![sweep_tx(801), sweep_tx(802), sweep_tx(803)],
        vec![],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, |_| {});
    for _ in 0..5 {
        sweeper.process_deposits_once().await.unwrap();
        // However many tokens and the native coin are waiting, an address has one
        // signed, unresolved transaction at a time.
        assert!(rpc.sent() <= 1, "{} transactions in flight", rpc.sent());
        assert_eq!(all_intents(&fx), 1);
    }
    // The store refuses a second open intent for the address outright.
    let second = fx.db.create_sweep_intent(&crate::db::NewSweepIntent {
        chain: TEST_CHAIN.into(),
        account_id: "user_1".into(),
        address: fx.addr.to_lowercase(),
        token_address: "native".into(),
        group_key: "x".into(),
        keys: vec!["0xnative".into()],
        part_index: 0,
        amount: "1".into(),
        target: checksum(TARGET_A),
    });
    assert!(second.is_err(), "a second open intent must be refused");
}

#[tokio::test]
async fn a_failed_broadcast_stops_the_address_until_its_intent_resolves() {
    // Two per_transfer deposits; the first broadcast is refused. The second
    // deposit must not be signed at the same nonce in the same pass (or at all
    // while the first intent is open).
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    fx.token_deposit("0xbbb", 2, "200", Some(SENDER_A));
    let rpc = Rpc::start(300, vec![sweep_tx(811), sweep_tx(812)], vec![]).await;
    rpc.fail_next_sends(1);
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |t| t.per_transfer = true));
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(all_intents(&fx), 1, "one intent, one signed transaction");
    assert_eq!(rpc.send_calls(), 1);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(all_intents(&fx), 1);
}

#[tokio::test]
async fn a_pass_never_waits_for_a_receipt() {
    // A transaction that never lands: the pass still returns at once (alloy 0.1
    // has no receipt timeout, so any wait would freeze the chain's sweeper).
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let rpc = Rpc::start(100, vec![sweep_tx(821)], vec![]).await;
    let sweeper = fx.sweeper(&rpc, |_| {});
    for _ in 0..3 {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            sweeper.process_deposits_once(),
        )
        .await
        .expect("a pass waited for a receipt")
        .unwrap();
    }
    assert_eq!(rpc.sent(), 1);
    assert_eq!(fx.detected(), 1);
}

#[tokio::test]
async fn a_sender_less_deposit_does_not_block_a_per_sender_pair_forever() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", None);
    fx.token_deposit("0xbbb", 2, "200", Some(SENDER_A));
    let t = sweep_tx(831);
    let rpc = Rpc::start(
        300,
        vec![t.clone()],
        vec![(
            t.clone(),
            ok_receipt(&t, 99, 1, TOKEN, &fx.addr, TARGET_A, 200),
        )],
    )
    .await;
    fx.sweeper(&rpc, target_for(TOKEN, |t| t.per_sender = true))
        .process_deposits_n(4)
        .await
        .unwrap();
    // The sender-less deposit waits for a person; its 100 is reserved; the known
    // sender's 200 is swept.
    assert_eq!(
        fx.db
            .get_review_kind(TEST_CHAIN, "0xaaa:1")
            .unwrap()
            .as_deref(),
        Some("no_sender")
    );
    assert!(fx.swept_webhook("0xbbb:2").is_some());
}

#[tokio::test]
async fn pair_blocked_is_not_raised_for_an_ordinary_sweep_in_flight() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let rpc = Rpc::start(100, vec![sweep_tx(841)], vec![]).await;
    let sweeper = fx.sweeper(&rpc, |_| {});
    sweeper.process_deposits_n(3).await.unwrap();
    // Never raised: a first call to record it still says "new".
    assert!(fx
        .db
        .alert_once(TEST_CHAIN, "0xaaa:1", "pair_blocked")
        .unwrap());
}

#[tokio::test]
async fn native_sweep_goes_through_an_intent_and_settles_on_its_receipt() {
    let fx = fixture();
    native_deposit(&fx, "0xnative1");
    native_deposit(&fx, "0xnative2");
    let tx = sweep_tx(851);
    let rpc = Rpc::start(
        0,
        vec![tx.clone()],
        vec![(
            tx.clone(),
            receipt_json(&tx, 11, 0, &fx.addr, TEST_TREASURY, true, vec![]),
        )],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, |_| {});
    sweeper.process_deposits_once().await.unwrap();
    // Sent, not yet settled: the receipt is read on the next pass.
    assert_eq!(rpc.sent(), 1);
    assert_eq!(fx.db.get_detected_deposits(TEST_CHAIN).unwrap().len(), 2);
    let open = fx
        .db
        .open_sweep_intent(TEST_CHAIN, "user_1")
        .unwrap()
        .unwrap();
    assert_eq!(open.token_address, "native");
    assert_eq!(
        open.keys.len(),
        2,
        "one sweep covers the address's native deposits"
    );
    sweeper.process_deposits_once().await.unwrap();
    assert!(fx.db.get_detected_deposits(TEST_CHAIN).unwrap().is_empty());
    for key in ["0xnative1", "0xnative2"] {
        assert!(fx
            .db
            .get_webhook_delivery(&format!("{TEST_CHAIN}:{key}"), "deposit_swept")
            .unwrap()
            .is_some());
    }
}

#[tokio::test]
async fn native_sweep_whose_nonce_was_used_by_another_goes_to_review() {
    let fx = fixture();
    native_deposit(&fx, "0xnative1");
    let rpc = Rpc::start(0, vec![sweep_tx(861)], vec![]).await;
    rpc.fail_next_sends(1);
    let sweeper = fx.sweeper(&rpc, |_| {});
    sweeper.process_deposits_once().await.unwrap();
    rpc.set_latest_nonce(1);
    sweeper.process_deposits_once().await.unwrap();
    rpc.set_block(1000 + 70);
    sweeper.process_deposits_once().await.unwrap();
    let counts = fx.db.deposit_queue_counts(TEST_CHAIN).unwrap();
    assert_eq!(counts.native_needs_review, 1);
    assert_eq!(counts.native_detected, 0);
    // The verdict is still watched for a late receipt, so the retry route
    // refuses; once the watch ends, it moves the deposit back and closes the intent.
    assert!(fx.db.retry_native_deposit(TEST_CHAIN, "0xnative1").is_err());
    let watched = fx
        .db
        .sweep_intents_in_state(TEST_CHAIN, "review_gone")
        .unwrap();
    fx.db
        .move_sweep_intent(watched[0].id, "review_gone", "review")
        .unwrap();
    assert!(fx.db.retry_native_deposit(TEST_CHAIN, "0xnative1").unwrap());
    assert_eq!(
        fx.db
            .sweep_intent_states_for_keys(TEST_CHAIN, &["0xnative1".to_string()])
            .unwrap(),
        vec!["closed_by_operator".to_string()]
    );
}

#[test]
fn per_transfer_max_that_can_leave_a_part_below_min_is_refused_at_load() {
    let toml = |bounds: &str| {
        chains_toml(
            &format!(
                "[chains.min_deposits]\n\"{TOKEN}\" = \"100\"\n[chains.token_targets.\"{TOKEN}\"]\nkind = \"transfer\"\naddress = \"{TARGET_A}\"\nper_transfer = true\n{bounds}\n"
            ),
            TEST_TREASURY,
        )
    };
    // The even split of a deposit above max has parts of at least (max + 1) / 2.
    let err = parse_chains_toml(&toml("min = \"60\"\nmax = \"100\""))
        .unwrap_err()
        .to_string();
    assert!(err.contains("evenly"), "{err}");
    assert!(parse_chains_toml(&toml("min = \"50\"\nmax = \"100\"")).is_ok());
    assert!(parse_chains_toml(&toml("max = \"100\"")).is_ok());
}

// --------------------------------------------------------------- the contract

pub(crate) fn contract_validator() -> jsonschema::Validator {
    let schema: Value =
        serde_json::from_str(include_str!("../contracts/deposit_swept/schema.json")).unwrap();
    jsonschema::validator_for(&schema).expect("the published schema compiles")
}

pub(crate) fn assert_valid(validator: &jsonschema::Validator, instance: &Value, what: &str) {
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect();
    assert!(
        errors.is_empty(),
        "{what} breaks the published contract: {errors:?}\n{instance}"
    );
}

/// The `deposit_swept` evmhot builds and the published contract cannot drift: this
/// builds real token events (a single sweep, a split, a deposit with no recorded
/// sender) with the production payload builder and validates them against
/// `contracts/deposit_swept/schema.json`, and the published fixtures too.
#[tokio::test]
async fn deposit_swept_payload_matches_the_published_contract() {
    let fx = fixture();
    let rpc = Rpc::start(0, vec![sweep_tx(901)], vec![]).await;
    let sweeper = fx.sweeper(&rpc, |_| {});
    let validator = contract_validator();

    let deposit = crate::db::Erc20Deposit {
        key: format!("{}:7", hash32(0xd0)),
        account_id: "user_1".into(),
        amount: "2500000".into(),
        token_address: checksum(TOKEN),
        token_symbol: "USDT".into(),
        from_address: Some(SENDER_A.into()),
    };
    let record = |n: u64, amount: &str| SweepRecord {
        sweep_tx_hash: hash32(0xe0 + n),
        sweep_block_number: 1000 + n,
        sweep_block_hash: hash32(0xf0 + n),
        sweep_log_index: 3 + n,
        sweep_amount: amount.into(),
        sweep_target: Some(checksum(TARGET_A)),
    };
    let id = format!("{TEST_CHAIN}:{}", deposit.key);

    // A single sweep.
    let single =
        sweeper.erc20_swept_payload(&id, &fx.addr, &deposit, Some(6), &[record(0, "2500000")]);
    assert_valid(&validator, &single, "a single-sweep deposit_swept");

    // A split: several sweeps, the top-level hash the first entry's.
    let split = sweeper.erc20_swept_payload(
        &id,
        &fx.addr,
        &deposit,
        Some(6),
        &[
            record(0, "1000000"),
            record(1, "1000000"),
            record(2, "500000"),
        ],
    );
    assert_valid(&validator, &split, "a split deposit_swept");
    assert_eq!(split["sweep_tx_hash"], split["sweeps"][0]["sweep_tx_hash"]);

    // An old deposit with no recorded sender, and a sweep with no recorded target.
    let legacy = crate::db::Erc20Deposit {
        from_address: None,
        ..deposit.clone()
    };
    let mut old = record(0, "2500000");
    old.sweep_target = None;
    let legacy_payload = sweeper.erc20_swept_payload(&id, &fx.addr, &legacy, None, &[old]);
    assert_valid(&validator, &legacy_payload, "a legacy deposit_swept");

    // A cctp_burn deposit (contract 1.1.0, REQ-WH-12): the production builder,
    // fed the 1.1.0 fixture's deposit and its minted part, produces the fixture.
    let cctp: Value = serde_json::from_str(include_str!(
        "../contracts/deposit_swept/fixtures/base-usdc-cctp.json"
    ))
    .unwrap();
    let base = fx.sweeper(&rpc, |c| {
        c.name = "base".into();
        c.chain_id = 8453;
    });
    let entry = &cctp["sweeps"][0];
    let part = crate::db::CctpPart {
        id: 1,
        chain: "base".into(),
        deposit_key: format!("{}:7", cctp["original_tx_hash"].as_str().unwrap()),
        part_index: 0,
        amount: cctp["amount"].as_str().unwrap().into(),
        state: crate::db::PartState::Minted,
        burn_intent_id: 1,
        dest_head: 0,
        params: crate::db::CctpParams {
            token_messenger: TARGET_A.into(),
            message_transmitter: TARGET_A.into(),
            destination: entry["sweep_network"].as_str().unwrap().into(),
            destination_token: TARGET_A.into(),
            mint_recipient: entry["sweep_target"].as_str().unwrap().into(),
            source_domain: 6,
            destination_domain: 7,
            attestation_url: "https://attestation.example.invalid".into(),
            min_finality_threshold: 2000,
            max_fee: "0".into(),
        },
        burn: Some(crate::db::BurnRecord {
            tx_hash: entry["burn_tx_hash"].as_str().unwrap().into(),
            block_number: 1,
            block_hash: hash32(0xb1),
            accepted_at: 0,
            message: "0x".into(),
        }),
        attestation: None,
        reattestations: 0,
        mint: Some(crate::db::MintRecord {
            tx_hash: entry["sweep_tx_hash"].as_str().unwrap().into(),
            block_number: entry["sweep_block_number"].as_u64().unwrap(),
            block_hash: entry["sweep_block_hash"].as_str().unwrap().into(),
            log_index: entry["sweep_log_index"].as_u64().unwrap(),
            amount: entry["sweep_amount"].as_str().unwrap().into(),
        }),
    };
    let cctp_deposit = crate::db::Erc20Deposit {
        key: part.deposit_key.clone(),
        account_id: cctp["registration_id"].as_str().unwrap().into(),
        amount: cctp["amount"].as_str().unwrap().into(),
        token_address: cctp["token_address"].as_str().unwrap().into(),
        token_symbol: "USDC".into(),
        from_address: cctp["from_address"].as_str().map(Into::into),
    };
    let built = base
        .cctp_swept_payload(
            cctp["id"].as_str().unwrap(),
            cctp["account_id"].as_str().unwrap(),
            &cctp_deposit,
            Some(6),
            std::slice::from_ref(&part),
        )
        .unwrap();
    assert_valid(&validator, &built, "a cctp_burn deposit_swept");
    assert_eq!(built, cctp, "the 1.1.0 fixture, field for field");
    // A part that is not minted is never reported.
    let mut attested = part.clone();
    attested.state = crate::db::PartState::Attested;
    assert!(base
        .cctp_swept_payload("x", "y", &cctp_deposit, None, &[attested])
        .is_err());

    // The published fixtures are valid against the same schema.
    for fixture in [
        include_str!("../contracts/deposit_swept/fixtures/polygon-usdc-single.json"),
        include_str!("../contracts/deposit_swept/fixtures/polygon-usdc-split.json"),
        include_str!("../contracts/deposit_swept/fixtures/base-usdc-cctp.json"),
    ] {
        let value: Value = serde_json::from_str(fixture).unwrap();
        assert_valid(&validator, &value, "a published fixture");
    }
}

/// REQ-WH-11 (contract 1.1.0 is additive): a deposit swept by a transfer keeps
/// its 1.0.0 body exactly. The production builder, fed the published 1.0.0
/// fixtures' deposits and sweeps, produces those fixtures field for field, with
/// no `sweep_network` or `burn_tx_hash`, and the same bytes as before 1.1.0.
#[tokio::test]
async fn req_wh_11_a_transfer_deposit_swept_is_the_1_0_0_fixture() {
    let fx = fixture();
    let rpc = Rpc::start(0, vec![sweep_tx(902)], vec![]).await;
    let sweeper = fx.sweeper(&rpc, |_| {});
    for (text, golden) in [
        (
            include_str!("../contracts/deposit_swept/fixtures/polygon-usdc-single.json"),
            r#"{"account_id":"0x742d35cc6634c0532925a3b844bc454e4438f44e","amount":"25000000","chain":"polygon","chain_id":137,"event":"deposit_swept","from_address":"0x00000000000000000000000000000000000a11ce","id":"polygon:0x1111111111111111111111111111111111111111111111111111111111111111:42","original_tx_hash":"0x1111111111111111111111111111111111111111111111111111111111111111","registration_id":"user_123","sweep_tx_hash":"0x2222222222222222222222222222222222222222222222222222222222222222","sweeps":[{"sweep_amount":"25000000","sweep_block_hash":"0x3333333333333333333333333333333333333333333333333333333333333333","sweep_block_number":64000123,"sweep_log_index":17,"sweep_target":"0x584a9e72ebc1cdba2f20233764eef08d528792ca","sweep_tx_hash":"0x2222222222222222222222222222222222222222222222222222222222222222"}],"token_address":"0x3c499c542cef5e3811e1192ce70d8cc03d5c3359","token_decimals":6,"token_symbol":"USDC","token_type":"erc20"}"#,
        ),
        (
            include_str!("../contracts/deposit_swept/fixtures/polygon-usdc-split.json"),
            r#"{"account_id":"0x742d35cc6634c0532925a3b844bc454e4438f44e","amount":"70000000000","chain":"polygon","chain_id":137,"event":"deposit_swept","from_address":"0x00000000000000000000000000000000000b0b00","id":"polygon:0x4444444444444444444444444444444444444444444444444444444444444444:3","original_tx_hash":"0x4444444444444444444444444444444444444444444444444444444444444444","registration_id":"user_123","sweep_tx_hash":"0x5555555555555555555555555555555555555555555555555555555555555555","sweeps":[{"sweep_amount":"50000000000","sweep_block_hash":"0x6666666666666666666666666666666666666666666666666666666666666666","sweep_block_number":64000200,"sweep_log_index":5,"sweep_target":"0x584a9e72ebc1cdba2f20233764eef08d528792ca","sweep_tx_hash":"0x5555555555555555555555555555555555555555555555555555555555555555"},{"sweep_amount":"20000000000","sweep_block_hash":"0x8888888888888888888888888888888888888888888888888888888888888888","sweep_block_number":64000207,"sweep_log_index":9,"sweep_target":"0x584a9e72ebc1cdba2f20233764eef08d528792ca","sweep_tx_hash":"0x7777777777777777777777777777777777777777777777777777777777777777"}],"token_address":"0x3c499c542cef5e3811e1192ce70d8cc03d5c3359","token_decimals":6,"token_symbol":"USDC","token_type":"erc20"}"#,
        ),
    ] {
        let fixture: Value = serde_json::from_str(text).unwrap();
        let original = fixture["original_tx_hash"].as_str().unwrap();
        let log_index = fixture["id"].as_str().unwrap().rsplit(':').next().unwrap();
        let deposit = crate::db::Erc20Deposit {
            key: format!("{original}:{log_index}"),
            account_id: fixture["registration_id"].as_str().unwrap().into(),
            amount: fixture["amount"].as_str().unwrap().into(),
            token_address: fixture["token_address"].as_str().unwrap().into(),
            token_symbol: fixture["token_symbol"].as_str().unwrap().into(),
            from_address: fixture["from_address"].as_str().map(Into::into),
        };
        let sweeps: Vec<SweepRecord> = fixture["sweeps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| SweepRecord {
                sweep_tx_hash: e["sweep_tx_hash"].as_str().unwrap().into(),
                sweep_block_number: e["sweep_block_number"].as_u64().unwrap(),
                sweep_block_hash: e["sweep_block_hash"].as_str().unwrap().into(),
                sweep_log_index: e["sweep_log_index"].as_u64().unwrap(),
                sweep_amount: e["sweep_amount"].as_str().unwrap().into(),
                sweep_target: e["sweep_target"].as_str().map(Into::into),
            })
            .collect();
        let payload = sweeper.erc20_swept_payload(
            fixture["id"].as_str().unwrap(),
            fixture["account_id"].as_str().unwrap(),
            &deposit,
            Some(6),
            &sweeps,
        );
        assert_eq!(payload, fixture, "the 1.0.0 fixture, field for field");
        assert_eq!(
            payload.to_string(),
            golden,
            "the same bytes as before 1.1.0"
        );
        for entry in payload["sweeps"].as_array().unwrap() {
            assert!(entry.get("sweep_network").is_none());
            assert!(entry.get("burn_tx_hash").is_none());
        }
    }
}

// ------------------------------------------------------------ notify_url

async fn endpoint(status: u16) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(status))
        .mount(&server)
        .await;
    server
}

/// The single request a server received: its Authorization header and body.
async fn auth(server: &MockServer) -> (Option<String>, Value) {
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "one delivery");
    let header = reqs[0]
        .headers
        .get(&"authorization".parse().unwrap())
        .map(|v| v.as_str().to_string());
    (
        header,
        serde_json::from_slice::<Value>(&reqs[0].body).unwrap(),
    )
}

/// Settles one deposit into a target with a `notify_url`, the registration
/// pointing at `mediums`. Returns the fixture and the deposit's outbox id.
async fn settle_into_notifying_target(
    mediums: &MockServer,
    swap: &MockServer,
) -> (Fixture, String) {
    let fx = fixture();
    fx.db
        .register_account("user_1", 0, &fx.addr, &mediums.uri())
        .unwrap();
    fx.token_deposit(&hash32(0xaa), 1, "100", Some(SENDER_A));
    let t = sweep_tx(951);
    let rpc = Rpc::start(
        100,
        vec![t.clone()],
        vec![(
            t.clone(),
            ok_receipt(&t, 120, 2, TOKEN, &fx.addr, TARGET_A, 100),
        )],
    )
    .await;
    let swap_uri = swap.uri();
    let sweeper = fx.sweeper(
        &rpc,
        target_for(TOKEN, move |t| {
            t.notify_url = Some(swap_uri.clone());
            t.notify_token_env = Some("EVMHOT_TEST_NOTIFY_TOKEN".into());
        }),
    );
    sweeper.process_deposits_n(3).await.unwrap();
    assert_eq!(fx.detected(), 0);
    let id = format!("{TEST_CHAIN}:{}:1", hash32(0xaa));
    (fx, id)
}

#[tokio::test]
async fn notify_url_gets_the_same_deposit_swept_with_its_own_auth() {
    let (mediums, swap) = (endpoint(200).await, endpoint(200).await);
    let (fx, id) = settle_into_notifying_target(&mediums, &swap).await;

    // Two outbox rows, keyed apart: (id, deposit_swept) and (id, deposit_swept:notify).
    let reg = fx
        .db
        .get_webhook_delivery(&id, "deposit_swept")
        .unwrap()
        .unwrap();
    let note = fx
        .db
        .get_webhook_delivery(&id, "deposit_swept:notify")
        .unwrap()
        .unwrap();
    assert_eq!(reg.webhook_url, mediums.uri());
    assert_eq!(note.webhook_url, swap.uri());
    assert_eq!(reg.payload, note.payload, "the same payload");

    let deliverer = crate::webhook::WebhookDeliverer::new_for_test(
        fx.db.clone(),
        Some("mediums-token".into()),
        3,
        10,
        60,
        50,
        60,
    )
    .unwrap()
    .with_notify_tokens(&[(swap.uri().as_str(), "swap-token")]);
    deliverer.process_pending_batch().await.unwrap();

    let (m_auth, m_body) = auth(&mediums).await;
    let (s_auth, s_body) = auth(&swap).await;
    assert_eq!(m_auth.as_deref(), Some("Bearer mediums-token"));
    assert_eq!(s_auth.as_deref(), Some("Bearer swap-token"));
    assert_eq!(m_body, s_body);
    assert_eq!(s_body["event"], "deposit_swept");
    // Both validate against the published contract.
    assert_valid(&contract_validator(), &s_body, "the notify delivery");
    for event in ["deposit_swept", "deposit_swept:notify"] {
        assert_eq!(
            fx.db
                .get_webhook_delivery(&id, event)
                .unwrap()
                .unwrap()
                .status,
            "delivered"
        );
    }
}

#[tokio::test]
async fn a_failed_swap_delivery_does_not_block_the_registration_one() {
    let (mediums, swap) = (endpoint(200).await, endpoint(500).await);
    let (fx, id) = settle_into_notifying_target(&mediums, &swap).await;
    let deliverer = crate::webhook::WebhookDeliverer::new_for_test(
        fx.db.clone(),
        Some("mediums-token".into()),
        3,
        10,
        60,
        50,
        60,
    )
    .unwrap()
    .with_notify_tokens(&[(swap.uri().as_str(), "swap-token")]);
    deliverer.process_pending_batch().await.unwrap();
    assert_eq!(
        fx.db
            .get_webhook_delivery(&id, "deposit_swept")
            .unwrap()
            .unwrap()
            .status,
        "delivered"
    );
    let note = fx
        .db
        .get_webhook_delivery(&id, "deposit_swept:notify")
        .unwrap()
        .unwrap();
    // Still pending, with its attempt counted: it retries like any webhook.
    assert_eq!(note.status, "pending");
    assert_eq!(note.attempt_count, 1);
    assert_eq!(mediums.received_requests().await.unwrap().len(), 1);
}

#[test]
fn notify_url_needs_a_token_in_the_environment_or_startup_fails() {
    let toml = |extra: &str| {
        chains_toml(
            &format!(
                "[chains.token_targets.\"{TOKEN}\"]\nkind = \"transfer\"\naddress = \"{TARGET_A}\"\n{extra}\n"
            ),
            TEST_TREASURY,
        )
    };
    let url = "notify_url = \"https://swap.example.invalid/hook\"";
    // No variable named.
    assert!(parse_chains_toml(&toml(url)).is_err());
    // A variable named but unset or empty.
    std::env::remove_var("EVMHOT_TEST_NOTIFY_TOKEN_UNSET");
    let unset = format!("{url}\nnotify_token_env = \"EVMHOT_TEST_NOTIFY_TOKEN_UNSET\"");
    let err = parse_chains_toml(&toml(&unset)).unwrap_err().to_string();
    assert!(err.contains("EVMHOT_TEST_NOTIFY_TOKEN_UNSET"), "{err}");
    std::env::set_var("EVMHOT_TEST_NOTIFY_TOKEN_EMPTY", "  ");
    let empty = format!("{url}\nnotify_token_env = \"EVMHOT_TEST_NOTIFY_TOKEN_EMPTY\"");
    assert!(parse_chains_toml(&toml(&empty)).is_err());
    // Set: accepted, and the token itself is not kept in the config.
    std::env::set_var("EVMHOT_TEST_NOTIFY_TOKEN_SET", "s3cret-value");
    let set = format!("{url}\nnotify_token_env = \"EVMHOT_TEST_NOTIFY_TOKEN_SET\"");
    let chains = parse_chains_toml(&toml(&set)).unwrap();
    let target = chains[0].target_for_token(TOKEN);
    assert_eq!(
        target.notify_url.as_deref(),
        Some("https://swap.example.invalid/hook")
    );
    assert!(!format!("{chains:?}").contains("s3cret-value"));
    // A token variable without a URL, and a non-http URL, are refused.
    assert!(
        parse_chains_toml(&toml("notify_token_env = \"EVMHOT_TEST_NOTIFY_TOKEN_SET\"")).is_err()
    );
    assert!(parse_chains_toml(&toml(
        "notify_url = \"ftp://x\"\nnotify_token_env = \"EVMHOT_TEST_NOTIFY_TOKEN_SET\""
    ))
    .is_err());
}

// ------------------------------------------------------ third review's findings

#[tokio::test]
async fn a_native_treasury_that_reverts_is_counted_then_reviewed_not_retried_forever() {
    // The estimate fails (a contract treasury that reverts), so nothing is sent
    // and no gas is spent; the failures are counted, and the fifth goes to review.
    let fx = fixture();
    native_deposit(&fx, "0xnative1");
    let rpc = Rpc::start(0, vec![sweep_tx(1001)], vec![]).await;
    rpc.native_estimate_fails(true);
    let sweeper = fx.sweeper(&rpc, |_| {});
    sweeper.process_deposits_n(4).await.unwrap();
    assert_eq!(
        fx.db
            .deposit_queue_counts(TEST_CHAIN)
            .unwrap()
            .native_needs_review,
        0
    );
    sweeper.process_deposits_once().await.unwrap();
    let counts = fx.db.deposit_queue_counts(TEST_CHAIN).unwrap();
    assert_eq!(counts.native_needs_review, 1);
    assert_eq!(counts.native_detected, 0);
    assert_eq!(rpc.sent(), 0, "no transaction, so no gas, was spent");
    // And it stays there.
    sweeper.process_deposits_n(3).await.unwrap();
    assert_eq!(rpc.sent(), 0);
}

#[tokio::test]
async fn a_native_sweep_that_reverts_on_chain_counts_toward_review() {
    let fx = fixture();
    native_deposit(&fx, "0xnative1");
    // Every attempt reverts on chain.
    let hs: Vec<String> = (0..6).map(|i| sweep_tx(1010 + i)).collect();
    let receipts = hs
        .iter()
        .map(|h| {
            (
                h.clone(),
                receipt_json(h, 11, 0, &fx.addr, TEST_TREASURY, false, vec![]),
            )
        })
        .collect();
    let rpc = Rpc::start(0, hs, receipts).await;
    let sweeper = fx.sweeper(&rpc, |_| {});
    sweeper.process_deposits_n(12).await.unwrap();
    let counts = fx.db.deposit_queue_counts(TEST_CHAIN).unwrap();
    assert_eq!(
        counts.native_needs_review, 1,
        "five reverts end the retrying"
    );
    assert!(rpc.sent() <= 5, "{} sweeps were sent", rpc.sent());
}

#[tokio::test]
async fn a_false_nonce_used_verdict_heals_when_the_receipt_shows_up() {
    // Our transaction landed, but the node that answers for receipts is behind
    // the one that answers for the nonce. After 64 blocks the sweep is reviewed
    // as lost; then the receipt appears.
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let t = sweep_tx(1021);
    let rpc = Rpc::start(
        100,
        vec![t.clone()],
        vec![(
            t.clone(),
            ok_receipt(&t, 130, 2, TOKEN, &fx.addr, TARGET_A, 100),
        )],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    rpc.hide_receipts(true);
    sweeper.process_deposits_once().await.unwrap(); // sent
    rpc.set_latest_nonce(1); // it landed, as far as the nonce shows
    rpc.set_balance(0);
    sweeper.process_deposits_once().await.unwrap();
    rpc.set_block(1000 + 70);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(
        fx.db
            .get_review_kind(TEST_CHAIN, "0xaaa:1")
            .unwrap()
            .as_deref(),
        Some("sweep_review")
    );
    // Retry is refused while the verdict is still being re-checked.
    assert!(fx.db.retry_erc20_deposit(TEST_CHAIN, "0xaaa", 1).is_err());

    // The receipt shows up: it is recorded and settled through the usual path.
    rpc.hide_receipts(false);
    sweeper.process_deposits_n(2).await.unwrap();
    assert_eq!(fx.detected(), 0);
    assert_eq!(fx.db.get_review_kind(TEST_CHAIN, "0xaaa:1").unwrap(), None);
    let payload = fx
        .swept_webhook("0xaaa:1")
        .expect("deposit_swept after the heal");
    assert_eq!(payload["sweeps"].as_array().unwrap().len(), 1);
    // Said once, so an operator reading the log knows the review undid itself.
    assert!(!fx
        .db
        .alert_once(TEST_CHAIN, "0xaaa:1", "review_self_resolved")
        .unwrap());
    assert_eq!(rpc.sent(), 1, "nothing was swept twice");
}

#[test]
fn highest_landed_nonce_counts_operator_closed_and_watched_intents() {
    let fx = fixture();
    for (n, state) in [
        (3u64, "closed_by_operator"),
        (5, "review_gone"),
        (9, "dropped"),
    ] {
        let id = fx
            .db
            .create_sweep_intent(&crate::db::NewSweepIntent {
                chain: TEST_CHAIN.into(),
                account_id: "user_1".into(),
                address: fx.addr.to_lowercase(),
                token_address: checksum(TOKEN),
                group_key: "g".into(),
                keys: vec!["0xaaa:1".into()],
                part_index: 0,
                amount: "1".into(),
                target: checksum(TARGET_A),
            })
            .unwrap();
        fx.db
            .set_sweep_intent_signed(
                id,
                n,
                &crate::db::IntentTx {
                    hash: sweep_tx(1030 + n),
                    raw: "0x".into(),
                    max_fee: "1".into(),
                    max_priority: "1".into(),
                },
            )
            .unwrap();
        fx.db.finish_sweep_intent(id, state).unwrap();
    }
    // dropped ones never landed; the others may have.
    assert_eq!(
        fx.db
            .highest_landed_intent_nonce(TEST_CHAIN, "user_1")
            .unwrap(),
        Some(5)
    );
}

#[tokio::test]
async fn a_signed_intent_with_unreadable_transactions_is_never_dropped() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let id = pending_intent(&fx, "0xaaa:1", "100", Some(&sweep_tx(1041)));
    rusqlite::Connection::open(fx._db_file.path())
        .unwrap()
        .execute(
            "UPDATE sweep_intents SET txs = 'not json' WHERE id = ?1",
            [id],
        )
        .unwrap();
    let rpc = Rpc::start(100, vec![sweep_tx(1042)], vec![]).await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    // The damage surfaces as an error, and nothing is dropped or re-planned.
    assert!(sweeper.process_deposits_once().await.is_err());
    assert_eq!(fx.detected(), 1);
    assert_eq!(rpc.sent(), 0);
    assert_eq!(
        fx.db
            .all_pending_sweep_intents(TEST_CHAIN)
            .map(|v| v.len())
            .unwrap_or(0),
        0
    );
    let state: String = rusqlite::Connection::open(fx._db_file.path())
        .unwrap()
        .query_row("SELECT state FROM sweep_intents WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(state, "pending");
}

#[tokio::test]
async fn a_held_transaction_raises_sweep_stuck_once() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let rpc = Rpc::start(100, vec![sweep_tx(1051)], vec![]).await; // never lands
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    sweeper.set_stuck_after_passes(4);
    sweeper.process_deposits_n(4).await.unwrap();
    // Not yet: it has waited three passes.
    assert!(fx
        .db
        .alert_once(TEST_CHAIN, "0xaaa:1", "sweep_stuck")
        .unwrap());
    // (that call recorded it; clear by using a second deposit's key below)
    let fx = fixture();
    fx.token_deposit("0xbbb", 2, "100", Some(SENDER_A));
    let rpc = Rpc::start(100, vec![sweep_tx(1052)], vec![]).await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    sweeper.set_stuck_after_passes(4);
    sweeper.process_deposits_n(6).await.unwrap();
    assert!(!fx
        .db
        .alert_once(TEST_CHAIN, "0xbbb:2", "sweep_stuck")
        .unwrap());
    assert_eq!(
        rpc.sent(),
        1,
        "it is rebroadcast, not replaced by a new plan"
    );
}

#[test]
fn a_faucet_receipt_timeout_is_a_transient_funding_error() {
    assert!(crate::sweeper::is_transient_funding_error_for_tests(
        "faucet top-up receipt timed out"
    ));
}

#[test]
fn a_pending_faucet_top_up_is_a_transient_funding_error() {
    // `ensure_gas` returns the faucet's error as is, so a top-up still pending
    // makes the sweep wait for the next pass; it never funds again in between.
    assert!(crate::sweeper::is_transient_funding_error_for_tests(
        "faucet top-up pending: 0xabc was sent to 0xdef recently; not funding it again yet"
    ));
}

#[tokio::test]
async fn deposits_without_a_sender_are_reserved_in_the_same_pass() {
    // 100 is owed to a deposit with no recorded sender (it goes to review), 200 to
    // a known sender. The address holds 200: the known sender's sweep would spend
    // the other's tokens, so it is a shortfall right away, not one pass late.
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", None);
    fx.token_deposit("0xbbb", 2, "200", Some(SENDER_A));
    let rpc = Rpc::start(200, vec![sweep_tx(1061)], vec![]).await;
    fx.sweeper(&rpc, target_for(TOKEN, |t| t.per_sender = true))
        .process_deposits_once()
        .await
        .unwrap();
    assert_eq!(rpc.sent(), 0);
    assert_eq!(
        fx.db
            .get_review_kind(TEST_CHAIN, "0xbbb:2")
            .unwrap()
            .as_deref(),
        Some("balance_shortfall")
    );
}

// ------------------------------------------------------- final set before merge

/// A per_transfer deposit whose sweep landed, but whose "nonce used" verdict was
/// reviewed and whose watch has ended (no receipt was visible all that time).
async fn landed_but_final_review(fx: &Fixture, receipt_amount: u128, tx: &str) -> (Rpc, Sweeper) {
    let rpc = Rpc::start(
        100,
        vec![tx.to_string()],
        vec![(
            tx.to_string(),
            ok_receipt(tx, 140, 2, TOKEN, &fx.addr, TARGET_A, receipt_amount),
        )],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |t| t.per_transfer = true));
    rpc.hide_receipts(true);
    sweeper.process_deposits_once().await.unwrap(); // sent
    rpc.set_latest_nonce(1);
    rpc.set_balance(0);
    sweeper.process_deposits_once().await.unwrap(); // nonce seen used
    rpc.set_block(1000 + 70);
    sweeper.process_deposits_once().await.unwrap(); // review_gone
    rpc.set_block(1000 + 6000);
    sweeper.process_deposits_once().await.unwrap(); // watch over: final review
    assert_eq!(
        fx.db
            .sweep_intents_in_state(TEST_CHAIN, "review")
            .unwrap()
            .len(),
        1
    );
    (rpc, sweeper)
}

#[tokio::test]
async fn retry_after_the_watch_settles_a_sweep_that_landed_instead_of_sweeping_it_again() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let t = sweep_tx(1101);
    let (rpc, sweeper) = landed_but_final_review(&fx, 100, &t).await;
    // The receipt is there now, though nobody was watching any more.
    rpc.hide_receipts(false);
    let keys = vec!["0xaaa:1".to_string()];
    let gate = sweeper
        .settle_landed_before_retry(&keys, false)
        .await
        .unwrap();
    assert!(
        matches!(gate, crate::sweeper::RetryGate::Settled(_)),
        "{gate:?}"
    );
    // Recorded, released, and settled by the usual pass: one event, one sweep.
    assert_eq!(fx.db.get_sweeps(TEST_CHAIN, "0xaaa:1").unwrap().len(), 1);
    assert_eq!(fx.detected(), 1);
    sweeper.process_deposits_n(2).await.unwrap();
    assert_eq!(fx.detected(), 0);
    assert!(fx.swept_webhook("0xaaa:1").is_some());
    assert_eq!(rpc.sent(), 1, "swept once, not twice");
    assert!(!fx
        .db
        .alert_once(TEST_CHAIN, "0xaaa:1", "review_self_resolved")
        .unwrap());
}

#[tokio::test]
async fn retry_after_the_watch_refuses_when_the_landed_sweep_is_not_what_was_planned() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let t = sweep_tx(1102);
    let (rpc, sweeper) = landed_but_final_review(&fx, 90, &t).await; // moved 90, not 100
    rpc.hide_receipts(false);
    let keys = vec!["0xaaa:1".to_string()];
    let gate = sweeper
        .settle_landed_before_retry(&keys, false)
        .await
        .unwrap();
    let crate::sweeper::RetryGate::Refused(why) = gate else {
        panic!("expected a refusal, got {gate:?}");
    };
    assert!(why.contains("succeeded on chain"), "{why}");
    // Nothing was released or recorded.
    assert!(fx.db.get_sweeps(TEST_CHAIN, "0xaaa:1").unwrap().is_empty());
    assert_eq!(fx.detected(), 0);
}

#[tokio::test]
async fn retry_with_nothing_landed_is_clear() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let t = sweep_tx(1103);
    let (rpc, sweeper) = landed_but_final_review(&fx, 100, &t).await;
    // The receipt never shows up: the sweep did not land.
    assert!(rpc.sent() == 1);
    let keys = vec!["0xaaa:1".to_string()];
    let gate = sweeper
        .settle_landed_before_retry(&keys, false)
        .await
        .unwrap();
    assert_eq!(gate, crate::sweeper::RetryGate::Clear);
}

#[tokio::test]
async fn a_notify_delivery_keeps_trying_for_hours_and_alerts_when_it_fails() {
    let (mediums, swap) = (endpoint(200).await, endpoint(500).await);
    let (fx, id) = settle_into_notifying_target(&mediums, &swap).await;
    // Poll interval 60s: attempts spaced a minute apart, 120 of them.
    let deliverer = crate::webhook::WebhookDeliverer::new_for_test(
        fx.db.clone(),
        Some("mediums-token".into()),
        3,
        10,
        60,
        50,
        60,
    )
    .unwrap()
    .with_notify_tokens(&[(swap.uri().as_str(), "swap-token")]);
    deliverer.process_pending_batch().await.unwrap();
    let note = || {
        fx.db
            .get_webhook_delivery(&id, "deposit_swept:notify")
            .unwrap()
            .unwrap()
    };
    // The registration webhook's schedule (3 attempts here) does not apply: the
    // notify row is still pending after one failure, and is not offered again for
    // a minute.
    assert_eq!(note().status, "pending");
    assert!(fx
        .db
        .get_pending_webhook_delivery_keys_with_notify(3, 120, 50)
        .unwrap()
        .is_empty());
    // Fast-forward its attempts to the last one.
    for _ in 0..118 {
        fx.db
            .record_webhook_attempt(&id, "deposit_swept:notify", Some(500), Some("x"), "pending")
            .unwrap();
    }
    assert_eq!(note().attempt_count, 119);
    assert_eq!(
        note().status,
        "pending",
        "119 of 120 attempts: still trying"
    );
    deliverer.process_pending_batch().await.unwrap();
    // The 120th failure ends it. (It is two hours at a minute apart.)
    assert_eq!(note().status, "failed");
    // An operator can bring it back, by its event label.
    assert!(fx
        .db
        .retry_webhook_delivery(&id, "deposit_swept:notify")
        .unwrap());
    assert_eq!(note().status, "pending");
}

#[test]
fn unknown_keys_in_a_chains_table_fail_at_load_and_the_example_has_none() {
    // The shipped example loads as it is.
    parse_chains_toml(include_str!("../chains.toml.example")).expect("chains.toml.example loads");
    // A key this binary does not know (an old template's `detection`, or a typo)
    // is an error, not a silent no-op.
    let with = |extra: &str| chains_toml(extra, TEST_TREASURY);
    for key in [
        "detection = \"finalized\"",
        "scan_native = true",
        "poll_intervall = 2",
    ] {
        let err = parse_chains_toml(&with(key)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("unknown field"),
            "`{key}` was accepted or misreported: {msg}"
        );
    }
}

// ------------------------------------------------------------ watched sweeps

/// A per_transfer sweep whose receipt is hidden, whose nonce was used, and whose
/// "nonce used" verdict has been reached: the intent is `review_gone` (watched).
async fn watched_sweep(fx: &Fixture, txs: &[String], receipt_amount: u128) -> (Rpc, Sweeper) {
    let rpc = Rpc::start(
        200,
        txs.to_vec(),
        vec![(
            txs[0].clone(),
            ok_receipt(&txs[0], 140, 2, TOKEN, &fx.addr, TARGET_A, receipt_amount),
        )],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |t| t.per_transfer = true));
    rpc.hide_receipts(true);
    sweeper.process_deposits_once().await.unwrap(); // sent
    rpc.set_latest_nonce(1);
    rpc.set_balance(0);
    sweeper.process_deposits_once().await.unwrap(); // nonce seen used
    rpc.set_block(1000 + 70);
    sweeper.process_deposits_once().await.unwrap(); // review_gone
    assert_eq!(
        fx.db
            .sweep_intents_in_state(TEST_CHAIN, "review_gone")
            .unwrap()
            .len(),
        1
    );
    (rpc, sweeper)
}

#[tokio::test]
async fn the_watch_is_measured_from_when_review_began() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let (rpc, sweeper) = watched_sweep(&fx, &[sweep_tx(1201)], 100).await;
    let watched = fx
        .db
        .sweep_intents_in_state(TEST_CHAIN, "review_gone")
        .unwrap();
    assert_eq!(watched[0].gone_block, 1070, "the block of the verdict");
    // 5000 blocks after the first sighting is not yet 5000 after the verdict.
    rpc.set_block(1000 + 5000);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(
        fx.db
            .sweep_intents_in_state(TEST_CHAIN, "review_gone")
            .unwrap()
            .len(),
        1
    );
    rpc.set_block(1070 + 5000);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(
        fx.db
            .sweep_intents_in_state(TEST_CHAIN, "review")
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_late_receipt_that_does_not_match_is_not_reported_as_self_resolved() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let (rpc, sweeper) = watched_sweep(&fx, &[sweep_tx(1202)], 90).await; // moved 90, not 100
    rpc.hide_receipts(false);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(
        fx.db
            .sweep_intents_in_state(TEST_CHAIN, "review")
            .unwrap()
            .len(),
        1
    );
    assert!(fx.db.get_sweeps(TEST_CHAIN, "0xaaa:1").unwrap().is_empty());
    assert_eq!(fx.detected(), 0, "still waiting for a person");
    assert!(
        fx.db
            .alert_once(TEST_CHAIN, "0xaaa:1", "review_self_resolved")
            .unwrap(),
        "the alert had not been raised"
    );
}

#[tokio::test]
async fn a_late_receipt_releases_the_shortfalls_that_followed_from_its_reserved_amount() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    fx.token_deposit("0xbbb", 2, "100", Some(SENDER_A));
    let (rpc, sweeper) = watched_sweep(&fx, &[sweep_tx(1203), sweep_tx(1204)], 100).await;
    // While the first sweep is reserved, the address (empty) cannot cover the second.
    assert_eq!(
        fx.db
            .get_review_kind(TEST_CHAIN, "0xbbb:2")
            .unwrap()
            .as_deref(),
        Some("balance_shortfall")
    );
    // Its receipt shows up, and the second deposit is funded again.
    rpc.set_balance(100);
    rpc.hide_receipts(false);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(fx.db.get_sweeps(TEST_CHAIN, "0xaaa:1").unwrap().len(), 1);
    assert_eq!(fx.db.get_review_kind(TEST_CHAIN, "0xbbb:2").unwrap(), None);
    assert_eq!(
        rpc.sent(),
        2,
        "the released deposit was planned in the pass"
    );
}

#[tokio::test]
async fn deposits_of_a_watched_intent_are_never_planned_whatever_their_status() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let (rpc, sweeper) = watched_sweep(&fx, &[sweep_tx(1205), sweep_tx(1206)], 100).await;
    // Something put the deposit back to detected without the sweep settling.
    fx.db
        .release_review_deposits_for_keys(TEST_CHAIN, &["0xaaa:1".to_string()], false)
        .unwrap();
    rpc.set_balance(100);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(rpc.sent(), 1, "no second sweep while the first is watched");
}

#[tokio::test]
async fn a_damaged_watched_intent_does_not_stop_the_chain() {
    let fx = fixture();
    // A watched intent of another address whose stored hash cannot be read.
    let id = fx
        .db
        .create_sweep_intent(&crate::db::NewSweepIntent {
            chain: TEST_CHAIN.into(),
            account_id: "user_9".into(),
            address: fx.addr.to_lowercase(),
            token_address: checksum(TOKEN),
            group_key: "gk9".into(),
            keys: vec!["0xdead:1".to_string()],
            part_index: 0,
            amount: "5".into(),
            target: checksum(TARGET_A),
        })
        .unwrap();
    fx.db
        .set_sweep_intent_signed(
            id,
            0,
            &crate::db::IntentTx {
                hash: "not-a-hash".into(),
                raw: "0x".into(),
                max_fee: "1".into(),
                max_priority: "1".into(),
            },
        )
        .unwrap();
    fx.db.mark_review_gone(id, 10).unwrap();

    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let rpc = Rpc::start(100, vec![sweep_tx(1207)], vec![]).await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(rpc.sent(), 1, "the healthy address was swept");
    assert_eq!(
        fx.db
            .sweep_intents_in_state(TEST_CHAIN, "review_gone")
            .unwrap()
            .len(),
        1,
        "the damaged one is left as it was"
    );
}

// ------------------------------- REQ-SW-13: windows count blocks AND seconds

/// An open, signed sweep intent whose nonce another party then uses: after one
/// more pass its first sighting is block 1000. `secs` is the chain's block time.
async fn nonce_used_by_another(fx: &Fixture, secs: u64, tx_n: u64) -> (Rpc, Sweeper) {
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    pending_intent(fx, "0xaaa:1", "100", Some(&sweep_tx(tx_n)));
    let rpc = Rpc::start(0, vec![sweep_tx(tx_n + 1)], vec![]).await;
    rpc.set_secs_per_block(secs);
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    rpc.set_latest_nonce(1);
    sweeper.process_deposits_once().await.unwrap(); // first sighting: block 1000
    (rpc, sweeper)
}

fn in_review(fx: &Fixture) -> bool {
    fx.db
        .get_review_kind(TEST_CHAIN, "0xaaa:1")
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn req_sw_13_a_fast_chain_is_reviewed_only_after_128_seconds() {
    let fx = fixture();
    // 1 s blocks: 64 blocks last 64 s.
    let (rpc, sweeper) = nonce_used_by_another(&fx, 1, 1301).await;
    rpc.set_block(1000 + 70);
    sweeper.process_deposits_once().await.unwrap();
    assert!(!in_review(&fx), "70 blocks, but only 70 s");
    rpc.set_block(1000 + 127);
    sweeper.process_deposits_once().await.unwrap();
    assert!(!in_review(&fx), "127 s is not 128");
    rpc.set_block(1000 + 128);
    sweeper.process_deposits_once().await.unwrap();
    assert!(in_review(&fx), "128 blocks and 128 s");
}

#[tokio::test]
async fn req_sw_13_a_slow_chain_is_reviewed_only_after_64_blocks() {
    let fx = fixture();
    // 4 s blocks: 128 s pass in 32 blocks.
    let (rpc, sweeper) = nonce_used_by_another(&fx, 4, 1303).await;
    rpc.set_block(1000 + 63);
    sweeper.process_deposits_once().await.unwrap();
    assert!(!in_review(&fx), "252 s, but 63 blocks");
    rpc.set_block(1000 + 64);
    sweeper.process_deposits_once().await.unwrap();
    assert!(in_review(&fx));
}

#[tokio::test]
async fn req_sw_13_a_timestamp_read_failure_never_closes_the_review_window() {
    let fx = fixture();
    let (rpc, sweeper) = nonce_used_by_another(&fx, 2, 1305).await;
    rpc.fail_timestamps(true);
    rpc.set_block(1000 + 500);
    for _ in 0..3 {
        sweeper.process_deposits_once().await.unwrap();
    }
    assert!(
        !in_review(&fx),
        "the window stays open while the read fails"
    );
    rpc.fail_timestamps(false);
    sweeper.process_deposits_once().await.unwrap();
    assert!(in_review(&fx), "closed once the timestamps can be read");
}

fn watch_is_open(fx: &Fixture) -> bool {
    fx.db
        .sweep_intents_in_state(TEST_CHAIN, "review_gone")
        .unwrap()
        .len()
        == 1
}

#[tokio::test]
async fn req_sw_13_a_fast_chain_is_watched_for_10000_seconds() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let (rpc, sweeper) = watched_sweep(&fx, &[sweep_tx(1311)], 100).await;
    rpc.set_secs_per_block(1); // after the verdict: 1 s blocks from here on
    rpc.set_block(1070 + 5000);
    sweeper.process_deposits_once().await.unwrap();
    assert!(watch_is_open(&fx), "5,000 blocks, but only 5,000 s");
    rpc.set_block(1070 + 9999);
    sweeper.process_deposits_once().await.unwrap();
    assert!(watch_is_open(&fx), "9,999 s is not 10,000");
    rpc.set_block(1070 + 10_000);
    sweeper.process_deposits_once().await.unwrap();
    assert!(!watch_is_open(&fx), "the review is final");
}

#[tokio::test]
async fn req_sw_13_a_slow_chain_is_watched_for_5000_blocks() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let (rpc, sweeper) = watched_sweep(&fx, &[sweep_tx(1313)], 100).await;
    rpc.set_secs_per_block(4); // 10,000 s pass in 2,500 blocks
    rpc.set_block(1070 + 4999);
    sweeper.process_deposits_once().await.unwrap();
    assert!(watch_is_open(&fx), "19,996 s, but 4,999 blocks");
    rpc.set_block(1070 + 5000);
    sweeper.process_deposits_once().await.unwrap();
    assert!(!watch_is_open(&fx));
}

#[tokio::test]
async fn req_sw_13_a_timestamp_read_failure_never_ends_the_watch() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let (rpc, sweeper) = watched_sweep(&fx, &[sweep_tx(1315)], 100).await;
    rpc.fail_timestamps(true);
    rpc.set_block(1070 + 20_000);
    for _ in 0..3 {
        sweeper.process_deposits_once().await.unwrap();
    }
    assert!(watch_is_open(&fx), "the watch goes on while the read fails");
    rpc.fail_timestamps(false);
    sweeper.process_deposits_once().await.unwrap();
    assert!(!watch_is_open(&fx));
}

// ----------------- REQ-SW-13: bounds when the timestamps cannot be read

#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = LogBuf;
    fn make_writer(&'a self) -> LogBuf {
        self.clone()
    }
}
impl LogBuf {
    fn count(&self, needle: &str) -> usize {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .matches(needle)
            .count()
    }
}

fn capture_logs() -> (LogBuf, tracing::subscriber::DefaultGuard) {
    let log = LogBuf::default();
    let guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .finish(),
    );
    (log, guard)
}

const STUCK: &str = "EVMHOT_ALERT kind=sweep_stuck";

#[tokio::test]
async fn req_sw_13_unreadable_timestamps_alert_at_twice_the_blocks_and_close_at_ten_times() {
    let (log, _guard) = capture_logs();
    let fx = fixture();
    let (rpc, sweeper) = nonce_used_by_another(&fx, 2, 1321).await;
    rpc.fail_timestamps(true);
    rpc.set_block(1000 + 127);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(log.count(STUCK), 0, "under twice the 64 blocks");
    rpc.set_block(1000 + 130);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(log.count(STUCK), 1);
    assert!(!in_review(&fx));
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(log.count(STUCK), 1, "raised at most hourly");
    rpc.set_block(1000 + 639);
    sweeper.process_deposits_once().await.unwrap();
    assert!(!in_review(&fx), "under ten times the blocks");
    rpc.set_block(1000 + 640);
    sweeper.process_deposits_once().await.unwrap();
    assert!(
        in_review(&fx),
        "ten times the blocks: closed on blocks alone"
    );
}

#[tokio::test]
async fn req_sw_13_unreadable_timestamps_bound_the_watch_too() {
    let (log, _guard) = capture_logs();
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let (rpc, sweeper) = watched_sweep(&fx, &[sweep_tx(1323)], 100).await;
    rpc.fail_timestamps(true);
    rpc.set_block(1070 + 9999);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(log.count(STUCK), 0);
    rpc.set_block(1070 + 10_000);
    sweeper.process_deposits_once().await.unwrap();
    assert_eq!(log.count(STUCK), 1);
    assert!(watch_is_open(&fx));
    rpc.set_block(1070 + 49_999);
    sweeper.process_deposits_once().await.unwrap();
    assert!(watch_is_open(&fx));
    rpc.set_block(1070 + 50_000);
    sweeper.process_deposits_once().await.unwrap();
    assert!(!watch_is_open(&fx), "ten times the blocks: final");
}

#[tokio::test]
async fn req_sw_13_the_head_timestamp_comes_from_the_latest_block() {
    let fx = fixture();
    let (rpc, sweeper) = nonce_used_by_another(&fx, 2, 1325).await;
    // A load-balanced node that cannot yet give the head by its number.
    rpc.null_numbered_from(1001);
    rpc.set_block(1000 + 70);
    sweeper.process_deposits_once().await.unwrap();
    assert!(in_review(&fx));
}

#[tokio::test]
async fn req_sw_13_the_start_timestamp_is_read_once_per_intent() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "100", Some(SENDER_A));
    let (rpc, sweeper) = watched_sweep(&fx, &[sweep_tx(1327)], 100).await;
    rpc.set_secs_per_block(1);
    let before = rpc.numbered_reads();
    for extra in [5000, 5001, 5002] {
        rpc.set_block(1070 + extra);
        sweeper.process_deposits_once().await.unwrap();
    }
    assert!(watch_is_open(&fx));
    assert_eq!(rpc.numbered_reads() - before, 1, "the start block, once");
}

// ------------------------------------------------- REQ-CL-4, REQ-CL-5 (0010)

/// `user_1` belongs to a held client; the token itself sweeps to `TARGET_A`.
fn held_client(hold_senders: &[&str]) -> impl FnOnce(&mut crate::config::ChainConfig) {
    let senders: Vec<alloy::primitives::Address> =
        hold_senders.iter().map(|s| s.parse().unwrap()).collect();
    move |chain| {
        target_for(TOKEN, |t| t.per_transfer = true)(chain);
        chain.clients.push(crate::config::HeldClient {
            name: "example".into(),
            url: crate::config::ClientUrl::parse_config(UNREACHABLE_WEBHOOK).unwrap(),
            secret_env: "EVMHOT_CLIENT_EXAMPLE_SECRET".into(),
            hold_senders: senders,
            destinations: HashMap::new(),
        });
    }
}

#[tokio::test]
async fn req_cl_4_a_clients_deposit_is_held_whatever_its_tokens_target_says() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "900", Some(SENDER_A));
    let t1 = sweep_tx(81);
    let rpc = Rpc::start(
        900,
        vec![t1.clone()],
        vec![(
            t1.clone(),
            ok_receipt(&t1, 50, 1, TOKEN, &fx.addr, TARGET_A, 900),
        )],
    )
    .await;
    let held = fx.sweeper(&rpc, held_client(&[]));
    for _ in 0..3 {
        held.process_deposits_n(2).await.unwrap();
    }
    assert_eq!(rpc.sent(), 0, "a held client's deposit is never swept");
    assert_eq!(fx.detected(), 1);
    assert!(fx.swept_webhook("0xaaa:1").is_none());
    assert_eq!(fx.db.get_review_kind(TEST_CHAIN, "0xaaa:1").unwrap(), None);

    // A registration of no client keeps its token's target: the same
    // configuration without the client sweeps it.
    let plain = fx.sweeper(&rpc, target_for(TOKEN, |t| t.per_transfer = true));
    plain.process_deposits_n(2).await.unwrap();
    assert_eq!(rpc.sent(), 1);
}

#[tokio::test]
async fn req_cl_5_a_listed_senders_deposit_goes_to_review_and_a_lookalike_stays_held() {
    let fx = fixture();
    // The listed sender, and one with the same first and last four hex digits.
    let listed = "0xabcd000000000000000000000000000000002ca0";
    let lookalike = "0xabcd111111111111111111111111111111112ca0";
    fx.token_deposit("0xaaa", 1, "100", Some(listed));
    fx.token_deposit("0xbbb", 2, "200", Some(lookalike));
    // Mixed case is the same address.
    fx.token_deposit(
        "0xccc",
        3,
        "300",
        Some("0xABCD000000000000000000000000000000002CA0"),
    );
    let rpc = Rpc::start(600, vec![], vec![]).await;
    let held = fx.sweeper(&rpc, held_client(&[listed]));
    held.process_deposits_n(2).await.unwrap();
    assert_eq!(
        fx.db
            .get_review_kind(TEST_CHAIN, "0xaaa:1")
            .unwrap()
            .as_deref(),
        Some("held_sender")
    );
    assert_eq!(
        fx.db
            .get_review_kind(TEST_CHAIN, "0xccc:3")
            .unwrap()
            .as_deref(),
        Some("held_sender")
    );
    assert_eq!(fx.db.get_review_kind(TEST_CHAIN, "0xbbb:2").unwrap(), None);
    assert_eq!(fx.detected(), 1, "the lookalike's deposit stays held");
    assert_eq!(rpc.sent(), 0);
    assert!(fx.swept_webhook("0xaaa:1").is_none());
}

#[tokio::test]
async fn req_cl_7_detection_stores_the_transfers_block() {
    let fx = fixture();
    let (block, logs) = (
        empty_block_rpc_response(),
        json!({
            "jsonrpc": "2.0", "id": 1,
            "result": [transfer_log_json(TOKEN, SENDER_A, &fx.addr, 900, 3, &hash32(0xb2), 10, 0)]
        }),
    );
    let server = monitor_rpc(block, logs, false).await;
    monitor_for(&fx, &server).catch_up_once().await.unwrap();
    let rows = fx
        .db
        .client_erc20_deposits(&["user_1".to_string()], &["detected"], None, 0, 10)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].block_number.is_some(), "{rows:?}");
    assert!(rows[0].block_hash.is_some(), "{rows:?}");
    assert_eq!(rows[0].token_decimals, Some(6));
}

// ------------------------------------------------------- REQ-CL-9 (0010 A6)

fn release_of(key: &str, to: &str, amount: &str) -> crate::db::Release {
    crate::db::Release {
        client: "example".into(),
        operation_id: format!("op-{key}"),
        chain: TEST_CHAIN.into(),
        deposit_key: key.into(),
        registration_id: "user_1".into(),
        to_address: to.to_lowercase(),
        amount: amount.into(),
        requested_at: 1,
    }
}

#[tokio::test]
async fn req_cl_9_a_released_deposit_is_swept_alone_to_its_destination_never_notified() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "900", Some(SENDER_A));
    fx.token_deposit("0xbbb", 2, "100", Some(SENDER_B));
    // The release goes to the token's own target, which has a notify URL:
    // a release is still never notified there.
    assert_eq!(
        fx.db
            .insert_release(&release_of("0xaaa:1", TARGET_A, "900"))
            .unwrap(),
        crate::db::ReleaseInsert::Inserted
    );
    let t1 = sweep_tx(91);
    let rpc = Rpc::start(
        1000,
        vec![t1.clone()],
        vec![(
            t1.clone(),
            ok_receipt(&t1, 50, 1, TOKEN, &fx.addr, TARGET_A, 900),
        )],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, |chain| {
        held_client(&[])(chain);
        let t = chain.token_targets.get_mut(&TOKEN.to_lowercase()).unwrap();
        t.notify_url = Some("http://127.0.0.1:9/swap".into());
        t.notify_token_env = Some("EVMHOT_TEST_NOTIFY_TOKEN".into());
    });
    for _ in 0..3 {
        sweeper.process_deposits_n(2).await.unwrap();
    }
    assert_eq!(rpc.sent(), 1, "the released deposit only");
    let payload = fx
        .swept_webhook("0xaaa:1")
        .expect("deposit_swept to the registration");
    assert_eq!(payload["sweeps"][0]["sweep_amount"], "900");
    assert!(fx
        .db
        .get_webhook_delivery(&format!("{TEST_CHAIN}:0xaaa:1"), "deposit_swept:notify")
        .unwrap()
        .is_none());
    // The other deposit stays held.
    assert_eq!(fx.detected(), 1);
    assert!(fx.swept_webhook("0xbbb:2").is_none());
}

#[tokio::test]
async fn req_cl_9_a_release_outlives_its_clients_removal_from_the_configuration() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "900", Some(SENDER_A));
    let dest = "0xdddddddddddddddddddddddddddddddddddddddd";
    fx.db
        .insert_release(&release_of("0xaaa:1", dest, "900"))
        .unwrap();
    let t1 = sweep_tx(92);
    let rpc = Rpc::start(
        900,
        vec![t1.clone()],
        vec![(
            t1.clone(),
            ok_receipt(&t1, 50, 1, TOKEN, &fx.addr, dest, 900),
        )],
    )
    .await;
    // No client now: the token's target says TARGET_A, the release says dest.
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    sweeper.process_deposits_n(2).await.unwrap();
    assert_eq!(rpc.sent(), 1);
    let payload = fx.swept_webhook("0xaaa:1").expect("swept");
    assert_eq!(
        payload["sweeps"][0]["sweep_target"]
            .as_str()
            .map(str::to_lowercase),
        Some(dest.to_string())
    );
}

#[tokio::test]
async fn req_cl_9_a_whole_balance_sweep_waits_while_a_release_of_the_token_is_open() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "900", Some(SENDER_A));
    fx.token_deposit("0xbbb", 2, "100", Some(SENDER_B));
    let dest = "0xdddddddddddddddddddddddddddddddddddddddd";
    // The later deposit is released; the earlier one, no longer held, routes
    // to the token's whole-balance target and comes first in the pass.
    fx.db
        .insert_release(&release_of("0xbbb:2", dest, "100"))
        .unwrap();
    let (t1, t2) = (sweep_tx(93), sweep_tx(94));
    let rpc = Rpc::start(
        1000,
        vec![t1.clone(), t2.clone()],
        vec![
            (
                t1.clone(),
                ok_receipt(&t1, 50, 1, TOKEN, &fx.addr, dest, 100),
            ),
            (
                t2.clone(),
                ok_receipt(&t2, 51, 1, TOKEN, &fx.addr, TARGET_A, 900),
            ),
        ],
    )
    .await;
    let sweeper = fx.sweeper(&rpc, target_for(TOKEN, |_| {}));
    sweeper.process_deposits_n(1).await.unwrap();
    assert_eq!(rpc.sent(), 1);
    rpc.set_balance(900);
    sweeper.process_deposits_n(2).await.unwrap();
    let payload = fx.swept_webhook("0xbbb:2").expect("the release is swept");
    assert_eq!(payload["sweeps"][0]["sweep_amount"], "100");
    assert_eq!(
        payload["sweeps"][0]["sweep_target"]
            .as_str()
            .map(str::to_lowercase),
        Some(dest.to_string())
    );
}

#[test]
fn req_cl_8_the_store_refuses_a_second_release_and_a_deposit_not_held() {
    let fx = fixture();
    fx.token_deposit("0xaaa", 1, "900", Some(SENDER_A));
    fx.token_deposit("0xbbb", 2, "100", Some(SENDER_A));
    let first = release_of("0xaaa:1", TARGET_A, "900");
    assert_eq!(
        fx.db.insert_release(&first).unwrap(),
        crate::db::ReleaseInsert::Inserted
    );
    // The same operation again.
    assert_eq!(
        fx.db.insert_release(&first).unwrap(),
        crate::db::ReleaseInsert::OperationExists(first.clone())
    );
    // Another operation for the same deposit.
    let mut second = first.clone();
    second.operation_id = "op-other".into();
    assert_eq!(
        fx.db.insert_release(&second).unwrap(),
        crate::db::ReleaseInsert::DepositReleased
    );
    // A deposit in review.
    fx.db
        .mark_erc20_deposits_needs_review_for_keys(
            TEST_CHAIN,
            &["0xbbb:2".to_string()],
            "sweep_review",
        )
        .unwrap();
    assert_eq!(
        fx.db
            .insert_release(&release_of("0xbbb:2", TARGET_A, "100"))
            .unwrap(),
        crate::db::ReleaseInsert::NotHeld
    );
    assert_eq!(
        fx.db.get_release(TEST_CHAIN, "0xaaa:1").unwrap(),
        Some(first)
    );
    assert_eq!(fx.db.get_release(TEST_CHAIN, "0xbbb:2").unwrap(), None);
}
