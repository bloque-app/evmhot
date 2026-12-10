//! F-005 T-005-04: the source leg of a `cctp_burn` sweep, driven against the
//! fake CCTP chain of `fake_cctp.rs` through the sweeper's own RPC path. Each
//! test names the requirement it verifies. Addresses are the fake's fixtures
//! and `.invalid` URLs; the mnemonic is the well-known development one.

use crate::cctp_abi::{address_to_bytes32, IErc20, ITokenMessengerV2};
use crate::config::{parse_chains_toml, ChainConfig};
use crate::db::{Db, NewErc20Deposit, PartState, Route};
use crate::fake_cctp::{
    serve, serve_endpoint, CctpChain, Endpoint, RawLog, ReorgMode, SharedCctp, SharedEndpoint,
};
use crate::faucet::Faucet;
use crate::sweeper::{RetryGate, Sweeper};
use crate::test_support::{hash32, http_provider_boxed, test_webhook_deliverer, TEST_MNEMONIC};
use crate::wallet::Wallet;
use alloy::primitives::{Address, B256, U256};
use alloy::rpc::types::TransactionReceipt;
use alloy::sol_types::SolEvent;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use tempfile::NamedTempFile;
use wiremock::MockServer;

const CHAIN: &str = "base";
const CLIENT: &str = "https://client.example.invalid/hooks/reserve";
const STRANGER: &str = "https://client.example.invalid/hooks/third";
const SENDER: &str = "0x00000000000000000000000000000000000a11ce";
const OTHERS_TARGET: &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const USDC: u128 = 1_000_000;
/// The test network's detection height is the head minus this.
const OFFSET: u64 = 3;

struct World {
    src: SharedCctp,
    dst: SharedCctp,
    src_server: MockServer,
    dst_server: MockServer,
    dst_endpoint: SharedEndpoint,
    /// The two source endpoints of the sender check, each its own server on
    /// the source chain, with its own answers (`REQ-SW-17`).
    sender_a: SharedEndpoint,
    sender_b: SharedEndpoint,
    sender_servers: [MockServer; 2],
    db: Db,
    _db_file: NamedTempFile,
    /// The deposit address of `user_1`, a listed client.
    client: Address,
    /// The deposit address of `user_2`, not a client.
    stranger: Address,
    recipient: Address,
}

impl World {
    async fn new() -> Self {
        let (s, d) = CctpChain::pair();
        let (src, dst) = (s.share(), d.share());
        let src_server = serve(src.clone()).await;
        let dst_endpoint: SharedEndpoint = Arc::new(Mutex::new(Endpoint::default()));
        let dst_server = serve_endpoint(dst.clone(), dst_endpoint.clone()).await;
        let sender_a: SharedEndpoint = Arc::new(Mutex::new(Endpoint::default()));
        let sender_b: SharedEndpoint = Arc::new(Mutex::new(Endpoint::default()));
        let sender_servers = [
            serve_endpoint(src.clone(), sender_a.clone()).await,
            serve_endpoint(src.clone(), sender_b.clone()).await,
        ];
        let db_file = NamedTempFile::new().unwrap();
        let db = Db::new(db_file.path().to_str().unwrap()).unwrap();
        let wallet = Wallet::new(TEST_MNEMONIC.to_string());
        let client = wallet.derive_address(0).unwrap();
        let stranger = wallet.derive_address(1).unwrap();
        db.register_account("user_1", 0, &client.to_string(), CLIENT)
            .unwrap();
        db.register_account("user_2", 1, &stranger.to_string(), STRANGER)
            .unwrap();
        // Gas: the fake charges none, but `ensure_gas` reads the balance.
        for a in [client, stranger] {
            src.lock().unwrap().fund_native(a, 10u128.pow(18));
        }
        Self {
            src,
            dst,
            src_server,
            dst_server,
            dst_endpoint,
            sender_a,
            sender_b,
            sender_servers,
            db,
            _db_file: db_file,
            client,
            stranger,
            recipient: Address::repeat_byte(0x99),
        }
    }

    fn token(&self) -> Address {
        self.src.lock().unwrap().dep.token
    }

    fn messenger(&self) -> Address {
        self.src.lock().unwrap().dep.messenger
    }

    fn minter(&self) -> Address {
        self.src.lock().unwrap().dep.minter
    }

    /// `chains.toml` with Base's token on a `cctp_burn` target to the fake
    /// Polygon, `max` 10 USDC, and the given `others`.
    fn config(&self, others: &str) -> ChainConfig {
        let mut chain = self.chains(others).remove(0);
        // Fewer blocks to bury in the tests than the two-endpoint floor asks for.
        chain.block_offset_from_head = OFFSET;
        chain
    }

    /// Both networks of that `chains.toml`: Base first, then Polygon.
    fn chains(&self, others: &str) -> Vec<ChainConfig> {
        let (src, dst) = (
            self.src.lock().unwrap().dep.clone(),
            self.dst.lock().unwrap().dep.clone(),
        );
        let toml = format!(
            r#"
[[chains]]
name = "base"
chain_id = 8453
rpc_url = "https://base-a.example.invalid"
rpc_urls = ["https://base-b.example.invalid"]
treasury_address = "0x1111111111111111111111111111111111111111"
faucet_address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
allowed_token_addresses = ["{token}"]
block_offset_from_head = 20
min_deposit_default = "1000000"

[chains.token_targets."{token}"]
kind = "cctp_burn"
token_messenger = "{messenger}"
message_transmitter = "{transmitter}"
destination = "polygon"
destination_token = "{dest_token}"
source_domain = 6
destination_domain = 7
mint_recipient = "{recipient}"
attestation_url = "https://attestation.example.invalid"
clients = ["{CLIENT}"]
min = "1000000"
max = "10000000"
per_transfer = true
admits_only = true
others = {others}

[[chains]]
name = "polygon"
chain_id = 137
rpc_url = "https://polygon.example.invalid"
treasury_address = "0x2222222222222222222222222222222222222222"
faucet_address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
allowed_token_addresses = ["{dest_token}"]
"#,
            token = src.token,
            messenger = src.messenger,
            transmitter = dst.transmitter,
            dest_token = dst.token,
            recipient = self.recipient,
        );
        parse_chains_toml(&toml).expect("test config loads")
    }

    fn sweeper(&self, chain: ChainConfig) -> Sweeper {
        let provider = http_provider_boxed(&self.src_server.uri());
        let faucet = Arc::new(
            Faucet::new(
                TEST_MNEMONIC.to_string(),
                provider.clone(),
                &chain.existential_deposit,
            )
            .unwrap(),
        );
        Sweeper::new(
            chain,
            test_webhook_deliverer(self.db.clone()),
            self.db.clone(),
            Wallet::new(TEST_MNEMONIC.to_string()),
            provider,
            faucet,
        )
        .with_destination(
            "polygon",
            http_provider_boxed(&self.dst_server.uri()),
            OFFSET,
        )
        .with_sender_endpoints(
            self.sender_servers
                .iter()
                .map(|s| http_provider_boxed(&s.uri()))
                .collect(),
        )
    }

    fn burner(&self) -> Sweeper {
        self.sweeper(self.config("\"hold\""))
    }

    /// A detected deposit of `amount` to `user`'s address, funded on chain.
    fn deposit(&self, user: &str, n: u64, amount: u128) -> String {
        self.deposit_funded(user, n, amount, true)
    }

    /// A detected deposit, with its tokens at the address or not.
    fn deposit_funded(&self, user: &str, n: u64, amount: u128, funded: bool) -> String {
        self.deposit_from(user, n, amount, funded, SENDER)
    }

    fn deposit_from(&self, user: &str, n: u64, amount: u128, funded: bool, from: &str) -> String {
        let to = if user == "user_1" {
            self.client
        } else {
            self.stranger
        };
        if funded {
            self.src.lock().unwrap().fund_token(to, amount);
        }
        let tx = hash32(0xd000 + n);
        assert!(self
            .db
            .record_erc20_deposit_atomic(
                &NewErc20Deposit {
                    block_number: None,
                    block_hash: None,
                    chain: CHAIN.into(),
                    tx_hash: tx.clone(),
                    log_index: 1,
                    account_id: user.into(),
                    amount: amount.to_string(),
                    token_address: self.token().to_string(),
                    token_symbol: "USDC".into(),
                    from_address: Some(from.into()),
                },
                None,
            )
            .unwrap());
        format!("{tx}:1")
    }

    async fn pass(&self, sweeper: &Sweeper) {
        sweeper.process_deposits_once().await.unwrap();
    }

    fn mine(&self) -> u64 {
        self.src.lock().unwrap().mine()
    }

    /// Enough empty blocks that the last mined block is at the detection height.
    fn bury(&self) {
        self.src.lock().unwrap().advance(OFFSET);
    }

    fn nonce(&self, a: Address) -> u64 {
        self.src.lock().unwrap().nonce_of(a)
    }

    fn status(&self, key: &str) -> String {
        self.db
            .get_erc20_deposit_status(CHAIN, key)
            .unwrap()
            .expect("the deposit exists")
    }

    fn parts(&self, key: &str) -> Vec<crate::db::CctpPart> {
        self.db.cctp_parts_for_deposit(CHAIN, key).unwrap()
    }

    fn open_intent(&self, user: &str) -> Option<crate::db::SweepIntent> {
        self.db.open_sweep_intent(CHAIN, user).unwrap()
    }

    fn intents_in(&self, state: &str) -> Vec<crate::db::SweepIntent> {
        self.db.sweep_intents_in_state(CHAIN, state).unwrap()
    }

    fn detected(&self) -> Vec<String> {
        self.db
            .get_detected_erc20_deposits(CHAIN)
            .unwrap()
            .into_iter()
            .map(|d| d.key)
            .collect()
    }

    fn swept_webhook(&self, key: &str) -> bool {
        self.db
            .get_webhook_delivery(&format!("{CHAIN}:{key}"), "deposit_swept")
            .unwrap()
            .is_some()
    }

    fn allowance(&self, owner: Address, spender: Address) -> U256 {
        self.src.lock().unwrap().token_allowance(owner, spender)
    }

    fn balance(&self, a: Address) -> U256 {
        self.src.lock().unwrap().token_balance(a)
    }

    /// The newest transaction of the open intent.
    fn open_tx(&self, user: &str) -> B256 {
        let intent = self.open_intent(user).expect("an open intent");
        B256::from_str(&intent.txs.last().unwrap().hash).unwrap()
    }

    /// Runs the approval and the burn of the next part to acceptance.
    async fn approve_and_burn(&self, sweeper: &Sweeper) {
        self.pass(sweeper).await; // approval sent
        self.mine();
        self.bury();
        self.pass(sweeper).await; // approval accepted, burn sent
        self.mine();
        self.bury();
        self.pass(sweeper).await; // burn accepted
    }
}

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
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).to_string()
    }
}

// ------------------------------------------------------------ approve and burn

/// REQ-SW-16, REQ-SW-13: an allowance below the part gets an approval intent
/// for the largest amount, then a `depositForBurn` intent with destination
/// caller zero, `max_fee` 0 and finality 2000, its part recorded `burning`
/// with the destination head before signing; each receipt is acted on only at
/// or below the detection height; the accepted burn's part is `burned` with
/// its `MessageSent` message, and the deposit is never reported swept.
#[tokio::test]
async fn req_sw_16_approve_then_burn_each_accepted_at_the_detection_height() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let sweeper = w.burner();

    // Pass 1: no allowance, so an approval of the messenger for the maximum.
    w.pass(&sweeper).await;
    let approval = w.open_intent("user_1").expect("approval intent");
    assert!(approval.group_key.ends_with("|cctp_approve"));
    assert_eq!(approval.keys, vec![key.clone()]);
    assert_eq!(approval.amount, U256::MAX.to_string());
    assert!(w.parts(&key).is_empty(), "an approval has no part");
    w.mine();
    let approval_block = w.src.lock().unwrap().head();

    // Mined, but above the detection height: nothing is acted on or sent.
    for _ in 0..OFFSET - 1 {
        w.pass(&sweeper).await;
        assert_eq!(w.open_intent("user_1").unwrap().id, approval.id);
        w.src.lock().unwrap().advance(1);
    }
    assert_eq!(w.nonce(w.client), 1);
    assert!(w.src.lock().unwrap().head() - approval_block < OFFSET);

    // At the detection height: accepted, and the burn goes out in the same pass.
    w.src.lock().unwrap().advance(1);
    let dest_head = w.dst.lock().unwrap().head();
    w.pass(&sweeper).await;
    assert_eq!(w.intents_in("succeeded").len(), 1);
    assert_eq!(w.allowance(w.client, w.messenger()), U256::MAX);
    let burn = w.open_intent("user_1").expect("burn intent");
    assert!(burn.group_key.ends_with("|cctp_burn"));
    assert_eq!(burn.amount, (5 * USDC).to_string());
    let parts = w.parts(&key);
    assert_eq!(parts.len(), 1);
    let part = &parts[0];
    assert_eq!(
        (part.state, part.burn_intent_id, part.dest_head),
        (PartState::Burning, burn.id, dest_head)
    );
    assert_eq!(part.params.destination, "polygon");
    assert_eq!(part.params.max_fee, "0");
    assert_eq!(part.params.min_finality_threshold, 2000);
    // The route was stored with the first sweep planned (REQ-SW-19).
    assert_eq!(
        w.db.get_deposit_route(CHAIN, &key).unwrap().unwrap().route,
        Route::CctpBurn
    );

    // The burn as sent: every argument.
    let burn_tx = w.open_tx("user_1");
    w.mine();
    let logs = w.src.lock().unwrap().tx_logs(burn_tx).unwrap();
    let ev = logs
        .iter()
        .find_map(|l| l.decode::<ITokenMessengerV2::DepositForBurn>())
        .expect("DepositForBurn");
    assert_eq!(ev.amount, U256::from(5 * USDC));
    assert_eq!(ev.depositor, w.client);
    assert_eq!(ev.mintRecipient, address_to_bytes32(w.recipient));
    assert_eq!(ev.destinationDomain, 7);
    assert!(ev.destinationCaller.is_zero());
    assert_eq!(ev.maxFee, U256::ZERO);
    assert_eq!(ev.minFinalityThreshold, 2000);

    w.pass(&sweeper).await;
    assert_eq!(
        w.parts(&key)[0].state,
        PartState::Burning,
        "above the height"
    );
    w.bury();
    w.pass(&sweeper).await;
    let part = &w.parts(&key)[0];
    assert_eq!(part.state, PartState::Burned);
    let record = part.burn.as_ref().unwrap();
    assert_eq!(record.tx_hash, burn_tx.to_string());
    let sent = w.src.lock().unwrap().messages_sent(burn_tx);
    assert_eq!(
        record.message,
        alloy::primitives::hex::encode_prefixed(&sent[0])
    );
    assert!(w.open_intent("user_1").is_none());
    assert_eq!(w.balance(w.client), U256::ZERO);

    // Nothing more is sent, and the deposit is never swept or reported.
    for _ in 0..3 {
        w.mine();
        w.pass(&sweeper).await;
    }
    assert_eq!(w.nonce(w.client), 2);
    // Amendment 0008 A2: nothing left to burn, its part in flight: `burned`.
    assert_eq!(w.status(&key), "burned");
    assert!(w.detected().is_empty());
    assert!(!w.swept_webhook(&key));
    assert_eq!(w.db.get_review_kind(CHAIN, &key).unwrap(), None);
}

/// REQ-SW-16: the allowance is read on chain; one already set means no approval.
#[tokio::test]
async fn req_sw_16_an_allowance_already_set_needs_no_approval() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let messenger = w.messenger();
    w.src
        .lock()
        .unwrap()
        .set_allowance(w.client, messenger, U256::MAX);
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    let burn = w.open_intent("user_1").expect("burn intent");
    assert!(burn.group_key.ends_with("|cctp_burn"));
    w.mine();
    w.bury();
    w.pass(&sweeper).await;
    assert_eq!(w.parts(&key)[0].state, PartState::Burned);
    assert_eq!(w.nonce(w.client), 1, "a burn, no approval");
}

/// REQ-SW-16: an allowance to another messenger (the one the configuration
/// named before) does not count: the configured messenger is approved.
#[tokio::test]
async fn req_sw_16_a_changed_messenger_is_approved_again() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let old_messenger = Address::repeat_byte(0x0e);
    w.src
        .lock()
        .unwrap()
        .set_allowance(w.client, old_messenger, U256::MAX);
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    let approval = w.open_intent("user_1").expect("approval intent");
    assert!(approval.group_key.ends_with("|cctp_approve"));
    assert_eq!(Address::from_str(&approval.target).unwrap(), w.messenger());
    w.mine();
    w.bury();
    w.pass(&sweeper).await;
    w.mine();
    w.bury();
    w.pass(&sweeper).await;
    assert_eq!(w.parts(&key)[0].state, PartState::Burned);
    assert_eq!(w.allowance(w.client, old_messenger), U256::MAX);
}

/// REQ-SW-15, REQ-SW-16: a deposit above `max` is burned in even parts, one a
/// pass, each part counted as paid in what is left to burn, with one approval
/// and no `balance_shortfall`.
#[tokio::test]
async fn req_sw_16_a_split_deposit_is_burned_in_parts() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 25 * USDC);
    let sweeper = w.burner();
    // The approval, then the first part; its acceptance sends the second.
    w.approve_and_burn(&sweeper).await;
    for _ in 0..2 {
        w.mine();
        w.bury();
        w.pass(&sweeper).await; // a part accepted, the next one sent
    }
    let parts = w.parts(&key);
    let amounts: Vec<u128> = parts.iter().map(|p| p.amount.parse().unwrap()).collect();
    // ceil(remaining / ceil(remaining / max)), planned again after each part.
    assert_eq!(amounts, vec![8_333_334, 8_333_333, 8_333_333]);
    assert_eq!(amounts.iter().sum::<u128>(), 25 * USDC);
    assert!(parts.iter().all(|p| p.state == PartState::Burned));
    assert_eq!(
        parts.iter().map(|p| p.part_index).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert_eq!(w.nonce(w.client), 4, "one approval, three burns");
    assert_eq!(w.balance(w.client), U256::ZERO);
    assert_eq!(w.db.get_review_kind(CHAIN, &key).unwrap(), None);
    // Nothing left to burn: nothing more is sent, and it is not swept.
    for _ in 0..3 {
        w.pass(&sweeper).await;
        w.mine();
    }
    assert_eq!(w.nonce(w.client), 4);
    assert_eq!(w.status(&key), "burned");
    assert!(!w.swept_webhook(&key));
}

// ------------------------------------------------------------ the receipt check

impl World {
    /// A burn of the whole deposit that lands, but whose receipt lacks the
    /// `Transfer` to the minter, run to its verdict. Returns the burn's hash.
    async fn land_a_failing_burn(&self, sweeper: &Sweeper) -> B256 {
        let (messenger, token, minter) = (self.messenger(), self.token(), self.minter());
        self.src
            .lock()
            .unwrap()
            .set_allowance(self.client, messenger, U256::MAX);
        self.pass(sweeper).await;
        let burn_tx = self.open_tx("user_1");
        self.mine();
        assert!(self.src.lock().unwrap().tamper_logs(burn_tx, |logs| {
            logs.retain(|l| {
                !(l.address == token
                    && l.decode::<IErc20::Transfer>()
                        .is_some_and(|t| t.to == minter))
            })
        }));
        self.bury();
        self.pass(sweeper).await;
        burn_tx
    }
}

/// REQ-SW-16, REQ-SW-14, INV-5: a burn whose receipt is a success but lacks the
/// `Transfer` to the minter goes to `sweep_review`. Its funds left the address,
/// so its part is `landed`: committed, counted as paid (the deposit owes 0),
/// never abandoned, and the stored route does not yield. An operator retry is
/// refused while the burn's receipt shows it landed.
#[tokio::test]
async fn inv_5_a_burn_failing_its_check_is_landed_and_the_deposit_owes_nothing() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let sweeper = w.burner();
    let burn_tx = w.land_a_failing_burn(&sweeper).await;
    assert_eq!(
        w.db.get_review_kind(CHAIN, &key).unwrap().as_deref(),
        Some("sweep_review")
    );
    assert_eq!(w.intents_in("review").len(), 1);
    let parts = w.parts(&key);
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].state, PartState::Landed);
    assert_eq!(
        parts[0].burn.as_ref().unwrap().tx_hash,
        burn_tx.to_string(),
        "the part names the burn that landed"
    );
    // Committed: its amount is the deposit's, so nothing is left owed.
    assert!(w.db.cctp_deposit_committed(CHAIN, &key).unwrap());
    let paid: u128 = parts
        .iter()
        .map(|p| p.amount.parse::<u128>().unwrap())
        .sum();
    assert_eq!(paid, 5 * USDC);
    // The stored cctp_burn route does not yield, even to a registration that
    // would route elsewhere now.
    let target = w
        .config("\"hold\"")
        .target_for_token(&w.token().to_string());
    let (route, _) =
        crate::cctp_routes::release_deposit_target(&w.db, CHAIN, &key, &target, STRANGER).unwrap();
    assert_eq!(route, Some(Route::CctpBurn));
    // The healer never abandons it.
    w.pass(&sweeper).await;
    assert_eq!(w.parts(&key)[0].state, PartState::Landed);
    let gate = sweeper
        .settle_landed_before_retry(std::slice::from_ref(&key), false)
        .await
        .unwrap();
    assert!(matches!(gate, RetryGate::Refused(_)), "{gate:?}");
    assert_eq!(w.nonce(w.client), 1);
}

/// INV-5: a deposit whose burn landed is not burned again when it goes back to
/// `detected` by any path (here a direct store write, past the retry gate),
/// even with the token at its address again.
#[tokio::test]
async fn inv_5_a_landed_deposit_flipped_to_detected_is_not_burned_again() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let sweeper = w.burner();
    w.land_a_failing_burn(&sweeper).await;
    w.db.release_review_deposits_for_keys(CHAIN, std::slice::from_ref(&key), false)
        .unwrap();
    assert_eq!(w.detected(), vec![key.clone()]);
    // Enough at the address for the whole amount: only what is owed stops it.
    w.src.lock().unwrap().fund_token(w.client, 5 * USDC);
    for _ in 0..4 {
        w.pass(&sweeper).await;
        w.mine();
        w.bury();
    }
    assert_eq!(w.nonce(w.client), 1, "no second burn");
    assert_eq!(w.parts(&key).len(), 1);
    assert_eq!(w.parts(&key)[0].state, PartState::Landed);
    assert_eq!(w.db.get_review_kind(CHAIN, &key).unwrap(), None);
    assert!(!w.swept_webhook(&key));
}

/// REQ-SW-16: the check itself, field by field, over a real burn's receipt.
#[tokio::test]
async fn req_sw_16_the_burn_check_matches_every_argument_and_the_transfer() {
    use super::sweeper::cctp_leg_for_tests::{evaluate, Expect};
    let w = World::new().await;
    let (token, messenger, minter) = (w.token(), w.messenger(), w.minter());
    let (transmitter, dest_messenger) = {
        let (s, d) = (w.src.lock().unwrap(), w.dst.lock().unwrap());
        (s.dep.transmitter, address_to_bytes32(d.dep.messenger))
    };
    let burn_tx = {
        let mut s = w.src.lock().unwrap();
        s.fund_token(w.client, 5 * USDC);
        s.set_allowance(w.client, messenger, U256::MAX);
        let h = s.inject(
            w.client,
            messenger,
            alloy::sol_types::SolCall::abi_encode(&ITokenMessengerV2::depositForBurnCall {
                amount: U256::from(5 * USDC),
                destinationDomain: 7,
                mintRecipient: address_to_bytes32(w.recipient),
                burnToken: token,
                destinationCaller: B256::ZERO,
                maxFee: U256::ZERO,
                minFinalityThreshold: 2000,
            }),
        );
        s.mine();
        h
    };
    let want = Expect {
        token,
        messenger,
        depositor: w.client,
        amount: U256::from(5 * USDC),
        mint_recipient: address_to_bytes32(w.recipient),
        source_domain: 6,
        destination_domain: 7,
        destination_messenger: dest_messenger,
        max_fee: U256::ZERO,
        min_finality_threshold: 2000,
        minter,
        source_transmitter: transmitter,
    };
    let receipt = |w: &World| -> TransactionReceipt {
        serde_json::from_value(w.src.lock().unwrap().receipt_json(burn_tx)).unwrap()
    };
    assert_eq!(evaluate(&receipt(&w), &want), Ok(()));

    // Each expectation that differs from what ran is named.
    let cases: Vec<(&str, Expect)> = vec![
        (
            "amount",
            Expect {
                amount: U256::from(4 * USDC),
                ..want.clone()
            },
        ),
        (
            "depositor",
            Expect {
                depositor: w.stranger,
                ..want.clone()
            },
        ),
        (
            "mintRecipient",
            Expect {
                mint_recipient: B256::repeat_byte(1),
                ..want.clone()
            },
        ),
        (
            "destinationDomain",
            Expect {
                destination_domain: 8,
                ..want.clone()
            },
        ),
        (
            "destinationTokenMessenger",
            Expect {
                destination_messenger: B256::repeat_byte(2),
                ..want.clone()
            },
        ),
        (
            "maxFee",
            Expect {
                max_fee: U256::from(1u8),
                ..want.clone()
            },
        ),
        (
            "minFinalityThreshold",
            Expect {
                min_finality_threshold: 1000,
                ..want.clone()
            },
        ),
        (
            "DepositForBurn logs",
            Expect {
                messenger: Address::repeat_byte(3),
                ..want.clone()
            },
        ),
        (
            "no Transfer",
            Expect {
                minter: Address::repeat_byte(4),
                ..want.clone()
            },
        ),
        (
            "MessageSent logs",
            Expect {
                source_transmitter: Address::repeat_byte(5),
                ..want.clone()
            },
        ),
        (
            "sourceDomain",
            Expect {
                source_domain: 5,
                ..want.clone()
            },
        ),
    ];
    for (named, expect) in cases {
        let why = evaluate(&receipt(&w), &expect).unwrap_err();
        assert!(why.contains(named), "{named}: {why}");
    }

    // A second DepositForBurn in the receipt is not this burn's alone.
    let original = w.src.lock().unwrap().tx_logs(burn_tx).unwrap();
    w.src.lock().unwrap().tamper_logs(burn_tx, |logs| {
        let dup: RawLog = logs
            .iter()
            .find(|l| l.topics[0] == ITokenMessengerV2::DepositForBurn::SIGNATURE_HASH)
            .unwrap()
            .clone();
        logs.push(dup);
    });
    assert!(evaluate(&receipt(&w), &want)
        .unwrap_err()
        .contains("2 DepositForBurn"));
    w.src
        .lock()
        .unwrap()
        .tamper_logs(burn_tx, |logs| *logs = original);
    assert_eq!(evaluate(&receipt(&w), &want), Ok(()));
}

// ------------------------------------------------------------ reorganisations

/// REQ-SW-16, REQ-SW-13: a burn a reorganisation removes is broadcast again,
/// the same signed bytes at the same nonce, and accepted once buried.
#[tokio::test]
async fn req_sw_16_a_burn_removed_by_a_reorg_is_rebroadcast() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let messenger = w.messenger();
    w.src
        .lock()
        .unwrap()
        .set_allowance(w.client, messenger, U256::MAX);
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    let burn_tx = w.open_tx("user_1");
    w.mine();
    w.pass(&sweeper).await; // mined above the height: waits
    w.src.lock().unwrap().reorg(1, ReorgMode::Drop);
    assert!(!w.src.lock().unwrap().is_mined(burn_tx));
    w.pass(&sweeper).await; // no receipt, nonce free: the same bytes again
    let intent = w.open_intent("user_1").unwrap();
    assert_eq!(intent.txs.len(), 1, "rebroadcast, not re-signed");
    w.mine();
    assert!(w.src.lock().unwrap().is_mined(burn_tx));
    w.bury();
    w.pass(&sweeper).await;
    let parts = w.parts(&key);
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].state, PartState::Burned);
    assert_eq!(parts[0].burn.as_ref().unwrap().tx_hash, burn_tx.to_string());
}

/// REQ-SW-16: a reverted receipt above the detection height is not acted on,
/// so a reorganisation that turns it into a success yields one accepted burn,
/// never a second burn of the same part.
#[tokio::test]
async fn req_sw_16_a_revert_a_reorg_turns_into_a_success_is_accepted_once() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let messenger = w.messenger();
    w.src
        .lock()
        .unwrap()
        .set_allowance(w.client, messenger, U256::MAX);
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    let burn_tx = w.open_tx("user_1");
    w.src.lock().unwrap().burn_reverts = true;
    w.mine();
    assert_eq!(w.src.lock().unwrap().tx_success(burn_tx), Some(false));
    w.pass(&sweeper).await;
    w.pass(&sweeper).await;
    assert_eq!(w.parts(&key)[0].state, PartState::Burning);
    assert_eq!(w.db.get_sweep_failure_count(CHAIN, &key).unwrap(), 0);

    {
        let mut s = w.src.lock().unwrap();
        s.burn_reverts = false;
        s.reorg(1, ReorgMode::Requeue);
        s.mine();
        assert_eq!(s.tx_success(burn_tx), Some(true));
    }
    w.bury();
    w.pass(&sweeper).await;
    let parts = w.parts(&key);
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].state, PartState::Burned);
    assert_eq!(w.db.get_sweep_failure_count(CHAIN, &key).unwrap(), 0);
    w.pass(&sweeper).await;
    assert_eq!(w.nonce(w.client), 1, "one burn");
}

/// REQ-SW-16, REQ-SW-4: a revert at the detection height fails the intent,
/// abandons the part and counts toward the deposit's failures; the next pass
/// burns again at the same part index.
#[tokio::test]
async fn req_sw_16_a_buried_revert_abandons_the_part_and_counts() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let messenger = w.messenger();
    w.src
        .lock()
        .unwrap()
        .set_allowance(w.client, messenger, U256::MAX);
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    w.src.lock().unwrap().burn_reverts = true;
    w.mine();
    w.bury();
    w.src.lock().unwrap().burn_reverts = false;
    w.pass(&sweeper).await; // the revert is acted on; a new burn goes out
    assert_eq!(w.db.get_sweep_failure_count(CHAIN, &key).unwrap(), 1);
    assert_eq!(w.intents_in("failed").len(), 1);
    let parts = w.parts(&key);
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].state, PartState::Abandoned);
    assert_eq!(
        (parts[1].state, parts[1].part_index),
        (PartState::Burning, 0)
    );
    w.mine();
    w.bury();
    w.pass(&sweeper).await;
    assert_eq!(w.parts(&key)[1].state, PartState::Burned);
}

/// REQ-SW-13: a process that dies after the burn intent and its part are
/// written, before signing, leaves nothing on chain: the intent is dropped and
/// its part abandoned, and the burn is planned again.
#[tokio::test]
async fn req_sw_16_a_crash_before_signing_drops_the_intent_and_abandons_the_part() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let messenger = w.messenger();
    w.src
        .lock()
        .unwrap()
        .set_allowance(w.client, messenger, U256::MAX);
    let sweeper = w.burner();
    sweeper.set_crash(Some(crate::sweeper::CrashPoint::AfterIntentCreated));
    assert!(sweeper.process_deposits_once().await.is_err());
    assert_eq!(w.parts(&key)[0].state, PartState::Burning);
    w.pass(&sweeper).await;
    assert_eq!(w.intents_in("dropped").len(), 1);
    let parts = w.parts(&key);
    assert_eq!(parts[0].state, PartState::Abandoned);
    assert_eq!(parts[1].state, PartState::Burning);
    w.mine();
    w.bury();
    w.pass(&sweeper).await;
    assert_eq!(w.parts(&key)[1].state, PartState::Burned);
    assert_eq!(w.nonce(w.client), 1);
}

// ------------------------------------------------------------ the pre-burn reads

/// REQ-SW-16, REQ-OB-4: a minimum fee above `max_fee` stops burns and raises
/// `cctp_config` once; nothing is sent and no route is stored. When the reads
/// agree again, burns resume.
#[tokio::test]
async fn req_sw_16_a_failing_pre_burn_check_raises_cctp_config_and_burns_nothing() {
    let logs = LogBuf::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .finish(),
    );
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let token = w.token().to_string();
    w.src.lock().unwrap().min_fee = U256::from(1u8);
    let sweeper = w.burner();
    for _ in 0..3 {
        w.pass(&sweeper).await;
    }
    assert!(w.open_intent("user_1").is_none());
    assert_eq!(w.nonce(w.client), 0);
    assert!(w.db.get_deposit_route(CHAIN, &key).unwrap().is_none());
    let detail = sweeper.cctp_config_raised(&token).expect("cctp_config");
    assert!(detail.contains("minimum fee"), "{detail}");
    let text = logs.text();
    assert_eq!(
        text.matches("EVMHOT_ALERT kind=cctp_config network=base")
            .count(),
        1,
        "raised once for the spell: {text}"
    );

    w.src.lock().unwrap().min_fee = U256::ZERO;
    w.pass(&sweeper).await;
    assert!(sweeper.cctp_config_raised(&token).is_none());
    assert!(w.open_intent("user_1").is_some(), "burns resume");
}

/// REQ-SW-16: each mismatch the pre-burn reads can show stops burns.
#[tokio::test]
async fn req_sw_16_pre_burn_mismatches_each_stop_burns() {
    type Break = fn(&World);
    let cases: Vec<(&str, Break)> = vec![
        ("burn limit", |w| {
            let t = w.token();
            w.src.lock().unwrap().set_burn_limit(t, U256::from(USDC));
        }),
        ("destination_token", |w| {
            let t = w.token();
            w.dst
                .lock()
                .unwrap()
                .set_remote_token(6, t, Address::repeat_byte(0x77));
        }),
        ("remote messenger", |w| {
            w.src.lock().unwrap().set_remote_messenger(7, Address::ZERO);
        }),
    ];
    for (name, break_it) in cases {
        let w = World::new().await;
        w.deposit("user_1", 1, 5 * USDC);
        break_it(&w);
        let sweeper = w.burner();
        w.pass(&sweeper).await;
        assert!(w.open_intent("user_1").is_none(), "{name}");
        assert!(
            sweeper.cctp_config_raised(&w.token().to_string()).is_some(),
            "{name}"
        );
    }
}

/// REQ-SW-16: a messenger without a fee switch reverts the fee read; that is a
/// zero fee, and burns go ahead.
#[tokio::test]
async fn req_sw_16_a_reverting_fee_read_is_a_zero_fee() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    w.src.lock().unwrap().min_fee_reverts = true;
    let sweeper = w.burner();
    w.approve_and_burn(&sweeper).await;
    assert_eq!(w.parts(&key)[0].state, PartState::Burned);
    assert!(sweeper.cctp_config_raised(&w.token().to_string()).is_none());
}

/// REQ-SW-16: a read that fails in transport means no burn this pass, and no
/// `cctp_config`; the next pass reads again.
#[tokio::test]
async fn req_sw_16_a_transport_error_skips_the_pass_without_cctp_config() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let sweeper = w.burner();
    w.dst_endpoint.lock().unwrap().fail_all = Some((-32603, "upstream unavailable".into()));
    for _ in 0..2 {
        w.pass(&sweeper).await;
    }
    assert!(w.open_intent("user_1").is_none());
    assert_eq!(w.nonce(w.client), 0);
    assert!(sweeper.cctp_config_raised(&w.token().to_string()).is_none());
    assert_eq!(w.db.get_sweep_failure_count(CHAIN, &key).unwrap(), 0);
    w.dst_endpoint.lock().unwrap().fail_all = None;
    w.pass(&sweeper).await;
    assert!(w.open_intent("user_1").is_some());
}

// ------------------------------------------------------------ routes

/// REQ-SW-19: a registration outside the clients goes to `others`. Held under
/// `others = "hold"`, with no route stored; swept to an `others` transfer
/// table, with the `others` route stored and `deposit_swept` sent.
#[tokio::test]
async fn req_sw_19_a_registration_outside_the_clients_goes_to_others() {
    // Held.
    let w = World::new().await;
    let key = w.deposit("user_2", 1, 5 * USDC);
    let sweeper = w.burner();
    for _ in 0..3 {
        w.pass(&sweeper).await;
        w.mine();
    }
    assert_eq!(w.nonce(w.stranger), 0);
    assert!(w.db.get_deposit_route(CHAIN, &key).unwrap().is_none());
    assert_eq!(w.detected(), vec![key.clone()]);

    // A transfer table.
    let w = World::new().await;
    let key = w.deposit("user_2", 1, 5 * USDC);
    let sweeper = w.sweeper(w.config(&format!(
        "{{ kind = \"transfer\", address = \"{OTHERS_TARGET}\" }}"
    )));
    w.pass(&sweeper).await;
    let intent = w.open_intent("user_2").expect("a transfer");
    assert!(!intent.group_key.contains("cctp"));
    assert_eq!(intent.target.to_lowercase(), OTHERS_TARGET);
    assert_eq!(
        w.db.get_deposit_route(CHAIN, &key).unwrap().unwrap().route,
        Route::Others
    );
    w.mine();
    w.pass(&sweeper).await; // the transfer's receipt
    w.pass(&sweeper).await; // settled
    assert!(w.detected().is_empty());
    assert!(w.swept_webhook(&key));
    assert_eq!(
        w.balance(Address::from_str(OTHERS_TARGET).unwrap()),
        U256::from(5 * USDC)
    );
    assert!(w.parts(&key).is_empty());
}

/// REQ-SW-6, REQ-SW-19: releasing a hold sends each held deposit to its own
/// route: the client's deposit is burned, another registration's stays held.
#[tokio::test]
async fn req_sw_6_a_hold_release_goes_to_each_deposits_route() {
    let w = World::new().await;
    let client_key = w.deposit("user_1", 1, 5 * USDC);
    let stranger_key = w.deposit("user_2", 2, 5 * USDC);
    let mut held = w.config("\"hold\"");
    for target in held.token_targets.values_mut() {
        *target = target.cctp.as_ref().unwrap().others.as_ref().clone();
    }
    let holding = w.sweeper(held);
    for _ in 0..3 {
        w.pass(&holding).await;
    }
    assert_eq!((w.nonce(w.client), w.nonce(w.stranger)), (0, 0));
    assert!(w
        .db
        .get_deposit_route(CHAIN, &client_key)
        .unwrap()
        .is_none());

    let sweeper = w.burner();
    w.approve_and_burn(&sweeper).await;
    assert_eq!(w.parts(&client_key)[0].state, PartState::Burned);
    assert_eq!(w.nonce(w.stranger), 0);
    assert!(w
        .db
        .get_deposit_route(CHAIN, &stranger_key)
        .unwrap()
        .is_none());
    assert!(w.detected().contains(&stranger_key));
}

// ------------------------------------------------------------ INV-5

/// INV-5: a burned deposit is never burned again, swept or reported, under the
/// cctp_burn target or under a configuration that would route it elsewhere.
#[tokio::test]
async fn inv_5_a_deposit_with_a_part_is_never_burned_twice_or_swept() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let sweeper = w.burner();
    w.approve_and_burn(&sweeper).await;
    assert_eq!(w.parts(&key)[0].state, PartState::Burned);
    // More of the token arrives at the address outside any deposit.
    w.src.lock().unwrap().fund_token(w.client, 5 * USDC);
    for _ in 0..4 {
        w.pass(&sweeper).await;
        w.mine();
        w.bury();
    }
    assert_eq!(w.nonce(w.client), 2);
    assert_eq!(w.parts(&key).len(), 1);
    assert_eq!(w.status(&key), "burned");

    // A configuration that drops the target (refused at load, REQ-SW-19) would
    // route the deposit to a plain transfer: it is still not planned.
    let mut moved = w.config("\"hold\"");
    for target in moved.token_targets.values_mut() {
        target.kind = crate::config::TargetKind::Transfer;
        target.address = Some(OTHERS_TARGET.to_string());
        target.cctp = None;
    }
    let elsewhere = w.sweeper(moved);
    for _ in 0..3 {
        w.pass(&elsewhere).await;
        w.mine();
    }
    assert_eq!(w.nonce(w.client), 2);
    assert_eq!(w.status(&key), "burned");
    assert!(!w.swept_webhook(&key));
}

/// REQ-SW-19: detection logs each deposit's route, naming the registration's
/// client form, so one that misses the list is visible.
#[tokio::test]
async fn req_sw_19_detection_logs_each_deposits_route() {
    let w = World::new().await;
    let target = w
        .config("\"hold\"")
        .target_for_token(&w.token().to_string());
    let served = crate::cctp_routes::route_log_line(&target, CLIENT).unwrap();
    assert!(served.starts_with("route cctp_burn to polygon"), "{served}");
    let other = crate::cctp_routes::route_log_line(&target, STRANGER).unwrap();
    assert!(other.starts_with("route others (hold)"), "{other}");
    assert!(other.contains("/hooks/third"), "{other}");
}

// ------------------------------------------------------------ failed deposits

/// REQ-SW-4, REQ-SW-16: five burns that revert at the detection height fail
/// the deposit; each burn's part was abandoned as its intent failed, so the
/// failed deposit holds no committed part.
#[tokio::test]
async fn req_sw_4_a_deposit_failed_by_reverted_burns_keeps_no_committed_part() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let messenger = w.messenger();
    w.src
        .lock()
        .unwrap()
        .set_allowance(w.client, messenger, U256::MAX);
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    for _ in 0..5 {
        w.src.lock().unwrap().burn_reverts = true;
        w.mine();
        w.bury();
        w.src.lock().unwrap().burn_reverts = false;
        w.pass(&sweeper).await; // the revert is acted on (and, until the fifth, a new burn sent)
    }
    assert_eq!(w.db.get_sweep_failure_count(CHAIN, &key).unwrap(), 5);
    assert!(w.detected().is_empty(), "the deposit failed");
    assert!(w.open_intent("user_1").is_none());
    let parts = w.parts(&key);
    assert_eq!(parts.len(), 5);
    assert!(parts.iter().all(|p| p.state == PartState::Abandoned));
    assert!(!w.db.cctp_deposit_committed(CHAIN, &key).unwrap());
}

/// A deposit that fails while a part is still `burning` under an intent that
/// already ended without a burn (a process stopped between the two writes)
/// has that part abandoned with it.
#[tokio::test]
async fn req_sw_16_a_failed_deposit_abandons_a_part_left_burning_by_a_crash() {
    use crate::db::{CctpParams, NewCctpPart, NewSweepIntent};
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let token = w.token().to_string();
    let new_part = |intent: i64, index: u64| NewCctpPart {
        chain: CHAIN.into(),
        deposit_key: key.clone(),
        part_index: index,
        amount: USDC.to_string(),
        burn_intent_id: intent,
        dest_head: 100,
        params: CctpParams {
            token_messenger: w.messenger().to_string(),
            message_transmitter: "0x03".into(),
            destination: "polygon".into(),
            destination_token: "0x04".into(),
            mint_recipient: w.recipient.to_string(),
            source_domain: 6,
            destination_domain: 7,
            attestation_url: "https://attestation.example.invalid".into(),
            min_finality_threshold: 2000,
            max_fee: "0".into(),
        },
    };
    let intent = |w: &World| {
        w.db.create_sweep_intent(&NewSweepIntent {
            chain: CHAIN.into(),
            account_id: "user_1".into(),
            address: w.client.to_string().to_lowercase(),
            token_address: token.clone(),
            group_key: format!("user_1|{}|cctp_burn", token.to_lowercase()),
            keys: vec![key.clone()],
            part_index: 0,
            amount: USDC.to_string(),
            target: w.messenger().to_string(),
        })
        .unwrap()
    };
    let ended = intent(&w);
    let stale = w.db.create_cctp_part(&new_part(ended, 0)).unwrap();
    w.db.finish_sweep_intent(ended, "failed").unwrap();

    // The token is no longer admitted: the deposit fails (REQ-SW-8's path).
    let mut chain = w.config("\"hold\"");
    chain.allowed_token_addresses = ["0x00000000000000000000000000000000000c0de9".to_string()]
        .into_iter()
        .collect();
    w.pass(&w.sweeper(chain)).await;
    assert!(w.detected().is_empty());
    assert_eq!(
        w.db.get_cctp_part(stale).unwrap().unwrap().state,
        PartState::Abandoned
    );
}

// ------------------------------------------------------------ crash windows

/// REQ-SW-13, REQ-SW-16: a reverted burn's part is abandoned before its intent
/// ends; a process that stops between the two writes finds the intent open,
/// applies the same receipt again, and goes on.
#[tokio::test]
async fn req_sw_16_a_stop_after_abandoning_a_reverted_burn_is_applied_again() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let messenger = w.messenger();
    w.src
        .lock()
        .unwrap()
        .set_allowance(w.client, messenger, U256::MAX);
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    w.src.lock().unwrap().burn_reverts = true;
    w.mine();
    w.bury();
    w.src.lock().unwrap().burn_reverts = false;
    sweeper.set_crash(Some(crate::sweeper::CrashPoint::PartAbandonedIntentOpen));
    assert!(sweeper.process_deposits_once().await.is_err());
    assert_eq!(w.parts(&key)[0].state, PartState::Abandoned);
    assert!(
        w.open_intent("user_1").is_some(),
        "the intent is still open"
    );

    w.pass(&sweeper).await;
    assert_eq!(w.intents_in("failed").len(), 1);
    assert_eq!(w.db.get_sweep_failure_count(CHAIN, &key).unwrap(), 1);
    let parts = w.parts(&key);
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[1].state, PartState::Burning, "burned again");
    w.mine();
    w.bury();
    w.pass(&sweeper).await;
    assert_eq!(w.parts(&key)[1].state, PartState::Burned);
}

/// A part left `burning` under an intent that already ended without a burn
/// (the other order of the two writes, as an older process could leave it) is
/// healed on the next pass: abandoned, and the deposit burned again, instead
/// of the deposit going idle with nothing owed.
#[tokio::test]
async fn req_sw_16_a_part_left_burning_under_an_ended_intent_is_healed_next_pass() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let messenger = w.messenger();
    w.src
        .lock()
        .unwrap()
        .set_allowance(w.client, messenger, U256::MAX);
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    let intent = w.open_intent("user_1").unwrap();
    w.src.lock().unwrap().burn_reverts = true;
    w.mine();
    w.bury();
    w.src.lock().unwrap().burn_reverts = false;
    // The intent ended (failed), and the process stopped before the part moved.
    w.db.finish_sweep_intent(intent.id, "failed").unwrap();
    assert_eq!(w.parts(&key)[0].state, PartState::Burning);

    w.pass(&sweeper).await;
    let parts = w.parts(&key);
    assert_eq!(parts[0].state, PartState::Abandoned);
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[1].state, PartState::Burning);
    w.mine();
    w.bury();
    w.pass(&sweeper).await;
    assert_eq!(w.parts(&key)[1].state, PartState::Burned);
    assert_eq!(w.nonce(w.client), 2);
}

// ------------------------------------------------------------ the retry gate

/// REQ-SW-16: an operator retry is refused while a burn's receipt is above the
/// detection height, a revert included (a reorganisation can turn it into a
/// success); once buried, a revert moved nothing and the retry is clear.
#[tokio::test]
async fn req_sw_16_the_retry_gate_refuses_a_burn_above_the_detection_height() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let messenger = w.messenger();
    w.src
        .lock()
        .unwrap()
        .set_allowance(w.client, messenger, U256::MAX);
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    let intent = w.open_intent("user_1").unwrap();
    w.src.lock().unwrap().burn_reverts = true;
    w.mine();
    // The intent is under review (as after a nonce-used verdict).
    w.db.move_sweep_intent(intent.id, "pending", "review")
        .unwrap();
    let gate = sweeper
        .settle_landed_before_retry(std::slice::from_ref(&key), false)
        .await
        .unwrap();
    match gate {
        RetryGate::Refused(why) => assert!(why.contains("detection height"), "{why}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    w.bury();
    let gate = sweeper
        .settle_landed_before_retry(std::slice::from_ref(&key), false)
        .await
        .unwrap();
    assert_eq!(gate, RetryGate::Clear);
}

// ------------------------------------------------------------ approvals

/// REQ-SW-16: approvals that are accepted but leave the allowance short are
/// not sent forever: after two, the deposit goes to `sweep_review`.
#[tokio::test]
async fn req_sw_16_approvals_that_leave_the_allowance_short_stop_after_two() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    w.src.lock().unwrap().approve_noop = true;
    let sweeper = w.burner();
    w.pass(&sweeper).await; // the first approval
    for _ in 0..2 {
        w.mine();
        w.bury();
        w.pass(&sweeper).await; // accepted, allowance still short
    }
    assert_eq!(w.intents_in("succeeded").len(), 2);
    assert_eq!(w.nonce(w.client), 2);
    assert!(w.open_intent("user_1").is_none());
    assert_eq!(
        w.db.get_review_kind(CHAIN, &key).unwrap().as_deref(),
        Some("sweep_review")
    );
    for _ in 0..3 {
        w.pass(&sweeper).await;
        w.mine();
    }
    assert_eq!(w.nonce(w.client), 2, "no third approval");
    assert!(w.parts(&key).is_empty());
}

// ------------------------------------------------------------ parts as paid (T-005-05)

/// INV-5, REQ-SW-3: a deposit with a cctp_burn part, under a configuration
/// that routes its token to a plain whole-balance target (refused at load), is
/// kept out of every transfer path by the sweeper's part guard: never swept,
/// and never settled by the zero-balance rule however long its address is
/// empty. (The zero-balance rule's own part check sits behind that guard, as
/// defence in depth.)
#[tokio::test]
async fn inv_5_the_part_guard_keeps_a_deposit_with_a_part_off_transfer_paths() {
    use crate::db::{CctpParams, NewCctpPart, NewSweepIntent};
    let w = World::new().await;
    // A deposit whose tokens left in a burn: the address holds none of them.
    let key = w.deposit_funded("user_1", 1, 5 * USDC, false);
    let token = w.token().to_string();
    // A part is only ever made after its deposit's route is stored.
    w.db.fix_deposit_route(
        CHAIN,
        &key,
        &token,
        &crate::db::DepositRoute::cctp_burn("{}"),
    )
    .unwrap();
    let intent =
        w.db.create_sweep_intent(&NewSweepIntent {
            chain: CHAIN.into(),
            account_id: "user_1".into(),
            address: w.client.to_string().to_lowercase(),
            token_address: token.clone(),
            group_key: format!("user_1|{}|cctp_burn", token.to_lowercase()),
            keys: vec![key.clone()],
            part_index: 0,
            amount: (2 * USDC).to_string(),
            target: w.messenger().to_string(),
        })
        .unwrap();
    w.db.finish_sweep_intent(intent, "succeeded").unwrap();
    let part =
        w.db.create_cctp_part(&NewCctpPart {
            chain: CHAIN.into(),
            deposit_key: key.clone(),
            part_index: 0,
            amount: (2 * USDC).to_string(),
            burn_intent_id: intent,
            dest_head: 100,
            params: CctpParams {
                token_messenger: w.messenger().to_string(),
                message_transmitter: "0x03".into(),
                destination: "polygon".into(),
                destination_token: "0x04".into(),
                mint_recipient: w.recipient.to_string(),
                source_domain: 6,
                destination_domain: 7,
                attestation_url: "https://attestation.example.invalid".into(),
                min_finality_threshold: 2000,
                max_fee: "0".into(),
            },
        })
        .unwrap();
    assert!(w
        .db
        .mark_cctp_part_burned(
            part,
            &crate::db::BurnRecord {
                tx_hash: hash32(0xb0),
                block_number: 101,
                block_hash: hash32(0xb1),
                accepted_at: 1,
                message: "0x".into(),
            }
        )
        .unwrap());

    // The token on a plain whole-balance target (a configuration REQ-SW-19
    // refuses at load while the part is in flight).
    let mut plain = w.config("\"hold\"");
    for target in plain.token_targets.values_mut() {
        target.kind = crate::config::TargetKind::Transfer;
        target.address = Some(OTHERS_TARGET.to_string());
        target.cctp = None;
        target.per_transfer = false;
        target.min = None;
        target.max = None;
    }
    let sweeper = w.sweeper(plain);
    for _ in 0..12 {
        w.pass(&sweeper).await;
    }
    assert_eq!(w.status(&key), "detected", "not settled without a sweep");
    assert!(!w.swept_webhook(&key));
    assert_eq!(w.nonce(w.client), 0);
    // The token can have parts (the store holds one), so the guard read them.
    assert!(sweeper.parts_reads() > 0);
}

/// Operators see burned deposits: the queue counts them.
#[tokio::test]
async fn a_burned_deposit_is_counted_in_the_queue() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    w.approve_and_burn(&w.burner()).await;
    assert_eq!(w.status(&key), "burned");
    let counts = w.db.deposit_queue_counts(CHAIN).unwrap();
    assert_eq!((counts.erc20_burned, counts.erc20_detected), (1, 0));
    assert!(counts.has_pending());
}

/// REQ-SW-6, REQ-SW-19: a burned deposit leaves the plan, so a whole-balance
/// `others` sweep of the same token at that address runs (an `others` route
/// stored before the address's registration became a client).
#[tokio::test]
async fn req_sw_19_a_whole_balance_others_sweep_runs_beside_a_burned_deposit() {
    let w = World::new().await;
    let burned = w.deposit("user_1", 1, 5 * USDC);
    w.approve_and_burn(&w.burner()).await;
    assert_eq!(w.status(&burned), "burned");

    let other = w.deposit("user_1", 2, 3 * USDC);
    w.db.fix_deposit_route(
        CHAIN,
        &other,
        &w.token().to_string(),
        &crate::db::DepositRoute::others(),
    )
    .unwrap();
    let sweeper = w.sweeper(w.config(&format!(
        "{{ kind = \"transfer\", address = \"{OTHERS_TARGET}\" }}"
    )));
    w.pass(&sweeper).await;
    let intent = w.open_intent("user_1").expect("the others sweep");
    assert!(!intent.group_key.contains("cctp"));
    assert_eq!(intent.amount, (3 * USDC).to_string(), "the whole balance");
    w.mine();
    w.pass(&sweeper).await;
    w.pass(&sweeper).await;
    assert_eq!(w.status(&other), "swept");
    assert!(w.swept_webhook(&other));
    assert_eq!(w.status(&burned), "burned");
    assert!(!w.swept_webhook(&burned));
}

/// REQ-SW-14: a deposit waiting for a person on the pair is reserved only for
/// what it is still owed, its burned part counted as paid; another deposit of
/// the pair is burned with no `balance_shortfall`.
#[tokio::test]
async fn req_sw_14_a_deposit_in_review_is_reserved_only_for_what_it_still_owes() {
    let w = World::new().await;
    let split = w.deposit("user_1", 1, 25 * USDC);
    let messenger = w.messenger();
    w.src
        .lock()
        .unwrap()
        .set_allowance(w.client, messenger, U256::MAX);
    let sweeper = w.burner();
    w.pass(&sweeper).await; // its first part
    w.mine();
    w.bury();
    // It goes to a person before the part is accepted; another deposit arrives.
    w.db.mark_erc20_deposits_needs_review_for_keys(
        CHAIN,
        std::slice::from_ref(&split),
        "sweep_review",
    )
    .unwrap();
    let fresh = w.deposit("user_1", 2, 5 * USDC);
    w.pass(&sweeper).await; // the part accepted; then the fresh deposit planned
    assert_eq!(w.parts(&split)[0].state, PartState::Burned);
    // Balance: 25 - 8.333334 + 5. Reserved for the split one: 16.666666, not 25.
    assert_eq!(w.db.get_review_kind(CHAIN, &fresh).unwrap(), None);
    let intent = w.open_intent("user_1").expect("the fresh deposit's burn");
    assert_eq!(intent.keys, vec![fresh.clone()]);
    w.mine();
    w.bury();
    w.pass(&sweeper).await;
    assert_eq!(w.status(&fresh), "burned");
    assert_eq!(w.status(&split), "needs_review");
    assert_eq!(
        w.parts(&split).len(),
        1,
        "the reviewed deposit is not burned on"
    );
}

// ------------------------------------------------------------ the sender check

use crate::db::SenderVerdict;
use crate::fake_cctp::designator_7702;

impl World {
    fn set_sender_code(&self, endpoint: &SharedEndpoint, code: alloy::primitives::Bytes) {
        endpoint
            .lock()
            .unwrap()
            .code
            .insert(Address::from_str(SENDER).unwrap(), code);
    }

    fn sender_verdict(&self, key: &str) -> Option<SenderVerdict> {
        self.db.get_sender_verdict(CHAIN, key).unwrap()
    }
}

/// REQ-SW-17: a sender with no code on both endpoints burns, and the verdict
/// is stored with the deposit.
#[tokio::test]
async fn req_sw_17_a_sender_with_no_code_burns() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    assert_eq!(w.sender_verdict(&key), Some(SenderVerdict::Empty));
    assert!(w.open_intent("user_1").is_some(), "the approval is sent");
    assert_eq!(w.db.get_review_kind(CHAIN, &key).unwrap(), None);
    assert_eq!(sweeper.code_reads(), 2);
}

/// REQ-SW-17: an EIP-7702 delegation designator on both endpoints passes.
#[tokio::test]
async fn req_sw_17_a_7702_delegation_burns() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let delegate = designator_7702(Address::repeat_byte(0x77));
    w.set_sender_code(&w.sender_a, delegate.clone());
    w.set_sender_code(&w.sender_b, delegate);
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    assert_eq!(w.sender_verdict(&key), Some(SenderVerdict::Delegation));
    assert!(w.open_intent("user_1").is_some());
    assert_eq!(w.db.get_review_kind(CHAIN, &key).unwrap(), None);
}

/// The designator is exact: the prefix with another length is a contract.
#[test]
fn req_sw_17_only_the_exact_designator_is_a_delegation() {
    use super::sweeper::cctp_leg_for_tests::classify_sender_code as c;
    assert_eq!(c(&[]), SenderVerdict::Empty);
    let mut d = vec![0xef, 0x01, 0x00];
    d.extend([7u8; 20]);
    assert_eq!(c(&d), SenderVerdict::Delegation);
    d.push(0);
    assert_eq!(c(&d), SenderVerdict::Contract);
    d.truncate(22);
    assert_eq!(c(&d), SenderVerdict::Contract);
    let mut other = vec![0xef, 0x01, 0x01];
    other.extend([7u8; 20]);
    assert_eq!(c(&other), SenderVerdict::Contract);
    assert_eq!(c(&[0x60, 0x80]), SenderVerdict::Contract);
}

/// REQ-SW-17, REQ-OB-4: a contract sender raises `contract_sender`, the deposit
/// goes to review, nothing is sent; a release later is held again by the
/// stored verdict without a read.
#[tokio::test]
async fn req_sw_17_a_contract_sender_is_held_for_review() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    let code = alloy::primitives::Bytes::from(vec![0x60, 0x80, 0x60, 0x40]);
    w.set_sender_code(&w.sender_a, code.clone());
    w.set_sender_code(&w.sender_b, code);
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    assert_eq!(w.sender_verdict(&key), Some(SenderVerdict::Contract));
    assert_eq!(w.status(&key), "needs_review");
    assert_eq!(
        w.db.get_review_kind(CHAIN, &key).unwrap().as_deref(),
        Some("contract_sender")
    );
    assert!(w.open_intent("user_1").is_none());
    assert!(w.parts(&key).is_empty());
    assert_eq!(w.nonce(w.client), 0);
    // An operator puts it back: the stored verdict holds it again, no new read.
    w.db.release_review_deposits_for_keys(CHAIN, std::slice::from_ref(&key), false)
        .unwrap();
    let reads = sweeper.code_reads();
    w.pass(&sweeper).await;
    assert_eq!(sweeper.code_reads(), reads);
    assert_eq!(w.status(&key), "needs_review");
    assert!(w.open_intent("user_1").is_none());
}

/// REQ-SW-17: two endpoints that disagree store no verdict and burn nothing;
/// `sender_unchecked` is raised after an hour of that, then hourly, and not
/// before. When they agree again the burn goes ahead.
#[tokio::test]
async fn req_sw_17_disagreeing_endpoints_raise_sender_unchecked_after_an_hour() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    w.set_sender_code(
        &w.sender_a,
        alloy::primitives::Bytes::from(vec![0x60, 0x80]),
    );
    let sweeper = w.burner();
    let log = LogBuf::default();
    let sub = tracing_subscriber::fmt()
        .with_writer(log.clone())
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(sub);
    for _ in 0..3 {
        w.pass(&sweeper).await;
    }
    assert_eq!(w.sender_verdict(&key), None);
    assert!(w.open_intent("user_1").is_none());
    assert_eq!(w.status(&key), "detected");
    assert!(!log.text().contains("kind=sender_unchecked"));
    sweeper.age_sender_unchecked(&key, std::time::Duration::from_secs(3601));
    w.pass(&sweeper).await;
    let alerts = |l: &LogBuf| l.text().matches("kind=sender_unchecked").count();
    assert_eq!(alerts(&log), 1);
    assert!(log.text().contains(&format!("deposit=base:{key}")));
    // Not again until another hour has passed.
    w.pass(&sweeper).await;
    assert_eq!(alerts(&log), 1);
    sweeper.age_sender_unchecked(&key, std::time::Duration::from_secs(3601));
    w.pass(&sweeper).await;
    assert_eq!(alerts(&log), 2);
    assert_eq!(w.sender_verdict(&key), None);
    // They agree: the verdict is stored and the burn goes ahead.
    w.set_sender_code(
        &w.sender_b,
        alloy::primitives::Bytes::from(vec![0x60, 0x80]),
    );
    w.pass(&sweeper).await;
    assert_eq!(w.sender_verdict(&key), Some(SenderVerdict::Contract));
    assert_eq!(w.status(&key), "needs_review");
}

/// REQ-SW-17: one endpoint failing stores no verdict and sends nothing, and
/// nothing is raised within the hour.
#[tokio::test]
async fn req_sw_17_a_failing_endpoint_stores_no_verdict_and_burns_nothing() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    w.sender_b
        .lock()
        .unwrap()
        .fail
        .insert("eth_getCode".into(), (-32000, "backend unavailable".into()));
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    assert_eq!(w.sender_verdict(&key), None);
    assert!(w.open_intent("user_1").is_none());
    assert_eq!(w.nonce(w.client), 0);
    assert_eq!(w.status(&key), "detected");
    // The endpoint is back: the next pass decides.
    w.sender_b.lock().unwrap().fail.clear();
    w.pass(&sweeper).await;
    assert_eq!(w.sender_verdict(&key), Some(SenderVerdict::Empty));
    assert!(w.open_intent("user_1").is_some());
}

/// REQ-SW-17: the stored verdict is reused by later passes and later parts of
/// a split deposit: no further `eth_getCode`.
#[tokio::test]
async fn req_sw_17_the_stored_verdict_is_reused_across_parts() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 25 * USDC);
    let sweeper = w.burner();
    w.approve_and_burn(&sweeper).await;
    for _ in 0..2 {
        w.mine();
        w.bury();
        w.pass(&sweeper).await;
    }
    assert_eq!(w.parts(&key).len(), 3);
    assert_eq!(sweeper.code_reads(), 2, "one read on each endpoint, once");
}

/// REQ-SW-17: the first stored verdict stands, even if the code changes.
#[tokio::test]
async fn req_sw_17_the_first_verdict_stands_when_the_code_changes() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 25 * USDC);
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    assert_eq!(w.sender_verdict(&key), Some(SenderVerdict::Empty));
    let code = alloy::primitives::Bytes::from(vec![0x60, 0x80]);
    w.set_sender_code(&w.sender_a, code.clone());
    w.set_sender_code(&w.sender_b, code);
    // A fresh sweeper (a restart) still holds the stored verdict.
    let again = w.burner();
    w.mine();
    w.bury();
    w.pass(&again).await;
    assert_eq!(w.sender_verdict(&key), Some(SenderVerdict::Empty));
    assert_eq!(w.db.get_review_kind(CHAIN, &key).unwrap(), None);
    assert_eq!(again.code_reads(), 0);
}

/// REQ-SW-17, REQ-SW-14: a contract-held deposit is counted once in what the
/// pair owes. A (key sender) and B (contract sender) at one address with a
/// balance of exactly A + B: B is held as `contract_sender`, A burns in the
/// same pass, and no `balance_shortfall` is raised.
#[tokio::test]
async fn req_sw_17_a_contract_held_deposit_is_not_counted_twice() {
    const CONTRACT: &str = "0x00000000000000000000000000000000000c0de1";
    let w = World::new().await;
    let a = w.deposit("user_1", 1, 5 * USDC);
    let b = w.deposit_from("user_1", 2, 5 * USDC, true, CONTRACT);
    let code = alloy::primitives::Bytes::from(vec![0x60, 0x80]);
    for ep in [&w.sender_a, &w.sender_b] {
        ep.lock()
            .unwrap()
            .code
            .insert(Address::from_str(CONTRACT).unwrap(), code.clone());
    }
    let messenger = w.messenger();
    w.src
        .lock()
        .unwrap()
        .set_allowance(w.client, messenger, U256::MAX);
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    assert_eq!(
        w.db.get_review_kind(CHAIN, &b).unwrap().as_deref(),
        Some("contract_sender")
    );
    assert_eq!(w.db.get_review_kind(CHAIN, &a).unwrap(), None);
    assert_eq!(w.status(&a), "detected");
    let intent = w.open_intent("user_1").expect("A's burn is sent");
    assert_eq!(intent.keys, vec![a.clone()]);
}

/// REQ-SW-17: a deposit that leaves without a verdict drops its unchecked
/// spell, so one that returns starts its hour anew.
#[tokio::test]
async fn req_sw_17_an_unchecked_spell_is_pruned_when_the_deposit_leaves() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 5 * USDC);
    w.sender_b
        .lock()
        .unwrap()
        .fail
        .insert("eth_getCode".into(), (-32000, "down".into()));
    let sweeper = w.burner();
    w.pass(&sweeper).await;
    assert!(sweeper.has_sender_unchecked(&key));
    w.db.mark_erc20_deposits_needs_review_for_keys(
        CHAIN,
        std::slice::from_ref(&key),
        "sweep_review",
    )
    .unwrap();
    w.pass(&sweeper).await;
    assert!(!sweeper.has_sender_unchecked(&key));
}

// ------------------------------------------------------------- attestation

use crate::attestation::{AttestationApi, AttestationError, MessagesAnswer, ReattestResponse};
use crate::attestation_client::{AttestationHub, ManualClock};
use crate::cctp_abi::{BurnMessageV2, MessageV2};
use crate::fake_cctp::{IrisMode, IrisStub};

/// An API in front of the stub that can spoil its answers.
struct Spoiler {
    inner: Arc<IrisStub>,
    /// 0 passes the answers through; 1 makes them malformed; 2 changes the
    /// burned amount inside a complete message; 3 sets the message's
    /// `expirationBlock` to `expiry`; 4 lowers its finality executed to 1000;
    /// 5 answers with the frozen answer (a stale read); 6 a transport error.
    spoil: std::sync::atomic::AtomicU8,
    expiry: std::sync::atomic::AtomicU64,
    frozen: Mutex<Option<MessagesAnswer>>,
    /// When set, every complete message reports this as its
    /// `destinationMintTxHash`.
    mint_override: Mutex<Option<B256>>,
}

impl Spoiler {
    fn set(&self, mode: u8) {
        self.spoil.store(mode, std::sync::atomic::Ordering::SeqCst);
    }

    /// Keeps the answer of now, for mode 5.
    async fn freeze(&self, tx: B256) {
        let a = self.inner.messages(6, tx).await.unwrap();
        *self.frozen.lock().unwrap() = Some(a);
    }
}

fn rewrite(
    a: MessagesAnswer,
    f: impl Fn(&mut MessageV2, &mut BurnMessageV2, &mut crate::attestation::CompleteMessage),
) -> MessagesAnswer {
    match a {
        MessagesAnswer::Messages(mut list) => {
            for m in &mut list {
                if let Some(c) = &mut m.complete {
                    let mut msg = MessageV2::decode(&c.message).unwrap();
                    let mut body = BurnMessageV2::decode(&msg.body).unwrap();
                    f(&mut msg, &mut body, c);
                    msg.body = alloy::primitives::Bytes::from(body.encode());
                    c.message = alloy::primitives::Bytes::from(msg.encode());
                }
            }
            MessagesAnswer::Messages(list)
        }
        other => other,
    }
}

#[async_trait::async_trait]
impl AttestationApi for Spoiler {
    async fn messages(&self, d: u32, tx: B256) -> Result<MessagesAnswer, AttestationError> {
        let a = self.inner.messages(d, tx).await?;
        let a = match (*self.mint_override.lock().unwrap(), a) {
            (Some(h), MessagesAnswer::Messages(mut list)) => {
                for m in list.iter_mut().filter(|m| m.complete.is_some()) {
                    m.destination_mint_tx_hash = Some(h);
                }
                MessagesAnswer::Messages(list)
            }
            (_, a) => a,
        };
        let expiry = self.expiry.load(std::sync::atomic::Ordering::SeqCst);
        match self.spoil.load(std::sync::atomic::Ordering::SeqCst) {
            1 => Err(AttestationError::Malformed("spoiled".into())),
            2 => Ok(rewrite(a, |_, b, _| b.amount += U256::from(1u8))),
            3 => Ok(rewrite(a, |_, b, c| {
                b.expiration_block = U256::from(expiry);
                c.expiration_block = Some(expiry);
            })),
            4 => Ok(rewrite(a, |m, _, c| {
                m.finality_threshold_executed = 1000;
                c.finality_threshold_executed = 1000;
            })),
            5 => Ok(self.frozen.lock().unwrap().clone().expect("frozen")),
            6 => Err(AttestationError::Transport("timed out".into())),
            _ => Ok(a),
        }
    }

    async fn reattest(&self, nonce: B256) -> Result<ReattestResponse, AttestationError> {
        self.inner.reattest(nonce).await
    }
}

const T0: u64 = 1_800_000_000;

struct Attesting {
    iris: Arc<IrisStub>,
    spoiler: Arc<Spoiler>,
    clock: Arc<ManualClock>,
    sweeper: Sweeper,
}

impl World {
    /// A burner whose attestation API is the stub, on a clock a test moves.
    fn attesting(&self) -> Attesting {
        self.attesting_with(self.config("\"hold\""))
    }

    /// The same, on a given configuration of the source network.
    fn attesting_with(&self, chain: ChainConfig) -> Attesting {
        let iris = IrisStub::new(self.src.clone(), self.dst.clone());
        let spoiler = Arc::new(Spoiler {
            inner: iris.clone(),
            spoil: std::sync::atomic::AtomicU8::new(0),
            expiry: std::sync::atomic::AtomicU64::new(0),
            frozen: Mutex::new(None),
            mint_override: Mutex::new(None),
        });
        let clock = ManualClock::new(T0);
        let hub = AttestationHub::with_api(spoiler.clone(), clock.clone());
        Attesting {
            iris,
            spoiler,
            clock,
            sweeper: self.sweeper(chain).with_attestation(hub),
        }
    }

    /// `n` parts of a deposit burned (the burns' acceptance is at `T0`).
    async fn burn_parts(&self, sweeper: &Sweeper, user: &str, amount: u128, n: usize) -> String {
        let key = self.deposit(user, 1, amount);
        let owner = if user == "user_1" {
            self.client
        } else {
            self.stranger
        };
        let messenger = self.messenger();
        self.src
            .lock()
            .unwrap()
            .set_allowance(owner, messenger, U256::MAX);
        for _ in 0..n {
            self.pass(sweeper).await; // a burn sent
            self.mine();
            self.bury();
            self.pass(sweeper).await; // accepted (and the next sent)
        }
        let parts = self.parts(&key);
        assert_eq!(parts.len(), n);
        assert!(parts.iter().all(|p| p.state == PartState::Burned));
        key
    }
}

fn burn_tx_of(p: &crate::db::CctpPart) -> B256 {
    B256::from_str(&p.burn.as_ref().unwrap().tx_hash).unwrap()
}

fn gets(iris: &IrisStub) -> usize {
    iris.requests()
        .iter()
        .filter(|r| r.starts_with("GET"))
        .count()
}

fn posts(iris: &IrisStub) -> usize {
    iris.requests()
        .iter()
        .filter(|r| r.starts_with("POST"))
        .count()
}

/// REQ-SW-18: no poll before 10 minutes after the burn was accepted, then one
/// a minute.
#[tokio::test]
async fn req_sw_18_the_first_poll_is_ten_minutes_after_the_burn_then_every_minute() {
    let w = World::new().await;
    let a = w.attesting();
    a.iris.set_mode(IrisMode::NotFound);
    let key = w.burn_parts(&a.sweeper, "user_1", 5 * USDC, 1).await;
    assert_eq!(w.parts(&key)[0].burn.as_ref().unwrap().accepted_at, T0);

    for dt in [0u64, 1, 300, 599] {
        a.clock.advance(dt.saturating_sub(a.clock_offset()));
        w.pass(&a.sweeper).await;
    }
    assert_eq!(a.iris.requests().len(), 0, "nothing before 10 minutes");
    a.clock.advance(1); // T0 + 600
    w.pass(&a.sweeper).await;
    assert_eq!(gets(&a.iris), 1);
    w.pass(&a.sweeper).await; // the same minute
    assert_eq!(gets(&a.iris), 1);
    a.clock.advance(59);
    w.pass(&a.sweeper).await;
    assert_eq!(gets(&a.iris), 1);
    a.clock.advance(1); // T0 + 660
    w.pass(&a.sweeper).await;
    assert_eq!(gets(&a.iris), 2);
    a.clock.advance(60);
    w.pass(&a.sweeper).await;
    assert_eq!(gets(&a.iris), 3);
    assert_eq!(w.parts(&key)[0].state, PartState::Burned);
    // Every request is for the burn's transaction on the source domain.
    let tx = burn_tx_of(&w.parts(&key)[0]);
    assert!(a
        .iris
        .requests()
        .iter()
        .all(|r| r == &format!("GET /v2/messages/6?transactionHash={tx}")));
}

impl Attesting {
    /// Seconds the clock is past `T0`.
    fn clock_offset(&self) -> u64 {
        crate::attestation_client::Clock::now(&*self.clock) - T0
    }
}

/// REQ-SW-18: a 404, an empty list and `pending_confirmations` are pending;
/// `complete` records the message, nonce, expiry and attestation, and the part
/// is `attested`, and nothing more is asked of it.
#[tokio::test]
async fn req_sw_18_pending_answers_wait_and_complete_attests_the_part() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.burn_parts(&a.sweeper, "user_1", 5 * USDC, 1).await;
    a.clock.advance(600);
    for mode in [
        IrisMode::NotFound,
        IrisMode::EmptyList,
        IrisMode::PendingConfirmations,
    ] {
        a.iris.set_mode(mode);
        w.pass(&a.sweeper).await;
        assert_eq!(w.parts(&key)[0].state, PartState::Burned, "{mode:?}");
        assert!(w.parts(&key)[0].attestation.is_none());
        a.clock.advance(60);
    }
    a.iris.set_expiry_blocks(500);
    a.iris.set_mode(IrisMode::Complete);
    w.pass(&a.sweeper).await;
    let part = &w.parts(&key)[0];
    assert_eq!(part.state, PartState::Attested);
    assert_eq!(part.reattestations, 0);
    let (message, attestation, nonce, expiry) = a.iris.attested(burn_tx_of(part), 0).unwrap();
    let rec = part.attestation.as_ref().unwrap();
    assert_eq!(rec.message, message.to_string());
    assert_eq!(rec.attestation, attestation.to_string());
    assert_eq!(rec.nonce, nonce.to_string());
    assert_eq!(rec.expiration_block, expiry);
    assert_ne!(expiry, 0);
    assert_eq!(
        rec.message_hash,
        alloy::primitives::keccak256(&message).to_string()
    );
    // The deposit stays `burned`: the mint is a later task.
    assert_eq!(w.status(&key), "burned");

    // Nothing more is asked while the expiry is far.
    let before = a.iris.requests().len();
    for _ in 0..5 {
        a.clock.advance(60);
        w.pass(&a.sweeper).await;
    }
    assert_eq!(a.iris.requests().len(), before);
}

/// REQ-SW-18: a 429 pauses every request to the API, of every part, for 5
/// minutes; then they resume.
#[tokio::test]
async fn req_sw_18_a_429_pauses_every_part_for_five_minutes() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.burn_parts(&a.sweeper, "user_1", 25 * USDC, 3).await;
    a.iris.set_mode(IrisMode::RateLimited);
    a.clock.advance(600);
    w.pass(&a.sweeper).await;
    assert_eq!(gets(&a.iris), 1, "the first 429 stops the others' requests");
    for _ in 0..4 {
        a.clock.advance(60); // up to 4 minutes after the 429
        w.pass(&a.sweeper).await;
    }
    a.clock.advance(59); // 4:59
    w.pass(&a.sweeper).await;
    assert_eq!(gets(&a.iris), 1, "paused for the whole 5 minutes");
    a.iris.set_mode(IrisMode::Complete);
    a.clock.advance(1); // 5:00
    w.pass(&a.sweeper).await;
    let parts = w.parts(&key);
    assert!(parts.iter().all(|p| p.state == PartState::Attested));
    assert_eq!(gets(&a.iris), 4);
}

/// REQ-SW-18: a 5xx answer for one part is that part's to retry; it pauses
/// nothing and the others are attested in the same pass.
#[tokio::test]
async fn req_sw_18_a_5xx_does_not_pause_the_other_parts() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.burn_parts(&a.sweeper, "user_1", 25 * USDC, 3).await;
    let first = burn_tx_of(&w.parts(&key)[0]);
    a.iris.set_mode_for(first, IrisMode::ServerError);
    a.clock.advance(600);
    w.pass(&a.sweeper).await;
    let states: Vec<PartState> = w.parts(&key).iter().map(|p| p.state).collect();
    assert_eq!(
        states,
        vec![PartState::Burned, PartState::Attested, PartState::Attested]
    );
    assert_eq!(gets(&a.iris), 3);
    // It is asked again a minute later, and attested once the API recovers.
    a.clock.advance(60);
    w.pass(&a.sweeper).await;
    assert_eq!(gets(&a.iris), 4);
    a.iris.set_mode_for(first, IrisMode::Complete);
    a.clock.advance(60);
    w.pass(&a.sweeper).await;
    assert_eq!(w.parts(&key)[0].state, PartState::Attested);
}

/// REQ-SW-18, fail-safe: a malformed answer, or a complete message that is not
/// the burn's own, is never recorded; the part is asked again later.
#[tokio::test]
async fn req_sw_18_a_malformed_or_foreign_answer_is_never_recorded() {
    let w = World::new().await;
    let a = w.attesting();
    let log = LogBuf::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .finish(),
    );
    let key = w.burn_parts(&a.sweeper, "user_1", 5 * USDC, 1).await;
    a.clock.advance(600);
    for spoil in [1u8, 2] {
        a.spoiler.set(spoil);
        w.pass(&a.sweeper).await;
        let p = &w.parts(&key)[0];
        assert_eq!(p.state, PartState::Burned);
        assert!(p.attestation.is_none());
        a.clock.advance(5 * 60);
    }
    assert_eq!(gets(&a.iris), 2);
    let text = log.text();
    assert!(text.contains("malformed attestation answer"), "{text}");
    assert!(text.contains("no usable attestation"), "{text}");
    // The API recovers: the part is attested.
    a.spoiler.set(0);
    w.pass(&a.sweeper).await;
    assert_eq!(w.parts(&key)[0].state, PartState::Attested);
}

/// Brings one part to `attested` with a message that expires 500 destination
/// blocks after the destination head of that moment.
async fn attested_with_expiry(w: &World, a: &Attesting) -> (String, u64) {
    a.iris.set_expiry_blocks(500);
    a.iris.set_reattest_renews_live(true);
    let key = w.burn_parts(&a.sweeper, "user_1", 5 * USDC, 1).await;
    a.clock.advance(600);
    w.pass(&a.sweeper).await;
    let part = &w.parts(&key)[0];
    assert_eq!(part.state, PartState::Attested);
    let expiry = part.attestation.as_ref().unwrap().expiration_block;
    assert_ne!(expiry, 0);
    (key, expiry)
}

/// REQ-SW-18: within 100 blocks of `expirationBlock`, before it has expired,
/// the part is re-attested, and the new message and expiry are recorded as a
/// re-attestation.
#[tokio::test]
async fn req_sw_18_a_message_near_its_expiry_is_re_attested_and_recorded() {
    let w = World::new().await;
    let a = w.attesting();
    let (key, expiry) = attested_with_expiry(&w, &a).await;
    let old = w.parts(&key)[0].attestation.clone().unwrap();
    assert_eq!((gets(&a.iris), posts(&a.iris)), (1, 0));

    // 101 blocks to go: not near.
    let head = w.dst.lock().unwrap().head();
    w.dst.lock().unwrap().advance(expiry - head - 101);
    a.clock.advance(60);
    w.pass(&a.sweeper).await;
    assert_eq!(posts(&a.iris), 0);

    // 100 blocks to go: near; the request is made before it expires.
    w.dst.lock().unwrap().advance(1);
    let head = w.dst.lock().unwrap().head();
    assert_eq!(head + 100, expiry);
    a.clock.advance(60);
    w.pass(&a.sweeper).await;
    assert_eq!(posts(&a.iris), 1);
    assert_eq!(
        w.parts(&key)[0].attestation.as_ref().unwrap(),
        &old,
        "recorded only once the new message is seen"
    );
    // The new message is read a minute later, not before.
    w.pass(&a.sweeper).await;
    assert_eq!(gets(&a.iris), 1);
    a.clock.advance(60);
    w.pass(&a.sweeper).await;
    assert_eq!(gets(&a.iris), 2);
    let part = &w.parts(&key)[0];
    let new = part.attestation.as_ref().unwrap();
    assert_eq!(part.state, PartState::Attested);
    assert_eq!(part.reattestations, 1);
    assert_eq!(new.nonce, old.nonce);
    assert_eq!(new.expiration_block, head + 500);
    assert_ne!(new.message, old.message);
    assert_ne!(new.attestation, old.attestation);
    let (message, _, _, stored_expiry) = a.iris.attested(burn_tx_of(part), 0).unwrap();
    assert_eq!(new.message, message.to_string());
    assert_eq!(new.expiration_block, stored_expiry);

    // The new expiry is far: nothing more is asked.
    for _ in 0..3 {
        a.clock.advance(60);
        w.pass(&a.sweeper).await;
    }
    assert_eq!((gets(&a.iris), posts(&a.iris)), (2, 1));
}

/// REQ-SW-18, unverified in plan.md: a refused re-attestation is logged, the
/// part keeps its attestation, nothing crashes, and it is asked again only
/// after 10 minutes.
#[tokio::test]
async fn req_sw_18_a_refused_re_attestation_is_logged_and_the_part_keeps_its_attestation() {
    let w = World::new().await;
    let a = w.attesting();
    let log = LogBuf::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .finish(),
    );
    let (key, expiry) = attested_with_expiry(&w, &a).await;
    let old = w.parts(&key)[0].attestation.clone().unwrap();
    a.iris.set_reattest_supported(false);
    let head = w.dst.lock().unwrap().head();
    w.dst.lock().unwrap().advance(expiry - head);

    w.pass(&a.sweeper).await;
    assert_eq!(posts(&a.iris), 1);
    assert!(log.text().contains("refused or failed"), "{}", log.text());
    for _ in 0..9 {
        a.clock.advance(60);
        w.pass(&a.sweeper).await;
    }
    assert_eq!(posts(&a.iris), 1, "not again before 10 minutes");
    a.clock.advance(60);
    w.pass(&a.sweeper).await;
    assert_eq!(posts(&a.iris), 2);
    let part = &w.parts(&key)[0];
    assert_eq!(part.state, PartState::Attested);
    assert_eq!(part.attestation.as_ref().unwrap(), &old);
    assert_eq!(part.reattestations, 0);
    assert_eq!(gets(&a.iris), 1, "no message is read after a refusal");
}

/// REQ-SW-18: `expirationBlock` 0 never expires, so it is never re-attested,
/// however far the destination goes.
#[tokio::test]
async fn req_sw_18_an_expiration_block_of_zero_is_never_re_attested() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.burn_parts(&a.sweeper, "user_1", 5 * USDC, 1).await;
    a.clock.advance(600);
    w.pass(&a.sweeper).await;
    let part = &w.parts(&key)[0];
    assert_eq!(part.state, PartState::Attested);
    assert_eq!(part.attestation.as_ref().unwrap().expiration_block, 0);
    w.dst.lock().unwrap().advance(100_000);
    for _ in 0..12 {
        a.clock.advance(60);
        w.pass(&a.sweeper).await;
    }
    assert_eq!((gets(&a.iris), posts(&a.iris)), (1, 0));
}

/// REQ-SW-18: a plain chain and a plain token do no attestation HTTP at all.
#[tokio::test]
async fn req_sw_18_a_plain_token_makes_no_attestation_request() {
    let w = World::new().await;
    let a = w.attesting();
    let mut plain = w.config("\"hold\"");
    for target in plain.token_targets.values_mut() {
        target.kind = crate::config::TargetKind::Transfer;
        target.address = Some(OTHERS_TARGET.to_string());
        target.cctp = None;
        target.per_transfer = false;
        target.min = None;
        target.max = None;
    }
    let iris = a.iris.clone();
    let clock = a.clock.clone();
    let hub = AttestationHub::with_api(a.spoiler.clone(), clock.clone());
    let sweeper = w.sweeper(plain).with_attestation(hub);
    let _key = w.deposit("user_1", 1, 5 * USDC);
    for _ in 0..6 {
        clock.advance(600);
        w.pass(&sweeper).await;
    }
    assert!(iris.requests().is_empty());
    assert_eq!(sweeper.parts_reads(), 0, "no part is even read");
}

/// A slow or unreachable API: after the first transport error on an origin the
/// rest of the pass leaves it alone, so N due parts cost one timeout.
#[tokio::test]
async fn req_sw_18_a_transport_error_stops_the_origin_for_the_rest_of_the_pass() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.burn_parts(&a.sweeper, "user_1", 25 * USDC, 3).await;
    a.spoiler.set(6);
    a.clock.advance(600);
    w.pass(&a.sweeper).await;
    assert_eq!(gets(&a.iris), 1, "one request, not one per part");
    // The next pass: the part tried waits its minute, the next one is tried.
    w.pass(&a.sweeper).await;
    assert_eq!(gets(&a.iris), 2);
    a.spoiler.set(0);
    w.pass(&a.sweeper).await;
    let states: Vec<PartState> = w.parts(&key).iter().map(|p| p.state).collect();
    assert_eq!(
        states,
        vec![PartState::Burned, PartState::Burned, PartState::Attested]
    );
}

/// At most 10 requests per origin per pass; the rest wait for the next pass.
#[tokio::test]
async fn req_sw_18_a_pass_asks_an_origin_at_most_ten_times() {
    let w = World::new().await;
    let a = w.attesting();
    a.iris.set_mode(IrisMode::NotFound);
    let key = w.burn_parts(&a.sweeper, "user_1", 120 * USDC, 12).await;
    a.clock.advance(600);
    w.pass(&a.sweeper).await;
    assert_eq!(gets(&a.iris), 10);
    w.pass(&a.sweeper).await;
    assert_eq!(
        gets(&a.iris),
        12,
        "the two left over, the others not yet due"
    );
    assert!(w.parts(&key).iter().all(|p| p.state == PartState::Burned));
}

/// A re-attested message that expires sooner, or was executed at a lower
/// finality, or is the stale one from before the request, is ignored.
#[tokio::test]
async fn req_sw_18_a_re_attestation_never_goes_backwards() {
    let w = World::new().await;
    let a = w.attesting();
    let log = LogBuf::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .finish(),
    );
    let (key, expiry) = attested_with_expiry(&w, &a).await;
    let old = w.parts(&key)[0].attestation.clone().unwrap();
    let tx = burn_tx_of(&w.parts(&key)[0]);
    let head = w.dst.lock().unwrap().head();
    w.dst.lock().unwrap().advance(expiry - head);
    a.spoiler.freeze(tx).await; // the answer of before the request
    let sent = |a: &Attesting| gets(&a.iris);

    w.pass(&a.sweeper).await; // the request
    assert_eq!(posts(&a.iris), 1);

    // The stale read: the same message again.
    a.spoiler.set(5);
    a.clock.advance(60);
    let before = sent(&a);
    w.pass(&a.sweeper).await;
    assert_eq!(sent(&a), before + 1);
    assert_eq!(w.parts(&key)[0].attestation.as_ref().unwrap(), &old);

    // A message that expires sooner than the stored one.
    a.spoiler
        .expiry
        .store(expiry - 1, std::sync::atomic::Ordering::SeqCst);
    a.spoiler.set(3);
    a.clock.advance(60);
    w.pass(&a.sweeper).await;
    assert_eq!(w.parts(&key)[0].attestation.as_ref().unwrap(), &old);
    assert!(log.text().contains("a stale message"), "{}", log.text());

    // A message executed at a lower finality.
    a.spoiler.set(4);
    a.clock.advance(60);
    w.pass(&a.sweeper).await;
    assert_eq!(w.parts(&key)[0].attestation.as_ref().unwrap(), &old);
    assert_eq!(w.parts(&key)[0].reattestations, 0);

    // The real one is recorded.
    a.spoiler.set(0);
    a.clock.advance(60);
    w.pass(&a.sweeper).await;
    let part = &w.parts(&key)[0];
    assert_eq!(part.reattestations, 1);
    assert!(part.attestation.as_ref().unwrap().expiration_block > expiry);
}

/// A recorded message still near its expiry is not asked for again at once:
/// the ask of before is kept, and the next comes 10 minutes after it.
#[tokio::test]
async fn req_sw_18_a_renewal_still_near_expiry_waits_ten_minutes_for_the_next_ask() {
    let w = World::new().await;
    let a = w.attesting();
    let (key, expiry) = attested_with_expiry(&w, &a).await;
    // Renewals that stay within the margin.
    a.iris.set_expiry_blocks(50);
    let head = w.dst.lock().unwrap().head();
    w.dst.lock().unwrap().advance(expiry - head);
    w.pass(&a.sweeper).await; // asked at t
    assert_eq!(posts(&a.iris), 1);
    a.clock.advance(60);
    w.pass(&a.sweeper).await; // recorded
    assert_eq!(w.parts(&key)[0].reattestations, 1);
    // The new expiry is within 100 blocks of the head, yet no second ask
    // before 10 minutes have passed since the first.
    for _ in 0..8 {
        a.clock.advance(60);
        w.pass(&a.sweeper).await;
    }
    assert_eq!(posts(&a.iris), 1);
    a.clock.advance(60); // 10 minutes after the ask
    w.pass(&a.sweeper).await;
    assert_eq!(posts(&a.iris), 2);
}

/// Two networks' sweepers on one hub: a 429 seen by one pauses the other.
#[tokio::test]
async fn req_sw_18_a_429_seen_by_one_network_pauses_the_other() {
    let w1 = World::new().await;
    let w2 = World::new().await;
    let iris = IrisStub::new(w1.src.clone(), w1.dst.clone());
    let clock = ManualClock::new(T0);
    let hub = AttestationHub::with_api(iris.clone(), clock.clone());
    let s1 = w1.burner().with_attestation(hub.clone());
    let s2 = w2.burner().with_attestation(hub.clone());
    w1.burn_parts(&s1, "user_1", 5 * USDC, 1).await;
    w2.burn_parts(&s2, "user_1", 5 * USDC, 1).await;
    iris.set_mode(IrisMode::RateLimited);
    clock.advance(600);
    w1.pass(&s1).await;
    assert_eq!(gets(&iris), 1);
    w2.pass(&s2).await;
    assert_eq!(gets(&iris), 1, "the other network's request is paused too");
    clock.advance(300);
    iris.set_mode(IrisMode::NotFound);
    w2.pass(&s2).await;
    assert_eq!(gets(&iris), 2);
}

// ------------------------------------------------------------- mint lookup

use crate::cctp_abi::IMessageTransmitterV2;
use crate::db::CctpPart;
use crate::fake_cctp::IBatchRelayer;
use crate::sweeper::mint_leg_for_tests::{evaluate_mint_receipt, MintExpectations, MintVerdict};
use alloy::sol_types::SolCall;

/// Someone other than evmhot, who relays messages on the destination.
const OTHER_RELAYER: Address = Address::repeat_byte(0x0e);

type MessageReceived = IMessageTransmitterV2::MessageReceived;

/// The message and attestation stored on an attested part.
fn attested_of(p: &CctpPart) -> (alloy::primitives::Bytes, alloy::primitives::Bytes) {
    let a = p.attestation.as_ref().expect("attested");
    (
        alloy::primitives::Bytes::from(alloy::primitives::hex::decode(&a.message).unwrap()),
        alloy::primitives::Bytes::from(alloy::primitives::hex::decode(&a.attestation).unwrap()),
    )
}

impl World {
    /// Enough empty destination blocks that its last mined block is at its
    /// detection height.
    fn bury_dst(&self) {
        self.dst.lock().unwrap().advance(OFFSET);
    }

    /// Another party relays these messages on the destination, one transaction
    /// for one message, the fake batch contract for several; mined at once.
    fn relay_by_other(
        &self,
        messages: &[(alloy::primitives::Bytes, alloy::primitives::Bytes)],
    ) -> B256 {
        let mut d = self.dst.lock().unwrap();
        let (to, input) = match messages {
            [(m, a)] => (
                d.dep.transmitter,
                IMessageTransmitterV2::receiveMessageCall {
                    message: m.clone(),
                    attestation: a.clone(),
                }
                .abi_encode(),
            ),
            many => (
                d.dep.batch_relayer,
                IBatchRelayer::relayAllCall {
                    messages: many.iter().map(|(m, _)| m.clone()).collect(),
                    attestations: many.iter().map(|(_, a)| a.clone()).collect(),
                }
                .abi_encode(),
            ),
        };
        let h = d.inject(OTHER_RELAYER, to, input);
        d.mine();
        assert_eq!(d.tx_success(h), Some(true), "{:?}", d.tx_revert_reason(h));
        h
    }

    /// `n` parts of a deposit, burned and attested through the sweeper.
    async fn attested_parts(&self, a: &Attesting, amount: u128, n: usize) -> String {
        let key = self.burn_parts(&a.sweeper, "user_1", amount, n).await;
        a.clock.advance(600);
        self.pass(&a.sweeper).await;
        assert!(self
            .parts(&key)
            .iter()
            .all(|p| p.state == PartState::Attested));
        key
    }

    /// Every `Transfer(0x0 -> recipient)` of the destination token in a
    /// destination receipt: (block-level log index, value).
    fn mint_transfers(&self, tx: B256) -> Vec<(u64, U256)> {
        let d = self.dst.lock().unwrap();
        let r = d.receipt_json(tx);
        let token = d.dep.token;
        let recipient = address_to_bytes32(self.recipient);
        r["logs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|l| {
                Address::from_str(l["address"].as_str().unwrap()).unwrap() == token
                    && l["topics"][0].as_str().unwrap()
                        == IErc20::Transfer::SIGNATURE_HASH.to_string()
                    && l["topics"][1].as_str().unwrap() == B256::ZERO.to_string()
                    && l["topics"][2].as_str().unwrap() == recipient.to_string()
            })
            .map(|l| {
                (
                    u64::from_str_radix(
                        l["logIndex"].as_str().unwrap().trim_start_matches("0x"),
                        16,
                    )
                    .unwrap(),
                    U256::from_str(l["data"].as_str().unwrap()).unwrap(),
                )
            })
            .collect()
    }

    /// The destination receipt, as the sweeper reads it.
    fn dst_receipt(&self, tx: B256) -> TransactionReceipt {
        serde_json::from_value(self.dst.lock().unwrap().receipt_json(tx)).unwrap()
    }

    /// The params of every JSON-RPC call of `method` the destination served.
    async fn dst_calls(&self, method: &str) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        for r in self
            .dst_server
            .received_requests()
            .await
            .unwrap_or_default()
        {
            let body: serde_json::Value =
                serde_json::from_slice(&r.body).unwrap_or(serde_json::Value::Null);
            let items = match body {
                serde_json::Value::Array(a) => a,
                v => vec![v],
            };
            out.extend(
                items
                    .into_iter()
                    .filter(|i| i["method"] == method)
                    .map(|i| i["params"].clone()),
            );
        }
        out
    }

    /// The `usedNonces` reads the destination served.
    async fn used_nonce_reads(&self) -> usize {
        let selector = alloy::primitives::hex::encode_prefixed(
            IMessageTransmitterV2::usedNoncesCall::SELECTOR,
        );
        self.dst_calls("eth_call")
            .await
            .iter()
            .filter(|p| {
                let input = p[0]["input"].as_str().or(p[0]["data"].as_str());
                input.is_some_and(|i| i.starts_with(&selector))
            })
            .count()
    }
}

/// Checks a minted part's record against the destination's receipt.
fn assert_minted_by(w: &World, part: &CctpPart, tx: B256, log_index: u64, amount: U256) {
    assert_eq!(part.state, PartState::Minted);
    let mint = part.mint.as_ref().expect("a mint record");
    let (block, hash) = w.dst.lock().unwrap().tx_block(tx).unwrap();
    assert_eq!(mint.tx_hash, tx.to_string());
    assert_eq!(mint.block_number, block);
    assert_eq!(mint.block_hash, hash.to_string());
    assert_eq!(mint.log_index, log_index);
    assert_eq!(mint.amount, amount.to_string());
}

/// REQ-SW-18 (finding it, first way): the mint transaction the attestation API
/// reports is checked first and, passing, recorded with its coordinate; no log
/// search is needed (here it would fail).
#[tokio::test]
async fn req_sw_18_a_mint_the_api_reports_is_checked_first_and_recorded() {
    let w = World::new().await;
    let a = w.attesting();
    a.iris.set_report_mint_tx(true);
    let key = w.burn_parts(&a.sweeper, "user_1", 5 * USDC, 1).await;
    let burn = burn_tx_of(&w.parts(&key)[0]);
    // Another party relays before evmhot first asks (the stub attests here).
    a.iris.http_get_messages(6, burn);
    let (message, attestation, _, _) = a.iris.attested(burn, 0).unwrap();
    let mint = w.relay_by_other(&[(message, attestation)]);
    w.bury_dst();
    w.dst_endpoint
        .lock()
        .unwrap()
        .fail
        .insert("eth_getLogs".into(), (-32000, "down".into()));

    a.clock.advance(600);
    w.pass(&a.sweeper).await;
    let part = &w.parts(&key)[0];
    let transfers = w.mint_transfers(mint);
    assert_eq!(transfers.len(), 1);
    assert_minted_by(&w, part, mint, transfers[0].0, U256::from(5 * USDC));
    assert!(w.dst_calls("eth_getLogs").await.is_empty());
    assert_eq!(
        w.used_nonce_reads().await,
        0,
        "the reported mint came first"
    );
    // Its only part minted, the deposit is swept with its deposit_swept
    // (REQ-WH-12; the body is checked in the T-005-10 tests).
    assert_eq!(w.status(&key), "swept");
    assert!(w.swept_webhook(&key));
}

/// REQ-SW-18 (finding it, second way): with no reported mint, `usedNonces`
/// marks the nonce used and `MessageReceived` is searched by nonce, from the
/// destination head recorded on the burn, up to the detection height.
#[tokio::test]
async fn req_sw_18_a_used_nonce_is_found_by_its_message_received_from_the_burns_head() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    // The destination moved on before the relay: the search starts below it.
    w.dst.lock().unwrap().advance(5);
    let mint = w.relay_by_other(&[attested_of(&part)]);
    w.bury_dst();
    w.pass(&a.sweeper).await;

    let transfers = w.mint_transfers(mint);
    assert_minted_by(
        &w,
        &w.parts(&key)[0],
        mint,
        transfers[0].0,
        U256::from(5 * USDC),
    );
    assert!(w.used_nonce_reads().await >= 1);
    let searches = w.dst_calls("eth_getLogs").await;
    assert_eq!(searches.len(), 1);
    let f = &searches[0][0];
    let block = |v: &serde_json::Value| {
        u64::from_str_radix(v.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
    };
    assert_eq!(block(&f["fromBlock"]), part.dest_head);
    assert_eq!(
        block(&f["toBlock"]),
        w.dst.lock().unwrap().head() - OFFSET,
        "up to the destination's detection height"
    );
    let transmitter = w.dst.lock().unwrap().dep.transmitter;
    assert_eq!(
        f["address"].as_str().unwrap().to_lowercase(),
        transmitter.to_string().to_lowercase()
    );
    let nonce = part.attestation.as_ref().unwrap().nonce.clone();
    assert_eq!(f["topics"][2].as_str().unwrap(), nonce);
}

/// REQ-SW-18 (finding it, third way): an unused nonce leaves the part
/// `attested` for the relayer (T-005-09); nothing is searched or sent.
#[tokio::test]
async fn req_sw_18_an_unused_nonce_leaves_the_part_attested_and_relays_nothing() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    for _ in 0..4 {
        w.bury_dst();
        a.clock.advance(60);
        w.pass(&a.sweeper).await;
    }
    let part = &w.parts(&key)[0];
    assert_eq!(part.state, PartState::Attested);
    assert!(part.mint.is_none());
    assert!(w.used_nonce_reads().await >= 4);
    assert!(w.dst_calls("eth_getLogs").await.is_empty());
    assert!(w.dst_calls("eth_sendRawTransaction").await.is_empty());
    let nonce = B256::from_str(&part.attestation.as_ref().unwrap().nonce).unwrap();
    assert!(!w.dst.lock().unwrap().used_nonce(nonce));
}

/// REQ-SW-18: one transaction by another party relays three parts' messages;
/// each part takes the `Transfer` between the previous `MessageReceived` and
/// its own, so each gets its own coordinate and amount.
#[tokio::test]
async fn req_sw_18_a_batch_relay_by_another_gives_each_part_its_own_coordinate() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 25 * USDC, 3).await;
    let parts = w.parts(&key);
    // Relayed out of part order: 2, 0, 1.
    let mint = w.relay_by_other(&[
        attested_of(&parts[2]),
        attested_of(&parts[0]),
        attested_of(&parts[1]),
    ]);
    w.bury_dst();
    w.pass(&a.sweeper).await;

    let transfers = w.mint_transfers(mint);
    assert_eq!(transfers.len(), 3);
    let logs = w.dst.lock().unwrap().tx_logs(mint).unwrap();
    assert_eq!(
        logs.iter()
            .filter(|l| l.decode::<MessageReceived>().is_some())
            .count(),
        3
    );
    let parts = w.parts(&key);
    for (part, (index, value)) in [&parts[2], &parts[0], &parts[1]]
        .into_iter()
        .zip(&transfers)
    {
        assert_eq!(*value, U256::from_str(&part.amount).unwrap());
        assert_minted_by(&w, part, mint, *index, *value);
    }
    let indexes: std::collections::HashSet<u64> = parts
        .iter()
        .map(|p| p.mint.as_ref().unwrap().log_index)
        .collect();
    assert_eq!(indexes.len(), 3, "three coordinates");
}

/// What a test does to a mint's logs on the destination.
#[derive(Clone, Copy, Debug)]
enum Spoil {
    Nonce,
    Recipient,
    Amount,
    Transmitter,
}

fn spoil_mint(w: &World, tx: B256, how: Spoil) {
    let (token, transmitter) = {
        let d = w.dst.lock().unwrap();
        (d.dep.token, d.dep.transmitter)
    };
    let recipient = w.recipient;
    assert!(w.dst.lock().unwrap().tamper_logs(tx, |logs| {
        for l in logs.iter_mut() {
            if let Some(mut ev) = l.decode::<MessageReceived>() {
                match how {
                    Spoil::Nonce => {
                        ev.nonce = B256::repeat_byte(0x42);
                        *l = RawLog::of(transmitter, &ev);
                    }
                    Spoil::Transmitter => l.address = Address::repeat_byte(0x43),
                    _ => {}
                }
            } else if let Some(mut t) = l.decode::<IErc20::Transfer>() {
                if l.address != token || t.to != recipient {
                    continue;
                }
                match how {
                    Spoil::Recipient => t.to = Address::repeat_byte(0x44),
                    Spoil::Amount => t.value -= U256::from(1u8),
                    _ => continue,
                }
                *l = RawLog::of(token, &t);
            }
        }
    }));
}

/// REQ-SW-18, INV-5: a reported mint whose receipt has the wrong nonce,
/// recipient, amount or transmitter is never recorded, by either way of
/// finding it.
#[tokio::test]
async fn req_sw_18_a_reported_mint_that_does_not_match_is_not_recorded() {
    for how in [
        Spoil::Nonce,
        Spoil::Recipient,
        Spoil::Amount,
        Spoil::Transmitter,
    ] {
        let w = World::new().await;
        let a = w.attesting();
        a.iris.set_report_mint_tx(true);
        let key = w.burn_parts(&a.sweeper, "user_1", 5 * USDC, 1).await;
        let burn = burn_tx_of(&w.parts(&key)[0]);
        a.iris.http_get_messages(6, burn);
        let (message, attestation, _, _) = a.iris.attested(burn, 0).unwrap();
        let mint = w.relay_by_other(&[(message, attestation)]);
        spoil_mint(&w, mint, how);
        w.bury_dst();
        a.clock.advance(600);
        for _ in 0..3 {
            w.pass(&a.sweeper).await;
            a.clock.advance(60);
            w.bury_dst();
        }
        let part = &w.parts(&key)[0];
        assert_eq!(part.state, PartState::Attested, "{how:?}");
        assert!(part.mint.is_none(), "{how:?}");
        assert_eq!(w.status(&key), "burned", "{how:?}");
    }
}

/// REQ-SW-18: the API reporting another part's mint for a part does not
/// record it there; the part's own mint is still found by its nonce.
#[tokio::test]
async fn req_sw_18_a_mint_reported_for_the_wrong_part_falls_back_to_the_nonce() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.burn_parts(&a.sweeper, "user_1", 15 * USDC, 2).await;
    let parts = w.parts(&key);
    let mut mints = Vec::new();
    for p in &parts {
        let burn = burn_tx_of(p);
        a.iris.http_get_messages(6, burn);
        let (m, att, _, _) = a.iris.attested(burn, 0).unwrap();
        mints.push(w.relay_by_other(&[(m, att)]));
    }
    w.bury_dst();
    // Every answer reports part 1's mint.
    *a.spoiler.mint_override.lock().unwrap() = Some(mints[1]);
    a.clock.advance(600);
    w.pass(&a.sweeper).await;
    let parts = w.parts(&key);
    for (p, tx) in parts.iter().zip(&mints) {
        let transfers = w.mint_transfers(*tx);
        assert_minted_by(
            &w,
            p,
            *tx,
            transfers[0].0,
            U256::from_str(&p.amount).unwrap(),
        );
    }
    assert_eq!(
        w.dst_calls("eth_getLogs").await.len(),
        1,
        "only part 0 searched"
    );
}

/// REQ-SW-18: a mint above the destination's detection height is not acted
/// on; once its block is at the detection height, it is recorded.
#[tokio::test]
async fn req_sw_18_a_mint_is_recorded_only_at_or_below_the_detection_height() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let mint = w.relay_by_other(&[attested_of(&part)]);
    let mined_at = w.dst.lock().unwrap().tx_block(mint).unwrap().0;
    for _ in 0..OFFSET {
        assert!(w.dst.lock().unwrap().head() - OFFSET < mined_at);
        w.pass(&a.sweeper).await;
        assert_eq!(w.parts(&key)[0].state, PartState::Attested);
        w.dst.lock().unwrap().advance(1);
    }
    assert_eq!(w.dst.lock().unwrap().head() - OFFSET, mined_at);
    w.pass(&a.sweeper).await;
    let transfers = w.mint_transfers(mint);
    assert_minted_by(
        &w,
        &w.parts(&key)[0],
        mint,
        transfers[0].0,
        U256::from(5 * USDC),
    );
}

/// REQ-SW-18, INV-5: a mint that a reorganisation removes before it reaches
/// the detection height is never recorded; one mined again in a new block is
/// recorded with that block's coordinate.
#[tokio::test]
async fn req_sw_18_a_mint_removed_by_a_reorganisation_is_not_recorded() {
    for mode in [ReorgMode::Drop, ReorgMode::Requeue] {
        let w = World::new().await;
        let a = w.attesting();
        let key = w.attested_parts(&a, 5 * USDC, 1).await;
        let part = w.parts(&key)[0].clone();
        let nonce = B256::from_str(&part.attestation.as_ref().unwrap().nonce).unwrap();
        let mint = w.relay_by_other(&[attested_of(&part)]);
        let (_, old_hash) = w.dst.lock().unwrap().tx_block(mint).unwrap();
        w.dst.lock().unwrap().advance(1);
        w.pass(&a.sweeper).await; // above the height: not acted on
        assert_eq!(w.parts(&key)[0].state, PartState::Attested, "{mode:?}");
        w.dst.lock().unwrap().reorg(2, mode);
        w.dst.lock().unwrap().mine();
        w.bury_dst();
        for _ in 0..2 {
            w.pass(&a.sweeper).await;
        }
        let part = &w.parts(&key)[0];
        match mode {
            ReorgMode::Drop => {
                assert!(!w.dst.lock().unwrap().used_nonce(nonce));
                assert_eq!(part.state, PartState::Attested);
                assert!(part.mint.is_none());
            }
            ReorgMode::Requeue => {
                let (_, new_hash) = w.dst.lock().unwrap().tx_block(mint).unwrap();
                assert_ne!(new_hash, old_hash);
                let transfers = w.mint_transfers(mint);
                assert_minted_by(&w, part, mint, transfers[0].0, U256::from(5 * USDC));
            }
        }
    }
}

/// REQ-SW-16, REQ-SW-18, T-005-08's checklist: a split deposit whose every
/// part is minted is settled by its mints. Each burned amount is counted once,
/// as its part: no row of `sweeps` is written, what the deposit is owed is
/// zero, and the mints add up to the deposit. A deposit with both a recorded
/// sweep and a part is refused rather than counted twice.
#[tokio::test]
async fn req_sw_16_a_split_deposit_minted_in_full_is_counted_once() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 25 * USDC, 3).await;
    let deposit = crate::db::Erc20Deposit {
        key: key.clone(),
        account_id: "user_1".into(),
        amount: (25 * USDC).to_string(),
        token_address: w.token().to_string(),
        token_symbol: "USDC".into(),
        from_address: Some(SENDER.into()),
    };
    // Minted one by one, each in its own relay.
    for (i, p) in w.parts(&key).iter().enumerate() {
        w.relay_by_other(&[attested_of(p)]);
        w.bury_dst();
        w.pass(&a.sweeper).await;
        let parts = w.parts(&key);
        assert_eq!(parts[i].state, PartState::Minted);
        assert!(parts[i + 1..]
            .iter()
            .all(|p| p.state == PartState::Attested));
        assert_eq!(
            a.sweeper.remaining_owed_for_tests(&deposit).await.unwrap(),
            U256::ZERO
        );
    }
    let parts = w.parts(&key);
    assert!(parts.iter().all(|p| p.state == PartState::Minted));
    let minted: U256 = parts
        .iter()
        .map(|p| U256::from_str(&p.mint.as_ref().unwrap().amount).unwrap())
        .sum();
    assert_eq!(minted, U256::from(25 * USDC));
    assert!(w.db.get_sweeps(CHAIN, &key).unwrap().is_empty());
    assert_eq!(
        w.dst.lock().unwrap().token_balance(w.recipient),
        U256::from(25 * USDC)
    );

    // A sweep recorded beside the parts would count the amount twice.
    w.db.record_sweep(
        CHAIN,
        std::slice::from_ref(&key),
        &crate::db::SweepRecord {
            sweep_tx_hash: hash32(0xbad),
            sweep_block_number: 1,
            sweep_block_hash: hash32(0xbad1),
            sweep_log_index: 0,
            sweep_amount: (25 * USDC).to_string(),
            sweep_target: None,
        },
    )
    .unwrap();
    let err = a
        .sweeper
        .remaining_owed_for_tests(&deposit)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("counted twice"), "{err}");
}

/// REQ-SW-18: a mint short of the burn by the fee executed passes when the fee
/// is within the part's maximum fee, and its minted amount is recorded; a fee
/// above it, or a `Transfer` short of the burn less the fee, does not pass.
/// (Only `max_fee` 0 loads, so the part's maximum is raised in the test.)
#[tokio::test]
async fn req_sw_18_a_mint_short_by_the_fee_executed_records_what_was_minted() {
    let w = World::new().await;
    let a = w.attesting();
    let mut chain = w.config("\"hold\"");
    for t in chain.token_targets.values_mut() {
        t.cctp.as_mut().unwrap().max_fee = U256::from(5u8);
    }
    let hub = AttestationHub::with_api(a.spoiler.clone(), a.clock.clone());
    let sweeper = w.sweeper(chain).with_attestation(hub);
    a.iris.set_fee_executed(U256::from(2u8));
    let key = w.burn_parts(&sweeper, "user_1", 5 * USDC, 1).await;
    a.clock.advance(600);
    w.pass(&sweeper).await;
    let part = w.parts(&key)[0].clone();
    assert_eq!(part.params.max_fee, "5");
    let mint = w.relay_by_other(&[attested_of(&part)]);
    w.bury_dst();
    let height = w.dst.lock().unwrap().head() - OFFSET;
    let receipt = w.dst_receipt(mint);

    // The check itself, on the receipt: a lower maximum fee, a short Transfer.
    let mut want = MintExpectations::of(&part).unwrap();
    want.max_fee = U256::from(1u8);
    assert!(matches!(
        evaluate_mint_receipt(&receipt, &want, height),
        MintVerdict::Refused(_)
    ));
    let want = MintExpectations::of(&part).unwrap();
    assert_eq!(
        evaluate_mint_receipt(&receipt, &want, height - 1),
        MintVerdict::NotYet
    );

    w.pass(&sweeper).await;
    let transfers = w.mint_transfers(mint);
    let short = U256::from(5 * USDC - 2);
    assert_eq!(transfers.len(), 1);
    assert_minted_by(&w, &w.parts(&key)[0], mint, transfers[0].0, short);
    // The part still counts its whole burned amount as paid.
    let deposit = crate::db::Erc20Deposit {
        key: key.clone(),
        account_id: "user_1".into(),
        amount: (5 * USDC).to_string(),
        token_address: w.token().to_string(),
        token_symbol: "USDC".into(),
        from_address: Some(SENDER.into()),
    };
    assert_eq!(
        sweeper.remaining_owed_for_tests(&deposit).await.unwrap(),
        U256::ZERO
    );
}

/// REQ-SW-18: the plain-chain rule. A plain token on a network with no
/// `cctp_burn` target makes no mint lookup: no part read, no destination call.
#[tokio::test]
async fn req_sw_18_a_plain_token_makes_no_mint_lookup() {
    let w = World::new().await;
    let a = w.attesting();
    let mut plain = w.config("\"hold\"");
    for target in plain.token_targets.values_mut() {
        target.kind = crate::config::TargetKind::Transfer;
        target.address = Some(OTHERS_TARGET.to_string());
        target.cctp = None;
        target.per_transfer = false;
        target.min = None;
        target.max = None;
    }
    let hub = AttestationHub::with_api(a.spoiler.clone(), a.clock.clone());
    let sweeper = w.sweeper(plain).with_attestation(hub);
    let _key = w.deposit("user_1", 1, 5 * USDC);
    for _ in 0..4 {
        a.clock.advance(600);
        w.pass(&sweeper).await;
        w.mine();
        w.bury();
    }
    assert_eq!(sweeper.parts_reads(), 0, "no part is read");
    assert!(
        w.dst_server
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "no destination call"
    );
    assert!(a.iris.requests().is_empty());
}

/// REQ-SW-18: an endpoint that answers an empty list for the range holding the
/// mint (it had not indexed it yet) does not hide the mint: the search that
/// reached the detection height starts again from the burn's head, and the
/// next pass finds it.
#[tokio::test]
async fn req_sw_18_a_range_answered_empty_is_searched_again_from_the_burns_head() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let mint = w.relay_by_other(&[attested_of(&part)]);
    w.bury_dst();
    w.dst_endpoint.lock().unwrap().empty_get_logs = 1;
    w.pass(&a.sweeper).await;
    assert_eq!(w.parts(&key)[0].state, PartState::Attested, "missed once");
    w.pass(&a.sweeper).await;
    let transfers = w.mint_transfers(mint);
    assert_minted_by(
        &w,
        &w.parts(&key)[0],
        mint,
        transfers[0].0,
        U256::from(5 * USDC),
    );
    let searches = w.dst_calls("eth_getLogs").await;
    assert_eq!(searches.len(), 2);
    let from = |p: &serde_json::Value| {
        u64::from_str_radix(
            p[0]["fromBlock"].as_str().unwrap().trim_start_matches("0x"),
            16,
        )
        .unwrap()
    };
    assert!(searches.iter().all(|p| from(p) == part.dest_head));
}

/// REQ-SW-18: a used nonce whose mint keeps not being found is warned about
/// once it has lasted 5 minutes, then at most hourly; not every pass.
#[tokio::test]
async fn req_sw_18_a_missing_mint_is_warned_about_at_most_hourly() {
    let log = LogBuf::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .finish(),
    );
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    w.relay_by_other(&[attested_of(&w.parts(&key)[0])]);
    w.bury_dst();
    w.dst_endpoint.lock().unwrap().empty_get_logs = u32::MAX;
    let warned = || log.text().matches("no passing mint was found").count();
    for _ in 0..5 {
        w.pass(&a.sweeper).await;
        a.clock.advance(60);
    }
    assert_eq!(warned(), 0, "not in the first 5 minutes");
    for _ in 0..30 {
        w.pass(&a.sweeper).await;
        a.clock.advance(60);
    }
    assert_eq!(warned(), 1, "once, not every pass");
    a.clock.advance(3600);
    w.pass(&a.sweeper).await;
    w.pass(&a.sweeper).await;
    assert_eq!(warned(), 2, "again after an hour");
    assert_eq!(w.parts(&key)[0].state, PartState::Attested);
}

fn deposit_of(w: &World, key: &str, amount: u128) -> crate::db::Erc20Deposit {
    crate::db::Erc20Deposit {
        key: key.to_string(),
        account_id: "user_1".into(),
        amount: amount.to_string(),
        token_address: w.token().to_string(),
        token_symbol: "USDC".into(),
        from_address: Some(SENDER.into()),
    }
}

fn record_test_sweep(w: &World, key: &str, amount: u128) {
    w.db.record_sweep(
        CHAIN,
        &[key.to_string()],
        &crate::db::SweepRecord {
            sweep_tx_hash: hash32(0xbad),
            sweep_block_number: 1,
            sweep_block_hash: hash32(0xbad1),
            sweep_log_index: 0,
            sweep_amount: amount.to_string(),
            sweep_target: None,
        },
    )
    .unwrap();
}

/// REQ-SW-15, REQ-SW-16: earlier recorded sweeps and parts not yet minted are
/// different money, and are summed in what a deposit is owed.
#[tokio::test]
async fn req_sw_16_earlier_sweeps_and_parts_in_flight_are_summed() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    record_test_sweep(&w, &key, USDC);
    let deposit = deposit_of(&w, &key, 20 * USDC);
    assert_eq!(
        a.sweeper.remaining_owed_for_tests(&deposit).await.unwrap(),
        U256::from(14 * USDC),
        "20 less a 1 USDC sweep less a 5 USDC part"
    );
}

/// INV-5, T-005-08's checklist: a minted part beside a recorded sweep of the
/// same deposit would count the amount twice, and is refused.
#[tokio::test]
async fn req_sw_16_a_minted_part_beside_a_recorded_sweep_is_refused() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    w.relay_by_other(&[attested_of(&w.parts(&key)[0])]);
    w.bury_dst();
    w.pass(&a.sweeper).await;
    assert_eq!(w.parts(&key)[0].state, PartState::Minted);
    let deposit = deposit_of(&w, &key, 5 * USDC);
    assert_eq!(
        a.sweeper.remaining_owed_for_tests(&deposit).await.unwrap(),
        U256::ZERO
    );
    record_test_sweep(&w, &key, 5 * USDC);
    let err = a
        .sweeper
        .remaining_owed_for_tests(&deposit)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("counted twice"), "{err}");
}

/// A destination receipt with its logs changed by `f`; block-level log
/// indexes follow the new order.
fn receipt_with(w: &World, tx: B256, f: &dyn Fn(&mut Vec<RawLog>)) -> TransactionReceipt {
    let d = w.dst.lock().unwrap();
    let mut json = d.receipt_json(tx);
    let template = json["logs"][0].clone();
    let base = u64::from_str_radix(
        template["logIndex"]
            .as_str()
            .unwrap()
            .trim_start_matches("0x"),
        16,
    )
    .unwrap();
    let mut logs = d.tx_logs(tx).unwrap();
    drop(d);
    f(&mut logs);
    json["logs"] = serde_json::Value::Array(
        logs.iter()
            .enumerate()
            .map(|(i, l)| {
                let mut v = template.clone();
                v["address"] = serde_json::json!(l.address.to_string());
                v["topics"] =
                    serde_json::json!(l.topics.iter().map(|t| t.to_string()).collect::<Vec<_>>());
                v["data"] = serde_json::json!(l.data.to_string());
                v["logIndex"] = serde_json::json!(format!("0x{:x}", base + i as u64));
                v
            })
            .collect(),
    );
    serde_json::from_value(json).unwrap()
}

/// Rewrites the receipt's `MessageReceived`.
fn with_received(f: impl Fn(&mut MessageReceived)) -> impl Fn(&mut Vec<RawLog>) {
    move |logs| {
        for l in logs.iter_mut() {
            if let Some(mut ev) = l.decode::<MessageReceived>() {
                f(&mut ev);
                *l = RawLog::of(l.address, &ev);
            }
        }
    }
}

/// Rewrites the burn body the receipt's `MessageReceived` carries.
fn with_body(f: impl Fn(&mut BurnMessageV2)) -> impl Fn(&mut Vec<RawLog>) {
    with_received(move |ev| {
        let mut b = BurnMessageV2::decode(&ev.messageBody).unwrap();
        f(&mut b);
        ev.messageBody = alloy::primitives::Bytes::from(b.encode());
    })
}

/// REQ-SW-18, INV-5: the mint check refuses a receipt whose `MessageReceived`
/// has another source domain or sender, whose body differs in any field the
/// burn fixed, whose `MintAndWithdraw` disagrees with the `Transfer`, that
/// mints another token, or that holds two `Transfer(0x0 -> recipient)` in the
/// message's call. The unchanged receipt passes.
#[tokio::test]
async fn req_sw_18_the_mint_check_refuses_every_mismatch() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let mint = w.relay_by_other(&[attested_of(&part)]);
    w.bury_dst();
    let height = w.dst.lock().unwrap().head() - OFFSET;
    let want = MintExpectations::of(&part).unwrap();
    let (token, recipient) = (w.dst.lock().unwrap().dep.token, w.recipient);

    let unchanged = receipt_with(&w, mint, &|_| {});
    assert!(matches!(
        evaluate_mint_receipt(&unchanged, &want, height),
        MintVerdict::Passed(_)
    ));

    type Change = Box<dyn Fn(&mut Vec<RawLog>)>;
    let cases: Vec<(&str, Change)> = vec![
        (
            "sourceDomain",
            Box::new(with_received(|ev| ev.sourceDomain = 99)),
        ),
        (
            "sender",
            Box::new(with_received(|ev| ev.sender = B256::repeat_byte(0x51))),
        ),
        ("body version", Box::new(with_body(|b| b.version += 1))),
        (
            "body burnToken",
            Box::new(with_body(|b| b.burn_token = B256::repeat_byte(0x52))),
        ),
        (
            "body mintRecipient",
            Box::new(with_body(|b| b.mint_recipient = B256::repeat_byte(0x53))),
        ),
        (
            "body amount",
            Box::new(with_body(|b| b.amount += U256::from(1u8))),
        ),
        (
            "body messageSender",
            Box::new(with_body(|b| b.message_sender = B256::repeat_byte(0x54))),
        ),
        (
            "body maxFee",
            Box::new(with_body(|b| b.max_fee += U256::from(1u8))),
        ),
        (
            "body hookData",
            Box::new(with_body(|b| {
                b.hook_data = alloy::primitives::Bytes::from_static(&[1])
            })),
        ),
        (
            "MintAndWithdraw amount",
            Box::new(|logs: &mut Vec<RawLog>| {
                for l in logs.iter_mut() {
                    if let Some(mut m) = l.decode::<ITokenMessengerV2::MintAndWithdraw>() {
                        m.amount -= U256::from(1u8);
                        *l = RawLog::of(l.address, &m);
                    }
                }
            }),
        ),
        (
            "another token",
            Box::new(move |logs: &mut Vec<RawLog>| {
                for l in logs.iter_mut() {
                    if l.address == token && l.decode::<IErc20::Transfer>().is_some() {
                        l.address = Address::repeat_byte(0x55);
                    }
                }
            }),
        ),
        (
            "two Transfers to the recipient",
            Box::new(move |logs: &mut Vec<RawLog>| {
                let i = logs
                    .iter()
                    .position(|l| {
                        l.address == token
                            && l.decode::<IErc20::Transfer>()
                                .is_some_and(|t| t.from == Address::ZERO && t.to == recipient)
                    })
                    .unwrap();
                let copy = logs[i].clone();
                logs.insert(i + 1, copy);
            }),
        ),
    ];
    for (name, change) in &cases {
        let receipt = receipt_with(&w, mint, change.as_ref());
        match evaluate_mint_receipt(&receipt, &want, height) {
            MintVerdict::Refused(why) => assert!(!why.is_empty(), "{name}"),
            other => panic!("{name}: {other:?}"),
        }
    }
}

// ------------------------------------------------------------- deposit_swept 1.1.0

use crate::sweep_tests::{assert_valid, contract_validator};
use crate::sweeper::NOTIFY_EVENT_KEY;
use serde_json::Value;
use std::collections::BTreeSet;
use wiremock::matchers::method;
use wiremock::{Mock, ResponseTemplate};

const NOTIFY_ENV: &str = "EVMHOT_TEST_NOTIFY_TOKEN";

/// The `cctp_burn` target with a notify URL (`REQ-WH-10`).
fn with_notify(mut chain: ChainConfig, url: &str) -> ChainConfig {
    for t in chain.token_targets.values_mut() {
        t.notify_url = Some(url.to_string());
        t.notify_token_env = Some(NOTIFY_ENV.into());
    }
    chain
}

fn keys_of(v: &Value) -> BTreeSet<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

fn cctp_fixture() -> Value {
    serde_json::from_str(include_str!(
        "../contracts/deposit_swept/fixtures/base-usdc-cctp.json"
    ))
    .unwrap()
}

async fn ok_endpoint() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    server
}

impl World {
    fn swept_body(&self, key: &str) -> Value {
        let row = self
            .db
            .get_webhook_delivery(&format!("{CHAIN}:{key}"), "deposit_swept")
            .unwrap()
            .expect("a deposit_swept row");
        serde_json::from_str(&row.payload).unwrap()
    }

    /// Writes straight to the store's file, for states no path makes.
    fn raw_sql(&self, sql: &str) {
        let conn = rusqlite::Connection::open(self._db_file.path()).unwrap();
        conn.execute_batch(sql).unwrap();
    }
}

/// REQ-WH-12, REQ-WH-4, REQ-WH-7, REQ-WH-10, REQ-WH-11 (contract 1.1.0): a
/// single-part deposit whose mint passes is `swept`, with exactly one
/// `deposit_swept` row for its registration and one for the target's notify
/// URL, the same body, valid against the published schema and shaped as the
/// published fixture: the top-level fields are the deposit on Base, the
/// top-level `sweep_tx_hash` is the burn, and the entry is the mint on Polygon.
#[tokio::test]
async fn req_wh_12_a_minted_deposit_is_swept_with_deposit_swept_1_1_0() {
    let w = World::new().await;
    let swap = ok_endpoint().await;
    let a = w.attesting_with(with_notify(w.config("\"hold\""), &swap.uri()));
    let token = w.token().to_string();
    w.db.store_token_metadata(CHAIN, &token, "USDC", 6, "USD Coin")
        .unwrap();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let mint = w.relay_by_other(&[attested_of(&w.parts(&key)[0])]);
    w.bury_dst();
    w.pass(&a.sweeper).await;

    assert_eq!(w.status(&key), "swept");
    let id = format!("{CHAIN}:{key}");
    let reg =
        w.db.get_webhook_delivery(&id, "deposit_swept")
            .unwrap()
            .unwrap();
    let note =
        w.db.get_webhook_delivery(&id, NOTIFY_EVENT_KEY)
            .unwrap()
            .unwrap();
    assert_eq!(reg.webhook_url, CLIENT);
    assert_eq!(note.webhook_url, swap.uri());
    assert_eq!(reg.payload, note.payload, "the same body");

    let body: Value = serde_json::from_str(&reg.payload).unwrap();
    assert_valid(&contract_validator(), &body, "a cctp_burn deposit_swept");
    let fixture = cctp_fixture();
    assert_eq!(keys_of(&body), keys_of(&fixture), "top-level fields");
    assert_eq!(body["sweeps"].as_array().unwrap().len(), 1);
    assert_eq!(
        keys_of(&body["sweeps"][0]),
        keys_of(&fixture["sweeps"][0]),
        "entry fields"
    );

    let part = w.parts(&key)[0].clone();
    let burn = part.burn.as_ref().unwrap();
    let m = part.mint.as_ref().unwrap();
    // The deposit on its own network.
    assert_eq!(body["id"], id.as_str());
    assert_eq!(body["chain"], "base");
    assert_eq!(body["chain_id"], 8453);
    assert_eq!(body["event"], "deposit_swept");
    assert_eq!(body["account_id"], w.client.to_string());
    assert_eq!(body["registration_id"], "user_1");
    assert_eq!(body["original_tx_hash"], key.split(':').next().unwrap());
    assert_eq!(body["from_address"], SENDER);
    assert_eq!(body["amount"], (5 * USDC).to_string());
    assert_eq!(body["token_type"], "erc20");
    assert_eq!(body["token_symbol"], "USDC");
    assert_eq!(body["token_address"], token.as_str());
    assert_eq!(body["token_decimals"], 6);
    // REQ-WH-4: the top-level hash is the first part's burn, on Base.
    assert_eq!(body["sweep_tx_hash"], burn.tx_hash.as_str());
    assert_ne!(body["sweep_tx_hash"], mint.to_string().as_str());
    // The entry is the mint on Polygon.
    let e = &body["sweeps"][0];
    assert_eq!(e["sweep_network"], "polygon");
    assert_eq!(e["burn_tx_hash"], burn.tx_hash.as_str());
    assert_eq!(e["sweep_tx_hash"], mint.to_string().as_str());
    assert_eq!(e["sweep_tx_hash"], m.tx_hash.as_str());
    assert_eq!(e["sweep_block_number"], m.block_number);
    assert_eq!(e["sweep_block_hash"], m.block_hash.as_str());
    assert_eq!(e["sweep_log_index"], m.log_index);
    assert_eq!(e["sweep_amount"], (5 * USDC).to_string());
    assert_eq!(
        e["sweep_target"].as_str().unwrap().to_lowercase(),
        w.recipient.to_string().to_lowercase(),
        "the mint recipient"
    );

    // The notify URL receives that body, with its own token.
    let deliverer = crate::webhook::WebhookDeliverer::new_for_test(
        w.db.clone(),
        Some("registration-token".into()),
        3,
        0,
        30,
        50,
        30,
    )
    .unwrap()
    .with_notify_tokens(&[(&swap.uri(), "notify-token")]);
    deliverer
        .attempt_stored(&id, NOTIFY_EVENT_KEY)
        .await
        .unwrap();
    let reqs = swap.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        serde_json::from_slice::<Value>(&reqs[0].body).unwrap(),
        body
    );
    assert_eq!(
        reqs[0]
            .headers
            .get(&"authorization".parse().unwrap())
            .map(|v| v.as_str().to_string())
            .as_deref(),
        Some("Bearer notify-token")
    );
}

/// REQ-WH-4, REQ-WH-12: a deposit split in three parts, minted in reverse order,
/// is swept only once the last mint passes; `sweeps[]` has one entry per part in
/// part order, each that part's burn and mint, and the top-level `sweep_tx_hash`
/// is the first part's burn.
#[tokio::test]
async fn req_wh_4_a_split_deposit_reports_each_mint_in_part_order() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 25 * USDC, 3).await;
    let attested = w.parts(&key);
    for (n, p) in attested.iter().rev().enumerate() {
        w.relay_by_other(&[attested_of(p)]);
        w.bury_dst();
        w.pass(&a.sweeper).await;
        if n < 2 {
            assert_eq!(w.status(&key), "burned", "not before every mint");
            assert!(!w.swept_webhook(&key));
        }
    }
    assert_eq!(w.status(&key), "swept");
    let body = w.swept_body(&key);
    assert_valid(
        &contract_validator(),
        &body,
        "a split cctp_burn deposit_swept",
    );
    let parts = w.parts(&key);
    let entries = body["sweeps"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    let mut total = U256::ZERO;
    for (part, e) in parts.iter().zip(entries) {
        let m = part.mint.as_ref().unwrap();
        assert_eq!(
            e["burn_tx_hash"],
            part.burn.as_ref().unwrap().tx_hash.as_str()
        );
        assert_eq!(e["sweep_tx_hash"], m.tx_hash.as_str());
        assert_eq!(e["sweep_log_index"], m.log_index);
        assert_eq!(e["sweep_network"], "polygon");
        total += U256::from_str(e["sweep_amount"].as_str().unwrap()).unwrap();
    }
    assert_eq!(total, U256::from(25 * USDC));
    // Minted in reverse: the entries follow the parts, not the mints.
    assert!(entries[0]["sweep_block_number"].as_u64() > entries[2]["sweep_block_number"].as_u64());
    assert_eq!(
        body["sweep_tx_hash"],
        parts[0].burn.as_ref().unwrap().tx_hash.as_str()
    );
    // No notify URL on this target: no notify row.
    assert!(w
        .db
        .get_webhook_delivery(&format!("{CHAIN}:{key}"), NOTIFY_EVENT_KEY)
        .unwrap()
        .is_none());
}

/// REQ-SW-16, INV-5: a `landed` part blocks the sweep. Such a deposit is never
/// `burned`; forced there, it is still not swept and nothing is queued.
#[tokio::test]
async fn req_wh_12_a_landed_part_blocks_the_sweep() {
    let w = World::new().await;
    let key = w.deposit("user_1", 1, 15 * USDC);
    let token = w.token().to_string();
    w.db.fix_deposit_route(
        CHAIN,
        &key,
        &token,
        &crate::db::DepositRoute::cctp_burn("{}"),
    )
    .unwrap();
    let dst = w.dst.lock().unwrap().dep.clone();
    let params = crate::db::CctpParams {
        token_messenger: w.messenger().to_string(),
        message_transmitter: dst.transmitter.to_string(),
        destination: "polygon".into(),
        destination_token: dst.token.to_string(),
        mint_recipient: w.recipient.to_string(),
        source_domain: 6,
        destination_domain: 7,
        attestation_url: "https://attestation.example.invalid".into(),
        min_finality_threshold: 2000,
        max_fee: "0".into(),
    };
    let mut ids = Vec::new();
    for i in 0..2u64 {
        let intent =
            w.db.create_sweep_intent(&crate::db::NewSweepIntent {
                chain: CHAIN.into(),
                account_id: "user_1".into(),
                address: w.client.to_string(),
                token_address: token.clone(),
                group_key: format!("landed-{i}"),
                keys: vec![key.clone()],
                part_index: i,
                amount: (15 * USDC / 2).to_string(),
                target: w.minter().to_string(),
            })
            .unwrap();
        w.db.finish_sweep_intent(intent, "succeeded").unwrap();
        ids.push(
            w.db.create_cctp_part(&crate::db::NewCctpPart {
                chain: CHAIN.into(),
                deposit_key: key.clone(),
                part_index: i,
                amount: (15 * USDC / 2).to_string(),
                burn_intent_id: intent,
                dest_head: 0,
                params: params.clone(),
            })
            .unwrap(),
        );
    }
    let burn = |n: u64| crate::db::BurnRecord {
        tx_hash: hash32(0xb000 + n),
        block_number: 1,
        block_hash: hash32(0xb100 + n),
        accepted_at: T0,
        message: "0x".into(),
    };
    assert!(w.db.mark_cctp_part_burned(ids[0], &burn(0)).unwrap());
    assert!(w
        .db
        .record_cctp_attestation(
            ids[0],
            &crate::db::AttestationRecord {
                message: "0x01".into(),
                message_hash: hash32(0xa0),
                nonce: hash32(0xa1),
                expiration_block: 0,
                attestation: "0x02".into(),
            },
        )
        .unwrap());
    assert!(w
        .db
        .record_cctp_mint(
            ids[0],
            &crate::db::MintRecord {
                tx_hash: hash32(0xc0),
                block_number: 9,
                block_hash: hash32(0xc1),
                log_index: 2,
                amount: (15 * USDC / 2).to_string(),
            },
        )
        .unwrap());
    assert!(w.db.mark_cctp_part_landed(ids[1], &burn(1)).unwrap());

    assert!(!w.db.mark_erc20_deposit_burned(CHAIN, &key).unwrap());
    let (tx, idx) = key.split_once(':').unwrap();
    w.raw_sql(&format!(
        "UPDATE erc20_deposits SET status = 'burned' WHERE tx_hash = '{tx}' AND log_index = {idx}"
    ));
    assert_eq!(w.status(&key), "burned");

    let sweeper = w.burner();
    assert!(!sweeper
        .settle_minted_deposit(&deposit_of(&w, &key, 15 * USDC))
        .await
        .unwrap());
    for _ in 0..3 {
        w.pass(&sweeper).await;
    }
    assert_eq!(w.status(&key), "burned");
    assert!(!w.swept_webhook(&key));
}

/// REQ-WH-7, REQ-WH-6: the sweep and its rows happen once. Later passes, and a
/// new sweeper over the same store (a restart), neither settle the deposit
/// again nor rewrite its pending rows.
#[tokio::test]
async fn req_wh_7_a_minted_deposit_is_swept_once_across_passes_and_restarts() {
    let w = World::new().await;
    let swap = ok_endpoint().await;
    let chain = with_notify(w.config("\"hold\""), &swap.uri());
    let a = w.attesting_with(chain.clone());
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    w.relay_by_other(&[attested_of(&w.parts(&key)[0])]);
    w.bury_dst();
    w.pass(&a.sweeper).await;
    assert_eq!(w.status(&key), "swept");

    // A rewrite of either pending row would replace this payload.
    w.raw_sql("UPDATE webhook_deliveries SET payload = '\"sentinel\"'");
    for _ in 0..3 {
        w.pass(&a.sweeper).await;
        a.clock.advance(60);
    }
    let restarted = w.attesting_with(chain);
    for _ in 0..3 {
        w.pass(&restarted.sweeper).await;
    }
    assert!(!restarted
        .sweeper
        .settle_minted_deposit(&deposit_of(&w, &key, 5 * USDC))
        .await
        .unwrap());
    let id = format!("{CHAIN}:{key}");
    for event in ["deposit_swept", NOTIFY_EVENT_KEY] {
        let row = w.db.get_webhook_delivery(&id, event).unwrap().unwrap();
        assert_eq!(row.payload, "\"sentinel\"", "{event} written once");
        assert_eq!(row.status, "pending");
    }
    assert_eq!(w.status(&key), "swept");
}

/// REQ-WH-5: a cctp deposit's `deposit_swept` that failed delivery is put back
/// by the operator's retry (`POST /admin/retry_webhooks`) and delivered again.
#[tokio::test]
async fn req_wh_5_a_failed_cctp_deposit_swept_is_retried() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    w.relay_by_other(&[attested_of(&w.parts(&key)[0])]);
    w.bury_dst();
    w.pass(&a.sweeper).await;
    let id = format!("{CHAIN}:{key}");
    let before =
        w.db.get_webhook_delivery(&id, "deposit_swept")
            .unwrap()
            .unwrap();

    // The client's URL does not resolve: one attempt allowed, so it fails.
    let deliverer =
        crate::webhook::WebhookDeliverer::new_for_test(w.db.clone(), None, 1, 0, 30, 50, 30)
            .unwrap();
    deliverer
        .attempt_stored(&id, "deposit_swept")
        .await
        .unwrap();
    let failed =
        w.db.get_webhook_delivery(&id, "deposit_swept")
            .unwrap()
            .unwrap();
    assert_eq!(failed.status, "failed");

    assert!(w.db.retry_webhook_delivery(&id, "deposit_swept").unwrap());
    let retried =
        w.db.get_webhook_delivery(&id, "deposit_swept")
            .unwrap()
            .unwrap();
    assert_eq!(
        (retried.status.as_str(), retried.attempt_count),
        ("pending", 0)
    );
    assert_eq!(retried.payload, before.payload, "the same 1.1.0 body");
    // Pointed at a live endpoint, the retried row is delivered.
    let client = ok_endpoint().await;
    w.raw_sql(&format!(
        "UPDATE webhook_deliveries SET webhook_url = '{}'",
        client.uri()
    ));
    assert_eq!(deliverer.process_pending_batch().await.unwrap(), 1);
    let done =
        w.db.get_webhook_delivery(&id, "deposit_swept")
            .unwrap()
            .unwrap();
    assert_eq!(done.status, "delivered");
    let reqs = client.received_requests().await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&reqs[0].body).unwrap(),
        serde_json::from_str::<Value>(&before.payload).unwrap()
    );
    // Delivered stays delivered: the deposit is not settled again.
    w.pass(&a.sweeper).await;
    assert_eq!(
        w.db.get_webhook_delivery(&id, "deposit_swept")
            .unwrap()
            .unwrap()
            .status,
        "delivered"
    );
}

impl World {
    /// A detected `user_1` deposit of `amount` routed to the `cctp_burn` target,
    /// with one part per entry of `mints`, each of `amount / mints.len()`, burned,
    /// attested and minted for that entry's amount, written straight to the
    /// store; then `burned`. For the settlement's own checks.
    fn burned_by_store(&self, n: u64, amount: u128, mints: &[u128]) -> String {
        let key = self.deposit("user_1", n, amount);
        let token = self.token().to_string();
        self.db
            .fix_deposit_route(
                CHAIN,
                &key,
                &token,
                &crate::db::DepositRoute::cctp_burn("{}"),
            )
            .unwrap();
        let dst = self.dst.lock().unwrap().dep.clone();
        let params = crate::db::CctpParams {
            token_messenger: self.messenger().to_string(),
            message_transmitter: dst.transmitter.to_string(),
            destination: "polygon".into(),
            destination_token: dst.token.to_string(),
            mint_recipient: self.recipient.to_string(),
            source_domain: 6,
            destination_domain: 7,
            attestation_url: "https://attestation.example.invalid".into(),
            min_finality_threshold: 2000,
            max_fee: "0".into(),
        };
        let part_amount = (amount / mints.len() as u128).to_string();
        for (i, minted) in mints.iter().enumerate() {
            let i = i as u64;
            let tag = n * 0x100 + i;
            let intent = self
                .db
                .create_sweep_intent(&crate::db::NewSweepIntent {
                    chain: CHAIN.into(),
                    account_id: "user_1".into(),
                    address: self.client.to_string(),
                    token_address: token.clone(),
                    group_key: format!("store-{n}-{i}"),
                    keys: vec![key.clone()],
                    part_index: i,
                    amount: part_amount.clone(),
                    target: self.minter().to_string(),
                })
                .unwrap();
            self.db.finish_sweep_intent(intent, "succeeded").unwrap();
            let id = self
                .db
                .create_cctp_part(&crate::db::NewCctpPart {
                    chain: CHAIN.into(),
                    deposit_key: key.clone(),
                    part_index: i,
                    amount: part_amount.clone(),
                    burn_intent_id: intent,
                    dest_head: 0,
                    params: params.clone(),
                })
                .unwrap();
            assert!(self
                .db
                .mark_cctp_part_burned(
                    id,
                    &crate::db::BurnRecord {
                        tx_hash: hash32(0xe000 + tag),
                        block_number: 1,
                        block_hash: hash32(0xe100 + tag),
                        accepted_at: T0,
                        message: "0x".into(),
                    },
                )
                .unwrap());
            assert!(self
                .db
                .record_cctp_attestation(
                    id,
                    &crate::db::AttestationRecord {
                        message: "0x01".into(),
                        message_hash: hash32(0xe200 + tag),
                        nonce: hash32(0xe300 + tag),
                        expiration_block: 0,
                        attestation: "0x02".into(),
                    },
                )
                .unwrap());
            assert!(self
                .db
                .record_cctp_mint(
                    id,
                    &crate::db::MintRecord {
                        tx_hash: hash32(0xe400 + tag),
                        block_number: 9 + i,
                        block_hash: hash32(0xe500 + tag),
                        log_index: i,
                        amount: minted.to_string(),
                    },
                )
                .unwrap());
        }
        assert!(self.db.mark_erc20_deposit_burned(CHAIN, &key).unwrap());
        key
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

/// REQ-WH-12, REQ-SW-18: the mints must add up to the deposit's amount (a zero
/// maximum fee is the only case built). A deposit whose mints fall short stays
/// `burned` with nothing queued, and that is logged as an error at most hourly;
/// one whose mints add up is swept.
#[tokio::test]
async fn req_wh_12_mints_that_do_not_add_up_to_the_deposit_are_not_reported() {
    let (log, _guard) = capture_logs();
    let w = World::new().await;
    let short = w.burned_by_store(1, 15 * USDC, &[15 * USDC / 2, 15 * USDC / 2 - 1]);
    let whole = w.burned_by_store(2, 15 * USDC, &[15 * USDC / 2, 15 * USDC / 2]);
    let sweeper = w.burner();
    let logged = || log.text().matches("not its amount").count();
    for _ in 0..3 {
        w.pass(&sweeper).await;
    }
    assert_eq!(w.status(&short), "burned");
    assert!(!w.swept_webhook(&short));
    assert_eq!(logged(), 1, "once, not every pass");
    assert!(log.text().contains(&format!(
        "adding up to {}, not its amount {}",
        15 * USDC - 1,
        15 * USDC
    )));
    // An hour on, it is logged again; it is still not settled.
    sweeper.forget_settle_holds_for_tests();
    w.pass(&sweeper).await;
    assert_eq!(logged(), 2);
    assert_eq!(w.status(&short), "burned");
    // The deposit whose mints add up is swept beside it.
    assert_eq!(w.status(&whole), "swept");
    let body = w.swept_body(&whole);
    assert_eq!(body["sweeps"].as_array().unwrap().len(), 2);
}

/// The settlement's other holds are logged at most hourly per deposit, not
/// every pass: a recorded sweep beside minted parts, and a token whose target
/// is no longer `cctp_burn`. Neither deposit is settled.
#[tokio::test]
async fn req_wh_12_held_back_settlements_are_logged_at_most_hourly() {
    let (log, _guard) = capture_logs();
    let w = World::new().await;
    let beside = w.burned_by_store(1, 10 * USDC, &[10 * USDC]);
    record_test_sweep(&w, &beside, 10 * USDC);
    let sweeper = w.burner();
    let sweeps_logged = || log.text().matches("beside its minted parts").count();
    for _ in 0..3 {
        w.pass(&sweeper).await;
    }
    assert_eq!(sweeps_logged(), 1);
    assert_eq!(w.status(&beside), "burned");
    assert!(!w.swept_webhook(&beside));

    // The same store under a configuration whose token is no longer cctp_burn
    // (the load-time check refuses this; the settlement does not guess).
    let other = w.burned_by_store(2, 10 * USDC, &[10 * USDC]);
    let mut plain = w.config("\"hold\"");
    plain.token_targets.clear();
    let unrouted = w.sweeper(plain);
    let target_logged = || log.text().matches("no longer cctp_burn").count();
    for _ in 0..3 {
        w.pass(&unrouted).await;
    }
    assert_eq!(target_logged(), 1);
    assert_eq!(w.status(&other), "burned");
    assert!(!w.swept_webhook(&other));
    unrouted.forget_settle_holds_for_tests();
    w.pass(&unrouted).await;
    assert_eq!(target_logged(), 2);
}

/// F-005 T-005-09: the relayer, on the destination.
#[path = "sweep_relay_tests.rs"]
mod relay;

// ------------------------------------------------------------ cctp_unminted

fn unminted_alerts(log: &LogBuf) -> Vec<String> {
    log.text()
        .lines()
        .filter(|l| l.contains("EVMHOT_ALERT kind=cctp_unminted"))
        .map(str::to_string)
        .collect()
}

/// REQ-SW-18, REQ-OB-4: a part in flight with no passed mint raises
/// `cctp_unminted` 60 minutes after its burn was accepted, not before, then
/// hourly, naming the burn, the attestation status and Circle's
/// `delayReason`; attested, it names `complete` and its nonce; once minted it
/// is raised no more and its spell is closed.
#[tokio::test]
async fn req_sw_18_cctp_unminted_an_hour_after_the_burn_then_hourly_until_minted() {
    let (log, _guard) = capture_logs();
    let w = World::new().await;
    let a = w.attesting();
    let key = w.burn_parts(&a.sweeper, "user_1", 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let burn = burn_tx_of(&part);
    a.iris.set_mode(IrisMode::PendingConfirmations);
    a.iris.set_delay_reason(Some("insufficient_fee"));

    a.clock.advance(600);
    w.pass(&a.sweeper).await;
    a.clock.advance(2999); // T0 + 3599
    w.pass(&a.sweeper).await;
    assert!(
        unminted_alerts(&log).is_empty(),
        "nothing before 60 minutes"
    );
    assert!(!a.sweeper.unminted_raised(part.id));

    a.clock.advance(1); // T0 + 3600
    w.pass(&a.sweeper).await;
    let alerts = unminted_alerts(&log);
    assert_eq!(alerts.len(), 1, "at 60 minutes");
    let first = &alerts[0];
    assert!(
        first.contains(&format!(
            "EVMHOT_ALERT kind=cctp_unminted network=base deposit=base:{key} tx={burn} "
        )),
        "{first}"
    );
    assert!(
        first.contains("3600s after its burn was accepted"),
        "{first}"
    );
    assert!(
        first.contains("attestation pending_confirmations; delayReason insufficient_fee"),
        "{first}"
    );
    assert!(a.sweeper.unminted_raised(part.id));

    w.pass(&a.sweeper).await;
    a.clock.advance(3599); // T0 + 7199
    w.pass(&a.sweeper).await;
    assert_eq!(unminted_alerts(&log).len(), 1, "not again within the hour");
    a.clock.advance(1); // T0 + 7200
    w.pass(&a.sweeper).await;
    assert_eq!(unminted_alerts(&log).len(), 2, "again after an hour");

    // Attested, still not minted.
    a.iris.set_delay_reason(None);
    a.iris.set_mode(IrisMode::Complete);
    a.clock.advance(60);
    w.pass(&a.sweeper).await;
    let part = w.parts(&key)[0].clone();
    assert_eq!(part.state, PartState::Attested);
    assert_eq!(unminted_alerts(&log).len(), 2);
    a.clock.advance(3540); // T0 + 10800
    w.pass(&a.sweeper).await;
    let alerts = unminted_alerts(&log);
    assert_eq!(alerts.len(), 3);
    let nonce = &part.attestation.as_ref().unwrap().nonce;
    assert!(
        alerts[2].contains(&format!("attestation complete (nonce {nonce}")),
        "{}",
        alerts[2]
    );
    assert!(!alerts[2].contains("mint:"), "the nonce is unused");

    // Minted by someone else: the spell closes and nothing more is raised.
    w.relay_by_other(&[attested_of(&part)]);
    w.bury_dst();
    w.pass(&a.sweeper).await;
    assert_eq!(w.parts(&key)[0].state, PartState::Minted);
    assert!(!a.sweeper.unminted_raised(part.id));
    assert!(log
        .text()
        .contains("is no longer in flight; cctp_unminted closed"));
    for _ in 0..3 {
        a.clock.advance(3600);
        w.pass(&a.sweeper).await;
    }
    assert_eq!(unminted_alerts(&log).len(), 3);
}

/// REQ-SW-18, REQ-OB-4 (T-005-08's cases): a part whose nonce is used on the
/// destination but whose mint never passes the check, or whose used nonce has
/// no mint found up to the detection height, raises `cctp_unminted` at 60
/// minutes, naming what the mint lookup found.
#[tokio::test]
async fn req_sw_18_cctp_unminted_names_a_used_nonce_with_no_passing_mint() {
    for refused in [true, false] {
        let (log, _guard) = capture_logs();
        let w = World::new().await;
        let a = w.attesting();
        let key = w.attested_parts(&a, 5 * USDC, 1).await; // clock at T0 + 600
        let part = w.parts(&key)[0].clone();
        let mint = w.relay_by_other(&[attested_of(&part)]);
        if refused {
            spoil_mint(&w, mint, Spoil::Amount);
        } else {
            w.dst_endpoint.lock().unwrap().empty_get_logs = u32::MAX;
        }
        w.bury_dst();
        w.pass(&a.sweeper).await;
        a.clock.advance(2999);
        w.pass(&a.sweeper).await;
        assert!(unminted_alerts(&log).is_empty(), "refused {refused}");
        a.clock.advance(1);
        w.pass(&a.sweeper).await;
        let alerts = unminted_alerts(&log);
        assert_eq!(alerts.len(), 1, "refused {refused}");
        let want = if refused {
            format!("mint: {mint} used the nonce but its mint does not pass: minted")
        } else {
            format!(
                "mint: nonce {} is used on {} but no mint that passes was found between block",
                part.attestation.as_ref().unwrap().nonce,
                part.params.destination
            )
        };
        assert!(alerts[0].contains(&want), "{}", alerts[0]);
        assert_eq!(w.parts(&key)[0].state, PartState::Attested);
    }
}

/// REQ-SW-18: the plain-chain rule. A network with no `cctp_burn` target
/// raises no `cctp_unminted` and reads no part for it, however long it runs.
#[tokio::test]
async fn req_sw_18_a_plain_token_raises_no_cctp_unminted() {
    let (log, _guard) = capture_logs();
    let w = World::new().await;
    let a = w.attesting();
    let mut plain = w.config("\"hold\"");
    for target in plain.token_targets.values_mut() {
        target.kind = crate::config::TargetKind::Transfer;
        target.address = Some(OTHERS_TARGET.to_string());
        target.cctp = None;
        target.per_transfer = false;
        target.min = None;
        target.max = None;
    }
    let hub = AttestationHub::with_api(a.spoiler.clone(), a.clock.clone());
    let sweeper = w.sweeper(plain).with_attestation(hub);
    let _key = w.deposit("user_1", 1, 5 * USDC);
    for _ in 0..4 {
        a.clock.advance(3600);
        w.pass(&sweeper).await;
        w.mine();
        w.bury();
    }
    assert!(unminted_alerts(&log).is_empty());
    assert!(!log.text().contains("cctp_unminted"));
    assert_eq!(sweeper.parts_reads(), 0, "no part is read");
}
