#[path = "sweeper_attest.rs"]
mod attest_leg;
#[path = "sweeper_cctp.rs"]
mod cctp_leg;
#[path = "sweeper_mint.rs"]
mod mint_leg;
#[path = "sweeper_relay.rs"]
mod relay_leg;
#[path = "sweeper_swept.rs"]
mod swept_leg;
#[path = "sweeper_unminted.rs"]
mod unminted_leg;

pub use relay_leg::{check_relayer_mnemonics, relay_destinations, Relayer};

use crate::{
    config::{next_sweep_part, ChainConfig, SweepTarget, TargetKind},
    db::{
        Db, Erc20Deposit, Erc20Settlement, IntentTx, NativeSettlement, NewSweepIntent, OutboxEntry,
        Route, SweepIntent, SweepRecord,
    },
    faucet::Faucet,
    wallet::Wallet,
    webhook::WebhookDeliverer,
};
use alloy::eips::eip2718::Encodable2718;
use alloy::network::TransactionBuilder;
use alloy::primitives::{keccak256, Address, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::rpc::types::{TransactionReceipt, TransactionRequest};
use alloy::sol_types::SolCall;
use alloy::transports::BoxTransport;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

pub struct Sweeper {
    chain: ChainConfig,
    deliverer: Arc<WebhookDeliverer>,
    db: Db,
    wallet: Wallet,
    provider: RootProvider<BoxTransport>,
    faucet: Arc<Faucet>,
    /// Test-only: stop the pass with an error at a chosen point, to model a
    /// process that dies mid-pass (the store is then picked up by a new sweeper).
    #[cfg(test)]
    crash_at: std::sync::Mutex<Option<CrashPoint>>,
    /// Waiting passes after which an unmined sweep raises `sweep_stuck`.
    stuck_after_passes: std::sync::atomic::AtomicU64,
    /// `cctp_burn` destinations' providers, by network name: the pre-burn reads
    /// and the head recorded on a burn read them (`REQ-SW-16`).
    destinations: HashMap<String, RootProvider<BoxTransport>>,
    /// Each destination's `block_offset_from_head`: a mint is acted on only at
    /// or below the destination's detection height (`REQ-SW-18`, `REQ-DT-7`).
    destination_offsets: HashMap<String, u64>,
    /// The pre-burn reads of this pass, by token (`REQ-SW-16`: cached for a pass).
    pass_reads: std::sync::Mutex<HashMap<String, cctp_leg::PassReads>>,
    /// The `cctp_config` spell per token: what was raised, and when.
    cctp_config_raised: std::sync::Mutex<HashMap<String, (String, std::time::Instant)>>,
    /// Tokens (lowercased) whose deposits have a `cctp_burn` part not abandoned,
    /// read once per pass. With the tokens whose target is `cctp_burn`, the only
    /// ones whose deposits' parts are read: a plain token's never are.
    tokens_with_parts: std::sync::Mutex<HashSet<String>>,
    /// Two independent endpoints of this network, each its own provider (not the
    /// pool): the sender check reads a sender's code on both (`REQ-SW-17`).
    sender_endpoints: Vec<RootProvider<BoxTransport>>,
    /// Deposits whose sender check has no verdict: when that began, and when
    /// `sender_unchecked` was last raised. In memory: a restart starts the hour
    /// again (the spec does not ask for more).
    sender_unchecked: std::sync::Mutex<HashMap<String, cctp_leg::SenderUnchecked>>,
    /// The attestation API's clients, 429 gate and clock (`REQ-SW-18`), shared
    /// by every network's sweeper; none means no attestation is polled.
    attestation: Option<Arc<crate::attestation_client::AttestationHub>>,
    /// Each burned part's poll schedule, by part id. In memory: `accepted_at`
    /// is stored, so a restart loses only the once-a-minute spacing.
    attest_polls: std::sync::Mutex<HashMap<i64, attest_leg::PartPoll>>,
    /// The mint lookup's memory of attested parts (`REQ-SW-18`): the mint
    /// transaction the API reported, and how far the log search has gone. In
    /// memory: after a restart the search starts again at the stored head.
    mint_lookup: std::sync::Mutex<mint_leg::MintLookup>,
    /// The relayer, on a network that a `cctp_burn` target names as its
    /// destination (`REQ-KY-5`); none everywhere else.
    relayer: Option<relay_leg::Relayer>,
    /// Each part's relay reverts and backoff (`REQ-SW-18`). In memory.
    relay_memory: std::sync::Mutex<relay_leg::RelayMemory>,
    /// The windows' start timestamps and alert times (`REQ-SW-13`). In memory.
    window_memory: std::sync::Mutex<WindowMemory>,
    /// When a `burned` deposit's settlement last logged why it was held back,
    /// by deposit and reason (`sweeper_swept.rs`): at most hourly. In memory.
    settle_holds: std::sync::Mutex<HashMap<(String, &'static str), std::time::Instant>>,
    /// The parts `cctp_unminted` is open for, and when it was last raised
    /// (`REQ-SW-18`, `sweeper_unminted.rs`). In memory.
    unminted: std::sync::Mutex<unminted_leg::Unminted>,
    /// Test-only: the `eth_getCode` reads of the sender check made so far.
    #[cfg(test)]
    code_reads: std::sync::atomic::AtomicU64,
    /// Test-only: how many per-deposit reads of `cctp_parts` the sweeper made.
    #[cfg(test)]
    parts_reads: std::sync::atomic::AtomicU64,
}

/// Where a test may stop a pass, as if the process died there.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CrashPoint {
    /// After the intent row is written, before anything is signed.
    AfterIntentCreated,
    /// After the signed transaction is stored, before it is broadcast.
    AfterSigned,
    /// After a reverted burn's part is abandoned, before its intent ends.
    PartAbandonedIntentOpen,
}

/// How long to wait after a faucet top-up before reading the balance again.
/// A static so tests can set it to zero.
pub(crate) static FUNDING_SETTLE_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(2000);

fn funding_settle() -> Duration {
    Duration::from_millis(FUNDING_SETTLE_MS.load(std::sync::atomic::Ordering::Relaxed))
}

use crate::traits::Service;
use async_trait::async_trait;

#[async_trait]
impl Service for Sweeper {
    async fn run(&self) {
        self.log_deposit_queue("startup").await;
        let mut cycle: u64 = 0;
        loop {
            if let Err(e) = self.process_deposits().await {
                error!("[{}] Error in sweeper loop: {:?}", self.chain.name, e);
            }
            cycle += 1;
            if cycle.is_multiple_of(QUEUE_LOG_INTERVAL_CYCLES) {
                self.log_deposit_queue("periodic").await;
            }
            sleep(Duration::from_secs(self.chain.poll_interval)).await;
        }
    }
}

const MAX_ZERO_BALANCE_RETRIES: u64 = 10;
const MAX_SWEEP_RETRIES: u64 = 5;
/// Waiting passes before an underpriced sweep is re-signed at its nonce.
const REPRICE_AFTER_PASSES: u64 = 10;
/// Blocks a sweep's nonce must have been used, with no receipt for any of our
/// hashes, before the deposits go to review: receipt indexing on a public or
/// load-balanced RPC can lag the nonce for a while. The window also needs
/// `GONE_SECS_TO_REVIEW` seconds, so a fast chain does not shorten it.
const GONE_BLOCKS_TO_REVIEW: u64 = 64;
/// 64 blocks of 2 s: the least time the nonce must have been used (REQ-SW-13).
const GONE_SECS_TO_REVIEW: u64 = 128;
/// When a window's timestamps cannot be read: `sweep_stuck` after this many
/// times its blocks, and a close on blocks alone after `WINDOW_FALLBACK_FACTOR`.
const WINDOW_ALERT_FACTOR: u64 = 2;
const WINDOW_FALLBACK_FACTOR: u64 = 10;
const WINDOW_ALERT_REPEAT: Duration = Duration::from_secs(3600);

/// Which window is being judged: its kind (`review`, `watch`, `relay`), its
/// intent's id and the deposit it names in logs.
pub(super) struct Window<'a> {
    pub kind: &'static str,
    pub id: i64,
    pub deposit: &'a str,
}

/// What the windows remember between passes. In memory, no migration.
#[derive(Default)]
pub(super) struct WindowMemory {
    /// The start block's timestamp, by window kind, intent and start block.
    starts: HashMap<(&'static str, i64, u64), u64>,
    /// When `sweep_stuck` was last raised for a window.
    alerted: HashMap<(&'static str, i64), std::time::Instant>,
}
/// How long a `review_gone` intent keeps being watched for a late receipt before
/// its review is final (and the operator may release the deposits). The watch
/// also needs `GONE_WATCH_SECS` seconds.
const GONE_WATCH_BLOCKS: u64 = 5_000;
/// 5,000 blocks of 2 s (REQ-SW-13).
const GONE_WATCH_SECS: u64 = 10_000;
/// Seconds a sweep may sit unmined with its nonce free before `sweep_stuck`.
const STUCK_AFTER_SECS: u64 = 30 * 60;
/// Outbox key (the `event` column) of the copy of `deposit_swept` sent to a
/// target's `notify_url`. The payload's own `event` is still `deposit_swept`.
pub(crate) const NOTIFY_EVENT_KEY: &str = "deposit_swept:notify";
/// An intent's `token_address` for the native coin.
const NATIVE_TOKEN: &str = "native";
const QUEUE_LOG_INTERVAL_CYCLES: u64 = 60;

fn is_permanent_sweep_error(err_debug: &str) -> bool {
    let s = err_debug.to_ascii_lowercase();
    s.contains("buffer overrun") || s.contains("deserializ")
}

#[cfg(test)]
pub(crate) fn is_transient_funding_error_for_tests(s: &str) -> bool {
    is_transient_funding_error(s)
}

fn is_transient_funding_error(err_debug: &str) -> bool {
    let s = err_debug.to_ascii_lowercase();
    s.contains("faucet has insufficient balance")
        || s.contains("insufficient native balance for gas")
        || s.contains("still insufficient balance after faucet")
        || s.contains("faucet top-up receipt timed out")
        || s.contains("faucet top-up pending")
}

impl Sweeper {
    pub fn new(
        chain: ChainConfig,
        deliverer: Arc<WebhookDeliverer>,
        db: Db,
        wallet: Wallet,
        provider: RootProvider<BoxTransport>,
        faucet: Arc<Faucet>,
    ) -> Self {
        Self {
            chain,
            deliverer,
            db,
            wallet,
            provider,
            faucet,
            #[cfg(test)]
            crash_at: std::sync::Mutex::new(None),
            stuck_after_passes: std::sync::atomic::AtomicU64::new(0),
            destinations: HashMap::new(),
            destination_offsets: HashMap::new(),
            pass_reads: std::sync::Mutex::new(HashMap::new()),
            cctp_config_raised: std::sync::Mutex::new(HashMap::new()),
            tokens_with_parts: std::sync::Mutex::new(HashSet::new()),
            sender_endpoints: Vec::new(),
            sender_unchecked: std::sync::Mutex::new(HashMap::new()),
            attestation: None,
            attest_polls: std::sync::Mutex::new(HashMap::new()),
            mint_lookup: std::sync::Mutex::new(mint_leg::MintLookup::default()),
            relayer: None,
            relay_memory: std::sync::Mutex::new(relay_leg::RelayMemory::default()),
            window_memory: std::sync::Mutex::new(WindowMemory::default()),
            settle_holds: std::sync::Mutex::new(HashMap::new()),
            unminted: std::sync::Mutex::new(unminted_leg::Unminted::default()),
            #[cfg(test)]
            code_reads: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            parts_reads: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The provider of a `cctp_burn` target's destination network, and that
    /// network's `block_offset_from_head` (its detection height, `REQ-DT-7`).
    pub fn with_destination(
        mut self,
        name: &str,
        provider: RootProvider<BoxTransport>,
        block_offset_from_head: u64,
    ) -> Self {
        self.destinations.insert(name.to_string(), provider);
        self.destination_offsets
            .insert(name.to_string(), block_offset_from_head);
        self
    }

    /// The network's endpoints for the sender check, one provider each
    /// (`REQ-SW-17`); the check reads on the first two.
    pub fn with_sender_endpoints(mut self, endpoints: Vec<RootProvider<BoxTransport>>) -> Self {
        self.sender_endpoints = endpoints;
        self
    }

    fn stuck_after(&self) -> u64 {
        let set = self
            .stuck_after_passes
            .load(std::sync::atomic::Ordering::Relaxed);
        if set > 0 {
            return set;
        }
        (STUCK_AFTER_SECS / self.chain.poll_interval.max(1)).max(1)
    }

    #[cfg(test)]
    pub(crate) fn set_stuck_after_passes(&self, passes: u64) {
        self.stuck_after_passes
            .store(passes, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn set_crash(&self, point: Option<CrashPoint>) {
        *self.crash_at.lock().unwrap() = point;
    }

    /// Fails once, at the armed point, in tests; free in production.
    #[cfg(test)]
    fn crash_if(&self, point: CrashPoint) -> Result<()> {
        let mut armed = self.crash_at.lock().unwrap();
        if *armed == Some(point) {
            *armed = None;
            return Err(anyhow::anyhow!("test crash at {point:?}"));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn process_deposits_once(&self) -> Result<()> {
        self.process_deposits().await
    }

    /// Test helper: several passes in a row (a sweep is sent in one pass and its
    /// receipt read in the next).
    #[cfg(test)]
    pub(crate) async fn process_deposits_n(&self, n: usize) -> Result<()> {
        for _ in 0..n {
            self.process_deposits().await?;
        }
        Ok(())
    }

    async fn log_deposit_queue(&self, reason: &str) {
        let chain_name = self.chain.name.clone();
        match self
            .db
            .blocking(move |db| db.deposit_queue_counts(&chain_name))
            .await
        {
            Ok(counts) => {
                if counts.has_pending() {
                    info!(
                        "[{}] Sweeper queue ({reason}): native detected={}, native failed={}, erc20 detected={}, erc20 failed={}, erc20 needs_review={}, erc20 burned={}",
                        self.chain.name,
                        counts.native_detected,
                        counts.native_failed,
                        counts.erc20_detected,
                        counts.erc20_failed,
                        counts.erc20_needs_review,
                        counts.erc20_burned
                    );
                }
            }
            Err(e) => {
                error!(
                    "[{}] Failed to read deposit queue counts: {:?}",
                    self.chain.name, e
                );
            }
        }
    }

    async fn process_deposits(&self) -> Result<()> {
        // REQ-SW-16: the pre-burn reads are made once per pass.
        self.pass_reads.lock().unwrap().clear();
        self.refresh_tokens_with_parts().await?;
        self.prune_sender_unchecked().await?;
        self.recheck_review_gone().await?;
        let chain_name = self.chain.name.clone();
        let (erc20, native, open) = {
            let c = chain_name.clone();
            let erc20 = self
                .db
                .blocking(move |db| db.get_detected_erc20_deposits(&c))
                .await?;
            let c = chain_name.clone();
            let native = self
                .db
                .blocking(move |db| db.get_detected_deposits(&c))
                .await?;
            let c = chain_name.clone();
            let open = self
                .db
                .blocking(move |db| db.all_pending_sweep_intents(&c))
                .await?;
            (erc20, native, open)
        };
        // Everything is planned per deposit address: nonces are per address, so
        // is the rule of one open intent. Addresses with only an open intent (its
        // deposits failed, say) are included so that intent still gets resolved.
        let mut regs: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        regs.extend(erc20.iter().map(|d| d.account_id.clone()));
        regs.extend(native.iter().map(|(_, reg, _)| reg.clone()));
        regs.extend(open.iter().map(|i| i.account_id.clone()));
        for reg in regs {
            if let Err(e) = self.process_address(&reg).await {
                #[cfg(test)]
                if e.to_string().contains("test crash") {
                    return Err(e);
                }
                warn!(
                    "[{}] address {reg} skipped this pass: {:?}",
                    self.chain.name, e
                );
            }
        }
        // REQ-SW-18: burned parts are attested (and attested ones renewed);
        // a part's trouble never fails the pass.
        if let Err(e) = self.attest_parts().await {
            warn!("[{}] attestation pass failed: {:?}", self.chain.name, e);
        }
        // REQ-SW-18: attested parts' mints are looked for on the destination,
        // after attestation so a part attested this pass is looked for at once.
        if let Err(e) = self.find_mints().await {
            warn!("[{}] mint lookup pass failed: {:?}", self.chain.name, e);
        }
        // REQ-WH-12: a burned deposit whose every part is now minted is swept,
        // with its deposit_swept 1.1.0, in one transaction (REQ-WH-7).
        if let Err(e) = self.settle_minted_deposits().await {
            warn!(
                "[{}] settling minted deposits failed: {:?}",
                self.chain.name, e
            );
        }
        // REQ-SW-18, REQ-OB-4: a part in flight an hour after its burn was
        // accepted, with no passed mint, raises `cctp_unminted`, then hourly.
        if let Err(e) = self.raise_unminted().await {
            warn!(
                "[{}] the cctp_unminted check failed: {:?}",
                self.chain.name, e
            );
        }
        // REQ-SW-18: on a `cctp_burn` destination, the relayer relays the
        // attested parts nobody has relayed; nothing on any other network.
        if let Err(e) = self.relay_parts().await {
            warn!("[{}] relay pass failed: {:?}", self.chain.name, e);
        }
        Ok(())
    }

    /// One address, one pass: resolve its open intent, and only if there is none
    /// left plan at most one new send (an ERC-20 part or the native coin).
    async fn process_address(&self, reg: &str) -> Result<()> {
        let (derivation_index, address_str, webhook_url) = {
            let r = reg.to_string();
            self.db
                .blocking(move |db| db.get_account_by_id(&r))
                .await?
                .ok_or_else(|| anyhow::anyhow!("Account not found"))?
        };
        let address = Address::from_str(&address_str)?;

        // 1. An open intent owns the address (and its nonce) until resolved.
        let open = {
            let (c, r) = (self.chain.name.clone(), reg.to_string());
            self.db
                .blocking(move |db| db.open_sweep_intent(&c, &r))
                .await?
        };
        if let Some(intent) = open {
            if self.resolve_intent(&intent, &address_str, address).await? == Resolution::Open {
                return Ok(());
            }
        }

        // 2. Plan from what is detected now (resolution may have settled or
        // sent deposits to review).
        let chain_name = self.chain.name.clone();
        let erc20: Vec<Erc20Deposit> = {
            let c = chain_name.clone();
            self.db
                .blocking(move |db| db.get_detected_erc20_deposits(&c))
                .await?
                .into_iter()
                .filter(|d| d.account_id == reg)
                .collect()
        };
        let native: Vec<(String, String, String)> = {
            let c = chain_name.clone();
            self.db
                .blocking(move |db| db.get_detected_deposits(&c))
                .await?
                .into_iter()
                .filter(|(_, r, _)| r == reg)
                .collect()
        };

        // Deposits of an intent still watched for a late receipt are never
        // planned, whatever their status says: their sweep may yet turn out to
        // have landed.
        let watched: std::collections::HashSet<String> = {
            let (c, r) = (self.chain.name.clone(), reg.to_string());
            self.db
                .blocking(move |db| db.sweep_intents_in_state(&c, "review_gone"))
                .await?
                .into_iter()
                .filter(|i| i.account_id == r)
                .flat_map(|i| i.keys)
                .collect()
        };
        let erc20: Vec<Erc20Deposit> = erc20
            .into_iter()
            .filter(|d| !watched.contains(&d.key))
            .collect();
        let native: Vec<(String, String, String)> = native
            .into_iter()
            .filter(|(k, _, _)| !watched.contains(k))
            .collect();

        let signer = self.wallet.get_signer(derivation_index)?;
        let wallet = alloy::network::EthereumWallet::from(signer);

        // Each token's deposits, grouped by where they go, in the order their
        // first deposit arrived.
        let mut plans: Vec<Plan> = Vec::new();
        for deposit in erc20 {
            if !self.chain.is_token_allowed(&deposit.token_address) {
                info!(
                    "[{}] Skipping non-allowlisted ERC20 deposit: key={}, token={}",
                    self.chain.name, deposit.key, deposit.token_address
                );
                self.fail_keys(std::slice::from_ref(&deposit.key)).await?;
                continue;
            }
            let client = self.chain.held_client(&webhook_url);
            if client.is_some_and(|c| c.holds_sender(deposit.from_address.as_deref())) {
                // REQ-CL-5: a listed sender's deposit is never released.
                self.send_to_review(
                    std::slice::from_ref(&deposit.key),
                    "held_sender",
                    None,
                    false,
                )
                .await?;
                continue;
            }
            // REQ-CL-9: a released deposit goes to its release's destination, on
            // its own, whatever the configuration says now.
            let release = {
                let (c, k) = (self.chain.name.clone(), deposit.key.clone());
                self.db.blocking(move |db| db.get_release(&c, &k)).await?
            };
            if let Some(release) = release {
                let token = deposit.token_address.to_lowercase();
                let target = self.release_target(&token, &release.to_address);
                info!(
                    "[{}] ERC20 deposit {} released by client {} (operation {}) to {}",
                    self.chain.name,
                    deposit.key,
                    release.client,
                    release.operation_id,
                    release.to_address
                );
                plans.push(Plan {
                    token,
                    release: true,
                    route: None,
                    target,
                    deposits: vec![deposit],
                });
                continue;
            }
            if let Some(client) = client {
                // REQ-CL-4: held for its client, whatever the token's target
                // says, until the client commands a sweep (REQ-CL-8).
                debug!(
                    "[{}] Holding ERC20 deposit {} for client {}",
                    self.chain.name, deposit.key, client.name
                );
                continue;
            }
            let token_target = self.chain.target_for_token(&deposit.token_address);
            // REQ-SW-2, REQ-SW-19: a cctp_burn token's deposit goes where its
            // stored route says, or, while none is stored, where its
            // registration routes now. Nothing is stored here: a route is
            // stored only when a sweep is planned, never for a held deposit.
            let (route, target) = if token_target.kind == TargetKind::CctpBurn {
                let (c, k, url) = (
                    self.chain.name.clone(),
                    deposit.key.clone(),
                    webhook_url.clone(),
                );
                let t = token_target.clone();
                self.db
                    .blocking(move |db| {
                        crate::cctp_routes::release_deposit_target(db, &c, &k, &t, &url)
                            .map(|(route, target)| (route, target.clone()))
                    })
                    .await?
            } else {
                (None, token_target)
            };
            if route == Some(Route::CctpBurn) && self.mark_burned_if_covered(&deposit).await? {
                // Amendment 0008 A2: nothing left to burn and its parts in
                // flight: `burned`. It leaves the plan; its `deposit_swept`
                // 1.1.0 is sent once every part's mint passes (REQ-WH-12).
                continue;
            }
            if route != Some(Route::CctpBurn)
                && self.may_have_parts(&deposit.token_address)
                && self.deposit_has_part(&deposit.key).await?
            {
                // INV-5: a deposit with a cctp_burn part (burning, or burned and
                // not yet minted) is planned by the source leg only, whatever the
                // configuration now says. REQ-SW-19 refuses such a change at load.
                warn!(
                    "[{}] ERC20 deposit {} has a cctp_burn part but routes to {} now; not planned",
                    self.chain.name,
                    deposit.key,
                    route.map_or("its token's target", |r| r.as_str())
                );
                continue;
            }
            if target.kind == TargetKind::Hold {
                // REQ-SW-6: detected and notified, never swept; a later change of
                // the target's kind releases it. Under a cctp_burn target this is
                // `others = "hold"`, and no route is stored (REQ-SW-19).
                info!(
                    "[{}] Holding ERC20 deposit {} (token {} target is hold{})",
                    self.chain.name,
                    deposit.key,
                    deposit.token_address,
                    if route.is_some() { ", via others" } else { "" }
                );
                continue;
            }
            let token = deposit.token_address.to_lowercase();
            match plans
                .iter_mut()
                .find(|p| !p.release && p.token == token && p.route == route)
            {
                Some(plan) => plan.deposits.push(deposit),
                None => plans.push(Plan {
                    token,
                    release: false,
                    route,
                    target,
                    deposits: vec![deposit],
                }),
            }
        }

        // Tokens first, in the order their deposits arrived, then the native
        // coin. The first send ends the pass for this address: a long split of
        // one token holds back the address's other tokens and its native sweep.
        for plan in &plans {
            let outcome = match plan.route {
                Some(Route::CctpBurn) => {
                    // Deposits of the same token on the others route (only after
                    // a change of `clients`) keep their funds reserved.
                    let others: Vec<Erc20Deposit> = plans
                        .iter()
                        // So do released deposits of the token (REQ-CL-9).
                        .filter(|p| {
                            p.token == plan.token && (p.route == Some(Route::Others) || p.release)
                        })
                        .flat_map(|p| p.deposits.clone())
                        .collect();
                    self.plan_cctp(
                        reg,
                        &address_str,
                        address,
                        &wallet,
                        &webhook_url,
                        plan.deposits.clone(),
                        &others,
                    )
                    .await?
                }
                Some(Route::Others) => {
                    let whole_balance = !(plan.target.per_sender || plan.target.per_transfer);
                    let burning = plans
                        .iter()
                        .any(|p| p.token == plan.token && p.route == Some(Route::CctpBurn));
                    let releasing = plans.iter().any(|p| p.release && p.token == plan.token);
                    if whole_balance && (burning || releasing) {
                        // A whole-balance sweep would take the burn route's or a
                        // released deposit's funds.
                        warn!(
                            "[{}] {} deposit(s) of {} route to others, a whole-balance target, while \
                             others of the address route to cctp_burn or are released: not swept",
                            self.chain.name,
                            plan.deposits.len(),
                            plan.token
                        );
                        continue;
                    }
                    if !self
                        .store_others_routes(&webhook_url, &plan.deposits)
                        .await?
                    {
                        continue;
                    }
                    self.plan_pair(
                        reg,
                        &address_str,
                        address,
                        &wallet,
                        &plan.target,
                        plan.deposits.clone(),
                    )
                    .await?
                }
                None => {
                    let whole_balance = !(plan.target.per_sender || plan.target.per_transfer);
                    if !plan.release
                        && whole_balance
                        && plans.iter().any(|p| p.release && p.token == plan.token)
                    {
                        // A whole-balance sweep would take a released deposit's funds.
                        warn!(
                            "[{}] {} deposit(s) of {} route to a whole-balance target while a \
                             release of the address is open: not swept",
                            self.chain.name,
                            plan.deposits.len(),
                            plan.token
                        );
                        continue;
                    }
                    self.plan_pair(
                        reg,
                        &address_str,
                        address,
                        &wallet,
                        &plan.target,
                        plan.deposits.clone(),
                    )
                    .await?
                }
            };
            if outcome == Outcome::Sent {
                return Ok(());
            }
        }
        if !native.is_empty() {
            self.plan_native(reg, &address_str, address, &wallet, native)
                .await?;
        }
        Ok(())
    }

    /// Sweeps sent to review because their nonce was used and no receipt showed
    /// are still watched: a receipt that was only late settles them through the
    /// normal path, and their deposits go back to `detected` (they were never
    /// really lost). After `GONE_WATCH_BLOCKS` blocks and `GONE_WATCH_SECS` seconds
    /// with nothing, the review is final.
    async fn recheck_review_gone(&self) -> Result<()> {
        let intents = {
            let c = self.chain.name.clone();
            self.db
                .blocking(move |db| db.sweep_intents_in_state(&c, "review_gone"))
                .await?
        };
        if intents.is_empty() {
            return Ok(());
        }
        // Without the head block the end of the watch cannot be judged this pass;
        // late receipts are still looked for.
        let block = match self.provider.get_block_number().await {
            Ok(b) => Some(b),
            Err(e) => {
                warn!(
                    "[{}] watched sweeps: block number unavailable: {e:?}",
                    self.chain.name
                );
                None
            }
        };
        // Each intent on its own: one RPC error or damaged record must not stop
        // the others, nor the sweeping that follows.
        for intent in intents {
            if let Err(e) = self.recheck_one_gone(&intent, block).await {
                #[cfg(test)]
                if e.to_string().contains("test crash") {
                    return Err(e);
                }
                warn!(
                    "[{}] watched sweep {} skipped this pass: {:?}",
                    self.chain.name, intent.id, e
                );
            }
        }
        Ok(())
    }

    /// REQ-SW-13: a window counted in blocks ends only when `blocks` blocks have
    /// passed from `from` to the head AND the seconds between the timestamp of
    /// `from` and that of the latest block are at least `secs`, so a chain with
    /// fast blocks does not shorten it. The timestamps are read only once the
    /// block count is reached. If a read fails (or a block is not served), the
    /// window is not over this pass, with two bounds: after `WINDOW_ALERT_FACTOR`
    /// times the blocks it raises `sweep_stuck` (hourly), and after
    /// `WINDOW_FALLBACK_FACTOR` times the blocks it ends on blocks alone.
    pub(super) async fn window_over(
        &self,
        w: &Window<'_>,
        from: u64,
        head: u64,
        blocks: u64,
        secs: u64,
    ) -> bool {
        let passed = head.saturating_sub(from);
        if passed < blocks {
            return false;
        }
        let over = match self.window_elapsed(w, from).await {
            Ok((latest, elapsed)) => latest.saturating_sub(from) >= blocks && elapsed >= secs,
            Err(e) => {
                warn!(
                    "[{}] {} window of {}: timestamps unavailable, window stays open: {e:?}",
                    self.chain.name, w.kind, w.deposit
                );
                if passed >= blocks.saturating_mul(WINDOW_FALLBACK_FACTOR) {
                    warn!(
                        "[{}] {} window of {}: {passed} blocks with no readable timestamp, closing on blocks alone",
                        self.chain.name, w.kind, w.deposit
                    );
                    true
                } else {
                    if passed >= blocks.saturating_mul(WINDOW_ALERT_FACTOR) {
                        self.alert_window_unreadable(w, passed);
                    }
                    false
                }
            }
        };
        if over {
            let mut m = self.window_memory.lock().unwrap();
            m.starts.remove(&(w.kind, w.id, from));
            m.alerted.remove(&(w.kind, w.id));
        }
        over
    }

    /// Seconds from block `from` to the latest block, and the latest block's
    /// own number. The latest block is fetched once and its own number and
    /// timestamp are used: asking for the head's number again can return null on
    /// a load-balanced RPC. The start's timestamp is kept in memory, by intent
    /// and start block, so it is read once.
    async fn window_elapsed(&self, w: &Window<'_>, from: u64) -> Result<(u64, u64)> {
        use alloy::eips::BlockNumberOrTag;
        let key = (w.kind, w.id, from);
        let cached = self.window_memory.lock().unwrap().starts.get(&key).copied();
        let start = match cached {
            Some(t) => t,
            None => {
                let t = self
                    .provider
                    .get_block_by_number(BlockNumberOrTag::Number(from), false)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!("block {from} is not available from this endpoint")
                    })?
                    .header
                    .timestamp;
                self.window_memory.lock().unwrap().starts.insert(key, t);
                t
            }
        };
        let latest = self
            .provider
            .get_block_by_number(BlockNumberOrTag::Latest, false)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("the latest block is not available from this endpoint")
            })?;
        let number = latest
            .header
            .number
            .ok_or_else(|| anyhow::anyhow!("the latest block has no number"))?;
        Ok((number, latest.header.timestamp.saturating_sub(start)))
    }

    /// `sweep_stuck` (the closest existing kind) for a window whose timestamps
    /// cannot be read although its blocks passed twice over; hourly.
    fn alert_window_unreadable(&self, w: &Window<'_>, passed: u64) {
        let now = std::time::Instant::now();
        {
            let mut m = self.window_memory.lock().unwrap();
            if let Some(t) = m.alerted.get(&(w.kind, w.id)) {
                if now.duration_since(*t) < WINDOW_ALERT_REPEAT {
                    return;
                }
            }
            m.alerted.insert((w.kind, w.id), now);
        }
        error!(
            "EVMHOT_ALERT kind=sweep_stuck network={} deposit={}:{} tx=- ({} window: {passed} blocks passed, block timestamps unreadable; closes on blocks alone at {}x)",
            self.chain.name, self.chain.name, w.deposit, w.kind, WINDOW_FALLBACK_FACTOR
        );
    }

    async fn recheck_one_gone(&self, intent: &SweepIntent, block: Option<u64>) -> Result<()> {
        let (tx, receipt) = match self.find_final_receipt(intent).await? {
            Found::Receipt(tx, receipt) => (tx, receipt),
            // A burn or approval receipt above the detection height waits.
            Found::NotFinal => return Ok(()),
            Found::None => {
                // `gone_block` is when the review began (set with the state).
                if let Some(block) = block {
                    let w = Window {
                        kind: "watch",
                        id: intent.id,
                        deposit: intent.keys.first().map_or("-", |k| k.as_str()),
                    };
                    if self
                        .window_over(
                            &w,
                            intent.gone_block,
                            block,
                            GONE_WATCH_BLOCKS,
                            GONE_WATCH_SECS,
                        )
                        .await
                    {
                        let id = intent.id;
                        self.db
                            .blocking(move |db| db.move_sweep_intent(id, "review_gone", "review"))
                            .await?;
                        // The review is final: a burn part of it stops counting
                        // as committed (it never showed a receipt). The intent
                        // ends first here, because until it does a late receipt
                        // may still show the burn; a stop between the two writes
                        // leaves a `burning` part under a `review` intent, which
                        // the source leg's healer abandons.
                        self.abandon_burn_part(intent).await?;
                    }
                }
                return Ok(());
            }
        };
        let address = Address::from_str(&intent.address)?;
        warn!(
            "[{}] sweep {} was reviewed as lost but has a receipt: resolving it",
            self.chain.name, tx.hash
        );
        // The release of the deposits (and of any `balance_shortfall` that
        // followed from their reserved amount) is part of the settlement.
        let address_str = intent.address.clone();
        let settled = self
            .apply_receipt(intent, &tx, &receipt, &address_str, address)
            .await?;
        if settled {
            self.alert_self_resolved(intent, &tx.hash).await?;
        }
        Ok(())
    }

    /// Before an operator retry: read, now, the receipts of every transaction
    /// ever signed for the deposits' reviewed or closed intents. The watch on a
    /// "nonce used" verdict ends after a while, and a retry of a sweep that really
    /// landed would make its amount owed again.
    ///
    /// - a successful receipt with the planned `Transfer`: the sweep is recorded
    ///   (the next pass sends `deposit_swept`), the deposits are released, and
    ///   `review_self_resolved` is raised: the retry is answered as settled;
    /// - a successful receipt without it: the retry is refused;
    /// - nothing landed: the retry may go ahead.
    pub(crate) async fn settle_landed_before_retry(
        &self,
        keys: &[String],
        native: bool,
    ) -> Result<RetryGate> {
        for state in ["review", "review_gone", "closed_by_operator"] {
            let intents = {
                let c = self.chain.name.clone();
                self.db
                    .blocking(move |db| db.sweep_intents_in_state(&c, state))
                    .await?
            };
            for intent in intents
                .into_iter()
                .filter(|i| i.keys.iter().any(|k| keys.contains(k)))
                .filter(|i| (i.token_address == NATIVE_TOKEN) == native)
            {
                let address = Address::from_str(&intent.address)?;
                let kind = cctp_leg::kind(&intent);
                for tx in intent.txs.iter().rev() {
                    let hash = alloy::primitives::TxHash::from_str(&tx.hash)?;
                    let Some(receipt) = self.provider.get_transaction_receipt(hash).await? else {
                        continue;
                    };
                    if kind == Some(cctp_leg::CctpKind::Burn) {
                        // REQ-SW-16: a burn's receipt above the detection height, a
                        // revert included, is not final: a reorganisation can turn
                        // it into a success. Nothing is retried on it.
                        let height = self.detection_height().await?;
                        if receipt.block_number.is_none_or(|b| b > height) {
                            return Ok(RetryGate::Refused(format!(
                                "cctp_burn burn {} is mined above the detection height {height}; \
                                 retry once it is buried",
                                tx.hash
                            )));
                        }
                    }
                    if !receipt.inner.status() {
                        continue; // reverted: nothing moved
                    }
                    match kind {
                        // An approval moves no deposit's funds.
                        Some(cctp_leg::CctpKind::Approve) => continue,
                        // A burn that landed moved them, whatever its check said: an
                        // operator looks at the chain and the part first (INV-5).
                        Some(cctp_leg::CctpKind::Burn) => {
                            return Ok(RetryGate::Refused(format!(
                                "cctp_burn burn {} landed on chain; check the chain and its part \
                                 before retrying",
                                tx.hash
                            )));
                        }
                        None => {}
                    }
                    if native {
                        // Native deposits carry no coordinate to check.
                        self.settle_native(&intent, &intent.address).await?;
                        self.alert_self_resolved(&intent, &tx.hash).await?;
                        return Ok(RetryGate::Settled(tx.hash.clone()));
                    }
                    let token = Address::from_str(&intent.token_address)?;
                    let to = Address::from_str(&intent.target)?;
                    let planned = U256::from_str(&intent.amount)?;
                    match evaluate_receipt(&receipt, token, address, to, planned) {
                        Verdict::Success(record) => {
                            {
                                let (c, id, ks) =
                                    (self.chain.name.clone(), intent.id, intent.keys.clone());
                                let (account, token) =
                                    (intent.account_id.clone(), intent.token_address.clone());
                                self.db
                                    .blocking(move |db| {
                                        db.settle_reviewed_sweep_intent(
                                            &c, id, &ks, &record, &account, &token,
                                        )
                                    })
                                    .await?;
                            }
                            self.alert_self_resolved(&intent, &tx.hash).await?;
                            return Ok(RetryGate::Settled(tx.hash.clone()));
                        }
                        Verdict::Review(why) => {
                            return Ok(RetryGate::Refused(format!(
                                "sweep {} succeeded on chain but does not match what was planned ({why}); check the chain before retrying",
                                tx.hash
                            )));
                        }
                        Verdict::Reverted => {}
                    }
                }
            }
        }
        Ok(RetryGate::Clear)
    }

    async fn alert_self_resolved(&self, intent: &SweepIntent, tx: &str) -> Result<()> {
        for key in &intent.keys {
            self.alert_once_with_tx(key, "review_self_resolved", tx)
                .await?;
        }
        Ok(())
    }

    /// Whether an intent is still open for the address (after an error mid-send).
    async fn address_has_open_intent(&self, reg: &str) -> Result<bool> {
        let (c, r) = (self.chain.name.clone(), reg.to_string());
        Ok(self
            .db
            .blocking(move |db| db.open_sweep_intent(&c, &r))
            .await?
            .is_some())
    }

    async fn plan_pair(
        &self,
        reg: &str,
        address_str: &str,
        address: Address,
        wallet: &alloy::network::EthereumWallet,
        target: &SweepTarget,
        pair: Vec<Erc20Deposit>,
    ) -> Result<Outcome> {
        let first = &pair[0];
        let first_token = first.token_address.clone();
        let target = target.clone();
        // per_sender and per_transfer sweep what a group is owed, not the balance.
        let owed_mode = target.per_sender || target.per_transfer;
        let token_address = Address::from_str(&first.token_address)?;

        // Deposits of this address and token waiting for a person (review or
        // failed). Their tokens are still at the address.
        let mut blocked = {
            let (c, r, t) = (
                self.chain.name.clone(),
                reg.to_string(),
                first.token_address.clone(),
            );
            self.db
                .blocking(move |db| db.blocking_erc20_deposits(&c, &r, &t))
                .await?
        };
        if !owed_mode && !blocked.is_empty() {
            // A whole-balance sweep would spend their tokens: nothing is swept.
            self.alert_once(&blocked[0].key, "pair_blocked").await?;
            return Ok(Outcome::Idle);
        }

        let mut subgroups: Vec<Vec<Erc20Deposit>> = Vec::new();
        if owed_mode {
            let mut by_sender: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            let mut no_sender: Vec<String> = Vec::new();
            for deposit in pair {
                match &deposit.from_address {
                    // REQ-SW-12: no recorded sender, no refund address: never swept
                    // by this target. Its amount stays reserved.
                    None => no_sender.push(deposit.key.clone()),
                    Some(_) if target.per_transfer => subgroups.push(vec![deposit]),
                    Some(from) => {
                        let sender = from.to_lowercase();
                        match by_sender.get(&sender) {
                            Some(&i) => subgroups[i].push(deposit),
                            None => {
                                by_sender.insert(sender, subgroups.len());
                                subgroups.push(vec![deposit]);
                            }
                        }
                    }
                }
            }
            if !no_sender.is_empty() {
                self.send_to_review(&no_sender, "no_sender", None, false)
                    .await?;
                // Their amounts are reserved from this very pass: read the
                // deposits waiting for a person again, now that these are among them.
                let (c, r, t) = (
                    self.chain.name.clone(),
                    reg.to_string(),
                    first_token.clone(),
                );
                blocked = self
                    .db
                    .blocking(move |db| db.blocking_erc20_deposits(&c, &r, &t))
                    .await?;
            }
            if subgroups.is_empty() {
                return Ok(Outcome::Idle);
            }
            // The balance must cover everything owed on the pair: the live
            // deposits and the ones waiting for a person (reserved). Below that,
            // nothing is swept and nothing is capped: an operator looks.
            let balance = get_token_balance(&self.provider, token_address, address).await?;
            let mut owed_total = U256::ZERO;
            for subgroup in &subgroups {
                owed_total += self.remaining_owed(subgroup).await?;
            }
            owed_total += self.remaining_owed(&blocked).await?;
            if balance < owed_total {
                let keys: Vec<String> = subgroups.iter().flatten().map(|d| d.key.clone()).collect();
                self.send_to_review(&keys, "balance_shortfall", None, false)
                    .await?;
                return Ok(Outcome::Idle);
            }
        } else {
            subgroups.push(pair);
        }

        for subgroup in subgroups {
            match self
                .sweep_subgroup(reg, wallet, address_str, &target, &subgroup)
                .await
            {
                Ok(Outcome::Sent) => return Ok(Outcome::Sent),
                Ok(Outcome::Idle) => {}
                Err(e) => {
                    #[cfg(test)]
                    if e.to_string().contains("test crash") {
                        return Err(e);
                    }
                    self.handle_group_failure(&subgroup, &e).await?;
                    // An error after the intent was written leaves it open: the
                    // address is not planned again until it resolves.
                    if self.address_has_open_intent(reg).await? {
                        return Ok(Outcome::Sent);
                    }
                }
            }
        }
        Ok(Outcome::Idle)
    }

    /// The native coin: one sweep of the whole balance (REQ-SW-11), covering
    /// every detected native deposit of the address.
    async fn plan_native(
        &self,
        reg: &str,
        address_str: &str,
        address: Address,
        wallet: &alloy::network::EthereumWallet,
        deposits: Vec<(String, String, String)>,
    ) -> Result<Outcome> {
        let blocked = {
            let (c, r) = (self.chain.name.clone(), reg.to_string());
            self.db
                .blocking(move |db| db.blocking_native_deposits(&c, &r))
                .await?
        };
        if let Some(key) = blocked.first() {
            self.alert_once(key, "pair_blocked").await?;
            return Ok(Outcome::Idle);
        }
        let result = self
            .send_native(reg, address_str, address, wallet, &deposits)
            .await;
        match result {
            Ok(()) => Ok(Outcome::Sent),
            Err(e) => {
                #[cfg(test)]
                if e.to_string().contains("test crash") {
                    return Err(e);
                }
                let err_str = format!("{e:?}");
                if is_transient_funding_error(&err_str) {
                    warn!(
                        "[{}] Native deposits of {reg} waiting for faucet funding: {err_str}",
                        self.chain.name
                    );
                } else {
                    error!(
                        "[{}] Failed to sweep native deposits of {reg}: {err_str}",
                        self.chain.name
                    );
                    // REQ-SW-4 for the native coin: a sweep that keeps failing
                    // (a treasury that reverts, say) goes to review instead of
                    // burning gas or faucet funds forever.
                    let keys: Vec<String> = deposits.iter().map(|(tx, _, _)| tx.clone()).collect();
                    self.record_native_failure(&keys, &err_str).await?;
                }
                if self.address_has_open_intent(reg).await? {
                    return Ok(Outcome::Sent);
                }
                Ok(Outcome::Idle)
            }
        }
    }

    async fn send_native(
        &self,
        reg: &str,
        address_str: &str,
        address: Address,
        wallet: &alloy::network::EthereumWallet,
        deposits: &[(String, String, String)],
    ) -> Result<()> {
        let to_address = Address::from_str(&self.chain.treasury_address)?;
        let mut balance = self.provider.get_balance(address).await?;
        // The gas a native transfer needs depends on the treasury (a contract's
        // receive function can cost more than 21,000, or revert): ask the node.
        // A revert here costs nothing; the failures are counted instead.
        let estimated = self
            .provider
            .estimate_gas(
                &TransactionRequest::default()
                    .with_from(address)
                    .with_to(to_address),
            )
            .await?;
        let gas_limit: u128 = estimated + estimated / 10;
        let fees = self.provider.estimate_eip1559_fees(None).await?;
        let gas_cost = U256::from(gas_limit) * U256::from(fees.max_fee_per_gas);
        let gas_cost_with_buffer = gas_cost + (gas_cost / U256::from(10));

        if balance <= gas_cost_with_buffer {
            match self.faucet.fund_new_address(address_str).await {
                Ok(_) => {
                    sleep(funding_settle()).await;
                    balance = self.provider.get_balance(address).await?;
                    if balance <= gas_cost_with_buffer {
                        return Err(anyhow::anyhow!(
                            "Still insufficient balance after faucet funding"
                        ));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let value = balance - gas_cost_with_buffer;
        let keys: Vec<String> = deposits.iter().map(|(tx, _, _)| tx.clone()).collect();
        let intent_id = self
            .create_intent(
                reg,
                address_str,
                NATIVE_TOKEN,
                &keys,
                0,
                &value.to_string(),
                &to_address.to_string(),
            )
            .await?;
        #[cfg(test)]
        self.crash_if(CrashPoint::AfterIntentCreated)?;
        let nonce = self.next_nonce(reg, address).await?;
        let request = TransactionRequest::default()
            .with_from(address)
            .with_to(to_address)
            .with_value(value)
            .with_gas_limit(gas_limit)
            .with_nonce(nonce)
            .with_chain_id(self.chain.chain_id)
            .with_max_fee_per_gas(fees.max_fee_per_gas)
            .with_max_priority_fee_per_gas(fees.max_priority_fee_per_gas);
        self.sign_store_broadcast(intent_id, nonce, request, wallet)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_intent(
        &self,
        reg: &str,
        address_str: &str,
        token: &str,
        keys: &[String],
        part_index: u64,
        amount: &str,
        target: &str,
    ) -> Result<i64> {
        self.create_intent_in_group(
            reg,
            address_str,
            token,
            keys,
            part_index,
            amount,
            target,
            None,
        )
        .await
    }

    /// `create_intent`, with what kind of `cctp_burn` transaction it is (an
    /// approval or a burn) named in its group key.
    #[allow(clippy::too_many_arguments)]
    async fn create_intent_in_group(
        &self,
        reg: &str,
        address_str: &str,
        token: &str,
        keys: &[String],
        part_index: u64,
        amount: &str,
        target: &str,
        cctp: Option<cctp_leg::CctpKind>,
    ) -> Result<i64> {
        let mut group_key = format!("{reg}|{}", token.to_lowercase());
        if let Some(kind) = cctp {
            group_key.push('|');
            group_key.push_str(kind.group());
        }
        let new = NewSweepIntent {
            chain: self.chain.name.clone(),
            account_id: reg.to_string(),
            address: address_str.to_lowercase(),
            token_address: token.to_string(),
            group_key,
            keys: keys.to_vec(),
            part_index,
            amount: amount.to_string(),
            target: target.to_string(),
        };
        self.db
            .blocking(move |db| db.create_sweep_intent(&new))
            .await
    }

    /// The next nonce for an address: its pending count, but never at or below
    /// the nonce of an intent that already landed (a public RPC's pending count
    /// can be stale).
    async fn next_nonce(&self, reg: &str, address: Address) -> Result<u64> {
        let pending = self
            .provider
            .get_transaction_count(address)
            .block_id(alloy::eips::BlockNumberOrTag::Pending.into())
            .await?;
        let highest = {
            let (c, r) = (self.chain.name.clone(), reg.to_string());
            self.db
                .blocking(move |db| db.highest_landed_intent_nonce(&c, &r))
                .await?
        };
        Ok(highest.map_or(pending, |h| pending.max(h + 1)))
    }

    /// Signs locally, stores the signed transaction on the intent, then
    /// broadcasts it. A broadcast error is not an error here: the intent is open
    /// with its hash and bytes, and the next pass rebroadcasts or resolves it. No
    /// receipt is waited for.
    async fn sign_store_broadcast(
        &self,
        intent_id: i64,
        nonce: u64,
        request: TransactionRequest,
        wallet: &alloy::network::EthereumWallet,
    ) -> Result<()> {
        let max_fee = request.max_fee_per_gas.unwrap_or_default();
        let max_priority = request.max_priority_fee_per_gas.unwrap_or_default();
        let envelope = request
            .build(wallet)
            .await
            .map_err(|e| anyhow::anyhow!("failed to sign the sweep: {e}"))?;
        let tx = IntentTx {
            hash: envelope.tx_hash().to_string(),
            raw: alloy::primitives::hex::encode_prefixed(envelope.encoded_2718()),
            max_fee: max_fee.to_string(),
            max_priority: max_priority.to_string(),
        };
        {
            let tx = tx.clone();
            self.db
                .blocking(move |db| db.set_sweep_intent_signed(intent_id, nonce, &tx))
                .await?;
        }
        #[cfg(test)]
        self.crash_if(CrashPoint::AfterSigned)?;
        self.broadcast(&tx).await;
        Ok(())
    }

    /// Broadcasts; returns the node's error, if any. "already known" and a lost
    /// answer both land here: the intent resolves by receipt either way.
    async fn broadcast(&self, tx: &IntentTx) -> Option<String> {
        match alloy::primitives::hex::decode(&tx.raw) {
            Ok(bytes) => match self.provider.send_raw_transaction(&bytes).await {
                Ok(_) => None,
                Err(e) => {
                    warn!(
                        "[{}] broadcast of {} failed: {e:?}",
                        self.chain.name, tx.hash
                    );
                    Some(e.to_string())
                }
            },
            Err(e) => {
                warn!("[{}] stored raw tx unreadable: {e}", self.chain.name);
                Some(e.to_string())
            }
        }
    }

    /// Sends the same signed bytes again. A node that refuses them for lack of gas
    /// (the address paid for earlier transactions since) gets a faucet top-up and
    /// one more try, for a token sweep.
    async fn rebroadcast(
        &self,
        intent: &SweepIntent,
        tx: &IntentTx,
        address_str: &str,
        address: Address,
    ) -> Result<()> {
        let Some(err) = self.broadcast(tx).await else {
            return Ok(());
        };
        if err.to_lowercase().contains("insufficient funds") && intent.token_address != NATIVE_TOKEN
        {
            use alloy::consensus::TxEnvelope;
            use alloy::eips::eip2718::Decodable2718;
            let bytes = alloy::primitives::hex::decode(&tx.raw)?;
            if let TxEnvelope::Eip1559(signed) = TxEnvelope::decode_2718(&mut &bytes[..])? {
                let t = signed.tx();
                self.ensure_gas(address_str, address, t.gas_limit, t.max_fee_per_gas)
                    .await?;
                self.broadcast(tx).await;
            }
        }
        Ok(())
    }

    /// Resolves an open intent. It keeps its nonce for good: it is never
    /// dropped once signed, only settled, failed, or sent to review.
    async fn resolve_intent(
        &self,
        intent: &SweepIntent,
        address_str: &str,
        address: Address,
    ) -> Result<Resolution> {
        if intent.txs.is_empty() {
            if intent.tx_hash.is_some() || intent.raw_tx.is_some() {
                // A signed intent whose transaction list is missing is damage,
                // not "never signed": surface it, never drop it.
                return Err(anyhow::anyhow!(
                    "sweep intent {} was signed but lists no transactions",
                    intent.id
                ));
            }
            // Stopped between writing the intent and signing: nothing exists on
            // any network, so there is nothing to wait for.
            warn!(
                "[{}] sweep intent {} was never signed; dropping it",
                self.chain.name, intent.id
            );
            // A burn never signed never happened: its part is abandoned first,
            // then the intent ends (a stop between the two is applied again).
            self.abandon_burn_part(intent).await?;
            self.finish_intent(intent.id, "dropped").await?;
            return Ok(Resolution::Done);
        }
        match self.find_final_receipt(intent).await? {
            Found::Receipt(tx, receipt) => {
                self.apply_receipt(intent, &tx, &receipt, address_str, address)
                    .await?;
                return Ok(Resolution::Done);
            }
            // REQ-SW-16: a burn or approval mined above the detection height is
            // not acted on, a revert included; the intent stays open and is not
            // sent again while its transaction is mined.
            Found::NotFinal => return Ok(Resolution::Open),
            Found::None => {}
        }
        let nonce = intent
            .nonce
            .ok_or_else(|| anyhow::anyhow!("signed intent {} has no nonce", intent.id))?;
        let newest = intent.txs.last().expect("checked non-empty").clone();
        let latest = self.provider.get_transaction_count(address).await?;
        let id = intent.id;
        if latest > nonce {
            // The nonce is used and none of our hashes has a receipt. Receipt
            // indexing can lag the nonce: look again, and only after a second
            // pass conclude that something outside evmhot used this key.
            match self.find_final_receipt(intent).await? {
                Found::Receipt(tx, receipt) => {
                    self.apply_receipt(intent, &tx, &receipt, address_str, address)
                        .await?;
                    return Ok(Resolution::Done);
                }
                Found::NotFinal => return Ok(Resolution::Open),
                Found::None => {}
            }
            // Judge by elapsed blocks, not passes: the node that answers for the
            // nonce can be ahead of the one that answers for receipts.
            let block = self.provider.get_block_number().await?;
            let first = self
                .db
                .blocking(move |db| db.note_nonce_used_block(id, block))
                .await?;
            let w = Window {
                kind: "review",
                id,
                deposit: intent.keys.first().map_or("-", |k| k.as_str()),
            };
            if self
                .window_over(&w, first, block, GONE_BLOCKS_TO_REVIEW, GONE_SECS_TO_REVIEW)
                .await
            {
                self.send_to_review(
                    &intent.keys,
                    "sweep_review",
                    Some(&newest.hash),
                    intent.token_address == NATIVE_TOKEN,
                )
                .await?;
                // Watched for a late receipt: this verdict can still be wrong.
                // The watch is measured from here, not from the first sighting.
                self.db
                    .blocking(move |db| db.mark_review_gone(id, block))
                    .await?;
                return Ok(Resolution::Done);
            }
            return Ok(Resolution::Open);
        }

        // Not mined, nonce free. Reprice only a transaction the network will not
        // take at its price, after it has waited; otherwise send the same bytes
        // again (an evicted transaction comes back, a known one is a no-op).
        let passes = self
            .db
            .blocking(move |db| db.bump_sweep_intent_passes(id))
            .await?;
        if passes >= self.stuck_after() {
            if let Some(key) = intent.keys.first() {
                self.alert_once_with_tx(key, "sweep_stuck", &newest.hash)
                    .await?;
            }
        }
        let estimate = self.provider.estimate_eip1559_fees(None).await?;
        let held_fee: u128 = newest.max_fee.parse().unwrap_or(0);
        if passes >= REPRICE_AFTER_PASSES && held_fee < estimate.max_fee_per_gas {
            self.reprice(intent, &newest, &estimate, address_str, address)
                .await?;
        } else {
            self.rebroadcast(intent, &newest, address_str, address)
                .await?;
        }
        Ok(Resolution::Open)
    }

    /// Re-signs the intent's transaction at the same nonce with both fee fields
    /// raised by at least 10% (or to the current estimate, whichever is higher),
    /// stores it next to the earlier ones, and broadcasts it. Both can land, but
    /// only one can: they share the nonce.
    async fn reprice(
        &self,
        intent: &SweepIntent,
        newest: &IntentTx,
        estimate: &alloy::providers::utils::Eip1559Estimation,
        address_str: &str,
        address: Address,
    ) -> Result<()> {
        use alloy::consensus::TxEnvelope;
        use alloy::eips::eip2718::Decodable2718;
        let bytes = alloy::primitives::hex::decode(&newest.raw)?;
        let TxEnvelope::Eip1559(signed) = TxEnvelope::decode_2718(&mut &bytes[..])? else {
            return Err(anyhow::anyhow!(
                "stored sweep is not an EIP-1559 transaction"
            ));
        };
        let old = signed.tx().clone();
        let bump = |old: u128| (old * 11).div_ceil(10);
        let max_fee = bump(old.max_fee_per_gas).max(estimate.max_fee_per_gas);
        let priority = bump(old.max_priority_fee_per_gas)
            .max(estimate.max_priority_fee_per_gas)
            .min(max_fee);
        let signer = {
            let r = intent.account_id.clone();
            let (index, _, _) = self
                .db
                .blocking(move |db| db.get_account_by_id(&r))
                .await?
                .ok_or_else(|| anyhow::anyhow!("Account not found"))?;
            self.wallet.get_signer(index)?
        };
        let wallet = alloy::network::EthereumWallet::from(signer);
        let mut value = old.value;
        if intent.token_address == NATIVE_TOKEN {
            // The dearer fee must still fit in the balance the value was cut from.
            let extra = U256::from(old.gas_limit) * U256::from(max_fee - old.max_fee_per_gas);
            value = value.saturating_sub(extra);
        } else {
            // A higher fee needs more gas in the address.
            self.ensure_gas(address_str, address, old.gas_limit, max_fee)
                .await?;
        }
        let alloy::primitives::TxKind::Call(to) = old.to else {
            return Err(anyhow::anyhow!("stored sweep has no recipient"));
        };
        let request = TransactionRequest::default()
            .with_from(address)
            .with_to(to)
            .with_value(value)
            .with_input(old.input.clone())
            .with_gas_limit(old.gas_limit)
            .with_nonce(old.nonce)
            .with_chain_id(self.chain.chain_id)
            .with_max_fee_per_gas(max_fee)
            .with_max_priority_fee_per_gas(priority);
        info!(
            "[{}] repricing sweep intent {} at nonce {} (max fee {} -> {})",
            self.chain.name, intent.id, old.nonce, old.max_fee_per_gas, max_fee
        );
        self.sign_store_broadcast(intent.id, old.nonce, request, &wallet)
            .await
    }

    /// The first stored transaction (newest first) that has a receipt. At most
    /// one of an intent's transactions can land: they share a nonce.
    async fn find_receipt(
        &self,
        intent: &SweepIntent,
    ) -> Result<Option<(IntentTx, TransactionReceipt)>> {
        for tx in intent.txs.iter().rev() {
            let hash = alloy::primitives::TxHash::from_str(&tx.hash)?;
            if let Some(receipt) = self.provider.get_transaction_receipt(hash).await? {
                return Ok(Some((tx.clone(), receipt)));
            }
        }
        Ok(None)
    }

    /// `find_receipt`, gated for the source leg of a `cctp_burn` sweep: a burn's
    /// or an approval's receipt, a revert included, is acted on only once its
    /// block is at or below the detection height (`REQ-SW-16`, §7). A transfer's
    /// receipt is taken as it comes.
    async fn find_final_receipt(&self, intent: &SweepIntent) -> Result<Found> {
        let Some((tx, receipt)) = self.find_receipt(intent).await? else {
            return Ok(Found::None);
        };
        if cctp_leg::kind(intent).is_some() {
            let height = self.detection_height().await?;
            match receipt.block_number {
                Some(block) if block <= height => {}
                _ => {
                    debug!(
                        "[{}] {} is mined above the detection height {height}; waiting",
                        self.chain.name, tx.hash
                    );
                    return Ok(Found::NotFinal);
                }
            }
        }
        Ok(Found::Receipt(tx, Box::new(receipt)))
    }

    /// The detection height (`REQ-DT-7`): the newest block minus the offset.
    async fn detection_height(&self) -> Result<u64> {
        let head = self.provider.get_block_number().await?;
        Ok(head.saturating_sub(self.chain.block_offset_from_head))
    }

    async fn apply_receipt(
        &self,
        intent: &SweepIntent,
        tx: &IntentTx,
        receipt: &TransactionReceipt,
        address_str: &str,
        address: Address,
    ) -> Result<bool> {
        if let Some(kind) = cctp_leg::kind(intent) {
            return self
                .apply_cctp_receipt(intent, kind, tx, receipt, address)
                .await;
        }
        if intent.token_address == NATIVE_TOKEN {
            if !receipt.inner.status() {
                // Reverted: the deposits stay detected and are planned again.
                warn!("[{}] native sweep {} reverted", self.chain.name, tx.hash);
                self.finish_intent(intent.id, "failed").await?;
                self.record_native_failure(
                    &intent.keys,
                    &format!("native sweep reverted: {}", tx.hash),
                )
                .await?;
                return Ok(false);
            }
            self.settle_native(intent, address_str).await?;
            return Ok(true);
        }
        let token = Address::from_str(&intent.token_address)?;
        let to = Address::from_str(&intent.target)?;
        let planned = U256::from_str(&intent.amount)?;
        match evaluate_receipt(receipt, token, address, to, planned) {
            Verdict::Reverted => {
                self.finish_intent(intent.id, "failed").await?;
                self.record_failure(
                    &intent.keys,
                    &format!("sweep transaction reverted (receipt status 0): {}", tx.hash),
                )
                .await?;
                Ok(false)
            }
            Verdict::Review(why) => {
                warn!(
                    "[{}] sweep {} needs review: {why}",
                    self.chain.name, tx.hash
                );
                self.send_to_review(&intent.keys, "sweep_review", Some(&tx.hash), false)
                    .await?;
                self.finish_intent(intent.id, "review").await?;
                Ok(false)
            }
            Verdict::Success(record) => {
                let chain_name = self.chain.name.clone();
                let keys = intent.keys.clone();
                let id = intent.id;
                if intent.reviewed {
                    // A sweep that was given up on: its deposits are released
                    // in the same transaction.
                    let (account, token) =
                        (intent.account_id.clone(), intent.token_address.clone());
                    self.db
                        .blocking(move |db| {
                            db.settle_reviewed_sweep_intent(
                                &chain_name,
                                id,
                                &keys,
                                &record,
                                &account,
                                &token,
                            )
                        })
                        .await?;
                } else {
                    self.db
                        .blocking(move |db| {
                            db.settle_sweep_intent(&chain_name, id, &keys, &record, &[])
                        })
                        .await?;
                }
                Ok(true)
            }
        }
    }

    /// A native sweep landed: its deposits are swept, with their webhooks, in
    /// one transaction.
    async fn settle_native(&self, intent: &SweepIntent, address_str: &str) -> Result<()> {
        // Amounts whatever the status: a reviewed deposit is settled as it is.
        let amounts = {
            let (c, keys) = (self.chain.name.clone(), intent.keys.clone());
            self.db
                .blocking(move |db| db.native_deposit_amounts(&c, &keys))
                .await?
        };
        let webhook_url = {
            let r = intent.account_id.clone();
            self.db.blocking(move |db| db.get_webhook_url(&r)).await?
        };
        let mut settlements = Vec::new();
        for key in &intent.keys {
            let amount = amounts
                .iter()
                .find(|(tx, _)| tx == key)
                .map(|(_, a)| a.clone())
                .unwrap_or_default();
            let from = {
                let (c, k) = (self.chain.name.clone(), key.clone());
                self.db
                    .blocking(move |db| db.get_deposit_from_address(&c, &k))
                    .await?
            };
            let id = format!("{}:{}", self.chain.name, key);
            let outbox = webhook_url.as_ref().map(|url| OutboxEntry {
                id: id.clone(),
                event: "deposit_swept".to_string(),
                registration_id: intent.account_id.clone(),
                webhook_url: url.clone(),
                payload: serde_json::json!({
                    "id": id,
                    "chain": self.chain.name,
                    "chain_id": self.chain.chain_id,
                    "event": "deposit_swept",
                    "account_id": address_str,
                    "registration_id": intent.account_id,
                    "original_tx_hash": key,
                    "from_address": from,
                    "amount": amount,
                    "token_type": "native"
                })
                .to_string(),
            });
            settlements.push(NativeSettlement {
                tx_hash: key.clone(),
                outbox,
            });
        }
        let (c, id) = (self.chain.name.clone(), intent.id);
        let enqueued = self
            .db
            .blocking(move |db| db.settle_native_intent(&c, id, &settlements))
            .await?;
        if enqueued > 0 {
            self.deliverer.notify_worker();
        }
        Ok(())
    }

    /// Native gas for a token transfer: top the address up from the faucet when
    /// it cannot pay `gas_limit` at `max_fee` (with the usual buffers).
    async fn ensure_gas(
        &self,
        address_str: &str,
        address: Address,
        gas_limit: u128,
        max_fee: u128,
    ) -> Result<()> {
        let cost = U256::from(gas_limit) * U256::from(max_fee);
        let needed = cost + (cost / U256::from(10));
        let mut balance = self.provider.get_balance(address).await?;
        if balance < needed {
            match self.faucet.fund_new_address(address_str).await {
                Ok(_) => {
                    sleep(funding_settle()).await;
                    balance = self.provider.get_balance(address).await?;
                    if balance < needed {
                        return Err(anyhow::anyhow!(
                            "Insufficient native balance for gas even after faucet funding"
                        ));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Sweeps one group (one address, one token, and one sender or one deposit
    /// when the target says so): sends at most the next part (REQ-SW-9,
    /// REQ-SW-10). A group is settled only by its recorded sweeps, and only when
    /// nothing is left owed (REQ-WH-4).
    async fn sweep_subgroup(
        &self,
        reg: &str,
        wallet: &alloy::network::EthereumWallet,
        from_address_str: &str,
        target: &SweepTarget,
        group: &[Erc20Deposit],
    ) -> Result<Outcome> {
        let first = &group[0];
        let from_address = Address::from_str(from_address_str)?;
        let to_address = Address::from_str(
            target
                .address
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("sweep target has no address"))?,
        )?;
        let token_address = Address::from_str(&first.token_address)?;
        let keys: Vec<String> = group.iter().map(|d| d.key.clone()).collect();
        let owed_mode = target.per_sender || target.per_transfer;

        let token_balance = get_token_balance(&self.provider, token_address, from_address).await?;
        let recorded = self.recorded_sweeps(&keys).await?;
        let sweepable = if owed_mode {
            // What this group is still owed. The pair's balance covers it: the
            // shortfall check ran before.
            self.remaining_owed(group).await?
        } else {
            // REQ-SW-1: the whole balance.
            token_balance
        };

        if sweepable.is_zero() {
            if !recorded.is_empty() {
                // Nothing left owed and sweeps are on record: settle by them.
                self.finish_group(from_address_str, target, group).await?;
                return Ok(Outcome::Idle);
            }
            // REQ-SW-3 applies only to a group with no sweep on record and no
            // intent that could have moved funds. Failed and dropped intents did
            // not; a closed-by-operator one is the operator's word that it did
            // not matter.
            let history = {
                let chain_name = self.chain.name.clone();
                let keys = keys.clone();
                self.db
                    .blocking(move |db| db.sweep_intent_history_for_keys(&chain_name, &keys))
                    .await?
            };
            let could_have_moved = history
                .iter()
                .any(|(st, _)| st != "failed" && st != "dropped" && st != "closed_by_operator");
            // REQ-SW-3 never applies to a deposit with a cctp_burn part in flight
            // (REQ-SW-16): its funds left in a burn, not into nothing. The guard
            // in `process_address` keeps such deposits out of this path already;
            // this is defence in depth, read only for a token that can have parts.
            let has_parts = self.may_have_parts(&first.token_address)
                && !self.live_parts_of(&keys).await?.is_empty();
            if token_balance.is_zero() && !owed_mode && !could_have_moved && !has_parts {
                let retry_count = {
                    let chain_name = self.chain.name.clone();
                    let key = first.key.clone();
                    self.db
                        .blocking(move |db| db.increment_zero_balance_count(&chain_name, &key))
                        .await?
                };
                if retry_count >= MAX_ZERO_BALANCE_RETRIES {
                    let chain_name = self.chain.name.clone();
                    let keys = keys.clone();
                    self.db
                        .blocking(move |db| {
                            db.mark_erc20_deposits_swept_for_keys(&chain_name, &keys)
                        })
                        .await?;
                    // Settled with no sweep on record. With no intent history that
                    // is the plain REQ-SW-3 case; with any (a closed-by-operator
                    // review, say) the funds may really have moved, and nobody
                    // is told by a `deposit_swept`: so say it, once.
                    if !history.is_empty() {
                        let hashes: Vec<&str> =
                            history.iter().filter_map(|(_, h)| h.as_deref()).collect();
                        let tx = if hashes.is_empty() {
                            "-".to_string()
                        } else {
                            hashes.join(",")
                        };
                        for key in group.iter().map(|d| &d.key) {
                            self.alert_once_with_tx(key, "settled_without_sweep", &tx)
                                .await?;
                        }
                    }
                }
            }
            return Ok(Outcome::Idle);
        }

        let Some(amount) = next_sweep_part(sweepable, target.min, target.max, target.per_transfer)
        else {
            // REQ-SW-7: below the minimum it waits for later deposits.
            let min = target.min.unwrap_or_default();
            if recorded.is_empty() {
                info!(
                    "[{}] ERC20 deposit {} waiting: {} is below the target minimum {}",
                    self.chain.name, first.key, sweepable, min
                );
            } else {
                // Dust after a split: it stays owed, the deposits are not
                // settled, and a later deposit lifts it above the minimum.
                self.alert_once(&first.key, "dust").await?;
            }
            return Ok(Outcome::Idle);
        };

        self.send_erc20_part(
            reg,
            wallet,
            from_address_str,
            token_address,
            to_address,
            amount,
            &PartCtx {
                token: &first.token_address,
                keys: &keys,
                part_index: recorded.len() as u64,
            },
        )
        .await?;
        Ok(Outcome::Sent)
    }

    /// One `transfer(target, amount)` call: intent first, then signed with an
    /// explicit nonce, stored, broadcast. The receipt is read on a later pass.
    #[allow(clippy::too_many_arguments)]
    async fn send_erc20_part(
        &self,
        reg: &str,
        wallet: &alloy::network::EthereumWallet,
        from_address_str: &str,
        token_address: Address,
        to_address: Address,
        amount: U256,
        ctx: &PartCtx<'_>,
    ) -> Result<()> {
        let provider = &self.provider;
        let from_address = Address::from_str(from_address_str)?;
        let transfer_call = IERC20::transferCall {
            to: to_address,
            amount,
        };
        let call_data = transfer_call.abi_encode();
        let tx_for_estimate = TransactionRequest::default()
            .with_from(from_address)
            .with_to(token_address)
            .with_input(call_data.clone());

        let estimated_gas = provider.estimate_gas(&tx_for_estimate).await?;
        let gas_limit_with_buffer = estimated_gas + (estimated_gas / 10);
        let fees = provider.estimate_eip1559_fees(None).await?;
        self.ensure_gas(
            from_address_str,
            from_address,
            gas_limit_with_buffer,
            fees.max_fee_per_gas,
        )
        .await?;

        let intent_id = self
            .create_intent(
                reg,
                from_address_str,
                ctx.token,
                ctx.keys,
                ctx.part_index,
                &amount.to_string(),
                &to_address.to_string(),
            )
            .await?;
        #[cfg(test)]
        self.crash_if(CrashPoint::AfterIntentCreated)?;
        let nonce = self.next_nonce(reg, from_address).await?;
        let request = TransactionRequest::default()
            .with_from(from_address)
            .with_to(token_address)
            .with_input(call_data)
            .with_gas_limit(gas_limit_with_buffer)
            .with_nonce(nonce)
            .with_chain_id(self.chain.chain_id)
            .with_max_fee_per_gas(fees.max_fee_per_gas)
            .with_max_priority_fee_per_gas(fees.max_priority_fee_per_gas);
        self.sign_store_broadcast(intent_id, nonce, request, wallet)
            .await
    }

    /// REQ-SW-4: funding errors wait; a decoding error fails the group at once;
    /// any other failure (including a reverted sweep, REQ-SW-5) counts, and the
    /// fifth consecutive one fails the group.
    async fn handle_group_failure(&self, group: &[Erc20Deposit], e: &anyhow::Error) -> Result<()> {
        let keys: Vec<String> = group.iter().map(|d| d.key.clone()).collect();
        self.record_failure(&keys, &format!("{e:?}")).await
    }

    async fn record_failure(&self, keys: &[String], err_str: &str) -> Result<()> {
        let first_key = keys[0].clone();
        if is_transient_funding_error(err_str) {
            warn!(
                "[{}] ERC20 deposit {} waiting for faucet funding: {}",
                self.chain.name, first_key, err_str
            );
            return Ok(());
        }
        error!(
            "[{}] Failed to sweep ERC20 deposit {}: {}",
            self.chain.name, first_key, err_str
        );
        if is_permanent_sweep_error(err_str) {
            self.fail_keys(keys).await?;
            for key in keys {
                warn!(
                    "[{}] Permanently failed ERC20 deposit {} (permanent sweep error)",
                    self.chain.name, key
                );
            }
            return Ok(());
        }
        let failures = {
            let chain_name = self.chain.name.clone();
            let key = first_key.clone();
            self.db
                .blocking(move |db| db.increment_sweep_failure_count(&chain_name, &key))
                .await
        };
        if let Ok(failures) = failures {
            if failures >= MAX_SWEEP_RETRIES {
                self.fail_keys(keys).await?;
                for key in keys {
                    warn!(
                        "[{}] Permanently failed ERC20 deposit {} after {} attempts: {}",
                        self.chain.name, key, failures, err_str
                    );
                }
            }
        }
        Ok(())
    }

    /// Counts a failed native sweep; the fifth sends the deposits to review.
    async fn record_native_failure(&self, keys: &[String], err_str: &str) -> Result<()> {
        let Some(first) = keys.first() else {
            return Ok(());
        };
        let counter = format!("native:{first}:0");
        let failures = {
            let chain_name = self.chain.name.clone();
            self.db
                .blocking(move |db| db.increment_sweep_failure_count(&chain_name, &counter))
                .await?
        };
        if failures >= MAX_SWEEP_RETRIES {
            warn!(
                "[{}] native sweep of {first} failed {failures} times: {err_str}",
                self.chain.name
            );
            self.send_to_review(keys, "native_sweep_failed", None, true)
                .await?;
        }
        Ok(())
    }

    /// `REQ-CL-9`: a release's target: a token transfer to its destination,
    /// each deposit on its own, never notified to a notify URL, with the bounds
    /// of the token's `transfer` target when the destination is that target.
    fn release_target(&self, token: &str, to: &str) -> SweepTarget {
        let to = to.to_lowercase();
        let bounds = Some(self.chain.target_for_token(token)).filter(|t| {
            t.kind == TargetKind::Transfer && t.address.as_deref() == Some(to.as_str())
        });
        SweepTarget {
            kind: TargetKind::Transfer,
            address: Some(to),
            min: bounds.as_ref().and_then(|t| t.min),
            max: bounds.as_ref().and_then(|t| t.max),
            admits_only: false,
            per_sender: false,
            per_transfer: true,
            notify_url: None,
            notify_token_env: None,
            cctp: None,
        }
    }

    /// Moves deposits to `needs_review` and raises the alert operators watch for.
    async fn send_to_review(
        &self,
        keys: &[String],
        kind: &str,
        tx: Option<&str>,
        native: bool,
    ) -> Result<()> {
        {
            let chain_name = self.chain.name.clone();
            let keys = keys.to_vec();
            let kind = kind.to_string();
            self.db
                .blocking(move |db| {
                    if native {
                        db.mark_native_deposits_needs_review_for_keys(&chain_name, &keys, &kind)
                    } else {
                        db.mark_erc20_deposits_needs_review_for_keys(&chain_name, &keys, &kind)
                    }
                })
                .await?;
        }
        for key in keys {
            error!(
                "EVMHOT_ALERT kind={kind} network={} deposit={}:{key} tx={}",
                self.chain.name,
                self.chain.name,
                tx.unwrap_or("-")
            );
        }
        Ok(())
    }

    /// Logs an alert marker once per (deposit, kind); later passes only debug.
    async fn alert_once(&self, key: &str, kind: &str) -> Result<()> {
        self.alert_once_with_tx(key, kind, "-").await
    }

    async fn alert_once_with_tx(&self, key: &str, kind: &str, tx: &str) -> Result<()> {
        let first = {
            let chain_name = self.chain.name.clone();
            let (key, kind) = (key.to_string(), kind.to_string());
            self.db
                .blocking(move |db| db.alert_once(&chain_name, &key, &kind))
                .await?
        };
        if first {
            error!(
                "EVMHOT_ALERT kind={kind} network={} deposit={}:{key} tx={tx}",
                self.chain.name, self.chain.name
            );
        } else {
            debug!("[{}] {kind} still pending for {key}", self.chain.name);
        }
        Ok(())
    }

    /// Keys with no sweep in flight (those must not be failed out from under it).
    async fn keys_without_pending(&self, keys: &[String]) -> Result<Vec<String>> {
        let chain_name = self.chain.name.clone();
        let pending = self
            .db
            .blocking(move |db| db.all_pending_sweep_intents(&chain_name))
            .await?;
        Ok(keys
            .iter()
            .filter(|k| !pending.iter().any(|i| i.keys.contains(k)))
            .cloned()
            .collect())
    }

    async fn fail_keys(&self, keys: &[String]) -> Result<()> {
        // A deposit with a sweep in flight is not failed out from under it.
        let keys = self.keys_without_pending(keys).await?;
        if keys.is_empty() {
            return Ok(());
        }
        {
            let (chain_name, keys) = (self.chain.name.clone(), keys.clone());
            self.db
                .blocking(move |db| db.mark_erc20_deposits_failed_for_keys(&chain_name, &keys))
                .await?;
        }
        // A failed deposit's burning parts whose burn intent is closed stop
        // counting as committed (only a crash between the two writes leaves one).
        self.abandon_closed_burning_parts(&keys).await
    }

    /// What a group still owes: its deposits' amounts minus the sweeps already
    /// recorded for them (`per_sender` only; whole-balance sweeps use the balance).
    ///
    /// A `cctp_burn` part counts as paid in every state but `abandoned`
    /// (`REQ-SW-15`, `REQ-SW-16`): burning, burned, attested, minted, and
    /// `landed` (a burn that left the address and failed its check, INV-5). So
    /// does it in the `REQ-SW-14` reservation, which sums this for the deposits
    /// waiting for a person. A transfer route's deposit has no parts.
    ///
    /// A minted part is the record of its sweep (F-005 T-005-08): its mint and
    /// coordinate are stored on the part, never as a row of `sweeps`, so each
    /// burned amount is counted here exactly once, as a part. Recorded sweeps
    /// and parts of one deposit are otherwise summed: they are different
    /// money. The one mix that would count an amount twice is a `minted` part
    /// beside a recorded sweep of the same deposit (its mint written as a sweep
    /// too); no path makes one, and this refuses to say what such a deposit is
    /// owed rather than pay it twice.
    async fn remaining_owed(&self, group: &[Erc20Deposit]) -> Result<U256> {
        let keys: Vec<String> = group.iter().map(|d| d.key.clone()).collect();
        let mut owed = U256::ZERO;
        for deposit in group {
            owed += U256::from_str(&deposit.amount)?;
        }
        let mut paid = U256::ZERO;
        let (sweeps, swept_keys) = self.recorded_sweeps_by_key(&keys).await?;
        for record in sweeps {
            paid += U256::from_str(&record.sweep_amount)?;
        }
        if group.iter().any(|d| self.may_have_parts(&d.token_address)) {
            let parts = self.live_parts_of(&keys).await?;
            if let Some(p) = parts.iter().find(|p| {
                p.state == crate::db::PartState::Minted && swept_keys.contains(&p.deposit_key)
            }) {
                return Err(anyhow::anyhow!(
                    "deposit {} has a recorded sweep and a minted cctp_burn part (part {}): its amount would be counted twice",
                    p.deposit_key,
                    p.part_index
                ));
            }
            for part in parts {
                paid += U256::from_str(&part.amount)?;
            }
        }
        Ok(owed.saturating_sub(paid))
    }

    /// Test-only: what a deposit is still owed, as the sweeper reckons it.
    #[cfg(test)]
    pub(crate) async fn remaining_owed_for_tests(&self, deposit: &Erc20Deposit) -> Result<U256> {
        self.remaining_owed(std::slice::from_ref(deposit)).await
    }

    /// Distinct sweeps recorded against any deposit of the group.
    async fn recorded_sweeps(&self, keys: &[String]) -> Result<Vec<SweepRecord>> {
        Ok(self.recorded_sweeps_by_key(keys).await?.0)
    }

    /// Distinct sweeps recorded against any deposit of the group, and the keys
    /// of the deposits that have at least one.
    async fn recorded_sweeps_by_key(
        &self,
        keys: &[String],
    ) -> Result<(Vec<SweepRecord>, HashSet<String>)> {
        let mut seen: HashSet<(String, u64)> = HashSet::new();
        let mut swept_keys: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for key in keys {
            let chain_name = self.chain.name.clone();
            let k = key.clone();
            let records = self
                .db
                .blocking(move |db| db.get_sweeps(&chain_name, &k))
                .await?;
            if !records.is_empty() {
                swept_keys.insert(key.clone());
            }
            for record in records {
                if seen.insert((record.sweep_tx_hash.clone(), record.sweep_log_index)) {
                    out.push(record);
                }
            }
        }
        Ok((out, swept_keys))
    }

    /// Settlements for the group's deposits that have a recorded sweep, with
    /// `extra` (the part just sent, not yet stored) counted for its keys. A
    /// deposit that joined after the sweeps went out has none and stays detected.
    async fn build_settlements(
        &self,
        from_address_str: &str,
        target: &SweepTarget,
        group: &[Erc20Deposit],
        extra: Option<(&[String], &SweepRecord)>,
    ) -> Result<Vec<Erc20Settlement>> {
        let first = &group[0];
        let registration_id = &first.account_id;
        let webhook_url = {
            let reg_id = registration_id.clone();
            self.db
                .blocking(move |db| db.get_webhook_url(&reg_id))
                .await?
        };
        let token_decimals = self.token_decimals(first).await?;

        let mut settlements = Vec::with_capacity(group.len());
        for deposit in group {
            let mut sweeps = {
                let chain_name = self.chain.name.clone();
                let key = deposit.key.clone();
                self.db
                    .blocking(move |db| db.get_sweeps(&chain_name, &key))
                    .await?
            };
            if let Some((keys, record)) = extra {
                let known = sweeps.iter().any(|s| {
                    s.sweep_tx_hash == record.sweep_tx_hash
                        && s.sweep_log_index == record.sweep_log_index
                });
                if keys.contains(&deposit.key) && !known {
                    sweeps.push(record.clone());
                }
            }
            if sweeps.is_empty() {
                continue;
            }
            let webhook_id = format!("{}:{}", self.chain.name, deposit.key);
            let payload = self
                .erc20_swept_payload(
                    &webhook_id,
                    from_address_str,
                    deposit,
                    token_decimals,
                    &sweeps,
                )
                .to_string();
            let outbox = webhook_url.as_ref().map(|webhook_url| OutboxEntry {
                id: webhook_id.clone(),
                event: "deposit_swept".to_string(),
                registration_id: registration_id.clone(),
                webhook_url: webhook_url.clone(),
                payload: payload.clone(),
            });
            // The same event for the target's notify_url (the swap service), in
            // the same transaction. Its outbox key carries a distinct event
            // label, so (id, event) never collides with the registration
            // webhook's row; the payload's `event` stays "deposit_swept".
            let notify = target.notify_url.as_ref().map(|url| OutboxEntry {
                id: webhook_id.clone(),
                event: NOTIFY_EVENT_KEY.to_string(),
                registration_id: registration_id.clone(),
                webhook_url: url.clone(),
                payload: payload.clone(),
            });
            settlements.push(Erc20Settlement {
                key: deposit.key.clone(),
                outbox,
                notify,
            });
        }
        Ok(settlements)
    }

    /// Settles a group from its recorded sweeps alone (nothing left owed).
    async fn finish_group(
        &self,
        from_address_str: &str,
        target: &SweepTarget,
        group: &[Erc20Deposit],
    ) -> Result<()> {
        let settlements = self
            .build_settlements(from_address_str, target, group, None)
            .await?;
        if settlements.is_empty() {
            return Err(anyhow::anyhow!(
                "no sweep recorded for deposit {}",
                group[0].key
            ));
        }
        let enqueued = {
            let chain_name = self.chain.name.clone();
            self.db
                .blocking(move |db| db.complete_erc20_sweep(&chain_name, &settlements))
                .await?
        };
        if enqueued > 0 {
            self.deliverer.notify_worker();
        }
        Ok(())
    }

    /// A token's decimals for `deposit_swept`, when known.
    async fn token_decimals(&self, deposit: &Erc20Deposit) -> Result<Option<u8>> {
        let chain_name = self.chain.name.clone();
        let token_address = deposit.token_address.clone();
        let stored = self
            .db
            .blocking(move |db| db.get_token_metadata(&chain_name, &token_address))
            .await?
            .map(|(_, decimals, _)| decimals);
        // The monitor reports an unreadable token as 18 decimals.
        Ok(stored.or((deposit.token_symbol == "UNKNOWN").then_some(18)))
    }

    /// `deposit_swept` for a token deposit (REQ-WH-3, REQ-WH-4, REQ-WH-9):
    /// contract 1.0.0, unchanged by 1.1.0 for every deposit swept by a
    /// transfer. A `cctp_burn` deposit's is `cctp_swept_payload`.
    pub(crate) fn erc20_swept_payload(
        &self,
        id: &str,
        account_id: &str,
        deposit: &Erc20Deposit,
        token_decimals: Option<u8>,
        sweeps: &[SweepRecord],
    ) -> serde_json::Value {
        let entries: Vec<serde_json::Value> = sweeps
            .iter()
            .map(|s| {
                serde_json::json!({
                    "sweep_tx_hash": s.sweep_tx_hash,
                    "sweep_block_number": s.sweep_block_number,
                    "sweep_block_hash": s.sweep_block_hash,
                    "sweep_log_index": s.sweep_log_index,
                    "sweep_amount": s.sweep_amount,
                    "sweep_target": s.sweep_target,
                })
            })
            .collect();
        self.token_swept_payload(
            id,
            account_id,
            deposit,
            token_decimals,
            &sweeps[0].sweep_tx_hash,
            entries,
        )
    }

    /// The token `deposit_swept` body around its `sweeps[]`: the deposit on
    /// its own network, and the top-level `sweep_tx_hash`, the first part's
    /// sweep transaction on that network (REQ-WH-4).
    fn token_swept_payload(
        &self,
        id: &str,
        account_id: &str,
        deposit: &Erc20Deposit,
        token_decimals: Option<u8>,
        sweep_tx_hash: &str,
        entries: Vec<serde_json::Value>,
    ) -> serde_json::Value {
        let mut payload = serde_json::json!({
            "id": id,
            "chain": self.chain.name,
            "chain_id": self.chain.chain_id,
            "event": "deposit_swept",
            "account_id": account_id,
            "registration_id": deposit.account_id,
            "original_tx_hash": deposit.key.split(':').next().unwrap_or(&deposit.key),
            "from_address": deposit.from_address,
            "amount": deposit.amount,
            "token_type": "erc20",
            "token_symbol": deposit.token_symbol,
            "token_address": deposit.token_address,
            "sweep_tx_hash": sweep_tx_hash,
            "sweeps": entries,
        });
        if let Some(decimals) = token_decimals {
            payload["token_decimals"] = serde_json::json!(decimals);
        }
        payload
    }

    async fn finish_intent(&self, id: i64, state: &str) -> Result<()> {
        let state = state.to_string();
        self.db
            .blocking(move |db| db.finish_sweep_intent(id, &state))
            .await
    }
}

/// The mint check, for the mint lookup's tests.
#[cfg(test)]
pub(crate) mod mint_leg_for_tests {
    pub(crate) use super::mint_leg::{evaluate_mint_receipt, MintExpectations, MintVerdict};
}

/// The relayer's backoff and key index, for its tests.
#[cfg(test)]
pub(crate) mod relay_leg_for_tests {
    pub(crate) use super::relay_leg::{
        backoff_secs, RELAYER_INDEX, RELAY_REVERT_CAP, RELAY_WAIT_LIMIT,
    };
}

/// The burn receipt check, for the source leg's tests.
#[cfg(test)]
pub(crate) mod cctp_leg_for_tests {
    pub(crate) use super::cctp_leg::classify_sender_code;
    pub(crate) use super::cctp_leg::BurnExpectations as Expect;
    use super::cctp_leg::{evaluate_burn_receipt, BurnVerdict};

    /// `Ok` when the receipt passes, else why not.
    pub(crate) fn evaluate(
        receipt: &alloy::rpc::types::TransactionReceipt,
        want: &Expect,
    ) -> Result<(), String> {
        match evaluate_burn_receipt(receipt, want, 0) {
            BurnVerdict::Accepted(_) => Ok(()),
            BurnVerdict::Review(why) => Err(why),
            BurnVerdict::Reverted => Err("reverted".into()),
        }
    }

    /// The accepted burn's record, else why not.
    pub(crate) fn accepted(
        receipt: &alloy::rpc::types::TransactionReceipt,
        want: &Expect,
        accepted_at: u64,
    ) -> Result<crate::db::BurnRecord, String> {
        match evaluate_burn_receipt(receipt, want, accepted_at) {
            BurnVerdict::Accepted(r) => Ok(r),
            BurnVerdict::Review(why) => Err(why),
            BurnVerdict::Reverted => Err("reverted".into()),
        }
    }

    /// The sweeper's own pre-burn reads (`REQ-SW-16`): the reads, the source
    /// transmitter and the destination messenger; else why not.
    pub(crate) async fn pre_burn_reads(
        src: &alloy::providers::RootProvider<alloy::transports::BoxTransport>,
        dest: &alloy::providers::RootProvider<alloy::transports::BoxTransport>,
        token: alloy::primitives::Address,
        cctp: &crate::config::CctpBurnTarget,
        max: Option<alloy::primitives::U256>,
    ) -> Result<
        (
            crate::cctp::PreBurnReads,
            alloy::primitives::Address,
            alloy::primitives::B256,
        ),
        String,
    > {
        match super::cctp_leg::read_cctp(src, Some(dest), token, cctp, max).await {
            super::cctp_leg::PassReads::Read(r) => {
                Ok((r.pre, r.source_transmitter, r.destination_messenger))
            }
            other => Err(format!("{other:?}")),
        }
    }
}

/// An address's deposits of one token that go the same way this pass.
struct Plan {
    /// Lowercased token contract.
    token: String,
    /// `true` for a held client's released deposit (`REQ-CL-9`): a plan of its
    /// own, never joined by another deposit.
    release: bool,
    /// `None` when the token's target is not `cctp_burn`.
    route: Option<Route>,
    /// Where they go: the token's target, or its `others`.
    target: SweepTarget,
    deposits: Vec<Erc20Deposit>,
}

/// An address's pass: whether a transaction was sent for it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Sent,
    Idle,
}

/// What an operator retry finds when it reads the receipts first.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RetryGate {
    /// Nothing signed for these deposits landed: retrying is safe.
    Clear,
    /// A sweep did land; it is now recorded and the deposits released.
    Settled(String),
    /// A sweep landed but is not what was planned: no retry.
    Refused(String),
}

/// What the receipts of an intent's transactions say.
enum Found {
    /// None of them has a receipt.
    None,
    /// A burn's or approval's receipt, above the detection height.
    NotFinal,
    Receipt(IntentTx, Box<TransactionReceipt>),
}

/// Whether an intent is still waiting.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Resolution {
    Open,
    Done,
}

struct PartCtx<'a> {
    token: &'a str,
    keys: &'a [String],
    part_index: u64,
}

use alloy::sol;

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    contract IERC20 {
        event Transfer(address indexed from, address indexed to, uint256 value);

        function balanceOf(address account) external view returns (uint256);
        function transfer(address to, uint256 amount) external returns (bool);
        function symbol() external view returns (string memory);
        function decimals() external view returns (uint8);
        function name() external view returns (string memory);
    }
}

async fn get_token_balance(
    provider: &RootProvider<BoxTransport>,
    token_address: Address,
    owner_address: Address,
) -> Result<U256> {
    let contract = IERC20::new(token_address, provider);
    let balance = contract.balanceOf(owner_address).call().await?._0;
    Ok(balance)
}

enum Verdict {
    Reverted,
    /// Success receipt that does not show the planned transfer.
    Review(String),
    Success(SweepRecord),
}

/// Reads a sweep receipt (REQ-SW-5, REQ-SW-10). A revert is a failure. On
/// success the first `Transfer` of the token from the deposit address to the
/// target is the sweep's coordinate (its block-level log index, from the
/// receipt); if there is none, or its value is not the planned amount, the
/// sweep needs an operator and is never reported.
fn evaluate_receipt(
    receipt: &TransactionReceipt,
    token: Address,
    from: Address,
    to: Address,
    planned: U256,
) -> Verdict {
    if !receipt.inner.status() {
        return Verdict::Reverted;
    }
    let signature = keccak256("Transfer(address,address,uint256)".as_bytes());
    let topic_address = |topic: &alloy::primitives::B256| Address::from_slice(&topic[12..]);
    let Some(log) = receipt.inner.logs().iter().find(|log| {
        let topics = log.topics();
        log.address() == token
            && topics.len() == 3
            && topics[0] == signature
            && topic_address(&topics[1]) == from
            && topic_address(&topics[2]) == to
    }) else {
        return Verdict::Review("no Transfer from the deposit address to the target".into());
    };
    let data = &log.data().data;
    let value = if data.len() >= 32 {
        U256::from_be_slice(&data[..32])
    } else {
        U256::from_be_slice(data)
    };
    if value != planned {
        return Verdict::Review(format!(
            "Transfer value {value} differs from planned {planned}"
        ));
    }
    let (Some(log_index), Some(block_number), Some(block_hash)) =
        (log.log_index, receipt.block_number, receipt.block_hash)
    else {
        return Verdict::Review("receipt lacks a log index, block number or block hash".into());
    };
    Verdict::Success(SweepRecord {
        sweep_tx_hash: receipt.transaction_hash.to_string(),
        sweep_block_number: block_number,
        sweep_block_hash: block_hash.to_string(),
        sweep_log_index: log_index,
        sweep_amount: value.to_string(),
        sweep_target: Some(to.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::{is_permanent_sweep_error, is_transient_funding_error};

    #[test]
    fn test_is_permanent_sweep_error() {
        assert!(is_permanent_sweep_error(
            "buffer overrun while deserializing"
        ));
        assert!(is_permanent_sweep_error(
            "ABI decode failed: Deserialization error"
        ));
        assert!(!is_permanent_sweep_error("execution reverted"));
        assert!(!is_permanent_sweep_error("network timeout"));
    }

    #[test]
    fn test_is_transient_funding_error() {
        assert!(is_transient_funding_error(
            "Faucet has insufficient balance to fund new address"
        ));
        assert!(is_transient_funding_error(
            "Insufficient native balance for gas even after faucet funding"
        ));
        assert!(is_transient_funding_error(
            "Still insufficient balance after faucet funding"
        ));
        assert!(!is_transient_funding_error("execution reverted"));
        assert!(!is_transient_funding_error(
            "buffer overrun while deserializing"
        ));
    }
}
