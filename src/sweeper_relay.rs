//! The relayer (amendment 0008 A4 and A5, `REQ-SW-18`, `REQ-KY-5`; F-005
//! T-005-09): on a destination network, `receiveMessage(message, attestation)`
//! for the attested parts that nobody has relayed.
//!
//! **Where it runs.** In the destination network's own sweeper, once per pass,
//! after its sweeps. That sweeper's provider is the destination's and its
//! faucet is the destination's, so the relayer's gas comes from the same
//! `ensure_gas` path as a deposit address's (`REQ-FC-1`). Only a network that a
//! `cctp_burn` target names as its destination gets a relayer
//! ([`relay_destinations`]); every other network derives no key and reads
//! nothing for this.
//!
//! **The key.** The faucet mnemonic's address at index 1 ([`RELAYER_INDEX`]),
//! derived as the faucet's own key is at index 0. Only its address is ever
//! logged or stored; the key stays inside the wallet (`REQ-KY-3`, `INV-4`).
//!
//! **The loop.** One relay loop per destination, with at most one open relay
//! intent (the store refuses a second). Each pass first resolves the open
//! intent, then, if none is left open, takes the oldest attested part for this
//! destination that is ready: not backed off, its message not expired, and
//! `usedNonces(nonce)` unset. An intent's part never changes.
//!
//! - **First signature.** The intent is recorded, then `receiveMessage` is
//!   simulated with `eth_call` from the relayer. A simulated revert signs
//!   nothing: the intent is closed `dropped` (never signed), the part is backed
//!   off and the revert counted, and the loop goes on to the next ready part in
//!   the same pass. Only an intent's first signature is simulated.
//! - **Resolution** (`REQ-SW-13`). A receipt of any of the intent's
//!   transactions is acted on only at or below the destination's detection
//!   height: a success closes it `succeeded` (the mint lookup of
//!   `sweeper_mint.rs` then finds and records the mint; nothing is recorded
//!   here), a revert closes it `failed`. With no receipt and the relayer's nonce
//!   used by something else for 64 blocks and 128 s, it is closed `review` (`INV-9` is
//!   broken: another process signs with the key).
//! - **Before every rebroadcast or re-sign**, `usedNonces` and the expiry are
//!   read. A used nonce means another relayer won: the part settles from that
//!   mint (`INV-7`), and the open intent is left to be mined and revert. It is
//!   still rebroadcast and repriced under `REQ-SW-13`, so the relayer's nonce is
//!   consumed, but never re-signed for a new message. Otherwise, when the
//!   part's message or attestation differs from the one signed (the source
//!   network's sweeper re-attested it, T-005-07), it is re-signed at the same
//!   nonce with the new message and both fee fields raised by at least 10%.
//!   Otherwise the newest bytes are sent again, or repriced after 10 waiting
//!   passes when the network's fee estimate is above them.
//! - **Failures.** A simulated revert, or a mined one while the nonce is still
//!   unused, backs that part off on its own: 1 minute, doubling to 60. So does
//!   a failure of the part's own: stored data that does not decode, a nonce
//!   that does not parse, or a node's deterministic answer to the simulation
//!   or the gas estimate (out of gas, say). Such a failure before the first
//!   signature closes the intent `dropped`, unsigned, and the loop moves on to
//!   the next ready part. A transport failure waits, but after
//!   [`RELAY_WAIT_LIMIT`] in a row for one part it counts as that part's own.
//!   A signed intent is never closed by any of this. A mined revert after
//!   someone else used the nonce is a lost race, not counted. The fifth
//!   failure raises `relay_failing`, then hourly while the part keeps failing.
//!   A failed relay never fails the deposit.
//! - **The cap.** After [`RELAY_REVERT_CAP`] mined reverts of relays carrying
//!   the part's current message and attestation, the part is not relayed
//!   again until its attestation changes (a re-attestation) or someone else
//!   relays it (an operator's relay by hand, amendment 0008 A4). The count is
//!   read from the stored relay intents (`failed`, by the message their newest
//!   transaction carries), so it survives a restart.
//! - **Stuck.** A signed relay still unmined with the relayer's nonce free
//!   after 30 minutes of passes raises `sweep_stuck` once per intent
//!   (`REQ-SW-13`). It is repriced after 10 waiting passes when either fee
//!   field is below the network's estimate.
//! - **Review.** A relayer nonce used by a transaction that is not ours for 64
//!   blocks (and 128 s) sends the intent to review (`review_gone`), raises
//!   `sweep_review` and pauses the relayer on that network until restart
//!   (`INV-9`: another process signs with the key).
//! - **The watch after review** (`REQ-SW-13`). A reviewed intent is watched for
//!   5,000 blocks and 10,000 s from the verdict: every pass reads the receipts
//!   of its transactions, and one at or below the detection height closes it
//!   as above (`succeeded`, or `failed` and counted). That receipt shows the
//!   nonce was ours, so it also lifts the pause its review set. With no
//!   receipt by the end of the watch, the intent closes `review` for good and
//!   the pause stays until restart.
//!
//! **In memory.** Each part's failure count and backoff, as the attestation
//! schedule is, and the review pause. A restart forgets them; the cap above
//! does not.

use super::{
    Sweeper, Window, GONE_BLOCKS_TO_REVIEW, GONE_SECS_TO_REVIEW, GONE_WATCH_BLOCKS,
    GONE_WATCH_SECS, REPRICE_AFTER_PASSES,
};
use crate::cctp_abi::IMessageTransmitterV2;
use crate::config::{ChainConfig, TargetKind};
use crate::db::{CctpPart, IntentTx, NewRelayIntent, PartState, RelayIntent};
use crate::wallet::Wallet;
use alloy::consensus::{TxEip1559, TxEnvelope};
use alloy::eips::eip2718::{Decodable2718, Encodable2718};
use alloy::network::{EthereumWallet, TransactionBuilder};
use alloy::primitives::{Address, Bytes, B256};
use alloy::providers::Provider;
use alloy::rpc::types::{TransactionReceipt, TransactionRequest};
use alloy::sol_types::SolCall;
use alloy::transports::{RpcError, TransportError};
use anyhow::{anyhow, bail, Result};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::str::FromStr;
use tracing::{debug, error, info, warn};

/// The relayer's derivation index on the faucet mnemonic (`REQ-KY-5`).
pub const RELAYER_INDEX: u32 = 1;
/// The first backoff after a failure; each further failure doubles it...
pub(crate) const BACKOFF_FIRST_SECS: u64 = 60;
/// ...up to this.
pub(crate) const BACKOFF_MAX_SECS: u64 = 60 * 60;
/// The failure that raises `relay_failing`.
pub(crate) const RELAY_FAILING_AFTER: u32 = 5;
/// `relay_failing` is raised again this often while the part keeps failing.
const RELAY_FAILING_REPEAT_SECS: u64 = 60 * 60;
/// Transport failures in a row for one part before they count as the part's own.
pub(crate) const RELAY_WAIT_LIMIT: u32 = 10;
/// Mined reverts for one attestation after which a part is not relayed again.
pub(crate) const RELAY_REVERT_CAP: u32 = 5;
/// A failing broadcast of one intent is warned about at most this often.
const BROADCAST_WARN_EVERY_SECS: u64 = 10 * 60;
/// `sweep_review` is raised again this often while the relayer is paused.
const PAUSED_REPEAT_SECS: u64 = 60 * 60;

/// The relayer's signer. Deliberately not `Debug`: nothing can print it.
pub struct Relayer {
    wallet: EthereumWallet,
    address: Address,
}

impl Relayer {
    /// The faucet mnemonic's key at [`RELAYER_INDEX`]. A derivation error is
    /// reported without its cause, which could quote the mnemonic.
    pub fn from_faucet_mnemonic(faucet_mnemonic: &str) -> Result<Self> {
        let signer = Wallet::new(faucet_mnemonic.to_string())
            .get_signer(RELAYER_INDEX)
            .map_err(|_| {
                anyhow!("the relayer key could not be derived from the faucet mnemonic")
            })?;
        let address = signer.address();
        Ok(Self {
            wallet: EthereumWallet::from(signer),
            address,
        })
    }

    pub fn address(&self) -> Address {
        self.address
    }
}

/// The networks that a `cctp_burn` target names as its destination: the only
/// ones that get a relayer.
pub fn relay_destinations(chains: &[ChainConfig]) -> BTreeSet<String> {
    chains
        .iter()
        .flat_map(|c| c.token_targets.values())
        .filter(|t| t.kind == TargetKind::CctpBurn)
        .filter_map(|t| t.cctp.as_ref().map(|c| c.destination.clone()))
        .collect()
}

/// `REQ-KY-2`, `REQ-KY-5`: when some network will have a relayer, the faucet
/// mnemonic must not be the deposit mnemonic, or the relayer would be the
/// deposit address at index 1. With no `cctp_burn` destination nothing is
/// checked. The two are compared by the address each derives at index 1, so
/// spacing does not matter; neither phrase nor any key is ever logged or quoted.
pub fn check_relayer_mnemonics(
    chains: &[ChainConfig],
    mnemonic: &str,
    faucet_mnemonic: &str,
) -> Result<()> {
    if relay_destinations(chains).is_empty() {
        return Ok(());
    }
    let at_index = |m: &str, which: &str| {
        Wallet::new(m.to_string())
            .derive_address(RELAYER_INDEX)
            .map_err(|_| anyhow!("{which} does not derive a key"))
    };
    if at_index(mnemonic, "MNEMONIC")? == at_index(faucet_mnemonic, "FAUCET_MNEMONIC")? {
        bail!(
            "MNEMONIC and FAUCET_MNEMONIC must differ when a cctp_burn target is configured: \
             the relayer (faucet index 1) would be deposit address index 1 (REQ-KY-2, REQ-KY-5)"
        );
    }
    Ok(())
}

/// What the relay loop remembers. In memory only.
#[derive(Default)]
pub(super) struct RelayMemory {
    parts: HashMap<i64, PartBackoff>,
    /// Open intents already logged as lost to another relayer.
    lost: HashSet<i64>,
    /// Intents whose failing broadcast was last warned about, and when.
    broadcast_warned: HashMap<i64, u64>,
    /// Set when a relay intent closed `review`: the relayer signs nothing more
    /// on this network until restart. When `sweep_review` was last raised.
    paused: Option<Paused>,
}

struct Paused {
    /// The relay intent whose review paused the relayer.
    intent: i64,
    alert: String,
    alerted_at: u64,
}

#[derive(Clone, Copy, Default)]
struct PartBackoff {
    /// Failures: simulated or mined reverts, and the part's own failures.
    failures: u32,
    /// Unix seconds before which the part is not relayed again.
    retry_at: u64,
    /// When `relay_failing` was last raised for it.
    alerted_at: Option<u64>,
    /// Transport failures in a row.
    waits: u32,
    /// Its cap was logged.
    capped_noted: bool,
}

/// The backoff after `failures` failures: 1 minute, doubling, at most 60.
pub(crate) fn backoff_secs(failures: u32) -> u64 {
    let doublings = failures.saturating_sub(1).min(16);
    (BACKOFF_FIRST_SECS << doublings).min(BACKOFF_MAX_SECS)
}

/// Whether a message can no longer be received in the next block: an
/// `expirationBlock` of 0 never expires.
pub(crate) fn expired(expiration_block: u64, head: u64) -> bool {
    expiration_block != 0 && expiration_block <= head.saturating_add(1)
}

/// What happened to the open intent this pass.
enum Step {
    /// It is still open: nothing new is started this pass.
    Open,
    /// It closed: the next ready part may be relayed.
    Closed,
}

/// What a first signature did.
enum First {
    Signed,
    /// A failure of the part's: the intent is closed `dropped`, the part
    /// backed off, and the next ready part may be tried.
    Dropped,
    /// Something to wait for (gas, a transport error): the intent stays open,
    /// unsigned, and the first signature is tried again next pass.
    Waiting,
}

/// How a step for one part failed.
pub(crate) enum Fault {
    /// The part's own: its stored data, or a node's deterministic answer.
    /// Trying again at once gives the same.
    Local(String),
    /// In transport, or an answer that says to come back later.
    Transport(String),
}

impl Fault {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Fault::Local(why) | Fault::Transport(why) => anyhow!(why),
        }
    }
}

fn is_revert(e: &TransportError) -> bool {
    matches!(e, RpcError::ErrorResp(p)
        if p.code == 3 || p.message.to_ascii_lowercase().contains("revert"))
}

/// A JSON-RPC error answer is the node's verdict on the call (a revert, out
/// of gas, gas above the allowance...) unless it says to come back later.
/// Anything else (no answer, a bad answer) is transport.
pub(crate) fn classify(what: &str, e: TransportError) -> Fault {
    match &e {
        RpcError::ErrorResp(p) => {
            let m = p.message.to_ascii_lowercase();
            let later = matches!(p.code, -32005 | -32603 | 429)
                || m.contains("rate limit")
                || m.contains("too many requests")
                || m.contains("internal error")
                || m.contains("timeout")
                || m.contains("timed out");
            if later {
                Fault::Transport(format!("{what}: {e}"))
            } else {
                Fault::Local(format!("{what}: {e}"))
            }
        }
        _ => Fault::Transport(format!("{what}: {e}")),
    }
}

/// The part's message and attestation, as stored.
fn stored_message(part: &CctpPart) -> Result<(Bytes, Bytes)> {
    let att = part
        .attestation
        .as_ref()
        .ok_or_else(|| anyhow!("part {} has no attestation", part.id))?;
    Ok((
        Bytes::from(alloy::primitives::hex::decode(&att.message)?),
        Bytes::from(alloy::primitives::hex::decode(&att.attestation)?),
    ))
}

/// A stored signed relay, decoded.
fn signed_tx(tx: &IntentTx) -> Result<TxEip1559> {
    let bytes = alloy::primitives::hex::decode(&tx.raw)?;
    match TxEnvelope::decode_2718(&mut &bytes[..])? {
        TxEnvelope::Eip1559(signed) => Ok(signed.tx().clone()),
        _ => Err(anyhow!(
            "stored relay {} is not an EIP-1559 transaction",
            tx.hash
        )),
    }
}

/// The message and attestation a stored relay carries.
fn signed_message(tx: &IntentTx) -> Result<(Bytes, Bytes)> {
    let signed = signed_tx(tx)?;
    let call = IMessageTransmitterV2::receiveMessageCall::abi_decode(&signed.input, true)
        .map_err(|e| anyhow!("stored relay {} is not receiveMessage: {e}", tx.hash))?;
    Ok((call.message, call.attestation))
}

/// Signs a relay with the relayer's key. An error names what was missing,
/// never the key.
async fn sign(relayer: &Relayer, request: TransactionRequest) -> Result<IntentTx> {
    let max_fee = request.max_fee_per_gas.unwrap_or_default();
    let max_priority = request.max_priority_fee_per_gas.unwrap_or_default();
    let envelope = request
        .build(&relayer.wallet)
        .await
        .map_err(|e| anyhow!("failed to sign the relay: {e}"))?;
    Ok(IntentTx {
        hash: envelope.tx_hash().to_string(),
        raw: alloy::primitives::hex::encode_prefixed(envelope.encoded_2718()),
        max_fee: max_fee.to_string(),
        max_priority: max_priority.to_string(),
    })
}

impl Sweeper {
    /// The relayer for this network, which must be a `cctp_burn` destination.
    pub fn with_relayer(mut self, relayer: Relayer) -> Self {
        info!(
            "[{}] relayer {} relays cctp_burn mints on this network",
            self.chain.name,
            relayer.address()
        );
        self.relayer = Some(relayer);
        self
    }

    /// One pass of the relay loop. A network with no relayer does nothing.
    pub(super) async fn relay_parts(&self) -> Result<()> {
        let Some(relayer) = self.relayer.as_ref() else {
            return Ok(());
        };
        // Reviewed relay intents are watched even while the relayer is paused:
        // a late receipt of ours may lift the pause.
        self.watch_reviewed_relays().await?;
        if self.relay_paused() {
            return Ok(());
        }
        let dest = self.chain.name.clone();
        let parts = {
            let d = dest.clone();
            self.db
                .blocking(move |db| db.attested_cctp_parts_for_destination(&d))
                .await?
        };
        let live: HashSet<i64> = parts.iter().map(|p| p.id).collect();
        self.relay_memory
            .lock()
            .unwrap()
            .parts
            .retain(|id, _| live.contains(id));
        self.raise_relay_failing(&parts);

        let open = {
            let d = dest.clone();
            self.db
                .blocking(move |db| db.open_cctp_relay_intent(&d))
                .await?
        };
        {
            let open_id = open.as_ref().map(|i| i.id);
            let mut m = self.relay_memory.lock().unwrap();
            m.lost.retain(|id| Some(*id) == open_id);
            m.broadcast_warned.retain(|id, _| Some(*id) == open_id);
        }
        if let Some(intent) = open {
            match self.resolve_relay(relayer, &intent).await? {
                Step::Open => return Ok(()),
                Step::Closed => {}
            }
        }
        if self.relay_paused() {
            return Ok(());
        }
        self.start_relay(relayer, &parts).await
    }

    /// Whether the relayer is paused after a review; raises `sweep_review`
    /// again hourly while it is.
    fn relay_paused(&self) -> bool {
        let now = self.now_secs();
        let mut m = self.relay_memory.lock().unwrap();
        let Some(p) = m.paused.as_mut() else {
            return false;
        };
        if now >= p.alerted_at + PAUSED_REPEAT_SECS {
            p.alerted_at = now;
            error!("{}", p.alert);
        }
        true
    }

    /// Takes the oldest ready part, records its intent and signs it. A part
    /// that fails on its own is backed off and the next one is tried.
    async fn start_relay(&self, relayer: &Relayer, parts: &[CctpPart]) -> Result<()> {
        if parts.is_empty() {
            return Ok(());
        }
        let head = self.provider.get_block_number().await?;
        let now = self.now_secs();
        for part in parts {
            let Some(att) = part.attestation.as_ref() else {
                continue;
            };
            let retry_at = self
                .relay_memory
                .lock()
                .unwrap()
                .parts
                .get(&part.id)
                .map_or(0, |b| b.retry_at);
            if now < retry_at {
                continue;
            }
            if expired(att.expiration_block, head) {
                debug!(
                    "[{}] part {} of deposit {}: its message expired at block {}; waiting for its re-attestation",
                    self.chain.name, part.part_index, part.deposit_key, att.expiration_block
                );
                continue;
            }
            if self.relay_capped(part).await? {
                continue;
            }
            match self.relay_nonce_used(part).await {
                // Someone relayed it: the mint lookup settles it.
                Ok(true) => continue,
                Ok(false) => {}
                Err(f) => {
                    self.part_fault(part, f);
                    continue;
                }
            }
            let new = NewRelayIntent {
                chain: self.chain.name.clone(),
                part_id: part.id,
                relayer: relayer.address().to_string(),
            };
            let id = self
                .db
                .blocking(move |db| db.create_cctp_relay_intent(&new))
                .await?;
            match self.first_signature(relayer, id, part).await? {
                First::Signed | First::Waiting => return Ok(()),
                First::Dropped => continue,
            }
        }
        Ok(())
    }

    /// A failure of one part with no intent open for it: a part-local one
    /// backs it off at once, a transport one after [`RELAY_WAIT_LIMIT`] in a
    /// row.
    fn part_fault(&self, part: &CctpPart, f: Fault) {
        match f {
            Fault::Local(why) => self.note_relay_failure(part, &why, None),
            Fault::Transport(why) => {
                if self.note_relay_wait(part, &why) {
                    self.note_relay_failure(
                        part,
                        &format!("{why} ({RELAY_WAIT_LIMIT} passes in a row)"),
                        None,
                    );
                }
            }
        }
    }

    /// A failure of an UNSIGNED intent's part: a part-local one (or a
    /// transport one after [`RELAY_WAIT_LIMIT`] in a row) closes the intent
    /// `dropped` and backs the part off; otherwise it waits. Never called once
    /// the intent is signed.
    async fn fault_unsigned(&self, id: i64, part: &CctpPart, f: Fault) -> Result<First> {
        let why = match f {
            Fault::Local(why) => why,
            Fault::Transport(why) => {
                if !self.note_relay_wait(part, &why) {
                    return Ok(First::Waiting);
                }
                format!("{why} ({RELAY_WAIT_LIMIT} passes in a row)")
            }
        };
        self.note_relay_failure(part, &why, None);
        self.db
            .blocking(move |db| db.close_cctp_relay_intent(id, "dropped"))
            .await?;
        Ok(First::Dropped)
    }

    /// The first signature of an intent: simulated first, never signed if it
    /// would revert or fails on its own.
    async fn first_signature(&self, relayer: &Relayer, id: i64, part: &CctpPart) -> Result<First> {
        let parsed = stored_message(part)
            .and_then(|(m, a)| Ok((m, a, Address::from_str(&part.params.message_transmitter)?)));
        let (message, attestation, to) = match parsed {
            Ok(p) => p,
            Err(e) => {
                let f = Fault::Local(format!("the part's stored data: {e:#}"));
                return self.fault_unsigned(id, part, f).await;
            }
        };
        let input = IMessageTransmitterV2::receiveMessageCall {
            message,
            attestation,
        }
        .abi_encode();
        let call = TransactionRequest::default()
            .with_from(relayer.address())
            .with_to(to)
            .with_input(input.clone());
        if let Err(e) = self.provider.call(&call).await {
            let f = if is_revert(&e) {
                Fault::Local(format!("simulation reverted: {e}"))
            } else {
                classify("simulation", e)
            };
            return self.fault_unsigned(id, part, f).await;
        }
        let estimated = match self.provider.estimate_gas(&call).await {
            Ok(g) => g,
            Err(e) => {
                let f = classify("gas estimate", e);
                return self.fault_unsigned(id, part, f).await;
            }
        };
        let gas_limit = estimated + estimated / 5;
        let fees = match self.provider.estimate_eip1559_fees(None).await {
            Ok(f) => f,
            Err(e) => {
                // The network's fees, not the part's: never the part's fault.
                warn!(
                    "[{}] fee estimate for the relay of part {} failed; trying again next pass: {e}",
                    self.chain.name, part.part_index
                );
                return Ok(First::Waiting);
            }
        };
        let relayer_str = relayer.address().to_string();
        if let Err(e) = self
            .ensure_gas(
                &relayer_str,
                relayer.address(),
                gas_limit,
                fees.max_fee_per_gas,
            )
            .await
        {
            // Every relay needs the gas: waiting is not the part's fault.
            warn!(
                "[{}] relayer {} has no gas for the relay of part {} yet: {e:#}",
                self.chain.name, relayer_str, part.part_index
            );
            return Ok(First::Waiting);
        }
        let nonce = self.next_relay_nonce(relayer.address()).await?;
        let request = TransactionRequest::default()
            .with_from(relayer.address())
            .with_to(to)
            .with_input(input)
            .with_gas_limit(gas_limit)
            .with_nonce(nonce)
            .with_chain_id(self.chain.chain_id)
            .with_max_fee_per_gas(fees.max_fee_per_gas)
            .with_max_priority_fee_per_gas(fees.max_priority_fee_per_gas);
        let tx = match sign(relayer, request).await {
            Ok(tx) => tx,
            Err(e) => {
                let f = Fault::Local(format!("{e:#}"));
                return self.fault_unsigned(id, part, f).await;
            }
        };
        self.store_broadcast_relay(id, nonce, &tx).await?;
        if let Some(b) = self.relay_memory.lock().unwrap().parts.get_mut(&part.id) {
            b.waits = 0;
        }
        info!(
            "[{}] relaying part {} of deposit {} (from {}) as {}, relayer {relayer_str} nonce {nonce}",
            self.chain.name, part.part_index, part.deposit_key, part.chain, tx.hash
        );
        Ok(First::Signed)
    }

    /// The relayer's next nonce: its pending count, never at or below one an
    /// intent was already signed at.
    async fn next_relay_nonce(&self, address: Address) -> Result<u64> {
        let pending = self
            .provider
            .get_transaction_count(address)
            .block_id(alloy::eips::BlockNumberOrTag::Pending.into())
            .await?;
        let d = self.chain.name.clone();
        let highest = self
            .db
            .blocking(move |db| db.highest_cctp_relay_nonce(&d))
            .await?;
        Ok(highest.map_or(pending, |h| pending.max(h + 1)))
    }

    /// Stores the signed bytes on the intent, then broadcasts them.
    async fn store_broadcast_relay(&self, id: i64, nonce: u64, tx: &IntentTx) -> Result<()> {
        {
            let tx = tx.clone();
            self.db
                .blocking(move |db| db.set_cctp_relay_intent_signed(id, nonce, &tx))
                .await?;
        }
        self.broadcast_relay(id, tx).await;
        Ok(())
    }

    /// Broadcasts a relay; returns the node's error, if any. "already known"
    /// (a rebroadcast of a pooled relay) is normal; any other error is warned
    /// about at most every 10 minutes per intent.
    async fn broadcast_relay(&self, id: i64, tx: &IntentTx) -> Option<String> {
        let err = match alloy::primitives::hex::decode(&tx.raw) {
            Ok(bytes) => match self.provider.send_raw_transaction(&bytes).await {
                Ok(_) => return None,
                Err(e) => e.to_string(),
            },
            Err(e) => format!("stored raw relay unreadable: {e}"),
        };
        if err.to_ascii_lowercase().contains("already known") {
            debug!("[{}] relay {} is already known", self.chain.name, tx.hash);
            return Some(err);
        }
        let now = self.now_secs();
        let due = {
            let mut m = self.relay_memory.lock().unwrap();
            let due = m
                .broadcast_warned
                .get(&id)
                .is_none_or(|t| now >= t + BROADCAST_WARN_EVERY_SECS);
            if due {
                m.broadcast_warned.insert(id, now);
            }
            due
        };
        if due {
            warn!(
                "[{}] broadcast of relay {} (intent {id}) failed: {err}",
                self.chain.name, tx.hash
            );
        } else {
            debug!(
                "[{}] broadcast of relay {} failed again: {err}",
                self.chain.name, tx.hash
            );
        }
        Some(err)
    }

    /// `usedNonces(nonce)` on the part's own transmitter, at the latest block.
    /// A nonce or transmitter that does not parse, or an answer that does not
    /// decode, is the part's own failure.
    async fn relay_nonce_used(&self, part: &CctpPart) -> std::result::Result<bool, Fault> {
        let parsed = part
            .attestation
            .as_ref()
            .ok_or_else(|| anyhow!("part {} has no attestation", part.id))
            .and_then(|att| Ok(B256::from_str(&att.nonce)?))
            .and_then(|nonce| Ok((nonce, Address::from_str(&part.params.message_transmitter)?)));
        let (nonce, transmitter) =
            parsed.map_err(|e| Fault::Local(format!("the part's stored nonce: {e:#}")))?;
        let call = IMessageTransmitterV2::usedNoncesCall { nonce };
        let request = TransactionRequest::default()
            .with_to(transmitter)
            .with_input(call.abi_encode());
        let what = format!("usedNonces read on {}", self.chain.name);
        let out = self
            .provider
            .call(&request)
            .await
            .map_err(|e| classify(&what, e))?;
        let used = IMessageTransmitterV2::usedNoncesCall::abi_decode_returns(&out, true)
            .map_err(|e| Fault::Local(format!("usedNonces answer on {}: {e}", self.chain.name)))?
            ._0;
        Ok(!used.is_zero())
    }

    /// Mined reverts of the part's relays that carried its current message and
    /// attestation: the `failed` intents, read from the store.
    async fn mined_reverts(&self, part: &CctpPart) -> Result<u32> {
        let Ok(current) = stored_message(part) else {
            return Ok(0);
        };
        let pid = part.id;
        let intents = self
            .db
            .blocking(move |db| db.cctp_relay_intents_for_part(pid))
            .await?;
        let n = intents
            .iter()
            .filter(|i| i.state == "failed")
            .filter(|i| {
                i.txs
                    .last()
                    .and_then(|tx| signed_message(tx).ok())
                    .is_some_and(|m| m == current)
            })
            .count();
        Ok(n as u32)
    }

    /// Whether the part reached [`RELAY_REVERT_CAP`] mined reverts for its
    /// current attestation. Then it is not relayed again until that changes,
    /// and `relay_failing` keeps being raised hourly (also after a restart).
    async fn relay_capped(&self, part: &CctpPart) -> Result<bool> {
        let n = self.mined_reverts(part).await?;
        if n < RELAY_REVERT_CAP {
            return Ok(false);
        }
        let first = {
            let mut m = self.relay_memory.lock().unwrap();
            let b = m.parts.entry(part.id).or_default();
            b.failures = b.failures.max(n);
            !std::mem::replace(&mut b.capped_noted, true)
        };
        if first {
            warn!(
                "[{}] part {} of deposit {} (from {}): {n} relays of its message reverted on chain; not relayed again until it is attested again or relayed by someone else",
                self.chain.name, part.part_index, part.deposit_key, part.chain
            );
        }
        self.alert_relay_failing(part, None);
        Ok(true)
    }

    /// The newest of the intent's transactions that has a receipt.
    async fn find_relay_receipt(
        &self,
        intent: &RelayIntent,
    ) -> Result<Option<(IntentTx, TransactionReceipt)>> {
        for tx in intent.txs.iter().rev() {
            let hash = alloy::primitives::TxHash::from_str(&tx.hash)?;
            if let Some(receipt) = self.provider.get_transaction_receipt(hash).await? {
                return Ok(Some((tx.clone(), receipt)));
            }
        }
        Ok(None)
    }

    /// Acts on a receipt at or below the detection height; `None` when it is
    /// above it (nothing is sent while it is mined).
    async fn apply_relay_receipt(
        &self,
        intent: &RelayIntent,
        part: &CctpPart,
        tx: &IntentTx,
        receipt: &TransactionReceipt,
    ) -> Result<Option<Step>> {
        let height = self.detection_height().await?;
        match receipt.block_number {
            Some(block) if block <= height => {}
            _ => {
                debug!(
                    "[{}] relay {} is mined above the detection height {height}; waiting",
                    self.chain.name, tx.hash
                );
                return Ok(None);
            }
        }
        let id = intent.id;
        if receipt.inner.status() {
            self.db
                .blocking(move |db| db.close_cctp_relay_intent(id, "succeeded"))
                .await?;
            self.relay_memory.lock().unwrap().parts.remove(&part.id);
            info!(
                "[{}] relay {} of part {} of deposit {} succeeded; the mint lookup records its mint",
                self.chain.name, tx.hash, part.part_index, part.deposit_key
            );
            return Ok(Some(Step::Closed));
        }
        // A receipt carries no reason: read the nonce again. The revert is
        // counted before the intent closes, so a stop between the two cannot
        // lose it (the closed intent is itself the stored count of the cap).
        let why = format!("relay {} reverted", tx.hash);
        match self.relay_nonce_used(part).await {
            Ok(true) => info!(
                "[{}] relay {} of part {} of deposit {} reverted after another relayer used its nonce; the part settles from that mint",
                self.chain.name, tx.hash, part.part_index, part.deposit_key
            ),
            Ok(false) => self.note_relay_failure(part, &why, Some(&tx.hash)),
            Err(f) => {
                let f = f.into_anyhow();
                warn!(
                    "[{}] relay {} of part {} reverted and usedNonces is unread ({f:#}); counted as a revert",
                    self.chain.name, tx.hash, part.part_index
                );
                self.note_relay_failure(part, &why, Some(&tx.hash));
            }
        }
        self.db
            .blocking(move |db| db.close_cctp_relay_intent(id, "failed"))
            .await?;
        Ok(Some(Step::Closed))
    }

    /// Resolves the open intent (`REQ-SW-13`, `REQ-SW-18`).
    async fn resolve_relay(&self, relayer: &Relayer, intent: &RelayIntent) -> Result<Step> {
        let part = {
            let pid = intent.part_id;
            self.db
                .blocking(move |db| db.get_cctp_part(pid))
                .await?
                .ok_or_else(|| anyhow!("relay intent {} names no part", intent.id))?
        };
        let id = intent.id;
        if intent.txs.is_empty() {
            if intent.tx_hash.is_some() || intent.raw_tx.is_some() {
                return Err(anyhow!(
                    "relay intent {} was signed but lists no transactions",
                    intent.id
                ));
            }
            return self.resume_unsigned(relayer, id, &part).await;
        }

        if let Some((tx, receipt)) = self.find_relay_receipt(intent).await? {
            return Ok(self
                .apply_relay_receipt(intent, &part, &tx, &receipt)
                .await?
                .unwrap_or(Step::Open));
        }
        let nonce = intent
            .nonce
            .ok_or_else(|| anyhow!("signed relay intent {} has no nonce", intent.id))?;
        let newest = intent.txs.last().expect("checked non-empty").clone();
        let latest = self
            .provider
            .get_transaction_count(relayer.address())
            .await?;
        if latest > nonce {
            // The nonce is used and none of our hashes has a receipt: receipt
            // indexing can lag, so look again before judging by blocks.
            if let Some((tx, receipt)) = self.find_relay_receipt(intent).await? {
                return Ok(self
                    .apply_relay_receipt(intent, &part, &tx, &receipt)
                    .await?
                    .unwrap_or(Step::Open));
            }
            let block = self.provider.get_block_number().await?;
            let first = self
                .db
                .blocking(move |db| db.note_cctp_relay_nonce_used_block(id, block))
                .await?;
            let w = Window {
                kind: "relay",
                id,
                deposit: &part.deposit_key,
            };
            if self
                .window_over(&w, first, block, GONE_BLOCKS_TO_REVIEW, GONE_SECS_TO_REVIEW)
                .await
            {
                self.close_for_review(relayer, intent, &part, nonce, &newest, block)
                    .await?;
                return Ok(Step::Closed);
            }
            return Ok(Step::Open);
        }

        // Not mined and the nonce is free. REQ-SW-18: `usedNonces` and the
        // expiry are read before any rebroadcast or re-sign. A signed intent
        // is never closed for a failure here: it waits, or is resent.
        let used = self
            .relay_nonce_used(&part)
            .await
            .map_err(Fault::into_anyhow)?;
        if used {
            if self.relay_memory.lock().unwrap().lost.insert(id) {
                info!(
                    "[{}] part {} of deposit {} was relayed by someone else; relay intent {} is left to be mined and revert",
                    self.chain.name, part.part_index, part.deposit_key, intent.id
                );
            }
            self.resend_relay(relayer, intent, &part, &newest).await?;
            return Ok(Step::Open);
        }
        let signed = signed_tx(&newest)?;
        let (signed_m, signed_a) = signed_message(&newest)?;
        let head = self.provider.get_block_number().await?;
        if part.state == PartState::Attested {
            let att = part
                .attestation
                .as_ref()
                .ok_or_else(|| anyhow!("attested part {} has no attestation", part.id))?;
            let (message, attestation) = stored_message(&part)?;
            let changed = (&message, &attestation) != (&signed_m, &signed_a);
            if changed && !expired(att.expiration_block, head) {
                info!(
                    "[{}] part {} of deposit {} was attested again (expirationBlock {}); re-signing relay intent {} at nonce {nonce}",
                    self.chain.name, part.part_index, part.deposit_key, att.expiration_block, intent.id
                );
                let input = IMessageTransmitterV2::receiveMessageCall {
                    message,
                    attestation,
                }
                .abi_encode();
                return self
                    .resign_relay(relayer, intent, &signed, input.into())
                    .await
                    .map(|_| Step::Open);
            }
            if expired(att.expiration_block, head) {
                debug!(
                    "[{}] relay intent {}: the message expired at block {}; sent as it is until it is attested again",
                    self.chain.name, intent.id, att.expiration_block
                );
            }
        }
        self.resend_relay(relayer, intent, &part, &newest).await?;
        Ok(Step::Open)
    }

    /// An intent recorded and never signed: its first signature may still be
    /// made, with the same checks before it as a new one.
    async fn resume_unsigned(&self, relayer: &Relayer, id: i64, part: &CctpPart) -> Result<Step> {
        let head = self.provider.get_block_number().await?;
        let ready = part.state == PartState::Attested
            && part
                .attestation
                .as_ref()
                .is_some_and(|a| !expired(a.expiration_block, head))
            && !self.relay_capped(part).await?;
        if ready {
            match self.relay_nonce_used(part).await {
                Ok(false) => {
                    return Ok(match self.first_signature(relayer, id, part).await? {
                        First::Dropped => Step::Closed,
                        First::Signed | First::Waiting => Step::Open,
                    })
                }
                Ok(true) => {}
                Err(f) => {
                    return Ok(match self.fault_unsigned(id, part, f).await? {
                        First::Dropped => Step::Closed,
                        First::Signed | First::Waiting => Step::Open,
                    })
                }
            }
        }
        self.db
            .blocking(move |db| db.close_cctp_relay_intent(id, "dropped"))
            .await?;
        Ok(Step::Closed)
    }

    /// The relayer's nonce was used by a transaction that is not ours for 64
    /// blocks (`INV-9`): the intent goes to review (`review_gone`, watched from
    /// `block` for a late receipt of ours, [`Self::watch_reviewed_relays`]),
    /// `sweep_review` is raised, and the relayer on this network pauses until
    /// restart, or until that receipt shows the nonce was ours.
    async fn close_for_review(
        &self,
        relayer: &Relayer,
        intent: &RelayIntent,
        part: &CctpPart,
        nonce: u64,
        newest: &IntentTx,
        block: u64,
    ) -> Result<()> {
        let id = intent.id;
        self.db
            .blocking(move |db| db.mark_cctp_relay_review_gone(id, block))
            .await?;
        let alert = format!(
            "EVMHOT_ALERT kind=sweep_review network={} deposit={}:{} tx={} relay intent {id} of part {}: relayer {} nonce {nonce} was used by a transaction that is not one of ours (INV-9); the relayer on {} is paused until restart",
            self.chain.name,
            part.chain,
            part.deposit_key,
            newest.hash,
            part.part_index,
            relayer.address(),
            self.chain.name
        );
        error!("{alert}");
        self.relay_memory.lock().unwrap().paused = Some(Paused {
            intent: id,
            alert,
            alerted_at: self.now_secs(),
        });
        Ok(())
    }

    /// `REQ-SW-13`: a relay intent sent to review is watched for
    /// `GONE_WATCH_BLOCKS` blocks and `GONE_WATCH_SECS` seconds from the
    /// verdict, as a sweep's is. Every pass reads the receipts of its
    /// transactions, each intent on its own. A receipt at or below the detection
    /// height closes it as any relay's does (`succeeded`: the mint lookup then
    /// records the mint; `failed`: the revert is counted). That receipt shows
    /// the nonce was ours, so it lifts the pause this intent set (amendment
    /// 0008 R1). With none by the end of the watch, the review is final (`review`)
    /// and the pause stays until restart.
    async fn watch_reviewed_relays(&self) -> Result<()> {
        let intents = {
            let c = self.chain.name.clone();
            self.db
                .blocking(move |db| db.cctp_relay_intents_in_state(&c, "review_gone"))
                .await?
        };
        if intents.is_empty() {
            return Ok(());
        }
        // Without the head block the end of the watch cannot be judged this
        // pass; late receipts are still looked for.
        let head = match self.provider.get_block_number().await {
            Ok(b) => Some(b),
            Err(e) => {
                warn!(
                    "[{}] watched relays: block number unavailable: {e:?}",
                    self.chain.name
                );
                None
            }
        };
        for intent in intents {
            if let Err(e) = self.watch_one_relay(&intent, head).await {
                warn!(
                    "[{}] watched relay {} skipped this pass: {e:#}",
                    self.chain.name, intent.id
                );
            }
        }
        Ok(())
    }

    async fn watch_one_relay(&self, intent: &RelayIntent, head: Option<u64>) -> Result<()> {
        let part = {
            let pid = intent.part_id;
            self.db
                .blocking(move |db| db.get_cctp_part(pid))
                .await?
                .ok_or_else(|| anyhow!("relay intent {} names no part", intent.id))?
        };
        if let Some((tx, receipt)) = self.find_relay_receipt(intent).await? {
            let applied = self
                .apply_relay_receipt(intent, &part, &tx, &receipt)
                .await?;
            if applied.is_some() {
                self.lift_relay_pause(intent.id, &tx.hash);
            }
            return Ok(());
        }
        let Some(head) = head else {
            return Ok(());
        };
        let w = Window {
            kind: "relay_watch",
            id: intent.id,
            deposit: &part.deposit_key,
        };
        if self
            .window_over(
                &w,
                intent.gone_block,
                head,
                GONE_WATCH_BLOCKS,
                GONE_WATCH_SECS,
            )
            .await
        {
            let id = intent.id;
            self.db
                .blocking(move |db| db.close_cctp_relay_intent(id, "review"))
                .await?;
            info!(
                "[{}] relay intent {} of part {} of deposit {}: no receipt of ours turned up in the watch; the review is final",
                self.chain.name, intent.id, part.part_index, part.deposit_key
            );
        }
        Ok(())
    }

    /// Lifts the pause set by `intent_id`'s review: its own transaction was
    /// mined at the nonce, so no other process used it. A pause set by another
    /// intent stays.
    fn lift_relay_pause(&self, intent_id: i64, tx: &str) {
        let mut m = self.relay_memory.lock().unwrap();
        if m.paused.as_ref().is_some_and(|p| p.intent == intent_id) {
            m.paused = None;
            info!(
                "[{}] relay intent {intent_id}: its own transaction {tx} was mined at the relayer's nonce, so no other process used it; the relayer is no longer paused",
                self.chain.name
            );
        }
    }

    /// `REQ-SW-13` for an unmined relay with its nonce free: `sweep_stuck`
    /// once it has waited 30 minutes of passes, then the newest bytes again,
    /// or a repricing after 10 waiting passes when either fee field is below
    /// the estimate.
    async fn resend_relay(
        &self,
        relayer: &Relayer,
        intent: &RelayIntent,
        part: &CctpPart,
        newest: &IntentTx,
    ) -> Result<()> {
        let id = intent.id;
        let passes = self
            .db
            .blocking(move |db| db.bump_cctp_relay_intent_passes(id))
            .await?;
        if passes >= self.stuck_after() {
            let (c, k) = (self.chain.name.clone(), format!("relay-intent-{id}"));
            let first = self
                .db
                .blocking(move |db| db.alert_once(&c, &k, "sweep_stuck"))
                .await?;
            if first {
                error!(
                    "EVMHOT_ALERT kind=sweep_stuck network={} deposit={}:{} tx={} relay intent {id} of part {} unmined for {passes} passes with relayer {} nonce {} free",
                    self.chain.name,
                    part.chain,
                    part.deposit_key,
                    newest.hash,
                    part.part_index,
                    relayer.address(),
                    intent.nonce.unwrap_or_default()
                );
            }
        }
        let estimate = self.provider.estimate_eip1559_fees(None).await?;
        let signed = signed_tx(newest)?;
        let underpriced = signed.max_fee_per_gas < estimate.max_fee_per_gas
            || signed.max_priority_fee_per_gas < estimate.max_priority_fee_per_gas;
        if passes >= REPRICE_AFTER_PASSES && underpriced {
            return self
                .resign_relay(relayer, intent, &signed, signed.input.clone())
                .await;
        }
        if let Some(err) = self.broadcast_relay(id, newest).await {
            if err.to_lowercase().contains("insufficient funds") {
                let relayer_str = relayer.address().to_string();
                self.ensure_gas(
                    &relayer_str,
                    relayer.address(),
                    signed.gas_limit,
                    signed.max_fee_per_gas,
                )
                .await?;
                self.broadcast_relay(id, newest).await;
            }
        }
        Ok(())
    }

    /// Re-signs at the intent's nonce with `input` (the same call, or the
    /// re-attested message) and both fee fields raised by at least 10%, or to
    /// the estimate when it is higher. Never refused for reverting: a relay
    /// that lost must still be mineable.
    async fn resign_relay(
        &self,
        relayer: &Relayer,
        intent: &RelayIntent,
        old: &TxEip1559,
        input: Bytes,
    ) -> Result<()> {
        let estimate = self.provider.estimate_eip1559_fees(None).await?;
        let bump = |old: u128| (old * 11).div_ceil(10);
        let max_fee = bump(old.max_fee_per_gas).max(estimate.max_fee_per_gas);
        let priority = bump(old.max_priority_fee_per_gas)
            .max(estimate.max_priority_fee_per_gas)
            .min(max_fee);
        let relayer_str = relayer.address().to_string();
        self.ensure_gas(&relayer_str, relayer.address(), old.gas_limit, max_fee)
            .await?;
        let alloy::primitives::TxKind::Call(to) = old.to else {
            return Err(anyhow!("stored relay has no recipient"));
        };
        let request = TransactionRequest::default()
            .with_from(relayer.address())
            .with_to(to)
            .with_input(input)
            .with_gas_limit(old.gas_limit)
            .with_nonce(old.nonce)
            .with_chain_id(self.chain.chain_id)
            .with_max_fee_per_gas(max_fee)
            .with_max_priority_fee_per_gas(priority);
        let tx = sign(relayer, request).await?;
        self.store_broadcast_relay(intent.id, old.nonce, &tx)
            .await?;
        info!(
            "[{}] relay intent {} re-signed at nonce {} as {} (max fee {} -> {max_fee}, priority {} -> {priority})",
            self.chain.name, intent.id, old.nonce, tx.hash, old.max_fee_per_gas, old.max_priority_fee_per_gas
        );
        Ok(())
    }

    /// Counts a transport failure of a part; true once there were
    /// [`RELAY_WAIT_LIMIT`] in a row (the count starts again).
    fn note_relay_wait(&self, part: &CctpPart, why: &str) -> bool {
        let waits = {
            let mut m = self.relay_memory.lock().unwrap();
            let b = m.parts.entry(part.id).or_default();
            b.waits += 1;
            let waits = b.waits;
            if waits >= RELAY_WAIT_LIMIT {
                b.waits = 0;
            }
            waits
        };
        warn!(
            "[{}] relay of part {} of deposit {} waits ({why}); {waits} of {RELAY_WAIT_LIMIT} in a row",
            self.chain.name, part.part_index, part.deposit_key
        );
        waits >= RELAY_WAIT_LIMIT
    }

    /// Counts a failure of a part's relay, backs it off, and raises
    /// `relay_failing` from the fifth.
    fn note_relay_failure(&self, part: &CctpPart, why: &str, tx: Option<&str>) {
        let now = self.now_secs();
        let (failures, retry_at) = {
            let mut m = self.relay_memory.lock().unwrap();
            let b = m.parts.entry(part.id).or_default();
            b.failures = b.failures.saturating_add(1);
            b.retry_at = now + backoff_secs(b.failures);
            b.waits = 0;
            (b.failures, b.retry_at)
        };
        warn!(
            "[{}] relay of part {} of deposit {} (from {}) failed ({why}); failure {failures}, retried in {}s",
            self.chain.name,
            part.part_index,
            part.deposit_key,
            part.chain,
            retry_at - now
        );
        self.alert_relay_failing(part, tx);
    }

    /// Raises `relay_failing` again for parts still failing, hourly.
    fn raise_relay_failing(&self, parts: &[CctpPart]) {
        for part in parts {
            self.alert_relay_failing(part, None);
        }
    }

    fn alert_relay_failing(&self, part: &CctpPart, tx: Option<&str>) {
        let now = self.now_secs();
        let failures = {
            let mut m = self.relay_memory.lock().unwrap();
            let Some(b) = m.parts.get_mut(&part.id) else {
                return;
            };
            if b.failures < RELAY_FAILING_AFTER
                || b.alerted_at
                    .is_some_and(|t| now < t + RELAY_FAILING_REPEAT_SECS)
            {
                return;
            }
            b.alerted_at = Some(now);
            b.failures
        };
        error!(
            "EVMHOT_ALERT kind=relay_failing network={} deposit={}:{} tx={} part {} failed {failures} times on {}; backed off",
            self.chain.name,
            part.chain,
            part.deposit_key,
            tx.unwrap_or("-"),
            part.part_index,
            self.chain.name
        );
    }

    /// Test-only: the failure count of a part's relay.
    #[cfg(test)]
    pub(crate) fn relay_reverts(&self, part_id: i64) -> u32 {
        self.relay_memory
            .lock()
            .unwrap()
            .parts
            .get(&part_id)
            .map_or(0, |b| b.failures)
    }

    /// Test-only: whether the relayer is paused after a review.
    #[cfg(test)]
    pub(crate) fn relay_is_paused(&self) -> bool {
        self.relay_memory.lock().unwrap().paused.is_some()
    }

    /// Test-only: what signing an incomplete request (no gas limit, no
    /// nonce) with the relayer answers.
    #[cfg(test)]
    pub(crate) async fn relay_sign_failure(&self) -> String {
        let relayer = self.relayer.as_ref().expect("a relayer");
        let request = TransactionRequest::default()
            .with_from(relayer.address())
            .with_to(Address::ZERO)
            .with_chain_id(self.chain.chain_id);
        match sign(relayer, request).await {
            Ok(_) => "signed".to_string(),
            Err(e) => format!("{e:#} {e:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn req_sw_18_backoff_doubles_from_a_minute_to_an_hour() {
        let got: Vec<u64> = (1..=8).map(backoff_secs).collect();
        assert_eq!(got, [60, 120, 240, 480, 960, 1920, 3600, 3600]);
        assert_eq!(backoff_secs(u32::MAX), 3600);
    }

    #[test]
    fn req_sw_18_an_expiration_block_of_zero_never_expires() {
        assert!(!expired(0, u64::MAX));
        assert!(!expired(102, 100));
        assert!(expired(101, 100), "the next block would reject it");
        assert!(expired(50, 100));
    }

    #[test]
    fn req_ky_5_the_relayer_is_the_faucet_mnemonics_index_1() {
        let m = crate::test_support::TEST_MNEMONIC;
        let relayer = Relayer::from_faucet_mnemonic(m).unwrap();
        let wallet = Wallet::new(m.to_string());
        assert_eq!(relayer.address(), wallet.derive_address(1).unwrap());
        assert_ne!(relayer.address(), wallet.derive_address(0).unwrap());
    }

    /// The well-known BIP-39 test vector, a second development mnemonic.
    const OTHER_MNEMONIC: &str = "abandon abandon abandon abandon abandon abandon abandon \
                                  abandon abandon abandon abandon about";

    fn cctp_chains() -> Vec<ChainConfig> {
        crate::config::parse_chains_toml(include_str!("../tests/fixtures/cctp_burn/valid.toml"))
            .unwrap()
    }

    #[test]
    fn req_ky_2_equal_mnemonics_fail_only_where_a_relayer_is_made() {
        let m = crate::test_support::TEST_MNEMONIC;
        let with = cctp_chains();
        assert!(!relay_destinations(&with).is_empty());
        let e = check_relayer_mnemonics(&with, m, m).unwrap_err();
        let text = format!("{e:#} {e:?}");
        assert!(text.contains("must differ"), "{text}");
        let first_word = m.split_whitespace().next().unwrap();
        assert!(
            !text.contains(first_word),
            "the phrase is never quoted: {text}"
        );
        // Spacing does not hide an equal phrase.
        let spaced = format!(
            "  {}  ",
            m.split_whitespace().collect::<Vec<_>>().join("   ")
        );
        assert!(check_relayer_mnemonics(&with, m, &spaced).is_err());
        // Different mnemonics start.
        check_relayer_mnemonics(&with, OTHER_MNEMONIC, m).unwrap();
        // With no cctp_burn destination nothing is checked, equal or not.
        let plain = vec![crate::test_support::test_chain_config("http://127.0.0.1:9")];
        assert!(relay_destinations(&plain).is_empty());
        check_relayer_mnemonics(&plain, m, m).unwrap();
        check_relayer_mnemonics(&plain, "", "").unwrap();
    }

    #[test]
    fn req_sw_18_a_node_verdict_is_the_parts_and_a_come_back_later_is_transport() {
        let resp = |code: i64, message: &str| -> TransportError {
            RpcError::ErrorResp(alloy::rpc::json_rpc::ErrorPayload {
                code,
                message: message.to_string(),
                data: None,
            })
        };
        let local = |e| matches!(classify("x", e), Fault::Local(_));
        assert!(local(resp(-32000, "gas required exceeds allowance (0)")));
        assert!(local(resp(-32000, "out of gas")));
        assert!(local(resp(3, "execution reverted")));
        assert!(!local(resp(-32005, "limit exceeded")));
        assert!(!local(resp(429, "Too Many Requests")));
        assert!(!local(resp(-32603, "internal error")));
        assert!(!local(RpcError::NullResp));
    }

    #[test]
    fn req_ky_3_a_bad_mnemonic_is_reported_without_quoting_it() {
        let secretish = "zebra unicorn notaword";
        let e = Relayer::from_faucet_mnemonic(secretish).err().unwrap();
        let text = format!("{e:#} {e:?}");
        assert!(
            !text.contains("zebra") && !text.contains("notaword"),
            "{text}"
        );
    }
}
