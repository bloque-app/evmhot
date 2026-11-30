//! The source leg of a `cctp_burn` sweep (amendment 0008 A2, `REQ-SW-16`;
//! F-005 T-005-04): the pre-burn reads once per pass and `cctp_config`, the
//! on-chain allowance, the approval and burn intents (`REQ-SW-13`), and the
//! burn receipt check, all acted on only at or below the detection height.
//!
//! A child of `sweeper.rs`: approvals and burns are sweep intents, signed,
//! stored, broadcast, rebroadcast, repriced and reviewed by the same code as a
//! transfer. What differs is planned and judged here.
//!
//! A burn whose receipt is a success but fails the check is `landed`: its
//! funds left the address, so the part stays committed and is never abandoned
//! by any automatic path; only an operator's resolution (not built) may change
//! it (INV-5).
//!
//! Parts not abandoned count as paid in what a deposit is owed and in the
//! `REQ-SW-14` reservation (`remaining_owed`), `REQ-SW-3` never applies to a
//! deposit with a part, and a deposit with nothing left to burn and its parts
//! in flight is `burned`: out of the plan, never marked swept here, and no
//! `deposit_swept` is sent for it (F-005 T-005-05).
//!
//! The sender check (`REQ-SW-17`, F-005 T-005-06) runs before a deposit's first
//! burn: its sender's code is read at the latest block on two endpoints, one
//! verdict is stored per deposit, and the first stored verdict stands.
//!
//! Left for later tasks:
//! - T-005-07 to T-005-09: attestation, the mint and the relay.
//! - T-005-10: `deposit_swept` 1.1.0.

use super::{get_token_balance, Outcome, Sweeper, NATIVE_TOKEN};
use crate::cctp::{
    check_pre_burn, CctpMismatch, MinFee, PreBurnReads, PreBurnVerdict, ReadOutcome,
};
use crate::cctp_abi::{
    address_to_bytes32, bytes32_to_address, BurnMessageV2, IErc20, IMessageTransmitterV2,
    ITokenMessengerV2, ITokenMinterV2, MessageV2,
};
use crate::config::{next_sweep_part, CctpBurnTarget, SweepTarget};
use crate::db::{
    BurnRecord, CctpParams, CctpPart, Erc20Deposit, IntentTx, NewCctpPart, PartState, Route,
    SenderVerdict, SweepIntent,
};
use alloy::network::TransactionBuilder;
use alloy::primitives::{Address, B256, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::rpc::types::{TransactionReceipt, TransactionRequest};
use alloy::sol_types::{SolCall, SolEvent};
use alloy::transports::{BoxTransport, RpcError, TransportError};
use anyhow::{anyhow, Result};
use std::collections::HashSet;
use std::str::FromStr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{debug, error, info, warn};

/// `cctp_config` is raised when a spell starts or its reason changes, then
/// again hourly while it lasts.
const CCTP_CONFIG_REPEAT: Duration = Duration::from_secs(60 * 60);

/// `sender_unchecked` is raised once a deposit's sender check has had no
/// verdict for this long, then again at this interval (`REQ-SW-17`).
const SENDER_UNCHECKED_AFTER: Duration = Duration::from_secs(60 * 60);

/// A deposit's sender check without a verdict: when it began, and when
/// `sender_unchecked` was last raised.
pub(super) struct SenderUnchecked {
    since: Instant,
    last_raised: Option<Instant>,
}

/// An EIP-7702 delegation designator: `0xef0100` and a 20-byte address.
const DELEGATION_PREFIX: [u8; 3] = [0xef, 0x01, 0x00];

/// What an address's code says about who controls it (`REQ-SW-17`): none is
/// `Empty`, exactly the designator and 20 bytes `Delegation`, anything else
/// `Contract`.
pub(crate) fn classify_sender_code(code: &[u8]) -> SenderVerdict {
    if code.is_empty() {
        SenderVerdict::Empty
    } else if code.len() == DELEGATION_PREFIX.len() + 20 && code.starts_with(&DELEGATION_PREFIX) {
        SenderVerdict::Delegation
    } else {
        SenderVerdict::Contract
    }
}

/// Accepted approvals of one messenger for one deposit after which an
/// allowance still short of the part sends the deposit to review instead of
/// approving again: the token does not keep the allowance it was given.
const MAX_SHORT_APPROVALS: usize = 2;

/// Which source-leg transaction an intent carries. Named in its group key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CctpKind {
    /// `approve(messenger, max)`: settles no deposit.
    Approve,
    /// `depositForBurn`: one part of one deposit.
    Burn,
}

impl CctpKind {
    pub(super) fn group(self) -> &'static str {
        match self {
            CctpKind::Approve => "cctp_approve",
            CctpKind::Burn => "cctp_burn",
        }
    }
}

/// The kind of a source-leg intent; `None` for a transfer or a native sweep.
pub(super) fn kind(intent: &SweepIntent) -> Option<CctpKind> {
    match intent.group_key.rsplit('|').next()? {
        "cctp_approve" => Some(CctpKind::Approve),
        "cctp_burn" => Some(CctpKind::Burn),
        _ => None,
    }
}

/// What the pre-burn reads gave this pass, for one token.
#[derive(Clone, Debug)]
pub(super) enum PassReads {
    Read(Box<Reads>),
    /// A read failed in transport: no burn this pass, no `cctp_config`.
    Transport(String),
    /// A read was answered, but not with a value (a revert, or nothing
    /// decodable): burns stop and `cctp_config` is raised.
    Unreadable(String),
}

#[derive(Clone, Debug)]
pub(super) struct Reads {
    pub pre: PreBurnReads,
    /// The messenger's `localMessageTransmitter`: where `MessageSent` comes from.
    pub source_transmitter: Address,
    /// The messenger's `remoteTokenMessengers(destination_domain)`: the
    /// `destinationTokenMessenger` a burn's `DepositForBurn` names.
    pub destination_messenger: B256,
}

impl PassReads {
    fn verdict(&self, cctp: &CctpBurnTarget, max: U256) -> PreBurnVerdict {
        match self {
            PassReads::Read(r) => check_pre_burn(cctp, max, &ReadOutcome::Read(r.pre.clone())),
            PassReads::Transport(why) => {
                check_pre_burn(cctp, max, &ReadOutcome::Transport(why.clone()))
            }
            PassReads::Unreadable(why) => {
                PreBurnVerdict::Mismatch(vec![CctpMismatch::Unreadable(why.clone())])
            }
        }
    }
}

/// How one `eth_call` failed.
enum ReadErr {
    /// In transport (or an RPC error that is not a revert): try again later.
    Transport(String),
    /// The contract reverted.
    Reverted(String),
    /// It answered with something that does not decode (no contract, say).
    Undecodable(String),
}

impl ReadErr {
    fn into_pass_reads(self) -> PassReads {
        match self {
            ReadErr::Transport(why) => PassReads::Transport(why),
            ReadErr::Reverted(why) | ReadErr::Undecodable(why) => PassReads::Unreadable(why),
        }
    }

    fn into_anyhow(self) -> anyhow::Error {
        match self {
            ReadErr::Transport(why) | ReadErr::Reverted(why) | ReadErr::Undecodable(why) => {
                anyhow!(why)
            }
        }
    }
}

fn classify(what: &str, e: TransportError) -> ReadErr {
    match &e {
        RpcError::ErrorResp(payload)
            if payload.code == 3 || payload.message.to_ascii_lowercase().contains("revert") =>
        {
            ReadErr::Reverted(format!("{what} reverted: {}", payload.message))
        }
        _ => ReadErr::Transport(format!("{what}: {e}")),
    }
}

/// One view call at the latest block, decoded.
async fn read<C: SolCall>(
    provider: &RootProvider<BoxTransport>,
    to: Address,
    call: C,
    what: &str,
) -> std::result::Result<C::Return, ReadErr> {
    let request = TransactionRequest::default()
        .with_to(to)
        .with_input(call.abi_encode());
    match provider.call(&request).await {
        Ok(out) => C::abi_decode_returns(&out, true)
            .map_err(|e| ReadErr::Undecodable(format!("{what} at {to}: {e}"))),
        Err(e) => Err(classify(what, e)),
    }
}

/// What a deposit routed to `cctp_burn` has committed to parts.
struct Committed {
    /// What is left to burn: the amount minus every part not abandoned (and
    /// minus any recorded sweep, which a `cctp_burn` route should not have).
    owed: U256,
    /// The next part's index.
    next_index: u64,
    /// Whether any part not abandoned exists.
    has_parts: bool,
}

/// What an accepted burn's receipt must show (`REQ-SW-16`).
#[derive(Clone, Debug)]
pub(crate) struct BurnExpectations {
    pub token: Address,
    pub messenger: Address,
    pub depositor: Address,
    pub amount: U256,
    pub mint_recipient: B256,
    pub source_domain: u32,
    pub destination_domain: u32,
    pub destination_messenger: B256,
    pub max_fee: U256,
    pub min_finality_threshold: u32,
    pub minter: Address,
    pub source_transmitter: Address,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BurnVerdict {
    Reverted,
    Review(String),
    Accepted(BurnRecord),
}

/// The burn receipt check (`REQ-SW-16`). A success receipt passes only if it
/// holds exactly one `DepositForBurn` from the messenger with every argument
/// as sent, the token's `Transfer` of the amount from the deposit address to
/// the minter, and exactly one `MessageSent` from the source transmitter whose
/// message is this burn's. Anything else is for review.
pub(crate) fn evaluate_burn_receipt(
    receipt: &TransactionReceipt,
    want: &BurnExpectations,
    accepted_at: u64,
) -> BurnVerdict {
    if !receipt.inner.status() {
        return BurnVerdict::Reverted;
    }
    let logs = receipt.inner.logs();
    let decode = |log: &alloy::rpc::types::Log, address: Address, topic: B256| {
        (log.address() == address && log.topics().first() == Some(&topic))
            .then(|| (log.topics().to_vec(), log.data().data.clone()))
    };

    // DepositForBurn, every argument as sent.
    let burns: Vec<_> = logs
        .iter()
        .filter_map(|l| {
            decode(
                l,
                want.messenger,
                ITokenMessengerV2::DepositForBurn::SIGNATURE_HASH,
            )
        })
        .collect();
    if burns.len() != 1 {
        return BurnVerdict::Review(format!(
            "{} DepositForBurn logs from the messenger, not one",
            burns.len()
        ));
    }
    let (topics, data) = &burns[0];
    let Ok(ev) =
        ITokenMessengerV2::DepositForBurn::decode_raw_log(topics.iter().copied(), data, true)
    else {
        return BurnVerdict::Review("the DepositForBurn log does not decode".into());
    };
    let mut wrong: Vec<String> = Vec::new();
    let mut check = |name: &str, ok: bool| {
        if !ok {
            wrong.push(name.to_string());
        }
    };
    check("burnToken", ev.burnToken == want.token);
    check("amount", ev.amount == want.amount);
    check("depositor", ev.depositor == want.depositor);
    check("mintRecipient", ev.mintRecipient == want.mint_recipient);
    check(
        "destinationDomain",
        ev.destinationDomain == want.destination_domain,
    );
    check(
        "destinationTokenMessenger",
        ev.destinationTokenMessenger == want.destination_messenger,
    );
    check("destinationCaller", ev.destinationCaller.is_zero());
    check("maxFee", ev.maxFee == want.max_fee);
    check(
        "minFinalityThreshold",
        ev.minFinalityThreshold == want.min_finality_threshold,
    );
    check("hookData", ev.hookData.is_empty());
    if !wrong.is_empty() {
        return BurnVerdict::Review(format!(
            "DepositForBurn differs from the burn sent in: {}",
            wrong.join(", ")
        ));
    }

    // The token's Transfer of the amount from the deposit address to the minter.
    let moved = logs.iter().any(|l| {
        decode(l, want.token, IErc20::Transfer::SIGNATURE_HASH)
            .and_then(|(t, d)| IErc20::Transfer::decode_raw_log(t.iter().copied(), &d, true).ok())
            .is_some_and(|t| {
                t.from == want.depositor && t.to == want.minter && t.value == want.amount
            })
    });
    if !moved {
        return BurnVerdict::Review(format!(
            "no Transfer of {} from the deposit address to the minter {}",
            want.amount, want.minter
        ));
    }

    // The message the burn sent: kept for the attestation and the relay.
    let sent: Vec<_> = logs
        .iter()
        .filter_map(|l| {
            decode(
                l,
                want.source_transmitter,
                IMessageTransmitterV2::MessageSent::SIGNATURE_HASH,
            )
        })
        .collect();
    if sent.len() != 1 {
        return BurnVerdict::Review(format!(
            "{} MessageSent logs from the transmitter, not one",
            sent.len()
        ));
    }
    let (topics, data) = &sent[0];
    let Ok(ev) =
        IMessageTransmitterV2::MessageSent::decode_raw_log(topics.iter().copied(), data, true)
    else {
        return BurnVerdict::Review("the MessageSent log does not decode".into());
    };
    let (Ok(message), Ok(body)) = (
        MessageV2::decode(&ev.message),
        MessageV2::decode(&ev.message).and_then(|m| BurnMessageV2::decode(&m.body)),
    ) else {
        return BurnVerdict::Review("the MessageSent message does not decode".into());
    };
    let mut wrong: Vec<&str> = Vec::new();
    let mut check = |name: &'static str, ok: bool| {
        if !ok {
            wrong.push(name);
        }
    };
    check("sourceDomain", message.source_domain == want.source_domain);
    check(
        "destinationDomain",
        message.destination_domain == want.destination_domain,
    );
    check(
        "sender",
        message.sender == address_to_bytes32(want.messenger),
    );
    check("recipient", message.recipient == want.destination_messenger);
    check("destinationCaller", message.destination_caller.is_zero());
    check(
        "minFinalityThreshold",
        message.min_finality_threshold == want.min_finality_threshold,
    );
    check(
        "burnToken",
        body.burn_token == address_to_bytes32(want.token),
    );
    check("mintRecipient", body.mint_recipient == want.mint_recipient);
    check("amount", body.amount == want.amount);
    check(
        "messageSender",
        body.message_sender == address_to_bytes32(want.depositor),
    );
    check("maxFee", body.max_fee == want.max_fee);
    check("hookData", body.hook_data.is_empty());
    if !wrong.is_empty() {
        return BurnVerdict::Review(format!(
            "the MessageSent message differs from the burn sent in: {}",
            wrong.join(", ")
        ));
    }

    let (Some(block_number), Some(block_hash)) = (receipt.block_number, receipt.block_hash) else {
        return BurnVerdict::Review("receipt lacks a block number or block hash".into());
    };
    BurnVerdict::Accepted(BurnRecord {
        tx_hash: receipt.transaction_hash.to_string(),
        block_number,
        block_hash: block_hash.to_string(),
        accepted_at,
        message: alloy::primitives::hex::encode_prefixed(&ev.message),
    })
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn params_of(cctp: &CctpBurnTarget) -> CctpParams {
    CctpParams {
        token_messenger: cctp.token_messenger.to_string(),
        message_transmitter: cctp.message_transmitter.to_string(),
        destination: cctp.destination.clone(),
        destination_token: cctp.destination_token.to_string(),
        mint_recipient: cctp.mint_recipient.to_string(),
        source_domain: cctp.source_domain,
        destination_domain: cctp.destination_domain,
        attestation_url: cctp.attestation_url.clone(),
        min_finality_threshold: cctp.min_finality_threshold,
        max_fee: cctp.max_fee.to_string(),
    }
}

impl Sweeper {
    /// Reads, once per pass, which tokens' deposits have a part not abandoned.
    pub(super) async fn refresh_tokens_with_parts(&self) -> Result<()> {
        let c = self.chain.name.clone();
        let tokens = self
            .db
            .blocking(move |db| db.tokens_with_cctp_parts(&c))
            .await?;
        *self.tokens_with_parts.lock().unwrap() = tokens.into_iter().collect();
        Ok(())
    }

    /// Whether a token's deposits can have `cctp_burn` parts: its target (and so
    /// its `others`) is `cctp_burn`, or the store holds a part for one of its
    /// deposits (this pass's read). Parts are created only under a `cctp_burn`
    /// target, so for any other token no part is read at all.
    pub(super) fn may_have_parts(&self, token: &str) -> bool {
        self.chain.target_for_token(token).kind == crate::config::TargetKind::CctpBurn
            || self
                .tokens_with_parts
                .lock()
                .unwrap()
                .contains(&token.to_lowercase())
    }

    /// Whether any deposit on this network can have parts: a token's target is
    /// `cctp_burn`, or this pass's read found a part.
    fn network_may_have_parts(&self) -> bool {
        self.chain
            .token_targets
            .values()
            .any(|t| t.kind == crate::config::TargetKind::CctpBurn)
            || !self.tokens_with_parts.lock().unwrap().is_empty()
    }

    #[cfg(test)]
    fn count_parts_read(&self) {
        self.parts_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(not(test))]
    fn count_parts_read(&self) {}

    /// Test-only: the per-deposit reads of `cctp_parts` made so far.
    #[cfg(test)]
    pub(crate) fn parts_reads(&self) -> u64 {
        self.parts_reads.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Test-only: the sender check's `eth_getCode` reads made so far.
    #[cfg(test)]
    pub(crate) fn code_reads(&self) -> u64 {
        self.code_reads.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Test-only: pretends a deposit's unchecked spell began `by` earlier.
    #[cfg(test)]
    pub(crate) fn age_sender_unchecked(&self, key: &str, by: Duration) {
        if let Some(u) = self.sender_unchecked.lock().unwrap().get_mut(key) {
            u.since = u.since.checked_sub(by).unwrap();
            u.last_raised = u.last_raised.map(|t| t.checked_sub(by).unwrap());
        }
    }

    /// The deposit's sender verdict (`REQ-SW-17`): the stored one when there is
    /// one (no read at all), otherwise the sender's code read at the latest
    /// block on two endpoints. Both reads must succeed and classify alike to
    /// store a verdict; otherwise nothing is stored, the result is `None` (no
    /// burn this pass) and `sender_unchecked` is raised after an hour.
    async fn sender_verdict(&self, deposit: &Erc20Deposit) -> Result<Option<SenderVerdict>> {
        let (c, k) = (self.chain.name.clone(), deposit.key.clone());
        if let Some(stored) = self
            .db
            .blocking(move |db| db.get_sender_verdict(&c, &k))
            .await?
        {
            return Ok(Some(stored));
        }
        let outcome = self.read_sender_code(deposit).await;
        let verdict = match outcome {
            Ok(v) => v,
            Err(why) => {
                self.note_sender_unchecked(&deposit.key, &why);
                return Ok(None);
            }
        };
        let (c, k) = (self.chain.name.clone(), deposit.key.clone());
        // The first stored verdict stands, whatever this read says.
        let stored = self
            .db
            .blocking(move |db| db.record_sender_verdict(&c, &k, verdict))
            .await?;
        if self
            .sender_unchecked
            .lock()
            .unwrap()
            .remove(&deposit.key)
            .is_some()
        {
            info!(
                "[{}] deposit {}: the sender check has a verdict again",
                self.chain.name, deposit.key
            );
        }
        info!(
            "[{}] deposit {}: sender check verdict {}",
            self.chain.name,
            deposit.key,
            stored.as_str()
        );
        Ok(Some(stored))
    }

    /// The sender's code on the first two endpoints, classified; an error says
    /// why there is no verdict.
    async fn read_sender_code(
        &self,
        deposit: &Erc20Deposit,
    ) -> std::result::Result<SenderVerdict, String> {
        let [a, b, ..] = self.sender_endpoints.as_slice() else {
            return Err(format!(
                "the sender check needs two endpoints; this network has {}",
                self.sender_endpoints.len()
            ));
        };
        let sender = deposit
            .from_address
            .as_deref()
            .ok_or_else(|| "the deposit has no sender".to_string())?;
        let sender = Address::from_str(sender).map_err(|e| format!("sender {sender}: {e}"))?;
        #[cfg(test)]
        self.code_reads
            .fetch_add(2, std::sync::atomic::Ordering::Relaxed);
        let (ra, rb) = tokio::join!(a.get_code_at(sender), b.get_code_at(sender));
        let ra = ra.map_err(|e| format!("endpoint 1 eth_getCode: {e}"))?;
        let rb = rb.map_err(|e| format!("endpoint 2 eth_getCode: {e}"))?;
        let (va, vb) = (classify_sender_code(&ra), classify_sender_code(&rb));
        if va != vb {
            return Err(format!(
                "the endpoints disagree on the sender's code ({} and {})",
                va.as_str(),
                vb.as_str()
            ));
        }
        Ok(va)
    }

    /// Drops the unchecked spells of deposits no longer detected (failed, in
    /// review, swept, burned), so a deposit that returns starts its hour anew.
    /// One read of the detected deposits, and only while a spell is open.
    pub(super) async fn prune_sender_unchecked(&self) -> Result<()> {
        if self.sender_unchecked.lock().unwrap().is_empty() {
            return Ok(());
        }
        let c = self.chain.name.clone();
        let detected: HashSet<String> = self
            .db
            .blocking(move |db| db.get_detected_erc20_deposits(&c))
            .await?
            .into_iter()
            .map(|d| d.key)
            .collect();
        self.sender_unchecked
            .lock()
            .unwrap()
            .retain(|key, _| detected.contains(key));
        Ok(())
    }

    /// Test-only: whether a deposit has an open unchecked spell.
    #[cfg(test)]
    pub(crate) fn has_sender_unchecked(&self, key: &str) -> bool {
        self.sender_unchecked.lock().unwrap().contains_key(key)
    }

    /// No verdict this pass: raises `sender_unchecked` once the spell is an hour
    /// old, then hourly.
    fn note_sender_unchecked(&self, key: &str, why: &str) {
        let now = Instant::now();
        let mut map = self.sender_unchecked.lock().unwrap();
        let spell = map.entry(key.to_string()).or_insert(SenderUnchecked {
            since: now,
            last_raised: None,
        });
        let due = match spell.last_raised {
            Some(at) => now.duration_since(at) >= SENDER_UNCHECKED_AFTER,
            None => now.duration_since(spell.since) >= SENDER_UNCHECKED_AFTER,
        };
        if due {
            spell.last_raised = Some(now);
            error!(
                "EVMHOT_ALERT kind=sender_unchecked network={} deposit={}:{key} tx=- no sender verdict for {}s: {why}",
                self.chain.name,
                self.chain.name,
                now.duration_since(spell.since).as_secs()
            );
        } else {
            warn!(
                "[{}] deposit {key}: no burn this pass, the sender check has no verdict: {why}",
                self.chain.name
            );
        }
    }

    /// Whether a deposit has a `cctp_burn` part that is not abandoned.
    pub(super) async fn deposit_has_part(&self, key: &str) -> Result<bool> {
        self.count_parts_read();
        let (c, k) = (self.chain.name.clone(), key.to_string());
        self.db
            .blocking(move |db| db.cctp_deposit_committed(&c, &k))
            .await
    }

    /// Stores the `others` route of deposits about to be swept to the `others`
    /// target (`REQ-SW-19`: stored when a sweep is planned). False when a
    /// stored route says otherwise (then nothing is planned this pass).
    pub(super) async fn store_others_routes(
        &self,
        registration_url: &str,
        deposits: &[Erc20Deposit],
    ) -> Result<bool> {
        for deposit in deposits {
            let route = self.store_route(registration_url, deposit).await?;
            if route != Some(Route::Others) {
                warn!(
                    "[{}] deposit {}: the stored route is {:?}, not others; not planned this pass",
                    self.chain.name, deposit.key, route
                );
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Fixes a deposit's route in the store (`plan_deposit_route`), and returns
    /// the route that stands.
    async fn store_route(
        &self,
        registration_url: &str,
        deposit: &Erc20Deposit,
    ) -> Result<Option<Route>> {
        let (c, k, t, url) = (
            self.chain.name.clone(),
            deposit.key.clone(),
            deposit.token_address.clone(),
            registration_url.to_string(),
        );
        let target = self.chain.target_for_token(&deposit.token_address);
        self.db
            .blocking(move |db| {
                crate::cctp_routes::plan_deposit_route(db, &c, &k, &t, &target, &url)
                    .map(|(route, _)| route)
            })
            .await
    }

    /// The pre-burn reads for a token's `cctp_burn` target, made once per pass
    /// (`REQ-SW-16`). A transport failure is cached too: no burn this pass.
    pub(super) async fn cctp_reads(&self, token: &str, target: &SweepTarget) -> PassReads {
        let key = token.to_lowercase();
        if let Some(cached) = self.pass_reads.lock().unwrap().get(&key) {
            return cached.clone();
        }
        let reads = match (Address::from_str(token), target.cctp.as_ref()) {
            (Ok(token), Some(cctp)) => match self.read_cctp(token, cctp, target.max).await {
                Ok(reads) => reads,
                Err(e) => e.into_pass_reads(),
            },
            (Err(e), _) => PassReads::Unreadable(format!("token address {token}: {e}")),
            (_, None) => PassReads::Unreadable(format!("token {token}'s target is not cctp_burn")),
        };
        self.pass_reads.lock().unwrap().insert(key, reads.clone());
        reads
    }

    async fn read_cctp(
        &self,
        token: Address,
        cctp: &CctpBurnTarget,
        max: Option<U256>,
    ) -> std::result::Result<PassReads, ReadErr> {
        let src = &self.provider;
        let messenger = cctp.token_messenger;
        let source_transmitter = read(
            src,
            messenger,
            ITokenMessengerV2::localMessageTransmitterCall {},
            "the messenger's localMessageTransmitter",
        )
        .await?
        ._0;
        let source_local_domain = read(
            src,
            source_transmitter,
            IMessageTransmitterV2::localDomainCall {},
            "the source transmitter's localDomain",
        )
        .await?
        ._0;
        let local_minter = read(
            src,
            messenger,
            ITokenMessengerV2::localMinterCall {},
            "the messenger's localMinter",
        )
        .await?
        ._0;
        let burn_limit = if local_minter.is_zero() {
            U256::ZERO
        } else {
            read(
                src,
                local_minter,
                ITokenMinterV2::burnLimitsPerMessageCall { token },
                "the minter's burnLimitsPerMessage",
            )
            .await?
            ._0
        };
        let destination_messenger = read(
            src,
            messenger,
            ITokenMessengerV2::remoteTokenMessengersCall {
                domain: cctp.destination_domain,
            },
            "the messenger's remoteTokenMessengers",
        )
        .await?
        ._0;
        // The fee for the largest part: the fee grows with the amount, so a
        // check at `max` holds for every part (and with `max_fee` 0, any fee
        // above zero fails at every amount alike).
        let min_fee = match read(
            src,
            messenger,
            ITokenMessengerV2::getMinFeeAmountCall {
                amount: max.unwrap_or(U256::MAX),
            },
            "the messenger's getMinFeeAmount",
        )
        .await
        {
            Ok(fee) => MinFee::Amount(fee._0),
            // A messenger without a fee switch reverts: a zero fee.
            Err(ReadErr::Reverted(_)) => MinFee::Reverted,
            Err(e) => return Err(e),
        };

        let dest = self.destinations.get(&cctp.destination).ok_or_else(|| {
            ReadErr::Transport(format!(
                "no RPC provider for the destination {}",
                cctp.destination
            ))
        })?;
        let destination_local_domain = read(
            dest,
            cctp.message_transmitter,
            IMessageTransmitterV2::localDomainCall {},
            "the destination transmitter's localDomain",
        )
        .await?
        ._0;
        if destination_messenger.is_zero() {
            return Ok(PassReads::Unreadable(format!(
                "the messenger names no remote messenger for domain {}",
                cctp.destination_domain
            )));
        }
        let destination_minter = read(
            dest,
            bytes32_to_address(destination_messenger),
            ITokenMessengerV2::localMinterCall {},
            "the destination messenger's localMinter",
        )
        .await?
        ._0;
        let destination_local_token = if destination_minter.is_zero() {
            Address::ZERO
        } else {
            read(
                dest,
                destination_minter,
                ITokenMinterV2::getLocalTokenCall {
                    remoteDomain: cctp.source_domain,
                    remoteToken: address_to_bytes32(token),
                },
                "the destination minter's getLocalToken",
            )
            .await?
            ._0
        };
        Ok(PassReads::Read(Box::new(Reads {
            pre: PreBurnReads {
                source_local_domain,
                destination_local_domain,
                local_minter,
                burn_limit,
                destination_local_token,
                min_fee,
            },
            source_transmitter,
            destination_messenger,
        })))
    }

    /// Raises `cctp_config` when burns on a token stop (and when the reason
    /// changes, then hourly), and logs when the reads agree again.
    fn note_cctp_verdict(&self, token: &str, verdict: &PreBurnVerdict) {
        let token = token.to_lowercase();
        let mut raised = self.cctp_config_raised.lock().unwrap();
        match verdict.alert_detail() {
            Some(detail) => {
                let now = Instant::now();
                let due = match raised.get(&token) {
                    Some((before, at)) => {
                        *before != detail || now.duration_since(*at) >= CCTP_CONFIG_REPEAT
                    }
                    None => true,
                };
                if due {
                    error!(
                        "EVMHOT_ALERT kind=cctp_config network={} deposit=- token={token} burns stopped: {detail}",
                        self.chain.name
                    );
                    raised.insert(token, (detail, now));
                }
            }
            None if verdict.may_burn() && raised.remove(&token).is_some() => {
                info!(
                    "[{}] cctp_config for {token} is over: the pre-burn reads agree again",
                    self.chain.name
                );
            }
            // Still agreeing, or a transport failure: the spell is unchanged.
            None => {}
        }
    }

    #[cfg(test)]
    pub(crate) fn cctp_config_raised(&self, token: &str) -> Option<String> {
        self.cctp_config_raised
            .lock()
            .unwrap()
            .get(&token.to_lowercase())
            .map(|(detail, _)| detail.clone())
    }

    /// Σ of the amounts of these deposits' parts not abandoned: what counts as
    /// paid in what they are owed (`remaining_owed`).
    pub(super) async fn parts_paid(&self, keys: &[String]) -> Result<U256> {
        let mut paid = U256::ZERO;
        for part in self.live_parts_of(keys).await? {
            paid += U256::from_str(&part.amount)?;
        }
        Ok(paid)
    }

    /// These deposits' parts that are not abandoned, oldest first, in one read.
    pub(super) async fn live_parts_of(&self, keys: &[String]) -> Result<Vec<CctpPart>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        self.count_parts_read();
        let (c, k) = (self.chain.name.clone(), keys.to_vec());
        Ok(self
            .db
            .blocking(move |db| db.cctp_parts_for_deposits(&c, &k))
            .await?
            .into_iter()
            .filter(|p| p.state != PartState::Abandoned)
            .collect())
    }

    /// A deposit's parts that are not abandoned, oldest first.
    async fn live_parts(&self, key: &str) -> Result<Vec<CctpPart>> {
        self.live_parts_of(std::slice::from_ref(&key.to_string()))
            .await
    }

    /// What a deposit has committed to parts, and so what is left to burn.
    async fn committed(&self, deposit: &Erc20Deposit) -> Result<Committed> {
        let live = self.live_parts(&deposit.key).await?;
        Ok(Committed {
            owed: self.remaining_owed(std::slice::from_ref(deposit)).await?,
            next_index: live.iter().map(|p| p.part_index + 1).max().unwrap_or(0),
            has_parts: !live.is_empty(),
        })
    }

    /// Amendment 0008 A2: a deposit with nothing left to burn whose parts are
    /// all in flight (burned or attested) or minted is `burned`. It leaves the
    /// sweeper's plan for good: no automatic path plans it, sweeps it, or sends
    /// `deposit_swept` for it; its mints settle it (T-005-07 to T-005-10). A
    /// deposit with a part `burning` (its intent is open) or `landed` (an
    /// operator's case, INV-5) is not burned. True when it was marked now.
    pub(super) async fn mark_burned_if_covered(&self, deposit: &Erc20Deposit) -> Result<bool> {
        let live = self.live_parts(&deposit.key).await?;
        if live.is_empty()
            || !live
                .iter()
                .all(|p| p.state.in_flight() || p.state == PartState::Minted)
        {
            return Ok(false);
        }
        if !self
            .remaining_owed(std::slice::from_ref(deposit))
            .await?
            .is_zero()
        {
            return Ok(false);
        }
        let (c, k) = (self.chain.name.clone(), deposit.key.clone());
        let marked = self
            .db
            .blocking(move |db| db.mark_erc20_deposit_burned(&c, &k))
            .await?;
        if marked {
            info!(
                "[{}] deposit {} is burned: {} part(s) in flight cover its {}; it waits for their mints",
                self.chain.name,
                deposit.key,
                live.len(),
                deposit.amount
            );
        }
        Ok(marked)
    }

    /// One address's deposits of a `cctp_burn` token on the `cctp_burn` route:
    /// at most one approval or burn this pass (`REQ-SW-16`).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn plan_cctp(
        &self,
        reg: &str,
        address_str: &str,
        address: Address,
        wallet: &alloy::network::EthereumWallet,
        registration_url: &str,
        deposits: Vec<Erc20Deposit>,
        others: &[Erc20Deposit],
    ) -> Result<Outcome> {
        let token_str = deposits[0].token_address.clone();
        let target = self.chain.target_for_token(&token_str);
        let cctp = target
            .cctp
            .clone()
            .ok_or_else(|| anyhow!("token {token_str}'s target is not cctp_burn"))?;
        let token = Address::from_str(&token_str)?;

        // 0. A part left `burning` under an intent that ended without a burn (a
        // process stopped between the two writes) is abandoned before anything
        // is counted. A `landed` part is never touched.
        let keys: Vec<String> = deposits.iter().map(|d| d.key.clone()).collect();
        self.abandon_closed_burning_parts(&keys).await?;

        // 1. A per_transfer target needs each deposit's sender (REQ-SW-15).
        let (mut live, no_sender): (Vec<Erc20Deposit>, Vec<Erc20Deposit>) =
            deposits.into_iter().partition(|d| d.from_address.is_some());
        if !no_sender.is_empty() {
            let keys: Vec<String> = no_sender.iter().map(|d| d.key.clone()).collect();
            self.send_to_review(&keys, "no_sender", None, false).await?;
        }
        if live.is_empty() {
            return Ok(Outcome::Idle);
        }

        // 2. What each deposit is still owed, its own parts counted as paid, so
        // a split deposit is burned part by part and never twice (INV-5).
        let mut committed = Vec::with_capacity(live.len());
        for deposit in &live {
            committed.push(self.committed(deposit).await?);
        }
        if committed.iter().all(|c| c.owed.is_zero()) {
            // Nothing left to burn, and not `burned` (the partition marks those):
            // a part is `landed` (an operator's case, INV-5). Nothing is sent.
            return Ok(Outcome::Idle);
        }
        // 2b. The sender check (REQ-SW-17), decided once per deposit and stored:
        // a contract sender goes to a person (contract_sender) and leaves this
        // pass's plan (the blocked read of step 4 counts it once), and no verdict
        // means no burn this pass. A deposit not cleared, still detected, counts
        // in what the pair owes (REQ-SW-14).
        let mut cleared = vec![false; live.len()];
        let mut held = vec![false; live.len()];
        for (i, deposit) in live.iter().enumerate() {
            if committed[i].owed.is_zero() {
                continue;
            }
            match self.sender_verdict(deposit).await? {
                Some(v) if v.may_burn() => cleared[i] = true,
                Some(_) => {
                    self.send_to_review(
                        std::slice::from_ref(&deposit.key),
                        "contract_sender",
                        None,
                        false,
                    )
                    .await?;
                    held[i] = true;
                }
                None => {}
            }
        }
        let mut idx = 0;
        live.retain(|_| {
            idx += 1;
            !held[idx - 1]
        });
        let mut idx = 0;
        committed.retain(|_| {
            idx += 1;
            !held[idx - 1]
        });
        let mut idx = 0;
        cleared.retain(|_| {
            idx += 1;
            !held[idx - 1]
        });
        // 3. The pre-burn reads, once per pass, and their check. Made before the
        // return below, so `cctp_config` is raised and cleared even while every
        // deposit waits for its sender verdict.
        let reads = self.cctp_reads(&token_str, &target).await;
        let verdict = reads.verdict(&cctp, target.max.unwrap_or(U256::MAX));
        self.note_cctp_verdict(&token_str, &verdict);
        if !cleared.iter().any(|c| *c) {
            return Ok(Outcome::Idle);
        }
        match &verdict {
            PreBurnVerdict::Agrees => {}
            PreBurnVerdict::SkipPass(why) => {
                warn!(
                    "[{}] no burn of {token_str} this pass: a pre-burn read failed: {why}",
                    self.chain.name
                );
                return Ok(Outcome::Idle);
            }
            PreBurnVerdict::Mismatch(_) => return Ok(Outcome::Idle),
        }

        // 4. The balance covers everything owed on the pair (REQ-SW-14): the
        // deposits waiting for a person are reserved for what they are still
        // owed, their parts counted as paid.
        let blocked = {
            let (c, r, t) = (self.chain.name.clone(), reg.to_string(), token_str.clone());
            self.db
                .blocking(move |db| db.blocking_erc20_deposits(&c, &r, &t))
                .await?
        };
        let mut owed_total =
            self.remaining_owed(&blocked).await? + self.remaining_owed(others).await?;
        for c in &committed {
            owed_total += c.owed;
        }
        let balance = get_token_balance(&self.provider, token, address).await?;
        if balance < owed_total {
            let keys: Vec<String> = live
                .iter()
                .zip(&committed)
                .zip(&cleared)
                .filter(|((_, c), ok)| **ok && !c.owed.is_zero())
                .map(|((d, _), _)| d.key.clone())
                .collect();
            if !keys.is_empty() {
                self.send_to_review(&keys, "balance_shortfall", None, false)
                    .await?;
            }
            return Ok(Outcome::Idle);
        }

        // 5. The oldest deposit with something left to burn: its next part.
        for (i, (deposit, c)) in live.iter().zip(&committed).enumerate() {
            if !cleared[i] {
                continue;
            }
            if c.owed.is_zero() {
                // A `landed` part covers it (see above): nothing is sent.
                debug!(
                    "[{}] deposit {}: nothing left to burn",
                    self.chain.name, deposit.key
                );
                continue;
            }
            let Some(amount) = next_sweep_part(c.owed, target.min, target.max, true) else {
                if c.has_parts {
                    self.alert_once(&deposit.key, "dust").await?;
                } else {
                    info!(
                        "[{}] ERC20 deposit {} waiting: {} is below the target minimum {}",
                        self.chain.name,
                        deposit.key,
                        c.owed,
                        target.min.unwrap_or_default()
                    );
                }
                continue;
            };
            // REQ-SW-19: the route is stored now that a burn is planned.
            let route = self.store_route(registration_url, deposit).await?;
            if route != Some(Route::CctpBurn) {
                info!(
                    "[{}] deposit {}: its stored route is {:?}; replanned next pass",
                    self.chain.name, deposit.key, route
                );
                continue;
            }
            // REQ-SW-16: the allowance is read on chain before each burn.
            let allowance = read(
                &self.provider,
                token,
                IErc20::allowanceCall {
                    owner: address,
                    spender: cctp.token_messenger,
                },
                "the deposit address's allowance",
            )
            .await
            .map_err(ReadErr::into_anyhow)?
            ._0;
            if allowance < amount {
                let approvals = self
                    .accepted_approvals(&deposit.key, cctp.token_messenger)
                    .await?;
                if approvals.len() >= MAX_SHORT_APPROVALS {
                    warn!(
                        "[{}] deposit {}: {} accepted approvals of the messenger left the \
                         allowance at {allowance}, below {amount}; not approving again",
                        self.chain.name,
                        deposit.key,
                        approvals.len()
                    );
                    self.send_to_review(
                        std::slice::from_ref(&deposit.key),
                        "sweep_review",
                        approvals.last().map(String::as_str),
                        false,
                    )
                    .await?;
                    continue;
                }
            }
            let sent = if allowance < amount {
                info!(
                    "[{}] deposit {}: allowance {allowance} to the messenger is below {amount}; approving",
                    self.chain.name, deposit.key
                );
                self.send_cctp(
                    reg,
                    address_str,
                    address,
                    wallet,
                    deposit,
                    c.next_index,
                    CctpSend::Approve {
                        token,
                        messenger: cctp.token_messenger,
                    },
                )
                .await
            } else {
                // The mint is never before this head (amendment A2, A4).
                let dest_head = self.destination_head(&cctp.destination).await?;
                self.send_cctp(
                    reg,
                    address_str,
                    address,
                    wallet,
                    deposit,
                    c.next_index,
                    CctpSend::Burn {
                        token,
                        amount,
                        cctp: &cctp,
                        dest_head,
                    },
                )
                .await
            };
            match sent {
                Ok(()) => return Ok(Outcome::Sent),
                Err(e) => {
                    #[cfg(test)]
                    if e.to_string().contains("test crash") {
                        return Err(e);
                    }
                    self.handle_group_failure(std::slice::from_ref(deposit), &e)
                        .await?;
                    if self.address_has_open_intent(reg).await? {
                        return Ok(Outcome::Sent);
                    }
                }
            }
        }
        Ok(Outcome::Idle)
    }

    /// The newest transaction of each accepted approval of `messenger` made
    /// for a deposit.
    async fn accepted_approvals(&self, key: &str, messenger: Address) -> Result<Vec<String>> {
        let c = self.chain.name.clone();
        Ok(self
            .db
            .blocking(move |db| db.sweep_intents_in_state(&c, "succeeded"))
            .await?
            .into_iter()
            .filter(|i| kind(i) == Some(CctpKind::Approve))
            .filter(|i| i.keys.iter().any(|k| k == key))
            .filter(|i| Address::from_str(&i.target).ok() == Some(messenger))
            .filter_map(|i| i.txs.last().map(|t| t.hash.clone()))
            .collect())
    }

    async fn destination_head(&self, destination: &str) -> Result<u64> {
        let provider = self
            .destinations
            .get(destination)
            .ok_or_else(|| anyhow!("no RPC provider for the destination {destination}"))?;
        Ok(provider.get_block_number().await?)
    }

    /// An approval or a burn, as a sweep intent (`REQ-SW-13`): its gas through
    /// the faucet (`REQ-FC-1`), the intent written before signing (with the
    /// part, for a burn), an explicit nonce, stored, then broadcast.
    #[allow(clippy::too_many_arguments)]
    async fn send_cctp(
        &self,
        reg: &str,
        address_str: &str,
        address: Address,
        wallet: &alloy::network::EthereumWallet,
        deposit: &Erc20Deposit,
        part_index: u64,
        send: CctpSend<'_>,
    ) -> Result<()> {
        let (to, data, kind, amount, target) = match &send {
            CctpSend::Approve { token, messenger } => (
                *token,
                IErc20::approveCall {
                    spender: *messenger,
                    value: U256::MAX,
                }
                .abi_encode(),
                CctpKind::Approve,
                U256::MAX,
                *messenger,
            ),
            CctpSend::Burn {
                token,
                amount,
                cctp,
                ..
            } => (
                cctp.token_messenger,
                ITokenMessengerV2::depositForBurnCall {
                    amount: *amount,
                    destinationDomain: cctp.destination_domain,
                    mintRecipient: address_to_bytes32(cctp.mint_recipient),
                    burnToken: *token,
                    destinationCaller: B256::ZERO,
                    maxFee: cctp.max_fee,
                    minFinalityThreshold: cctp.min_finality_threshold,
                }
                .abi_encode(),
                CctpKind::Burn,
                *amount,
                cctp.token_messenger,
            ),
        };
        let estimated = self
            .provider
            .estimate_gas(
                &TransactionRequest::default()
                    .with_from(address)
                    .with_to(to)
                    .with_input(data.clone()),
            )
            .await?;
        let gas_limit = estimated + estimated / 10;
        let fees = self.provider.estimate_eip1559_fees(None).await?;
        self.ensure_gas(address_str, address, gas_limit, fees.max_fee_per_gas)
            .await?;

        let keys = [deposit.key.clone()];
        let intent_id = self
            .create_intent_in_group(
                reg,
                address_str,
                &deposit.token_address,
                &keys,
                part_index,
                &amount.to_string(),
                &target.to_string(),
                Some(kind),
            )
            .await?;
        if let CctpSend::Burn {
            amount,
            cctp,
            dest_head,
            ..
        } = &send
        {
            // The part, `burning`, with the destination's head, before signing.
            let new = NewCctpPart {
                chain: self.chain.name.clone(),
                deposit_key: deposit.key.clone(),
                part_index,
                amount: amount.to_string(),
                burn_intent_id: intent_id,
                dest_head: *dest_head,
                params: params_of(cctp),
            };
            self.db
                .blocking(move |db| db.create_cctp_part(&new))
                .await?;
        }
        #[cfg(test)]
        self.crash_if(super::CrashPoint::AfterIntentCreated)?;
        let nonce = self.next_nonce(reg, address).await?;
        let request = TransactionRequest::default()
            .with_from(address)
            .with_to(to)
            .with_input(data)
            .with_gas_limit(gas_limit)
            .with_nonce(nonce)
            .with_chain_id(self.chain.chain_id)
            .with_max_fee_per_gas(fees.max_fee_per_gas)
            .with_max_priority_fee_per_gas(fees.max_priority_fee_per_gas);
        info!(
            "[{}] {} for deposit {} (part {part_index}, amount {}) at nonce {nonce}",
            self.chain.name,
            match kind {
                CctpKind::Approve => "approval of the messenger",
                CctpKind::Burn => "depositForBurn",
            },
            deposit.key,
            amount
        );
        self.sign_store_broadcast(intent_id, nonce, request, wallet)
            .await
    }

    /// The part a burn intent carries.
    async fn burn_part_of(&self, intent: &SweepIntent) -> Result<Option<CctpPart>> {
        let Some(key) = intent.keys.first() else {
            return Ok(None);
        };
        let (c, k, id) = (self.chain.name.clone(), key.clone(), intent.id);
        Ok(self
            .db
            .blocking(move |db| db.cctp_parts_for_deposit(&c, &k))
            .await?
            .into_iter()
            .find(|p| p.burn_intent_id == id))
    }

    /// A burn intent ended without a burn (failed, dropped, or a final review):
    /// its part stops counting as committed.
    pub(super) async fn abandon_burn_part(&self, intent: &SweepIntent) -> Result<()> {
        if kind(intent) != Some(CctpKind::Burn) {
            return Ok(());
        }
        let Some(part) = self.burn_part_of(intent).await? else {
            return Ok(());
        };
        let id = part.id;
        if self.db.blocking(move |db| db.abandon_cctp_part(id)).await? {
            info!(
                "[{}] part {} of deposit {} abandoned: its burn intent {} ended without a burn",
                self.chain.name, part.part_index, part.deposit_key, intent.id
            );
        }
        Ok(())
    }

    /// `burning` parts of these deposits whose burn intent ended without a
    /// burn (failed, dropped, a final review, or closed by an operator) are
    /// abandoned. Normally the part is abandoned when its intent ends; this
    /// covers a process that stopped between the two writes. Only `burning`
    /// parts are looked at: a `landed` part (a burn that left the address and
    /// failed its check) is never abandoned here (INV-5). A burn that landed is
    /// marked `landed` before its intent ends in review, so a `burning` part
    /// under a `review` intent is one whose burn never showed a receipt.
    pub(super) async fn abandon_closed_burning_parts(&self, keys: &[String]) -> Result<()> {
        // Called for any failed deposit: a network with no cctp_burn target and
        // no part in the store reads nothing.
        if !self.network_may_have_parts() {
            return Ok(());
        }
        let parts: Vec<CctpPart> = self
            .live_parts_of(keys)
            .await?
            .into_iter()
            .filter(|p| p.state == PartState::Burning)
            .collect();
        if parts.is_empty() {
            return Ok(());
        }
        let mut ended: Vec<i64> = Vec::new();
        for state in ["failed", "dropped", "review", "closed_by_operator"] {
            let c = self.chain.name.clone();
            ended.extend(
                self.db
                    .blocking(move |db| db.sweep_intents_in_state(&c, state))
                    .await?
                    .into_iter()
                    .map(|i| i.id),
            );
        }
        for part in parts
            .into_iter()
            .filter(|p| ended.contains(&p.burn_intent_id))
        {
            let id = part.id;
            self.db.blocking(move |db| db.abandon_cctp_part(id)).await?;
            warn!(
                "[{}] part {} of failed deposit {} abandoned (its burn intent {} ended without a burn)",
                self.chain.name, part.part_index, part.deposit_key, part.burn_intent_id
            );
        }
        Ok(())
    }

    /// Acts on an approval's or a burn's receipt, at or below the detection
    /// height. Returns whether a reviewed intent turned out settled.
    pub(super) async fn apply_cctp_receipt(
        &self,
        intent: &SweepIntent,
        kind: CctpKind,
        tx: &IntentTx,
        receipt: &TransactionReceipt,
        address: Address,
    ) -> Result<bool> {
        debug_assert_ne!(intent.token_address, NATIVE_TOKEN);
        match kind {
            CctpKind::Approve => {
                if !receipt.inner.status() {
                    warn!("[{}] approval {} reverted", self.chain.name, tx.hash);
                    self.finish_intent(intent.id, "failed").await?;
                    self.record_failure(
                        &intent.keys,
                        &format!("approval reverted (receipt status 0): {}", tx.hash),
                    )
                    .await?;
                    return Ok(false);
                }
                // The allowance itself is read again before the burn.
                info!("[{}] approval {} accepted", self.chain.name, tx.hash);
                self.finish_intent(intent.id, "succeeded").await?;
                self.release_if_reviewed(intent).await
            }
            CctpKind::Burn => {
                let part = self
                    .burn_part_of(intent)
                    .await?
                    .ok_or_else(|| anyhow!("burn intent {} has no part", intent.id))?;
                if !receipt.inner.status() {
                    // Reverted at or below the detection height: nothing left the
                    // address. The part is abandoned before the intent ends, so a
                    // stop between the two writes is applied again next pass (both
                    // writes are guarded by state).
                    warn!("[{}] burn {} reverted", self.chain.name, tx.hash);
                    self.abandon_burn_part(intent).await?;
                    #[cfg(test)]
                    self.crash_if(super::CrashPoint::PartAbandonedIntentOpen)?;
                    self.finish_intent(intent.id, "failed").await?;
                    self.record_failure(
                        &intent.keys,
                        &format!("burn reverted (receipt status 0): {}", tx.hash),
                    )
                    .await?;
                    return Ok(false);
                }
                let want = self.burn_expectations(intent, &part, address).await?;
                match evaluate_burn_receipt(receipt, &want, now_unix()) {
                    BurnVerdict::Accepted(record) => {
                        let id = part.id;
                        let rec = record.clone();
                        if !self
                            .db
                            .blocking(move |db| db.mark_cctp_part_burned(id, &rec))
                            .await?
                        {
                            warn!(
                                "[{}] part {} was not burning when its burn {} was accepted",
                                self.chain.name, part.id, tx.hash
                            );
                        }
                        self.finish_intent(intent.id, "succeeded").await?;
                        info!(
                            "[{}] burn {} accepted at block {}: part {} of deposit {} ({}) is in flight",
                            self.chain.name,
                            record.tx_hash,
                            record.block_number,
                            part.part_index,
                            part.deposit_key,
                            part.amount
                        );
                        self.release_if_reviewed(intent).await
                    }
                    BurnVerdict::Review(why) => {
                        // INV-5: the receipt is a success, so funds may have left the
                        // address. The part is `landed` (committed, never abandoned
                        // automatically) before anything else is written: the deposit
                        // stays owed nothing for that part, whatever its status later.
                        warn!(
                            "[{}] burn {} landed but needs review: {why}",
                            self.chain.name, tx.hash
                        );
                        let landed = BurnRecord {
                            tx_hash: tx.hash.clone(),
                            block_number: receipt.block_number.unwrap_or_default(),
                            block_hash: receipt
                                .block_hash
                                .map(|h| h.to_string())
                                .unwrap_or_default(),
                            accepted_at: now_unix(),
                            message: String::new(),
                        };
                        let id = part.id;
                        self.db
                            .blocking(move |db| db.mark_cctp_part_landed(id, &landed))
                            .await?;
                        self.send_to_review(&intent.keys, "sweep_review", Some(&tx.hash), false)
                            .await?;
                        self.finish_intent(intent.id, "review").await?;
                        Ok(false)
                    }
                    BurnVerdict::Reverted => unreachable!("checked above"),
                }
            }
        }
    }

    /// An intent that had been sent to review (its nonce used, no receipt yet)
    /// turned out to have landed: its deposits go back to `detected`.
    async fn release_if_reviewed(&self, intent: &SweepIntent) -> Result<bool> {
        if !intent.reviewed {
            return Ok(false);
        }
        let (c, keys) = (self.chain.name.clone(), intent.keys.clone());
        self.db
            .blocking(move |db| db.release_review_deposits_for_keys(&c, &keys, false))
            .await?;
        Ok(true)
    }

    /// What the burn's receipt must show: the part's own parameters, and the
    /// minter, source transmitter and destination messenger read this pass.
    async fn burn_expectations(
        &self,
        intent: &SweepIntent,
        part: &CctpPart,
        depositor: Address,
    ) -> Result<BurnExpectations> {
        let target = self.chain.target_for_token(&intent.token_address);
        let messenger = Address::from_str(&part.params.token_messenger)?;
        // REQ-SW-19 refuses, at load, a change to a target with a part burning,
        // so the live target's reads are the part's.
        if target.cctp.as_ref().map(|c| c.token_messenger) != Some(messenger) {
            return Err(anyhow!(
                "burn intent {}: the token's target no longer names the part's messenger",
                intent.id
            ));
        }
        let reads = match self.cctp_reads(&intent.token_address, &target).await {
            PassReads::Read(reads) => reads,
            other => {
                return Err(anyhow!(
                    "burn intent {}: cannot check its receipt this pass: {other:?}",
                    intent.id
                ))
            }
        };
        Ok(BurnExpectations {
            token: Address::from_str(&intent.token_address)?,
            messenger,
            depositor,
            amount: U256::from_str(&part.amount)?,
            mint_recipient: address_to_bytes32(Address::from_str(&part.params.mint_recipient)?),
            source_domain: part.params.source_domain,
            destination_domain: part.params.destination_domain,
            destination_messenger: reads.destination_messenger,
            max_fee: U256::from_str(&part.params.max_fee)?,
            min_finality_threshold: part.params.min_finality_threshold,
            minter: reads.pre.local_minter,
            source_transmitter: reads.source_transmitter,
        })
    }
}

/// What `send_cctp` sends.
enum CctpSend<'a> {
    Approve {
        token: Address,
        messenger: Address,
    },
    Burn {
        token: Address,
        amount: U256,
        cctp: &'a CctpBurnTarget,
        dest_head: u64,
    },
}
