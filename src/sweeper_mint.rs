//! The mint of each attested part (amendment 0008 A4, `REQ-SW-18`; F-005
//! T-005-08): once per pass, after attestation, every `attested` part is
//! looked for on its destination, and a mint that passes the check is
//! recorded on the part, which becomes `minted`.
//!
//! **Order** (`REQ-SW-18`, "finding it"):
//! 1. The mint transaction the attestation API reported for the part
//!    (`destinationMintTxHash`), when an answer the attestation leg read
//!    carried one. No request is made for it here: the API is asked only on
//!    the attestation leg's own schedule, and the hash is kept in memory.
//! 2. Otherwise `usedNonces(nonce)` on the part's transmitter. When it is set,
//!    `MessageReceived` logs filtered on the nonce (an indexed topic) are
//!    searched in ranges of [`LOG_RANGE`] blocks, from the destination head
//!    recorded on the burn's intent up to the destination's detection height,
//!    at most [`MAX_RANGES_PER_PASS`] ranges per part per pass. How far the
//!    search got is kept in memory, only ever up to the detection height; a
//!    search that reaches the detection height without a passing mint starts
//!    again from the recorded head on the next pass (an endpoint may have
//!    answered an empty list for a range it had not indexed), and a miss that
//!    lasts is warned about, at most hourly. That miss, and a transaction
//!    that used the nonce but whose mint does not pass, are kept for the part
//!    and named by `cctp_unminted` (`sweeper_unminted.rs`).
//! 3. Otherwise nothing: the part is left `attested` for the relayer (T-005-09).
//!
//! **The check** ([`evaluate_mint_receipt`]): the receipt is at or below the
//! destination's detection height and a success; it holds exactly one
//! `MessageReceived` from the part's transmitter with the part's nonce, whose
//! source domain and sender (the source messenger) are the part's and whose
//! message body is the part's message; between the previous `MessageReceived`
//! from that transmitter in the receipt (or its start) and this one there is
//! exactly one `Transfer(0x0 -> mint recipient)` of the destination token, for
//! the burned amount less the fee executed, and any `MintAndWithdraw` from the
//! destination messenger there agrees with it. That `Transfer` is the sweep
//! coordinate (`REQ-SW-10`, on the destination). So in a relay that batches
//! several messages, each part takes the `Transfer` inside its own call.
//!
//! **The body.** It must equal the part's attested message body in every field
//! the burn fixed (version, token, recipient, amount, sender, maximum fee, hook
//! data). The two fields the attester fills in may differ: `expirationBlock`,
//! since someone may relay an earlier attestation of the same nonce than the
//! one stored after a re-attestation, and `feeExecuted`, which is read from the
//! received body (what the transmitter executed) and must not exceed the
//! part's maximum fee. The minted amount must be the burned amount less it.
//! While `max_fee` is 0 (the only case built), a mint short of the burn never
//! passes.
//!
//! **Reorganisations.** Nothing is recorded above the detection height, and the
//! receipt is read again when acted on, so a mint a reorganisation removes
//! before then is never recorded; its part stays `attested`.
//!
//! **The deposit.** A minted part is the record of its sweep: its transaction
//! and coordinate are on the part, never a row of `sweeps`, so the amount is
//! counted once (`remaining_owed`). When every part of a `burned` deposit is
//! minted, the same pass moves it to `swept` with its `deposit_swept` 1.1.0
//! in one transaction (`REQ-WH-7`, `REQ-WH-12`; `sweeper_swept.rs`); nothing
//! is sent from here.

use super::Sweeper;
use crate::cctp_abi::{
    address_to_bytes32, bytes32_to_address, BurnMessageV2, IErc20, IMessageTransmitterV2,
    ITokenMessengerV2, MessageV2,
};
use crate::db::{CctpPart, MintRecord, PartState};
use alloy::network::TransactionBuilder;
use alloy::primitives::{Address, B256, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::rpc::types::{Filter, TransactionReceipt, TransactionRequest};
use alloy::sol_types::{SolCall, SolEvent};
use alloy::transports::BoxTransport;
use anyhow::{anyhow, Result};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use tracing::{debug, error, info, warn};

/// Blocks per `eth_getLogs` of the `MessageReceived` search.
pub(crate) const LOG_RANGE: u64 = 1_000;
/// Ranges one part's search may cover in one pass.
pub(crate) const MAX_RANGES_PER_PASS: u64 = 10;
/// A used nonce whose search keeps reaching the detection height with no
/// passing mint is warned about once it has lasted this long (a mint just
/// above the detection height is the usual, short-lived reason)...
const MISSING_WARN_AFTER_SECS: u64 = 5 * 60;
/// ...then again at most this often.
const MISSING_WARN_EVERY_SECS: u64 = 60 * 60;

/// What the mint lookup remembers between passes, per part id. In memory only.
#[derive(Default)]
pub(super) struct MintLookup {
    /// The mint transaction the attestation API reported.
    reported: HashMap<i64, B256>,
    /// The first destination block the log search has not covered.
    next_from: HashMap<i64, u64>,
    /// Transactions already refused for a part: logged once.
    refused: HashSet<(i64, B256)>,
    /// When a part's used nonce was first searched up to the detection height
    /// with no passing mint found, and when that was last warned about.
    missing_since: HashMap<i64, u64>,
    missing_warned: HashMap<i64, u64>,
    /// Why a part with a used nonce has no passing mint yet, as the latest
    /// pass found it: named by `cctp_unminted` (`sweeper_unminted.rs`).
    problem: HashMap<i64, String>,
}

impl MintLookup {
    fn retain(&mut self, live: &HashSet<i64>) {
        self.reported.retain(|id, _| live.contains(id));
        self.next_from.retain(|id, _| live.contains(id));
        self.refused.retain(|(id, _)| live.contains(id));
        self.missing_since.retain(|id, _| live.contains(id));
        self.missing_warned.retain(|id, _| live.contains(id));
        self.problem.retain(|id, _| live.contains(id));
    }

    fn forget(&mut self, id: i64) {
        self.reported.remove(&id);
        self.next_from.remove(&id);
        self.refused.retain(|(p, _)| *p != id);
        self.clear_missing(id);
    }

    fn clear_missing(&mut self, id: i64) {
        self.missing_since.remove(&id);
        self.missing_warned.remove(&id);
        self.problem.remove(&id);
    }
}

/// What a part's mint must show, from what is stored with the part (never
/// live configuration, `REQ-SW-19`).
#[derive(Clone, Debug)]
pub(crate) struct MintExpectations {
    /// The destination's `MessageTransmitterV2`.
    pub transmitter: Address,
    pub nonce: B256,
    pub source_domain: u32,
    /// The source messenger, as `MessageReceived.sender` carries it.
    pub sender: B256,
    /// The destination messenger (the message's recipient): `MintAndWithdraw`
    /// comes from it.
    pub destination_messenger: Address,
    /// The part's attested burn body.
    pub body: BurnMessageV2,
    pub token: Address,
    pub recipient: Address,
    /// The burned amount.
    pub amount: U256,
    pub max_fee: U256,
}

impl MintExpectations {
    /// From an attested part. An error means the part's stored data does not
    /// hold together, which the attestation check should have made impossible.
    pub(crate) fn of(part: &CctpPart) -> Result<Self> {
        let att = part
            .attestation
            .as_ref()
            .ok_or_else(|| anyhow!("part {} has no attestation", part.id))?;
        let p = &part.params;
        let message = MessageV2::decode(&alloy::primitives::hex::decode(&att.message)?)
            .map_err(|e| anyhow!("part {}: stored message: {e}", part.id))?;
        let body = BurnMessageV2::decode(&message.body)
            .map_err(|e| anyhow!("part {}: stored message body: {e}", part.id))?;
        let want = Self {
            transmitter: Address::from_str(&p.message_transmitter)?,
            nonce: B256::from_str(&att.nonce)?,
            source_domain: p.source_domain,
            sender: address_to_bytes32(Address::from_str(&p.token_messenger)?),
            destination_messenger: bytes32_to_address(message.recipient),
            token: Address::from_str(&p.destination_token)?,
            recipient: Address::from_str(&p.mint_recipient)?,
            amount: U256::from_str(&part.amount)?,
            max_fee: U256::from_str(&p.max_fee)?,
            body,
        };
        let consistent = message.nonce == want.nonce
            && message.source_domain == want.source_domain
            && message.destination_domain == p.destination_domain
            && message.sender == want.sender
            && want.body.amount == want.amount
            && want.body.mint_recipient == address_to_bytes32(want.recipient);
        if !consistent {
            return Err(anyhow!(
                "part {}: the stored message is not the part's (nonce, domains, sender, amount or recipient)",
                part.id
            ));
        }
        Ok(want)
    }
}

/// What a destination receipt says about a part's mint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MintVerdict {
    /// Not mined, or above the destination's detection height: not acted on yet.
    NotYet,
    /// Not this part's mint, or not one that passes.
    Refused(String),
    /// The mint passed: its coordinate.
    Passed(MintRecord),
}

fn topic_log(
    log: &alloy::rpc::types::Log,
    address: Address,
    topic: B256,
) -> Option<(&[B256], &alloy::primitives::Bytes)> {
    (log.address() == address && log.topics().first() == Some(&topic))
        .then(|| (log.topics(), &log.data().data))
}

/// The mint check (`REQ-SW-18`); see the module's documentation.
pub(crate) fn evaluate_mint_receipt(
    receipt: &TransactionReceipt,
    want: &MintExpectations,
    detection_height: u64,
) -> MintVerdict {
    let Some(block_number) = receipt.block_number else {
        return MintVerdict::NotYet;
    };
    if block_number > detection_height {
        return MintVerdict::NotYet;
    }
    if !receipt.inner.status() {
        return MintVerdict::Refused("the transaction reverted".into());
    }
    let logs = receipt.inner.logs();
    let received_sig = IMessageTransmitterV2::MessageReceived::SIGNATURE_HASH;

    // Every MessageReceived from the transmitter, by position in the receipt.
    let received: Vec<(usize, Option<IMessageTransmitterV2::MessageReceived>)> = logs
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            topic_log(l, want.transmitter, received_sig).map(|(t, d)| {
                (
                    i,
                    IMessageTransmitterV2::MessageReceived::decode_raw_log(
                        t.iter().copied(),
                        d,
                        true,
                    )
                    .ok(),
                )
            })
        })
        .collect();
    let ours: Vec<usize> = received
        .iter()
        .enumerate()
        .filter(|(_, (_, ev))| ev.as_ref().is_some_and(|e| e.nonce == want.nonce))
        .map(|(k, _)| k)
        .collect();
    let k = match ours.as_slice() {
        [k] => *k,
        [] => {
            return MintVerdict::Refused(format!(
                "no MessageReceived from the transmitter {} with nonce {}",
                want.transmitter, want.nonce
            ))
        }
        many => {
            return MintVerdict::Refused(format!(
                "{} MessageReceived logs with nonce {}",
                many.len(),
                want.nonce
            ))
        }
    };
    let (at, ev) = (&received[k].0, received[k].1.as_ref().expect("decoded"));

    let mut wrong: Vec<&str> = Vec::new();
    if ev.sourceDomain != want.source_domain {
        wrong.push("sourceDomain");
    }
    if ev.sender != want.sender {
        wrong.push("sender");
    }
    let fee_executed = match BurnMessageV2::decode(&ev.messageBody) {
        Ok(b) => {
            let w = &want.body;
            let same = b.version == w.version
                && b.burn_token == w.burn_token
                && b.mint_recipient == w.mint_recipient
                && b.amount == w.amount
                && b.message_sender == w.message_sender
                && b.max_fee == w.max_fee
                && b.hook_data == w.hook_data;
            if !same {
                wrong.push("messageBody");
            }
            b.fee_executed
        }
        Err(_) => {
            wrong.push("messageBody");
            U256::ZERO
        }
    };
    if !wrong.is_empty() {
        return MintVerdict::Refused(format!(
            "the MessageReceived for the nonce differs from the part's message in: {}",
            wrong.join(", ")
        ));
    }
    if fee_executed > want.max_fee || fee_executed >= want.amount {
        return MintVerdict::Refused(format!(
            "fee executed {fee_executed} is above the part's maximum fee {} or not below its amount",
            want.max_fee
        ));
    }
    let expected = want.amount - fee_executed;

    // This message's own logs: after the previous MessageReceived from the
    // transmitter (or the receipt's start), before this one.
    let start = if k == 0 { 0 } else { received[k - 1].0 + 1 };
    let segment = &logs[start..*at];
    let transfers: Vec<(&alloy::rpc::types::Log, IErc20::Transfer)> = segment
        .iter()
        .filter_map(|l| {
            topic_log(l, want.token, IErc20::Transfer::SIGNATURE_HASH)
                .and_then(|(t, d)| {
                    IErc20::Transfer::decode_raw_log(t.iter().copied(), d, true).ok()
                })
                .filter(|t| t.from == Address::ZERO && t.to == want.recipient)
                .map(|t| (l, t))
        })
        .collect();
    let (log, transfer) = match transfers.as_slice() {
        [one] => one,
        other => {
            return MintVerdict::Refused(format!(
                "{} Transfer(0x0 -> {}) logs of the token {} inside the message's call, not one",
                other.len(),
                want.recipient,
                want.token
            ))
        }
    };
    if transfer.value != expected {
        return MintVerdict::Refused(format!(
            "minted {} to the recipient, not the burned {} less the fee executed {fee_executed}",
            transfer.value, want.amount
        ));
    }
    let withdrawals: Vec<Option<ITokenMessengerV2::MintAndWithdraw>> = segment
        .iter()
        .filter_map(|l| {
            topic_log(
                l,
                want.destination_messenger,
                ITokenMessengerV2::MintAndWithdraw::SIGNATURE_HASH,
            )
            .map(|(t, d)| {
                ITokenMessengerV2::MintAndWithdraw::decode_raw_log(t.iter().copied(), d, true).ok()
            })
        })
        .collect();
    match withdrawals.as_slice() {
        [] => {}
        [Some(m)]
            if m.mintRecipient == want.recipient
                && m.amount == expected
                && m.mintToken == want.token => {}
        _ => {
            return MintVerdict::Refused(
                "the MintAndWithdraw inside the message's call disagrees with its Transfer".into(),
            )
        }
    }

    let (Some(block_hash), Some(log_index)) = (receipt.block_hash, log.log_index) else {
        return MintVerdict::Refused("the receipt lacks a block hash or a log index".into());
    };
    MintVerdict::Passed(MintRecord {
        tx_hash: receipt.transaction_hash.to_string(),
        block_number,
        block_hash: block_hash.to_string(),
        log_index,
        amount: transfer.value.to_string(),
    })
}

/// The `MessageReceived` logs of one nonce from one transmitter in a range.
fn received_filter(transmitter: Address, nonce: B256, from: u64, to: u64) -> Filter {
    Filter::new()
        .address(transmitter)
        .event_signature(IMessageTransmitterV2::MessageReceived::SIGNATURE_HASH)
        .topic2(nonce)
        .from_block(from)
        .to_block(to)
}

/// What checking one candidate transaction gave.
enum Checked {
    Passed(MintRecord),
    /// Mined above the detection height, or not mined: wait.
    NotYet,
    Refused(String),
}

impl Sweeper {
    /// Why a part's used nonce has no passing mint, if the lookup found that
    /// (`cctp_unminted`).
    pub(super) fn mint_problem(&self, id: i64) -> Option<String> {
        self.mint_lookup.lock().unwrap().problem.get(&id).cloned()
    }

    /// Remembers the mint transaction the attestation API reported for a part.
    pub(super) fn note_reported_mint(&self, part: &CctpPart, tx: B256) {
        let known = self
            .mint_lookup
            .lock()
            .unwrap()
            .reported
            .insert(part.id, tx);
        if known != Some(tx) {
            debug!(
                "[{}] the attestation API reports {tx} as the mint of part {} of deposit {}",
                self.chain.name, part.part_index, part.deposit_key
            );
        }
    }

    /// The destination's detection height (`REQ-DT-7`): its head minus its
    /// own offset.
    async fn destination_detection_height(&self, destination: &str) -> Result<u64> {
        let offset = *self
            .destination_offsets
            .get(destination)
            .ok_or_else(|| anyhow!("no detection offset for the destination {destination}"))?;
        Ok(self
            .destination_head(destination)
            .await?
            .saturating_sub(offset))
    }

    /// One pass of the mint lookup. A part's trouble is that part's.
    pub(super) async fn find_mints(&self) -> Result<()> {
        // A plain chain, with no `cctp_burn` target and no part, never reads
        // the store or a destination for this.
        if !self.network_may_have_parts() {
            return Ok(());
        }
        let chain = self.chain.name.clone();
        let parts = self
            .db
            .blocking(move |db| db.cctp_parts_in_state(&chain, PartState::Attested))
            .await?;
        let live: HashSet<i64> = parts.iter().map(|p| p.id).collect();
        self.mint_lookup.lock().unwrap().retain(&live);
        let mut heights: HashMap<String, Option<u64>> = HashMap::new();
        for part in &parts {
            let dest = &part.params.destination;
            if !heights.contains_key(dest) {
                let height = match self.destination_detection_height(dest).await {
                    Ok(h) => Some(h),
                    Err(e) => {
                        warn!(
                            "[{}] destination {dest}'s detection height unread; its mints wait: {e:#}",
                            self.chain.name
                        );
                        None
                    }
                };
                heights.insert(dest.clone(), height);
            }
            let Some(height) = heights[dest] else {
                continue;
            };
            if let Err(e) = self.find_mint(part, height).await {
                warn!(
                    "[{}] mint lookup of part {} of deposit {} skipped this pass: {e:#}",
                    self.chain.name, part.part_index, part.deposit_key
                );
            }
        }
        Ok(())
    }

    /// One attested part: the reported transaction, then `usedNonces` and the
    /// log search; an unused nonce is left for the relayer.
    async fn find_mint(&self, part: &CctpPart, height: u64) -> Result<()> {
        let want = MintExpectations::of(part)?;
        let dest = &part.params.destination;
        let provider = self
            .destinations
            .get(dest)
            .ok_or_else(|| anyhow!("no RPC provider for the destination {dest}"))?;

        // 1. The mint transaction the API reported.
        let reported = self
            .mint_lookup
            .lock()
            .unwrap()
            .reported
            .get(&part.id)
            .copied();
        if let Some(tx) = reported {
            match self.check_mint_tx(provider, &want, tx, height).await? {
                Checked::Passed(mint) => return self.record_mint(part, mint).await,
                Checked::NotYet => {
                    debug!(
                        "[{}] the reported mint {tx} of part {} is not at the detection height yet",
                        self.chain.name, part.part_index
                    );
                }
                Checked::Refused(why) => {
                    warn!(
                        "[{}] the attestation API's reported mint {tx} of part {} of deposit {} does not pass ({why}); looking on chain",
                        self.chain.name, part.part_index, part.deposit_key
                    );
                    self.mint_lookup.lock().unwrap().reported.remove(&part.id);
                }
            }
        }

        // 2. `usedNonces`, then `MessageReceived` by nonce.
        let call = IMessageTransmitterV2::usedNoncesCall { nonce: want.nonce };
        let request = TransactionRequest::default()
            .with_to(want.transmitter)
            .with_input(call.abi_encode());
        let out = provider
            .call(&request)
            .await
            .map_err(|e| anyhow!("usedNonces read on {dest}: {e}"))?;
        let used = IMessageTransmitterV2::usedNoncesCall::abi_decode_returns(&out, true)
            .map_err(|e| anyhow!("usedNonces answer on {dest}: {e}"))?
            ._0;
        if used.is_zero() {
            // 3. Not minted by anyone: the relayer's (T-005-09). Nothing is sent here.
            self.mint_lookup.lock().unwrap().clear_missing(part.id);
            debug!(
                "[{}] part {} of deposit {}: nonce {} unused on {dest}; left for the relayer",
                self.chain.name, part.part_index, part.deposit_key, want.nonce
            );
            return Ok(());
        }
        self.search_mint(provider, part, &want, height).await
    }

    /// The `MessageReceived` search from the head recorded on the burn, in
    /// bounded ranges, never past the detection height.
    async fn search_mint(
        &self,
        provider: &RootProvider<BoxTransport>,
        part: &CctpPart,
        want: &MintExpectations,
        height: u64,
    ) -> Result<()> {
        let mut from = self
            .mint_lookup
            .lock()
            .unwrap()
            .next_from
            .get(&part.id)
            .copied()
            .unwrap_or(part.dest_head)
            .max(part.dest_head);
        let mut ranges = 0;
        while from <= height && ranges < MAX_RANGES_PER_PASS {
            let to = from.saturating_add(LOG_RANGE - 1).min(height);
            let logs = provider
                .get_logs(&received_filter(want.transmitter, want.nonce, from, to))
                .await
                .map_err(|e| anyhow!("MessageReceived search {from}..={to}: {e}"))?;
            ranges += 1;
            let mut candidates: Vec<B256> = Vec::new();
            for log in &logs {
                if let Some(tx) = log.transaction_hash {
                    if !candidates.contains(&tx) {
                        candidates.push(tx);
                    }
                }
            }
            if !candidates.is_empty() {
                // Found in this range: the cursor stays at `from`, so a
                // candidate that is not acted on now is read again next pass.
                for tx in candidates {
                    match self.check_mint_tx(provider, want, tx, height).await? {
                        Checked::Passed(mint) => return self.record_mint(part, mint).await,
                        Checked::NotYet => {}
                        Checked::Refused(why) => {
                            let first = {
                                let mut m = self.mint_lookup.lock().unwrap();
                                m.problem.insert(
                                    part.id,
                                    format!(
                                        "{tx} used the nonce but its mint does not pass: {why}"
                                    ),
                                );
                                m.refused.insert((part.id, tx))
                            };
                            if first {
                                error!(
                                    "[{}] {tx} used the nonce of part {} of deposit {} but its mint does not pass: {why}",
                                    self.chain.name, part.part_index, part.deposit_key
                                );
                            }
                        }
                    }
                }
                return Ok(());
            }
            from = to + 1;
            self.mint_lookup
                .lock()
                .unwrap()
                .next_from
                .insert(part.id, from);
        }
        if from > height {
            // The whole range up to the detection height was searched and the
            // used nonce's mint was not found. An endpoint that answered an
            // empty list for a range it had not indexed yet would otherwise
            // hide the mint for good: the next pass searches again from the
            // head recorded on the burn.
            self.mint_lookup.lock().unwrap().next_from.remove(&part.id);
            self.note_missing_mint(part, want, height);
        } else {
            debug!(
                "[{}] part {}: no MessageReceived for its nonce up to block {} of {} yet",
                self.chain.name,
                part.part_index,
                from.saturating_sub(1),
                part.params.destination
            );
        }
        Ok(())
    }

    /// A used nonce with no passing mint up to the detection height: warned
    /// about once it has lasted [`MISSING_WARN_AFTER_SECS`], then at most every
    /// [`MISSING_WARN_EVERY_SECS`]; debug otherwise.
    fn note_missing_mint(&self, part: &CctpPart, want: &MintExpectations, height: u64) {
        let now = self.now_secs();
        let (since, warn_now) = {
            let mut m = self.mint_lookup.lock().unwrap();
            m.problem.insert(
                part.id,
                format!(
                    "nonce {} is used on {} but no mint that passes was found between block {} and the detection height {height}",
                    want.nonce, part.params.destination, part.dest_head
                ),
            );
            let since = *m.missing_since.entry(part.id).or_insert(now);
            let due = now >= since + MISSING_WARN_AFTER_SECS
                && m.missing_warned
                    .get(&part.id)
                    .is_none_or(|t| now >= t + MISSING_WARN_EVERY_SECS);
            if due {
                m.missing_warned.insert(part.id, now);
            }
            (since, due)
        };
        if warn_now {
            warn!(
                "[{}] part {} of deposit {}: nonce {} is used on {} but no passing mint was found from block {} to the detection height {height} for {}s; searching again from block {}",
                self.chain.name,
                part.part_index,
                part.deposit_key,
                want.nonce,
                part.params.destination,
                part.dest_head,
                now - since,
                part.dest_head
            );
        } else {
            debug!(
                "[{}] part {}: nonce used, no passing mint up to {height}; searching again from block {}",
                self.chain.name, part.part_index, part.dest_head
            );
        }
    }

    async fn check_mint_tx(
        &self,
        provider: &RootProvider<BoxTransport>,
        want: &MintExpectations,
        tx: B256,
        height: u64,
    ) -> Result<Checked> {
        let receipt = provider
            .get_transaction_receipt(tx)
            .await
            .map_err(|e| anyhow!("receipt of {tx}: {e}"))?;
        let Some(receipt) = receipt else {
            return Ok(Checked::NotYet);
        };
        Ok(match evaluate_mint_receipt(&receipt, want, height) {
            MintVerdict::Passed(m) => Checked::Passed(m),
            MintVerdict::NotYet => Checked::NotYet,
            MintVerdict::Refused(why) => Checked::Refused(why),
        })
    }

    /// Records a passed mint and moves the part to `minted`. A `burned`
    /// deposit whose every part is then minted is swept later in the pass
    /// (`settle_minted_deposits`).
    async fn record_mint(&self, part: &CctpPart, mint: MintRecord) -> Result<()> {
        let (id, m) = (part.id, mint.clone());
        let recorded = self
            .db
            .blocking(move |db| db.record_cctp_mint(id, &m))
            .await?;
        self.mint_lookup.lock().unwrap().forget(part.id);
        if !recorded {
            warn!(
                "[{}] part {} was not attested when its mint {} passed",
                self.chain.name, part.id, mint.tx_hash
            );
            return Ok(());
        }
        info!(
            "[{}] part {} of deposit {} is minted on {}: {} at block {} ({}), log {}, amount {}",
            self.chain.name,
            part.part_index,
            part.deposit_key,
            part.params.destination,
            mint.tx_hash,
            mint.block_number,
            mint.block_hash,
            mint.log_index,
            mint.amount
        );
        Ok(())
    }
}
